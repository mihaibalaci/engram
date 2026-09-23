//! Durable restore journal, backed by the `restore` and `restore_op` tables.
//!
//! Implements `engram_git::RestoreJournal`. The ordering contract that trait documents —
//! the plan must be **durably committed before the first operation runs** — is the whole
//! crash story, and this is where it becomes true rather than intended:
//!
//! - [`SqliteRestoreJournal::persist_plan`] writes the `restore` row and every `restore_op`
//!   row inside one transaction and commits it. Nothing has touched the filesystem yet.
//! - Each `mark_applied` is its own committed write, so the record of progress is never
//!   ahead of reality by more than one operation.
//! - `synchronous = NORMAL` under WAL means a committed transaction can in principle be
//!   lost to an OS crash. That is survivable here precisely because every operation is
//!   idempotent: recovery redoing an operation that had already been applied is a no-op,
//!   and that is the direction the design chooses to be wrong in.

use engram_core::{RepoId, RestoreId, RestoreOpKind, RestoreState, SnapshotId};
use engram_git::entry::RelPath;
use engram_git::restore::{Interrupted, Op, Plan, RestoreJournal};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{Error, Result};

/// Journal for one repository's restores.
pub struct SqliteRestoreJournal<'a> {
    conn: &'a Connection,
    repo: RepoId,
    /// Snapshot rows the `restore` table references. Both are `NOT NULL` in the schema, and
    /// `pre_restore_snapshot_id` being mandatory is what makes "every restore is undoable"
    /// an invariant of the database rather than a convention in code.
    target_snapshot: SnapshotId,
    pre_restore_snapshot: SnapshotId,
    requested_by: engram_core::RestoreRequester,
    path_filter_json: Option<String>,
}

impl<'a> SqliteRestoreJournal<'a> {
    #[must_use]
    pub fn new(
        conn: &'a Connection,
        repo: RepoId,
        target_snapshot: SnapshotId,
        pre_restore_snapshot: SnapshotId,
        requested_by: engram_core::RestoreRequester,
    ) -> Self {
        Self {
            conn,
            repo,
            target_snapshot,
            pre_restore_snapshot,
            requested_by,
            path_filter_json: None,
        }
    }

    #[must_use]
    pub fn with_path_filter(mut self, json: impl Into<String>) -> Self {
        self.path_filter_json = Some(json.into());
        self
    }
}

impl RestoreJournal for SqliteRestoreJournal<'_> {
    fn persist_plan(&mut self, plan: &Plan) -> engram_git::Result<()> {
        persist_plan(
            self.conn,
            self.repo,
            plan,
            self.target_snapshot,
            self.pre_restore_snapshot,
            self.requested_by,
            self.path_filter_json.as_deref(),
        )
        .map_err(to_git_error)
    }

    fn mark_applying(&mut self, id: RestoreId) -> engram_git::Result<()> {
        set_state(self.conn, id, RestoreState::Applying, None).map_err(to_git_error)
    }

    fn mark_applied(&mut self, id: RestoreId, seq: u32) -> engram_git::Result<()> {
        mark_applied(self.conn, id, seq).map_err(to_git_error)
    }

    fn finish(
        &mut self,
        id: RestoreId,
        state: RestoreState,
        error: Option<&str>,
    ) -> engram_git::Result<()> {
        set_state(self.conn, id, state, error).map_err(to_git_error)
    }
}

/// The trait returns `engram_git::Result`, so store errors are flattened into it.
fn to_git_error(e: Error) -> engram_git::Error {
    engram_git::Error::Other(format!("restore journal: {e}"))
}

/// Write the `restore` row and all `restore_op` rows in one committed transaction.
pub fn persist_plan(
    conn: &Connection,
    repo: RepoId,
    plan: &Plan,
    target_snapshot: SnapshotId,
    pre_restore_snapshot: SnapshotId,
    requested_by: engram_core::RestoreRequester,
    path_filter_json: Option<&str>,
) -> Result<()> {
    let now = engram_core::Micros::now();
    let tx = conn.unchecked_transaction()?;

    tx.execute(
        "INSERT INTO restore(id, repo_id, target_snapshot_id, pre_restore_snapshot_id,
                             requested_by, path_filter_json, state, ops_total, ops_applied,
                             started_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'planned', ?7, 0, ?8)",
        params![
            plan.id,
            repo,
            target_snapshot,
            pre_restore_snapshot,
            requested_by,
            path_filter_json,
            i64::try_from(plan.ops.len()).unwrap_or(i64::MAX),
            now,
        ],
    )?;

    {
        let mut stmt = tx.prepare(
            "INSERT INTO restore_op(restore_id, seq, path, op, blob_sha, mode, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending')",
        )?;
        for op in &plan.ops {
            stmt.execute(params![
                plan.id,
                op.seq,
                op.path.as_str(),
                op.kind,
                op.blob.map(|b| b.to_string()),
                op.mode,
            ])?;
        }
    }

    tx.commit()?;
    Ok(())
}

/// Record one completed operation.
pub fn mark_applied(conn: &Connection, id: RestoreId, seq: u32) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE restore_op SET state = 'applied' WHERE restore_id = ?1 AND seq = ?2",
        params![id, seq],
    )?;
    tx.execute(
        "UPDATE restore SET ops_applied = (
             SELECT COUNT(*) FROM restore_op WHERE restore_id = ?1 AND state = 'applied'
         ) WHERE id = ?1",
        params![id],
    )?;
    tx.commit()?;
    Ok(())
}

/// Move a restore to a new state.
pub fn set_state(
    conn: &Connection,
    id: RestoreId,
    state: RestoreState,
    error: Option<&str>,
) -> Result<()> {
    let finished = if state.needs_recovery() {
        None
    } else {
        Some(engram_core::Micros::now())
    };
    conn.execute(
        "UPDATE restore SET state = ?2, error = ?3, finished_at = COALESCE(?4, finished_at)
         WHERE id = ?1",
        params![id, state, error, finished],
    )?;
    Ok(())
}

/// A restore that was interrupted, as found at daemon startup.
#[derive(Debug, Clone)]
pub struct InterruptedRestore {
    pub interrupted: Interrupted,
    pub repo: RepoId,
    pub target_snapshot: SnapshotId,
    pub pre_restore_snapshot: SnapshotId,
}

/// Restores whose working-tree effect is unresolved.
///
/// Called on every daemon start. A non-empty result means some earlier restore stopped
/// part-way and the user must be asked whether to finish or reverse — silently picking one
/// would be making a data-affecting decision on their behalf.
///
/// Includes `failed`, not just the crash states. A restore that failed at operation 3 of 10
/// left the worktree exactly as half-applied as one that was killed; the process merely
/// lived long enough to say so. See `RestoreState::is_unresolved`.
pub fn find_interrupted(conn: &Connection, repo: RepoId) -> Result<Vec<InterruptedRestore>> {
    let mut stmt = conn.prepare(
        "SELECT r.id, r.state, r.target_snapshot_id, r.pre_restore_snapshot_id,
                ts.tree_sha, ps.tree_sha
           FROM restore r
           JOIN snapshot ts ON ts.id = r.target_snapshot_id
           JOIN snapshot ps ON ps.id = r.pre_restore_snapshot_id
          WHERE r.repo_id = ?1 AND r.state IN ('planned', 'applying', 'failed')
          ORDER BY r.started_at",
    )?;

    let rows: Vec<(
        RestoreId,
        RestoreState,
        SnapshotId,
        SnapshotId,
        String,
        String,
    )> = stmt
        .query_map(params![repo], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut out = Vec::new();
    for (id, state, target_snap, pre_snap, target_tree, pre_tree) in rows {
        let ops = load_ops(conn, id)?;
        let applied_seqs = ops
            .iter()
            .filter_map(|(op, applied)| applied.then_some(op.seq))
            .collect();
        let target_tree = parse_oid(&target_tree)?;
        let pre_image_tree = parse_oid(&pre_tree)?;

        out.push(InterruptedRestore {
            interrupted: Interrupted {
                id,
                state,
                target_tree,
                pre_image_tree,
                applied_seqs,
                ops: ops.into_iter().map(|(op, _)| op).collect(),
            },
            repo,
            target_snapshot: target_snap,
            pre_restore_snapshot: pre_snap,
        });
    }
    Ok(out)
}

fn load_ops(conn: &Connection, id: RestoreId) -> Result<Vec<(Op, bool)>> {
    let mut stmt = conn.prepare(
        "SELECT seq, path, op, blob_sha, mode, state
           FROM restore_op WHERE restore_id = ?1 ORDER BY seq",
    )?;
    let rows = stmt.query_map(params![id], |r| {
        let seq: u32 = r.get(0)?;
        let path: String = r.get(1)?;
        let kind: RestoreOpKind = r.get(2)?;
        let blob: Option<String> = r.get(3)?;
        let mode: Option<u32> = r.get(4)?;
        let state: String = r.get(5)?;
        Ok((seq, path, kind, blob, mode, state))
    })?;

    let mut out = Vec::new();
    for row in rows {
        let (seq, path, kind, blob, mode, state) = row?;
        let Ok(path) = RelPath::new(path) else {
            // A stored path we would now refuse to write. Skipping is the safe direction:
            // better an incomplete recovery than writing somewhere we should not.
            continue;
        };
        let blob = match blob {
            Some(hex) => Some(parse_oid(&hex)?),
            None => None,
        };
        out.push((
            Op {
                seq,
                path,
                kind,
                blob,
                mode,
            },
            state == "applied",
        ));
    }
    Ok(out)
}

fn parse_oid(hex: &str) -> Result<gix::ObjectId> {
    gix::ObjectId::from_hex(hex.as_bytes()).map_err(|e| {
        Error::Core(engram_core::Error::MalformedId {
            kind: "object",
            value: format!("{hex}: {e}"),
        })
    })
}

/// The restore whose pre-image `engram undo` should restore.
pub fn last_applied(conn: &Connection, repo: RepoId) -> Result<Option<(RestoreId, SnapshotId)>> {
    Ok(conn
        .query_row(
            "SELECT id, pre_restore_snapshot_id FROM restore
              WHERE repo_id = ?1 AND state = 'applied'
              ORDER BY started_at DESC LIMIT 1",
            params![repo],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}
