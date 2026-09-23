//! Integration tests for snapshot capture, against real git repositories.
//!
//! The recurring question in each test is whether stock git agrees with what we wrote.
//! `git fsck --strict` and `git ls-tree` are the arbiters, because hand-built trees can
//! be subtly wrong — entry ordering especially — in ways nothing else notices until
//! much later.

use std::collections::BTreeSet;

use engram_core::{Fidelity, OmissionReason, RepoState, SnapshotKind};
use engram_git::snapshot::Snapshotter;
use engram_git::testing::TestRepo;
use engram_git::{CaptureAll, CaptureContext, DenyList, MemoryCache, RelPath, Trailers};

fn changed(paths: &[&str]) -> BTreeSet<RelPath> {
    paths.iter().map(|p| RelPath::new(*p).unwrap()).collect()
}

#[test]
fn a_full_capture_produces_a_tree_git_agrees_with() {
    let t = TestRepo::new();
    t.write("src/main.rs", b"fn main() {}\n");
    t.write("src/lib/util.rs", b"pub fn u() {}\n");
    t.write("README.md", b"# hi\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    assert_eq!(snap.file_count, 3);
    assert_eq!(snap.fidelity, Fidelity::Full);
    assert!(snap.is_complete());

    let fsck = t.fsck();
    assert!(
        !fsck.contains("error") && !fsck.contains("fatal"),
        "git fsck rejected our objects:\n{fsck}"
    );

    // Stock git must be able to read the tree, with the right contents and modes.
    let listed = t.git(&["ls-tree", "-r", &snap.tree.to_string()]);
    assert!(listed.contains("src/main.rs"), "{listed}");
    assert!(listed.contains("src/lib/util.rs"), "{listed}");
    assert!(listed.contains("README.md"), "{listed}");
    assert!(listed.lines().all(|l| l.starts_with("100644")), "{listed}");
}

#[test]
fn modes_and_symlinks_round_trip_through_git() {
    let t = TestRepo::new();
    t.write("plain.txt", b"a\n");
    t.write_executable("run.sh", b"#!/bin/sh\necho hi\n");
    t.symlink("link", "plain.txt");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    let listed = t.git(&["ls-tree", "-r", &snap.tree.to_string()]);
    let mode_of = |name: &str| -> String {
        listed
            .lines()
            .find(|l| l.ends_with(name))
            .unwrap_or_else(|| panic!("{name} missing from:\n{listed}"))
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
    };
    assert_eq!(mode_of("plain.txt"), "100644");
    assert_eq!(mode_of("run.sh"), "100755", "exec bit must be preserved");
    assert_eq!(mode_of("link"), "120000", "symlink must be a link entry");

    // The symlink blob holds the target path, and the link was not followed.
    let blob = listed
        .lines()
        .find(|l| l.ends_with("link"))
        .unwrap()
        .split_whitespace()
        .nth(2)
        .unwrap()
        .to_owned();
    assert_eq!(t.git(&["cat-file", "-p", &blob]).trim(), "plain.txt");
}

#[test]
fn blobs_are_raw_worktree_bytes_with_no_filtering() {
    // Engram bypasses clean/smudge and eol conversion so snapshot and restore are
    // byte-exact inverses. CRLF must survive verbatim even though .gitattributes asks
    // git to normalise it.
    let t = TestRepo::new();
    t.write(".gitattributes", b"*.txt text eol=lf\n");
    t.write("crlf.txt", b"line one\r\nline two\r\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    assert!(
        snap.filters_bypassed,
        "a repo declaring eol= must be flagged, since our blobs will differ from git's"
    );

    let listed = t.git(&["ls-tree", "-r", &snap.tree.to_string()]);
    let blob = listed
        .lines()
        .find(|l| l.ends_with("crlf.txt"))
        .unwrap()
        .split_whitespace()
        .nth(2)
        .unwrap()
        .to_owned();
    let bytes = std::process::Command::new("git")
        .current_dir(t.path())
        .args(["cat-file", "blob", &blob])
        .output()
        .unwrap()
        .stdout;
    assert_eq!(
        bytes, b"line one\r\nline two\r\n",
        "CRLF must be preserved byte for byte"
    );
}

#[test]
fn empty_directories_are_recorded_because_trees_cannot_hold_them() {
    let t = TestRepo::new();
    t.write("src/main.rs", b"fn main() {}\n");
    t.mkdir("src/generated");
    t.mkdir("artifacts");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    let dirs: BTreeSet<&str> = snap.empty_dirs.iter().map(String::as_str).collect();
    assert!(dirs.contains("src/generated"), "got {dirs:?}");
    assert!(dirs.contains("artifacts"), "got {dirs:?}");
    assert!(
        !dirs.contains("src"),
        "src holds main.rs, so it is not empty"
    );

    // And the fact survives in the commit message, so restore can recreate them even
    // if the index is gone.
    let msg = t.git(&["log", "-1", "--format=%B", &snap.commit.to_string()]);
    let parsed = Trailers::parse(&msg);
    assert!(parsed.empty_dirs.contains(&"src/generated".to_string()));
}

#[test]
fn the_snapshot_commit_parents_onto_head() {
    let t = TestRepo::new();
    t.write("a.txt", b"one\n");
    let head = t.commit_all("first");
    t.write("a.txt", b"two\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(SnapshotKind::Burst, &CaptureContext::default(), &mut cache)
        .unwrap();

    assert_eq!(snap.head, Some(head));
    let parents = t.git(&["rev-list", "--parents", "-n", "1", &snap.commit.to_string()]);
    assert!(
        parents.trim().ends_with(&head.to_string()),
        "snapshot must parent onto HEAD so the base commit stays reachable: {parents}"
    );

    // The payoff: stock git can diff a snapshot against real history.
    let diff = t.git(&[
        "diff",
        "--name-only",
        &head.to_string(),
        &snap.commit.to_string(),
    ]);
    assert_eq!(diff.trim(), "a.txt");
}

#[test]
fn snapshots_work_in_a_repository_with_no_commits() {
    // `git init` then an agent writing files before the first commit is a normal way to
    // start, and it must not be the one case where there is no safety net.
    let t = TestRepo::new();
    t.write("first.rs", b"fn main() {}\n");

    let w = t.worktree();
    assert_eq!(w.head_commit(), None);
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    assert_eq!(snap.head, None);
    assert_eq!(snap.file_count, 1);
    let parents = t.git(&["rev-list", "--parents", "-n", "1", &snap.commit.to_string()]);
    assert_eq!(
        parents.trim(),
        snap.commit.to_string(),
        "a root snapshot commit has no parents"
    );
}

#[test]
fn an_incremental_capture_only_touches_the_paths_it_is_given() {
    let t = TestRepo::new();
    for i in 0..200 {
        t.write(
            &format!("src/d{}/f{i}.rs", i % 10),
            format!("// {i}\n").as_bytes(),
        );
    }

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let base = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();
    assert_eq!(base.file_count, 200);

    t.write("src/d0/f0.rs", b"// changed one\n");
    t.write("src/d1/f1.rs", b"// changed two\n");

    let snap = s
        .capture_incremental(
            base.tree,
            &changed(&["src/d0/f0.rs", "src/d1/f1.rs"]),
            SnapshotKind::Burst,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    // The evidence that it is genuinely incremental: two paths examined, not 200.
    assert_eq!(snap.cache_misses, 2, "only the changed paths may be hashed");
    assert_eq!(snap.cache_hits, 0);
    assert_eq!(snap.blobs_written, 2);
    assert_eq!(snap.fidelity, Fidelity::Incremental);
    assert_ne!(snap.tree, base.tree);

    // And the resulting tree is complete, not just a two-file tree.
    let listed = t.git(&["ls-tree", "-r", "--name-only", &snap.tree.to_string()]);
    assert_eq!(
        listed.lines().count(),
        200,
        "unchanged files must be carried over"
    );

    let diff = t.git(&[
        "diff",
        "--name-only",
        &base.tree.to_string(),
        &snap.tree.to_string(),
    ]);
    let mut names: Vec<&str> = diff.lines().collect();
    names.sort_unstable();
    assert_eq!(names, vec!["src/d0/f0.rs", "src/d1/f1.rs"]);
}

#[test]
fn two_paths_written_with_identical_content_cost_one_blob() {
    // Content addressing, not path addressing. An agent writing the same boilerplate to
    // several files — which they do constantly — pays for one object.
    let t = TestRepo::new();
    t.write("a.rs", b"seed\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let base = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    t.write("x.rs", b"// generated\n");
    t.write("y.rs", b"// generated\n");
    t.write("z.rs", b"// generated\n");

    let snap = s
        .capture_incremental(
            base.tree,
            &changed(&["x.rs", "y.rs", "z.rs"]),
            SnapshotKind::Burst,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    assert_eq!(snap.cache_misses, 3, "all three had to be hashed");
    assert_eq!(snap.blobs_written, 1, "but they share one object");
}

#[test]
fn an_incremental_capture_of_unchanged_paths_is_a_no_op() {
    let t = TestRepo::new();
    t.write("a.rs", b"one\n");
    t.write("b.rs", b"two\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let base = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    // Let the clock advance past the hash timestamp so the entries are not racily
    // clean, which is exactly the condition that must produce a cache hit.
    std::thread::sleep(std::time::Duration::from_millis(20));

    let snap = s
        .capture_incremental(
            base.tree,
            &changed(&["a.rs", "b.rs"]),
            SnapshotKind::Burst,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    assert_eq!(snap.cache_hits, 2, "unchanged files must not be re-hashed");
    assert_eq!(snap.cache_misses, 0);
    assert_eq!(snap.blobs_written, 0, "nothing new to write");
    assert_eq!(
        snap.tree, base.tree,
        "identical content must produce the identical tree id"
    );
}

#[test]
fn a_deleted_path_is_removed_from_the_tree() {
    let t = TestRepo::new();
    t.write("keep.rs", b"keep\n");
    t.write("gone.rs", b"gone\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let base = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    t.remove("gone.rs");
    let snap = s
        .capture_incremental(
            base.tree,
            &changed(&["gone.rs"]),
            SnapshotKind::Burst,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    let listed = t.git(&["ls-tree", "-r", "--name-only", &snap.tree.to_string()]);
    assert_eq!(listed.trim(), "keep.rs");
}

#[test]
fn reverting_a_file_reuses_the_original_blob() {
    // Content-addressed dedup, which is why snapshotting every burst is affordable.
    let t = TestRepo::new();
    t.write("a.rs", b"original\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let base = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    t.write("a.rs", b"modified\n");
    let mid = s
        .capture_incremental(
            base.tree,
            &changed(&["a.rs"]),
            SnapshotKind::Burst,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();
    assert_eq!(mid.blobs_written, 1);

    t.write("a.rs", b"original\n");
    let back = s
        .capture_incremental(
            mid.tree,
            &changed(&["a.rs"]),
            SnapshotKind::Burst,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    assert_eq!(
        back.blobs_written, 0,
        "the original blob is already in the odb; reverting must cost no write"
    );
    assert_eq!(
        back.tree, base.tree,
        "and the tree returns to its earlier id"
    );
}

#[test]
fn secrets_are_refused_and_the_refusal_is_recorded() {
    let t = TestRepo::new();
    t.write("src/main.rs", b"fn main() {}\n");
    t.write(".env", b"AWS_SECRET_ACCESS_KEY=hunter2\n");
    t.write(".env.local", b"DATABASE_URL=postgres://u:p@h/db\n");
    t.write(".env.example", b"DATABASE_URL=\n");
    t.write("certs/server.key", b"-----BEGIN PRIVATE KEY-----\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, DenyList::default());
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    let captured = t.git(&["ls-tree", "-r", "--name-only", &snap.tree.to_string()]);
    let captured: BTreeSet<&str> = captured.lines().collect();
    assert!(captured.contains("src/main.rs"));
    assert!(
        captured.contains(".env.example"),
        "the example file exists to be committed"
    );
    for secret in [".env", ".env.local", "certs/server.key"] {
        assert!(
            !captured.contains(secret),
            "{secret} must never reach the object database"
        );
    }

    // Refusals are recorded, never silent.
    assert_eq!(snap.fidelity, Fidelity::Partial);
    assert!(!snap.is_complete());
    let omitted: BTreeSet<&str> = snap.omissions.iter().map(|o| o.path.as_str()).collect();
    assert_eq!(
        omitted,
        BTreeSet::from([".env", ".env.local", "certs/server.key"])
    );
    assert!(
        snap.omissions
            .iter()
            .all(|o| o.reason == OmissionReason::DeniedSensitive && o.rule.is_some())
    );

    // And survive in the commit message.
    let msg = t.git(&["log", "-1", "--format=%B", &snap.commit.to_string()]);
    let parsed = Trailers::parse(&msg);
    assert_eq!(parsed.omitted.len(), 3, "{:?}", parsed.omitted);
    assert!(parsed.omitted.iter().any(|o| o.starts_with(".env.local (")));
}

#[test]
fn bulk_directories_are_pruned_not_walked() {
    let t = TestRepo::new();
    t.write("src/main.rs", b"fn main() {}\n");
    for i in 0..50 {
        t.write(
            &format!("node_modules/pkg{i}/index.js"),
            b"module.exports={}\n",
        );
    }
    t.write("target/debug/artifact.bin", b"\x00\x01\x02");

    let w = t.worktree();
    let s = Snapshotter::new(&w, DenyList::default());
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    assert_eq!(snap.file_count, 1, "only src/main.rs should be captured");
    assert!(
        snap.omissions.is_empty(),
        "pruned directories must not generate 50 omission rows: {:?}",
        snap.omissions
    );
}

#[test]
fn a_file_that_becomes_sensitive_is_removed_from_later_snapshots() {
    let t = TestRepo::new();
    t.write("notes.txt", b"harmless\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, DenyList::default());
    let mut cache = MemoryCache::new();
    let base = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();
    assert_eq!(base.file_count, 1);

    // The agent renames it to something the policy refuses, and writes a secret there.
    t.remove("notes.txt");
    t.write(".env", b"TOKEN=abc\n");

    let snap = s
        .capture_incremental(
            base.tree,
            &changed(&["notes.txt", ".env"]),
            SnapshotKind::Burst,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    let listed = t.git(&["ls-tree", "-r", "--name-only", &snap.tree.to_string()]);
    assert!(listed.trim().is_empty(), "got: {listed}");
    assert_eq!(snap.omissions.len(), 1);
    assert_eq!(snap.omissions[0].path, ".env");
}

#[test]
fn oversized_files_are_omitted_with_their_size() {
    let t = TestRepo::new();
    t.write("small.bin", &vec![0u8; 1024]);
    t.write("huge.bin", &vec![0u8; 3 * 1024 * 1024]);

    let w = t.worktree();
    let s = Snapshotter::new(&w, DenyList::default());
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    assert_eq!(snap.file_count, 1);
    assert_eq!(snap.omissions.len(), 1);
    assert_eq!(snap.omissions[0].path, "huge.bin");
    assert_eq!(snap.omissions[0].reason, OmissionReason::TooLarge);
    assert_eq!(snap.omissions[0].size_bytes, Some(3 * 1024 * 1024));
}

#[test]
fn the_git_directory_is_never_captured() {
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    t.commit_all("first");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    let listed = t.git(&["ls-tree", "-r", "--name-only", &snap.tree.to_string()]);
    assert!(
        listed.lines().all(|l| !l.starts_with(".git")),
        "captured git internals:\n{listed}"
    );
    assert_eq!(listed.trim(), "a.rs");
}

#[test]
fn capture_records_repo_state_so_restore_can_refuse() {
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    let head = t.commit_all("first");
    std::fs::write(t.path().join(".git/MERGE_HEAD"), format!("{head}\n")).unwrap();
    t.write("a.rs", b"conflicted\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let snap = s
        .capture_full(SnapshotKind::Burst, &CaptureContext::default(), &mut cache)
        .unwrap();

    // Capturing mid-merge is fine and desirable. Restoring into one is not, and the
    // snapshot records which it was.
    assert_eq!(snap.repo_state, RepoState::Merge);
    assert!(!snap.repo_state.is_restorable());
    let msg = t.git(&["log", "-1", "--format=%B", &snap.commit.to_string()]);
    assert_eq!(Trailers::parse(&msg).repo_state.as_deref(), Some("merge"));
}

#[test]
fn intent_metadata_reaches_the_commit_message() {
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");

    let w = t.worktree();
    let s = Snapshotter::new(&w, CaptureAll);
    let mut cache = MemoryCache::new();
    let ctx = CaptureContext {
        intent_title: Some("add rate limiting to the public API".into()),
        intent_id: Some("01JI0X8F2K9QWERTYUIOPASDFG".into()),
        agent: Some("claude-code".into()),
        ..Default::default()
    };
    let snap = s
        .capture_full(SnapshotKind::Burst, &ctx, &mut cache)
        .unwrap();

    let msg = t.git(&["log", "-1", "--format=%B", &snap.commit.to_string()]);
    let parsed = Trailers::parse(&msg);
    assert_eq!(
        parsed.intent_title.as_deref(),
        Some("add rate limiting to the public API")
    );
    assert_eq!(parsed.kind.as_deref(), Some("burst"));
    assert_eq!(parsed.agent.as_deref(), Some("claude-code"));

    // The agent is the author, so `git log --author` works over the namespace.
    let author = t.git(&["log", "-1", "--format=%an", &snap.commit.to_string()]);
    assert_eq!(author.trim(), "claude-code");
    // But never the committer: these are Engram's commits, not the user's.
    let committer = t.git(&["log", "-1", "--format=%cn <%ce>", &snap.commit.to_string()]);
    assert_eq!(committer.trim(), "Engram <engram@localhost>");
}
