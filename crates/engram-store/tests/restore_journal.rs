//! The durable restore journal.
//!
//! The question these tests answer is the one that matters after a crash: **reopen the
//! database as a fresh process would, and is what survived enough to finish or reverse
//! safely?** In-memory assertions cannot answer it, so every test here writes to a real
//! file and reopens it.

use engram_core::{RestoreRequester, RestoreState, SnapshotKind};
use engram_git::restore::{self, NoFaults, PathFilter, RestoreJournal};
use engram_git::snapshot::Snapshotter;
use engram_git::testing::TestRepo;
use engram_git::{CaptureAll, CaptureContext, MemoryCache, Worktree};
use engram_store::{Store, find_interrupted, last_applied};

struct Fixture {
    repo: TestRepo,
    db: tempfile::TempDir,
    repo_id: engram_core::RepoId,
    pre_snapshot: engram_core::SnapshotId,
    target_snapshot: engram_core::SnapshotId,
    pre_tree: gix::ObjectId,
    target_tree: gix::ObjectId,
}

/// A repo whose worktree holds the "agent output" state, with snapshots of both states
/// recorded in the database.
fn fixture(files: usize) -> Fixture {
    let repo = TestRepo::new();
    for i in 0..files {
        repo.write(&format!("src/f{i}.rs"), b"original\n");
    }
    let (target_snapshot_id, target_tree) = capture(&repo, SnapshotKind::Boundary);

    for i in 0..files {
        repo.write(&format!("src/f{i}.rs"), b"agent output\n");
    }
    let (pre_snapshot_id, pre_tree) = capture(&repo, SnapshotKind::Burst);

    let db = tempfile::tempdir().unwrap();
    let repo_id = engram_core::RepoId::new();
    {
        let store = Store::open_writer(db.path().join("engram.db")).unwrap();
        let c = store.conn();
        c.execute(
            "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                              needs_full_scan, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?3, '{}', 'p', 0, 0, 0)",
            rusqlite::params![
                repo_id,
                repo.path().to_string_lossy(),
                repo.path().join(".git").to_string_lossy()
            ],
        )
        .unwrap();
        for (id, tree, kind) in [
            (target_snapshot_id, target_tree, "boundary"),
            (pre_snapshot_id, pre_tree, "pre_restore"),
        ] {
            c.execute(
                "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, kind,
                                      fidelity, created_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, 'full', 0)",
                rusqlite::params![id, repo_id, tree.to_string(), id.ref_name(), kind],
            )
            .unwrap();
        }
    }

    Fixture {
        repo,
        db,
        repo_id,
        pre_snapshot: pre_snapshot_id,
        target_snapshot: target_snapshot_id,
        pre_tree,
        target_tree,
    }
}

fn capture(t: &TestRepo, kind: SnapshotKind) -> (engram_core::SnapshotId, gix::ObjectId) {
    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut c = MemoryCache::new();
    let snap = s
        .capture_full(kind, &CaptureContext::default(), &mut c)
        .unwrap();
    (snap.id, snap.tree)
}

impl Fixture {
    fn open(&self) -> Store {
        Store::open_writer(self.db.path().join("engram.db")).unwrap()
    }
    fn worktree(&self) -> Worktree {
        Worktree::open(self.repo.path()).unwrap()
    }
}

#[test]
fn the_plan_is_durable_before_any_operation_runs() {
    let f = fixture(6);
    let w = f.worktree();
    let plan = restore::plan(&w, f.pre_tree, f.target_tree, &PathFilter::All).unwrap();
    assert_eq!(plan.len(), 6);

    {
        let store = f.open();
        let mut journal = engram_store::SqliteRestoreJournal::new(
            store.conn(),
            f.repo_id,
            f.target_snapshot,
            f.pre_snapshot,
            RestoreRequester::Cli,
        );
        journal.persist_plan(&plan).unwrap();
        // Nothing applied yet, and the store is dropped here as if the process ended.
    }

    // Reopen, as a fresh daemon would.
    let store = f.open();
    let found = find_interrupted(store.conn(), f.repo_id).unwrap();
    assert_eq!(found.len(), 1, "a planned restore must be discoverable");
    let i = &found[0].interrupted;
    assert_eq!(i.state, RestoreState::Planned);
    assert_eq!(i.ops.len(), 6, "every operation must have survived");
    assert!(
        i.applied_seqs.is_empty(),
        "nothing ran, so nothing may be recorded as applied"
    );
    assert_eq!(i.remaining().len(), 6);
    assert_eq!(i.pre_image_tree, f.pre_tree);
    assert_eq!(i.target_tree, f.target_tree);
}

#[test]
fn an_interrupted_restore_is_recoverable_after_reopening_the_database() {
    let f = fixture(10);
    let w = f.worktree();
    let plan = restore::plan(&w, f.pre_tree, f.target_tree, &PathFilter::All).unwrap();

    // Fail partway, exactly as a crash would leave things.
    {
        let store = f.open();
        let mut journal = engram_store::SqliteRestoreJournal::new(
            store.conn(),
            f.repo_id,
            f.target_snapshot,
            f.pre_snapshot,
            RestoreRequester::Cli,
        );
        let mut faults = |op: &restore::Op| -> engram_git::Result<()> {
            if op.seq == 4 {
                Err(engram_git::Error::Other("crash".into()))
            } else {
                Ok(())
            }
        };
        let _ = restore::apply(&w, &plan, &mut journal, &mut faults, false);
    }

    // A fresh process finds it and finishes forward.
    let store = f.open();
    let found = find_interrupted(store.conn(), f.repo_id).unwrap();
    assert_eq!(found.len(), 1, "a failed restore must still be found");

    let record = &found[0];
    assert_eq!(record.interrupted.applied_seqs.len(), 3, "three landed");
    assert_eq!(record.interrupted.remaining().len(), 7);
    assert_eq!(record.repo, f.repo_id);
    assert_eq!(record.pre_restore_snapshot, f.pre_snapshot);

    let mut journal = engram_store::SqliteRestoreJournal::new(
        store.conn(),
        f.repo_id,
        f.target_snapshot,
        f.pre_snapshot,
        RestoreRequester::Cli,
    );
    restore::recover(
        &w,
        &record.interrupted,
        restore::Recovery::Forward,
        &mut journal,
    )
    .unwrap();

    for i in 0..10 {
        assert_eq!(
            f.repo.read(&format!("src/f{i}.rs")),
            b"original\n",
            "file {i} not restored"
        );
    }
    assert!(
        find_interrupted(store.conn(), f.repo_id)
            .unwrap()
            .is_empty(),
        "a completed restore must no longer be reported as interrupted"
    );
}

#[test]
fn a_failed_restore_records_why() {
    let f = fixture(5);
    let w = f.worktree();
    let plan = restore::plan(&w, f.pre_tree, f.target_tree, &PathFilter::All).unwrap();

    let store = f.open();
    let mut journal = engram_store::SqliteRestoreJournal::new(
        store.conn(),
        f.repo_id,
        f.target_snapshot,
        f.pre_snapshot,
        RestoreRequester::Mcp,
    );
    let mut faults = |op: &restore::Op| -> engram_git::Result<()> {
        if op.seq == 2 {
            Err(engram_git::Error::Other("disk full".into()))
        } else {
            Ok(())
        }
    };
    let _ = restore::apply(&w, &plan, &mut journal, &mut faults, false);

    let (state, error, applied, total, requester): (String, Option<String>, i64, i64, String) = store
        .conn()
        .query_row(
            "SELECT state, error, ops_applied, ops_total, requested_by FROM restore WHERE id = ?1",
            rusqlite::params![plan.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();

    assert_eq!(state, "failed");
    assert!(
        error.unwrap().contains("disk full"),
        "the reason must be recorded"
    );
    assert_eq!(applied, 1);
    assert_eq!(total, 5);
    assert_eq!(
        requester, "mcp",
        "who asked matters: an agent-initiated restore is audited differently"
    );
}

#[test]
fn undo_resolves_to_the_pre_image_of_the_last_applied_restore() {
    let f = fixture(3);
    let w = f.worktree();
    let plan = restore::plan(&w, f.pre_tree, f.target_tree, &PathFilter::All).unwrap();

    let store = f.open();
    assert!(
        last_applied(store.conn(), f.repo_id).unwrap().is_none(),
        "nothing to undo yet"
    );

    let mut journal = engram_store::SqliteRestoreJournal::new(
        store.conn(),
        f.repo_id,
        f.target_snapshot,
        f.pre_snapshot,
        RestoreRequester::Cli,
    );
    restore::apply(&w, &plan, &mut journal, &mut NoFaults, false).unwrap();

    let (id, pre) = last_applied(store.conn(), f.repo_id).unwrap().unwrap();
    assert_eq!(id, plan.id);
    assert_eq!(
        pre, f.pre_snapshot,
        "undo must target the snapshot taken before the restore"
    );
}

#[test]
fn the_schema_refuses_a_restore_with_no_pre_image() {
    // The invariant, at the layer that cannot be refactored away. Asserted here as well as
    // in the schema conformance test because this is the module that writes the row.
    let f = fixture(2);
    let store = f.open();
    let err = store
        .conn()
        .execute(
            "INSERT INTO restore(id, repo_id, target_snapshot_id, pre_restore_snapshot_id,
                                 requested_by, state, ops_total, started_at)
             VALUES ('X', ?1, ?2, NULL, 'cli', 'planned', 1, 0)",
            rusqlite::params![f.repo_id, f.target_snapshot],
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("pre_restore_snapshot_id"),
        "got {err}"
    );
}

#[test]
fn ops_are_persisted_with_everything_needed_to_replay_them() {
    // Recovery happens in a different process from planning, so the row must be
    // self-sufficient: path, kind, blob and mode. A missing blob sha would make a write op
    // unreplayable and the restore unrecoverable.
    let f = fixture(4);
    let w = f.worktree();
    f.repo.write_executable("run.sh", b"#!/bin/sh\n");
    f.repo.symlink("link", "run.sh");
    let (_, pre_tree) = capture(&f.repo, SnapshotKind::Burst);

    let plan = restore::plan(&w, pre_tree, f.target_tree, &PathFilter::All).unwrap();
    let store = f.open();
    engram_store::restores::persist_plan(
        store.conn(),
        &plan,
        &engram_store::restores::PlanRecord {
            repo: f.repo_id,
            target_snapshot: f.target_snapshot,
            pre_restore_snapshot: f.pre_snapshot,
            requested_by: RestoreRequester::Cli,
            path_filter_json: None,
            undoes: None,
        },
    )
    .unwrap();

    let found = find_interrupted(store.conn(), f.repo_id).unwrap();
    let ops = &found[0].interrupted.ops;
    assert_eq!(ops.len(), plan.ops.len());
    for (loaded, planned) in ops.iter().zip(&plan.ops) {
        assert_eq!(loaded.seq, planned.seq);
        assert_eq!(loaded.path, planned.path);
        assert_eq!(loaded.kind, planned.kind);
        assert_eq!(loaded.blob, planned.blob, "blob sha must round-trip");
        assert_eq!(loaded.mode, planned.mode, "mode must round-trip");
    }
    assert!(
        ops.iter()
            .any(|o| o.kind == engram_core::RestoreOpKind::Delete),
        "expected the symlink and script to be removed: {ops:?}"
    );
}

#[test]
fn restores_in_other_repositories_are_not_reported() {
    let f = fixture(2);
    let w = f.worktree();
    let plan = restore::plan(&w, f.pre_tree, f.target_tree, &PathFilter::All).unwrap();

    let store = f.open();
    engram_store::restores::persist_plan(
        store.conn(),
        &plan,
        &engram_store::restores::PlanRecord {
            repo: f.repo_id,
            target_snapshot: f.target_snapshot,
            pre_restore_snapshot: f.pre_snapshot,
            requested_by: RestoreRequester::Cli,
            path_filter_json: None,
            undoes: None,
        },
    )
    .unwrap();

    let other = engram_core::RepoId::new();
    store
        .conn()
        .execute(
            "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                              needs_full_scan, created_at, updated_at)
             VALUES (?1, '/elsewhere', '/elsewhere/.git', '/elsewhere/.git', '{}', 'p', 0, 0, 0)",
            rusqlite::params![other],
        )
        .unwrap();

    assert_eq!(find_interrupted(store.conn(), f.repo_id).unwrap().len(), 1);
    assert!(
        find_interrupted(store.conn(), other).unwrap().is_empty(),
        "recovery must be scoped per repository"
    );
}
