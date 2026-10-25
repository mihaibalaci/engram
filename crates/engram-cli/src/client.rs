//! Connecting to the daemon, starting it if it is not there.
//!
//! Every command auto-starts the daemon. A tool that says "run `engramd` first" has added a
//! step for no reason — the user asked for a restore point, not for process management.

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

    #[error("could not start the engram daemon: {0}")]
    Spawn(String),

    #[error("{0}")]
    Config(String),
}

impl Client {
    /// Connect, spawning the daemon if needed.
    pub fn connect() -> Result<Self, ClientError> {
        let socket = socket_path()?;

        if let Ok(conn) = Connection::connect(&socket) {
            return Ok(Self { conn, next_id: 1 });
        }

        spawn_daemon()?;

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
            log_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "the daemon log".into())
        )))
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

pub fn socket_path() -> Result<PathBuf, ClientError> {
    Ok(state_dir()?.join(engram_rpc::SOCKET_NAME))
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
fn spawn_daemon() -> Result<(), ClientError> {
    let exe = daemon_binary()?;
    let state = state_dir()?;
    // First, before anything is created in it: a refused directory gets nothing, not even a log,
    // and the message is the one the daemon would print (design §2.2).
    let outcome = private_fs::ensure_state_dir(&state).map_err(ClientError::Spawn)?;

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

    std::process::Command::new(&exe)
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

/// Where the daemon's log lives, for error messages that need to point at it.
pub fn log_path() -> Result<PathBuf, ClientError> {
    Ok(state_dir()?.join("engramd.log"))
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
