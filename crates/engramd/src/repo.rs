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
    /// Paths the watcher has seen written since the last capture.
    ///
    /// Kept alongside the burst machine rather than inside it, because a capture can be asked for
    /// at any moment — `engram checkpoint`, or the pre-image before a restore — including while a
    /// burst is still open. Without this, such a capture re-commits the previous tree and silently
    /// misses every edit the watcher has seen but not yet settled, which for a pre-restore image
    /// means undo restores the wrong thing.
    dirty: Mutex<std::collections::BTreeSet<String>>,
    /// The declared intent bursts are attributed to, if any.
    open_intent: Mutex<Option<IntentId>>,
    running: AtomicBool,
    /// Set while a restore is rewriting files, so the watcher ignores its own effects.
    suspended: AtomicBool,
    needs_rescan: AtomicBool,
    /// Set while the one-shot full import scan is running for this repository.
    ///
    /// Per repository rather than per process: with two worktrees attached, a process-wide flag
    /// would say "a scan is running" about the wrong one, and the statement a view makes from it
    /// is scoped to a repository. A daemon killed mid-pass loses the flag but not the truth — the
    /// rows the pass never reached are still at their old scanner version, so they are still
    /// counted, and the next start spawns a fresh pass.
    scan_in_progress: AtomicBool,
    /// This repository is opted in to sync and nothing (server, committed `engram.toml`)
    /// refuses it: `sync_repo.enabled = 1 AND server_state = 'ok'`. Loaded at attach, right
    /// after construction and before the boundary snapshot; changed by `engram sync
    /// enable/disable` and by the sync thread. Read by `SyncGate`, never by anything here.
    sync_enabled: AtomicBool,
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
            dirty: Mutex::new(std::collections::BTreeSet::new()),
            open_intent: Mutex::new(None),
            running: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
            needs_rescan: AtomicBool::new(false),
            scan_in_progress: AtomicBool::new(false),
            sync_enabled: AtomicBool::new(false),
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

    /// Note that a path has changed and has not been captured yet.
    pub fn mark_dirty(&self, path: &str) {
        if let Ok(mut g) = self.dirty.lock() {
            g.insert(path.to_owned());
        }
    }

    /// Take the accumulated dirty set, leaving it empty.
    ///
    /// Taken rather than read so a capture cannot miss a path: anything arriving after this point
    /// lands in the next set, and anything in this one is about to be examined.
    pub fn take_dirty(&self) -> std::collections::BTreeSet<String> {
        self.dirty
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    /// Put paths back after a failed capture, so they are not lost.
    pub fn restore_dirty(&self, paths: std::collections::BTreeSet<String>) {
        if let Ok(mut g) = self.dirty.lock() {
            g.extend(paths);
        }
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

    #[must_use]
    pub fn needs_rescan(&self) -> bool {
        self.needs_rescan.load(Ordering::SeqCst)
    }

    pub fn clear_needs_rescan(&self) {
        self.needs_rescan.store(false, Ordering::SeqCst);
    }

    /// Whether a full import scan is running for this repository right now.
    #[must_use]
    pub fn scan_in_progress(&self) -> bool {
        self.scan_in_progress.load(Ordering::SeqCst)
    }

    pub fn set_scan_in_progress(&self, running: bool) {
        self.scan_in_progress.store(running, Ordering::SeqCst);
    }

    #[must_use]
    pub fn sync_enabled(&self) -> bool {
        self.sync_enabled.load(Ordering::Relaxed)
    }

    pub fn set_sync_enabled(&self, enabled: bool) {
        self.sync_enabled.store(enabled, Ordering::Relaxed);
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

    let mut housekeeping = Housekeeping::new();

    while !w.should_stop() {
        housekeeping.tick(&engine, &w);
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
                    // Recorded twice on purpose: the burst machine groups it for attribution, and
                    // the dirty set makes it visible to any capture that happens before the burst
                    // settles.
                    w.mark_dirty(&rel_path);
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

/// Periodic work the watch loop drives: adapter sync, and retention if it is turned on.
///
/// Lives on the repo thread rather than in a timer of its own because both jobs need the
/// store and the worktree, and one more thread contending for the same mutex buys nothing.
struct Housekeeping {
    next_adapter_sync: std::time::Instant,
    next_gc: Option<std::time::Instant>,
    adapter_interval: Duration,
    gc_interval: Option<Duration>,
    /// Import edges have never been scanned for this repository in this process.
    imports_pending: bool,
}

/// How often session logs are re-read. Cheap: cursors mean a sync with nothing new is a
/// stat and a bounded read.
const DEFAULT_ADAPTER_INTERVAL: Duration = Duration::from_secs(60);

impl Housekeeping {
    fn new() -> Self {
        let adapter_interval = env_secs("ENGRAM_ADAPTER_INTERVAL_SECS")
            .map_or(DEFAULT_ADAPTER_INTERVAL, Duration::from_secs);

        // Automatic garbage collection is **off unless asked for**. Snapshot deletion is
        // irreversible, and a background process that silently starts deleting a user's
        // history after an upgrade is not a trade this tool gets to make on their behalf.
        // `engram gc` is the supported route; this exists for anyone who wants it unattended.
        let gc_interval = env_secs("ENGRAM_GC_INTERVAL_SECS")
            .filter(|s| *s > 0)
            .map(Duration::from_secs);

        let now = std::time::Instant::now();
        Self {
            // Not immediately: attach is already the slowest moment, and a first sync that
            // walks every session log on the machine would land right on top of it.
            next_adapter_sync: now + Duration::from_secs(5),
            next_gc: gc_interval.map(|i| now + i),
            adapter_interval,
            gc_interval,
            imports_pending: true,
        }
    }

    fn tick(&mut self, engine: &Arc<Engine>, w: &Arc<Watched>) {
        let now = std::time::Instant::now();

        // The one full import scan, after the first snapshot exists to scan. **Spawned, not
        // run**: this tick is at the head of the watch loop, the same thread that closes bursts,
        // so a pass that reads every source blob in a large repository would be burst latency —
        // and after a scanner upgrade every row in the repository is stale, so that is the
        // normal case rather than the exceptional one. `tick`'s own cost here is a thread spawn.
        if self.imports_pending && w.last_tree().is_some() {
            self.imports_pending = false;
            crate::imports::spawn_full_scan(engine.clone(), w.clone());
        }

        if now >= self.next_adapter_sync {
            self.next_adapter_sync = now + self.adapter_interval;
            let root = w.root.display().to_string();
            match engine.adapter_sync(Some(&root)) {
                Ok(r) => {
                    let created: u32 = r.adapters.iter().map(|a| a.intents_created).sum();
                    if created > 0 {
                        tracing::info!(root = %root, created, "ingested agent sessions");
                    }
                }
                // Adapters are best-effort by design. A vendor changing a path must not
                // show up as a broken daemon.
                Err(e) => tracing::debug!(root = %root, error = %e.message, "adapter sync"),
            }
        }

        if let (Some(due), Some(interval)) = (self.next_gc, self.gc_interval)
            && now >= due
        {
            self.next_gc = Some(now + interval);
            let root = w.root.display().to_string();
            // The conservative policy, never the default one: an unattended sweep may only
            // drop snapshots nobody could plausibly still want.
            let conservative = engram_store::RetentionPolicy::conservative();
            match engine.gc(
                Some(&root),
                false,
                Some(conservative.hot_days),
                Some(conservative.thin_days),
                Some(conservative.max_snapshots),
            ) {
                Ok(r) if r.dropped > 0 => {
                    tracing::info!(root = %root, dropped = r.dropped, "retention swept");
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(root = %root, error = %e.message, "retention sweep"),
            }
        }
    }
}

fn env_secs(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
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
///
/// The burst's coalesced path set is what makes this incremental: the snapshotter re-hashes only
/// these paths and carries everything else over from the previous tree. Passing `None` here would
/// silently turn every burst into a full scan — 101 seconds on a 100k-file repository.
fn capture_burst(engine: &Arc<Engine>, w: &Arc<Watched>, burst: &engram_watch::ClosedBurst) {
    let before: Option<SnapshotId> = None;
    let intent = w.open_intent();
    let changed = engram_git::changed_set(burst.paths.keys().map(String::as_str));

    match engine.capture(w, SnapshotKind::Burst, intent, None, Some(&changed)) {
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

            // Refresh import edges for just the paths this burst touched. Bounded by the burst,
            // and files whose blob did not actually change are skipped inside `scan_tree`, so a
            // burst that rewrote a file to its previous contents costs nothing.
            let touched: std::collections::BTreeSet<String> = burst.paths.keys().cloned().collect();
            if touched.iter().any(|p| engram_graph::Lang::of(p).is_some())
                && let Err(e) = crate::imports::scan_tree(
                    engine,
                    w,
                    snapshot.tree,
                    Some(&touched),
                    crate::imports::ScanMode::Incremental,
                )
            {
                tracing::debug!(error = %e.message, "could not refresh import edges");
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
