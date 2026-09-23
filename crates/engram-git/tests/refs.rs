//! The safety contract, tested at the git level.
//!
//! Acceptance criterion 6 of `docs/DESIGN-PHASE1.md` §1: a user's `git log`, current
//! branch and `git status -sb` must be byte-identical before and after anything Engram
//! does, apart from working-tree content. These tests are that criterion.

use engram_core::SnapshotKind;
use engram_git::snapshot::Snapshotter;
use engram_git::testing::TestRepo;
use engram_git::{CaptureAll, CaptureContext, MemoryCache, Worktree, refs};

fn snapshot(t: &TestRepo) -> engram_git::Snapshot {
    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    s.capture_full(
        SnapshotKind::Boundary,
        &CaptureContext::default(),
        &mut cache,
    )
    .unwrap()
}

#[test]
fn snapshotting_leaves_git_state_untouched() {
    let t = TestRepo::new();
    t.write("a.rs", b"one\n");
    t.commit_all("first");
    t.write("b.rs", b"uncommitted\n");
    t.git(&["add", "b.rs"]);
    t.write("c.rs", b"unstaged\n");

    let before_head = t.git(&["rev-parse", "HEAD"]);
    let before_branch = t.git(&["branch", "--show-current"]);
    let before_status = t.git(&["status", "--porcelain=v2", "--branch"]);
    let before_log = t.git(&["log", "--format=%H %T %s"]);
    let before_reflog = t.git(&["reflog", "--format=%H %gs"]);
    let before_index = std::fs::read(t.path().join(".git/index")).unwrap();

    for _ in 0..3 {
        snapshot(&t);
    }

    assert_eq!(before_head, t.git(&["rev-parse", "HEAD"]), "HEAD moved");
    assert_eq!(
        before_branch,
        t.git(&["branch", "--show-current"]),
        "branch changed"
    );
    assert_eq!(
        before_status,
        t.git(&["status", "--porcelain=v2", "--branch"]),
        "status changed: staged/unstaged state must be preserved exactly"
    );
    assert_eq!(
        before_log,
        t.git(&["log", "--format=%H %T %s"]),
        "history changed"
    );
    assert_eq!(
        before_reflog,
        t.git(&["reflog", "--format=%H %gs"]),
        "HEAD reflog was written to"
    );
    assert_eq!(
        before_index,
        std::fs::read(t.path().join(".git/index")).unwrap(),
        "the index was modified"
    );
}

#[test]
fn snapshot_refs_create_no_reflog() {
    // This is not cosmetic. Reflog entries count as reachability roots for `git gc`, so
    // a reflog per snapshot would keep objects alive after retention deleted the ref
    // and silently defeat garbage collection — the unbounded-growth problem the design
    // calls out as real.
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    t.commit_all("first");

    let snap = snapshot(&t);
    let log_path = t.path().join(".git/logs").join(&snap.ref_name);
    assert!(
        !log_path.exists(),
        "a reflog was created at {}, which would pin objects past retention",
        log_path.display()
    );

    let logs_dir = t.path().join(".git/logs/refs/engram");
    assert!(
        !logs_dir.exists(),
        "no reflogs may exist anywhere under refs/engram"
    );
}

#[test]
fn snapshots_land_only_in_the_engram_namespace() {
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    t.commit_all("first");

    let before: Vec<String> = t
        .git(&["for-each-ref", "--format=%(refname)"])
        .lines()
        .map(str::to_owned)
        .collect();

    let snap = snapshot(&t);

    let after: Vec<String> = t
        .git(&["for-each-ref", "--format=%(refname)"])
        .lines()
        .map(str::to_owned)
        .collect();

    let added: Vec<&String> = after.iter().filter(|r| !before.contains(r)).collect();
    assert_eq!(
        added.len(),
        1,
        "expected exactly one new ref, got {added:?}"
    );
    assert_eq!(added[0], &snap.ref_name);
    assert!(added[0].starts_with("refs/engram/snapshot/"));

    // Nothing the user owns disappeared either.
    for r in &before {
        assert!(after.contains(r), "{r} vanished");
    }
}

#[test]
fn the_ref_name_is_derived_from_the_snapshot_id() {
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    let snap = snapshot(&t);

    assert_eq!(snap.ref_name, snap.id.ref_name());
    let resolved = t.git(&["rev-parse", &snap.ref_name]);
    assert_eq!(resolved.trim(), snap.commit.to_string());
}

#[test]
fn creating_the_same_ref_twice_is_an_error_not_a_silent_overwrite() {
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    let head = t.commit_all("first");
    let snap = snapshot(&t);
    let w = t.worktree();

    // Same target. gitoxide alone would treat this as an idempotent no-op; we reject it
    // explicitly, because a ULID collision or a second daemon is a bug worth surfacing.
    let err = refs::create_ref(&w, &snap.ref_name, snap.commit).unwrap_err();
    assert!(
        matches!(err, engram_git::Error::RefAlreadyExists { .. }),
        "got {err}"
    );

    // Different target: the case that would actually destroy a restore point.
    let err = refs::create_ref(&w, &snap.ref_name, head).unwrap_err();
    assert!(
        matches!(err, engram_git::Error::RefAlreadyExists { .. }),
        "got {err}"
    );
    assert_eq!(
        t.git(&["rev-parse", &snap.ref_name]).trim(),
        snap.commit.to_string(),
        "the existing snapshot must be untouched"
    );
}

#[test]
fn writes_outside_the_namespace_are_refused() {
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    let head = t.commit_all("first");
    let w = t.worktree();

    for forbidden in [
        "refs/heads/main",
        "refs/heads/sneaky",
        "refs/tags/v1",
        "refs/remotes/origin/main",
        "refs/stash",
        "HEAD",
        "refs/engram/../heads/main",
    ] {
        let err = refs::create_ref(&w, forbidden, head).unwrap_err();
        assert!(
            matches!(err, engram_git::Error::RefOutsideNamespace { .. }),
            "{forbidden} must be refused by the namespace guard, got {err}"
        );
    }

    // And main is still where it was.
    assert_eq!(
        t.git(&["rev-parse", "refs/heads/main"]).trim(),
        head.to_string()
    );
}

#[test]
fn snapshot_refs_list_in_chronological_order() {
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");

    let mut created = Vec::new();
    for i in 0..8 {
        t.write("a.rs", format!("rev {i}\n").as_bytes());
        created.push(snapshot(&t).ref_name);
    }

    let w = t.worktree();
    let listed: Vec<String> = refs::list_snapshot_refs(&w)
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect();

    assert_eq!(
        listed, created,
        "ULIDs sort in mint order, so the ref listing must be chronological"
    );
}

#[test]
fn deleting_a_snapshot_ref_leaves_other_refs_alone() {
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    let head = t.commit_all("first");
    let first = snapshot(&t);
    t.write("a.rs", b"y\n");
    let second = snapshot(&t);

    let w = t.worktree();
    refs::delete_ref(&w, &first.ref_name).unwrap();

    assert!(
        refs::list_snapshot_refs(&w)
            .unwrap()
            .iter()
            .all(|(n, _)| n != &first.ref_name)
    );
    assert_eq!(
        t.git(&["rev-parse", &second.ref_name]).trim(),
        second.commit.to_string(),
        "the other snapshot survives"
    );
    assert_eq!(t.git(&["rev-parse", "HEAD"]).trim(), head.to_string());

    // The base commit is still reachable from the surviving snapshot, which is why
    // parenting onto HEAD matters.
    let fsck = t.fsck();
    assert!(!fsck.contains("error"), "{fsck}");
}

#[test]
fn a_reftable_repository_is_refused_before_anything_is_written() {
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    std::fs::write(
        t.path().join(".git/config"),
        "[core]\n\trepositoryformatversion = 1\n[extensions]\n\trefStorage = reftable\n",
    )
    .unwrap();

    let w = Worktree::open(t.path()).unwrap();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let err = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap_err();

    assert!(
        matches!(err, engram_git::Error::ReftableUnsupported(_)),
        "got {err}"
    );
}

#[test]
fn a_linked_worktree_shares_the_object_database() {
    // Snapshots taken in one linked worktree must be visible from its siblings, since
    // they share refs and objects. Each worktree still has its own HEAD.
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    t.commit_all("first");

    // Its own managed temp dir, so nothing is left behind next to the repo to collide
    // with the next run.
    let holder = tempfile::tempdir().unwrap();
    let linked = holder.path().join("linked");
    t.git(&[
        "worktree",
        "add",
        "--quiet",
        linked.to_str().unwrap(),
        "-b",
        "side",
    ]);

    let w = Worktree::open(&linked).unwrap();
    assert_ne!(
        w.git_dir(),
        w.common_dir(),
        "a linked worktree has its own git dir"
    );
    assert_eq!(w.head_ref_name().as_deref(), Some("refs/heads/side"));

    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    // Visible from the main worktree, because the object database is shared.
    assert_eq!(
        t.git(&["rev-parse", &snap.ref_name]).trim(),
        snap.commit.to_string()
    );
}
