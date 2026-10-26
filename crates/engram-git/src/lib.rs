//! Snapshot and restore against a git object database.
//!
//! **Status: scaffold.** Next crate to be implemented — step 2 of
//! `docs/DESIGN-PHASE1.md` §17. Nothing here yet beyond the shape of the work and
//! the constraints it has to respect, because the central performance claim needs a
//! benchmark before it needs an abstraction.
//!
//! # What this crate owns
//!
//! - **Incremental tree construction** (§4). Snapshot N's tree is snapshot N-1's tree
//!   with only the burst's changed paths upserted, giving cost O(changed paths × tree
//!   depth) independent of repository size. This is the claim the whole 100 ms budget
//!   rests on and it is currently unmeasured. Benchmark it against a kernel clone
//!   (~80k files) before building anything on top.
//! - **Commit and ref writing.** One ref per snapshot, `refs/engram/snapshot/<ulid>`,
//!   parented onto HEAD at capture time.
//! - **Worktree application** for restore: staged writes into `.git/engram/tmp` then
//!   `rename(2)`.
//!
//! # Constraints that are not negotiable
//!
//! 1. **Never write outside `refs/engram/*`.** No HEAD, no branches, no index, no
//!    stash, no reflog for the user's refs. Acceptance criterion 6.
//! 2. **Raw worktree bytes.** No clean/smudge filters, no CRLF conversion. Snapshot
//!    and restore must be byte-exact inverses; set `filters_bypassed` when
//!    `.gitattributes` means the blob will differ from what `git add` would store.
//! 3. **Do not hand-roll tree entry ordering.** Git sorts entries by name bytes with
//!    a special case for directories (compared as though a `/` were appended). Get it
//!    wrong and the trees are subtly invalid in ways `git fsck` reports much later.
//!    Use gitoxide's tree editor.
//! 4. **Racily-clean handling.** A cache entry whose mtime is not strictly older than
//!    the last scan cannot be trusted and must be re-hashed. Skipping this is the
//!    classic "the tool lost my edit" bug.
//! 5. **Empty directories** need the `Empty-Dir` commit trailer; git trees cannot
//!    represent them and agents create them.
//!
//! # Known gitoxide gaps (verified against its crate status, §12)
//!
//! - The **reftable** ref backend is not implemented. Detected at attach time by
//!   [`repo::Worktree::check_supported`], so the failure is a clear message rather
//!   than something discovered mid-snapshot inside a user's repository.
//! - **Checkout with clean/smudge conversion** is not implemented — and not needed,
//!   because constraint 2 bypasses filters by design.

#![forbid(unsafe_code)]

pub mod cache;
pub mod entry;
pub mod error;
pub mod history;
pub mod policy;
pub mod refs;
pub mod repo;
pub mod restore;
pub mod snapshot;
pub mod textdiff;
pub mod trailers;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use cache::{BlobCache, CachedBlob, MemoryCache, StatKey};
pub use entry::{EntryKind, RelPath};
pub use error::{Error, Result};
pub use history::{CommitTouch, HistoryBounds, WALK_SLACK, Walked, root_commit, walk};
pub use policy::{CaptureAll, CapturePolicy, Decision, DenyList};
pub use repo::Worktree;
pub use restore::{
    Applied, Interrupted, NoFaults, NullJournal, Op, PathFilter, Plan, PlanSummary, Recovery,
    RestoreJournal, apply, plan, recover,
};
pub use snapshot::{CaptureContext, Omission, Snapshot, Snapshotter, changed_set};
pub use textdiff::{
    Budget, FileDiff, Suppressed, TreeDiff, blob_size, diff_trees, read_blob, tree_files,
};
pub use trailers::Trailers;

/// Ref namespace this crate is permitted to write. Anything else is a bug.
pub const REF_NAMESPACE: &str = "refs/engram/";

/// Directory, relative to the git dir, for staged restore writes.
///
/// Must be on the same filesystem as the worktree for `rename(2)` to be atomic.
pub const TMP_SUBDIR: &str = "engram/tmp";

/// Whether a ref name is one Engram may create, update or delete.
#[must_use]
pub fn is_writable_ref(name: &str) -> bool {
    name.starts_with(REF_NAMESPACE) && !name.contains("..") && !name.ends_with('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_to_write_outside_its_namespace() {
        assert!(is_writable_ref("refs/engram/snapshot/01J0"));
        for forbidden in [
            "refs/heads/main",
            "refs/tags/v1",
            "refs/remotes/origin/main",
            "refs/stash",
            "HEAD",
            "refs/engram/../heads/main",
        ] {
            assert!(!is_writable_ref(forbidden), "{forbidden} must be rejected");
        }
    }
}
