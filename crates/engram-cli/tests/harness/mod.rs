//! Shared test harness: a real git repository, a real daemon, a scratch state directory.
//!
//! `ENGRAM_STATE_DIR` points at a temporary directory so a developer's own index is never touched,
//! and each `Harness` gets its own, so tests are independent and can run in parallel.

#![allow(dead_code)]

pub mod claude;
pub mod runs;
pub mod stub_daemon;
pub mod stub_server;

use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Harness {
    pub repo: tempfile::TempDir,
    pub state: tempfile::TempDir,
    pub repo_path: PathBuf,
    idle_timeout_secs: Option<u64>,
    /// Extra environment for both the CLI and the daemon it spawns. Used to point the session
    /// adapters at fixture directories instead of the developer's real `~/.claude`.
    extra_env: Vec<(String, String)>,
}

impl Harness {
    pub fn new() -> Self {
        assert_daemon_is_current();
        let repo = tempfile::tempdir().expect("repo dir");
        let state = tempfile::tempdir().expect("state dir");
        let repo_path = repo.path().canonicalize().expect("canonicalize");

        git(&repo_path, &["init", "--quiet", "--initial-branch=main"]);
        git(&repo_path, &["config", "user.name", "Test"]);
        git(
            &repo_path,
            &["config", "user.email", "test@example.invalid"],
        );
        git(&repo_path, &["config", "commit.gpgsign", "false"]);

        Self {
            repo,
            state,
            repo_path,
            idle_timeout_secs: None,
            extra_env: Vec::new(),
        }
    }

    /// Shorten the daemon's idle timeout. Inherited by the daemon the CLI spawns.
    #[must_use]
    pub fn with_idle_timeout_secs(mut self, secs: u64) -> Self {
        self.idle_timeout_secs = Some(secs);
        self
    }

    /// Set an environment variable for the CLI and the daemon it spawns.
    #[must_use]
    pub fn with_env(mut self, key: &str, value: impl AsRef<Path>) -> Self {
        self.extra_env.push((
            key.to_owned(),
            value.as_ref().to_string_lossy().into_owned(),
        ));
        self
    }

    /// Set an environment variable (any text) for the CLI and the daemon it spawns, for example
    /// `ENGRAM_RUN_STALE_SECS`.
    #[must_use]
    pub fn with_daemon_env(mut self, key: &str, value: &str) -> Self {
        self.extra_env.push((key.to_owned(), value.to_owned()));
        self
    }

    pub fn path(&self) -> &Path {
        &self.repo_path
    }

    pub fn state(&self) -> &Path {
        self.state.path()
    }

    /// The running daemon's pid, read from the lock file it writes.
    pub fn daemon_pid(&self) -> Option<u32> {
        let text = std::fs::read_to_string(self.state().join("daemon.lock")).ok()?;
        text.split_whitespace().next()?.parse().ok()
    }

    pub fn write(&self, rel: &str, body: &str) {
        let p = self.repo_path.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    pub fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.repo_path.join(rel)).unwrap_or_default()
    }

    pub fn exists(&self, rel: &str) -> bool {
        self.repo_path.join(rel).exists()
    }

    pub fn git(&self, args: &[&str]) -> String {
        git(&self.repo_path, args)
    }

    /// Run `engram`, returning (stdout, stderr, success).
    pub fn engram(&self, args: &[&str]) -> (String, String, bool) {
        let mut cmd = Command::new(cli_binary());
        cmd.current_dir(&self.repo_path)
            .args(args)
            .env("ENGRAM_STATE_DIR", self.state())
            .env("ENGRAM_LOG", "warn")
            // The CLI spawns the daemon from beside its own binary, which under cargo is the deps
            // directory; PATH is the fallback for a packaged install.
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    target_dir().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        if let Some(secs) = self.idle_timeout_secs {
            // Inherited by the daemon, since the CLI does not clear the environment when spawning.
            cmd.env("ENGRAM_IDLE_TIMEOUT_SECS", secs.to_string());
        }
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("run engram");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.success(),
        )
    }

    /// `engram` as a command, with this harness's state directory, repository and environment,
    /// ready to run. Nothing is spawned yet.
    pub fn engram_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(cli_binary());
        cmd.current_dir(&self.repo_path)
            .args(args)
            .env("ENGRAM_STATE_DIR", self.state())
            .env("ENGRAM_LOG", "warn")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    target_dir().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        if let Some(secs) = self.idle_timeout_secs {
            cmd.env("ENGRAM_IDLE_TIMEOUT_SECS", secs.to_string());
        }
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    /// Run `engram`, returning (stdout, stderr, exit code). A process that was killed by a signal
    /// reports `128 + signal`, the way a shell would.
    pub fn engram_code(&self, args: &[&str]) -> (String, String, Option<i32>) {
        let out = self.engram_command(args).output().expect("run engram");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            shell_code(out.status),
        )
    }

    /// Start `engram` in its **own process group** and return at once.
    ///
    /// Always a group of its own (design V25): a signal test must not depend on whether `cargo
    /// test` was started from a terminal, because the supervisor's behaviour differs when its
    /// group is the terminal's foreground group. Output is collected by background threads.
    pub fn spawn_engram(&self, args: &[&str]) -> Spawned {
        Spawned::start(self.engram_command(args))
    }

    /// Every file under the state directory (the SQLite file, `-wal`, `-shm`, the log and the
    /// rest) that contains `needle`. Empty means the bytes are nowhere in the state.
    pub fn state_dir_contains(&self, needle: &[u8]) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut stack = vec![self.state().to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.is_dir() {
                    stack.push(path);
                } else if meta.is_file() && std::fs::read(&path).is_ok_and(|b| contains(&b, needle))
                {
                    found.push(path);
                }
            }
        }
        found
    }

    pub fn ok(&self, args: &[&str]) -> String {
        let (stdout, stderr, success) = self.engram(args);
        assert!(success, "engram {args:?} failed:\n{stdout}\n{stderr}");
        stdout
    }

    pub fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut args = args.to_vec();
        args.push("--json");
        let out = self.ok(&args);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("not json: {e}\n{out}"))
    }

    /// Declare an intent over MCP, as an agent host would.
    pub fn mcp_intent_begin(&self, title: &str) -> serde_json::Value {
        self.mcp_call(
            "engram_intent_begin",
            serde_json::json!({ "title": title, "repo": self.repo_path.display().to_string() }),
        )
    }

    /// Close an intent over MCP, as a well-behaved agent does when its task finishes.
    pub fn mcp_intent_end(&self, intent_id: &str) {
        self.mcp_call(
            "engram_intent_end",
            serde_json::json!({ "intent_id": intent_id, "outcome": "success" }),
        );
    }

    pub fn mcp_call(&self, tool: &str, arguments: serde_json::Value) -> serde_json::Value {
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": arguments,
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": { "elicitation": {} }
                }
            }
        });
        let mut cmd = Command::new(cli_binary());
        cmd.current_dir(&self.repo_path)
            .args(["mcp"])
            .env("ENGRAM_STATE_DIR", self.state())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    target_dir().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn engram mcp");
        {
            use std::io::Write;
            writeln!(child.stdin.as_mut().unwrap(), "{request}").unwrap();
        }
        let out = child.wait_with_output().expect("mcp output");
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.trim().lines().next().unwrap_or("");
        serde_json::from_str(line).unwrap_or_else(|e| panic!("not json: {e}\n{text}"))
    }

    /// A long-lived `engram mcp` process, for calls that depend on that process's memory.
    ///
    /// Restore approvals live in the MCP server's memory, so the one-shot `mcp_call` (one process
    /// per call) can never redeem one.
    pub fn mcp_session(&self) -> McpSession {
        let mut cmd = Command::new(cli_binary());
        cmd.current_dir(&self.repo_path)
            .args(["mcp"])
            .env("ENGRAM_STATE_DIR", self.state())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    target_dir().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn engram mcp");
        let stdout = std::io::BufReader::new(child.stdout.take().expect("mcp stdout"));
        McpSession {
            child,
            stdout,
            next_id: 1,
        }
    }

    /// Wait until the daemon has recorded at least `at_least` snapshots.
    ///
    /// Filesystem watching is asynchronous and the burst machine debounces for 1200 ms, so polling
    /// is the only honest way to wait. A fixed sleep would either be flaky or slow.
    pub fn wait_for_snapshot_count(&self, at_least: u64) -> bool {
        self.poll(|h| {
            h.json(&["status"])["status"][0]["snapshots"]
                .as_u64()
                .is_some_and(|n| n >= at_least)
        })
    }

    /// Wait until the newest intent has at least `files` paths recorded against it.
    ///
    /// This, not a snapshot count, is what an intent-scoped restore depends on. The snapshot row is
    /// written before the burst and its `file_change` rows, so waiting on snapshots returns during
    /// the window where the burst exists but its paths do not.
    pub fn wait_for_intent_files(&self, files: u64) -> bool {
        self.poll(|h| {
            h.json(&["list"])["intents"]["intents"][0]["files"]
                .as_u64()
                .is_some_and(|n| n >= files)
        })
    }

    pub fn poll(&self, ready: impl Fn(&Self) -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if ready(self) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        false
    }
}

impl Default for Harness {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Stop the daemon so it does not outlive the test, keeping the scratch state directory alive
        // or holding a lock against the next run.
        // From the state directory, which outlives the repository: a test that removes the
        // repository must still get its daemon stopped.
        let _ = Command::new(cli_binary())
            .current_dir(self.state())
            .args(["stop"])
            .env("ENGRAM_STATE_DIR", self.state())
            .output();
    }
}

/// One `engram mcp` process kept open across calls. See `Harness::mcp_session`.
pub struct McpSession {
    child: std::process::Child,
    stdout: std::io::BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl McpSession {
    /// Send one `tools/call` with these `params` (name, arguments, and anything else such as
    /// `requestState`) and read the one-line answer. `_meta` is added when absent.
    pub fn call(&mut self, mut params: serde_json::Value) -> serde_json::Value {
        use std::io::{BufRead, Write};
        if params.get("_meta").is_none() {
            params["_meta"] = serde_json::json!({
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": { "elicitation": {} }
            });
        }
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": self.next_id, "method": "tools/call", "params": params
        });
        self.next_id += 1;
        let stdin = self.child.stdin.as_mut().expect("mcp stdin");
        writeln!(stdin, "{request}").expect("write mcp request");
        stdin.flush().expect("flush mcp request");
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read mcp answer");
        serde_json::from_str(line.trim()).unwrap_or_else(|e| panic!("not json: {e}\n{line}"))
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        // Closing stdin ends the server's read loop; kill in case it does not.
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The exit code a shell would report: the code, or `128 + signal` for a process a signal ended.
pub fn shell_code(status: std::process::ExitStatus) -> Option<i32> {
    status.code().or_else(|| status.signal().map(|s| 128 + s))
}

/// Does `haystack` contain `needle`?
pub fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Send `signal` to `pid`.
pub fn send_signal(pid: u32, signal: nix::sys::signal::Signal) {
    let pid = nix::unistd::Pid::from_raw(i32::try_from(pid).expect("pid fits"));
    nix::sys::signal::kill(pid, signal).expect("send signal");
}

/// The process group of `pid`, from `ps`, or `None` when the process is gone.
pub fn process_group_of(pid: u32) -> Option<i32> {
    let out = Command::new("ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// A running `engram` with its output being collected. See [`Harness::spawn_engram`].
pub struct Spawned {
    child: std::process::Child,
    out: Arc<Mutex<Vec<u8>>>,
    err: Arc<Mutex<Vec<u8>>>,
    /// Set once the exit status was collected: the pid may be reused after that, so the group
    /// is no longer ours to signal.
    reaped: bool,
}

impl Spawned {
    pub fn start(mut cmd: Command) -> Self {
        use std::io::Read;
        use std::process::Stdio;
        let mut child = cmd
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn engram");
        let out = Arc::new(Mutex::new(Vec::new()));
        let err = Arc::new(Mutex::new(Vec::new()));
        let pump = |mut r: Box<dyn Read + Send>, sink: Arc<Mutex<Vec<u8>>>| {
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    sink.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
        };
        pump(Box::new(child.stdout.take().unwrap()), out.clone());
        pump(Box::new(child.stderr.take().unwrap()), err.clone());
        Self {
            child,
            out,
            err,
            reaped: false,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn signal(&self, signal: nix::sys::signal::Signal) {
        send_signal(self.pid(), signal);
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.err.lock().unwrap()).into_owned()
    }

    /// Wait until stderr contains `needle`.
    pub fn wait_stderr_contains(&self, needle: &str, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if self.stderr_text().contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// Wait for the process to exit. `None` when it is still running after `budget`.
    pub fn wait_exit(&mut self, budget: Duration) -> Option<Option<i32>> {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                self.reaped = true;
                // Let the pump threads drain the last bytes.
                std::thread::sleep(Duration::from_millis(50));
                return Some(shell_code(status));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// Wait for the exit and return (stdout, stderr, code). Panics if it does not exit.
    pub fn finish(mut self, budget: Duration) -> (String, String, Option<i32>) {
        let code = self.wait_exit(budget).unwrap_or_else(|| {
            panic!(
                "engram did not exit within {budget:?}:\n{}",
                self.stderr_text()
            )
        });
        (self.stdout_text(), self.stderr_text(), code)
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        // The supervisor leads a group of its own, and so does anything it ran without a group
        // of its own: end the lot, so a failed test leaves no `sleep` behind.
        if !self.reaped
            && let Ok(pid) = i32::try_from(self.child.id())
        {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let _ = self.child.wait();
    }
}

/// Is this pid still alive? `kill -0` rather than libc, to stay clear of `unsafe`.
pub fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Directory holding the built binaries.
pub fn target_dir() -> PathBuf {
    // The test binary lives in target/<profile>/deps/, and the CLI and daemon in target/<profile>/.
    let mut p = std::env::current_exe().expect("current exe");
    p.pop();
    if p.ends_with("deps") {
        p.pop();
    }
    p
}

pub fn cli_binary() -> PathBuf {
    target_dir().join("engram")
}

pub fn daemon_binary() -> PathBuf {
    target_dir().join("engramd")
}

/// Build the daemon, once, before the first test uses it.
///
/// Neither `cargo test -p engram-cli` nor `cargo test --workspace` refreshes
/// `target/debug/engramd`: cargo has no way to know these tests spawn it, and for a binary-only
/// package `cargo test` produces a test executable under `deps/` rather than updating the real
/// binary. Left to chance, a stale daemon is silently exercised — which cost real time here, with
/// three tests failing against a bug that had already been fixed in source.
pub fn ensure_daemon_built() {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        let mut args = vec!["build", "--quiet", "-p", "engramd"];
        // Must match the profile this test is running under, or a release test looks in
        // target/release for a binary that was built into target/debug.
        if is_release_profile() {
            args.push("--release");
        }
        let out = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args(&args)
            .current_dir(workspace_root().expect("workspace root"))
            .output()
            .expect("run cargo build -p engramd");
        assert!(
            out.status.success(),
            "could not build engramd for these tests:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    });
}

/// Whether this test binary was built into a release profile directory.
fn is_release_profile() -> bool {
    target_dir()
        .file_name()
        .is_some_and(|n| n == "release" || n.to_string_lossy().starts_with("release"))
}

/// Fail loudly if the daemon binary is missing.
///
/// # The mtime check that used to be here
///
/// This also compared the binary's mtime against the newest file under any `crates/*/src/`, to
/// catch a stale daemon. That guard existed because the harness did not build the daemon, and a
/// stale binary produced acceptance failures that looked like product bugs. It now does build
/// it, via `ensure_daemon_built`, so cargo's own dependency tracking is both authoritative and
/// strictly better informed than an mtime comparison.
///
/// Keeping both made the weaker one actively harmful. Adding a workspace crate the daemon does
/// not yet depend on gave it a source file newer than the binary, so cargo correctly declined to
/// rebuild and the guard failed all eight acceptance tests over code that compiles into nothing.
/// That is the failure its own doc comment warned about — firing on changes it is not guarding
/// against — one level further out, and the fix is to stop second-guessing the build system
/// rather than to refine the heuristic a third time.
pub fn assert_daemon_is_current() {
    ensure_daemon_built();
    let daemon = daemon_binary();
    assert!(
        daemon.is_file(),
        "{} is missing even after building it.",
        daemon.display()
    );
}

pub fn workspace_root() -> Option<PathBuf> {
    // target/<profile>/deps/<test> → up to the directory holding Cargo.lock.
    let mut p = std::env::current_exe().ok()?;
    while p.pop() {
        if p.join("Cargo.lock").is_file() {
            return Some(p);
        }
    }
    None
}
