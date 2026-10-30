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
//! cargo test --release -p engram-cli --test perf -- --ignored --nocapture
//! ```
//!
//! `--release`, because CC-11.1's per-endpoint budget is a statement about the product a user
//! installs. The tests run unoptimised too, against the wider ceiling
//! [`LARGE_REPO_CEILING`] documents, but the numbers worth recording are the release ones.
//!
//! `ENGRAM_PERF_SYNC=off|reachable|unreachable` (design §5.8) runs the two capture tests with
//! sync on: `reachable` signs the daemon in to a local stub server that acknowledges every push
//! and opts the repository in before the measured section; `unreachable` does the same and then
//! stops the stub, so every push fails and backoff is active while capture is measured. `off`
//! (the default) is local mode, the baseline.

mod harness;

use std::time::{Duration, Instant};

use harness::Harness;
use harness::stub_server::Stub;

/// The sync configuration a capture measurement runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PerfSync {
    Off,
    Reachable,
    Unreachable,
}

fn perf_sync() -> PerfSync {
    match std::env::var("ENGRAM_PERF_SYNC").as_deref() {
        Err(_) | Ok("" | "off") => PerfSync::Off,
        Ok("reachable") => PerfSync::Reachable,
        Ok("unreachable") => PerfSync::Unreachable,
        Ok(other) => {
            panic!("ENGRAM_PERF_SYNC must be off, reachable or unreachable, not {other:?}")
        }
    }
}

/// Sign the daemon in to a fresh stub, when the configuration asks for sync.
fn sign_in(h: &Harness, mode: PerfSync) -> Option<Stub> {
    eprintln!("ENGRAM_PERF_SYNC={mode:?}");
    if mode == PerfSync::Off {
        return None;
    }
    let stub = Stub::start();
    let out = h.ok(&["login", &stub.url(), "--no-browser"]);
    assert!(out.contains("Signed in as"), "{out}");
    Some(stub)
}

/// Opt the attached repository in; for `unreachable`, then stop the stub.
fn opt_in(h: &Harness, stub: &mut Option<Stub>, mode: PerfSync) {
    if mode == PerfSync::Off {
        return;
    }
    h.ok(&["sync", "enable"]);
    if mode == PerfSync::Unreachable {
        drop(stub.take());
    }
    let s = h.json(&["sync", "status"]);
    eprintln!(
        "sync: mode {} thread {} repos {}",
        s["sync_status"]["mode"],
        s["sync_status"]["sync_thread"],
        s["sync_status"]["repos"].as_array().map_or(0, Vec::len)
    );
}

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

/// The same tree as [`build_corpus`], but wired so the import scanner resolves real edges.
///
/// [`build_corpus`] writes files that import nothing, which is what the capture-latency tests
/// want — they measure the snapshot path, and import statements would only add scan time. The
/// view endpoints are the opposite: a map over a tree with no edges measures nothing they are
/// held to. So each leaf file names the previous file in its own directory through a rooted
/// path, and the `mod.rs` chain exists for those paths to resolve against.
fn build_linked_corpus(h: &Harness, files: usize) {
    h.write(
        "Cargo.toml",
        "[package]\nname = \"corpus\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let mut tops: Vec<usize> = Vec::new();
    let mut leaves: std::collections::BTreeMap<usize, Vec<usize>> =
        std::collections::BTreeMap::new();
    for i in 0..files {
        let leaf = i / 40;
        let top = leaf / 25;
        if tops.last() != Some(&top) {
            tops.push(top);
        }
        leaves.entry(leaf).or_default().push(i);
        let mut body = format!("// file {i}\n");
        if i % 40 != 0 {
            body.push_str(&format!(
                "use crate::mod{top:04}::sub{leaf:05}::file{prev:07}::f{prev};\n",
                prev = i - 1
            ));
        }
        body.push_str(&format!("pub fn f{i}() -> usize {{ {i} }}\n"));
        h.write(&path_for(i), &body);
    }
    for (leaf, members) in &leaves {
        let top = leaf / 25;
        let decls: String = members
            .iter()
            .map(|i| format!("pub mod file{i:07};\n"))
            .collect();
        h.write(&format!("src/mod{top:04}/sub{leaf:05}/mod.rs"), &decls);
    }
    for top in &tops {
        let decls: String = leaves
            .keys()
            .filter(|leaf| *leaf / 25 == *top)
            .map(|leaf| format!("pub mod sub{leaf:05};\n"))
            .collect();
        h.write(&format!("src/mod{top:04}/mod.rs"), &decls);
    }
    let roots: String = tops
        .iter()
        .map(|top| format!("pub mod mod{top:04};\n"))
        .collect();
    h.write("src/lib.rs", &roots);
}

/// Eight authors, so the ownership distribution and the bus factor have something to divide.
const AUTHORS: [(&str, &str); 8] = [
    ("Ada Lovelace", "ada@example.test"),
    ("Grace Hopper", "grace@example.test"),
    ("Alan Turing", "alan@example.test"),
    ("Barbara Liskov", "barbara@example.test"),
    ("Edsger Dijkstra", "edsger@example.test"),
    ("Margaret Hamilton", "margaret@example.test"),
    ("Ken Thompson", "ken@example.test"),
    ("Radia Perlman", "radia@example.test"),
];

/// Days of history `build_history` spreads its commits over: eighteen months.
const HISTORY_DAYS: usize = 548;

/// A deterministic pseudo-random step.
///
/// Not `rand`: no new dependency may be added by this work, and a fixed sequence is the point
/// anyway — two runs build the same history, so the numbers below are comparable between runs
/// and between branches. The constants are the usual 64-bit LCG ones.
fn step(seed: &mut u64) -> usize {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    (*seed >> 33) as usize
}

/// Commit `commits` commits on top of HEAD, touching the first `files` files of the corpus.
///
/// Five to twenty files each, eight authors, author dates spread evenly across eighteen months,
/// and every fourth subject phrased the way the fix heuristic looks for — so the git-derived
/// dimensions here measure behaviour and not only latency. Tree size and commit count stay two
/// separate numbers: this grows the history over a tree it does not grow.
///
/// Built with `git fast-import` rather than four thousand `add`/`commit` pairs. Two reasons, and
/// the second is why it is not merely an optimisation: a commit loop of this length writes tens
/// of thousands of loose objects, well past `gc.auto`, and the detached repack git starts then
/// races the next commit — the loop fails with "invalid object", "could not parse HEAD" or a
/// temporary-file error, at a different commit each run. One import process writes one pack and
/// has nothing to race.
fn build_history(h: &Harness, files: usize, commits: usize) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_secs();
    let day = 24 * 60 * 60;

    let mut stream = String::new();
    let mut seed = 0x5eed_u64;
    for i in 0..commits {
        let (name, email) = AUTHORS[step(&mut seed) % AUTHORS.len()];
        let subject = if i % 4 == 0 {
            format!("fix: correct the off-by-one in f{i}")
        } else {
            format!("rework the {i}th slice")
        };
        // Oldest first, newest last, so the default 90-day window sees the tail of this.
        let when = now - (HISTORY_DAYS - (i * HISTORY_DAYS) / commits) as u64 * day;
        stream.push_str("commit refs/heads/main\n");
        stream.push_str(&format!("author {name} <{email}> {when} +0000\n"));
        stream.push_str(&format!("committer {name} <{email}> {when} +0000\n"));
        stream.push_str(&format!("data {}\n{subject}\n", subject.len()));
        if i == 0 {
            stream.push_str("from refs/heads/main^0\n");
        }
        let touched = 5 + step(&mut seed) % 16;
        for _ in 0..touched {
            let f = step(&mut seed) % files;
            let body = format!("// file {f}, revision {i}\npub fn f{f}() -> usize {{ {i} }}\n");
            stream.push_str(&format!("M 100644 inline {}\n", path_for(f)));
            stream.push_str(&format!("data {}\n{body}", body.len()));
        }
        stream.push('\n');
    }
    stream.push_str("done\n");

    let mut child = std::process::Command::new("git")
        .current_dir(h.path())
        .args(["fast-import", "--quiet", "--done"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", h.path())
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("git fast-import");
    std::io::Write::write_all(
        child.stdin.as_mut().expect("fast-import stdin"),
        stream.as_bytes(),
    )
    .expect("write the import stream");
    drop(child.stdin.take());
    let status = child.wait().expect("fast-import exit");
    assert!(status.success(), "git fast-import failed: {status}");

    // `fast-import` moves the ref and leaves the index and worktree where they were, so without
    // this the repository Engram attaches to disagrees with its own HEAD on every file the
    // history touched.
    h.git(&["reset", "--hard", "main"]);
}

/// Wait for the import graph to be whole, the way `views.rs` does.
///
/// The full scan runs on its own thread, and until it finishes every view reports that rather
/// than answering. Timing a view before then would measure the refusal, not the work.
///
/// Its own deadline rather than `Harness::poll`'s twenty seconds: reading every blob of a
/// 20 000-file tree in a debug build takes longer than that, and the other tests that share the
/// harness have no reason to wait as long.
fn wait_for_scan(h: &Harness) {
    let deadline = Instant::now() + Duration::from_secs(600);
    while Instant::now() < deadline {
        let c = &h.json(&["architecture", "map", "--limit", "1"])["arch_map"]["coverage"];
        if c["scan_in_progress"] == serde_json::Value::Bool(false)
            && c["scan_stale_files"] == 0
            && c["scan_unscanned_files"] == 0
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!("the import scan never settled, so no endpoint timing would mean anything");
}

/// Run `args` three times, printing each wall clock, and return the slowest.
///
/// Three times because a run that converges downward would mean something is caching, and the
/// design of these views says nothing does. The slowest is what gets held to the budget: a
/// ceiling met only on a warm repeat is not a ceiling.
fn time_three(h: &Harness, label: &str, args: &[&str]) -> Duration {
    let mut runs = Vec::with_capacity(3);
    let mut last = serde_json::Value::Null;
    for _ in 0..3 {
        let t = Instant::now();
        last = h.json(args);
        runs.push(t.elapsed());
    }
    let worst = *runs.iter().max().expect("three runs");
    eprintln!(
        "  {label:<46} {:>7.1?} {:>7.1?} {:>7.1?}   {}",
        runs[0],
        runs[1],
        runs[2],
        ledger_of(&last)
    );
    worst
}

/// The derivation ledger and the budget in force, for whichever view this response is.
fn ledger_of(v: &serde_json::Value) -> String {
    let body = v.as_object().and_then(|o| o.values().next());
    let Some(d) = body.and_then(|b| b.get("derivation")) else {
        return "no derivation on this response".to_owned();
    };
    if d.is_null() {
        return "derivation null".to_owned();
    }
    format!(
        "read {}/{} over_budget {} budget {}f/{}ms exhausted {} complete {} build {}ms",
        d["files_read"],
        d["files_needed"],
        d["files_over_budget"],
        d["budget_files"],
        d["budget_ms"],
        d["budget_exhausted"],
        d["complete"],
        d["build_ms"],
    )
}

/// CC-11.1's ceiling: two seconds per endpoint on a large repository.
///
/// Held against end-to-end CLI wall clock, which is stricter than the endpoint the budget is
/// written about — every number below also pays for a process spawn, a socket connect and JSON
/// on both sides — so a pass here proves the endpoint and not the other way round.
///
/// **Two seconds is the release figure, and the budget means the release figure.** Unoptimised,
/// the three dimensions that walk history take 3.8–3.9 s at the 2 000-commit revwalk cap against
/// 455–505 ms release, so a single constant would either fail every debug run or stop holding
/// the product to anything. The debug ceiling is the measured debug cost with the same margin
/// the release one has, and it is not a budget: `--release` is where the budget is tested.
const LARGE_REPO_CEILING: Duration = if cfg!(debug_assertions) {
    Duration::from_secs(6)
} else {
    Duration::from_secs(2)
};

#[test]
#[ignore = "builds a 20k-file repository; run explicitly"]
fn the_view_endpoints_answer_a_twenty_thousand_file_repository_inside_the_ceiling() {
    let h = Harness::new();
    eprintln!("building a {FILES}-file repository with resolvable imports...");
    let built = Instant::now();
    build_linked_corpus(&h, FILES);
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "corpus"]);
    eprintln!("  built in {:?}", built.elapsed());

    let attach = Instant::now();
    h.ok(&["init"]);
    eprintln!("attach: {:?}", attach.elapsed());
    let scan = Instant::now();
    wait_for_scan(&h);
    eprintln!("full import scan settled after: {:?}", scan.elapsed());

    let map = h.json(&["architecture", "map", "--limit", "20000"])["arch_map"].clone();
    eprintln!(
        "tree {} file(s), {} scanned, {} edge(s) in this answer, limit_applied {}, \
         truncated {}, dropped_stale {}, {} community(ies)",
        map["coverage"]["files_in_tree"],
        map["coverage"]["files_scanned"],
        map["edges"].as_array().map_or(0, Vec::len),
        map["limit_applied"],
        map["edges_truncated"],
        map["edges_dropped_stale"],
        map["communities"].as_array().map_or(0, Vec::len),
    );
    assert!(
        map["edges"].as_array().is_some_and(|e| !e.is_empty()),
        "a map over a corpus with no resolved edge would not exercise anything"
    );

    eprintln!("per-endpoint wall clock, three runs each, and the ledger of the third:");
    let mut worst: Vec<(String, Duration)> = Vec::new();
    for (label, args) in [
        (
            "architecture map --limit 20000",
            &["architecture", "map", "--limit", "20000"][..],
        ),
        (
            "architecture map --scope communities",
            &["architecture", "map", "--scope", "communities"][..],
        ),
        ("architecture coupling", &["architecture", "coupling"][..]),
        ("architecture deps", &["architecture", "deps"][..]),
        (
            "architecture symbols --file sub00000",
            &["architecture", "symbols", "--file", "sub00000"][..],
        ),
        ("health --hotspots", &["health", "--hotspots"][..]),
        ("health --ownership", &["health", "--ownership"][..]),
        ("health --dead-code", &["health", "--dead-code"][..]),
        ("health --trend", &["health", "--trend"][..]),
        ("graph --level repo", &["graph", "--level", "repo"][..]),
        ("graph --level module", &["graph", "--level", "module"][..]),
        ("graph --level file", &["graph", "--level", "file"][..]),
        (
            "graph --level symbol --focus mod0000",
            &["graph", "--level", "symbol", "--focus", "mod:src/mod0000"][..],
        ),
    ] {
        worst.push((label.to_owned(), time_three(&h, label, args)));
    }

    // The unfiltered symbol index is a refusal on a tree this size, not a partial answer: a
    // symbol index built from 1 000 of 20 000 files would read as whole and be wrong.
    let (stdout, stderr, ok) = h.engram(&["architecture", "symbols"]);
    assert!(
        !ok,
        "an unfiltered symbol index on {FILES} files must refuse:\n{stdout}"
    );
    assert!(
        stderr.contains("file") && stderr.contains("symbol"),
        "the refusal must name the two flags that narrow it: {stderr}"
    );

    // The dead-code dimension's budget is the page the caller asked for, so it reads 500 blobs
    // rather than the tree.
    let dead = h.json(&["health", "--dead-code", "--limit", "500"])["health"].clone();
    eprintln!(
        "health --dead-code --limit 500 ledger: {}",
        ledger_of(&serde_json::json!({ "health": dead.clone() }))
    );
    let dead = &dead["derivation"];
    assert_eq!(dead["budget_files"], 500, "the page bounds the budget");
    assert!(
        dead["files_read"].as_u64().is_some_and(|n| n <= 500),
        "the dead-code dimension must not read the tree: {dead}"
    );

    // A filter wide enough to exceed the symbol budget is answered, incompletely, and says so.
    // This is the branch the honesty rules exist for, and it only appears on a tree this size.
    let wide = h.json(&["architecture", "symbols", "--file", "src/"])["arch_symbols"].clone();
    let d = &wide["derivation"];
    eprintln!(
        "architecture symbols --file src/ ledger: {}",
        ledger_of(&serde_json::json!({ "arch_symbols": wide.clone() }))
    );
    assert_eq!(
        d["complete"], false,
        "a partial read must publish as partial"
    );
    assert_eq!(d["budget_exhausted"], true, "the budget is what stopped it");
    assert!(
        d["files_over_budget"].as_u64().is_some_and(|n| n > 0),
        "every path the budget refused must be counted: {d}"
    );

    for (label, took) in &worst {
        assert!(
            *took < LARGE_REPO_CEILING,
            "{label} took {took:?} on a {FILES}-file repository, over CC-11.1's \
             {LARGE_REPO_CEILING:?} ceiling"
        );
    }
}

/// Files the history test commits over. Small, because the point is the commit count.
const HISTORY_FILES: usize = 600;

/// Commits the history test builds.
const HISTORY_COMMITS: usize = 2_000;

#[test]
#[ignore = "builds 2 000 commits; run explicitly"]
fn the_history_dimensions_answer_two_thousand_commits_inside_the_ceiling() {
    let h = Harness::new();
    eprintln!("building {HISTORY_FILES} files and {HISTORY_COMMITS} commits...");
    let built = Instant::now();
    build_corpus(&h, HISTORY_FILES);
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "corpus"]);
    build_history(&h, HISTORY_FILES, HISTORY_COMMITS);
    eprintln!("  built in {:?}", built.elapsed());

    h.ok(&["init"]);
    wait_for_scan(&h);

    eprintln!("tree {HISTORY_FILES} file(s); history {HISTORY_COMMITS} commit(s) over 18 months");
    eprintln!("per-endpoint wall clock, three runs each, and the ledger of the third:");
    let mut worst: Vec<(String, Duration)> = Vec::new();
    for (label, args) in [
        ("health --hotspots (90d)", &["health", "--hotspots"][..]),
        (
            "health --hotspots --window 600",
            &["health", "--hotspots", "--window", "600"][..],
        ),
        (
            "health --ownership --window 600",
            &["health", "--ownership", "--window", "600"][..],
        ),
        (
            "health --trend --window 600",
            &["health", "--trend", "--window", "600"][..],
        ),
        // No `--window` here: dead_code walks no history, and the daemon refuses a window on it
        // (M4, 50d40e6) rather than accepting and ignoring it.
        ("health --dead-code", &["health", "--dead-code"][..]),
    ] {
        worst.push((label.to_owned(), time_three(&h, label, args)));
    }

    // The revwalk is bounded, and the bound is reported rather than silently applied.
    let narrow = h.json(&["health", "--trend"])["health"]["history"].clone();
    let wide = h.json(&["health", "--trend", "--window", "600"])["health"]["history"].clone();
    eprintln!(
        "commits examined: 90-day window {} (cap_hit {}); 600-day window {} (cap_hit {})",
        narrow["commits_examined"], narrow["cap_hit"], wide["commits_examined"], wide["cap_hit"]
    );
    assert!(
        narrow["commits_examined"]
            .as_u64()
            .is_some_and(|n| n > 0 && n < HISTORY_COMMITS as u64),
        "a 90-day window over 18 months of history must see some of it, not all: {narrow}"
    );
    assert!(
        wide["commits_examined"]
            .as_u64()
            .is_some_and(|n| n <= 2_000),
        "the revwalk cap is 2 000 commits: {wide}"
    );

    // Eight authors committed, so the ownership distribution has something to divide.
    let owners = h.json(&["health", "--ownership", "--window", "600"])["health"]["ownership"]
        .as_array()
        .map_or(0, Vec::len);
    eprintln!("ownership rows: {owners}");
    assert!(owners > 0, "2 000 commits by 8 authors must produce owners");

    for (label, took) in &worst {
        assert!(
            *took < LARGE_REPO_CEILING,
            "{label} took {took:?} over {HISTORY_COMMITS} commits, over CC-11.1's \
             {LARGE_REPO_CEILING:?} ceiling"
        );
    }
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

    // Signed in (client mode) before the attach is timed; opted in before the burst is.
    let mode = perf_sync();
    let mut stub = sign_in(&h, mode);

    let attach = Instant::now();
    h.ok(&["init"]);
    let attach_took = attach.elapsed();
    eprintln!("attach (cold full scan): {attach_took:?}");
    opt_in(&h, &mut stub, mode);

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
    let mode = perf_sync();
    let mut stub = sign_in(&h, mode);
    h.ok(&["init"]);
    opt_in(&h, &mut stub, mode);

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

#[test]
#[ignore = "builds a 20k-file repository; run explicitly"]
fn the_knowledge_graph_states_its_edge_cap_and_counts_every_edge() {
    // H2. The graph loads at most MAP_MAX_EDGES (20 000) import edges. Its totals used to be
    // computed from that capped set, so "edges at this level in this repository" could never
    // exceed 20 000, and nothing said the cap had been reached.
    let h = Harness::new();
    let built = Instant::now();
    build_linked_corpus(&h, FILES);
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "corpus"]);
    h.ok(&["init"]);
    wait_for_scan(&h);
    eprintln!("  corpus built and scanned in {:?}", built.elapsed());

    let g = &h.json(&["graph", "--level", "file"])["graph"];
    let total = g["totals"]["edges_at_level"]
        .as_u64()
        .unwrap_or_else(|| panic!("no totals: {}", g["totals"]));
    eprintln!(
        "  totals.edges_at_level {total}, edges_truncated {}, edge_limit_applied {}",
        g["edges_truncated"], g["edge_limit_applied"]
    );
    assert!(
        total > 20_000,
        "the corpus has about 40 000 edges, so a total of {total} was counted from the capped set"
    );
    assert_eq!(
        g["edges_truncated"], true,
        "the cap was reached and must be stated"
    );
    assert_eq!(g["edge_limit_applied"], 20_000);
}

// ---------------------------------------------------------------------------------------------
// `engram run` overhead and contention (design 11.3, requirement R-NF.2)
// ---------------------------------------------------------------------------------------------

/// Repetitions per scenario; medians are reported and held to the limits.
const RUN_REPS: usize = 5;

/// What one timed `engram run` reports: wall clock and the daemon's own split of the end call.
#[derive(Debug, Clone, Copy)]
struct TimedRun {
    wall: Duration,
    /// `RunEnded.snapshot_ms`: the end scan, the figure the burst-latency limit adds.
    end_scan_ms: u64,
    /// `RunEnded.diff_ms`: the start/end tree comparison.
    diff_ms: u64,
}

/// The JSON summary `engram --json run` prints on stderr.
fn run_summary(stderr: &str) -> serde_json::Value {
    stderr
        .lines()
        .rev()
        .find(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).expect("the summary is JSON"))
        .unwrap_or_else(|| panic!("no JSON summary on stderr:\n{stderr}"))
}

/// Run `engram --json run -- <command>` in the repository and read the summary on stderr.
fn timed_run(h: &Harness, command: &[&str]) -> TimedRun {
    let mut args = vec!["--json", "run", "--"];
    args.extend_from_slice(command);
    let mut cmd = h.engram_command(&args);
    cmd.current_dir(h.path());
    let t = Instant::now();
    let out = cmd.output().expect("run engram");
    let wall = t.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "engram run {command:?} failed: {:?}\n{stderr}",
        out.status
    );
    let result = &run_summary(&stderr)["run"]["result"];
    TimedRun {
        wall,
        end_scan_ms: result["snapshot_ms"].as_u64().expect("snapshot_ms"),
        diff_ms: result["diff_ms"].as_u64().expect("diff_ms"),
    }
}

fn median<T: Ord + Copy>(mut v: Vec<T>) -> T {
    v.sort();
    v[v.len() / 2]
}

fn print_scenario(name: &str, runs: &[TimedRun]) {
    let walls: Vec<String> = runs.iter().map(|r| format!("{:.2?}", r.wall)).collect();
    eprintln!(
        "  {name:<40} wall median {:>8.2?}   end scan median {:>5} ms   diff_ms max {:>3}   [{}]",
        median(runs.iter().map(|r| r.wall).collect()),
        median(runs.iter().map(|r| r.end_scan_ms).collect()),
        runs.iter().map(|r| r.diff_ms).max().unwrap_or(0),
        walls.join(", ")
    );
}

/// The number of burst snapshots among the newest 100.
fn burst_snapshots(h: &Harness) -> usize {
    h.json(&["snapshots", "--limit", "100"])["snapshots"]
        .as_array()
        .expect("snapshots")
        .iter()
        .filter(|s| s["kind"] == "burst")
        .count()
}

#[test]
#[ignore = "builds a 20k-file repository; run explicitly"]
fn engram_run_overhead_on_a_large_repository() {
    let h = Harness::new();
    // Git's own `gc --auto` starts in the background after a 20 000-object commit and repacks
    // while the measured runs go on. It is not what this test measures, and one run in which it
    // overlapped the measurement ended in a restore that could not find a tree object (not
    // reproduced in three later attempts), so it is switched off for this repository.
    h.git(&["config", "gc.auto", "0"]);
    eprintln!("building a {FILES}-file repository...");
    build_corpus(&h, FILES);
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "corpus"]);

    let attach = Instant::now();
    h.ok(&["init"]);
    eprintln!("attach (cold full scan): {:?}", attach.elapsed());
    // The first run in a repository pays for warming the stat cache; it is not a scenario.
    let warmup = timed_run(&h, &["true"]);
    eprintln!("warm-up run: wall {:?}", warmup.wall);

    // The command alone, so the overhead is a difference and not a guess.
    let alone = {
        let t = Instant::now();
        let status = std::process::Command::new("true").status().expect("true");
        assert!(status.success());
        t.elapsed()
    };

    // 1. The floor: start scan + end scan + diff + two calls.
    let floor: Vec<TimedRun> = (0..RUN_REPS).map(|_| timed_run(&h, &["true"])).collect();
    // 2. HEAD moves inside the run (sets needs_rescan).
    let commit: Vec<TimedRun> = (0..RUN_REPS)
        .map(|_| {
            timed_run(
                &h,
                &["sh", "-c", "git commit --quiet --allow-empty -m run-commit"],
            )
        })
        .collect();
    // 3. A restore immediately before the run (sets needs_rescan).
    let target = h.json(&["checkpoint", "-m", "restore target"])["snapshot"]["id"]
        .as_str()
        .expect("snapshot id")
        .to_owned();
    let restored: Vec<TimedRun> = (0..RUN_REPS)
        .map(|rep| {
            let bursts = burst_snapshots(&h);
            for i in 0..30 {
                h.write(&path_for(i), &format!("// restore rep {rep}\n"));
            }
            assert!(h.poll(|h| burst_snapshots(h) > bursts));
            h.ok(&["restore", &target, "--yes"]);
            timed_run(&h, &["true"])
        })
        .collect();
    // 4. A run that really changes 30 files.
    let paths: Vec<String> = (0..30).map(path_for).collect();
    let changed: Vec<TimedRun> = (0..RUN_REPS)
        .map(|rep| {
            let script = format!(
                "for f in {}; do echo run-{rep} > \"$f\"; done",
                paths.join(" ")
            );
            timed_run(&h, &["sh", "-c", &script])
        })
        .collect();

    eprintln!(
        "engram run overhead, {FILES} files, {RUN_REPS} repetitions each (`true` alone: {alone:?})"
    );
    print_scenario("1 engram run -- true", &floor);
    print_scenario("2 run that moves HEAD (git commit)", &commit);
    print_scenario("3 restore, then engram run -- true", &restored);
    print_scenario("4 run that rewrites 30 files", &changed);

    let floor_med = median(floor.iter().map(|r| r.wall).collect());
    let overhead = floor_med.saturating_sub(alone);
    for runs in [&floor, &commit, &restored, &changed] {
        for r in runs {
            assert!(
                r.wall < Duration::from_secs(10),
                "a run took {:?}: over the 10 s hard-fail ceiling",
                r.wall
            );
        }
    }
    assert!(
        overhead <= Duration::from_secs(3),
        "median overhead of engram run -- true is {overhead:?}, over the 3.0 s budget"
    );
    let unchanged_diff = floor.iter().map(|r| r.diff_ms).max().unwrap_or(0);
    assert!(
        unchanged_diff <= 50,
        "diff_ms for an unchanged pair of trees reached {unchanged_diff}, over 50"
    );
    for (name, runs) in [("commit", &commit), ("restore", &restored)] {
        let med: Duration = median(runs.iter().map(|r| r.wall).collect());
        assert!(
            med.as_secs_f64() <= floor_med.as_secs_f64() * 1.5,
            "{name} scenario median {med:?} is more than 1.5x the floor {floor_med:?}: the scan \
             after a needs_rescan state must stay warm"
        );
    }

    // 5. Burst latency during another run's end scan. The child writes 30 files and exits; the
    //    moment the last one exists this thread writes 30 others, so the burst closes while the
    //    end scan holds the capture lock. The limit is one scan plus the debounce plus slack.
    let mut latencies = Vec::new();
    let mut scans = Vec::new();
    for rep in 0..RUN_REPS {
        let marker = h.path().join(format!("child-done-{rep}.marker"));
        let child_paths: Vec<String> = (100..130).map(path_for).collect();
        let script = format!(
            "for f in {}; do echo child-{rep} > \"$f\"; done; echo done > '{}'",
            child_paths.join(" "),
            marker.display()
        );
        let mut cmd = h.engram_command(&["--json", "run", "--", "sh", "-c", &script]);
        cmd.current_dir(h.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let before = burst_snapshots(&h);
        let child = cmd.spawn().expect("spawn engram run");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(marker.exists(), "the run's child never finished");
        let edit = Instant::now();
        for i in 200..230 {
            h.write(&path_for(i), &format!("// other writer {rep}\n"));
        }
        assert!(
            h.poll(|h| burst_snapshots(h) > before),
            "no burst snapshot appeared while a run's end scan was in progress"
        );
        latencies.push(edit.elapsed());
        let out = child.wait_with_output().expect("engram run finishes");
        let stderr = String::from_utf8_lossy(&out.stderr);
        scans.push(
            run_summary(&stderr)["run"]["result"]["snapshot_ms"]
                .as_u64()
                .unwrap_or(0),
        );
        // Let the bursts of this repetition settle before the next one starts.
        std::thread::sleep(Duration::from_secs(2));
    }
    let latency = median(latencies.clone());
    let scan = Duration::from_millis(median(scans.clone()));
    let limit = Duration::from_millis(1400) + scan + Duration::from_millis(500);
    eprintln!(
        "  5 burst latency during a run's end scan: median {latency:.2?} \
         (all {latencies:.2?}); end scan median {scan:.2?}; limit {limit:.2?}"
    );
    assert!(
        latency <= limit,
        "edit to snapshot took {latency:?} while a run's end scan ran; limit {limit:?} \
         (1.4 s + the scan {scan:?} + 0.5 s)"
    );
}
