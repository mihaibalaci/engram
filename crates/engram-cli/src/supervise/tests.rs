//! Unit tests for the supervisor's pure parts and its signal state machine. No daemon, no real
//! signals: flags are set by hand and the hooks count instead of printing and dying.

use super::*;
use std::cell::{Cell, RefCell};

fn os(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

// ---- exit codes ---------------------------------------------------------------------------

#[test]
fn the_exit_code_is_the_childs_or_128_plus_the_signal() {
    // (raw wait status, expected exit, expected status)
    let table = [
        (0, RunExit::Exited { code: 0 }, 0u8),
        (7 << 8, RunExit::Exited { code: 7 }, 7),
        (255 << 8, RunExit::Exited { code: 255 }, 255),
        (15, RunExit::Signaled { signal: 15 }, 143),
        (9, RunExit::Signaled { signal: 9 }, 137),
        (2, RunExit::Signaled { signal: 2 }, 130),
    ];
    for (raw, exit, status) in table {
        let (got_exit, got_status) = classify(ExitStatus::from_raw(raw));
        assert_eq!(got_exit, exit, "raw {raw}");
        assert_eq!(got_status, status, "raw {raw}");
    }
}

#[test]
fn a_command_that_cannot_start_exits_127_or_126() {
    use std::io::{Error, ErrorKind};
    assert_eq!(
        spawn_failure_code(&Error::from(ErrorKind::NotFound)),
        EXIT_NOT_FOUND
    );
    assert_eq!(
        spawn_failure_code(&Error::from(ErrorKind::PermissionDenied)),
        EXIT_NOT_EXECUTABLE
    );
    assert_eq!(
        spawn_failure_code(&Error::from_raw_os_error(8)),
        EXIT_NOT_EXECUTABLE,
        "ENOEXEC"
    );
}

// ---- the foreground rule ----------------------------------------------------------------------

#[test]
fn sigterm_is_always_forwarded() {
    assert!(should_forward(SIGTERM, Some(100), 100));
    assert!(should_forward(SIGTERM, Some(7), 100));
    assert!(should_forward(SIGTERM, None, 100));
}

#[test]
fn a_terminal_signal_is_not_forwarded_when_the_supervisor_is_the_foreground_group() {
    for sig in [SIGINT, SIGQUIT, SIGHUP] {
        assert!(!should_forward(sig, Some(100), 100), "signal {sig}");
    }
}

#[test]
fn a_signal_is_forwarded_when_another_group_has_the_terminal_or_there_is_none() {
    for sig in [SIGINT, SIGQUIT, SIGHUP] {
        assert!(
            should_forward(sig, Some(7), 100),
            "other group, signal {sig}"
        );
        assert!(should_forward(sig, None, 100), "no tty or tcgetpgrp failed");
    }
}

// ---- argument masking (--record-args) --------------------------------------------------------------

#[test]
fn the_value_after_a_sensitive_flag_is_masked() {
    assert_eq!(
        mask_args(&strings(&["--password", "hunter2CANARY", "--verbose"])),
        strings(&["--password", "[MASKED]", "--verbose"])
    );
    for flag in [
        "--api-key",
        "--token",
        "--client-secret",
        "--auth",
        "--credentials",
        "--bearer",
    ] {
        assert_eq!(
            mask_args(&strings(&[flag, "v"])),
            strings(&[flag, "[MASKED]"]),
            "{flag}"
        );
    }
}

#[test]
fn the_value_inside_a_sensitive_assignment_is_masked() {
    assert_eq!(
        mask_args(&strings(&[
            "--api-key=hunter2CANARY",
            "TOKEN=hunter2CANARY"
        ])),
        strings(&["--api-key=[MASKED]", "TOKEN=[MASKED]"])
    );
    // Not a name: a URL with an embedded query is left to the scanner.
    assert_eq!(
        mask_args(&strings(&["https://h/?token=abc"])),
        strings(&["https://h/?token=abc"])
    );
}

#[test]
fn a_flag_that_is_not_sensitive_masks_nothing() {
    assert_eq!(
        mask_args(&strings(&["--keep-going", "--out", "x", "build"])),
        strings(&["--keep-going", "--out", "x", "build"])
    );
}

#[test]
fn a_short_flag_and_a_positional_secret_are_not_masked_and_the_help_says_so() {
    // The documented limit: pinned so the `--help` and docs sentence stays true.
    assert_eq!(
        mask_args(&strings(&["-p", "hunter2CANARY", "hunter2CANARY"])),
        strings(&["-p", "hunter2CANARY", "hunter2CANARY"])
    );
}

#[test]
fn recorded_arguments_pass_the_scanner_then_the_mask_and_the_limits() {
    let args = os(&[
        "--password",
        "hunter2CANARY",
        "ghp_0123456789abcdefghijklmnopqrstuvwxyzAB",
        "plain",
    ]);
    let recorded = recorded_args(&args);
    assert_eq!(recorded[0], "--password");
    assert_eq!(recorded[1], "[MASKED]");
    assert!(
        !recorded[2].contains("ghp_0123456789"),
        "a token the scanner knows is redacted: {}",
        recorded[2]
    );
    assert_eq!(recorded[3], "plain");

    let many: Vec<OsString> = (0..100).map(|i| OsString::from(format!("a{i}"))).collect();
    let recorded = recorded_args(&many);
    assert_eq!(recorded.len(), ARGS_MAX + 1);
    assert_eq!(recorded.last().map(String::as_str), Some("…(36 more)"));

    let long = vec![OsString::from("x".repeat(1000))];
    assert_eq!(recorded_args(&long)[0].chars().count(), ARG_CHARS);

    // 4 KiB in total.
    let wide: Vec<OsString> = (0..30).map(|_| OsString::from("y".repeat(200))).collect();
    let total: usize = recorded_args(&wide).iter().map(String::len).sum();
    assert!(total <= ARGS_BYTES + 32, "{total}");
}

// ---- argv[0] ----------------------------------------------------------------------------------

fn executable(dir: &Path, name: &str, mode: u32) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p
}

#[test]
fn argv0_is_resolved_along_path_like_execvp() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let in_b = executable(b.path(), "tool", 0o755);
    let path = std::env::join_paths([a.path(), b.path()]).unwrap();

    assert_eq!(
        resolve(OsStr::new("tool"), Some(&path)),
        Resolved::Found(in_b)
    );
    assert_eq!(
        resolve(OsStr::new("absent"), Some(&path)),
        Resolved::NotFound
    );
    assert_eq!(resolve(OsStr::new(""), Some(&path)), Resolved::NotFound);
}

#[test]
fn a_file_without_an_execute_bit_is_permission_denied_not_missing() {
    let d = tempfile::tempdir().unwrap();
    executable(d.path(), "noexec", 0o644);
    let path = std::env::join_paths([d.path()]).unwrap();
    assert_eq!(
        resolve(OsStr::new("noexec"), Some(&path)),
        Resolved::NotExecutable
    );
    // A directory named like the command is not a command either.
    std::fs::create_dir(d.path().join("adir")).unwrap();
    assert_eq!(
        resolve(OsStr::new("adir"), Some(&path)),
        Resolved::NotExecutable
    );
}

#[test]
fn a_later_executable_beats_an_earlier_non_executable_one() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    executable(a.path(), "tool", 0o644);
    let good = executable(b.path(), "tool", 0o755);
    let path = std::env::join_paths([a.path(), b.path()]).unwrap();
    assert_eq!(
        resolve(OsStr::new("tool"), Some(&path)),
        Resolved::Found(good)
    );
}

#[test]
fn a_name_with_a_slash_is_used_as_it_is() {
    let d = tempfile::tempdir().unwrap();
    let tool = executable(d.path(), "tool", 0o755);
    // PATH is not consulted.
    let elsewhere = tempfile::tempdir().unwrap();
    let path = std::env::join_paths([elsewhere.path()]).unwrap();
    assert_eq!(
        resolve(tool.as_os_str(), Some(&path)),
        Resolved::Found(tool.clone())
    );
    assert_eq!(
        resolve(d.path().join("missing").as_os_str(), Some(&path)),
        Resolved::NotFound
    );
    let plain = executable(d.path(), "plain", 0o600);
    assert_eq!(resolve(plain.as_os_str(), None), Resolved::NotExecutable);
}

// ---- flags and names ---------------------------------------------------------------------------

#[test]
fn flags_are_validated_before_anything_is_contacted() {
    assert!(validate_flags(None, None).is_ok());
    assert!(validate_flags(Some("claude"), Some("my label")).is_ok());
    assert!(validate_flags(Some(&"a".repeat(64)), Some(&"l".repeat(200))).is_ok());

    for bad in ["", "   ", "tab\there", "nl\n", &"a".repeat(65)] {
        let e = validate_flags(Some(bad), None).unwrap_err();
        assert!(e.contains("--agent"), "{bad:?}: {e}");
    }
    for bad in ["", "  \t "] {
        let e = validate_flags(None, Some(bad)).unwrap_err();
        assert!(e.contains("--label"), "{bad:?}: {e}");
    }
    let e = validate_flags(None, Some(&"l".repeat(201))).unwrap_err();
    assert!(e.contains("200"), "{e}");
}

#[test]
fn the_default_agent_is_the_lowercased_basename_of_the_command() {
    assert_eq!(default_agent(OsStr::new("claude")), "claude");
    assert_eq!(default_agent(OsStr::new("/usr/local/bin/Claude")), "claude");
    assert_eq!(default_agent(OsStr::new("./scripts/Aider.sh")), "aider.sh");
    assert_eq!(default_agent(OsStr::new("/")), "run");
    assert_eq!(basename(OsStr::new("/opt/x/demo/")), "demo");
}

#[test]
fn a_relative_repo_is_made_absolute_before_it_reaches_the_daemon() {
    let here = lossy(std::env::current_dir().unwrap().as_os_str());
    assert_eq!(absolute("."), here);
    assert_eq!(absolute("sub/dir"), format!("{here}/sub/dir"));
    assert_eq!(absolute("/already/absolute"), "/already/absolute");
}

#[test]
fn the_end_budget_defaults_to_60_seconds_and_has_a_floor_of_one() {
    assert_eq!(parse_end_budget(None), Duration::from_secs(60));
    assert_eq!(parse_end_budget(Some("3")), Duration::from_secs(3));
    assert_eq!(parse_end_budget(Some(" 3 ")), Duration::from_secs(3));
    assert_eq!(parse_end_budget(Some("0")), Duration::from_secs(1));
    assert_eq!(parse_end_budget(Some("soon")), Duration::from_secs(60));
    assert_eq!(parse_end_budget(Some("")), Duration::from_secs(60));
}

#[test]
fn the_heartbeat_defaults_to_30_seconds_and_has_a_floor_of_one() {
    assert_eq!(parse_heartbeat(None), Duration::from_secs(30));
    assert_eq!(parse_heartbeat(Some("1")), Duration::from_secs(1));
    assert_eq!(parse_heartbeat(Some("0")), Duration::from_secs(1));
    assert_eq!(parse_heartbeat(Some("often")), Duration::from_secs(30));
}

// ---- the signal state machine ---------------------------------------------------------------------

/// Hooks that count, and the numbers of the signals they were called with.
struct Counting {
    notices: Arc<Mutex<Vec<(Phase, i32)>>>,
    defaults: Arc<Mutex<Vec<i32>>>,
}

fn counting() -> (Counting, Hooks) {
    let c = Counting {
        notices: Arc::new(Mutex::new(Vec::new())),
        defaults: Arc::new(Mutex::new(Vec::new())),
    };
    let (n, d) = (c.notices.clone(), c.defaults.clone());
    let hooks = Hooks {
        notice: Box::new(move |phase, sig| n.lock().unwrap().push((phase, sig))),
        default_action: Box::new(move |sig| d.lock().unwrap().push(sig)),
    };
    (c, hooks)
}

fn flag(state: &SignalState, signal: i32) {
    let index = FORWARDED.iter().position(|s| *s == signal).unwrap();
    state.flags[index].store(true, Ordering::SeqCst);
}

#[test]
fn a_signal_during_setup_is_counted_noticed_once_and_stops_the_spawn() {
    let state = SignalState::new();
    let (seen, hooks) = counting();
    let (tick, ticks) = mpsc::channel();

    flag(&state, SIGTERM);
    state.on_wake(&tick, &hooks);

    assert_eq!(*seen.notices.lock().unwrap(), [(Phase::Setup, SIGTERM)]);
    assert!(seen.defaults.lock().unwrap().is_empty());
    assert!(
        ticks.try_recv().is_err(),
        "setup does not wake the main loop"
    );
    assert_eq!(state.interrupted(), Some(SIGTERM));
    assert_eq!(
        state.begin_running(),
        Err(SIGTERM),
        "the command must not start"
    );
    assert_eq!(
        *state.lock(),
        Phase::Closing,
        "the abort path is already closing"
    );
}

#[test]
fn a_second_signal_during_setup_gives_up_with_the_default_action() {
    let state = SignalState::new();
    let (seen, hooks) = counting();
    let (tick, _ticks) = mpsc::channel();

    flag(&state, SIGTERM);
    state.on_wake(&tick, &hooks);
    flag(&state, SIGINT);
    state.on_wake(&tick, &hooks);

    assert_eq!(
        seen.notices.lock().unwrap().len(),
        1,
        "the notice is printed once"
    );
    assert_eq!(*seen.defaults.lock().unwrap(), [SIGINT]);
}

#[test]
fn a_wake_without_a_signal_counts_nothing() {
    // SIGCHLD writes the same byte as a signal. Only a set flag counts.
    let state = SignalState::new();
    let (seen, hooks) = counting();
    let (tick, _ticks) = mpsc::channel();

    state.on_wake(&tick, &hooks);
    state.on_wake(&tick, &hooks);

    assert!(seen.notices.lock().unwrap().is_empty());
    assert!(seen.defaults.lock().unwrap().is_empty());
    assert_eq!(state.begin_running(), Ok(()));
}

#[test]
fn two_signals_in_one_wake_are_two_signals() {
    let state = SignalState::new();
    let (seen, hooks) = counting();
    let (tick, _ticks) = mpsc::channel();

    flag(&state, SIGHUP);
    flag(&state, SIGTERM);
    state.on_wake(&tick, &hooks);

    assert_eq!(seen.notices.lock().unwrap().len(), 1);
    assert_eq!(seen.defaults.lock().unwrap().len(), 1);
}

#[test]
fn in_the_running_phase_a_wake_only_ticks_and_leaves_the_flags_to_the_main_loop() {
    let state = SignalState::new();
    let (seen, hooks) = counting();
    let (tick, ticks) = mpsc::channel();
    state.begin_running().unwrap();

    flag(&state, SIGINT);
    state.on_wake(&tick, &hooks);

    assert!(ticks.try_recv().is_ok());
    assert!(seen.notices.lock().unwrap().is_empty());
    assert_eq!(
        state.interrupted(),
        None,
        "a running-phase signal is never an interrupt"
    );
    assert_eq!(
        state.take_flagged(),
        [SIGINT],
        "the flag is still there for the loop"
    );
}

#[test]
fn a_signal_flagged_before_the_hand_over_is_forwarded_not_lost() {
    // The signal thread has not consumed it yet when the main thread moves to Running: the flag
    // stays set and the first loop iteration forwards it.
    let state = SignalState::new();
    flag(&state, SIGTERM);
    assert_eq!(state.begin_running(), Ok(()));
    assert_eq!(state.take_flagged(), [SIGTERM]);
}

#[test]
fn closing_clears_the_flags_and_the_first_signal_in_it_prints_a_notice() {
    let state = SignalState::new();
    let (seen, hooks) = counting();
    let (tick, ticks) = mpsc::channel();
    state.begin_running().unwrap();

    // Aimed at a child that is about to be reaped.
    flag(&state, SIGTERM);
    state.begin_closing();
    assert!(
        state.take_flagged().is_empty(),
        "flags are cleared on the way to Closing"
    );

    // A stale wake byte from the running phase counts nothing.
    state.on_wake(&tick, &hooks);
    assert!(seen.notices.lock().unwrap().is_empty());

    flag(&state, SIGINT);
    state.on_wake(&tick, &hooks);
    assert_eq!(*seen.notices.lock().unwrap(), [(Phase::Closing, SIGINT)]);
    assert!(ticks.try_recv().is_err());

    flag(&state, SIGINT);
    state.on_wake(&tick, &hooks);
    assert_eq!(
        *seen.defaults.lock().unwrap(),
        [SIGINT],
        "the second one gives up"
    );
}

#[test]
fn the_signal_thread_reads_the_wake_pipe_and_ends_when_it_closes() {
    let state = Arc::new(SignalState::new());
    let (seen, hooks) = counting();
    let (tick, ticks) = mpsc::channel();
    let (rx, mut tx) = UnixStream::pair().unwrap();
    spawn_signal_thread(state.clone(), rx, tick, hooks).unwrap();

    flag(&state, SIGTERM);
    tx.write_all(&[1]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while seen.notices.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*seen.notices.lock().unwrap(), [(Phase::Setup, SIGTERM)]);

    // Closing the pipe ends the thread, which drops the tick sender: the main loop must notice.
    drop(tx);
    assert!(
        ticks.recv_timeout(Duration::from_secs(5)) == Err(RecvTimeoutError::Disconnected),
        "the sender is dropped when the thread ends"
    );
}

// ---- the main loop --------------------------------------------------------------------------------------

/// A child that exits after a number of `try_wait` calls, and notes what happened first.
struct FakeChild {
    polls_until_exit: Cell<u32>,
    on_poll: Box<dyn Fn()>,
    reaped: Cell<bool>,
}

impl FakeChild {
    fn exits_after(polls: u32) -> Self {
        Self {
            polls_until_exit: Cell::new(polls),
            on_poll: Box::new(|| {}),
            reaped: Cell::new(false),
        }
    }
}

impl Waitable for FakeChild {
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        (self.on_poll)();
        let left = self.polls_until_exit.get();
        if left == 0 {
            self.reaped.set(true);
            return Ok(Some(ExitStatus::from_raw(3 << 8)));
        }
        self.polls_until_exit.set(left - 1);
        Ok(None)
    }
}

#[test]
fn the_loop_forwards_a_signal_then_returns_the_exit_status() {
    let state = SignalState::new();
    state.begin_running().unwrap();
    let (tick, ticks) = mpsc::channel();
    let mut child = FakeChild::exits_after(1);
    flag(&state, SIGTERM);
    tick.send(()).unwrap();
    let forwarded = Cell::new(Vec::new());

    let status = wait_loop(&state, &mut child, &ticks, |sig| {
        let mut v = forwarded.take();
        v.push(sig);
        forwarded.set(v);
    })
    .unwrap();

    assert_eq!(status.code(), Some(3));
    assert_eq!(forwarded.take(), [SIGTERM]);
}

#[test]
fn the_loop_checks_flags_and_exit_before_it_blocks() {
    // A signal and an exit that happened before the loop started are not waited for: the
    // channel is empty and nothing would ever tick it.
    let state = SignalState::new();
    state.begin_running().unwrap();
    let (_tick, ticks) = mpsc::channel();
    let mut child = FakeChild::exits_after(0);
    flag(&state, SIGINT);
    let count = Cell::new(0);

    wait_loop(&state, &mut child, &ticks, |_| count.set(count.get() + 1)).unwrap();

    assert_eq!(count.get(), 1);
}

#[test]
fn a_signal_that_arrives_as_the_child_is_reaped_is_not_forwarded_to_a_dead_pid() {
    let state = Arc::new(SignalState::new());
    state.begin_running().unwrap();
    let (_tick, ticks) = mpsc::channel();
    // The signal lands during the `try_wait` that reaps the child.
    let mut child = FakeChild::exits_after(0);
    let s = state.clone();
    child.on_poll = Box::new(move || flag(&s, SIGTERM));
    let forwarded = Cell::new(0);

    wait_loop(&state, &mut child, &ticks, |_| {
        forwarded.set(forwarded.get() + 1)
    })
    .unwrap();
    assert_eq!(forwarded.get(), 0, "no kill after the reap");

    // And the flag it left behind is cleared on the way to Closing, so it is not a Closing signal.
    state.begin_closing();
    assert!(state.take_flagged().is_empty());
    assert_eq!(state.interrupted(), None);
}

#[test]
fn the_loop_polls_when_the_signal_thread_is_gone() {
    let state = SignalState::new();
    state.begin_running().unwrap();
    let (tick, ticks) = mpsc::channel::<()>();
    drop(tick);
    let mut child = FakeChild::exits_after(3);
    let started = Instant::now();

    let status = wait_loop(&state, &mut child, &ticks, |_| {}).unwrap();

    assert_eq!(status.code(), Some(3));
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "it slept between polls"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

// ---- recording the end ---------------------------------------------------------------------------------------

/// A clock that only moves when told to.
struct FakeClock {
    now: Cell<Duration>,
    slept: Cell<Duration>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            now: Cell::new(Duration::ZERO),
            slept: Cell::new(Duration::ZERO),
        }
    }
}

impl Clock for FakeClock {
    fn elapsed(&self) -> Duration {
        self.now.get()
    }
    fn sleep(&self, d: Duration) {
        self.now.set(self.now.get() + d);
        self.slept.set(self.slept.get() + d);
    }
}

fn ended() -> RunEnded {
    RunEnded {
        run_id: "R".into(),
        state: "exited".into(),
        end_snapshot: Some("S".into()),
        end_error: None,
        changed_paths: 0,
        auto_paths: 0,
        contested_paths: 0,
        contested_sample: vec![],
        overlap_pending: vec![],
        head_moved: false,
        snapshot_ms: 0,
        diff_ms: 0,
        diff_error: None,
    }
}

fn failing(message: &str, retry: bool) -> AttemptError {
    AttemptError {
        retry,
        message: message.into(),
    }
}

#[test]
fn the_end_is_retried_once_a_second_until_it_works() {
    let clock = FakeClock::new();
    let attempts = Cell::new(0);
    let result = end_with_retry(&clock, Duration::from_secs(60), &mut |timeout| {
        assert_eq!(timeout, END_ATTEMPT, "the first attempts get the full 30 s");
        attempts.set(attempts.get() + 1);
        if attempts.get() < 3 {
            Err(failing("daemon down", true))
        } else {
            Ok(ended())
        }
    });
    assert!(result.is_ok());
    assert_eq!(attempts.get(), 3);
    assert_eq!(
        clock.slept.get(),
        Duration::from_secs(2),
        "one second between attempts"
    );
}

#[test]
fn the_end_gives_up_when_the_budget_is_spent_and_keeps_the_last_reason() {
    let clock = FakeClock::new();
    let timeouts = RefCell::new(Vec::new());
    let result = end_with_retry(&clock, Duration::from_secs(3), &mut |timeout| {
        timeouts.borrow_mut().push(timeout);
        // The daemon is silent: the attempt uses up what it was given.
        clock.now.set(clock.now.get() + timeout);
        Err(failing("timed out", true))
    });
    assert_eq!(result.unwrap_err(), "timed out");
    // The one attempt got the whole budget, not 30 s.
    assert_eq!(*timeouts.borrow(), [Duration::from_secs(3)]);
}

#[test]
fn a_failure_that_retrying_cannot_fix_stops_at_once() {
    let clock = FakeClock::new();
    let attempts = Cell::new(0);
    let result = end_with_retry(&clock, Duration::from_secs(60), &mut |_| {
        attempts.set(attempts.get() + 1);
        Err(failing("invalid", false))
    });
    assert_eq!(result.unwrap_err(), "invalid");
    assert_eq!(attempts.get(), 1);
    assert_eq!(clock.slept.get(), Duration::ZERO);
}

#[test]
fn a_late_attempt_never_waits_longer_than_what_is_left() {
    let clock = FakeClock::new();
    let timeouts = RefCell::new(Vec::new());
    let _ = end_with_retry(&clock, Duration::from_secs(45), &mut |timeout| {
        timeouts.borrow_mut().push(timeout);
        clock.now.set(clock.now.get() + timeout);
        Err(failing("slow", true))
    });
    // 30 s, 1 s of sleep, then the 14 s that remain.
    assert_eq!(
        *timeouts.borrow(),
        [Duration::from_secs(30), Duration::from_secs(14)]
    );
}

// ---- the end block ----------------------------------------------------------------------------------------------

fn facts<'a>(exit: RunExit, json: bool) -> render::RunFacts<'a> {
    render::RunFacts {
        run_id: "01RUNID",
        label: "demo",
        agent: "claude",
        start_snapshot: "01START",
        exit,
        duration: Duration::from_millis(12_400),
        quiet: false,
        json,
    }
}

#[test]
fn the_end_block_names_the_run_the_snapshots_the_undo_command_and_the_limits() {
    let mut e = ended();
    e.changed_paths = 4;
    e.auto_paths = 3;
    e.contested_paths = 1;
    e.contested_sample = vec![engram_rpc::ContestedPath {
        path: "shared.txt".into(),
        reason: "also changed during run 01OTHER".into(),
    }];
    let text = render::run_end(&facts(RunExit::Exited { code: 3 }, false), &e);
    for needle in [
        "engram run: finished (exit 3) in 12.4s",
        "run       01RUNID   label \"demo\"   agent claude",
        "snapshots start 01START  end S",
        "4 path(s) between the two snapshots; 3 would be restored automatically, 1 contested",
        "contested shared.txt (also changed during run 01OTHER)",
        "undo      engram restore --before 01RUNID --dry-run",
        "engram adapters",
        "attribution is by time window",
    ] {
        assert!(text.contains(needle), "{needle}:\n{text}");
    }
}

#[test]
fn the_end_block_says_so_when_contested_paths_are_not_known_yet() {
    let mut e = ended();
    e.changed_paths = 2;
    e.overlap_pending = vec!["01OTHER".into()];
    let text = render::run_end(&facts(RunExit::Exited { code: 0 }, false), &e);
    assert!(
        text.contains("contested paths unknown until run 01OTHER finishes"),
        "{text}"
    );
    assert!(!text.contains("would be restored automatically"), "{text}");
}

#[test]
fn the_end_block_describes_a_signal_and_a_missing_end_snapshot() {
    let mut e = ended();
    e.end_snapshot = None;
    let text = render::run_end(&facts(RunExit::Signaled { signal: 15 }, false), &e);
    assert!(text.contains("killed by signal 15 (SIGTERM)"), "{text}");
    assert!(text.contains("end none"), "{text}");
    assert!(
        !text.contains("undo      engram restore"),
        "no undo without an end snapshot: {text}"
    );
    let failure = render::run_end_failure("disk full");
    assert!(
        failure.contains("disk full") && failure.contains("restore --before"),
        "{failure}"
    );
}

#[test]
fn the_json_form_is_one_object_with_the_exit_status_and_the_daemons_summary() {
    let text = render::run_end(&facts(RunExit::Exited { code: 3 }, true), &ended());
    assert_eq!(text.lines().count(), 1);
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["run"]["id"], "01RUNID");
    assert_eq!(v["run"]["exit_code"], 3);
    assert_eq!(v["run"]["duration_ms"], 12_400);
    assert_eq!(v["run"]["result"]["state"], "exited");
}

#[test]
fn the_supervisors_production_code_has_no_debug_formatting_unwrap_expect_or_print_macros() {
    // `{:?}` on a `Command` or an argument vector prints every argument; a panic from `unwrap` or
    // `expect` with a formatted message can too; `eprintln!` panics when stderr is closed and
    // `println!` would write to stdout, which `engram run` keeps empty. The production half of
    // this file (before its test module) contains none of them; comment lines are skipped.
    let source = include_str!("../supervise.rs");
    let production = source.split("#[cfg(test)]").next().unwrap_or(source);
    for (n, line) in production.lines().enumerate() {
        let code = line.trim_start();
        if code.starts_with("//") {
            continue;
        }
        for banned in [
            ":?}",
            ".unwrap()",
            ".expect(",
            "eprintln!",
            "println!",
            "dbg!",
        ] {
            assert!(
                !code.contains(banned),
                "supervise.rs:{} uses {banned}: {code}",
                n + 1
            );
        }
    }
}
