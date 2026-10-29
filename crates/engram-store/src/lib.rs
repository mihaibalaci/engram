//! Engram's SQLite index.
//!
//! Owns the schema and the queries whose shape is load-bearing: the restore journal,
//! retention, the timeline page. Everything here goes through typed calls, so the
//! schema can change without rippling.
//!
//! Concurrency model, from `docs/DESIGN-PHASE1.md` §11: exactly one writer
//! connection owned by the daemon, plus read-only connections that are concurrent
//! under WAL. Clients never open this file — they speak JSON-RPC. That single-writer
//! shape is why an embedded engine is the right choice here rather than a constraint
//! to route around (decision #1).

pub mod churn;
pub mod cochange;
pub mod error;
pub mod imports;
pub mod migrate;
pub mod notices;
pub mod open;
pub mod outbox;
pub mod queries;
pub mod restores;
pub mod retention;
pub mod runs;
pub mod sync_config;
pub mod sync_rows;

pub use churn::{BurstChurn, FANOUT_MAX_PAIRS, Fanout};
pub use cochange::{
    Coupling, Neighbourhood, Options as CoChangeOptions, Pair, PairOptions, PairSet, Risk, pairs,
    risk_of,
};
pub use error::{Error, Result};
pub use imports::{
    Coverage, EDGES_INTO_LIMIT, EdgesInto, ImportEdge, MAP_MAX_EDGES, ScanRow, ScanState,
};
pub use migrate::{MIGRATIONS, SCHEMA_VERSION, applied_version, migrate};
pub use notices::{MAX_DELIVERIES, Notice};
pub use open::{Store, StoreMode};
pub use queries::{MAX_PAGE_LIMIT, Page, TimelineCursor};
pub use restores::{
    InterruptedRestore, LastRestore, RestoreLabel, SqliteRestoreJournal, find_interrupted,
    last_applied, last_restore, restore_op_paths,
};
pub use retention::{Candidate as GcCandidate, Kept, Policy as RetentionPolicy, Survey};
