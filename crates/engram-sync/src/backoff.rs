//! Retry delays: exponential with "equal jitter".
//!
//! Attempt `n` waits `d/2 + rand(0, d/2)` with `d = min(cap, 1 s × 2^n)`. Half the delay is
//! guaranteed, so a server coming back is not hammered by every laptop at once, and the
//! random half spreads them out. The caller resets `n` on any acknowledged push.

use std::time::Duration;

/// The delay before attempt `attempt` (0-based), given a uniform `unit` in `[0, 1)`.
#[must_use]
pub fn delay(attempt: u32, cap: Duration, unit: f64) -> Duration {
    crate::guard::check();
    let base = Duration::from_secs(1)
        .checked_mul(2u32.saturating_pow(attempt.min(31)))
        .unwrap_or(cap);
    let d = base.min(cap);
    let half = d / 2;
    half + half.mul_f64(unit.clamp(0.0, 1.0))
}

/// A uniform value in `[0, 1)`, from std's per-process random hash keys and the clock. Not
/// cryptographic; jitter only needs to differ between laptops and between attempts.
#[must_use]
pub fn jitter() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    crate::guard::check();
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    // 53 random bits, the mantissa of an f64.
    (h.finish() >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: Duration = Duration::from_secs(15 * 60);

    #[test]
    fn delays_double_within_their_bounds_and_stop_at_the_cap() {
        for n in 0..40 {
            let d = Duration::from_secs(1u64 << n.min(20)).min(CAP);
            let lo = delay(n, CAP, 0.0);
            let hi = delay(n, CAP, 0.999_999);
            assert_eq!(lo, d / 2, "attempt {n}");
            assert!(
                hi < d + Duration::from_millis(1) && hi >= lo,
                "attempt {n}: {hi:?}"
            );
        }
        assert_eq!(delay(0, CAP, 0.0), Duration::from_millis(500));
        assert_eq!(delay(u32::MAX, CAP, 0.0), CAP / 2);
    }

    #[test]
    fn jitter_is_in_the_unit_interval() {
        for _ in 0..1_000 {
            let j = jitter();
            assert!((0.0..1.0).contains(&j), "{j}");
        }
    }
}
