//! What `engram run` records and what leaves the machine.
//!
//! Two promises, both observed from outside with canary strings:
//!
//! - raw arguments never reach the database, the journal, the log, a sync body, git, an HTTP
//!   response, an MCP answer or the CLI's own output, unless `--record-args` asked for them, and
//!   then only after the scanner and the flag mask and only on this machine;
//! - client-mode sync carries the run as ordinary redacted intent metadata and nothing more.

mod harness;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use harness::runs::{commit_base, count, engram_run, run_id_in, show};
use harness::stub_server::{IDENTITY, Stub};
use harness::{Harness, contains};
use serde_json::Value;

/// Pattern-shaped (the scanner knows the prefix), in several places.
const GITHUB: &str = "ghp_CANARY0123456789abcdefghijklmnopqrst";
const ANTHROPIC: &str = "sk-ant-CANARY0123456789abcdefghijklmnop";
/// Not pattern-shaped: only "never read for storage" protects it.
const PLAIN: &str = "hunter2CANARY";
const LABEL: &str = "ghp_LABELCANARY0123456789abcdefghijklmno";
const ENV_VALUE: &str = "envcanary0123456789";
/// Under `--record-args`: after a sensitive flag (masked) and bare (stored, locally).
const MASKED: &str = "maskedCANARY111";
const POSITIONAL: &str = "positionalCANARY222";

fn local() -> Harness {
    let h = Harness::new().with_env("ENGRAM_SYNC_FAST_TIMERS", "1");
    commit_base(&h);
    h.ok(&["init"]);
    h
}

/// Signed in to `stub` and opted in.
fn enabled(stub: &Stub) -> Harness {
    let h = local();
    h.ok(&["login", &stub.url(), "--no-browser"]);
    h.ok(&["sync", "enable"]);
    h
}

/// An executable outside the repository whose name carries a canary, so `argv[0]` does.
fn tool_with_canary() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{GITHUB}.sh"));
    std::fs::write(&path, "#!/bin/sh\necho changed > a.txt\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    (dir, path)
}

/// A GET against the web UI with the daemon's bearer token.
fn http_get(h: &Harness, path: &str) -> String {
    let addr = std::fs::read_to_string(h.state().join("ui.addr")).unwrap();
    let token = std::fs::read_to_string(h.state().join("ui.token")).unwrap();
    let addr = addr.trim();
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        token.trim()
    )
    .unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{path}: {out}");
    out
}

/// Everything git holds for the repository: every object, decompressed, and the refs' messages.
fn git_everything(h: &Harness) -> Vec<u8> {
    let run = |args: &[&str]| -> Vec<u8> {
        std::process::Command::new("git")
            .current_dir(h.path())
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git")
            .stdout
    };
    let mut all = run(&["cat-file", "--batch-all-objects", "--batch"]);
    all.extend(run(&[
        "for-each-ref",
        "refs/engram",
        "--format=%(contents)",
    ]));
    all
}

fn wait_for_run_events(stub: &Stub, run_id: &str) {
    assert!(
        stub.wait(60, |s| {
            let kinds: Vec<(String, String)> = s
                .pushes
                .iter()
                .flat_map(|b| b["events"].as_array().cloned().unwrap_or_default())
                .map(|e| {
                    (
                        e["kind"].as_str().unwrap_or("").to_owned(),
                        e["id"].as_str().unwrap_or("").to_owned(),
                    )
                })
                .collect();
            kinds.iter().filter(|(k, _)| k == "snapshot").count() >= 2
                && kinds.iter().any(|(k, id)| k == "intent" && id == run_id)
        }),
        "the run's intent and its snapshots reach the server"
    );
    // The end of the run is a second event for the same intent; give it a moment to be sent.
    stub.wait(10, |s| {
        s.pushes
            .iter()
            .flat_map(|b| b["events"].as_array().cloned().unwrap_or_default())
            .filter(|e| e["kind"] == "intent" && e["id"] == run_id)
            .any(|e| e["data"]["status"] == "closed")
    });
}

// ---------------------------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------------------------

#[test]
fn a_secret_in_argv_label_or_environment_appears_in_no_stored_or_synced_form() {
    let stub = Stub::start();
    let h = enabled(&stub);
    let (_keep, tool) = tool_with_canary();

    let mut cmd = h.engram_command(&[
        "run",
        "--label",
        LABEL,
        "--agent",
        "bot",
        "--",
        tool.to_str().unwrap(),
        GITHUB,
        ANTHROPIC,
        PLAIN,
        "--password",
        PLAIN,
    ]);
    cmd.env("ENGRAM_CANARY_ENV", ENV_VALUE);
    let out = cmd.output().unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    assert_eq!(harness::shell_code(out.status), Some(0), "{stderr}");
    let run_id = run_id_in(&stderr);
    wait_for_run_events(&stub, &run_id);

    // Every sink, as bytes.
    let mut sinks: Vec<(String, Vec<u8>)> = vec![
        ("the CLI's stdout".into(), stdout.into_bytes()),
        ("the CLI's stderr".into(), stderr.into_bytes()),
        ("git objects and refs/engram".into(), git_everything(&h)),
        (
            "sync bodies".into(),
            stub.with(|s| s.raw.join("\n")).into_bytes(),
        ),
        (
            "GET /api/intents".into(),
            http_get(&h, "/api/intents").into_bytes(),
        ),
        (
            "GET /api/intent/<run>".into(),
            http_get(&h, &format!("/api/intent/{run_id}")).into_bytes(),
        ),
        ("engram show".into(), h.ok(&["show", &run_id]).into_bytes()),
        (
            "engram show --json".into(),
            h.ok(&["--json", "show", &run_id]).into_bytes(),
        ),
        ("engram list".into(), h.ok(&["list"]).into_bytes()),
    ];
    let mcp = h.mcp_call(
        "engram_list_intents",
        serde_json::json!({ "repo": h.path().display().to_string() }),
    );
    sinks.push(("an MCP session".into(), mcp.to_string().into_bytes()));
    // The state directory: the index, its -wal and -shm, the journal inside it, the log.
    for needle in [GITHUB, ANTHROPIC, PLAIN, LABEL, ENV_VALUE] {
        let files = h.state_dir_contains(needle.as_bytes());
        assert!(
            files.is_empty(),
            "{needle} is in the state directory: {files:?}"
        );
        for (name, bytes) in &sinks {
            assert!(
                !contains(bytes, needle.as_bytes()),
                "{needle} leaked into {name}:\n{}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    // What was stored is the redacted form, not nothing.
    let detail = show(&h, &run_id);
    assert_eq!(detail["run"]["argc"], 6);
    assert_eq!(detail["run"]["args_recorded"], false);
    assert!(
        !detail["run"]["argv0"].as_str().unwrap().contains("CANARY"),
        "{detail}"
    );
    // And without --record-args there is nothing to read back.
    let args = h.ok(&["show", &run_id, "--args"]);
    assert!(args.contains("No arguments were recorded"), "{args}");
}

#[test]
fn an_unprefixed_secret_in_the_label_is_stored_because_the_scanner_only_knows_prefixes() {
    // The documented limit of `--label`: user text goes through the scanner and nothing else.
    // Pinned so the sentence in `--help` and the docs stays true.
    let h = local();
    let ran = engram_run(&h, &["--quiet", "--label", PLAIN], &["true"]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(
        !h.state_dir_contains(PLAIN.as_bytes()).is_empty(),
        "stored as typed"
    );
    let help = h.ok(&["run", "--help"]);
    assert!(help.contains("token prefixes"), "the help says so: {help}");
}

#[test]
fn record_args_stores_redacted_arguments_locally_and_never_where_they_could_travel() {
    let stub = Stub::start();
    let h = enabled(&stub);

    let ran = engram_run(
        &h,
        &["--record-args"],
        &[
            "sh",
            "-c",
            "echo changed > a.txt",
            "sh",
            GITHUB,
            ANTHROPIC,
            "--password",
            MASKED,
            "--api-key=",
            POSITIONAL,
        ],
    );
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let run_id = ran.run_id();
    wait_for_run_events(&stub, &run_id);

    // Pattern canaries are gone from everything, and so is the masked value.
    for needle in [GITHUB, ANTHROPIC, MASKED] {
        let files = h.state_dir_contains(needle.as_bytes());
        assert!(files.is_empty(), "{needle} stored: {files:?}");
        assert!(!ran.stderr.contains(needle) && !ran.stdout.contains(needle));
    }
    // A positional secret is stored, locally: the scanner cannot know it. Pinned so the
    // documented limit stays true.
    assert!(
        !h.state_dir_contains(POSITIONAL.as_bytes()).is_empty(),
        "an unflagged positional argument is recorded as typed"
    );

    // `RunArgs` returns it, redacted and masked.
    let args = h.ok(&["show", &run_id, "--args"]);
    assert!(args.contains(POSITIONAL), "{args}");
    assert!(
        args.contains("[MASKED]"),
        "--password's value is masked: {args}"
    );
    for never in [GITHUB, ANTHROPIC, MASKED] {
        assert!(!args.contains(never), "{never}: {args}");
    }
    let json: Value = serde_json::from_str(&h.ok(&["--json", "show", &run_id, "--args"])).unwrap();
    assert!(
        json["run_args"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a == POSITIONAL),
        "{json}"
    );

    // Nowhere it could travel: IntentDetail, the web UI, MCP, git, the CLI's own output, sync.
    let mut travel: Vec<(&str, Vec<u8>)> = vec![
        (
            "engram show --json",
            h.ok(&["--json", "show", &run_id]).into_bytes(),
        ),
        ("engram show", h.ok(&["show", &run_id]).into_bytes()),
        (
            "GET /api/intent/<run>",
            http_get(&h, &format!("/api/intent/{run_id}")).into_bytes(),
        ),
        (
            "GET /api/intents",
            http_get(&h, "/api/intents").into_bytes(),
        ),
        ("git", git_everything(&h)),
        ("sync bodies", stub.with(|s| s.raw.join("\n")).into_bytes()),
        ("the CLI's stderr", ran.stderr.clone().into_bytes()),
    ];
    travel.push((
        "an MCP session",
        h.mcp_call(
            "engram_list_intents",
            serde_json::json!({ "repo": h.path().display().to_string() }),
        )
        .to_string()
        .into_bytes(),
    ));
    for (name, bytes) in &travel {
        assert!(
            !contains(bytes, POSITIONAL.as_bytes()),
            "arguments leaked into {name}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Sync
// ---------------------------------------------------------------------------------------------

#[test]
fn the_server_gets_the_run_as_redacted_intent_metadata_and_two_snapshots() {
    let stub = Stub::start();
    let h = enabled(&stub);
    let (_keep, tool) = tool_with_canary();
    // A tool that keeps a readable name: only the path differs from what is synced.
    let named = tool.parent().unwrap().join("builder.sh");
    std::fs::copy(&tool, &named).unwrap();
    std::fs::set_permissions(&named, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ran = engram_run(
        &h,
        &[],
        &[
            named.to_str().unwrap(),
            "first-arg",
            "second-arg",
            "third-arg",
        ],
    );
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let run_id = ran.run_id();
    wait_for_run_events(&stub, &run_id);

    assert!(
        stub.with(|s| s.invalid.clone()).is_empty(),
        "the server's validator accepted every body"
    );
    let events = stub.events();

    // The intent: ordinary metadata, no body.
    let intent = events
        .iter()
        .filter(|(k, id, _)| k == "intent" && *id == run_id)
        .map(|(_, _, e)| e.clone())
        .next_back()
        .expect("the run's intent");
    assert_eq!(intent["data"]["adapter"], "other", "{intent}");
    assert_eq!(intent["data"]["source"], "manual", "{intent}");
    assert_eq!(
        intent["data"]["title"], "builder.sh",
        "the basename, as the label: {intent}"
    );
    assert_eq!(intent["data"]["agent"], "builder.sh");
    assert_eq!(intent["data"]["body"], Value::Null);
    assert_eq!(intent["data"]["confidence"], 50);
    assert_eq!(intent["data"]["status"], "closed");

    // Two boundary snapshots with fixed labels.
    let labels: Vec<String> = events
        .iter()
        .filter(|(k, _, _)| k == "snapshot")
        .filter_map(|(_, _, e)| e["data"]["label"].as_str().map(str::to_owned))
        .collect();
    assert!(
        labels.iter().any(|l| l == "engram run: start"),
        "{labels:?}"
    );
    assert!(labels.iter().any(|l| l == "engram run: end"), "{labels:?}");

    // No field for argv, argc, the working directory, the exit status or the supervisor in any
    // body, and neither the full path of `argv[0]` nor an argument.
    let raw = stub.with(|s| s.raw.join("\n"));
    for banned in [
        "argv",
        "argc",
        "cwd",
        "exit_code",
        "exit_signal",
        "actor_pid",
        "args_json",
        "first-arg",
        "second-arg",
        "third-arg",
    ] {
        assert!(!raw.contains(banned), "{banned} left the machine: {raw}");
    }
    let dir = named.parent().unwrap().display().to_string();
    assert!(
        !raw.contains(&dir),
        "the full path of argv[0] left the machine: {raw}"
    );
    // The basename travels only as the title and the agent.
    let mut as_values = Vec::new();
    for e in &events {
        collect_strings(&e.2, &mut as_values);
    }
    assert!(as_values.iter().any(|s| s == "builder.sh"));
}

fn collect_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}

#[test]
fn a_repository_that_is_not_opted_in_syncs_nothing_for_a_run() {
    let stub = Stub::start();
    let h = local();
    h.ok(&["login", &stub.url(), "--no-browser"]); // signed in, not opted in
    let ran = engram_run(&h, &["--quiet"], &["sh", "-c", "echo changed > a.txt"]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        count(&h, "SELECT COUNT(*) FROM sync_outbox"),
        0,
        "nothing queued"
    );
    assert_eq!(stub.push_count(), 0, "nothing sent");
    let s = h.json(&["sync", "status"])["sync_status"].clone();
    assert_eq!(s["mode"], "client");
    let _ = IDENTITY;
}

#[test]
fn local_mode_writes_no_outbox_row_for_a_run() {
    let h = local();
    let ran = engram_run(&h, &["--quiet"], &["sh", "-c", "echo changed > a.txt"]);
    assert_eq!(ran.code, Some(0));
    assert_eq!(count(&h, "SELECT COUNT(*) FROM sync_outbox"), 0);
}
