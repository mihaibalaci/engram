//! The Claude Code conversation fork, through `engram rewind --conversation` and `--both`.
//!
//! Best effort, and validated against synthetic fixtures only: nothing here runs `claude`, reads a
//! real `~/.claude` or sends a model request. Every transcript is built by `TranscriptBuilder`,
//! every string in it starts with `FIXTURE`, and `CLAUDE_CONFIG_DIR` and `HOME` point into a
//! scratch directory for every `engram` run.
//!
//! Most tests drive the real `engram` binary against a scripted daemon (`StubDaemon`), which
//! answers the session queries with the fixture transcript as the only source. That makes every
//! refusal and every row of the `--both` table exact. A few use the real daemon and the real
//! Claude Code adapter.
mod harness;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use engram_rpc::{
    ConversationSupport, ErrorKind, PlanResult, PromptRow, Response, RestoreResult, SessionSummary,
    SessionView,
};
use harness::Harness;
use harness::claude::{SESSION, TranscriptBuilder, now_iso};
use harness::stub_daemon::{Step, StubDaemon, repo_info};
use serde_json::Value;

const LABEL: &str = "Best effort. Validated against synthetic fixtures only, never against a real Claude Code install.";
const LIMITS: &str = "cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript";
/// Transcript text that must never appear in anything `engram` prints.
const TEXT: &str = "FIXTURE-TRANSCRIPT-TEXT";
const P3: &str = "01STUBPROMPT3000000000000A";
const P2: &str = "01STUBPROMPT2000000000000A";
const P1: &str = "01STUBPROMPT1000000000000A";

// ---- the scene -----------------------------------------------------------------------------------

/// The three-turn conversation every success test forks:
/// snapshot(u1) u1 a1 snapshot(u2) u2 a2 snapshot(u3) u3 a3.
fn three_turns(t: &mut TranscriptBuilder) {
    let at = now_iso(-60);
    t.snapshot("FIXTURE-u1")
        .prompt("FIXTURE-u1", None, &at, &format!("{TEXT} one"))
        .reply(
            "FIXTURE-a1",
            "FIXTURE-u1",
            &format!("{TEXT} reply one"),
            &[],
        )
        .snapshot("FIXTURE-u2")
        .prompt(
            "FIXTURE-u2",
            Some("FIXTURE-a1"),
            &at,
            &format!("{TEXT} two"),
        )
        .reply(
            "FIXTURE-a2",
            "FIXTURE-u2",
            &format!("{TEXT} reply two"),
            &[],
        )
        .snapshot("FIXTURE-u3")
        .prompt(
            "FIXTURE-u3",
            Some("FIXTURE-a2"),
            &at,
            &format!("{TEXT} three"),
        )
        .reply(
            "FIXTURE-a3",
            "FIXTURE-u3",
            &format!("{TEXT} reply three"),
            &[],
        );
}

/// What the scripted daemon says about the session.
#[derive(Clone)]
struct Cfg {
    session: String,
    kind: &'static str,
    supported: bool,
    reason: Option<String>,
    /// `None`: the fixture transcript is the only source.
    sources: Option<Vec<String>>,
    /// The rows of the view, newest first: (prompt id, record uuid, files).
    rows: Vec<(String, String, Vec<String>)>,
    plan_ops: u32,
    plan_fails: bool,
    apply_fails: bool,
}

impl Cfg {
    fn new() -> Self {
        Self {
            session: SESSION.to_owned(),
            kind: "claude_code",
            supported: true,
            reason: None,
            sources: None,
            rows: vec![
                (P3.into(), "FIXTURE-u3".into(), vec!["c.txt".into()]),
                (
                    P2.into(),
                    "FIXTURE-u2".into(),
                    vec!["a.txt".into(), "b.txt".into()],
                ),
            ],
            plan_ops: 2,
            plan_fails: false,
            apply_fails: false,
        }
    }

    /// No file changes recorded for any prompt: the code side has nothing to restore.
    fn without_files(mut self) -> Self {
        for r in &mut self.rows {
            r.2.clear();
        }
        self
    }

    /// Choose another prompt of the three-turn fixture (the rows are the chosen one and newer).
    fn choose(mut self, p: &str) -> Self {
        let all = [(P3, "FIXTURE-u3"), (P2, "FIXTURE-u2"), (P1, "FIXTURE-u1")];
        let at = all.iter().position(|(id, _)| *id == p).unwrap();
        self.rows = all[..=at]
            .iter()
            .map(|(id, u)| ((*id).into(), (*u).into(), vec!["a.txt".into()]))
            .collect();
        self
    }
}

struct Scene {
    h: Harness,
    tmp: tempfile::TempDir,
    config: PathBuf,
    transcript: PathBuf,
    stub: StubDaemon,
    /// Set when `restore_apply` arrives: was the fork file already in the project directory?
    fork_existed_at_apply: Arc<AtomicBool>,
}

impl Scene {
    fn new() -> Self {
        Self::with(three_turns, Cfg::new())
    }

    fn with(build: impl FnOnce(&mut TranscriptBuilder), cfg: Cfg) -> Self {
        let h = Harness::new();
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().canonicalize().unwrap().join("claude");
        let mut t = TranscriptBuilder::new(&config, h.path(), SESSION);
        build(&mut t);
        let transcript = t.path().to_path_buf();
        let seen = Arc::new(AtomicBool::new(false));
        let stub = start_stub(&cfg, &transcript, h.path(), seen.clone());
        Self {
            h,
            tmp,
            config,
            transcript,
            stub,
            fork_existed_at_apply: seen,
        }
    }

    fn project(&self) -> PathBuf {
        self.transcript.parent().unwrap().to_path_buf()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut all = vec!["rewind"];
        all.extend_from_slice(args);
        let mut cmd = self.h.engram_command(&all);
        cmd.env("ENGRAM_STATE_DIR", self.stub.state());
        cmd.env("CLAUDE_CONFIG_DIR", &self.config);
        cmd.env("HOME", self.tmp.path());
        cmd
    }

    /// `engram rewind --session <SESSION> --to <prompt> <flags…>`.
    fn rewind(&self, to: &str, flags: &[&str]) -> Out {
        let mut args = vec!["--session", SESSION, "--to", to];
        args.extend_from_slice(flags);
        run(self.command(&args))
    }

    /// Every file under the scene's directories with its kind, size, mode and mtime.
    fn tree(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for root in [self.tmp.path(), self.h.path()] {
            walk(root, root, &mut out);
        }
        out
    }

    fn jsonl_in_project(&self) -> BTreeSet<String> {
        list(&self.project())
            .into_iter()
            .filter(|n| n.ends_with(".jsonl"))
            .collect()
    }

    /// The one fork file the project directory gained.
    fn fork_file(&self, before: &BTreeSet<String>) -> PathBuf {
        let now = self.jsonl_in_project();
        let new: Vec<&String> = now.difference(before).collect();
        assert_eq!(new.len(), 1, "exactly one new transcript: {new:?}");
        self.project().join(new[0])
    }
}

fn list(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let path = e.path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let rel = path.strip_prefix(root).unwrap().display().to_string();
        let kind = if meta.file_type().is_symlink() {
            format!("link -> {}", std::fs::read_link(&path).unwrap().display())
        } else if meta.is_dir() {
            "dir".to_owned()
        } else {
            format!(
                "file {} {:o} {}.{}",
                meta.len(),
                meta.mode(),
                meta.mtime(),
                meta.mtime_nsec()
            )
        };
        out.insert(format!("{}:{rel}", root.display()), kind);
        if meta.is_dir() && !meta.file_type().is_symlink() {
            walk(root, &path, out);
        }
    }
}

struct Out {
    stdout: String,
    stderr: String,
    code: Option<i32>,
}

impl Out {
    fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

fn run(mut cmd: Command) -> Out {
    let o = cmd.output().expect("run engram");
    Out {
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        code: harness::shell_code(o.status),
    }
}

fn sha256(path: &Path) -> String {
    for tool in [["shasum", "-a", "256"], ["sha256sum", "", ""]] {
        let mut cmd = Command::new(tool[0]);
        for a in &tool[1..] {
            if !a.is_empty() {
                cmd.arg(a);
            }
        }
        if let Ok(o) = cmd.arg(path).output()
            && o.status.success()
        {
            return String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .next()
                .unwrap()
                .to_owned();
        }
    }
    panic!("neither shasum nor sha256sum is available");
}

/// SHA-256, size, mtime and mode: the identity of a file for "never modified".
fn identity(path: &Path) -> (String, u64, i64, i64, u32) {
    let m = std::fs::metadata(path).unwrap();
    (
        sha256(path),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.mode() & 0o7777,
    )
}

fn start_stub(cfg: &Cfg, transcript: &Path, repo: &Path, seen: Arc<AtomicBool>) -> StubDaemon {
    let cfg = cfg.clone();
    let transcript = transcript.to_path_buf();
    let repo = repo.to_str().unwrap().to_owned();
    let project = transcript.parent().unwrap().to_path_buf();
    let before: BTreeSet<String> = list(&project);
    StubDaemon::start(move |method, _| match method {
        "repo_status" => Step::reply(Response::Status(vec![repo_info(&repo)])),
        "session_prompts" => {
            let sources = cfg
                .sources
                .clone()
                .unwrap_or_else(|| vec![transcript.to_str().unwrap().to_owned()]);
            let prompts: Vec<PromptRow> = cfg
                .rows
                .iter()
                .map(|(id, uuid, files)| PromptRow {
                    id: id.clone(),
                    title: format!("FIXTURE title {id}"),
                    started_at: 1_700_000_000_000_000,
                    ended_at: if cfg.kind == "run" {
                        Some(1_700_000_001_000_000)
                    } else {
                        None
                    },
                    source_ref: Some(uuid.clone()),
                    before_snapshot: Some("01STUBBEFORE00000000000000".to_owned()),
                    before_approximate: true,
                    files: files.clone(),
                    files_total: u32::try_from(files.len()).unwrap(),
                    editor_excluded: 0,
                    in_run: None,
                    run_candidates: Vec::new(),
                })
                .collect();
            Step::reply(Response::SessionView(SessionView {
                session: SessionSummary {
                    id: cfg.session.clone(),
                    kind: cfg.kind.to_owned(),
                    agent: Some("claude-code".to_owned()),
                    first_at: 1_700_000_000_000_000,
                    last_at: 1_700_000_300_000_000,
                    prompts: 3,
                    run: None,
                    conversation: ConversationSupport {
                        supported: cfg.supported,
                        reason: cfg.reason.clone(),
                        sources: if cfg.supported { sources } else { Vec::new() },
                    },
                },
                prompts,
                truncated: false,
            }))
        }
        "restore_plan" if cfg.plan_fails => Step::Err(
            ErrorKind::Refused,
            "the repository is in the middle of a merge".into(),
        ),
        "restore_plan" => Step::reply(Response::Plan(PlanResult {
            target_snapshot: "01STUBBEFORE00000000000000".to_owned(),
            pre_image_tree: "0".repeat(40),
            ops: cfg.plan_ops,
            summary: format!("{} write", cfg.plan_ops),
            paths: vec!["a.txt".to_owned(), "c.txt".to_owned()],
            filtered_out: 0,
            omissions: Vec::new(),
            needs_confirmation: false,
            contested: Vec::new(),
            notes: Vec::new(),
            coupled: Vec::new(),
        })),
        "restore_apply" => {
            // Was the fork already there when the files were about to be rewritten?
            let now = list(&project);
            seen.store(
                now.iter()
                    .any(|n| !before.contains(n) && n.ends_with(".jsonl")),
                Ordering::SeqCst,
            );
            if cfg.apply_fails {
                Step::Err(
                    ErrorKind::Refused,
                    "the repository is in the middle of a merge".into(),
                )
            } else {
                Step::reply(Response::Restored(RestoreResult {
                    restore_id: "01STUBRESTORE0000000000000".to_owned(),
                    target_snapshot: "01STUBBEFORE00000000000000".to_owned(),
                    pre_restore_snapshot: "01STUBPRERESTORE00000000000".to_owned(),
                    ops_applied: 2,
                    bytes_written: 10,
                    omissions: Vec::new(),
                }))
            }
        }
        _ => Step::reply(Response::Done),
    })
}

fn is_v4(id: &str) -> bool {
    id.len() == 36
        && id.chars().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
        })
        && &id[14..15] == "4"
        && matches!(&id[19..20], "8" | "9" | "a" | "b")
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect()
}

fn no_restore_calls(s: &Scene) {
    let m = s.stub.methods();
    assert!(!m.iter().any(|x| x.starts_with("restore_")), "{m:?}");
}

// ---- success -------------------------------------------------------------------------------------

#[test]
fn the_fork_is_a_new_valid_session_and_the_original_is_byte_identical() {
    let s = Scene::new();
    let before_files = s.jsonl_in_project();
    let original = identity(&s.transcript);
    let original_bytes = std::fs::read(&s.transcript).unwrap();
    let tree_before = s.tree();

    let out = s.rewind(P2, &["--conversation", "--yes"]);
    assert_eq!(out.code, Some(0), "{}", out.all());

    // The original: SHA-256, size, mtime and mode are all unchanged.
    assert_eq!(identity(&s.transcript), original);
    assert_eq!(std::fs::read(&s.transcript).unwrap(), original_bytes);

    // Exactly one new file, a direct sibling named by a fresh v4 id.
    let fork = s.fork_file(&before_files);
    let id = fork.file_stem().unwrap().to_str().unwrap().to_owned();
    assert!(is_v4(&id), "{id}");
    assert_ne!(id, SESSION);
    assert_eq!(fork.parent(), s.transcript.parent());
    let mut grew = tree_before.clone();
    for (k, v) in s.tree() {
        if !tree_before.contains_key(&k) {
            grew.insert(k, v);
        }
    }
    let new_paths: Vec<_> = grew
        .keys()
        .filter(|k| !tree_before.contains_key(*k))
        .collect();
    assert_eq!(
        new_paths.len(),
        1,
        "the tree gained exactly the fork: {new_paths:?}"
    );

    // The content: kept lines only, a consistent chain, the new session id everywhere.
    let recs = lines(&fork);
    let uuids: BTreeSet<&str> = recs.iter().filter_map(|r| r["uuid"].as_str()).collect();
    assert_eq!(uuids, BTreeSet::from(["FIXTURE-u1", "FIXTURE-a1"]));
    assert!(!uuids.contains("FIXTURE-u2"), "the cut prompt is absent");
    for r in &recs {
        if let Some(sid) = r.get("sessionId") {
            assert_eq!(sid, id.as_str(), "{r}");
        }
        if let Some(p) = r["parentUuid"].as_str() {
            assert!(uuids.contains(p), "dangling parent {p}");
        }
        if r["type"] == "file-history-snapshot" {
            assert!(uuids.contains(r["messageId"].as_str().unwrap()));
        }
    }
    assert_eq!(
        recs.iter()
            .filter(|r| r["parentUuid"].is_null() && r.get("uuid").is_some())
            .count(),
        1
    );
    assert_eq!(
        std::fs::metadata(&fork).unwrap().permissions().mode() & 0o7777,
        0o600
    );

    // Everything else of a kept line is the original's bytes: the old id swapped for the new.
    let orig_text = String::from_utf8(original_bytes).unwrap();
    let fork_text = std::fs::read_to_string(&fork).unwrap();
    for (i, line) in fork_text.lines().enumerate() {
        let want = orig_text.lines().nth(i).unwrap().replace(SESSION, &id);
        assert_eq!(line, want, "line {i}");
    }

    // What was printed: the id, both resume forms, the label and the limits; none of the text.
    assert!(out.stdout.contains(&id), "{}", out.stdout);
    assert!(
        out.stdout.contains(&format!("claude --resume {id}")),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .contains(&format!("claude --resume {}", fork.display())),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains(&format!(
        "cd {} && claude --resume {id}",
        s.h.path().display()
    )));
    assert!(out.stdout.contains(LABEL), "{}", out.stdout);
    assert!(out.stdout.contains(LIMITS));
    assert!(out.stdout.contains("never modified"));
    assert_eq!(
        out.stdout.matches("Conversation (Claude Code).").count(),
        1,
        "with --yes the block is printed once, as the result: {}",
        out.stdout
    );
    assert!(!out.stdout.contains("fork would be"), "{}", out.stdout);
    assert!(
        !out.all().contains(TEXT),
        "no transcript text is printed:\n{}",
        out.all()
    );
    no_restore_calls(&s);
}

#[test]
fn the_json_result_has_the_new_session_and_no_transcript_text() {
    let s = Scene::new();
    let before = s.jsonl_in_project();
    let out = s.rewind(P2, &["--conversation", "--yes", "--json"]);
    assert_eq!(out.code, Some(0), "{}", out.all());
    let v: Value =
        serde_json::from_str(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", out.stdout));
    assert!(v["code"].is_null());
    let c = &v["conversation"];
    let fork = s.fork_file(&before);
    assert_eq!(
        c["new_session"],
        fork.file_stem().unwrap().to_str().unwrap()
    );
    assert_eq!(c["old_session"], SESSION);
    assert_eq!(c["fork"], fork.to_str().unwrap());
    assert_eq!(c["mode"], "0600");
    assert_eq!(c["counts"]["chain"], 2);
    assert!(c["bytes"].as_u64().unwrap() > 0);
    assert!(!out.stdout.contains(TEXT));
}

#[test]
fn a_dry_run_shows_the_plan_and_writes_no_fork() {
    let s = Scene::new();
    let tree = s.tree();
    let out = s.rewind(P2, &["--conversation", "--dry-run"]);
    assert_eq!(out.code, Some(0), "{}", out.all());
    assert!(
        out.stdout.contains(LABEL) && out.stdout.contains(LIMITS),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("fork would be"), "{}", out.stdout);
    assert!(out.stdout.contains("Dry run"));
    assert_eq!(s.tree(), tree, "nothing was written anywhere");
    no_restore_calls(&s);

    let out = s.rewind(P2, &["--conversation", "--dry-run", "--json"]);
    assert_eq!(out.code, Some(0));
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    assert!(v["plan"]["code"].is_null());
    assert!(is_v4(
        v["plan"]["conversation"]["new_session"].as_str().unwrap()
    ));
    assert_eq!(s.tree(), tree);
}

#[test]
fn without_yes_and_without_a_terminal_no_fork_is_made() {
    let s = Scene::new();
    let tree = s.tree();
    let out = s.rewind(P2, &["--conversation"]);
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(out.stderr.contains("not a terminal"), "{}", out.stderr);
    assert_eq!(s.tree(), tree);
}

#[test]
fn a_fork_is_made_with_engram_alone_and_claude_is_never_run() {
    let s = Scene::new();
    // A `claude` on PATH that leaves a marker if it is ever started.
    let bin = s.tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let marker = s.tmp.path().join("claude-was-run");
    let script = bin.join("claude");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = s.command(&["--session", SESSION, "--to", P2, "--conversation", "--yes"]);
    cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
    assert_eq!(run(cmd).code, Some(0));
    assert!(!marker.exists(), "engram started claude");
    // And with no claude on PATH at all.
    let before = s.jsonl_in_project();
    let mut cmd = s.command(&["--session", SESSION, "--to", P3, "--conversation", "--yes"]);
    cmd.env("PATH", "/usr/bin:/bin");
    let out = run(cmd);
    assert_eq!(out.code, Some(0), "{}", out.all());
    assert_eq!(s.jsonl_in_project().len(), before.len() + 1);
}

#[test]
fn a_live_session_with_a_partial_last_line_is_forked_as_of_the_complete_lines() {
    let s = Scene::with(
        |t| {
            three_turns(t);
            t.partial(r#"{"type":"user","uuid":"FIXTURE-u4","parentUu"#);
        },
        Cfg::new(),
    );
    let before = s.jsonl_in_project();
    let original = identity(&s.transcript);
    let out = s.rewind(P3, &["--conversation", "--yes"]);
    assert_eq!(out.code, Some(0), "{}", out.all());
    assert_eq!(identity(&s.transcript), original);
    let fork = s.fork_file(&before);
    let recs = lines(&fork);
    assert!(recs.iter().all(|r| r["uuid"] != "FIXTURE-u4"));
    assert_eq!(
        recs.iter().filter(|r| r.get("uuid").is_some()).count(),
        4,
        "u1 a1 u2 a2"
    );
}

#[test]
fn a_tool_turn_answered_inside_the_chain_is_forked_with_its_pair() {
    let s = Scene::with(
        |t| {
            let at = now_iso(-60);
            t.prompt("FIXTURE-u1", None, &at, &format!("{TEXT} one"))
                .reply(
                    "FIXTURE-a1",
                    "FIXTURE-u1",
                    &format!("{TEXT} t"),
                    &["FIXTURE-t1"],
                )
                .result("FIXTURE-r1", "FIXTURE-a1", "FIXTURE-t1")
                .reply("FIXTURE-a1b", "FIXTURE-r1", &format!("{TEXT} done"), &[])
                .prompt(
                    "FIXTURE-u2",
                    Some("FIXTURE-a1b"),
                    &at,
                    &format!("{TEXT} two"),
                );
        },
        Cfg::new(),
    );
    let before = s.jsonl_in_project();
    let out = s.rewind(P2, &["--conversation", "--yes"]);
    assert_eq!(out.code, Some(0), "{}", out.all());
    let recs = lines(&s.fork_file(&before));
    let uuids: Vec<&str> = recs.iter().filter_map(|r| r["uuid"].as_str()).collect();
    assert_eq!(
        uuids,
        ["FIXTURE-u1", "FIXTURE-a1", "FIXTURE-r1", "FIXTURE-a1b"]
    );
}

#[test]
fn parallel_calls_with_a_result_on_a_sibling_branch_are_refused() {
    let s = Scene::with(
        |t| {
            let at = now_iso(-60);
            t.prompt("FIXTURE-u1", None, &at, &format!("{TEXT} one"))
                .reply(
                    "FIXTURE-a1",
                    "FIXTURE-u1",
                    &format!("{TEXT} t"),
                    &["FIXTURE-t1", "FIXTURE-t2"],
                )
                .result("FIXTURE-r1", "FIXTURE-a1", "FIXTURE-t1")
                .result("FIXTURE-r2", "FIXTURE-a1", "FIXTURE-t2")
                .reply("FIXTURE-a1b", "FIXTURE-r1", &format!("{TEXT} done"), &[])
                .prompt(
                    "FIXTURE-u2",
                    Some("FIXTURE-a1b"),
                    &at,
                    &format!("{TEXT} two"),
                );
        },
        Cfg::new(),
    );
    refused(&s, P2, "tool call that has no result");
}

// ---- the mode matrix ---------------------------------------------------------------------------

/// `cmd` run under `umask` (a shell sets it, then replaces itself with the command).
fn under_umask(cmd: &Command, umask: &str) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c")
        .arg("umask \"$0\"; exec \"$@\"")
        .arg(umask)
        .arg(cmd.get_program());
    c.args(cmd.get_args());
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => c.env(k, v),
            None => c.env_remove(k),
        };
    }
    if let Some(d) = cmd.get_current_dir() {
        c.current_dir(d);
    }
    c
}

#[test]
fn the_fork_is_never_wider_than_the_source_nor_wider_than_0600() {
    // The source mode, and the fork's mode under both a permissive and a strict umask.
    for (source, want) in [
        (0o600, 0o600),
        (0o644, 0o600),
        (0o400, 0o400),
        (0o640, 0o600),
        (0o660, 0o600),
        (0o666, 0o600),
        (0o777, 0o600),
    ] {
        for umask in ["000", "077"] {
            let s = Scene::new();
            std::fs::set_permissions(&s.transcript, std::fs::Permissions::from_mode(source))
                .unwrap();
            let before = s.jsonl_in_project();
            let cmd = s.command(&["--session", SESSION, "--to", P2, "--conversation", "--yes"]);
            let out = run(under_umask(&cmd, umask));
            assert_eq!(
                out.code,
                Some(0),
                "mode {source:o} umask {umask}: {}",
                out.all()
            );
            let fork = s.fork_file(&before);
            let got = std::fs::metadata(&fork).unwrap().permissions().mode() & 0o7777;
            assert_eq!(got, want, "source {source:o}, umask {umask}");
            assert!(
                out.stdout.contains(&format!("mode {want:04o}")),
                "{}",
                out.stdout
            );
        }
    }
}

// ---- refusals: each says why and changes nothing ----------------------------------------------

/// Run `--conversation --yes` for `to` and require a refusal that names `needle`, with nothing
/// changed anywhere in the scene and no call to restore.
fn refused(s: &Scene, to: &str, needle: &str) -> Out {
    let tree = s.tree();
    let out = s.rewind(to, &["--conversation", "--yes"]);
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(
        out.stderr.contains(needle),
        "wanted {needle:?} in:\n{}",
        out.stderr
    );
    assert!(out.stderr.contains("Nothing was changed"), "{}", out.stderr);
    assert!(
        out.stderr.contains("--code"),
        "names what still works: {}",
        out.stderr
    );
    assert!(!out.all().contains(TEXT));
    assert_eq!(s.tree(), tree, "a refusal changed something");
    no_restore_calls(s);
    out
}

#[test]
fn no_record_that_maps_to_the_prompt_is_a_refusal() {
    let mut cfg = Cfg::new();
    cfg.rows[1].1 = "FIXTURE-not-in-any-transcript".into();
    let s = Scene::with(three_turns, cfg);
    refused(&s, P2, "no transcript record maps to this prompt");
}

#[test]
fn the_first_prompt_has_nothing_before_it() {
    let s = Scene::with(three_turns, Cfg::new().choose(P1));
    refused(&s, P1, "first prompt");
}

#[test]
fn a_tool_result_record_is_not_a_prompt_to_cut_before() {
    let s = Scene::with(
        |t| {
            let at = now_iso(-60);
            t.prompt("FIXTURE-u1", None, &at, &format!("{TEXT} one"))
                .reply(
                    "FIXTURE-a1",
                    "FIXTURE-u1",
                    &format!("{TEXT} t"),
                    &["FIXTURE-t1"],
                )
                .result("FIXTURE-r1", "FIXTURE-a1", "FIXTURE-t1");
        },
        {
            let mut c = Cfg::new();
            c.rows = vec![(P2.into(), "FIXTURE-r1".into(), vec![])];
            c
        },
    );
    refused(&s, P2, "not a human prompt");
}

#[test]
fn a_sidechain_prompt_is_refused() {
    let s = Scene::with(
        |t| {
            let at = now_iso(-60);
            t.prompt("FIXTURE-u1", None, &at, &format!("{TEXT} one"))
                .reply("FIXTURE-a1", "FIXTURE-u1", &format!("{TEXT} x"), &[])
                .sidechain_prompt("FIXTURE-sub", "FIXTURE-a1", &format!("{TEXT} subagent"));
        },
        {
            let mut c = Cfg::new();
            c.rows = vec![(P2.into(), "FIXTURE-sub".into(), vec![])];
            c
        },
    );
    refused(&s, P2, "subagent");
}

#[test]
fn a_prompt_recorded_in_another_directory_is_refused() {
    let elsewhere = tempfile::tempdir().unwrap();
    let other = elsewhere.path().canonicalize().unwrap();
    let s = Scene::with(
        |t| {
            // Built for a repository other than the one being rewound.
            let mut other_t = TranscriptBuilder::in_project(
                t.path()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap(),
                "-fixture",
                SESSION,
                &other,
                SESSION,
            );
            let at = now_iso(-60);
            other_t
                .prompt("FIXTURE-u1", None, &at, &format!("{TEXT} one"))
                .reply("FIXTURE-a1", "FIXTURE-u1", &format!("{TEXT} x"), &[])
                .prompt(
                    "FIXTURE-u2",
                    Some("FIXTURE-a1"),
                    &at,
                    &format!("{TEXT} two"),
                );
        },
        Cfg::new(),
    );
    refused(&s, P2, "not inside this repository");
}

#[test]
fn an_unanswered_tool_call_before_the_cut_is_refused() {
    let s = Scene::with(
        |t| {
            let at = now_iso(-60);
            t.prompt("FIXTURE-u1", None, &at, &format!("{TEXT} one"))
                .reply(
                    "FIXTURE-a1",
                    "FIXTURE-u1",
                    &format!("{TEXT} t"),
                    &["FIXTURE-t1"],
                )
                .prompt(
                    "FIXTURE-u2",
                    Some("FIXTURE-a1"),
                    &at,
                    &format!("{TEXT} sent while it worked"),
                );
        },
        Cfg::new(),
    );
    refused(&s, P2, "tool call that has no result");
}

#[test]
fn a_dangling_parent_is_refused() {
    let s = Scene::with(
        |t| {
            let at = now_iso(-60);
            t.prompt("FIXTURE-u1", None, &at, &format!("{TEXT} one"))
                .reply("FIXTURE-a1", "FIXTURE-missing", &format!("{TEXT} x"), &[])
                .prompt(
                    "FIXTURE-u2",
                    Some("FIXTURE-a1"),
                    &at,
                    &format!("{TEXT} two"),
                );
        },
        Cfg::new(),
    );
    refused(&s, P2, "chain is broken");
}

#[test]
fn two_files_with_the_same_session_list_both_paths_and_name_the_remedy() {
    let s = Scene::new();
    let copy = s.project().join("copy-of-the-session.jsonl");
    std::fs::copy(&s.transcript, &copy).unwrap();
    // Both files are the repository's transcripts as far as the daemon knows.
    let cfg = Cfg {
        sources: Some(vec![
            s.transcript.to_str().unwrap().to_owned(),
            copy.to_str().unwrap().to_owned(),
        ]),
        ..Cfg::new()
    };
    let stub = start_stub(
        &cfg,
        &s.transcript,
        s.h.path(),
        Arc::new(AtomicBool::new(false)),
    );
    let tree = s.tree();
    let mut cmd = s.command(&["--session", SESSION, "--to", P2, "--conversation", "--yes"]);
    cmd.env("ENGRAM_STATE_DIR", stub.state());
    let out = run(cmd);
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(out.stderr.contains("in 2 files"), "{}", out.stderr);
    assert!(
        out.stderr.contains(s.transcript.to_str().unwrap()),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("copy-of-the-session.jsonl"));
    assert!(out.stderr.contains("will not guess"));
    assert!(out.stderr.contains("Remove or move the stale copy"));
    assert_eq!(s.tree(), tree);
}

#[test]
fn a_cursor_session_and_a_run_have_no_conversation_to_fork() {
    let cursor = Cfg {
        session: "cursor-session-1".into(),
        kind: "cursor",
        supported: false,
        reason: Some("Cursor keeps its state in a SQLite store Engram does not write".into()),
        ..Cfg::new()
    };
    let s = Scene::with(three_turns, cursor);
    let tree = s.tree();
    let out = run(s.command(&[
        "--session",
        "cursor-session-1",
        "--to",
        P2,
        "--conversation",
        "--yes",
    ]));
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(
        out.stderr
            .contains("Cursor keeps its state in a SQLite store Engram does not write")
    );
    assert!(out.stderr.contains("Nothing was changed"));
    assert_eq!(s.tree(), tree);
    no_restore_calls(&s);

    let run_id = "01STUBRUN00000000000000000";
    let a_run = Cfg {
        session: run_id.into(),
        kind: "run",
        supported: false,
        reason: Some("a run has no conversation".into()),
        rows: vec![(run_id.into(), "FIXTURE-run".into(), vec!["a.txt".into()])],
        ..Cfg::new()
    };
    let s = Scene::with(three_turns, a_run);
    let tree = s.tree();
    for flag in ["--conversation", "--both"] {
        let out = run(s.command(&["--session", run_id, flag, "--yes"]));
        assert_eq!(out.code, Some(1), "{flag}: {}", out.all());
        assert!(
            out.stderr.contains("a run has no conversation"),
            "{}",
            out.stderr
        );
    }
    assert_eq!(s.tree(), tree);
    no_restore_calls(&s);
}

// ---- paths: nothing is written outside the fake tree --------------------------------------------

#[test]
fn a_session_id_or_prompt_id_that_is_a_path_is_never_joined_into_one() {
    // X1: a session id that is not a uuid, and a record id with separators.
    let victim = tempfile::tempdir().unwrap();
    let s = Scene::with(
        three_turns,
        Cfg {
            session: "../../etc/x".into(),
            ..Cfg::new()
        },
    );
    let tree = s.tree();
    let out = run(s.command(&[
        "--session",
        "../../etc/x",
        "--to",
        P2,
        "--conversation",
        "--yes",
    ]));
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(out.stderr.contains("not a uuid"), "{}", out.stderr);
    assert_eq!(s.tree(), tree);

    let mut cfg = Cfg::new();
    cfg.rows[1].1 = "../../../etc/passwd".into();
    let s = Scene::with(three_turns, cfg);
    let tree = s.tree();
    let out = s.rewind(P2, &["--conversation", "--yes"]);
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(
        out.stderr.contains("no transcript record maps"),
        "{}",
        out.stderr
    );
    assert_eq!(s.tree(), tree);
    assert_eq!(list(victim.path()).len(), 0);
}

#[test]
fn a_symlinked_project_directory_source_or_projects_root_writes_nothing() {
    // X2: each of the three is refused and nothing appears at the link's target.
    let s = Scene::new();
    let victim = s.tmp.path().join("victim");
    std::fs::create_dir(&victim).unwrap();
    std::fs::copy(&s.transcript, victim.join(format!("{SESSION}.jsonl"))).unwrap();
    let linked_project = s.config.join("projects").join("-linked");
    symlink(&victim, &linked_project).unwrap();
    let via = linked_project.join(format!("{SESSION}.jsonl"));
    let cfg = Cfg {
        sources: Some(vec![via.to_str().unwrap().to_owned()]),
        ..Cfg::new()
    };
    let stub = start_stub(&cfg, &via, s.h.path(), Arc::new(AtomicBool::new(false)));
    let tree = s.tree();
    let victim_before = list(&victim);
    let mut cmd = s.command(&["--session", SESSION, "--to", P2, "--conversation", "--yes"]);
    cmd.env("ENGRAM_STATE_DIR", stub.state());
    let out = run(cmd);
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(
        out.stderr.contains("no Claude Code transcript"),
        "{}",
        out.stderr
    );
    assert_eq!(list(&victim), victim_before, "nothing at the link's target");
    assert_eq!(s.tree(), tree);

    // The source itself is a link to a transcript outside the projects tree.
    let s = Scene::new();
    let real = s.tmp.path().join("real.jsonl");
    std::fs::rename(&s.transcript, &real).unwrap();
    symlink(&real, &s.transcript).unwrap();
    let tree = s.tree();
    let out = s.rewind(P2, &["--conversation", "--yes"]);
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert_eq!(s.tree(), tree);

    // `projects` is a link to a real tree.
    let s = Scene::new();
    let real_projects = s.tmp.path().join("real-projects");
    std::fs::rename(s.config.join("projects"), &real_projects).unwrap();
    symlink(&real_projects, s.config.join("projects")).unwrap();
    let before = list(&real_projects.join("-fixture"));
    let out = s.rewind(P2, &["--conversation", "--yes"]);
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(out.stderr.contains("symbolic link"), "{}", out.stderr);
    assert_eq!(list(&real_projects.join("-fixture")), before);
}

#[test]
fn a_symlinked_ancestor_of_the_projects_root_is_allowed() {
    let s = Scene::new();
    let link = s.tmp.path().join("config-link");
    symlink(&s.config, &link).unwrap();
    let before = s.jsonl_in_project();
    let mut cmd = s.command(&["--session", SESSION, "--to", P2, "--conversation", "--yes"]);
    cmd.env("CLAUDE_CONFIG_DIR", &link);
    let out = run(cmd);
    assert_eq!(out.code, Some(0), "{}", out.all());
    s.fork_file(&before);
}

#[test]
fn a_directory_that_cannot_be_written_leaves_no_fork_and_no_temp_file() {
    // The destination is checked and free, then the write cannot create its temp file. (The
    // `EEXIST` refusal itself is a unit test: the new id is random, so a CLI test cannot plant it.)
    let s = Scene::new();
    let before = s.jsonl_in_project();
    let dir = s.project();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let out = s.rewind(P2, &["--conversation", "--yes"]);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(
        out.stderr.contains("original transcript was not modified"),
        "{}",
        out.stderr
    );
    assert_eq!(s.jsonl_in_project(), before);
    assert!(
        list(&dir).iter().all(|n| !n.starts_with(".engram-fork-")),
        "no temp file is left: {:?}",
        list(&dir)
    );
}

// ---- --both: the order and every row of the failure table ---------------------------------------

#[test]
fn both_forks_first_then_restores_and_reports_both() {
    let s = Scene::new();
    let before = s.jsonl_in_project();
    let out = s.rewind(P2, &["--both", "--yes"]);
    assert_eq!(out.code, Some(0), "{}", out.all());
    let fork = s.fork_file(&before);
    assert!(
        s.fork_existed_at_apply.load(Ordering::SeqCst),
        "the fork was written before the files were touched"
    );
    let m = s.stub.methods();
    let pos = |x: &str| m.iter().position(|y| y == x).unwrap();
    assert!(pos("restore_plan") < pos("restore_apply"), "{m:?}");
    // One summary: the restore, the fork, the label, the limits, the undo line.
    assert!(out.stdout.contains("Restored 2 file(s)"), "{}", out.stdout);
    assert!(out.stdout.contains(fork.to_str().unwrap()));
    assert!(out.stdout.contains(LABEL) && out.stdout.contains(LIMITS));
    assert!(out.stdout.contains("engram undo"));
    assert!(out.stdout.contains("01STUBPRERESTORE00000000000"));
    assert!(!out.all().contains(TEXT));
}

#[test]
fn both_with_a_refused_fork_restores_nothing_and_exits_one() {
    let mut cfg = Cfg::new();
    cfg.rows[1].1 = "FIXTURE-not-in-any-transcript".into();
    let s = Scene::with(three_turns, cfg);
    let tree = s.tree();
    let out = s.rewind(P2, &["--both", "--yes"]);
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(
        out.stderr.contains("no transcript record maps"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("Run with --code"), "{}", out.stderr);
    assert_eq!(s.tree(), tree);
    // The fork is planned first, so a refusal there asks for no restore plan (no snapshot).
    no_restore_calls(&s);
}

#[test]
fn both_with_a_refused_code_plan_forks_nothing() {
    let s = Scene::with(
        three_turns,
        Cfg {
            plan_fails: true,
            ..Cfg::new()
        },
    );
    let tree = s.tree();
    let out = s.rewind(P2, &["--both", "--yes"]);
    assert_eq!(out.code, Some(1), "{}", out.all());
    assert!(out.stderr.contains("nothing was forked"), "{}", out.stderr);
    assert_eq!(s.tree(), tree);
    assert!(!s.stub.methods().iter().any(|m| m == "restore_apply"));
}

#[test]
fn both_where_the_restore_fails_after_the_fork_exits_three_and_names_the_fork() {
    let s = Scene::with(
        three_turns,
        Cfg {
            apply_fails: true,
            ..Cfg::new()
        },
    );
    let before = s.jsonl_in_project();
    let out = s.rewind(P2, &["--both", "--yes"]);
    assert_eq!(out.code, Some(3), "{}", out.all());
    let fork = s.fork_file(&before);
    assert!(s.fork_existed_at_apply.load(Ordering::SeqCst));
    assert!(
        out.stderr
            .contains("was created and can be ignored or deleted"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains(fork.to_str().unwrap()),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("Your files were NOT rewound"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("middle of a merge"),
        "the reason: {}",
        out.stderr
    );
    assert!(out.stderr.contains("engram undo"), "{}", out.stderr);
    assert!(
        out.stdout
            .contains(&format!("claude --resume {}", fork.display()))
    );

    let out = s.rewind(P3, &["--both", "--yes", "--json"]);
    assert_eq!(out.code, Some(3), "{}", out.all());
    let v: Value =
        serde_json::from_str(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", out.stdout));
    assert!(v["code"].is_null());
    assert!(is_v4(v["conversation"]["new_session"].as_str().unwrap()));
    assert!(v["error"].as_str().unwrap().contains("NOT rewound"));
}

#[test]
fn both_with_nothing_to_restore_still_forks_and_exits_zero() {
    // No prompt of the scope recorded a file change.
    let s = Scene::with(three_turns, Cfg::new().without_files());
    let before = s.jsonl_in_project();
    let out = s.rewind(P2, &["--both", "--yes"]);
    assert_eq!(out.code, Some(0), "{}", out.all());
    s.fork_file(&before);
    assert!(out.stdout.contains("nothing to restore"), "{}", out.stdout);
    no_restore_calls(&s);

    // Files recorded, but the working tree already matches: the plan has no operations.
    let s = Scene::with(
        three_turns,
        Cfg {
            plan_ops: 0,
            ..Cfg::new()
        },
    );
    let before = s.jsonl_in_project();
    let out = s.rewind(P2, &["--both", "--yes"]);
    assert_eq!(out.code, Some(0), "{}", out.all());
    s.fork_file(&before);
    assert!(out.stdout.contains("Nothing to restore"), "{}", out.stdout);
    assert!(!s.stub.methods().iter().any(|m| m == "restore_apply"));
}

#[test]
fn both_dry_run_forks_nothing_and_restores_nothing() {
    let s = Scene::new();
    let tree = s.tree();
    let out = s.rewind(P2, &["--both", "--dry-run"]);
    assert_eq!(out.code, Some(0), "{}", out.all());
    assert!(
        out.stdout.contains("fork would be") && out.stdout.contains("Restoring to snapshot"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains(LABEL));
    assert_eq!(s.tree(), tree);
    assert!(!s.stub.methods().iter().any(|m| m == "restore_apply"));

    let out = s.rewind(P2, &["--both", "--dry-run", "--json"]);
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(v["plan"]["code"]["ops"], 2);
    assert!(is_v4(
        v["plan"]["conversation"]["new_session"].as_str().unwrap()
    ));
    assert_eq!(s.tree(), tree);
}

#[test]
fn the_restore_is_still_pinned_to_the_planned_paths_in_a_combined_rewind() {
    let s = Scene::new();
    let out = s.rewind(P2, &["--both", "--yes"]);
    assert_eq!(out.code, Some(0), "{}", out.all());
    let apply = &s.stub.calls_to("restore_apply")[0]["params"];
    assert_eq!(apply["paths"], serde_json::json!(["a.txt", "c.txt"]));
    assert_eq!(apply["force"], false);
    assert!(
        apply["requested_by"].is_null(),
        "recorded as the CLI, not as an agent"
    );
}

// ---- the real daemon and the real Claude Code adapter ---------------------------------------------

mod real {
    use super::*;
    use harness::runs::{attached_with, count, db};

    fn claude_harness(dir: &Path) -> Harness {
        attached_with(
            Harness::new()
                .with_env("CLAUDE_CONFIG_DIR", dir)
                .with_env("HOME", dir),
        )
    }

    fn sessions_and_intents(h: &Harness) -> (i64, Vec<String>) {
        let conn = db(h);
        let mut stmt = conn
            .prepare("SELECT COALESCE(session_id, '') FROM intent ORDER BY source_ref")
            .unwrap();
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        (count(h, "SELECT COUNT(*) FROM intent"), ids)
    }

    fn restore_rows(h: &Harness) -> i64 {
        count(h, "SELECT COUNT(*) FROM restore")
    }

    fn rewind(h: &Harness, args: &[&str]) -> (String, String, Option<i32>) {
        let mut all = vec!["rewind"];
        all.extend_from_slice(args);
        h.engram_code(&all)
    }

    fn intent_of(h: &Harness, uuid: &str) -> String {
        db(h)
            .query_row("SELECT id FROM intent WHERE source_ref = ?1", [uuid], |r| {
                r.get(0)
            })
            .unwrap_or_else(|e| panic!("{uuid}: {e}"))
    }

    #[test]
    fn after_the_fork_two_adapter_passes_leave_the_intents_and_session_ids_unchanged() {
        let claude = tempfile::tempdir().unwrap();
        let h = claude_harness(claude.path());
        let mut t = TranscriptBuilder::new(claude.path(), h.path(), SESSION);
        three_turns(&mut t);
        let original = identity(t.path());
        h.ok(&["adapters"]);
        h.ok(&["adapters"]);
        let (n, sessions) = sessions_and_intents(&h);
        assert_eq!(n, 3, "three prompts");
        assert!(sessions.iter().all(|s| s == SESSION));
        let u2 = intent_of(&h, "FIXTURE-u2");

        let (out, err, code) = rewind(
            &h,
            &["--session", SESSION, "--to", &u2, "--conversation", "--yes"],
        );
        assert_eq!(code, Some(0), "{out}\n{err}");
        let project = t.path().parent().unwrap();
        let forks: Vec<_> = list(project)
            .into_iter()
            .filter(|n| n.ends_with(".jsonl"))
            .collect();
        assert_eq!(forks.len(), 2, "{forks:?}");

        // The fork lives in the same tree and is read by the adapter like any transcript.
        h.ok(&["adapters"]);
        h.ok(&["adapters"]);
        let (n2, sessions2) = sessions_and_intents(&h);
        assert_eq!(
            (n2, sessions2),
            (n, sessions),
            "no duplicate or re-keyed intent"
        );
        assert_eq!(identity(t.path()), original, "the original was not touched");
        let sessions = h.json(&["rewind"]);
        assert_eq!(
            sessions["sessions"].as_array().unwrap().len(),
            1,
            "the fork is not a second session"
        );
    }

    /// A repository with a base snapshot, a three-turn transcript, prompt two's file changes and
    /// the snapshot before it recorded as the daemon's bursts would. Returns prompt two's intent.
    fn combined_setup(h: &Harness, claude: &Path) -> (TranscriptBuilder, String) {
        h.write("a.txt", "base\n");
        let s0 = h.json(&["checkpoint", "-m", "FIXTURE base"])["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut t = TranscriptBuilder::new(claude, h.path(), SESSION);
        three_turns(&mut t);
        h.write("a.txt", "p2 edit\n");
        h.write("p2.txt", "p2 file\n");
        h.json(&["checkpoint", "-m", "FIXTURE after p2"]);
        h.ok(&["adapters"]);
        let u2 = intent_of(h, "FIXTURE-u2");
        // What the daemon's bursts would say prompt two changed, and the snapshot before it.
        {
            let conn = rusqlite::Connection::open(h.state().join("engram.db")).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let repo: String = conn
                .query_row("SELECT id FROM repo", [], |r| r.get(0))
                .unwrap();
            let burst = engram_core::BurstId::new().to_string();
            let at: i64 = conn
                .query_row("SELECT started_at FROM intent WHERE id = ?1", [&u2], |r| {
                    r.get(0)
                })
                .unwrap();
            conn.execute(
                "UPDATE intent SET before_snapshot_id = ?1 WHERE id = ?2",
                rusqlite::params![s0, u2],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO burst(id, repo_id, intent_id, attribution, opened_at, closed_at) VALUES (?1, ?2, ?3, 'adapter_window', ?4, ?4)",
                rusqlite::params![burst, repo, u2, at],
            ).unwrap();
            for f in ["a.txt", "p2.txt"] {
                conn.execute(
                    "INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, origin) VALUES (?1, ?2, ?3, ?4, 'modify', 'fs_write')",
                    rusqlite::params![burst, f, repo, at],
                ).unwrap();
            }
        }
        (t, u2)
    }

    #[test]
    fn a_real_combined_rewind_forks_restores_and_undo_puts_the_files_back() {
        let claude = tempfile::tempdir().unwrap();
        let h = claude_harness(claude.path());
        let (t, u2) = combined_setup(&h, claude.path());
        let original = identity(t.path());
        let (out, err, code) = rewind(&h, &["--session", SESSION, "--to", &u2, "--both", "--yes"]);
        assert_eq!(code, Some(0), "{out}\n{err}");
        assert_eq!(h.read("a.txt"), "base\n");
        assert!(!h.exists("p2.txt"));
        assert_eq!(identity(t.path()), original);
        let project = t.path().parent().unwrap();
        assert_eq!(
            list(project)
                .iter()
                .filter(|n| n.ends_with(".jsonl"))
                .count(),
            2
        );
        assert!(out.contains(LABEL) && out.contains("engram undo"), "{out}");
        let pre: Option<String> = db(&h)
            .query_row(
                "SELECT pre_restore_snapshot_id FROM restore ORDER BY started_at DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(pre.is_some(), "the restore stays undoable");
        h.ok(&["undo"]);
        assert_eq!(h.read("a.txt"), "p2 edit\n");
        assert_eq!(h.read("p2.txt"), "p2 file\n");
        assert_eq!(
            list(project)
                .iter()
                .filter(|n| n.ends_with(".jsonl"))
                .count(),
            2,
            "undo leaves the fork alone"
        );
    }

    #[test]
    fn both_in_the_middle_of_a_merge_forks_and_then_leaves_the_files_alone_with_exit_three() {
        let claude = tempfile::tempdir().unwrap();
        let h = claude_harness(claude.path());
        let (t, u2) = combined_setup(&h, claude.path());
        // A merge in progress: the restore refuses to run over it.
        let git_dir = h.path().join(".git");
        h.git(&["commit", "--allow-empty", "-q", "-m", "FIXTURE base commit"]);
        let sha = h.git(&["rev-parse", "HEAD"]);
        std::fs::write(git_dir.join("MERGE_HEAD"), sha).unwrap();
        let tree_before = (h.read("a.txt"), h.exists("p2.txt"));
        let project = t.path().parent().unwrap().to_path_buf();
        let forks_before = list(&project)
            .iter()
            .filter(|n| n.ends_with(".jsonl"))
            .count();
        let (out, err, code) = rewind(&h, &["--session", SESSION, "--to", &u2, "--both", "--yes"]);
        // The plan is made, the fork is written, and the restore itself refuses to run over a
        // merge: the partial result of the design table (exit 3), with the files untouched.
        assert_eq!(code, Some(3), "{out}\n{err}");
        assert_eq!(
            (h.read("a.txt"), h.exists("p2.txt")),
            tree_before,
            "no file was changed"
        );
        let forks_after = list(&project)
            .iter()
            .filter(|n| n.ends_with(".jsonl"))
            .count();
        assert_eq!(forks_after, forks_before + 1, "the fork exists");
        assert!(err.contains("Your files were NOT rewound"), "{err}");
        assert!(
            err.contains("a merge is in progress"),
            "the daemon's reason: {err}"
        );
        assert!(err.contains("can be ignored or deleted"), "{err}");
        assert!(!err.contains(".."), "{err}");
        assert_eq!(restore_rows(&h), 0, "no restore row: nothing was applied");
    }
}
