//! The phase 1 acceptance criteria, driven through the real binaries.
//!
//! From `docs/DESIGN-PHASE1.md` §1. A developer finishes an agent session that went subtly
//! wrong and, without reading documentation:
//!
//! 1. `engram list` shows the session by its prompt, not by a commit sha.
//! 2. `engram diff <id>` shows what it did.
//! 3. `engram restore --before <id>` puts the working tree back.
//! 4. Every unrelated change made in that window survives, tracked or not.
//! 5. `engram undo` reverses step 3 exactly.
//! 6. `git log`, `git status -sb` and the current branch are byte-identical before and after.
//!
//! Criterion 6 is the trust contract, and it gets the most assertions: if this tool can surprise
//! someone about the state of their git repository, nothing else about it matters.
//!
//! These drive the real `engram` and `engramd` binaries over a real socket against a real git
//! repository, with `ENGRAM_STATE_DIR` pointed at a scratch directory so a developer's own index
//! is never touched.

mod harness;

use harness::{Harness, cli_binary, target_dir};
use std::process::Command;

// ---------------------------------------------------------------------------

#[test]
fn a_repository_can_be_attached_and_reports_its_state() {
    let h = Harness::new();
    h.write("src/main.rs", "fn main() {}\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "first"]);

    let out = h.ok(&["init"]);
    assert!(out.contains("Watching"), "{out}");

    let v = h.json(&["status"]);
    let repo = &v["status"][0];
    assert_eq!(repo["watching"], true);
    assert_eq!(repo["head_ref"], "refs/heads/main");
    assert_eq!(repo["repo_state"], "clean");
    assert!(
        repo["snapshots"].as_u64().unwrap() >= 1,
        "attaching must take a boundary snapshot, or the first session has no restore point"
    );
}

#[test]
fn an_empty_timeline_says_what_to_do_next() {
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);

    let out = h.ok(&["list"]);
    assert!(out.contains("No intents recorded yet"), "{out}");
    assert!(
        out.contains("engram checkpoint"),
        "an empty state must tell the user how to leave it: {out}"
    );
}

#[test]
fn the_acceptance_criteria_hold_end_to_end() {
    let h = Harness::new();

    // A repository with committed work, staged work, and an unrelated uncommitted edit.
    h.write("src/auth.rs", "pub fn login() { /* good */ }\n");
    h.write("src/db.rs", "pub fn query() {}\n");
    h.write("README.md", "# project\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "first"]);

    h.write("staged.rs", "// staged by the user\n");
    h.git(&["add", "staged.rs"]);

    h.ok(&["init"]);

    // Criterion 6 baseline, captured before Engram does anything further.
    let head_before = h.git(&["rev-parse", "HEAD"]);
    let branch_before = h.git(&["branch", "--show-current"]);
    let status_before = h.git(&["status", "--porcelain=v2", "--branch"]);
    let log_before = h.git(&["log", "--format=%H %T %s"]);
    let reflog_before = h.git(&["reflog", "--format=%H %gs"]);
    let index_before = std::fs::read(h.path().join(".git/index")).unwrap();

    // An agent declares an intent, which establishes the restore point.
    let begun = h.json(&["list"]);
    assert!(
        begun["intents"]["intents"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "a fresh repository has no intents yet: {begun}"
    );

    // Declare the intent the way an MCP agent would, which is also what establishes the
    // restore point.
    let detail = h.mcp_intent_begin("fix the login bug");

    // The session: the agent breaks auth and improves db.
    h.write("src/auth.rs", "pub fn login() { panic!(\"broken\") }\n");
    h.write("src/db.rs", "pub fn query() { /* improved */ }\n");
    h.write("src/ratelimit.rs", "pub struct Bucket;\n");

    assert!(
        h.wait_for_intent_files(3),
        "the daemon should have recorded the edit burst against the intent"
    );

    // The agent finishes and says so. Until an intent is closed every subsequent write is still
    // attributed to it, which is correct while the agent is working and wrong the moment it stops.
    let intent_id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.mcp_intent_end(&intent_id);

    // Now the developer's own unrelated file, after the session ended. This is the case criterion
    // 4 is about, and the one the tool has to get right.
    h.write("NOTES.txt", "my own notes, nothing to do with the agent\n");
    std::thread::sleep(std::time::Duration::from_millis(2_000));

    // 1. The timeline shows something recognisable.
    let snapshots = h.json(&["snapshots"]);
    let list = snapshots["snapshots"].as_array().unwrap();
    assert!(
        list.len() >= 3,
        "expected several snapshots, got {}",
        list.len()
    );

    // Restore by *intent*, which is what a user means by "undo that session" and what
    // criterion 4 constrains. A snapshot id would mean the blunter whole-worktree operation.
    let target = intent_id.as_str();
    let _ = &detail;

    // 2. Diff shows what changed.
    let diff = h.json(&["diff", target]);
    assert!(diff["diff"]["files"].is_array(), "{diff}");

    // 3. Plan, then restore.
    let plan = h.json(&["restore", target, "--before", "--dry-run"]);
    let ops = plan["plan"]["ops"].as_u64().unwrap();
    assert!(ops >= 3, "expected the session's files in the plan: {plan}");

    let restored = h.json(&["restore", target, "--before", "--yes"]);
    let result = &restored["restored"];
    assert!(result["ops_applied"].as_u64().unwrap() >= 3, "{restored}");

    // 3 continued: the working tree is back.
    assert_eq!(
        h.read("src/auth.rs"),
        "pub fn login() { /* good */ }\n",
        "the broken change must be undone"
    );
    assert_eq!(
        h.read("src/db.rs"),
        "pub fn query() {}\n",
        "everything in the session is undone together"
    );
    assert!(
        !h.exists("src/ratelimit.rs"),
        "a file the session created must be removed"
    );

    // 4. Unrelated work survives. This criterion was in the design and *not* asserted here at
    // first, and the omission cost a real bug: a whole-worktree restore deleted an unrelated
    // note file, because the pre-intent snapshot predated it. Caught by running against a real
    // repository, which is the argument for doing that early.
    assert!(
        h.exists("NOTES.txt"),
        "an untracked file created during the session but unrelated to it must survive"
    );
    assert_eq!(
        h.read("NOTES.txt"),
        "my own notes, nothing to do with the agent\n",
        "and survive unmodified"
    );

    // 6. Git state is untouched.
    assert_eq!(head_before, h.git(&["rev-parse", "HEAD"]), "HEAD moved");
    assert_eq!(
        branch_before,
        h.git(&["branch", "--show-current"]),
        "branch changed"
    );
    assert_eq!(
        log_before,
        h.git(&["log", "--format=%H %T %s"]),
        "history changed"
    );
    assert_eq!(
        reflog_before,
        h.git(&["reflog", "--format=%H %gs"]),
        "the HEAD reflog was written to"
    );
    assert_eq!(
        index_before,
        std::fs::read(h.path().join(".git/index")).unwrap(),
        "the index was rewritten: the user's staged work is theirs"
    );
    // Criterion 6 is that git state is identical "except for working-tree content". The developer
    // created NOTES.txt after the baseline was captured, and an untracked file *is* working-tree
    // content, so that one line is a legitimate difference. Everything else must match byte for
    // byte — in particular the staged entry for staged.rs, which belongs to the user.
    let status_after = h.git(&["status", "--porcelain=v2", "--branch"]);
    let strip_notes = |s: &str| {
        s.lines()
            .filter(|l| !l.contains("NOTES.txt"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        strip_notes(&status_before),
        strip_notes(&status_after),
        "apart from the developer's own untracked file, git status must be unchanged"
    );
    assert!(
        status_after.contains("? NOTES.txt"),
        "and the developer's file must still be there, untracked as it was: {status_after}"
    );

    // The documented limitation, asserted so it cannot change silently: a file written inside the
    // agent's burst window is attributed to the intent and is reverted with it. Honest rather than
    // hidden, and the restore plan lists it so a user can narrow with --paths.
    let mixed = Harness::new();
    mixed.write("a.rs", "original\n");
    mixed.ok(&["init"]);
    mixed.mcp_intent_begin("a session with a concurrent human edit");
    mixed.write("a.rs", "agent output\n");
    mixed.write("human.txt", "written in the same window\n");
    assert!(mixed.wait_for_intent_files(2));
    let intent = mixed.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let p = mixed.json(&["restore", &intent, "--before", "--dry-run"]);
    let listed: Vec<&str> = p["plan"]["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(
        listed.contains(&"human.txt"),
        "a same-window write is attributed to the intent, and the plan must say so plainly: \
         {listed:?}"
    );

    // 5. Undo reverses it.
    let undone = h.json(&["undo"]);
    assert!(
        undone["restored"]["ops_applied"].as_u64().unwrap() >= 3,
        "{undone}"
    );
    assert!(
        h.read("src/auth.rs").contains("broken"),
        "undo must bring the agent's output back"
    );
    assert!(h.exists("src/ratelimit.rs"), "including files it created");
}

#[test]
fn a_partial_restore_leaves_other_work_alone() {
    let h = Harness::new();
    h.write("src/auth.rs", "good auth\n");
    h.write("src/db.rs", "good db\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "first"]);
    h.ok(&["init"]);

    let checkpoint = h.json(&["checkpoint", "-m", "before"]);
    let target = checkpoint["snapshot"]["id"].as_str().unwrap().to_owned();

    h.write("src/auth.rs", "broken auth\n");
    h.write("src/db.rs", "improved db\n");
    assert!(h.wait_for_snapshot_count(3));

    let out = h.json(&["restore", &target, "--paths", "src/auth.rs", "--yes"]);
    assert_eq!(out["restored"]["ops_applied"], 1, "{out}");

    assert_eq!(
        h.read("src/auth.rs"),
        "good auth\n",
        "the bad change is undone"
    );
    assert_eq!(
        h.read("src/db.rs"),
        "improved db\n",
        "the good change survives — this is the common real case"
    );
}

#[test]
fn secrets_are_never_captured_and_the_refusal_is_explained() {
    let h = Harness::new();
    h.write("src/main.rs", "fn main() {}\n");
    h.write(".env", "AWS_SECRET_ACCESS_KEY=hunter2\n");
    h.write(
        "src/creds.rs",
        "const K: &str = \"AKIAIOSFODNN7EXAMPLE\";\n",
    );
    h.ok(&["init"]);

    // Both refusals are explained rather than silent.
    let env = h.json(&["policy", "explain", ".env"]);
    assert_eq!(env["policy"]["captured"], false, "{env}");
    assert!(
        env["policy"]["reason"]
            .as_str()
            .unwrap()
            .contains("builtin"),
        "{env}"
    );

    let creds = h.json(&["policy", "explain", "src/creds.rs"]);
    assert_eq!(creds["policy"]["captured"], false, "{creds}");
    assert!(
        creds["policy"]["reason"].as_str().unwrap().contains("AWS"),
        "a credential in ordinary source must be caught by content: {creds}"
    );

    let ok = h.json(&["policy", "explain", "src/main.rs"]);
    assert_eq!(ok["policy"]["captured"], true, "{ok}");

    // And the credential never reached the object database.
    let objects = h.git(&["cat-file", "--batch-all-objects", "--batch-check"]);
    for line in objects.lines() {
        let mut parts = line.split_whitespace();
        let (Some(oid), Some("blob")) = (parts.next(), parts.next()) else {
            continue;
        };
        let content = h.git(&["cat-file", "blob", oid]);
        assert!(
            !content.contains("hunter2") && !content.contains("AKIAIOSFODNN7EXAMPLE"),
            "blob {oid} contains a credential"
        );
    }
}

#[test]
fn doctor_reports_on_a_healthy_repository() {
    let h = Harness::new();
    h.write("a.rs", "fn main() {}\n");
    h.ok(&["init"]);

    let v = h.json(&["doctor"]);
    let checks = v["doctor"]["checks"].as_array().unwrap();
    let names: Vec<&str> = checks.iter().map(|c| c["name"].as_str().unwrap()).collect();

    for expected in ["ref backend", "unresolved restores", "watcher"] {
        assert!(
            names.contains(&expected),
            "missing check {expected}: {names:?}"
        );
    }
    let watcher = checks.iter().find(|c| c["name"] == "watcher").unwrap();
    assert_eq!(watcher["ok"], true, "the watcher should be running");
}

#[test]
fn a_restore_needing_confirmation_refuses_when_not_a_terminal() {
    // Silence from a piped stdin must never be read as consent.
    let h = Harness::new();
    for i in 0..(engram_git::restore::CONFIRM_THRESHOLD + 20) {
        h.write(&format!("f{i}.rs"), "before\n");
    }
    h.ok(&["init"]);
    let checkpoint = h.json(&["checkpoint", "-m", "before"]);
    let target = checkpoint["snapshot"]["id"].as_str().unwrap().to_owned();

    for i in 0..(engram_git::restore::CONFIRM_THRESHOLD + 20) {
        h.write(&format!("f{i}.rs"), "after\n");
    }
    assert!(h.wait_for_snapshot_count(3));

    let (stdout, stderr, success) = h.engram(&["restore", &target]);
    assert!(
        !success,
        "a large restore must not proceed unconfirmed:\n{stdout}"
    );
    assert!(
        stderr.contains("--yes"),
        "the error must say how to proceed deliberately: {stderr}"
    );
    assert_eq!(h.read("f0.rs"), "after\n", "nothing may have changed");
}

#[test]
fn the_mcp_server_reaches_the_daemon() {
    let h = Harness::new();
    h.write("src/main.rs", "fn main() {}\n");
    h.ok(&["init"]);

    // Drive the MCP server as an agent host would: one JSON message per line on stdin.
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "engram_intent_begin",
            "arguments": { "title": "add rate limiting", "repo": h.path().display().to_string() },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": { "elicitation": {} }
            }
        }
    });

    let mut child = Command::new(cli_binary())
        .current_dir(h.path())
        .args(["mcp"])
        .env("ENGRAM_STATE_DIR", h.state.path())
        .env(
            "PATH",
            format!(
                "{}:{}",
                target_dir().display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn engram mcp");

    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "{request}").unwrap();
    }
    let out = child.wait_with_output().expect("mcp output");
    let text = String::from_utf8_lossy(&out.stdout);
    let reply: serde_json::Value = serde_json::from_str(text.trim().lines().next().unwrap_or(""))
        .unwrap_or_else(|e| panic!("not json: {e}\n{text}"));

    let structured = &reply["result"]["structuredContent"];
    assert!(
        structured["intent_id"].is_string(),
        "the MCP server must have reached the daemon: {reply}"
    );
    assert!(
        structured["before_snapshot_id"].is_string(),
        "declaring an intent must establish a restore point: {reply}"
    );

    // And the intent is visible from the CLI, which is the whole point of one schema and three
    // consumers.
    let list = h.json(&["list"]);
    let intents = list["intents"]["intents"].as_array().unwrap();
    assert_eq!(intents.len(), 1, "{list}");
    assert_eq!(intents[0]["title"], "add rate limiting");
    assert_eq!(intents[0]["source"], "mcp");
    assert_eq!(
        intents[0]["confidence"], 100,
        "a declared intent is certain"
    );
}
