//! `engram run`, against the real `engram` and `engramd` binaries.
//!
//! Groups: basics, no adapter, stdio, daemon and attach, constraints. Signals are in
//! `run_signals.rs`, the secret and sync proofs in `run_sync.rs`, pty tests in `run_tty.rs`.
//! Every test uses a scratch repository and a scratch `ENGRAM_STATE_DIR`.

mod harness;

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use harness::Harness;
use harness::runs::{
    attached, commit_base, count, engram_run, engram_run_in, git_state, markers, path_of, show,
    status_porcelain, wait_file, wait_snippet,
};
use serde_json::Value;

// ---------------------------------------------------------------------------------------------
// Basics
// ---------------------------------------------------------------------------------------------

fn no_daemon_was_started(h: &Harness) {
    assert!(
        h.daemon_pid().is_none() && !h.state().join("daemon.sock").exists(),
        "the daemon must not be contacted (or started) for this"
    );
}

#[test]
fn a_missing_command_or_a_missing_double_dash_is_a_usage_error_and_no_daemon_is_contacted() {
    let h = Harness::new();
    for args in [
        vec!["run"],
        vec!["run", "echo", "hi"],
        vec!["run", "--label", "x"],
    ] {
        let (stdout, stderr, code) = h.engram_code(&args);
        assert_eq!(code, Some(2), "{args:?}: {stderr}");
        assert!(stdout.is_empty(), "{args:?}: {stdout}");
    }
    no_daemon_was_started(&h);
}

#[test]
fn bad_flag_values_are_usage_errors_before_anything_is_contacted() {
    let h = Harness::new();
    let long_agent = "a".repeat(65);
    let long_label = "l".repeat(201);
    for flags in [
        vec!["--label", ""],
        vec!["--label", "   "],
        vec!["--label", long_label.as_str()],
        vec!["--agent", ""],
        vec!["--agent", long_agent.as_str()],
        vec!["--agent", "bad\u{7}name"],
    ] {
        let ran = engram_run(&h, &flags, &["true"]);
        assert_eq!(ran.code, Some(2), "{flags:?}: {}", ran.stderr);
        assert!(ran.stdout.is_empty());
        assert!(ran.stderr.contains("engram run: --"), "{}", ran.stderr);
    }
    no_daemon_was_started(&h);
}

#[test]
fn help_documents_the_exit_codes_the_limits_and_the_scanner_warning() {
    let h = Harness::new();
    let (out, _, code) = h.engram_code(&["run", "--help"]);
    assert_eq!(code, Some(0));
    for needle in [
        "Exit status",
        "125",
        "126",
        "127",
        "128+N",
        "no pty",
        "no output capture",
        "scans the repository twice",
        "secret scanner",
        "-p",
        "nohup engram run -- job",
        "engram run -- nohup job",
        "--record-args",
        "attribution is by time window",
    ] {
        assert!(
            out.to_lowercase().contains(&needle.to_lowercase()),
            "--help should mention {needle:?}:\n{out}"
        );
    }
    no_daemon_was_started(&h);
}

#[test]
fn exit_codes_follow_the_child_and_a_signal_gives_128_plus_n() {
    let h = attached();
    let table: [(&str, i32); 4] = [
        ("exit 0", 0),
        ("exit 7", 7),
        ("kill -TERM $$", 143),
        ("kill -9 $$", 137),
    ];
    for (script, expected) in table {
        let ran = engram_run(&h, &["--quiet"], &["sh", "-c", script]);
        assert_eq!(ran.code, Some(expected), "{script}: {}", ran.stderr);
        assert!(ran.stdout.is_empty(), "{script}: {}", ran.stdout);
    }
    // Every one of them was recorded, with the right outcome.
    let intents = &h.json(&["list"])["intents"]["intents"];
    assert_eq!(intents.as_array().unwrap().len(), 4);
}

#[test]
fn a_child_killed_by_a_signal_is_recorded_signaled_with_an_end_snapshot() {
    let h = attached();
    let ran = engram_run(&h, &[], &["sh", "-c", "echo x > a.txt; kill -TERM $$"]);
    assert_eq!(ran.code, Some(143), "{}", ran.stderr);
    assert!(
        ran.stderr.contains("killed by signal 15 (SIGTERM)"),
        "{}",
        ran.stderr
    );
    let run = show(&h, &ran.run_id())["run"].clone();
    assert_eq!(run["state"], "signaled");
    assert_eq!(run["exit_signal"], 15);
    assert!(run["end_snapshot"].is_string(), "{run}");
    assert_eq!(run["changed_paths"], 1);
}

#[test]
fn a_command_that_is_not_found_or_not_executable_exits_127_or_126_and_records_nothing() {
    let h = attached();
    h.write("noexec", "#!/bin/sh\necho hi\n"); // no execute bit
    h.git(&["add", "noexec"]);

    let ran = engram_run(&h, &[], &["definitely-not-a-command-xyz"]);
    assert_eq!(ran.code, Some(127), "{}", ran.stderr);
    assert!(ran.stderr.contains("command not found"), "{}", ran.stderr);
    assert!(ran.stdout.is_empty());

    let ran = engram_run(&h, &[], &["./noexec"]);
    assert_eq!(ran.code, Some(126), "{}", ran.stderr);
    assert!(ran.stderr.contains("permission denied"), "{}", ran.stderr);

    let intents = &h.json(&["list"])["intents"]["intents"];
    assert!(intents.as_array().unwrap().is_empty(), "{intents}");
}

#[test]
fn nothing_is_recorded_or_started_for_a_command_that_is_not_found_even_without_a_daemon() {
    let h = Harness::new();
    let ran = engram_run(&h, &[], &["definitely-not-a-command-xyz"]);
    assert_eq!(ran.code, Some(127));
    no_daemon_was_started(&h);
}

#[test]
fn label_and_agent_default_to_the_command_name_and_can_be_given() {
    let h = attached();
    let plain = engram_run(&h, &["--quiet"], &["true"]);
    let given = engram_run(
        &h,
        &["--quiet", "--label", "my label", "--agent", "Bot"],
        &["true"],
    );
    assert_eq!(plain.code, Some(0));
    assert_eq!(given.code, Some(0));

    let intents = h.json(&["list"])["intents"]["intents"].clone();
    let by_title = |t: &str| {
        intents
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["title"] == t)
            .unwrap_or_else(|| panic!("no intent titled {t}: {intents}"))
            .clone()
    };
    assert_eq!(by_title("true")["agent"], "true");
    assert_eq!(by_title("my label")["agent"], "Bot");
    assert_eq!(by_title("my label")["kind"], "run");
    assert_eq!(by_title("my label")["confidence"], 50);
}

#[test]
fn show_describes_the_run_with_argv0_argc_exit_and_both_snapshots() {
    let h = attached();
    let ran = engram_run(
        &h,
        &["--quiet"],
        &["sh", "-c", "echo changed > a.txt; exit 3"],
    );
    assert_eq!(ran.code, Some(3));
    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let detail = show(&h, &id);
    let run = &detail["run"];
    assert_eq!(run["argv0"], "sh");
    assert_eq!(run["argc"], 3, "sh -c 'exit 3' is three words");
    assert_eq!(run["exit_code"], 3);
    assert_eq!(run["state"], "exited");
    assert_eq!(run["cwd_rel"], "");
    let start = detail["summary"]["before_snapshot"].as_str().unwrap();
    let end = run["end_snapshot"].as_str().unwrap();
    assert_ne!(start, end);

    // And in words.
    let text = h.ok(&["show", &id]);
    for needle in ["run", "sh", "exit 3", start, end] {
        assert!(
            text.contains(needle),
            "show should mention {needle}:\n{text}"
        );
    }
}

#[test]
fn quiet_hides_the_summary_but_not_a_refusal() {
    let h = attached();
    let ran = engram_run(&h, &["--quiet"], &["sh", "-c", "exit 3"]);
    assert_eq!(ran.code, Some(3));
    assert!(ran.stdout.is_empty());
    assert!(!ran.stderr.contains("snapshots start"), "{}", ran.stderr);

    let ran = engram_run(&h, &["--quiet"], &["definitely-not-a-command-xyz"]);
    assert_eq!(ran.code, Some(127));
    assert!(ran.stderr.contains("command not found"), "{}", ran.stderr);

    // Without --quiet the summary is there.
    let ran = engram_run(&h, &[], &["sh", "-c", "exit 3"]);
    assert!(ran.stderr.contains("finished (exit 3)"), "{}", ran.stderr);
}

#[test]
fn the_summary_names_the_snapshots_the_undo_command_and_the_limits() {
    let h = attached();
    let ran = engram_run(
        &h,
        &["--label", "demo"],
        &["sh", "-c", "echo changed > a.txt; echo new > b.txt"],
    );
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let id = ran.run_id();
    for needle in [
        "engram run: finished (exit 0)",
        "label \"demo\"",
        "snapshots start",
        "2 path(s) between the two snapshots; 2 would be restored automatically, 0 contested",
        &format!("engram restore --before {id} --dry-run"),
        "attribution is by time window",
    ] {
        assert!(ran.stderr.contains(needle), "{needle}:\n{}", ran.stderr);
    }
}

// ---------------------------------------------------------------------------------------------
// No adapter
// ---------------------------------------------------------------------------------------------

#[test]
fn without_any_session_adapter_a_script_is_a_run_and_restore_before_it_reverts_exactly_its_files() {
    let empty = tempfile::tempdir().unwrap();
    let h = Harness::new().with_env("CLAUDE_CONFIG_DIR", empty.path());
    h.write("a.txt", "base a\n");
    h.write("b.txt", "base b\n");
    h.write("c.txt", "base c\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
    h.ok(&["init"]);
    // Before the run: an unrelated file the user has open.
    h.write("mine.txt", "mine, before\n");

    let ran = engram_run(
        &h,
        &["--quiet"],
        &["sh", "-c", "echo A > a.txt; echo B > b.txt"],
    );
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    h.write("later.txt", "mine, after\n");

    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(show(&h, &id)["run"]["changed_paths"], 2);

    h.ok(&["restore", "--before", &id, "--yes"]);
    assert_eq!(h.read("a.txt"), "base a\n");
    assert_eq!(h.read("b.txt"), "base b\n");
    assert_eq!(h.read("c.txt"), "base c\n");
    assert_eq!(h.read("mine.txt"), "mine, before\n", "unrelated, untouched");
    assert_eq!(h.read("later.txt"), "mine, after\n", "unrelated, untouched");

    h.ok(&["undo"]);
    assert_eq!(h.read("a.txt"), "A\n");
    assert_eq!(h.read("b.txt"), "B\n");
    assert_eq!(h.read("mine.txt"), "mine, before\n");
    assert_eq!(h.read("later.txt"), "mine, after\n");
}

#[test]
fn a_run_that_changed_nothing_is_refused_by_restore_and_nothing_is_deleted() {
    let h = attached();
    h.write("keep.txt", "keep\n");
    let ran = engram_run(&h, &["--quiet"], &["true"]);
    assert_eq!(ran.code, Some(0));
    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, stderr, code) = h.engram_code(&["restore", "--before", &id, "--yes"]);
    assert_ne!(code, Some(0));
    assert!(stderr.contains("recorded no file changes"), "{stderr}");
    assert_eq!(h.read("keep.txt"), "keep\n");
}

// ---------------------------------------------------------------------------------------------
// Stdio
// ---------------------------------------------------------------------------------------------

/// Run `cmd` with `input` on stdin, collecting stdout, stderr and the exit code.
fn through(mut cmd: Command, input: &[u8]) -> (Vec<u8>, Vec<u8>, Option<i32>) {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut stdin = child.stdin.take().unwrap();
    let data = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut v = Vec::new();
        stdout.read_to_end(&mut v).unwrap();
        v
    });
    let err = std::thread::spawn(move || {
        let mut v = Vec::new();
        stderr.read_to_end(&mut v).unwrap();
        v
    });
    let status = child.wait().unwrap();
    writer.join().unwrap();
    (
        out.join().unwrap(),
        err.join().unwrap(),
        harness::shell_code(status),
    )
}

const MIB: usize = 1 << 20;

#[test]
fn child_stdio_is_byte_identical_with_and_without_engram_run() {
    let h = attached();
    // 1 MiB on stdin echoed to stdout, then 1 MiB on stderr, then 1 MiB more on stdout.
    let script = "cat; yes eeeeeeeeeeeeeeeeeeeeeeeeeeeeeee | head -c 1048576 >&2; \
                  yes ooooooooooooooooooooooooooooooo | head -c 1048576";
    let input: Vec<u8> = (0..MIB)
        .map(|i| u8::try_from(i * 7 % 251).unwrap())
        .collect();

    let mut direct = Command::new("sh");
    direct.args(["-c", script]).current_dir(h.path());
    let (d_out, d_err, d_code) = through(direct, &input);

    let mut wrapped = h.engram_command(&["run", "--quiet", "--", "sh", "-c", script]);
    wrapped.current_dir(h.path());
    let (w_out, w_err, w_code) = through(wrapped, &input);

    assert_eq!(d_code, Some(0));
    assert_eq!(w_code, Some(0));
    assert_eq!(d_out.len(), 2 * MIB);
    assert_eq!(d_err.len(), MIB);
    assert!(
        w_out == d_out,
        "stdout differs ({} vs {} bytes)",
        w_out.len(),
        d_out.len()
    );
    assert!(
        w_err == d_err,
        "stderr differs ({} vs {} bytes)",
        w_err.len(),
        d_err.len()
    );
}

#[test]
fn isatty_answers_are_the_same_with_and_without_engram_run() {
    let h = attached();
    let script = "for fd in 0 1 2; do if [ -t $fd ]; then echo tty; else echo notty; fi; done";
    let mut direct = Command::new("sh");
    direct.args(["-c", script]);
    let d = through(direct, b"");

    let mut wrapped = h.engram_command(&["run", "--quiet", "--", "sh", "-c", script]);
    wrapped.current_dir(h.path());
    let w = through(wrapped, b"");

    assert_eq!(String::from_utf8_lossy(&d.0), "notty\nnotty\nnotty\n");
    assert_eq!(w.0, d.0);
}

#[test]
fn engrams_own_stdout_is_empty_on_success_failure_and_json() {
    let h = attached();
    for script in ["echo changed > a.txt", "exit 3"] {
        let ran = engram_run(&h, &[], &["sh", "-c", script]);
        assert!(ran.stdout.is_empty(), "{script}: {:?}", ran.stdout);
        assert!(!ran.stderr.is_empty(), "the summary goes to stderr");
    }
    // `--json` is a global flag: the summary is one JSON object on stderr, stdout stays empty.
    let (stdout, stderr, code) = h.engram_code(&[
        "--json",
        "run",
        "--",
        "sh",
        "-c",
        "echo again > a.txt; exit 4",
    ]);
    assert_eq!(code, Some(4));
    assert!(stdout.is_empty(), "{stdout:?}");
    let summary: Value = stderr
        .lines()
        .rev()
        .find(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).expect("the summary is JSON"))
        .unwrap_or_else(|| panic!("no JSON summary on stderr:\n{stderr}"));
    assert_eq!(summary["run"]["exit_code"], 4);
    assert_eq!(summary["run"]["result"]["changed_paths"], 1);
    assert!(summary["run"]["id"].is_string());
    // A refusal under --json is still stderr only.
    let (stdout, _, code) = h.engram_code(&["--json", "run", "--", "definitely-not-a-command-xyz"]);
    assert_eq!(code, Some(127));
    assert!(stdout.is_empty(), "{stdout:?}");
}

#[test]
fn a_hundred_mebibytes_of_child_output_do_not_grow_the_supervisor() {
    let h = attached();
    let mut child = h
        .engram_command(&[
            "run",
            "--quiet",
            "--",
            "sh",
            "-c",
            "yes | head -c 104857600",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    let pid = child.id();
    let mut peak_kib = 0u64;
    let deadline = Instant::now() + Duration::from_secs(120);
    let code = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break harness::shell_code(status);
        }
        assert!(Instant::now() < deadline, "the run did not finish");
        let rss = Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<u64>()
                    .ok()
            });
        peak_kib = peak_kib.max(rss.unwrap_or(0));
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(code, Some(0));
    assert!(peak_kib > 0, "the sampler never saw the process");
    assert!(
        peak_kib < 64 * 1024,
        "supervisor peak RSS {peak_kib} KiB: it must not buffer the child's output"
    );
}

#[test]
fn a_closed_stderr_does_not_change_the_childs_result() {
    let h = attached();
    let inner = h.engram_command(&["run", "--", "sh", "-c", "echo ran > ran.marker; exit 5"]);
    let mut sh = Command::new("sh");
    sh.arg("-c")
        .arg("exec 2>&-; exec \"$0\" \"$@\"")
        .arg(inner.get_program())
        .args(inner.get_args())
        .current_dir(h.path());
    for (k, v) in inner.get_envs() {
        match v {
            Some(v) => sh.env(k, v),
            None => sh.env_remove(k),
        };
    }
    let out = sh.output().expect("run");
    assert_eq!(harness::shell_code(out.status), Some(5));
    assert!(out.stdout.is_empty());
    assert_eq!(h.read("ran.marker"), "ran\n", "the command ran");
}

#[test]
fn the_childs_environment_is_the_supervisors_with_nothing_added() {
    let h = attached();
    let markers = markers();
    let child_env = path_of(&markers, "child.env");
    let script = format!("env | sort > '{}'", child_env.display());

    // The same script run directly, under the environment `engram` is given.
    let direct_env = path_of(&markers, "direct.env");
    let template = h.engram_command(&["--version"]);
    let mut plain = Command::new("sh");
    plain
        .args(["-c", &format!("env | sort > '{}'", direct_env.display())])
        .current_dir(h.path());
    for (k, v) in template.get_envs() {
        if let Some(v) = v {
            plain.env(k, v);
        }
    }
    assert!(plain.status().unwrap().success());

    let ran = engram_run(
        &h,
        &["--quiet", "--agent", "envcheck"],
        &["sh", "-c", &script],
    );
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);

    let strip = |text: String| -> Vec<String> {
        text.lines()
            // The shell sets these itself.
            .filter(|l| !l.starts_with("_=") && !l.starts_with("SHLVL=") && !l.starts_with("PWD="))
            .map(str::to_owned)
            .collect()
    };
    let child = strip(std::fs::read_to_string(&child_env).unwrap());
    let direct = strip(std::fs::read_to_string(&direct_env).unwrap());
    // Equality is the whole claim: nothing added (no ENGRAM_RUN_ID or the like), nothing removed.
    assert_eq!(
        child, direct,
        "engram run must not change the child's environment"
    );
}

// ---------------------------------------------------------------------------------------------
// Daemon, attach, snapshots
// ---------------------------------------------------------------------------------------------

fn attach_notices(stderr: &str) -> usize {
    stderr.matches("engram run: attaching").count()
}

#[test]
fn a_never_attached_repository_is_attached_with_one_notice_and_sync_stays_off() {
    let h = Harness::new();
    commit_base(&h);

    let first = engram_run(&h, &["--quiet"], &["true"]);
    assert_eq!(first.code, Some(0), "{}", first.stderr);
    assert_eq!(attach_notices(&first.stderr), 1, "{}", first.stderr);

    let status = h.json(&["status"]);
    assert_eq!(status["status"][0]["watching"], true, "{status}");

    let second = engram_run(&h, &["--quiet"], &["true"]);
    assert_eq!(attach_notices(&second.stderr), 0, "{}", second.stderr);

    let sync = h.json(&["sync", "status"])["sync_status"].clone();
    assert_eq!(sync["mode"], "local");
    assert!(
        sync["repos"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["enabled"] == false),
        "attaching through a run must not opt the repository in to sync: {sync}"
    );
}

#[test]
fn a_detached_repository_is_attached_again() {
    let h = attached();
    h.ok(&["detach"]);
    let ran = engram_run(&h, &["--quiet"], &["sh", "-c", "echo x > a.txt"]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(attach_notices(&ran.stderr), 1, "{}", ran.stderr);
    assert_eq!(h.json(&["status"])["status"][0]["watching"], true);
    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(show(&h, &id)["run"]["changed_paths"], 1);
}

#[test]
fn a_run_started_in_a_subdirectory_records_where() {
    let h = attached();
    std::fs::create_dir(h.path().join("sub")).unwrap();
    let ran = engram_run_in(
        &h,
        &h.path().join("sub"),
        &["--quiet"],
        &["sh", "-c", "echo x > ../a.txt"],
    );
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let run = show(&h, &id)["run"].clone();
    assert_eq!(run["cwd_rel"], "sub");
    assert_eq!(
        run["changed_paths"], 1,
        "the whole repository is scanned, not the cwd"
    );
}

#[test]
fn a_directory_that_is_not_a_repository_is_refused_with_125_and_the_command_does_not_run() {
    let h = Harness::new();
    let plain = tempfile::tempdir().unwrap();
    let marker = plain.path().join("ran.marker");
    let ran = engram_run_in(
        &h,
        plain.path(),
        &[],
        &["sh", "-c", &format!("touch '{}'", marker.display())],
    );
    assert_eq!(ran.code, Some(125), "{}", ran.stderr);
    assert!(
        ran.stderr.contains("The command was NOT run"),
        "{}",
        ran.stderr
    );
    assert!(!marker.exists(), "the command must not have run");
    assert!(ran.stdout.is_empty());
}

#[test]
fn an_unborn_branch_behaves_as_attach_does_today() {
    // Pins whatever `engram init` does in a repository with no commit: the run follows it.
    let init = Harness::new();
    let (_, _, init_code) = init.engram_code(&["init"]);

    let h = Harness::new();
    let marker = h.path().join("ran.marker");
    let ran = engram_run(&h, &["--quiet"], &["sh", "-c", "touch ran.marker"]);
    if init_code == Some(0) {
        assert_eq!(ran.code, Some(0), "{}", ran.stderr);
        assert!(marker.exists());
    } else {
        assert_eq!(ran.code, Some(125), "{}", ran.stderr);
        assert!(!marker.exists(), "refused, so the command did not run");
    }
}

#[test]
fn an_unwritable_state_directory_is_refused_with_125_and_the_command_does_not_run() {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new();
    commit_base(&h);
    let locked = tempfile::tempdir().unwrap();
    std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let marker = h.path().join("ran.marker");

    let mut cmd = h.engram_command(&["run", "--", "sh", "-c", "touch ran.marker"]);
    cmd.env("ENGRAM_STATE_DIR", locked.path().join("state"));
    let out = cmd.output().unwrap();
    let code = harness::shell_code(out.status);
    let stderr = String::from_utf8_lossy(&out.stderr);

    std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(code, Some(125), "{stderr}");
    assert!(stderr.contains("The command was NOT run"), "{stderr}");
    assert!(!marker.exists());
    assert!(out.stdout.is_empty());
}

#[test]
fn a_repository_that_cannot_take_a_snapshot_is_refused_with_125_and_the_command_does_not_run() {
    use std::os::unix::fs::PermissionsExt;
    let h = attached();
    // From here on nothing can be written to the object store.
    let objects = h.path().join(".git/objects");
    let make_read_only = |writable: bool| {
        let mut stack = vec![objects.clone()];
        while let Some(dir) = stack.pop() {
            let mode = if writable { 0o755 } else { 0o555 };
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                if entry.path().is_dir() {
                    stack.push(entry.path());
                }
            }
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).ok();
        }
    };
    make_read_only(false);
    let ran = engram_run(&h, &[], &["sh", "-c", "touch ran.marker"]);
    make_read_only(true);

    assert_eq!(ran.code, Some(125), "{}", ran.stderr);
    assert!(
        ran.stderr.contains("The command was NOT run"),
        "{}",
        ran.stderr
    );
    assert!(!h.exists("ran.marker"), "the command must not have run");
}

#[test]
fn the_end_snapshot_contains_a_file_written_immediately_before_exit_twenty_times_in_twenty() {
    let h = attached();
    for i in 0..20 {
        let ran = engram_run(
            &h,
            &["--quiet"],
            &["sh", "-c", &format!("echo {i} > a.txt")],
        );
        assert_eq!(ran.code, Some(0), "run {i}: {}", ran.stderr);
        let id = h.json(&["list"])["intents"]["intents"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let detail = show(&h, &id);
        assert_eq!(
            detail["run"]["changed_paths"], 1,
            "run {i}: the write just before exit is in the end snapshot: {detail}"
        );
        assert_eq!(detail["paths"][0]["path"], "a.txt");
    }
}

#[test]
fn a_daemon_killed_mid_run_does_not_change_the_childs_exit_code_and_the_run_is_still_closed() {
    let h = attached();
    let m = markers();
    let script = format!(
        "echo during > a.txt; touch '{started}'; {wait}; exit 4",
        started = path_of(&m, "started").display(),
        wait = wait_snippet(&path_of(&m, "go")),
    );
    let mut run = h.spawn_engram(&["run", "--", "sh", "-c", &script]);
    assert!(
        wait_file(&path_of(&m, "started"), 30),
        "{}",
        run.stderr_text()
    );

    let daemon = h.daemon_pid().expect("daemon running");
    harness::send_signal(daemon, nix::sys::signal::Signal::SIGKILL);
    std::fs::write(path_of(&m, "go"), b"").unwrap();

    let code = run
        .wait_exit(Duration::from_secs(90))
        .expect("engram run exits");
    let stderr = run.stderr_text();
    assert_eq!(code, Some(4), "{stderr}");
    assert!(
        stderr.contains("finished (exit 4)"),
        "the summary is honest: {stderr}"
    );

    // The restarted daemon has the run, closed.
    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let run = show(&h, &id)["run"].clone();
    assert_eq!(run["state"], "exited", "{run}");
    assert_eq!(run["exit_code"], 4);
}

#[test]
fn engram_stop_during_a_run_is_survived() {
    let h = attached();
    let m = markers();
    let script = format!(
        "touch '{started}'; {wait}; echo after > a.txt; exit 6",
        started = path_of(&m, "started").display(),
        wait = wait_snippet(&path_of(&m, "go")),
    );
    let mut run = h.spawn_engram(&["run", "--", "sh", "-c", &script]);
    assert!(
        wait_file(&path_of(&m, "started"), 30),
        "{}",
        run.stderr_text()
    );
    h.ok(&["stop"]);
    std::fs::write(path_of(&m, "go"), b"").unwrap();

    let code = run
        .wait_exit(Duration::from_secs(90))
        .expect("engram run exits");
    let stderr = run.stderr_text();
    assert_eq!(code, Some(6), "{stderr}");
    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let run = show(&h, &id)["run"].clone();
    assert_eq!(run["state"], "exited", "{run}");
    assert_eq!(
        run["changed_paths"], 1,
        "the end snapshot saw the write: {run}"
    );
}

#[test]
fn a_daemon_that_closes_the_socket_on_the_new_call_gets_the_stop_message_not_a_hang() {
    // A daemon older than this `engram` cannot parse `run_begin` and drops the connection.
    use harness::stub_daemon::{Step, StubDaemon, repo_info};
    let h = Harness::new();
    commit_base(&h);
    let root = h.path().display().to_string();
    let stub = StubDaemon::start(move |method, _| match method {
        "repo_status" => Step::reply(engram_rpc::Response::Status(vec![repo_info(&root)])),
        _ => Step::Close,
    });
    let started = Instant::now();
    let out = h
        .engram_command(&["run", "--", "sh", "-c", "touch ran.marker"])
        .env("ENGRAM_STATE_DIR", stub.state())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(harness::shell_code(out.status), Some(125), "{stderr}");
    assert!(stderr.contains("older than this `engram`"), "{stderr}");
    assert!(stderr.contains("engram stop"), "{stderr}");
    assert!(stderr.contains("The command was NOT run"), "{stderr}");
    assert!(!h.exists("ran.marker"));
    assert!(started.elapsed() < Duration::from_secs(20));
}

// ---------------------------------------------------------------------------------------------
// Constraints: HEAD, the index, the stash and the other refs stay yours
// ---------------------------------------------------------------------------------------------

#[test]
fn a_run_an_undo_and_a_detached_head_run_leave_head_index_stash_and_refs_alone() {
    let h = attached();
    h.git(&["branch", "side"]);
    let before = git_state(&h);

    let ran = engram_run(
        &h,
        &["--quiet"],
        &["sh", "-c", "echo changed > a.txt; echo new > b.txt"],
    );
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(git_state(&h), before, "after a run");
    assert_eq!(
        status_porcelain(&h)
            .lines()
            .filter(|l| !l.starts_with('#'))
            .count(),
        2,
        "git sees the child's two changes and nothing else: {}",
        status_porcelain(&h)
    );

    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.ok(&["restore", "--before", &id, "--yes"]);
    assert_eq!(git_state(&h), before, "after a restore");
    h.ok(&["undo"]);
    assert_eq!(git_state(&h), before, "after an undo");

    // A detached HEAD.
    h.git(&["checkout", "--quiet", "--detach"]);
    h.git(&["checkout", "--", "."]);
    h.git(&["clean", "-fdq"]);
    let detached = git_state(&h);
    let ran = engram_run(&h, &["--quiet"], &["sh", "-c", "echo again > a.txt"]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(git_state(&h), detached, "after a run on a detached HEAD");
}

#[test]
fn the_mcp_tool_list_is_unchanged_and_the_ui_still_binds_loopback_only() {
    let h = attached();
    let ran = engram_run(&h, &["--quiet"], &["true"]);
    assert_eq!(ran.code, Some(0));

    // tools/list, as an MCP host would ask.
    let mut cmd = h.engram_command(&["mcp"]);
    let mut child = cmd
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
    let reply: Value = serde_json::from_str(text.lines().next().unwrap_or("{}"))
        .unwrap_or_else(|e| panic!("not json: {e}\n{text}"));
    let mut names: Vec<String> = reply["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools in {reply}"))
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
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
        .map(str::to_owned),
        "no run or rewind tool may appear in the MCP list"
    );

    let addr = std::fs::read_to_string(h.state().join("ui.addr")).expect("ui.addr");
    assert!(
        addr.trim().starts_with("127.0.0.1:"),
        "the web UI binds loopback only: {addr}"
    );
}

#[test]
fn gc_keeps_the_start_and_end_snapshots_of_a_run() {
    let h = attached();
    let ran = engram_run(&h, &["--quiet"], &["sh", "-c", "echo changed > a.txt"]);
    assert_eq!(ran.code, Some(0));
    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let detail = show(&h, &id);
    let start = detail["summary"]["before_snapshot"]
        .as_str()
        .unwrap()
        .to_owned();
    let end = detail["run"]["end_snapshot"].as_str().unwrap().to_owned();

    // `--json` runs the sweep without asking.
    let swept = h.json(&["gc", "--keep-days", "0", "--thin-days", "0"]);
    assert!(swept.get("gc").is_some(), "{swept}");

    let snapshots = h.json(&["snapshots", "--limit", "500"]);
    let ids: Vec<&str> = snapshots["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert!(
        ids.contains(&start.as_str()),
        "start snapshot survives gc: {ids:?}"
    );
    assert!(
        ids.contains(&end.as_str()),
        "end snapshot survives gc: {ids:?}"
    );
    let (_, stderr, code) = h.engram_code(&["restore", "--before", &id, "--dry-run"]);
    assert_eq!(code, Some(0), "{stderr}");
}

#[test]
fn count_helper_sees_the_run_table() {
    // Keeps the shared helper honest: one run, one row.
    let h = attached();
    let ran = engram_run(&h, &["--quiet"], &["true"]);
    assert_eq!(ran.code, Some(0));
    assert_eq!(count(&h, "SELECT COUNT(*) FROM run"), 1);
}
