//! End-to-end tests for the five capabilities added after the competitive gap analysis.
//!
//! These drive the real binaries against real git repositories with a real daemon, because every
//! one of these features has a failure mode that only appears when the pieces are wired together.
//! The unit tests prove the policies; these prove the wiring.

mod harness;

use harness::Harness;
use serde_json::Value;

// ---------------------------------------------------------------------------
// 5. `engram diff` shows content
// ---------------------------------------------------------------------------

#[test]
fn diff_shows_the_actual_lines_that_changed() {
    let h = Harness::new();
    h.write("src/lib.rs", "one\ntwo\nthree\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let intent = h.mcp_intent_begin("rewrite the middle line");
    let intent_id = intent["result"]["structuredContent"]["intent_id"]
        .as_str()
        .expect("intent id")
        .to_owned();

    h.write("src/lib.rs", "one\nTWO\nthree\nfour\n");
    assert!(h.wait_for_intent_files(1), "the edit was never captured");
    h.mcp_intent_end(&intent_id);

    let d = &h.json(&["diff", &intent_id])["diff"];
    assert_eq!(
        d["files"][0]["path"], "src/lib.rs",
        "diff did not find the changed file: {d}"
    );
    assert_eq!(d["files"][0]["change"], "modify");
    assert_eq!(d["added"], 2, "+TWO and +four: {d}");
    assert_eq!(d["removed"], 1, "-two: {d}");

    let unified = d["unified"].as_str().expect("unified diff text");
    assert!(unified.contains("--- a/src/lib.rs"), "{unified}");
    assert!(unified.contains("-two"), "{unified}");
    assert!(unified.contains("+TWO"), "{unified}");
    assert!(unified.contains("+four"), "{unified}");

    // And the human rendering carries it too, since that is what most people see.
    let text = h.ok(&["diff", &intent_id]);
    assert!(text.contains("+TWO"), "{text}");
    assert!(text.contains("insertion(s)"), "{text}");
}

#[test]
fn diff_of_a_snapshot_shows_what_changed_since_it() {
    // The bug this pins down. Both sides of the diff resolved through the same path, so naming a
    // *snapshot* produced that snapshot on both sides and the command always answered "No
    // differences" — silently answering a different question than the one asked. The first
    // version of the test above used an intent id and sailed past it.
    let h = Harness::new();
    h.write("main.rs", "fn main() {\n    println!(\"hello\");\n}\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let snap = h.json(&["checkpoint", "-m", "before the edit"])["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    h.write(
        "main.rs",
        "fn main() {\n    println!(\"goodbye\");\n    println!(\"extra\");\n}\n",
    );
    // Waiting on a snapshot *count* is not enough here: `engram init` already takes a boundary
    // snapshot, so the count reaches two before the edit is captured and the poll returns during
    // the window where the checkpoint is still the newest snapshot. Wait for the condition the
    // assertion actually depends on.
    assert!(
        h.poll(|h| newest_snapshot(h).is_some_and(|newest| newest != snap)),
        "the edit was never captured as a newer snapshot"
    );

    let d = &h.json(&["diff", &snap])["diff"];
    assert_eq!(
        d["files"][0]["path"], "main.rs",
        "diffing a snapshot must show what changed since it: {d}"
    );
    let unified = d["unified"].as_str().unwrap_or_default();
    assert!(unified.contains("-    println!(\"hello\");"), "{unified}");
    assert!(unified.contains("+    println!(\"goodbye\");"), "{unified}");

    let text = h.ok(&["diff", &snap]);
    assert!(
        !text.contains("No differences"),
        "a changed file must never render as no differences: {text}"
    );
}

#[test]
fn diffing_the_newest_snapshot_says_so_instead_of_claiming_nothing_changed() {
    // "No differences" would read as "nothing has changed", when the truth is "there is nothing
    // after this to compare with". Different facts, and the second one is actionable.
    let h = Harness::new();
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let snap = h.json(&["checkpoint", "-m", "newest"])["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (_, stderr, ok) = h.engram(&["diff", &snap]);
    assert!(!ok);
    assert!(
        stderr.contains("most recent snapshot") && stderr.contains("--vs"),
        "the message has to name the way out: {stderr}"
    );
}

#[test]
fn diff_stat_reports_counts_without_the_text() {
    let h = Harness::new();
    h.write("a.txt", "1\n2\n3\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let intent = h.mcp_intent_begin("touch a file");
    let id = intent["result"]["structuredContent"]["intent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.write("a.txt", "1\nX\n3\n");
    assert!(h.wait_for_intent_files(1));

    let d = &h.json(&["diff", &id, "--stat"])["diff"];
    assert_eq!(d["added"], 1);
    assert_eq!(d["removed"], 1);
    assert!(
        d["unified"].is_null(),
        "--stat must not pay for text it will not show: {d}"
    );
}

// ---------------------------------------------------------------------------
// 3. undo and redo
// ---------------------------------------------------------------------------

#[test]
fn undo_does_not_delete_work_done_after_the_restore() {
    // The bug this pins down. `undo` used to restore the whole worktree to the pre-image, and
    // the pre-image is captured immediately *before* the restore — so it predates anything
    // created afterwards, and undoing deleted it. Same failure that once removed an unrelated
    // notes file through `restore --before`, in a different code path.
    let h = Harness::new();
    h.write("src/app.rs", "original\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let intent = h.mcp_intent_begin("refactor app.rs");
    let id = intent["result"]["structuredContent"]["intent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.write("src/app.rs", "agent rewrote this\n");
    assert!(h.wait_for_intent_files(1));
    h.mcp_intent_end(&id);

    // Undo the agent's session.
    h.ok(&["restore", &id, "--before", "--yes"]);
    assert_eq!(h.read("src/app.rs"), "original\n");

    // Now the developer does something else entirely, after the restore.
    h.write("NOTES.md", "my own notes, nothing to do with the agent\n");
    h.write("src/app.rs", "original\nplus my own line\n");
    assert!(h.wait_for_snapshot_count(2));

    // Changed their mind: put the agent's work back.
    h.ok(&["undo"]);

    assert!(
        h.exists("NOTES.md"),
        "undo deleted a file created after the restore; the pre-image predates it"
    );
    assert_eq!(
        h.read("NOTES.md"),
        "my own notes, nothing to do with the agent\n",
        "undo must leave untouched paths exactly as they were"
    );
    assert_eq!(
        h.read("src/app.rs"),
        "agent rewrote this\n",
        "undo must put back the paths the restore actually wrote"
    );
}

#[test]
fn redo_reapplies_what_the_undo_reversed() {
    let h = Harness::new();
    h.write("src/app.rs", "original\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let intent = h.mcp_intent_begin("change app.rs");
    let id = intent["result"]["structuredContent"]["intent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.write("src/app.rs", "agent version\n");
    assert!(h.wait_for_intent_files(1));
    h.mcp_intent_end(&id);

    h.ok(&["restore", &id, "--before", "--yes"]);
    assert_eq!(h.read("src/app.rs"), "original\n");

    h.ok(&["undo"]);
    assert_eq!(h.read("src/app.rs"), "agent version\n");

    // Redo reverses the undo, landing back where the restore left things.
    h.ok(&["redo"]);
    assert_eq!(
        h.read("src/app.rs"),
        "original\n",
        "redo must re-apply the restore the undo reversed"
    );

    // And the pair composes: undo again returns to the agent's version.
    h.ok(&["undo"]);
    assert_eq!(h.read("src/app.rs"), "agent version\n");
}

#[test]
fn redo_without_an_undo_is_refused_with_an_actionable_message() {
    let h = Harness::new();
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    // Nothing has been restored at all.
    let (_, stderr, ok) = h.engram(&["redo"]);
    assert!(!ok, "redo with no history must fail");
    assert!(
        stderr.contains("nothing to redo"),
        "the message has to say what is missing: {stderr}"
    );

    // Now restore something, so the last event is a restore rather than an undo.
    let checkpoint = h.json(&["checkpoint", "-m", "before"]);
    let snap = checkpoint["snapshot"]["id"].as_str().unwrap().to_owned();
    h.write("a.txt", "y\n");
    assert!(h.wait_for_snapshot_count(2));
    h.ok(&["restore", &snap, "--yes"]);

    let (_, stderr, ok) = h.engram(&["redo"]);
    assert!(!ok);
    assert!(
        stderr.contains("not an undo"),
        "redo has to explain that the last operation was not a reversal: {stderr}"
    );
}

#[test]
fn an_intent_restore_with_no_recorded_paths_is_refused_and_deletes_nothing() {
    // G5. An intent that touched nothing has no paths to scope a restore to. The old rule fell
    // through to the whole worktree, so `restore <intent>` deleted every file created after the
    // intent's snapshot, while `restore --before <intent>` quietly did nothing. Both forms must
    // refuse, and name the command that does restore the whole tree.
    let h = Harness::new();
    h.write("src/app.rs", "original\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let intent = h.mcp_intent_begin("closed with no edits");
    let id = intent["result"]["structuredContent"]["intent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.mcp_intent_end(&id);

    // Past the burst window, so the new file is not attributed to the intent.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let before_later = status_snapshots(&h);
    h.write("LATER.txt", "written after the intent closed\n");
    assert!(h.wait_for_snapshot_count(before_later + 1));

    let refused_with_guidance = |stderr: &str| {
        assert!(
            stderr.contains("recorded no file changes"),
            "the refusal has to say why: {stderr}"
        );
        assert!(
            stderr.contains("engram restore "),
            "the refusal has to name the whole-worktree command: {stderr}"
        );
    };

    let (stdout, stderr, ok) = h.engram(&["restore", &id, "--yes"]);
    assert_eq!(
        h.read("LATER.txt"),
        "written after the intent closed\n",
        "a restore scoped to an empty intent deleted a file created after it:\n{stdout}{stderr}"
    );
    assert!(!ok, "a restore scoped to an intent with no paths must fail");
    refused_with_guidance(&stderr);

    let (_, stderr, ok) = h.engram(&["restore", &id, "--dry-run"]);
    assert!(!ok, "the preview must refuse the same way the apply does");
    refused_with_guidance(&stderr);

    let (_, stderr, ok) = h.engram(&["restore", "--before", &id, "--yes"]);
    assert!(!ok, "--before over an empty intent must refuse too");
    refused_with_guidance(&stderr);
    assert!(h.exists("LATER.txt"));

    let mcp = h.mcp_call(
        "engram_restore",
        serde_json::json!({ "id": id, "repo": h.path().display().to_string() }),
    );
    let message = mcp["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("MCP restore must be a JSON-RPC error: {mcp}"));
    assert!(message.contains("recorded no file changes"), "{message}");
    assert!(h.exists("LATER.txt"));

    // Positive control: naming a snapshot still restores the whole worktree.
    let checkpoint = h.json(&["checkpoint", "-m", "before NEW"]);
    let snap = checkpoint["snapshot"]["id"].as_str().unwrap().to_owned();
    let before_new = status_snapshots(&h);
    h.write("NEW.txt", "created after the checkpoint\n");
    assert!(h.wait_for_snapshot_count(before_new + 1));
    h.ok(&["restore", &snap, "--yes"]);
    assert!(
        !h.exists("NEW.txt"),
        "restore <snapshot> is the whole-worktree form and must still delete later files"
    );
    assert!(h.exists("LATER.txt"), "LATER.txt predates the checkpoint");
}

// ---------------------------------------------------------------------------
// 1. the restore/agent-context loop
// ---------------------------------------------------------------------------

#[test]
fn an_agent_learns_on_its_next_call_that_the_user_restored() {
    // The whole point: the human reverts from a terminal while the agent is mid-session. The
    // agent's context still asserts its edits exist, and MCP 2026-07-28 gives the server no way
    // to push. The next tool call is the only channel.
    let h = Harness::new();
    h.write("src/app.rs", "original\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let intent = h.mcp_intent_begin("edit app.rs");
    let id = intent["result"]["structuredContent"]["intent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        intent["result"]["structuredContent"]
            .get("engram_notices")
            .is_none(),
        "nothing has happened yet; a notice here would be noise"
    );

    h.write("src/app.rs", "agent version\n");
    assert!(h.wait_for_intent_files(1));

    // The human reverts, from the CLI, without telling the agent.
    h.ok(&["restore", &id, "--before", "--yes"]);
    assert_eq!(h.read("src/app.rs"), "original\n");

    // The agent's next call carries the news.
    let next = h.mcp_call("engram_list_intents", serde_json::json!({}));
    let notices = next["result"]["structuredContent"]["engram_notices"]
        .as_array()
        .unwrap_or_else(|| panic!("no notice on the next call: {next}"));
    assert_eq!(notices.len(), 1);

    let message = notices[0]["message"].as_str().unwrap();
    assert!(
        message.contains("restored") || message.contains("rewritten"),
        "{message}"
    );
    assert!(
        message.contains("Re-read"),
        "the notice has to tell the agent what to do, not just what happened: {message}"
    );
    let paths = notices[0]["detail"]["paths"].as_array().unwrap();
    assert!(
        paths.iter().any(|p| p == "src/app.rs"),
        "the agent needs the file list to know what to stop trusting: {paths:?}"
    );

    // Text content carries it first, ahead of the answer, because that is what models read.
    let text = next["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("[engram]"), "{text}");

    // Acknowledging stops the repetition.
    let ids: Vec<&str> = notices
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    h.mcp_call(
        "engram_ack_notices",
        serde_json::json!({ "ids": ids, "repo": h.path().display().to_string() }),
    );
    let after = h.mcp_call("engram_list_intents", serde_json::json!({}));
    assert!(
        after["result"]["structuredContent"]
            .get("engram_notices")
            .is_none(),
        "an acknowledged notice must not keep riding along: {after}"
    );
}

#[test]
fn an_agents_own_mcp_restore_leaves_it_no_notice() {
    // G6. The agent that asked for the restore received the result synchronously; a notice on
    // its next call telling it "the user restored files" is false and trains it to ignore
    // notices. The daemon used to record every restore as requested by the CLI.
    let h = Harness::new();
    h.write("src/app.rs", "original\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);
    let repo = h.path().display().to_string();

    let mut mcp = h.mcp_session();
    let begun = mcp.call(serde_json::json!({
        "name": "engram_intent_begin",
        "arguments": { "title": "edit app.rs", "repo": repo }
    }));
    let id = begun["result"]["structuredContent"]["intent_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no intent id: {begun}"))
        .to_owned();
    h.write("src/app.rs", "agent version\n");
    assert!(h.wait_for_intent_files(1));

    let args = serde_json::json!({ "id": id, "before": true, "repo": repo });
    let asked = mcp.call(serde_json::json!({ "name": "engram_restore", "arguments": args }));
    assert_eq!(
        asked["result"]["resultType"], "input_required",
        "an agent restore must ask a human first: {asked}"
    );
    let state = asked["result"]["requestState"]
        .as_str()
        .unwrap_or_else(|| panic!("no requestState: {asked}"))
        .to_owned();
    let applied = mcp.call(serde_json::json!({
        "name": "engram_restore",
        "arguments": args,
        "requestState": state,
        "inputResponses": {
            "confirm_restore": { "action": "accept", "content": { "confirm": true } }
        }
    }));
    assert_eq!(
        applied["result"]["structuredContent"]["applied"], true,
        "the approved restore must apply: {applied}"
    );
    assert_eq!(h.read("src/app.rs"), "original\n");

    let pending = &h.json(&["notices"])["notices"]["notices"];
    assert_eq!(
        pending.as_array().map(Vec::len),
        Some(0),
        "the agent's own restore must leave it no notice: {pending}"
    );
    let next = mcp.call(serde_json::json!({
        "name": "engram_list_intents", "arguments": {}
    }));
    assert!(
        next["result"]["structuredContent"]
            .get("engram_notices")
            .is_none(),
        "the agent's next call must not tell it about its own restore: {next}"
    );
}

#[test]
fn engram_notices_reports_without_consuming_a_delivery() {
    let h = Harness::new();
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let checkpoint = h.json(&["checkpoint", "-m", "before"]);
    let snap = checkpoint["snapshot"]["id"].as_str().unwrap().to_owned();
    h.write("a.txt", "y\n");
    assert!(h.wait_for_snapshot_count(2));
    h.ok(&["restore", &snap, "--yes"]);

    // Looking repeatedly must not spend the agent's three chances.
    for _ in 0..4 {
        let n = &h.json(&["notices"])["notices"];
        assert_eq!(
            n["notices"].as_array().map(Vec::len),
            Some(1),
            "a report that consumes state changes the answer by asking: {n}"
        );
        assert_eq!(n["notices"][0]["delivered"], 0);
    }

    // The agent still gets it.
    let call = h.mcp_call("engram_list_intents", serde_json::json!({}));
    assert!(
        call["result"]["structuredContent"]["engram_notices"]
            .as_array()
            .is_some_and(|a| a.len() == 1)
    );
}

// ---------------------------------------------------------------------------
// 2. garbage collection and pinning
// ---------------------------------------------------------------------------

#[test]
fn gc_dry_run_changes_nothing_and_explains_what_it_would_keep() {
    let h = Harness::new();
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);
    h.ok(&["checkpoint", "-m", "one"]);
    h.ok(&["checkpoint", "-m", "two"]);

    let before = snapshot_count(&h);
    assert!(before >= 2, "expected snapshots to exist");

    let g = &h.json(&["gc", "--dry-run"])["gc"];
    assert_eq!(g["dry_run"], true);
    assert_eq!(g["dropped"], 0);
    assert_eq!(
        g["candidates"].as_array().map(Vec::len),
        Some(0),
        "everything here is minutes old and must be inside the hot window: {g}"
    );
    assert!(
        g["kept"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k["reason"] == "recent"),
        "the report has to say why things survived: {g}"
    );
    assert_eq!(snapshot_count(&h), before, "--dry-run deleted something");
}

#[test]
fn gc_drops_released_snapshots_and_never_the_protected_ones() {
    let h = Harness::new();
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    for i in 0..4 {
        h.write("a.txt", &format!("version {i}\n"));
        assert!(h.wait_for_snapshot_count(u64::try_from(i).unwrap() + 1));
    }
    let before = snapshot_count(&h);

    // `--keep-days 0` releases everything the age bands can release. What survives is what the
    // protection rules hold back, which is the property worth testing.
    let g = &h.json(&["gc", "--keep-days", "0", "--thin-days", "0"])["gc"];
    assert_eq!(g["dry_run"], false);
    assert!(
        g["failures"].as_array().unwrap().is_empty(),
        "every ref should have deleted cleanly: {g}"
    );

    let after = snapshot_count(&h);
    assert!(
        after < before,
        "nothing was collected even with every band released: {g}"
    );
    assert!(
        after >= 1,
        "the newest snapshot is the incremental base and must survive"
    );

    // The daemon still works afterwards: the next capture builds on what is left rather than
    // failing to find a base.
    h.write("a.txt", "after gc\n");
    assert!(
        h.wait_for_snapshot_count(u64::try_from(after).unwrap() + 1),
        "capture stopped working after a sweep"
    );

    // And the note does not claim to have freed disk, which deleting refs does not do.
    let note = g["note"].as_str().unwrap();
    assert!(note.contains("git gc"), "{note}");
}

#[test]
fn a_pinned_snapshot_survives_a_sweep_that_would_otherwise_drop_it() {
    let h = Harness::new();
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    for i in 0..4 {
        h.write("a.txt", &format!("version {i}\n"));
        assert!(h.wait_for_snapshot_count(u64::try_from(i).unwrap() + 1));
    }

    // Pin the oldest, which is the one a sweep would take first.
    let snapshots = h.json(&["snapshots"]);
    let list = snapshots["snapshots"].as_array().unwrap();
    let oldest = list.last().unwrap()["id"].as_str().unwrap().to_owned();
    h.ok(&["pin", &oldest]);

    h.ok(&["gc", "--keep-days", "0", "--thin-days", "0", "--json"]);

    let still_there = h.json(&["snapshots"])["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == oldest.as_str());
    assert!(
        still_there,
        "a pin is a user decision and must outrank the retention policy"
    );

    // Unpinning returns it to the policy.
    h.ok(&["unpin", &oldest]);
    h.ok(&["gc", "--keep-days", "0", "--thin-days", "0", "--json"]);
    let gone = !h.json(&["snapshots"])["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == oldest.as_str());
    assert!(gone, "unpinning must actually release the snapshot");
}

#[test]
fn a_restores_pre_image_survives_gc_so_undo_keeps_working() {
    // "Every restore is undoable" is advertised. Retention must not be able to break it.
    let h = Harness::new();
    h.write("a.txt", "original\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let checkpoint = h.json(&["checkpoint", "-m", "before"]);
    let snap = checkpoint["snapshot"]["id"].as_str().unwrap().to_owned();
    h.write("a.txt", "changed\n");
    assert!(h.wait_for_snapshot_count(2));

    h.ok(&["restore", &snap, "--yes"]);
    assert_eq!(h.read("a.txt"), "original\n");

    h.ok(&["gc", "--keep-days", "0", "--thin-days", "0", "--json"]);

    // Undo must still be possible after the sweep.
    h.ok(&["undo"]);
    assert_eq!(
        h.read("a.txt"),
        "changed\n",
        "gc collected the pre-image of a restore the user was told was reversible"
    );
}

// ---------------------------------------------------------------------------
// 4. session adapters
// ---------------------------------------------------------------------------

/// A Claude Code transcript directory, in the documented layout.
fn claude_fixture(dir: &std::path::Path, repo: &std::path::Path, prompts: &[(&str, &str, &str)]) {
    let projects = dir.join("projects").join("-fixture");
    std::fs::create_dir_all(&projects).unwrap();
    let mut body = String::new();
    for (uuid, ts, text) in prompts {
        body.push_str(
            &serde_json::json!({
                "type": "user",
                "uuid": uuid,
                "sessionId": "11111111-2222-3333-4444-555555555555",
                "cwd": repo.display().to_string(),
                "gitBranch": "main",
                "version": "2.1.63",
                "timestamp": ts,
                "message": { "role": "user", "content": text }
            })
            .to_string(),
        );
        body.push('\n');
    }
    std::fs::write(projects.join("session.jsonl"), body).unwrap();
}

#[test]
fn a_claude_code_session_becomes_an_intent_in_the_timeline() {
    let claude = tempfile::tempdir().unwrap();
    let h = Harness::new().with_env("CLAUDE_CONFIG_DIR", claude.path());
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);

    claude_fixture(
        claude.path(),
        h.path(),
        &[
            (
                "u-1",
                "2026-03-08T12:00:00Z",
                "add rate limiting to the public API\nuse a token bucket",
            ),
            ("u-2", "2026-03-08T12:30:00Z", "now add tests for it"),
        ],
    );

    h.ok(&["init"]);
    let a = &h.json(&["adapters"])["adapters"];
    let claude_status = a["adapters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "claude_code")
        .unwrap_or_else(|| panic!("no claude_code adapter in the report: {a}"));

    assert!(
        claude_status["unavailable"].is_null(),
        "the fixture should look installed: {claude_status}"
    );
    assert_eq!(claude_status["sources"], 1);
    assert_eq!(claude_status["intents_created"], 2);
    assert_eq!(claude_status["parse_failures"], 0);

    // And they show up in the timeline the user actually reads.
    let titles: Vec<String> = h.json(&["list"])["intents"]["intents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        titles.contains(&"add rate limiting to the public API".to_owned()),
        "the title must be the first line of the prompt, not the whole thing: {titles:?}"
    );
    assert!(titles.contains(&"now add tests for it".to_owned()));

    // Adapter attribution is a time-overlap argument and is never presented as certain.
    let confidences: Vec<u64> = h.json(&["list"])["intents"]["intents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["source"] == "adapter")
        .map(|i| i["confidence"].as_u64().unwrap_or_default())
        .collect();
    assert!(
        !confidences.is_empty() && confidences.iter().all(|c| *c < 80),
        "an inferred session must not claim declared-level confidence: {confidences:?}"
    );
}

#[test]
fn re_syncing_the_same_transcript_does_not_duplicate_intents() {
    // Sessions are append-only logs read repeatedly by a background timer, so idempotence is
    // not an optimisation — without it the timeline fills with copies within minutes.
    let claude = tempfile::tempdir().unwrap();
    let h = Harness::new().with_env("CLAUDE_CONFIG_DIR", claude.path());
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    claude_fixture(
        claude.path(),
        h.path(),
        &[("u-1", "2026-03-08T12:00:00Z", "only task")],
    );

    h.ok(&["init"]);
    h.ok(&["adapters"]);
    let first = adapter_intent_count(&h);

    for _ in 0..3 {
        h.ok(&["adapters"]);
    }
    assert_eq!(
        adapter_intent_count(&h),
        first,
        "re-reading a transcript must not create a second intent for the same prompt"
    );
}

#[test]
fn sessions_from_another_repository_are_not_imported() {
    // Every project shares one transcript tree, so this is the difference between a
    // repository's timeline and everyone's.
    let claude = tempfile::tempdir().unwrap();
    let h = Harness::new().with_env("CLAUDE_CONFIG_DIR", claude.path());
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    claude_fixture(
        claude.path(),
        std::path::Path::new("/somewhere/else"),
        &[("u-1", "2026-03-08T12:00:00Z", "not our work")],
    );

    h.ok(&["init"]);
    h.ok(&["adapters"]);
    assert_eq!(adapter_intent_count(&h), 0);
}

#[test]
fn an_absent_agent_is_reported_as_absent_not_as_a_failure() {
    // "Not installed" is the normal case for most people and must not read like something
    // they need to fix.
    let empty = tempfile::tempdir().unwrap();
    let h = Harness::new().with_env("CLAUDE_CONFIG_DIR", empty.path().join("nope"));
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let a = &h.json(&["adapters"])["adapters"];
    let claude = a["adapters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "claude_code")
        .unwrap();
    assert!(
        claude["unavailable"].as_str().is_some_and(|m| m.contains("has not run")),
        "{claude}"
    );

    let text = h.ok(&["adapters"]);
    assert!(text.contains("unavailable"), "{text}");
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// The most recent snapshot id, which `engram snapshots` lists first.
fn newest_snapshot(h: &Harness) -> Option<String> {
    h.json(&["snapshots", "--limit", "1"])["snapshots"][0]["id"]
        .as_str()
        .map(str::to_owned)
}

/// The daemon's own snapshot count, the number `wait_for_snapshot_count` polls.
fn status_snapshots(h: &Harness) -> u64 {
    h.json(&["status"])["status"][0]["snapshots"]
        .as_u64()
        .unwrap_or(0)
}

fn snapshot_count(h: &Harness) -> usize {
    h.json(&["snapshots", "--limit", "200"])["snapshots"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0)
}

fn adapter_intent_count(h: &Harness) -> usize {
    h.json(&["list", "--limit", "200"])["intents"]["intents"]
        .as_array()
        .map(|a| a.iter().filter(|i| i["source"] == "adapter").count())
        .unwrap_or(0)
}

/// Assert a JSON path is present, with the whole value in the failure message.
///
/// Used where a missing field would otherwise produce `None` and an unhelpful panic.
#[allow(dead_code)]
fn require<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.get(key)
        .unwrap_or_else(|| panic!("missing `{key}` in {v}"))
}

// ---------------------------------------------------------------------------
// Blast radius: what a scoped restore leaves behind.
//
// `restore --before <intent>` reverts one session's paths and leaves the rest alone, which is
// what keeps it safe. The consequence nobody was being told about is that a file outside the
// scope which always moves with one inside it ends up disagreeing with what was just reverted.
// ---------------------------------------------------------------------------

/// Edit `paths` together as one burst and wait for it to settle.
fn edit_together(h: &Harness, paths: &[(&str, &str)]) {
    let before = snapshot_count(h);
    for (p, body) in paths {
        h.write(p, body);
    }
    assert!(
        h.poll(|h| snapshot_count(h) > before),
        "burst for {:?} never settled",
        paths.iter().map(|(p, _)| *p).collect::<Vec<_>>()
    );
}

#[test]
fn a_scoped_restore_warns_about_the_files_it_leaves_behind() {
    let h = Harness::new();
    h.write("src/auth.rs", "v0\n");
    h.write("src/token.rs", "v0\n");
    h.write("README.md", "docs\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    // auth.rs and token.rs are written together, repeatedly. That is the coupling.
    for i in 1..=4 {
        edit_together(
            &h,
            &[
                ("src/auth.rs", &format!("v{i}\n")),
                ("src/token.rs", &format!("v{i}\n")),
            ],
        );
    }

    // Now a session touches only auth.rs.
    let intent = h.mcp_intent_begin("tweak auth only");
    let id = intent["result"]["structuredContent"]["intent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.write("src/auth.rs", "session change\n");
    assert!(h.wait_for_intent_files(1));
    h.mcp_intent_end(&id);

    let plan = &h.json(&["restore", &id, "--before", "--dry-run"])["plan"];
    let coupled = plan["coupled"].as_array().expect("coupled list");
    let token = coupled
        .iter()
        .find(|c| c["path"] == "src/token.rs")
        .unwrap_or_else(|| panic!("token.rs should be flagged: {plan}"));

    assert_eq!(token["risk"], "high", "{token}");
    assert!(token["confidence"].as_u64().unwrap() >= 50);
    assert!(
        !coupled.iter().any(|c| c["path"] == "README.md"),
        "an unrelated file must not be flagged: {coupled:?}"
    );
    assert!(
        !coupled.iter().any(|c| c["path"] == "src/auth.rs"),
        "a file inside the scope is being restored and is not collateral"
    );

    // And the human rendering says it, with the right epistemic hedge.
    let text = h.ok(&["restore", &id, "--before", "--dry-run"]);
    assert!(text.contains("src/token.rs"), "{text}");
    assert!(
        text.contains("not static analysis"),
        "co-change must never be presented as a dependency: {text}"
    );
}

#[test]
fn a_whole_worktree_restore_reports_no_coupling_because_it_has_no_outside() {
    let h = Harness::new();
    h.write("a.txt", "v0\n");
    h.write("b.txt", "v0\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let snap = h.json(&["checkpoint", "-m", "before"])["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for i in 1..=3 {
        edit_together(
            &h,
            &[("a.txt", &format!("v{i}\n")), ("b.txt", &format!("v{i}\n"))],
        );
    }

    let plan = &h.json(&["restore", &snap, "--dry-run"])["plan"];
    assert!(
        plan["coupled"].as_array().unwrap().is_empty(),
        "every file is already in the change set, so there is nothing outside to warn about: {plan}"
    );
}

#[test]
fn blast_radius_is_available_as_its_own_command_and_as_diagrams() {
    let h = Harness::new();
    h.write("src/core.rs", "v0\n");
    h.write("src/helper.rs", "v0\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    for i in 1..=3 {
        edit_together(
            &h,
            &[
                ("src/core.rs", &format!("v{i}\n")),
                ("src/helper.rs", &format!("v{i}\n")),
            ],
        );
    }

    let b = &h.json(&["blast-radius", "--paths", "src/core.rs"])["blast"];
    assert_eq!(b["scope"][0], "src/core.rs");
    assert_eq!(b["neighbours"][0]["path"], "src/helper.rs");
    assert!(b["bursts_considered"].as_u64().unwrap() >= 3);

    // Graphviz, for anything bigger than the dialog can show.
    let dot = h.ok(&["blast-radius", "--paths", "src/core.rs", "--format", "dot"]);
    assert!(dot.starts_with("digraph blast_radius {"), "{dot}");
    assert!(dot.contains("\"src/core.rs\""), "{dot}");
    assert!(dot.contains("\"src/helper.rs\""), "{dot}");
    assert!(dot.trim_end().ends_with('}'), "{dot}");

    let mermaid = h.ok(&[
        "blast-radius",
        "--paths",
        "src/core.rs",
        "--format",
        "mermaid",
    ]);
    assert!(mermaid.starts_with("flowchart LR"), "{mermaid}");
    assert!(mermaid.contains("src/helper.rs"), "{mermaid}");

    let (_, stderr, ok) = h.engram(&["blast-radius", "--paths", "src/core.rs", "--format", "png"]);
    assert!(!ok && stderr.contains("unknown --format"), "{stderr}");
}

#[test]
fn a_bulk_edit_does_not_make_everything_look_coupled() {
    // The quality control the whole signal depends on. One formatter run across the tree
    // would otherwise connect every file to every other and bury any real edge.
    let h = Harness::new();
    let names: Vec<String> = (0..60).map(|i| format!("src/f{i}.rs")).collect();
    for n in &names {
        h.write(n, "v0\n");
    }
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    for round in 1..=3 {
        let before = snapshot_count(&h);
        for n in &names {
            h.write(n, &format!("v{round}\n"));
        }
        assert!(h.poll(|h| snapshot_count(h) > before), "bulk burst {round}");
    }

    let b = &h.json(&["blast-radius", "--paths", "src/f0.rs"])["blast"];
    assert!(
        b["neighbours"].as_array().unwrap().is_empty(),
        "a tree-wide reformat implies no coupling, but produced {} edges",
        b["neighbours"].as_array().unwrap().len()
    );
    assert!(
        b["bursts_ignored_as_bulk"].as_u64().unwrap() >= 1,
        "the bulk bursts have to be reported as ignored, or silence looks like a finding: {b}"
    );

    // And the rendering distinguishes "no coupling" from "no usable evidence". Matched on a
    // phrase short enough not to straddle a line wrap — an earlier version checked for
    // "too many files at once", which broke purely because the wording rewrapped.
    let text = h.ok(&["blast-radius", "--paths", "src/f0.rs"]);
    assert!(
        text.contains("too many files") || text.contains("no usable edit history"),
        "{text}"
    );
}

#[test]
fn blast_radius_needs_something_to_be_about() {
    let h = Harness::new();
    h.write("a.txt", "x\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let (_, stderr, ok) = h.engram(&["blast-radius"]);
    assert!(!ok);
    assert!(
        stderr.contains("name an intent or snapshot"),
        "the error has to say what is missing: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Multi-repository addressing.
//
// Found by deploying: the host was watching two repositories, and `engram restore` refused
// with "say which one with --repo" while *silently ignoring* the --repo that was passed. The
// flag was accepted by the argument parser and then dropped, because `SnapshotDiff`,
// `RestorePlan` and `RestoreApply` carried no repo field at all and the daemon resolved them
// against "the only attached repo". A dead end on the tool's headline operation for anyone
// watching more than one project.
// ---------------------------------------------------------------------------

/// A second attached repository, which is what makes the ambiguity real.
///
/// Returns the `TempDir` so the caller keeps it alive. It must be its own temporary directory:
/// an earlier version used `harness.path().parent()`, which is the *shared* system temp root,
/// so every test running in parallel built its second repo at the same path and they trampled
/// each other. Passed in isolation, failed in the full run.
fn second_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("second repo dir");
    let other = dir.path().canonicalize().expect("canonicalize");
    for args in [
        vec!["init", "--quiet", "--initial-branch=main"],
        vec!["config", "user.name", "other"],
        vec!["config", "user.email", "other@example.invalid"],
    ] {
        std::process::Command::new("git")
            .current_dir(&other)
            .args(&args)
            .output()
            .unwrap();
    }
    std::fs::write(other.join("elsewhere.txt"), "not ours\n").unwrap();
    std::process::Command::new("git")
        .current_dir(&other)
        .args(["add", "-A"])
        .output()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(&other)
        .args(["commit", "--quiet", "-m", "base"])
        .output()
        .unwrap();
    (dir, other)
}

#[test]
fn repo_can_be_named_when_more_than_one_is_attached() {
    let h = Harness::new();
    h.write("src/app.rs", "original\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let (_other_dir, other) = second_repo();
    let other_s = other.display().to_string();
    h.ok(&["--repo", &other_s, "init"]);

    // Both attached: an unqualified call is genuinely ambiguous and should say so.
    let repo_s = h.path().to_str().unwrap().to_owned();
    let snap = h.json(&["--repo", &repo_s, "checkpoint", "-m", "pre"])["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Waiting via `status[0]` is wrong here: with two repositories attached, which one lands
    // first is map-iteration order, so the wait could poll the other repo's count forever.
    let before = snapshot_count_for(&h, &repo_s);
    h.write("src/app.rs", "changed\n");
    assert!(
        h.poll(|h| snapshot_count_for(h, &repo_s) > before),
        "the edit was never captured in the repository under test"
    );

    let (_, stderr, ok) = h.engram(&["diff", &snap]);
    assert!(!ok);
    assert!(
        stderr.contains("--repo"),
        "an ambiguous call must name the way out: {stderr}"
    );

    // And naming the repository must actually work, rather than hitting the same error.
    let d = &h.json(&["--repo", &repo_s, "diff", &snap])["diff"];
    assert_eq!(
        d["files"][0]["path"], "src/app.rs",
        "--repo was accepted and then ignored: {d}"
    );

    let plan = &h.json(&["--repo", &repo_s, "restore", &snap, "--dry-run"])["plan"];
    assert_eq!(plan["ops"], 1, "{plan}");

    // Including the write path, which is the one that matters.
    h.ok(&["--repo", &repo_s, "restore", &snap, "--yes"]);
    assert_eq!(h.read("src/app.rs"), "original\n");

    // The other repository is untouched by any of it.
    assert_eq!(
        std::fs::read_to_string(other.join("elsewhere.txt")).unwrap(),
        "not ours\n"
    );

    h.ok(&["--repo", &other_s, "detach"]);
}

#[test]
fn blast_radius_accepts_a_named_repository_too() {
    let h = Harness::new();
    h.write("src/a.rs", "v0\n");
    h.write("src/b.rs", "v0\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let (_other_dir, other) = second_repo();
    let other_s = other.display().to_string();
    h.ok(&["--repo", &other_s, "init"]);

    let repo_s = h.path().to_str().unwrap().to_owned();
    for i in 1..=3 {
        let before = snapshot_count_for(&h, &repo_s);
        h.write("src/a.rs", &format!("v{i}\n"));
        h.write("src/b.rs", &format!("v{i}\n"));
        assert!(h.poll(|h| snapshot_count_for(h, &repo_s) > before), "burst {i}");
    }

    let b = &h.json(&["--repo", &repo_s, "blast-radius", "--paths", "src/a.rs"])["blast"];
    assert_eq!(b["neighbours"][0]["path"], "src/b.rs", "{b}");

    h.ok(&["--repo", &other_s, "detach"]);
}

fn snapshot_count_for(h: &Harness, repo: &str) -> usize {
    h.json(&["--repo", repo, "snapshots", "--limit", "200"])["snapshots"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Import edges (tier 2).
//
// Co-change can only say two files moved together. An import says one references the other,
// which is a stronger claim and the only basis on which the output says "imports". These tests
// exist to check that the stronger claim is made only when it is true, and that a file with no
// shared edit history still shows up when the code points at the change set.
// ---------------------------------------------------------------------------

/// How many files import `target`, according to the daemon.
fn importers_of(h: &Harness, repo: &str, target: &str) -> usize {
    h.json(&["--repo", repo, "blast-radius", "--paths", target])
        .get("blast")
        .and_then(|b| b["neighbours"].as_array())
        .map(|a| {
            a.iter()
                .filter(|c| c["imports"].as_array().is_some_and(|i| !i.is_empty()))
                .count()
        })
        .unwrap_or(0)
}

/// Wait until the daemon's background import scan has found importers of `target`.
///
/// The target matters: an earlier version polled `src/lib.rs`, and nothing imports a crate
/// root, so the condition could never become true however long it waited.
fn wait_for_importers(h: &Harness, repo: &str, target: &str, n: usize) -> bool {
    h.poll(|h| importers_of(h, repo, target) >= n)
}

#[test]
fn a_file_that_imports_the_change_set_is_found_without_any_shared_history() {
    // The point of tier 2. `consumer.rs` is never edited alongside `target.rs`, so co-change
    // sees nothing at all — but it imports it, so a restore of `target.rs` leaves it referring
    // to code that just changed underneath it.
    let h = Harness::new();
    h.write("src/lib.rs", "pub mod target;\npub mod consumer;\n");
    h.write("src/target.rs", "pub fn thing() -> u32 { 1 }\n");
    h.write(
        "src/consumer.rs",
        "use crate::target::thing;\npub fn use_it() -> u32 { thing() }\n",
    );
    h.write("src/unrelated.rs", "pub fn nothing() {}\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let repo_s = h.path().to_str().unwrap().to_owned();
    assert!(
        wait_for_importers(&h, &repo_s, "src/target.rs", 1),
        "the daemon should scan imports after attaching"
    );

    let b = &h.json(&["--repo", &repo_s, "blast-radius", "--paths", "src/target.rs"])["blast"];
    let neighbours = b["neighbours"].as_array().unwrap();

    let consumer = neighbours
        .iter()
        .find(|c| c["path"] == "src/consumer.rs")
        .unwrap_or_else(|| panic!("consumer.rs imports target.rs: {b}"));
    assert_eq!(
        consumer["imports"][0], "src/target.rs",
        "the edge must name what is imported"
    );
    assert_eq!(
        consumer["support"], 0,
        "they have never been edited together; a fabricated count would be worse than zero"
    );
    assert_eq!(consumer["risk"], "high", "a resolved import is strong evidence");

    assert!(
        !neighbours.iter().any(|c| c["path"] == "src/unrelated.rs"),
        "a file that neither imports nor co-changes must not appear: {neighbours:?}"
    );

    // The rendering separates the two claims rather than blending them.
    let text = h.ok(&["--repo", &repo_s, "blast-radius", "--paths", "src/target.rs"]);
    assert!(text.contains("Files that import it:"), "{text}");
    assert!(text.contains("src/consumer.rs"), "{text}");
}

#[test]
fn a_scoped_restore_says_which_files_import_what_it_reverts() {
    let h = Harness::new();
    h.write("src/lib.rs", "pub mod api;\npub mod client;\n");
    h.write("src/api.rs", "pub const V: u32 = 1;\n");
    h.write("src/client.rs", "use crate::api::V;\npub fn v() -> u32 { V }\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let repo_s = h.path().to_str().unwrap().to_owned();
    assert!(
        wait_for_importers(&h, &repo_s, "src/api.rs", 1),
        "imports never scanned"
    );

    let snap = h.json(&["--repo", &repo_s, "checkpoint", "-m", "pre"])["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = snapshot_count_for(&h, &repo_s);
    h.write("src/api.rs", "pub const V: u32 = 2;\n");
    assert!(h.poll(|h| snapshot_count_for(h, &repo_s) > before));

    let plan = &h.json(&[
        "--repo", &repo_s, "restore", &snap, "--paths", "src/api.rs", "--dry-run",
    ])["plan"];
    let coupled = plan["coupled"].as_array().unwrap();
    let client = coupled
        .iter()
        .find(|c| c["path"] == "src/client.rs")
        .unwrap_or_else(|| panic!("client.rs imports api.rs: {plan}"));
    assert_eq!(client["imports"][0], "src/api.rs");

    let text = h.ok(&[
        "--repo", &repo_s, "restore", &snap, "--paths", "src/api.rs", "--dry-run",
    ]);
    assert!(text.contains("src/client.rs"), "{text}");
    // The basis has to be stated rather than left as a bare warning. Either phrasing is
    // correct depending on whether symbol narrowing could refine it — here `V` changes and
    // client.rs uses `V`, so the sharper message is the expected one.
    assert!(
        text.contains("uses V") || text.contains("imports"),
        "the basis has to be stated: {text}"
    );
    assert!(
        text.contains("what the code says") || text.contains("symbol this restore changes"),
        "a code-derived claim must read as one, not as a correlation: {text}"
    );
}

#[test]
fn a_deleted_import_stops_being_reported() {
    // Edges are replaced per file on rescan, not accumulated. A stale "imports" would be the
    // one claim this feature must never make.
    let h = Harness::new();
    h.write("src/lib.rs", "pub mod a;\npub mod b;\n");
    h.write("src/a.rs", "pub const X: u32 = 1;\n");
    h.write("src/b.rs", "use crate::a::X;\npub fn x() -> u32 { X }\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let repo_s = h.path().to_str().unwrap().to_owned();
    // Two importers, not one: `src/lib.rs` declares `pub mod a;`, which is a real edge. Only
    // b.rs's `use` is the one under test here.
    assert!(
        wait_for_importers(&h, &repo_s, "src/a.rs", 2),
        "imports never scanned"
    );
    let names = |h: &Harness| -> Vec<String> {
        h.json(&["--repo", &repo_s, "blast-radius", "--paths", "src/a.rs"])["blast"]["neighbours"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|c| c["imports"].as_array().is_some_and(|i| !i.is_empty()))
                    .map(|c| c["path"].as_str().unwrap_or_default().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    };
    assert!(names(&h).contains(&"src/b.rs".to_owned()));

    // Remove the import.
    h.write("src/b.rs", "pub fn x() -> u32 { 7 }\n");
    assert!(
        h.poll(|h| !names(h).contains(&"src/b.rs".to_owned())),
        "the edge should disappear once the import is gone"
    );
    assert!(
        names(&h).contains(&"src/lib.rs".to_owned()),
        "the surviving `pub mod a;` edge must not be collateral damage"
    );
}

#[test]
fn an_unresolvable_import_never_becomes_an_edge() {
    // The safety property the whole scanner rests on. None of these name a file in the tree,
    // so none may produce an edge however they are spelled.
    let h = Harness::new();
    h.write("src/lib.rs", "pub mod only;\n");
    h.write(
        "src/only.rs",
        "use std::collections::HashMap;\nuse serde::Serialize;\n// use crate::ghost::Thing;\nconst S: &str = \"use crate::fake::Thing;\";\npub fn f(_: HashMap<u8, u8>) {}\n",
    );
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let repo_s = h.path().to_str().unwrap().to_owned();
    assert!(h.wait_for_snapshot_count(1));

    for target in ["src/ghost.rs", "src/fake.rs"] {
        let (_, _, ok) = h.engram(&["--repo", &repo_s, "blast-radius", "--paths", target]);
        // Either it refuses (no such change set) or it finds nothing; inventing an importer is
        // the only unacceptable outcome.
        let b = h.json(&["--repo", &repo_s, "blast-radius", "--paths", "src/only.rs"]);
        let found = b["blast"]["neighbours"]
            .as_array()
            .map(|a| a.iter().any(|c| c["path"] == target))
            .unwrap_or(false);
        assert!(!found, "{target} does not exist and must not appear");
        let _ = ok;
    }
}

// ---------------------------------------------------------------------------
// Symbol-level narrowing (phase 3, scoped).
//
// File-level edges over-warn: a restore of `api.rs` flags every file importing it, even one
// that uses a symbol the restore leaves alone. These tests check that the warning narrows to
// the files genuinely affected, and — more importantly — that it refuses to narrow whenever
// the symbols cannot be determined. Being unable to refine must never look like being able to
// clear.
// ---------------------------------------------------------------------------

/// A crate with two independent symbols and one importer of each.
fn two_symbol_repo(h: &Harness) {
    h.write("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    h.write("src/lib.rs", "pub mod api;\npub mod uses_v;\npub mod uses_w;\n");
    h.write(
        "src/api.rs",
        "pub fn v() -> u32 {\n    1\n}\n\npub fn w() -> u32 {\n    2\n}\n",
    );
    h.write("src/uses_v.rs", "use crate::api::v;\npub fn go() -> u32 { v() }\n");
    h.write("src/uses_w.rs", "use crate::api::w;\npub fn go() -> u32 { w() }\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);
}

#[test]
fn an_importer_that_uses_an_unchanged_symbol_is_left_out() {
    // The whole point of the narrowing. Both files import api.rs, but the restore only touches
    // `v`, so only `uses_v.rs` is affected.
    let h = Harness::new();
    two_symbol_repo(&h);
    let repo_s = h.path().to_str().unwrap().to_owned();
    assert!(
        wait_for_importers(&h, &repo_s, "src/api.rs", 3),
        "lib.rs plus both importers should resolve"
    );

    let snap = h.json(&["--repo", &repo_s, "checkpoint", "-m", "pre"])["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Change only `v`. `w` is left byte-identical.
    let before = snapshot_count_for(&h, &repo_s);
    h.write(
        "src/api.rs",
        "pub fn v() -> u32 {\n    999\n}\n\npub fn w() -> u32 {\n    2\n}\n",
    );
    assert!(h.poll(|h| snapshot_count_for(h, &repo_s) > before));

    let plan = &h.json(&[
        "--repo", &repo_s, "restore", &snap, "--paths", "src/api.rs", "--dry-run",
    ])["plan"];
    let coupled = plan["coupled"].as_array().unwrap();
    let named: Vec<&str> = coupled
        .iter()
        .filter_map(|c| c["path"].as_str())
        .collect();

    assert!(
        named.contains(&"src/uses_v.rs"),
        "uses_v.rs uses the symbol this restore changes: {plan}"
    );
    assert!(
        !named.contains(&"src/uses_w.rs"),
        "uses_w.rs only uses `w`, which this restore leaves alone: {named:?}"
    );

    // And the narrowing is reported as such, naming the symbol.
    let v = coupled
        .iter()
        .find(|c| c["path"] == "src/uses_v.rs")
        .unwrap();
    let changed = v["changed_symbols"].as_array().unwrap();
    assert!(
        changed.iter().any(|s| s.as_str().is_some_and(|s| s.ends_with(":v"))),
        "the specific symbol should be named: {changed:?}"
    );

    let text = h.ok(&[
        "--repo", &repo_s, "restore", &snap, "--paths", "src/api.rs", "--dry-run",
    ]);
    assert!(text.contains("uses v"), "{text}");
    assert!(
        text.contains("have already been left out"),
        "the user should know the list was narrowed: {text}"
    );
}

#[test]
fn a_glob_import_is_never_narrowed_away() {
    // A glob reaches every symbol, so nothing can be ruled out. This is the case where an
    // absent symbol set means "cannot tell" and the warning must survive intact.
    let h = Harness::new();
    h.write("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    h.write("src/lib.rs", "pub mod api;\npub mod globbed;\n");
    h.write(
        "src/api.rs",
        "pub fn v() -> u32 {\n    1\n}\n\npub fn w() -> u32 {\n    2\n}\n",
    );
    h.write("src/globbed.rs", "use crate::api::*;\npub fn go() -> u32 { w() }\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let repo_s = h.path().to_str().unwrap().to_owned();
    assert!(wait_for_importers(&h, &repo_s, "src/api.rs", 2), "imports never scanned");

    let snap = h.json(&["--repo", &repo_s, "checkpoint", "-m", "pre"])["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = snapshot_count_for(&h, &repo_s);
    h.write(
        "src/api.rs",
        "pub fn v() -> u32 {\n    999\n}\n\npub fn w() -> u32 {\n    2\n}\n",
    );
    assert!(h.poll(|h| snapshot_count_for(h, &repo_s) > before));

    let plan = &h.json(&[
        "--repo", &repo_s, "restore", &snap, "--paths", "src/api.rs", "--dry-run",
    ])["plan"];
    let named: Vec<&str> = plan["coupled"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["path"].as_str())
        .collect();
    assert!(
        named.contains(&"src/globbed.rs"),
        "a glob import reaches everything and must not be cleared: {plan}"
    );
}

#[test]
fn a_file_with_no_extractable_symbols_keeps_its_whole_file_warning() {
    // Generated code, macro-heavy files, constructs this does not model. Finding no symbols
    // means "cannot refine", and the file-level warning has to survive.
    let h = Harness::new();
    h.write("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    h.write("src/lib.rs", "pub mod generated;\npub mod user;\n");
    h.write("src/generated.rs", "macro_rules_output! { alpha }\n");
    h.write("src/user.rs", "use crate::generated::Thing;\npub fn go() {}\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);

    let repo_s = h.path().to_str().unwrap().to_owned();
    assert!(
        wait_for_importers(&h, &repo_s, "src/generated.rs", 1),
        "imports never scanned"
    );

    let snap = h.json(&["--repo", &repo_s, "checkpoint", "-m", "pre"])["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = snapshot_count_for(&h, &repo_s);
    h.write("src/generated.rs", "macro_rules_output! { beta }\n");
    assert!(h.poll(|h| snapshot_count_for(h, &repo_s) > before));

    let plan = &h.json(&[
        "--repo", &repo_s, "restore", &snap, "--paths", "src/generated.rs", "--dry-run",
    ])["plan"];
    let named: Vec<&str> = plan["coupled"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["path"].as_str())
        .collect();
    assert!(
        named.contains(&"src/user.rs") || named.contains(&"src/lib.rs"),
        "no extractable symbols means no narrowing, so the warning stands: {plan}"
    );
}

#[test]
fn a_whitespace_only_change_narrows_everything_away() {
    // Reformatting changes no symbol, so no importer is affected. If this reported warnings,
    // one `cargo fmt` would make the feature cry wolf across the whole repository.
    let h = Harness::new();
    two_symbol_repo(&h);
    let repo_s = h.path().to_str().unwrap().to_owned();
    assert!(wait_for_importers(&h, &repo_s, "src/api.rs", 3), "imports never scanned");

    let snap = h.json(&["--repo", &repo_s, "checkpoint", "-m", "pre"])["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = snapshot_count_for(&h, &repo_s);
    // Same symbols, different layout.
    h.write(
        "src/api.rs",
        "pub fn v() -> u32 { 1 }\n\n\npub fn w() -> u32 { 2 }\n",
    );
    assert!(h.poll(|h| snapshot_count_for(h, &repo_s) > before));

    let plan = &h.json(&[
        "--repo", &repo_s, "restore", &snap, "--paths", "src/api.rs", "--dry-run",
    ])["plan"];
    let importers: Vec<&str> = plan["coupled"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["imports"].as_array().is_some_and(|i| !i.is_empty()))
        .filter_map(|c| c["path"].as_str())
        .collect();
    assert!(
        importers.is_empty(),
        "a reformat changes no symbol, so no importer is affected: {importers:?}"
    );
}
