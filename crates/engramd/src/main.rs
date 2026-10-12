//! The Engram daemon.
//!
//! Owns the single writer connection to the index, the `refs/engram/*` namespace, and one watch
//! thread per attached worktree. Clients speak newline-delimited JSON over a Unix socket.
//!
//! # Single instance, enforced by `flock` — and continuously re-checked
//!
//! Exactly one daemon per machine, because exactly one process may write the index. The guard is
//! an advisory lock on a sibling lockfile, not a check for the socket's existence: a socket file
//! left behind by a killed process is indistinguishable from a live one by looking, and "is the
//! daemon running" answered wrongly means either two writers or a tool that refuses to start.
//!
//! Acquiring the lock is not sufficient on its own. `flock` binds to an inode, so deleting the
//! lock file leaves the holder locking an unlinked inode while the next daemon locks a fresh file
//! at the same path — two processes, each certain it is the only writer. [`lifecycle::Sentinel`]
//! therefore re-checks ownership of both the lock and the socket on an interval and exits if
//! either has been replaced. See that module for why identity, not existence, is the thing to
//! check.

#![forbid(unsafe_code)]

mod adapters;
mod engine;
mod http;
mod imports;
mod lifecycle;
mod repo;
mod server;

use std::path::PathBuf;
use std::process::ExitCode;

use engram_store::Store;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ENGRAM_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        // stderr, never stdout: a parent process may be reading stdout, and the CLI spawns us.
        .with_writer(std::io::stderr)
        .init();

    let paths = match Paths::resolve() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("engramd: {e}");
            return ExitCode::FAILURE;
        }
    };

    let socket_display = paths.socket.display().to_string();
    if !engram_rpc::socket_path_fits(&socket_display) {
        eprintln!(
            "engramd: socket path is {} bytes, over the {} byte sockaddr_un limit: {socket_display}",
            socket_display.len(),
            engram_rpc::MAX_SOCKET_PATH_LEN,
        );
        return ExitCode::FAILURE;
    }

    let store = match Store::open_writer(&paths.db) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("engramd: cannot open index: {e}");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(db = %paths.db.display(), "index ready");

    match server::run(store, &paths.socket, &paths.lock, &paths.root) {
        Ok(()) => ExitCode::SUCCESS,
        Err(server::ServeError::AlreadyRunning) => {
            // Not a failure: the CLI races to spawn us, and losing that race is the normal
            // outcome when several commands start at once.
            tracing::info!("another daemon already holds the lock; exiting");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("engramd: {e}");
            ExitCode::FAILURE
        }
    }
}

struct Paths {
    root: PathBuf,
    db: PathBuf,
    socket: PathBuf,
    lock: PathBuf,
}

impl Paths {
    fn resolve() -> Result<Self, String> {
        // Empty qualifier and organisation on purpose. The reverse-DNS form the `directories`
        // crate would otherwise build on macOS ("dev.engram.engram") costs 11 bytes of a
        // 104-byte sockaddr_un budget for no benefit, and users with long account names are the
        // ones who would pay.
        let root = match std::env::var_os("ENGRAM_STATE_DIR") {
            // Honoured so tests can run a daemon without touching the developer's real state.
            Some(dir) => PathBuf::from(dir),
            None => directories::ProjectDirs::from("", "", "engram")
                .ok_or("cannot determine a state directory for this platform")?
                .data_local_dir()
                .to_path_buf(),
        };
        std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
        Ok(Self {
            db: root.join("engram.db"),
            socket: root.join(engram_rpc::SOCKET_NAME),
            lock: root.join(engram_rpc::LOCK_NAME),
            root,
        })
    }
}
