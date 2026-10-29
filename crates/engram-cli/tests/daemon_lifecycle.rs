//! Daemon lifecycle, against real processes.
//!
//! These three behaviours were all found by deploying to a remote host, and none of them is
//! observable from a unit test: each is about whether a live process notices something and exits.
//! `lifecycle.rs` unit-tests the decision; this tests that the decision reaches the process.

mod harness;

use std::time::{Duration, Instant};

use harness::Harness;

/// Wait for a pid to disappear.
fn wait_for_exit(pid: u32, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if !harness::process_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn stop_actually_stops_the_daemon() {
    // It used to report "Daemon stopped." while the process carried on: the accept loop blocked
    // until the next connection arrived, so the shutdown flag went unnoticed. Four orphaned daemons
    // in one test run before this was caught.
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);

    let pid = h.daemon_pid().expect("daemon should be running after init");
    assert!(harness::process_alive(pid));

    h.ok(&["stop"]);
    assert!(
        wait_for_exit(pid, Duration::from_secs(10)),
        "the daemon reported stopping but pid {pid} is still alive"
    );
}

#[test]
fn a_daemon_whose_socket_is_removed_exits() {
    // The bug seen on the remote host: one daemon shut down and deleted the socket, and a second
    // kept polling accept() on its own now-unlinked listener at 20 polls a second — unreachable by
    // any client, with nothing able to tell it to stop.
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);

    let pid = h.daemon_pid().expect("daemon running");
    std::fs::remove_file(h.state().join("daemon.sock")).expect("remove socket");

    assert!(
        wait_for_exit(pid, Duration::from_secs(15)),
        "a daemon with no socket cannot be reached, so it must not keep running (pid {pid})"
    );
}

#[test]
fn a_daemon_that_loses_its_lock_exits_without_deleting_the_replacement() {
    // `flock` binds to an inode. Deleting the lock file leaves the holder locked to an unlinked
    // inode while the next daemon locks a fresh file at the same path — two processes, each certain
    // it is the only writer to the index. That happened for real, on the deployed host, because a
    // cleanup command removed the lock file.
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);

    let pid = h.daemon_pid().expect("daemon running");
    let lock = h.state().join("daemon.lock");

    // Exactly what broke it: remove and replace, as another process taking over would.
    std::fs::remove_file(&lock).expect("remove lock");
    std::fs::write(&lock, b"99999 0.0.0\n").expect("write replacement lock");

    assert!(
        wait_for_exit(pid, Duration::from_secs(15)),
        "a daemon that can no longer claim exclusivity must exit (pid {pid})"
    );

    // And it must leave the replacement alone: that file belongs to whoever put it there.
    assert!(
        lock.exists(),
        "the replacement lock file was deleted by the exiting daemon"
    );
    assert_eq!(
        std::fs::read_to_string(&lock).unwrap(),
        "99999 0.0.0\n",
        "the replacement lock file was overwritten"
    );
}

#[test]
fn an_idle_daemon_exits_but_a_watching_one_does_not() {
    // §2 of the design: exit after the idle timeout, never while a repository is attached. The
    // timeout was specified and never implemented, so an idle daemon lived forever.
    let watching = Harness::new().with_idle_timeout_secs(3);
    watching.write("a.rs", "fn main() {}\n");
    watching.ok(&["init"]);
    let watching_pid = watching.daemon_pid().expect("daemon running");

    // A second daemon, its own state directory, with nothing attached.
    let idle = Harness::new().with_idle_timeout_secs(3);
    idle.ok(&["status"]);
    let idle_pid = idle.daemon_pid().expect("daemon running");

    assert!(
        wait_for_exit(idle_pid, Duration::from_secs(20)),
        "a daemon with nothing attached should exit after its idle timeout (pid {idle_pid})"
    );
    assert!(
        harness::process_alive(watching_pid),
        "a daemon watching a repository must never idle out: somebody is relying on it to capture \
         their edits (pid {watching_pid})"
    );

    watching.ok(&["stop"]);
}

#[test]
fn a_second_daemon_refuses_to_start_while_the_first_holds_the_lock() {
    // The guard working as intended, asserted so a regression shows up here rather than as two
    // writers to one SQLite file.
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);
    let first = h.daemon_pid().expect("daemon running");

    let out = std::process::Command::new(harness::daemon_binary())
        .env("ENGRAM_STATE_DIR", h.state())
        .env("ENGRAM_LOG", "info")
        .output()
        .expect("run a second engramd");

    assert!(
        out.status.success(),
        "losing the race is a normal outcome, not a failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("already holds the lock"),
        "the second daemon should say why it exited: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        harness::process_alive(first),
        "and the first daemon must be unaffected"
    );
}

#[test]
fn the_daemon_started_by_the_cli_is_in_a_different_process_group_from_the_caller() {
    // A daemon forked from a long-lived `engram run` used to share its caller's job. The
    // terminal's `^C` then reached the daemon, which handles SIGINT as a stop request, and `^Z`
    // stopped it, taking every other client down with it (design 4.9, S6).
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);

    let daemon = h.daemon_pid().expect("daemon running");
    let ours = harness::process_group_of(std::process::id()).expect("our own group");
    let theirs = harness::process_group_of(daemon).expect("the daemon's group");

    assert_ne!(
        theirs, ours,
        "the daemon (pid {daemon}) shares process group {ours} with the caller"
    );
    assert_eq!(
        i64::from(theirs),
        i64::from(daemon),
        "the daemon should lead a group of its own"
    );
}
