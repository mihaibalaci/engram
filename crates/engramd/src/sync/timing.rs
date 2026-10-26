//! Every interval the sync thread uses, in one struct (design §5.6).

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Upper bound of the transient-failure backoff.
    pub backoff_cap: Duration,
    /// Retry interval after the server refused the batch format or the URL looked wrong.
    pub misconfigured_retry: Duration,
    /// How often a device whose user the server refused (403) checks whether it may resume.
    pub refused_probe: Duration,
    /// How often a repository the server disabled is probed with one event.
    pub disabled_probe: Duration,
    /// How often a repository's hotspots summary is recomputed.
    pub view_interval: Duration,
    /// Sleep when there is nothing to send.
    pub idle_poll: Duration,
    /// Sleep between full batches while catching up (60 requests a minute, the server's limit).
    pub catch_up: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            backoff_cap: Duration::from_secs(15 * 60),
            misconfigured_retry: Duration::from_secs(15 * 60),
            refused_probe: Duration::from_secs(3_600),
            disabled_probe: Duration::from_secs(6 * 3_600),
            view_interval: Duration::from_secs(6 * 3_600),
            idle_poll: Duration::from_secs(15),
            catch_up: Duration::from_secs(1),
        }
    }
}

impl Timing {
    /// Short intervals so daemon integration tests can watch a probe happen: 1 s idle poll,
    /// 2 s for every interval of 15 minutes or more, a 2 s backoff cap. The 6-hourly view
    /// summary keeps its interval (review LOW-7): a test that wants one gets it at opt-in, and a
    /// summary every two seconds would be CPU the capture timing tests would then measure.
    #[must_use]
    pub fn fast() -> Self {
        let d = Self::default();
        Self {
            backoff_cap: Duration::from_secs(2),
            misconfigured_retry: Duration::from_secs(2),
            refused_probe: Duration::from_secs(2),
            disabled_probe: Duration::from_secs(2),
            view_interval: d.view_interval,
            idle_poll: Duration::from_secs(1),
            catch_up: d.catch_up,
        }
    }

    /// The timing for this process. Debug builds honour `ENGRAM_SYNC_FAST_TIMERS=1`; a release
    /// build contains no code that reads the variable.
    #[must_use]
    pub fn for_process() -> Self {
        #[cfg(debug_assertions)]
        if std::env::var("ENGRAM_SYNC_FAST_TIMERS").as_deref() == Ok("1") {
            return Self::fast();
        }
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_timers_shorten_the_long_intervals_but_not_the_view_summary() {
        let (d, f) = (Timing::default(), Timing::fast());
        assert_eq!(d.refused_probe, Duration::from_secs(3_600));
        assert_eq!(d.idle_poll, Duration::from_secs(15));
        assert_eq!(f.refused_probe, Duration::from_secs(2));
        assert_eq!(f.misconfigured_retry, Duration::from_secs(2));
        assert_eq!(f.disabled_probe, Duration::from_secs(2));
        assert_eq!(f.idle_poll, Duration::from_secs(1));
        assert_eq!(f.view_interval, d.view_interval, "review LOW-7");
    }
}
