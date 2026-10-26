//! Time, in epoch microseconds like every table (design §7.6).
//!
//! Every database statement that compares against "now" takes it as a parameter from a
//! [`Clock`], never from Postgres `now()`, so expiry, idle limits and pruning can be tested
//! with an injected clock. The injected clock ([`TestClock`]) and the constructor that
//! accepts one exist only under `cfg(any(test, feature = "testing"))`: a default build has
//! [`SystemClock`] and nothing else (design §13.0, threat model T42b).

pub trait Clock: Send + Sync + 'static {
    /// Microseconds since the Unix epoch.
    fn now_micros(&self) -> i64;
}

/// The wall clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_micros(&self) -> i64 {
        engram_core::Micros::now().0
    }
}

pub const MICROS_PER_SEC: i64 = 1_000_000;

#[must_use]
pub const fn secs(n: i64) -> i64 {
    n.saturating_mul(MICROS_PER_SEC)
}

#[cfg(any(test, feature = "testing"))]
pub use test_clock::TestClock;

#[cfg(any(test, feature = "testing"))]
mod test_clock {
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::Clock;

    /// A clock the test moves by hand.
    #[derive(Debug)]
    pub struct TestClock(AtomicI64);

    impl TestClock {
        #[must_use]
        pub const fn new(start_micros: i64) -> Self {
            Self(AtomicI64::new(start_micros))
        }

        /// Starts at the current wall-clock time, so pushed timestamps validate.
        #[must_use]
        pub fn starting_now() -> Self {
            Self::new(engram_core::Micros::now().0)
        }

        pub fn set(&self, micros: i64) {
            self.0.store(micros, Ordering::SeqCst);
        }

        pub fn advance_secs(&self, secs: i64) {
            self.0.fetch_add(super::secs(secs), Ordering::SeqCst);
        }
    }

    impl Clock for TestClock {
        fn now_micros(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
    }
}
