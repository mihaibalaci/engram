//! Scanning a snapshot tree for import edges, and keeping them current.
//!
//! # Why a snapshot rather than the working tree
//!
//! Edges are derived from a snapshot's git tree, reading source out of the object database, not
//! off disk. Three things fall out of that and each one would otherwise need solving:
//!
//! - **The capture policy is already applied.** A snapshot tree contains exactly what Engram
//!   was willing to capture, so a scanner reading from it cannot open a `.env` the policy
//!   refused. Reading the worktree would mean re-deciding that question in a second place, and
//!   the second place is where the two answers eventually disagree.
//! - **No races.** A file cannot change underneath a scan that is reading immutable objects.
//! - **The file set is authoritative.** `engram-graph` resolves an import only if the target
//!   exists, and the tree *is* the existence check — no directory walk, no stat calls.
//!
//! # Cost, and how it is kept off the hot path
//!
//! A full scan reads every source blob in the tree. That is the expensive operation here, so it
//! runs once per attach on the repository's own thread with the store lock released, and the
//! incremental refresh afterwards re-reads only files whose blob actually changed. A burst that
//! touches three files costs three blob reads and three small transactions.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use engram_graph::{FileSet, Lang};
use engram_store::imports::Derivation;
use engram_store::{ImportEdge, ScanState};

use crate::engine::{Engine, RpcResult, internal};
use crate::repo::Watched;

/// What a scan did.
///
/// `files_rescanned` and `edges` count what the pass **derived**. `writes_declined` counts what
/// it then **discarded**, because a fresher derivation already existed by the time it came to
/// write. The two overlap by design — a declined file is counted in both — because "how much did
/// this pass do" and "how much of it was published" are different questions and the once-per-pass
/// debug line is for both. Decrementing on a decline would collapse them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Scanned {
    pub files_examined: u32,
    pub files_rescanned: u32,
    pub edges: u32,
    /// Files skipped because their blob *and* the scanner that read it were both unchanged.
    pub unchanged: u32,
    /// Derivations the fence discarded because a concurrent burst had written something newer.
    pub writes_declined: u32,
    /// Prunes the fence refused because the row was newer than the pass.
    pub prunes_skipped: u32,
}

/// Which scan this is, and therefore whether its writes are allowed to lose.
///
/// Both `scan_tree` calls used to be on the watch thread and strictly serialised. Moving the full
/// pass to its own thread makes them concurrent, and the two passes do not have equal claim on
/// the truth: the incremental one is derived from the newest snapshot tree in existence, the full
/// one from whatever tree was latest when it started. So the mode is a parameter rather than an
/// inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    /// The incremental refresh after a burst, on the watch thread. Its tree is the newest
    /// snapshot by definition, so its writes always win, nothing fences them, and the burst path
    /// gains no lock and no comparison beyond the memo's.
    Incremental,
    /// The one-shot full pass on its own thread. `pass_seq` fences every write and every prune it
    /// makes. A sequence rather than a timestamp: ordering is the correctness mechanism here, and
    /// a wall clock that can step backwards would let a stale write win while carrying the
    /// current scanner version — wrong, and indistinguishable from right.
    Full { pass_seq: i64 },
}

/// Build the resolution context for a tree: every path, plus the declared facts resolution
/// needs from manifests.
///
/// The two manifest reads — Go's `module` line and Cargo's crate names — are the only build
/// configuration this crate touches, and both are a single declared string rather than an
/// attempt to model a build system. Cargo's matters most: measured on Engram's own workspace,
/// without it only 94 of 800 import statements resolve, because in a workspace most coupling is
/// between members and `crate::` never reaches it.
fn file_set(worktree: &engram_git::Worktree, files: &[(String, gix::ObjectId)]) -> FileSet {
    let mut set: FileSet = files.iter().map(|(p, _)| p.clone()).collect();

    let read = |path: &str| -> Option<String> {
        let (_, oid) = files.iter().find(|(p, _)| p == path)?;
        let bytes = engram_git::read_blob(worktree, *oid).ok()?;
        String::from_utf8(bytes).ok()
    };

    if let Some(text) = read("go.mod")
        && let Some(module) = text
            .lines()
            .map(str::trim)
            .find_map(|l| l.strip_prefix("module "))
    {
        set = set.with_go_module(module.trim());
    }

    for (path, _) in files {
        if !path.ends_with("Cargo.toml") {
            continue;
        }
        let Some(text) = read(path) else { continue };
        // The first `name =` outside a dependency table. Good enough for a manifest, and a
        // wrong name simply fails to resolve rather than resolving somewhere wrong.
        let Some(name) = text
            .lines()
            .map(str::trim)
            .take_while(|l| !l.starts_with("[dependencies") && !l.starts_with("[dev-dependencies"))
            .find_map(|l| l.strip_prefix("name = "))
            .map(|v| v.trim().trim_matches('"').to_owned())
        else {
            continue;
        };
        let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
        let src = if dir.is_empty() {
            "src".to_owned()
        } else {
            format!("{dir}/src")
        };
        if set.contains(&format!("{src}/lib.rs")) || set.contains(&format!("{src}/main.rs")) {
            set = set.with_crate_root(&name, src);
        }
    }
    set
}

/// Whether a recorded derivation can be reused.
///
/// Both halves of the key, and that is the whole point. Keying on the blob alone — which is what
/// shipped — meant an Engram upgrade that improved edge extraction never re-derived edges for a
/// file whose content had not changed, so a user's import graph stayed at the version of the
/// scanner that first saw each file and the only fix was to edit every file.
fn is_fresh(state: Option<&ScanState>, blob: &str, scanner: u32) -> bool {
    state.is_some_and(|st| st.blob_sha == blob && st.scanner == scanner)
}

/// What the prune is allowed to do to one path that is no longer in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prune {
    /// Delete it. The incremental refresh's tree *is* the newest one, so its own listing is the
    /// right prune set and no concurrent writer can hold something newer.
    Unconditional,
    /// Delete it only if the row is no newer than this sequence.
    IfNotNewer(i64),
}

/// The fence the prune applies to one path, given what this pass wrote.
///
/// A path the pass wrote is fenced on its **own write**, not on the pass: between that write and
/// the prune, a burst may have deleted the path and a second burst re-created it with a correct
/// row, and that row is newer than anything the pass knows. `forget_file` is bidirectional, so
/// pruning on set membership alone would take every edge *into* the path with it and leave
/// nothing to re-derive them — the full scan fires once per process.
fn prune_fence(path: &str, mode: ScanMode, written: &BTreeMap<String, i64>) -> Prune {
    match mode {
        ScanMode::Incremental => Prune::Unconditional,
        ScanMode::Full { pass_seq } => {
            Prune::IfNotNewer(written.get(path).copied().unwrap_or(pass_seq))
        }
    }
}

/// Rescan a whole tree, replacing edges for every source file that changed.
///
/// `only` restricts the work to a set of paths — the incremental path after a burst. `None`
/// examines everything, which is what the one-shot full pass does. `mode` decides whether the
/// writes and prunes are fenced; see [`ScanMode`].
pub fn scan_tree(
    engine: &Engine,
    w: &Watched,
    tree: gix::ObjectId,
    only: Option<&BTreeSet<String>>,
    mode: ScanMode,
) -> RpcResult<Scanned> {
    let worktree = w.open_worktree()?;
    let files = engram_git::tree_files(&worktree, tree).map_err(internal)?;
    let set = file_set(&worktree, &files);

    let mut out = Scanned::default();
    // Collected before any database work: reading and scanning is the slow part and must not
    // hold the store lock, which a watch thread shares with every `engram list`.
    let mut pending: Vec<(String, String, String, Vec<ImportEdge>)> = Vec::new();

    for (path, oid) in &files {
        // The pass is interruptible: a daemon exit must not wait for every blob in a large
        // repository. The incremental refresh is not, because it runs inside the shutdown settle
        // and its work belongs to a burst that has already been captured.
        if matches!(mode, ScanMode::Full { .. }) && w.should_stop() {
            break;
        }
        let Some(lang) = Lang::of(path) else { continue };
        if let Some(only) = only
            && !only.contains(path)
        {
            continue;
        }
        out.files_examined += 1;

        let blob = oid.to_string();
        let state = engine.with_store(|s| {
            Ok(engram_store::imports::scan_state(s.conn(), w.repo_id, path).unwrap_or(None))
        })?;
        if is_fresh(state.as_ref(), &blob, engram_graph::SCANNER_VERSION) {
            out.unchanged += 1;
            continue;
        }

        let Ok(bytes) = engram_git::read_blob(&worktree, *oid) else {
            continue;
        };
        // Lossy rather than skipping: a file with one invalid byte still has readable imports,
        // and a scanner that gives up on it silently loses every edge in it.
        let source = String::from_utf8_lossy(&bytes);
        let edges: Vec<ImportEdge> = engram_graph::edges_from(path, &source, &set)
            .into_iter()
            .map(|e| ImportEdge {
                from: e.from,
                to: e.to,
                lang: e.lang.as_str().to_owned(),
                how: e.how.as_str().to_owned(),
                confidence: e.how.confidence(),
                symbols: e.symbols.into_iter().collect(),
            })
            .collect();

        out.files_rescanned += 1;
        out.edges += u32::try_from(edges.len()).unwrap_or(0);
        pending.push((path.clone(), lang.as_str().to_owned(), blob, edges));
    }

    // What this pass actually published, and at which sequence. The flush phase visits every
    // pending row anyway, so recording it is free — and the prune needs it (see `prune_fence`).
    let mut written: BTreeMap<String, i64> = BTreeMap::new();
    for (path, lang, blob, edges) in pending {
        let derived = Derivation {
            path: &path,
            lang: &lang,
            blob_sha: &blob,
            edges: &edges,
            scanner: engram_graph::SCANNER_VERSION,
        };
        match mode {
            // Unconditional, and it stays that way. A burst's derivation comes from the newest
            // tree there is, so it must never lose and must never pay for a comparison.
            ScanMode::Incremental => engine.with_store(|s| {
                engram_store::imports::replace_for_file(s.conn(), w.repo_id, &derived)
                    .map_err(internal)
            })?,
            ScanMode::Full { pass_seq } => {
                let seq = engine.with_store(|s| {
                    engram_store::imports::replace_for_file_if_older(
                        s.conn(),
                        w.repo_id,
                        &derived,
                        pass_seq,
                    )
                    .map_err(internal)
                })?;
                match seq {
                    Some(seq) => {
                        written.insert(path.clone(), seq);
                    }
                    None => out.writes_declined += 1,
                }
            }
        }
    }

    // Paths that left the tree keep stale edges otherwise, and an edge pointing at a file that
    // no longer exists reads as a dependency on nothing.
    //
    // The full pass does not prune against its own listing: that listing was read before the
    // write phase, and a file a burst created in the meantime is already written and correct.
    // It re-reads the newest recorded snapshot instead, and if that read fails it prunes
    // nothing — a row left behind is reported by `stale_scans`, whereas a row deleted in error
    // is a confident absence nothing will re-derive.
    let present: BTreeSet<String> = match mode {
        ScanMode::Incremental => files.iter().map(|(p, _)| p.clone()).collect(),
        ScanMode::Full { .. } => match latest_tree_files(engine, w) {
            Ok(Some(set)) => set,
            Ok(None) => return Ok(out),
            Err(e) => {
                tracing::debug!(error = %e.message, "skipping prune: cannot re-read the tree");
                return Ok(out);
            }
        },
    };
    let scanned = engine.with_store(|s| {
        engram_store::imports::scanned_paths(s.conn(), w.repo_id).map_err(internal)
    })?;
    for path in scanned.keys() {
        if present.contains(path) {
            continue;
        }
        match prune_fence(path, mode, &written) {
            Prune::Unconditional => engine.with_store(|s| {
                engram_store::imports::forget_file(s.conn(), w.repo_id, path).map_err(internal)
            })?,
            Prune::IfNotNewer(not_after) => {
                let deleted = engine.with_store(|s| {
                    engram_store::imports::forget_file_if_not_newer(
                        s.conn(),
                        w.repo_id,
                        path,
                        not_after,
                    )
                    .map_err(internal)
                })?;
                if !deleted {
                    out.prunes_skipped += 1;
                }
            }
        }
    }

    Ok(out)
}

/// The tree of the newest recorded snapshot, which is the tree every durable read goes through.
///
/// Durable state rather than `Watched::last_tree()`: the `snapshot` row is written by the capture
/// path, so it survives a restart and a watcher that failed to start, and one named read answers
/// "which tree" for every caller. `None` means this repository has never captured a snapshot,
/// which is a real state and not an empty answer.
fn latest_tree(engine: &Engine, w: &Watched) -> RpcResult<Option<gix::ObjectId>> {
    let snap = engine.with_store(|s| {
        engram_store::queries::latest_snapshot(s.conn(), w.repo_id).map_err(internal)
    })?;
    let Some(snap) = snap else {
        return Ok(None);
    };
    Ok(gix::ObjectId::from_hex(snap.tree_sha.as_bytes()).ok())
}

/// Every path in the newest recorded snapshot's tree.
fn latest_tree_files(engine: &Engine, w: &Watched) -> RpcResult<Option<BTreeSet<String>>> {
    let Some(tree) = latest_tree(engine, w)? else {
        return Ok(None);
    };
    let worktree = w.open_worktree()?;
    let files = engram_git::tree_files(&worktree, tree).map_err(internal)?;
    Ok(Some(files.into_iter().map(|(p, _)| p).collect()))
}

/// Start the one full import scan for this repository, on its own thread.
///
/// Reading every source blob takes seconds on a large repository, and the watch thread is the one
/// that closes bursts — `Housekeeping::tick` runs at the head of that loop, so work done there is
/// burst latency, and after a `SCANNER_VERSION` bump every row in the repository is stale. A
/// detached one-shot thread per repository per process cannot block capture: it holds the store
/// lock only for the small per-file transaction `scan_tree` already scopes, never across a blob
/// read, and it exits when the pass completes.
///
/// Failure is advisory and logged at `debug`, exactly as the previous call site treated it: a
/// repository in a language with no scanner must not stop the watcher.
pub fn spawn_full_scan(engine: Arc<Engine>, w: Arc<Watched>) {
    if w.scan_in_progress() {
        return;
    }
    w.set_scan_in_progress(true);

    let inside = Arc::clone(&w);
    let spawned = std::thread::Builder::new()
        .name(format!("engram-scan-{}", w.repo_id))
        .spawn(move || {
            let w = inside;
            let root = w.root.display().to_string();
            let outcome = full_scan(&engine, &w);
            // Cleared on every exit path, including the error and the `should_stop` one, so the
            // flag never outlives the pass it describes.
            w.set_scan_in_progress(false);
            match outcome {
                Ok(Some(s)) => tracing::info!(
                    root = %root,
                    files = s.files_rescanned,
                    edges = s.edges,
                    unchanged = s.unchanged,
                    writes_declined = s.writes_declined,
                    prunes_skipped = s.prunes_skipped,
                    "scanned imports"
                ),
                Ok(None) => {
                    tracing::debug!(root = %root, "no snapshot to scan imports from yet");
                }
                Err(e) => {
                    tracing::debug!(root = %root, error = %e.message, "import scan");
                }
            }
        });

    if let Err(e) = spawned {
        w.set_scan_in_progress(false);
        tracing::debug!(root = %w.root.display(), error = %e, "cannot spawn import scan");
    }
}

/// The full pass, with its fence taken before anything is read.
///
/// The order is what makes the fence sound. `pass_seq` is allocated **first**, then the tree is
/// resolved from the newest recorded snapshot. So every row written before `pass_seq` was derived
/// from a tree this pass's own tree is at least as new as, and overwriting it is correct; every
/// row written after it may be derived from a newer tree, and the pass must not touch it. There
/// is no third case.
fn full_scan(engine: &Engine, w: &Watched) -> RpcResult<Option<Scanned>> {
    let pass_seq =
        engine.with_store(|s| engram_store::imports::begin_pass(s.conn()).map_err(internal))?;
    let Some(tree) = latest_tree(engine, w)? else {
        return Ok(None);
    };
    scan_tree(engine, w, tree, None, ScanMode::Full { pass_seq }).map(Some)
}

#[cfg(test)]
mod tests {
    use super::{Prune, ScanMode, ScanState, is_fresh, prune_fence};
    use std::collections::BTreeMap;

    fn state(blob: &str, scanner: u32) -> ScanState {
        ScanState {
            blob_sha: blob.to_owned(),
            scanner,
        }
    }

    #[test]
    fn the_memo_needs_the_blob_and_the_scanner_to_agree() {
        let row = state("b1", 0);
        assert!(
            !is_fresh(Some(&row), "b1", 1),
            "an unchanged blob read by an older scanner is stale: this is the defect"
        );
        assert!(is_fresh(Some(&row), "b1", 0), "same blob, same scanner");
        assert!(!is_fresh(Some(&row), "b2", 0), "changed blob");
        assert!(!is_fresh(None, "b1", 0), "never scanned is never fresh");
    }

    #[test]
    fn the_memo_comparison_names_the_scanner_constant() {
        // If the check is deleted the defect returns silently — the blob key alone still looks
        // like a working memo. So the constant's presence in the comparison is itself asserted,
        // and the spelling is the one `engram-graph` re-exports.
        let source = include_str!("imports.rs");
        let memo = source
            .split_once("if is_fresh(")
            .expect("the memo comparison must still be a call to `is_fresh`")
            .1;
        assert!(
            memo.starts_with("state.as_ref(), &blob, engram_graph::SCANNER_VERSION)"),
            "the memo must compare against engram_graph::SCANNER_VERSION"
        );
    }

    #[test]
    fn the_incremental_prune_is_unfenced() {
        // Its tree *is* the newest snapshot, so its own listing is the right prune set and no
        // concurrent writer can hold anything newer. The burst path gains no comparison.
        let mut written = BTreeMap::new();
        written.insert("src/a.rs".to_owned(), 9);
        assert_eq!(
            prune_fence("src/a.rs", ScanMode::Incremental, &written),
            Prune::Unconditional
        );
        assert_eq!(
            prune_fence("src/gone.rs", ScanMode::Incremental, &BTreeMap::new()),
            Prune::Unconditional
        );
    }

    #[test]
    fn the_full_prune_fences_a_path_it_did_not_write_on_the_pass() {
        // A row written after the pass began may come from a newer tree, so the pass may not
        // delete it. A row older than the pass is the pass's to prune.
        let fence = prune_fence(
            "src/gone.rs",
            ScanMode::Full { pass_seq: 40 },
            &BTreeMap::new(),
        );
        assert_eq!(fence, Prune::IfNotNewer(40));
    }

    #[test]
    fn the_full_prune_fences_a_path_it_wrote_on_its_own_write() {
        // MEDIUM 1: between the pass's write and the prune, a burst can delete the path and a
        // second burst re-create it. Fencing on the pass would delete that fresh row — and
        // `forget_file` is bidirectional, so every edge into the path would go with it, with
        // nothing left to re-derive them. Fencing on the pass's own write declines instead.
        let mut written = BTreeMap::new();
        written.insert("src/p.rs".to_owned(), 57);
        let mode = ScanMode::Full { pass_seq: 40 };
        assert_eq!(
            prune_fence("src/p.rs", mode, &written),
            Prune::IfNotNewer(57)
        );
        assert_eq!(
            prune_fence("src/other.rs", mode, &written),
            Prune::IfNotNewer(40),
            "and a path it did not write stays fenced on the pass"
        );
    }

    #[test]
    fn a_cargo_manifest_name_is_read_but_dependency_names_are_not() {
        // The parser is three lines, so the risk is reading `name = "serde"` out of a
        // dependency table and registering a crate root that is not ours. Taking lines only
        // until the first dependency table is what prevents it.
        let manifest = "\
[package]
name = \"engram-core\"
version = \"0.1.0\"

[dependencies]
name = \"not-a-crate-root\"
serde = \"1\"
";
        let got = manifest
            .lines()
            .map(str::trim)
            .take_while(|l| !l.starts_with("[dependencies") && !l.starts_with("[dev-dependencies"))
            .find_map(|l| l.strip_prefix("name = "))
            .map(|v| v.trim().trim_matches('"').to_owned());
        assert_eq!(got.as_deref(), Some("engram-core"));
    }
}
