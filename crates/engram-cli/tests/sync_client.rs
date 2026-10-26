//! The laptop side of sync, against real daemons and a std-only stub server (design §13.2).
//!
//! Every test runs the real `engram` and `engramd` binaries with a scratch state directory and
//! `ENGRAM_SYNC_FAST_TIMERS=1` (a debug-only switch: 1 s idle poll, 2 s for the long intervals),
//! so probes and retries are observable in seconds.

mod harness;

use std::time::{Duration, Instant};

use harness::Harness;
use harness::stub_server::{IDENTITY, Push, Stub};
use serde_json::Value;

fn commit_once(h: &Harness) {
    h.write("README.md", "hello\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "init"]);
}

fn local() -> Harness {
    let h = Harness::new().with_env("ENGRAM_SYNC_FAST_TIMERS", "1");
    commit_once(&h);
    h.ok(&["init"]);
    h
}

/// Attached, committed, signed in to `stub`; not opted in.
fn client(stub: &Stub) -> Harness {
    let h = local();
    let out = h.ok(&["login", &stub.url(), "--no-browser"]);
    assert!(
        out.contains(&format!(
            "Signed in as {IDENTITY} on {}. If that is not you, run 'engram logout' now.",
            stub.url()
        )),
        "{out}"
    );
    h
}

/// Signed in and opted in.
fn enabled(stub: &Stub) -> Harness {
    let h = client(stub);
    h.ok(&["sync", "enable"]);
    h
}

fn status(h: &Harness) -> Value {
    h.json(&["sync", "status"])["sync_status"].clone()
}

fn db(h: &Harness) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(
        h.state().join("engram.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("open the index read-only")
}

fn count(h: &Harness, sql: &str) -> i64 {
    db(h).query_row(sql, [], |r| r.get(0)).unwrap()
}

fn outbox(h: &Harness) -> i64 {
    count(h, "SELECT COUNT(*) FROM sync_outbox")
}

fn pending(h: &Harness) -> i64 {
    count(
        h,
        "SELECT COUNT(*) FROM sync_outbox WHERE state = 'pending'",
    )
}

fn snapshots(h: &Harness) -> i64 {
    count(h, "SELECT COUNT(*) FROM snapshot")
}

/// Write a file and wait for its burst's snapshot.
fn burst(h: &Harness, rel: &str, body: &str) {
    let before = snapshots(h);
    h.write(rel, body);
    assert!(
        h.poll(|h| snapshots(h) > before),
        "no snapshot for the write to {rel}"
    );
}

fn intent_id(v: &Value) -> String {
    v["result"]["structuredContent"]["intent_id"]
        .as_str()
        .expect("intent id")
        .to_owned()
}

fn wait_until(secs: u64, ready: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn doctor(h: &Harness) -> String {
    h.ok(&["doctor", "--repo", &h.path().display().to_string()])
}

// ---------------------------------------------------------------------------
// Modes
// ---------------------------------------------------------------------------

/// AC-9: local mode keeps no outbox, runs no sync thread, and opens no socket but the loopback
/// UI listener.
#[test]
fn local_mode_writes_no_outbox_row_and_opens_no_outbound_socket() {
    let h = local();
    burst(&h, "a.txt", "1\n");
    let id = intent_id(&h.mcp_intent_begin("change a"));
    burst(&h, "a.txt", "2\n");
    h.mcp_intent_end(&id);
    let cp = h.json(&["checkpoint", "-m", "a checkpoint"]);
    let snap = cp["snapshot"]["id"].as_str().unwrap().to_owned();
    burst(&h, "a.txt", "3\n");
    h.ok(&["restore", &snap, "--yes"]);
    h.ok(&["undo"]);

    assert_eq!(outbox(&h), 0, "local mode must not grow the outbox");
    for table in ["sync_config", "sync_repo", "sync_view_summary"] {
        assert_eq!(
            count(&h, &format!("SELECT COUNT(*) FROM {table}")),
            0,
            "{table}"
        );
    }
    let s = status(&h);
    assert_eq!(s["mode"], "local");
    assert_eq!(s["sync_thread"], "stopped");

    let pid = h.daemon_pid().expect("daemon pid");
    if cfg!(target_os = "linux") {
        for task in std::fs::read_dir(format!("/proc/{pid}/task")).unwrap() {
            let comm =
                std::fs::read_to_string(task.unwrap().path().join("comm")).unwrap_or_default();
            assert!(
                !comm.contains("engram-sync"),
                "a sync thread exists: {comm}"
            );
        }
    }
    match std::process::Command::new("lsof")
        .args(["-a", "-n", "-P", "-p", &pid.to_string(), "-i"])
        .output()
    {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let sockets: Vec<&str> = text.lines().skip(1).collect();
            assert!(
                !sockets.is_empty(),
                "the loopback UI listener should be listed:\n{text}"
            );
            for line in sockets {
                assert!(
                    line.contains("TCP 127.0.0.1:") && line.contains("(LISTEN)"),
                    "engramd opened a socket other than the loopback UI listener: {line}"
                );
            }
        }
        Err(e) if cfg!(target_os = "linux") => {
            eprintln!("NOT VERIFIED here: lsof unavailable ({e}); the thread check above ran");
        }
        Err(e) => panic!("lsof is needed for AC-9 on macOS: {e}"),
    }
}

/// AC-10: signed in, but the repository is not opted in: nothing is queued or sent.
#[test]
fn a_repository_that_is_not_opted_in_queues_nothing() {
    let stub = Stub::start();
    let h = client(&stub);
    burst(&h, "a.txt", "1\n");
    let id = intent_id(&h.mcp_intent_begin("not synced"));
    h.mcp_intent_end(&id);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(outbox(&h), 0);
    assert_eq!(stub.push_count(), 0);
    let s = status(&h);
    assert_eq!(
        (s["mode"].as_str(), s["sync_thread"].as_str()),
        (Some("client"), Some("running"))
    );
}

// ---------------------------------------------------------------------------
// What leaves the laptop
// ---------------------------------------------------------------------------

fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(m) => m.values().for_each(|x| strings(x, out)),
        _ => {}
    }
}

fn longest_hex_run(text: &str) -> usize {
    let mut best = 0;
    let mut run = 0;
    for b in text.bytes() {
        if b.is_ascii_digit() || (b'a'..=b'f').contains(&b) {
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
    }
    best
}

/// AC-12: a whole session's metadata, inspected as the server receives it.
#[test]
fn a_pushed_session_carries_metadata_only() {
    let stub = Stub::start();
    let h = enabled(&stub);
    let marker = format!(
        "CONTENT-{:016x}-MARKER",
        std::process::id() as u64 * 0x9e37_79b9
    );
    // Two bursts touching both files, so the restore below has a co-change blast radius.
    for round in 0..2 {
        let before = snapshots(&h);
        h.write("src/a.rs", &format!("// {marker} a {round}\n"));
        h.write("src/b.rs", &format!("// {marker} b {round}\n"));
        assert!(h.poll(|h| snapshots(h) > before));
        std::thread::sleep(Duration::from_millis(300));
    }
    let intent = h.mcp_call(
        "engram_intent_begin",
        serde_json::json!({
            "title": "rework the parser",
            "body": "make the tests pass",
            "repo": h.path().display().to_string(),
        }),
    );
    let id = intent_id(&intent);
    burst(&h, "src/a.rs", &format!("// {marker} agent\n"));
    h.mcp_intent_end(&id);
    h.ok(&["checkpoint", "-m", "before the restore"]);
    h.ok(&["restore", &id, "--before", "--yes"]);
    h.ok(&["undo"]);

    let kinds = |s: &Stub| -> Vec<String> { s.events().into_iter().map(|(k, _, _)| k).collect() };
    assert!(
        wait_until(60, || {
            let k = kinds(&stub);
            ["intent", "burst", "snapshot"]
                .iter()
                .all(|x| k.iter().any(|y| y == x))
                && k.iter().filter(|y| *y == "restore").count() >= 2
        }),
        "every kind should arrive: {:?}",
        kinds(&stub)
    );

    let raw = stub.with(|s| s.raw.clone());
    let invalid = stub.with(|s| s.invalid.clone());
    assert!(
        invalid.is_empty(),
        "a push failed the server's validator: {invalid:?}"
    );
    let home = std::env::var("HOME").unwrap_or_default();
    for body in &raw {
        assert!(!body.contains("CONTENT-"), "file content left the laptop");
        assert!(!body.contains(&marker));
        assert!(
            !body.contains("@@") && !body.contains("diff --git"),
            "diff text"
        );
        assert!(longest_hex_run(body) < 40, "a 40/64-hex object id: {body}");
        for never in [
            "commit_sha",
            "tree_sha",
            "blob",
            "ref_name",
            "head_sha",
            "root_path",
            "actor_pid",
            "session_id",
            "source_ref",
            "path_filter",
            "payload_json",
            "author",
            "\"error\"",
        ] {
            assert!(!body.contains(never), "never-sent field {never}: {body}");
        }
        let v: Value = serde_json::from_str(body).unwrap();
        let mut all = Vec::new();
        strings(&v, &mut all);
        for s in all {
            assert!(!s.starts_with('/'), "absolute path {s}");
            for local in [
                h.path().display().to_string(),
                h.state().display().to_string(),
                std::env::temp_dir().display().to_string(),
            ] {
                assert!(!s.contains(&local), "local path {local} in {s}");
            }
            assert!(home.len() < 2 || !s.contains(&home), "home path in {s}");
        }
    }
    let events = stub.events();
    let restore = events
        .iter()
        .find(|(k, _, e)| k == "restore" && e["data"]["op"] == "restore")
        .expect("the restore");
    assert_eq!(restore.2["data"]["scope"], "before_intent");
    assert_eq!(restore.2["data"]["intent_id"], id);
    assert_eq!(restore.2["data"]["blast_unavailable"], false);
    assert!(
        !restore.2["data"]["blast_radius"]
            .as_array()
            .unwrap()
            .is_empty(),
        "src/b.rs co-changed with src/a.rs: {}",
        restore.2
    );
    let undo = events
        .iter()
        .find(|(k, _, e)| k == "restore" && e["data"]["op"] == "undo")
        .expect("the undo");
    assert_eq!(
        undo.2["data"]["scope"], "before_intent",
        "an undo inherits the scope"
    );
    let intent = events
        .iter()
        .find(|(k, i, _)| k == "intent" && *i == id)
        .unwrap();
    assert_eq!(intent.2["data"]["title"], "rework the parser");
    let cp = events
        .iter()
        .find(|(k, _, e)| k == "snapshot" && e["data"]["snapshot_kind"] == "checkpoint")
        .expect("the checkpoint");
    assert_eq!(cp.2["data"]["label"], "before the restore");
}

/// AC-13: one token per secret pattern, each replaced whole.
#[test]
fn every_secret_pattern_in_a_prompt_arrives_redacted() {
    let stub = Stub::start();
    let h = enabled(&stub);
    let tokens = [
        (
            "private-key-pem",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
        ),
        ("aws-access-key-id", "AKIAIOSFODNN7EXAMPLE"),
        ("aws-session-token", "ASIAIOSFODNN7EXAMPLE"),
        ("github-pat", "ghp_16C7e42F292c6912E7710c838347Ae178B4a"),
        (
            "github-pat-fine-grained",
            "github_pat_11ABCDEFG0123456789_abcdef",
        ),
        ("github-oauth", "gho_16C7e42F292c6912E7710c838347Ae178B4a"),
        ("slack-bot-token", "xoxb-123456789012-abcdefghijkl"),
        ("slack-user-token", "xoxp-123456789012-abcdefghijkl"),
        ("openai-key", "sk-proj-abcdef0123456789"),
        ("anthropic-key", "sk-ant-api03-abcdef"),
        ("google-api-key", "AIzaSyA-abcdefghijklmnop"),
        ("stripe-secret-key", "sk_live_abcdef123456"),
        ("npm-token", "npm_abcdefABCDEF0123456789"),
        ("postgres-url-with-password", "postgres://user:pass@host/db"),
        (
            "engram-device-token",
            "engd_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ),
        (
            "postgresql-url-with-password",
            "postgresql://admin:s3cret@db.internal:5432/app",
        ),
    ];
    let body: String = tokens.iter().map(|(_, t)| format!("{t}\n")).collect();
    let id = intent_id(&h.mcp_call(
        "engram_intent_begin",
        serde_json::json!({
            "title": "rotate AKIAIOSFODNN7EXAMPLE",
            "body": body,
            "repo": h.path().display().to_string(),
        }),
    ));
    assert!(wait_until(60, || stub
        .events()
        .iter()
        .any(|(k, i, _)| k == "intent" && *i == id)));
    let (_, _, e) = stub
        .events()
        .into_iter()
        .find(|(k, i, _)| k == "intent" && *i == id)
        .unwrap();
    let sent_body = e["data"]["body"].as_str().unwrap().to_owned();
    for (pattern, token) in tokens {
        assert!(
            sent_body.contains(&format!("[REDACTED:{pattern}]")),
            "{pattern} not redacted: {sent_body}"
        );
        assert!(!sent_body.contains(token), "{pattern} survived");
    }
    assert_eq!(e["data"]["title"], "rotate [REDACTED:aws-access-key-id]");
    for raw in stub.with(|s| s.raw.clone()) {
        assert!(!raw.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!raw.contains("user:pass@"));
    }
}

/// AC-14: excluded prompts are withheld, including for an intent queued before the change.
#[test]
fn excluding_prompts_applies_to_what_is_already_queued() {
    let stub = Stub::start();
    let h = enabled(&stub);
    stub.set_push(Push::Status(503));
    let id = intent_id(&h.mcp_call(
        "engram_intent_begin",
        serde_json::json!({
            "title": "secret product plan",
            "body": "the details",
            "repo": h.path().display().to_string(),
        }),
    ));
    h.ok(&["checkpoint", "-m", "secret label"]);
    h.ok(&["sync", "prompts", "exclude"]);
    stub.set_push(Push::AckAll);
    assert!(wait_until(60, || pending(&h) == 0
        && stub.events().iter().any(|(_, i, _)| *i == id)));
    let accepted = stub.with(|s| s.accepted.clone());
    for (k, i, e) in stub.events() {
        if !accepted.contains(&(k.clone(), i.clone())) {
            continue;
        }
        if k == "intent" && i == id {
            assert!(
                e["data"]["title"].is_null() && e["data"]["body"].is_null(),
                "{e}"
            );
            assert_eq!(e["data"]["prompt_withheld"], true);
        }
        if k == "snapshot" && e["data"]["snapshot_kind"] == "checkpoint" {
            assert!(e["data"]["label"].is_null());
            assert_eq!(e["data"]["label_withheld"], true);
        }
    }
    // What the server accepted never held the text; refused attempts made while the server
    // was down are the only bodies that may.
    let last = stub.with(|s| s.raw.last().cloned().unwrap_or_default());
    assert!(!last.contains("secret product plan") && !last.contains("secret label"));
}

// ---------------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------------

/// AC-16: with the server down, N events are recorded; when it is back they all arrive once,
/// oldest first, and the outbox empties.
#[test]
fn offline_events_catch_up_once_and_in_order() {
    let stub = Stub::start();
    let h = enabled(&stub);
    assert!(
        wait_until(30, || pending(&h) == 0),
        "the boundary state drains first"
    );
    stub.set_push(Push::Down);
    for i in 0..5 {
        burst(&h, &format!("f{i}.txt"), &format!("{i}\n"));
    }
    let queued: Vec<(String, String)> = {
        let c = db(&h);
        let mut s = c
            .prepare(
                "SELECT kind, subject_id FROM sync_outbox WHERE state = 'pending' ORDER BY seq",
            )
            .unwrap();
        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert!(
        queued.len() >= 10,
        "5 bursts and their snapshots: {queued:?}"
    );
    assert!(
        queued
            .iter()
            .all(|q| !stub.with(|s| s.accepted.contains(q))),
        "nothing was accepted while the server was down"
    );
    stub.set_push(Push::AckAll);
    assert!(
        wait_until(60, || pending(&h) == 0),
        "the outbox should empty"
    );
    let accepted_order: Vec<(String, String)> = {
        let mut seen = std::collections::HashSet::new();
        stub.events()
            .into_iter()
            .map(|(k, i, _)| (k, i))
            .filter(|x| queued.contains(x) && seen.insert(x.clone()))
            .collect()
    };
    assert_eq!(accepted_order, queued, "every queued event, in seq order");
    let dups = stub.with(|s| s.duplicates.clone());
    for q in &queued {
        assert!(
            !dups.contains(q),
            "{q:?} was sent twice after being accepted"
        );
    }
}

/// AC-17, the laptop's half: an ack lost in flight is answered `duplicate` on the re-send.
#[test]
fn a_lost_ack_is_resent_and_answered_duplicate() {
    let stub = Stub::start();
    let h = enabled(&stub);
    assert!(wait_until(30, || pending(&h) == 0));
    stub.with(|s| s.drop_after_accept = 1);
    let first = stub.push_count();
    burst(&h, "lost.txt", "1\n");
    assert!(wait_until(60, || stub.push_count() > first + 1 && pending(&h) == 0));
    let pushes = stub.with(|s| s.pushes.clone());
    let ids = |b: &Value| -> Vec<String> {
        b["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let dropped = ids(&pushes[first]);
    let resent = ids(&pushes[first + 1]);
    for id in &dropped {
        assert!(resent.contains(id), "the re-send must carry {id}");
    }
    assert!(
        !stub.with(|s| s.duplicates.is_empty()),
        "the stub answered duplicate"
    );
    assert_eq!(status(&h)["pending"], 0);
}

/// AC-18 (part 1): a 401 stops pushing, keeps the outbox, and is shown.
#[test]
fn a_revoked_token_stops_pushing_and_keeps_the_outbox() {
    let stub = Stub::start();
    let h = enabled(&stub);
    assert!(wait_until(30, || pending(&h) == 0));
    stub.set_push(Push::Status(401));
    burst(&h, "a.txt", "1\n");
    assert!(wait_until(30, || status(&h)["token_state"] == "rejected"));
    let pushes = stub.push_count();
    burst(&h, "b.txt", "2\n");
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(stub.push_count(), pushes, "no push after a 401");
    assert!(pending(&h) > 0, "the outbox is kept");
    let s = h.ok(&["sync", "status"]);
    assert!(s.contains("device rejected"), "{s}");
    let d = doctor(&h);
    assert!(
        d.contains("device rejected") && d.contains("Some checks need attention"),
        "{d}"
    );
}

/// AC-18 (part 2): a repository disabled on the server stops; another keeps going.
#[test]
fn a_disabled_repository_stops_only_that_repository() {
    let stub = Stub::start();
    let h = enabled(&stub);
    let other = tempfile::tempdir().unwrap();
    let other_path = other.path().canonicalize().unwrap();
    harness::git(&other_path, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(other_path.join("x.txt"), "x\n").unwrap();
    harness::git(&other_path, &["add", "-A"]);
    harness::git(
        &other_path,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "commit",
            "--quiet",
            "-m",
            "x",
        ],
    );
    let other_s = other_path.display().to_string();
    h.ok(&["init", "--repo", &other_s]);
    h.ok(&["sync", "enable", "--repo", &other_s]);
    assert!(wait_until(30, || pending(&h) == 0));
    let repos = status(&h)["repos"].as_array().unwrap().clone();
    let first_id = repos
        .iter()
        .find(|r| r["root"] == h.path().display().to_string())
        .unwrap()["repo_id"]
        .as_str()
        .unwrap()
        .to_owned();
    stub.set_push(Push::RepoDisabled(first_id.clone()));
    burst(&h, "a.txt", "1\n");
    assert!(wait_until(30, || {
        status(&h)["repos"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["repo_id"] == first_id && r["server_state"] == "disabled")
    }));
    // The other repository still delivers.
    let before = stub.with(|s| s.accepted.len());
    std::fs::write(other_path.join("y.txt"), "y\n").unwrap();
    assert!(wait_until(30, || stub.with(|s| s.accepted.len()) > before));
    let first_pending = count(
        &h,
        &format!(
            "SELECT COUNT(*) FROM sync_outbox WHERE state = 'pending' AND repo_id = '{first_id}'"
        ),
    );
    assert!(first_pending > 0, "the disabled repository keeps its rows");
    assert!(doctor(&h).contains("disabled this repository"));
    h.ok(&["detach", "--repo", &other_s]);
}

/// AC-18 (part 3) and dead letters: one refused event is dead-lettered, not retried, listed,
/// and clearable.
#[test]
fn a_refused_event_is_dead_lettered_listed_and_cleared() {
    let stub = Stub::start();
    let h = enabled(&stub);
    assert!(wait_until(30, || pending(&h) == 0));
    let id = intent_id(&h.mcp_intent_begin("refused"));
    stub.set_push(Push::Reject(vec![id.clone()], "bad_time".into()));
    assert!(wait_until(30, || {
        count(&h, "SELECT COUNT(*) FROM sync_outbox WHERE state = 'dead'") == 1
    }));
    stub.set_push(Push::AckAll);
    burst(&h, "after.txt", "1\n");
    assert!(wait_until(30, || pending(&h) == 0));
    let times_sent = stub.events().iter().filter(|(_, i, _)| *i == id).count();
    assert_eq!(times_sent, 1, "a dead letter is not retried");
    let letters = h.json(&["sync", "dead-letters"]);
    let rows = letters["sync_dead_letters"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["subject_id"], id);
    assert_eq!(rows[0]["reason"], "bad_time");
    assert!(doctor(&h).contains("refused in the last 7 days"));
    let out = h.ok(&["sync", "dead-letters", "--clear", "--yes"]);
    assert!(out.contains("Removed 1 dead letter"), "{out}");
    let d = doctor(&h);
    assert!(d.contains("ok   sync dead letters"), "{d}");
}

/// The 403 path: paused with the token kept, probing; a 200 probe resumes with no login.
#[test]
fn a_refused_user_pauses_and_a_successful_probe_resumes_without_login() {
    let stub = Stub::start();
    let h = enabled(&stub);
    assert!(wait_until(30, || pending(&h) == 0));
    stub.set_push(Push::Status(403));
    stub.with(|s| s.status = 403);
    burst(&h, "a.txt", "1\n");
    assert!(wait_until(30, || status(&h)["last_error_class"] == "device_rejected"));
    let s = status(&h);
    assert_eq!(s["token_state"], "ok", "a 403 keeps the token");
    assert!(
        s["last_error"]
            .as_str()
            .unwrap()
            .contains("refused this device's user")
    );
    let pushes = stub.push_count();
    burst(&h, "b.txt", "2\n");
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(stub.push_count(), pushes, "no push while refused");
    assert!(stub.with(|s| s.probes) >= 1, "it probes");
    assert!(pending(&h) >= 2, "new edits are still queued");
    assert!(doctor(&h).contains("device rejected"));

    stub.with(|s| s.status = 200);
    stub.set_push(Push::AckAll);
    assert!(
        wait_until(30, || pending(&h) == 0),
        "resumed without a login"
    );
    assert!(status(&h)["last_error"].is_null());
}

/// The 403 path, second ending: a probe answered 401 switches to the rejected state.
#[test]
fn a_probe_answered_401_rejects_the_device() {
    let stub = Stub::start();
    let h = enabled(&stub);
    assert!(wait_until(30, || pending(&h) == 0));
    stub.set_push(Push::Status(403));
    stub.with(|s| s.status = 403);
    burst(&h, "a.txt", "1\n");
    assert!(wait_until(30, || status(&h)["last_error_class"] == "device_rejected"));
    stub.with(|s| s.status = 401);
    assert!(wait_until(30, || status(&h)["token_state"] == "rejected"));
}

/// One event the server refuses as too large, alone or not: split down to it, dead-letter it,
/// deliver the rest.
#[test]
fn an_oversized_event_is_isolated_and_the_rest_arrive() {
    let stub = Stub::start();
    let h = enabled(&stub);
    assert!(wait_until(30, || pending(&h) == 0));
    stub.set_push(Push::Down);
    burst(&h, "a.txt", "1\n");
    let id = intent_id(&h.mcp_intent_begin("too big"));
    burst(&h, "b.txt", "2\n");
    stub.set_push(Push::TooLargeFor(id.clone()));
    assert!(wait_until(60, || pending(&h) == 0));
    let dead: String = db(&h)
        .query_row(
            "SELECT dead_reason FROM sync_outbox WHERE state = 'dead' AND subject_id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dead, "too_large");
    let accepted = stub.with(|s| s.accepted.clone());
    assert!(
        accepted.iter().any(|(k, _)| k == "burst"),
        "the others arrived"
    );
    assert!(!accepted.iter().any(|(_, i)| *i == id));
}

/// The lost-update race: an intent closed while its open version is in flight is pushed again,
/// closed.
#[test]
fn an_intent_closed_during_its_push_is_pushed_again_closed() {
    let stub = Stub::start();
    let h = enabled(&stub);
    assert!(wait_until(30, || pending(&h) == 0));
    stub.with(|s| s.hold_kind = Some("intent".into()));
    let id = intent_id(&h.mcp_intent_begin("race"));
    assert!(stub.wait(30, |s| s.held == 1), "the first push is held");
    h.mcp_intent_end(&id);
    stub.release();
    assert!(wait_until(30, || {
        stub.events()
            .iter()
            .any(|(k, i, e)| k == "intent" && *i == id && e["data"]["status"] == "closed")
    }));
    assert!(wait_until(30, || pending(&h) == 0));
    let versions: Vec<String> = stub
        .events()
        .iter()
        .filter(|(k, i, _)| k == "intent" && *i == id)
        .map(|(_, _, e)| e["data"]["status"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(versions.first().map(String::as_str), Some("open"));
    assert_eq!(versions.last().map(String::as_str), Some("closed"));
}

/// Version skew: a batch-scope refusal keeps every row, says to upgrade, and dead-letters
/// nothing.
#[test]
fn a_version_skew_keeps_the_outbox_and_says_to_upgrade() {
    let stub = Stub::start();
    let h = enabled(&stub);
    assert!(wait_until(30, || pending(&h) == 0));
    stub.set_push(Push::BatchError("unsupported_version".into()));
    burst(&h, "a.txt", "1\n");
    let queued = pending(&h);
    assert!(queued > 0);
    let first = stub.push_count();
    assert!(
        wait_until(30, || stub.push_count() >= first + 3),
        "three cycles"
    );
    assert!(pending(&h) >= queued, "no row was dropped");
    assert_eq!(
        count(&h, "SELECT COUNT(*) FROM sync_outbox WHERE state = 'dead'"),
        0
    );
    let s = status(&h);
    let e = s["last_error"].as_str().unwrap();
    assert!(
        e.contains("unsupported_version") && e.contains("upgrade"),
        "{e}"
    );
    assert!(doctor(&h).contains("Some checks need attention"));
}

/// AC-22: logout deletes what is queued and the token, and nothing more is sent.
#[test]
fn logout_deletes_the_outbox_and_the_token() {
    let stub = Stub::start();
    let h = enabled(&stub);
    stub.set_push(Push::Down);
    burst(&h, "a.txt", "1\n");
    assert!(pending(&h) > 0);
    assert!(h.state().join("device.token").exists());
    stub.set_push(Push::AckAll);
    let out = h.ok(&["logout"]);
    assert!(out.contains("local mode"), "{out}");
    assert!(
        dropped_by_logout(&out) > 0,
        "logout says how many queued events it dropped: {out}"
    );
    assert_eq!(outbox(&h), 0);
    assert!(!h.state().join("device.token").exists());
    assert_eq!(stub.with(|s| s.revoked), 1, "the server was told");
    let s = status(&h);
    assert_eq!(
        (s["mode"].as_str(), s["sync_thread"].as_str()),
        (Some("local"), Some("stopped"))
    );
    let pushes = stub.push_count();
    burst(&h, "b.txt", "2\n");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(outbox(&h), 0);
    assert_eq!(stub.push_count(), pushes);
    assert!(
        !h.ok(&["doctor"]).contains("sync"),
        "local doctor has no sync checks"
    );
}

/// The N of logout's "Deleted N queued event(s) that had not reached the server." line.
fn dropped_by_logout(out: &str) -> u64 {
    out.lines()
        .find_map(|l| {
            l.strip_prefix("Deleted ")?
                .strip_suffix(" queued event(s) that had not reached the server.")?
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("no dropped-events line in: {out}"))
}

/// `(server_url, device_id, identity)`, the enabled opt-in count, and `(seq, kind, subject_id,
/// touch)` per outbox row.
type SignInAndQueue = (Vec<Option<String>>, i64, Vec<(i64, String, String, i64)>);

/// What a login must leave alone: the sign-in, the opt-ins, and the outbox rows other than
/// the hotspots summary, which the sync thread may add at any moment.
fn sign_in_and_queue(h: &Harness) -> SignInAndQueue {
    let c = db(h);
    let cfg = c
        .query_row(
            "SELECT server_url, device_id, identity FROM sync_config",
            [],
            |r| Ok(vec![r.get(0)?, r.get(1)?, r.get(2)?]),
        )
        .unwrap();
    let enabled = c
        .query_row("SELECT COUNT(*) FROM sync_repo WHERE enabled = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    let mut stmt = c
        .prepare(
            "SELECT seq, kind, subject_id, touch FROM sync_outbox
              WHERE kind != 'view_summary' ORDER BY seq",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    (cfg, enabled, rows)
}

/// Review SYNC-3: signed in to A, a login to B is refused before B is contacted, and nothing
/// about the sign-in, the opt-ins or the queue changes.
#[test]
fn a_login_to_another_server_is_refused_and_changes_nothing() {
    let a = Stub::start();
    let b = Stub::start();
    let h = enabled(&a);
    a.set_push(Push::Down);
    burst(&h, "a.txt", "1\n");
    let before = sign_in_and_queue(&h);
    assert!(!before.2.is_empty() && before.1 == 1, "{before:?}");

    let (stdout, stderr, ok) = h.engram(&["login", &b.url(), "--no-browser"]);
    assert!(!ok, "{stdout}");
    assert!(
        stderr.contains(&format!(
            "already signed in to {} as {IDENTITY}; run `engram logout` first",
            a.url()
        )),
        "{stderr}"
    );
    assert_eq!(sign_in_and_queue(&h), before);
    assert_eq!(b.with(|s| s.requests), 0, "server B was never contacted");
    assert!(h.state().join("device.token").exists());
    assert_eq!(status(&h)["mode"], "client");
}

/// The recovery path stays open: signing in again to the same server, spelled with an
/// upper-case scheme and a trailing slash, keeps the queue and the opt-ins, and the queue is
/// then delivered.
#[test]
fn a_re_login_to_the_same_server_keeps_the_outbox_and_the_opt_ins() {
    let a = Stub::start();
    let h = enabled(&a);
    a.set_push(Push::Down);
    burst(&h, "a.txt", "1\n");
    let before = sign_in_and_queue(&h);
    assert!(!before.2.is_empty());

    let out = h.ok(&[
        "login",
        &format!("HTTP://127.0.0.1:{}/", a.port),
        "--no-browser",
    ]);
    assert!(
        out.contains(&format!("Signed in as {IDENTITY} on {}.", a.url())),
        "{out}"
    );
    assert_eq!(sign_in_and_queue(&h), before);
    a.set_push(Push::AckAll);
    assert!(
        wait_until(30, || pending(&h) == 0),
        "the kept queue is delivered"
    );
}

/// Switching servers the supported way: logout says what it drops, and the login to B starts
/// clean, with nothing carried over and nothing more sent to A.
#[test]
fn logout_then_a_login_to_another_server_works() {
    let a = Stub::start();
    let b = Stub::start();
    let h = enabled(&a);
    a.set_push(Push::Down);
    burst(&h, "a.txt", "1\n");
    let queued = pending(&h) as u64;
    assert!(queued > 0);

    let out = h.ok(&["logout"]);
    assert!(dropped_by_logout(&out) >= queued, "{out}");
    let out = h.ok(&["login", &b.url(), "--no-browser"]);
    assert!(
        out.contains(&format!("Signed in as {IDENTITY} on {}.", b.url())),
        "{out}"
    );
    assert_eq!(status(&h)["server_url"], b.url());
    assert_eq!(outbox(&h), 0, "nothing queued for A carries over");
    assert_eq!(
        count(&h, "SELECT COUNT(*) FROM sync_repo WHERE enabled = 1"),
        0,
        "no opt-in carries over"
    );

    let to_a = a.push_count();
    h.ok(&["sync", "enable"]);
    burst(&h, "b.txt", "2\n");
    assert!(b.wait(30, |s| !s.pushes.is_empty()), "B receives the new events");
    assert!(wait_until(30, || pending(&h) == 0));
    assert_eq!(a.push_count(), to_a, "nothing more goes to A");
}

/// A server that hands back a `file://` verification URL gets nothing opened or stored.
#[test]
fn a_file_verification_uri_is_refused_and_nothing_changes() {
    let stub = Stub::start();
    stub.with(|s| s.verification_uri = Some("file:///Applications/Calculator.app".into()));
    let h = local();
    let (stdout, stderr, ok) = h.engram(&["login", &stub.url(), "--no-browser"]);
    assert!(!ok, "{stdout}");
    assert!(
        stderr.contains("unexpected verification URL") && stderr.contains("nothing was opened"),
        "{stderr}"
    );
    assert_eq!(status(&h)["mode"], "local");
    assert!(!h.state().join("device.token").exists());
}

// ---------------------------------------------------------------------------
// The burst thread (AC-19)
// ---------------------------------------------------------------------------

/// Client mode with the server reachable: edits, an intent, a checkpoint, a restore and an
/// undo run with no panic (a sync call on a watch thread panics in this debug build), and
/// the events arrive.
#[test]
fn the_capture_path_runs_cleanly_in_client_mode() {
    let stub = Stub::start();
    let h = enabled(&stub);
    burst(&h, "a.txt", "1\n");
    let id = intent_id(&h.mcp_intent_begin("client mode run"));
    burst(&h, "a.txt", "2\n");
    h.mcp_intent_end(&id);
    h.ok(&["checkpoint", "-m", "cp"]);
    h.ok(&["restore", &id, "--before", "--yes"]);
    h.ok(&["undo"]);
    assert!(wait_until(60, || pending(&h) == 0));
    assert!(h.daemon_pid().is_some_and(harness::process_alive));
    assert_eq!(status(&h)["sync_thread"], "running");
    let kinds: std::collections::BTreeSet<String> =
        stub.events().into_iter().map(|(k, _, _)| k).collect();
    for k in ["intent", "burst", "snapshot", "restore"] {
        assert!(kinds.contains(k), "{k} missing: {kinds:?}");
    }
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

/// Write-to-snapshot time of `n` bursts, each to a fresh file.
fn latencies(h: &Harness, n: usize, tag: &str) -> Vec<Duration> {
    let c = db(h);
    let snaps = || -> i64 {
        c.query_row("SELECT COUNT(*) FROM snapshot", [], |r| r.get(0))
            .unwrap()
    };
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let before = snaps();
        let t = Instant::now();
        h.write(&format!("{tag}{i}.txt"), &format!("{i}\n"));
        while snaps() <= before {
            assert!(t.elapsed() < Duration::from_secs(30), "no snapshot");
            std::thread::sleep(Duration::from_millis(10));
        }
        out.push(t.elapsed());
        std::thread::sleep(Duration::from_millis(200));
    }
    out
}

/// AC-19's timing half: a server that accepts and never answers leaves burst-to-snapshot time
/// within the local-mode time plus 10 %.
#[test]
fn an_unreachable_server_does_not_slow_capture() {
    let plain = local();
    let _ = latencies(&plain, 2, "warm");
    let local_ms = median(latencies(&plain, 10, "l"));
    drop(plain);

    let stub = Stub::start();
    let h = enabled(&stub);
    assert!(wait_until(30, || pending(&h) == 0));
    stub.set_push(Push::Hang);
    burst(&h, "hang.txt", "1\n");
    assert!(wait_until(30, || stub.push_count() > 0 && pending(&h) > 0));
    let _ = latencies(&h, 2, "warm");
    let client_ms = median(latencies(&h, 10, "c"));
    eprintln!(
        "burst->snapshot median: local {local_ms:?}, client with a hung server {client_ms:?}"
    );
    assert!(
        client_ms.as_secs_f64() <= local_ms.as_secs_f64() * 1.10,
        "local {local_ms:?}, client {client_ms:?}"
    );
}
