//! Per-worktree watch state and its thread.
//!
//! One thread per attached worktree, owning that worktree's burst machine and stat cache. The
//! thread does all the expensive work — hashing, tree building — with the store lock released,
//! and takes the lock only to record rows.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use engram_core::{IntentId, Micros, SnapshotId, SnapshotKind};
use engram_git::{MemoryCache, Worktree};
use engram_watch::policy::Policy;
use engram_watch::watcher::{WatchEvent, Watcher};
use engram_watch::{Action, BurstConfig, BurstMachine, Outcome, Signal};

use crate::engine::{Engine, RpcResult, internal};

/// Everything the daemon holds for one attached worktree.
pub struct Watched {
    pub repo_id: engram_core::RepoId,
    pub root: PathBuf,
    pub git_dir: PathBuf,
    pub cache: Mutex<MemoryCache>,
    policy: Policy,
    /// Tree of the most recent snapshot, and the base for the next incremental capture.
    last_tree: Mutex<Option<gix::ObjectId>>,
    /// The declared intent bursts are attributed to, if any.
    open_intent: Mutex<Option<IntentId>>,
    running: AtomicBool,
    /// Set while a restore is rewriting files, so the watcher ignores its own effects.
    suspended: AtomicBool,
    needs_rescan: AtomicBool,
    stop: AtomicBool,
}

impl Watched {
    pub fn new(
        repo_id: engram_core::RepoId,
        root: PathBuf,
        git_dir: PathBuf,
        policy: Policy,
    ) -> Self {
        Self {
            repo_id,
            root,
            git_dir,
            cache: Mutex::new(MemoryCache::new()),
            policy,
            last_tree: Mutex::new(None),
            open_intent: Mutex::new(None),
            running: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
            needs_rescan: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        }
    }

    pub fn open_worktree(&self) -> RpcResult<Worktree> {
        Worktree::open(&self.root).map_err(internal)
    }

    #[must_use]
    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    pub fn set_last_tree(&self, tree: gix::ObjectId) {
        if let Ok(mut g) = self.last_tree.lock() {
            *g = Some(tree);
        }
    }

    /// Base tree for the next incremental capture.
    ///
    /// Recorded but not yet consumed: the daemon currently takes full scans on every burst, so
    /// the incremental path — and the §13 performance question it belongs to — is still open.
    #[must_use]
    #[allow(dead_code)]
    pub fn last_tree(&self) -> Option<gix::ObjectId> {
        self.last_tree.lock().ok().and_then(|g| *g)
    }

    pub fn set_open_intent(&self, intent: Option<IntentId>) {
        if let Ok(mut g) = self.open_intent.lock() {
            *g = intent;
        }
    }

    #[must_use]
    pub fn open_intent(&self) -> Option<IntentId> {
        self.open_intent.lock().ok().and_then(|g| *g)
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn suspend(&self) {
        self.suspended.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.suspended.store(false, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::SeqCst)
    }

    pub fn mark_needs_rescan(&self) {
        self.needs_rescan.store(true, Ordering::SeqCst);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn should_stop(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// Handle for a running watch thread.
pub struct RepoThread {
    handle: Option<std::thread::JoinHandle<()>>,
    watched: Arc<Watched>,
}

impl RepoThread {
    pub fn spawn(engine: Arc<Engine>, watched: Arc<Watched>) -> Self {
        let w = watched.clone();
        let handle = std::thread::Builder::new()
            .name(format!("engram-watch-{}", watched.repo_id))
            .spawn(move || run(engine, w))
            .expect("spawn watch thread");
        Self {
            handle: Some(handle),
            watched,
        }
    }

    pub fn join(mut self) {
        self.watched.stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// The watch loop.
///
/// Drains events, feeds them through the burst machine, and snapshots when a burst settles. A
/// tick is delivered on every pass so the quiet period actually elapses — without it a burst
/// would only close when the *next* unrelated event arrived, which for a finished agent session
/// might be never.
fn run(engine: Arc<Engine>, w: Arc<Watched>) {
    let watcher = match Watcher::start(&w.root, &w.git_dir) {
        Ok(watcher) => watcher,
        Err(e) => {
            tracing::error!(root = %w.root.display(), %e, "cannot watch; edits will not be captured");
            let _ = engine.journal(
                Some(w.repo_id),
                "error",
                "daemon",
                None,
                &serde_json::json!({ "watch_error": e.to_string() }).to_string(),
            );
            return;
        }
    };

    w.running.store(true, Ordering::SeqCst);
    let mut machine = BurstMachine::new(BurstConfig::default());
    tracing::info!(root = %w.root.display(), "watching");

    while !w.should_stop() {
        // Short poll: the burst machine needs ticks to notice a quiet period, and 100 ms is well
        // under the 1200 ms debounce so closing is never late by a noticeable amount.
        let first = watcher.recv_timeout(Duration::from_millis(100));
        let mut events: Vec<WatchEvent> = first.into_iter().collect();
        events.extend(watcher.drain());

        let suspended = w.is_suspended();
        for event in events {
            match event {
                // A restore is rewriting files. Its own effects must not become a burst.
                WatchEvent::Action(_) | WatchEvent::Rescan if suspended => {}
                WatchEvent::Action(Action::Write { rel_path, origin }) => {
                    machine.handle(
                        Signal::Write {
                            path: rel_path,
                            origin,
                        },
                        Micros::now(),
                    );
                }
                WatchEvent::Action(Action::ExcludesChanged { .. }) => {
                    // A new ignore rule has to take effect without a restart.
                    w.policy().invalidate_excludes();
                }
                WatchEvent::Action(Action::HeadChanged | Action::BranchChanged) => {
                    settle(&engine, &w, &mut machine, Signal::HeadChanged);
                    w.mark_needs_rescan();
                }
                WatchEvent::Action(Action::IndexChanged) => {
                    settle(&engine, &w, &mut machine, Signal::IndexChanged);
                }
                WatchEvent::Action(Action::NeedsRescan) | WatchEvent::Rescan => {
                    // The watcher admits it lost events, so the incremental view cannot be
                    // trusted. Close what is open and mark for a full scan.
                    settle(&engine, &w, &mut machine, Signal::HeadChanged);
                    w.mark_needs_rescan();
                }
                WatchEvent::Action(Action::Drop(_)) => {}
                WatchEvent::Failed(e) => {
                    tracing::warn!(root = %w.root.display(), %e, "watcher error");
                }
            }
        }

        if !suspended && machine.is_open() {
            settle_on_tick(&engine, &w, &mut machine);
        }
    }

    // Shutting down: close any open burst so its work is not lost.
    settle(&engine, &w, &mut machine, Signal::Shutdown);
    w.running.store(false, Ordering::SeqCst);
    tracing::info!(root = %w.root.display(), "stopped watching");
}

fn settle_on_tick(engine: &Arc<Engine>, w: &Arc<Watched>, machine: &mut BurstMachine) {
    if let Outcome::Closed(burst) = machine.handle(Signal::Tick, Micros::now()) {
        capture_burst(engine, w, &burst);
    }
}

fn settle(engine: &Arc<Engine>, w: &Arc<Watched>, machine: &mut BurstMachine, signal: Signal) {
    match machine.handle(signal, Micros::now()) {
        Outcome::Closed(burst) => capture_burst(engine, w, &burst),
        Outcome::ClosedAndReopened { closed, .. } => capture_burst(engine, w, &closed),
        Outcome::Idle | Outcome::Opened(_) => {}
    }
}

/// Snapshot a settled burst and record it.
fn capture_burst(engine: &Arc<Engine>, w: &Arc<Watched>, burst: &engram_watch::ClosedBurst) {
    let before: Option<SnapshotId> = None;
    let intent = w.open_intent();

    match engine.capture(w, SnapshotKind::Burst, intent, None) {
        Ok(snapshot) => {
            tracing::info!(
                files = burst.paths.len(),
                reason = burst.reason.as_str(),
                snapshot = %snapshot.id,
                "burst settled"
            );
            if let Err(e) = engine.record_burst(w, burst, &snapshot, before) {
                tracing::error!(error = %e.message, "could not record burst");
            }
        }
        Err(e) => {
            tracing::error!(error = %e.message, "could not snapshot burst");
            let _ = engine.journal(
                Some(w.repo_id),
                "error",
                "daemon",
                Some(&burst.id.to_string()),
                &serde_json::json!({ "snapshot_error": e.message }).to_string(),
            );
        }
    }
}
