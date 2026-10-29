//! Socket server: single-instance guard, accept loop, request handling.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use engram_rpc::{Connection, Envelope, Outcome, Reply, TransportError};
use engram_store::Store;

use crate::engine::Engine;
use crate::lifecycle::{self, Sentinel, StopReason};
use crate::{http, peer, private_fs};

/// UI port, or 0 to let the OS pick a free one.
fn ui_port() -> u16 {
    std::env::var("ENGRAM_UI_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("another engram daemon is already running")]
    AlreadyRunning,

    #[error("bind {path}: {source}")]
    Bind {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

pub fn run(store: Store, socket: &Path, lock: &Path, state_dir: &Path) -> Result<(), ServeError> {
    // First, so a service manager's stop that arrives while the index is still opening is not
    // lost. The handler only sets a flag; the accept loop below notices it and leaves through the
    // same shutdown path as `engram stop`, which joins the watch threads so no burst is cut off
    // half-written (design §2.3).
    let term = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(signal, term.clone())?;
    }
    // Every public function of `engram-sync` runs this first, so no HTTP or payload code can
    // run on a burst-settling thread (design §5.1). Registered before any thread exists.
    engram_sync::set_thread_guard(crate::sync::thread_guard);

    // Held for the whole function: dropping it releases the lock, so this binding is what makes
    // "one daemon per machine" true for the duration.
    let _instance = SingleInstance::acquire(lock)?;

    // The lock is ours, so any socket file here is a leftover from a dead process and safe to
    // remove. Doing this without the lock would be how two daemons end up fighting.
    if socket.exists() {
        std::fs::remove_file(socket)?;
    }
    let listener = UnixListener::bind(socket).map_err(|source| ServeError::Bind {
        path: socket.display().to_string(),
        source,
    })?;
    // Owner-only right after bind. The 0700 state directory is what closes the window between
    // the two calls, and the peer check in the accept loop is the wall behind both.
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;

    let db_path = store.path().to_path_buf();
    let engine = Engine::new(store);
    report_unresolved_restores(&engine);
    if let Err(e) = engine.sync.configure(state_dir.to_path_buf(), db_path) {
        tracing::warn!(error = %e.message, "sync unavailable");
    }

    // The web UI, on loopback with a fresh token per start. Failing to start it is a warning, not a
    // fatal error: the CLI and MCP paths are the product, and a port conflict must not stop them.
    match http::issue_token(state_dir)
        .and_then(|token| http::start(engine.clone(), token, ui_port()).map(|addr| (addr, ())))
    {
        Ok((addr, ())) => {
            private_fs::write_private(&state_dir.join("ui.addr"), addr.to_string().as_bytes()).ok();
            tracing::info!(%addr, "web ui listening on loopback");
        }
        Err(e) => tracing::warn!(%e, "web ui unavailable"),
    }

    // A run whose supervisor died while no daemon was listening is found here, not on the next
    // `engram run`. Best effort, on the main thread, before the accept loop.
    if let Err(e) = engine.reconcile_stale_runs(None) {
        tracing::warn!(error = %e.message, "could not reconcile stale runs at start");
    }
    // Re-attach what was being watched before this start, on its own thread so the socket is
    // already answering while a large repository takes its boundary snapshot (R-FX-1.2).
    let reattach = {
        let engine = engine.clone();
        std::thread::Builder::new()
            .name("engram-reattach".into())
            .spawn(move || engine.reattach_all())
            .map_err(ServeError::Io)?
    };

    // Client mode only. In local mode no sync thread exists and no outbound socket is ever
    // opened (R-MODE-2).
    match crate::sync::start_if_client(&engine) {
        Ok(true) => {}
        Ok(false) => tracing::debug!("local mode: no sync thread"),
        Err(e) => tracing::warn!(error = %e.message, "could not start the sync thread"),
    }

    // Recorded straight after binding and locking, so the sentinel knows which inodes are ours.
    let mut sentinel = Sentinel::new(socket, lock);
    tracing::info!(
        socket = %socket.display(),
        idle_timeout_secs = lifecycle::idle_timeout().map_or(0, |d| d.as_secs()),
        "listening"
    );

    // Non-blocking accept with a poll, so the shutdown flag is noticed promptly. A blocking
    // accept ignores the flag until the *next* connection arrives, which meant `engram stop`
    // returned successfully while the daemon stayed alive indefinitely — four orphaned daemons
    // in one test run.
    listener.set_nonblocking(true)?;
    let mut connections: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut reason = StopReason::Requested;

    let own_euid = peer::own_euid();

    while !engine.shutdown.load(Ordering::SeqCst) && !term.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                // Before a byte is read and before a thread exists for it (R-FX-2.5). Dropping
                // the stream closes it with no reply: another user learns nothing from us.
                if let peer::PeerDecision::Reject { uid, pid, reason } =
                    peer::decide(own_euid, peer::peer_cred(&stream))
                {
                    tracing::warn!(
                        peer_uid = ?uid,
                        peer_pid = ?pid,
                        reason,
                        "refused a socket connection from another user"
                    );
                    drop(stream);
                    continue;
                }
                // Blocking again for the connection itself: a request handler should wait on its
                // peer, and only the accept loop needs to stay responsive to shutdown.
                stream.set_nonblocking(false)?;
                sentinel.touch();
                let engine = engine.clone();
                // One thread per connection. Connections are short-lived and few — a CLI
                // invocation, an editor, an MCP bridge — so a pool would be machinery without a
                // problem to solve.
                connections.push(
                    std::thread::Builder::new()
                        .name("engram-conn".into())
                        .spawn(move || serve_connection(engine, stream))
                        .map_err(ServeError::Io)?,
                );
                connections.retain(|h| !h.is_finished());
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(stop) = sentinel.poll(engine.attached_count()) {
                    reason = stop;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => tracing::warn!(%e, "accept failed"),
        }
    }

    if term.load(Ordering::SeqCst) {
        reason = StopReason::Signal;
    }

    match reason {
        StopReason::Requested | StopReason::Signal | StopReason::Idle => {
            tracing::info!(reason = reason.as_str(), "shutting down");
        }
        // Not routine: something removed a file this process depends on, and anyone debugging a
        // vanished daemon needs to find out why from the log.
        StopReason::SocketLost | StopReason::LockLost => {
            tracing::warn!(
                reason = reason.as_str(),
                "exiting: this daemon no longer owns its {}. Another daemon may have taken over.",
                if reason == StopReason::LockLost {
                    "lock"
                } else {
                    "socket"
                }
            );
        }
    }

    // Every way out sets the flag, so the re-attach thread stops before its next repository, and
    // is joined before the watchers are: a watcher it started after `shutdown_watchers` had run
    // would be left capturing while the process exits under it. Bounded by one repository's
    // boundary snapshot.
    engine.shutdown.store(true, Ordering::SeqCst);
    let _ = reattach.join();
    // At most 3 s: a push in flight finishes or times out by itself, and an exit before its
    // ack only means the next start sends a duplicate.
    let _ = crate::sync::stop(&engine, std::time::Duration::from_secs(3));
    engine.shutdown_watchers();
    if reason.may_remove_socket() {
        let _ = std::fs::remove_file(socket);
    }
    Ok(())
}

fn serve_connection(engine: Arc<Engine>, stream: UnixStream) {
    let mut conn = match Connection::from_stream(stream) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(%e, "connection setup failed");
            return;
        }
    };

    loop {
        let envelope: Envelope = match conn.recv() {
            Ok(e) => e,
            Err(TransportError::Closed) => return,
            Err(e) => {
                tracing::debug!(%e, "connection ended");
                return;
            }
        };

        let method = envelope.call.method();
        let mutating = envelope.call.is_mutating();
        let started = std::time::Instant::now();

        let outcome = match engine.dispatch(envelope.call) {
            Ok(response) => Outcome::ok(response),
            Err(e) => {
                tracing::warn!(method, error = %e.message, "request failed");
                Outcome::Err(e)
            }
        };

        if mutating {
            // Mutations are logged at info regardless of outcome: "what did this tool do to my
            // working tree" has to be answerable from the log as well as the journal.
            tracing::info!(method, ms = started.elapsed().as_millis(), "mutating call");
        } else {
            tracing::debug!(method, ms = started.elapsed().as_millis(), "call");
        }

        let reply = Reply {
            id: envelope.id,
            outcome,
        };
        if let Err(e) = conn.send(&reply) {
            tracing::debug!(%e, "could not send reply");
            return;
        }
    }
}

/// Surface restores that stopped part-way, on every start.
///
/// A restore left in `planned`, `applying` or `failed` means some working tree is half-rewritten.
/// The daemon deliberately does not resolve it: choosing forward or back is a data-affecting
/// decision that belongs to the user, and guessing would be exactly the kind of surprise the
/// safety contract rules out.
fn report_unresolved_restores(engine: &Arc<Engine>) {
    let result = engine.with_store(|s| {
        let mut stmt = s
            .conn()
            .prepare("SELECT DISTINCT repo_id FROM restore WHERE state IN ('planned','applying','failed')")
            .map_err(crate::engine::internal)?;
        let repos = stmt
            .query_map([], |r| r.get::<_, engram_core::RepoId>(0))
            .map_err(crate::engine::internal)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(crate::engine::internal)?;
        Ok(repos)
    });

    match result {
        Ok(repos) if !repos.is_empty() => {
            for repo in repos {
                tracing::warn!(
                    %repo,
                    "a restore stopped part-way; that working tree may be half-rewritten. \
                     Run `engram doctor` and then `engram undo` or re-run the restore."
                );
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e.message, "could not check for interrupted restores"),
    }
}

/// `flock`-based single-instance guard.
struct SingleInstance {
    file: std::fs::File,
}

impl SingleInstance {
    fn acquire(path: &Path) -> Result<Self, ServeError> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        // The mode above applies only to a new file; this covers one an earlier build left 0644.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;

        // try_lock is non-blocking: losing the race means another daemon is live, which is a
        // normal outcome when several CLI invocations start at once, not an error.
        match file.try_lock() {
            Ok(()) => {}
            Err(_) => return Err(ServeError::AlreadyRunning),
        }

        let mut f = &file;
        let _ = f.set_len(0);
        let _ = writeln!(f, "{} {}", std::process::id(), env!("CARGO_PKG_VERSION"));
        let _ = f.flush();
        Ok(Self { file })
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
