//! Signals and orphans for `engram run`.
//!
//! Every supervisor here is started in a process group of its own (`Harness::spawn_engram`
//! always does), so the results do not depend on whether `cargo test` was started from a
//! terminal: a supervisor that is the foreground group of a terminal forwards less (design 4.4),
//! and these tests are about the branch where it forwards everything. The branch where it does
//! not is in `run_tty.rs`.

mod harness;

use std::path::Path;
use std::time::{Duration, Instant};

use harness::runs::{
    attached_with, commit_base, markers, path_of, show, wait_file, wait_responsively, wait_snippet,
};
use harness::stub_daemon::{Step, StubDaemon, run_ended, standard};
use harness::{Harness, Spawned};
use nix::sys::signal::Signal;

/// A child that counts the signals it receives into `log` (one name per line) and waits for
/// `done`, up to 30 s. Writes its pid to `pid` and touches `ready` once its traps are set.
fn counting_child(dir: &Path) -> String {
    let m = |n: &str| dir.join(n).display().to_string();
    format!(
        "trap 'echo INT >> {log}; sleep 0.3' INT; trap 'echo TERM >> {log}; sleep 0.3' TERM; \
         trap 'echo HUP >> {log}; sleep 0.3' HUP; trap 'echo QUIT >> {log}; sleep 0.3' QUIT; \
         echo $$ > {pid}; touch {ready}; {wait}",
        log = m("log"),
        pid = m("pid"),
        ready = m("ready"),
        wait = wait_responsively(&dir.join("done")),
    )
}

fn log_lines(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn wait_log(dir: &Path, lines: usize, secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if log_lines(dir).len() >= lines {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// A stub daemon that answers a run completely: `begin_delay` before `run_begin` is answered,
/// and `on_end` for `run_end`.
fn stub(
    h: &Harness,
    begin_delay: Duration,
    on_end: impl Fn() -> Step + Send + Sync + 'static,
) -> StubDaemon {
    StubDaemon::start(standard(
        h.path().display().to_string(),
        begin_delay,
        on_end,
    ))
}

fn supervisor(h: &Harness, stub: &StubDaemon, flags: &[&str], command: &[&str]) -> Spawned {
    supervisor_with(h, stub, flags, command, &[])
}

fn supervisor_with(
    h: &Harness,
    stub: &StubDaemon,
    flags: &[&str],
    command: &[&str],
    env: &[(&str, &str)],
) -> Spawned {
    let mut args = vec!["run"];
    args.extend_from_slice(flags);
    args.push("--");
    args.extend_from_slice(command);
    let mut cmd = h.engram_command(&args);
    cmd.env("ENGRAM_STATE_DIR", stub.state());
    for (k, v) in env {
        cmd.env(k, v);
    }
    Spawned::start(cmd)
}

fn ended_ok() -> Step {
    Step::reply(run_ended("exited"))
}

// ---------------------------------------------------------------------------------------------
// Forwarding
// ---------------------------------------------------------------------------------------------

#[test]
fn each_of_int_term_hup_and_quit_sent_to_the_supervisor_arrives_once_at_the_child() {
    for (signal, name) in [
        (Signal::SIGINT, "INT"),
        (Signal::SIGTERM, "TERM"),
        (Signal::SIGHUP, "HUP"),
        (Signal::SIGQUIT, "QUIT"),
    ] {
        let h = Harness::new();
        let stub = stub(&h, Duration::ZERO, ended_ok);
        let m = markers();
        let script = counting_child(m.path());
        let mut run = supervisor(&h, &stub, &["--quiet"], &["sh", "-c", &script]);
        assert!(
            wait_file(&path_of(&m, "ready"), 30),
            "{name}: {}",
            run.stderr_text()
        );

        run.signal(signal);
        assert!(wait_log(m.path(), 1, 10), "{name} never reached the child");
        // Anything forwarded twice would show up by now.
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(
            log_lines(m.path()),
            [name],
            "{name} must arrive exactly once"
        );

        std::fs::write(path_of(&m, "done"), b"").unwrap();
        let code = run.wait_exit(Duration::from_secs(20));
        assert_eq!(code, Some(Some(0)), "{name}: {}", run.stderr_text());
        assert!(stub.methods().contains(&"run_end".to_owned()));
    }
}

#[test]
fn a_child_that_ignores_term_is_not_escalated_and_a_second_term_is_forwarded_again() {
    let h = Harness::new();
    let stub = stub(&h, Duration::ZERO, ended_ok);
    let m = markers();
    let script = counting_child(m.path());
    let mut run = supervisor(&h, &stub, &["--quiet"], &["sh", "-c", &script]);
    assert!(wait_file(&path_of(&m, "ready"), 30));

    run.signal(Signal::SIGTERM);
    assert!(wait_log(m.path(), 1, 10));
    // The child did not exit, and the supervisor did not kill it or itself.
    assert!(
        run.wait_exit(Duration::from_secs(2)).is_none(),
        "no escalation"
    );
    let pid: u32 = std::fs::read_to_string(path_of(&m, "pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(harness::process_alive(pid), "the child is still running");

    run.signal(Signal::SIGTERM);
    assert!(
        wait_log(m.path(), 2, 10),
        "the second TERM is forwarded too"
    );
    assert_eq!(log_lines(m.path()), ["TERM", "TERM"]);

    std::fs::write(path_of(&m, "done"), b"").unwrap();
    assert_eq!(run.wait_exit(Duration::from_secs(20)), Some(Some(0)));
}

#[test]
fn killing_the_child_with_sigkill_ends_the_run_signaled() {
    let h = Harness::new();
    let stub = stub(&h, Duration::ZERO, || Step::reply(run_ended("signaled")));
    let m = markers();
    let script = counting_child(m.path());
    let mut run = supervisor(&h, &stub, &["--quiet"], &["sh", "-c", &script]);
    assert!(wait_file(&path_of(&m, "ready"), 30));
    let pid: u32 = std::fs::read_to_string(path_of(&m, "pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    harness::send_signal(pid, Signal::SIGKILL);
    assert_eq!(run.wait_exit(Duration::from_secs(20)), Some(Some(137)));
    let end = &stub.calls_to("run_end")[0];
    assert_eq!(end["params"]["exit"]["signaled"]["signal"], 9, "{end}");
}

#[test]
fn a_signal_to_a_child_that_exits_is_not_forwarded_to_a_dead_pid() {
    // The unit tests pin the ordering (`a_signal_that_arrives_as_the_child_is_reaped_is_not_
    // forwarded_to_a_dead_pid`); this runs the shape for real: a TERM and an exit race, many times,
    // and every run ends with the child's code.
    let h = Harness::new();
    let stub = stub(&h, Duration::ZERO, ended_ok);
    for round in 0..5 {
        let mut run = supervisor(&h, &stub, &["--quiet"], &["sh", "-c", "sleep 0.3; exit 3"]);
        std::thread::sleep(Duration::from_millis(250));
        run.signal(Signal::SIGTERM);
        let code = run.wait_exit(Duration::from_secs(20));
        assert!(
            matches!(code, Some(Some(3 | 143))),
            "round {round}: the child's own code, or 143 if the TERM landed first: {code:?}"
        );
    }
}

#[test]
fn inherited_sighup_ignore_is_not_preserved() {
    // `nohup engram run -- job &` is not shielded from the hangup `nohup` meant to ignore: the
    // supervisor replaces an inherited SIG_IGN with its own handler, because reading the old
    // disposition needs `unsafe` and `engram-cli` forbids it. Pinned so a later change that fixes
    // this must update the docs (design S16, U18). The workaround is `engram run -- nohup job`.
    let h = Harness::new();
    let stub = stub(&h, Duration::ZERO, || Step::reply(run_ended("signaled")));
    let inner = h.engram_command(&["run", "--quiet", "--", "sleep", "30"]);
    let mut sh = std::process::Command::new("sh");
    sh.arg("-c")
        .arg("trap '' HUP; exec \"$0\" \"$@\"")
        .arg(inner.get_program())
        .args(inner.get_args())
        .current_dir(h.path())
        .env("ENGRAM_STATE_DIR", stub.state());
    for (k, v) in inner.get_envs() {
        if k != "ENGRAM_STATE_DIR"
            && let Some(v) = v
        {
            sh.env(k, v);
        }
    }
    let mut run = Spawned::start(sh);
    assert!(stub.wait_for("run_begin", Duration::from_secs(30)));
    std::thread::sleep(Duration::from_millis(500));

    run.signal(Signal::SIGHUP);
    let code = run.wait_exit(Duration::from_secs(10));
    assert_eq!(
        code,
        Some(Some(129)),
        "the HUP reached the child and killed it (128 + 1): {}",
        run.stderr_text()
    );
}

// ---------------------------------------------------------------------------------------------
// Signals while the daemon is slow (the Setup and Closing phases)
// ---------------------------------------------------------------------------------------------

#[test]
fn one_sigterm_during_a_slow_start_prevents_the_spawn() {
    let h = Harness::new();
    let stub = stub(&h, Duration::from_secs(3), || {
        Step::reply(run_ended("not_started"))
    });
    let m = markers();
    let marker = path_of(&m, "ran");
    let script = format!("touch {}", marker.display());
    let mut run = supervisor(&h, &stub, &[], &["sh", "-c", &script]);
    assert!(stub.wait_for("run_begin", Duration::from_secs(30)));

    run.signal(Signal::SIGTERM);
    assert!(
        run.wait_stderr_contains(
            "Waiting for the daemon to finish its current scan",
            Duration::from_secs(5)
        ),
        "{}",
        run.stderr_text()
    );
    let code = run.wait_exit(Duration::from_secs(20));
    assert_eq!(code, Some(Some(143)), "{}", run.stderr_text());
    assert!(!marker.exists(), "the command must not have started");
    assert!(
        run.stderr_text().contains("nothing ran"),
        "{}",
        run.stderr_text()
    );
    let end = &stub.calls_to("run_end")[0];
    assert_eq!(end["params"]["exit"], "not_started", "{end}");
}

#[test]
fn two_sigterms_during_a_slow_start_exit_without_waiting() {
    let h = Harness::new();
    // The daemon would take 30 s to answer.
    let stub = stub(&h, Duration::from_secs(30), ended_ok);
    let m = markers();
    let marker = path_of(&m, "ran");
    let script = format!("touch {}", marker.display());
    let mut run = supervisor(&h, &stub, &[], &["sh", "-c", &script]);
    assert!(stub.wait_for("run_begin", Duration::from_secs(30)));

    run.signal(Signal::SIGTERM);
    assert!(run.wait_stderr_contains("Signal again to give up now", Duration::from_secs(5)));
    let second = Instant::now();
    run.signal(Signal::SIGTERM);
    let code = run.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(Some(143)), "{}", run.stderr_text());
    assert!(
        second.elapsed() < Duration::from_secs(3),
        "the second signal ends the process at once, not after the daemon's 30 s: {:?}",
        second.elapsed()
    );
    assert!(!marker.exists());
    assert!(
        !stub.methods().contains(&"run_end".to_owned()),
        "the run is left for the heartbeat to age out"
    );
}

#[test]
fn a_signal_after_the_child_exited_prints_the_notice_and_waits() {
    let h = Harness::new();
    // The daemon takes 4 s to record the end.
    let stub = stub(&h, Duration::ZERO, || {
        Step::After(Duration::from_secs(4), Box::new(ended_ok()))
    });
    let mut run = supervisor(&h, &stub, &["--quiet"], &["sh", "-c", "exit 7"]);
    assert!(stub.wait_for("run_end", Duration::from_secs(30)));

    run.signal(Signal::SIGTERM);
    assert!(
        run.wait_stderr_contains(
            "the command has finished; waiting for the daemon",
            Duration::from_secs(5)
        ),
        "{}",
        run.stderr_text()
    );
    assert!(
        run.wait_exit(Duration::from_millis(1000)).is_none(),
        "one signal does not end the wait"
    );
    let code = run.wait_exit(Duration::from_secs(20));
    assert_eq!(
        code,
        Some(Some(7)),
        "the child's code, after the daemon answered"
    );
}

#[test]
fn two_sigterms_after_the_child_exited_with_an_unresponsive_daemon_exit_promptly() {
    let h = Harness::new();
    let stub = stub(&h, Duration::ZERO, || Step::Silence);
    let mut run = supervisor(&h, &stub, &["--quiet"], &["sh", "-c", "exit 7"]);
    assert!(stub.wait_for("run_end", Duration::from_secs(30)));

    run.signal(Signal::SIGTERM);
    assert!(run.wait_stderr_contains("Signal again to give up", Duration::from_secs(5)));
    let second = Instant::now();
    run.signal(Signal::SIGTERM);
    let code = run.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(Some(143)), "{}", run.stderr_text());
    assert!(
        second.elapsed() < Duration::from_secs(3),
        "{:?}",
        second.elapsed()
    );
}

#[test]
fn without_signals_an_unresponsive_end_call_gives_up_after_the_budget_and_returns_the_childs_code()
{
    let h = Harness::new();
    let stub = stub(&h, Duration::ZERO, || Step::Silence);
    let started = Instant::now();
    let mut run = supervisor_with(
        &h,
        &stub,
        &[],
        &["sh", "-c", "exit 9"],
        &[("ENGRAM_RUN_END_TIMEOUT_SECS", "3")],
    );
    let code = run.wait_exit(Duration::from_secs(30));
    assert_eq!(code, Some(Some(9)), "{}", run.stderr_text());
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the 3 s budget, not the 300 s RPC default: {:?}",
        started.elapsed()
    );
    let stderr = run.stderr_text();
    assert!(stderr.contains("its end could not be recorded"), "{stderr}");
    assert!(stderr.contains("exit status is unchanged"), "{stderr}");
}

// ---------------------------------------------------------------------------------------------
// A supervisor that is killed
// ---------------------------------------------------------------------------------------------

fn killable_run(h: &Harness, dir: &Path, script: &str) -> (Spawned, u32) {
    let m = |n: &str| dir.join(n).display().to_string();
    let script = format!(
        "{script}; echo $$ > {pid}; touch {ready}; {wait}",
        pid = m("pid"),
        ready = m("ready"),
        wait = wait_snippet(&dir.join("done")),
    );
    let run = h.spawn_engram(&["run", "--", "sh", "-c", &script]);
    assert!(wait_file(&dir.join("ready"), 30), "{}", run.stderr_text());
    let child: u32 = std::fs::read_to_string(dir.join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    (run, child)
}

fn sole_intent_id(h: &Harness) -> String {
    h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .expect("an intent")
        .to_owned()
}

#[test]
fn kill_9_of_the_supervisor_leaves_the_child_alone_and_the_run_abandoned() {
    let h = attached_with(
        Harness::new()
            .with_daemon_env("ENGRAM_RUN_STALE_SECS", "3")
            .with_daemon_env("ENGRAM_RUN_HEARTBEAT_SECS", "1"),
    );
    let m = markers();
    let (mut run, child) = killable_run(&h, m.path(), "echo during > a.txt");

    harness::send_signal(run.pid(), Signal::SIGKILL);
    assert_eq!(run.wait_exit(Duration::from_secs(10)), Some(Some(137)));
    assert!(
        harness::process_alive(child),
        "engram never kills the child"
    );

    // No heartbeat for longer than the daemon's stale threshold.
    std::thread::sleep(Duration::from_secs(5));
    let id = sole_intent_id(&h);
    let detail = show(&h, &id);
    assert_eq!(detail["run"]["state"], "abandoned", "{detail}");
    assert_eq!(detail["summary"]["status"], "abandoned");

    std::fs::write(path_of(&m, "done"), b"").unwrap();
    harness::send_signal(child, Signal::SIGKILL);
}

#[test]
fn a_killed_runs_restore_reconciles_on_read() {
    // The CLI-level version of the engine test of the same name: the supervisor really dies
    // (`kill -9`), the daemon's stale threshold is 3 s, and nothing else touches the run. Asking
    // to restore it must reconcile it and answer with the approximate-end plan, not refuse it as
    // "still running".
    let h = attached_with(
        Harness::new()
            .with_daemon_env("ENGRAM_RUN_STALE_SECS", "3")
            .with_daemon_env("ENGRAM_RUN_HEARTBEAT_SECS", "1"),
    );
    let m = markers();
    let (mut run, child) =
        killable_run(&h, m.path(), "echo killed > a.txt; echo new > created.txt");

    // The watcher takes its burst snapshot, then a heartbeat lands after it: the nearest
    // snapshot at or before the last heartbeat is the one that has the child's files.
    assert!(h.wait_for_snapshot_count(3), "the burst snapshot");
    std::thread::sleep(Duration::from_millis(2500));
    harness::send_signal(run.pid(), Signal::SIGKILL);
    assert_eq!(run.wait_exit(Duration::from_secs(10)), Some(Some(137)));

    std::thread::sleep(Duration::from_secs(5));
    let id = sole_intent_id(&h);
    let (stdout, stderr, code) = h.engram_code(&["restore", "--before", &id, "--dry-run"]);
    assert_eq!(code, Some(0), "not a refusal: {stderr}\n{stdout}");
    assert!(
        stdout.contains("a.txt") && stdout.contains("created.txt"),
        "{stdout}"
    );
    assert!(
        stdout.contains("ended abnormally") && stdout.contains("approximate"),
        "the plan says its end is approximate:\n{stdout}"
    );

    std::fs::write(path_of(&m, "done"), b"").unwrap();
    harness::send_signal(child, Signal::SIGKILL);
}

#[test]
fn a_live_supervisors_heartbeat_keeps_a_long_run_from_being_abandoned() {
    let h = attached_with(
        Harness::new()
            .with_daemon_env("ENGRAM_RUN_STALE_SECS", "3")
            .with_daemon_env("ENGRAM_RUN_HEARTBEAT_SECS", "1"),
    );
    let m = markers();
    let (mut run, _child) = killable_run(&h, m.path(), "true");

    // Twice the stale threshold, with the supervisor alive.
    std::thread::sleep(Duration::from_secs(7));
    let id = sole_intent_id(&h);
    let detail = show(&h, &id);
    assert_eq!(detail["run"]["state"], "running", "{detail}");

    std::fs::write(path_of(&m, "done"), b"").unwrap();
    assert_eq!(run.wait_exit(Duration::from_secs(30)), Some(Some(0)));
    assert_eq!(show(&h, &id)["run"]["state"], "exited");
}

#[test]
fn a_signal_to_the_supervisors_whole_group_does_not_stop_the_daemon_it_started() {
    // A `^C` in the terminal reaches every process of the job. The daemon this run started is not
    // part of the job: it was started in a group of its own (design 4.9, S6).
    let h = Harness::new();
    commit_base(&h);
    assert!(
        h.daemon_pid().is_none(),
        "the run below is what starts the daemon"
    );
    let m = markers();
    let script = format!(
        "touch '{}'; {}",
        path_of(&m, "ready").display(),
        wait_snippet(&path_of(&m, "done"))
    );
    let mut run = h.spawn_engram(&["run", "--quiet", "--", "sh", "-c", &script]);
    assert!(
        wait_file(&path_of(&m, "ready"), 60),
        "{}",
        run.stderr_text()
    );
    let daemon = h.daemon_pid().expect("the supervisor started the daemon");

    nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(i32::try_from(run.pid()).unwrap()),
        Signal::SIGINT,
    )
    .unwrap();
    let code = run.wait_exit(Duration::from_secs(30));
    assert_eq!(
        code,
        Some(Some(130)),
        "the command died of the INT: {}",
        run.stderr_text()
    );

    assert!(
        harness::process_alive(daemon),
        "the daemon survived the group's SIGINT"
    );
    let status = h.json(&["status"]);
    assert_eq!(
        status["status"][0]["watching"], true,
        "and it still answers: {status}"
    );
}
