//! Restore: rewriting the working tree, reversibly.
//!
//! This is the painkiller the whole product is built around, and the only component that
//! destroys data if it is wrong. The contract, from `docs/DESIGN-PHASE1.md` §6:
//!
//! - **Never touches HEAD, branches, the index, the stash, or any ref outside
//!   `refs/engram/*`.** After a restore, `git status` shows the restored content as
//!   uncommitted changes. That is correct and intended: Engram moves files, the user
//!   decides what git does about it.
//! - **Always preceded by its own snapshot**, so every restore is undoable. The schema
//!   enforces this with `NOT NULL` on `restore.pre_restore_snapshot_id`; this module
//!   enforces it by requiring the pre-image id as a constructor argument.
//! - **Crash-recoverable.** Every planned operation is persisted and committed *before any
//!   of them is applied*. If the process dies at operation 200 of 500, the op table plus
//!   the pre-image is enough to either finish forward or reverse cleanly.
//!
//! # What is achievable and what is not
//!
//! Per-file atomicity is achievable: write to a temporary file on the same filesystem and
//! `rename(2)` it into place. Whole-operation atomicity across many files is not
//! achievable on a POSIX filesystem, so this module pursues **recoverability** instead of
//! pretending otherwise. That distinction is the reason the journal exists.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use engram_core::{RestoreId, RestoreOpKind, RestoreState};
use gix::ObjectId;

use crate::entry::{EntryKind, RelPath};
use crate::error::{Error, Result};
use crate::repo::Worktree;

/// One filesystem operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Op {
    pub seq: u32,
    pub path: RelPath,
    pub kind: RestoreOpKind,
    /// Blob to write, for `Write` and `Symlink`.
    pub blob: Option<ObjectId>,
    pub mode: Option<u32>,
}

/// An ordered set of operations that turns the current worktree into the target tree.
#[derive(Debug, Clone)]
pub struct Plan {
    pub id: RestoreId,
    pub target_tree: ObjectId,
    /// Snapshot taken of the worktree as it stands now. Mandatory: this is what makes the
    /// restore undoable, and the plan cannot be constructed without it.
    pub pre_image_tree: ObjectId,
    pub ops: Vec<Op>,
    /// Paths the filter excluded, for reporting. A partial restore is the common real
    /// case — "the refactor was 80% right" — so the user is told what was left alone.
    pub filtered_out: usize,
}

impl Plan {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// Counts by kind, for the `--dry-run` summary.
    #[must_use]
    pub fn summary(&self) -> PlanSummary {
        let mut s = PlanSummary::default();
        for op in &self.ops {
            match op.kind {
                RestoreOpKind::Write => s.writes += 1,
                RestoreOpKind::Delete => s.deletes += 1,
                RestoreOpKind::Chmod => s.chmods += 1,
                RestoreOpKind::Mkdir => s.mkdirs += 1,
                RestoreOpKind::Rmdir => s.rmdirs += 1,
                RestoreOpKind::Symlink => s.symlinks += 1,
            }
        }
        s
    }

    /// Whether this plan is large enough that confirmation should be required.
    ///
    /// The design makes `--dry-run` the default above this threshold: a 4000-file restore
    /// that the user did not expect is indistinguishable from data loss, even though it is
    /// reversible.
    #[must_use]
    pub fn needs_confirmation(&self) -> bool {
        self.ops.len() > CONFIRM_THRESHOLD
    }

    /// Whether changes were excluded by a path filter.
    ///
    /// Drives the "N other changes left alone" line in the CLI. A user who asked for a
    /// partial restore needs to know the rest is still there.
    #[must_use]
    pub fn is_partial_hint(&self) -> bool {
        self.filtered_out > 0
    }
}

/// Plans larger than this require explicit confirmation.
pub const CONFIRM_THRESHOLD: usize = 200;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanSummary {
    pub writes: usize,
    pub deletes: usize,
    pub chmods: usize,
    pub mkdirs: usize,
    pub rmdirs: usize,
    pub symlinks: usize,
}

impl std::fmt::Display for PlanSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} write, {} delete, {} chmod, {} mkdir, {} rmdir, {} symlink",
            self.writes, self.deletes, self.chmods, self.mkdirs, self.rmdirs, self.symlinks
        )
    }
}

/// Persistence for a restore in progress.
///
/// A trait so this crate stays free of SQL; `engram-store` backs it with the `restore` and
/// `restore_op` tables. The ordering contract is the whole point and is stated here
/// because it cannot be enforced by types: [`Self::persist_plan`] must be **durably
/// committed before** the first call to [`Self::mark_applied`].
pub trait RestoreJournal {
    /// Record the plan and its pre-image. Must be committed before any operation runs.
    fn persist_plan(&mut self, plan: &Plan) -> Result<()>;

    /// Move to `Applying`.
    fn mark_applying(&mut self, id: RestoreId) -> Result<()>;

    /// Record that one operation completed.
    fn mark_applied(&mut self, id: RestoreId, seq: u32) -> Result<()>;

    /// Terminal state.
    fn finish(&mut self, id: RestoreId, state: RestoreState, error: Option<&str>) -> Result<()>;
}

/// A journal that records nothing.
///
/// For `--dry-run` and for tests about mechanism rather than durability. Never use it for
/// a real restore: without a journal a crash is unrecoverable, which is exactly the
/// failure the design forbids.
#[derive(Debug, Default)]
pub struct NullJournal;

impl RestoreJournal for NullJournal {
    fn persist_plan(&mut self, _plan: &Plan) -> Result<()> {
        Ok(())
    }
    fn mark_applying(&mut self, _id: RestoreId) -> Result<()> {
        Ok(())
    }
    fn mark_applied(&mut self, _id: RestoreId, _seq: u32) -> Result<()> {
        Ok(())
    }
    fn finish(&mut self, _id: RestoreId, _state: RestoreState, _error: Option<&str>) -> Result<()> {
        Ok(())
    }
}

/// Injection point for the fault-injection tests.
///
/// Called before each operation is applied. Returning `Err` aborts the restore at that
/// point, leaving on-disk state exactly as a crash would — nothing is buffered, so there
/// is no difference between this and process death except that recovery can be driven in
/// the same process.
pub trait BeforeOp {
    fn before(&mut self, op: &Op) -> Result<()>;
}

impl<F: FnMut(&Op) -> Result<()>> BeforeOp for F {
    fn before(&mut self, op: &Op) -> Result<()> {
        self(op)
    }
}

/// A `BeforeOp` that never interferes.
pub struct NoFaults;

impl BeforeOp for NoFaults {
    fn before(&mut self, _op: &Op) -> Result<()> {
        Ok(())
    }
}

/// How much of the worktree a restore touches.
#[derive(Debug, Clone, Default)]
pub enum PathFilter {
    /// The whole worktree.
    #[default]
    All,
    /// Only these paths and anything beneath them.
    Only(BTreeSet<RelPath>),
}

impl PathFilter {
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(set) => set.iter().any(|p| {
                let p = p.as_str();
                path == p || path.starts_with(&format!("{p}/"))
            }),
        }
    }

    #[must_use]
    pub fn is_partial(&self) -> bool {
        matches!(self, Self::Only(_))
    }
}

/// Compute the operations that turn the worktree at `pre_image_tree` into `target_tree`.
///
/// Uses git's own tree-to-tree diff, which skips subtrees whose ids match. That is what
/// makes restoring three files out of 100k cheap: identical directories are never walked.
pub fn plan(
    worktree: &Worktree,
    pre_image_tree: ObjectId,
    target_tree: ObjectId,
    filter: &PathFilter,
) -> Result<Plan> {
    let repo = worktree.gix();
    let from = repo
        .find_tree(pre_image_tree)
        .map_err(|e| Error::Other(format!("find pre-image tree: {e}")))?;
    let to = repo
        .find_tree(target_tree)
        .map_err(|e| Error::Other(format!("find target tree: {e}")))?;

    let changes = repo
        .diff_tree_to_tree(Some(&from), Some(&to), None)
        .map_err(|e| Error::Other(format!("tree diff: {e}")))?;

    // Grouped so ordering can be imposed afterwards. The order matters for correctness,
    // not tidiness: a path that was a file and is now a directory needs the file deleted
    // before the directory is created, and vice versa.
    let mut deletes: Vec<(RelPath, EntryKind)> = Vec::new();
    let mut writes: Vec<(RelPath, EntryKind, ObjectId)> = Vec::new();
    let mut chmods: Vec<(RelPath, EntryKind, ObjectId)> = Vec::new();
    let mut filtered_out = 0usize;

    for change in &changes {
        let (location, kind) = describe(change);
        let Some(location) = location else { continue };

        // Directory entries are skipped before the filter is consulted, not after. They are
        // never operations — a directory exists because something is in it — and counting
        // them as filtered-out inflated the "N other changes left alone" figure the CLI
        // shows, which is a number a user makes decisions on.
        if kind.is_tree() {
            continue;
        }

        if !filter.matches(&location) {
            filtered_out += 1;
            continue;
        }
        let Ok(rel) = RelPath::new(location) else {
            // A tree path we would refuse to write. Cannot happen for trees we produced,
            // but a hand-crafted commit could contain one.
            continue;
        };

        match kind {
            Described::Removed { .. } => {
                deletes.push((rel, EntryKind::File));
            }
            Described::Added { mode, id } | Described::Changed { mode, id } => {
                let Some(entry) = EntryKind::from_mode(mode) else {
                    // A tree entry; directories are implied by their contents.
                    continue;
                };
                writes.push((rel, entry, id));
            }
            Described::ModeOnly { mode, id } => {
                if let Some(entry) = EntryKind::from_mode(mode) {
                    chmods.push((rel, entry, id));
                }
            }
        }
    }

    // Deepest first, so a directory is emptied before we try to remove it.
    deletes.sort_by(|a, b| b.0.depth().cmp(&a.0.depth()).then(a.0.cmp(&b.0)));
    writes.sort_by(|a, b| a.0.cmp(&b.0));
    chmods.sort_by(|a, b| a.0.cmp(&b.0));

    let mut ops = Vec::with_capacity(deletes.len() + writes.len() + chmods.len());
    let mut seq = 0u32;
    let mut push = |ops: &mut Vec<Op>, path: RelPath, kind, blob, mode| {
        seq += 1;
        ops.push(Op {
            seq,
            path,
            kind,
            blob,
            mode,
        });
    };

    for (path, _) in deletes {
        push(&mut ops, path, RestoreOpKind::Delete, None, None);
    }
    for (path, entry, id) in writes {
        let kind = if entry == EntryKind::Symlink {
            RestoreOpKind::Symlink
        } else {
            RestoreOpKind::Write
        };
        push(&mut ops, path, kind, Some(id), Some(entry.mode()));
    }
    for (path, entry, id) in chmods {
        push(
            &mut ops,
            path,
            RestoreOpKind::Chmod,
            Some(id),
            Some(entry.mode()),
        );
    }

    Ok(Plan {
        id: RestoreId::new(),
        target_tree,
        pre_image_tree,
        ops,
        filtered_out,
    })
}

/// Octal git mode for a diff entry mode.
fn mode_of(m: gix::objs::tree::EntryMode) -> u32 {
    u32::from(m.kind() as u16)
}

enum Described {
    Added { mode: u32, id: ObjectId },
    Removed { mode: u32 },
    Changed { mode: u32, id: ObjectId },
    ModeOnly { mode: u32, id: ObjectId },
}

/// Git's mode for a tree entry.
const TREE_MODE: u32 = 0o040_000;

impl Described {
    const fn is_tree(&self) -> bool {
        let mode = match self {
            Self::Added { mode, .. }
            | Self::Removed { mode }
            | Self::Changed { mode, .. }
            | Self::ModeOnly { mode, .. } => *mode,
        };
        mode == TREE_MODE
    }
}

fn describe(change: &gix::diff::tree_with_rewrites::Change) -> (Option<String>, Described) {
    use gix::diff::tree_with_rewrites::Change as C;
    match change {
        C::Addition {
            location,
            entry_mode,
            id,
            ..
        } => (
            Some(location.to_string()),
            Described::Added {
                mode: mode_of(*entry_mode),
                id: *id,
            },
        ),
        C::Deletion {
            location,
            entry_mode,
            ..
        } => (
            Some(location.to_string()),
            Described::Removed {
                mode: mode_of(*entry_mode),
            },
        ),
        C::Modification {
            location,
            previous_entry_mode,
            previous_id,
            entry_mode,
            id,
        } => {
            let same_content = previous_id == id;
            let described = if same_content && previous_entry_mode != entry_mode {
                Described::ModeOnly {
                    mode: mode_of(*entry_mode),
                    id: *id,
                }
            } else {
                Described::Changed {
                    mode: mode_of(*entry_mode),
                    id: *id,
                }
            };
            (Some(location.to_string()), described)
        }
        C::Rewrite {
            location,
            entry_mode,
            id,
            ..
        } => (
            Some(location.to_string()),
            Described::Changed {
                mode: mode_of(*entry_mode),
                id: *id,
            },
        ),
    }
}

/// Outcome of applying a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub id: RestoreId,
    pub ops_total: usize,
    pub ops_applied: usize,
    pub bytes_written: u64,
}

/// Apply a plan.
///
/// Refuses to start unless the worktree is in a state where rewriting it is safe, persists
/// the plan before touching anything, then applies operations in order, recording each.
pub fn apply(
    worktree: &Worktree,
    plan: &Plan,
    journal: &mut dyn RestoreJournal,
    faults: &mut dyn BeforeOp,
    force: bool,
) -> Result<Applied> {
    let state = worktree.state();
    if !state.is_restorable() && !force {
        return Err(Error::Other(format!(
            "refusing to restore: a {state} is in progress. \
             Finish or abort it, or pass --force."
        )));
    }

    // Before anything is written. A crash between here and the first operation leaves a
    // `planned` row, which recovery resolves with no work to undo.
    journal.persist_plan(plan)?;
    journal.mark_applying(plan.id)?;

    let tmp_dir = worktree.git_dir().join(crate::TMP_SUBDIR);
    fs::create_dir_all(&tmp_dir).map_err(|e| Error::io(tmp_dir.clone(), e))?;

    let mut applied = 0usize;
    let mut bytes_written = 0u64;

    for op in &plan.ops {
        if let Err(e) = faults.before(op) {
            journal.finish(plan.id, RestoreState::Failed, Some(&e.to_string()))?;
            return Err(e);
        }
        match apply_one(worktree, &tmp_dir, op) {
            Ok(bytes) => {
                bytes_written += bytes;
                applied += 1;
                journal.mark_applied(plan.id, op.seq)?;
            }
            Err(e) => {
                journal.finish(plan.id, RestoreState::Failed, Some(&e.to_string()))?;
                return Err(e);
            }
        }
    }

    // Remove directories the deletions emptied. Best-effort and deliberately last:
    // failing to remove an empty directory is cosmetic, and refusing the whole restore
    // over it would be absurd.
    prune_empty_dirs(worktree, plan);

    journal.finish(plan.id, RestoreState::Applied, None)?;
    Ok(Applied {
        id: plan.id,
        ops_total: plan.ops.len(),
        ops_applied: applied,
        bytes_written,
    })
}

fn apply_one(worktree: &Worktree, tmp_dir: &Path, op: &Op) -> Result<u64> {
    let abs = verify_target(worktree, &op.path)?;

    match op.kind {
        RestoreOpKind::Delete => {
            match fs::symlink_metadata(&abs) {
                Ok(md) if md.is_dir() => {
                    // A path that was a file and is now a directory. Remove the directory
                    // so the file can be written in its place.
                    fs::remove_dir_all(&abs).map_err(|e| Error::io(abs.clone(), e))?;
                }
                Ok(_) => fs::remove_file(&abs).map_err(|e| Error::io(abs.clone(), e))?,
                // Already gone. Idempotent on purpose: this is what makes resuming an
                // interrupted restore safe.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io(abs, e)),
            }
            Ok(0)
        }
        RestoreOpKind::Write => {
            let oid = op
                .blob
                .ok_or_else(|| Error::Other(format!("write op for {} has no blob", op.path)))?;
            let bytes = read_blob(worktree, oid)?;
            write_atomically(tmp_dir, &abs, &bytes, op.mode)?;
            Ok(bytes.len() as u64)
        }
        RestoreOpKind::Symlink => {
            let oid = op
                .blob
                .ok_or_else(|| Error::Other(format!("symlink op for {} has no blob", op.path)))?;
            let target = read_blob(worktree, oid)?;
            create_symlink(&abs, &target)?;
            Ok(target.len() as u64)
        }
        RestoreOpKind::Chmod => {
            set_mode(&abs, op.mode)?;
            Ok(0)
        }
        RestoreOpKind::Mkdir => {
            fs::create_dir_all(&abs).map_err(|e| Error::io(abs, e))?;
            Ok(0)
        }
        RestoreOpKind::Rmdir => {
            // Only if empty; never recursive. A recursive remove here would be a way to
            // lose files that were never part of the plan.
            let _ = fs::remove_dir(&abs);
            Ok(0)
        }
    }
}

/// Resolve a target path and refuse anything that could write outside the worktree.
///
/// Two distinct dangers, and the second is the one that gets missed. A path containing
/// `..` is caught by [`RelPath`] at construction. But a path whose *parent directory is a
/// symlink* — `a/b` being a link to `/etc`, so writing `a/b/passwd` lands outside — passes
/// every string check there is. Every intermediate component is therefore checked to be a
/// real directory.
fn verify_target(worktree: &Worktree, rel: &RelPath) -> Result<PathBuf> {
    let root = worktree.root();
    let abs = worktree.resolve(rel)?;

    let mut walked = root.to_path_buf();
    let components: Vec<&str> = rel.components().collect();
    for component in &components[..components.len().saturating_sub(1)] {
        walked.push(component);
        match fs::symlink_metadata(&walked) {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(Error::PathEscapesWorktree(walked));
            }
            // Does not exist yet: it will be created as a real directory below.
            Ok(_) | Err(_) => {}
        }
    }
    Ok(abs)
}

fn read_blob(worktree: &Worktree, oid: ObjectId) -> Result<Vec<u8>> {
    let obj = worktree
        .gix()
        .find_object(oid)
        .map_err(|e| Error::FindObject(Box::new(e)))?;
    Ok(obj.data.clone())
}

/// Write to a temporary file on the same filesystem, then `rename(2)` into place.
///
/// Per-file atomicity: a reader sees either the old contents or the new ones, never a
/// half-written file. `rename` also replaces an existing file without a window where the
/// path does not exist, which matters when the thing being restored is a file a build is
/// watching.
fn write_atomically(tmp_dir: &Path, target: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io(parent.to_path_buf(), e))?;
    }

    let tmp = tmp_dir.join(format!("restore-{}", unique_suffix()));
    {
        let mut f = fs::File::create(&tmp).map_err(|e| Error::io(tmp.clone(), e))?;
        f.write_all(bytes).map_err(|e| Error::io(tmp.clone(), e))?;
        // fsync before rename: without it a crash can leave the rename durable but the
        // contents not, which is a zero-length file where the user expects their code.
        f.sync_all().map_err(|e| Error::io(tmp.clone(), e))?;
    }

    set_mode(&tmp, mode)?;

    // An existing directory at the target would make rename fail with ENOTDIR/EISDIR.
    if let Ok(md) = fs::symlink_metadata(target)
        && md.is_dir()
    {
        fs::remove_dir_all(target).map_err(|e| Error::io(target.to_path_buf(), e))?;
    }

    fs::rename(&tmp, target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        Error::io(target.to_path_buf(), e)
    })?;
    Ok(())
}

fn create_symlink(target_path: &Path, link_target: &[u8]) -> Result<()> {
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io(parent.to_path_buf(), e))?;
    }
    match fs::symlink_metadata(target_path) {
        Ok(md) if md.is_dir() && !md.file_type().is_symlink() => {
            fs::remove_dir_all(target_path).map_err(|e| Error::io(target_path.to_path_buf(), e))?;
        }
        Ok(_) => {
            fs::remove_file(target_path).map_err(|e| Error::io(target_path.to_path_buf(), e))?;
        }
        Err(_) => {}
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let target = std::ffi::OsStr::from_bytes(link_target);
        std::os::unix::fs::symlink(target, target_path)
            .map_err(|e| Error::io(target_path.to_path_buf(), e))
    }
    #[cfg(not(unix))]
    {
        let _ = link_target;
        Err(Error::Other(
            "symlink restore is not supported on this platform".into(),
        ))
    }
}

fn set_mode(path: &Path, mode: Option<u32>) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Some(mode) = mode else { return Ok(()) };
        // Git records exactly one permission bit. Reconstruct a sensible full mode from it
        // rather than writing git's 100644 literally, which would be a nonsense file mode.
        let perms = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(perms))
            .map_err(|e| Error::io(path.to_path_buf(), e))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Remove directories left empty by the plan's deletions, deepest first.
fn prune_empty_dirs(worktree: &Worktree, plan: &Plan) {
    let mut candidates: BTreeSet<String> = BTreeSet::new();
    for op in &plan.ops {
        if op.kind != RestoreOpKind::Delete {
            continue;
        }
        let mut p = op.path.as_str();
        while let Some((parent, _)) = p.rsplit_once('/') {
            candidates.insert(parent.to_owned());
            p = parent;
        }
    }
    let mut ordered: Vec<&String> = candidates.iter().collect();
    ordered.sort_by_key(|p| std::cmp::Reverse(p.split('/').count()));
    for dir in ordered {
        let _ = fs::remove_dir(worktree.root().join(dir));
    }
}

fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{t:x}-{n:x}")
}

/// An interrupted restore found at startup.
#[derive(Debug, Clone)]
pub struct Interrupted {
    pub id: RestoreId,
    pub state: RestoreState,
    pub target_tree: ObjectId,
    pub pre_image_tree: ObjectId,
    /// Operations already recorded as applied.
    pub applied_seqs: BTreeSet<u32>,
    pub ops: Vec<Op>,
}

impl Interrupted {
    /// Operations that were planned but not recorded as applied.
    ///
    /// An operation may in fact have completed without being recorded, if the process died
    /// between the filesystem write and the journal write. That is why every operation is
    /// idempotent: re-applying one is always safe, so recovery can simply redo anything it
    /// is unsure about.
    #[must_use]
    pub fn remaining(&self) -> Vec<Op> {
        self.ops
            .iter()
            .filter(|o| !self.applied_seqs.contains(&o.seq))
            .cloned()
            .collect()
    }
}

/// How to resolve an interrupted restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// Finish the remaining operations.
    Forward,
    /// Return the worktree to the pre-image.
    Rollback,
}

/// Resolve an interrupted restore.
///
/// Both directions are safe and neither loses data, which is the property the design
/// requires: forward completes what was asked for, rollback returns to the state captured
/// before the restore began. The choice belongs to the user, so this function takes it as
/// an argument rather than guessing.
pub fn recover(
    worktree: &Worktree,
    interrupted: &Interrupted,
    direction: Recovery,
    journal: &mut dyn RestoreJournal,
) -> Result<Applied> {
    match direction {
        Recovery::Forward => {
            let remaining = interrupted.remaining();
            let resume = Plan {
                id: interrupted.id,
                target_tree: interrupted.target_tree,
                pre_image_tree: interrupted.pre_image_tree,
                ops: remaining,
                filtered_out: 0,
            };
            let tmp_dir = worktree.git_dir().join(crate::TMP_SUBDIR);
            fs::create_dir_all(&tmp_dir).map_err(|e| Error::io(tmp_dir.clone(), e))?;

            let mut applied = 0usize;
            let mut bytes = 0u64;
            for op in &resume.ops {
                bytes += apply_one(worktree, &tmp_dir, op)?;
                applied += 1;
                journal.mark_applied(interrupted.id, op.seq)?;
            }
            prune_empty_dirs(worktree, &resume);
            journal.finish(interrupted.id, RestoreState::Applied, None)?;
            Ok(Applied {
                id: interrupted.id,
                ops_total: interrupted.ops.len(),
                ops_applied: applied,
                bytes_written: bytes,
            })
        }
        Recovery::Rollback => {
            // Reverse by restoring the pre-image over the current state. Computed as a
            // fresh diff rather than by inverting the op list: the worktree may be in a
            // state neither the plan nor its inverse anticipated, and a diff describes
            // what is actually there.
            let current = current_tree_for_rollback(worktree, interrupted)?;
            let back = plan(
                worktree,
                current,
                interrupted.pre_image_tree,
                &PathFilter::All,
            )?;
            let tmp_dir = worktree.git_dir().join(crate::TMP_SUBDIR);
            fs::create_dir_all(&tmp_dir).map_err(|e| Error::io(tmp_dir.clone(), e))?;

            let mut applied = 0usize;
            let mut bytes = 0u64;
            for op in &back.ops {
                bytes += apply_one(worktree, &tmp_dir, op)?;
                applied += 1;
            }
            prune_empty_dirs(worktree, &back);
            journal.finish(interrupted.id, RestoreState::RolledBack, None)?;
            Ok(Applied {
                id: interrupted.id,
                ops_total: back.ops.len(),
                ops_applied: applied,
                bytes_written: bytes,
            })
        }
    }
}

/// Tree describing the worktree as it currently stands, for planning a rollback.
///
/// Intentionally the target tree rather than a fresh scan. A partially applied restore sits
/// somewhere between the pre-image and the target, and diffing target→pre-image produces a
/// superset of the operations needed: every operation is idempotent, so redoing a few that
/// were never applied is harmless, whereas missing one would leave the worktree wrong.
fn current_tree_for_rollback(_worktree: &Worktree, interrupted: &Interrupted) -> Result<ObjectId> {
    Ok(interrupted.target_tree)
}
