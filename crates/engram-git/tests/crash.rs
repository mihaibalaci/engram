//! Crash recovery, with a real process death.
//!
//! The tests in `restore.rs` simulate interruption by returning an error mid-apply. That
//! exercises the recovery logic, but it also quietly guarantees something a crash does not:
//! that the process unwound cleanly, flushed what it meant to, and left the filesystem in a
//! state the code chose. A real crash offers none of that.
//!
//! So these tests re-invoke **this test binary** as a child process, have it perform a
//! restore, and call [`std::process::abort`] partway through — no unwinding, no destructors,
//! no buffered writes flushed, `SIGABRT` straight to the process. The parent then inspects
//! the worktree and drives recovery over whatever actually survived.
//!
//! The child is the `child_performs_a_restore_and_aborts` test below, selected by name and
//! parameterised by environment variables. It is ignored by default so a normal `cargo test`
//! does not abort itself.

use std::collections::BTreeMap;
use std::process::Command;

use engram_core::{RestoreState, SnapshotKind};
use engram_git::restore::{self, Interrupted, NoFaults, NullJournal, Op, PathFilter, Recovery};
use engram_git::snapshot::Snapshotter;
use engram_git::testing::TestRepo;
use engram_git::{CaptureAll, CaptureContext, MemoryCache, Worktree};

const ENV_REPO: &str = "ENGRAM_CRASH_TEST_REPO";
const ENV_ABORT_AT: &str = "ENGRAM_CRASH_TEST_ABORT_AT";
const ENV_JOURNAL: &str = "ENGRAM_CRASH_TEST_JOURNAL";

const FILE_COUNT: usize = 40;

fn original(i: usize) -> Vec<u8> {
    format!("// file {i}\n// original content, restored state\n").into_bytes()
}

fn modified(i: usize) -> Vec<u8> {
    format!("// file {i}\n// AGENT OUTPUT, the state being undone\n").into_bytes()
}

fn path_for(i: usize) -> String {
    format!("src/mod{}/file{i}.rs", i % 5)
}

/// Build a repo whose worktree holds `modified` content, with a snapshot of `original`.
///
/// Returns (pre_image_tree, target_tree): the worktree currently matches the pre-image, and
/// the restore moves it to the target.
fn prepare(t: &TestRepo) -> (gix::ObjectId, gix::ObjectId) {
    for i in 0..FILE_COUNT {
        t.write(&path_for(i), &original(i));
    }
    let target = {
        let w = t.worktree();
        let s = Snapshotter::new(&w, CaptureAll);
        let mut c = MemoryCache::new();
        s.capture_full(SnapshotKind::Boundary, &CaptureContext::default(), &mut c)
            .unwrap()
            .tree
    };

    for i in 0..FILE_COUNT {
        t.write(&path_for(i), &modified(i));
    }
    let pre_image = {
        let w = t.worktree();
        let s = Snapshotter::new(&w, CaptureAll);
        let mut c = MemoryCache::new();
        s.capture_full(SnapshotKind::Burst, &CaptureContext::default(), &mut c)
            .unwrap()
            .tree
    };

    (pre_image, target)
}

fn worktree_files(root: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if md.is_dir() {
                stack.push(p);
            } else if let Ok(bytes) = std::fs::read(&p) {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                out.insert(rel, bytes);
            }
        }
    }
    out
}

/// The child process: perform a restore, abort partway through.
///
/// Ignored by default; the parent runs it by name with the environment set.
#[test]
#[ignore = "driven by the parent crash tests"]
fn child_performs_a_restore_and_aborts() {
    let Ok(repo) = std::env::var(ENV_REPO) else {
        return;
    };
    let abort_at: u32 = std::env::var(ENV_ABORT_AT)
        .expect("abort point")
        .parse()
        .expect("numeric abort point");
    let journal_path = std::env::var(ENV_JOURNAL).expect("journal path");

    let w = Worktree::open(&repo).expect("open worktree");
    let pre_image = std::fs::read_to_string(format!("{repo}/.git/engram-test-pre")).unwrap();
    let target = std::fs::read_to_string(format!("{repo}/.git/engram-test-target")).unwrap();
    let pre_image = gix::ObjectId::from_hex(pre_image.trim().as_bytes()).unwrap();
    let target = gix::ObjectId::from_hex(target.trim().as_bytes()).unwrap();

    let plan = restore::plan(&w, pre_image, target, &PathFilter::All).expect("plan");

    // A journal that appends to a file and flushes immediately, so the parent can read what
    // was durably recorded at the moment of death. This is the on-disk stand-in for the
    // restore_op table.
    struct FileJournal {
        path: String,
    }
    impl FileJournal {
        fn append(&self, line: &str) {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .expect("open journal");
            writeln!(f, "{line}").expect("write journal");
            f.sync_all().expect("fsync journal");
        }
    }
    impl restore::RestoreJournal for FileJournal {
        fn persist_plan(&mut self, plan: &restore::Plan) -> engram_git::Result<()> {
            for op in &plan.ops {
                self.append(&format!("plan {} {}", op.seq, op.path));
            }
            self.append("committed");
            Ok(())
        }
        fn mark_applying(&mut self, _id: engram_core::RestoreId) -> engram_git::Result<()> {
            self.append("applying");
            Ok(())
        }
        fn mark_applied(
            &mut self,
            _id: engram_core::RestoreId,
            seq: u32,
        ) -> engram_git::Result<()> {
            self.append(&format!("applied {seq}"));
            Ok(())
        }
        fn finish(
            &mut self,
            _id: engram_core::RestoreId,
            state: RestoreState,
            _error: Option<&str>,
        ) -> engram_git::Result<()> {
            self.append(&format!("finish {state}"));
            Ok(())
        }
    }

    let mut journal = FileJournal { path: journal_path };
    let mut faults = |op: &Op| -> engram_git::Result<()> {
        if op.seq == abort_at {
            // Hard kill. No unwinding, no destructors, no flush — exactly what a power loss
            // or an OOM kill does to a daemon mid-restore.
            std::process::abort();
        }
        Ok(())
    };

    let _ = restore::apply(&w, &plan, &mut journal, &mut faults, false);
    unreachable!("the child was supposed to abort");
}

/// Run the child against `repo`, aborting at operation `abort_at`.
///
/// Returns the operation sequence numbers the child durably recorded as applied.
fn crash_child(repo: &std::path::Path, abort_at: u32, journal: &std::path::Path) -> Vec<u32> {
    let exe = std::env::current_exe().expect("test binary path");
    let out = Command::new(exe)
        .args([
            "--exact",
            "child_performs_a_restore_and_aborts",
            "--ignored",
            "--test-threads=1",
        ])
        .env(ENV_REPO, repo)
        .env(ENV_ABORT_AT, abort_at.to_string())
        .env(ENV_JOURNAL, journal)
        .output()
        .expect("spawn child");

    // SIGABRT, so no exit code. On unix that surfaces as a signal rather than a status.
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            out.status.signal(),
            Some(libc_sigabrt()),
            "child must die by SIGABRT, not exit normally. stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let text = std::fs::read_to_string(journal).unwrap_or_default();
    assert!(
        text.contains("committed"),
        "the plan must have been committed before any work: {text}"
    );
    text.lines()
        .filter_map(|l| l.strip_prefix("applied "))
        .filter_map(|s| s.trim().parse().ok())
        .collect()
}

#[cfg(unix)]
fn libc_sigabrt() -> i32 {
    6
}

/// Rebuild the `Interrupted` record the daemon would find at startup.
fn interrupted_from(
    w: &Worktree,
    pre_image: gix::ObjectId,
    target: gix::ObjectId,
    applied: &[u32],
) -> Interrupted {
    let plan = restore::plan(w, pre_image, target, &PathFilter::All).unwrap();
    Interrupted {
        id: plan.id,
        state: RestoreState::Applying,
        target_tree: target,
        pre_image_tree: pre_image,
        applied_seqs: applied.iter().copied().collect(),
        ops: plan.ops,
    }
}

#[test]
fn a_killed_restore_can_be_finished_forward() {
    let t = TestRepo::new();
    let (pre_image, target) = prepare(&t);
    std::fs::write(t.path().join(".git/engram-test-pre"), pre_image.to_string()).unwrap();
    std::fs::write(t.path().join(".git/engram-test-target"), target.to_string()).unwrap();

    let journal_dir = tempfile::tempdir().unwrap();
    let journal = journal_dir.path().join("journal.log");

    let applied = crash_child(t.path(), 17, &journal);
    assert_eq!(
        applied.len(),
        16,
        "sixteen operations should be durably recorded before the abort at 17"
    );

    // Mid-crash state: partly restored.
    let mid = worktree_files(t.path());
    let restored_now = (0..FILE_COUNT)
        .filter(|i| mid.get(&path_for(*i)) == Some(&original(*i)))
        .count();
    assert!(
        restored_now > 0 && restored_now < FILE_COUNT,
        "expected a partially applied worktree, got {restored_now}/{FILE_COUNT} restored"
    );

    // Recovery, as the daemon would do at startup.
    let w = t.worktree();
    let interrupted = interrupted_from(&w, pre_image, target, &applied);
    restore::recover(&w, &interrupted, Recovery::Forward, &mut NullJournal).unwrap();

    let after = worktree_files(t.path());
    for i in 0..FILE_COUNT {
        assert_eq!(
            after.get(&path_for(i)),
            Some(&original(i)),
            "file {i} was not restored after recovery"
        );
    }
    assert_eq!(after.len(), FILE_COUNT, "no extra files");
}

#[test]
fn a_killed_restore_can_be_rolled_back() {
    let t = TestRepo::new();
    let (pre_image, target) = prepare(&t);
    std::fs::write(t.path().join(".git/engram-test-pre"), pre_image.to_string()).unwrap();
    std::fs::write(t.path().join(".git/engram-test-target"), target.to_string()).unwrap();

    let journal_dir = tempfile::tempdir().unwrap();
    let journal = journal_dir.path().join("journal.log");

    let applied = crash_child(t.path(), 23, &journal);
    assert!(!applied.is_empty());

    let w = t.worktree();
    let interrupted = interrupted_from(&w, pre_image, target, &applied);
    restore::recover(&w, &interrupted, Recovery::Rollback, &mut NullJournal).unwrap();

    let after = worktree_files(t.path());
    for i in 0..FILE_COUNT {
        assert_eq!(
            after.get(&path_for(i)),
            Some(&modified(i)),
            "file {i} was not rolled back to the pre-restore state"
        );
    }
    assert_eq!(after.len(), FILE_COUNT);
}

#[test]
fn a_crash_never_leaves_a_truncated_or_empty_file() {
    // The failure that would make this tool untrustworthy: a file that exists but is
    // half-written. Every write goes to a temporary file, is fsynced, then renamed, so a
    // reader sees old content or new content and never a partial one.
    let t = TestRepo::new();
    let (pre_image, target) = prepare(&t);
    std::fs::write(t.path().join(".git/engram-test-pre"), pre_image.to_string()).unwrap();
    std::fs::write(t.path().join(".git/engram-test-target"), target.to_string()).unwrap();

    let journal_dir = tempfile::tempdir().unwrap();

    // Abort at several points, checking the invariant after each.
    for abort_at in [1u32, 2, 5, 11, 29, 40] {
        // Reset the worktree to the pre-image state.
        let w = t.worktree();
        let reset = restore::plan(&w, target, pre_image, &PathFilter::All).unwrap();
        restore::apply(&w, &reset, &mut NullJournal, &mut NoFaults, false).unwrap();

        let journal = journal_dir.path().join(format!("j{abort_at}.log"));
        crash_child(t.path(), abort_at, &journal);

        let files = worktree_files(t.path());
        for (path, bytes) in &files {
            let idx: usize = path
                .rsplit_once("file")
                .and_then(|(_, tail)| tail.strip_suffix(".rs"))
                .and_then(|n| n.parse().ok())
                .unwrap_or_else(|| panic!("unexpected path {path}"));
            assert!(
                bytes == &original(idx) || bytes == &modified(idx),
                "abort at {abort_at}: {path} is neither the old nor the new content \
                 ({} bytes) — a torn write",
                bytes.len()
            );
        }
        assert_eq!(
            files.len(),
            FILE_COUNT,
            "abort at {abort_at}: file count changed"
        );

        // And no staging files survived the crash inside the worktree.
        assert!(
            files.keys().all(|k| !k.contains("restore-")),
            "abort at {abort_at}: a staging file leaked into the worktree"
        );
    }
}

#[test]
fn staging_files_left_by_a_crash_stay_out_of_the_worktree() {
    // A crash between creating the temporary file and renaming it leaves the temporary
    // behind. It must be inside the git directory, where it is invisible to the user and to
    // any build, and recoverable garbage rather than a mystery file in their source tree.
    let t = TestRepo::new();
    let (pre_image, target) = prepare(&t);
    std::fs::write(t.path().join(".git/engram-test-pre"), pre_image.to_string()).unwrap();
    std::fs::write(t.path().join(".git/engram-test-target"), target.to_string()).unwrap();

    let journal_dir = tempfile::tempdir().unwrap();
    crash_child(t.path(), 9, &journal_dir.path().join("j.log"));

    let tmp_dir = t.path().join(".git").join(engram_git::TMP_SUBDIR);
    // Whatever is there, it is under .git and therefore outside everything git and the user
    // look at.
    if tmp_dir.exists() {
        for e in std::fs::read_dir(&tmp_dir).unwrap().flatten() {
            assert!(
                e.path().starts_with(t.path().join(".git")),
                "staging file outside the git directory: {}",
                e.path().display()
            );
        }
    }
    assert!(
        worktree_files(t.path())
            .keys()
            .all(|k| !k.contains("restore-")),
        "a staging file is visible in the worktree"
    );
}
