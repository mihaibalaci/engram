//! Postgres migrations (design §7.6, R-SRV-7), mirroring `engram-store::migrate`.
//!
//! On one connection: take a session-level advisory lock (so two servers started together,
//! or `migrate` racing `serve`, apply each migration once), create `schema_migrations` if it
//! is missing, refuse a database newer than this binary, then apply each pending migration
//! in its own transaction together with its `schema_migrations` row. Any error rolls that
//! migration back and is fatal; earlier migrations stay applied. The lock is released on
//! every path.
//!
//! Every migration must be valid inside a transaction: no `CREATE INDEX CONCURRENTLY`, no
//! `COMMIT`. A unit test enforces both.

use std::fmt;

use deadpool_postgres::Object;

use super::DbError;

#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i32,
    pub name: &'static str,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "init",
    sql: include_str!("../../migrations/0001_init.sql"),
}];

/// The newest version this binary knows.
pub const SCHEMA_VERSION: i32 = 1;

/// `pg_advisory_lock` key for the runner: "engram" + 1 in ASCII hex.
pub const LOCK_KEY: i64 = 0x656e_6772_616d_0001;

#[derive(Debug)]
pub enum MigrateError {
    Db(DbError),
    /// The database is newer than this binary.
    TooNew {
        found: i32,
        known: i32,
    },
    /// One migration failed and was rolled back.
    Failed {
        version: i32,
        name: &'static str,
        error: DbError,
    },
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(e) => write!(f, "migrations: {e}"),
            Self::TooNew { found, known } => {
                write!(
                    f,
                    "database is at version {found}, this binary knows {known}"
                )
            }
            Self::Failed {
                version,
                name,
                error,
            } => {
                write!(
                    f,
                    "migration {version:04} ({name}) failed and was rolled back: {error}"
                )
            }
        }
    }
}

impl std::error::Error for MigrateError {}

impl From<tokio_postgres::Error> for MigrateError {
    fn from(e: tokio_postgres::Error) -> Self {
        Self::Db(e.into())
    }
}

/// Apply [`MIGRATIONS`]. Returns the version the database is at afterwards.
pub async fn run(client: &mut Object, now: i64) -> Result<i32, MigrateError> {
    run_with(client, MIGRATIONS, now).await
}

/// Apply `migrations` (tests pass a list with a deliberately failing entry).
pub async fn run_with(
    client: &mut Object,
    migrations: &[Migration],
    now: i64,
) -> Result<i32, MigrateError> {
    client
        .execute("SELECT pg_advisory_lock($1)", &[&LOCK_KEY])
        .await?;
    let result = apply(client, migrations, now).await;
    let unlock = client
        .execute("SELECT pg_advisory_unlock($1)", &[&LOCK_KEY])
        .await;
    let version = result?;
    unlock?;
    Ok(version)
}

async fn apply(
    client: &mut Object,
    migrations: &[Migration],
    now: i64,
) -> Result<i32, MigrateError> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
               version INT PRIMARY KEY, name TEXT NOT NULL, applied_at BIGINT NOT NULL)",
        )
        .await?;
    let current = current_version(client).await?;
    let known = migrations.iter().map(|m| m.version).max().unwrap_or(0);
    if current > known {
        return Err(MigrateError::TooNew {
            found: current,
            known,
        });
    }
    let mut at = current;
    for m in migrations.iter().filter(|m| m.version > current) {
        let failed = |error: DbError| MigrateError::Failed {
            version: m.version,
            name: m.name,
            error,
        };
        let tx = client.transaction().await.map_err(|e| failed(e.into()))?;
        tx.batch_execute(m.sql)
            .await
            .map_err(|e| failed(e.into()))?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES ($1, $2, $3)",
            &[&m.version, &m.name, &now],
        )
        .await
        .map_err(|e| failed(e.into()))?;
        tx.commit().await.map_err(|e| failed(e.into()))?;
        tracing::info!(version = m.version, name = m.name, "applied migration");
        at = m.version;
    }
    Ok(at)
}

/// `max(version)` of `schema_migrations`, 0 when empty.
pub async fn current_version(client: &Object) -> Result<i32, tokio_postgres::Error> {
    let row = client
        .query_one(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            &[],
        )
        .await?;
    Ok(row.get(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SQL with `--` comments and `$$ … $$` bodies removed, upper-cased.
    fn statements(sql: &str) -> String {
        let no_comments: String = sql
            .lines()
            .map(|l| l.split_once("--").map_or(l, |(code, _)| code))
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = String::new();
        for (i, part) in no_comments.split("$$").enumerate() {
            if i % 2 == 0 {
                out.push_str(part);
            }
        }
        out.to_ascii_uppercase()
    }

    #[test]
    fn no_migration_needs_to_run_outside_a_transaction() {
        for m in MIGRATIONS {
            let s = statements(m.sql);
            assert!(
                !s.contains("CONCURRENTLY"),
                "migration {} uses CONCURRENTLY",
                m.version
            );
            for stmt in s.split(';') {
                let t = stmt.trim_start();
                assert!(
                    !(t.starts_with("COMMIT") || t.starts_with("END") || t.starts_with("BEGIN")),
                    "migration {} has a top-level transaction statement: {t:?}",
                    m.version
                );
            }
        }
        // The checker itself catches what it must.
        assert!(statements("CREATE INDEX CONCURRENTLY x ON y(z);").contains("CONCURRENTLY"));
        assert!(
            statements("x;\n commit;")
                .split(';')
                .any(|s| s.trim_start().starts_with("COMMIT"))
        );
        assert!(!statements("-- COMMIT later\nSELECT 1;").contains("COMMIT"));
    }

    #[test]
    fn versions_are_contiguous_and_the_constant_matches() {
        for (i, m) in MIGRATIONS.iter().enumerate() {
            assert_eq!(m.version, i32::try_from(i).unwrap() + 1);
        }
        assert_eq!(MIGRATIONS.last().unwrap().version, SCHEMA_VERSION);
    }
}
