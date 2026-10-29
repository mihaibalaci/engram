//! Migration 0006, part 1: an upgrade must not resurrect what the user detached (AC-4, R-FX-1.4).
//!
//! Before 0006, `engram detach` stopped the watcher and journalled `repo_detach` but left
//! `repo.watch_state = 'active'`. The daemon now re-attaches every `active` row at start, so
//! without the migration's `UPDATE` every repository a user had ever detached would come back
//! after the upgrade. The journal is the only record of what they meant, so it decides.

use engram_core::RepoId;
use engram_store::Store;
use rusqlite::Connection;

fn insert_repo(conn: &Connection, id: RepoId, root: &str) {
    conn.execute(
        "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                          needs_full_scan, created_at, updated_at)
         VALUES (?1, ?2, ?2 || '/.git', ?2 || '/.git', '{}', 'p', 0, 0, 0)",
        rusqlite::params![id, root],
    )
    .unwrap();
}

fn journal(conn: &Connection, repo: RepoId, op: &str, actor: &str) {
    conn.execute(
        "INSERT INTO journal(repo_id, at, op, actor, payload_json) VALUES (?1, 1, ?2, ?3, '{}')",
        rusqlite::params![repo, op, actor],
    )
    .unwrap();
}

#[test]
fn a_v5_database_comes_out_with_detached_repos_detached_and_the_rest_active() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engram.db");

    let detached = RepoId::new();
    let attached = RepoId::new();
    let reattached = RepoId::new();
    let unjournalled = RepoId::new();
    {
        // Exactly what a v5 build leaves behind: migrations 1–5 and nothing else.
        let conn = Connection::open(&path).unwrap();
        for m in engram_store::MIGRATIONS
            .iter()
            .take_while(|m| m.version <= 5)
        {
            conn.execute_batch(m.sql).unwrap();
        }
        conn.execute(
            "INSERT INTO meta(key, value) VALUES('schema_version','5')
             ON CONFLICT(key) DO UPDATE SET value='5'",
            [],
        )
        .unwrap();

        // A: attached, then detached. v5 left it 'active'; that is the bug.
        insert_repo(&conn, detached, "/w/a");
        journal(&conn, detached, "repo_attach", "daemon");
        journal(&conn, detached, "snapshot", "daemon");
        journal(&conn, detached, "repo_detach", "cli");
        // Unrelated later history must not hide the detach: only attach/detach rows count.
        journal(&conn, detached, "gc", "daemon");

        // B: attached and still attached.
        insert_repo(&conn, attached, "/w/b");
        journal(&conn, attached, "repo_attach", "daemon");

        // C: detached and attached again; the latest word is attach.
        insert_repo(&conn, reattached, "/w/c");
        journal(&conn, reattached, "repo_attach", "daemon");
        journal(&conn, reattached, "repo_detach", "cli");
        journal(&conn, reattached, "repo_attach", "daemon");

        // D: no attach/detach rows at all (retention removed them). Stays active.
        insert_repo(&conn, unjournalled, "/w/d");

        let state: String = conn
            .query_row(
                "SELECT watch_state FROM repo WHERE id = ?1",
                rusqlite::params![detached],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "active", "the fixture must reproduce the v5 bug");
    }

    let s = Store::open_writer(&path).unwrap();
    assert_eq!(engram_store::applied_version(s.conn()).unwrap(), 7);

    let state_of = |id: RepoId| -> (String, Option<String>) {
        s.conn()
            .query_row(
                "SELECT watch_state, watch_error FROM repo WHERE id = ?1",
                rusqlite::params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(state_of(detached), ("detached".to_owned(), None));
    assert_eq!(state_of(attached), ("active".to_owned(), None));
    assert_eq!(state_of(reattached), ("active".to_owned(), None));
    assert_eq!(state_of(unjournalled), ("active".to_owned(), None));

    let repos: i64 = s
        .conn()
        .query_row("SELECT COUNT(*) FROM repo", [], |r| r.get(0))
        .unwrap();
    assert_eq!(repos, 4, "the migration must not delete a row");
    let journal_rows: i64 = s
        .conn()
        .query_row("SELECT COUNT(*) FROM journal", [], |r| r.get(0))
        .unwrap();
    assert_eq!(journal_rows, 8, "nor touch the journal");

    let integrity: String = s
        .conn()
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let fk_violations: i64 = s
        .conn()
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fk_violations, 0);

    // Part 2: the sync tables arrive empty, so the upgraded install is in local mode with
    // nothing queued, and the restore table gains its three nullable columns.
    for table in [
        "sync_config",
        "sync_repo",
        "sync_outbox",
        "sync_view_summary",
    ] {
        let n: i64 = s
            .conn()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "{table} must start empty");
    }
    assert_eq!(
        engram_store::sync_config::read(s.conn()).unwrap().mode,
        engram_core::SyncMode::Local
    );
    for column in ["op", "scope", "intent_id"] {
        let notnull: i64 = s
            .conn()
            .query_row(
                "SELECT \"notnull\" FROM pragma_table_info('restore') WHERE name = ?1",
                [column],
                |r| r.get(0),
            )
            .unwrap_or_else(|e| panic!("restore.{column} missing: {e}"));
        assert_eq!(notnull, 0, "restore.{column} must be nullable for old rows");
    }
    let indexes: Vec<String> = s
        .conn()
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'index' AND tbl_name = 'sync_outbox' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        indexes.contains(&"sync_outbox_pending_uq".to_owned()),
        "{indexes:?}"
    );
    assert!(
        indexes.contains(&"sync_outbox_state_seq_ix".to_owned()),
        "{indexes:?}"
    );
}

#[test]
fn watch_error_is_a_nullable_text_column() {
    let s = Store::open_in_memory().unwrap();
    let (ty, notnull): (String, i64) = s
        .conn()
        .query_row(
            "SELECT type, \"notnull\" FROM pragma_table_info('repo') WHERE name = 'watch_error'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(ty, "TEXT");
    assert_eq!(notnull, 0, "NULL means no error, so it must be nullable");
}
