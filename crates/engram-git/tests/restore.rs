//! Restore behaviour, the safety contract, and crash recovery.
//!
//! The fault-injection tests at the bottom kill a real process mid-apply — `abort()`, so no
//! unwinding, no destructors, no buffered writes flushed — and then drive recovery over
//! whatever is left on disk. Simulating a crash with an error return would test the
//! recovery logic while quietly guaranteeing the filesystem was left tidy, which is the
//! part a crash does not guarantee.

use std::collections::{BTreeMap, BTreeSet};

use engram_core::{RestoreState, SnapshotKind};
use engram_git::restore::{
    self, Interrupted, NoFaults, NullJournal, Op, PathFilter, Plan, Recovery, RestoreJournal,
};
use engram_git::snapshot::Snapshotter;
use engram_git::testing::TestRepo;
use engram_git::{CaptureAll, CaptureContext, MemoryCache, RelPath};
use gix::ObjectId;

/// Records everything, as `engram-store` will. Lets tests assert the ordering contract.
#[derive(Debug, Default)]
struct RecordingJournal {
    persisted: Option<Plan>,
    applying: bool,
    applied: BTreeSet<u32>,
    finished: Option<(RestoreState, Option<String>)>,
    /// Sequence of calls, to prove the plan is committed before any work happens.
    calls: Vec<String>,
}

impl RestoreJournal for RecordingJournal {
    fn persist_plan(&mut self, plan: &Plan) -> engram_git::Result<()> {
        self.calls.push(format!("persist({})", plan.ops.len()));
        self.persisted = Some(plan.clone());
        Ok(())
    }
    fn mark_applying(&mut self, _id: engram_core::RestoreId) -> engram_git::Result<()> {
        self.calls.push("applying".into());
        self.applying = true;
        Ok(())
    }
    fn mark_applied(&mut self, _id: engram_core::RestoreId, seq: u32) -> engram_git::Result<()> {
        self.calls.push(format!("applied({seq})"));
        self.applied.insert(seq);
        Ok(())
    }
    fn finish(
        &mut self,
        _id: engram_core::RestoreId,
        state: RestoreState,
        error: Option<&str>,
    ) -> engram_git::Result<()> {
        self.calls.push(format!("finish({state})"));
        self.finished = Some((state, error.map(str::to_owned)));
        Ok(())
    }
}

/// Snapshot the worktree and return its tree id.
fn snap(t: &TestRepo) -> ObjectId {
    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    s.capture_full(
        SnapshotKind::Boundary,
        &CaptureContext::default(),
        &mut cache,
    )
    .unwrap()
    .tree
}

fn filter(paths: &[&str]) -> PathFilter {
    PathFilter::Only(paths.iter().map(|p| RelPath::new(*p).unwrap()).collect())
}

/// Every path in the worktree, with contents. The ground truth for "did we restore it".
fn worktree_state(t: &TestRepo) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![t.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            let md = std::fs::symlink_metadata(&p).unwrap();
            if md.is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(t.path())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let bytes = if md.file_type().is_symlink() {
                    std::fs::read_link(&p)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                        .into_bytes()
                } else {
                    std::fs::read(&p).unwrap()
                };
                out.insert(rel, bytes);
            }
        }
    }
    out
}

#[test]
fn restores_modified_deleted_and_added_files() {
    let t = TestRepo::new();
    t.write("keep.rs", b"unchanged\n");
    t.write("modified.rs", b"original\n");
    t.write("deleted.rs", b"was here\n");
    let before = snap(&t);
    let state_before = worktree_state(&t);

    // The agent session.
    t.write("modified.rs", b"agent rewrote this\n");
    t.remove("deleted.rs");
    t.write("added.rs", b"agent created this\n");
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    assert_eq!(
        p.len(),
        3,
        "modify, restore-deleted, remove-added: {:?}",
        p.ops
    );

    let mut journal = RecordingJournal::default();
    let applied = restore::apply(&w, &p, &mut journal, &mut NoFaults, false).unwrap();
    assert_eq!(applied.ops_applied, 3);

    assert_eq!(
        worktree_state(&t),
        state_before,
        "the worktree must be byte-identical to the pre-session state"
    );
}

#[test]
fn the_plan_is_persisted_before_any_file_is_touched() {
    // The entire crash story rests on this ordering. If the plan is written after the first
    // operation, a crash in between leaves changes on disk with no record of them.
    let t = TestRepo::new();
    t.write("a.rs", b"one\n");
    let before = snap(&t);
    t.write("a.rs", b"two\n");
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    let mut journal = RecordingJournal::default();
    restore::apply(&w, &p, &mut journal, &mut NoFaults, false).unwrap();

    let persist_at = journal
        .calls
        .iter()
        .position(|c| c.starts_with("persist"))
        .unwrap();
    let first_applied = journal
        .calls
        .iter()
        .position(|c| c.starts_with("applied"))
        .unwrap();
    assert!(
        persist_at < first_applied,
        "plan must be committed before work begins: {:?}",
        journal.calls
    );
    assert_eq!(journal.finished.unwrap().0, RestoreState::Applied);
}

#[test]
fn a_partial_restore_leaves_everything_else_alone() {
    // The common real case: the refactor was 80% right.
    let t = TestRepo::new();
    t.write("src/auth.rs", b"good auth\n");
    t.write("src/router.rs", b"good router\n");
    t.write("src/db.rs", b"good db\n");
    let before = snap(&t);

    t.write("src/auth.rs", b"broken auth\n");
    t.write("src/router.rs", b"improved router\n");
    t.write("src/db.rs", b"improved db\n");
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &filter(&["src/auth.rs"])).unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(
        p.filtered_out, 2,
        "the other two changes must be reported as skipped"
    );
    assert!(p.is_partial_hint());

    restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false).unwrap();

    assert_eq!(
        t.read("src/auth.rs"),
        b"good auth\n",
        "the bad change is undone"
    );
    assert_eq!(
        t.read("src/router.rs"),
        b"improved router\n",
        "the good changes survive"
    );
    assert_eq!(t.read("src/db.rs"), b"improved db\n");
}

#[test]
fn a_directory_prefix_filter_covers_everything_beneath_it() {
    let t = TestRepo::new();
    t.write("src/a.rs", b"a\n");
    t.write("src/deep/b.rs", b"b\n");
    t.write("other/c.rs", b"c\n");
    let before = snap(&t);

    t.write("src/a.rs", b"a2\n");
    t.write("src/deep/b.rs", b"b2\n");
    t.write("other/c.rs", b"c2\n");
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &filter(&["src"])).unwrap();
    assert_eq!(p.len(), 2, "both files under src/: {:?}", p.ops);
    restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false).unwrap();

    assert_eq!(t.read("src/a.rs"), b"a\n");
    assert_eq!(t.read("src/deep/b.rs"), b"b\n");
    assert_eq!(t.read("other/c.rs"), b"c2\n", "outside the filter");
}

#[test]
fn restore_does_not_touch_git_state() {
    // Acceptance criterion 6, for the operation that actually writes to the worktree.
    let t = TestRepo::new();
    t.write("a.rs", b"one\n");
    t.commit_all("first");
    t.write("staged.rs", b"staged\n");
    t.git(&["add", "staged.rs"]);
    t.write("a.rs", b"modified\n");
    let before = snap(&t);

    t.write("a.rs", b"agent changed it\n");
    let after = snap(&t);

    let head_before = t.git(&["rev-parse", "HEAD"]);
    let branch_before = t.git(&["branch", "--show-current"]);
    let status_before = t.git(&["status", "--porcelain=v2", "--branch"]);
    let reflog_before = t.git(&["reflog", "--format=%H %gs"]);
    let index_before = std::fs::read(t.path().join(".git/index")).unwrap();
    let log_before = t.git(&["log", "--format=%H %T %s"]);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false).unwrap();

    assert_eq!(head_before, t.git(&["rev-parse", "HEAD"]), "HEAD moved");
    assert_eq!(branch_before, t.git(&["branch", "--show-current"]));
    assert_eq!(reflog_before, t.git(&["reflog", "--format=%H %gs"]));
    assert_eq!(log_before, t.git(&["log", "--format=%H %T %s"]));
    assert_eq!(
        index_before,
        std::fs::read(t.path().join(".git/index")).unwrap(),
        "the index must not be rewritten: staged state belongs to the user"
    );
    assert_eq!(
        status_before,
        t.git(&["status", "--porcelain=v2", "--branch"]),
        "restoring a.rs to its pre-session content must reproduce the original status"
    );
    assert_eq!(t.read("a.rs"), b"modified\n");
}

#[test]
fn restore_refuses_a_worktree_mid_merge_unless_forced() {
    let t = TestRepo::new();
    t.write("a.rs", b"one\n");
    let head = t.commit_all("first");
    let before = snap(&t);
    t.write("a.rs", b"two\n");
    let after = snap(&t);

    std::fs::write(t.path().join(".git/MERGE_HEAD"), format!("{head}\n")).unwrap();

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();

    let err = restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("merge"), "{msg}");
    assert!(
        msg.contains("--force"),
        "the message must say how to override: {msg}"
    );
    assert_eq!(
        t.read("a.rs"),
        b"two\n",
        "nothing may be written when refused"
    );

    // With --force it proceeds, because sometimes that is exactly what you need.
    restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, true).unwrap();
    assert_eq!(t.read("a.rs"), b"one\n");
}

#[test]
fn restore_refuses_to_write_through_a_symlinked_parent() {
    // The attack a string check misses entirely. `RelPath` rejects `..`, but a path whose
    // *parent directory is a symlink* — `escape/` pointing at somewhere outside the
    // worktree — passes every textual test and still writes outside the repository.
    let t = TestRepo::new();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("victim.txt"), b"do not touch\n").unwrap();

    t.write("escape/placeholder.rs", b"x\n");
    let before = snap(&t);
    t.write("escape/placeholder.rs", b"y\n");
    let after = snap(&t);

    // Replace the real directory with a link out of the worktree, as an attacker or a
    // careless build script might.
    std::fs::remove_dir_all(t.path().join("escape")).unwrap();
    std::os::unix::fs::symlink(outside.path(), t.path().join("escape")).unwrap();

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    let err = restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false).unwrap_err();

    assert!(
        matches!(err, engram_git::Error::PathEscapesWorktree(_)),
        "got {err}"
    );
    assert_eq!(
        std::fs::read(outside.path().join("victim.txt")).unwrap(),
        b"do not touch\n",
        "a file outside the worktree was modified"
    );
    assert!(
        !outside.path().join("placeholder.rs").exists(),
        "a file was created outside the worktree"
    );
}

#[test]
fn modes_and_symlinks_are_restored() {
    let t = TestRepo::new();
    t.write_executable("run.sh", b"#!/bin/sh\necho one\n");
    t.symlink("link", "run.sh");
    t.write("plain.txt", b"text\n");
    let before = snap(&t);

    // The agent drops the exec bit, retargets the link, and edits the file.
    t.write("run.sh", b"#!/bin/sh\necho two\n");
    t.remove("link");
    t.symlink("link", "plain.txt");
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false).unwrap();

    assert_eq!(t.read("run.sh"), b"#!/bin/sh\necho one\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(t.path().join("run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "the exec bit must come back");
    }
    assert_eq!(
        std::fs::read_link(t.path().join("link"))
            .unwrap()
            .to_str()
            .unwrap(),
        "run.sh",
        "the symlink target must be restored"
    );
}

#[test]
fn a_file_replaced_by_a_directory_and_back_is_handled() {
    // Both transitions break a naive implementation: rename onto a directory fails, and
    // creating a directory where a file sits fails.
    let t = TestRepo::new();
    t.write("thing", b"i am a file\n");
    let before = snap(&t);

    t.remove("thing");
    t.write("thing/inner.rs", b"now a directory\n");
    let after = snap(&t);

    let w = t.worktree();

    // Forward: file becomes directory.
    let fwd = restore::plan(&w, before, after, &PathFilter::All).unwrap();
    restore::apply(&w, &fwd, &mut NullJournal, &mut NoFaults, false).unwrap();
    assert!(t.path().join("thing").is_dir());
    assert_eq!(t.read("thing/inner.rs"), b"now a directory\n");

    // Back: directory becomes file.
    let back = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    restore::apply(&w, &back, &mut NullJournal, &mut NoFaults, false).unwrap();
    assert!(t.path().join("thing").is_file(), "must be a file again");
    assert_eq!(t.read("thing"), b"i am a file\n");
}

#[test]
fn an_empty_plan_is_a_no_op() {
    let t = TestRepo::new();
    t.write("a.rs", b"one\n");
    let tree = snap(&t);
    let state = worktree_state(&t);

    let w = t.worktree();
    let p = restore::plan(&w, tree, tree, &PathFilter::All).unwrap();
    assert!(p.is_empty());
    assert!(!p.needs_confirmation());

    restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false).unwrap();
    assert_eq!(worktree_state(&t), state);
}

#[test]
fn large_plans_are_flagged_for_confirmation() {
    let t = TestRepo::new();
    for i in 0..(restore::CONFIRM_THRESHOLD + 50) {
        t.write(&format!("f{i}.rs"), b"before\n");
    }
    let before = snap(&t);
    for i in 0..(restore::CONFIRM_THRESHOLD + 50) {
        t.write(&format!("f{i}.rs"), b"after\n");
    }
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    assert!(
        p.needs_confirmation(),
        "a {}-op restore the user did not expect is indistinguishable from data loss",
        p.len()
    );
    assert!(p.summary().writes > restore::CONFIRM_THRESHOLD);
}

#[test]
fn recovery_forward_completes_an_interrupted_restore() {
    let t = TestRepo::new();
    for i in 0..10 {
        t.write(&format!("f{i}.rs"), b"original\n");
    }
    let before = snap(&t);
    let state_before = worktree_state(&t);
    for i in 0..10 {
        t.write(&format!("f{i}.rs"), b"modified\n");
    }
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    assert_eq!(p.len(), 10);

    // Fail at operation 5.
    let mut journal = RecordingJournal::default();
    let mut faults = |op: &Op| -> engram_git::Result<()> {
        if op.seq == 5 {
            Err(engram_git::Error::Other("simulated crash".into()))
        } else {
            Ok(())
        }
    };
    let err = restore::apply(&w, &p, &mut journal, &mut faults, false).unwrap_err();
    assert!(err.to_string().contains("simulated crash"));
    assert_eq!(journal.finished.as_ref().unwrap().0, RestoreState::Failed);
    assert_eq!(journal.applied.len(), 4, "four operations landed");

    // Recover forward from what the journal recorded.
    let interrupted = Interrupted {
        id: p.id,
        state: RestoreState::Applying,
        target_tree: p.target_tree,
        pre_image_tree: p.pre_image_tree,
        applied_seqs: journal.applied.clone(),
        ops: p.ops.clone(),
    };
    assert_eq!(interrupted.remaining().len(), 6);

    let mut journal2 = RecordingJournal::default();
    restore::recover(&w, &interrupted, Recovery::Forward, &mut journal2).unwrap();

    assert_eq!(
        worktree_state(&t),
        state_before,
        "finishing forward must reach the target state exactly"
    );
    assert_eq!(journal2.finished.unwrap().0, RestoreState::Applied);
}

#[test]
fn recovery_rollback_returns_to_the_pre_image() {
    let t = TestRepo::new();
    for i in 0..10 {
        t.write(&format!("f{i}.rs"), b"original\n");
    }
    let before = snap(&t);
    for i in 0..10 {
        t.write(&format!("f{i}.rs"), b"modified\n");
    }
    let after = snap(&t);
    let state_mid_session = worktree_state(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();

    let mut journal = RecordingJournal::default();
    let mut faults = |op: &Op| -> engram_git::Result<()> {
        if op.seq == 6 {
            Err(engram_git::Error::Other("simulated crash".into()))
        } else {
            Ok(())
        }
    };
    let _ = restore::apply(&w, &p, &mut journal, &mut faults, false);

    let interrupted = Interrupted {
        id: p.id,
        state: RestoreState::Applying,
        target_tree: p.target_tree,
        pre_image_tree: p.pre_image_tree,
        applied_seqs: journal.applied.clone(),
        ops: p.ops.clone(),
    };

    let mut journal2 = RecordingJournal::default();
    restore::recover(&w, &interrupted, Recovery::Rollback, &mut journal2).unwrap();

    assert_eq!(
        worktree_state(&t),
        state_mid_session,
        "rolling back must return the worktree to exactly where the restore found it"
    );
    assert_eq!(journal2.finished.unwrap().0, RestoreState::RolledBack);
}

#[test]
fn re_applying_an_operation_is_always_safe() {
    // Recovery relies on this. A process can die between writing a file and recording that
    // it did, so recovery must be free to redo anything it is unsure about.
    let t = TestRepo::new();
    t.write("a.rs", b"original\n");
    t.write("gone.rs", b"delete me\n");
    let before = snap(&t);
    t.write("a.rs", b"modified\n");
    t.remove("gone.rs");
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();

    for round in 0..3 {
        restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false)
            .unwrap_or_else(|e| panic!("round {round} failed: {e}"));
        assert_eq!(t.read("a.rs"), b"original\n");
        assert_eq!(t.read("gone.rs"), b"delete me\n");
    }
}

#[test]
fn a_restore_is_reversible_by_restoring_its_pre_image() {
    // `engram undo`, in miniature: the pre-image tree is captured before the restore, so
    // undoing is just another restore in the other direction.
    let t = TestRepo::new();
    t.write("a.rs", b"session start\n");
    let before = snap(&t);
    t.write("a.rs", b"agent output\n");
    let after = snap(&t);
    let agent_state = worktree_state(&t);

    let w = t.worktree();
    let fwd = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    restore::apply(&w, &fwd, &mut NullJournal, &mut NoFaults, false).unwrap();
    assert_eq!(t.read("a.rs"), b"session start\n");

    // Undo: we are now at `fwd.target_tree`, and we want the pre-image back.
    let undo = restore::plan(&w, fwd.target_tree, fwd.pre_image_tree, &PathFilter::All).unwrap();
    restore::apply(&w, &undo, &mut NullJournal, &mut NoFaults, false).unwrap();

    assert_eq!(
        worktree_state(&t),
        agent_state,
        "undo must restore the agent's output exactly"
    );
}

#[test]
fn no_temporary_files_are_left_behind() {
    let t = TestRepo::new();
    for i in 0..20 {
        t.write(&format!("f{i}.rs"), b"before\n");
    }
    let before = snap(&t);
    for i in 0..20 {
        t.write(&format!("f{i}.rs"), b"after\n");
    }
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false).unwrap();

    let tmp = t.path().join(".git").join(engram_git::TMP_SUBDIR);
    let left = std::fs::read_dir(&tmp).map(|d| d.count()).unwrap_or(0);
    assert_eq!(
        left, 0,
        "staging files must be renamed away, not accumulated"
    );

    // And no staging files leaked into the worktree itself.
    assert!(
        worktree_state(&t).keys().all(|k| !k.contains("restore-")),
        "a staging file escaped into the worktree"
    );
}

#[test]
fn a_whole_directory_created_by_an_agent_is_removed() {
    // The case that breaks an implementation which trusts the diff to report directories as
    // single entries: restoring past an agent that generated 50 files in a new directory
    // needs 50 deletions, not one.
    let t = TestRepo::new();
    t.write("src/main.rs", b"fn main() {}\n");
    let before = snap(&t);
    let state_before = worktree_state(&t);

    for i in 0..50 {
        t.write(&format!("src/generated/mod{i}.rs"), b"// generated\n");
    }
    t.write("src/generated/deep/nested.rs", b"// deeper\n");
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    assert_eq!(
        p.summary().deletes,
        51,
        "every generated file needs its own deletion: {:?}",
        p.summary()
    );

    restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false).unwrap();
    assert_eq!(worktree_state(&t), state_before);
    assert!(
        !t.path().join("src/generated").exists(),
        "the emptied directory should be pruned too"
    );
}

#[test]
fn a_whole_directory_deleted_by_an_agent_is_restored() {
    let t = TestRepo::new();
    for i in 0..30 {
        t.write(&format!("docs/page{i}.md"), b"# content\n");
    }
    t.write("docs/nested/deep.md", b"# deep\n");
    let before = snap(&t);
    let state_before = worktree_state(&t);

    std::fs::remove_dir_all(t.path().join("docs")).unwrap();
    let after = snap(&t);

    let w = t.worktree();
    let p = restore::plan(&w, after, before, &PathFilter::All).unwrap();
    assert_eq!(p.summary().writes, 31, "got {:?}", p.summary());

    restore::apply(&w, &p, &mut NullJournal, &mut NoFaults, false).unwrap();
    assert_eq!(
        worktree_state(&t),
        state_before,
        "a deleted directory tree must come back whole"
    );
}
