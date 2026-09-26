//! Unified diff between two real snapshot trees.
//!
//! `engram diff` previously listed filenames and nothing more. These tests exist to pin
//! down the behaviour that was missing, and one behaviour that was actively wrong: the
//! change kinds were derived from a restore plan, which describes turning the *new* tree
//! back into the old one, so a deletion was reported as an addition.

use engram_core::SnapshotKind;
use engram_git::snapshot::Snapshotter;
use engram_git::testing::TestRepo;
use engram_git::textdiff::{Budget, ChangeKind, Suppressed, diff_trees};
use engram_git::{CaptureAll, CaptureContext, MemoryCache, PathFilter, RelPath};

/// Capture the worktree as it stands and return its tree id.
fn capture(t: &TestRepo) -> gix::ObjectId {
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

fn only(paths: &[&str]) -> PathFilter {
    PathFilter::Only(paths.iter().map(|p| RelPath::new(*p).unwrap()).collect())
}

#[test]
fn a_modified_file_produces_real_hunks_and_counts() {
    let t = TestRepo::new();
    t.write("src/lib.rs", b"one\ntwo\nthree\n");
    let before = capture(&t);
    t.write("src/lib.rs", b"one\nTWO\nthree\nfour\n");
    let after = capture(&t);

    let w = t.worktree();
    let d = diff_trees(&w, before, after, &PathFilter::All, Budget::default()).unwrap();

    assert_eq!(d.files.len(), 1);
    let f = &d.files[0];
    assert_eq!(f.path, "src/lib.rs");
    assert_eq!(f.change, ChangeKind::Modified);
    assert_eq!((f.added, f.removed), (2, 1));

    let text = d.unified().expect("a modified text file must produce text");
    assert!(text.contains("--- a/src/lib.rs"), "{text}");
    assert!(text.contains("+++ b/src/lib.rs"), "{text}");
    assert!(text.contains("-two"), "{text}");
    assert!(text.contains("+TWO"), "{text}");
    assert!(text.contains("+four"), "{text}");
}

#[test]
fn additions_and_deletions_are_not_reported_backwards() {
    // The defect this guards: change kinds used to come from a restore plan, whose ops
    // turn the *target* tree back into the current one. A deleted file therefore
    // appeared as "add" and vice versa, in output a user makes decisions from.
    let t = TestRepo::new();
    t.write("keep.txt", b"k\n");
    t.write("gone.txt", b"bye\n");
    let before = capture(&t);
    t.remove("gone.txt");
    t.write("new.txt", b"hello\n");
    let after = capture(&t);

    let w = t.worktree();
    let d = diff_trees(&w, before, after, &PathFilter::All, Budget::default()).unwrap();

    let kind = |p: &str| d.files.iter().find(|f| f.path == p).map(|f| f.change);
    assert_eq!(kind("gone.txt"), Some(ChangeKind::Deleted));
    assert_eq!(kind("new.txt"), Some(ChangeKind::Added));
    assert_eq!(kind("keep.txt"), None, "unchanged files must not appear");

    let text = d.unified().unwrap();
    assert!(text.contains("+++ /dev/null"), "a deletion writes to /dev/null:\n{text}");
    assert!(text.contains("--- /dev/null"), "an addition reads from /dev/null:\n{text}");
}

#[test]
fn binary_content_is_named_but_not_rendered() {
    let t = TestRepo::new();
    t.write("logo.png", b"\x89PNG\r\n\x1a\n\x00\x00old");
    let before = capture(&t);
    t.write("logo.png", b"\x89PNG\r\n\x1a\n\x00\x00new-and-different");
    let after = capture(&t);

    let w = t.worktree();
    let d = diff_trees(&w, before, after, &PathFilter::All, Budget::default()).unwrap();

    assert_eq!(d.files.len(), 1);
    assert_eq!(d.files[0].suppressed, Some(Suppressed::Binary));
    assert!(
        d.files[0].hunks.is_none(),
        "the line diff of a PNG is megabytes of noise in an agent's context window"
    );
    assert!(d.unified().is_none());
}

#[test]
fn a_mode_change_is_reported_without_an_empty_hunk() {
    let t = TestRepo::new();
    t.write("run.sh", b"#!/bin/sh\necho hi\n");
    let before = capture(&t);
    t.write_executable("run.sh", b"#!/bin/sh\necho hi\n");
    let after = capture(&t);

    let w = t.worktree();
    let d = diff_trees(&w, before, after, &PathFilter::All, Budget::default()).unwrap();

    assert_eq!(d.files.len(), 1, "the executable bit is a change");
    let f = &d.files[0];
    assert_eq!(f.change, ChangeKind::ModeChanged);
    assert_eq!((f.added, f.removed), (0, 0));
    assert!(
        f.hunks.is_none(),
        "content is identical; an empty hunk would look like a rendering bug"
    );
}

#[test]
fn stat_keeps_the_counts_and_drops_the_text() {
    // `--stat` has to stay cheap and has to work on a repository full of large files, so
    // the counts must never depend on the text being produced.
    let t = TestRepo::new();
    t.write("a.txt", b"1\n2\n3\n");
    let before = capture(&t);
    t.write("a.txt", b"1\nX\n3\nY\n");
    let after = capture(&t);

    let w = t.worktree();
    let d = diff_trees(&w, before, after, &PathFilter::All, Budget::stat()).unwrap();

    assert_eq!((d.total_added(), d.total_removed()), (2, 1));
    assert!(d.unified().is_none());
    assert_eq!(d.files[0].suppressed, Some(Suppressed::StatOnly));
    assert!(
        !d.truncated,
        "asking for a summary is not truncation; flagging it would cry wolf"
    );
}

#[test]
fn an_oversized_file_is_counted_but_not_rendered() {
    let t = TestRepo::new();
    let big: Vec<u8> = "line of text\n".repeat(10_000).into_bytes();
    t.write("big.txt", &big);
    let before = capture(&t);
    let mut changed = big.clone();
    changed.extend_from_slice(b"one more line\n");
    t.write("big.txt", &changed);
    let after = capture(&t);

    let w = t.worktree();
    let budget = Budget {
        max_file_bytes: 1_000,
        ..Budget::default()
    };
    let d = diff_trees(&w, before, after, &PathFilter::All, budget).unwrap();

    assert_eq!(d.files[0].added, 1, "counts must still be right");
    assert_eq!(d.files[0].suppressed, Some(Suppressed::TooLarge));
    assert!(d.truncated, "the user must be told something was left out");
}

#[test]
fn a_path_filter_scopes_the_diff_and_reports_what_it_excluded() {
    let t = TestRepo::new();
    t.write("src/a.rs", b"a\n");
    t.write("docs/b.md", b"b\n");
    let before = capture(&t);
    t.write("src/a.rs", b"a2\n");
    t.write("docs/b.md", b"b2\n");
    let after = capture(&t);

    let w = t.worktree();
    let d = diff_trees(&w, before, after, &only(&["src"]), Budget::default()).unwrap();

    assert_eq!(d.files.len(), 1);
    assert_eq!(d.files[0].path, "src/a.rs");
    assert_eq!(
        d.filtered_out, 1,
        "the excluded count is how a user knows the answer is partial"
    );
}

#[test]
fn identical_trees_produce_nothing() {
    let t = TestRepo::new();
    t.write("a.txt", b"same\n");
    let before = capture(&t);
    let after = capture(&t);

    let w = t.worktree();
    let d = diff_trees(&w, before, after, &PathFilter::All, Budget::default()).unwrap();
    assert!(d.files.is_empty());
    assert!(d.unified().is_none());
    assert!(!d.truncated);
}

#[test]
fn files_are_reported_in_a_stable_order() {
    // A diff a human reads twice must not reorder itself, and tests downstream of this
    // would be flaky without it.
    let t = TestRepo::new();
    for name in ["z.txt", "a.txt", "m/inner.txt"] {
        t.write(name, b"1\n");
    }
    let before = capture(&t);
    for name in ["z.txt", "a.txt", "m/inner.txt"] {
        t.write(name, b"2\n");
    }
    let after = capture(&t);

    let w = t.worktree();
    let first: Vec<String> = diff_trees(&w, before, after, &PathFilter::All, Budget::default())
        .unwrap()
        .files
        .into_iter()
        .map(|f| f.path)
        .collect();
    assert_eq!(first, vec!["a.txt", "m/inner.txt", "z.txt"]);

    for _ in 0..5 {
        let again: Vec<String> = diff_trees(&w, before, after, &PathFilter::All, Budget::default())
            .unwrap()
            .files
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(again, first);
    }
}

#[test]
fn a_symlink_change_is_diffed_as_its_target_text() {
    #[cfg(unix)]
    {
        let t = TestRepo::new();
        t.write("real-a.txt", b"a\n");
        t.write("real-b.txt", b"b\n");
        t.symlink("link", "real-a.txt");
        let before = capture(&t);
        std::fs::remove_file(t.path().join("link")).unwrap();
        t.symlink("link", "real-b.txt");
        let after = capture(&t);

        let w = t.worktree();
        let d = diff_trees(&w, before, after, &only(&["link"]), Budget::default()).unwrap();
        let text = d.unified().expect("a symlink blob is its target path, which is text");
        assert!(text.contains("-real-a.txt"), "{text}");
        assert!(text.contains("+real-b.txt"), "{text}");
    }
}
