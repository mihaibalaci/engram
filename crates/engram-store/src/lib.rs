//! Engram's SQLite index.
//!
//! The only module in the tree that knows SQL. Everything else goes through typed
//! calls, so the schema can change without rippling.
//!
//! Concurrency model, from `docs/DESIGN-PHASE1.md` §11: exactly one writer
//! connection owned by the daemon, plus read-only connections that are concurrent
//! under WAL. Clients never open this file — they speak JSON-RPC. That single-writer
//! shape is why an embedded engine is the right choice here rather than a constraint
//! to route around (decision #1).

pub mod error;
pub mod migrate;
pub mod open;
pub mod queries;
pub mod restores;

pub use error::{Error, Result};
pub use migrate::{MIGRATIONS, SCHEMA_VERSION, applied_version, migrate};
pub use open::{Store, StoreMode};
pub use queries::{MAX_PAGE_LIMIT, Page, TimelineCursor};
pub use restores::{InterruptedRestore, SqliteRestoreJournal, find_interrupted, last_applied};
