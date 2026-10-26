//! In-memory rate limits (design §7.9, R-SEC-5, threat model T16, T18, T19, T29).
//!
//! Token buckets in a `Mutex<HashMap>`, one process, so no shared store is needed. Each
//! limiter refills `per_minute` tokens a minute up to `per_minute`; over the limit the caller
//! answers 429 with `Retry-After` (whole seconds until a token is back). Idle buckets are
//! pruned once a minute. A limiter that refuses logs one `warn` per minute with the count,
//! never per request, so a flood does not become a log flood.
//!
//! The device-code limiter is one shared budget for the user-code lookup and the decision
//! route, per session **and** per IP, plus the unknown-code lockout: the fifth lookup or
//! decision in a 10-minute window whose code matches no pending row locks both routes for
//! that session for 10 minutes.
//!
//! Times are the injected clock's microseconds, so tests move time instead of sleeping.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::clock::secs;
use crate::config::Limits;

const MINUTE: i64 = 60_000_000;

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    last: i64,
}

#[derive(Debug)]
struct State {
    buckets: HashMap<String, Bucket>,
    last_prune: i64,
    last_warn: Option<i64>,
    refused_since_warn: u64,
}

/// One token-bucket limiter.
#[derive(Debug)]
pub struct Limiter {
    name: &'static str,
    per_minute: u32,
    state: Mutex<State>,
}

impl Limiter {
    #[must_use]
    pub fn new(name: &'static str, per_minute: u32) -> Self {
        Self {
            name,
            per_minute: per_minute.max(1),
            state: Mutex::new(State {
                buckets: HashMap::new(),
                last_prune: 0,
                last_warn: None,
                refused_since_warn: 0,
            }),
        }
    }

    fn rate_per_micro(&self) -> f64 {
        f64::from(self.per_minute) / MINUTE as f64
    }

    /// Take one token for `key`. `Err(retry_after_secs)` when there is none.
    pub fn check(&self, key: &str, now: i64) -> Result<(), u64> {
        let cap = f64::from(self.per_minute);
        let rate = self.rate_per_micro();
        let mut s = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if now - s.last_prune >= MINUTE {
            s.last_prune = now;
            s.buckets.retain(|_, b| {
                let refilled = (b.tokens + (now - b.last).max(0) as f64 * rate).min(cap);
                refilled < cap
            });
        }
        let b = s.buckets.entry(key.to_owned()).or_insert(Bucket {
            tokens: cap,
            last: now,
        });
        b.tokens = (b.tokens + (now - b.last).max(0) as f64 * rate).min(cap);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            return Ok(());
        }
        let wait_micros = (1.0 - b.tokens) / rate;
        let retry = ((wait_micros / 1_000_000.0).ceil() as u64).max(1);
        s.refused_since_warn += 1;
        if s.last_warn.is_none_or(|t| now - t >= MINUTE) {
            let refused = s.refused_since_warn;
            s.last_warn = Some(now);
            s.refused_since_warn = 0;
            drop(s);
            tracing::warn!(
                limiter = self.name,
                refused,
                "rate limit reached; answering 429"
            );
        }
        Err(retry)
    }
}

#[derive(Debug, Clone, Copy)]
struct Misses {
    window_start: i64,
    count: u32,
    locked_until: Option<i64>,
}

/// Lookups and decisions of user codes (design §7.9).
#[derive(Debug)]
pub struct DeviceCodeLimiter {
    per_session: Limiter,
    per_ip: Limiter,
    misses: Mutex<HashMap<String, Misses>>,
}

pub const LOCKOUT_MISSES: u32 = 5;
pub const LOCKOUT_SECS: i64 = 600;

impl DeviceCodeLimiter {
    #[must_use]
    pub fn new(per_session: u32, per_ip: u32) -> Self {
        Self {
            per_session: Limiter::new("device_code_session", per_session),
            per_ip: Limiter::new("device_code_ip", per_ip),
            misses: Mutex::new(HashMap::new()),
        }
    }

    /// A session that is locked out gets the remaining lockout; otherwise both budgets must
    /// have a token.
    pub fn check(&self, session: &str, ip: &str, now: i64) -> Result<(), u64> {
        {
            let m = self
                .misses
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(until) = m.get(session).and_then(|x| x.locked_until)
                && until > now
            {
                return Err(u64::try_from((until - now + 999_999) / 1_000_000)
                    .unwrap_or(1)
                    .max(1));
            }
        }
        self.per_session.check(session, now)?;
        self.per_ip.check(ip, now)
    }

    /// Record a code that matched no pending row. True when this miss starts a lockout (the
    /// caller then logs and audits it once).
    pub fn miss(&self, session: &str, now: i64) -> bool {
        let mut m = self
            .misses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        m.retain(|_, x| {
            now - x.window_start < secs(LOCKOUT_SECS) || x.locked_until.is_some_and(|u| u > now)
        });
        let e = m.entry(session.to_owned()).or_insert(Misses {
            window_start: now,
            count: 0,
            locked_until: None,
        });
        if now - e.window_start >= secs(LOCKOUT_SECS) && e.locked_until.is_none_or(|u| u <= now) {
            *e = Misses {
                window_start: now,
                count: 0,
                locked_until: None,
            };
        }
        e.count += 1;
        if e.count == LOCKOUT_MISSES {
            e.locked_until = Some(now + secs(LOCKOUT_SECS));
            return true;
        }
        false
    }
}

/// Every limiter the server has.
#[derive(Debug)]
pub struct RateLimits {
    /// Login start and callback, per IP.
    pub login: Limiter,
    /// `device/authorize`, per IP.
    pub device_authorize: Limiter,
    /// Push, per device.
    pub push: Limiter,
    pub device_code: DeviceCodeLimiter,
}

impl RateLimits {
    #[must_use]
    pub fn new(l: &Limits) -> Self {
        Self {
            login: Limiter::new("login", l.login_per_minute),
            device_authorize: Limiter::new("device_authorize", l.device_authorize_per_minute),
            push: Limiter::new("push", l.push_per_minute),
            device_code: DeviceCodeLimiter::new(
                l.device_lookup_per_minute_session,
                l.device_lookup_per_minute_ip,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_800_000_000_000_000;

    #[test]
    fn a_bucket_allows_its_budget_then_refuses_with_a_retry_hint() {
        let l = Limiter::new("t", 60);
        for _ in 0..60 {
            assert!(l.check("k", T0).is_ok());
        }
        assert_eq!(l.check("k", T0), Err(1));
        assert!(l.check("other", T0).is_ok(), "keys are independent");
        assert!(
            l.check("k", T0 + 1_000_000).is_ok(),
            "one token per second at 60/min"
        );
        assert!(l.check("k", T0 + 1_000_000).is_err());
    }

    #[test]
    fn a_slow_limiter_reports_the_real_wait() {
        let l = Limiter::new("t", 10);
        for _ in 0..10 {
            l.check("ip", T0).unwrap();
        }
        assert_eq!(l.check("ip", T0), Err(6));
        assert!(l.check("ip", T0 + secs(6)).is_ok());
    }

    #[test]
    fn idle_full_buckets_are_pruned() {
        let l = Limiter::new("t", 5);
        l.check("a", T0).unwrap();
        l.check("b", T0 + secs(120)).unwrap();
        let s = l.state.lock().unwrap();
        assert!(!s.buckets.contains_key("a"), "a refilled and was pruned");
        assert!(s.buckets.contains_key("b"));
    }

    #[test]
    fn the_device_code_budget_is_shared_per_session_and_per_ip() {
        let d = DeviceCodeLimiter::new(10, 30);
        for _ in 0..10 {
            d.check("s1", "ip", T0).unwrap();
        }
        assert!(d.check("s1", "ip", T0).is_err(), "eleventh in a minute");
        for s in ["s2", "s3"] {
            for _ in 0..10 {
                d.check(s, "ip", T0).unwrap();
            }
        }
        assert!(d.check("s4", "ip", T0).is_err(), "the IP's 30 are spent");
    }

    #[test]
    fn five_misses_lock_a_session_for_ten_minutes() {
        let d = DeviceCodeLimiter::new(100, 100);
        for i in 0..4 {
            assert!(!d.miss("s", T0 + i));
        }
        assert!(d.miss("s", T0 + 4), "the fifth miss starts the lockout");
        assert_eq!(d.check("s", "ip", T0 + 5), Err(600));
        assert!(d.check("other", "ip", T0 + 5).is_ok());
        assert!(d.check("s", "ip", T0 + 4 + secs(599)).is_err());
        assert!(d.check("s", "ip", T0 + 4 + secs(600)).is_ok());
        assert!(
            !d.miss("s", T0 + secs(700)),
            "a new window starts after the lockout"
        );
    }

    #[test]
    fn misses_spread_over_more_than_ten_minutes_do_not_lock() {
        let d = DeviceCodeLimiter::new(100, 100);
        for i in 0..4 {
            assert!(!d.miss("s", T0 + i * secs(200)));
        }
        assert!(
            !d.miss("s", T0 + secs(900)),
            "the window restarted at 600 s"
        );
    }
}
