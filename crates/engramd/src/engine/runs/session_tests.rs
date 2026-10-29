//! Engine-level tests of the session queries behind `engram rewind` (design 7.3). Real git
//! repositories in temp directories; adapter prompts are rows written the way the adapter writes
//! them, with synthetic titles (every string starts with `FIXTURE`).
use std::sync::Arc;

use engram_core::{IntentId, Micros};
use engram_rpc::{ErrorKind, RpcError, RunExit, SessionView};

use super::RunBeginArgs;
use super::lifecycle::test_stale;
use super::tests::{Fx, baseline, count, fx, root_str, snapshot_rows, write};

// ---- helpers ---------------------------------------------------------------------------------

fn sql(f: &Fx, statement: &str) {
    f.engine
        .with_store(|s| {
            s.conn()
                .execute_batch(statement)
                .map_err(crate::engine::internal)
        })
        .unwrap();
}

/// One adapter prompt, as `adapters::ingest` writes it.
struct Prompt<'a> {
    session: &'a str,
    adapter: &'a str,
    title: &'a str,
    started_at: i64,
    before: Option<&'a str>,
}

fn prompt(f: &Fx, p: &Prompt<'_>) -> IntentId {
    let id = IntentId::new();
    f.engine
        .with_store(|s| {
            s.conn()
                .execute(
                    "INSERT INTO intent(id, repo_id, title, source, adapter, source_ref, agent,
                                        session_id, status, confidence, before_snapshot_id,
                                        started_at, ended_at, updated_at)
                     VALUES (?1, ?2, ?3, 'adapter', ?4, ?5, ?6, ?7, 'closed', 50, ?8, ?9, ?9, ?9)",
                    rusqlite::params![
                        id,
                        f.w.repo_id,
                        p.title,
                        p.adapter,
                        format!("FIXTURE-uuid-{id}"),
                        if p.adapter == "claude_code" {
                            "claude-code"
                        } else {
                            "cursor"
                        },
                        p.session,
                        p.before,
                        p.started_at
                    ],
                )
                .map_err(crate::engine::internal)
        })
        .unwrap();
    id
}

fn claude(f: &Fx, session: &str, title: &str, started_at: i64) -> IntentId {
    prompt(
        f,
        &Prompt {
            session,
            adapter: "claude_code",
            title,
            started_at,
            before: None,
        },
    )
}

/// A burst of `adapter_window` attribution with one `file_change` row per path.
fn touched(f: &Fx, intent: IntentId, paths: &[(&str, &str)]) {
    let burst = engram_core::BurstId::new();
    let at = Micros::now().0;
    sql(
        f,
        &format!(
            "INSERT INTO burst(id, repo_id, intent_id, attribution, opened_at, closed_at)
                  VALUES ('{burst}', '{repo}', '{intent}', 'adapter_window', {at}, {at});",
            repo = f.w.repo_id
        ),
    );
    for (path, origin) in paths {
        sql(
            f,
            &format!(
                "INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, origin)
                      VALUES ('{burst}', '{path}', '{repo}', {at}, 'modify', '{origin}');",
                repo = f.w.repo_id
            ),
        );
    }
}

fn list(f: &Fx, limit: Option<u32>) -> Vec<engram_rpc::SessionSummary> {
    f.engine.session_list(Some(&root_str(f)), limit).unwrap()
}

fn view(f: &Fx, session: &str) -> SessionView {
    f.engine
        .session_prompts(Some(&root_str(f)), session, None, None, None)
        .unwrap()
}

fn err<T: std::fmt::Debug>(r: Result<T, RpcError>) -> RpcError {
    r.expect_err("expected an error")
}

fn begin_as(f: &Fx, agent: &str) -> engram_rpc::RunStarted {
    f.engine
        .run_begin(RunBeginArgs {
            path: Some(root_str(f)),
            cwd: root_str(f),
            label: "FIXTURE label".to_owned(),
            agent: agent.to_owned(),
            argv0: "sh".to_owned(),
            argc: 3,
            args: None,
            pid: 4242,
        })
        .unwrap()
}

fn end(f: &Fx, run: &str) -> engram_rpc::RunEnded {
    f.engine
        .run_end(run, Micros::now().0, RunExit::Exited { code: 0 })
        .unwrap()
}

fn tick() {
    std::thread::sleep(std::time::Duration::from_millis(5));
}

const T0: i64 = 1_700_000_000_000_000;

// ---- session_list ----------------------------------------------------------------------------

#[test]
fn sessions_come_newest_activity_first_with_a_stable_tie_break() {
    let f = fx(false, false);
    claude(&f, "sess-old", "FIXTURE a", T0);
    claude(&f, "sess-old", "FIXTURE b", T0 + 10);
    claude(&f, "sess-new", "FIXTURE c", T0 + 100);
    // Two sessions whose newest prompt has the same instant: the larger id first, always.
    claude(&f, "sess-tie-a", "FIXTURE d", T0 + 50);
    claude(&f, "sess-tie-b", "FIXTURE e", T0 + 50);

    let ids: Vec<String> = list(&f, None).into_iter().map(|s| s.id).collect();
    assert_eq!(ids, ["sess-new", "sess-tie-b", "sess-tie-a", "sess-old"]);
    assert_eq!(
        ids,
        list(&f, None).into_iter().map(|s| s.id).collect::<Vec<_>>()
    );

    let old = list(&f, None)
        .into_iter()
        .find(|s| s.id == "sess-old")
        .unwrap();
    assert_eq!((old.first_at, old.last_at, old.prompts), (T0, T0 + 10, 2));
    assert_eq!(old.kind, "claude_code");
    assert_eq!(old.agent.as_deref(), Some("claude-code"));
    assert!(old.run.is_none());
}

#[test]
fn the_session_limit_defaults_bounds_and_names_its_maximum() {
    let f = fx(false, false);
    for i in 0..25 {
        claude(&f, &format!("sess-{i:02}"), "FIXTURE", T0 + i);
    }
    assert_eq!(list(&f, None).len(), 20, "default is 20");
    assert_eq!(list(&f, Some(0)).len(), 20, "zero means the default");
    assert_eq!(list(&f, Some(3)).len(), 3);
    assert_eq!(list(&f, Some(100)).len(), 25);
    let e = err(f.engine.session_list(Some(&root_str(&f)), Some(101)));
    assert_eq!(e.kind, ErrorKind::InvalidArgument);
    assert!(e.message.contains("100"), "{}", e.message);
    // The newest are kept when the limit cuts.
    assert_eq!(list(&f, Some(2))[0].id, "sess-24");
}

#[test]
fn conversation_support_says_why_cursor_and_runs_have_none() {
    let f = fx(false, false);
    prompt(
        &f,
        &Prompt {
            session: "cursor-sess",
            adapter: "cursor",
            title: "FIXTURE cursor prompt",
            started_at: T0,
            before: None,
        },
    );
    claude(&f, "claude-sess", "FIXTURE claude prompt", T0 + 1);
    let r = begin_as(&f, "aider");
    end(&f, &r.run_id);

    let all = list(&f, None);
    let by = |id: &str| all.iter().find(|s| s.id == id).unwrap();
    let cursor = by("cursor-sess");
    assert_eq!(cursor.kind, "cursor");
    assert!(!cursor.conversation.supported);
    assert_eq!(
        cursor.conversation.reason.as_deref(),
        Some("Cursor keeps its state in a SQLite store Engram does not write")
    );
    assert!(by("claude-sess").conversation.supported);
    assert!(by("claude-sess").conversation.reason.is_none());
    let run = by(&r.run_id);
    assert_eq!(run.kind, "run");
    assert!(!run.conversation.supported);
    assert_eq!(
        run.conversation.reason.as_deref(),
        Some("a run has no conversation")
    );
}

#[test]
fn a_run_is_a_session_of_its_own() {
    let f = fx(false, false);
    baseline(&f);
    let r = begin_as(&f, "claude");
    tick();
    let inside = Micros::now().0;
    claude(&f, "sess-in-run", "FIXTURE inside", inside);
    tick();
    end(&f, &r.run_id);

    let all = list(&f, None);
    let run = all.iter().find(|s| s.id == r.run_id).unwrap();
    assert_eq!(run.kind, "run");
    assert_eq!(run.run.as_deref(), Some(r.run_id.as_str()));
    assert_eq!(
        run.prompts, 1,
        "the linked prompt; the run itself is the whole-run row"
    );
    assert_eq!(run.agent.as_deref(), Some("claude"));
    assert!(run.first_at <= run.last_at);
    // The Claude Code session names the run its newest prompt is in.
    let session = all.iter().find(|s| s.id == "sess-in-run").unwrap();
    assert_eq!(session.run.as_deref(), Some(r.run_id.as_str()));
}

#[test]
fn a_run_that_never_started_is_not_listed() {
    let f = fx(false, false);
    let r = begin_as(&f, "sh");
    f.engine
        .run_end(&r.run_id, Micros::now().0, RunExit::NotStarted)
        .unwrap();
    assert!(list(&f, None).is_empty());
}

#[test]
fn a_session_id_in_two_repositories_needs_a_repo_choice() {
    let f = fx(false, false);
    claude(&f, "shared-session", "FIXTURE one", T0);
    // A second attached repository in the same engine, with the same session id.
    let other = super::tests::git_repo();
    let root = other.path().canonicalize().unwrap();
    let worktree = engram_git::Worktree::discover(root.to_str().unwrap()).unwrap();
    let git_dir = worktree.git_dir().to_path_buf();
    let repo_id = f
        .engine
        .upsert_repo_row(&root, &git_dir, &worktree)
        .unwrap();
    let policy = engram_watch::policy::Policy::new(
        engram_watch::policy::PolicyConfig::default(),
        &root,
        &git_dir,
        crate::engine::tracked_paths(&worktree),
    );
    let w2 = Arc::new(crate::repo::Watched::new(
        repo_id,
        root.clone(),
        git_dir,
        policy,
    ));
    f.engine.repos.lock().unwrap().insert(root.clone(), w2);

    let e = err(f
        .engine
        .session_prompts(None, "shared-session", None, None, None));
    assert_eq!(e.kind, ErrorKind::InvalidArgument);
    assert!(
        e.message.contains("2 repositories attached"),
        "{}",
        e.message
    );
    let e = err(f.engine.session_list(None, None));
    assert!(
        e.message.contains("2 repositories attached"),
        "{}",
        e.message
    );
    // With --repo it resolves, and only to that repository's own rows.
    assert_eq!(view(&f, "shared-session").prompts.len(), 1);
    let none = f.engine.session_prompts(
        Some(root.to_str().unwrap()),
        "shared-session",
        None,
        None,
        None,
    );
    assert_eq!(err(none).kind, ErrorKind::NotFound);
}

// ---- session_prompts -------------------------------------------------------------------------

#[test]
fn prompts_come_newest_first_with_files_before_snapshot_and_editor_exclusion() {
    let f = fx(false, false);
    let s0 = baseline(&f);
    let first = prompt(
        &f,
        &Prompt {
            session: "s",
            adapter: "claude_code",
            title: "FIXTURE first",
            started_at: T0,
            before: Some(&s0.id.to_string()),
        },
    );
    touched(&f, first, &[("b.rs", "fs_write"), ("a.rs", "fs_write")]);
    let second = claude(&f, "s", "FIXTURE second", T0 + 10);
    touched(
        &f,
        second,
        &[("kept.rs", "fs_write"), ("saved_by_hand.rs", "editor_save")],
    );
    // The same path written by the agent in a later burst is still the developer's.
    touched(&f, second, &[("saved_by_hand.rs", "fs_write")]);
    let third = claude(&f, "s", "FIXTURE third", T0 + 20);

    let v = view(&f, "s");
    assert!(!v.truncated);
    let ids: Vec<&str> = v.prompts.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        [third.to_string(), second.to_string(), first.to_string()]
    );
    assert_eq!(v.session.prompts, 3);
    assert_eq!(v.session.kind, "claude_code");

    let p1 = &v.prompts[2];
    assert_eq!(p1.files, ["a.rs", "b.rs"], "sorted, like the restore scope");
    assert_eq!(p1.files_total, 2);
    assert_eq!(
        p1.before_snapshot.as_deref(),
        Some(s0.id.to_string().as_str())
    );
    assert!(p1.before_approximate);
    assert!(
        p1.source_ref
            .as_deref()
            .unwrap()
            .starts_with("FIXTURE-uuid-")
    );
    assert_eq!(p1.title, "FIXTURE first");
    // The editor-saved file is excluded exactly as `restore --before` excludes it.
    let p2 = &v.prompts[1];
    assert_eq!(p2.files, ["kept.rs"]);
    assert_eq!((p2.files_total, p2.editor_excluded), (1, 1));
    // A prompt with no recorded changes is listed with no files.
    assert!(v.prompts[0].files.is_empty() && v.prompts[0].files_total == 0);
    assert!(v.prompts[0].before_snapshot.is_none());
}

#[test]
fn the_files_listed_are_the_files_a_prompt_restore_scopes_to() {
    let f = fx(false, false);
    baseline(&f);
    let p = claude(&f, "s", "FIXTURE p", T0);
    touched(&f, p, &[("x.rs", "fs_write"), ("y.rs", "fs_write")]);
    let listed = view(&f, "s").prompts[0].files.clone();
    assert_eq!(listed, f.engine.intent_touched_paths(p).unwrap());
}

#[test]
fn from_returns_only_that_prompt_and_the_newer_ones() {
    let f = fx(false, false);
    let ids: Vec<IntentId> = (0..5)
        .map(|i| claude(&f, "s", &format!("FIXTURE {i}"), T0 + i))
        .collect();
    let get = |from: Option<&str>, limit: Option<u32>| {
        f.engine
            .session_prompts(Some(&root_str(&f)), "s", limit, None, from)
    };
    let v = get(Some(&ids[2].to_string()), None).unwrap();
    let got: Vec<String> = v.prompts.iter().map(|p| p.id.clone()).collect();
    assert_eq!(
        got,
        [ids[4].to_string(), ids[3].to_string(), ids[2].to_string()]
    );
    assert!(!v.truncated);
    // The oldest and the newest.
    assert_eq!(
        get(Some(&ids[0].to_string()), None).unwrap().prompts.len(),
        5
    );
    assert_eq!(
        get(Some(&ids[4].to_string()), None).unwrap().prompts.len(),
        1
    );
    // A limit that cuts the newer ones off says so (the chosen prompt is then missing).
    let cut = get(Some(&ids[0].to_string()), Some(2)).unwrap();
    assert!(cut.truncated);
    assert_eq!(cut.prompts.len(), 2);
    // A prompt of another session, an unknown prompt and a malformed id are refused.
    claude(&f, "other", "FIXTURE elsewhere", T0 + 9);
    let other = f
        .engine
        .session_prompts(Some(&root_str(&f)), "other", None, None, None)
        .unwrap()
        .prompts[0]
        .id
        .clone();
    assert_eq!(err(get(Some(&other), None)).kind, ErrorKind::NotFound);
    assert_eq!(
        err(get(Some(&IntentId::new().to_string()), None)).kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        err(get(Some("not-an-id"), None)).kind,
        ErrorKind::InvalidArgument
    );
}

#[test]
fn a_cut_by_the_limit_files_cap_or_path_bound_is_flagged() {
    let f = fx(false, false);
    for i in 0..4 {
        let p = claude(&f, "s", &format!("FIXTURE {i}"), T0 + i);
        touched(
            &f,
            p,
            &[
                ("a.rs", "fs_write"),
                ("b.rs", "fs_write"),
                ("c.rs", "fs_write"),
            ],
        );
    }
    let get = |limit, cap, bound| {
        f.engine
            .session_prompts_bounded(Some(&root_str(&f)), "s", limit, cap, None, bound)
            .unwrap()
    };
    let by_limit = get(Some(3), None, 50_000);
    assert!(by_limit.truncated && by_limit.prompts.len() == 3);
    assert!(!get(Some(4), None, 50_000).truncated);
    // files_cap cuts the list of one prompt; the total still says how many there were.
    let by_cap = get(None, Some(2), 50_000);
    assert!(!by_cap.truncated);
    assert!(
        by_cap
            .prompts
            .iter()
            .all(|p| p.files.len() == 2 && p.files_total == 3)
    );
    // The whole response is bounded: 7 paths allow two prompts of three.
    let by_bound = get(None, None, 7);
    assert!(by_bound.truncated);
    assert_eq!(by_bound.prompts.len(), 2);
    // Above the files_cap maximum is an error naming it.
    let e = err(f
        .engine
        .session_prompts(Some(&root_str(&f)), "s", None, Some(5_001), None));
    assert_eq!(e.kind, ErrorKind::InvalidArgument);
    assert!(e.message.contains("5000"), "{}", e.message);
    let e = err(f
        .engine
        .session_prompts(Some(&root_str(&f)), "s", Some(201), None, None));
    assert!(e.message.contains("200"), "{}", e.message);
}

#[test]
fn a_long_title_is_cut_on_a_character_boundary() {
    let f = fx(false, false);
    let title = format!("FIXTURE {}", "é".repeat(400));
    claude(&f, "s", &title, T0);
    let got = view(&f, "s").prompts[0].title.clone();
    assert!(got.len() <= 500 && !got.is_empty());
    assert!(title.starts_with(&got));
    assert!(got.is_char_boundary(got.len()));
}

#[test]
fn an_unknown_session_is_not_found() {
    let f = fx(false, false);
    claude(&f, "s", "FIXTURE", T0);
    let e = err(f
        .engine
        .session_prompts(Some(&root_str(&f)), "nope", None, None, None));
    assert_eq!(e.kind, ErrorKind::NotFound);
    assert!(e.message.contains("no such session"), "{}", e.message);
}

#[test]
fn prompts_carry_their_run_link_or_the_candidates() {
    let f = fx(false, false);
    let a = begin_as(&f, "claude");
    let b = begin_as(&f, "claude-code");
    tick();
    let ambiguous = Micros::now().0;
    claude(&f, "s", "FIXTURE ambiguous", ambiguous);
    tick();
    end(&f, &a.run_id);
    tick();
    let in_b = Micros::now().0;
    claude(&f, "s", "FIXTURE in b", in_b);
    tick();
    end(&f, &b.run_id);
    claude(&f, "s", "FIXTURE by hand", in_b + 600_000_000);

    let v = view(&f, "s");
    let by = |t: &str| v.prompts.iter().find(|p| p.title.ends_with(t)).unwrap();
    assert!(by("ambiguous").in_run.is_none());
    assert_eq!(
        by("ambiguous").run_candidates,
        [a.run_id.clone(), b.run_id.clone()]
    );
    assert_eq!(by("in b").in_run.as_deref(), Some(b.run_id.as_str()));
    assert!(by("in b").run_candidates.is_empty());
    assert!(by("by hand").in_run.is_none() && by("by hand").run_candidates.is_empty());
}

#[test]
fn a_run_session_lists_its_prompts_newest_first_then_the_whole_run() {
    let f = fx(false, false);
    baseline(&f);
    let r = begin_as(&f, "claude");
    tick();
    let p1 = claude(&f, "s", "FIXTURE one", Micros::now().0);
    tick();
    let p2 = claude(&f, "s", "FIXTURE two", Micros::now().0);
    tick();
    write(&f, "made_by_the_run.txt", "FIXTURE\n");
    write(&f, "a.rs", "fn changed_by_the_run() {}\n");
    let ended = end(&f, &r.run_id);
    assert_eq!(ended.changed_paths, 2);
    // A prompt after the run is not part of it.
    claude(&f, "s", "FIXTURE later", Micros::now().0 + 600_000_000);

    let v = view(&f, &r.run_id);
    assert_eq!(v.session.kind, "run");
    assert_eq!(v.session.id, r.run_id);
    let ids: Vec<String> = v.prompts.iter().map(|p| p.id.clone()).collect();
    assert_eq!(ids, [p2.to_string(), p1.to_string(), r.run_id.clone()]);
    let whole = v.prompts.last().unwrap();
    assert_eq!(whole.title, "FIXTURE label");
    assert!(!whole.before_approximate);
    assert!(whole.source_ref.is_none());
    assert!(whole.before_snapshot.is_some());
    assert_eq!(whole.files, ["a.rs", "made_by_the_run.txt"]);
    assert_eq!(whole.files_total, 2);
    assert!(whole.ended_at.is_some());
    // Every prompt row says which run it is in.
    assert!(
        v.prompts[..2]
            .iter()
            .all(|p| p.in_run.as_deref() == Some(r.run_id.as_str()))
    );

    // `from` a prompt: that prompt and the newer ones, not the run row.
    let from = f
        .engine
        .session_prompts(
            Some(&root_str(&f)),
            &r.run_id,
            None,
            None,
            Some(&p2.to_string()),
        )
        .unwrap();
    assert_eq!(from.prompts.len(), 1);
    // `from` the run: everything.
    let all = f
        .engine
        .session_prompts(Some(&root_str(&f)), &r.run_id, None, None, Some(&r.run_id))
        .unwrap();
    assert_eq!(all.prompts.len(), 3);
    // A limit cuts prompts, never the run row.
    let one = f
        .engine
        .session_prompts(Some(&root_str(&f)), &r.run_id, Some(1), None, None)
        .unwrap();
    assert!(one.truncated);
    assert_eq!(one.prompts.len(), 2);
    assert_eq!(one.prompts.last().unwrap().id, r.run_id);
}

#[test]
fn a_run_with_no_conversation_has_only_the_whole_run_row() {
    let f = fx(false, false);
    baseline(&f);
    let r = begin_as(&f, "aider");
    write(&f, "a.rs", "fn by_the_script() {}\n");
    end(&f, &r.run_id);
    let v = view(&f, &r.run_id);
    assert_eq!(v.prompts.len(), 1);
    assert_eq!(v.prompts[0].id, r.run_id);
    assert_eq!(v.prompts[0].files, ["a.rs"]);
    assert!(!v.truncated);
}

#[test]
fn a_run_id_of_another_repository_is_not_a_session_here() {
    let f = fx(false, false);
    // A ULID that is no run and no session id.
    let e = err(f.engine.session_prompts(
        Some(&root_str(&f)),
        &IntentId::new().to_string(),
        None,
        None,
        None,
    ));
    assert_eq!(e.kind, ErrorKind::NotFound);
}

// ---- reading changes nothing, and reconciles a dead run ----------------------------------------

#[test]
fn listing_is_read_only() {
    let f = fx(false, false);
    baseline(&f);
    let p = claude(&f, "s", "FIXTURE", T0);
    touched(&f, p, &[("a.rs", "fs_write")]);
    let r = begin_as(&f, "claude");
    end(&f, &r.run_id);
    let before = (
        snapshot_rows(&f.engine),
        count(&f.engine, "SELECT COUNT(*) FROM journal"),
        count(&f.engine, "SELECT COUNT(*) FROM burst"),
        count(&f.engine, "SELECT COUNT(*) FROM intent"),
        count(&f.engine, "SELECT COUNT(*) FROM restore"),
        count(&f.engine, "SELECT COUNT(*) FROM sync_outbox"),
    );
    let tree = std::fs::read_to_string(f.root.join("a.rs")).unwrap();
    list(&f, None);
    view(&f, "s");
    view(&f, &r.run_id);
    let after = (
        snapshot_rows(&f.engine),
        count(&f.engine, "SELECT COUNT(*) FROM journal"),
        count(&f.engine, "SELECT COUNT(*) FROM burst"),
        count(&f.engine, "SELECT COUNT(*) FROM intent"),
        count(&f.engine, "SELECT COUNT(*) FROM restore"),
        count(&f.engine, "SELECT COUNT(*) FROM sync_outbox"),
    );
    assert_eq!(
        before, after,
        "no snapshot, journal, burst, intent, restore or outbox row"
    );
    assert_eq!(std::fs::read_to_string(f.root.join("a.rs")).unwrap(), tree);
}

#[test]
fn a_killed_runs_session_is_reconciled_on_read() {
    let f = fx(false, false);
    baseline(&f);
    let _stale = test_stale::install(f.w.repo_id, Micros(50_000));
    let r = begin_as(&f, "claude");
    f.engine.run_heartbeat(&r.run_id).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(120));
    // Nothing reconciled it yet.
    assert_eq!(
        count(
            &f.engine,
            &format!(
                "SELECT COUNT(*) FROM run WHERE intent_id = '{}' AND state = 'running'",
                r.run_id
            )
        ),
        1
    );
    let v = view(&f, &r.run_id);
    assert_eq!(v.session.kind, "run");
    // The session read abandoned it, as D4.8 requires of every reader.
    assert_eq!(
        count(
            &f.engine,
            &format!(
                "SELECT COUNT(*) FROM run WHERE intent_id = '{}' AND state = 'abandoned'",
                r.run_id
            )
        ),
        1
    );
    assert_eq!(
        count(
            &f.engine,
            &format!(
                "SELECT COUNT(*) FROM intent WHERE id = '{}' AND status = 'abandoned'",
                r.run_id
            )
        ),
        1
    );
}

#[test]
fn a_killed_run_is_reconciled_by_reading_the_prompts_of_a_session_it_contains() {
    // The prompt read of an ordinary Claude Code session reconciles too, and does it on its own:
    // nothing else on that path (no `run_scope`) would abandon the run.
    let f = fx(false, false);
    baseline(&f);
    let _stale = test_stale::install(f.w.repo_id, Micros(50_000));
    let r = begin_as(&f, "claude");
    tick();
    claude(&f, "s", "FIXTURE inside a run that dies", Micros::now().0);
    tick();
    f.engine.run_heartbeat(&r.run_id).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(120));
    let v = view(&f, "s");
    assert_eq!(v.prompts[0].in_run.as_deref(), Some(r.run_id.as_str()));
    assert_eq!(
        count(
            &f.engine,
            &format!(
                "SELECT COUNT(*) FROM run WHERE intent_id = '{}' AND state = 'abandoned'",
                r.run_id
            )
        ),
        1
    );
}

#[test]
fn a_killed_run_is_reconciled_by_the_session_list_too() {
    let f = fx(false, false);
    baseline(&f);
    let _stale = test_stale::install(f.w.repo_id, Micros(50_000));
    let r = begin_as(&f, "claude");
    std::thread::sleep(std::time::Duration::from_millis(120));
    let listed = list(&f, None);
    assert!(listed.iter().any(|s| s.id == r.run_id));
    assert_eq!(
        count(
            &f.engine,
            &format!(
                "SELECT COUNT(*) FROM run WHERE intent_id = '{}' AND state = 'abandoned'",
                r.run_id
            )
        ),
        1
    );
}

#[test]
fn the_session_calls_are_reachable_through_dispatch() {
    use engram_rpc::{Call, Response};
    let f = fx(false, false);
    claude(&f, "s", "FIXTURE", T0);
    match f.engine.dispatch(Call::SessionList {
        path: Some(root_str(&f)),
        limit: None,
    }) {
        Ok(Response::Sessions(v)) => assert_eq!(v[0].id, "s"),
        other => panic!("{other:?}"),
    }
    match f.engine.dispatch(Call::SessionPrompts {
        path: Some(root_str(&f)),
        session: "s".to_owned(),
        limit: Some(5),
        files_cap: Some(10),
        from: None,
    }) {
        Ok(Response::SessionView(v)) => assert_eq!(v.prompts.len(), 1),
        other => panic!("{other:?}"),
    }
}
