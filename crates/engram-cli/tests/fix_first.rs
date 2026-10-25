//! The fix-first items that block running `engramd` as a service, against real processes
//! (design §2, §13.2): attachments that survive a restart (AC-1, AC-2, AC-3), owner-only state
//! whatever the umask (AC-5, AC-6), the same-user peer check (AC-7, macOS half), `engram stop`
//! never starting a daemon, and `SIGTERM` taking the orderly shutdown path.

mod harness;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use harness::Harness;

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

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .mode()
        & 0o7777
}

fn path_env() -> String {
    format!(
        "{}:{}",
        harness::target_dir().display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// Run `engram` with this state directory from `cwd`, returning (stdout, stderr, success).
fn engram_at(state: &Path, cwd: &Path, args: &[&str]) -> (String, String, bool) {
    let out = Command::new(harness::cli_binary())
        .current_dir(cwd)
        .args(args)
        .env("ENGRAM_STATE_DIR", state)
        .env("ENGRAM_LOG", "info")
        .env("PATH", path_env())
        .output()
        .expect("run engram");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

/// `engram stop` for a state directory, and wait for that daemon to be gone.
fn stop_and_wait(h: &Harness) {
    let pid = h.daemon_pid().expect("a daemon to stop");
    let (out, err, ok) = engram_at(h.state(), h.state(), &["stop"]);
    assert!(ok, "engram stop: {out}{err}");
    assert!(
        wait_for_exit(pid, Duration::from_secs(15)),
        "pid {pid} did not exit after engram stop"
    );
}

fn status_of(h: &Harness) -> serde_json::Value {
    let (out, err, ok) = engram_at(h.state(), h.state(), &["status", "--json"]);
    assert!(ok, "engram status: {out}{err}");
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("not json: {e}\n{out}"))
}

/// Poll `status` until `ready` holds for its repository list.
fn wait_for_status(h: &Harness, ready: impl Fn(&[serde_json::Value]) -> bool) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let s = status_of(h);
        if ready(s["status"].as_array().map_or(&[][..], Vec::as_slice)) {
            return s;
        }
        assert!(Instant::now() < deadline, "status never got there: {s}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn snapshot_kinds(h: &Harness) -> Vec<String> {
    h.json(&["snapshots"])["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["kind"].as_str().unwrap().to_owned())
        .collect()
}

// ---------------------------------------------------------------------------
// R-FX-1: attachments survive a restart
// ---------------------------------------------------------------------------

#[test]
fn ac1_an_attached_repository_is_watched_again_after_a_restart_without_init() {
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);
    let boundaries_before = snapshot_kinds(&h)
        .iter()
        .filter(|k| *k == "boundary")
        .count();
    stop_and_wait(&h);

    // The next command starts a daemon, and nobody runs `engram init`.
    let s = wait_for_status(&h, |repos| {
        repos.len() == 1 && repos[0]["state"] == "watching" && repos[0]["watching"] == true
    });
    assert_eq!(
        s["status"][0]["root"].as_str().unwrap(),
        h.path().display().to_string()
    );
    assert!(s["status"][0]["error"].is_null(), "{s}");

    // The re-attach is the same code path as attach: a boundary snapshot of its own.
    let kinds = snapshot_kinds(&h);
    assert_eq!(
        kinds.iter().filter(|k| *k == "boundary").count(),
        boundaries_before + 1,
        "{kinds:?}"
    );

    // And it is really watching: an edit becomes a recorded burst.
    let bursts = kinds.iter().filter(|k| *k == "burst").count();
    h.write("a.rs", "fn main() { println!(\"after restart\"); }\n");
    assert!(
        h.poll(|h| snapshot_kinds(h).iter().filter(|k| *k == "burst").count() > bursts),
        "an edit after the restart was not captured"
    );
}

#[test]
fn ac2_a_detached_repository_stays_detached_after_a_restart() {
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);
    h.ok(&["detach"]);
    stop_and_wait(&h);

    // Give the re-attach thread every chance to get it wrong.
    let _ = status_of(&h);
    std::thread::sleep(Duration::from_secs(2));
    let s = status_of(&h);
    assert_eq!(s["status"], serde_json::json!([]), "{s}");
}

#[test]
fn ac3_a_removed_repository_is_reported_as_an_error_and_init_clears_it() {
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);
    let root = h.path().to_path_buf();
    stop_and_wait(&h);

    // The repository goes away while the daemon is down. Moved aside rather than deleted, so the
    // same path can come back for the last part.
    let aside = h.state().join("moved-repo");
    std::fs::rename(&root, &aside).unwrap();

    let s = wait_for_status(&h, |repos| repos.len() == 1 && repos[0]["state"] == "error");
    let repo = &s["status"][0];
    assert_eq!(repo["root"].as_str().unwrap(), root.display().to_string());
    assert_eq!(repo["watching"], false);
    assert!(
        repo["error"].as_str().is_some_and(|e| !e.is_empty()),
        "the reason is recorded: {s}"
    );
    assert!(
        repo["snapshots"].as_u64().is_some_and(|n| n >= 1),
        "its row and history are kept: {s}"
    );

    let (out, err, ok) = engram_at(h.state(), h.state(), &["status"]);
    assert!(ok, "{out}{err}");
    assert!(out.contains("could not re-attach"), "{out}");

    let (out, err, ok) = engram_at(h.state(), h.state(), &["doctor", "--json"]);
    assert!(ok, "{out}{err}");
    let doctor: serde_json::Value = serde_json::from_str(&out).unwrap();
    let checks = doctor["doctor"]["checks"].as_array().unwrap();
    let failing: Vec<_> = checks.iter().filter(|c| c["ok"] == false).collect();
    assert_eq!(failing.len(), 1, "{doctor}");
    assert_eq!(failing[0]["name"], "re-attach");
    assert!(
        failing[0]["detail"]
            .as_str()
            .unwrap()
            .contains(&root.display().to_string()),
        "{doctor}"
    );

    // It is not retried as `active` on the next start, and it is not forgotten either.
    stop_and_wait(&h);
    let s = wait_for_status(&h, |repos| repos.len() == 1);
    assert_eq!(s["status"][0]["state"], "error", "{s}");

    // Back where it was, `engram init` there attaches it and clears the error.
    std::fs::rename(&aside, &root).unwrap();
    h.ok(&["init"]);
    let s = wait_for_status(&h, |repos| {
        repos.len() == 1 && repos[0]["state"] == "watching"
    });
    assert!(s["status"][0]["error"].is_null(), "{s}");
    let doctor = h.json(&["doctor"]);
    assert!(
        doctor["doctor"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["name"] != "re-attach"),
        "{doctor}"
    );
}

#[test]
fn a_repository_that_failed_to_reattach_can_be_detached_by_its_recorded_path() {
    // The way out `doctor` names for a repository that is gone for good.
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);
    let root = h.path().display().to_string();
    stop_and_wait(&h);
    std::fs::rename(h.path(), h.state().join("gone")).unwrap();
    wait_for_status(&h, |repos| repos.len() == 1 && repos[0]["state"] == "error");

    let (out, err, ok) = engram_at(h.state(), h.state(), &["detach", "--repo", &root]);
    assert!(ok, "{out}{err}");
    let s = status_of(&h);
    assert_eq!(s["status"], serde_json::json!([]), "{s}");
    let (out, _, ok) = engram_at(h.state(), h.state(), &["doctor"]);
    assert!(!out.contains("re-attach"), "{out}");
    // Nothing else attached, so doctor says so as it always has.
    assert!(!ok);
}

// ---------------------------------------------------------------------------
// R-FX-2: owner-only state, whatever the umask
// ---------------------------------------------------------------------------

#[test]
fn ac5_with_umask_000_the_state_is_owner_only() {
    harness::assert_daemon_is_current();
    let base = tempfile::tempdir().unwrap();
    // Not created yet: whoever creates it does so under umask 000.
    let state = base.path().join("state");
    let out = Command::new("sh")
        .args(["-c", "umask 000; exec engram status"])
        .current_dir(base.path())
        .env("ENGRAM_STATE_DIR", &state)
        .env("ENGRAM_LOG", "info")
        .env("PATH", path_env())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(mode(&state), 0o700, "state directory");
    for name in [
        "daemon.sock",
        "engram.db",
        "daemon.lock",
        "engramd.log",
        "ui.token",
        "ui.addr",
    ] {
        assert_eq!(mode(&state.join(name)), 0o600, "{name}");
    }
    // SQLite's sidecars, when present, carry the database file's bits.
    for name in ["engram.db-wal", "engram.db-shm"] {
        let p = state.join(name);
        if p.exists() {
            assert_eq!(mode(&p), 0o600, "{name}");
        }
    }

    let (_, _, ok) = engram_at(&state, base.path(), &["stop"]);
    assert!(ok);
}

#[test]
fn ac6_a_0755_state_directory_is_tightened() {
    harness::assert_daemon_is_current();
    let base = tempfile::tempdir().unwrap();
    let state = base.path().join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (out, err, ok) = engram_at(&state, base.path(), &["status"]);
    assert!(ok, "{out}{err}");
    assert_eq!(mode(&state), 0o700);
    let log = std::fs::read_to_string(state.join("engramd.log")).unwrap();
    assert!(
        log.contains("tightened state directory permissions from 0755 to 0700"),
        "{log}"
    );
    let _ = engram_at(&state, base.path(), &["stop"]);
}

#[test]
fn ac6_a_sticky_world_writable_state_directory_is_refused_and_left_empty() {
    harness::assert_daemon_is_current();
    let base = tempfile::tempdir().unwrap();
    let shared = base.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();

    // Through the CLI, which creates the directory and the log before any daemon exists.
    let (out, err, ok) = engram_at(&shared, base.path(), &["status"]);
    assert!(!ok, "a shared directory must be refused: {out}");
    assert!(err.contains(&shared.display().to_string()), "{err}");
    assert!(err.contains("sticky and world-writable"), "{err}");

    // And the daemon on its own, started by hand or by a unit.
    let out = Command::new(harness::daemon_binary())
        .env("ENGRAM_STATE_DIR", &shared)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("sticky and world-writable"), "{err}");

    assert_eq!(
        std::fs::read_dir(&shared).unwrap().count(),
        0,
        "nothing may be created in a refused directory"
    );
    assert_eq!(mode(&shared), 0o1777, "nor may it be changed");
}

// ---------------------------------------------------------------------------
// R-FX-2.5: the peer check, same-user half
// ---------------------------------------------------------------------------

#[test]
fn ac7_a_same_user_connection_is_served_and_nothing_is_refused() {
    // `getpeereid` on macOS, `SO_PEERCRED` on Linux: either way this process is the daemon's own
    // user, so every call is served and the log has no refusal in it.
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);
    for _ in 0..3 {
        assert!(h.json(&["status"])["status"].is_array());
    }
    let log = std::fs::read_to_string(h.state().join("engramd.log")).unwrap_or_default();
    assert!(!log.contains("refused a socket connection"), "{log}");
}

// ---------------------------------------------------------------------------
// R-FX-3: stopping
// ---------------------------------------------------------------------------

#[test]
fn stop_with_no_daemon_starts_nothing_creates_nothing_and_exits_0() {
    harness::assert_daemon_is_current();
    let state = tempfile::tempdir().unwrap();
    let (out, err, ok) = engram_at(state.path(), state.path(), &["stop"]);
    assert!(ok, "{out}{err}");
    assert_eq!(out.trim(), "Daemon is not running.");
    assert_eq!(
        std::fs::read_dir(state.path()).unwrap().count(),
        0,
        "no socket, lock, index or log"
    );

    // Nor a missing directory into existence.
    let missing = state.path().join("never");
    let (out, _, ok) = engram_at(&missing, state.path(), &["stop", "--json"]);
    assert!(ok);
    assert_eq!(out.trim(), r#"{"running":false}"#);
    assert!(!missing.exists());
}

#[test]
fn sigterm_stops_the_daemon_cleanly() {
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    // Started at `info` (the harness uses `warn`), so the shutdown is visible in the log.
    let (out, err, ok) = engram_at(h.state(), h.path(), &["init"]);
    assert!(ok, "{out}{err}");
    let pid = h.daemon_pid().expect("daemon running");

    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        wait_for_exit(pid, Duration::from_secs(15)),
        "SIGTERM must stop the daemon (pid {pid})"
    );

    assert!(
        !h.state().join("daemon.sock").exists(),
        "an orderly shutdown removes its socket"
    );
    assert!(
        h.state().join("daemon.lock").exists(),
        "the lock file is never deleted"
    );
    let log = std::fs::read_to_string(h.state().join("engramd.log")).unwrap();
    assert!(log.contains("shutting down"), "{log}");
    assert!(log.contains("signal"), "{log}");
    assert!(
        log.contains("stopped watching"),
        "the watch thread was joined: {log}"
    );
}
