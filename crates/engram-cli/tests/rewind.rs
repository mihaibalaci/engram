//! `engram rewind`: the list, the plan and the code action, against a real daemon, and against a
//! scripted one where the test needs to see exactly what the CLI sent.
//!
//! Agent sessions are written straight into the index the way the Claude Code adapter writes
//! them (an `intent` row of source `adapter`, a `burst` and its `file_change` rows), with a real
//! snapshot taken by `engram checkpoint` at each step. That makes every timeline exact; the
//! adapter's own timing is tested elsewhere. Every title starts with `FIXTURE`, and nothing here
//! reads a real transcript or `~/.claude`.
mod harness;

use std::collections::BTreeMap;
use std::io::Write;
use std::process::Stdio;

use harness::Harness;
use harness::runs::{attached, count, db, engram_run, git_state, status_porcelain};
use harness::stub_daemon::{Step, StubDaemon, repo_info};
use serde_json::Value;

const SESSION: &str = "11111111-2222-3333-4444-555555555555";

// ---- seeding -----------------------------------------------------------------------------------

fn writer(h: &Harness) -> rusqlite::Connection {
    let c = rusqlite::Connection::open(h.state().join("engram.db")).expect("open the index");
    c.busy_timeout(std::time::Duration::from_secs(10)).unwrap();
    c
}

fn repo_id(h: &Harness) -> String {
    db(h)
        .query_row("SELECT id FROM repo", [], |r| r.get(0))
        .unwrap()
}

/// A snapshot of the working tree as it is now, by `engram checkpoint`.
fn checkpoint(h: &Harness, label: &str) -> String {
    h.json(&["checkpoint", "-m", label])["snapshot"]["id"]
        .as_str()
        .expect("snapshot id")
        .to_owned()
}

fn now_micros() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros(),
    )
    .unwrap()
}

struct Seed<'a> {
    session: &'a str,
    adapter: &'a str,
    title: &'a str,
    /// How long ago the prompt started.
    age_secs: i64,
    before: Option<&'a str>,
    files: &'a [&'a str],
}

/// One adapter prompt with the files its bursts changed. Returns the intent id.
fn seed(h: &Harness, s: &Seed<'_>) -> String {
    let repo = repo_id(h);
    let id = engram_core::IntentId::new().to_string();
    let started = now_micros() - s.age_secs * 1_000_000;
    let mut conn = writer(h);
    // `BEGIN IMMEDIATE` takes the write lock under the busy timeout. A deferred transaction can be
    // refused at once when the daemon holds the lock at that instant, which made this helper flaky
    // under a loaded full-workspace run.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "INSERT INTO intent(id, repo_id, title, source, adapter, source_ref, agent, session_id,
                            status, confidence, before_snapshot_id, started_at, ended_at, updated_at)
         VALUES (?1, ?2, ?3, 'adapter', ?4, ?5, 'fixture-agent', ?6, 'closed', 50, ?7, ?8, ?8, ?8)",
        rusqlite::params![
            id,
            repo,
            s.title,
            s.adapter,
            format!("FIXTURE-uuid-{id}"),
            s.session,
            s.before,
            started
        ],
    )
    .unwrap();
    if !s.files.is_empty() {
        let burst = engram_core::BurstId::new().to_string();
        tx.execute(
            "INSERT INTO burst(id, repo_id, intent_id, attribution, opened_at, closed_at)
             VALUES (?1, ?2, ?3, 'adapter_window', ?4, ?4)",
            rusqlite::params![burst, repo, id, started],
        )
        .unwrap();
        for f in s.files {
            tx.execute(
                "INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, origin)
                 VALUES (?1, ?2, ?3, ?4, 'modify', 'fs_write')",
                rusqlite::params![burst, f, repo, started],
            )
            .unwrap();
        }
    }
    tx.commit().unwrap();
    id
}

/// The three-prompt session every code test uses.
///
/// - P1 changes `a.txt` and creates `p1.txt`; the snapshot before it is S0 (the base).
/// - The developer then writes `mine.txt`, which no prompt records.
/// - P2 changes `a.txt` again and creates `b.txt`; the snapshot before it is S1.
/// - P3 creates `c.txt`; the snapshot before it is S2.
struct Timeline {
    h: Harness,
    /// `CLAUDE_CONFIG_DIR` of the CLI and the daemon: an empty scratch directory, so the tests
    /// never look at a real `~/.claude`.
    _claude: tempfile::TempDir,
    s0: String,
    s2: String,
    p1: String,
    p2: String,
    p3: String,
}

fn timeline() -> Timeline {
    let claude = tempfile::tempdir().unwrap();
    let h =
        harness::runs::attached_with(Harness::new().with_env("CLAUDE_CONFIG_DIR", claude.path()));
    let s0 = checkpoint(&h, "FIXTURE base");
    h.write("a.txt", "p1 edit\n");
    h.write("p1.txt", "p1 file\n");
    let s1 = checkpoint(&h, "FIXTURE after p1");
    let p1 = seed(
        &h,
        &Seed {
            session: SESSION,
            adapter: "claude_code",
            title: "FIXTURE first prompt",
            age_secs: 300,
            before: Some(&s0),
            files: &["a.txt", "p1.txt"],
        },
    );
    h.write("mine.txt", "developer note\n");
    h.write("a.txt", "p2 edit\n");
    h.write("b.txt", "p2 file\n");
    let s2 = checkpoint(&h, "FIXTURE after p2");
    let p2 = seed(
        &h,
        &Seed {
            session: SESSION,
            adapter: "claude_code",
            title: "FIXTURE second prompt",
            age_secs: 200,
            before: Some(&s1),
            files: &["a.txt", "b.txt"],
        },
    );
    h.write("c.txt", "p3 file\n");
    checkpoint(&h, "FIXTURE after p3");
    let p3 = seed(
        &h,
        &Seed {
            session: SESSION,
            adapter: "claude_code",
            title: "FIXTURE third prompt",
            age_secs: 100,
            before: Some(&s2),
            files: &["c.txt"],
        },
    );
    Timeline {
        h,
        _claude: claude,
        s0,
        s2,
        p1,
        p2,
        p3,
    }
}

/// Every regular file of the working tree (outside `.git`) with its bytes.
fn tree(h: &Harness) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![h.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path
                    .strip_prefix(h.path())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

fn restore_rows(h: &Harness) -> Vec<(String, String, Option<String>, String)> {
    let conn = db(h);
    let mut stmt = conn
        .prepare(
            "SELECT pre_restore_snapshot_id, requested_by, path_filter_json, state
               FROM restore ORDER BY started_at",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn pre_restore_snapshots(h: &Harness) -> i64 {
    count(
        h,
        "SELECT COUNT(*) FROM snapshot WHERE kind = 'pre_restore'",
    )
}

fn rewind(h: &Harness, args: &[&str]) -> (String, String, Option<i32>) {
    let mut all = vec!["rewind"];
    all.extend_from_slice(args);
    h.engram_code(&all)
}

// ---- list mode ---------------------------------------------------------------------------------

#[test]
fn prompts_are_listed_newest_first_with_files_and_the_snapshot_before() {
    let t = timeline();
    let (out, err, code) = rewind(&t.h, &["--session", SESSION]);
    assert_eq!(code, Some(0), "{out}\n{err}");
    let at = |id: &str| {
        out.find(id)
            .unwrap_or_else(|| panic!("{id} not in:\n{out}"))
    };
    assert!(at(&t.p3) < at(&t.p2) && at(&t.p2) < at(&t.p1), "{out}");
    assert!(out.contains("FIXTURE third prompt"), "{out}");
    assert!(out.contains("2 file(s): a.txt, p1.txt"), "{out}");
    assert!(
        out.contains(&format!("before {} (approximate)", &t.s0[t.s0.len() - 8..])),
        "{out}"
    );
    assert!(
        out.contains("UTC)"),
        "times carry an absolute UTC part: {out}"
    );
    assert!(
        out.contains("cannot reconstruct the model's context"),
        "the limits line is on the list: {out}"
    );
    assert!(out.contains("--to <prompt id> --code"), "{out}");
}

#[test]
fn the_json_list_has_stable_keys_and_no_text_the_daemon_did_not_record() {
    let t = timeline();
    let (out, _, code) = rewind(&t.h, &["--session", SESSION, "--json"]);
    assert_eq!(code, Some(0));
    let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["prompts", "session", "truncated"]);
    let prompts = v["prompts"].as_array().unwrap();
    let ids: Vec<&str> = prompts.iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [t.p3.as_str(), t.p2.as_str(), t.p1.as_str()]);
    assert_eq!(prompts[2]["files"], serde_json::json!(["a.txt", "p1.txt"]));
    assert_eq!(prompts[2]["files_total"], 2);
    assert_eq!(prompts[2]["before_snapshot"], t.s0.as_str());
    assert_eq!(prompts[2]["before_approximate"], true);
    assert_eq!(v["session"]["id"], SESSION);
    assert_eq!(v["session"]["kind"], "claude_code");
    assert_eq!(v["session"]["prompts"], 3);
    assert_eq!(v["session"]["conversation"]["supported"], true);
    assert_eq!(v["truncated"], false);

    let (out, _, code) = rewind(&t.h, &["--json"]);
    assert_eq!(code, Some(0));
    let v: Value = serde_json::from_str(&out).unwrap();
    let sessions = v["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], SESSION);
}

#[test]
fn a_limit_cuts_the_list_and_says_how_to_see_more() {
    let t = timeline();
    let (out, _, code) = rewind(&t.h, &["--session", SESSION, "--limit", "2"]);
    assert_eq!(code, Some(0));
    assert!(
        out.contains(&t.p3) && out.contains(&t.p2) && !out.contains(&t.p1),
        "{out}"
    );
    assert!(out.contains("More:  engram rewind --session"), "{out}");
    assert!(out.contains("--limit 200"), "{out}");
    let (out, _, _) = rewind(&t.h, &["--session", SESSION, "--limit", "2", "--json"]);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["truncated"], true);
    assert_eq!(v["prompts"].as_array().unwrap().len(), 2);
}

#[test]
fn a_limit_of_zero_or_above_the_maximum_is_a_usage_error_naming_the_maximum() {
    let h = Harness::new();
    for (args, max) in [
        (vec!["--limit", "0"], "100"),
        (vec!["--limit", "101"], "100"),
        (vec!["--session", "x", "--limit", "0"], "200"),
        (vec!["--session", "x", "--limit", "201"], "200"),
    ] {
        let (out, err, code) = rewind(&h, &args);
        assert_eq!(code, Some(2), "{args:?}: {out}{err}");
        assert!(err.contains(max), "{args:?}: {err}");
    }
    assert!(
        !h.state().join(engram_rpc::SOCKET_NAME).exists(),
        "a usage error starts no daemon"
    );
}

#[test]
fn a_repository_with_no_sessions_says_so_and_exits_zero() {
    let h = attached();
    let (out, _, code) = rewind(&h, &[]);
    assert_eq!(code, Some(0));
    assert!(out.contains("nothing to rewind in"), "{out}");
    assert!(out.contains("engram run -- <command>"), "{out}");
    let (out, _, code) = rewind(&h, &["--json"]);
    assert_eq!(code, Some(0));
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["sessions"],
        serde_json::json!([])
    );
}

#[test]
fn an_unknown_session_is_an_error_not_an_empty_list() {
    let h = attached();
    let (_, err, code) = rewind(&h, &["--session", "no-such-session"]);
    assert_eq!(code, Some(1));
    assert!(err.contains("no such session"), "{err}");
}

#[test]
fn a_run_is_listed_as_a_session_and_its_whole_run_row_is_the_oldest() {
    let h = attached();
    let ran = engram_run(
        &h,
        &["--quiet", "--label", "FIXTURE build"],
        &["sh", "-c", "echo made > made.txt"],
    );
    assert_eq!(ran.code, Some(0));
    let run = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (out, _, code) = rewind(&h, &["--json"]);
    assert_eq!(code, Some(0));
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["sessions"][0]["id"], run.as_str());
    assert_eq!(v["sessions"][0]["kind"], "run");
    assert_eq!(v["sessions"][0]["conversation"]["supported"], false);

    let (out, _, code) = rewind(&h, &["--session", &run]);
    assert_eq!(code, Some(0));
    assert!(out.contains("whole run: FIXTURE build"), "{out}");
    assert!(out.contains("1 file(s): made.txt"), "{out}");
    assert!(
        out.contains(&format!("engram rewind --session {run} --code")),
        "{out}"
    );
    assert!(
        !out.contains("--to <prompt id>"),
        "a run needs no --to: {out}"
    );
    assert!(
        out.contains("conversation not available: a run has no conversation"),
        "{out}"
    );
}

// ---- usage errors -------------------------------------------------------------------------------

#[test]
fn an_action_without_a_session_or_a_prompt_is_a_usage_error_that_names_the_fix() {
    let h = Harness::new();
    let (_, err, code) = rewind(&h, &["--code", "--yes"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("--session <id>"), "{err}");
    let (_, err, code) = rewind(&h, &["--session", SESSION, "--code", "--yes"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("--to <prompt id>"), "{err}");
    assert!(
        err.contains(&format!("engram rewind --session {SESSION}")),
        "{err}"
    );
    let (_, err, code) = rewind(&h, &["--to", "01M64TNMZVP42AZ6RKRFDZDBMV"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("--to needs an action"), "{err}");
    assert!(
        !h.state().join(engram_rpc::SOCKET_NAME).exists(),
        "no daemon was started for a usage error"
    );
}

#[test]
fn two_actions_at_once_are_a_usage_error() {
    let h = Harness::new();
    let (_, err, code) = rewind(&h, &["--session", "s", "--to", "t", "--code", "--both"]);
    assert_eq!(code, Some(2), "{err}");
}

#[test]
fn the_help_is_next_to_restore_and_carries_the_limits() {
    let h = Harness::new();
    let (out, _, code) = h.engram_code(&["--help"]);
    assert_eq!(code, Some(0));
    let order: Vec<&str> = out
        .lines()
        .filter_map(|l| l.strip_prefix("  "))
        .filter(|l| !l.starts_with(' '))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    let at = |w: &str| order.iter().position(|x| *x == w).unwrap();
    assert_eq!(
        at("redo") + 1,
        at("rewind"),
        "rewind is listed right after redo: {order:?}"
    );
    let (out, _, code) = h.engram_code(&["rewind", "--help"]);
    assert_eq!(code, Some(0));
    assert!(
        out.contains("cannot reconstruct the model's context"),
        "{out}"
    );
    assert!(
        out.contains("synthetic fixtures only, never against a real Claude Code install"),
        "{out}"
    );
    assert!(out.contains("--dry-run") && out.contains("--yes") && out.contains("--limit"));
    for command in ["restore", "undo", "redo"] {
        let (out, _, _) = h.engram_code(&[command, "--help"]);
        assert!(
            out.contains("engram rewind"),
            "{command} --help names rewind: {out}"
        );
    }
}

// ---- the code action ----------------------------------------------------------------------------

#[test]
fn rewinding_to_a_prompt_undoes_it_and_every_later_prompt_and_leaves_the_rest() {
    let t = timeline();
    let h = &t.h;
    let git_before = git_state(h);
    let (out, err, code) = rewind(h, &["--session", SESSION, "--to", &t.p2, "--code", "--yes"]);
    assert_eq!(code, Some(0), "{out}\n{err}");
    // P2 and P3 are undone: a.txt is what it was before P2, b.txt and c.txt are gone.
    assert_eq!(h.read("a.txt"), "p1 edit\n");
    assert!(!h.exists("b.txt") && !h.exists("c.txt"));
    // P1 is older than the chosen prompt, and mine.txt belongs to nobody.
    assert_eq!(h.read("p1.txt"), "p1 file\n");
    assert_eq!(h.read("mine.txt"), "developer note\n");
    assert!(out.contains("Restored 3 file(s)"), "{out}");
    assert!(
        out.contains("Rewinding to just before: FIXTURE second prompt"),
        "{out}"
    );
    assert!(
        out.contains("This prompt and 1 later prompt(s) of this session"),
        "{out}"
    );
    assert!(out.contains("approximate"), "{out}");
    assert!(out.contains("engram undo"), "{out}");
    assert!(
        out.contains("cannot reconstruct the model's context"),
        "{out}"
    );
    assert_eq!(
        git_state(h),
        git_before,
        "HEAD, index, stash and refs are untouched"
    );
}

#[test]
fn rewinding_to_the_first_prompt_restores_the_base_and_undo_puts_everything_back_byte_for_byte() {
    let t = timeline();
    let h = &t.h;
    let before = tree(h);
    let status = status_porcelain(h);
    let (out, err, code) = rewind(h, &["--session", SESSION, "--to", &t.p1, "--code", "--yes"]);
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert_eq!(h.read("a.txt"), "base\n");
    for gone in ["p1.txt", "b.txt", "c.txt"] {
        assert!(!h.exists(gone), "{gone} should be gone");
    }
    assert_eq!(
        h.read("mine.txt"),
        "developer note\n",
        "an unrelated file survives"
    );

    let rows = restore_rows(h);
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0].0.is_empty(),
        "pre_restore_snapshot_id is mandatory"
    );
    assert_eq!(rows[0].1, "cli");
    assert_eq!(rows[0].3, "applied");
    assert!(
        out.contains(&rows[0].0),
        "the pre-restore snapshot is named: {out}"
    );

    let (out, err, code) = h.engram_code(&["undo"]);
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert_eq!(tree(h), before, "undo restores every file byte for byte");
    assert_eq!(status_porcelain(h), status);
}

#[test]
fn the_apply_is_pinned_to_the_planned_paths() {
    let t = timeline();
    let h = &t.h;
    // P4 lists `a.txt` and `b.txt`, but the working tree already holds what they were before
    // it, so the plan has no operation for them; `c.txt` is the only change.
    let s3 = checkpoint(h, "FIXTURE state before p4");
    let p4 = seed(
        h,
        &Seed {
            session: SESSION,
            adapter: "claude_code",
            title: "FIXTURE fourth prompt",
            age_secs: 50,
            before: Some(&s3),
            files: &["a.txt", "b.txt", "c.txt"],
        },
    );
    h.write("c.txt", "p4 edit\n");
    let (out, err, code) = rewind(h, &["--session", SESSION, "--to", &p4, "--code", "--yes"]);
    assert_eq!(code, Some(0), "{out}\n{err}");
    let ops: Vec<String> = {
        let conn = db(h);
        let mut stmt = conn
            .prepare("SELECT path FROM restore_op ORDER BY seq")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(ops, ["c.txt"], "only the planned operation ran");
    // What the CLI sent is checked against a scripted daemon in `scripted`: the apply carries
    // exactly the plan's paths, not the whole scope.
    assert_eq!(h.read("a.txt"), "p2 edit\n");
    assert_eq!(h.read("b.txt"), "p2 file\n");
    assert_eq!(h.read("c.txt"), "p3 file\n");
}

#[test]
fn a_dry_run_changes_no_file_and_adds_exactly_one_pre_restore_snapshot() {
    let t = timeline();
    let h = &t.h;
    let before = tree(h);
    let snaps = pre_restore_snapshots(h);
    let (out, err, code) = rewind(
        h,
        &["--session", SESSION, "--to", &t.p1, "--code", "--dry-run"],
    );
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert_eq!(tree(h), before);
    assert_eq!(pre_restore_snapshots(h), snaps + 1);
    assert!(restore_rows(h).is_empty(), "nothing was applied");
    assert!(out.contains("would change 4 file(s)"), "{out}");
    assert!(out.contains("Dry run: nothing was restored"), "{out}");
    assert!(
        out.contains("pre-restore snapshot"),
        "the dry run says what it wrote: {out}"
    );
}

#[test]
fn the_json_dry_run_and_result_have_the_documented_shapes() {
    let t = timeline();
    let h = &t.h;
    let (out, _, code) = rewind(
        h,
        &[
            "--session",
            SESSION,
            "--to",
            &t.p3,
            "--code",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(code, Some(0));
    let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert_eq!(v["plan"]["code"]["ops"], 1);
    assert_eq!(v["plan"]["code"]["paths"], serde_json::json!(["c.txt"]));
    assert!(v["plan"]["conversation"].is_null());

    let (out, _, code) = rewind(
        h,
        &[
            "--session",
            SESSION,
            "--to",
            &t.p3,
            "--code",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, Some(0));
    let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert_eq!(v["code"]["ops_applied"], 1);
    assert!(
        v["code"]["pre_restore_snapshot"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert!(v["conversation"].is_null());
}

#[test]
fn json_mode_without_yes_or_dry_run_is_refused_and_changes_nothing() {
    let t = timeline();
    let h = &t.h;
    let before = tree(h);
    let snaps = pre_restore_snapshots(h);
    let (out, _, code) = rewind(
        h,
        &["--session", SESSION, "--to", &t.p1, "--code", "--json"],
    );
    assert_eq!(code, Some(1));
    let v: Value = serde_json::from_str(&out).unwrap();
    assert!(v["error"].as_str().unwrap().contains("--yes"), "{out}");
    assert_eq!(tree(h), before);
    assert_eq!(pre_restore_snapshots(h), snaps);
}

#[test]
fn without_yes_and_without_a_terminal_nothing_is_planned_or_changed() {
    let t = timeline();
    let h = &t.h;
    let before = tree(h);
    let snaps = pre_restore_snapshots(h);
    let (out, err, code) = rewind(h, &["--session", SESSION, "--to", &t.p1, "--code"]);
    assert_eq!(code, Some(1), "{out}\n{err}");
    assert!(
        err.contains("not a terminal, so nothing was changed"),
        "{err}"
    );
    assert!(err.contains("--yes"), "{err}");
    assert_eq!(tree(h), before);
    assert_eq!(pre_restore_snapshots(h), snaps, "refused before planning");
    assert!(restore_rows(h).is_empty());
}

#[test]
fn a_prompt_of_another_session_is_refused() {
    let t = timeline();
    let h = &t.h;
    let other = seed(
        h,
        &Seed {
            session: "99999999-8888-7777-6666-555555555555",
            adapter: "claude_code",
            title: "FIXTURE elsewhere",
            age_secs: 10,
            before: Some(&t.s0),
            files: &["a.txt"],
        },
    );
    let before = tree(h);
    let (_, err, code) = rewind(
        h,
        &["--session", SESSION, "--to", &other, "--code", "--yes"],
    );
    assert_eq!(code, Some(1));
    assert!(err.contains("is not in session"), "{err}");
    assert_eq!(tree(h), before);
    assert!(restore_rows(h).is_empty());
}

#[test]
fn a_prompt_that_recorded_no_files_is_refused_naming_the_whole_tree_alternative() {
    let t = timeline();
    let h = &t.h;
    let session = "22222222-2222-2222-2222-222222222222";
    let quiet = seed(
        h,
        &Seed {
            session,
            adapter: "claude_code",
            title: "FIXTURE only talked",
            age_secs: 20,
            before: Some(&t.s2),
            files: &[],
        },
    );
    let before = tree(h);
    let snaps = pre_restore_snapshots(h);
    let (_, err, code) = rewind(
        h,
        &["--session", session, "--to", &quiet, "--code", "--yes"],
    );
    assert_eq!(code, Some(1));
    assert!(err.contains("recorded no file changes"), "{err}");
    assert!(err.contains(&format!("engram restore {}", t.s2)), "{err}");
    assert_eq!(tree(h), before);
    assert_eq!(pre_restore_snapshots(h), snaps, "refused before planning");
}

#[test]
fn a_prompt_with_more_than_5000_files_is_refused_with_the_path_scoped_remedy() {
    let t = timeline();
    let h = &t.h;
    let session = "33333333-3333-3333-3333-333333333333";
    let paths: Vec<String> = (0..5_001).map(|i| format!("gen/f{i}.txt")).collect();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let big = seed(
        h,
        &Seed {
            session,
            adapter: "claude_code",
            title: "FIXTURE generated a lot",
            age_secs: 20,
            before: Some(&t.s2),
            files: &refs,
        },
    );
    let before = tree(h);
    let (_, err, code) = rewind(h, &["--session", session, "--to", &big, "--code", "--yes"]);
    assert_eq!(code, Some(1));
    assert!(err.contains("more than 5000 files"), "{err}");
    assert!(
        err.contains(&format!("engram restore --before {big}")),
        "{err}"
    );
    assert_eq!(tree(h), before);
    assert!(restore_rows(h).is_empty());
}

#[test]
fn more_than_200_later_prompts_are_refused_with_the_path_scoped_remedy() {
    let t = timeline();
    let h = &t.h;
    let session = "44444444-4444-4444-4444-444444444444";
    let first = seed(
        h,
        &Seed {
            session,
            adapter: "claude_code",
            title: "FIXTURE the first of many",
            age_secs: 5_000,
            before: Some(&t.s2),
            files: &["c.txt"],
        },
    );
    for i in 0..201 {
        seed(
            h,
            &Seed {
                session,
                adapter: "claude_code",
                title: "FIXTURE later",
                age_secs: 4_000 - i,
                before: Some(&t.s2),
                files: &[],
            },
        );
    }
    let before = tree(h);
    let (_, err, code) = rewind(
        h,
        &["--session", session, "--to", &first, "--code", "--yes"],
    );
    assert_eq!(code, Some(1));
    assert!(err.contains("too many later prompts or files"), "{err}");
    assert!(
        err.contains(&format!("engram restore --before {first}")),
        "{err}"
    );
    assert_eq!(tree(h), before);
}

#[test]
fn a_prompt_with_no_snapshot_before_it_is_refused() {
    let t = timeline();
    let h = &t.h;
    let session = "55555555-5555-5555-5555-555555555555";
    let lonely = seed(
        h,
        &Seed {
            session,
            adapter: "claude_code",
            title: "FIXTURE no restore point",
            age_secs: 10,
            before: None,
            files: &["a.txt"],
        },
    );
    let (_, err, code) = rewind(
        h,
        &["--session", session, "--to", &lonely, "--code", "--yes"],
    );
    assert_eq!(code, Some(1));
    assert!(err.contains("no snapshot before it"), "{err}");
    assert_eq!(h.read("a.txt"), "p2 edit\n");
}

#[test]
fn a_file_already_back_to_its_old_state_means_nothing_to_restore() {
    let t = timeline();
    let h = &t.h;
    // Rewind to P3 and rewind again: the second finds the tree already matching.
    let (_, _, code) = rewind(h, &["--session", SESSION, "--to", &t.p3, "--code", "--yes"]);
    assert_eq!(code, Some(0));
    let rows = restore_rows(h).len();
    let (out, _, code) = rewind(h, &["--session", SESSION, "--to", &t.p3, "--code", "--yes"]);
    assert_eq!(code, Some(0));
    assert!(out.contains("Nothing to restore"), "{out}");
    assert_eq!(restore_rows(h).len(), rows, "no second restore row");
}

// ---- conversation actions: what is refused, and that a refusal changes nothing ----------------------

#[test]
fn a_prompt_with_no_transcript_is_refused_for_conversation_and_both_and_changes_nothing() {
    // The prompts are in the index but no transcript exists for them (the scratch Claude directory
    // is empty): the fork is refused before anything is planned or written.
    let t = timeline();
    let h = &t.h;
    let before = tree(h);
    let snaps = pre_restore_snapshots(h);
    for flag in ["--conversation", "--both"] {
        let (out, err, code) = rewind(h, &["--session", SESSION, "--to", &t.p2, flag, "--yes"]);
        assert_eq!(code, Some(1), "{flag}: {out}\n{err}");
        assert!(
            err.contains("no Claude Code transcript for this repository"),
            "{flag}: {err}"
        );
        assert!(err.contains("Nothing was changed"), "{err}");
        assert!(
            !err.contains("not available in this build"),
            "the interim refusal is gone: {err}"
        );
        assert!(
            err.contains("--code"),
            "points at the action that works: {err}"
        );
        assert_eq!(tree(h), before, "{flag} changed a file");
        assert_eq!(pre_restore_snapshots(h), snaps, "{flag} planned something");
        assert!(restore_rows(h).is_empty());
    }
}

#[test]
fn a_cursor_session_cannot_be_forked_but_its_files_can_be_rewound() {
    let t = timeline();
    let h = &t.h;
    let cursor = "cursor-session-1";
    let c1 = seed(
        h,
        &Seed {
            session: cursor,
            adapter: "cursor",
            title: "FIXTURE cursor prompt",
            age_secs: 30,
            before: Some(&t.s2),
            files: &["c.txt"],
        },
    );
    for flag in ["--conversation", "--both"] {
        let (_, err, code) = rewind(h, &["--session", cursor, "--to", &c1, flag, "--yes"]);
        assert_eq!(code, Some(1), "{flag}");
        assert!(
            err.contains("Cursor keeps its state in a SQLite store Engram does not write"),
            "{err}"
        );
    }
    assert!(restore_rows(h).is_empty());
    let (out, err, code) = rewind(h, &["--session", cursor, "--to", &c1, "--code", "--yes"]);
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(!h.exists("c.txt"));
}

#[test]
fn a_run_has_no_conversation_to_fork() {
    let h = attached();
    let ran = engram_run(&h, &["--quiet"], &["sh", "-c", "echo made > made.txt"]);
    assert_eq!(ran.code, Some(0));
    let run = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for flag in ["--conversation", "--both"] {
        let (_, err, code) = rewind(&h, &["--session", &run, flag, "--yes"]);
        assert_eq!(code, Some(1), "{flag}");
        assert!(err.contains("a run has no conversation"), "{err}");
    }
    assert!(h.exists("made.txt"));
}

// ---- runs ------------------------------------------------------------------------------------------

#[test]
fn rewinding_a_run_is_exactly_restore_before_the_run() {
    let h = attached();
    let ran = engram_run(
        &h,
        &["--quiet"],
        &["sh", "-c", "echo made > made.txt; echo changed > a.txt"],
    );
    assert_eq!(ran.code, Some(0));
    h.write("mine.txt", "written after the run\n");
    let run = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = tree(&h);
    let git_before = git_state(&h);

    let plan = h.json(&["restore", "--before", &run, "--dry-run"]);
    let (out, _, code) = rewind(&h, &["--session", &run, "--code", "--dry-run", "--json"]);
    assert_eq!(code, Some(0));
    let ours: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(ours["plan"]["code"]["paths"], plan["plan"]["paths"]);
    assert_eq!(ours["plan"]["code"]["ops"], plan["plan"]["ops"]);

    let (out, err, code) = rewind(&h, &["--session", &run, "--code", "--yes"]);
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(out.contains("Rewinding to just before the run"), "{out}");
    assert!(!h.exists("made.txt"));
    assert_eq!(h.read("a.txt"), "base\n");
    assert_eq!(h.read("mine.txt"), "written after the run\n");
    let rows = restore_rows(&h);
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].0.is_empty());
    assert_eq!(git_state(&h), git_before);

    let (_, _, code) = h.engram_code(&["undo"]);
    assert_eq!(code, Some(0));
    assert_eq!(tree(&h), before, "undo restores byte for byte");
}

#[test]
fn a_run_that_is_still_running_is_listed_as_such_and_cannot_be_rewound_yet() {
    let h = attached();
    let m = harness::runs::markers();
    let script = format!(
        "echo during > a.txt; touch '{started}'; {wait}",
        started = harness::runs::path_of(&m, "started").display(),
        wait = harness::runs::wait_snippet(&harness::runs::path_of(&m, "go")),
    );
    let live = h.spawn_engram(&[
        "run",
        "--quiet",
        "--label",
        "FIXTURE live",
        "--",
        "sh",
        "-c",
        &script,
    ]);
    assert!(
        harness::runs::wait_file(&harness::runs::path_of(&m, "started"), 30),
        "{}",
        live.stderr_text()
    );
    let run = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // The list says why there is no file list, and does not invite a rewind that is refused.
    let (out, _, code) = rewind(&h, &["--session", &run]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("whole run: FIXTURE live"), "{out}");
    assert!(
        out.contains("still running, cannot be rewound until it ends"),
        "{out}"
    );
    assert!(!out.contains("no file changes recorded"), "{out}");
    assert!(!out.contains("Rewind the whole run"), "{out}");
    assert!(out.contains("This run is still running."), "{out}");
    let tree_before = tree(&h);
    let restores = restore_rows(&h).len();
    let pre = pre_restore_snapshots(&h);
    let git_before = git_state(&h);
    for args in [
        &["--session", run.as_str(), "--code", "--yes"][..],
        &["--session", run.as_str(), "--code", "--dry-run"][..],
        &[
            "--session",
            run.as_str(),
            "--to",
            run.as_str(),
            "--code",
            "--yes",
        ][..],
    ] {
        let (out, err, code) = rewind(&h, args);
        assert_eq!(code, Some(1), "{args:?}\n{out}\n{err}");
        assert!(err.contains("is still running"), "{err}");
        assert!(
            err.contains(&format!("engram restore --before {run} --paths <files>")),
            "the advice names options that exist: {err}"
        );
        assert!(err.contains("No files were changed"), "{err}");
        assert!(
            !err.contains("or restore explicit paths with `--paths`"),
            "the daemon's restore wording is not shown to a rewind user: {err}"
        );
        assert_eq!(tree(&h), tree_before, "{args:?}");
        assert_eq!(restore_rows(&h).len(), restores, "{args:?}");
        assert_eq!(
            pre_restore_snapshots(&h),
            pre,
            "no snapshot is taken: {args:?}"
        );
        assert_eq!(git_state(&h), git_before);
    }
    // Once it ends, the same command works.
    std::fs::write(harness::runs::path_of(&m, "go"), b"").unwrap();
    let (_, err, code) = live.finish(std::time::Duration::from_secs(60));
    assert_eq!(code, Some(0), "{err}");
    let (out, _, code) = rewind(&h, &["--session", &run]);
    assert_eq!(code, Some(0));
    assert!(out.contains("1 file(s): a.txt"), "{out}");
    assert!(!out.contains("still running"), "{out}");
    let (out, err, code) = rewind(&h, &["--session", &run, "--code", "--yes"]);
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert_eq!(h.read("a.txt"), "base\n");
}
// ---- nothing else moved -------------------------------------------------------------------------------

#[test]
fn rewind_adds_no_mcp_tool_and_no_web_route() {
    let t = timeline();
    let h = &t.h;
    let mut child = h
        .engram_command(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.as_mut().unwrap(),
        "{}",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{
            "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}})
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let reply: Value = serde_json::from_str(text.lines().next().unwrap_or("{}")).unwrap();
    let mut names: Vec<String> = reply["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools in {reply}"))
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    assert!(
        names
            .iter()
            .all(|n| !n.contains("rewind") && !n.contains("session") && !n.contains("run")),
        "{names:?}"
    );
    assert_eq!(
        names,
        [
            "engram_ack_notices",
            "engram_checkpoint",
            "engram_diff",
            "engram_intent_begin",
            "engram_intent_end",
            "engram_list_intents",
            "engram_restore",
            "engram_restore_plan",
        ]
    );

    let addr = std::fs::read_to_string(h.state().join("ui.addr")).expect("ui.addr");
    assert!(addr.trim().starts_with("127.0.0.1:"), "{addr}");
    for path in ["/api/sessions", "/api/rewind", "/api/session/prompts"] {
        let mut stream = std::net::TcpStream::connect(addr.trim()).unwrap();
        let token = std::fs::read_to_string(h.state().join("ui.token")).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.0\r\nHost: localhost\r\nAuthorization: Bearer {}\r\n\r\n",
            token.trim()
        )
        .unwrap();
        let mut reply = String::new();
        std::io::Read::read_to_string(&mut stream, &mut reply).unwrap();
        assert!(
            reply.starts_with("HTTP/1.0 404") || reply.starts_with("HTTP/1.1 404"),
            "{path}: {reply}"
        );
    }
}

// ---- what the CLI sends to the daemon ----------------------------------------------------------------------

mod scripted {
    use super::*;
    use engram_rpc::{
        ConversationSupport, PlanResult, PromptRow, Response, RestoreResult, SessionSummary,
        SessionView,
    };

    const ROOT: &str = "/tmp/engram-stub-repo";

    fn row(id: &str, files: &[&str], started: i64) -> PromptRow {
        PromptRow {
            id: id.to_owned(),
            title: format!("FIXTURE {id}"),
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

    fn view(supported: bool) -> SessionView {
        SessionView {
            session: SessionSummary {
                id: SESSION.to_owned(),
                kind: "claude_code".to_owned(),
                agent: Some("claude-code".to_owned()),
                first_at: 1_700_000_000_000_000,
                last_at: 1_700_000_300_000_000,
                prompts: 3,
                run: None,
                conversation: ConversationSupport {
                    supported,
                    reason: None,
                    sources: Vec::new(),
                },
            },
            // Newest first, ending at the chosen prompt (the daemon's `from`).
            prompts: vec![
                row(
                    "01STUBPROMPT3000000000000A",
                    &["c.txt", "a.txt"],
                    1_700_000_300_000_000,
                ),
                row(
                    "01STUBPROMPT2000000000000A",
                    &["b.txt", "a.txt"],
                    1_700_000_200_000_000,
                ),
            ],
            truncated: false,
        }
    }

    fn plan() -> PlanResult {
        PlanResult {
            target_snapshot: "01STUBBEFORE00000000000000".to_owned(),
            pre_image_tree: "0".repeat(40),
            ops: 2,
            summary: "1 write, 1 delete".to_owned(),
            // b.txt is in the scope but needs no operation.
            paths: vec!["a.txt".to_owned(), "c.txt".to_owned()],
            filtered_out: 0,
            omissions: Vec::new(),
            needs_confirmation: false,
            contested: Vec::new(),
            notes: Vec::new(),
            coupled: Vec::new(),
        }
    }

    fn restored() -> RestoreResult {
        RestoreResult {
            restore_id: "01STUBRESTORE0000000000000".to_owned(),
            target_snapshot: "01STUBBEFORE00000000000000".to_owned(),
            pre_restore_snapshot: "01STUBPRERESTORE00000000000".to_owned(),
            ops_applied: 2,
            bytes_written: 10,
            omissions: Vec::new(),
        }
    }

    fn stub(supported: bool) -> StubDaemon {
        StubDaemon::start(move |method, _| match method {
            "repo_status" => Step::reply(Response::Status(vec![repo_info(ROOT)])),
            "session_prompts" => Step::reply(Response::SessionView(view(supported))),
            "restore_plan" => Step::reply(Response::Plan(plan())),
            "restore_apply" => Step::reply(Response::Restored(restored())),
            _ => Step::reply(Response::Done),
        })
    }

    fn run(stub: &StubDaemon, args: &[&str]) -> (String, String, Option<i32>) {
        let h = Harness::new();
        let mut all = vec!["rewind"];
        all.extend_from_slice(args);
        let mut cmd = h.engram_command(&all);
        cmd.env("ENGRAM_STATE_DIR", stub.state());
        // An empty scratch directory: nothing here reads a real `~/.claude`.
        let claude = tempfile::tempdir().unwrap();
        cmd.env("CLAUDE_CONFIG_DIR", claude.path());
        let out = cmd.output().unwrap();
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            harness::shell_code(out.status),
        )
    }

    const CHOSEN: &str = "01STUBPROMPT2000000000000A";

    #[test]
    fn the_plan_asks_for_the_chosen_prompt_and_newer_and_the_apply_is_pinned_to_the_plan() {
        let stub = stub(true);
        let (out, err, code) = run(
            &stub,
            &["--session", SESSION, "--to", CHOSEN, "--code", "--yes"],
        );
        assert_eq!(code, Some(0), "{out}\n{err}");

        let prompts = &stub.calls_to("session_prompts")[0]["params"];
        assert_eq!(prompts["from"], CHOSEN);
        assert_eq!(prompts["limit"], 200);
        assert_eq!(prompts["files_cap"], 5_000);
        assert_eq!(prompts["session"], SESSION);

        let plan = &stub.calls_to("restore_plan")[0]["params"];
        assert_eq!(plan["id"], CHOSEN);
        assert_eq!(plan["before"], true);
        assert_eq!(
            plan["paths"],
            serde_json::json!(["a.txt", "b.txt", "c.txt"]),
            "the union"
        );

        let apply = &stub.calls_to("restore_apply")[0]["params"];
        assert_eq!(apply["id"], CHOSEN);
        assert_eq!(apply["before"], true);
        assert_eq!(
            apply["paths"],
            serde_json::json!(["a.txt", "c.txt"]),
            "pinned to the plan"
        );
        assert_eq!(apply["force"], false);
        assert!(
            apply["requested_by"].is_null(),
            "recorded as the CLI, not as an agent"
        );

        let methods = stub.methods();
        let pos = |m: &str| methods.iter().position(|x| x == m).unwrap();
        assert!(pos("session_prompts") < pos("restore_plan"));
        assert!(pos("restore_plan") < pos("restore_apply"));
    }

    #[test]
    fn without_yes_and_without_a_terminal_the_daemon_is_never_asked_to_plan() {
        let stub = stub(true);
        let (_, err, code) = run(&stub, &["--session", SESSION, "--to", CHOSEN, "--code"]);
        assert_eq!(code, Some(1));
        assert!(err.contains("not a terminal"), "{err}");
        let methods = stub.methods();
        assert!(
            !methods.iter().any(|m| m.starts_with("restore_")),
            "no restore call: {methods:?}"
        );
    }

    #[test]
    fn a_dry_run_plans_and_never_applies() {
        let stub = stub(true);
        let (out, _, code) = run(
            &stub,
            &["--session", SESSION, "--to", CHOSEN, "--code", "--dry-run"],
        );
        assert_eq!(code, Some(0), "{out}");
        assert_eq!(stub.calls_to("restore_plan").len(), 1);
        assert!(stub.calls_to("restore_apply").is_empty());
    }

    #[test]
    fn a_conversation_refusal_asks_the_daemon_for_nothing_to_restore() {
        // No transcript is listed in `sources`, so the fork is refused. It is planned first, so
        // `--both` takes no pre-restore snapshot either.
        let stub = stub(true);
        for flag in ["--conversation", "--both"] {
            let (_, err, code) = run(
                &stub,
                &["--session", SESSION, "--to", CHOSEN, flag, "--yes"],
            );
            assert_eq!(code, Some(1), "{flag}");
            assert!(err.contains("no Claude Code transcript"), "{err}");
            assert!(err.contains("Nothing was changed"), "{err}");
        }
        let methods = stub.methods();
        assert!(
            !methods.iter().any(|m| m.starts_with("restore_")),
            "{methods:?}"
        );
    }
    #[test]
    fn an_older_daemon_that_closes_the_connection_gets_the_stop_advice() {
        let stub = StubDaemon::start(|method, _| match method {
            "session_prompts" | "session_list" => Step::Close,
            _ => Step::reply(Response::Done),
        });
        let (_, err, code) = run(&stub, &["--session", SESSION]);
        assert_eq!(code, Some(1));
        assert!(err.contains("engram stop"), "{err}");
    }

    #[test]
    fn a_daemon_refusal_is_reported_and_exits_one_with_nothing_applied() {
        let stub = StubDaemon::start(|method, _| match method {
            "session_prompts" => Step::reply(Response::SessionView(view(true))),
            "restore_plan" => Step::Err(
                engram_rpc::ErrorKind::Refused,
                "a rebase is in progress".to_owned(),
            ),
            _ => Step::reply(Response::Done),
        });
        let (_, err, code) = run(
            &stub,
            &["--session", SESSION, "--to", CHOSEN, "--code", "--yes"],
        );
        assert_eq!(code, Some(1));
        assert!(err.contains("a rebase is in progress"), "{err}");
        assert!(stub.calls_to("restore_apply").is_empty());
    }
}
