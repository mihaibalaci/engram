//! Migrations.
//!
//! SQL lives in `schema/*.sql` and is embedded at compile time, so the file the
//! tests run and the file a human reads with `sqlite3` are the same bytes. There is
//! no ORM and no schema builder: this database is meant to be inspectable with the
//! `sqlite3` CLI when something has gone wrong on a user's laptop, and that is worth
//! more than the ergonomics of generating DDL from Rust.

use rusqlite::Connection;
use tracing::{debug, info};

use crate::error::{Error, Result};

pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../../schema/0001_init.sql"),
    },
    Migration {
        version: 2,
        name: "notices",
        sql: include_str!("../../../schema/0002_notices.sql"),
    },
    Migration {
        version: 3,
        name: "imports",
        sql: include_str!("../../../schema/0003_imports.sql"),
    },
    Migration {
        version: 4,
        name: "import_symbols",
        sql: include_str!("../../../schema/0004_import_symbols.sql"),
    },
    Migration {
        version: 5,
        name: "scan_version",
        sql: include_str!("../../../schema/0005_scan_version.sql"),
    },
    Migration {
        version: 6,
        name: "sync",
        sql: include_str!("../../../schema/0006_sync.sql"),
    },
    Migration {
        version: 7,
        name: "run",
        sql: include_str!("../../../schema/0007_run.sql"),
    },
];

/// Schema version this build understands.
pub const SCHEMA_VERSION: u32 = 7;

/// Version recorded in the database, or 0 if the schema has never been applied.
pub fn applied_version(conn: &Connection) -> Result<u32> {
    let has_meta: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='meta')",
        [],
        |r| r.get(0),
    )?;
    if !has_meta {
        return Ok(0);
    }
    let v: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .ok();
    Ok(v.and_then(|s| s.parse().ok()).unwrap_or(0))
}

/// Bring the database up to [`SCHEMA_VERSION`].
///
/// Each migration runs inside one transaction, so a failure leaves the database at
/// the previous version rather than half-migrated. Refuses to downgrade.
pub fn migrate(conn: &mut Connection, path_for_errors: &str) -> Result<u32> {
    let current = applied_version(conn)?;

    if current > SCHEMA_VERSION {
        return Err(Error::SchemaTooNew {
            found: current,
            supported: SCHEMA_VERSION,
            path: path_for_errors.to_owned(),
        });
    }
    if current == SCHEMA_VERSION {
        debug!(version = current, "schema up to date");
        return Ok(current);
    }

    for m in MIGRATIONS.iter().filter(|m| m.version > current) {
        info!(version = m.version, name = m.name, "applying migration");
        let tx = conn.transaction()?;
        tx.execute_batch(m.sql).map_err(|source| Error::Migration {
            version: m.version,
            name: m.name,
            source,
        })?;
        tx.execute(
            "INSERT INTO meta(key, value) VALUES('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [m.version.to_string()],
        )
        .map_err(|source| Error::Migration {
            version: m.version,
            name: m.name,
            source,
        })?;
        tx.commit()?;
    }

    Ok(SCHEMA_VERSION)
}

/// Verify the linked SQLite supports what the schema needs.
///
/// Cheaper to fail here with a clear message than to fail on the first `STRICT`
/// table with a syntax error. `bundled` makes this near-impossible, but the check
/// costs microseconds and survives someone switching to a system library.
pub fn check_sqlite_capabilities(conn: &Connection) -> Result<()> {
    // STRICT tables: SQLite 3.37.0.
    if rusqlite::version_number() < 3_037_000 {
        return Err(Error::MissingSqliteFeature("STRICT tables (needs >= 3.37)"));
    }
    let fts5: bool = conn
        .query_row(
            "SELECT 1 FROM pragma_compile_options WHERE compile_options LIKE 'ENABLE_FTS5'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !fts5 {
        return Err(Error::MissingSqliteFeature("FTS5"));
    }
    Ok(())
}
