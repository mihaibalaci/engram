//! Engine-level tests of the run lifecycle and of `run_scope` with its wiring into restore, blast
//! radius, `show` and `list`. Real git repositories in temp directories; no watch thread, so every
//! write is driven by hand and "no watcher event" is literally true.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use engram_core::{IntentId, Micros};
use engram_rpc::{ErrorKind, RedactedArgs, RpcError, RunEnded, RunExit, RunStarted};

use super::lifecycle::test_stale;
use super::tests::{Fx, baseline, changed, count, fx, root_str, snapshot_rows, write};
use super::{RunBeginArgs, scan_hook};

// ---- helpers ---------------------------------------------------------------------------------

fn begin_as(f: &Fx, label: &str, agent: &str) -> RunStarted {
    f.engine
        .run_begin(RunBeginArgs {
            path: Some(root_str(f)),
            cwd: root_str(f),
            label: label.to_owned(),
            agent: agent.to_owned(),
            argv0: "sh".to_owned(),
            argc: 3,
            args: None,
            pid: 4242,
        })
        .unwrap()
}

fn begin(f: &Fx) -> RunStarted {
    begin_as(f, "tests", "sh")
}

fn end_with(f: &Fx, run: &str, exit: RunExit) -> RunEnded {
    f.engine.run_end(run, Micros::now().0, exit).unwrap()
}

fn end(f: &Fx, run: &str) -> RunEnded {
    end_with(f, run, RunExit::Exited { code: 0 })
}

fn plan(
    f: &Fx,
    id: &str,
    before: bool,
    paths: &[&str],
) -> Result<engram_rpc::PlanResult, RpcError> {
    let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
    f.engine
        .restore_plan(Some(&root_str(f)), id, before, &paths)
}

fn apply(
    f: &Fx,
    id: &str,
    before: bool,
    paths: &[&str],
) -> Result<engram_rpc::RestoreResult, RpcError> {
    let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
    f.engine.restore_apply(
        Some(&root_str(f)),
        id,
        before,
        &paths,
        false,
        engram_core::RestoreRequester::Cli,
    )
}

fn read(f: &Fx, rel: &str) -> Option<String> {
    std::fs::read_to_string(f.root.join(rel)).ok()
}

fn run_id(s: &str) -> IntentId {
    s.parse().unwrap()
}

fn sql(f: &Fx, statement: &str) {
    f.engine
        .with_store(|s| {
            s.conn()
                .execute_batch(statement)
                .map_err(crate::engine::internal)
        })
        .unwrap();
}

fn text(f: &Fx, query: &str) -> String {
    f.engine
        .with_store(|s| {
            s.conn()
                .query_row(query, [], |r| r.get::<_, String>(0))
                .map_err(crate::engine::internal)
        })
        .unwrap()
}

/// Let `ms` pass so two runs' clock reads differ.
fn tick() {
    std::thread::sleep(std::time::Duration::from_millis(5));
}

// ---- reconciliation on read -------------------------------------------------------------------

/// A burst snapshot as the watcher would take it after the given files were written.
fn burst(f: &Fx, files: &[&str]) -> engram_git::Snapshot {
    f.engine
        .capture(
            &f.w,
            engram_core::SnapshotKind::Burst,
            None,
            None,
            Some(&changed(files)),
        )
        .unwrap()
}

/// A run begun through the engine whose supervisor stopped reporting (the engine-level stand-in for
/// `kill -9`; the real one is in the CLI tests). The watcher took a burst snapshot of the run's
/// writes, the supervisor sent one last heartbeat after it, and then silence. With nothing else
/// happening in the repository, a restore plan of that run must reconcile it on read and answer
/// with the approximate-end plan, not refuse because the run "is still running".
#[test]
fn a_killed_runs_restore_reconciles_on_read() {
    let f = fx(false, false);
    baseline(&f);
    let _stale = test_stale::install(f.w.repo_id, Micros(50_000));
    let run = begin(&f);
    write(&f, "made_by_the_run.txt", "created by the run\n");
    write(&f, "a.rs", "fn changed_by_the_run() {}\n");
    burst(&f, &["made_by_the_run.txt", "a.rs"]);
    f.engine.run_heartbeat(&run.run_id).unwrap();
    // The supervisor is gone. Nobody calls `reconcile_stale_runs`, `run_begin` or `run_end`.
    std::thread::sleep(std::time::Duration::from_millis(120));

    let plan = plan(&f, &run.run_id, true, &[])
        .expect("a stale run is reconciled on read, not refused as still running");
    let mut paths = plan.paths.clone();
    paths.sort();
    assert_eq!(paths, ["a.rs", "made_by_the_run.txt"]);
    assert!(
        plan.notes.iter().any(|n| n.contains("ended abnormally")),
        "the plan says the end is approximate: {:?}",
        plan.notes
    );
    assert_eq!(
        text(
            &f,
            &format!("SELECT state FROM run WHERE intent_id = '{}'", run.run_id)
        ),
        "abandoned"
    );
}

// ---- more helpers -----------------------------------------------------------------------------

fn begin_args(f: &Fx) -> RunBeginArgs {
    RunBeginArgs {
        path: Some(root_str(f)),
        cwd: root_str(f),
        label: "tests".to_owned(),
        agent: "sh".to_owned(),
        argv0: "sh".to_owned(),
        argc: 3,
        args: None,
        pid: 4242,
    }
}

fn scope(f: &Fx, run: &str) -> super::scope::RunScope {
    f.engine.run_scope(&f.w, run_id(run)).unwrap()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn err_of<T: std::fmt::Debug>(r: Result<T, RpcError>) -> RpcError {
    r.expect_err("expected an error")
}

/// Insert a burst and one `file_change` row for it, as the watcher would have written them.
fn burst_row(
    f: &Fx,
    attribution: &str,
    intent: Option<&str>,
    opened_at: i64,
    path: &str,
    origin: &str,
) {
    let id = engram_core::BurstId::new();
    let intent_sql = intent.map_or("NULL".to_owned(), |i| format!("'{i}'"));
    sql(
        f,
        &format!(
            "INSERT INTO burst(id, repo_id, intent_id, attribution, opened_at, closed_at)
                  VALUES ('{id}', '{repo}', {intent_sql}, '{attribution}', {opened_at}, {opened_at});
             INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, origin)
                  VALUES ('{id}', '{path}', '{repo}', {opened_at}, 'modify', '{origin}');",
            repo = f.w.repo_id
        ),
    );
}

/// An intent row of another source (an MCP declaration or an adapter prompt).
fn intent_row(f: &Fx, id: IntentId, source: &str, adapter: Option<&str>, started_at: i64) {
    let adapter_sql = adapter.map_or("NULL".to_owned(), |a| format!("'{a}'"));
    sql(
        f,
        &format!(
            "INSERT INTO intent(id, repo_id, title, source, adapter, status, confidence, started_at, updated_at)
                  VALUES ('{id}', '{repo}', 'FIXTURE prompt', '{source}', {adapter_sql}, 'closed', 50, {started_at}, {started_at});",
            repo = f.w.repo_id
        ),
    );
}

fn run_row_text(f: &Fx, run: &str, column: &str) -> String {
    text(
        f,
        &format!(
            "SELECT COALESCE(CAST({column} AS TEXT), 'NULL') FROM run WHERE intent_id = '{run}'"
        ),
    )
}

fn intent_text(f: &Fx, run: &str, column: &str) -> String {
    text(
        f,
        &format!("SELECT COALESCE(CAST({column} AS TEXT), 'NULL') FROM intent WHERE id = '{run}'"),
    )
}

fn git(f: &Fx, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(&f.root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", &f.root)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

// ---- begin ------------------------------------------------------------------------------------

#[test]
fn run_begin_records_the_start_snapshot_the_intent_and_the_run() {
    let f = fx(false, false);
    let before = snapshot_rows(&f.engine);
    let r = begin_as(&f, "my label", "Aider");
    assert_eq!(
        snapshot_rows(&f.engine),
        before + 1,
        "exactly the start snapshot"
    );
    assert!(!r.attached_now);
    assert_eq!(r.repo_root, f.root.display().to_string());

    let id = &r.run_id;
    assert_eq!(intent_text(&f, id, "source"), "manual");
    assert_eq!(intent_text(&f, id, "adapter"), "run");
    assert_eq!(intent_text(&f, id, "source_ref"), *id);
    assert_eq!(intent_text(&f, id, "confidence"), "50");
    assert_eq!(intent_text(&f, id, "body"), "NULL");
    assert_eq!(intent_text(&f, id, "status"), "open");
    assert_eq!(intent_text(&f, id, "title"), "my label");
    assert_eq!(intent_text(&f, id, "agent"), "Aider");
    assert_eq!(intent_text(&f, id, "actor_pid"), "4242");
    assert_eq!(intent_text(&f, id, "before_snapshot_id"), r.before_snapshot);
    assert_eq!(run_row_text(&f, id, "state"), "running");
    assert_eq!(run_row_text(&f, id, "argc"), "3");
    assert_eq!(run_row_text(&f, id, "argv0"), "sh");
    assert_eq!(run_row_text(&f, id, "cwd_rel"), "");
    assert_eq!(run_row_text(&f, id, "agent_family"), "NULL");
    assert_eq!(run_row_text(&f, id, "args_json"), "NULL");
    assert_eq!(run_row_text(&f, id, "end_snapshot_id"), "NULL");
    assert_eq!(
        text(
            &f,
            &format!(
                "SELECT kind || '|' || note FROM snapshot WHERE id = '{}'",
                r.before_snapshot
            )
        ),
        "pre_intent|engram run: start"
    );
    // The overlap window opens before the start scan; the child starts after it.
    assert_eq!(
        count(
            &f.engine,
            &format!("SELECT window_start <= started_at FROM run WHERE intent_id = '{id}'")
        ),
        1
    );
    // The journal row carries a fixed payload: no label, agent or argument.
    assert_eq!(
        text(
            &f,
            &format!(
                "SELECT payload_json FROM journal WHERE subject_id = '{id}' AND op = 'intent_begin'"
            )
        ),
        format!(r#"{{"run":true,"run_id":"{id}"}}"#)
    );
    // The one-slot open intent is never touched (G6).
    assert!(f.w.open_intent().is_none());
}

#[test]
fn run_begin_in_a_subdirectory_records_the_relative_working_directory() {
    let f = fx(false, false);
    std::fs::create_dir_all(f.root.join("sub/deeper")).unwrap();
    let mut args = begin_args(&f);
    args.cwd = f.root.join("sub/deeper").display().to_string();
    let r = f.engine.run_begin(args).unwrap();
    assert_eq!(run_row_text(&f, &r.run_id, "cwd_rel"), "sub/deeper");

    let mut args = begin_args(&f);
    args.cwd = "/definitely/not/inside/the/repo".to_owned();
    args.path = Some(root_str(&f));
    let r = f.engine.run_begin(args).unwrap();
    assert_eq!(run_row_text(&f, &r.run_id, "cwd_rel"), "NULL");
}

#[test]
fn run_begin_validates_its_input_before_any_scan() {
    let f = fx(false, false);
    let before = snapshot_rows(&f.engine);
    let reject = |mutate: &dyn Fn(&mut RunBeginArgs)| {
        let mut a = begin_args(&f);
        mutate(&mut a);
        let e = err_of(f.engine.run_begin(a));
        assert_eq!(e.kind, ErrorKind::InvalidArgument, "{}", e.message);
    };
    reject(&|a| a.argc = 0);
    reject(&|a| a.argc = 1_000_001);
    reject(&|a| a.agent = String::new());
    reject(&|a| a.agent = "\u{7}\n".to_owned());
    reject(&|a| a.agent = "x".repeat(65));
    assert_eq!(
        snapshot_rows(&f.engine),
        before,
        "no scan for a rejected request"
    );
    assert_eq!(count(&f.engine, "SELECT COUNT(*) FROM run"), 0);
    assert_eq!(count(&f.engine, "SELECT COUNT(*) FROM intent"), 0);

    // An agent of exactly 64 characters is fine.
    let mut a = begin_args(&f);
    a.agent = "x".repeat(64);
    f.engine.run_begin(a).unwrap();
}

#[test]
fn run_begin_truncates_and_cleans_the_label_and_argv0() {
    let f = fx(false, false);
    let mut a = begin_args(&f);
    a.label = format!("{}\u{7}\n{}", "l".repeat(150), "m".repeat(150));
    a.argv0 = "a".repeat(400);
    a.agent = "se\u{1b}ll".to_owned();
    let r = f.engine.run_begin(a).unwrap();
    let title = intent_text(&f, &r.run_id, "title");
    assert_eq!(title.chars().count(), 200, "cut at 200 characters");
    assert!(title.chars().all(|c| !c.is_control()));
    assert_eq!(run_row_text(&f, &r.run_id, "argv0").chars().count(), 256);
    assert_eq!(
        intent_text(&f, &r.run_id, "agent"),
        "sell",
        "control characters are dropped"
    );

    // An empty label falls back to the command name.
    let mut a = begin_args(&f);
    a.label = " \t ".to_owned();
    a.argv0 = "/usr/local/bin/aider".to_owned();
    let r = f.engine.run_begin(a).unwrap();
    assert_eq!(intent_text(&f, &r.run_id, "title"), "aider");
}

#[test]
fn the_label_agent_argv0_and_arguments_are_redacted_and_leak_nowhere() {
    let f = fx(false, false);
    let mut a = begin_args(&f);
    a.label = "ghp_LABELCANARY0123456789abcdef".to_owned();
    a.agent = "claude-ghp_AGENTCANARY0123456789".to_owned();
    a.argv0 = "tool-sk-ant-ARGVCANARY1234567890".to_owned();
    a.args = Some(RedactedArgs::new(vec![
        "--flag".to_owned(),
        "sk-ant-ARGSCANARY1234567890".to_owned(),
    ]));
    let r = f.engine.run_begin(a).unwrap();
    end(&f, &r.run_id);

    let everything = text(
        &f,
        &format!(
            "SELECT title || '|' || agent FROM intent WHERE id = '{id}'",
            id = r.run_id
        ),
    );
    assert!(everything.contains("[REDACTED"), "{everything}");
    assert!(!everything.contains("CANARY"), "{everything}");
    assert!(!run_row_text(&f, &r.run_id, "argv0").contains("CANARY"));
    assert!(run_row_text(&f, &r.run_id, "argv0").contains("[REDACTED"));
    let args = f.engine.run_args(&r.run_id).unwrap();
    assert_eq!(args.len(), 2);
    assert!(!args.join(" ").contains("CANARY"), "{args:?}");
    // Nothing a canary could be in: journal payloads, snapshot rows, the whole run table.
    for query in [
        "SELECT COALESCE(group_concat(payload_json), '') FROM journal",
        "SELECT COALESCE(group_concat(COALESCE(note, '')), '') FROM snapshot",
        "SELECT COALESCE(group_concat(title || COALESCE(body, '') || COALESCE(agent, '')), '') FROM intent",
        "SELECT COALESCE(group_concat(argv0 || COALESCE(args_json, '') || COALESCE(cwd_rel, '')), '') FROM run",
    ] {
        assert!(!text(&f, query).contains("CANARY"), "{query}");
    }
}

#[test]
fn recorded_arguments_are_capped_and_marked() {
    let f = fx(false, false);
    let mut a = begin_args(&f);
    a.argc = 71;
    a.args = Some(RedactedArgs::new(
        (0..70).map(|i| format!("arg{i}")).collect(),
    ));
    let r = f.engine.run_begin(a).unwrap();
    let args = f.engine.run_args(&r.run_id).unwrap();
    assert_eq!(args.len(), 65, "64 arguments and the marker");
    assert_eq!(args[64], "…(6 more)");

    let mut a = begin_args(&f);
    a.args = Some(RedactedArgs::new(vec!["z".repeat(300), "y".repeat(10)]));
    let r = f.engine.run_begin(a).unwrap();
    let args = f.engine.run_args(&r.run_id).unwrap();
    assert_eq!(args[0].chars().count(), 256, "each argument is cut at 256");

    let r = begin(&f);
    assert!(
        f.engine.run_args(&r.run_id).unwrap().is_empty(),
        "none unless --record-args"
    );
    assert_eq!(
        err_of(f.engine.run_args(&IntentId::new().to_string())).kind,
        ErrorKind::NotFound
    );
}

#[test]
fn the_33rd_open_run_is_refused_before_any_scan() {
    let f = fx(false, false);
    for _ in 0..32 {
        begin(&f);
    }
    let before = snapshot_rows(&f.engine);
    let e = err_of(f.engine.run_begin(begin_args(&f)));
    assert_eq!(e.kind, ErrorKind::Refused);
    assert!(
        e.message.contains("32 runs are already open"),
        "{}",
        e.message
    );
    assert_eq!(
        snapshot_rows(&f.engine),
        before,
        "the refusal costs no scan"
    );
    assert_eq!(count(&f.engine, "SELECT COUNT(*) FROM run"), 32);
}

// ---- heartbeat, end, idempotence --------------------------------------------------------------

#[test]
fn heartbeats_touch_a_running_run_and_ignore_a_finished_one() {
    let f = fx(false, false);
    let r = begin(&f);
    let seen = |f: &Fx| {
        count(
            &f.engine,
            &format!(
                "SELECT last_seen_at FROM run WHERE intent_id = '{}'",
                r.run_id
            ),
        )
    };
    let first = seen(&f);
    tick();
    f.engine.run_heartbeat(&r.run_id).unwrap();
    assert!(seen(&f) > first);
    end(&f, &r.run_id);
    let closed = seen(&f);
    tick();
    f.engine.run_heartbeat(&r.run_id).unwrap();
    assert_eq!(seen(&f), closed, "a closed run's heartbeat is ignored");
    assert_eq!(
        err_of(f.engine.run_heartbeat(&IntentId::new().to_string())).kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        err_of(f.engine.run_heartbeat("nope")).kind,
        ErrorKind::InvalidArgument
    );
}

#[test]
fn run_end_closes_the_run_and_summarises_what_it_changed() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "x.txt", "new file\n");
    let e = end_with(&f, &r.run_id, RunExit::Exited { code: 3 });
    assert_eq!(e.state, "exited");
    assert_eq!(e.changed_paths, 1);
    assert_eq!(e.auto_paths, 1);
    assert_eq!(e.contested_paths, 0);
    assert!(e.overlap_pending.is_empty() && e.end_error.is_none() && e.diff_error.is_none());
    let snap = e.end_snapshot.clone().unwrap();
    assert_eq!(
        text(
            &f,
            &format!("SELECT kind || '|' || note FROM snapshot WHERE id = '{snap}'")
        ),
        "checkpoint|engram run: end"
    );
    let id = &r.run_id;
    assert_eq!(run_row_text(&f, id, "state"), "exited");
    assert_eq!(run_row_text(&f, id, "exit_code"), "3");
    assert_eq!(run_row_text(&f, id, "exit_signal"), "NULL");
    assert_eq!(run_row_text(&f, id, "end_snapshot_id"), snap);
    assert_eq!(run_row_text(&f, id, "end_exact"), "1");
    assert_eq!(run_row_text(&f, id, "changed_paths"), "1");
    assert_eq!(intent_text(&f, id, "status"), "closed");
    assert_eq!(intent_text(&f, id, "outcome"), "failure");
    assert_eq!(
        count(
            &f.engine,
            &format!(
                "SELECT ended_at <= window_end AND window_start <= started_at AND started_at <= ended_at
                   FROM run WHERE intent_id = '{id}'"
            )
        ),
        1
    );
    let payload: serde_json::Value = serde_json::from_str(&text(
        &f,
        &format!(
            "SELECT payload_json FROM journal WHERE subject_id = '{id}' AND op = 'intent_end'"
        ),
    ))
    .unwrap();
    assert_eq!(
        payload,
        serde_json::json!({"run": true, "state": "exited", "code": 3, "signal": null})
    );
}

#[test]
fn a_signalled_run_is_closed_with_an_unknown_outcome() {
    let f = fx(false, false);
    let r = begin(&f);
    let e = end_with(&f, &r.run_id, RunExit::Signaled { signal: 15 });
    assert_eq!(e.state, "signaled");
    assert!(
        e.end_snapshot.is_some(),
        "the end snapshot is taken for a killed child too"
    );
    assert_eq!(run_row_text(&f, &r.run_id, "exit_signal"), "15");
    assert_eq!(run_row_text(&f, &r.run_id, "exit_code"), "NULL");
    assert_eq!(intent_text(&f, &r.run_id, "outcome"), "unknown");
}

#[test]
fn run_end_rejects_impossible_exit_values() {
    let f = fx(false, false);
    let r = begin(&f);
    let now = Micros::now().0;
    for exit in [
        RunExit::Exited { code: 256 },
        RunExit::Exited { code: -1 },
        RunExit::Signaled { signal: 0 },
        RunExit::Signaled { signal: 65 },
    ] {
        let e = err_of(f.engine.run_end(&r.run_id, now, exit));
        assert_eq!(e.kind, ErrorKind::InvalidArgument, "{exit:?}");
    }
    assert_eq!(
        run_row_text(&f, &r.run_id, "state"),
        "running",
        "nothing changed"
    );
    assert_eq!(
        err_of(f.engine.run_end("nope", now, RunExit::NotStarted)).kind,
        ErrorKind::InvalidArgument
    );
    assert_eq!(
        err_of(
            f.engine
                .run_end(&IntentId::new().to_string(), now, RunExit::NotStarted)
        )
        .kind,
        ErrorKind::NotFound
    );
}

#[test]
fn run_end_is_idempotent_for_a_finished_run() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "x.txt", "x\n");
    let first = end(&f, &r.run_id);
    let snapshots = snapshot_rows(&f.engine);
    tick();
    let again = f
        .engine
        .run_end(&r.run_id, Micros::now().0, RunExit::Exited { code: 9 })
        .unwrap();
    assert_eq!(
        snapshot_rows(&f.engine),
        snapshots,
        "no second end snapshot"
    );
    assert_eq!(again.state, first.state);
    assert_eq!(again.end_snapshot, first.end_snapshot);
    assert_eq!(again.changed_paths, first.changed_paths);
    assert_eq!(
        run_row_text(&f, &r.run_id, "exit_code"),
        "0",
        "the retry's values are ignored"
    );
    assert_eq!(
        count(
            &f.engine,
            "SELECT COUNT(*) FROM journal WHERE op = 'intent_end'"
        ),
        1,
        "one journal row"
    );
}

#[test]
fn the_exit_time_is_clamped_into_the_runs_lifetime() {
    let f = fx(false, false);
    let late = begin(&f);
    let e = f
        .engine
        .run_end(&late.run_id, i64::MAX / 2, RunExit::Exited { code: 0 })
        .unwrap();
    assert_eq!(e.state, "exited");
    let now = Micros::now().0;
    let ended = count(
        &f.engine,
        &format!(
            "SELECT ended_at FROM run WHERE intent_id = '{}'",
            late.run_id
        ),
    );
    assert!(ended <= now, "a future exit time is clamped to now");

    let early = begin(&f);
    f.engine
        .run_end(&early.run_id, 1, RunExit::Exited { code: 0 })
        .unwrap();
    assert_eq!(
        run_row_text(&f, &early.run_id, "ended_at"),
        run_row_text(&f, &early.run_id, "started_at"),
        "an exit time before the start is clamped to the start"
    );
}

#[test]
fn a_run_that_never_started_takes_no_end_snapshot() {
    let f = fx(false, false);
    let r = begin(&f);
    let before = snapshot_rows(&f.engine);
    let e = end_with(&f, &r.run_id, RunExit::NotStarted);
    assert_eq!(e.state, "not_started");
    assert!(e.end_snapshot.is_none() && e.end_error.is_none());
    assert_eq!(snapshot_rows(&f.engine), before);
    assert_eq!(intent_text(&f, &r.run_id, "outcome"), "failure");
}

#[test]
fn restoring_a_not_started_run_says_no_file_changes() {
    let f = fx(false, false);
    let r = begin(&f);
    end_with(&f, &r.run_id, RunExit::NotStarted);
    let e = err_of(plan(&f, &r.run_id, true, &[]));
    assert_eq!(e.kind, ErrorKind::Refused);
    assert!(
        e.message.contains("recorded no file changes"),
        "{}",
        e.message
    );
}

#[test]
fn restoring_a_running_run_is_refused_with_the_still_running_text() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "x.txt", "x\n");
    let e = err_of(plan(&f, &r.run_id, true, &[]));
    assert_eq!(e.kind, ErrorKind::Refused);
    assert!(e.message.contains("is still running"), "{}", e.message);
    let e = err_of(apply(&f, &r.run_id, true, &[]));
    assert!(e.message.contains("is still running"), "{}", e.message);
    assert_eq!(
        read(&f, "x.txt").as_deref(),
        Some("x\n"),
        "nothing was touched"
    );
}

#[test]
fn an_abandoned_run_that_finally_reports_becomes_exited() {
    let f = fx(false, false);
    let _stale = test_stale::install(f.w.repo_id, Micros(1_000));
    let r = begin(&f);
    tick();
    assert_eq!(f.engine.reconcile_stale_runs(Some(f.w.repo_id)).unwrap(), 1);
    assert_eq!(run_row_text(&f, &r.run_id, "state"), "abandoned");
    assert_eq!(run_row_text(&f, &r.run_id, "end_exact"), "0");
    assert_eq!(intent_text(&f, &r.run_id, "status"), "abandoned");
    assert_eq!(intent_text(&f, &r.run_id, "outcome"), "unknown");
    // Idempotent.
    assert_eq!(f.engine.reconcile_stale_runs(Some(f.w.repo_id)).unwrap(), 0);

    let e = end(&f, &r.run_id);
    assert_eq!(e.state, "exited");
    assert_eq!(run_row_text(&f, &r.run_id, "end_exact"), "1");
    assert_eq!(intent_text(&f, &r.run_id, "status"), "closed");
    assert_eq!(intent_text(&f, &r.run_id, "outcome"), "success");
    assert!(e.end_snapshot.is_some());
}

#[test]
fn a_run_end_survives_a_repository_that_is_no_longer_attached() {
    let f = fx(false, false);
    let r = begin(&f);
    // The user detached the repository mid-run.
    sql(
        &f,
        &format!(
            "UPDATE repo SET watch_state = 'detached' WHERE id = '{}'",
            f.w.repo_id
        ),
    );
    f.engine.repos.lock().unwrap().clear();
    let e = end(&f, &r.run_id);
    assert_eq!(e.state, "exited");
    assert!(e.end_snapshot.is_none());
    assert_eq!(e.end_error.as_deref(), Some("repository is not attached"));
    assert_eq!(
        run_row_text(&f, &r.run_id, "state"),
        "exited",
        "the run still closes"
    );
    assert_eq!(run_row_text(&f, &r.run_id, "end_snapshot_id"), "NULL");

    // A restore of it says why it cannot be scoped; it never guesses.
    f.engine
        .repos
        .lock()
        .unwrap()
        .insert(f.root.clone(), f.w.clone());
    let e = err_of(plan(&f, &r.run_id, true, &[]));
    assert_eq!(e.kind, ErrorKind::Refused);
    assert!(
        e.message.contains("ended without an 'after' snapshot"),
        "{}",
        e.message
    );
}

#[test]
fn intent_end_refuses_a_run_id() {
    let f = fx(false, false);
    let r = begin(&f);
    let e = err_of(f.engine.intent_end(&r.run_id, "success"));
    assert_eq!(e.kind, ErrorKind::Refused);
    assert_eq!(e.message, "a run is closed by its supervisor");
    assert_eq!(run_row_text(&f, &r.run_id, "state"), "running");
    assert_eq!(intent_text(&f, &r.run_id, "status"), "open");
}

#[test]
fn run_end_retry_waits_for_the_first_call() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "x.txt", "x\n");
    let hold = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(AtomicBool::new(false));
    let _hook = {
        let (hold, entered) = (hold.clone(), entered.clone());
        scan_hook::install(f.w.repo_id, move |ev| {
            if matches!(ev, scan_hook::Event::Attempt) {
                entered.store(true, Ordering::SeqCst);
                while hold.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        })
    };
    let snapshots = snapshot_rows(&f.engine);
    let spawn_end = |engine: Arc<crate::engine::Engine>, id: String| {
        let (tx, rx) = std::sync::mpsc::channel();
        let h = std::thread::spawn(move || {
            let r = engine.run_end(&id, Micros::now().0, RunExit::Exited { code: 0 });
            let _ = tx.send(r);
        });
        (h, rx)
    };
    let (h1, rx1) = spawn_end(f.engine.clone(), r.run_id.clone());
    while !entered.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let (h2, rx2) = spawn_end(f.engine.clone(), r.run_id.clone());
    assert!(
        rx2.recv_timeout(Duration::from_millis(300)).is_err(),
        "the retry must wait for the first call, not take a second end snapshot"
    );
    hold.store(false, Ordering::SeqCst);
    let first = rx1.recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
    let second = rx2.recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
    h1.join().unwrap();
    h2.join().unwrap();
    assert_eq!(snapshot_rows(&f.engine), snapshots + 1, "one end snapshot");
    assert_eq!(second.end_snapshot, first.end_snapshot);
    assert_eq!(second.changed_paths, first.changed_paths);
    assert_eq!(second.state, first.state);
}

#[test]
fn window_start_precedes_the_start_scan_and_window_end_follows_the_end_scan() {
    let f = fx(false, false);
    let events: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
    let _hook = {
        let events = events.clone();
        scan_hook::install(f.w.repo_id, move |_| {
            events.lock().unwrap().push(Micros::now().0);
        })
    };
    let r = begin(&f);
    let start_events = std::mem::take(&mut *events.lock().unwrap());
    assert!(!start_events.is_empty(), "the hook saw the start scan");
    let window_start = count(
        &f.engine,
        &format!(
            "SELECT window_start FROM run WHERE intent_id = '{}'",
            r.run_id
        ),
    );
    let started_at = count(
        &f.engine,
        &format!(
            "SELECT started_at FROM run WHERE intent_id = '{}'",
            r.run_id
        ),
    );
    assert!(
        window_start <= *start_events.first().unwrap(),
        "window_start is read before the scan"
    );
    assert!(
        started_at >= *start_events.last().unwrap(),
        "started_at is stamped after the scan"
    );

    end(&f, &r.run_id);
    let end_events = std::mem::take(&mut *events.lock().unwrap());
    assert!(!end_events.is_empty(), "the hook saw the end scan");
    let window_end = count(
        &f.engine,
        &format!(
            "SELECT window_end FROM run WHERE intent_id = '{}'",
            r.run_id
        ),
    );
    assert!(
        window_end >= *end_events.last().unwrap(),
        "window_end is read after the end scan"
    );
}

#[test]
fn a_file_written_during_another_runs_start_scan_is_contested_for_both() {
    // Run B is open. Run A starts; its scan has walked the directory and is looking up the last
    // file when B's child writes `f.txt`, so A's start snapshot lacks it. B's child had already
    // exited (its exit time is B's start time), so by child lifetime the two runs never overlap.
    // By scan window they do, and `f.txt` is in both diffs.
    let f = fx(false, false);
    let b = begin(&f);
    let armed = Arc::new(AtomicBool::new(true));
    let root = f.root.clone();
    let _hook = {
        let armed = armed.clone();
        scan_hook::install(f.w.repo_id, move |ev| {
            if let scan_hook::Event::Get("a.rs") = ev
                && armed.swap(false, Ordering::SeqCst)
            {
                std::fs::write(root.join("f.txt"), "written during A's start scan\n").unwrap();
            }
        })
    };
    let a = begin(&f);
    assert!(
        !armed.load(Ordering::SeqCst),
        "the hook fired during A's start scan"
    );
    tick();
    f.engine
        .run_end(&b.run_id, b.started_at, RunExit::Exited { code: 0 })
        .unwrap();
    tick();
    end(&f, &a.run_id);

    for (run, other) in [(&a.run_id, &b.run_id), (&b.run_id, &a.run_id)] {
        let s = scope(&f, run);
        assert_eq!(
            s.changed
                .iter()
                .map(|c| c.path.as_str())
                .collect::<Vec<_>>(),
            ["f.txt"],
            "f.txt is in both diffs"
        );
        assert!(
            s.auto.is_empty(),
            "contested for both, so in neither automatic scope: {:?}",
            s.auto
        );
        assert_eq!(s.contested.len(), 1);
        assert_eq!(s.contested[0].path, "f.txt");
        assert!(
            s.contested[0].reason.contains(other.as_str()),
            "the reason names the other run: {}",
            s.contested[0].reason
        );
    }
}

// ---- scope and the wiring into restore --------------------------------------------------------

#[test]
fn a_single_run_restores_exactly_what_it_changed_and_undo_puts_it_back() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "a.rs", "fn the_run_changed_this() {}\n");
    write(&f, "created_by_the_run.txt", "new\n");
    let e = end(&f, &r.run_id);
    assert_eq!(
        (e.changed_paths, e.auto_paths, e.contested_paths),
        (2, 2, 0)
    );
    // Work done after the run, and a file that exists only after it.
    write(&f, "unrelated.txt", "mine, written after the run\n");

    let p = plan(&f, &r.run_id, true, &[]).unwrap();
    assert_eq!(sorted(p.paths.clone()), ["a.rs", "created_by_the_run.txt"]);
    assert!(p.contested.is_empty());
    assert_eq!(
        p.target_snapshot, r.before_snapshot,
        "--before resolves the start snapshot"
    );

    let done = apply(&f, &r.run_id, true, &[]).unwrap();
    assert!(
        !done.pre_restore_snapshot.is_empty(),
        "a run restore is undoable"
    );
    assert_eq!(read(&f, "a.rs").as_deref(), Some("fn main() {}\n"));
    assert_eq!(read(&f, "created_by_the_run.txt"), None);
    assert_eq!(
        read(&f, "unrelated.txt").as_deref(),
        Some("mine, written after the run\n")
    );
    assert_eq!(
        count(
            &f.engine,
            "SELECT COUNT(*) FROM restore WHERE pre_restore_snapshot_id IS NULL OR pre_restore_snapshot_id = ''"
        ),
        0
    );

    f.engine.undo(Some(&root_str(&f))).unwrap();
    assert_eq!(
        read(&f, "a.rs").as_deref(),
        Some("fn the_run_changed_this() {}\n")
    );
    assert_eq!(read(&f, "created_by_the_run.txt").as_deref(), Some("new\n"));
    assert_eq!(
        read(&f, "unrelated.txt").as_deref(),
        Some("mine, written after the run\n")
    );
}

#[test]
fn a_run_that_changed_nothing_is_refused_and_nothing_is_deleted() {
    let f = fx(false, false);
    let r = begin(&f);
    end(&f, &r.run_id);
    write(&f, "later.txt", "keep me\n");
    let e = err_of(apply(&f, &r.run_id, true, &[]));
    assert_eq!(e.kind, ErrorKind::Refused);
    assert!(
        e.message.contains("recorded no file changes"),
        "{}",
        e.message
    );
    assert_eq!(read(&f, "later.txt").as_deref(), Some("keep me\n"));
}

#[test]
fn restore_of_a_run_without_before_resolves_the_end_snapshot() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "x.txt", "x\n");
    let e = end(&f, &r.run_id);
    let after = plan(&f, &r.run_id, false, &[]).unwrap();
    assert_eq!(
        Some(after.target_snapshot),
        e.end_snapshot,
        "restore <run> is the state after the run"
    );
    let before = plan(&f, &r.run_id, true, &[]).unwrap();
    assert_eq!(before.target_snapshot, r.before_snapshot);
}

#[test]
fn sequential_runs_do_not_contest_each_other_even_on_the_same_file() {
    let f = fx(false, false);
    let a = begin(&f);
    write(&f, "f.txt", "A\n");
    end(&f, &a.run_id);
    tick();
    let b = begin(&f);
    write(&f, "f.txt", "B wrote more\n");
    end(&f, &b.run_id);
    for run in [&a.run_id, &b.run_id] {
        let s = scope(&f, run);
        assert_eq!(s.auto, ["f.txt"], "disjoint windows: single-owner");
        assert!(s.contested.is_empty() && s.pending.is_empty());
    }
}

/// The R-F1.12 scenario with the corrected expectation (design D2): A writes `a.txt` before B
/// exists; B starts; both then touch `b.txt` and `shared.txt`.
fn ab_scenario(f: &Fx) -> (RunStarted, RunStarted, RunEnded, RunEnded) {
    let a = begin(f);
    write(f, "a.txt", "A\n");
    tick();
    let b = begin(f);
    write(f, "b.txt", "B\n");
    write(f, "shared.txt", "A and B\n");
    tick();
    let ea = end(f, &a.run_id);
    write(f, "shared.txt", "A and B and more\n");
    tick();
    let eb = end(f, &b.run_id);
    (a, b, ea, eb)
}

#[test]
fn two_overlapping_runs_contest_what_they_both_changed_and_never_guess() {
    let f = fx(false, false);
    let (a, b, ea, eb) = ab_scenario(&f);

    // A ended while B was still running: its change set is exact, the contested set is not final.
    assert_eq!(ea.changed_paths, 3, "a.txt, b.txt, shared.txt");
    assert_eq!(ea.overlap_pending, std::slice::from_ref(&b.run_id));
    assert_eq!(
        (ea.auto_paths, ea.contested_paths),
        (0, 0),
        "contested numbers are omitted while pending"
    );
    // B ended last: everything is known.
    assert_eq!(eb.changed_paths, 2);
    assert!(eb.overlap_pending.is_empty());
    assert_eq!((eb.auto_paths, eb.contested_paths), (0, 2));

    let sa = scope(&f, &a.run_id);
    assert_eq!(sa.auto, ["a.txt"], "only A's own file");
    assert_eq!(
        sa.contested
            .iter()
            .map(|c| c.path.as_str())
            .collect::<Vec<_>>(),
        ["b.txt", "shared.txt"],
        "b.txt was written while both runs were alive, so it is contested for A too"
    );
    for c in &sa.contested {
        assert!(
            c.reason
                .contains(&format!("also changed during run {}", b.run_id)),
            "{}",
            c.reason
        );
    }
    let sb = scope(&f, &b.run_id);
    assert!(sb.auto.is_empty());
    assert_eq!(sb.contested.len(), 2);

    // The plan for A restores a.txt only and names the contested paths, never dropping them.
    let p = plan(&f, &a.run_id, true, &[]).unwrap();
    assert_eq!(p.paths, ["a.txt"]);
    assert_eq!(
        p.contested
            .iter()
            .map(|c| c.path.as_str())
            .collect::<Vec<_>>(),
        ["b.txt", "shared.txt"]
    );
    // B has nothing it can claim: refused, with both paths named.
    let e = err_of(plan(&f, &b.run_id, true, &[]));
    assert_eq!(e.kind, ErrorKind::Refused);
    assert!(
        e.message.contains("b.txt") && e.message.contains("shared.txt"),
        "{}",
        e.message
    );
    assert!(e.message.contains("--paths"), "{}", e.message);
    // The same on apply.
    assert_eq!(
        err_of(apply(&f, &b.run_id, true, &[])).kind,
        ErrorKind::Refused
    );
    // An explicit path includes a contested one.
    let p = plan(&f, &b.run_id, true, &["shared.txt"]).unwrap();
    assert_eq!(p.paths, ["shared.txt"]);
    assert!(
        p.contested.is_empty(),
        "explicit paths win, nothing is second-guessed"
    );
}

#[test]
fn restoring_a_run_that_overlaps_an_unfinished_one_is_refused_until_it_finishes() {
    let f = fx(false, false);
    let a = begin(&f);
    write(&f, "a.txt", "A\n");
    tick();
    let b = begin(&f);
    tick();
    end(&f, &a.run_id);
    let e = err_of(plan(&f, &a.run_id, true, &[]));
    assert_eq!(e.kind, ErrorKind::Refused);
    assert!(
        e.message.contains(&format!(
            "run {} overlaps this run and has not finished",
            b.run_id
        )),
        "{}",
        e.message
    );
    assert_eq!(
        err_of(apply(&f, &a.run_id, true, &[])).kind,
        ErrorKind::Refused
    );
    assert_eq!(read(&f, "a.txt").as_deref(), Some("A\n"));
    end(&f, &b.run_id);
    assert_eq!(plan(&f, &a.run_id, true, &[]).unwrap().paths, ["a.txt"]);
}

#[test]
fn a_neighbour_that_ended_without_an_after_snapshot_makes_the_restore_refuse() {
    let f = fx(false, false);
    let a = begin(&f);
    write(&f, "a.txt", "A\n");
    let b = begin(&f);
    // B's repository vanishes for its end: closed, but with no end snapshot, for good.
    sql(
        &f,
        &format!(
            "UPDATE repo SET watch_state = 'detached' WHERE id = '{}'",
            f.w.repo_id
        ),
    );
    f.engine.repos.lock().unwrap().clear();
    end(&f, &b.run_id);
    f.engine
        .repos
        .lock()
        .unwrap()
        .insert(f.root.clone(), f.w.clone());
    end(&f, &a.run_id);
    let e = err_of(plan(&f, &a.run_id, true, &[]));
    assert_eq!(e.kind, ErrorKind::Refused);
    assert!(
        e.message.contains(&format!(
            "run {} overlaps this run and ended without an 'after' snapshot",
            b.run_id
        )),
        "{}",
        e.message
    );
    assert_eq!(
        plan(&f, &a.run_id, true, &["a.txt"]).unwrap().paths,
        ["a.txt"],
        "--paths still works"
    );
}

#[test]
fn a_stale_neighbour_is_reconciled_by_run_scope() {
    let f = fx(false, false);
    baseline(&f);
    let _stale = test_stale::install(f.w.repo_id, Micros(400_000));
    let a = begin(&f);
    write(&f, "a.txt", "A\n");
    let b = begin(&f);
    // B's supervisor dies: no heartbeat, no end. A keeps going.
    std::thread::sleep(Duration::from_millis(600));
    f.engine.run_heartbeat(&a.run_id).unwrap();
    let ea = end(&f, &a.run_id);
    assert!(
        ea.overlap_pending.is_empty(),
        "the stale neighbour is abandoned, not pending: {:?}",
        ea.overlap_pending
    );
    assert_eq!(run_row_text(&f, &b.run_id, "state"), "abandoned");
    let s = scope(&f, &a.run_id);
    assert!(
        s.notes
            .iter()
            .any(|n| n.contains(&b.run_id) && n.contains("ended abnormally")),
        "{:?}",
        s.notes
    );
    assert!(s.auto.contains(&"a.txt".to_owned()));
}

#[test]
fn an_editor_save_inside_the_window_is_never_part_of_a_run_restore() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "a.rs", "fn the_agent() {}\n");
    write(&f, "notes.md", "the human typed this in an editor\n");
    let now = Micros::now().0;
    burst_row(&f, "none", None, now, "notes.md", "editor_save");
    end(&f, &r.run_id);
    let s = scope(&f, &r.run_id);
    assert_eq!(s.auto, ["a.rs"]);
    assert_eq!(s.editor_excluded, ["notes.md"]);
    assert!(
        s.contested.is_empty(),
        "editor-saved paths are listed apart, not as contested"
    );
    let p = plan(&f, &r.run_id, true, &[]).unwrap();
    assert_eq!(p.paths, ["a.rs"]);
    let done = apply(&f, &r.run_id, true, &[]).unwrap();
    assert!(!done.pre_restore_snapshot.is_empty());
    assert_eq!(
        read(&f, "notes.md").as_deref(),
        Some("the human typed this in an editor\n")
    );
}

#[test]
fn a_path_an_mcp_agent_declared_during_the_run_stays_the_declared_intents() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "a.rs", "fn the_run() {}\n");
    write(&f, "declared.txt", "the MCP agent wrote this\n");
    let mcp = IntentId::new();
    intent_row(&f, mcp, "mcp", None, Micros::now().0);
    burst_row(
        &f,
        "declared",
        Some(&mcp.to_string()),
        Micros::now().0,
        "declared.txt",
        "fs_write",
    );
    end(&f, &r.run_id);
    let s = scope(&f, &r.run_id);
    assert_eq!(s.auto, ["a.rs"]);
    assert_eq!(s.contested.len(), 1);
    assert_eq!(s.contested[0].path, "declared.txt");
    assert_eq!(
        s.contested[0].reason,
        format!("declared by MCP intent {mcp}")
    );
}

#[test]
fn a_restore_during_a_run_is_contested_for_it() {
    let f = fx(false, false);
    baseline(&f);
    write(&f, "other.txt", "old\n");
    let snap = burst(&f, &["other.txt"]);
    write(&f, "other.txt", "newer and longer content\n");
    burst(&f, &["other.txt"]);
    let r = begin(&f);
    // Mid-run, somebody restores `other.txt` from the earlier snapshot.
    let restored = apply(&f, &snap.id.to_string(), false, &["other.txt"]).unwrap();
    write(&f, "a.rs", "fn the_run() {}\n");
    end(&f, &r.run_id);
    let s = scope(&f, &r.run_id);
    assert_eq!(s.auto, ["a.rs"], "the run does not claim the restored file");
    assert_eq!(s.contested.len(), 1);
    assert_eq!(s.contested[0].path, "other.txt");
    assert!(
        s.contested[0]
            .reason
            .contains(&format!("restored by restore {}", restored.restore_id)),
        "{}",
        s.contested[0].reason
    );
    let p = plan(&f, &r.run_id, true, &[]).unwrap();
    assert!(
        p.contested
            .iter()
            .any(|c| c.path == "other.txt" && c.reason.contains(&restored.restore_id))
    );
}

#[test]
fn a_path_changed_again_after_the_run_is_noted_on_the_plan() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "f.txt", "the run\n");
    end(&f, &r.run_id);
    // The watcher recorded a later change to f.txt, well after the run (past the 3 s margin).
    burst_row(
        &f,
        "none",
        None,
        Micros::now().0 + 60_000_000,
        "f.txt",
        "fs_write",
    );
    let p = plan(&f, &r.run_id, true, &[]).unwrap();
    assert_eq!(p.paths, ["f.txt"]);
    assert!(
        p.notes
            .iter()
            .any(|n| n.starts_with("f.txt was changed again after this run")),
        "{:?}",
        p.notes
    );
    // A change inside the margin is the run's own late-closing burst, not a later change.
    let g = fx(false, false);
    let r = begin(&g);
    write(&g, "f.txt", "the run\n");
    end(&g, &r.run_id);
    burst_row(
        &g,
        "none",
        None,
        Micros::now().0 + 1_000_000,
        "f.txt",
        "fs_write",
    );
    assert!(plan(&g, &r.run_id, true, &[]).unwrap().notes.is_empty());
}

#[test]
fn a_moved_head_is_noted() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "a.rs", "fn committed_by_the_run() {}\n");
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "run commit"]);
    end(&f, &r.run_id);
    let s = scope(&f, &r.run_id);
    assert!(s.head_moved);
    assert!(
        s.notes
            .iter()
            .any(|n| n.starts_with("HEAD moved during this run")),
        "{:?}",
        s.notes
    );
}

#[test]
fn a_run_whose_snapshots_were_removed_is_refused() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "x.txt", "x\n");
    let e = end(&f, &r.run_id);
    // Retention removed the start snapshot.
    sql(
        &f,
        &format!("DELETE FROM snapshot WHERE id = '{}'", r.before_snapshot),
    );
    let refused = err_of(plan(&f, &e.run_id, false, &[]));
    assert_eq!(refused.kind, ErrorKind::Refused);
    assert!(
        refused.message.contains("its snapshots are gone"),
        "{}",
        refused.message
    );
    // `--before` resolves the missing snapshot itself and says so.
    assert_eq!(
        err_of(plan(&f, &e.run_id, true, &[])).kind,
        ErrorKind::NotFound
    );
    assert_eq!(read(&f, "x.txt").as_deref(), Some("x\n"));
}

#[test]
fn a_huge_run_is_not_scoped_automatically() {
    let f = fx(false, false);
    let r = begin(&f);
    write(&f, "one.txt", "1\n");
    write(&f, "two.txt", "2\n");
    end(&f, &r.run_id);
    let s = f
        .engine
        .run_scope_capped(&f.w, run_id(&r.run_id), 1)
        .unwrap();
    assert!(s.truncated);
    assert!(s.auto.is_empty());
    let e = super::run_restore_refusal(&r.run_id, &s).unwrap();
    assert_eq!(e.kind, ErrorKind::Refused);
    assert!(
        e.message.contains("too many to scope automatically"),
        "{}",
        e.message
    );
    // The real cap is far above this run.
    assert!(!scope(&f, &r.run_id).truncated);
}

#[test]
fn apply_scope_is_recomputed_and_stays_within_the_runs_diff() {
    let f = fx(false, false);
    let a = begin(&f);
    write(&f, "a.txt", "A\n");
    tick();
    let b = begin(&f);
    write(&f, "s.txt", "shared between A and B\n");
    tick();
    end(&f, &b.run_id);
    end(&f, &a.run_id);
    let diff: Vec<String> = scope(&f, &a.run_id)
        .changed
        .iter()
        .map(|c| c.path.clone())
        .collect();
    assert_eq!(diff, ["a.txt", "s.txt"]);

    let p = plan(&f, &a.run_id, true, &[]).unwrap();
    assert_eq!(p.paths, ["a.txt"]);
    // Between the plan and the apply the user edits an unrelated file.
    write(&f, "u.txt", "unrelated edit after the plan\n");
    let done = apply(&f, &a.run_id, true, &[]).unwrap();
    assert_eq!(done.ops_applied, 1);
    let touched = text(
        &f,
        &format!(
            "SELECT COALESCE(group_concat(path), '') FROM restore_op WHERE restore_id = '{}'",
            done.restore_id
        ),
    );
    assert_eq!(touched, "a.txt", "nothing outside D(R), nothing contested");
    assert_eq!(
        read(&f, "u.txt").as_deref(),
        Some("unrelated edit after the plan\n")
    );
    assert_eq!(
        read(&f, "s.txt").as_deref(),
        Some("shared between A and B\n")
    );

    // And the recomputed scope can shrink: an editor save of a.txt appears before the next apply.
    f.engine.undo(Some(&root_str(&f))).unwrap();
    assert_eq!(read(&f, "a.txt").as_deref(), Some("A\n"));
    burst_row(&f, "none", None, Micros::now().0, "a.txt", "editor_save");
    let e = err_of(apply(&f, &a.run_id, true, &[]));
    assert_eq!(e.kind, ErrorKind::Refused, "{}", e.message);
    assert_eq!(
        read(&f, "a.txt").as_deref(),
        Some("A\n"),
        "the editor-saved file is not touched"
    );
}

#[test]
fn blast_radius_of_a_run_uses_its_automatic_scope() {
    let f = fx(false, false);
    let (a, _b, _ea, _eb) = ab_scenario(&f);
    let r = f
        .engine
        .blast_radius(Some(&root_str(&f)), Some(&a.run_id), &[], None)
        .unwrap();
    assert_eq!(
        r.scope,
        ["a.txt"],
        "not 'no recorded file changes', and not the contested paths"
    );
}

#[test]
fn restore_before_a_prompt_is_unchanged_by_a_run_around_it() {
    let f = fx(false, false);
    let s0 = baseline(&f);
    write(&f, "p.txt", "written during the prompt\n");
    burst(&f, &["p.txt"]);
    let prompt = IntentId::new();
    intent_row(&f, prompt, "adapter", Some("claude_code"), Micros::now().0);
    sql(
        &f,
        &format!(
            "UPDATE intent SET before_snapshot_id = '{}' WHERE id = '{prompt}'",
            s0.id
        ),
    );
    burst_row(
        &f,
        "adapter_window",
        Some(&prompt.to_string()),
        Micros::now().0,
        "p.txt",
        "fs_write",
    );

    let alone = plan(&f, &prompt.to_string(), true, &[]).unwrap();
    assert_eq!(alone.paths, ["p.txt"]);

    // The same prompt inside a Claude Code run.
    let r = begin_as(&f, "claude", "claude");
    let around = plan(&f, &prompt.to_string(), true, &[]).unwrap();
    assert_eq!(around.paths, alone.paths);
    assert_eq!(around.target_snapshot, alone.target_snapshot);
    assert!(
        around.contested.is_empty() && around.notes.is_empty(),
        "a prompt restore is not a run restore"
    );
    end(&f, &r.run_id);
    // A run restore leaves the prompt intent and its bursts untouched.
    let bursts = text(
        &f,
        "SELECT COALESCE(group_concat(id || COALESCE(intent_id, '-')), '') FROM burst ORDER BY id",
    );
    let _ = apply(&f, &r.run_id, true, &[]);
    assert_eq!(
        text(
            &f,
            "SELECT COALESCE(group_concat(id || COALESCE(intent_id, '-')), '') FROM burst ORDER BY id"
        ),
        bursts
    );
}

// ---- show and list ----------------------------------------------------------------------------

#[test]
fn the_intent_list_and_show_describe_a_run() {
    let f = fx(false, false);
    let mut args = begin_args(&f);
    args.argc = 2;
    let r = f.engine.run_begin(args).unwrap();
    write(&f, "x.txt", "x\n");
    write(&f, "y.txt", "y\n");
    end_with(&f, &r.run_id, RunExit::Exited { code: 4 });

    let page = f
        .engine
        .intent_list(Some(&root_str(&f)), None, None)
        .unwrap();
    let row = page.intents.iter().find(|i| i.id == r.run_id).unwrap();
    assert_eq!(row.kind.as_deref(), Some("run"));
    assert_eq!(row.files, 2);
    assert_eq!(row.status, "closed");
    assert!(row.latest_snapshot.is_some());
    assert_eq!(
        row.before_snapshot.as_deref(),
        Some(r.before_snapshot.as_str())
    );
    assert!(row.in_run.is_none() && row.run_candidates.is_empty());

    let d = f.engine.intent_get(&r.run_id).unwrap();
    assert_eq!(d.summary.kind.as_deref(), Some("run"));
    assert_eq!(d.summary.files, 2);
    assert_eq!(
        sorted(d.paths.iter().map(|p| p.path.clone()).collect()),
        ["x.txt", "y.txt"]
    );
    assert!(
        d.paths
            .iter()
            .all(|p| p.origin == "unknown" && p.change == "modify")
    );
    let run = d.run.unwrap();
    assert_eq!(
        (run.state.as_str(), run.argv0.as_str(), run.argc),
        ("exited", "sh", 2)
    );
    assert_eq!((run.exit_code, run.exit_signal), (Some(4), None));
    assert_eq!(run.changed_paths, Some(2));
    assert_eq!(run.auto_paths, 2);
    assert!(run.end_exact && !run.args_recorded && run.contested.is_empty());
    assert_eq!(run.end_snapshot, d.summary.latest_snapshot);
    // Not the arguments, ever.
    assert!(!serde_json::to_string(&run).unwrap().contains("args_json"));
}

#[test]
fn show_marks_a_deleted_file_as_deleted() {
    let f = fx(false, false);
    let r = begin(&f);
    std::fs::remove_file(f.root.join("a.rs")).unwrap();
    end(&f, &r.run_id);
    let d = f.engine.intent_get(&r.run_id).unwrap();
    assert_eq!(d.paths.len(), 1);
    assert_eq!(
        (d.paths[0].path.as_str(), d.paths[0].change.as_str()),
        ("a.rs", "delete")
    );
}

#[test]
fn a_stale_running_run_is_listed_as_abandoned_without_writing() {
    let f = fx(false, false);
    let _stale = test_stale::install(f.w.repo_id, Micros(1_000));
    let r = begin(&f);
    tick();
    let page = f
        .engine
        .intent_list(Some(&root_str(&f)), None, None)
        .unwrap();
    assert_eq!(
        page.intents
            .iter()
            .find(|i| i.id == r.run_id)
            .unwrap()
            .status,
        "abandoned?"
    );
    assert_eq!(
        run_row_text(&f, &r.run_id, "state"),
        "running",
        "list does not reconcile"
    );
    // `show` does.
    let d = f.engine.intent_get(&r.run_id).unwrap();
    assert_eq!(d.summary.status, "abandoned");
    assert_eq!(d.run.unwrap().state, "abandoned");
}

#[test]
fn adapter_prompts_inside_a_claude_run_link_to_it_and_nothing_else_does() {
    let f = fx(false, false);
    let r = begin_as(&f, "claude", "claude");
    tick();
    let inside = Micros::now().0;
    tick();
    end(&f, &r.run_id);
    let started = count(
        &f.engine,
        &format!(
            "SELECT started_at FROM run WHERE intent_id = '{}'",
            r.run_id
        ),
    );

    let (p_in, p_before, p_cursor, p_after) = (
        IntentId::new(),
        IntentId::new(),
        IntentId::new(),
        IntentId::new(),
    );
    intent_row(&f, p_in, "adapter", Some("claude_code"), inside);
    intent_row(
        &f,
        p_before,
        "adapter",
        Some("claude_code"),
        started - 10_000_000,
    );
    intent_row(&f, p_cursor, "adapter", Some("cursor"), inside);
    intent_row(
        &f,
        p_after,
        "adapter",
        Some("claude_code"),
        Micros::now().0 + 60_000_000,
    );

    let page = f
        .engine
        .intent_list(Some(&root_str(&f)), None, None)
        .unwrap();
    let get = |id: IntentId| {
        page.intents
            .iter()
            .find(|i| i.id == id.to_string())
            .unwrap()
    };
    assert_eq!(get(p_in).in_run.as_deref(), Some(r.run_id.as_str()));
    assert!(
        get(p_before).in_run.is_none(),
        "a prompt before the run is not linked"
    );
    assert!(
        get(p_cursor).in_run.is_none(),
        "another adapter's prompt is not linked"
    );
    assert!(
        get(p_after).in_run.is_none(),
        "a prompt after the run is not linked"
    );
    assert!(page.intents.iter().all(|i| i.run_candidates.is_empty()));
    // show lists the linked prompt.
    let run = f.engine.intent_get(&r.run_id).unwrap().run.unwrap();
    assert_eq!(run.linked_prompts, [p_in.to_string()]);
}

#[test]
fn a_prompt_inside_two_overlapping_claude_runs_is_ambiguous_and_linked_to_neither() {
    let f = fx(false, false);
    let a = begin_as(&f, "claude", "claude-code");
    let b = begin_as(&f, "claude", "claude_code");
    tick();
    let inside = Micros::now().0;
    tick();
    end(&f, &a.run_id);
    end(&f, &b.run_id);
    let p = IntentId::new();
    intent_row(&f, p, "adapter", Some("claude_code"), inside);
    let page = f
        .engine
        .intent_list(Some(&root_str(&f)), None, None)
        .unwrap();
    let row = page.intents.iter().find(|i| i.id == p.to_string()).unwrap();
    assert!(row.in_run.is_none(), "never a silent pick");
    assert_eq!(row.run_candidates, [a.run_id.clone(), b.run_id.clone()]);
    for run in [&a.run_id, &b.run_id] {
        assert!(
            f.engine
                .intent_get(run)
                .unwrap()
                .run
                .unwrap()
                .linked_prompts
                .is_empty()
        );
    }
}

#[test]
fn an_aider_run_does_not_link_claude_prompts() {
    let f = fx(false, false);
    let r = begin_as(&f, "aider", "aider");
    tick();
    let inside = Micros::now().0;
    tick();
    end(&f, &r.run_id);
    let p = IntentId::new();
    intent_row(&f, p, "adapter", Some("claude_code"), inside);
    let page = f
        .engine
        .intent_list(Some(&root_str(&f)), None, None)
        .unwrap();
    let row = page.intents.iter().find(|i| i.id == p.to_string()).unwrap();
    assert!(row.in_run.is_none() && row.run_candidates.is_empty());
}

#[test]
fn a_run_never_changes_the_json_of_other_intents() {
    // An ordinary intent's summary has no `kind`, `in_run` or `run_candidates` key at all.
    let f = fx(false, false);
    let id = IntentId::new();
    intent_row(&f, id, "mcp", None, Micros::now().0);
    let page = f
        .engine
        .intent_list(Some(&root_str(&f)), None, None)
        .unwrap();
    let json = serde_json::to_string(&page.intents[0]).unwrap();
    assert!(
        !json.contains("kind") && !json.contains("in_run") && !json.contains("run_candidates"),
        "{json}"
    );
    let d = f.engine.intent_get(&id.to_string()).unwrap();
    assert!(!serde_json::to_string(&d).unwrap().contains("\"run\""));
}

#[test]
fn the_dispatch_arms_reach_the_run_calls() {
    use engram_rpc::{Call, Response};
    let f = fx(false, false);
    let Ok(Response::RunStarted(r)) = f.engine.dispatch(Call::RunBegin {
        path: Some(root_str(&f)),
        cwd: root_str(&f),
        label: "via dispatch".into(),
        agent: "sh".into(),
        argv0: "sh".into(),
        argc: 1,
        args: None,
        pid: 1,
    }) else {
        panic!("RunBegin did not answer RunStarted");
    };
    assert!(matches!(
        f.engine.dispatch(Call::RunHeartbeat {
            run_id: r.run_id.clone()
        }),
        Ok(Response::Done)
    ));
    assert!(matches!(
        f.engine.dispatch(Call::RunArgs { id: r.run_id.clone() }),
        Ok(Response::RunArgs(a)) if a.is_empty()
    ));
    let Ok(Response::RunEnded(e)) = f.engine.dispatch(Call::RunEnd {
        run_id: r.run_id.clone(),
        exited_at: Micros::now().0,
        exit: RunExit::Exited { code: 0 },
    }) else {
        panic!("RunEnd did not answer RunEnded");
    };
    assert_eq!(e.state, "exited");
}

// ---- sync -------------------------------------------------------------------------------------

fn outbox_rows(f: &Fx) -> Vec<(String, String, i64)> {
    f.engine
        .with_store(|s| {
            let mut stmt = s
                .conn()
                .prepare("SELECT kind, subject_id, touch FROM sync_outbox ORDER BY seq")
                .map_err(crate::engine::internal)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(crate::engine::internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(crate::engine::internal)?;
            Ok(rows)
        })
        .unwrap()
}

#[test]
fn a_run_of_an_opted_in_repository_enqueues_its_intent_and_both_snapshots() {
    let f = fx(true, true);
    let r = begin_as(&f, "ghp_LABELCANARY0123456789abcdef", "aider");
    let after_begin = outbox_rows(&f);
    assert!(
        after_begin.contains(&("intent".to_owned(), r.run_id.clone(), 0)),
        "the intent reference is written with the intent row: {after_begin:?}"
    );
    assert!(
        after_begin
            .iter()
            .any(|(k, s, _)| k == "snapshot" && *s == r.before_snapshot)
    );
    let e = end(&f, &r.run_id);
    let after_end = outbox_rows(&f);
    assert!(
        after_end.contains(&("intent".to_owned(), r.run_id.clone(), 1)),
        "the end folds into the pending reference: {after_end:?}"
    );
    assert!(
        after_end
            .iter()
            .any(|(k, s, _)| k == "snapshot" && Some(s) == e.end_snapshot.as_ref())
    );
    // Only intents and snapshots: nothing else is queued for a run, and no `run` kind exists.
    assert!(
        after_end
            .iter()
            .all(|(k, _, _)| k == "intent" || k == "snapshot"),
        "{after_end:?}"
    );
    assert_eq!(
        f.engine.sync_gate.outbox_len(),
        u64::try_from(count(
            &f.engine,
            "SELECT COUNT(*) FROM sync_outbox WHERE state = 'pending'"
        ))
        .unwrap()
    );
}

#[test]
fn a_run_of_a_repository_that_is_not_opted_in_enqueues_nothing() {
    for (client, opted_in) in [(true, false), (false, false), (false, true)] {
        let f = fx(client, opted_in);
        let r = begin(&f);
        end(&f, &r.run_id);
        assert!(
            outbox_rows(&f).is_empty(),
            "client={client} opted_in={opted_in}"
        );
    }
}

/// What the payload builder (`sync/build.rs`, `event_for`) makes of a run's `intent` row. That
/// builder is private to the `sync` tree, which this change may not touch, so this mirrors its
/// field mapping and runs it on the row the builder reads (`sync_rows::intent`, the only reader on
/// the path). The same body, on the wire, with the server's validator, is checked end to end by the
/// CLI tests against a stub server.
#[test]
fn the_synced_form_of_a_run_is_redacted_metadata_with_no_argv_cwd_or_exit_status() {
    use engram_wire::{AdapterName, IntentData};
    let f = fx(true, true);
    let mut a = begin_args(&f);
    a.label = "ghp_LABELCANARY0123456789abcdef".to_owned();
    a.agent = "aider".to_owned();
    a.argv0 = "/home/someone/bin/tool-sk-ant-ARGVCANARY1234567890".to_owned();
    a.args = Some(RedactedArgs::new(vec![
        "--password".to_owned(),
        "hunter2CANARY".to_owned(),
    ]));
    let r = f.engine.run_begin(a).unwrap();
    write(&f, "x.txt", "x\n");
    f.engine
        .run_end(&r.run_id, Micros::now().0, RunExit::Exited { code: 23 })
        .unwrap();

    let i = f
        .engine
        .with_store(|s| {
            engram_store::sync_rows::intent(s.conn(), run_id(&r.run_id))
                .map_err(crate::engine::internal)
        })
        .unwrap()
        .unwrap();
    let payload = IntentData {
        title: Some(engram_core::secrets::redact(&i.title).into_owned()),
        body: i.body.clone(),
        body_truncated: false,
        prompt_withheld: false,
        source: i.source,
        status: i.status,
        outcome: i.outcome,
        confidence: i.confidence,
        adapter: i.adapter.as_deref().map(AdapterName::from_local),
        agent: i.agent.clone(),
        model: i.model.clone(),
        started_at: i.started_at.0,
        ended_at: i.ended_at.map(|t| t.0),
        updated_at: i.updated_at.0,
        before_snapshot_id: i.before_snapshot.map(|s| s.to_string()),
    };
    let json = serde_json::to_value(&payload).unwrap();
    assert_eq!(json["source"], "manual");
    assert_eq!(json["adapter"], "other");
    assert_eq!(json["body"], serde_json::Value::Null);
    assert_eq!(json["confidence"], 50);
    assert_eq!(json["status"], "closed");
    assert_eq!(json["outcome"], "failure");
    // Exactly the keys of the wire type: nothing run-specific can ride along.
    let mut keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "adapter",
            "agent",
            "before_snapshot_id",
            "body",
            "body_truncated",
            "confidence",
            "ended_at",
            "model",
            "outcome",
            "prompt_withheld",
            "source",
            "started_at",
            "status",
            "title",
            "updated_at"
        ]
    );
    let all = json.to_string();
    for forbidden in [
        "CANARY",
        "hunter2",
        "/home/someone",
        "argv",
        "argc",
        "cwd",
        "exit_code",
        "signal",
        "4242",
    ] {
        assert!(
            !all.contains(forbidden),
            "{forbidden} reached the synced form: {all}"
        );
    }
}
