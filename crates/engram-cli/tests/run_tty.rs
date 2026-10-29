//! `engram run` under a real pseudo-terminal.
//!
//! The pipe harness cannot give a process a controlling terminal, so the foreground branch of the
//! signal-forwarding rule (design 4.4), `^Z` and window resizes are tested here with a small
//! Python `pty` driver. The tests are `#[ignore]`d because they need `python3`; run them with
//!
//! ```text
//! cargo test -p engram-cli --test run_tty -- --ignored
//! ```
//!
//! The daemon is a stub (`harness/stub_daemon.rs`), so nothing here depends on a repository.
//! What it shows, with the supervisor as the foreground job of a terminal:
//!
//! - `^C` typed on the terminal reaches the command exactly once (the kernel delivers it to the
//!   whole foreground group; the supervisor does not forward it a second time) and the
//!   supervisor survives to record the end of the run;
//! - an external `kill -INT <supervisor>` is **not** forwarded: the documented inexactness of the
//!   rule (design 4.4, D5);
//! - `^Z` stops the supervisor and the command together, and `SIGCONT` resumes both;
//! - a window resize reaches the command, once.

mod harness;

use std::time::Duration;

use harness::Harness;
use harness::runs::{markers, path_of};
use harness::stub_daemon::{Step, StubDaemon, run_ended, standard};
use serde_json::Value;

const DRIVER: &str = r#"
import fcntl, json, os, pty, select, signal, struct, subprocess, sys, termios, time

scenario, engram, markers, state = sys.argv[1:5]
m = lambda name: os.path.join(markers, name)

# The command the supervised program runs: count INT, WINCH and CONT, then wait for `done`.
with open(m("child.sh"), "w") as f:
    f.write(
        "trap 'echo INT >> %(log)s; sleep 0.4' INT; trap 'echo WINCH >> %(log)s; sleep 0.4' WINCH\n"
        "trap 'echo CONT >> %(log)s' CONT\n"
        "echo $PPID > %(pid)s; touch %(ready)s\n"
        "i=0; while [ ! -e %(done)s ] && [ $i -lt 300 ]; do sleep 0.1 & wait $!; i=$((i+1)); done\n"
        % {"log": m("log"), "pid": m("engram_pid"), "ready": m("ready"), "done": m("done")}
    )

# An interactive shell is the session leader of the terminal, so `engram run` is a real job: the
# shell puts it in a process group of its own and makes that group the terminal's foreground,
# exactly as in everyday use. (Without a shell, the group is orphaned and ^Z is discarded.)
pid, fd = pty.fork()
if pid == 0:
    os.environ["PS1"] = "$ "
    os.execv("/bin/sh", ["/bin/sh", "-i"])

def drain(seconds=0.05):
    end = time.time() + seconds
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.02)
        if r:
            try:
                if not os.read(fd, 4096):
                    return
            except OSError:
                return

def wait_for(path, seconds=30):
    end = time.time() + seconds
    while time.time() < end:
        if os.path.exists(path):
            return True
        drain()
    return False

def log_lines():
    try:
        return open(m("log")).read().split()
    except OSError:
        return []

def state_of(p):
    out = subprocess.run(["ps", "-o", "stat=", "-p", str(p)], capture_output=True, text=True)
    return out.stdout.strip()

drain(0.5)
cmd = "ENGRAM_STATE_DIR=%s %s run --quiet -- sh %s; echo $? > %s\n" % (
    state, engram, m("child.sh"), m("rc"))
os.write(fd, cmd.encode())

out = {"scenario": scenario}
assert wait_for(m("ready")), "the command never started"
engram_pid = int(open(m("engram_pid")).read())
time.sleep(0.3)

if scenario == "ctrl_c":
    os.write(fd, b"\x03")
    drain(1.5)
elif scenario == "external_int":
    os.kill(engram_pid, signal.SIGINT)
    drain(1.5)
elif scenario == "winch":
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 100, 0, 0))
    drain(1.5)
elif scenario == "ctrl_z":
    os.write(fd, b"\x1a")
    stopped = False
    deadline = time.time() + 10
    while time.time() < deadline:
        drain()
        if state_of(engram_pid).startswith("T"):
            stopped = True
            break
    out["stopped"] = stopped
    os.write(fd, b"fg\n")
    drain(1.5)
    out["resumed"] = not state_of(engram_pid).startswith("T")

out["log"] = log_lines()
open(m("done"), "w").close()
# Wait for the supervisor itself to finish (its exit is checked through the stub daemon).
gone = False
deadline = time.time() + 30
while time.time() < deadline:
    drain()
    try:
        os.kill(engram_pid, 0)
    except OSError:
        gone = True
        break
out["finished"] = gone
os.write(fd, b"exit\n")
drain(0.5)
try:
    os.kill(pid, signal.SIGKILL)
except OSError:
    pass
print(json.dumps(out))
"#;

/// What the supervisor told the daemon about how the command ended.
fn exit_recorded(stub: &StubDaemon) -> Value {
    let end = stub.calls_to("run_end");
    assert_eq!(end.len(), 1, "one run_end: {end:?}");
    end[0]["params"]["exit"].clone()
}

fn python3() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn drive(scenario: &str) -> (Value, StubDaemon) {
    assert!(python3(), "these tests need python3");
    let h = Harness::new();
    let stub = StubDaemon::start(standard(
        h.path().display().to_string(),
        Duration::ZERO,
        || Step::reply(run_ended("exited")),
    ));
    let m = markers();
    let driver = path_of(&m, "driver.py");
    std::fs::write(&driver, DRIVER).unwrap();
    // The driver's markers live in their own directory so `ready` and `done` do not collide
    // with the driver file.
    let dir = tempfile::tempdir().unwrap();
    let out = std::process::Command::new("python3")
        .arg(&driver)
        .arg(scenario)
        .arg(harness::cli_binary())
        .arg(dir.path())
        .arg(stub.state())
        .current_dir(h.path())
        .output()
        .expect("run the pty driver");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line = stdout.lines().last().unwrap_or("");
    let result: Value = serde_json::from_str(line)
        .unwrap_or_else(|e| panic!("driver output is not JSON ({e}):\n{stdout}\n{stderr}"));
    (result, stub)
}

#[test]
#[ignore = "needs python3 and a pty; run with --ignored"]
fn ctrl_c_typed_on_the_terminal_reaches_the_command_once_and_the_supervisor_survives() {
    let (r, stub) = drive("ctrl_c");
    assert_eq!(r["log"], serde_json::json!(["INT"]), "exactly one INT: {r}");
    assert_eq!(r["finished"], true, "{r}");
    assert_eq!(
        exit_recorded(&stub),
        serde_json::json!({"exited": {"code": 0}}),
        "the supervisor outlived ^C and recorded the end: {r}"
    );
}

#[test]
#[ignore = "needs python3 and a pty; run with --ignored"]
fn an_external_int_to_a_foreground_supervisor_is_not_forwarded() {
    // The documented corner of the rule: the supervisor cannot tell this from the terminal's own
    // `^C`, which already reached the command through the kernel.
    let (r, stub) = drive("external_int");
    assert_eq!(r["log"], serde_json::json!([]), "not forwarded: {r}");
    assert_eq!(r["finished"], true, "{r}");
    assert_eq!(
        exit_recorded(&stub),
        serde_json::json!({"exited": {"code": 0}})
    );
}

#[test]
#[ignore = "needs python3 and a pty; run with --ignored"]
fn ctrl_z_stops_the_job_and_sigcont_resumes_the_supervisor_and_the_command() {
    let (r, stub) = drive("ctrl_z");
    assert_eq!(
        r["stopped"], true,
        "the supervisor stopped with its job: {r}"
    );
    assert_eq!(
        r["log"],
        serde_json::json!(["CONT"]),
        "the command was continued: {r}"
    );
    assert_eq!(r["finished"], true, "{r}");
    assert_eq!(
        exit_recorded(&stub),
        serde_json::json!({"exited": {"code": 0}})
    );
}

#[test]
#[ignore = "needs python3 and a pty; run with --ignored"]
fn a_window_resize_reaches_the_command_once() {
    let (r, stub) = drive("winch");
    assert_eq!(r["log"], serde_json::json!(["WINCH"]), "{r}");
    assert_eq!(r["finished"], true, "{r}");
    assert_eq!(
        exit_recorded(&stub),
        serde_json::json!({"exited": {"code": 0}})
    );
}
