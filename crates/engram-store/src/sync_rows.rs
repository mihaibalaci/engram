//! Bounded readers of the rows a synced event is built from, one per outbox kind.
//!
//! The sync thread calls these on its own read-only connection at push time. Each reads
//! only the columns the wire format may carry (design §6), so a field that must never
//! leave the laptop (blob ids, commit and tree ids, absolute paths, journal payloads) is
//! not even loaded. Every list is bounded: a reader asks for one row more than the wire
//! limit to know whether the list was cut, and reports the total.

use engram_core::{
    Attribution, BurstCloseReason, BurstId, ChangeKind, Fidelity, IntentId, IntentOutcome,
    IntentSource, IntentStatus, Micros, Origin, RepoId, RestoreId, RestoreOp, RestoreRequester,
    RestoreScope, RestoreState, SnapshotId, SnapshotKind,
};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::Result;

/// At most this many files per burst and paths per restore are read (the wire limit).
pub const MAX_LIST: u32 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntentRow {
    pub id: IntentId,
    pub repo: RepoId,
    pub title: String,
    pub body: Option<String>,
    pub source: IntentSource,
    pub adapter: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub status: IntentStatus,
    pub outcome: Option<IntentOutcome>,
    pub confidence: u8,
    pub before_snapshot: Option<SnapshotId>,
    pub started_at: Micros,
    pub ended_at: Option<Micros>,
    pub updated_at: Micros,
}

pub fn intent(conn: &Connection, id: IntentId) -> Result<Option<IntentRow>> {
    Ok(conn
        .prepare_cached(
            "SELECT id, repo_id, title, body, source, adapter, agent, model, status, outcome,
                    confidence, before_snapshot_id, started_at, ended_at, updated_at
               FROM intent WHERE id = ?1",
        )?
        .query_row([id], |r| {
            Ok(IntentRow {
                id: r.get(0)?,
                repo: r.get(1)?,
                title: r.get(2)?,
                body: r.get(3)?,
                source: r.get(4)?,
                adapter: r.get(5)?,
                agent: r.get(6)?,
                model: r.get(7)?,
                status: r.get(8)?,
                outcome: r.get(9)?,
                confidence: u8::try_from(r.get::<_, i64>(10)?.clamp(0, 100)).unwrap_or(0),
                before_snapshot: parse_opt(r.get(11)?),
                started_at: r.get(12)?,
                ended_at: r.get(13)?,
                updated_at: r.get(14)?,
            })
        })
        .optional()?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub path: String,
    pub change_kind: ChangeKind,
    pub origin: Origin,
    pub tracked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BurstRow {
    pub id: BurstId,
    pub repo: RepoId,
    pub intent: Option<IntentId>,
    pub snapshot: Option<SnapshotId>,
    pub before_snapshot: Option<SnapshotId>,
    pub attribution: Attribution,
    pub attribution_confidence: u8,
    pub close_reason: Option<BurstCloseReason>,
    pub opened_at: Micros,
    pub closed_at: Option<Micros>,
    pub file_change_count: u32,
    pub event_count: u32,
    /// At most [`MAX_LIST`], ordered by path.
    pub files: Vec<FileRow>,
    /// Whether the burst has more files than `files` holds.
    pub files_truncated: bool,
}

pub fn burst(conn: &Connection, id: BurstId) -> Result<Option<BurstRow>> {
    let head = conn
        .prepare_cached(
            "SELECT id, repo_id, intent_id, snapshot_id, before_snapshot_id, attribution,
                    attribution_confidence, close_reason, opened_at, closed_at,
                    file_change_count, event_count
               FROM burst WHERE id = ?1",
        )?
        .query_row([id], |r| {
            Ok(BurstRow {
                id: r.get(0)?,
                repo: r.get(1)?,
                intent: parse_opt(r.get(2)?),
                snapshot: parse_opt(r.get(3)?),
                before_snapshot: parse_opt(r.get(4)?),
                attribution: r.get(5)?,
                attribution_confidence: u8::try_from(r.get::<_, i64>(6)?.clamp(0, 100))
                    .unwrap_or(0),
                close_reason: r.get(7)?,
                opened_at: r.get(8)?,
                closed_at: r.get(9)?,
                file_change_count: count(r.get(10)?),
                event_count: count(r.get(11)?),
                files: Vec::new(),
                files_truncated: false,
            })
        })
        .optional()?;
    let Some(mut row) = head else {
        return Ok(None);
    };
    let mut stmt = conn.prepare_cached(
        "SELECT path, change_kind, origin, tracked FROM file_change
          WHERE burst_id = ?1 ORDER BY path LIMIT ?2",
    )?;
    let mut files = stmt
        .query_map(params![id, MAX_LIST + 1], |r| {
            Ok(FileRow {
                path: r.get(0)?,
                change_kind: r.get(1)?,
                origin: r.get(2)?,
                tracked: r.get::<_, i64>(3)? == 1,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    row.files_truncated = files.len() > MAX_LIST as usize;
    files.truncate(MAX_LIST as usize);
    row.files = files;
    Ok(Some(row))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRow {
    pub id: SnapshotId,
    pub repo: RepoId,
    pub kind: SnapshotKind,
    pub fidelity: Fidelity,
    pub file_count: u32,
    pub omission_count: u32,
    pub capture_ms: Option<u32>,
    pub created_at: Micros,
    /// The `engram checkpoint -m` label for checkpoint and manual snapshots.
    pub note: Option<String>,
    /// The intent this snapshot belongs to: the one whose burst it closed, else the one it
    /// is the before-state of.
    pub intent: Option<IntentId>,
}

pub fn snapshot(conn: &Connection, id: SnapshotId) -> Result<Option<SnapshotRow>> {
    Ok(conn
        .prepare_cached(
            "SELECT s.id, s.repo_id, s.kind, s.fidelity, s.file_count, s.omission_count,
                    s.capture_ms, s.created_at, s.note,
                    COALESCE(
                      (SELECT b.intent_id FROM burst b
                        WHERE b.snapshot_id = s.id AND b.intent_id IS NOT NULL LIMIT 1),
                      (SELECT i.id FROM intent i WHERE i.before_snapshot_id = s.id LIMIT 1))
               FROM snapshot s WHERE s.id = ?1",
        )?
        .query_row([id], |r| {
            Ok(SnapshotRow {
                id: r.get(0)?,
                repo: r.get(1)?,
                kind: r.get(2)?,
                fidelity: r.get(3)?,
                file_count: count(r.get(4)?),
                omission_count: count(r.get(5)?),
                capture_ms: r.get::<_, Option<i64>>(6)?.map(count),
                created_at: r.get(7)?,
                note: r.get(8)?,
                intent: parse_opt(r.get(9)?),
            })
        })
        .optional()?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRow {
    pub id: RestoreId,
    pub repo: RepoId,
    /// NULL for rows recorded before migration 0006.
    pub op: Option<RestoreOp>,
    pub scope: Option<RestoreScope>,
    pub requested_by: RestoreRequester,
    pub state: RestoreState,
    pub target_snapshot: SnapshotId,
    pub pre_restore_snapshot: SnapshotId,
    pub undoes: Option<RestoreId>,
    pub intent: Option<IntentId>,
    pub ops_total: u32,
    pub ops_applied: u32,
    pub started_at: Micros,
    pub finished_at: Option<Micros>,
    /// Distinct `restore_op.path`, at most [`MAX_LIST`], ordered.
    pub paths: Vec<String>,
    pub paths_truncated: bool,
}

pub fn restore(conn: &Connection, id: RestoreId) -> Result<Option<RestoreRow>> {
    let head = conn
        .prepare_cached(
            "SELECT id, repo_id, op, scope, requested_by, state, target_snapshot_id,
                    pre_restore_snapshot_id, undoes_restore_id, intent_id, ops_total,
                    ops_applied, started_at, finished_at
               FROM restore WHERE id = ?1",
        )?
        .query_row([id], |r| {
            Ok(RestoreRow {
                id: r.get(0)?,
                repo: r.get(1)?,
                op: r.get(2)?,
                scope: r.get(3)?,
                requested_by: r.get(4)?,
                state: r.get(5)?,
                target_snapshot: r.get(6)?,
                pre_restore_snapshot: r.get(7)?,
                undoes: parse_opt(r.get(8)?),
                intent: parse_opt(r.get(9)?),
                ops_total: count(r.get(10)?),
                ops_applied: count(r.get(11)?),
                started_at: r.get(12)?,
                finished_at: r.get(13)?,
                paths: Vec::new(),
                paths_truncated: false,
            })
        })
        .optional()?;
    let Some(mut row) = head else {
        return Ok(None);
    };
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT path FROM restore_op WHERE restore_id = ?1 ORDER BY path LIMIT ?2",
    )?;
    let mut paths = stmt
        .query_map(params![id, MAX_LIST + 1], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    row.paths_truncated = paths.len() > MAX_LIST as usize;
    paths.truncate(MAX_LIST as usize);
    row.paths = paths;
    Ok(Some(row))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewSummaryRow {
    pub id: String,
    pub repo: RepoId,
    pub computed_at: Micros,
    pub payload_json: String,
}

pub fn view_summary(conn: &Connection, id: &str) -> Result<Option<ViewSummaryRow>> {
    Ok(conn
        .prepare_cached(
            "SELECT id, repo_id, computed_at, payload_json FROM sync_view_summary WHERE id = ?1",
        )?
        .query_row([id], |r| {
            Ok(ViewSummaryRow {
                id: r.get(0)?,
                repo: r.get(1)?,
                computed_at: r.get(2)?,
                payload_json: r.get(3)?,
            })
        })
        .optional()?)
}

/// `repo.root_commit_sha`, the input of the cross-user repository key. `None` when the
/// repository is gone or was never opted in (`sync enable` fills it).
pub fn root_commit_sha(conn: &Connection, repo: RepoId) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT root_commit_sha FROM repo WHERE id = ?1")?
        .query_row([repo], |r| r.get::<_, Option<String>>(0))
        .optional()?
        .flatten())
}

/// A nullable id column. A malformed id reads as absent rather than failing the event:
/// these are references for display, and the server validates what it gets.
fn parse_opt<T: std::str::FromStr>(v: Option<String>) -> Option<T> {
    v.and_then(|s| s.parse().ok())
}

fn count(v: i64) -> u32 {
    u32::try_from(v.max(0)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    struct Fx {
        store: Store,
        repo: RepoId,
    }

    fn fx() -> Fx {
        let store = Store::open_in_memory().unwrap();
        let repo = RepoId::new();
        store
            .conn()
            .execute(
                "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                                  root_commit_sha, created_at, updated_at)
                 VALUES (?1, '/w', '/w/.git', '/w/.git', '{}', 'p', 'abc', 0, 0)",
                [repo],
            )
            .unwrap();
        Fx { store, repo }
    }

    fn snap(c: &Connection, repo: RepoId, kind: &str, note: Option<&str>) -> SnapshotId {
        let id = SnapshotId::new();
        c.execute(
            "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, kind, fidelity,
                                  file_count, omission_count, capture_ms, note, created_at)
             VALUES (?1, ?2, 'c', 't', 'r', ?3, 'full', 3, 1, 12, ?4, 50)",
            params![id, repo, kind, note],
        )
        .unwrap();
        id
    }

    #[test]
    fn an_intent_reads_back_with_its_versioning_columns() {
        let f = fx();
        let c = f.store.conn();
        let id = IntentId::new();
        c.execute(
            "INSERT INTO intent(id, repo_id, title, body, source, agent, model, status,
                                confidence, started_at, updated_at, actor_pid, session_id)
             VALUES (?1, ?2, 'fix it', 'the body', 'mcp', 'claude-code', 'opus', 'open', 100,
                     10, 11, 4242, 'sess')",
            params![id, f.repo],
        )
        .unwrap();
        let row = intent(c, id).unwrap().unwrap();
        assert_eq!(row.title, "fix it");
        assert_eq!(row.body.as_deref(), Some("the body"));
        assert_eq!((row.started_at, row.updated_at), (Micros(10), Micros(11)));
        assert!(intent(c, IntentId::new()).unwrap().is_none());
    }

    #[test]
    fn a_burst_reads_its_files_bounded_and_flags_the_cut() {
        let f = fx();
        let c = f.store.conn();
        let id = BurstId::new();
        c.execute(
            "INSERT INTO burst(id, repo_id, opened_at, closed_at, close_reason, file_change_count,
                               event_count)
             VALUES (?1, ?2, 1, 2, 'quiet', 1001, 5)",
            params![id, f.repo],
        )
        .unwrap();
        for i in 0..=MAX_LIST {
            c.execute(
                "INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, new_blob_sha)
                 VALUES (?1, ?2, ?3, 1, 'modify', 'deadbeef')",
                params![id, format!("src/f{i:04}.rs"), f.repo],
            )
            .unwrap();
        }
        let row = burst(c, id).unwrap().unwrap();
        assert_eq!(row.files.len(), MAX_LIST as usize);
        assert!(row.files_truncated);
        assert_eq!(row.files[0].path, "src/f0000.rs");
        assert_eq!(row.file_change_count, 1001);
    }

    #[test]
    fn a_snapshot_finds_its_intent_through_its_burst_or_its_before_state() {
        let f = fx();
        let c = f.store.conn();
        let intent_id = IntentId::new();
        let before = snap(c, f.repo, "pre_intent", None);
        c.execute(
            "INSERT INTO intent(id, repo_id, title, source, before_snapshot_id, started_at,
                                updated_at)
             VALUES (?1, ?2, 't', 'mcp', ?3, 1, 1)",
            params![intent_id, f.repo, before],
        )
        .unwrap();
        let after = snap(c, f.repo, "burst", None);
        c.execute(
            "INSERT INTO burst(id, repo_id, intent_id, snapshot_id, opened_at)
             VALUES (?1, ?2, ?3, ?4, 1)",
            params![BurstId::new(), f.repo, intent_id, after],
        )
        .unwrap();
        let lone = snap(c, f.repo, "checkpoint", Some("before the refactor"));
        assert_eq!(
            snapshot(c, before).unwrap().unwrap().intent,
            Some(intent_id)
        );
        assert_eq!(snapshot(c, after).unwrap().unwrap().intent, Some(intent_id));
        let lone = snapshot(c, lone).unwrap().unwrap();
        assert_eq!(lone.intent, None);
        assert_eq!(lone.note.as_deref(), Some("before the refactor"));
        assert_eq!(lone.capture_ms, Some(12));
    }

    #[test]
    fn a_restore_reads_its_label_and_distinct_paths() {
        let f = fx();
        let c = f.store.conn();
        let target = snap(c, f.repo, "burst", None);
        let pre = snap(c, f.repo, "pre_restore", None);
        let id = RestoreId::new();
        c.execute(
            "INSERT INTO restore(id, repo_id, target_snapshot_id, pre_restore_snapshot_id,
                                 requested_by, state, ops_total, ops_applied, started_at,
                                 finished_at, op, scope)
             VALUES (?1, ?2, ?3, ?4, 'cli', 'applied', 2, 2, 5, 6, 'restore', 'snapshot')",
            params![id, f.repo, target, pre],
        )
        .unwrap();
        for (seq, path) in [(1, "b.rs"), (2, "a.rs"), (3, "a.rs")] {
            c.execute(
                "INSERT INTO restore_op(restore_id, seq, path, op, blob_sha)
                 VALUES (?1, ?2, ?3, 'write', 'deadbeef')",
                params![id, seq, path],
            )
            .unwrap();
        }
        let row = restore(c, id).unwrap().unwrap();
        assert_eq!(row.paths, ["a.rs", "b.rs"]);
        assert!(!row.paths_truncated);
        assert_eq!(
            (row.op, row.scope),
            (Some(RestoreOp::Restore), Some(RestoreScope::Snapshot))
        );
        assert_eq!(root_commit_sha(c, f.repo).unwrap().as_deref(), Some("abc"));
    }

    #[test]
    fn a_view_summary_reads_back() {
        let f = fx();
        let c = f.store.conn();
        c.execute(
            "INSERT INTO sync_view_summary(id, repo_id, computed_at, payload_json)
             VALUES ('V1', ?1, 9, '{}')",
            [f.repo],
        )
        .unwrap();
        let row = view_summary(c, "V1").unwrap().unwrap();
        assert_eq!(
            (row.computed_at, row.payload_json.as_str()),
            (Micros(9), "{}")
        );
        assert!(view_summary(c, "V2").unwrap().is_none());
    }
}
