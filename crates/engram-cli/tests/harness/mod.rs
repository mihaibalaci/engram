//! Shared test harness: a real git repository, a real daemon, a scratch state directory.
//!
//! `ENGRAM_STATE_DIR` points at a temporary directory so a developer's own index is never touched,
//! and each `Harness` gets its own, so tests are independent and can run in parallel.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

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
        let _ = Command::new(cli_binary())
            .current_dir(&self.repo_path)
            .args(["stop"])
            .env("ENGRAM_STATE_DIR", self.state())
            .output();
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

/// Fail loudly if the daemon binary is missing or predates the code it should be running.
pub fn assert_daemon_is_current() {
    ensure_daemon_built();

    let daemon = daemon_binary();
    assert!(
        daemon.is_file(),
        "{} is missing even after building it.",
        daemon.display()
    );

    let age = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    };

    // Compared against the newest *source* file, not against this test binary: cargo always builds
    // the test binary after the daemon, so that comparison could never pass.
    if let Some((newest, when)) = newest_source() {
        assert!(
            age(&daemon) >= when,
            "{} was built before {}, which should be impossible now that the harness builds it.",
            daemon.display(),
            newest.display()
        );
    }
}

/// Newest file that actually compiles into the daemon, with its mtime.
///
/// Only `src/` counts. An earlier version walked all of `crates/`, which meant editing a test file
/// made the daemon look stale — a guard that fires on changes it is not guarding against is worse
/// than no guard, because you learn to ignore it.
fn newest_source() -> Option<(PathBuf, std::time::SystemTime)> {
    let crates = workspace_root()?.join("crates");
    let mut newest: Option<(PathBuf, std::time::SystemTime)> = None;
    let mut stack = vec![crates];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).ok()?.flatten() {
            let p = entry.path();
            let Ok(md) = entry.metadata() else { continue };
            if md.is_dir() {
                let name = entry.file_name();
                if name == "tests" || name == "benches" || name == "target" {
                    continue;
                }
                stack.push(p);
                continue;
            }
            let in_src = p.components().any(|c| c.as_os_str() == "src");
            if !in_src && !p.file_name().is_some_and(|n| n == "Cargo.toml") {
                continue;
            }
            let Ok(when) = md.modified() else { continue };
            if newest.as_ref().is_none_or(|(_, best)| when > *best) {
                newest = Some((p, when));
            }
        }
    }
    newest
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
