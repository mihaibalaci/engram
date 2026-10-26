//! The composition layer for the Architecture, Code Health and Knowledge Graph views.
//!
//! # What lives here, and what does not
//!
//! Nothing in this module analyses anything. The analysis is in `engram-graph` (pure, no I/O),
//! the data access is in `engram-store` (all the SQL), the git object and history access is in
//! `engram-git` (the only crate with the `gix` features for it). This module *composes* them into
//! the six responses, and it owns the three things none of them can own alone:
//!
//! - **Which tree an answer describes** ([`tree_source`]). Two candidate sources exist and
//!   disagree; one function resolves it, every view calls it, and the enforcement is a grep.
//! - **Whether a number may be published** ([`ledger::publishable`]). Only this layer holds both
//!   the request and what the request managed to derive.
//! - **How an internal type reaches the wire** ([`wire`]). `engram-rpc` cannot name an analysis
//!   type and the analysis crates cannot serialise, so the mirrors are converted here.
//!
//! # The shape every composer takes
//!
//! Each view is a thin gathering function that talks to the store and git, plus a **pure**
//! assembly function that builds the response from what was gathered. The split is deliberate:
//! the assembly is where every honesty rule lives, and a rule that can only be tested through a
//! running daemon over a real repository is a rule that will be tested rarely.

pub mod architecture;
pub mod derive;
pub mod graph;
pub mod health;
pub mod ledger;
pub mod wire;

use std::collections::{BTreeMap, BTreeSet};

use engram_rpc::{ExtensionCoverage, ViewCoverage};
use engram_store::ScanRow;
use engram_store::queries::SnapshotRef;

use crate::engine::{Engine, RpcResult, internal, refused};
use crate::repo::Watched;

/// Where a view's SQL reads run: the engine's writer connection (the local views, through
/// `with_store`), or any other connection, such as the sync thread's read-only scratch
/// reader. One copy of the view logic serves both, so the hotspots summary the sync thread
/// pushes is the local view's answer, computed without taking the writer lock.
pub trait ReadIndex {
    fn read<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> RpcResult<T>) -> RpcResult<T>;
}

impl ReadIndex for Engine {
    fn read<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> RpcResult<T>) -> RpcResult<T> {
        self.with_store(|s| f(s.conn()))
    }
}

impl ReadIndex for rusqlite::Connection {
    fn read<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> RpcResult<T>) -> RpcResult<T> {
        f(self)
    }
}

/// So a caller holding `Arc<Engine>` passes it as it did before the trait existed.
impl<R: ReadIndex> ReadIndex for std::sync::Arc<R> {
    fn read<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> RpcResult<T>) -> RpcResult<T> {
        (**self).read(f)
    }
}

/// The tree every view reads, and the paths in it.
#[derive(Debug, Clone)]
pub struct TreeSource {
    pub snapshot: SnapshotRef,
    /// Every blob in the tree, path and object id, in path order.
    pub entries: Vec<(String, gix::ObjectId)>,
    /// The same paths as a set, which is the existence check the analysis functions take.
    pub paths: BTreeSet<String>,
}

/// Resolve the one tree these views describe.
///
/// **The newest `snapshot` row, always.** The watcher also holds an in-memory tree pointer, and
/// the two disagree: the row is written by the capture path, so it survives a restart and a
/// watcher that failed to start, while the in-memory one may be nothing more than the boundary
/// captured at attach. Picking per caller would make restart behaviour accidental, so there is
/// one resolver and a test asserting the other source appears nowhere in this module tree.
///
/// A repository with no snapshot is **refused**, not answered with an empty tree: "there is
/// nothing captured yet" and "this repository has no files" are different statements, and only
/// one of them is true here.
pub fn tree_source(idx: &impl ReadIndex, w: &Watched) -> RpcResult<TreeSource> {
    let snapshot = idx
        .read(|c| engram_store::queries::latest_snapshot(c, w.repo_id).map_err(internal))?
        .ok_or_else(|| {
            refused(
                "no snapshot has been captured yet; these views read the most recent snapshot \
                 tree — run `engram checkpoint`",
            )
        })?;

    let tree = gix::ObjectId::from_hex(snapshot.tree_sha.as_bytes()).map_err(internal)?;
    let worktree = w.open_worktree()?;
    let entries = engram_git::tree_files(&worktree, tree).map_err(internal)?;
    let paths = entries.iter().map(|(p, _)| p.clone()).collect();

    Ok(TreeSource {
        snapshot,
        entries,
        paths,
    })
}

/// Everything the six composers share: the tree, the coverage statement, and the scan rows.
#[derive(Debug, Clone)]
pub struct Base {
    pub tree: TreeSource,
    pub coverage: ViewCoverage,
    /// What is recorded about each path's derivation. An absent key is a **scan miss** — the file
    /// was never looked at — which is not the same as a file with no imports.
    pub scanned: BTreeMap<String, ScanRow>,
}

/// Gather the shared half of every view.
pub fn base(idx: &impl ReadIndex, w: &Watched) -> RpcResult<Base> {
    let tree = tree_source(idx, w)?;
    let (scanned, stale) = idx.read(|c| {
        let scanned = engram_store::imports::scanned_paths(c, w.repo_id).map_err(internal)?;
        let stale = engram_store::imports::stale_scans(c, w.repo_id, engram_graph::SCANNER_VERSION)
            .map_err(internal)?;
        Ok((scanned, stale))
    })?;
    let coverage = coverage_of(&tree, &scanned, stale, w.scan_in_progress());
    Ok(Base {
        tree,
        coverage,
        scanned,
    })
}

/// Build the coverage statement. Pure, so every rule in it is testable.
///
/// `files_scanned` counts scan rows **for paths in this tree**: a row for a path that has since
/// left the tree is not coverage of the tree being described.
#[must_use]
pub fn coverage_of(
    tree: &TreeSource,
    scanned: &BTreeMap<String, ScanRow>,
    scan_stale_files: u32,
    scan_in_progress: bool,
) -> ViewCoverage {
    let files_scanned = tree
        .paths
        .iter()
        .filter(|p| scanned.contains_key(*p))
        .count();
    let scan_unscanned_files = tree
        .paths
        .iter()
        .filter(|p| engram_graph::Lang::of(p).is_some() && !scanned.contains_key(*p))
        .count();

    let census =
        engram_store::churn::unscanned_census(tree.paths.iter().map(String::as_str), |p| {
            engram_graph::Lang::of(p).is_some()
        });

    ViewCoverage {
        files_in_tree: u32::try_from(tree.paths.len()).unwrap_or(u32::MAX),
        files_scanned: u32::try_from(files_scanned).unwrap_or(u32::MAX),
        unscanned_extensions: census
            .into_iter()
            .map(|(ext, files)| ExtensionCoverage {
                ext,
                files,
                // Zero by construction: these are the extensions Engram has no scanner for, so
                // none of their files can have been scanned.
                scanned: 0,
            })
            .collect(),
        snapshot_id: tree.snapshot.id.to_string(),
        tree: tree.snapshot.tree_sha.clone(),
        captured_at: tree.snapshot.created_at.0,
        scan_in_progress,
        scan_stale_files,
        scan_unscanned_files: u32::try_from(scan_unscanned_files).unwrap_or(u32::MAX),
    }
}

/// The honesty statements, as data.
///
/// Carried on the response and rendered by both the CLI and the UI, so the two cannot drift and
/// a test can assert that a given subject has a statement at all. Prose in a renderer would be
/// two copies of one sentence, which is one copy too many.
pub mod notes {
    use engram_rpc::Note;

    fn note(subject: &str, derived_from: &str, blind_spot: &str) -> Note {
        Note {
            subject: subject.to_owned(),
            derived_from: derived_from.to_owned(),
            blind_spot: blind_spot.to_owned(),
        }
    }

    #[must_use]
    pub fn co_change() -> Note {
        note(
            "co-change",
            "distinct edit bursts in which two files were written together, from this \
             repository's own history",
            "correlation, not a dependency. Two files moving together does not mean one \
             references the other.",
        )
    }

    #[must_use]
    pub fn import_edges() -> Note {
        note(
            "import edges",
            "import statements scanned from source and resolved against the snapshot tree",
            "an import that does not resolve to a file in this tree is dropped, so edges are \
             missing rather than guessed. Build configuration is not read.",
        )
    }

    #[must_use]
    pub fn import_symbols() -> Note {
        note(
            "import symbols",
            "the names an import statement brings in",
            "empty means could not tell — a glob, namespace or package import reaches \
             everything — never that no symbol is used.",
        )
    }

    #[must_use]
    pub fn symbol_index() -> Note {
        note(
            "symbol index",
            "top-level declarations and imported names",
            "**not a call graph.** Engram never sees call sites, and an import is not a call. \
             No macro expansion, no re-export chasing, no type resolution.",
        )
    }

    #[must_use]
    pub fn dead_code_candidates() -> Note {
        note(
            "dead-code candidates",
            "files with no inbound import edge, after excluding known entry points",
            "candidates requiring human judgement. Dynamic reachability, feature gates and \
             unscanned languages all look the same as unreferenced.",
        )
    }

    #[must_use]
    pub fn ownership() -> Note {
        note(
            "ownership",
            "git commit author metadata, bulk commits over 100 files excluded",
            "git identity, not a claim about who understands the file. No mailmap, so one \
             person may appear twice.",
        )
    }

    #[must_use]
    pub fn fix_history() -> Note {
        note(
            "fix history",
            "a word-boundary match on commit subjects",
            "a message heuristic, not ground truth. Non-English messages and squashed commits \
             are missed.",
        )
    }

    #[must_use]
    pub fn churn() -> Note {
        note(
            "churn",
            "non-bulk git commits touching the file within the window",
            "measured in commits, not lines. The Engram burst count is a separate signal over a \
             different window and is never added to this one.",
        )
    }

    #[must_use]
    pub fn composite_score() -> Note {
        note(
            "composite score",
            "a weighted mean of the dimensions listed as covered",
            "coverage, security findings, performance and documentation drift are not measured \
             and are not counted as zero.",
        )
    }

    #[must_use]
    pub fn trend() -> Note {
        note(
            "trend",
            "churn and fix history bucketed from git commits",
            "dependents and co-change are present-state and cannot be back-dated, so they are \
             absent from the trend rather than estimated.",
        )
    }

    #[must_use]
    pub fn import_coverage() -> Note {
        note(
            "import coverage",
            "files with an import-scan row, against the files in the snapshot tree",
            "a language with no scanner contributes nothing, which is ignorance rather than a \
             finding.",
        )
    }

    #[must_use]
    pub fn community_grouping() -> Note {
        note(
            "community grouping",
            "label propagation over the import graph, treated as undirected",
            "a visual grouping, not an architectural boundary. Engram has no build-system \
             notion of a module.",
        )
    }

    /// The statement an incomplete import graph requires.
    ///
    /// `files` is `scan_stale_files + scan_unscanned_files`: the work a row-based staleness count
    /// alone cannot see is part of the same number, because a reader asking "how much is left"
    /// means both.
    #[must_use]
    pub fn import_graph_incomplete(files: u32, in_progress: bool) -> Note {
        let derived_from = if in_progress {
            format!(
                "an import scan is running for this repository right now; {files} files are \
                 still to be derived"
            )
        } else {
            format!("{files} files still have edges from an older scanner, or none at all")
        };
        Note {
            subject: "import edges".to_owned(),
            derived_from,
            blind_spot: "the edge set is incomplete, so an empty one means not derived yet and \
                         never that this repository has no dependencies."
                .to_owned(),
        }
    }

    /// The statement a budget-stopped derivation requires.
    #[must_use]
    pub fn derivation_budget(read: u32, needed: u32, budget_files: u32) -> Note {
        Note {
            subject: "derivation budget".to_owned(),
            derived_from: format!(
                "{read} of {needed} files were read under a per-request budget of {budget_files}"
            ),
            // G7: counts are published as labelled lower bounds; only a value that is not a
            // count is dropped, and this note used to claim the opposite for every number.
            blind_spot: "a count here covers only the files that were read, so it is a lower \
                         bound and says so (lower_bound: true); a value that is not a count is \
                         absent with a reason rather than computed from the part that was."
                .to_owned(),
        }
    }

    /// The statement a measured-but-uniform dimension requires.
    #[must_use]
    pub fn uniform_dimension(name: &str) -> Note {
        Note {
            subject: name.to_owned(),
            derived_from: "measured, and identical, for every file in this answer that has a \
                           measurement"
                .to_owned(),
            blind_spot: "a dimension that is the same everywhere carries no ranking \
                         information, so it contributes nothing to the ordering."
                .to_owned(),
        }
    }

    /// The statement a truncated edge set requires.
    #[must_use]
    pub fn edges_truncated(limit: u32) -> Note {
        Note {
            subject: "import edges".to_owned(),
            derived_from: format!("the first {limit} edges in path order"),
            blind_spot: "this is a subgraph, so the community grouping was computed over part of \
                         the graph and is not a settled partition of all of it."
                .to_owned(),
        }
    }

    /// The statement a dead-code answer with failed manifests requires (M3).
    #[must_use]
    pub fn manifests_failed(n: u32) -> Note {
        Note {
            subject: "entry points".to_owned(),
            derived_from: format!(
                "the manifests in this tree, of which {n} could not be read or parsed"
            ),
            blind_spot: "an entry point a failed manifest declares was not excluded, so every \
                         candidate is at most tier b while any manifest failed; the failures are \
                         listed in manifest_failures."
                .to_owned(),
        }
    }

    /// The statement a knowledge graph drawn from a capped edge load requires (H2).
    #[must_use]
    pub fn graph_edges_truncated(limit: u32) -> Note {
        Note {
            subject: "import edges".to_owned(),
            derived_from: format!(
                "the first {limit} import edges in (from_path, to_path) order for what is drawn; \
                 every edge in this repository for the totals"
            ),
            blind_spot: "the edges drawn, and a focused file's neighbourhood, come from that \
                         capped subset, so an edge past the cap is missing from the picture \
                         while the totals still count it."
                .to_owned(),
        }
    }

    /// The statement a symbol page's capped importer lookup requires (H1).
    #[must_use]
    pub fn importers_truncated(limit: u32) -> Note {
        Note {
            subject: "import names".to_owned(),
            derived_from: format!(
                "an index lookup of at most {limit} import edges into this page, in file order"
            ),
            blind_spot: "the lookup stopped at its limit, so files from the last one it reached \
                         onward may have importers this answer did not load; their rows say \
                         importers_truncated."
                .to_owned(),
        }
    }

    /// The statement an approximate grouping requires.
    #[must_use]
    pub fn grouping_approximate(iterations: u32) -> Note {
        Note {
            subject: "community grouping".to_owned(),
            derived_from: format!("label propagation, stopped at the {iterations}-pass cap"),
            blind_spot: "the partition had not settled when the cap stopped it, so the grouping \
                         is approximate."
                .to_owned(),
        }
    }

    /// The statement the map's unpopulated per-node annotations require.
    ///
    /// The map's cost bound is SQL plus label propagation over the edges it returned. Churn is a
    /// history walk and a dead-code tier needs a blob read, so neither is derived here — and
    /// saying so is the only honest alternative to serialising a zero.
    #[must_use]
    pub fn map_annotations() -> Note {
        Note {
            subject: "map annotations".to_owned(),
            derived_from: "the import graph and the snapshot tree".to_owned(),
            blind_spot: "churn and dead-code tier are absent here rather than zero: this view \
                         walks no history and reads no file content, and both numbers come from \
                         the Code Health view."
                .to_owned(),
        }
    }

    /// The statement a repository whose history is all bulk edits requires.
    ///
    /// "No coupling found" and "this history is all bulk edits, so we cannot tell" are different
    /// claims, and only one of them is about the repository's code.
    #[must_use]
    pub fn all_bursts_bulk(ignored: u32) -> Note {
        Note {
            subject: "co-change".to_owned(),
            derived_from: format!(
                "no usable burst in the window: all {ignored} of them touched too many files at \
                 once"
            ),
            blind_spot: "with no usable burst there is no signal, so this is \"cannot tell\" \
                         rather than \"these files are independent\"."
                .to_owned(),
        }
    }

    /// The statement the declared-dependency list requires.
    #[must_use]
    pub fn declared_dependencies() -> Note {
        note(
            "declared dependencies",
            "the dependency tables of the manifests in the snapshot tree, read verbatim",
            "declared names and declared versions only: no transitive resolution, no registry \
             or network lookup, and no vulnerability data. A `-r` or `include` line is recorded \
             and not followed.",
        )
    }

    /// The statement a truncated pair set requires.
    ///
    /// Reaching the ceiling makes the fan-out dimension absent for **every** row rather than
    /// short for some: a count from a truncated pair set is wrong for an unknown subset of
    /// files, and a wrong number is worse than a missing one.
    #[must_use]
    pub fn fanout_truncated() -> Note {
        Note {
            subject: "co-change".to_owned(),
            derived_from: "more co-change pairs than one request examines".to_owned(),
            blind_spot: "the fan-out counts would be a lower bound for an unknown subset of \
                         files, so the dimension is absent for every row rather than short for \
                         some."
                .to_owned(),
        }
    }

    /// The statement a repository with an under-covered language requires.
    #[must_use]
    pub fn language_under_covered() -> Note {
        Note {
            subject: "import coverage".to_owned(),
            derived_from: "the share of each language's files that have an import-scan row"
                .to_owned(),
            blind_spot: "a repository whose language is mostly unscanned will show most of its \
                         files as candidates. That is ignorance, not a finding."
                .to_owned(),
        }
    }

    /// The statement a capped history walk requires.
    #[must_use]
    pub fn history_capped(examined: u32) -> Note {
        Note {
            subject: "churn".to_owned(),
            derived_from: format!("the {examined} most recent commits on the first-parent chain"),
            blind_spot: "the walk reached its commit cap, so every history number is an exact \
                         count over the commits examined and a lower bound on the window."
                .to_owned(),
        }
    }

    /// The statement a walk that stopped on the slack boundary requires.
    #[must_use]
    pub fn history_stopped_early(oldest: Option<i64>) -> Note {
        let derived_from = match oldest {
            Some(at) => format!("commits back to author time {at}"),
            None => "no commit inside the window".to_owned(),
        };
        Note {
            subject: "churn".to_owned(),
            derived_from,
            blind_spot: "the walk stopped before the end of the window, so history older than \
                         the oldest commit shown may be missing."
                .to_owned(),
        }
    }

    /// The statement an unusable history requires.
    #[must_use]
    pub fn history_unmeasured(reason: &str) -> Note {
        Note {
            subject: "churn".to_owned(),
            derived_from: "git commit metadata, which could not be read".to_owned(),
            blind_spot: format!(
                "{reason}. The history dimensions are absent rather than zero, and the Engram \
                 burst count is shown as its own signal."
            ),
        }
    }
}

/// Fixtures the three composers' tests share.
///
/// Here rather than in each file because the pure assembly functions all take a [`Base`], and
/// three hand-rolled copies of one would eventually disagree about what a scanned path is.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::{Base, TreeSource};
    use engram_core::{Micros, SnapshotId};
    use engram_rpc::Note;
    use engram_store::ScanRow;
    use engram_store::queries::SnapshotRef;
    use std::collections::BTreeMap;

    /// Whether a note with this subject is on a response.
    pub(crate) fn has_note(notes: &[Note], subject: &str) -> bool {
        notes.iter().any(|n| n.subject == subject)
    }

    /// A current scan row: this path was looked at, by this scanner.
    pub(crate) fn scan_row() -> ScanRow {
        ScanRow {
            lang: "rust".to_owned(),
            scanner: engram_graph::SCANNER_VERSION,
            scanned_at: Micros(1),
            derived_seq: 1,
        }
    }

    pub(crate) fn tree_of(paths: &[&str]) -> TreeSource {
        TreeSource {
            snapshot: SnapshotRef {
                id: SnapshotId::new(),
                tree_sha: "00000000000000000000000000000000000000aa".to_owned(),
                commit_sha: "00000000000000000000000000000000000000bb".to_owned(),
                created_at: Micros(7),
                file_count: u32::try_from(paths.len()).unwrap_or(u32::MAX),
            },
            entries: paths
                .iter()
                .map(|p| {
                    (
                        (*p).to_owned(),
                        gix::ObjectId::empty_blob(gix::hash::Kind::Sha1),
                    )
                })
                .collect(),
            paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        }
    }

    pub(crate) fn base_with(
        paths: &[&str],
        scanned: &[(&str, ScanRow)],
        scan_stale_files: u32,
        scan_in_progress: bool,
    ) -> Base {
        let tree = tree_of(paths);
        let scanned: BTreeMap<String, ScanRow> = scanned
            .iter()
            .map(|(p, row)| ((*p).to_owned(), row.clone()))
            .collect();
        let coverage = super::coverage_of(&tree, &scanned, scan_stale_files, scan_in_progress);
        Base {
            tree,
            coverage,
            scanned,
        }
    }

    pub(crate) fn edge(from: &str, to: &str) -> engram_store::ImportEdge {
        engram_store::ImportEdge {
            from: from.to_owned(),
            to: to.to_owned(),
            lang: "rust".to_owned(),
            how: "relative".to_owned(),
            confidence: 90,
            symbols: vec!["Thing".to_owned()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engram_core::{Micros, RepoId, SnapshotId};
    use engram_store::Store;
    use engram_watch::policy::{Policy, PolicyConfig};
    use std::path::PathBuf;

    /// Every source file under `views/`, for the invariant greps below.
    ///
    /// Listed rather than walked: `include_str!` is what makes the check run at build time
    /// against the real text, and a file added to this module tree has to be added here, which
    /// the next test asserts.
    const VIEW_SOURCES: [(&str, &str); 7] = [
        ("mod.rs", include_str!("mod.rs")),
        ("ledger.rs", include_str!("ledger.rs")),
        ("derive.rs", include_str!("derive.rs")),
        ("wire.rs", include_str!("wire.rs")),
        ("architecture.rs", include_str!("architecture.rs")),
        ("health.rs", include_str!("health.rs")),
        ("graph.rs", include_str!("graph.rs")),
    ];

    /// The body of each function in a source file, as text.
    ///
    /// Crude on purpose: a chunk per function start is enough to ask "do these two calls appear
    /// together", and a real parser here would be a dependency.
    fn function_bodies(source: &str) -> Vec<String> {
        let mut out = vec![String::new()];
        for line in source.lines() {
            let t = line.trim_start();
            if t.starts_with("fn ")
                || t.starts_with("pub fn ")
                || t.starts_with("pub(crate) fn ")
                || t.starts_with("const fn ")
                || t.starts_with("pub const fn ")
            {
                out.push(String::new());
            }
            let last = out.last_mut().expect("at least one chunk");
            last.push_str(line);
            last.push('\n');
        }
        out
    }

    /// Lines that are not comments, which is where a forbidden call would actually be.
    fn code_lines(source: &str) -> impl Iterator<Item = (usize, &str)> {
        source
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim_start().starts_with("//"))
    }

    /// The half of a file that serves requests.
    ///
    /// The greps below are about what the views **compute**. A fixture that tests them has to be
    /// able to insert a row and spell a sentinel, so including the test module would make the
    /// invariant unenforceable rather than stronger.
    fn production(source: &str) -> &str {
        source.split_once("#[cfg(test)]").map_or(source, |(p, _)| p)
    }

    #[test]
    fn every_file_under_views_is_covered_by_the_invariant_greps() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views");
        let mut found: Vec<String> = std::fs::read_dir(&dir)
            .expect("views directory")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".rs"))
            .collect();
        found.sort();
        let mut listed: Vec<String> = VIEW_SOURCES.iter().map(|(n, _)| (*n).to_owned()).collect();
        listed.sort();
        assert_eq!(
            found, listed,
            "a file was added under views/ without being added to VIEW_SOURCES, so the \
             invariant greps below would not see it"
        );
    }

    #[test]
    fn the_watchers_in_memory_tree_is_never_read_under_views() {
        // Two sources exist for "which tree", they disagree, and `tree_source` is the chosen
        // one. This grep is the whole enforcement: with one resolver there is no second keying
        // site to get wrong.
        let forbidden = concat!("last_tree", "(");
        for (name, text) in VIEW_SOURCES {
            for (i, line) in code_lines(production(text)) {
                assert!(
                    !line.contains(forbidden),
                    "{name}:{} reads the watcher's in-memory tree; views resolve the tree \
                     through views::tree_source",
                    i + 1
                );
            }
        }
    }

    #[test]
    fn no_number_under_views_is_defaulted_to_zero() {
        // The three spellings of the same defect. The allowed form is `publishable(...)`, which
        // makes an absence carry a reason instead of becoming a number nobody measured.
        let spellings = [
            concat!("unwrap_or", "(0)"),
            concat!("unwrap_or", "(0.0)"),
            concat!("unwrap_or_default", "()"),
        ];
        for (name, text) in VIEW_SOURCES {
            for (i, line) in code_lines(production(text)) {
                for spelling in spellings {
                    assert!(
                        !line.contains(spelling),
                        "{name}:{} defaults a number with `{spelling}`. Use \
                         `views::ledger::publishable`: a number is measured or it is absent \
                         with a reason, never zero-filled.",
                        i + 1
                    );
                }
            }
        }
    }

    #[test]
    fn no_sql_lives_under_views() {
        // One place knows the schema's shape, and it is not this one. Scoped to this module
        // tree deliberately: the daemon has pre-existing inline SQL elsewhere that moving is a
        // task of its own, and a claim this test cannot back would be worse than a narrow one.
        let statements = [
            concat!("SELECT", " "),
            concat!("INSERT", " INTO"),
            concat!("UPDATE", " "),
            concat!("DELETE", " FROM"),
            concat!("conn.prepare", "("),
        ];
        for (name, text) in VIEW_SOURCES {
            for (i, line) in code_lines(production(text)) {
                for statement in statements {
                    assert!(
                        !line.contains(statement),
                        "{name}:{} contains SQL; it belongs in engram-store",
                        i + 1
                    );
                }
            }
        }
    }

    #[test]
    fn the_ranked_burst_query_is_never_used_as_a_per_path_lookup() {
        // `burst_churn(…, limit)` is a ranking. A path missing from a ranking is not an
        // unmeasured path, and treating it as one is how a measured zero becomes a `None`.
        // The health view uses `burst_churn_for(…, paths)` instead.
        let ranked = concat!("burst_churn", "(");
        let health = VIEW_SOURCES
            .iter()
            .find(|(n, _)| *n == "health.rs")
            .expect("health.rs is listed")
            .1;
        for (i, line) in code_lines(production(health)) {
            assert!(
                !line.contains(ranked),
                "health.rs:{} uses the ranked burst query; a page of rows needs \
                 burst_churn_for(…, paths)",
                i + 1
            );
        }
    }

    #[test]
    fn no_function_under_views_rebuilds_the_blast_radius() {
        // Joining co-change output with import-graph output *is* the blast radius, and it
        // already exists as `Call::BlastRadius`. A second implementation would be a second set
        // of numbers for one question, so the health view's blast tab reuses that call and this
        // grep is what stops the alternative being written.
        let cochange = [concat!("cochange", "::"), concat!("pairs", "(")];
        let imports = [
            concat!("imports::all_", "edges"),
            concat!("dependents", "("),
        ];
        for (name, text) in VIEW_SOURCES {
            for body in function_bodies(production(text)) {
                let code: String = code_lines(&body).map(|(_, l)| format!("{l}\n")).collect();
                let has_cochange = cochange.iter().any(|t| code.contains(t));
                let has_imports = imports.iter().any(|t| code.contains(t));
                assert!(
                    !(has_cochange && has_imports),
                    "{name}: one function joins co-change with the import graph. That is the \
                     blast radius, and it is already Call::BlastRadius."
                );
            }
        }
    }

    fn engine_and_repo() -> (std::sync::Arc<Engine>, std::sync::Arc<Watched>) {
        let store = Store::open_in_memory().unwrap();
        let repo = RepoId::new();
        store
            .conn()
            .execute(
                "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                                  needs_full_scan, created_at, updated_at)
                 VALUES (?1, '/w', '/w/.git', '/w/.git', '{}', 'p', 0, 0, 0)",
                rusqlite::params![repo],
            )
            .unwrap();
        let engine = Engine::new(store);
        let policy = Policy::new(
            PolicyConfig::default(),
            std::path::Path::new("/w"),
            std::path::Path::new("/w/.git"),
            std::collections::HashSet::new(),
        );
        let watched = std::sync::Arc::new(Watched::new(
            repo,
            PathBuf::from("/w"),
            PathBuf::from("/w/.git"),
            policy,
        ));
        (engine, watched)
    }

    #[test]
    fn a_repository_with_no_snapshot_is_refused_and_told_what_to_do() {
        let (engine, w) = engine_and_repo();
        let err = tree_source(&engine, &w).unwrap_err();
        assert_eq!(err.kind, engram_rpc::ErrorKind::Refused);
        assert!(
            err.message.contains("engram checkpoint"),
            "the refusal names the next action: {}",
            err.message
        );
    }

    #[test]
    fn the_newest_snapshot_is_the_one_the_views_describe() {
        // The resolver reads durable state, so this is the row a restarted daemon would pick
        // too. The tree itself cannot be listed without a git repository, so the assertion is
        // on which row was chosen — which is the part that could be wrong.
        let (engine, w) = engine_and_repo();
        let put = |tree: &str, at: i64| {
            let id = SnapshotId::new();
            engine
                .with_store(|s| {
                    s.conn()
                        .execute(
                            "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name,
                                                  kind, fidelity, file_count, created_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, 'burst', 'full', 1, ?6)",
                            rusqlite::params![
                                id,
                                w.repo_id,
                                format!("c-{tree}"),
                                tree,
                                format!("refs/engram/snapshot/{id}"),
                                at
                            ],
                        )
                        .unwrap();
                    Ok(())
                })
                .unwrap();
            id
        };
        put("00000000000000000000000000000000000000aa", 100);
        let newest = put("00000000000000000000000000000000000000bb", 200);

        let chosen = engine
            .with_store(|s| {
                engram_store::queries::latest_snapshot(s.conn(), w.repo_id).map_err(internal)
            })
            .unwrap()
            .unwrap();
        assert_eq!(chosen.id, newest);

        // And the resolver gets past the row to the tree listing, which is where a repository
        // that is not on disk stops it — an internal error, not a refusal, because the row says
        // a tree exists.
        let err = tree_source(&engine, &w).unwrap_err();
        assert_eq!(err.kind, engram_rpc::ErrorKind::Internal);
    }

    fn fake_tree(paths: &[&str]) -> TreeSource {
        TreeSource {
            snapshot: SnapshotRef {
                id: SnapshotId::new(),
                tree_sha: "deadbeef".into(),
                commit_sha: "cafe".into(),
                created_at: Micros(7),
                file_count: u32::try_from(paths.len()).unwrap_or(0),
            },
            entries: vec![],
            paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        }
    }

    fn scan_row(lang: &str) -> ScanRow {
        ScanRow {
            lang: lang.to_owned(),
            scanner: engram_graph::SCANNER_VERSION,
            scanned_at: Micros(1),
            derived_seq: 1,
        }
    }

    #[test]
    fn coverage_counts_only_scan_rows_for_paths_in_this_tree() {
        let tree = fake_tree(&["src/a.rs", "src/b.rs", "Thing.java"]);
        let mut scanned = BTreeMap::new();
        scanned.insert("src/a.rs".to_owned(), scan_row("rust"));
        // A row for a path that has left the tree is not coverage of this tree.
        scanned.insert("src/gone.rs".to_owned(), scan_row("rust"));

        let got = coverage_of(&tree, &scanned, 0, false);
        assert_eq!(got.files_in_tree, 3);
        assert_eq!(got.files_scanned, 1);
        assert_eq!(
            got.scan_unscanned_files, 1,
            "src/b.rs is a scanned language with no row"
        );
        assert_eq!(got.unscanned_extensions.len(), 1);
        assert_eq!(got.unscanned_extensions[0].ext, "java");
        assert_eq!(got.unscanned_extensions[0].files, 1);
        assert_eq!(
            got.unscanned_extensions[0].scanned, 0,
            "an extension with no scanner cannot have scanned files"
        );
    }

    #[test]
    fn the_three_scan_fields_are_read_as_one_condition() {
        let tree = fake_tree(&["src/a.rs"]);
        let mut scanned = BTreeMap::new();
        scanned.insert("src/a.rs".to_owned(), scan_row("rust"));

        let complete = coverage_of(&tree, &scanned, 0, false);
        assert!(!complete.import_graph_incomplete());

        for (stale, running) in [(0, true), (3, false)] {
            let partial = coverage_of(&tree, &scanned, stale, running);
            assert!(
                partial.import_graph_incomplete(),
                "stale={stale} running={running} must read as incomplete"
            );
        }

        let missing = coverage_of(&fake_tree(&["src/a.rs", "src/b.rs"]), &scanned, 0, false);
        assert_eq!(missing.scan_unscanned_files, 1);
        assert!(
            missing.import_graph_incomplete(),
            "a scanned-language file with no row at all is work a staleness count cannot see"
        );
    }

    #[test]
    fn every_honesty_statement_names_a_subject_and_a_blind_spot() {
        let all = [
            notes::co_change(),
            notes::import_edges(),
            notes::import_symbols(),
            notes::symbol_index(),
            notes::dead_code_candidates(),
            notes::ownership(),
            notes::fix_history(),
            notes::churn(),
            notes::composite_score(),
            notes::trend(),
            notes::import_coverage(),
            notes::community_grouping(),
            notes::import_graph_incomplete(3, true),
            notes::derivation_budget(2, 5, 2),
            notes::uniform_dimension("churn"),
            notes::edges_truncated(20_000),
            notes::grouping_approximate(20),
            notes::map_annotations(),
            notes::history_capped(2_000),
            notes::history_stopped_early(Some(1)),
            notes::history_unmeasured("no commits on HEAD"),
        ];
        for n in &all {
            assert!(!n.subject.is_empty(), "a statement without a subject");
            assert!(
                !n.derived_from.is_empty(),
                "{}: nothing derived it",
                n.subject
            );
            assert!(
                !n.blind_spot.is_empty(),
                "{}: nothing it cannot see",
                n.subject
            );
        }
        assert!(tests_support::has_note(&all, "co-change"));
        assert!(!tests_support::has_note(&all, "coverage percentage"));
        assert!(
            notes::symbol_index()
                .blind_spot
                .contains("not a call graph"),
            "the symbol index carries the statement verbatim"
        );
    }

    #[test]
    fn the_incomplete_graph_statement_counts_both_kinds_of_missing_work() {
        let tree = fake_tree(&["src/a.rs", "src/b.rs"]);
        let mut scanned = BTreeMap::new();
        scanned.insert("src/a.rs".to_owned(), scan_row("rust"));
        let coverage = coverage_of(&tree, &scanned, 3, false);
        assert_eq!(coverage.scan_stale_files, 3);
        assert_eq!(coverage.scan_unscanned_files, 1);

        let n = notes::import_graph_incomplete(
            coverage.scan_stale_files + coverage.scan_unscanned_files,
            coverage.scan_in_progress,
        );
        assert!(n.derived_from.contains('4'), "{}", n.derived_from);
    }
}
