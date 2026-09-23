//! The whole pipeline, composed: real filesystem writes through a real watcher, into
//! event translation, the capture policy, the burst machine, and out as a real git
//! snapshot.
//!
//! The unit tests prove each stage in isolation. These prove they fit together, which is
//! where designs of this shape usually fail — the watcher reporting paths in a form the
//! policy cannot match, or the burst machine closing on a signal nobody sends.

use std::collections::{BTreeSet, HashSet};
use std::time::{Duration, Instant};

use engram_core::{BurstCloseReason, Micros, Origin, SnapshotKind};
use engram_git::snapshot::Snapshotter;
use engram_git::testing::TestRepo;
use engram_git::{CaptureContext, MemoryCache, RelPath, Worktree};
use engram_watch::events::{Action, DropReason};
use engram_watch::policy::{Policy, PolicyConfig, Tier, decision_for};
use engram_watch::watcher::{WatchEvent, Watcher};
use engram_watch::{BurstConfig, BurstMachine, Outcome, Signal};

/// Drive the watcher until `wanted`, or give up after `budget`.
fn collect(
    w: &Watcher,
    budget: Duration,
    wanted: impl Fn(&[WatchEvent]) -> bool,
) -> Vec<WatchEvent> {
    let deadline = Instant::now() + budget;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        out.extend(w.drain());
        if wanted(&out) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    out
}

fn write_paths(events: &[WatchEvent]) -> BTreeSet<String> {
    events
        .iter()
        .filter_map(|e| match e {
            WatchEvent::Action(Action::Write { rel_path, .. }) => Some(rel_path.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn an_agent_burst_becomes_one_snapshot_containing_exactly_its_files() {
    let t = TestRepo::new();
    t.write("src/main.rs", b"fn main() {}\n");
    t.write(".gitignore", b"*.log\ntarget/\n");
    t.commit_all("first");

    let root = t.path().to_path_buf();
    let git_dir = root.join(".git");
    let w = Watcher::start(&root, &git_dir).unwrap();
    std::thread::sleep(Duration::from_millis(200));

    // An agent writes across several directories, plus noise the policy must refuse.
    t.write("src/ratelimit.rs", b"pub struct Bucket;\n");
    t.write("src/router.rs", b"// wired up\n");
    t.write("tests/ratelimit.rs", b"#[test] fn t() {}\n");
    t.write("debug.log", b"noise\n");
    t.write("target/out.o", b"\x01\x02");

    let events = collect(&w, Duration::from_secs(5), |e| {
        let p = write_paths(e);
        p.contains("src/ratelimit.rs")
            && p.contains("src/router.rs")
            && p.contains("tests/ratelimit.rs")
    });

    // Feed everything through the burst machine, as the daemon would.
    let mut machine = BurstMachine::new(BurstConfig::default());
    let mut clock = Micros(1_000_000);
    let mut opened = false;
    for ev in &events {
        if let WatchEvent::Action(Action::Write { rel_path, origin }) = ev {
            clock = Micros(clock.0 + 10_000);
            let outcome = machine.handle(
                Signal::Write {
                    path: rel_path.clone(),
                    origin: *origin,
                },
                clock,
            );
            opened |= matches!(outcome, Outcome::Opened(_));
        }
    }
    assert!(opened, "the burst machine never opened: {events:?}");

    // Quiet period elapses.
    clock = Micros(clock.0 + 2_000_000);
    let Outcome::Closed(burst) = machine.handle(Signal::Tick, clock) else {
        panic!("burst did not settle")
    };
    assert_eq!(burst.reason, BurstCloseReason::Quiet);

    // The policy decides what of that burst is capturable.
    let worktree = Worktree::open(&root).unwrap();
    let tracked: HashSet<String> = ["src/main.rs".to_owned(), ".gitignore".to_owned()]
        .into_iter()
        .collect();
    let policy = Policy::new(PolicyConfig::default(), &root, &git_dir, tracked);

    let mut capturable = BTreeSet::new();
    let mut refused = BTreeSet::new();
    for path in burst.paths.keys() {
        let Ok(rel) = RelPath::new(path.clone()) else {
            continue;
        };
        let Ok(md) = std::fs::symlink_metadata(root.join(path)) else {
            continue;
        };
        let why = policy.evaluate(&rel, &md);
        if why.is_captured() {
            capturable.insert(rel);
        } else {
            refused.insert(path.clone());
        }
    }

    assert!(
        capturable.iter().any(|p| p.as_str() == "src/ratelimit.rs"),
        "the agent's new file must be capturable: {capturable:?}"
    );
    for noise in ["debug.log", "target/out.o"] {
        assert!(
            !capturable.iter().any(|p| p.as_str() == noise),
            "{noise} must not be captured"
        );
    }

    // And the snapshot contains exactly what the policy allowed.
    let snapshotter = Snapshotter::new(&worktree, &policy);
    let mut cache = MemoryCache::new();
    let base = snapshotter
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    let snap = snapshotter
        .capture_incremental(
            base.tree,
            &capturable,
            SnapshotKind::Burst,
            &CaptureContext {
                intent_title: Some("add rate limiting".into()),
                agent: Some("test-agent".into()),
                opened_at: Some(burst.opened_at),
                closed_at: Some(burst.closed_at),
                ..Default::default()
            },
            &mut cache,
        )
        .unwrap();

    let listed = t.git(&["ls-tree", "-r", "--name-only", &snap.tree.to_string()]);
    let in_tree: BTreeSet<&str> = listed.lines().collect();
    assert!(in_tree.contains("src/ratelimit.rs"));
    assert!(in_tree.contains("src/router.rs"));
    assert!(in_tree.contains("tests/ratelimit.rs"));
    assert!(
        !in_tree.contains("debug.log") && !in_tree.contains("target/out.o"),
        "ignored paths reached the tree: {in_tree:?}"
    );
}

#[test]
fn a_secret_written_mid_burst_never_reaches_the_object_database() {
    // The end-to-end version of the risk the design calls unrecoverable reputationally.
    let t = TestRepo::new();
    t.write("src/main.rs", b"fn main() {}\n");
    t.commit_all("first");

    let root = t.path().to_path_buf();
    let git_dir = root.join(".git");

    // Two shapes: a secret-shaped filename, and a credential inside ordinary source that
    // no path rule could anticipate.
    t.write(".env.local", b"AWS_SECRET_ACCESS_KEY=hunter2\n");
    t.write(
        "src/creds.rs",
        b"const K: &str = \"AKIAIOSFODNN7EXAMPLE\";\n",
    );
    t.write("src/fine.rs", b"pub fn ok() {}\n");

    let policy = Policy::new(PolicyConfig::default(), &root, &git_dir, HashSet::new());

    let mut capturable: BTreeSet<RelPath> = BTreeSet::new();
    let mut omissions = Vec::new();
    for path in [".env.local", "src/creds.rs", "src/fine.rs"] {
        let rel = RelPath::new(path).unwrap();
        let md = std::fs::symlink_metadata(root.join(path)).unwrap();
        let why = policy.evaluate(&rel, &md);
        if why.is_captured() {
            capturable.insert(rel);
        } else {
            omissions.push((path, why));
        }
    }

    assert_eq!(capturable.len(), 1, "only src/fine.rs may be captured");
    assert_eq!(omissions.len(), 2, "got {omissions:?}");

    // Each refusal maps to an omission the snapshot records, and each explains itself.
    for (path, why) in &omissions {
        assert!(
            matches!(decision_for(why), engram_git::Decision::Omit { .. }),
            "{path} must map to an omission"
        );
        assert!(!why.explain().is_empty());
    }

    let worktree = Worktree::open(&root).unwrap();
    let snapshotter = Snapshotter::new(&worktree, &policy);
    let mut cache = MemoryCache::new();
    let base = snapshotter
        .capture_full(
            SnapshotKind::Boundary,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();
    let snap = snapshotter
        .capture_incremental(
            base.tree,
            &capturable,
            SnapshotKind::Burst,
            &CaptureContext::default(),
            &mut cache,
        )
        .unwrap();

    // The decisive check: not just absent from the tree, absent from the object database
    // entirely. A blob written and then left unreferenced would still be recoverable.
    let all_objects = t.git(&["cat-file", "--batch-all-objects", "--batch-check"]);
    for (oid, kind) in all_objects.lines().filter_map(|l| {
        let mut it = l.split_whitespace();
        Some((it.next()?, it.next()?))
    }) {
        if kind != "blob" {
            continue;
        }
        let content = std::process::Command::new("git")
            .current_dir(t.path())
            .args(["cat-file", "blob", oid])
            .output()
            .unwrap()
            .stdout;
        let text = String::from_utf8_lossy(&content);
        assert!(
            !text.contains("hunter2") && !text.contains("AKIAIOSFODNN7EXAMPLE"),
            "blob {oid} contains a credential"
        );
    }

    let listed = t.git(&["ls-tree", "-r", "--name-only", &snap.tree.to_string()]);
    assert!(!listed.contains(".env"));
    assert!(!listed.contains("creds.rs"));
    assert!(listed.contains("src/fine.rs"));
}

#[test]
fn a_git_commit_mid_session_closes_the_burst_at_the_right_boundary() {
    // Running `git commit` is a strong intent boundary: the work before it is a finished
    // unit, and grouping it with what comes after would make the restore point useless.
    let t = TestRepo::new();
    t.write("a.rs", b"one\n");
    t.commit_all("first");

    let root = t.path().to_path_buf();
    let git_dir = root.join(".git");
    let w = Watcher::start(&root, &git_dir).unwrap();
    std::thread::sleep(Duration::from_millis(200));

    t.write("b.rs", b"two\n");
    let events = collect(&w, Duration::from_secs(5), |e| {
        write_paths(e).contains("b.rs")
    });
    assert!(write_paths(&events).contains("b.rs"), "{events:?}");

    let mut machine = BurstMachine::new(BurstConfig::default());
    machine.handle(
        Signal::Write {
            path: "b.rs".into(),
            origin: Origin::FsWrite,
        },
        Micros(1_000),
    );
    assert!(machine.is_open());

    // The commit lands; git writes HEAD and the index.
    t.commit_all("second");
    let after = collect(&w, Duration::from_secs(5), |e| {
        e.iter().any(|x| {
            matches!(
                x,
                WatchEvent::Action(Action::HeadChanged) | WatchEvent::Action(Action::IndexChanged)
            )
        })
    });

    let boundary = after.iter().find_map(|x| match x {
        WatchEvent::Action(Action::HeadChanged) => Some(Signal::HeadChanged),
        WatchEvent::Action(Action::IndexChanged) => Some(Signal::IndexChanged),
        _ => None,
    });
    let boundary = boundary.unwrap_or_else(|| panic!("no git state signal seen: {after:?}"));

    let Outcome::Closed(burst) = machine.handle(boundary, Micros(2_000)) else {
        panic!("a git operation must close the open burst")
    };
    assert!(matches!(
        burst.reason,
        BurstCloseReason::HeadChange | BurstCloseReason::IndexChange
    ));
    assert_eq!(burst.paths.len(), 1);
    assert!(burst.paths.contains_key("b.rs"));
}

#[test]
fn a_human_save_among_agent_writes_is_still_visible_afterwards() {
    // The parent design's open question about mixed authorship. The answer is per-path
    // origin, and this is the end-to-end form of it.
    let mut machine = BurstMachine::new(BurstConfig::default());
    let mut clock = Micros(0);

    for (path, origin) in [
        ("src/a.rs", Origin::FsWrite),
        ("src/b.rs", Origin::FsWrite),
        ("src/config.rs", Origin::EditorSave), // the human, mid-session
        ("src/c.rs", Origin::FsWrite),
        ("src/config.rs", Origin::FsWrite), // agent rewrites it afterwards
    ] {
        clock = Micros(clock.0 + 50_000);
        machine.handle(
            Signal::Write {
                path: path.to_owned(),
                origin,
            },
            clock,
        );
    }

    clock = Micros(clock.0 + 2_000_000);
    let Outcome::Closed(burst) = machine.handle(Signal::Tick, clock) else {
        panic!("burst did not settle")
    };

    assert_eq!(burst.paths.len(), 4);
    assert_eq!(
        burst.paths["src/config.rs"],
        Origin::EditorSave,
        "a later agent write must not erase the evidence a human touched this file"
    );
    assert!(burst.has_human_writes());
    assert_eq!(burst.paths["src/a.rs"], Origin::FsWrite);
}

#[test]
fn ignored_directories_generate_no_events_worth_buffering() {
    // On Linux this is the difference between working and exhausting
    // fs.inotify.max_user_watches; everywhere it is the difference between a burst and a
    // flood. The policy must refuse the whole subtree, not each file in it.
    let t = TestRepo::new();
    t.write(".gitignore", b"node_modules/\n");
    t.commit_all("first");

    let root = t.path().to_path_buf();
    let git_dir = root.join(".git");
    let policy = Policy::new(PolicyConfig::default(), &root, &git_dir, HashSet::new());

    for i in 0..200 {
        t.write(
            &format!("node_modules/pkg{i}/index.js"),
            b"module.exports={}\n",
        );
    }
    t.write("src/real.rs", b"fn main() {}\n");

    let mut captured = 0;
    let mut refused = 0;
    for i in 0..200 {
        let p = format!("node_modules/pkg{i}/index.js");
        let rel = RelPath::new(&p).unwrap();
        let md = std::fs::symlink_metadata(root.join(&p)).unwrap();
        if policy.evaluate(&rel, &md).is_captured() {
            captured += 1;
        } else {
            refused += 1;
        }
    }
    assert_eq!(
        captured, 0,
        "nothing under an ignored directory may be captured"
    );
    assert_eq!(refused, 200);

    let rel = RelPath::new("src/real.rs").unwrap();
    let md = std::fs::symlink_metadata(root.join("src/real.rs")).unwrap();
    assert!(policy.evaluate(&rel, &md).is_captured());
}

#[test]
fn writing_a_gitignore_takes_effect_without_a_restart() {
    let t = TestRepo::new();
    t.write("scratch.txt", b"notes\n");
    let root = t.path().to_path_buf();
    let git_dir = root.join(".git");

    let policy = Policy::new(PolicyConfig::default(), &root, &git_dir, HashSet::new());
    let rel = RelPath::new("scratch.txt").unwrap();
    let md = std::fs::symlink_metadata(root.join("scratch.txt")).unwrap();
    assert!(policy.evaluate(&rel, &md).is_captured());

    // The user adds an ignore rule. The watcher sees this as an ExcludesChanged action,
    // which the daemon turns into an invalidation.
    t.write(".gitignore", b"scratch.txt\n");
    let action = engram_watch::classify_path(&root, &git_dir, &root.join(".gitignore"));
    assert_eq!(
        action,
        Action::ExcludesChanged {
            rel_path: ".gitignore".into()
        }
    );
    policy.invalidate_excludes();

    assert!(
        !policy.evaluate(&rel, &md).is_captured(),
        "a new ignore rule must apply without restarting the daemon"
    );
}

#[test]
fn our_own_snapshot_writes_do_not_feed_back_as_events() {
    // Without this, taking a snapshot writes a ref, the watcher sees a repository change,
    // a burst closes, and another snapshot is taken. Indefinitely.
    let t = TestRepo::new();
    t.write("a.rs", b"x\n");
    t.commit_all("first");

    let root = t.path().to_path_buf();
    let git_dir = root.join(".git");
    let w = Watcher::start(&root, &git_dir).unwrap();
    std::thread::sleep(Duration::from_millis(200));

    let worktree = Worktree::open(&root).unwrap();
    let snapshotter = Snapshotter::new(&worktree, engram_git::DenyList::default());
    let mut cache = MemoryCache::new();
    for _ in 0..3 {
        snapshotter
            .capture_full(
                SnapshotKind::Boundary,
                &CaptureContext::default(),
                &mut cache,
            )
            .unwrap();
    }

    let events = collect(&w, Duration::from_millis(800), |_| false);
    let signals: Vec<&WatchEvent> = events
        .iter()
        .filter(|e| !matches!(e, WatchEvent::Action(Action::Drop(DropReason::GitInternal))))
        .collect();

    assert!(
        signals.is_empty(),
        "snapshotting must be invisible to the watcher, got {signals:?}"
    );
}

#[test]
fn the_tracked_tier_lets_a_repo_opt_out_of_untracked_capture_entirely() {
    let t = TestRepo::new();
    t.write("tracked.rs", b"x\n");
    t.commit_all("first");
    t.write("untracked.rs", b"y\n");

    let root = t.path().to_path_buf();
    let git_dir = root.join(".git");
    let tracked: HashSet<String> = ["tracked.rs".to_owned()].into_iter().collect();
    let policy = Policy::new(
        PolicyConfig {
            tier: Tier::Tracked,
            ..Default::default()
        },
        &root,
        &git_dir,
        tracked,
    );

    for (path, expected) in [("tracked.rs", true), ("untracked.rs", false)] {
        let rel = RelPath::new(path).unwrap();
        let md = std::fs::symlink_metadata(root.join(path)).unwrap();
        assert_eq!(policy.evaluate(&rel, &md).is_captured(), expected, "{path}");
    }
}
