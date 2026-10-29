//! `engram run`, against the real `engram` and `engramd` binaries.
//!
//! Groups: basics, no adapter, stdio, daemon and attach, constraints. Signals are in
//! `run_signals.rs`, the secret and sync proofs in `run_sync.rs`, pty tests in `run_tty.rs`.
//! Every test uses a scratch repository and a scratch `ENGRAM_STATE_DIR`.

mod harness;

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use harness::claude::{SESSION, TranscriptBuilder, iso, now_iso};
use harness::runs::{
    attached, attached_with, commit_base, count, db, engram_run, engram_run_in, git_state, markers,
    path_of, run_id_in, show, status_porcelain, wait_file, wait_snippet, wait_watching,
};
use harness::{Harness, Spawned};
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

// ---------------------------------------------------------------------------------------------
// Attribution
// ---------------------------------------------------------------------------------------------

fn release(m: &tempfile::TempDir, name: &str) {
    std::fs::write(path_of(m, name), b"").unwrap();
}

fn spawn_run(h: &Harness, flags: &[&str], script: &str) -> Spawned {
    let mut args = vec!["run"];
    args.extend_from_slice(flags);
    args.extend_from_slice(&["--", "sh", "-c", script]);
    h.spawn_engram(&args)
}

fn contested_names(detail: &Value) -> Vec<String> {
    let mut v: Vec<String> = detail["run"]["contested"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap().to_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn two_overlapping_runs_contest_what_they_share_and_the_plan_says_so() {
    // The R-F1.12 scenario with real timing. A writes a.txt and, last, shared.txt. B starts
    // while A is running and writes b.txt and shared.txt. A ends first, B ends later with exit 3.
    let h = attached();
    let m = markers();
    let p = |n: &str| path_of(&m, n);

    let a_script = format!(
        "echo A > a.txt; touch '{}'; {}; echo A > shared.txt; exit 0",
        p("a_started").display(),
        wait_snippet(&p("go_a"))
    );
    let mut a = spawn_run(&h, &["--label", "A"], &a_script);
    assert!(wait_file(&p("a_started"), 30), "{}", a.stderr_text());

    let b_script = format!(
        "echo B > b.txt; echo B > shared.txt; touch '{}'; {}; exit 3",
        p("b_started").display(),
        wait_snippet(&p("go_b"))
    );
    let mut b = spawn_run(&h, &["--label", "B"], &b_script);
    assert!(wait_file(&p("b_started"), 30), "{}", b.stderr_text());

    // A ends first, while B is still running.
    release(&m, "go_a");
    assert_eq!(
        a.wait_exit(Duration::from_secs(60)),
        Some(Some(0)),
        "{}",
        a.stderr_text()
    );
    let a_stderr = a.stderr_text();
    let a_id = run_id_in(&a_stderr);
    assert!(
        a_stderr.contains("contested paths unknown until run"),
        "ambiguity is stated, not guessed: {a_stderr}"
    );
    assert!(
        a_stderr.contains("3 path(s) between the two snapshots"),
        "{a_stderr}"
    );

    // While B runs, A cannot say which of its paths are its own: the restore refuses.
    let (_, stderr, code) = h.engram_code(&["restore", "--before", &a_id, "--dry-run"]);
    assert_ne!(code, Some(0));
    assert!(stderr.contains("has not finished"), "{stderr}");

    release(&m, "go_b");
    assert_eq!(
        b.wait_exit(Duration::from_secs(60)),
        Some(Some(3)),
        "exit codes are independent"
    );
    let b_stderr = b.stderr_text();
    let b_id = run_id_in(&b_stderr);
    assert!(b_stderr.contains("finished (exit 3)"), "{b_stderr}");
    assert!(
        b_stderr.contains(
            "2 path(s) between the two snapshots; 0 would be restored automatically, 2 contested"
        ),
        "{b_stderr}"
    );

    // A: a.txt is its own; b.txt and shared.txt are contested.
    let detail = show(&h, &a_id);
    assert_eq!(
        contested_names(&detail),
        ["b.txt", "shared.txt"],
        "{detail}"
    );
    assert_eq!(detail["run"]["auto_paths"], 1);
    let (plan, stderr, code) = h.engram_code(&["restore", "--before", &a_id, "--dry-run"]);
    assert_eq!(code, Some(0), "{stderr}");
    let (restored, contested) = plan
        .split_once("contested and will NOT be restored")
        .unwrap_or_else(|| panic!("the plan lists the contested paths:\n{plan}"));
    assert!(restored.contains("a.txt"), "{plan}");
    assert!(
        !restored.contains("b.txt") && !restored.contains("shared.txt"),
        "{plan}"
    );
    assert!(
        restored.contains("2 path(s) changed during this run are"),
        "{plan}"
    );
    for path in ["b.txt", "shared.txt"] {
        assert!(contested.contains(path), "{plan}");
    }
    assert!(
        contested.contains(&format!("also changed during run {b_id}")),
        "{plan}"
    );
    assert!(
        contested.contains(&format!(
            "To include one anyway:  engram restore --before {a_id} --paths"
        )),
        "{plan}"
    );
    assert!(plan.contains("Attribution is by time window"), "{plan}");

    // `--paths` includes a contested path, because the user chose it.
    let (plan, _, code) = h.engram_code(&[
        "restore",
        "--before",
        &a_id,
        "--paths",
        "shared.txt",
        "--dry-run",
    ]);
    assert_eq!(code, Some(0));
    assert!(plan.contains("shared.txt"), "{plan}");

    // B has nothing of its own: refused, both paths named.
    let (_, stderr, code) = h.engram_code(&["restore", "--before", &b_id, "--dry-run"]);
    assert_ne!(code, Some(0));
    assert!(
        stderr.contains("b.txt") && stderr.contains("shared.txt"),
        "the refusal names both contested paths: {stderr}"
    );
    // Nothing was touched by any of the dry runs.
    assert_eq!(h.read("a.txt"), "A\n");
    assert_eq!(h.read("b.txt"), "B\n");
}

#[test]
fn back_to_back_runs_on_one_file_are_not_contested_and_the_earlier_plan_warns() {
    let h = attached();
    let first = engram_run(&h, &["--quiet"], &["sh", "-c", "echo one > f.txt"]);
    assert_eq!(first.code, Some(0), "{}", first.stderr);
    let first_id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Later than the 3 s margin that keeps a run's own late-closing burst from counting.
    std::thread::sleep(Duration::from_millis(4500));
    let second = engram_run(&h, &["--quiet"], &["sh", "-c", "echo two > f.txt"]);
    assert_eq!(second.code, Some(0), "{}", second.stderr);
    assert!(
        h.poll(|h| count(h, "SELECT COUNT(*) FROM file_change WHERE path = 'f.txt'") >= 2),
        "the watcher recorded both writes"
    );

    let (plan, stderr, code) = h.engram_code(&["restore", "--before", &first_id, "--dry-run"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(plan.contains("f.txt"), "{plan}");
    assert!(plan.contains("changed again after this run"), "{plan}");
    assert!(
        !plan.contains("contested"),
        "sequential runs do not contest each other: {plan}"
    );
}

#[test]
fn a_file_saved_in_an_editor_during_the_run_is_left_out_of_a_run_restore() {
    // The watcher in this build never labels a write `editor_save` (only tests and the engine's
    // own bookkeeping do), so the row is written into a stopped daemon's index, then read back
    // through the real CLI.
    let h = attached();
    let ran = engram_run(
        &h,
        &["--quiet"],
        &["sh", "-c", "echo A > a.txt; echo B > b.txt"],
    );
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let pid = h.daemon_pid().unwrap();
    h.ok(&["stop"]);
    assert!(
        h.poll(|_| !harness::process_alive(pid)),
        "the daemon stopped"
    );
    let conn = rusqlite::Connection::open(h.state().join("engram.db")).unwrap();
    let (repo, started): (String, i64) = conn
        .query_row("SELECT repo_id, started_at FROM run", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    conn.execute(
        "INSERT INTO burst(id, repo_id, intent_id, attribution, opened_at, closed_at)
         VALUES ('01ARZ3NDEKTSV4RRFFQ69G5FAV', ?1, NULL, 'none', ?2, ?2)",
        rusqlite::params![repo, started + 1000],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, origin)
         VALUES ('01ARZ3NDEKTSV4RRFFQ69G5FAV', 'a.txt', ?1, ?2, 'modify', 'editor_save')",
        rusqlite::params![repo, started + 1000],
    )
    .unwrap();
    drop(conn);
    wait_watching(&h);

    assert_eq!(show(&h, &id)["run"]["editor_excluded_total"], 1);
    let (plan, stderr, code) = h.engram_code(&["restore", "--before", &id, "--dry-run"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(plan.contains("b.txt"), "{plan}");
    assert!(
        !plan.contains("a.txt"),
        "the human's save is never part of a run restore: {plan}"
    );
}

#[test]
fn a_path_an_mcp_agent_declared_during_the_run_stays_the_declared_intents() {
    let h = attached();
    let m = markers();
    let p = |n: &str| path_of(&m, n);
    let script = format!(
        "echo own > own.txt; touch '{}'; {}; exit 0",
        p("started").display(),
        wait_snippet(&p("go"))
    );
    let mut run = spawn_run(&h, &["--label", "R"], &script);
    assert!(wait_file(&p("started"), 30), "{}", run.stderr_text());
    // Let the run's own burst settle before the agent declares anything.
    assert!(h.poll(|h| count(h, "SELECT COUNT(*) FROM file_change WHERE path = 'own.txt'") >= 1));

    let declared = h.mcp_intent_begin("declared work");
    let declared_id = declared["result"]["structuredContent"]["intent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.write("mcp.txt", "from the agent\n");
    assert!(h.poll(|h| count(h, "SELECT COUNT(*) FROM file_change WHERE path = 'mcp.txt'") >= 1));
    h.mcp_intent_end(&declared_id);

    release(&m, "go");
    assert_eq!(
        run.wait_exit(Duration::from_secs(60)),
        Some(Some(0)),
        "{}",
        run.stderr_text()
    );
    let run_id = run_id_in(&run.stderr_text());

    let detail = show(&h, &run_id);
    let contested = detail["run"]["contested"].as_array().unwrap().clone();
    assert!(
        contested.iter().any(|c| c["path"] == "mcp.txt"
            && c["reason"]
                .as_str()
                .unwrap()
                .contains("declared by MCP intent")),
        "{detail}"
    );
    let (plan, stderr, code) = h.engram_code(&["restore", "--before", &run_id, "--dry-run"]);
    assert_eq!(code, Some(0), "{stderr}");
    let restored = plan.split("contested and will NOT").next().unwrap();
    assert!(
        restored.contains("own.txt") && !restored.contains("mcp.txt"),
        "{plan}"
    );

    // And the declared intent keeps its paths: its own restore is unchanged.
    let (plan, stderr, code) = h.engram_code(&["restore", "--before", &declared_id, "--dry-run"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(plan.contains("mcp.txt"), "{plan}");
}

// ---------------------------------------------------------------------------------------------
// Adapter link (Claude Code fixtures; every fixture string starts with FIXTURE)
// ---------------------------------------------------------------------------------------------

fn claude_harness(claude: &tempfile::TempDir) -> Harness {
    attached_with(Harness::new().with_env("CLAUDE_CONFIG_DIR", claude.path()))
}

fn intents_of(h: &Harness) -> Vec<Value> {
    h.json(&["list", "--limit", "200"])["intents"]["intents"]
        .as_array()
        .unwrap()
        .clone()
}

fn prompts_of(h: &Harness) -> Vec<Value> {
    intents_of(h)
        .into_iter()
        .filter(|i| i["source"] == "adapter")
        .collect()
}

fn adapters_twice(h: &Harness) {
    h.ok(&["adapters"]);
    h.ok(&["adapters"]);
}

/// A run of `agent` that stays open until `go`, started and with its supervisor's heartbeat alive.
fn open_run(h: &Harness, m: &tempfile::TempDir, agent: &str, tag: &str) -> Spawned {
    let started = path_of(m, &format!("{tag}_started"));
    let go = path_of(m, &format!("{tag}_go"));
    let script = format!("touch '{}'; {}", started.display(), wait_snippet(&go));
    let run = spawn_run(h, &["--agent", agent, "--label", tag], &script);
    assert!(wait_file(&started, 30), "{}", run.stderr_text());
    run
}

/// Wait long enough that a timestamp truncated to whole seconds is still after the run started.
fn after_the_start() {
    std::thread::sleep(Duration::from_millis(1300));
}

fn finish(run: &mut Spawned, m: &tempfile::TempDir, tag: &str) -> String {
    release(m, &format!("{tag}_go"));
    assert_eq!(
        run.wait_exit(Duration::from_secs(60)),
        Some(Some(0)),
        "{}",
        run.stderr_text()
    );
    run_id_in(&run.stderr_text())
}

/// The standard flow: a Claude run with three prompts appended while it runs.
struct Flow {
    h: Harness,
    claude: tempfile::TempDir,
    run_id: String,
    during: Vec<Value>,
}

fn three_prompts() -> Flow {
    let claude = tempfile::tempdir().unwrap();
    let h = claude_harness(&claude);
    let m = markers();
    let mut run = open_run(&h, &m, "claude", "run");
    after_the_start();

    let mut t = TranscriptBuilder::new(claude.path(), h.path(), SESSION);
    for (i, text) in ["FIXTURE one", "FIXTURE two", "FIXTURE three"]
        .iter()
        .enumerate()
    {
        t.user(&format!("FIXTURE-u{i}"), &now_iso(0), text);
        std::thread::sleep(Duration::from_millis(1100));
    }
    adapters_twice(&h);
    let during = intents_of(&h);

    let run_id = finish(&mut run, &m, "run");
    Flow {
        h,
        claude,
        run_id,
        during,
    }
}

#[test]
fn three_prompts_under_one_run_make_one_run_and_three_prompts() {
    let f = three_prompts();
    adapters_twice(&f.h);
    let all = intents_of(&f.h);
    assert_eq!(
        all.len(),
        4,
        "one run and three prompts, no duplicates: {all:?}"
    );
    assert_eq!(all.iter().filter(|i| i["kind"] == "run").count(), 1);
    let prompts = prompts_of(&f.h);
    assert_eq!(prompts.len(), 3);
    for p in &prompts {
        assert_eq!(
            p["in_run"],
            f.run_id.as_str(),
            "each prompt is in the run: {p}"
        );
        assert!(p.get("run_candidates").is_none());
    }
    let detail = show(&f.h, &f.run_id);
    assert_eq!(
        detail["run"]["linked_prompts"].as_array().unwrap().len(),
        3,
        "{detail}"
    );
    let text = f.h.ok(&["list", "--limit", "50"]);
    assert_eq!(
        text.matches(&format!("in run {}", f.run_id)).count(),
        3,
        "{text}"
    );
    drop(f.claude);
}

#[test]
fn adapter_sync_before_the_run_ends_then_after() {
    let f = three_prompts();
    // During the run: three prompts, each linked to the open run (provisionally).
    let run_during = f.during.iter().filter(|i| i["kind"] == "run").count();
    let prompts_during: Vec<&Value> = f
        .during
        .iter()
        .filter(|i| i["source"] == "adapter")
        .collect();
    assert_eq!(run_during, 1);
    assert_eq!(prompts_during.len(), 3);
    assert!(
        prompts_during
            .iter()
            .all(|p| p["in_run"] == f.run_id.as_str()),
        "{:?}",
        f.during
    );

    adapters_twice(&f.h);
    let after = intents_of(&f.h);
    let ids = |v: &[Value]| {
        let mut ids: Vec<String> = v
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(
        ids(&f.during),
        ids(&after),
        "the same intents before and after the run ended"
    );
    assert!(
        after
            .iter()
            .filter(|i| i["source"] == "adapter")
            .all(|p| p["in_run"] == f.run_id.as_str())
    );
    drop(f.claude);
}

#[test]
fn provisional_links_say_so_while_the_run_is_open() {
    let claude = tempfile::tempdir().unwrap();
    let h = claude_harness(&claude);
    let m = markers();
    let mut run = open_run(&h, &m, "claude", "run");
    after_the_start();
    let mut t = TranscriptBuilder::new(claude.path(), h.path(), SESSION);
    t.user("FIXTURE-u0", &now_iso(0), "FIXTURE one");
    adapters_twice(&h);

    let id = intents_of(&h).iter().find(|i| i["kind"] == "run").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let text = h.ok(&["show", &id]);
    assert!(text.contains("provisional"), "{text}");
    finish(&mut run, &m, "run");
    let text = h.ok(&["show", &id]);
    assert!(!text.contains("provisional"), "{text}");
}

#[test]
fn re_ingest_from_offset_zero_changes_nothing() {
    let f = three_prompts();
    adapters_twice(&f.h);
    let snapshot = |h: &Harness| -> Vec<(String, Option<String>, i64)> {
        let conn = db(h);
        let mut stmt = conn
            .prepare("SELECT id, session_id, started_at FROM intent ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let before = snapshot(&f.h);
    assert_eq!(before.len(), 4);

    // Forget how far the transcript was read, as if the file had been rewritten.
    let pid = f.h.daemon_pid().unwrap();
    f.h.ok(&["stop"]);
    assert!(f.h.poll(|_| !harness::process_alive(pid)));
    rusqlite::Connection::open(f.h.state().join("engram.db"))
        .unwrap()
        .execute("DELETE FROM adapter_cursor", [])
        .unwrap();
    wait_watching(&f.h);
    adapters_twice(&f.h);

    assert_eq!(
        snapshot(&f.h),
        before,
        "a full re-read creates, moves and renames nothing"
    );
    assert!(
        prompts_of(&f.h)
            .iter()
            .all(|p| p["in_run"] == f.run_id.as_str())
    );
    drop(f.claude);
}

#[test]
fn a_prompt_before_the_run_is_not_linked() {
    let claude = tempfile::tempdir().unwrap();
    let h = claude_harness(&claude);
    let mut t = TranscriptBuilder::new(claude.path(), h.path(), SESSION);
    t.user(
        "FIXTURE-early",
        &now_iso(-120),
        "FIXTURE earlier session work",
    );

    let m = markers();
    let mut run = open_run(&h, &m, "claude", "run");
    after_the_start();
    t.user("FIXTURE-inside", &now_iso(0), "FIXTURE inside the run");
    adapters_twice(&h);
    let run_id = finish(&mut run, &m, "run");

    let prompts = prompts_of(&h);
    assert_eq!(prompts.len(), 2);
    let early = prompts
        .iter()
        .find(|p| p["title"].as_str().unwrap().contains("earlier"))
        .unwrap();
    let inside = prompts
        .iter()
        .find(|p| p["title"].as_str().unwrap().contains("inside"))
        .unwrap();
    assert!(
        early.get("in_run").is_none() && early.get("run_candidates").is_none(),
        "{early}"
    );
    assert_eq!(inside["in_run"], run_id.as_str());
}

#[test]
fn a_prompt_in_two_overlapping_claude_runs_is_ambiguous_and_unlinked() {
    let claude = tempfile::tempdir().unwrap();
    let h = claude_harness(&claude);
    let m = markers();
    let mut one = open_run(&h, &m, "claude", "one");
    let mut two = open_run(&h, &m, "claude", "two");
    after_the_start();
    let mut t = TranscriptBuilder::new(claude.path(), h.path(), SESSION);
    t.user("FIXTURE-both", &now_iso(0), "FIXTURE inside two runs");
    adapters_twice(&h);
    let id_one = finish(&mut one, &m, "one");
    let id_two = finish(&mut two, &m, "two");
    adapters_twice(&h);

    let prompts = prompts_of(&h);
    assert_eq!(prompts.len(), 1, "the prompt exists once: {prompts:?}");
    let p = &prompts[0];
    assert!(p.get("in_run").is_none(), "linked to neither: {p}");
    let mut candidates: Vec<String> = p["run_candidates"]
        .as_array()
        .unwrap_or_else(|| panic!("ambiguity is reported: {p}"))
        .iter()
        .map(|c| c.as_str().unwrap().to_owned())
        .collect();
    candidates.sort();
    let mut expected = vec![id_one.clone(), id_two.clone()];
    expected.sort();
    assert_eq!(candidates, expected);
    let text = h.ok(&["list", "--limit", "50"]);
    assert!(text.contains("ambiguous: in runs"), "{text}");
    for id in [id_one, id_two] {
        assert!(
            show(&h, &id)["run"]["linked_prompts"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn an_aider_run_does_not_link_claude_prompts() {
    let claude = tempfile::tempdir().unwrap();
    let h = claude_harness(&claude);
    let m = markers();
    let mut run = open_run(&h, &m, "aider", "run");
    after_the_start();
    let mut t = TranscriptBuilder::new(claude.path(), h.path(), SESSION);
    t.user("FIXTURE-u0", &now_iso(0), "FIXTURE claude work");
    adapters_twice(&h);
    finish(&mut run, &m, "run");

    let prompts = prompts_of(&h);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].get("in_run").is_none() && prompts[0].get("run_candidates").is_none());
}

#[test]
fn restore_before_a_prompt_inside_a_run_is_unchanged_and_a_run_restore_leaves_prompts_and_bursts_alone()
 {
    let claude = tempfile::tempdir().unwrap();
    let h = claude_harness(&claude);
    let m = markers();
    let script = format!(
        "touch '{s}'; {w1}; echo p > prompt_file.txt; touch '{d1}'; {w2}",
        s = path_of(&m, "started").display(),
        w1 = wait_snippet(&path_of(&m, "go1")),
        d1 = path_of(&m, "wrote").display(),
        w2 = wait_snippet(&path_of(&m, "go2")),
    );
    let mut run = spawn_run(&h, &["--agent", "claude", "--label", "R"], &script);
    assert!(wait_file(&path_of(&m, "started"), 30));
    after_the_start();
    let mut t = TranscriptBuilder::new(claude.path(), h.path(), SESSION);
    t.user("FIXTURE-u0", &now_iso(0), "FIXTURE write the file");
    release(&m, "go1");
    assert!(wait_file(&path_of(&m, "wrote"), 30));
    assert!(h.poll(|h| count(
        h,
        "SELECT COUNT(*) FROM file_change WHERE path = 'prompt_file.txt'"
    ) >= 1));
    adapters_twice(&h);
    let run_id = finish(&mut run, &m, "go2");
    adapters_twice(&h);

    let prompt = prompts_of(&h).into_iter().next().expect("the prompt");
    let prompt_id = prompt["id"].as_str().unwrap().to_owned();
    assert_eq!(prompt["in_run"], run_id.as_str());

    // The prompt restores exactly what its own burst touched: the run changed nothing about that.
    let (plan, stderr, code) = h.engram_code(&["restore", "--before", &prompt_id, "--dry-run"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(plan.contains("prompt_file.txt"), "{plan}");
    assert!(
        !plan.contains("contested"),
        "a prompt restore knows nothing of runs: {plan}"
    );

    // Restoring the run does not touch prompts or the bursts they adopted.
    let rows = |h: &Harness| -> Vec<(String, Option<String>)> {
        let conn = db(h);
        let mut stmt = conn
            .prepare("SELECT id, intent_id FROM burst ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let prompts_before = prompts_of(&h);
    let bursts_before = rows(&h);
    assert!(!bursts_before.is_empty());
    h.ok(&["restore", "--before", &run_id, "--yes"]);
    h.ok(&["undo"]);
    assert_eq!(
        rows(&h),
        bursts_before,
        "burst.intent_id is untouched by a run restore and its undo"
    );
    assert_eq!(prompts_of(&h).len(), prompts_before.len());
}

#[test]
fn every_fixture_string_must_start_with_fixture() {
    let claude = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let mut t = TranscriptBuilder::new(claude.path(), h.path(), SESSION);
    t.user("FIXTURE-ok", &now_iso(0), "FIXTURE fine");
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        TranscriptBuilder::new(claude.path(), h.path(), SESSION).user(
            "FIXTURE-bad",
            &now_iso(0),
            "real-looking text",
        );
    }));
    assert!(
        refused.is_err(),
        "the builder refuses text that is not marked as a fixture"
    );
    let written = std::fs::read_to_string(t.path()).unwrap();
    assert_eq!(
        written.lines().count(),
        1,
        "the refused line was not written"
    );
    assert!(written.contains("FIXTURE fine"));
}

#[test]
fn iso_formats_known_instants() {
    assert_eq!(iso(0), "1970-01-01T00:00:00Z");
    assert_eq!(iso(951_782_400), "2000-02-29T00:00:00Z");
    assert_eq!(iso(1_735_689_599), "2024-12-31T23:59:59Z");
}

#[test]
fn a_relative_repo_flag_and_a_working_directory_outside_the_repository_are_handled() {
    // The daemon resolves paths against its own working directory, so the CLI sends an absolute
    // one. The command's directory is left alone: here it is outside the repository.
    let h = attached();
    let parent = h.path().parent().unwrap().to_path_buf();
    let name = h.path().file_name().unwrap().to_string_lossy().into_owned();
    let target = h.path().join("a.txt");
    let mut cmd = h.engram_command(&[
        "--repo",
        &name,
        "run",
        "--quiet",
        "--",
        "sh",
        "-c",
        &format!("echo changed > '{}'", target.display()),
    ]);
    cmd.current_dir(&parent);
    let out = cmd.output().unwrap();
    assert_eq!(
        harness::shell_code(out.status),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = h.json(&["list"])["intents"]["intents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let run = show(&h, &id)["run"].clone();
    assert_eq!(
        run["cwd_rel"],
        Value::Null,
        "the command ran outside the repository: {run}"
    );
    assert_eq!(run["changed_paths"], 1);
    let text = h.ok(&["show", &id]);
    assert!(
        text.contains("a directory outside the repository"),
        "{text}"
    );
}
