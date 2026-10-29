//! Migration 0007: the `run` table for `engram run`.
//!
//! The migration is additive. A v6 database must open, migrate in place, keep every row
//! it had, and come out with an empty `run`; the table's constraints must hold on the
//! migrated file, not just on a fresh one.
use engram_core::{IntentId, RepoId, SnapshotId};
use engram_store::Store;
use rusqlite::{Connection, params};

const REPO_ROOT: &str = "/w/run";

fn insert_repo(conn: &Connection, id: RepoId) {
    conn.execute(
        "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                          needs_full_scan, created_at, updated_at)
         VALUES (?1, ?2, ?2 || '/.git', ?2 || '/.git', '{}', 'p', 0, 0, 0)",
        params![id, REPO_ROOT],
    )
    .unwrap();
}

fn insert_snapshot(conn: &Connection, repo: RepoId, id: SnapshotId) {
    conn.execute(
        "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, kind, fidelity, created_at)
         VALUES (?1, ?2, 'c', 't', 'refs/engram/snapshot/x', 'burst', 'full', 5)",
        params![id, repo],
    )
    .unwrap();
}

fn insert_intent(conn: &Connection, repo: RepoId, id: IntentId, before: Option<SnapshotId>) {
    conn.execute(
        "INSERT INTO intent(id, repo_id, title, source, before_snapshot_id, started_at, updated_at)
         VALUES (?1, ?2, 'a prompt', 'adapter', ?3, 10, 10)",
        params![id, repo, before.map(|s| s.to_string())],
    )
    .unwrap();
}

/// A v6 database as the previous release leaves it: intents, a burst, a restore and a
/// sync outbox row, with the version recorded as 6.
fn v6_database(path: &std::path::Path) -> (RepoId, IntentId, SnapshotId) {
    let repo = RepoId::new();
    let intent = IntentId::new();
    let snap = SnapshotId::new();
    let pre = SnapshotId::new();
    let conn = Connection::open(path).unwrap();
    for m in engram_store::MIGRATIONS
        .iter()
        .take_while(|m| m.version <= 6)
    {
        conn.execute_batch(m.sql).unwrap();
    }
    conn.execute(
        "INSERT INTO meta(key, value) VALUES('schema_version','6')
         ON CONFLICT(key) DO UPDATE SET value='6'",
        [],
    )
    .unwrap();
    insert_repo(&conn, repo);
    insert_snapshot(&conn, repo, snap);
    insert_snapshot(&conn, repo, pre);
    insert_intent(&conn, repo, intent, Some(snap));
    conn.execute(
        "INSERT INTO burst(id, repo_id, intent_id, attribution, snapshot_id, opened_at)
         VALUES (?1, ?2, ?3, 'adapter_window', ?4, 11)",
        params![engram_core::BurstId::new(), repo, intent, snap],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO restore(id, repo_id, target_snapshot_id, pre_restore_snapshot_id,
                             requested_by, state, started_at)
         VALUES (?1, ?2, ?3, ?4, 'cli', 'applied', 12)",
        params![engram_core::RestoreId::new(), repo, snap, pre],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sync_outbox(repo_id, kind, subject_id, enqueued_at)
         VALUES (?1, 'intent', ?2, 13)",
        params![repo, intent.to_string()],
    )
    .unwrap();
    (repo, intent, snap)
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_v6_database_migrates_in_place_to_7_keeps_every_row_and_has_an_empty_run_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engram.db");
    v6_database(&path);
    let tables = [
        "repo",
        "snapshot",
        "intent",
        "burst",
        "restore",
        "sync_outbox",
    ];
    let before: Vec<i64> = {
        let conn = Connection::open(&path).unwrap();
        assert!(
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'run'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap()
                == 0,
            "the fixture must be a v6 database without a run table"
        );
        tables.iter().map(|t| count(&conn, t)).collect()
    };

    let s = Store::open_writer(&path).unwrap();
    assert_eq!(engram_store::applied_version(s.conn()).unwrap(), 7);
    assert_eq!(engram_store::SCHEMA_VERSION, 7);
    let after: Vec<i64> = tables.iter().map(|t| count(s.conn(), t)).collect();
    assert_eq!(before, after, "no existing row may change");
    assert_eq!(count(s.conn(), "run"), 0);
    let fk: i64 = s
        .conn()
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fk, 0);
    let ix: i64 = s
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type='index' AND name='run_repo_window_ix'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ix, 1);
}

fn insert_run(
    conn: &Connection,
    repo: RepoId,
    intent: IntentId,
    state: &str,
    window_start: i64,
    started_at: i64,
    window_end: Option<i64>,
) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO run(intent_id, repo_id, started_at, window_start, window_end, last_seen_at,
                         state, argv0, argc)
         VALUES (?1, ?2, ?3, ?4, ?5, ?3, ?6, 'sh', 1)",
        params![intent, repo, started_at, window_start, window_end, state],
    )
}

fn migrated() -> (tempfile::TempDir, Store, RepoId, IntentId) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engram.db");
    let (repo, intent, _) = v6_database(&path);
    let s = Store::open_writer(&path).unwrap();
    (dir, s, repo, intent)
}

#[test]
fn run_rows_are_deleted_with_their_intent() {
    let (_d, s, repo, intent) = migrated();
    insert_run(s.conn(), repo, intent, "running", 10, 10, None).unwrap();
    assert_eq!(count(s.conn(), "run"), 1);
    s.conn()
        .execute("DELETE FROM intent WHERE id = ?1", params![intent])
        .unwrap();
    assert_eq!(count(s.conn(), "run"), 0, "ON DELETE CASCADE from intent");
}

#[test]
fn run_rows_are_deleted_with_their_repo() {
    let (_d, s, repo, intent) = migrated();
    insert_run(s.conn(), repo, intent, "exited", 10, 10, Some(20)).unwrap();
    s.conn()
        .execute("DELETE FROM repo WHERE id = ?1", params![repo])
        .unwrap();
    assert_eq!(count(s.conn(), "run"), 0, "ON DELETE CASCADE from repo");
}

#[test]
fn a_bad_state_is_rejected() {
    let (_d, s, repo, intent) = migrated();
    let err = insert_run(s.conn(), repo, intent, "paused", 10, 10, None).unwrap_err();
    assert!(err.to_string().contains("CHECK"), "{err}");
    assert_eq!(count(s.conn(), "run"), 0);
}

#[test]
fn every_run_state_is_accepted() {
    let (_d, s, repo, intent) = migrated();
    let mut states = engram_core::RunState::ALL.iter();
    let first = states.next().unwrap();
    insert_run(s.conn(), repo, intent, first.as_str(), 10, 10, None).unwrap();
    for st in states {
        let id = IntentId::new();
        insert_intent(s.conn(), repo, id, None);
        insert_run(s.conn(), repo, id, st.as_str(), 10, 10, None).unwrap();
    }
    assert_eq!(
        count(s.conn(), "run"),
        engram_core::RunState::ALL.len() as i64
    );
}

#[test]
fn the_window_start_must_not_follow_the_child_start() {
    let (_d, s, repo, intent) = migrated();
    // window_start 11 > started_at 10 would put the start scan after the child's start.
    let err = insert_run(s.conn(), repo, intent, "running", 11, 10, None).unwrap_err();
    assert!(err.to_string().contains("CHECK"), "{err}");
    assert_eq!(count(s.conn(), "run"), 0);
}

#[test]
fn the_window_end_must_not_precede_the_window_start() {
    let (_d, s, repo, intent) = migrated();
    let err = insert_run(s.conn(), repo, intent, "exited", 10, 10, Some(9)).unwrap_err();
    assert!(err.to_string().contains("CHECK"), "{err}");
    // Equal is allowed (a clock that did not tick between the two reads).
    insert_run(s.conn(), repo, intent, "exited", 10, 10, Some(10)).unwrap();
}

#[test]
fn argc_must_count_at_least_argv0() {
    let (_d, s, repo, intent) = migrated();
    let err = s
        .conn()
        .execute(
            "INSERT INTO run(intent_id, repo_id, started_at, window_start, last_seen_at, state, argv0, argc)
             VALUES (?1, ?2, 10, 10, 10, 'running', 'sh', 0)",
            params![intent, repo],
        )
        .unwrap_err();
    assert!(err.to_string().contains("CHECK"), "{err}");
}

#[test]
fn a_newer_database_is_still_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engram.db");
    {
        let s = Store::open_writer(&path).unwrap();
        s.conn()
            .execute(
                "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();
    }
    let err = match Store::open_writer(&path) {
        Ok(_) => panic!("a version 99 database must be refused"),
        Err(e) => e,
    };
    assert!(
        matches!(err, engram_store::Error::SchemaTooNew { .. }),
        "{err:?}"
    );
}
