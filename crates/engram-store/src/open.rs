//! Connection policy.
//!
//! Pragmas are set per connection and are not persisted, so they belong in code.
//! The one exception is `journal_mode = WAL`, which is persistent and therefore
//! lives in the migration next to the DDL it applies to.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use tracing::debug;

use crate::error::Result;
use crate::migrate::{check_sqlite_capabilities, migrate};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreMode {
    /// The daemon's single writer. Runs migrations.
    Writer,
    /// Concurrent reader. Under WAL these never block the writer and the writer
    /// never blocks them.
    Reader,
    /// A reader that may write its own connection-local temp schema (see
    /// [`Store::open_scratch_reader`]).
    ScratchReader,
}

/// A connection to the index, plus the policy applied to it.
///
/// `Debug` deliberately omits the connection handle: it would print nothing useful
/// and these values end up in log lines and test failures.
pub struct Store {
    conn: Connection,
    path: PathBuf,
    mode: StoreMode,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl Store {
    /// Open (creating if needed) and migrate. Only ever one of these per machine.
    pub fn open_writer(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        check_sqlite_capabilities(&conn)?;
        apply_pragmas(&conn, StoreMode::Writer)?;
        let version = migrate(&mut conn, &path.display().to_string())?;
        debug!(?path, version, "store opened for writing");
        Ok(Self {
            conn,
            path,
            mode: StoreMode::Writer,
        })
    }

    /// Open read-only. Fails if the database does not exist rather than creating an
    /// empty one, because a reader silently conjuring a blank index would present as
    /// "all your restore points vanished".
    pub fn open_reader(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        apply_pragmas(&conn, StoreMode::Reader)?;
        Ok(Self {
            conn,
            path,
            mode: StoreMode::Reader,
        })
    }

    /// Open read-only, but with a writable connection-local temp schema.
    ///
    /// The sync thread reads through this. `cochange::neighbours` and
    /// `imports::importers_of` pass their path set through a `TEMP TABLE`, and a
    /// [`Store::open_reader`] connection refuses that because `query_only` covers temp
    /// tables too. `SQLITE_OPEN_READ_ONLY` alone still makes every write to the main
    /// database fail ("attempt to write a readonly database"), so this connection can
    /// never take the writer's place; it just can build its scratch tables. Temp
    /// storage is in memory so those tables never touch the state directory.
    pub fn open_scratch_reader(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        apply_pragmas(&conn, StoreMode::ScratchReader)?;
        Ok(Self {
            conn,
            path,
            mode: StoreMode::ScratchReader,
        })
    }

    /// In-memory store, migrated. Tests only.
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        check_sqlite_capabilities(&conn)?;
        apply_pragmas(&conn, StoreMode::Writer)?;
        migrate(&mut conn, ":memory:")?;
        Ok(Self {
            conn,
            path: PathBuf::from(":memory:"),
            mode: StoreMode::Writer,
        })
    }

    #[must_use]
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub const fn mode(&self) -> StoreMode {
        self.mode
    }
}

fn apply_pragmas(conn: &Connection, mode: StoreMode) -> Result<()> {
    if mode == StoreMode::Writer {
        // Persistent, so this is a no-op after the first open. It lives here rather
        // than in the migration because SQLite refuses to change journal mode inside a
        // transaction, and migrations are transactional. Must also run before the
        // migration itself, or the first open does its writes in rollback-journal mode.
        //
        // In-memory databases report "memory" and cannot use WAL; that is expected and
        // not an error, since tests do not need crash durability.
        let applied: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        let applied = applied.to_lowercase();
        if applied != "wal" && applied != "memory" {
            tracing::warn!(
                mode = %applied,
                "could not enable WAL; concurrent readers will block the writer"
            );
        }
    }

    // Referential integrity is per-connection in SQLite and off by default. Every
    // cascade in the schema depends on this.
    conn.pragma_update(None, "foreign_keys", "ON")?;

    // Trigger recursion is needed for the FTS sync triggers to behave predictably.
    conn.pragma_update(None, "recursive_triggers", "ON")?;

    // Roughly 256 MiB of mmap and 32 MiB of page cache. The working set is the hot
    // end of the timeline plus one repo's worktree cache; this holds both without
    // being greedy on a laptop.
    conn.pragma_update(None, "mmap_size", 268_435_456i64)?;
    conn.pragma_update(None, "cache_size", -32_000i64)?;

    match mode {
        StoreMode::Writer => {
            // NORMAL rather than FULL: under WAL this risks losing the last
            // transaction on an OS crash, not corruption. The transaction at risk is
            // one burst's index rows, and the git objects are already fsynced, so the
            // snapshot itself survives and a rescan reconciles the index. Paying FULL
            // on every burst would cost more than that exposure is worth.
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            conn.pragma_update(None, "wal_autocheckpoint", 2_000i64)?;
            conn.busy_timeout(std::time::Duration::from_millis(5_000))?;
        }
        StoreMode::Reader => {
            conn.pragma_update(None, "query_only", "ON")?;
            conn.busy_timeout(std::time::Duration::from_millis(2_000))?;
        }
        StoreMode::ScratchReader => {
            // No `query_only`: it would refuse the temp tables this mode exists for.
            // The read-only open flag is what keeps the main database unwritable.
            conn.pragma_update(None, "temp_store", "MEMORY")?;
            conn.busy_timeout(std::time::Duration::from_millis(2_000))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_sets_foreign_keys_and_wal() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_writer(dir.path().join("engram.db")).unwrap();

        let fk: i64 = store
            .conn()
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            fk, 1,
            "cascades in the schema silently stop working without this"
        );

        let mode: String = store
            .conn()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[test]
    fn creates_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b/c/engram.db");
        let store = Store::open_writer(&nested).unwrap();
        assert!(store.path().exists());
    }

    #[test]
    fn reader_refuses_to_create_a_blank_database() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.db");
        assert!(Store::open_reader(&missing).is_err());
        assert!(
            !missing.exists(),
            "a reader must never conjure an empty index"
        );
    }

    #[test]
    fn scratch_reader_writes_temp_tables_but_never_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engram.db");
        drop(Store::open_writer(&path).unwrap());
        let scratch = Store::open_scratch_reader(&path).unwrap();
        let c = scratch.conn();
        c.execute_batch("CREATE TEMP TABLE scope(path TEXT); INSERT INTO scope VALUES('a');")
            .expect("the temp schema is writable");
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM temp.scope", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let err = c
            .execute("INSERT INTO meta(key, value) VALUES('x','y')", [])
            .unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("readonly"),
            "got: {err}"
        );
        // And the reason the plain reader is not enough: `query_only` refuses temp tables.
        let reader = Store::open_reader(&path).unwrap();
        assert!(
            reader
                .conn()
                .execute_batch("CREATE TEMP TABLE scope(path TEXT)")
                .is_err(),
            "query_only must refuse temp tables, or the scratch reader is unnecessary"
        );
    }

    #[test]
    fn reader_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engram.db");
        drop(Store::open_writer(&path).unwrap());

        let reader = Store::open_reader(&path).unwrap();
        let err = reader
            .conn()
            .execute("INSERT INTO meta(key, value) VALUES('x','y')", [])
            .unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("readonly"),
            "got: {err}"
        );
    }
}
