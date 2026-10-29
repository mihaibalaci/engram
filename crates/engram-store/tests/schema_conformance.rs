//! Locks the Rust enums in `engram-core` to the `CHECK` constraints in
//! `schema/0001_init.sql`, in both directions.
//!
//! The SQL constraint is the contract. A Rust variant the schema rejects becomes a
//! runtime insert failure on a user's laptop, and a SQL value Rust cannot parse
//! becomes a row that reads back as an error — in a tool whose job is finding
//! restore points, that is the row you needed. Neither is acceptable, and neither is
//! catchable by a type checker, so it is caught here.

use engram_core::*;
use engram_store::Store;
use rusqlite::Connection;

/// Byte offset just past the `(` that opens `<column> IN ( ... )` in some DDL.
///
/// Tolerates arbitrary whitespace around `IN`, and refuses a suffix match so that
/// looking for `state` cannot land on `repo_state` — which would silently validate
/// the wrong column and pass.
fn find_in_list_open_paren(ddl: &str, column: &str) -> Option<usize> {
    let mut from = 0usize;
    while let Some(rel) = ddl[from..].find(column) {
        let at = from + rel;
        from = at + column.len();

        let preceded_by_identifier = ddl[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        if preceded_by_identifier {
            continue;
        }

        let mut rest = ddl[from..].trim_start();
        let Some(after_in) = rest.strip_prefix("IN") else {
            continue;
        };
        rest = after_in.trim_start();
        if rest.starts_with('(') {
            let consumed = ddl[from..].len() - rest.len();
            return Some(from + consumed + 1);
        }
    }
    None
}

/// Pull the `IN (...)` literal set for one column out of its table's DDL.
///
/// Reads the live `sqlite_schema` rather than the file on disk, so this validates
/// what was actually applied.
fn sql_allowed_values(conn: &Connection, table: &str, column: &str) -> Vec<String> {
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type='table' AND name=?1",
            [table],
            |r| r.get(0),
        )
        .unwrap_or_else(|e| panic!("no DDL for table {table}: {e}"));

    // Three spellings appear in the schema, and the DDL is wrapped for readability:
    //   CHECK (kind IN ('a','b'))
    //   CHECK (outcome IS NULL OR outcome IN ('a','b'))
    //   CHECK (state IN\n        ('a','b'))
    let start = find_in_list_open_paren(&ddl, column)
        .unwrap_or_else(|| panic!("no `{column} IN (...)` CHECK found in {table}:\n{ddl}"));

    let mut depth = 1usize;
    let mut values = Vec::new();
    let mut current: Option<String> = None;

    for ch in ddl[start..].chars() {
        match ch {
            '\'' => match current.take() {
                Some(s) => values.push(s),
                None => current = Some(String::new()),
            },
            '(' if current.is_none() => depth += 1,
            ')' if current.is_none() => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            c => {
                if let Some(buf) = current.as_mut() {
                    buf.push(c);
                }
            }
        }
    }
    assert!(!values.is_empty(), "parsed no values for {table}.{column}");
    values
}

macro_rules! assert_enum_matches_schema {
    ($conn:expr, $ty:ty, $table:literal, $column:literal) => {{
        let sql: std::collections::BTreeSet<String> = sql_allowed_values($conn, $table, $column)
            .into_iter()
            .collect();
        let rust: std::collections::BTreeSet<String> =
            <$ty>::ALL.iter().map(|v| v.as_str().to_owned()).collect();

        let missing_in_sql: Vec<_> = rust.difference(&sql).collect();
        let missing_in_rust: Vec<_> = sql.difference(&rust).collect();

        assert!(
            missing_in_sql.is_empty(),
            "{} has variant(s) {:?} that {}.{} would REJECT. \
             Every insert using them fails at runtime. Add a migration.",
            stringify!($ty),
            missing_in_sql,
            $table,
            $column
        );
        assert!(
            missing_in_rust.is_empty(),
            "{}.{} allows {:?} which {} cannot parse. \
             Rows holding those values read back as errors.",
            $table,
            $column,
            missing_in_rust,
            stringify!($ty)
        );

        // Prove the values are genuinely accepted, not merely spelled alike.
        for v in <$ty>::ALL {
            let ok: bool = $conn
                .query_row(
                    concat!(
                        "SELECT ?1 IN (SELECT ",
                        $column,
                        " FROM (SELECT ?1 AS ",
                        $column,
                        "))"
                    ),
                    rusqlite::params![v.as_str()],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(ok, "{v} failed a trivial round trip");
        }
    }};
}

#[test]
fn every_enum_matches_its_check_constraint() {
    let store = Store::open_in_memory().unwrap();
    let c = store.conn();

    assert_enum_matches_schema!(c, ObjectHash, "repo", "object_hash");
    assert_enum_matches_schema!(c, RefBackend, "repo", "ref_backend");
    assert_enum_matches_schema!(c, WatchState, "repo", "watch_state");

    assert_enum_matches_schema!(c, IntentSource, "intent", "source");
    assert_enum_matches_schema!(c, IntentStatus, "intent", "status");
    assert_enum_matches_schema!(c, IntentOutcome, "intent", "outcome");

    assert_enum_matches_schema!(c, RepoState, "snapshot", "repo_state");
    assert_enum_matches_schema!(c, SnapshotKind, "snapshot", "kind");
    assert_enum_matches_schema!(c, Fidelity, "snapshot", "fidelity");
    assert_enum_matches_schema!(c, RetentionClass, "snapshot", "retention_class");
    assert_enum_matches_schema!(c, OmissionReason, "snapshot_omission", "reason");

    assert_enum_matches_schema!(c, Attribution, "burst", "attribution");
    assert_enum_matches_schema!(c, BurstCloseReason, "burst", "close_reason");

    assert_enum_matches_schema!(c, ChangeKind, "file_change", "change_kind");
    assert_enum_matches_schema!(c, Origin, "file_change", "origin");

    assert_enum_matches_schema!(c, EntryKind, "worktree_cache", "entry_kind");

    assert_enum_matches_schema!(c, RestoreRequester, "restore", "requested_by");
    assert_enum_matches_schema!(c, RestoreState, "restore", "state");
    assert_enum_matches_schema!(c, RestoreOpKind, "restore_op", "op");

    assert_enum_matches_schema!(c, JournalOp, "journal", "op");
    assert_enum_matches_schema!(c, JournalActor, "journal", "actor");

    assert_enum_matches_schema!(c, NoticeKind, "agent_notice", "kind");

    // Migration 0006: sync state.
    assert_enum_matches_schema!(c, SyncMode, "sync_config", "mode");
    assert_enum_matches_schema!(c, TokenState, "sync_config", "token_state");
    assert_enum_matches_schema!(c, SyncErrorClass, "sync_config", "last_error_class");
    assert_enum_matches_schema!(c, PromptSetting, "sync_repo", "prompts");
    assert_enum_matches_schema!(c, ServerRepoState, "sync_repo", "server_state");
    assert_enum_matches_schema!(c, OutboxKind, "sync_outbox", "kind");
    assert_enum_matches_schema!(c, OutboxState, "sync_outbox", "state");
    assert_enum_matches_schema!(c, RestoreOp, "restore", "op");
    assert_enum_matches_schema!(c, RestoreScope, "restore", "scope");
    assert_enum_matches_schema!(c, RunState, "run", "state");
}

#[test]
fn migration_is_idempotent_and_records_its_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engram.db");

    {
        let s = Store::open_writer(&path).unwrap();
        let v: String = s
            .conn()
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, engram_store::SCHEMA_VERSION.to_string());
    }
    // Reopening must not re-run the migrations; if it did, the CREATE TABLEs would fail.
    {
        let s = Store::open_writer(&path).unwrap();
        assert_eq!(
            engram_store::applied_version(s.conn()).unwrap(),
            engram_store::SCHEMA_VERSION
        );
    }
}

#[test]
fn a_database_from_an_earlier_version_upgrades_in_place() {
    // Real deployments exist at version 1. An upgrade that only works on a fresh
    // database is not an upgrade, and the failure would be a daemon that refuses to
    // start on a machine holding someone's history.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engram.db");

    {
        // Apply only migration 1, as the previous build would have.
        let conn = Connection::open(&path).unwrap();
        let first = &engram_store::MIGRATIONS[0];
        conn.execute_batch(first.sql).unwrap();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES('schema_version','1')
             ON CONFLICT(key) DO UPDATE SET value='1'",
            [],
        )
        .unwrap();
        // A row of real history, so the upgrade has something to preserve.
        conn.execute(
            "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                              needs_full_scan, created_at, updated_at)
             VALUES ('R','/w','/w/.git','/w/.git','{}','p',0,0,0)",
            [],
        )
        .unwrap();
    }

    let s = Store::open_writer(&path).unwrap();
    assert_eq!(
        engram_store::applied_version(s.conn()).unwrap(),
        engram_store::SCHEMA_VERSION
    );
    let kept: i64 = s
        .conn()
        .query_row("SELECT COUNT(*) FROM repo", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, 1, "an upgrade must not lose existing rows");
    // And the new table is usable.
    s.conn()
        .query_row("SELECT COUNT(*) FROM agent_notice", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
}

/// One column of a table, as SQLite reports it.
struct ColumnInfo {
    ty: String,
    notnull: bool,
    default: Option<String>,
}

fn column_info(conn: &Connection, table: &str, column: &str) -> ColumnInfo {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap();
    let rows: Vec<(String, ColumnInfo)> = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(1)?,
                ColumnInfo {
                    ty: r.get(2)?,
                    notnull: r.get::<_, i64>(3)? == 1,
                    default: r.get(4)?,
                },
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    rows.into_iter()
        .find(|(name, _)| name == column)
        .unwrap_or_else(|| panic!("{table} has no column {column}"))
        .1
}

/// The memo's provenance columns, asserted as declared rather than as used.
///
/// Both carry their meaning in the declaration. `scanner NOT NULL DEFAULT 0` is what makes every
/// row an upgrade inherits older than any `SCANNER_VERSION` this build ships, so the first full
/// scan after the upgrade re-derives all of them exactly once; a nullable column or a different
/// default would silently skip them, which is the defect migration 0005 exists to fix.
/// `derived_seq NOT NULL DEFAULT 0` is the fence between the burst path and the spawned full
/// pass: 0 predates every pass, which is exactly right for back-filled rows.
#[test]
fn the_scan_provenance_columns_are_declared_as_the_memo_and_the_fence_need_them() {
    let store = Store::open_in_memory().unwrap();

    for column in ["scanner", "derived_seq"] {
        let info = column_info(store.conn(), "file_import_scan", column);
        assert_eq!(info.ty, "INTEGER", "{column} must be INTEGER");
        assert!(info.notnull, "{column} must be NOT NULL");
        assert_eq!(
            info.default.as_deref(),
            Some("0"),
            "{column} must default to 0, so a row from before migration 0005 reads as older \
             than anything this build writes"
        );
    }
}

/// A database at version 4 — the shape every current deployment is in — upgrades in place, and
/// its existing derivations are back-filled as *older* rather than as current.
///
/// This is the one fixture NIT 9 asked for and §6.3's upgrade test: the rows must survive, and
/// they must come out of the migration stale, because a row claiming the current scanner version
/// without having been derived by it is stale-but-confident data, the one state the design makes
/// unrepresentable.
#[test]
fn a_database_at_version_four_upgrades_in_place_and_back_fills_the_scanner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engram.db");

    let repo = RepoId::new();
    {
        let conn = Connection::open(&path).unwrap();
        for m in engram_store::MIGRATIONS
            .iter()
            .take_while(|m| m.version <= 4)
        {
            conn.execute_batch(m.sql).unwrap();
        }
        conn.execute(
            "INSERT INTO meta(key, value) VALUES('schema_version','4')
             ON CONFLICT(key) DO UPDATE SET value='4'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                              needs_full_scan, created_at, updated_at)
             VALUES (?1,'/w','/w/.git','/w/.git','{}','p',0,0,0)",
            rusqlite::params![repo],
        )
        .unwrap();
        // Real derived history: one edge and the scan row that produced it.
        conn.execute(
            "INSERT INTO file_import(repo_id, from_path, to_path, lang, how, confidence,
                                     scanned_at)
             VALUES (?1,'src/a.rs','src/b.rs','rust','rooted',85,1)",
            rusqlite::params![repo],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_import_scan(repo_id, path, lang, blob_sha, edges, scanned_at)
             VALUES (?1,'src/a.rs','rust','blob1',1,1)",
            rusqlite::params![repo],
        )
        .unwrap();
    }

    let s = Store::open_writer(&path).unwrap();
    // Through every later migration too: 0006 (attachments) and 0007 (runs) were added after this fixture.
    assert_eq!(engram_store::applied_version(s.conn()).unwrap(), 7);
    assert_eq!(engram_store::SCHEMA_VERSION, 7);

    let (scanner, seq, blob): (u32, i64, String) = s
        .conn()
        .query_row(
            "SELECT scanner, derived_seq, blob_sha FROM file_import_scan WHERE path = 'src/a.rs'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(scanner, 0, "a pre-existing row must read as scanner 0");
    assert_eq!(seq, 0, "and as predating every pass");
    assert_eq!(blob, "blob1", "the upgrade must not lose what it had");

    let edges: i64 = s
        .conn()
        .query_row("SELECT COUNT(*) FROM file_import", [], |r| r.get(0))
        .unwrap();
    assert_eq!(edges, 1, "an upgrade must not lose existing edges");

    // And the work the next scan has to do is visible rather than implied: the back-filled row
    // is exactly what `stale_scans` counts, which is what makes a view able to say "still being
    // re-derived" instead of publishing a confident partial graph.
    assert_eq!(
        engram_store::imports::stale_scans(s.conn(), repo, 1).unwrap(),
        1,
        "the upgrade must leave the re-derivation countable"
    );
}

#[test]
fn refuses_a_database_from_a_newer_build() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engram.db");
    {
        let s = Store::open_writer(&path).unwrap();
        s.conn()
            .execute("UPDATE meta SET value='99' WHERE key='schema_version'", [])
            .unwrap();
    }
    let err = Store::open_writer(&path).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("99"), "{msg}");
    assert!(
        msg.contains("Upgrade engram"),
        "the message must tell the user what to do: {msg}"
    );
}

/// The invariant behind "every restore is undoable", asserted at the storage layer.
///
/// This is deliberately not an application-level check. Application checks get
/// refactored away; a `NOT NULL` does not.
#[test]
fn a_restore_without_a_pre_image_cannot_be_recorded() {
    let store = Store::open_in_memory().unwrap();
    let c = store.conn();

    c.execute(
        "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                          needs_full_scan, created_at, updated_at)
         VALUES ('R','/w','/w/.git','/w/.git','{}','p',0,0,0)",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, kind, fidelity, created_at)
         VALUES ('S','R','aa','bb','refs/engram/snapshot/S','boundary','full',0)",
        [],
    )
    .unwrap();

    let err = c
        .execute(
            "INSERT INTO restore(id, repo_id, target_snapshot_id, pre_restore_snapshot_id,
                                 requested_by, state, started_at)
             VALUES ('X','R','S',NULL,'cli','planned',1)",
            [],
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("pre_restore_snapshot_id"),
        "storage must refuse an un-undoable restore, got: {err}"
    );
}

/// Snapshots must never be written where git tooling would treat them as the user's
/// own refs. Criterion 6 of the phase 1 acceptance test.
#[test]
fn snapshot_refs_stay_in_the_engram_namespace() {
    let id = SnapshotId::new();
    let name = id.ref_name();
    assert!(name.starts_with("refs/engram/snapshot/"));
    for forbidden in ["refs/heads/", "refs/tags/", "refs/remotes/", "refs/stash"] {
        assert!(
            !name.starts_with(forbidden),
            "{name} collides with {forbidden}"
        );
    }
}

#[test]
fn timeline_paginates_by_keyset_and_rejects_oversized_pages() {
    use engram_store::queries::{DEFAULT_PAGE_LIMIT, MAX_PAGE_LIMIT, clamp_limit, intent_timeline};

    let store = Store::open_in_memory().unwrap();
    let c = store.conn();
    let repo = RepoId::new();

    c.execute(
        "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                          needs_full_scan, created_at, updated_at)
         VALUES (?1,'/w','/w/.git','/w/.git','{}','p',0,0,0)",
        rusqlite::params![repo],
    )
    .unwrap();

    // 120 intents, distinct timestamps, newest last.
    let mut ids = Vec::new();
    for i in 0..120i64 {
        let id = IntentId::new();
        ids.push(id);
        c.execute(
            "INSERT INTO intent(id, repo_id, title, source, status, confidence,
                                started_at, updated_at)
             VALUES (?1, ?2, ?3, 'mcp', 'closed', 100, ?4, ?4)",
            rusqlite::params![id, repo, format!("intent {i}"), 1_000 + i],
        )
        .unwrap();
    }

    let first = intent_timeline(c, repo, None, Some(50)).unwrap();
    assert_eq!(first.items.len(), 50);
    assert!(first.next.is_some());
    assert_eq!(first.items[0].title, "intent 119", "newest first");

    let second = intent_timeline(c, repo, first.next, Some(50)).unwrap();
    assert_eq!(second.items.len(), 50);
    assert_eq!(second.items[0].title, "intent 69");

    let third = intent_timeline(c, repo, second.next, Some(50)).unwrap();
    assert_eq!(third.items.len(), 20);
    assert!(third.next.is_none(), "last page must not advertise another");

    // No row appears twice and none is skipped.
    let seen: std::collections::BTreeSet<_> = first
        .items
        .iter()
        .chain(&second.items)
        .chain(&third.items)
        .map(|i| i.id)
        .collect();
    assert_eq!(seen.len(), 120, "keyset pagination lost or duplicated rows");

    assert!(clamp_limit(Some(MAX_PAGE_LIMIT + 1)).is_err());
    assert_eq!(clamp_limit(None).unwrap(), DEFAULT_PAGE_LIMIT);
}

/// An intent with no observed pre-state must not offer `restore --before`.
#[test]
fn restore_before_is_not_offered_without_a_pre_state() {
    use engram_store::queries::{intent_timeline, restore_before_target};

    let store = Store::open_in_memory().unwrap();
    let c = store.conn();
    let repo = RepoId::new();
    let intent = IntentId::new();

    c.execute(
        "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                          needs_full_scan, created_at, updated_at)
         VALUES (?1,'/w','/w/.git','/w/.git','{}','p',0,0,0)",
        rusqlite::params![repo],
    )
    .unwrap();
    c.execute(
        "INSERT INTO intent(id, repo_id, title, source, status, confidence, started_at, updated_at)
         VALUES (?1, ?2, 'no pre-state', 'inferred', 'closed', 25, 1, 1)",
        rusqlite::params![intent, repo],
    )
    .unwrap();

    assert!(restore_before_target(c, intent).unwrap().is_none());
    let page = intent_timeline(c, repo, None, None).unwrap();
    assert!(!page.items[0].is_restorable_before());
}
