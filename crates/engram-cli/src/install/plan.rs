//! The installer's planner: what `engram install` would do on this machine, as a list of
//! [`Action`]s, before anything is done (design §10.1, §10.2).
//!
//! Planning only reads: file contents and modes, read-only service-manager queries
//! (`systemctl is-active`, `launchctl print`) and, when a daemon is already listening, its
//! `SyncStatus`. It never starts a daemon. All of that goes through the [`Probe`] trait, so every
//! plan below is tested against a fake machine.
//!
//! An action whose target is already right is left out of the plan, which is what makes a
//! re-run on an installed machine print "nothing to do" (R-INST-6). The executor checks each
//! action again before it acts, because the machine can change between the two.

use std::path::{Path, PathBuf};

use engram_rpc::SyncStatusInfo;

use super::units;

/// `--mode` for the laptop installer. `server` never reaches the planner: it is handed to
/// `engram-server install` before argument parsing (see [`super::server_delegation`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Local,
    Client,
}

/// The flags of `engram install`, after parsing.
#[derive(Debug, Clone)]
pub struct Options {
    pub mode: Mode,
    pub prefix: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    /// `Some(true)` for `--service`, `Some(false)` for `--no-service`, `None` for the default
    /// (a service when a service manager is present).
    pub service: Option<bool>,
    pub server_url: Option<String>,
    pub device_name: Option<String>,
    pub ca_bundle: Option<String>,
    pub enroll: Vec<PathBuf>,
    pub no_prompts: bool,
    pub no_browser: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Macos,
    Linux,
    Other,
}

/// What the planner needs to know about the machine, gathered once.
#[derive(Debug, Clone)]
pub struct Facts {
    pub os: Os,
    pub euid: u32,
    /// The name of `euid`, the instance of a root install's `engramd@<user>.service`.
    pub user: String,
    pub home: PathBuf,
    /// Where `engram` (this binary) and `engramd` were unpacked.
    pub source_dir: PathBuf,
    /// `ENGRAM_STATE_DIR`, else the platform default; what `--state-dir` defaults to.
    pub default_state: PathBuf,
    /// `/run/systemd/system` exists: systemd is the running init (the `sd_booted` test).
    pub systemd: bool,
}

/// A daemon found listening on the target state directory at planning time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonState {
    NotRunning,
    /// Listening; `None` when it did not answer `SyncStatus`.
    Running(Option<Box<SyncStatusInfo>>),
}

/// Read-only questions about the machine.
pub trait Probe {
    fn read(&self, path: &Path) -> Option<Vec<u8>>;
    /// Permission bits (`& 0o7777`) of an existing file.
    fn mode(&self, path: &Path) -> Option<u32>;
    fn exists(&self, path: &Path) -> bool;
    /// Whether a read-only command exits 0.
    fn succeeds(&self, argv: &[String]) -> bool;
    fn daemon(&self, state: &Path) -> DaemonState;
    /// The canonical form of a path, when it exists.
    fn canonical(&self, path: &Path) -> Option<PathBuf>;
}

/// The service manager the daemon is installed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    SystemdSystem,
    SystemdUser,
    Launchd,
}

impl Manager {
    /// The `manager` value of `service.json`, which `client::parse_service` reads back.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SystemdSystem => "systemd-system",
            Self::SystemdUser => "systemd-user",
            Self::Launchd => "launchd",
        }
    }
}

/// When a [`Action::Run`] runs, decided again at execution time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunWhen {
    Always,
    /// Skipped when this read-only command exits 0 (`is-enabled`, `is-active`, `launchctl print`).
    UnlessOk(Vec<String>),
    /// Run only when this read-only command exits 0 (`launchctl bootout` of a loaded agent).
    IfOk(Vec<String>),
    /// Skipped when `engramd` answers on the state directory's socket.
    UnlessDaemonUp(PathBuf),
}

/// One talk with the daemon of the target state directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rpc {
    /// `SyncStatus`, then `SyncLogout` if the daemon is in client mode (design §3, §10.2 step 5).
    EnsureLocal,
    /// `SyncLoginStart` and `SyncLoginPoll` to the end (design §5.7); skipped when the daemon is
    /// already signed in to this server with a working token.
    Login {
        server_url: String,
        device_name: Option<String>,
        ca_bundle: Option<String>,
        no_browser: bool,
    },
    /// `RepoAttach`, then `SyncEnable` with prompts excluded when `--no-prompts` was given.
    Enroll { path: String, exclude_prompts: bool },
}

/// One step of an install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Stop a running `engramd` with `engram stop` before a binary or unit it runs from is
    /// replaced. Whether one is running is decided when this executes, not when it is planned.
    StopDaemon {
        state: PathBuf,
        because: Vec<PathBuf>,
    },
    CopyFile {
        from: PathBuf,
        to: PathBuf,
        mode: u32,
    },
    /// Written atomically (temporary file, then rename), owned by the installing user. A
    /// `0600` file lives in an owner-only directory, which the executor creates `0700`.
    WriteFile {
        path: PathBuf,
        mode: u32,
        content: String,
        /// Shown as `(redacted)` by `--dry-run`. Nothing the laptop installer writes is
        /// secret today (the device token is written by the daemon), but the plan format
        /// does not depend on that.
        secret: bool,
    },
    Run {
        argv: Vec<String>,
        when: RunWhen,
    },
    Rpc(Rpc),
    /// Wait for `engramd` to answer on the state directory's socket.
    Check {
        state: PathBuf,
    },
}

/// The plan and the values it was made with.
#[derive(Debug, Clone)]
pub struct Plan {
    pub prefix: PathBuf,
    pub state: PathBuf,
    pub manager: Option<Manager>,
    pub actions: Vec<Action>,
}

fn s(v: &str) -> String {
    v.to_owned()
}

/// Make the plan.
pub fn plan(opts: &Options, facts: &Facts, probe: &dyn Probe) -> Result<Plan, String> {
    let prefix = opts.prefix.clone().unwrap_or_else(|| {
        if facts.euid == 0 {
            PathBuf::from("/usr/local/bin")
        } else {
            facts.home.join(".local/bin")
        }
    });
    let state = opts
        .state_dir
        .clone()
        .unwrap_or_else(|| facts.default_state.clone());
    for (what, p) in [("--prefix", &prefix), ("--state-dir", &state)] {
        if !p.is_absolute() {
            return Err(format!(
                "{what} must be an absolute path, not {}",
                p.display()
            ));
        }
    }
    let manager = manager(opts.service, facts)?;
    if opts.mode == Mode::Client && opts.server_url.is_none() {
        return Err("--mode client needs --server-url URL".into());
    }

    let mut changes: Vec<PathBuf> = Vec::new();
    let mut actions: Vec<Action> = Vec::new();

    // 1. The binaries, when their bytes differ.
    let same_dir = probe
        .canonical(&prefix)
        .is_some_and(|p| p == facts.source_dir);
    for name in ["engram", "engramd"] {
        let from = facts.source_dir.join(name);
        let Some(bytes) = probe.read(&from) else {
            return Err(format!(
                "{} not found: unpack engram and engramd into one directory and run the \
                 installer from there",
                from.display()
            ));
        };
        if same_dir {
            continue;
        }
        let to = prefix.join(name);
        if probe.read(&to).as_deref() != Some(&bytes[..]) || probe.mode(&to) != Some(0o755) {
            changes.push(to.clone());
            actions.push(Action::CopyFile {
                from,
                to,
                mode: 0o755,
            });
        }
    }

    // 2. The service definition, `service.json`, and the manager's commands.
    if let Some(m) = manager {
        let defs = definitions(m, &prefix, &state, facts)?;
        let mut unit_written = false;
        for (path, content) in &defs.files {
            if !file_is(probe, path, content, 0o644) {
                changes.push(path.clone());
                unit_written = true;
                actions.push(Action::WriteFile {
                    path: path.clone(),
                    mode: 0o644,
                    content: content.clone(),
                    secret: false,
                });
            }
        }
        let service_json = state.join(crate::client::SERVICE_FILE);
        let json = format!(
            "{}\n",
            serde_json::json!({ "manager": m.as_str(), "unit": defs.unit })
        );
        if !file_is(probe, &service_json, &json, 0o600) {
            actions.push(Action::WriteFile {
                path: service_json,
                mode: 0o600,
                content: json,
                secret: false,
            });
        }
        // A stop is coming whenever anything changes, so "is it active now?" is not the
        // question for the start: it is asked again when the start executes.
        let restarting = !changes.is_empty();
        let mut started = false;
        for (argv, when) in defs.commands(unit_written) {
            let keep = match &when {
                RunWhen::Always => true,
                RunWhen::UnlessOk(probe_argv) => {
                    (restarting && defs.is_start(&argv)) || !probe.succeeds(probe_argv)
                }
                RunWhen::IfOk(probe_argv) => probe.succeeds(probe_argv),
                RunWhen::UnlessDaemonUp(st) => {
                    restarting || !matches!(probe.daemon(st), DaemonState::Running(_))
                }
            };
            if keep {
                started |= defs.is_start(&argv);
                actions.push(Action::Run { argv, when });
            }
        }
        if started {
            actions.push(Action::Check {
                state: state.clone(),
            });
        }
    }

    // 3. Stop the daemon before the first replacement, never otherwise.
    if !changes.is_empty() {
        actions.insert(
            0,
            Action::StopDaemon {
                state: state.clone(),
                because: changes,
            },
        );
    }

    // 4. The mode, through the daemon.
    let daemon = probe.daemon(&state);
    let status = match &daemon {
        DaemonState::Running(Some(s)) => Some(s.as_ref()),
        _ => None,
    };
    match opts.mode {
        Mode::Local => {
            // A daemon that is not running and has no index has never been a client. One that
            // has an index is asked when this executes (which starts it).
            let needed = match &daemon {
                DaemonState::Running(Some(s)) => s.mode != "local",
                DaemonState::Running(None) => true,
                DaemonState::NotRunning => probe.exists(&state.join("engram.db")),
            };
            if needed {
                actions.push(Action::Rpc(Rpc::EnsureLocal));
            }
        }
        Mode::Client => {
            let url = opts.server_url.clone().unwrap_or_default();
            if !status.is_some_and(|s| signed_in_to(s, &url)) {
                actions.push(Action::Rpc(Rpc::Login {
                    server_url: url,
                    device_name: opts.device_name.clone(),
                    ca_bundle: opts.ca_bundle.clone(),
                    no_browser: opts.no_browser,
                }));
            }
            for path in &opts.enroll {
                let shown = probe
                    .canonical(path)
                    .unwrap_or_else(|| path.clone())
                    .display()
                    .to_string();
                if !status.is_some_and(|s| enrolled(s, &shown, opts.no_prompts)) {
                    actions.push(Action::Rpc(Rpc::Enroll {
                        path: shown,
                        exclude_prompts: opts.no_prompts,
                    }));
                }
            }
        }
    }

    Ok(Plan {
        prefix,
        state,
        manager,
        actions,
    })
}

fn file_is(probe: &dyn Probe, path: &Path, content: &str, mode: u32) -> bool {
    probe.read(path).as_deref() == Some(content.as_bytes()) && probe.mode(path) == Some(mode)
}

/// Whether `status` says the daemon is signed in to `url` with a token the server accepts.
#[must_use]
pub fn signed_in_to(status: &SyncStatusInfo, url: &str) -> bool {
    status.mode == "client"
        && status.token_state == "ok"
        && status
            .server_url
            .as_deref()
            .is_some_and(|have| normalise_url(have) == normalise_url(url))
}

/// Whether the repository at `root` is opted in with the asked-for prompt setting.
#[must_use]
pub fn enrolled(status: &SyncStatusInfo, root: &str, exclude_prompts: bool) -> bool {
    status.repos.iter().any(|r| {
        r.root.as_deref() == Some(root) && r.enabled && (!exclude_prompts || r.prompts == "exclude")
    })
}

/// The daemon's normal form of a server URL, near enough to skip a repeated login: lower-case
/// scheme and host, no default port, no trailing `/`. A URL this misjudges as different only
/// costs a login the daemon itself accepts or refuses (design §3).
fn normalise_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let scheme = scheme.to_ascii_lowercase();
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let mut authority = authority.to_ascii_lowercase();
    for default in [("http", ":80"), ("https", ":443")] {
        if scheme == default.0
            && let Some(a) = authority.strip_suffix(default.1)
        {
            authority = a.to_owned();
        }
    }
    format!("{scheme}://{authority}{path}")
}

fn manager(service: Option<bool>, facts: &Facts) -> Result<Option<Manager>, String> {
    let available = match facts.os {
        Os::Macos => Some(Manager::Launchd),
        Os::Linux if facts.systemd && facts.euid == 0 => Some(Manager::SystemdSystem),
        Os::Linux if facts.systemd => Some(Manager::SystemdUser),
        Os::Linux | Os::Other => None,
    };
    match (service, available) {
        (Some(false), _) => Ok(None),
        (None, m) => Ok(m),
        (Some(true), Some(m)) => Ok(Some(m)),
        (Some(true), None) => {
            Err("--service: no service manager found (systemd or launchd); use --no-service".into())
        }
    }
}

/// The files and commands of one service manager.
struct Definitions {
    unit: String,
    files: Vec<(PathBuf, String)>,
    manager: Manager,
    uid: u32,
    plist: PathBuf,
    state: PathBuf,
}

fn definitions(m: Manager, bin: &Path, state: &Path, facts: &Facts) -> Result<Definitions, String> {
    let mut files = Vec::new();
    let unit;
    let mut plist = PathBuf::new();
    match m {
        Manager::SystemdSystem => {
            if !valid_instance(&facts.user) {
                return Err(format!(
                    "the user name {:?} cannot be a systemd instance name",
                    facts.user
                ));
            }
            unit = format!("engramd@{}.service", facts.user);
            files.push((
                PathBuf::from("/etc/systemd/system/engramd@.service"),
                units::systemd_system_unit(bin)?,
            ));
            files.push((
                PathBuf::from(format!("/etc/systemd/system/{unit}.d/engram.conf")),
                units::systemd_system_dropin(state)?,
            ));
        }
        Manager::SystemdUser => {
            unit = "engramd.service".to_owned();
            files.push((
                facts.home.join(".config/systemd/user/engramd.service"),
                units::systemd_user_unit(bin, state)?,
            ));
        }
        Manager::Launchd => {
            unit = units::LAUNCHD_LABEL.to_owned();
            plist = facts.home.join(format!(
                "Library/LaunchAgents/{}.plist",
                units::LAUNCHD_LABEL
            ));
            files.push((plist.clone(), units::launchd_plist(bin, state)?));
        }
    }
    Ok(Definitions {
        unit,
        files,
        manager: m,
        uid: facts.euid,
        plist,
        state: state.to_owned(),
    })
}

/// Characters systemd accepts in an instance name without escaping, and nothing that could be
/// read as an option.
fn valid_instance(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

impl Definitions {
    /// Reload when a definition was written, enable, start when not active.
    fn commands(&self, unit_written: bool) -> Vec<(Vec<String>, RunWhen)> {
        let v = |a: &[&str]| a.iter().map(|x| s(x)).collect::<Vec<_>>();
        let u = self.unit.as_str();
        match self.manager {
            Manager::SystemdSystem | Manager::SystemdUser => {
                let base: &[&str] = if self.manager == Manager::SystemdUser {
                    &["systemctl", "--user"]
                } else {
                    &["systemctl"]
                };
                let with = |rest: &[&str]| {
                    let mut a = v(base);
                    a.extend(v(rest));
                    a
                };
                let mut out = Vec::new();
                if unit_written {
                    out.push((with(&["daemon-reload"]), RunWhen::Always));
                }
                out.push((
                    with(&["enable", u]),
                    RunWhen::UnlessOk(with(&["is-enabled", "--quiet", u])),
                ));
                out.push((
                    with(&["start", u]),
                    RunWhen::UnlessOk(with(&["is-active", "--quiet", u])),
                ));
                out
            }
            Manager::Launchd => {
                let domain = format!("gui/{}", self.uid);
                let target = format!("{domain}/{u}");
                let plist = self.plist.display().to_string();
                let loaded = v(&["launchctl", "print", &target]);
                let mut out = Vec::new();
                if unit_written {
                    // launchd keeps the definition it loaded; a new plist needs bootout and
                    // bootstrap. The daemon has been stopped with `engram stop` by then, so the
                    // bootout signals nothing.
                    out.push((
                        v(&["launchctl", "bootout", &target]),
                        RunWhen::IfOk(loaded.clone()),
                    ));
                    out.push((v(&["launchctl", "enable", &target]), RunWhen::Always));
                    out.push((
                        v(&["launchctl", "bootstrap", &domain, &plist]),
                        RunWhen::Always,
                    ));
                } else {
                    out.push((
                        v(&["launchctl", "bootstrap", &domain, &plist]),
                        RunWhen::UnlessOk(loaded),
                    ));
                }
                out.push((
                    v(&["launchctl", "kickstart", &target]),
                    RunWhen::UnlessDaemonUp(self.state.clone()),
                ));
                out
            }
        }
    }

    fn is_start(&self, argv: &[String]) -> bool {
        argv.iter()
            .any(|a| a == "start" || a == "kickstart" || a == "bootstrap")
    }
}

// ---------------------------------------------------------------------------
// The text `--dry-run` prints, and the executor's headings
// ---------------------------------------------------------------------------

impl Action {
    /// One line naming what the action does.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::StopDaemon { because, .. } => format!(
                "stop engramd if running (because {} {})",
                because
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                if because.len() == 1 {
                    "changes"
                } else {
                    "change"
                }
            ),
            Self::CopyFile { from, to, mode } => {
                format!("copy {} -> {} ({mode:04o})", from.display(), to.display())
            }
            Self::WriteFile { path, mode, .. } => {
                format!("write {} ({mode:04o})", path.display())
            }
            Self::Run { argv, when } => {
                let cmd = argv.join(" ");
                match when {
                    RunWhen::Always => format!("run: {cmd}"),
                    RunWhen::UnlessOk(p) => {
                        format!("run: {cmd} (unless `{}` succeeds)", p.join(" "))
                    }
                    RunWhen::IfOk(p) => format!("run: {cmd} (if `{}` succeeds)", p.join(" ")),
                    RunWhen::UnlessDaemonUp(_) => {
                        format!("run: {cmd} (unless engramd is already answering)")
                    }
                }
            }
            Self::Rpc(Rpc::EnsureLocal) => "switch the daemon to local mode if it is a client \
                 (engram logout: deletes queued events and the device token)"
                .to_owned(),
            Self::Rpc(Rpc::Login { server_url, .. }) => format!(
                "device login to {server_url} (the URL is validated by the daemon at login)"
            ),
            Self::Rpc(Rpc::Enroll {
                path,
                exclude_prompts,
            }) => format!(
                "enroll {path}: attach it and enable sync (prompt text {})",
                if *exclude_prompts {
                    "excluded"
                } else {
                    "included, redacted"
                }
            ),
            Self::Check { state } => format!(
                "check that engramd answers on {}",
                state.join(engram_rpc::SOCKET_NAME).display()
            ),
        }
    }
}

/// The plan as `--dry-run` prints it: every action, with each file's content (or
/// `(redacted)`), and nothing changed.
#[must_use]
pub fn render(plan: &Plan, mode: Mode) -> String {
    let mut out = format!(
        "engram install --mode {} (dry run: nothing is changed)\n  binaries:  {}\n  state:     {}\n  service:   {}\n",
        match mode {
            Mode::Local => "local",
            Mode::Client => "client",
        },
        plan.prefix.display(),
        plan.state.display(),
        plan.manager
            .map_or("none (engram starts engramd when needed)", Manager::as_str),
    );
    if plan.actions.is_empty() {
        out.push_str("\nNothing to do: everything is already installed as asked.\n");
        return out;
    }
    out.push('\n');
    for (i, a) in plan.actions.iter().enumerate() {
        out.push_str(&format!("{:>2}. {}\n", i + 1, a.describe()));
        if let Action::WriteFile {
            content, secret, ..
        } = a
        {
            if *secret {
                out.push_str("      | (redacted)\n");
            } else {
                for line in content.lines() {
                    out.push_str("      | ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};

    use engram_rpc::SyncRepoInfo;

    use super::*;

    /// A machine made of maps.
    #[derive(Default)]
    pub struct Fake {
        files: HashMap<PathBuf, (Vec<u8>, u32)>,
        ok: HashSet<Vec<String>>,
        daemon: Option<Option<SyncStatusInfo>>,
        canonical: HashMap<PathBuf, PathBuf>,
        asked: RefCell<Vec<Vec<String>>>,
    }

    impl Fake {
        fn file(&mut self, p: &str, bytes: &[u8], mode: u32) {
            self.files.insert(PathBuf::from(p), (bytes.to_vec(), mode));
        }
        fn ok(&mut self, argv: &[&str]) {
            self.ok.insert(argv.iter().map(|x| s(x)).collect());
        }
    }

    impl Probe for Fake {
        fn read(&self, path: &Path) -> Option<Vec<u8>> {
            self.files.get(path).map(|f| f.0.clone())
        }
        fn mode(&self, path: &Path) -> Option<u32> {
            self.files.get(path).map(|f| f.1)
        }
        fn exists(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }
        fn succeeds(&self, argv: &[String]) -> bool {
            self.asked.borrow_mut().push(argv.to_vec());
            self.ok.contains(argv)
        }
        fn daemon(&self, _state: &Path) -> DaemonState {
            match &self.daemon {
                None => DaemonState::NotRunning,
                Some(s) => DaemonState::Running(s.clone().map(Box::new)),
            }
        }
        fn canonical(&self, path: &Path) -> Option<PathBuf> {
            self.canonical.get(path).cloned()
        }
    }

    const SRC: &str = "/tmp/unpacked";

    fn facts(os: Os, euid: u32, systemd: bool) -> Facts {
        Facts {
            os,
            euid,
            user: if euid == 0 { s("root") } else { s("alice") },
            home: PathBuf::from(if euid == 0 { "/root" } else { "/home/alice" }),
            source_dir: PathBuf::from(SRC),
            default_state: PathBuf::from(if euid == 0 {
                "/root/.local/share/engram"
            } else {
                "/home/alice/.local/share/engram"
            }),
            systemd,
        }
    }

    fn mac() -> Facts {
        let mut f = facts(Os::Macos, 501, false);
        f.home = PathBuf::from("/Users/alice");
        f.default_state = PathBuf::from("/Users/alice/Library/Application Support/engram");
        f
    }

    fn opts(mode: Mode) -> Options {
        Options {
            mode,
            prefix: None,
            state_dir: None,
            service: Some(false),
            server_url: None,
            device_name: None,
            ca_bundle: None,
            enroll: Vec::new(),
            no_prompts: false,
            no_browser: false,
        }
    }

    fn unpacked() -> Fake {
        let mut f = Fake::default();
        f.file("/tmp/unpacked/engram", b"engram-v2", 0o755);
        f.file("/tmp/unpacked/engramd", b"engramd-v2", 0o755);
        f
    }

    fn status(mode: &str, url: Option<&str>, token: &str) -> SyncStatusInfo {
        SyncStatusInfo {
            mode: s(mode),
            server_url: url.map(s),
            identity: Some(s("github:alice")),
            device_name: None,
            device_id: None,
            token_state: s(token),
            sync_thread: s("running"),
            repos: Vec::new(),
            pending: 0,
            oldest_pending_age_secs: None,
            dead_letters: 0,
            dead_letters_recent: 0,
            last_push_at: None,
            last_error: None,
            last_error_class: None,
        }
    }

    fn kinds(p: &Plan) -> Vec<&'static str> {
        p.actions
            .iter()
            .map(|a| match a {
                Action::StopDaemon { .. } => "stop",
                Action::CopyFile { .. } => "copy",
                Action::WriteFile { .. } => "write",
                Action::Run { .. } => "run",
                Action::Rpc(Rpc::EnsureLocal) => "local",
                Action::Rpc(Rpc::Login { .. }) => "login",
                Action::Rpc(Rpc::Enroll { .. }) => "enroll",
                Action::Check { .. } => "check",
            })
            .collect()
    }

    fn runs(p: &Plan) -> Vec<String> {
        p.actions
            .iter()
            .filter_map(|a| match a {
                Action::Run { argv, .. } => Some(argv.join(" ")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_fresh_local_install_copies_both_binaries_behind_a_stop() {
        let p = plan(
            &opts(Mode::Local),
            &facts(Os::Linux, 1000, true),
            &unpacked(),
        )
        .unwrap();
        assert_eq!(p.prefix, PathBuf::from("/home/alice/.local/bin"));
        assert_eq!(kinds(&p), ["stop", "copy", "copy"]);
        assert_eq!(
            p.actions[1],
            Action::CopyFile {
                from: PathBuf::from("/tmp/unpacked/engram"),
                to: PathBuf::from("/home/alice/.local/bin/engram"),
                mode: 0o755,
            }
        );
        // Root installs default to /usr/local/bin.
        let p = plan(&opts(Mode::Local), &facts(Os::Linux, 0, true), &unpacked()).unwrap();
        assert_eq!(p.prefix, PathBuf::from("/usr/local/bin"));
    }

    #[test]
    fn identical_binaries_and_units_mean_no_stop_and_no_start() {
        let f = facts(Os::Linux, 0, true);
        let mut o = opts(Mode::Local);
        o.service = Some(true);
        let mut m = unpacked();
        m.file("/usr/local/bin/engram", b"engram-v2", 0o755);
        m.file("/usr/local/bin/engramd", b"engramd-v2", 0o755);
        m.file(
            "/etc/systemd/system/engramd@.service",
            units::systemd_system_unit(Path::new("/usr/local/bin"))
                .unwrap()
                .as_bytes(),
            0o644,
        );
        m.file(
            "/etc/systemd/system/engramd@root.service.d/engram.conf",
            units::systemd_system_dropin(Path::new("/root/.local/share/engram"))
                .unwrap()
                .as_bytes(),
            0o644,
        );
        m.file(
            "/root/.local/share/engram/service.json",
            b"{\"manager\":\"systemd-system\",\"unit\":\"engramd@root.service\"}\n",
            0o600,
        );
        m.ok(&["systemctl", "is-enabled", "--quiet", "engramd@root.service"]);
        m.ok(&["systemctl", "is-active", "--quiet", "engramd@root.service"]);
        m.daemon = Some(Some(status("local", None, "none")));
        let p = plan(&o, &f, &m).unwrap();
        assert!(p.actions.is_empty(), "{:?}", p.actions);
        assert!(render(&p, Mode::Local).contains("Nothing to do"));
    }

    #[test]
    fn one_changed_binary_stops_the_daemon_before_the_copy_and_starts_it_after() {
        let f = facts(Os::Linux, 0, true);
        let mut o = opts(Mode::Local);
        o.service = Some(true);
        let mut m = unpacked();
        m.file("/usr/local/bin/engram", b"engram-v2", 0o755);
        m.file("/usr/local/bin/engramd", b"engramd-v1", 0o755);
        m.file(
            "/etc/systemd/system/engramd@.service",
            units::systemd_system_unit(Path::new("/usr/local/bin"))
                .unwrap()
                .as_bytes(),
            0o644,
        );
        m.file(
            "/etc/systemd/system/engramd@root.service.d/engram.conf",
            units::systemd_system_dropin(Path::new("/root/.local/share/engram"))
                .unwrap()
                .as_bytes(),
            0o644,
        );
        m.file(
            "/root/.local/share/engram/service.json",
            b"{\"manager\":\"systemd-system\",\"unit\":\"engramd@root.service\"}\n",
            0o600,
        );
        m.ok(&["systemctl", "is-enabled", "--quiet", "engramd@root.service"]);
        m.ok(&["systemctl", "is-active", "--quiet", "engramd@root.service"]);
        m.daemon = Some(Some(status("local", None, "none")));
        let p = plan(&o, &f, &m).unwrap();
        assert_eq!(kinds(&p), ["stop", "copy", "run", "check"]);
        assert_eq!(
            p.actions[0],
            Action::StopDaemon {
                state: PathBuf::from("/root/.local/share/engram"),
                because: vec![PathBuf::from("/usr/local/bin/engramd")],
            }
        );
        // No daemon-reload (no unit changed); the start is asked again when it executes.
        assert_eq!(runs(&p), ["systemctl start engramd@root.service"]);
    }

    #[test]
    fn a_root_systemd_install_writes_the_template_the_drop_in_and_service_json() {
        let mut o = opts(Mode::Local);
        o.service = None; // the default under systemd
        let p = plan(&o, &facts(Os::Linux, 0, true), &unpacked()).unwrap();
        assert_eq!(p.manager, Some(Manager::SystemdSystem));
        assert_eq!(
            kinds(&p),
            [
                "stop", "copy", "copy", "write", "write", "write", "run", "run", "run", "check"
            ]
        );
        let writes: Vec<(String, u32)> = p
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::WriteFile { path, mode, .. } => Some((path.display().to_string(), *mode)),
                _ => None,
            })
            .collect();
        assert_eq!(
            writes,
            [
                (s("/etc/systemd/system/engramd@.service"), 0o644),
                (
                    s("/etc/systemd/system/engramd@root.service.d/engram.conf"),
                    0o644
                ),
                (s("/root/.local/share/engram/service.json"), 0o600),
            ]
        );
        assert_eq!(
            runs(&p),
            [
                "systemctl daemon-reload",
                "systemctl enable engramd@root.service",
                "systemctl start engramd@root.service",
            ]
        );
        let Action::StopDaemon { because, .. } = &p.actions[0] else {
            panic!()
        };
        // service.json is not something the daemon runs from, so it is no reason to stop it.
        assert_eq!(because.len(), 4, "{because:?}");
    }

    #[test]
    fn a_non_root_systemd_install_uses_a_user_unit() {
        let mut o = opts(Mode::Local);
        o.service = Some(true);
        let p = plan(&o, &facts(Os::Linux, 1000, true), &unpacked()).unwrap();
        assert_eq!(p.manager, Some(Manager::SystemdUser));
        assert!(p.actions.iter().any(|a| matches!(a,
            Action::WriteFile { path, content, .. }
                if path == Path::new("/home/alice/.config/systemd/user/engramd.service")
                    && content.contains("Environment=ENGRAM_STATE_DIR=/home/alice/.local/share/engram"))));
        assert_eq!(
            runs(&p),
            [
                "systemctl --user daemon-reload",
                "systemctl --user enable engramd.service",
                "systemctl --user start engramd.service",
            ]
        );
    }

    #[test]
    fn a_mac_service_install_writes_the_plist_and_bootstraps_it() {
        let mut o = opts(Mode::Local);
        o.service = Some(true);
        o.prefix = Some(PathBuf::from("/tmp/s/bin"));
        o.state_dir = Some(PathBuf::from("/tmp/s/state"));
        let p = plan(&o, &mac(), &unpacked()).unwrap();
        assert_eq!(p.manager, Some(Manager::Launchd));
        assert_eq!(
            runs(&p),
            [
                "launchctl enable gui/501/dev.engram.engramd",
                "launchctl bootstrap gui/501 /Users/alice/Library/LaunchAgents/dev.engram.engramd.plist",
                "launchctl kickstart gui/501/dev.engram.engramd",
            ]
        );
        let text = render(&p, Mode::Local);
        assert!(
            text.contains(
                "write /Users/alice/Library/LaunchAgents/dev.engram.engramd.plist (0644)"
            ),
            "{text}"
        );
        assert!(
            text.contains("      | \t\t<string>/tmp/s/bin/engramd</string>"),
            "{text}"
        );
        assert!(
            text.contains("      | {\"manager\":\"launchd\",\"unit\":\"dev.engram.engramd\"}"),
            "{text}"
        );
        // Without a service manager, `--service` is an error, not a silent fallback.
        let e = plan(&o, &facts(Os::Linux, 1000, false), &unpacked()).unwrap_err();
        assert!(e.contains("no service manager found"), "{e}");
    }

    #[test]
    fn local_on_a_client_machine_signs_out_and_a_plain_local_machine_does_not() {
        let mut m = unpacked();
        m.file("/home/alice/.local/bin/engram", b"engram-v2", 0o755);
        m.file("/home/alice/.local/bin/engramd", b"engramd-v2", 0o755);
        m.daemon = Some(Some(status("client", Some("http://127.0.0.1:8480"), "ok")));
        let f = facts(Os::Linux, 1000, true);
        let p = plan(&opts(Mode::Local), &f, &m).unwrap();
        assert_eq!(kinds(&p), ["local"]);

        m.daemon = Some(Some(status("local", None, "none")));
        assert!(plan(&opts(Mode::Local), &f, &m).unwrap().actions.is_empty());

        // Not running: an index means "ask it", no index means it never was a client.
        m.daemon = None;
        assert!(plan(&opts(Mode::Local), &f, &m).unwrap().actions.is_empty());
        m.file("/home/alice/.local/share/engram/engram.db", b"", 0o600);
        assert_eq!(kinds(&plan(&opts(Mode::Local), &f, &m).unwrap()), ["local"]);
    }

    #[test]
    fn client_mode_logs_in_and_enrolls_each_named_repository() {
        let mut m = unpacked();
        m.file("/home/alice/.local/bin/engram", b"engram-v2", 0o755);
        m.file("/home/alice/.local/bin/engramd", b"engramd-v2", 0o755);
        m.canonical
            .insert(PathBuf::from("demo"), PathBuf::from("/home/alice/demo"));
        let mut o = opts(Mode::Client);
        assert!(
            plan(&o, &facts(Os::Linux, 1000, true), &m)
                .unwrap_err()
                .contains("--server-url")
        );
        o.server_url = Some(s("http://127.0.0.1:8480"));
        o.enroll = vec![PathBuf::from("demo"), PathBuf::from("/srv/other")];
        o.no_prompts = true;
        o.no_browser = true;
        let p = plan(&o, &facts(Os::Linux, 1000, true), &m).unwrap();
        assert_eq!(kinds(&p), ["login", "enroll", "enroll"]);
        assert_eq!(
            p.actions[1],
            Action::Rpc(Rpc::Enroll {
                path: s("/home/alice/demo"),
                exclude_prompts: true
            })
        );
        let text = render(&p, Mode::Client);
        assert!(text.contains(
            " 1. device login to http://127.0.0.1:8480 (the URL is validated by the daemon at login)"
        ), "{text}");
        assert!(
            text.contains(
                " 2. enroll /home/alice/demo: attach it and enable sync (prompt text excluded)"
            ),
            "{text}"
        );

        // Already signed in to the same server (normalised) with the repo enrolled: nothing.
        let mut st = status("client", Some("http://127.0.0.1:8480"), "ok");
        for root in ["/home/alice/demo", "/srv/other"] {
            st.repos.push(SyncRepoInfo {
                repo_id: s("r"),
                root: Some(s(root)),
                display_name: s("d"),
                enabled: true,
                prompts: s("exclude"),
                prompts_forced_out: false,
                server_state: s("ok"),
                pending: 0,
                gap_count: 0,
            });
        }
        m.daemon = Some(Some(st.clone()));
        o.server_url = Some(s("HTTP://127.0.0.1:8480/"));
        assert!(
            plan(&o, &facts(Os::Linux, 1000, true), &m)
                .unwrap()
                .actions
                .is_empty()
        );

        // A rejected token logs in again; prompts asked out where they are in are re-enabled.
        st.token_state = s("rejected");
        st.repos[0].prompts = s("include");
        m.daemon = Some(Some(st));
        let p = plan(&o, &facts(Os::Linux, 1000, true), &m).unwrap();
        assert_eq!(kinds(&p), ["login", "enroll"]);
    }

    #[test]
    fn running_from_the_prefix_copies_nothing() {
        let mut m = unpacked();
        m.canonical
            .insert(PathBuf::from("/opt/engram"), PathBuf::from(SRC));
        let mut o = opts(Mode::Local);
        o.prefix = Some(PathBuf::from("/opt/engram"));
        assert!(
            plan(&o, &facts(Os::Linux, 1000, true), &m)
                .unwrap()
                .actions
                .is_empty()
        );
        // And a missing engramd is a plan error naming the file.
        m.files.remove(Path::new("/tmp/unpacked/engramd"));
        let e = plan(&o, &facts(Os::Linux, 1000, true), &m).unwrap_err();
        assert!(e.starts_with("/tmp/unpacked/engramd not found"), "{e}");
    }

    #[test]
    fn a_mode_change_alone_rewrites_the_file_mode() {
        let mut m = unpacked();
        m.file("/home/alice/.local/bin/engram", b"engram-v2", 0o755);
        m.file("/home/alice/.local/bin/engramd", b"engramd-v2", 0o775);
        let p = plan(&opts(Mode::Local), &facts(Os::Linux, 1000, true), &m).unwrap();
        assert_eq!(kinds(&p), ["stop", "copy"]);
    }

    #[test]
    fn the_dry_run_text_lists_every_action_and_redacts_secrets() {
        let p = Plan {
            prefix: PathBuf::from("/b"),
            state: PathBuf::from("/s"),
            manager: None,
            actions: vec![
                Action::StopDaemon {
                    state: PathBuf::from("/s"),
                    because: vec![PathBuf::from("/b/engramd")],
                },
                Action::CopyFile {
                    from: PathBuf::from("/u/engramd"),
                    to: PathBuf::from("/b/engramd"),
                    mode: 0o755,
                },
                Action::WriteFile {
                    path: PathBuf::from("/s/token"),
                    mode: 0o600,
                    content: s("engd_secret"),
                    secret: true,
                },
                Action::Rpc(Rpc::EnsureLocal),
            ],
        };
        let text = render(&p, Mode::Local);
        assert_eq!(
            text,
            "engram install --mode local (dry run: nothing is changed)\n  binaries:  /b\n  state:     /s\n  service:   none (engram starts engramd when needed)\n\n \
             1. stop engramd if running (because /b/engramd changes)\n \
             2. copy /u/engramd -> /b/engramd (0755)\n \
             3. write /s/token (0600)\n      | (redacted)\n \
             4. switch the daemon to local mode if it is a client (engram logout: deletes queued events and the device token)\n"
        );
        assert!(!text.contains("engd_secret"));
    }

    #[test]
    fn urls_compare_in_the_daemons_normal_form() {
        assert_eq!(
            normalise_url("HTTPS://Engram.Example:443/"),
            "https://engram.example"
        );
        assert_eq!(
            normalise_url("http://127.0.0.1:8480"),
            "http://127.0.0.1:8480"
        );
        assert_ne!(normalise_url("http://a:1"), normalise_url("http://a:2"));
    }
}
