//! AC-23: migrations apply on an empty database, are recorded, re-running is a no-op, a
//! failing migration leaves the previous version intact, and a database newer than the
//! binary is refused. Real Postgres; see `tests/common`.

mod common;

use common::TestDb;
use engram_server::db::migrate::{self, MIGRATIONS, MigrateError, Migration, SCHEMA_VERSION};

const NEEDS_PG: &str = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)";

async fn tables(c: &tokio_postgres::Client) -> Vec<String> {
    c.query(
        "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' ORDER BY 1",
        &[],
    )
    .await
    .unwrap()
    .iter()
    .map(|r| r.get(0))
    .collect()
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn the_harness_reaches_postgres_16() {
    let _ = NEEDS_PG;
    let db = TestDb::create().await;
    let v: String = db
        .client()
        .await
        .query_one("SHOW server_version", &[])
        .await
        .unwrap()
        .get(0);
    assert!(v.starts_with("16."), "PostgreSQL 16 expected, got {v}");
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn fresh_database_is_migrated_recorded_and_rerun_is_a_no_op() {
    let db = TestDb::create().await;
    let pool = db.pool();
    let mut c = pool.get().await.unwrap();
    assert_eq!(migrate::run(&mut c, 1).await.unwrap(), SCHEMA_VERSION);
    let sql = db.client().await;
    let rows = sql
        .query(
            "SELECT version, name, applied_at FROM schema_migrations ORDER BY version",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), MIGRATIONS.len());
    assert_eq!(
        (
            rows[0].get::<_, i32>(0),
            rows[0].get::<_, String>(1),
            rows[0].get::<_, i64>(2)
        ),
        (1, "init".to_owned(), 1)
    );
    let before = tables(&sql).await;
    for t in [
        "users",
        "sessions",
        "login_flows",
        "device_codes",
        "devices",
        "repos",
        "repo_clones",
        "events",
        "sync_gaps",
        "audit_log",
        "audit_rejection_seen",
        "bootstrap_used",
        "teams",
        "team_members",
    ] {
        assert!(before.contains(&t.to_owned()), "{t} missing: {before:?}");
    }
    // Second run: nothing applied, nothing changed.
    assert_eq!(migrate::run(&mut c, 2).await.unwrap(), SCHEMA_VERSION);
    let after = sql
        .query("SELECT version, applied_at FROM schema_migrations", &[])
        .await
        .unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0].get::<_, i64>(1),
        1,
        "applied_at is from the first run"
    );
    assert_eq!(tables(&sql).await, before);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_failing_migration_rolls_back_and_leaves_the_previous_version() {
    let db = TestDb::create().await;
    let pool = db.pool();
    let mut c = pool.get().await.unwrap();
    let bad = Migration {
        version: 2,
        name: "broken",
        sql: "CREATE TABLE half_done (x INT); INSERT INTO half_done VALUES (1); SELECT 1 / 0;",
    };
    let list = [MIGRATIONS[0], bad];
    let e = migrate::run_with(&mut c, &list, 5).await.unwrap_err();
    assert!(matches!(e, MigrateError::Failed { version: 2, .. }), "{e}");
    assert!(e.to_string().contains("division by zero"), "{e}");
    let sql = db.client().await;
    let v: i32 = sql
        .query_one("SELECT max(version) FROM schema_migrations", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(v, 1, "migration 1 stays applied");
    assert!(
        !tables(&sql).await.contains(&"half_done".to_owned()),
        "migration 2 left nothing behind"
    );
    // The session lock was released: a correct run still works.
    assert_eq!(migrate::run(&mut c, 6).await.unwrap(), 1);
    let locks: i64 = sql
        .query_one(
            // This database only: the other tests of this file migrate their own databases
            // concurrently, and pg_locks is cluster-wide.
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory'
              AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(locks, 0);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_database_newer_than_the_binary_is_refused() {
    let db = TestDb::create().await;
    let pool = db.pool();
    let mut c = pool.get().await.unwrap();
    migrate::run(&mut c, 1).await.unwrap();
    db.client()
        .await
        .execute(
            "INSERT INTO schema_migrations VALUES (99, 'future', 1)",
            &[],
        )
        .await
        .unwrap();
    let e = migrate::run(&mut c, 2).await.unwrap_err();
    assert_eq!(
        e.to_string(),
        format!("database is at version 99, this binary knows {SCHEMA_VERSION}")
    );
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn two_concurrent_runners_apply_each_migration_once() {
    let db = TestDb::create().await;
    let pool = db.pool();
    let (mut a, mut b) = (pool.get().await.unwrap(), pool.get().await.unwrap());
    let (ra, rb) = tokio::join!(migrate::run(&mut a, 1), migrate::run(&mut b, 2));
    assert_eq!((ra.unwrap(), rb.unwrap()), (SCHEMA_VERSION, SCHEMA_VERSION));
    let n: i64 = db
        .client()
        .await
        .query_one("SELECT count(*) FROM schema_migrations", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(n, 1);
}
