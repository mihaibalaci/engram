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
            label: None,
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
            label: None,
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

// ---------------------------------------------------------------------------
// Sync (migration 0006): the terminal state and its outbox reference commit together
// (AC-11), and the row says what kind of restore it was (design §6.5).
// ---------------------------------------------------------------------------

fn outbox_rows(store: &Store) -> Vec<(String, String, i64)> {
    let mut stmt = store
        .conn()
        .prepare("SELECT kind, subject_id, touch FROM sync_outbox ORDER BY seq")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

fn state_of(store: &Store, id: engram_core::RestoreId) -> String {
    store
        .conn()
        .query_row(
            "SELECT state FROM restore WHERE id = ?1",
            rusqlite::params![id],
            |r| r.get(0),
        )
        .unwrap()
}

/// A journal through `mark_applying`, ready for its terminal `finish`.
fn applying<'a>(
    f: &Fixture,
    store: &'a Store,
    sync: bool,
) -> (engram_store::SqliteRestoreJournal<'a>, restore::Plan) {
    let w = f.worktree();
    let plan = restore::plan(&w, f.pre_tree, f.target_tree, &PathFilter::All).unwrap();
    let mut journal = engram_store::SqliteRestoreJournal::new(
        store.conn(),
        f.repo_id,
        f.target_snapshot,
        f.pre_snapshot,
        RestoreRequester::Cli,
    )
    .with_sync(sync);
    journal.persist_plan(&plan).unwrap();
    journal.mark_applying(plan.id).unwrap();
    (journal, plan)
}

#[test]
fn a_synced_finish_commits_the_state_and_its_outbox_row_together() {
    let f = fixture(2);
    let store = f.open();
    let (mut journal, plan) = applying(&f, &store, true);
    journal
        .finish(plan.id, RestoreState::Applied, None)
        .unwrap();
    assert_eq!(journal.enqueued(), 1);
    assert_eq!(state_of(&store, plan.id), "applied");
    assert_eq!(
        outbox_rows(&store),
        vec![("restore".to_owned(), plan.id.to_string(), 0)]
    );
}

#[test]
fn a_failed_outbox_insert_leaves_neither_the_state_change_nor_a_row() {
    let f = fixture(2);
    let store = f.open();
    let (mut journal, plan) = applying(&f, &store, true);
    store
        .conn()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_outbox BEFORE INSERT ON sync_outbox
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
    let err = journal
        .finish(plan.id, RestoreState::Applied, None)
        .unwrap_err();
    assert!(err.to_string().contains("injected"), "got {err}");
    assert_eq!(journal.enqueued(), 0);
    assert_eq!(
        state_of(&store, plan.id),
        "applying",
        "the state change must roll back with the outbox insert"
    );
    assert!(outbox_rows(&store).is_empty());
}

#[test]
fn a_finish_for_an_already_pending_restore_touches_its_row() {
    let f = fixture(2);
    let store = f.open();
    let (mut journal, plan) = applying(&f, &store, true);
    let id = plan.id.to_string();
    engram_store::outbox::enqueue(
        store.conn(),
        &engram_store::outbox::Enqueue {
            repo: f.repo_id,
            kind: engram_core::OutboxKind::Restore,
            subject: &id,
            now: engram_core::Micros(1),
        },
    )
    .unwrap();
    journal
        .finish(plan.id, RestoreState::Failed, Some("x"))
        .unwrap();
    assert_eq!(journal.enqueued(), 0, "a touch is not a new row");
    assert_eq!(outbox_rows(&store), vec![("restore".to_owned(), id, 1)]);
}

#[test]
fn an_unsynced_journal_and_non_terminal_states_write_no_outbox_row() {
    let f = fixture(2);
    let store = f.open();
    let (mut journal, plan) = applying(&f, &store, false);
    journal
        .finish(plan.id, RestoreState::Applied, None)
        .unwrap();
    assert_eq!(state_of(&store, plan.id), "applied");
    assert!(outbox_rows(&store).is_empty(), "local mode keeps no outbox");

    // `mark_applying` on a synced journal is not terminal either.
    let f = fixture(2);
    let store = f.open();
    let (_journal, _plan) = applying(&f, &store, true);
    assert!(outbox_rows(&store).is_empty());
}

#[test]
fn the_label_is_recorded_and_an_undo_inherits_scope_and_intent() {
    use engram_core::{IntentId, RestoreOp, RestoreScope};
    use engram_store::restores::RestoreLabel;

    let f = fixture(2);
    let store = f.open();
    let w = f.worktree();
    let intent = IntentId::new();
    let plan = restore::plan(&w, f.pre_tree, f.target_tree, &PathFilter::All).unwrap();
    let mut journal = engram_store::SqliteRestoreJournal::new(
        store.conn(),
        f.repo_id,
        f.target_snapshot,
        f.pre_snapshot,
        RestoreRequester::Cli,
    )
    .with_label(RestoreLabel::for_request(Some(intent), true, false));
    journal.persist_plan(&plan).unwrap();

    let undo_plan = restore::plan(&w, f.target_tree, f.pre_tree, &PathFilter::All).unwrap();
    let mut undo = engram_store::SqliteRestoreJournal::new(
        store.conn(),
        f.repo_id,
        f.pre_snapshot,
        f.target_snapshot,
        RestoreRequester::Cli,
    )
    .undoing(plan.id)
    .with_label(RestoreLabel::reversing(RestoreOp::Undo));
    undo.persist_plan(&undo_plan).unwrap();

    let row = |id: engram_core::RestoreId| -> (String, String, Option<String>) {
        store
            .conn()
            .query_row(
                "SELECT op, scope, intent_id FROM restore WHERE id = ?1",
                rusqlite::params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    assert_eq!(
        row(plan.id),
        (
            "restore".into(),
            "before_intent".into(),
            Some(intent.to_string())
        )
    );
    assert_eq!(
        row(undo_plan.id),
        (
            "undo".into(),
            "before_intent".into(),
            Some(intent.to_string())
        )
    );

    // The §6.5 mapping, every row of the table.
    let i = Some(intent);
    assert_eq!(
        RestoreLabel::for_request(i, true, true).scope,
        RestoreScope::Paths
    );
    assert_eq!(RestoreLabel::for_request(i, true, true).intent, i);
    assert_eq!(
        RestoreLabel::for_request(None, false, true).scope,
        RestoreScope::Paths
    );
    assert_eq!(
        RestoreLabel::for_request(i, true, false).scope,
        RestoreScope::BeforeIntent
    );
    assert_eq!(
        RestoreLabel::for_request(i, false, false).scope,
        RestoreScope::Intent
    );
    assert_eq!(
        RestoreLabel::for_request(None, true, false).scope,
        RestoreScope::Snapshot
    );
    assert_eq!(RestoreLabel::for_request(None, false, false).intent, None);
}
