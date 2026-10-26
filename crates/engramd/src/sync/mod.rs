//! Client-side sync: the `engram-sync` thread, its payload builder, and the RPC handlers
//! (design §5).
//!
//! # The burst-thread rule
//!
//! Nothing in this module may run on a burst-settling (`engram-watch-*`) thread. The watch
//! thread's only sync-related code is `crate::sync_gate` (two atomic loads and a constant-size
//! upsert inside the event's own transaction), which deliberately lives outside this module.
//! Every public function here calls [`assert_off_watch_thread`] first, and `engram-sync`'s
//! public functions call the same check through the guard `server::run` registers. In debug
//! and test builds the check panics; in a release build it logs once and the caller returns an
//! error. A source test (`tests/sync_boundary.rs`) checks that the capture path never names
//! this module.
//!
//! # Where the network is
//!
//! Only here and in `engram-sync`. Capture, restore, undo and redo never wait on it: the
//! thread polls the outbox, and nothing on a capture path wakes it.

pub(crate) mod acks;
mod blast;
mod build;
pub(crate) mod rpc;
mod thread;
pub(crate) mod timing;
pub(crate) mod toml_gate;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::engine::{Engine, RpcResult, internal};

/// Thread names that belong to the capture path.
const WATCH_THREAD_PREFIX: &str = "engram-watch-";

/// Refuse to run sync code on a burst-settling thread.
///
/// Panics in debug and test builds, so a mistake fails the test suite loudly. A release
/// build logs at `error` once and returns an error, because panicking a user's watch thread
/// would stop capture, which is worse than a sync call that does nothing.
pub fn assert_off_watch_thread() -> RpcResult<()> {
    let current = std::thread::current();
    let Some(name) = current
        .name()
        .filter(|n| n.starts_with(WATCH_THREAD_PREFIX))
    else {
        return Ok(());
    };
    if cfg!(debug_assertions) {
        panic!("sync code called on the burst-settling thread {name}");
    }
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        tracing::error!(
            thread = name,
            "sync code was called on a burst-settling thread; refused"
        );
    }
    Err(internal(
        "sync code refused to run on a burst-settling thread",
    ))
}

/// The guard registered with `engram_sync::set_thread_guard`.
pub fn thread_guard() {
    let _ = assert_off_watch_thread();
}

/// Wake-ups for the sync thread. Only RPC handlers and the thread itself use it.
#[derive(Debug, Default)]
pub(crate) struct Signal {
    flags: Mutex<Flags>,
    cv: Condvar,
}

#[derive(Debug, Default)]
struct Flags {
    stop: bool,
    wake: bool,
    /// Re-read the token and the server settings (a new login).
    reload: bool,
}

impl Signal {
    fn notify(&self, f: impl FnOnce(&mut Flags)) {
        if let Ok(mut g) = self.flags.lock() {
            f(&mut g);
            self.cv.notify_all();
        }
    }

    /// Sleep up to `d`, or until woken or stopped. Returns `(stop, reload)`.
    pub(crate) fn wait(&self, d: Duration) -> (bool, bool) {
        let deadline = Instant::now() + d;
        let Ok(mut g) = self.flags.lock() else {
            return (true, false);
        };
        while !g.stop && !g.wake {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match self.cv.wait_timeout(g, deadline - now) {
                Ok((next, _)) => g = next,
                Err(_) => return (true, false),
            }
        }
        g.wake = false;
        let reload = std::mem::take(&mut g.reload);
        (g.stop, reload)
    }

    pub(crate) fn stopped(&self) -> bool {
        self.flags.lock().map_or(true, |g| g.stop)
    }
}

/// The sync thread's handle and wake-up channel. Field `Engine.sync`.
#[derive(Debug, Default)]
pub struct SyncState {
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    signal: Mutex<Arc<Signal>>,
    paths: Mutex<Option<(PathBuf, PathBuf)>>,
    /// The device login in progress, if any (`SyncLoginStart` → `SyncLoginPoll`).
    pub(crate) login: Mutex<Option<rpc::PendingLogin>>,
}

impl SyncState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Where the state directory and the index are. Set once by `server::run`; without it
    /// (unit tests on an in-memory store) the thread is never started.
    pub fn configure(&self, state_dir: PathBuf, db: PathBuf) -> RpcResult<()> {
        assert_off_watch_thread()?;
        *self.paths.lock().map_err(|_| internal("sync paths lock"))? = Some((state_dir, db));
        Ok(())
    }

    pub(crate) fn paths(&self) -> Option<(PathBuf, PathBuf)> {
        self.paths.lock().ok().and_then(|g| g.clone())
    }

    /// Whether the thread is running (`sync status`'s `sync_thread`).
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.handle
            .lock()
            .map(|h| h.as_ref().is_some_and(|h| !h.is_finished()))
            .unwrap_or(false)
    }

    /// Wake the thread now (a repository was enabled, a login completed).
    pub fn wake(&self, reload: bool) -> RpcResult<()> {
        assert_off_watch_thread()?;
        if let Ok(s) = self.signal.lock() {
            s.notify(|f| {
                f.wake = true;
                f.reload |= reload;
            });
        }
        Ok(())
    }
}

/// Start the thread if the machine is in client mode and it is not running.
pub fn start_if_client(engine: &Arc<Engine>) -> RpcResult<bool> {
    assert_off_watch_thread()?;
    if !engine.sync_gate.is_client() {
        return Ok(false);
    }
    start(engine)
}

/// Start the thread (or wake it, with a reload, if it is running).
pub fn start(engine: &Arc<Engine>) -> RpcResult<bool> {
    assert_off_watch_thread()?;
    let Some((state_dir, db)) = engine.sync.paths() else {
        return Ok(false);
    };
    let mut handle = engine
        .sync
        .handle
        .lock()
        .map_err(|_| internal("sync handle lock"))?;
    if handle.as_ref().is_some_and(|h| !h.is_finished()) {
        drop(handle);
        engine.sync.wake(true)?;
        return Ok(true);
    }
    let signal = Arc::new(Signal::default());
    *engine
        .sync
        .signal
        .lock()
        .map_err(|_| internal("sync signal lock"))? = signal.clone();
    let engine2 = engine.clone();
    let spawned = std::thread::Builder::new()
        .name("engram-sync".into())
        .spawn(move || {
            thread::run(
                engine2,
                signal,
                state_dir,
                db,
                timing::Timing::for_process(),
            )
        })
        .map_err(internal)?;
    *handle = Some(spawned);
    tracing::info!("sync thread started");
    Ok(true)
}

/// Signal the thread to stop and wait up to `timeout` for it. A push in flight finishes or
/// times out on its own; exiting before its ack only means the next run sends a duplicate.
pub fn stop(engine: &Engine, timeout: Duration) -> RpcResult<()> {
    assert_off_watch_thread()?;
    if let Ok(s) = engine.sync.signal.lock() {
        s.notify(|f| f.stop = true);
    }
    let handle = engine
        .sync
        .handle
        .lock()
        .map_err(|_| internal("sync handle lock"))?
        .take();
    if let Some(h) = handle {
        let deadline = Instant::now() + timeout;
        while !h.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if h.is_finished() {
            let _ = h.join();
        } else {
            tracing::info!("sync thread still finishing a push; not waiting for it");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_assertion_passes_off_the_watch_thread() {
        assert!(assert_off_watch_thread().is_ok());
        let ok = std::thread::Builder::new()
            .name("engram-sync".into())
            .spawn(|| assert_off_watch_thread().is_ok())
            .unwrap()
            .join()
            .unwrap();
        assert!(ok);
    }

    #[test]
    fn the_assertion_panics_on_a_watch_thread_in_debug_builds() {
        let joined = std::thread::Builder::new()
            .name("engram-watch-x".into())
            .spawn(|| {
                let _ = assert_off_watch_thread();
            })
            .unwrap()
            .join();
        assert!(
            joined.is_err(),
            "a debug build must panic on an engram-watch-* thread"
        );
        let guarded = std::thread::Builder::new()
            .name("engram-watch-01J".into())
            .spawn(thread_guard)
            .unwrap()
            .join();
        assert!(guarded.is_err(), "the registered guard panics there too");
    }

    #[test]
    fn a_wait_returns_early_when_woken_or_stopped() {
        let s = Arc::new(Signal::default());
        let t = Instant::now();
        let s2 = s.clone();
        let h = std::thread::spawn(move || s2.wait(Duration::from_secs(30)));
        std::thread::sleep(Duration::from_millis(50));
        s.notify(|f| {
            f.wake = true;
            f.reload = true;
        });
        assert_eq!(h.join().unwrap(), (false, true));
        s.notify(|f| f.stop = true);
        assert_eq!(s.wait(Duration::from_secs(30)), (true, false));
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(s.stopped());
    }
}
