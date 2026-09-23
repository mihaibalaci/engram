//! Translating filesystem events into burst signals.
//!
//! Between `notify` and the burst machine sits the layer that decides what an event
//! *means*, and it carries most of this crate's correctness risk. Three jobs:
//!
//! 1. **Filter at the edge.** A build writing 20k files into `target/` must be dropped
//!    here, before it reaches the debounce accounting. Buffering it and rejecting later
//!    is how a watcher turns into a memory leak.
//! 2. **Separate content from repository state.** `.git/` is not content, but four paths
//!    inside it — `HEAD`, `index`, `MERGE_HEAD`, `refs/heads/**` — are strong intent
//!    boundaries, because they mean a git command ran.
//! 3. **Recognise when the watcher has lost track.** Every platform drops events under
//!    load. `notify` reports this as a rescan flag, whose own documentation says events
//!    "can no longer be relied on to represent the state of the filesystem". Treating
//!    that as anything other than "rescan and mark fidelity honestly" is how an
//!    incremental snapshot silently ends up wrong.

use std::path::{Path, PathBuf};

use engram_core::Origin;

/// What the daemon should do with one filesystem event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing. Ignored path, or an event kind that carries no information.
    Drop(DropReason),
    /// A content write. Feed to the burst machine.
    Write { rel_path: String, origin: Origin },
    /// HEAD moved: commit, checkout, rebase, reset.
    HeadChanged,
    /// The index changed: a git command ran.
    IndexChanged,
    /// A ref under `refs/heads/` moved.
    BranchChanged,
    /// The watcher lost events. Close any open burst, rescan, and stop trusting the
    /// incremental view until reconciled.
    NeedsRescan,
    /// A `.gitignore` was written, so cached ignore matchers are stale.
    ExcludesChanged { rel_path: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// Inside `.git/`, and not one of the state files we care about.
    GitInternal,
    /// Outside the worktree root. A watcher bug, or a symlinked watch target.
    OutsidePath,
    /// Path is not valid UTF-8, which git cannot represent as a tree entry.
    NonUtf8,
    /// Excluded by gitignore or the capture policy.
    Excluded,
    /// Event kind carries no information — an access, or a metadata read.
    UninterestingKind,
    /// A directory. Directories are structure; their contents generate their own events.
    Directory,
}

/// Paths inside the git directory that signal repository state changes.
///
/// Deliberately a small allowlist rather than "everything under `.git`". Git writes
/// constantly — lock files, `FETCH_HEAD`, `COMMIT_EDITMSG`, object files — and treating
/// all of it as signal would mean a burst boundary every few seconds during any git
/// operation.
const GIT_STATE_FILES: &[&str] = &[
    "HEAD",
    "index",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
];

/// Classification of a single event path, before policy is consulted.
///
/// Split from the policy decision so this part is pure and exhaustively testable: it
/// needs no filesystem, no gitignore state, and no repository.
#[must_use]
pub fn classify_path(root: &Path, git_dir: &Path, path: &Path) -> Action {
    // Git-internal paths first: they are inside the worktree, so the root check below
    // would otherwise accept them as content.
    if let Ok(in_git) = path.strip_prefix(git_dir) {
        let s = in_git.to_string_lossy().replace('\\', "/");
        // Lock files are transient and always accompanied by the real write.
        if s.ends_with(".lock") {
            return Action::Drop(DropReason::GitInternal);
        }
        if s == "HEAD" {
            return Action::HeadChanged;
        }
        if s == "index" {
            return Action::IndexChanged;
        }
        if GIT_STATE_FILES.contains(&s.as_str()) {
            return Action::HeadChanged;
        }
        if s.starts_with("refs/heads/") {
            return Action::BranchChanged;
        }
        return Action::Drop(DropReason::GitInternal);
    }

    let Ok(rel) = path.strip_prefix(root) else {
        return Action::Drop(DropReason::OutsidePath);
    };
    let Some(rel) = rel.to_str() else {
        return Action::Drop(DropReason::NonUtf8);
    };
    if rel.is_empty() {
        return Action::Drop(DropReason::Directory);
    }
    let rel = rel.replace('\\', "/");

    // A `.git` component anywhere else means a nested repository or a submodule's git
    // dir, which we never treat as content.
    if rel.split('/').any(|c| c == ".git") {
        return Action::Drop(DropReason::GitInternal);
    }

    if rel.ends_with(".gitignore") || rel == ".gitattributes" {
        return Action::ExcludesChanged { rel_path: rel };
    }

    Action::Write {
        rel_path: rel,
        origin: Origin::FsWrite,
    }
}

/// A filesystem event, in the shape this crate consumes.
///
/// Mirrors what `notify` delivers but owns no `notify` types, so the translation logic
/// can be tested without a watcher and does not pin callers to a `notify` version.
#[derive(Debug, Clone)]
pub struct RawEvent {
    pub paths: Vec<PathBuf>,
    pub kind: RawKind,
    /// The watcher reported that it dropped events.
    pub needs_rescan: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawKind {
    Create,
    Modify,
    Remove,
    /// Metadata only. A chmod is a real change to a tree entry's mode, so this is not
    /// droppable.
    Metadata,
    /// Read or open. Never interesting.
    Access,
    /// The platform could not say. Treated as a modify, because assuming nothing changed
    /// is the one guess that loses data.
    Unknown,
}

impl RawKind {
    #[must_use]
    pub const fn is_informative(self) -> bool {
        !matches!(self, Self::Access)
    }
}

/// Translate one raw event into zero or more actions.
///
/// A rescan flag short-circuits everything: once the watcher admits it lost events, the
/// individual paths in that event are no longer a trustworthy description of what
/// changed, and acting on them would produce a snapshot that looks complete and is not.
#[must_use]
pub fn translate(root: &Path, git_dir: &Path, event: &RawEvent) -> Vec<Action> {
    if event.needs_rescan {
        return vec![Action::NeedsRescan];
    }
    if !event.kind.is_informative() {
        return vec![Action::Drop(DropReason::UninterestingKind)];
    }
    event
        .paths
        .iter()
        .map(|p| classify_path(root, git_dir, p))
        .collect()
}

#[cfg(feature = "notify-backend")]
mod from_notify {
    use super::{RawEvent, RawKind};

    impl From<&notify::Event> for RawEvent {
        fn from(e: &notify::Event) -> Self {
            use notify::EventKind as K;
            let kind = match e.kind {
                K::Create(_) => RawKind::Create,
                K::Modify(notify::event::ModifyKind::Metadata(_)) => RawKind::Metadata,
                K::Modify(_) => RawKind::Modify,
                K::Remove(_) => RawKind::Remove,
                K::Access(_) => RawKind::Access,
                K::Any | K::Other => RawKind::Unknown,
            };
            Self {
                paths: e.paths.clone(),
                kind,
                needs_rescan: e.need_rescan(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        PathBuf::from("/w/repo")
    }
    fn git_dir() -> PathBuf {
        PathBuf::from("/w/repo/.git")
    }

    fn classify(p: &str) -> Action {
        classify_path(&root(), &git_dir(), Path::new(p))
    }

    #[test]
    fn ordinary_writes_become_write_actions() {
        assert_eq!(
            classify("/w/repo/src/main.rs"),
            Action::Write {
                rel_path: "src/main.rs".into(),
                origin: Origin::FsWrite
            }
        );
    }

    #[test]
    fn git_state_files_are_boundaries() {
        assert_eq!(classify("/w/repo/.git/HEAD"), Action::HeadChanged);
        assert_eq!(classify("/w/repo/.git/index"), Action::IndexChanged);
        assert_eq!(classify("/w/repo/.git/MERGE_HEAD"), Action::HeadChanged);
        assert_eq!(
            classify("/w/repo/.git/CHERRY_PICK_HEAD"),
            Action::HeadChanged
        );
        assert_eq!(
            classify("/w/repo/.git/refs/heads/main"),
            Action::BranchChanged
        );
    }

    #[test]
    fn git_noise_is_dropped() {
        // Git writes all of this during normal operation. Treating it as signal would
        // mean a burst boundary every few seconds.
        for noisy in [
            "/w/repo/.git/index.lock",
            "/w/repo/.git/HEAD.lock",
            "/w/repo/.git/COMMIT_EDITMSG",
            "/w/repo/.git/FETCH_HEAD",
            "/w/repo/.git/ORIG_HEAD",
            "/w/repo/.git/objects/ab/cdef0123",
            "/w/repo/.git/logs/HEAD",
            "/w/repo/.git/refs/remotes/origin/main",
        ] {
            assert_eq!(
                classify(noisy),
                Action::Drop(DropReason::GitInternal),
                "{noisy} must be dropped"
            );
        }
    }

    #[test]
    fn our_own_snapshot_refs_do_not_generate_signals() {
        // Otherwise taking a snapshot would look like a repository state change and
        // trigger another burst boundary, indefinitely.
        assert_eq!(
            classify("/w/repo/.git/refs/engram/snapshot/01JB0"),
            Action::Drop(DropReason::GitInternal)
        );
    }

    #[test]
    fn nested_git_directories_are_never_content() {
        for p in [
            "/w/repo/vendor/lib/.git/config",
            "/w/repo/sub/.git",
            "/w/repo/a/b/.git/objects/xx",
        ] {
            assert_eq!(
                classify(p),
                Action::Drop(DropReason::GitInternal),
                "{p} must be dropped"
            );
        }
    }

    #[test]
    fn paths_outside_the_root_are_dropped_not_captured() {
        for p in ["/etc/passwd", "/w/other/file.rs", "/w"] {
            assert_eq!(classify(p), Action::Drop(DropReason::OutsidePath), "{p}");
        }
    }

    #[test]
    fn writing_a_gitignore_invalidates_ignore_state() {
        assert_eq!(
            classify("/w/repo/.gitignore"),
            Action::ExcludesChanged {
                rel_path: ".gitignore".into()
            }
        );
        assert_eq!(
            classify("/w/repo/frontend/.gitignore"),
            Action::ExcludesChanged {
                rel_path: "frontend/.gitignore".into()
            }
        );
        assert_eq!(
            classify("/w/repo/.gitattributes"),
            Action::ExcludesChanged {
                rel_path: ".gitattributes".into()
            }
        );
    }

    #[test]
    fn a_rescan_flag_discards_the_events_paths() {
        // Once the watcher admits it dropped events, the paths it did report are no
        // longer a trustworthy description of what changed. Acting on them anyway yields
        // a snapshot that looks complete and is not.
        let e = RawEvent {
            paths: vec![PathBuf::from("/w/repo/src/a.rs")],
            kind: RawKind::Modify,
            needs_rescan: true,
        };
        assert_eq!(
            translate(&root(), &git_dir(), &e),
            vec![Action::NeedsRescan]
        );
    }

    #[test]
    fn access_events_are_dropped_but_metadata_events_are_not() {
        let access = RawEvent {
            paths: vec![PathBuf::from("/w/repo/src/a.rs")],
            kind: RawKind::Access,
            needs_rescan: false,
        };
        assert_eq!(
            translate(&root(), &git_dir(), &access),
            vec![Action::Drop(DropReason::UninterestingKind)]
        );

        // A chmod changes a tree entry's mode, so it is a real change.
        let chmod = RawEvent {
            paths: vec![PathBuf::from("/w/repo/run.sh")],
            kind: RawKind::Metadata,
            needs_rescan: false,
        };
        assert_eq!(
            translate(&root(), &git_dir(), &chmod),
            vec![Action::Write {
                rel_path: "run.sh".into(),
                origin: Origin::FsWrite
            }]
        );
    }

    #[test]
    fn an_unknown_kind_is_treated_as_a_change() {
        // Assuming nothing changed is the only guess that loses data.
        assert!(RawKind::Unknown.is_informative());
        let e = RawEvent {
            paths: vec![PathBuf::from("/w/repo/a.rs")],
            kind: RawKind::Unknown,
            needs_rescan: false,
        };
        assert!(matches!(
            translate(&root(), &git_dir(), &e).as_slice(),
            [Action::Write { .. }]
        ));
    }

    #[test]
    fn a_rename_event_carrying_two_paths_yields_two_actions() {
        let e = RawEvent {
            paths: vec![
                PathBuf::from("/w/repo/old.rs"),
                PathBuf::from("/w/repo/new.rs"),
            ],
            kind: RawKind::Modify,
            needs_rescan: false,
        };
        let actions = translate(&root(), &git_dir(), &e);
        assert_eq!(actions.len(), 2, "both sides of a rename must be examined");
        assert!(actions.iter().all(|a| matches!(a, Action::Write { .. })));
    }
}
