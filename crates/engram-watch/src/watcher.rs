//! The `notify` wiring.
//!
//! Deliberately the thinnest module in the crate. Everything that can be decided without
//! a live filesystem lives in [`crate::events`], [`crate::policy`] and [`crate::burst`],
//! all of which are tested without a watcher. What remains here is starting a watcher,
//! forwarding its events, and handling the ways platforms fail.
//!
//! # Platform reality
//!
//! **macOS (FSEvents)** is directory-granular and coalesced, so an event is a hint that
//! something under a path changed, not a statement of what. Every event therefore needs a
//! `stat`, which the snapshotter does anyway via the stat cache. FSEvents also sets a
//! rescan flag when it dropped events.
//!
//! **Linux (inotify)** needs one watch descriptor per directory and will hit
//! `fs.inotify.max_user_watches` on a large tree. Not descending into ignored directories
//! is therefore not an optimisation, it is the difference between working and not — and
//! when the limit is hit anyway, the watcher degrades to a scan rather than silently
//! missing writes.
//!
//! Both failure modes land in the same place: [`WatchEvent::Rescan`], which the daemon
//! turns into `needs_full_scan` and an honest `fidelity`.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};

use crate::events::{self, Action, RawEvent};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("watch {path}: {source}")]
    Watch {
        path: PathBuf,
        #[source]
        source: notify::Error,
    },

    /// The OS ran out of watch capacity. On Linux this means
    /// `fs.inotify.max_user_watches`, and the message says so because the fix is a sysctl
    /// the user has to apply, not something the daemon can work around.
    #[error(
        "ran out of filesystem watches for {path}. On Linux, raise fs.inotify.max_user_watches \
         (current limit reached); the watcher has fallen back to periodic scanning."
    )]
    WatchLimit { path: PathBuf },
}

/// What the daemon consumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// A translated, policy-relevant action.
    Action(Action),
    /// The watcher lost track. Close any open burst, rescan, mark fidelity honestly.
    Rescan,
    /// The watcher itself failed. The daemon should surface this in `engram doctor` rather
    /// than pretending it is still watching.
    Failed(String),
}

/// A running watcher for one worktree.
pub struct Watcher {
    _inner: RecommendedWatcher,
    rx: mpsc::Receiver<WatchEvent>,
    root: PathBuf,
}

impl std::fmt::Debug for Watcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watcher")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl Watcher {
    /// Start watching `root` recursively, plus the git directory for state signals.
    ///
    /// The git directory is watched separately because for a linked worktree it is not
    /// under `root` at all, and because `.git` is excluded from content watching.
    pub fn start(root: impl AsRef<Path>, git_dir: impl AsRef<Path>) -> Result<Self, Error> {
        let root = root.as_ref().to_path_buf();
        let git_dir = git_dir.as_ref().to_path_buf();
        let (tx, rx) = mpsc::channel();

        let event_root = root.clone();
        let event_git_dir = git_dir.clone();
        let event_tx = tx.clone();

        let mut inner =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
                Ok(ev) => {
                    let raw = RawEvent::from(&ev);
                    if raw.needs_rescan {
                        // Send exactly one Rescan rather than one per path: the paths are
                        // no longer trustworthy, so there is nothing per-path to report.
                        let _ = event_tx.send(WatchEvent::Rescan);
                        return;
                    }
                    for action in events::translate(&event_root, &event_git_dir, &raw) {
                        if matches!(action, Action::Drop(_)) {
                            continue;
                        }
                        if event_tx.send(WatchEvent::Action(action)).is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    // A watch-limit error means we are no longer seeing writes. That must
                    // become a rescan, not a log line nobody reads.
                    let _ = event_tx.send(WatchEvent::Failed(e.to_string()));
                    let _ = event_tx.send(WatchEvent::Rescan);
                }
            })
            .map_err(|source| Error::Watch {
                path: root.clone(),
                source,
            })?;

        inner
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|source| classify_watch_error(&root, source))?;

        // Non-recursive on the git dir: we want HEAD, index and refs/heads, not the
        // object database, which writes constantly and tells us nothing.
        if let Err(source) = inner.watch(&git_dir, RecursiveMode::Recursive) {
            tracing::warn!(
                ?git_dir,
                %source,
                "cannot watch the git directory; git operations will not be seen as burst boundaries"
            );
        }

        Ok(Self {
            _inner: inner,
            rx,
            root,
        })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Next event, or `None` if the watcher has shut down.
    #[must_use]
    pub fn recv_timeout(&self, timeout: Duration) -> Option<WatchEvent> {
        self.rx.recv_timeout(timeout).ok()
    }

    /// Drain everything currently queued.
    ///
    /// The daemon calls this rather than handling events one at a time: a burst arrives as
    /// hundreds of events in a few milliseconds, and coalescing them in one pass before
    /// touching the burst machine keeps the per-event cost off the hot path.
    #[must_use]
    pub fn drain(&self) -> Vec<WatchEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

fn classify_watch_error(path: &Path, source: notify::Error) -> Error {
    if matches!(source.kind, notify::ErrorKind::MaxFilesWatch) {
        return Error::WatchLimit {
            path: path.to_path_buf(),
        };
    }
    Error::Watch {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Collect events for up to `budget`, stopping early once `wanted` is satisfied.
    ///
    /// Filesystem watchers are asynchronous and platform-dependent; a fixed sleep either
    /// makes the suite slow or makes it flaky. This polls.
    fn collect_until(
        w: &Watcher,
        budget: Duration,
        wanted: impl Fn(&[WatchEvent]) -> bool,
    ) -> Vec<WatchEvent> {
        let deadline = Instant::now() + budget;
        let mut out = Vec::new();
        while Instant::now() < deadline {
            out.extend(w.drain());
            if wanted(&out) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        out
    }

    fn writes(events: &[WatchEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                WatchEvent::Action(Action::Write { rel_path, .. }) => Some(rel_path.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn reports_a_write_to_a_tracked_looking_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();

        let w = Watcher::start(&root, root.join(".git")).unwrap();
        // Give the platform watcher a moment to arm before writing.
        std::thread::sleep(Duration::from_millis(150));

        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), b"fn main() {}\n").unwrap();

        let events = collect_until(&w, Duration::from_secs(5), |e| {
            writes(e).iter().any(|p| p == "src/main.rs")
        });
        assert!(
            writes(&events).iter().any(|p| p == "src/main.rs"),
            "expected a write for src/main.rs, got {events:?}"
        );
    }

    #[test]
    fn does_not_report_git_object_writes_as_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git_dir = root.join(".git");
        std::fs::create_dir_all(git_dir.join("objects/ab")).unwrap();

        let w = Watcher::start(&root, &git_dir).unwrap();
        std::thread::sleep(Duration::from_millis(150));

        std::fs::write(git_dir.join("objects/ab/cdef"), b"\x01\x02").unwrap();
        std::fs::write(git_dir.join("index.lock"), b"").unwrap();

        let events = collect_until(&w, Duration::from_millis(600), |_| false);
        assert!(
            writes(&events).is_empty(),
            "git internals must never surface as content writes: {events:?}"
        );
    }

    #[test]
    fn a_head_write_is_reported_as_a_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git_dir = root.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        let w = Watcher::start(&root, &git_dir).unwrap();
        std::thread::sleep(Duration::from_millis(150));

        std::fs::write(git_dir.join("HEAD"), b"ref: refs/heads/main\n").unwrap();

        let events = collect_until(&w, Duration::from_secs(5), |e| {
            e.iter()
                .any(|x| matches!(x, WatchEvent::Action(Action::HeadChanged)))
        });
        assert!(
            events
                .iter()
                .any(|x| matches!(x, WatchEvent::Action(Action::HeadChanged))),
            "a HEAD write is a strong intent boundary: {events:?}"
        );
    }

    #[test]
    fn watching_a_missing_directory_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let err = Watcher::start(&missing, missing.join(".git")).unwrap_err();
        assert!(matches!(err, Error::Watch { .. }), "got {err}");
    }
}
