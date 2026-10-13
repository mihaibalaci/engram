//! Test helpers. Compiled for tests and benchmarks only.
//!
//! Real repositories on a real filesystem, deliberately. The whole point of this
//! crate is interacting correctly with git's on-disk format and with `stat` data, and
//! a mock filesystem would validate the mock.

use std::path::{Path, PathBuf};
use std::process::Command;

use gix::ObjectId;

use crate::repo::Worktree;

/// A throwaway git repository.
pub struct TestRepo {
    dir: tempfile::TempDir,
    root: PathBuf,
}

impl TestRepo {
    #[must_use]
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        // Canonicalised because /tmp is a symlink to /private/tmp on macOS, and every
        // path comparison in this crate is against the canonical root.
        let root = dir.path().canonicalize().expect("canonicalize");

        run(&root, &["init", "--quiet", "--initial-branch=main"]);
        // Fixed identity so commit ids are stable and nothing depends on the machine's
        // git config.
        run(&root, &["config", "user.name", "Test"]);
        run(&root, &["config", "user.email", "test@example.invalid"]);
        run(&root, &["config", "commit.gpgsign", "false"]);

        Self { dir, root }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// Keep the directory after the test, for debugging a failure by hand.
    #[must_use]
    pub fn leak(self) -> PathBuf {
        let p = self.root.clone();
        std::mem::forget(self.dir);
        p
    }

    pub fn worktree(&self) -> Worktree {
        Worktree::open(&self.root).expect("open worktree")
    }

    pub fn write(&self, rel: &str, bytes: &[u8]) {
        let p = self.root.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&p, bytes).expect("write");
    }

    pub fn write_executable(&self, rel: &str, bytes: &[u8]) {
        self.write(rel, bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(self.root.join(rel), std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
    }

    #[cfg(unix)]
    pub fn symlink(&self, rel: &str, target: &str) {
        let p = self.root.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::os::unix::fs::symlink(target, p).expect("symlink");
    }

    pub fn mkdir(&self, rel: &str) {
        std::fs::create_dir_all(self.root.join(rel)).expect("mkdir");
    }

    pub fn remove(&self, rel: &str) {
        std::fs::remove_file(self.root.join(rel)).expect("remove");
    }

    pub fn read(&self, rel: &str) -> Vec<u8> {
        std::fs::read(self.root.join(rel)).expect("read")
    }

    #[must_use]
    pub fn exists(&self, rel: &str) -> bool {
        self.root.join(rel).symlink_metadata().is_ok()
    }

    /// Commit everything and return the new commit id.
    pub fn commit_all(&self, message: &str) -> ObjectId {
        run(&self.root, &["add", "-A"]);
        run(&self.root, &["commit", "--quiet", "-m", message]);
        let out = run(&self.root, &["rev-parse", "HEAD"]);
        ObjectId::from_hex(out.trim().as_bytes()).expect("parse head")
    }

    /// Commit everything as a named author at a fixed author date.
    ///
    /// **Author date and identity only.** Committer date comes from `GIT_COMMITTER_DATE`, which
    /// [`run`] deliberately does not forward — and the history analysis is defined on author time
    /// for exactly that reason: a dimension whose fixtures cannot express the thing being tested
    /// is not a dimension worth having.
    ///
    /// `iso_date` is anything `git commit --date` accepts, including `@<unix> +0000`, which is
    /// what a test computing a date relative to now should use.
    ///
    /// `--allow-empty` is deliberate: [`run`] asserts the command succeeded, so a generated
    /// commit whose content happened not to differ would panic the fixture rather than fail a
    /// test. A generator writing a changing byte per commit still never produces an empty
    /// commit, so an empty one means the generator had a bug — which a test asserting the commit
    /// count catches, instead of a panic deep inside this helper.
    pub fn commit_all_as(
        &self,
        name: &str,
        email: &str,
        iso_date: &str,
        message: &str,
    ) -> ObjectId {
        run(&self.root, &["add", "-A"]);
        run(
            &self.root,
            &[
                "-c",
                &format!("user.name={name}"),
                "-c",
                &format!("user.email={email}"),
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                message,
                "--date",
                iso_date,
            ],
        );
        let out = run(&self.root, &["rev-parse", "HEAD"]);
        ObjectId::from_hex(out.trim().as_bytes()).expect("parse head")
    }

    /// Run a git command, returning stdout. Panics on failure.
    pub fn git(&self, args: &[&str]) -> String {
        run(&self.root, args)
    }

    /// `git fsck`, which is the real arbiter of whether our objects are valid.
    ///
    /// Hand-built trees can be subtly wrong — most often entry ordering, where git
    /// sorts directories as though their names ended in `/` — in ways nothing else
    /// notices until much later.
    pub fn fsck(&self) -> String {
        let out = Command::new("git")
            .current_dir(&self.root)
            .args(["fsck", "--strict", "--no-progress"])
            .output()
            .expect("run git fsck");
        let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
        combined
    }
}

impl Default for TestRepo {
    fn default() -> Self {
        Self::new()
    }
}

fn run(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        // Keep the ambient environment from leaking in: a developer's global
        // gitattributes or hooks would make tests pass or fail by accident.
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("HOME", dir)
        .output()
        .unwrap_or_else(|e| panic!("failed to run git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Generate a synthetic worktree of `files` files with realistic nesting.
///
/// Used by the benchmarks. Shape is chosen to resemble a large real repository:
/// roughly 40 files per leaf directory, two levels of nesting, so paths sit at depth
/// 3 — the same depth multiplier the incremental snapshot cost depends on.
pub fn generate_corpus(repo: &TestRepo, files: usize) {
    const PER_LEAF: usize = 40;
    const LEAVES_PER_TOP: usize = 25;
    for i in 0..files {
        let leaf = i / PER_LEAF;
        let top = leaf / LEAVES_PER_TOP;
        let rel = format!("src/mod{top:04}/sub{leaf:05}/file{i:07}.rs");
        // Content varies per file so blobs do not all dedup to one object, which would
        // make the benchmark measure nothing.
        let body = format!(
            "// file {i}\npub fn f{i}() -> usize {{ {i} }}\n{}\n",
            "// padding to a realistic size\n".repeat(8)
        );
        repo.write(&rel, body.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_repo_is_a_real_repo() {
        let t = TestRepo::new();
        t.write("a.txt", b"hi");
        let id = t.commit_all("first");
        assert_eq!(t.git(&["rev-parse", "HEAD"]).trim(), id.to_string());
        assert_eq!(t.git(&["branch", "--show-current"]).trim(), "main");
    }

    #[test]
    fn corpus_has_the_requested_shape() {
        let t = TestRepo::new();
        generate_corpus(&t, 100);
        let listed = t.git(&["-c", "core.excludesfile=", "ls-files", "-o"]);
        assert_eq!(listed.lines().count(), 100);
        let first = listed.lines().next().unwrap();
        assert_eq!(
            first.split('/').count(),
            4,
            "expected src/modNNNN/subNNNNN/fileNNNNNNN.rs, got {first}"
        );
    }
}
