//! The installer's executor, and the real [`Probe`] the planner reads the machine through.
//!
//! Each action is checked again just before it runs and skipped if it is already satisfied:
//! the machine may have changed since the plan was printed, and a skipped action is reported
//! as such rather than repeated (R-INST-6).
//!
//! `StopDaemon` is the one action that can affect a running daemon. It asks the daemon to shut
//! down over RPC (what `engram stop`, and a unit's `ExecStop`, do), waits up to 30 s for the
//! socket to stop answering, and otherwise aborts the run before anything is replaced. It never
//! sends a signal.

use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use engram_rpc::{Call, Connection, Response};

use super::plan::{
    Action, DaemonState, Facts, Os, Plan, Probe, Rpc, RunWhen, enrolled, signed_in_to,
};
use crate::client::{self, Client, ClientError};
use crate::private_fs;

/// How long `StopDaemon` waits for the old daemon to go.
const STOP_WAIT: Duration = Duration::from_secs(30);
/// How long the `Check` after a service start waits for the socket.
const START_WAIT: Duration = Duration::from_secs(15);

impl Facts {
    /// The facts of this machine and this process.
    pub fn gather() -> Result<Self, ClientError> {
        let config = |m: String| ClientError::Config(m);
        let euid = nix::unistd::geteuid();
        let user = nix::unistd::User::from_uid(euid)
            .map_err(|e| config(format!("cannot look up uid {euid}: {e}")))?
            .ok_or_else(|| config(format!("uid {euid} has no user name")))?;
        let exe = std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .map_err(|e| config(format!("cannot locate this binary: {e}")))?;
        let source_dir = exe
            .parent()
            .ok_or_else(|| config("this binary has no directory".into()))?
            .to_path_buf();
        // $HOME first, as everything else that runs as this user resolves it.
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute())
            .unwrap_or(user.dir);
        Ok(Self {
            os: if cfg!(target_os = "macos") {
                Os::Macos
            } else if cfg!(target_os = "linux") {
                Os::Linux
            } else {
                Os::Other
            },
            euid: euid.as_raw(),
            user: user.name,
            home,
            source_dir,
            default_state: client::state_dir()?,
            systemd: Path::new("/run/systemd/system").is_dir(),
        })
    }
}

/// The machine itself.
pub struct RealProbe;

impl Probe for RealProbe {
    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        std::fs::read(path).ok()
    }
    fn mode(&self, path: &Path) -> Option<u32> {
        std::fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    }
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
    fn succeeds(&self, argv: &[String]) -> bool {
        quiet(argv).is_ok_and(|s| s.success())
    }
    fn daemon(&self, state: &Path) -> DaemonState {
        match Client::connect_existing_in(state) {
            Ok(Some(mut c)) => match c.call(Call::SyncStatus) {
                Ok(Response::SyncStatus(s)) => DaemonState::Running(Some(Box::new(s))),
                _ => DaemonState::Running(None),
            },
            _ => DaemonState::NotRunning,
        }
    }
    fn canonical(&self, path: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(path).ok()
    }
}

/// Run a command with no input and its output discarded; argv only, never a shell.
fn quiet(argv: &[String]) -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
}

/// What happened to one action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done(String),
    Skipped(String),
}

/// Runs a plan's actions in order, connecting to the daemon only when an action needs it.
pub struct Executor<'a> {
    plan: &'a Plan,
    probe: &'a dyn Probe,
    client: Option<Client>,
}

impl<'a> Executor<'a> {
    pub fn new(plan: &'a Plan, probe: &'a dyn Probe) -> Self {
        Self {
            plan,
            probe,
            client: None,
        }
    }

    /// Every action, printing a heading and the outcome of each. Stops at the first failure.
    pub fn run_all(&mut self) -> Result<(), ClientError> {
        let n = self.plan.actions.len();
        for (i, action) in self.plan.actions.iter().enumerate() {
            println!("[{}/{n}] {}", i + 1, action.describe());
            match self.run(action)? {
                Outcome::Done(m) if m.is_empty() => {}
                Outcome::Done(m) => println!("      {m}"),
                Outcome::Skipped(m) => println!("      skipped: {m}"),
            }
        }
        Ok(())
    }

    /// The daemon of the plan's state directory, started the way this machine starts it.
    fn client(&mut self) -> Result<&mut Client, ClientError> {
        if self.client.is_none() {
            let daemon = self.plan.prefix.join("engramd");
            self.client = Some(Client::connect_in(&self.plan.state, &daemon)?);
        }
        Ok(self.client.as_mut().expect("just set"))
    }

    fn status(&mut self) -> Result<engram_rpc::SyncStatusInfo, ClientError> {
        match self.client()?.call(Call::SyncStatus)? {
            Response::SyncStatus(s) => Ok(s),
            _ => Err(ClientError::Config(
                "unexpected reply to sync status".into(),
            )),
        }
    }

    pub fn run(&mut self, action: &Action) -> Result<Outcome, ClientError> {
        let config = ClientError::Config;
        match action {
            Action::StopDaemon { state, .. } => {
                // A connection held from an earlier action would keep nothing alive, but drop
                // it so the next RPC reconnects to whatever runs after the replacement.
                self.client = None;
                stop_daemon(state)
            }
            Action::CopyFile { from, to, mode } => {
                let bytes =
                    std::fs::read(from).map_err(|e| config(format!("{}: {e}", from.display())))?;
                if self.probe.read(to).as_deref() == Some(&bytes[..])
                    && self.probe.mode(to) == Some(*mode)
                {
                    return Ok(Outcome::Skipped("identical".into()));
                }
                write_atomic(to, &bytes, *mode).map_err(config)?;
                Ok(Outcome::Done(String::new()))
            }
            Action::WriteFile {
                path,
                mode,
                content,
                ..
            } => {
                if self.probe.read(path).as_deref() == Some(content.as_bytes())
                    && self.probe.mode(path) == Some(*mode)
                {
                    return Ok(Outcome::Skipped("identical".into()));
                }
                write_atomic(path, content.as_bytes(), *mode).map_err(config)?;
                Ok(Outcome::Done(String::new()))
            }
            Action::Run { argv, when } => {
                let skip = match when {
                    RunWhen::Always => None,
                    RunWhen::UnlessOk(p) => self
                        .probe
                        .succeeds(p)
                        .then(|| format!("`{}` succeeds", p.join(" "))),
                    RunWhen::IfOk(p) => (!self.probe.succeeds(p))
                        .then(|| format!("`{}` does not succeed", p.join(" "))),
                    RunWhen::UnlessDaemonUp(state) => {
                        matches!(self.probe.daemon(state), DaemonState::Running(_))
                            .then(|| "engramd is already answering".to_owned())
                    }
                };
                if let Some(why) = skip {
                    return Ok(Outcome::Skipped(why));
                }
                run_checked(argv)?;
                Ok(Outcome::Done(String::new()))
            }
            Action::Check { state } => {
                let deadline = Instant::now() + START_WAIT;
                let socket = state.join(engram_rpc::SOCKET_NAME);
                while Instant::now() < deadline {
                    if Connection::connect(&socket).is_ok() {
                        return Ok(Outcome::Done("engramd is answering".into()));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(config(format!(
                    "engramd did not answer on {} within {} s after the service start",
                    socket.display(),
                    START_WAIT.as_secs()
                )))
            }
            Action::Rpc(Rpc::EnsureLocal) => {
                let s = self.status()?;
                if s.mode == "local" {
                    return Ok(Outcome::Skipped("the daemon is in local mode".into()));
                }
                match self.client()?.call(Call::SyncLogout)? {
                    Response::SyncCleared(c) => Ok(Outcome::Done(format!(
                        "Signed out. This machine is in local mode; nothing further leaves it. \
                         Deleted {} queued event(s) that had not reached the server.",
                        c.removed
                    ))),
                    _ => Ok(Outcome::Done(
                        "Signed out. This machine is in local mode.".into(),
                    )),
                }
            }
            Action::Rpc(Rpc::Login {
                server_url,
                device_name,
                ca_bundle,
                no_browser,
            }) => {
                let s = self.status()?;
                if signed_in_to(&s, server_url) {
                    return Ok(Outcome::Skipped(format!(
                        "already signed in as {} on {}",
                        s.identity.as_deref().unwrap_or("?"),
                        s.server_url.as_deref().unwrap_or(server_url)
                    )));
                }
                let c = self.client()?;
                crate::login(
                    false,
                    c,
                    server_url,
                    device_name.clone(),
                    ca_bundle.clone(),
                    *no_browser,
                )?;
                Ok(Outcome::Done(String::new()))
            }
            Action::Rpc(Rpc::Enroll {
                path,
                exclude_prompts,
            }) => {
                let s = self.status()?;
                if enrolled(&s, path, *exclude_prompts) {
                    return Ok(Outcome::Skipped("already enrolled".into()));
                }
                let c = self.client()?;
                c.call(Call::RepoAttach { path: path.clone() })?;
                let r = c.call(Call::SyncEnable {
                    path: Some(path.clone()),
                    prompts: exclude_prompts.then(|| "exclude".to_owned()),
                    display_name: None,
                })?;
                Ok(Outcome::Done(match r {
                    Response::SyncRepo(info) => format!(
                        "Sync enabled for {} (prompts {}). Only events from now on are sent.",
                        info.display_name, info.prompts
                    ),
                    _ => String::new(),
                }))
            }
        }
    }
}

/// `engram stop` for the target state directory, then wait for the socket to stop answering.
fn stop_daemon(state: &Path) -> Result<Outcome, ClientError> {
    let Some(mut c) = Client::connect_existing_in(state)? else {
        return Ok(Outcome::Skipped("engramd is not running".into()));
    };
    c.call(Call::Shutdown)?;
    drop(c);
    let socket = state.join(engram_rpc::SOCKET_NAME);
    let deadline = Instant::now() + STOP_WAIT;
    // The old listener can still accept for a moment after the shutdown reply, until the
    // process exits; "stopped" is when nothing answers any more.
    while Instant::now() < deadline {
        if Connection::connect(&socket).is_err() {
            return Ok(Outcome::Done("engramd stopped".into()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(ClientError::Config(
        "engramd did not stop; nothing was replaced".into(),
    ))
}

/// Run a command, inheriting stdout and stderr so its own messages reach the user.
fn run_checked(argv: &[String]) -> Result<(), ClientError> {
    let cmd = argv.join(" ");
    let status = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .status()
        .map_err(|e| ClientError::Config(format!("could not run `{cmd}`: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(ClientError::Config(format!("`{cmd}` failed ({status})")))
    }
}

/// Replace `path` with `bytes` at `mode`: a new temporary file beside it (`O_EXCL`, created
/// with the final mode), fsync, rename over the target, fsync the directory. A reader sees the
/// old file or the new one, never half of one, and a running binary keeps its own inode.
///
/// The parent directory is created when missing: `0700` through the state-directory rules for
/// a `0600` file (it lives in the state directory), `0755` otherwise.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let shown = path.display();
    let dir = path
        .parent()
        .ok_or_else(|| format!("{shown} has no parent directory"))?;
    if mode == 0o600 {
        private_fs::ensure_state_dir(dir)?;
    } else if !dir.is_dir() {
        // 0755 whatever the umask: a prefix or unit directory other accounts must read.
        DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(dir)
            .and_then(|()| std::fs::set_permissions(dir, Permissions::from_mode(0o755)))
            .map_err(|e| format!("{}: cannot create the directory: {e}", dir.display()))?;
    }
    let name = path
        .file_name()
        .ok_or_else(|| format!("{shown} has no file name"))?
        .to_string_lossy();
    let tmp = dir.join(format!(".{name}.engram-install.{}", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        // The umask may have cleared bits of `mode`; set it exactly through the descriptor.
        f.set_permissions(Permissions::from_mode(mode))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{shown}: {e}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::super::plan::{Mode, Options, plan};
    use super::*;

    fn facts(src: &Path, home: &Path) -> Facts {
        Facts {
            os: Os::Linux,
            euid: nix::unistd::geteuid().as_raw(),
            user: "alice".into(),
            home: home.to_owned(),
            source_dir: src.to_owned(),
            default_state: home.join("state"),
            systemd: false,
        }
    }

    fn opts(prefix: &Path, state: &Path) -> Options {
        Options {
            mode: Mode::Local,
            prefix: Some(prefix.to_owned()),
            state_dir: Some(state.to_owned()),
            service: Some(false),
            server_url: None,
            device_name: None,
            ca_bundle: None,
            enroll: Vec::new(),
            no_prompts: false,
            no_browser: false,
        }
    }

    /// Plan, execute, plan again: the second plan is empty, and only a changed binary brings
    /// the copy (and the stop before it) back.
    #[test]
    fn executing_a_plan_satisfies_it() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("unpacked");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("engram"), b"cli").unwrap();
        std::fs::write(src.join("engramd"), b"daemon").unwrap();
        let prefix = root.path().join("bin");
        let state = root.path().join("state");
        let f = facts(&src, root.path());
        let o = opts(&prefix, &state);

        let p = plan(&o, &f, &RealProbe).unwrap();
        assert_eq!(p.actions.len(), 3, "{:?}", p.actions);
        let mut ex = Executor::new(&p, &RealProbe);
        let outcomes: Vec<Outcome> = p.actions.iter().map(|a| ex.run(a).unwrap()).collect();
        assert_eq!(
            outcomes[0],
            Outcome::Skipped("engramd is not running".into())
        );
        assert_eq!(std::fs::read(prefix.join("engramd")).unwrap(), b"daemon");
        let md = std::fs::metadata(prefix.join("engramd")).unwrap();
        assert_eq!(md.mode() & 0o7777, 0o755);
        // No temporary file is left behind.
        assert_eq!(std::fs::read_dir(&prefix).unwrap().count(), 2);
        // Nothing was created in the state directory: no daemon was asked anything.
        assert!(!state.exists());

        assert!(plan(&o, &f, &RealProbe).unwrap().actions.is_empty());

        std::fs::write(src.join("engramd"), b"daemon-2").unwrap();
        let p = plan(&o, &f, &RealProbe).unwrap();
        assert!(
            matches!(&p.actions[..], [Action::StopDaemon { because, .. }, Action::CopyFile { to, .. }]
            if because == &vec![prefix.join("engramd")] && to == &prefix.join("engramd"))
        );
    }

    #[test]
    fn a_private_file_gets_an_owner_only_directory_whatever_the_umask() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("s");
        let file = state.join("service.json");
        write_atomic(&file, b"{}\n", 0o600).unwrap();
        assert_eq!(std::fs::metadata(&state).unwrap().mode() & 0o7777, 0o700);
        assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o7777, 0o600);
        // Rewriting keeps the mode and replaces the content.
        write_atomic(&file, b"{\"a\":1}\n", 0o600).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"{\"a\":1}\n");
        assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o7777, 0o600);
    }

    #[test]
    fn a_skipped_run_names_its_reason() {
        let p = Plan {
            prefix: PathBuf::from("/nonexistent"),
            state: PathBuf::from("/nonexistent"),
            manager: None,
            actions: Vec::new(),
        };
        let mut ex = Executor::new(&p, &RealProbe);
        let a = Action::Run {
            argv: vec!["false".into()],
            when: RunWhen::UnlessOk(vec!["true".into()]),
        };
        assert_eq!(
            ex.run(&a).unwrap(),
            Outcome::Skipped("`true` succeeds".into())
        );
        let a = Action::Run {
            argv: vec!["false".into()],
            when: RunWhen::Always,
        };
        assert!(
            ex.run(&a)
                .unwrap_err()
                .to_string()
                .contains("`false` failed")
        );
    }
}
