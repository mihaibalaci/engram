//! End-to-end latency through the running daemon.
//!
//! `engram-git`'s criterion benches measure the library. These measure what a user experiences:
//! an edit burst landing in a live daemon on a repository large enough to hurt. That distinction
//! caught the defect the library benches could not — the daemon was calling `capture_full` on
//! every burst, so all the incremental machinery was unused and a large repository stalled for
//! over a minute per burst.
//!
//! Marked `#[ignore]` because building a 20k-file repository takes a few seconds. Run with:
//!
//! ```sh
//! cargo test -p engram-cli --test perf -- --ignored --nocapture
//! ```

mod harness;

use std::time::{Duration, Instant};

use harness::Harness;

/// Big enough that a full scan per burst is unmistakable, small enough to build quickly.
const FILES: usize = 20_000;

fn build_corpus(h: &Harness, files: usize) {
    for i in 0..files {
        let leaf = i / 40;
        let top = leaf / 25;
        h.write(
            &format!("src/mod{top:04}/sub{leaf:05}/file{i:07}.rs"),
            &format!("// file {i}\npub fn f{i}() -> usize {{ {i} }}\n"),
        );
    }
}

fn path_for(i: usize) -> String {
    let leaf = i / 40;
    let top = leaf / 25;
    format!("src/mod{top:04}/sub{leaf:05}/file{i:07}.rs")
}

#[test]
#[ignore = "builds a 20k-file repository; run explicitly"]
fn a_burst_on_a_large_repository_is_captured_promptly() {
    let h = Harness::new();
    eprintln!("building a {FILES}-file repository...");
    let built = Instant::now();
    build_corpus(&h, FILES);
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "corpus"]);
    eprintln!("  built in {:?}", built.elapsed());

    let attach = Instant::now();
    h.ok(&["init"]);
    let attach_took = attach.elapsed();
    eprintln!("attach (cold full scan): {attach_took:?}");

    let before = h.json(&["status"])["status"][0]["snapshots"]
        .as_u64()
        .unwrap();

    // A realistic agent burst: a handful of files in the same area of the tree.
    let edit = Instant::now();
    for i in 0..30 {
        h.write(&path_for(i), "// rewritten by an agent\n");
    }
    assert!(
        h.poll(|h| {
            h.json(&["status"])["status"][0]["snapshots"]
                .as_u64()
                .is_some_and(|n| n > before)
        }),
        "the burst never produced a snapshot"
    );
    let burst_to_snapshot = edit.elapsed();
    eprintln!("edit → snapshot recorded: {burst_to_snapshot:?} (includes the 1.2s debounce)");

    // The debounce is 1200 ms by design, so anything under ~3s means the capture itself was fast.
    // A full scan of this corpus takes tens of seconds, which is what this is really testing for.
    assert!(
        burst_to_snapshot < Duration::from_secs(8),
        "a 30-file burst took {burst_to_snapshot:?}. The debounce accounts for 1.2s of that; the \
         rest suggests the daemon is doing a full scan per burst rather than an incremental capture."
    );

    // Checkpoint and the pre-restore image must also avoid a full scan.
    let cp = Instant::now();
    h.ok(&["checkpoint", "-m", "by hand"]);
    let cp_took = cp.elapsed();
    eprintln!("checkpoint: {cp_took:?}");
    assert!(
        cp_took < Duration::from_secs(5),
        "checkpoint took {cp_took:?}; it should re-commit the tree the daemon already holds"
    );

    let plan = Instant::now();
    h.json(&["snapshots", "--limit", "5"]);
    eprintln!("snapshots listing: {:?}", plan.elapsed());

    // Fidelity must be recorded honestly: these were incremental, not full.
    let snaps = h.json(&["snapshots", "--limit", "5"]);
    let kinds: Vec<(&str, &str)> = snaps["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["kind"].as_str().unwrap_or("?"),
                s["fidelity"].as_str().unwrap_or("?"),
            )
        })
        .collect();
    eprintln!("recent snapshots: {kinds:?}");
    assert!(
        kinds
            .iter()
            .any(|(k, f)| *k == "burst" && *f == "incremental"),
        "a burst snapshot should be recorded as incremental, not full: {kinds:?}"
    );
}

#[test]
#[ignore = "builds a 20k-file repository; run explicitly"]
fn a_restore_on_a_large_repository_is_prompt() {
    let h = Harness::new();
    build_corpus(&h, FILES);
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "corpus"]);
    h.ok(&["init"]);

    let target = h.json(&["checkpoint", "-m", "before"])["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    for i in 0..30 {
        h.write(&path_for(i), "// rewritten\n");
    }
    assert!(h.wait_for_snapshot_count(3));

    let t = Instant::now();
    let out = h.json(&["restore", &target, "--yes"]);
    let took = t.elapsed();
    eprintln!(
        "restore of {} file(s) in a {FILES}-file repo: {took:?}",
        out["restored"]["ops_applied"]
    );

    // Budget from §13: a 500-file restore under a second. 30 files should be far inside that, and
    // the pre-image capture it performs first must not be a full scan.
    assert!(
        took < Duration::from_secs(10),
        "restore took {took:?}, which suggests a full scan in the pre-image capture"
    );
    assert_eq!(
        h.read(&path_for(0)),
        "// file 0\npub fn f0() -> usize { 0 }\n"
    );
}
