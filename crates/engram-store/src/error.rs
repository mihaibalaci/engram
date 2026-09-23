//! Store errors.

use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("domain: {0}")]
    Core(#[from] engram_core::Error),

    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    /// The database was written by a newer build. Refusing is the only safe move —
    /// an older binary applying assumptions to a newer schema is how indexes get
    /// silently corrupted, and this database is the only record of where the
    /// restore points are.
    #[error(
        "database schema is version {found}, this build supports {supported}. \
         Upgrade engram, or move {path} aside to start fresh."
    )]
    SchemaTooNew {
        found: u32,
        supported: u32,
        path: String,
    },

    #[error("migration {version} ({name}) failed: {source}")]
    Migration {
        version: u32,
        name: &'static str,
        #[source]
        source: rusqlite::Error,
    },

    /// Guards the measured rule in `docs/DESIGN-PHASE1.md` §3: the timeline view's
    /// rollups are per-row, so an unbounded select degrades without bound.
    #[error("page limit {requested} exceeds the maximum of {max}")]
    PageLimitTooLarge { requested: u32, max: u32 },

    #[error("sqlite build lacks required feature: {0}")]
    MissingSqliteFeature(&'static str),
}
