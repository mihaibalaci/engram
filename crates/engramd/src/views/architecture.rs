//! The Architecture view: map, coupling, declared dependencies, symbols.
//!
//! Four endpoints over one tree. Each is a gathering function that reads the store and the
//! snapshot tree, plus a pure assembly function that builds the response — which is where every
//! honesty rule lives, so that it can be tested without a daemon.

use std::collections::{BTreeMap, BTreeSet};

use engram_core::Micros;
use engram_graph::manifests::DepKind;
use engram_graph::symbols::Kind;
use engram_rpc::{
    AggregateEdge, ArchMapResult, CommunityInfo, CouplingResult, DependencyRow, DepsResult,
    Detection, ManifestFailure, MapEdge, MapNode, SymbolsResult, ViewCoverage,
};
use engram_store::cochange::PairOptions;

use super::derive::{self, Budget, SYMBOL_FILES_PER_REQUEST, WorktreeBlobs};
use super::ledger::Derivation;
use super::{Base, notes, wire};
use crate::engine::{Engine, RpcResult, internal, not_found, refused};
use crate::repo::Watched;

/// What the map leads with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapScope {
    /// Files and the edges among them, with the communities alongside.
    Files,
    /// Communities and the aggregate edges among them, with no per-file rows.
    Communities,
}

/// `GET /api/arch/map`.
pub fn map(engine: &Engine, w: &Watched, scope: MapScope, limit: u32) -> RpcResult<ArchMapResult> {
    let base = super::base(engine, w)?;
    let (edges, dependents) = engine.with_store(|s| {
        let edges =
            engram_store::imports::all_edges(s.conn(), w.repo_id, limit).map_err(internal)?;
        let dependents =
            engram_store::imports::dependents(s.conn(), w.repo_id).map_err(internal)?;
        Ok((edges, dependents))
    })?;
    Ok(map_from(&base, &edges, &dependents, scope, limit))
}

/// Build the map. Pure.
///
/// Three counts explain any difference between this edge set and the raw table: `limit_applied`
/// and `edges_truncated` account for the ceiling, `edges_dropped_stale` for the defensive
/// tree-membership drop, and `coverage.scan_stale_files` for edges not yet re-derived. They are
/// on the response rather than in a log because the reconciliation is the reader's to do.
#[must_use]
pub fn map_from(
    base: &Base,
    edges: &[engram_store::ImportEdge],
    dependents: &BTreeMap<String, u32>,
    scope: MapScope,
    limit: u32,
) -> ArchMapResult {
    let truncated = u32::try_from(edges.len()).unwrap_or(u32::MAX) >= limit;

    // An edge whose endpoint is not in the tree has no node to attach to: a file deleted by a
    // burst keeps its edges until the next scan prunes them. Dropped and counted, never a
    // silent extra dependency.
    let mut dropped = 0u32;
    let mut kept: Vec<&engram_store::ImportEdge> = Vec::with_capacity(edges.len());
    for e in edges {
        if base.tree.paths.contains(&e.from) && base.tree.paths.contains(&e.to) {
            kept.push(e);
        } else {
            dropped += 1;
        }
    }

    let pairs: Vec<(String, String)> = kept
        .iter()
        .map(|e| (e.from.clone(), e.to.clone()))
        .collect();
    let communities = engram_graph::detect(&pairs);

    // The node set is the edge set's endpoints. When there are none — an unscanned language, or
    // a scan that has not run — the scanned-language files of the tree stand in, so a
    // single-file repository still shows its file rather than an empty picture.
    let mut node_paths: BTreeSet<&str> = BTreeSet::new();
    for e in &kept {
        node_paths.insert(&e.from);
        node_paths.insert(&e.to);
    }
    if node_paths.is_empty() {
        for path in &base.tree.paths {
            if engram_graph::Lang::of(path).is_some()
                && u32::try_from(node_paths.len()).unwrap_or(u32::MAX) < limit
            {
                node_paths.insert(path);
            }
        }
    }

    let mut in_degree: BTreeMap<&str, u32> = BTreeMap::new();
    let mut out_degree: BTreeMap<&str, u32> = BTreeMap::new();
    for e in &kept {
        *out_degree.entry(&e.from).or_default() += 1;
        *in_degree.entry(&e.to).or_default() += 1;
    }

    let nodes: Vec<MapNode> = node_paths
        .iter()
        .map(|path| {
            let scanned = base.scanned.contains_key(*path);
            MapNode {
                path: (*path).to_owned(),
                community: communities.id_of(path),
                // A scanned file with no inbound edge measures zero; an unscanned one was never
                // looked at, and those are different answers.
                dependents: inbound_edges(dependents, path, scanned),
                // Outbound edges are repository-wide only while the edge set is whole: a
                // truncated set cuts the tail, so the count would be a lower bound for an
                // unknown subset of files.
                dependencies: if truncated {
                    None
                } else {
                    counted_for(&out_degree, path, scanned)
                },
                in_degree: counted(&in_degree, path),
                out_degree: counted(&out_degree, path),
                // Absent, with the reason in the `map annotations` note: this endpoint walks no
                // history and reads no file content, and both numbers come from Code Health.
                churn_commits: None,
                dead_candidate_tier: None,
            }
        })
        .collect();

    let community_rows = community_rows(&communities, &kept);
    let community_edges = aggregate_edges(&communities, &kept);

    let (nodes, edge_rows) = match scope {
        MapScope::Files => (nodes, kept.iter().map(|e| map_edge(e)).collect()),
        MapScope::Communities => (Vec::new(), Vec::new()),
    };

    let mut notes = vec![
        notes::import_edges(),
        notes::import_symbols(),
        notes::community_grouping(),
        notes::map_annotations(),
    ];
    if base.coverage.import_graph_incomplete() {
        notes.push(notes::import_graph_incomplete(
            base.coverage.scan_stale_files + base.coverage.scan_unscanned_files,
            base.coverage.scan_in_progress,
        ));
    }
    if truncated {
        notes.push(notes::edges_truncated(limit));
    }
    if !communities.converged {
        notes.push(notes::grouping_approximate(communities.iterations));
    }

    ArchMapResult {
        scope: match scope {
            MapScope::Files => "files",
            MapScope::Communities => "communities",
        }
        .to_owned(),
        nodes,
        edges: edge_rows,
        communities: community_rows,
        community_edges,
        detection: Detection {
            algorithm: "label_propagation".to_owned(),
            iterations: communities.iterations,
            converged: communities.converged,
        },
        limit_applied: limit,
        edges_truncated: truncated,
        edges_dropped_stale: dropped,
        notes,
        coverage: base.coverage.clone(),
    }
}

/// A count over a map this module filled itself.
///
/// A missing key is zero **by construction** — no edge in the returned set touched this path —
/// so it is a count rather than a missing measurement, which is why it is not an `Option`.
fn counted(counts: &BTreeMap<&str, u32>, path: &str) -> u32 {
    match counts.get(path) {
        Some(n) => *n,
        None => 0,
    }
}

/// The same count, but absent for a file that was never scanned.
fn counted_for(counts: &BTreeMap<&str, u32>, path: &str, scanned: bool) -> Option<u32> {
    if scanned {
        Some(counted(counts, path))
    } else {
        None
    }
}

/// Repository-wide inbound edges for one path.
///
/// The store's map omits a path with no inbound edges. For a **scanned** path that absence is a
/// measured zero: it was looked at and nothing imports it. For an unscanned path there is no
/// measurement at all, and the two must not collapse into the same number.
fn inbound_edges(counts: &BTreeMap<String, u32>, path: &str, scanned: bool) -> Option<u32> {
    match (scanned, counts.get(path)) {
        (false, _) => None,
        (true, Some(n)) => Some(*n),
        (true, None) => Some(0),
    }
}

fn map_edge(e: &engram_store::ImportEdge) -> MapEdge {
    MapEdge {
        from: e.from.clone(),
        to: e.to.clone(),
        lang: e.lang.clone(),
        how: e.how.clone(),
        confidence: e.confidence,
        symbols: e.symbols.clone(),
        // Empty is "could not tell" — a glob or namespace import — and the flag is what keeps
        // the view from rendering it as "no symbols used".
        symbols_known: !e.symbols.is_empty(),
    }
}

/// One row per detected community, with the edges inside and across it.
fn community_rows(
    communities: &engram_graph::Communities,
    edges: &[&engram_store::ImportEdge],
) -> Vec<CommunityInfo> {
    let mut internal: BTreeMap<u32, u32> = BTreeMap::new();
    let mut external: BTreeMap<u32, u32> = BTreeMap::new();
    for e in edges {
        match (communities.id_of(&e.from), communities.id_of(&e.to)) {
            (Some(a), Some(b)) if a == b => *internal.entry(a).or_default() += 1,
            (Some(a), Some(b)) => {
                *external.entry(a).or_default() += 1;
                *external.entry(b).or_default() += 1;
            }
            _ => {}
        }
    }

    communities
        .members
        .iter()
        .enumerate()
        .map(|(id, members)| {
            let paths: Vec<&str> = members
                .iter()
                .filter_map(|i| communities.nodes.get(*i).map(String::as_str))
                .collect();
            let id = u32::try_from(id).unwrap_or(u32::MAX);
            CommunityInfo {
                id,
                size: u32::try_from(members.len()).unwrap_or(u32::MAX),
                label: label_for(&paths),
                internal_edges: match internal.get(&id) {
                    Some(n) => *n,
                    None => 0,
                },
                external_edges: match external.get(&id) {
                    Some(n) => *n,
                    None => 0,
                },
            }
        })
        .collect()
}

/// A community's label: the directory prefix its members share, or its smallest member path.
///
/// A directory name is what a reader recognises. Falling back to a path rather than to
/// "community 3" keeps the label a fact about the repository.
fn label_for(paths: &[&str]) -> String {
    let Some(first) = paths.first() else {
        return String::new();
    };
    let mut prefix: Vec<&str> = first.split('/').collect();
    prefix.pop();
    for path in paths.iter().skip(1) {
        let mut parts: Vec<&str> = path.split('/').collect();
        parts.pop();
        let shared = prefix
            .iter()
            .zip(parts.iter())
            .take_while(|(a, b)| a == b)
            .count();
        prefix.truncate(shared);
    }
    if prefix.is_empty() {
        (*first).to_owned()
    } else {
        prefix.join("/")
    }
}

/// Edges between communities, as unordered pairs with the file-edge count they stand for.
fn aggregate_edges(
    communities: &engram_graph::Communities,
    edges: &[&engram_store::ImportEdge],
) -> Vec<AggregateEdge> {
    let mut weights: BTreeMap<(u32, u32), u32> = BTreeMap::new();
    for e in edges {
        if let (Some(a), Some(b)) = (communities.id_of(&e.from), communities.id_of(&e.to))
            && a != b
        {
            let key = if a < b { (a, b) } else { (b, a) };
            *weights.entry(key).or_default() += 1;
        }
    }
    weights
        .into_iter()
        .map(|((a, b), weight)| AggregateEdge { a, b, weight })
        .collect()
}

/// `GET /api/arch/coupling`.
///
/// The **only** consumer of the import-edge filter in the product: this tab's entire value is
/// coupling the import graph cannot explain. The health view's fan-out dimension measures how
/// widely a file co-changes and uses the unfiltered signal, which is a different question.
pub fn coupling(engine: &Engine, w: &Watched, limit: u32) -> RpcResult<CouplingResult> {
    let base = super::base(engine, w)?;
    let opts = filtered_pair_options(limit);
    let set = engine.with_store(|s| {
        engram_store::cochange::pairs(s.conn(), w.repo_id, opts).map_err(internal)
    })?;
    Ok(coupling_from(&base.coverage, &set, limit))
}

/// The Coupling tab's options, with every value stated.
fn filtered_pair_options(limit: u32) -> PairOptions {
    let defaults = PairOptions::default();
    PairOptions {
        limit,
        // The window has to be a time, or the self-join spans all of history while the response
        // claims 90 days.
        since: Some(window_start(defaults.window_days)),
        exclude_import_edges: true,
        ..defaults
    }
}

/// The oldest moment a window includes.
pub(super) fn window_start(window_days: u32) -> Micros {
    let days = i64::from(window_days);
    Micros::now().saturating_sub(Micros(
        days.saturating_mul(86_400).saturating_mul(1_000_000),
    ))
}

/// Build the coupling answer. Pure.
#[must_use]
pub fn coupling_from(
    coverage: &ViewCoverage,
    set: &engram_store::cochange::PairSet,
    limit: u32,
) -> CouplingResult {
    let mut notes = vec![notes::co_change(), notes::import_edges()];
    if set.bursts_considered == 0 && set.bursts_ignored_as_bulk > 0 {
        notes.push(notes::all_bursts_bulk(set.bursts_ignored_as_bulk));
    }
    CouplingResult {
        pairs: set.pairs.iter().map(wire::coupling_pair).collect(),
        bursts_considered: set.bursts_considered,
        bursts_ignored_as_bulk: set.bursts_ignored_as_bulk,
        bursts_outside_window: set.bursts_outside_window,
        window_days: set.window_days,
        pairs_before_import_filter: set.pairs_before_import_filter,
        limit_applied: limit,
        truncated: set.truncated,
        notes,
        coverage: coverage.clone(),
    }
}

/// What `arch/deps` was asked for.
#[derive(Debug, Clone, Default)]
pub struct DepsParams {
    pub kind: Option<DepKind>,
    pub manifest: Option<String>,
}

/// `GET /api/arch/deps`.
///
/// Manifests are read from the **snapshot tree**, never from disk: the tree has the capture
/// policy applied and cannot change under the request.
pub fn deps(engine: &Engine, w: &Watched, params: &DepsParams) -> RpcResult<DepsResult> {
    let base = super::base(engine, w)?;
    let worktree = w.open_worktree()?;
    let blobs = WorktreeBlobs(&worktree);

    let wanted = engram_graph::manifests::manifest_paths(&base.tree.paths);
    if let Some(named) = &params.manifest
        && !wanted.iter().any(|(p, _)| p == named)
    {
        // Checked here rather than in the Engine because the answer is a property of the tree,
        // which only this layer has resolved.
        return Err(not_found(format!(
            "no manifest {named} in the most recent snapshot tree"
        )));
    }

    let oids: BTreeMap<&str, gix::ObjectId> = base
        .tree
        .entries
        .iter()
        .map(|(p, oid)| (p.as_str(), *oid))
        .collect();

    let (texts, unreadable) = derive::read_manifests(&blobs, &wanted, &oids);
    let facts = engram_graph::tree_facts(&texts, &base.tree.paths);
    Ok(deps_from(&base.coverage, &facts, &unreadable, params))
}

/// Build the dependency answer. Pure.
#[must_use]
pub fn deps_from(
    coverage: &ViewCoverage,
    facts: &engram_graph::TreeFacts,
    unreadable: &[ManifestFailure],
    params: &DepsParams,
) -> DepsResult {
    let mut dependencies: Vec<DependencyRow> = Vec::new();
    let mut references: Vec<String> = Vec::new();
    for (manifest, parsed) in &facts.manifests {
        if params.manifest.as_ref().is_some_and(|m| m != manifest) {
            continue;
        }
        for dep in &parsed.dependencies {
            if params.kind.is_some_and(|k| k != dep.kind) {
                continue;
            }
            dependencies.push(wire::dependency(dep));
        }
        references.extend(parsed.references.iter().cloned());
    }

    let mut failures: Vec<ManifestFailure> =
        facts.failures.iter().map(wire::manifest_failure).collect();
    failures.extend(unreadable.iter().cloned());

    let manifests_read = u32::try_from(facts.manifests.len()).unwrap_or(u32::MAX);
    DepsResult {
        dependencies,
        manifests_read,
        // A manifest that could not be read and one that could not be parsed are both manifests
        // this answer does not include, and both are named in `failures`.
        manifests_failed: u32::try_from(failures.len()).unwrap_or(u32::MAX),
        failures,
        references_not_followed: references,
        notes: vec![notes::declared_dependencies(), notes::import_coverage()],
        coverage: coverage.clone(),
    }
}

/// What `arch/symbols` was asked for.
#[derive(Debug, Clone, Default)]
pub struct SymbolParams {
    pub kind: Option<Kind>,
    /// Substring of a path, matched literally — never as a glob or a regular expression.
    pub file: Option<String>,
    /// Exact symbol name.
    pub symbol: Option<String>,
    pub limit: u32,
    /// The last row emitted, as `(file, name)`.
    pub cursor: Option<(String, String)>,
}

/// `GET /api/arch/symbols`.
pub fn symbols(engine: &Engine, w: &Watched, params: &SymbolParams) -> RpcResult<SymbolsResult> {
    let base = super::base(engine, w)?;

    let scanned_files: Vec<(String, gix::ObjectId)> = base
        .tree
        .entries
        .iter()
        .filter(|(p, _)| engram_graph::Lang::of(p).is_some())
        .cloned()
        .collect();

    // A question whose honest answer needs more content than any budget allows is refused, with
    // the parameters this endpoint actually has named. Serving a first page that silently
    // represents 1 000 of 20 000 files would be worse than refusing.
    let total = u32::try_from(scanned_files.len()).unwrap_or(u32::MAX);
    if params.file.is_none() && params.symbol.is_none() && total > SYMBOL_FILES_PER_REQUEST {
        return Err(refused(format!(
            "this tree has {total} files in scanned languages, which is more than one request \
             reads ({SYMBOL_FILES_PER_REQUEST}); narrow it with `file` or `symbol`"
        )));
    }

    // The `file` filter and the cursor **narrow** the scope; the budget **bounds** it, and the
    // budget is the thing that reports what it refused. Taking `SYMBOL_FILES_PER_REQUEST` here
    // instead would hide the rest from the ledger: `read_texts` sets `files_needed` from the
    // slice it is given, so a filter matching 1 101 files published "1 000 of 1 000, complete"
    // and `next_cursor: null` — a first page with no second, which is the same lie to the
    // caller that the unnarrowed refusal above exists to prevent. `graph --level symbol` hands
    // its whole scope to the budget already; these two surfaces agree now.
    let scope: Vec<(String, gix::ObjectId)> = scanned_files
        .into_iter()
        .filter(|(p, _)| params.file.as_ref().is_none_or(|f| p.contains(f.as_str())))
        .filter(|(p, _)| {
            params
                .cursor
                .as_ref()
                .is_none_or(|(file, _)| p.as_str() >= file.as_str())
        })
        .collect();

    let worktree = w.open_worktree()?;
    let (declarations, ledger) =
        derive::derive_symbols(&scope, Budget::symbols(), &WorktreeBlobs(&worktree));

    // Every edge into the page, siblings on the page included: a file on this page importing a
    // symbol from another file on it is an importer. The blast-radius query (`importers_of`)
    // leaves those out, which is right for a restore and wrong here.
    let targets: Vec<String> = declarations.keys().cloned().collect();
    let importers = engine.with_store(|s| {
        engram_store::imports::edges_into(
            s.conn(),
            w.repo_id,
            &targets,
            engram_store::EDGES_INTO_LIMIT,
        )
        .map_err(internal)
    })?;

    Ok(symbols_from(
        &base.coverage,
        &declarations,
        &importers,
        engram_store::EDGES_INTO_LIMIT,
        &ledger,
        params,
    ))
}

/// Build the symbol answer. Pure.
///
/// The reverse lookup keeps two different absences apart. `imported_by` empty with
/// `importers_unknown: false` is "no importer names this symbol"; empty with `true` is "could
/// not tell", because at least one importer of the file brought in names Engram could not read.
///
/// `importers` is ordered by `(to, from)`, so when the lookup was cut at `lookup_limit` every
/// file strictly before the last edge's `to` is complete, and that file and every later one is
/// marked `importers_truncated` (and `importers_unknown`, since "nobody" is no longer known).
#[must_use]
pub fn symbols_from(
    coverage: &ViewCoverage,
    declarations: &BTreeMap<String, Vec<engram_graph::Declaration>>,
    importers: &engram_store::EdgesInto,
    lookup_limit: u32,
    ledger: &Derivation,
    params: &SymbolParams,
) -> SymbolsResult {
    // The first file whose importer list the cut may have shortened. `Some("")` when the cut
    // returned nothing at all, which shortens every file.
    let cut_from: Option<&str> = importers
        .truncated
        .then(|| importers.edges.last().map_or("", |e| e.to.as_str()));
    let is_cut = |file: &str| cut_from.is_some_and(|boundary| file >= boundary);

    // Per imported file: who imports it, and whether any of them named nothing readable.
    let mut by_symbol: BTreeMap<&str, BTreeMap<&str, BTreeSet<&str>>> = BTreeMap::new();
    let mut unknown: BTreeMap<&str, bool> = BTreeMap::new();
    for edge in &importers.edges {
        let entry = unknown.entry(&edge.to).or_default();
        if edge.symbols.is_empty() {
            *entry = true;
        }
        let per_file = by_symbol.entry(&edge.to).or_default();
        for symbol in &edge.symbols {
            per_file
                .entry(symbol.as_str())
                .or_default()
                .insert(&edge.from);
        }
    }

    let mut rows = Vec::new();
    let mut next_cursor = None;
    'files: for (file, found) in declarations {
        for declaration in found {
            if params.kind.is_some_and(|k| k != declaration.kind) {
                continue;
            }
            if params
                .symbol
                .as_ref()
                .is_some_and(|s| s != &declaration.name)
            {
                continue;
            }
            if let Some((cursor_file, cursor_name)) = &params.cursor
                && (file.as_str(), declaration.name.as_str())
                    <= (cursor_file.as_str(), cursor_name.as_str())
            {
                continue;
            }
            if u32::try_from(rows.len()).unwrap_or(u32::MAX) >= params.limit {
                next_cursor = rows
                    .last()
                    .map(|r: &engram_rpc::SymbolRow| format!("{}\u{1f}{}", r.file, r.name));
                break 'files;
            }
            let imported_by: Vec<String> = match by_symbol
                .get(file.as_str())
                .and_then(|per_file| per_file.get(declaration.name.as_str()))
            {
                Some(set) => set.iter().map(|s| (*s).to_owned()).collect(),
                // Nobody names it, or nobody whose names could be read does. Which of the two
                // it is belongs to `importers_unknown`, not to an empty list.
                None => Vec::new(),
            };
            let cut = is_cut(file);
            rows.push(wire::symbol_row(
                file,
                declaration,
                imported_by,
                cut || unknown.get(file.as_str()).copied().unwrap_or(false),
                cut,
            ));
        }
    }

    // Two things can stop this answer short, and both owe the caller a next page: the row limit
    // above, and the file budget, which stops before the scope's later files are even read.
    // Only the first used to set a cursor, so a page bounded by the budget ended with
    // `next_cursor: null` while the ledger said `complete: false` — "there is more, and there is
    // no way to ask for it". The cursor is the last row either way, so the next page resumes
    // after it with no overlap and no gap.
    if next_cursor.is_none() && !ledger.complete {
        next_cursor = rows
            .last()
            .map(|r: &engram_rpc::SymbolRow| format!("{}\u{1f}{}", r.file, r.name));
    }

    let mut notes = vec![notes::symbol_index(), notes::import_symbols()];
    if importers.truncated {
        notes.push(notes::importers_truncated(lookup_limit));
    }
    if !ledger.complete {
        notes.push(notes::derivation_budget(
            ledger.files_read,
            ledger.files_needed,
            ledger.budget_files,
        ));
    }

    SymbolsResult {
        symbols: rows,
        derivation: wire::derivation(ledger),
        limit_applied: params.limit,
        importer_lookup_truncated: importers.truncated,
        importer_lookup_limit: lookup_limit,
        // A count over the files read can only grow as more are read, so a budget-stopped page
        // is published as a labelled lower bound rather than dropped (G7; see `ledger`).
        lower_bound: !ledger.complete,
        next_cursor,
        notes,
        coverage: coverage.clone(),
    }
}

/// Parse a symbol cursor: `file\u{1f}name`, which is the last row the previous page emitted.
pub fn parse_symbol_cursor(cursor: &str) -> Option<(String, String)> {
    let (file, name) = cursor.split_once('\u{1f}')?;
    if file.is_empty() || name.is_empty() {
        return None;
    }
    Some((file.to_owned(), name.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::tests_support::{base_with, edge, has_note, scan_row};

    fn dependents_of(edges: &[engram_store::ImportEdge]) -> BTreeMap<String, u32> {
        let mut out: BTreeMap<String, u32> = BTreeMap::new();
        for e in edges {
            *out.entry(e.to.clone()).or_default() += 1;
        }
        out
    }

    #[test]
    fn an_empty_map_under_a_running_scan_says_not_derived_yet() {
        // The failure this rules out: zero edges rendered as "this repository has no
        // dependencies" while the scan that would produce them is still running.
        let base = base_with(
            &["src/a.rs", "src/b.rs"],
            &[("src/a.rs", scan_row())],
            0,
            true,
        );
        let got = map_from(&base, &[], &BTreeMap::new(), MapScope::Files, 20_000);

        assert!(got.edges.is_empty());
        assert!(got.coverage.import_graph_incomplete());
        let edges_note = got
            .notes
            .iter()
            .find(|n| n.subject == "import edges" && n.derived_from.contains("running"))
            .expect("an empty edge set under a running scan must say so");
        assert!(
            edges_note.blind_spot.contains("not derived yet"),
            "{}",
            edges_note.blind_spot
        );
        assert!(
            !got.nodes.is_empty(),
            "the tree's scanned files still stand in, so the view is not a blank canvas"
        );
    }

    #[test]
    fn an_empty_map_with_a_complete_graph_is_a_measured_emptiness() {
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let got = map_from(&base, &[], &BTreeMap::new(), MapScope::Files, 20_000);
        assert!(!got.coverage.import_graph_incomplete());
        assert!(
            !got.notes
                .iter()
                .any(|n| n.derived_from.contains("still to be derived")),
            "nothing is being re-derived, so nothing should claim it is"
        );
        assert_eq!(got.nodes.len(), 1, "one file, one node");
        assert_eq!(
            got.nodes[0].dependents,
            Some(0),
            "scanned and nothing imports it"
        );
    }

    #[test]
    fn an_unscanned_file_has_no_dependent_count_rather_than_zero() {
        let base = base_with(&["Thing.java"], &[], 0, false);
        let got = map_from(&base, &[], &BTreeMap::new(), MapScope::Files, 20_000);
        assert!(got.nodes.is_empty(), "no scanner, no node to describe");
        assert_eq!(got.coverage.unscanned_extensions[0].ext, "java");
    }

    #[test]
    fn a_stale_edge_is_dropped_and_counted() {
        let base = base_with(
            &["src/a.rs", "src/b.rs"],
            &[("src/a.rs", scan_row()), ("src/b.rs", scan_row())],
            0,
            false,
        );
        let edges = vec![
            edge("src/a.rs", "src/b.rs"),
            // `src/gone.rs` left the tree and its edges have not been pruned yet.
            edge("src/gone.rs", "src/b.rs"),
        ];
        let got = map_from(
            &base,
            &edges,
            &dependents_of(&edges),
            MapScope::Files,
            20_000,
        );
        assert_eq!(got.edges.len(), 1);
        assert_eq!(got.edges_dropped_stale, 1);
        assert!(
            got.nodes.iter().all(|n| n.path != "src/gone.rs"),
            "a dropped edge brings no node with it"
        );
    }

    #[test]
    fn a_truncated_map_reports_the_ceiling_and_withholds_outbound_counts() {
        let base = base_with(
            &["src/a.rs", "src/b.rs"],
            &[("src/a.rs", scan_row()), ("src/b.rs", scan_row())],
            0,
            false,
        );
        let edges = vec![edge("src/a.rs", "src/b.rs")];
        let got = map_from(&base, &edges, &dependents_of(&edges), MapScope::Files, 1);
        assert!(got.edges_truncated);
        assert_eq!(got.limit_applied, 1);
        let a = got.nodes.iter().find(|n| n.path == "src/a.rs").unwrap();
        assert_eq!(a.out_degree, 1, "the page's own degree is measured");
        assert!(
            a.dependencies.is_none(),
            "a repository-wide count over a truncated set would be a lower bound"
        );
        assert!(
            got.notes
                .iter()
                .any(|n| n.derived_from.contains("first 1 edges")),
            "truncation is stated"
        );
    }

    #[test]
    fn a_glob_import_keeps_could_not_tell_apart_from_no_symbols() {
        let base = base_with(
            &["src/a.rs", "src/b.rs"],
            &[("src/a.rs", scan_row()), ("src/b.rs", scan_row())],
            0,
            false,
        );
        let mut glob = edge("src/a.rs", "src/b.rs");
        glob.symbols.clear();
        let named = {
            let mut e = edge("src/b.rs", "src/a.rs");
            e.symbols = vec!["Thing".to_owned()];
            e
        };
        let edges = vec![glob, named];
        let got = map_from(
            &base,
            &edges,
            &dependents_of(&edges),
            MapScope::Files,
            20_000,
        );
        let glob_row = got.edges.iter().find(|e| e.from == "src/a.rs").unwrap();
        let named_row = got.edges.iter().find(|e| e.from == "src/b.rs").unwrap();
        assert!(!glob_row.symbols_known, "empty is 'could not tell'");
        assert!(named_row.symbols_known);
        assert!(
            got.notes.iter().any(|n| n.subject == "import symbols"),
            "and the response says what empty means"
        );
    }

    #[test]
    fn the_communities_scope_drops_the_per_file_rows_and_keeps_the_grouping() {
        let base = base_with(
            &["a/x.rs", "a/y.rs", "b/z.rs"],
            &[
                ("a/x.rs", scan_row()),
                ("a/y.rs", scan_row()),
                ("b/z.rs", scan_row()),
            ],
            0,
            false,
        );
        let edges = vec![edge("a/x.rs", "a/y.rs"), edge("b/z.rs", "a/x.rs")];
        let deps = dependents_of(&edges);
        let files = map_from(&base, &edges, &deps, MapScope::Files, 20_000);
        let groups = map_from(&base, &edges, &deps, MapScope::Communities, 20_000);

        assert!(!files.nodes.is_empty() && !files.edges.is_empty());
        assert!(groups.nodes.is_empty() && groups.edges.is_empty());
        assert_eq!(
            groups.communities.len(),
            files.communities.len(),
            "the grouping is the same answer either way"
        );
        assert_eq!(groups.detection.algorithm, "label_propagation");
    }

    #[test]
    fn a_community_label_is_the_directory_its_members_share() {
        assert_eq!(label_for(&["a/b/x.rs", "a/b/y.rs"]), "a/b");
        assert_eq!(label_for(&["a/b/x.rs", "a/c/y.rs"]), "a");
        // Nothing shared: the smallest member path, which is still a fact about the repository.
        assert_eq!(label_for(&["x.rs", "y.rs"]), "x.rs");
        assert_eq!(label_for(&[]), "");
    }

    #[test]
    fn the_coupling_tab_is_the_only_consumer_of_the_import_filter() {
        let opts = filtered_pair_options(50);
        assert!(opts.exclude_import_edges, "the tab's entire value");
        assert_eq!(opts.limit, 50);
        assert!(
            opts.since.is_some(),
            "without a time the self-join spans all of history while the response claims a \
             window"
        );
        assert_eq!(opts.window_days, PairOptions::default().window_days);
    }

    #[test]
    fn coupling_distinguishes_no_coupling_from_a_history_of_bulk_edits() {
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let empty = engram_store::cochange::PairSet {
            window_days: 90,
            ..Default::default()
        };
        let all_bulk = engram_store::cochange::PairSet {
            bursts_ignored_as_bulk: 12,
            window_days: 90,
            ..Default::default()
        };

        let quiet = coupling_from(&base.coverage, &empty, 500);
        let bulky = coupling_from(&base.coverage, &all_bulk, 500);
        assert!(quiet.pairs.is_empty() && bulky.pairs.is_empty());
        assert!(
            !has_note(&quiet.notes, "bulk edits"),
            "a quiet repository is not the same claim"
        );
        let note = bulky
            .notes
            .iter()
            .find(|n| n.derived_from.contains("12"))
            .expect("a history of bulk edits must say so rather than reading as no coupling");
        assert!(
            note.blind_spot.contains("cannot tell"),
            "{}",
            note.blind_spot
        );
        assert!(
            quiet.notes.iter().any(|n| n.subject == "co-change"),
            "and correlation is never presented as dependency"
        );
    }

    #[test]
    fn a_symbol_cursor_round_trips_and_a_malformed_one_is_rejected() {
        assert_eq!(
            parse_symbol_cursor("src/a.rs\u{1f}Thing"),
            Some(("src/a.rs".to_owned(), "Thing".to_owned()))
        );
        assert_eq!(parse_symbol_cursor("src/a.rs"), None);
        assert_eq!(parse_symbol_cursor("\u{1f}Thing"), None);
        assert_eq!(parse_symbol_cursor("src/a.rs\u{1f}"), None);
    }

    fn declaration(name: &str, line: u32) -> engram_graph::Declaration {
        engram_graph::Declaration {
            name: name.to_owned(),
            kind: Kind::Function,
            line,
        }
    }

    /// A lookup that returned every edge.
    fn uncut(edges: Vec<engram_store::ImportEdge>) -> engram_store::EdgesInto {
        engram_store::EdgesInto {
            edges,
            truncated: false,
        }
    }

    fn naming(from: &str, to: &str, symbol: &str) -> engram_store::ImportEdge {
        let mut e = edge(from, to);
        e.symbols = vec![symbol.to_owned()];
        e
    }

    #[test]
    fn a_sibling_on_the_same_page_is_a_named_importer() {
        // H1: a.rs and b.rs are both on the page, and a.rs imports b.rs's helper.
        let base = base_with(
            &["src/a.rs", "src/b.rs"],
            &[("src/a.rs", scan_row()), ("src/b.rs", scan_row())],
            0,
            false,
        );
        let mut declarations = BTreeMap::new();
        declarations.insert("src/a.rs".to_owned(), vec![declaration("work", 1)]);
        declarations.insert("src/b.rs".to_owned(), vec![declaration("helper", 1)]);
        let got = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![naming("src/a.rs", "src/b.rs", "helper")]),
            5_000,
            &Derivation::nothing(),
            &SymbolParams {
                limit: 10,
                ..Default::default()
            },
        );
        let helper = got
            .symbols
            .iter()
            .find(|r| r.name == "helper")
            .expect("helper row");
        assert_eq!(helper.imported_by, vec!["src/a.rs".to_owned()]);
        assert!(!helper.importers_unknown && !helper.importers_truncated);
        assert!(!got.importer_lookup_truncated);
        assert!(!got.notes.iter().any(|n| n.subject == "import names"));
    }

    #[test]
    fn a_truncated_importer_lookup_marks_every_row_past_its_boundary() {
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let mut declarations = BTreeMap::new();
        for f in ["src/a.rs", "src/b.rs", "src/c.rs"] {
            declarations.insert(f.to_owned(), vec![declaration("item", 1)]);
        }
        // Ordered by (to, from): a.rs's importers are complete, the cut landed inside b.rs.
        let lookup = engram_store::EdgesInto {
            edges: vec![
                naming("src/x.rs", "src/a.rs", "item"),
                naming("src/x.rs", "src/b.rs", "item"),
            ],
            truncated: true,
        };
        let got = symbols_from(
            &base.coverage,
            &declarations,
            &lookup,
            2,
            &Derivation::nothing(),
            &SymbolParams {
                limit: 10,
                ..Default::default()
            },
        );
        let flags: Vec<(&str, bool, bool)> = got
            .symbols
            .iter()
            .map(|r| (r.file.as_str(), r.importers_truncated, r.importers_unknown))
            .collect();
        assert_eq!(
            flags,
            vec![
                ("src/a.rs", false, false),
                ("src/b.rs", true, true),
                ("src/c.rs", true, true),
            ]
        );
        assert_eq!(got.symbols[1].imported_by, vec!["src/x.rs".to_owned()]);
        assert!(got.importer_lookup_truncated);
        assert_eq!(got.importer_lookup_limit, 2);
        let note = got
            .notes
            .iter()
            .find(|n| n.subject == "import names")
            .expect("a cut lookup must say so");
        assert!(
            note.derived_from.contains("at most 2"),
            "{}",
            note.derived_from
        );
    }

    #[test]
    fn a_symbol_nobody_names_reads_differently_from_one_we_could_not_tell_about() {
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let mut declarations = BTreeMap::new();
        declarations.insert("src/a.rs".to_owned(), vec![declaration("alpha", 1)]);

        let named = {
            let mut e = edge("src/b.rs", "src/a.rs");
            e.symbols = vec!["beta".to_owned()];
            e
        };
        let certain = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![named]),
            5_000,
            &Derivation::nothing(),
            &SymbolParams {
                limit: 10,
                ..Default::default()
            },
        );
        assert!(certain.symbols[0].imported_by.is_empty());
        assert!(
            !certain.symbols[0].importers_unknown,
            "every importer named its symbols, and none named this one"
        );

        let glob = {
            let mut e = edge("src/b.rs", "src/a.rs");
            e.symbols.clear();
            e
        };
        let unsure = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![glob]),
            5_000,
            &Derivation::nothing(),
            &SymbolParams {
                limit: 10,
                ..Default::default()
            },
        );
        assert!(unsure.symbols[0].imported_by.is_empty());
        assert!(
            unsure.symbols[0].importers_unknown,
            "an importer with an unreadable symbol set makes this 'could not tell'"
        );
    }

    #[test]
    fn symbol_rows_page_in_tree_path_order_and_the_cursor_continues() {
        let base = base_with(&["src/a.rs", "src/b.rs"], &[], 0, false);
        let mut declarations = BTreeMap::new();
        declarations.insert(
            "src/a.rs".to_owned(),
            vec![declaration("one", 1), declaration("two", 2)],
        );
        declarations.insert("src/b.rs".to_owned(), vec![declaration("three", 1)]);

        let first = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![]),
            5_000,
            &Derivation::nothing(),
            &SymbolParams {
                limit: 2,
                ..Default::default()
            },
        );
        assert_eq!(
            first
                .symbols
                .iter()
                .map(|r| (r.file.as_str(), r.name.as_str()))
                .collect::<Vec<_>>(),
            vec![("src/a.rs", "one"), ("src/a.rs", "two")]
        );
        let cursor = first.next_cursor.expect("a further page exists");

        let second = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![]),
            5_000,
            &Derivation::nothing(),
            &SymbolParams {
                limit: 2,
                cursor: parse_symbol_cursor(&cursor),
                ..Default::default()
            },
        );
        assert_eq!(second.symbols.len(), 1);
        assert_eq!(second.symbols[0].name, "three");
        assert!(second.next_cursor.is_none(), "and the last page says so");
    }

    #[test]
    fn a_page_the_file_budget_stopped_offers_a_next_page_and_not_only_a_reason() {
        // Every row the limit allows fits, so the limit sets no cursor — but the budget stopped
        // before the scope's later files were read, which the ledger states. Without a cursor
        // this is a first page with no second: the caller is told there is more and given no way
        // to ask for it. The regression this guards was `engram architecture symbols --file src/`
        // on a 1 101-file tree answering `1 000 of 1 000, complete` with `next_cursor: null`.
        let base = base_with(&["src/a.rs", "src/b.rs"], &[], 0, false);
        let mut declarations = BTreeMap::new();
        declarations.insert("src/a.rs".to_owned(), vec![declaration("one", 1)]);
        declarations.insert("src/b.rs".to_owned(), vec![declaration("two", 1)]);

        let stopped = Derivation {
            files_needed: 1_101,
            files_read: 1_000,
            files_over_budget: 101,
            budget_files: SYMBOL_FILES_PER_REQUEST,
            budget_ms: 1_200,
            budget_exhausted: true,
            complete: false,
            ..Derivation::default()
        };
        let partial = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![]),
            5_000,
            &stopped,
            &SymbolParams {
                limit: 500,
                ..Default::default()
            },
        );
        assert_eq!(partial.symbols.len(), 2, "the limit stopped nothing");
        assert_eq!(
            partial.next_cursor.as_deref(),
            Some("src/b.rs\u{1f}two"),
            "the cursor is the last row, so the next page resumes after it"
        );
        assert_eq!(partial.derivation.files_needed, 1_101);
        assert_eq!(partial.derivation.files_over_budget, 101);

        // The same answer with a complete ledger ends, because there is genuinely no more.
        let whole = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![]),
            5_000,
            &Derivation::nothing(),
            &SymbolParams {
                limit: 500,
                ..Default::default()
            },
        );
        assert!(
            whole.next_cursor.is_none(),
            "a complete answer must not offer a next page"
        );
    }

    #[test]
    fn a_budget_stopped_symbol_page_says_its_counts_are_lower_bounds() {
        // G7: the page's rows are what the read reached, so they are labelled, not dropped.
        let base = base_with(&["src/a.rs"], &[], 0, false);
        let mut declarations = BTreeMap::new();
        declarations.insert("src/a.rs".to_owned(), vec![declaration("one", 1)]);
        let mut stopped = Derivation {
            files_needed: 5,
            files_read: 2,
            files_over_budget: 3,
            budget_files: 2,
            budget_exhausted: true,
            ..Derivation::default()
        };
        stopped.settle();
        let params = SymbolParams {
            limit: 10,
            ..Default::default()
        };
        let partial = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![]),
            5_000,
            &stopped,
            &params,
        );
        assert!(partial.lower_bound);
        assert_eq!(partial.symbols.len(), 1, "published, not dropped");
        let whole = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![]),
            5_000,
            &Derivation::nothing(),
            &params,
        );
        assert!(!whole.lower_bound, "a complete read is not a lower bound");
    }

    #[test]
    fn a_budget_stopped_symbol_page_names_the_budget() {
        let base = base_with(&["src/a.rs"], &[], 0, false);
        let mut declarations = BTreeMap::new();
        declarations.insert("src/a.rs".to_owned(), vec![declaration("one", 1)]);
        let mut ledger = Derivation {
            files_needed: 5,
            files_read: 2,
            files_over_budget: 3,
            budget_files: 2,
            budget_exhausted: true,
            ..Derivation::default()
        };
        ledger.settle();

        let got = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![]),
            5_000,
            &ledger,
            &SymbolParams {
                limit: 10,
                ..Default::default()
            },
        );
        assert!(!got.derivation.complete);
        assert_eq!(got.derivation.files_over_budget, 3);
        assert_eq!(got.derivation.budget_files, 2);
        let note = got
            .notes
            .iter()
            .find(|n| n.subject == "derivation budget")
            .expect("an incomplete page names its budget");
        assert!(
            note.blind_spot.contains("lower bound"),
            "the note states the G7 rule rather than claiming every number is absent: {}",
            note.blind_spot
        );
        assert!(
            note.derived_from.contains("2 of 5"),
            "{}",
            note.derived_from
        );
    }

    #[test]
    fn a_kind_filter_and_a_symbol_filter_narrow_without_erroring() {
        let base = base_with(&["src/a.rs"], &[], 0, false);
        let mut declarations = BTreeMap::new();
        declarations.insert(
            "src/a.rs".to_owned(),
            vec![
                declaration("alpha", 1),
                engram_graph::Declaration {
                    name: "Beta".to_owned(),
                    kind: Kind::Struct,
                    line: 5,
                },
            ],
        );

        let functions = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![]),
            5_000,
            &Derivation::nothing(),
            &SymbolParams {
                kind: Some(Kind::Function),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(functions.symbols.len(), 1);
        assert_eq!(functions.symbols[0].kind, "function");

        let missing = symbols_from(
            &base.coverage,
            &declarations,
            &uncut(vec![]),
            5_000,
            &Derivation::nothing(),
            &SymbolParams {
                symbol: Some("nothing-is-called-this".to_owned()),
                limit: 10,
                ..Default::default()
            },
        );
        assert!(
            missing.symbols.is_empty(),
            "a filter that matches nothing is an empty result, not an error"
        );
    }

    #[test]
    fn declared_dependencies_are_listed_with_their_source_and_nothing_is_followed() {
        let base = base_with(&["Cargo.toml", "src/lib.rs"], &[], 0, false);
        let manifests = vec![(
            "Cargo.toml".to_owned(),
            "[package]\nname = \"demo\"\n\n[dependencies]\nserde = \"1.0\"\n\
             [dev-dependencies]\ntempfile = \"3\"\n"
                .to_owned(),
        )];
        let facts = engram_graph::tree_facts(&manifests, &base.tree.paths);

        let all = deps_from(&base.coverage, &facts, &[], &DepsParams::default());
        assert_eq!(all.manifests_read, 1);
        assert_eq!(all.manifests_failed, 0);
        assert!(all.dependencies.iter().any(|d| d.name == "serde"));
        assert!(all.dependencies.iter().any(|d| d.name == "tempfile"));
        assert!(
            all.notes
                .iter()
                .any(|n| n.blind_spot.contains("transitive")),
            "the view says it reads declarations and resolves nothing"
        );

        let runtime = deps_from(
            &base.coverage,
            &facts,
            &[],
            &DepsParams {
                kind: Some(DepKind::Runtime),
                manifest: None,
            },
        );
        assert!(runtime.dependencies.iter().all(|d| d.kind == "runtime"));
    }

    #[test]
    fn an_unreadable_manifest_is_named_and_does_not_fail_the_request() {
        let base = base_with(&["Cargo.toml"], &[], 0, false);
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);
        let unreadable = vec![ManifestFailure {
            manifest: "Cargo.toml".to_owned(),
            line: None,
            reason: "blob larger than 1048576 bytes, not read".to_owned(),
        }];
        let got = deps_from(&base.coverage, &facts, &unreadable, &DepsParams::default());
        assert_eq!(got.manifests_failed, 1);
        assert_eq!(got.failures[0].manifest, "Cargo.toml");
        assert!(got.dependencies.is_empty());
    }

    #[test]
    fn the_map_always_says_what_it_grouped_and_what_it_did_not_derive() {
        let base = base_with(&["src/a.rs"], &[], 0, false);
        let got = map_from(&base, &[], &BTreeMap::new(), MapScope::Files, 10);
        assert!(has_note(&got.notes, "community grouping"));
        assert!(has_note(&got.notes, "map annotations"));
        assert!(!has_note(&got.notes, "ownership"));
    }
}
