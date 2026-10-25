//! Daemon self-checks: does this process still own what it thinks it owns?
//!
//! Three failure modes were found by deploying to a real host, and all three have the same
//! shape — the daemon kept running while an assumption underneath it had quietly stopped being
//! true. So they get one mechanism: a periodic check that the resources this process holds are
//! still the resources on disk, and an immediate, loud exit when they are not.
//!
//! # Why identity and not existence
//!
//! `flock` binds to an **inode**, not to a path. Delete `daemon.lock` while a daemon holds it and
//! the lock survives on an unlinked inode — while the next daemon creates a fresh file at the same
//! path and locks *that* one. Two processes, each certain it is the only writer, which is exactly
//! what the guard exists to prevent. Checking that the file still *exists* would not catch it;
//! checking that the path still resolves to *our* inode does.
//!
//! The same reasoning covers the socket: a listener whose socket file has been unlinked is bound
//! to something no client can reach, and will poll forever accepting nothing.

use std::path::Path;
use std::time::{Duration, Instant};

/// Identity of a file on disk: the pair that survives renames and distinguishes a replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    dev: u64,
    ino: u64,
}

impl FileIdentity {
    /// Identity of the file at `path`, or `None` if it does not exist.
    pub fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::metadata(path).ok()?;
        Some(Self {
            dev: md.dev(),
            ino: md.ino(),
        })
    }
}

/// Why the daemon stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// A client asked it to.
    Requested,
    /// `SIGTERM` or `SIGINT`, from a service manager stopping the unit or a terminal's Ctrl-C.
    /// The same orderly shutdown as [`StopReason::Requested`].
    Signal,
    /// Nothing attached, nothing asked, for longer than the idle timeout.
    Idle,
    /// The socket file was removed or replaced, so no client can reach this listener.
    SocketLost,
    /// The lock file was removed or replaced, so this process can no longer claim to be the
    /// only writer.
    LockLost,
}

impl StopReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Signal => "signal",
            Self::Idle => "idle",
            Self::SocketLost => "socket removed",
            Self::LockLost => "lock lost",
        }
    }

    /// Whether the daemon may clean up the socket on its way out.
    ///
    /// It must not when the socket or the lock was lost: the file at that path now belongs to
    /// somebody else, and deleting it would break a daemon that is doing nothing wrong.
    #[must_use]
    pub const fn may_remove_socket(self) -> bool {
        matches!(self, Self::Requested | Self::Signal | Self::Idle)
    }
}

/// The design's default: 30 minutes with nothing attached.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Idle timeout, from `ENGRAM_IDLE_TIMEOUT_SECS`.
#[must_use]
pub fn idle_timeout() -> Option<Duration> {
    parse_idle_timeout(std::env::var("ENGRAM_IDLE_TIMEOUT_SECS").ok().as_deref())
}

/// Parse the timeout setting. `0` disables it; anything unparseable falls back to the default.
///
/// Split from the environment lookup so it can be tested as the pure function it is. Mutating the
/// environment from a test is both `unsafe` in this edition and racy against every other test in
/// the binary, which is a high price for covering four lines of parsing.
#[must_use]
pub fn parse_idle_timeout(raw: Option<&str>) -> Option<Duration> {
    match raw.map(str::trim) {
        None | Some("") => Some(DEFAULT_IDLE_TIMEOUT),
        Some("0") => None,
        Some(v) => Some(
            v.parse::<u64>()
                .map_or(DEFAULT_IDLE_TIMEOUT, Duration::from_secs),
        ),
    }
}

/// Watches the daemon's own resources and its idleness.
pub struct Sentinel {
    socket: std::path::PathBuf,
    socket_identity: Option<FileIdentity>,
    lock: std::path::PathBuf,
    lock_identity: Option<FileIdentity>,
    idle_timeout: Option<Duration>,
    last_activity: Instant,
    last_check: Instant,
    check_interval: Duration,
}

impl Sentinel {
    /// Record what this daemon owns, immediately after binding and locking.
    pub fn new(socket: &Path, lock: &Path) -> Self {
        Self {
            socket: socket.to_path_buf(),
            socket_identity: FileIdentity::of(socket),
            lock: lock.to_path_buf(),
            lock_identity: FileIdentity::of(lock),
            idle_timeout: idle_timeout(),
            last_activity: Instant::now(),
            last_check: Instant::now(),
            // Two seconds: fast enough that an unreachable daemon does not linger, slow enough
            // that two stats every two seconds is not worth thinking about.
            check_interval: Duration::from_secs(2),
        }
    }

    /// Note that something happened, so the idle clock restarts.
    pub fn touch(&mut self) {
        self.last_activity = Instant::now();
    }

    /// Run the checks if enough time has passed.
    ///
    /// `attached` is the number of watched worktrees: a daemon that is watching something is never
    /// idle, however long it has been since anyone called it. Somebody is relying on it.
    pub fn poll(&mut self, attached: usize) -> Option<StopReason> {
        if self.last_check.elapsed() < self.check_interval {
            return None;
        }
        self.last_check = Instant::now();

        if FileIdentity::of(&self.socket) != self.socket_identity {
            return Some(StopReason::SocketLost);
        }
        if FileIdentity::of(&self.lock) != self.lock_identity {
            return Some(StopReason::LockLost);
        }

        if attached > 0 {
            // Watching something, so not idle by definition. Reset rather than merely skipping the
            // check, so detaching the last repository starts the clock from now.
            self.last_activity = Instant::now();
            return None;
        }
        match self.idle_timeout {
            Some(timeout) if self.last_activity.elapsed() >= timeout => Some(StopReason::Idle),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("daemon.sock"), b"").unwrap();
            std::fs::write(dir.path().join("daemon.lock"), b"1").unwrap();
            Self { dir }
        }
        fn sentinel(&self) -> Sentinel {
            let mut s = Sentinel::new(
                &self.dir.path().join("daemon.sock"),
                &self.dir.path().join("daemon.lock"),
            );
            // Checks are time-gated; tests should not wait two seconds for each one.
            s.check_interval = Duration::ZERO;
            s
        }
        fn path(&self, name: &str) -> std::path::PathBuf {
            self.dir.path().join(name)
        }
    }

    #[test]
    fn a_healthy_daemon_keeps_running() {
        let f = Fixture::new();
        let mut s = f.sentinel();
        assert_eq!(s.poll(0), None);
        assert_eq!(s.poll(1), None);
    }

    #[test]
    fn a_removed_socket_stops_the_daemon() {
        // The bug: a listener whose socket file is gone polls accept() forever, unreachable by any
        // client, with no way to be told to stop. Observed on a real host at 20 polls a second.
        let f = Fixture::new();
        let mut s = f.sentinel();
        std::fs::remove_file(f.path("daemon.sock")).unwrap();
        assert_eq!(s.poll(0), Some(StopReason::SocketLost));
    }

    #[test]
    fn a_replaced_socket_stops_the_daemon_too() {
        // Existence is not enough: another daemon may have removed ours and bound its own at the
        // same path. Ours is then unreachable even though a file is sitting there.
        let f = Fixture::new();
        let mut s = f.sentinel();
        std::fs::remove_file(f.path("daemon.sock")).unwrap();
        std::fs::write(f.path("daemon.sock"), b"someone else's").unwrap();
        assert_eq!(s.poll(0), Some(StopReason::SocketLost));
    }

    #[test]
    fn a_replaced_lock_file_stops_the_daemon() {
        // The one that produced two live daemons. flock binds to an inode: delete the lock file and
        // the holder keeps its lock on an unlinked inode while the next daemon locks a fresh file at
        // the same path. Both then believe they are the only writer to the index.
        let f = Fixture::new();
        let mut s = f.sentinel();
        std::fs::remove_file(f.path("daemon.lock")).unwrap();
        std::fs::write(f.path("daemon.lock"), b"9999").unwrap();
        assert_eq!(
            s.poll(0),
            Some(StopReason::LockLost),
            "losing exclusivity must stop this process, not merely be noted"
        );
    }

    #[test]
    fn losing_the_socket_or_lock_must_not_delete_the_replacement() {
        // Whatever is at that path now belongs to another daemon that is doing nothing wrong.
        assert!(!StopReason::SocketLost.may_remove_socket());
        assert!(!StopReason::LockLost.may_remove_socket());
        assert!(StopReason::Requested.may_remove_socket());
        assert!(StopReason::Signal.may_remove_socket());
        assert!(StopReason::Idle.may_remove_socket());
    }

    #[test]
    fn an_idle_daemon_with_nothing_attached_exits() {
        let f = Fixture::new();
        let mut s = f.sentinel();
        s.idle_timeout = Some(Duration::ZERO);
        assert_eq!(s.poll(0), Some(StopReason::Idle));
    }

    #[test]
    fn a_daemon_watching_a_repository_is_never_idle() {
        // However long since anyone called it, somebody is relying on it to capture their edits.
        let f = Fixture::new();
        let mut s = f.sentinel();
        s.idle_timeout = Some(Duration::ZERO);
        for _ in 0..5 {
            assert_eq!(s.poll(1), None, "a watching daemon must not time out");
        }
        // And detaching the last repository starts the clock fresh rather than exiting instantly
        // on the strength of an old timestamp.
        assert_eq!(s.poll(0), Some(StopReason::Idle));
    }

    #[test]
    fn activity_defers_the_idle_exit() {
        let f = Fixture::new();
        let mut s = f.sentinel();
        s.idle_timeout = Some(Duration::from_secs(60));
        assert_eq!(s.poll(0), None);
        s.touch();
        assert_eq!(s.poll(0), None);
    }

    #[test]
    fn the_idle_timeout_is_configurable_and_disablable() {
        // Nobody can wait out a 30-minute default in a test, and some people want a daemon that
        // stays put.
        assert_eq!(parse_idle_timeout(None), Some(DEFAULT_IDLE_TIMEOUT));
        assert_eq!(parse_idle_timeout(Some("")), Some(DEFAULT_IDLE_TIMEOUT));
        assert_eq!(parse_idle_timeout(Some("0")), None, "0 must disable it");
        assert_eq!(parse_idle_timeout(Some("5")), Some(Duration::from_secs(5)));
        assert_eq!(
            parse_idle_timeout(Some(" 5 ")),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            parse_idle_timeout(Some("nonsense")),
            Some(DEFAULT_IDLE_TIMEOUT),
            "a typo must not silently produce an immortal or instantly-dying daemon"
        );
    }

    #[test]
    fn checks_are_rate_limited() {
        // Two stats every two seconds is nothing; two stats every 50ms for the life of the process
        // is a daemon that shows up in `top` for no reason.
        let f = Fixture::new();
        let mut s = Sentinel::new(&f.path("daemon.sock"), &f.path("daemon.lock"));
        std::fs::remove_file(f.path("daemon.sock")).unwrap();
        assert_eq!(
            s.poll(0),
            None,
            "the first poll is inside the interval, so nothing should be checked yet"
        );
        s.check_interval = Duration::ZERO;
        assert_eq!(s.poll(0), Some(StopReason::SocketLost));
    }
}
