//! Timestamps.
//!
//! One unit everywhere: microseconds since the Unix epoch, UTC, as `i64`.
//! Recorded in `meta.time_unit` so the value is discoverable from the database
//! itself rather than from tribal knowledge.
//!
//! Microseconds, not milliseconds: bursts are debounced at 1200 ms and their
//! constituent events arrive milliseconds apart, so millisecond resolution would
//! collapse orderings we need. Not nanoseconds: `i64` nanoseconds overflows in 2262
//! and buys nothing, since the filesystem stat data we compare against is the
//! precise clock that matters (and `worktree_cache.mtime_ns` keeps its native
//! nanoseconds for exactly that reason).

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Micros(pub i64);

impl Micros {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub fn now() -> Self {
        let d = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        // Saturating rather than panicking: a machine with a badly wrong clock should
        // still be able to take a snapshot. Ordering degrades; data does not.
        Self(i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
    }

    #[must_use]
    pub const fn from_millis(ms: i64) -> Self {
        Self(ms.saturating_mul(1_000))
    }

    #[must_use]
    pub const fn as_millis(self) -> i64 {
        self.0 / 1_000
    }

    #[must_use]
    pub const fn saturating_sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }

    /// Elapsed microseconds since `earlier`, clamped at zero.
    ///
    /// Clamped because the wall clock can move backwards (NTP step, suspend/resume)
    /// and a negative duration in the burst state machine would be a live-lock.
    #[must_use]
    pub const fn since(self, earlier: Self) -> u64 {
        let d = self.0 - earlier.0;
        if d < 0 { 0 } else { d as u64 }
    }
}

impl fmt::Display for Micros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(feature = "sql")]
impl rusqlite::ToSql for Micros {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(rusqlite::types::ToSqlOutput::from(self.0))
    }
}

#[cfg(feature = "sql")]
impl rusqlite::types::FromSql for Micros {
    fn column_result(v: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        v.as_i64().map(Micros)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_plausible() {
        // Sept 2026 is comfortably inside this window; catches a unit mix-up
        // (seconds or nanoseconds pretending to be micros).
        let now = Micros::now().0;
        assert!(now > 1_700_000_000_000_000, "too small: wrong unit?");
        assert!(now < 3_000_000_000_000_000, "too large: wrong unit?");
    }

    #[test]
    fn since_never_goes_negative() {
        let early = Micros(1_000);
        let late = Micros(5_000);
        assert_eq!(late.since(early), 4_000);
        // Clock stepped backwards mid-burst: must be zero, not a huge u64.
        assert_eq!(early.since(late), 0);
    }
}
