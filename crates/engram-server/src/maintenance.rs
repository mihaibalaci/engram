//! Background pruning (design §7.1, threat model T19).
//!
//! One task, every 10 minutes, one transaction:
//!
//! - login flows past their expiry;
//! - sessions past their absolute expiry or idle limit;
//! - device codes more than a day past expiry (kept that long so a late poll still gets
//!   `expired_token` rather than `invalid_grant`);
//! - device-rejection markers older than two hours (they only de-duplicate audit rows within
//!   an hour).
//!
//! A failure is logged at `warn` and retried at the next tick; it never stops the server.
//! No audit row: nothing user-visible changes.

use std::time::Duration;

use tokio::task::JoinHandle;

use crate::clock::secs;
use crate::db::DbError;
use crate::http::AppState;

pub const INTERVAL: Duration = Duration::from_secs(600);
/// Expired device codes are kept this long.
pub const DEVICE_CODE_GRACE_SECS: i64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pruned {
    pub login_flows: u64,
    pub sessions: u64,
    pub device_codes: u64,
    pub rejection_markers: u64,
}

/// One pruning pass at the state's clock.
pub async fn tick(st: &AppState) -> Result<Pruned, DbError> {
    let now = st.now();
    let idle = secs(st.cfg.limits.session_idle_secs);
    let hour = now / secs(3_600);
    let mut c = st.db.get().await?;
    let tx = c.transaction().await?;
    let p = Pruned {
        login_flows: tx
            .execute("DELETE FROM login_flows WHERE expires_at < $1", &[&now])
            .await?,
        sessions: tx
            .execute(
                "DELETE FROM sessions WHERE expires_at < $1 OR last_seen_at < $2",
                &[&now, &(now - idle)],
            )
            .await?,
        device_codes: tx
            .execute(
                "DELETE FROM device_codes WHERE expires_at < $1",
                &[&(now - secs(DEVICE_CODE_GRACE_SECS))],
            )
            .await?,
        rejection_markers: tx
            .execute(
                "DELETE FROM audit_rejection_seen WHERE hour < $1",
                &[&(hour - 2)],
            )
            .await?,
    };
    tx.commit().await?;
    Ok(p)
}

/// Run [`tick`] every [`INTERVAL`], first after one interval.
pub fn spawn(st: AppState) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut every = tokio::time::interval_at(tokio::time::Instant::now() + INTERVAL, INTERVAL);
        loop {
            every.tick().await;
            match tick(&st).await {
                Ok(p) => tracing::debug!(?p, "pruned"),
                Err(e) => tracing::warn!(error = %e, "pruning failed; retrying at the next tick"),
            }
        }
    })
}
