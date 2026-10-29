//! Helpers shared by the `engram run` integration tests (`run.rs`, `run_signals.rs`,
//! `run_sync.rs`, `run_tty.rs`).

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::Harness;

/// What an `engram run` left behind.
#[derive(Debug)]
pub struct Ran {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
}

impl Ran {
    /// The run's id, from the end block or from the `--json` summary.
    pub fn run_id(&self) -> String {
        run_id_in(&self.stderr)
    }
}

/// The run id in the stderr of an `engram run`: the end block's `run` line, or the `--json`
/// summary.
pub fn run_id_in(stderr: &str) -> String {
    for line in stderr.lines() {
        if let Some(rest) = line.strip_prefix("  run       ") {
            return rest.split_whitespace().next().unwrap_or("").to_owned();
        }
        if line.starts_with('{')
            && let Ok(v) = serde_json::from_str::<Value>(line)
            && let Some(id) = v["run"]["id"].as_str()
        {
            return id.to_owned();
        }
    }
    panic!("no run id in the output of engram run:\n{stderr}")
}

/// `engram run [flags] -- command…` in the repository.
pub fn engram_run(h: &Harness, flags: &[&str], command: &[&str]) -> Ran {
    engram_run_in(h, h.path(), flags, command)
}

/// `engram run [flags] -- command…` started in `cwd`.
pub fn engram_run_in(h: &Harness, cwd: &Path, flags: &[&str], command: &[&str]) -> Ran {
    let mut args = vec!["run"];
    args.extend_from_slice(flags);
    args.push("--");
    args.extend_from_slice(command);
    let mut cmd = h.engram_command(&args);
    cmd.current_dir(cwd);
    let out = cmd.output().expect("run engram");
    Ran {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        code: super::shell_code(out.status),
    }
}

/// `engram show <id> --json`, the intent part.
pub fn show(h: &Harness, id: &str) -> Value {
    h.json(&["show", id])["intent"].clone()
}

/// A repository with one commit, attached.
pub fn attached() -> Harness {
    let h = Harness::new();
    commit_base(&h);
    h.ok(&["init"]);
    h
}

/// The same, with extra environment for the CLI and the daemon.
pub fn attached_with(h: Harness) -> Harness {
    commit_base(&h);
    h.ok(&["init"]);
    h
}

pub fn commit_base(h: &Harness) {
    h.write("a.txt", "base\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "base"]);
}

/// After a daemon restart: wait until the repository is being watched again. A restarted daemon
/// re-attaches in the background, and a read that races it sees "no repository attached".
pub fn wait_watching(h: &Harness) {
    assert!(
        h.poll(|h| {
            let (out, _, ok) = h.engram(&["--json", "status"]);
            ok && serde_json::from_str::<Value>(&out)
                .is_ok_and(|v| v["status"][0]["watching"] == true)
        }),
        "the restarted daemon did not re-attach the repository"
    );
}

/// Wait for a file to exist.
pub fn wait_file(path: &Path, secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// A shell snippet that waits (up to 30 s) for `marker` to appear.
pub fn wait_snippet(marker: &Path) -> String {
    format!(
        "i=0; while [ ! -e '{m}' ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done",
        m = marker.display()
    )
}

/// Like [`wait_snippet`], but the shell is in `wait` (not in a foreground `sleep`) whenever it is
/// idle, so a trapped signal is handled the moment it arrives. A second signal that reaches the
/// shell while its trap runs is then run again instead of being merged with the first.
pub fn wait_responsively(marker: &Path) -> String {
    format!(
        "i=0; while [ ! -e '{m}' ] && [ $i -lt 300 ]; do sleep 0.1 & wait $!; i=$((i+1)); done",
        m = marker.display()
    )
}

/// The parts of a repository an `engram run` must never change (design C-3, C-4).
#[derive(Debug, PartialEq, Eq)]
pub struct GitState {
    pub head: String,
    pub symbolic_head: String,
    pub index: Vec<u8>,
    pub stash: String,
    pub refs: String,
}

pub fn git_state(h: &Harness) -> GitState {
    let git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(h.path())
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git");
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    // Read the index before anything else runs: `git status` refreshes its stat data.
    let index = std::fs::read(h.path().join(".git/index")).unwrap_or_default();
    GitState {
        head: git(&["rev-parse", "HEAD"]),
        symbolic_head: git(&["symbolic-ref", "-q", "HEAD"]),
        index,
        stash: git(&["stash", "list"]),
        refs: git(&["for-each-ref", "--format=%(refname) %(objectname)"])
            .lines()
            .filter(|l| !l.starts_with("refs/engram/"))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub fn status_porcelain(h: &Harness) -> String {
    h.git(&["status", "--porcelain=v2", "--untracked-files=all"])
}

/// A read-only handle on the daemon's index.
pub fn db(h: &Harness) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(
        h.state().join("engram.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("open the index read-only")
}

pub fn count(h: &Harness, sql: &str) -> i64 {
    db(h).query_row(sql, [], |r| r.get(0)).unwrap()
}

/// A scratch directory for marker files, outside the repository so nothing captures them.
pub fn markers() -> tempfile::TempDir {
    tempfile::tempdir().expect("marker dir")
}

pub fn path_of(dir: &tempfile::TempDir, name: &str) -> PathBuf {
    dir.path().join(name)
}
