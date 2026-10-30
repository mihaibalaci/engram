//! The interactive picker of `engram rewind` on a real pseudo-terminal.
//!
//! The pipe harness cannot give a process a terminal, so the numbered picker, the action menu and
//! the confirmation are driven here with a small Python `pty` driver against a scripted daemon.
//! The tests are `#[ignore]`d because they need `python3`; run them with
//!
//! ```text
//! cargo test -p engram-cli --test rewind_tty -- --ignored
//! ```
//!
//! Nothing here reads a real transcript: the session, its prompts and their titles are invented
//! and every title starts with `FIXTURE`.
mod harness;

use harness::Harness;
use harness::stub_daemon::{Step, StubDaemon, repo_info};
use serde_json::Value;

use engram_rpc::{
    ConversationSupport, PlanResult, PromptRow, Response, RestoreResult, SessionSummary,
    SessionView,
};

const SESSION: &str = "11111111-2222-3333-4444-555555555555";
const OLDER: &str = "01STUBPROMPT1000000000000A";
const NEWER: &str = "01STUBPROMPT2000000000000A";

const DRIVER: &str = r#"
import json, os, pty, select, sys, time
engram, state, spec = sys.argv[1:4]
spec = json.loads(spec)
pid, fd = pty.fork()
if pid == 0:
    os.environ["ENGRAM_STATE_DIR"] = state
    os.environ["CLAUDE_CONFIG_DIR"] = os.path.join(state, "claude-fixture")
    os.environ["ENGRAM_LOG"] = "warn"
    os.execv(engram, [engram, "rewind"] + spec["args"])
buf = b""
def pump(seconds):
    global buf
    end = time.time() + seconds
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                data = os.read(fd, 4096)
            except OSError:
                return False
            if not data:
                return False
            buf += data
    return True
def wait_for(text, seconds=20):
    end = time.time() + seconds
    while time.time() < end:
        if text.encode() in buf:
            return True
        if not pump(0.1):
            return text.encode() in buf
    return False
steps = []
for wait, send in spec["steps"]:
    found = wait_for(wait)
    steps.append(found)
    if not found:
        break
    os.write(fd, send.encode())
code = None
deadline = time.time() + 20
while time.time() < deadline:
    pump(0.2)
    done, status = os.waitpid(pid, os.WNOHANG)
    if done:
        code = os.waitstatus_to_exitcode(status)
        break
pump(0.2)
print(json.dumps({"code": code, "out": buf.decode(errors="replace"), "steps": steps}))
"#;

fn row(id: &str, title: &str, files: &[&str], started: i64) -> PromptRow {
    PromptRow {
        id: id.to_owned(),
        title: title.to_owned(),
        started_at: started,
        ended_at: None,
        source_ref: Some(format!("FIXTURE-uuid-{id}")),
        before_snapshot: Some("01STUBBEFORE00000000000000".to_owned()),
        before_approximate: true,
        files: files.iter().map(|f| (*f).to_owned()).collect(),
        files_total: u32::try_from(files.len()).unwrap(),
        editor_excluded: 0,
        in_run: None,
        run_candidates: Vec::new(),
    }
}

fn summary() -> SessionSummary {
    SessionSummary {
        id: SESSION.to_owned(),
        kind: "claude_code".to_owned(),
        agent: Some("claude-code".to_owned()),
        first_at: 1_700_000_000_000_000,
        last_at: 1_700_000_300_000_000,
        prompts: 2,
        run: None,
        conversation: ConversationSupport {
            supported: true,
            reason: None,
            sources: Vec::new(),
        },
    }
}

fn stub() -> StubDaemon {
    StubDaemon::start(|method, envelope| match method {
        "repo_status" => Step::reply(Response::Status(vec![repo_info("/tmp/engram-stub-repo")])),
        "session_list" => Step::reply(Response::Sessions(vec![summary()])),
        "session_prompts" => {
            // `from` set: the chosen prompt and newer; unset: the list.
            let all = vec![
                row(
                    NEWER,
                    "FIXTURE newer prompt",
                    &["b.txt", "a.txt"],
                    1_700_000_300_000_000,
                ),
                row(
                    OLDER,
                    "FIXTURE older prompt",
                    &["a.txt"],
                    1_700_000_100_000_000,
                ),
            ];
            let from = envelope["params"]["from"].as_str();
            let prompts = match from {
                Some(NEWER) => all[..1].to_vec(),
                _ => all,
            };
            Step::reply(Response::SessionView(SessionView {
                session: summary(),
                prompts,
                truncated: false,
            }))
        }
        "restore_plan" => Step::reply(Response::Plan(PlanResult {
            target_snapshot: "01STUBBEFORE00000000000000".to_owned(),
            pre_image_tree: "0".repeat(40),
            ops: 2,
            summary: "2 writes".to_owned(),
            paths: vec!["a.txt".to_owned(), "b.txt".to_owned()],
            filtered_out: 0,
            omissions: Vec::new(),
            needs_confirmation: false,
            contested: Vec::new(),
            notes: Vec::new(),
            coupled: Vec::new(),
        })),
        "restore_apply" => Step::reply(Response::Restored(RestoreResult {
            restore_id: "01STUBRESTORE0000000000000".to_owned(),
            target_snapshot: "01STUBBEFORE00000000000000".to_owned(),
            pre_restore_snapshot: "01STUBPRERESTORE00000000000".to_owned(),
            ops_applied: 2,
            bytes_written: 4,
            omissions: Vec::new(),
        })),
        _ => Step::reply(Response::Done),
    })
}

fn python3() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Run `engram rewind <args>` on a pty, answering each prompt: `steps` is `(wait for, then send)`.
fn drive(stub: &StubDaemon, args: &[&str], steps: &[(&str, &str)]) -> Value {
    assert!(python3(), "these tests need python3");
    let h = Harness::new();
    let dir = tempfile::tempdir().unwrap();
    let driver = dir.path().join("driver.py");
    std::fs::write(&driver, DRIVER).unwrap();
    let spec = serde_json::json!({ "args": args, "steps": steps });
    let out = std::process::Command::new("python3")
        .arg(&driver)
        .arg(harness::cli_binary())
        .arg(stub.state())
        .arg(spec.to_string())
        .current_dir(h.path())
        .output()
        .expect("run the pty driver");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line = stdout.lines().last().unwrap_or("");
    serde_json::from_str(line)
        .unwrap_or_else(|e| panic!("driver output is not JSON ({e}):\n{stdout}\n{stderr}"))
}

fn text(r: &Value) -> &str {
    r["out"].as_str().unwrap()
}

#[test]
#[ignore = "needs python3 and a pty; run with --ignored"]
fn q_at_the_session_list_cancels_with_exit_zero_and_changes_nothing() {
    let stub = stub();
    let r = drive(&stub, &[], &[("Choose a session", "q\n")]);
    assert_eq!(r["code"], 0, "{r}");
    assert!(text(&r).contains("1  claude_code"), "{r}");
    assert!(text(&r).contains("Nothing changed."), "{r}");
    assert!(stub.calls_to("restore_plan").is_empty());
    assert!(stub.calls_to("restore_apply").is_empty());
    // The screen that says `conversation: yes` carries the limits, even for someone who quits.
    let out = text(&r);
    let limits = out
        .find("cannot reconstruct the model's context")
        .expect(out);
    assert!(limits < out.find("Choose a session").unwrap(), "{out}");
}

#[test]
#[ignore = "needs python3 and a pty; run with --ignored"]
fn the_prompt_screen_carries_the_sidechain_note_and_the_limits_before_the_question() {
    let stub = stub();
    let r = drive(
        &stub,
        &["--session", SESSION],
        &[("Rewind to just before which prompt", "q\n")],
    );
    assert_eq!(r["code"], 0, "{r}");
    let out = text(&r);
    let question = out.find("Rewind to just before which prompt").unwrap();
    for needle in [
        "Sidechain and queued mid-turn prompts cannot be told apart",
        "cannot reconstruct the model's context",
    ] {
        assert!(out.find(needle).expect(out) < question, "{needle}: {out}");
    }
    assert!(stub.calls_to("restore_plan").is_empty());
}

#[test]
#[ignore = "needs python3 and a pty; run with --ignored"]
fn picking_a_session_a_prompt_and_code_then_declining_the_plan_changes_nothing() {
    let stub = stub();
    let r = drive(
        &stub,
        &[],
        &[
            ("Choose a session", "1\n"),
            ("Rewind to just before which prompt", "2\n"),
            ("[c] restore code", "c\n"),
            ("restore 2 file(s)?", "n\n"),
        ],
    );
    assert_eq!(r["code"], 0, "{r}");
    let out = text(&r);
    assert!(out.contains("FIXTURE newer prompt"), "{out}");
    assert!(
        out.contains("Rewinding to just before: FIXTURE older prompt"),
        "{out}"
    );
    assert!(
        out.contains("cannot reconstruct the model's context"),
        "{out}"
    );
    assert!(out.contains("Nothing changed."), "{out}");
    assert_eq!(stub.calls_to("restore_plan").len(), 1, "it planned");
    assert!(
        stub.calls_to("restore_apply").is_empty(),
        "and applied nothing"
    );
}

#[test]
#[ignore = "needs python3 and a pty; run with --ignored"]
fn confirming_applies_the_planned_paths_and_reports_the_undo_snapshot() {
    let stub = stub();
    let r = drive(
        &stub,
        &["--session", SESSION],
        &[
            ("Rewind to just before which prompt", "1\n"),
            ("[c] restore code", "c\n"),
            ("restore 2 file(s)?", "y\n"),
        ],
    );
    assert_eq!(r["code"], 0, "{r}");
    let apply = stub.calls_to("restore_apply");
    assert_eq!(apply.len(), 1);
    assert_eq!(apply[0]["params"]["id"], NEWER);
    assert_eq!(
        apply[0]["params"]["paths"],
        serde_json::json!(["a.txt", "b.txt"])
    );
    assert!(text(&r).contains("engram undo"), "{r}");
    assert!(text(&r).contains("01STUBPRERESTORE00000000000"), "{r}");
}

#[test]
#[ignore = "needs python3 and a pty; run with --ignored"]
fn three_unusable_answers_end_with_exit_one_and_nothing_changed() {
    let stub = stub();
    let r = drive(
        &stub,
        &[],
        &[
            ("Choose a session", "x\n"),
            ("Not a choice here", "9\n"),
            ("Not a choice here", "zz\n"),
        ],
    );
    assert_eq!(r["code"], 1, "{r}");
    assert!(text(&r).contains("no valid choice; nothing changed"), "{r}");
    assert!(stub.calls_to("restore_apply").is_empty());
}

#[test]
#[ignore = "needs python3 and a pty; run with --ignored"]
fn choosing_the_conversation_with_no_transcript_is_refused_and_changes_nothing() {
    let stub = stub();
    let r = drive(
        &stub,
        &["--session", SESSION],
        &[
            ("Rewind to just before which prompt", "1\n"),
            ("[c] restore code", "v\n"),
        ],
    );
    assert_eq!(r["code"], 1, "{r}");
    assert!(text(&r).contains("no Claude Code transcript"), "{r}");
    assert!(stub.calls_to("restore_plan").is_empty());
}
