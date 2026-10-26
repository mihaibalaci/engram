//! Postgres access: the pool, error mapping, and the modules that own each kind of write.
//!
//! One `deadpool-postgres` pool per process. Acquiring a connection waits at most 5 s; a
//! timeout or a lost connection is a 503 with `Retry-After: 5` to the caller (design §7.8),
//! logged at `error` at most once per 30 s with a count, so a database outage does not turn
//! into a log flood. Every statement is parameterized (threat model T38); no SQL text is
//! ever built from input.

pub mod admin;
pub mod audit;
pub mod migrate;
pub mod provision;
pub mod read;
pub mod write;

use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod, Runtime};
use tokio_postgres::NoTls;

use crate::config::Database;

pub use deadpool_postgres::{GenericClient, Object, Transaction};

/// How long a request waits for a pooled connection before it gets a 503.
pub const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// A database failure. The text is for the log; it never contains a parameter value
/// (tokio-postgres errors carry the server's message and SQLSTATE, not bound values).
#[derive(Debug)]
pub struct DbError(pub String);

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DbError {}

impl From<tokio_postgres::Error> for DbError {
    fn from(e: tokio_postgres::Error) -> Self {
        Self(match e.as_db_error() {
            Some(db) => format!("{} ({})", db.message(), db.code().code()),
            None => e.to_string(),
        })
    }
}

impl From<deadpool_postgres::PoolError> for DbError {
    fn from(e: deadpool_postgres::PoolError) -> Self {
        Self(format!("connection pool: {e}"))
    }
}

/// `tokio_postgres::Config` for `[database]`.
#[must_use]
pub fn pg_config(d: &Database) -> tokio_postgres::Config {
    let mut c = tokio_postgres::Config::new();
    c.host(&d.host)
        .port(d.port)
        .user(&d.user)
        .dbname(&d.dbname)
        .application_name("engram-server")
        .connect_timeout(ACQUIRE_TIMEOUT);
    if let Some(p) = &d.password {
        c.password(p.expose());
    }
    c
}

/// Build the pool. Connects lazily; the first use reports a bad address or password.
pub fn pool(d: &Database) -> Result<Pool, DbError> {
    pool_from(pg_config(d), d.pool_size)
}

pub fn pool_from(cfg: tokio_postgres::Config, size: usize) -> Result<Pool, DbError> {
    let mgr = Manager::from_config(
        cfg,
        NoTls,
        ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    );
    Pool::builder(mgr)
        .max_size(size)
        .runtime(Runtime::Tokio1)
        .wait_timeout(Some(ACQUIRE_TIMEOUT))
        .create_timeout(Some(ACQUIRE_TIMEOUT))
        .recycle_timeout(Some(ACQUIRE_TIMEOUT))
        .build()
        .map_err(|e| DbError(format!("connection pool: {e}")))
}

/// Rate-limits the `error` line for runtime database failures: the first failure in a
/// 30 s window is logged with the count of those suppressed since the last line.
#[derive(Debug)]
pub struct ErrorLog {
    inner: Mutex<(Option<Instant>, u64)>,
}

impl Default for ErrorLog {
    fn default() -> Self {
        Self {
            inner: Mutex::new((None, 0)),
        }
    }
}

impl ErrorLog {
    pub fn record(&self, what: &str, e: &DbError) {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        let due =
            g.0.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(30));
        if due {
            let suppressed = g.1;
            *g = (Some(now), 0);
            drop(g);
            tracing::error!(what, error = %e, suppressed, "database error; answering 503");
        } else {
            g.1 += 1;
        }
    }
}

/// SQLSTATE 23505 on the named constraint.
#[must_use]
pub fn is_unique_violation(e: &tokio_postgres::Error, constraint: &str) -> bool {
    e.as_db_error().is_some_and(|db| {
        db.code() == &tokio_postgres::error::SqlState::UNIQUE_VIOLATION
            && db.constraint() == Some(constraint)
    })
}
