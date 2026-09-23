//! Writing the snapshot commit and its ref.
//!
//! This module is the only place in Engram permitted to create a git reference, and
//! it enforces the namespace guard itself rather than trusting callers. Acceptance
//! criterion 6 of `docs/DESIGN-PHASE1.md` §1 is that a user's `git log`, branch and
//! `git status -sb` are unchanged by anything Engram does, and that is a property of
//! this file.

use engram_core::SnapshotId;
use gix::ObjectId;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

use crate::error::{Error, Result};
use crate::repo::Worktree;

/// Identity recorded as the committer on every snapshot.
///
/// Never the user's git identity. These commits are Engram's, not theirs, and must be
/// unmistakable as such in any log that shows them.
pub const COMMITTER_NAME: &str = "Engram";
pub const COMMITTER_EMAIL: &str = "engram@localhost";

fn unix_seconds_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Write a snapshot commit and create `refs/engram/snapshot/<id>` pointing at it.
///
/// The commit's parent is HEAD at capture time. That link is load-bearing: it keeps
/// the base commit permanently reachable so a restore target cannot be collected out
/// from under us, and it makes `git diff <snapshot_ref> HEAD` work with stock git.
#[allow(clippy::too_many_arguments)]
pub fn write_snapshot_commit(
    worktree: &Worktree,
    id: SnapshotId,
    tree: ObjectId,
    parent: Option<ObjectId>,
    message: &str,
    agent: Option<&str>,
    authored_at: Option<i64>,
    committed_at: Option<i64>,
) -> Result<ObjectId> {
    worktree.check_supported()?;

    // UTC with a zero offset rather than local time. These commits are machine-written
    // and get compared across machines; a local offset would make otherwise identical
    // snapshots produce different commit ids depending on where they were taken.
    let commit_time = gix::date::Time {
        seconds: authored_at
            .or(committed_at)
            .unwrap_or_else(unix_seconds_now),
        offset: 0,
    };
    let commit_end = gix::date::Time {
        seconds: committed_at.unwrap_or(commit_time.seconds),
        offset: 0,
    };

    let committer = gix::actor::Signature {
        name: COMMITTER_NAME.into(),
        email: COMMITTER_EMAIL.into(),
        time: commit_end,
    };
    // Author is the agent when known, so `git log --author=claude-code` works over the
    // snapshot namespace. Author date is when the burst opened, committer date when it
    // closed — the same convention git uses for a patch applied later than written.
    let author = gix::actor::Signature {
        name: agent.unwrap_or(COMMITTER_NAME).into(),
        email: COMMITTER_EMAIL.into(),
        time: commit_time,
    };

    let commit = gix::objs::Commit {
        tree,
        parents: parent.into_iter().collect(),
        author,
        committer,
        encoding: None,
        message: message.into(),
        extra_headers: Vec::new(),
    };

    let commit_id = worktree
        .gix()
        .write_object(&commit)
        .map_err(|e| Error::WriteObject(Box::new(e)))?
        .detach();

    create_ref(worktree, &id.ref_name(), commit_id)?;
    Ok(commit_id)
}

/// Create a ref that must not already exist.
///
/// Three deliberate choices, none of them defaults:
///
/// - **`MustNotExist`.** A ULID collision or a second daemon writing the same ref is a
///   bug, and must surface as an error rather than silently replacing a snapshot
///   someone may be about to restore.
/// - **`force_create_reflog: false`.** Refs outside `refs/heads`, `refs/remotes`,
///   `refs/notes` and `HEAD` get no reflog under git's normal rules, and that is what
///   we want: reflog entries count as reachability roots for `git gc`, so a reflog per
///   snapshot would keep objects alive after retention deleted the ref and quietly
///   defeat garbage collection. There is a test asserting no reflog appears.
/// - **`deref: false`.** Never follow a symbolic ref. Our refs are never symbolic, and
///   dereferencing is how a bug turns into a write to `refs/heads/main`.
pub fn create_ref(worktree: &Worktree, name: &str, target: ObjectId) -> Result<()> {
    if !crate::is_writable_ref(name) {
        return Err(Error::RefOutsideNamespace {
            name: name.to_owned(),
        });
    }

    // Explicit existence check, ahead of the transaction's own `MustNotExist`.
    //
    // Measured: gitoxide treats re-creating a ref at the *same* target as an
    // idempotent no-op and only rejects a differing target. That is defensible
    // behaviour, and the dangerous case is covered either way, but "a snapshot ref is
    // written exactly once" is a safety property of this design and belongs in code we
    // own rather than resting on a library's treatment of no-op updates.
    if worktree
        .gix()
        .try_find_reference(name)
        .ok()
        .flatten()
        .is_some()
    {
        return Err(Error::RefAlreadyExists {
            name: name.to_owned(),
        });
    }

    let edit = RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: "engram snapshot".into(),
            },
            expected: PreviousValue::MustNotExist,
            new: gix::refs::Target::Object(target),
        },
        name: name
            .try_into()
            .map_err(|e| Error::Other(format!("invalid ref name {name}: {e}")))?,
        deref: false,
    };

    worktree.gix().edit_reference(edit).map_err(|e| match &e {
        gix::reference::edit::Error::FileTransactionPrepare(_) => Error::RefAlreadyExists {
            name: name.to_owned(),
        },
        _ => Error::RefEdit(Box::new(e)),
    })?;
    Ok(())
}

/// Delete a snapshot ref. The retention path.
pub fn delete_ref(worktree: &Worktree, name: &str) -> Result<()> {
    if !crate::is_writable_ref(name) {
        return Err(Error::RefOutsideNamespace {
            name: name.to_owned(),
        });
    }
    let edit = RefEdit {
        change: Change::Delete {
            expected: PreviousValue::MustExist,
            log: RefLog::AndReference,
        },
        name: name
            .try_into()
            .map_err(|e| Error::Other(format!("invalid ref name {name}: {e}")))?,
        deref: false,
    };
    worktree
        .gix()
        .edit_reference(edit)
        .map_err(|e| Error::RefEdit(Box::new(e)))?;
    Ok(())
}

/// Every snapshot ref, in creation order.
///
/// Chronological because ULIDs sort lexicographically in mint order — which holds only
/// because ids come from a monotonic generator; see `engram_core::ids`.
pub fn list_snapshot_refs(worktree: &Worktree) -> Result<Vec<(String, ObjectId)>> {
    let platform = worktree
        .gix()
        .references()
        .map_err(|e| Error::Other(format!("references: {e}")))?;
    let iter = platform
        .prefixed("refs/engram/snapshot/")
        .map_err(|e| Error::Other(format!("prefixed refs: {e}")))?;

    let mut out = Vec::new();
    for r in iter {
        let mut r = r.map_err(|e| Error::Other(format!("ref iter: {e}")))?;
        let name = r.name().as_bstr().to_string();
        if let Ok(id) = r.peel_to_id() {
            out.push((name, id.detach()));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}
