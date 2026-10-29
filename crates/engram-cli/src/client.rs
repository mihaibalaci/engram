//! Connecting to the daemon, starting it if it is not there.
//!
//! Every command auto-starts the daemon. A tool that says "run `engramd` first" has added a
//! step for no reason — the user asked for a restore point, not for process management.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use engram_rpc::{Call, Connection, Envelope, Outcome, Reply, Response, RpcError};

use crate::private_fs;

pub struct Client {
    conn: Connection,
    next_id: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{0}")]
    Transport(#[from] engram_rpc::TransportError),

    #[error("{}", .0.message)]
    Rpc(RpcError),

    /// A new call (`engram run`, `engram rewind`) got a closed connection. A daemon that does not
    /// know the call drops the connection instead of answering it.
    #[error(
        "the running daemon closed the connection on a call that is new in this `engram`. It is \
         probably older than this `engram` (or it stopped): run `engram stop` and retry."
    )]
    OlderDaemon,

    #[error("could not start the engram daemon: {0}")]
    Spawn(String),

    #[error("{0}")]
    Config(String),
}

impl Client {
    /// Connect, starting the daemon if needed.
    ///
    /// Started the way this machine runs it: through the service manager when the installer set
    /// one up (`<state>/service.json`), forked from here otherwise. A forked daemon on a service
    /// machine would run outside the unit, with this shell's environment instead of the unit's,
    /// so it could idle out or point at the wrong state directory (R-FX-3.2, design §2.3).
    pub fn connect() -> Result<Self, ClientError> {
        Self::connect_in(&state_dir()?, &daemon_binary()?)
    }

    /// [`Client::connect`] for an explicit state directory, forking `daemon` if nothing is
    /// listening and no service is set up.
    ///
    /// The installer uses it: its `--state-dir` and the `engramd` it just installed are what a
    /// started daemon must use, not this process's environment or the unpacked copy it runs from.
    pub fn connect_in(state: &Path, daemon: &Path) -> Result<Self, ClientError> {
        let socket = state.join(engram_rpc::SOCKET_NAME);

        if let Ok(conn) = Connection::connect(&socket) {
            return Ok(Self { conn, next_id: 1 });
        }

        let plan = start_plan(state)?;
        match &plan {
            StartPlan::Spawn => spawn_daemon(state, daemon)?,
            StartPlan::Service(service) => service.start()?,
        }

        // Poll rather than sleep-and-hope: the daemon has to open the index and bind before it
        // can answer, and how long that takes depends on the machine.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut last = None;
        while Instant::now() < deadline {
            match Connection::connect(&socket) {
                Ok(conn) => return Ok(Self { conn, next_id: 1 }),
                Err(e) => last = Some(e),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(ClientError::Spawn(format!(
            "daemon did not start listening on {} within 10s{}. See {} for why.",
            socket.display(),
            last.map(|e| format!(" ({e})")).unwrap_or_default(),
            plan.log_hint(state)
        )))
    }

    /// Connect to a daemon that is already running, never starting one.
    ///
    /// `Ok(None)` when nothing is listening. For `engram stop`, which is also a service unit's
    /// `ExecStop`: a stop that started a daemon to stop it would, on a dead unit, leave a second
    /// daemon running outside the service manager.
    pub fn connect_existing() -> Result<Option<Self>, ClientError> {
        Self::connect_existing_in(&state_dir()?)
    }

    /// [`Client::connect_existing`] for an explicit state directory.
    pub fn connect_existing_in(state: &Path) -> Result<Option<Self>, ClientError> {
        let socket = state.join(engram_rpc::SOCKET_NAME);
        match Connection::connect(&socket) {
            Ok(conn) => Ok(Some(Self { conn, next_id: 1 })),
            // No socket, or a socket file left by a daemon that died: either way nobody is there.
            Err(engram_rpc::TransportError::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Replace the read timeout for later calls (the default is 300 s).
    ///
    /// For a caller that must not wait that long: the supervisor closing a run after its child
    /// has already exited.
    pub fn set_read_timeout(&mut self, timeout: Duration) -> Result<(), ClientError> {
        self.conn.set_read_timeout(timeout)?;
        Ok(())
    }

    /// [`Client::call`] for a call that older daemons do not know.
    ///
    /// A daemon built before the call existed cannot parse it and closes the connection without
    /// a reply, which the plain `call` reports as "connection closed by peer". Here that becomes
    /// [`ClientError::OlderDaemon`], which says what to do about it.
    pub fn call_new(&mut self, call: Call) -> Result<Response, ClientError> {
        match self.call(call) {
            Err(ClientError::Transport(engram_rpc::TransportError::Closed)) => {
                Err(ClientError::OlderDaemon)
            }
            other => other,
        }
    }

    pub fn call(&mut self, call: Call) -> Result<Response, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        self.conn.send(&Envelope { id, call })?;
        let reply: Reply = self.conn.recv()?;
        match reply.outcome {
            Outcome::Ok(r) => Ok(*r),
            Outcome::Err(e) => Err(ClientError::Rpc(e)),
        }
    }
}

pub fn state_dir() -> Result<PathBuf, ClientError> {
    match std::env::var_os("ENGRAM_STATE_DIR") {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(directories::ProjectDirs::from("", "", "engram")
            .ok_or_else(|| {
                ClientError::Config("cannot determine a state directory for this platform".into())
            })?
            .data_local_dir()
            .to_path_buf()),
    }
}

/// Start the daemon detached, so it outlives this command.
///
/// # Why stderr goes to a file and never to ours
///
/// The daemon must not inherit any of this process's standard streams. An inherited pipe stays
/// open for the daemon's whole life, so any parent collecting our output — a test harness, a
/// shell substitution, an editor running `engram --json` — waits forever for EOF on a pipe a
/// long-lived background process is holding. That is not a hypothetical: it hung the acceptance
/// suite and left four orphaned daemons behind.
///
/// Discarding the output instead would make a failed launch undiagnosable, so it goes to a log
/// file in the state directory, which is both safe and somewhere a user can be pointed at.
fn spawn_daemon(state: &Path, exe: &Path) -> Result<(), ClientError> {
    // First, before anything is created in it: a refused directory gets nothing, not even a log,
    // and the message is the one the daemon would print (design §2.2).
    let outcome = private_fs::ensure_state_dir(state).map_err(ClientError::Spawn)?;

    let log_path = state.join("engramd.log");
    let mut log = private_fs::open_private_append(&log_path)
        .map_err(|e| ClientError::Spawn(format!("{}: {e}", log_path.display())))?;
    // The daemon logs this when it tightens the directory itself; here the CLI got there first,
    // so it leaves the same line where the daemon's would have gone.
    if let private_fs::StateDir::Tightened { from } = outcome {
        use std::io::Write;
        let _ = writeln!(
            log,
            "engram: tightened state directory permissions from {from:04o} to 0700: {}",
            state.display()
        );
    }

    // `process_group` is std and safe. Its own group keeps a `^C` or `^Z` aimed at a long-lived
    // `engram run` in this terminal from shutting down or stopping the daemon, which handles
    // SIGINT as a stop request and would take every other client with it (design §4.9).
    std::process::Command::new(exe)
        .process_group(0)
        // Passed explicitly so a test harness pointing at a scratch state directory is honoured.
        .env("ENGRAM_STATE_DIR", state.as_os_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(log))
        .spawn()
        .map_err(|e| ClientError::Spawn(format!("{}: {e}", exe.display())))?;
    Ok(())
}

/// The web UI's URL, including this daemon's token.
///
/// Both the address and the token are written by the daemon at startup, so the CLI never has to
/// guess a port or hold a secret of its own.
pub fn ui_url() -> Result<String, ClientError> {
    let dir = state_dir()?;
    let addr = std::fs::read_to_string(dir.join("ui.addr")).map_err(|_| {
        ClientError::Config("the daemon has not started its web UI. Check the daemon log.".into())
    })?;
    let token = std::fs::read_to_string(dir.join("ui.token"))
        .map_err(|_| ClientError::Config("no UI token found; restart the daemon.".into()))?;
    Ok(format!("http://{}/?token={}", addr.trim(), token.trim()))
}

/// Written by the installer when it sets `engramd` up as a service: `{"manager": …, "unit": …}`.
pub const SERVICE_FILE: &str = "service.json";

/// How a missing daemon gets started on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartPlan {
    /// No `service.json`: fork `engramd` from here, as every install before the installer did.
    Spawn,
    /// Ask the service manager, and never fork.
    Service(ServiceStart),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    SystemdSystem,
    SystemdUser,
    Launchd,
}

/// A service manager's start command for the daemon's unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStart {
    pub manager: Manager,
    pub unit: String,
    pub argv: Vec<String>,
}

/// Decide how to start the daemon for `state`, from `<state>/service.json` if there is one.
pub fn start_plan(state: &Path) -> Result<StartPlan, ClientError> {
    use std::os::unix::fs::MetadataExt;
    let path = state.join(SERVICE_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(StartPlan::Spawn),
        Err(e) => return Err(ClientError::Config(format!("{}: {e}", path.display()))),
    };
    // launchd addresses a user's agents by uid, and the agent belongs to whoever owns the state
    // directory, which under `sudo` is not necessarily who is running this.
    let owner = std::fs::metadata(state)
        .map_err(|e| ClientError::Config(format!("{}: {e}", state.display())))?
        .uid();
    parse_service(&text, owner)
        .map(StartPlan::Service)
        .map_err(|e| ClientError::Config(format!("{}: {e}", path.display())))
}

/// Parse `service.json`. Pure, so every manager's command is tested without running one.
pub fn parse_service(text: &str, state_owner_uid: u32) -> Result<ServiceStart, String> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("not valid JSON: {e}"))?;
    let field = |name: &str| {
        v.get(name)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("no \"{name}\" string"))
    };
    service_start_command(field("manager")?, field("unit")?, state_owner_uid)
}

/// The start command for `unit` under `manager`.
///
/// The unit name becomes an argument (no shell is involved), and is held to the characters unit
/// and launchd label names use, with no leading `-`, so a hand-edited file cannot turn it into an
/// option.
pub fn service_start_command(manager: &str, unit: &str, uid: u32) -> Result<ServiceStart, String> {
    let valid = !unit.is_empty()
        && !unit.starts_with('-')
        && unit
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '_' | '-'));
    if !valid {
        return Err(format!("{unit:?} is not a service unit name"));
    }
    let (manager, argv) = match manager {
        "systemd-system" => (Manager::SystemdSystem, vec!["systemctl", "start", unit]),
        "systemd-user" => (
            Manager::SystemdUser,
            vec!["systemctl", "--user", "start", unit],
        ),
        "launchd" => {
            let target = format!("gui/{uid}/{unit}");
            return Ok(ServiceStart {
                manager: Manager::Launchd,
                unit: unit.to_owned(),
                argv: vec!["launchctl".into(), "kickstart".into(), target],
            });
        }
        other => {
            return Err(format!(
                "unknown service manager {other:?}: expected systemd-system, systemd-user or launchd"
            ));
        }
    };
    Ok(ServiceStart {
        manager,
        unit: unit.to_owned(),
        argv: argv.into_iter().map(str::to_owned).collect(),
    })
}

impl ServiceStart {
    #[must_use]
    pub fn command_line(&self) -> String {
        self.argv.join(" ")
    }

    fn start(&self) -> Result<(), ClientError> {
        let cmd = self.command_line();
        let out = std::process::Command::new(&self.argv[0])
            .args(&self.argv[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => Err(ClientError::Spawn(format!(
                "the engram service {} did not start: `{cmd}` failed ({}){}. Start it by hand \
                 with `{cmd}`.",
                self.unit,
                o.status,
                String::from_utf8_lossy(&o.stderr)
                    .lines()
                    .next()
                    .map(|l| format!(": {l}"))
                    .unwrap_or_default(),
            ))),
            Err(e) => Err(ClientError::Spawn(format!(
                "could not run `{cmd}` to start the engram service {}: {e}. Start it by hand \
                 with `{cmd}`.",
                self.unit
            ))),
        }
    }
}

impl StartPlan {
    /// Where to look when the daemon did not come up. Under systemd its stderr goes to the
    /// journal, not to a file in the state directory.
    fn log_hint(&self, state: &Path) -> String {
        let file = || state.join("engramd.log").display().to_string();
        match self {
            Self::Spawn => file(),
            Self::Service(s) => match s.manager {
                Manager::SystemdSystem => format!("`journalctl -u {}`", s.unit),
                Manager::SystemdUser => format!("`journalctl --user -u {}`", s.unit),
                Manager::Launchd => file(),
            },
        }
    }
}

/// Locate `engramd`.
///
/// Next to this binary first, which is what makes `cargo run` and an unpacked release both work
/// without configuration, then `PATH`.
fn daemon_binary() -> Result<PathBuf, ClientError> {
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        let sibling = dir.join("engramd");
        if sibling.is_file() {
            return Ok(sibling);
        }
    }
    Ok(PathBuf::from("engramd"))
}

use std::path::Path;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_service_json_the_daemon_is_spawned_as_today() {
        let state = tempfile::tempdir().unwrap();
        assert_eq!(start_plan(state.path()).unwrap(), StartPlan::Spawn);
    }

    #[test]
    fn a_system_unit_is_started_with_systemctl() {
        let s = parse_service(
            r#"{"manager":"systemd-system","unit":"engramd@root.service"}"#,
            0,
        )
        .unwrap();
        assert_eq!(s.manager, Manager::SystemdSystem);
        assert_eq!(s.argv, ["systemctl", "start", "engramd@root.service"]);
        assert_eq!(
            StartPlan::Service(s).log_hint(Path::new("/s")),
            "`journalctl -u engramd@root.service`"
        );
    }

    #[test]
    fn a_user_unit_is_started_with_systemctl_user() {
        let s = parse_service(
            r#"{"manager":"systemd-user","unit":"engramd.service"}"#,
            1000,
        )
        .unwrap();
        assert_eq!(s.argv, ["systemctl", "--user", "start", "engramd.service"]);
        assert_eq!(
            StartPlan::Service(s).log_hint(Path::new("/s")),
            "`journalctl --user -u engramd.service`"
        );
    }

    #[test]
    fn a_launch_agent_is_kickstarted_in_the_state_owners_gui_domain() {
        let s = parse_service(r#"{"manager":"launchd","unit":"dev.engram.engramd"}"#, 501).unwrap();
        assert_eq!(s.manager, Manager::Launchd);
        assert_eq!(
            s.argv,
            ["launchctl", "kickstart", "gui/501/dev.engram.engramd"]
        );
        // launchd's StandardErrorPath is the log file in the state directory.
        assert_eq!(
            StartPlan::Service(s).log_hint(Path::new("/s")),
            "/s/engramd.log"
        );
    }

    #[test]
    fn the_uid_comes_from_the_state_directory_owner() {
        use std::os::unix::fs::MetadataExt;
        let state = tempfile::tempdir().unwrap();
        std::fs::write(
            state.path().join(SERVICE_FILE),
            r#"{"manager":"launchd","unit":"dev.engram.engramd"}"#,
        )
        .unwrap();
        let owner = std::fs::metadata(state.path()).unwrap().uid();
        match start_plan(state.path()).unwrap() {
            StartPlan::Service(s) => {
                assert_eq!(s.argv[2], format!("gui/{owner}/dev.engram.engramd"));
            }
            StartPlan::Spawn => panic!("service.json must stop the fork"),
        }
    }

    #[test]
    fn a_malformed_or_unknown_service_file_is_an_error_not_a_fork() {
        // Falling back to a fork would be exactly the second, unmanaged daemon this prevents.
        assert!(parse_service("not json", 0).is_err());
        assert!(parse_service(r#"{"manager":"launchd"}"#, 0).is_err());
        let e = parse_service(r#"{"manager":"runit","unit":"engramd"}"#, 0).unwrap_err();
        assert!(e.contains("unknown service manager"), "{e}");
        for unit in ["", "--now", "a b", "a;b", "../x"] {
            let text = format!(r#"{{"manager":"systemd-system","unit":{unit:?}}}"#);
            assert!(parse_service(&text, 0).is_err(), "{unit:?} must be refused");
        }

        let state = tempfile::tempdir().unwrap();
        std::fs::write(state.path().join(SERVICE_FILE), "{").unwrap();
        assert!(matches!(
            start_plan(state.path()),
            Err(ClientError::Config(m)) if m.contains(SERVICE_FILE)
        ));
    }
}
