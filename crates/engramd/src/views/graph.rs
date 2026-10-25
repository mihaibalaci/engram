//! The Knowledge Graph view: one level of the graph at a time.
//!
//! # Why there are no symbol-to-symbol edges
//!
//! Engram knows which names a file imports and which it declares. It never sees a call site.
//! Drawing symbol -> symbol would be a call graph, which this product deliberately does not
//! build, so the symbol level has exactly two edge kinds: `contains`, from a file to the symbols
//! it declares, and `imports`, from a file to a symbol **its own import statement names**. The
//! second is not a call claim: it is "A's import statement names S", which is what the data says
//! and all of what it says.
//!
//! # Why the level is derived here and not in the page
//!
//! A deep link carries `?node=<id>` and nothing else. Deriving the level from the id's prefix in
//! JavaScript would be a second parser, in a language with no test runner in this project, for a
//! grammar whose whole reason for living in Rust is that it can be unit-tested. So the daemon
//! derives it, from the id the Rust parser already understood.

use std::collections::{BTreeMap, BTreeSet};

use engram_graph::levels::{Level, Module, NodeId};
use engram_rpc::{GraphEdge, GraphNode, GraphResult, GraphTotals};

use super::derive::{self, Budget, WorktreeBlobs};
use super::ledger::Derivation;
use super::{Base, notes, wire};
use crate::engine::{Engine, RpcResult, internal, not_found, refused};
use crate::repo::Watched;

/// Default nodes per page, matching the canvas frame cap.
pub const DEFAULT_LIMIT: u32 = 2_000;
/// Largest page any caller may ask for.
pub const MAX_LIMIT: u32 = 5_000;
/// Default BFS depth from a focus.
pub const DEFAULT_DEPTH: u32 = 1;
/// Largest BFS depth. Beyond this the picture is not one a reader can follow.
pub const MAX_DEPTH: u32 = 4;

/// What a graph request was asked for.
#[derive(Debug, Clone, Default)]
pub struct GraphParams {
    /// Absent with a `focus` present means "derive it from the focused id's own prefix".
    pub level: Option<Level>,
    pub focus: Option<NodeId>,
    /// `Some` exactly at the file level with a `file:`/`sym:` focus, where it bounds the walk;
    /// the engine refuses it anywhere else.
    pub depth: Option<u32>,
    pub limit: u32,
    /// The last node id the previous page emitted.
    pub cursor: Option<String>,
}

impl GraphParams {
    /// The level this request is about.
    ///
    /// The id's own prefix when a focus was given and no level was, which is what makes a deep
    /// link work with one parser instead of two.
    #[must_use]
    pub fn resolved_level(&self) -> Level {
        match (self.level, &self.focus) {
            (Some(level), _) => level,
            (None, Some(focus)) => focus.level(),
            (None, None) => Level::File,
        }
    }
}

/// `GET /api/graph`.
pub fn level(engine: &Engine, w: &Watched, params: &GraphParams) -> RpcResult<GraphResult> {
    let base = super::base(engine, w)?;
    let level = params.resolved_level();

    // Always required at the symbol level, at any repository size: the symbol level of a whole
    // repository is not a picture anyone can read, and it is also the one level whose cost is
    // unbounded without a scope.
    if level == Level::Symbol && params.focus.is_none() {
        return Err(refused(
            "the symbol level needs a focus: pass `focus` with a file or module id — the symbol \
             level of a whole repository is neither readable nor bounded",
        ));
    }

    let (declarations, derivation, capped, edge_limit, full_edges) = if level == Level::Symbol {
        let files = symbol_scope(&base, params.focus.as_ref())?;
        let listing: Vec<(String, gix::ObjectId)> = base
            .tree
            .entries
            .iter()
            .filter(|(p, _)| files.contains(p.as_str()))
            .cloned()
            .collect();
        let worktree = w.open_worktree()?;
        let (declarations, ledger) =
            derive::derive_symbols(&listing, Budget::symbols(), &WorktreeBlobs(&worktree));
        // Only the edges into the declared files: the symbol level draws nothing else, and a
        // repository-wide edge cap would hide importers of a file that sorts late.
        let targets: Vec<String> = declarations.keys().cloned().collect();
        let into = engine.with_store(|s| {
            engram_store::imports::edges_into(
                s.conn(),
                w.repo_id,
                &targets,
                engram_store::EDGES_INTO_LIMIT,
            )
            .map_err(internal)
        })?;
        let mut capped = cap_edges(into.edges, engram_store::EDGES_INTO_LIMIT, &base);
        capped.truncated |= into.truncated;
        (
            declarations,
            Some(ledger),
            capped,
            engram_store::EDGES_INTO_LIMIT,
            None,
        )
    } else {
        // One row past the cap, so reaching it is known rather than guessed from the length.
        let raw = engine.with_store(|s| {
            engram_store::imports::all_edges(s.conn(), w.repo_id, engram_store::MAP_MAX_EDGES + 1)
                .map_err(internal)
        })?;
        let capped = cap_edges(raw, engram_store::MAP_MAX_EDGES, &base);
        // The totals describe the repository, so when the drawn set is capped they are counted
        // from every edge. Two text columns, and only on this path.
        let full_edges = if capped.truncated {
            let pairs = engine.with_store(|s| {
                engram_store::imports::edge_endpoints(s.conn(), w.repo_id).map_err(internal)
            })?;
            Some(pair_edges(pairs, &base))
        } else {
            None
        };
        (
            BTreeMap::new(),
            None,
            capped,
            engram_store::MAP_MAX_EDGES,
            full_edges,
        )
    };

    graph_from(&GraphInputs {
        base: &base,
        edges: &capped.kept,
        level,
        focus: params.focus.clone(),
        depth: params.depth,
        limit: params.limit,
        cursor: params.cursor.clone(),
        declarations,
        derivation,
        edges_truncated: capped.truncated,
        edge_limit,
        edges_dropped_stale: capped.dropped_stale,
        full_edges: full_edges.as_deref(),
    })
}

/// An edge load cut to its cap and filtered to the tree.
#[derive(Debug, Clone, Default)]
pub struct CappedEdges {
    pub kept: Vec<engram_store::ImportEdge>,
    /// More edges existed than the cap.
    pub truncated: bool,
    /// Edges within the cap dropped because an endpoint is not in the tree, the same rule and
    /// count as the architecture map's `edges_dropped_stale`.
    pub dropped_stale: u32,
}

/// Cut `edges` (loaded with one row past `cap`) to `cap`, then drop and count stale edges. Pure.
#[must_use]
pub fn cap_edges(mut edges: Vec<engram_store::ImportEdge>, cap: u32, base: &Base) -> CappedEdges {
    let truncated = edges.len() > cap as usize;
    edges.truncate(cap as usize);
    let before = edges.len();
    // An edge whose endpoint is not in the tree has no node to attach to.
    edges.retain(|e| base.tree.paths.contains(&e.from) && base.tree.paths.contains(&e.to));
    CappedEdges {
        dropped_stale: u32::try_from(before - edges.len()).unwrap_or(u32::MAX),
        kept: edges,
        truncated,
    }
}

/// Every `(from, to)` pair as an attribute-less edge, filtered to the tree. For counting only.
fn pair_edges(pairs: Vec<(String, String)>, base: &Base) -> Vec<engram_store::ImportEdge> {
    pairs
        .into_iter()
        .filter(|(from, to)| base.tree.paths.contains(from) && base.tree.paths.contains(to))
        .map(|(from, to)| engram_store::ImportEdge {
            from,
            to,
            lang: String::new(),
            how: String::new(),
            confidence: 0,
            symbols: Vec::new(),
        })
        .collect()
}

/// The files a symbol-level request is about.
fn symbol_scope<'a>(base: &'a Base, focus: Option<&NodeId>) -> RpcResult<BTreeSet<&'a str>> {
    let Some(focus) = focus else {
        return Ok(BTreeSet::new());
    };
    let scope: BTreeSet<&str> = match focus {
        NodeId::File(path) | NodeId::Symbol { file: path, .. } => base
            .tree
            .paths
            .iter()
            .filter(|p| p.as_str() == path.as_str())
            .map(String::as_str)
            .collect(),
        NodeId::Module(dir) => base
            .tree
            .paths
            .iter()
            .filter(|p| p.starts_with(&format!("{dir}/")))
            .map(String::as_str)
            .collect(),
        NodeId::Repo => base.tree.paths.iter().map(String::as_str).collect(),
    };
    if scope.is_empty() {
        return Err(not_found(format!(
            "no node {} in the most recent snapshot tree",
            focus.to_wire()
        )));
    }
    Ok(scope)
}

/// Everything one level of the graph is assembled from.
pub struct GraphInputs<'a> {
    pub base: &'a Base,
    /// File-level import edges, already filtered to the tree.
    pub edges: &'a [engram_store::ImportEdge],
    pub level: Level,
    pub focus: Option<NodeId>,
    /// See [`GraphParams::depth`].
    pub depth: Option<u32>,
    pub limit: u32,
    pub cursor: Option<String>,
    /// Symbol level only.
    pub declarations: BTreeMap<String, Vec<engram_graph::Declaration>>,
    /// `Some` on the symbol level, which reads blobs; `None` on the three levels that do not.
    /// An absent ledger means nothing was derived, which is the honest statement for them.
    pub derivation: Option<Derivation>,
    /// The edge load reached `edge_limit`, so `edges` is the first `edge_limit` of them.
    pub edges_truncated: bool,
    pub edge_limit: u32,
    pub edges_dropped_stale: u32,
    /// Every edge in the tree, when `edges` was capped: the totals are counted from this, so
    /// they describe the repository rather than the capped subset. `None` when uncapped.
    pub full_edges: Option<&'a [engram_store::ImportEdge]>,
}

/// Build one level of the graph. Pure.
pub fn graph_from(i: &GraphInputs<'_>) -> RpcResult<GraphResult> {
    let modules = engram_graph::levels::modules(&i.base.tree.paths);
    if let Some(focus) = &i.focus {
        check_focus(focus, i.base, &modules)?;
    }

    let (mut nodes, mut edges) = build_level(i, i.edges, &modules);

    // Repository-wide, before the page is taken. A cluster labelled with the page's own counts
    // would describe the page and not the repository — and nor may a capped edge set: when the
    // load was capped, the same level is built once more over every edge, for its counts only.
    let (totals_nodes, totals_edges) = match i.full_edges {
        Some(full) => {
            let (n, e) = build_level(i, full, &modules);
            (n.len(), e.len())
        }
        None => (nodes.len(), edges.len()),
    };
    let totals_nodes = u32::try_from(totals_nodes).unwrap_or(u32::MAX);
    let totals_edges = u32::try_from(totals_edges).unwrap_or(u32::MAX);

    if let Some(cursor) = &i.cursor {
        nodes.retain(|n| n.id.as_str() > cursor.as_str());
    }
    let truncated = u32::try_from(nodes.len()).unwrap_or(u32::MAX) > i.limit;
    nodes.truncate(i.limit as usize);
    let next_cursor = if truncated {
        nodes.last().map(|n| n.id.clone())
    } else {
        None
    };

    // Only edges whose endpoints are both on this page: an edge to a node the client does not
    // hold is an arrow into nothing.
    let on_page: BTreeSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    edges.retain(|e| on_page.contains(e.from.as_str()) && on_page.contains(e.to.as_str()));

    let mut degree: BTreeMap<&str, u32> = BTreeMap::new();
    for e in &edges {
        *degree.entry(e.from.as_str()).or_default() += 1;
        *degree.entry(e.to.as_str()).or_default() += 1;
    }
    for node in &mut nodes {
        node.degree = match degree.get(node.id.as_str()) {
            Some(n) => *n,
            None => 0,
        };
    }

    let mut response_notes = vec![notes::import_edges(), notes::import_symbols()];
    if i.level == Level::Symbol {
        response_notes.push(notes::symbol_index());
    }
    if i.base.coverage.import_graph_incomplete() {
        response_notes.push(notes::import_graph_incomplete(
            i.base.coverage.scan_stale_files + i.base.coverage.scan_unscanned_files,
            i.base.coverage.scan_in_progress,
        ));
    }
    if let Some(ledger) = &i.derivation
        && !ledger.complete
    {
        response_notes.push(notes::derivation_budget(
            ledger.files_read,
            ledger.files_needed,
            ledger.budget_files,
        ));
    }
    if i.edges_truncated {
        // The symbol level loads only the edges into its own files, so its cut is the importer
        // lookup's, and its totals are not recounted.
        response_notes.push(if i.level == Level::Symbol {
            notes::importers_truncated(i.edge_limit)
        } else {
            notes::graph_edges_truncated(i.edge_limit)
        });
    }

    Ok(GraphResult {
        level: i.level.as_str().to_owned(),
        focus: i.focus.as_ref().map(NodeId::to_wire),
        depth: i.depth,
        totals: GraphTotals {
            nodes_at_level: totals_nodes,
            edges_at_level: totals_edges,
            nodes_returned: u32::try_from(nodes.len()).unwrap_or(u32::MAX),
            edges_returned: u32::try_from(edges.len()).unwrap_or(u32::MAX),
            // The symbol level counts what it read; the other three count every edge (H2).
            lower_bound: i.level == Level::Symbol
                && (i.edges_truncated || i.derivation.as_ref().is_some_and(|d| !d.complete)),
        },
        nodes,
        edges,
        limit_applied: i.limit,
        next_cursor,
        edges_truncated: i.edges_truncated,
        edge_limit_applied: i.edge_limit,
        edges_dropped_stale: i.edges_dropped_stale,
        derivation: i.derivation.as_ref().map(wire::derivation),
        notes: response_notes,
        coverage: i.base.coverage.clone(),
    })
}

/// One level's nodes and edges over `edges`, sorted and deduplicated.
fn build_level(
    i: &GraphInputs<'_>,
    edges: &[engram_store::ImportEdge],
    modules: &[Module],
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let (mut nodes, mut out) = match i.level {
        Level::Repo => repo_level(i, edges, modules),
        Level::Module => module_level(i, edges, modules),
        Level::File => file_level(i, edges),
        Level::Symbol => symbol_level(i, edges),
    };

    // Deterministic order, so the client's layout is a pure function of the node list.
    nodes.sort_by(|a, b| a.id.cmp(&b.id));
    nodes.dedup_by(|a, b| a.id == b.id);
    out.sort_by(|a, b| {
        (a.from.as_str(), a.to.as_str(), a.kind.as_str()).cmp(&(
            b.from.as_str(),
            b.to.as_str(),
            b.kind.as_str(),
        ))
    });
    (nodes, out)
}

/// A focus must name something that exists, and say so with the id when it does not.
fn check_focus(focus: &NodeId, base: &Base, modules: &[Module]) -> RpcResult<()> {
    let known = match focus {
        NodeId::Repo => true,
        NodeId::Module(dir) => modules.iter().any(|m| &m.dir == dir),
        NodeId::File(path) | NodeId::Symbol { file: path, .. } => base.tree.paths.contains(path),
    };
    if known {
        Ok(())
    } else {
        Err(not_found(format!(
            "no node {} in the most recent snapshot tree",
            focus.to_wire()
        )))
    }
}

/// The repository node and its top-level children.
///
/// Root-level files are children too. Leaving them out would make an edge that touches one an
/// arrow into nothing, and "the repository has files at its root" is a fact about it.
fn repo_level(
    i: &GraphInputs<'_>,
    edges: &[engram_store::ImportEdge],
    modules: &[Module],
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let files_total = u32::try_from(i.base.tree.paths.len()).unwrap_or(u32::MAX);
    let mut nodes = vec![GraphNode {
        id: NodeId::Repo.to_wire(),
        label: "repository".to_owned(),
        level: Level::Repo.as_str().to_owned(),
        parent: None,
        degree: 0,
        files_total,
        descendants_total: files_total + u32::try_from(modules.len()).unwrap_or(u32::MAX),
    }];
    for module in modules.iter().filter(|m| m.depth == 1) {
        nodes.push(module_node(module, Some(NodeId::Repo.to_wire())));
    }
    for path in i.base.tree.paths.iter().filter(|p| !p.contains('/')) {
        nodes.push(file_node(path, Some(NodeId::Repo.to_wire())));
    }

    let pairs: Vec<(String, String)> = edges
        .iter()
        .map(|e| (e.from.clone(), e.to.clone()))
        .collect();
    let edges = engram_graph::levels::lift_edges(&pairs, 1)
        .into_iter()
        .map(lifted_edge)
        .collect();
    (nodes, edges)
}

/// Directory nodes one level below the focus, with the file edges lifted to them.
fn module_level(
    i: &GraphInputs<'_>,
    edges: &[engram_store::ImportEdge],
    modules: &[Module],
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let (parent_dir, depth) = match &i.focus {
        Some(NodeId::Module(dir)) => (Some(dir.clone()), dir.split('/').count() + 1),
        _ => (None, 1),
    };

    let parent_id = parent_dir.as_ref().map_or_else(
        || NodeId::Repo.to_wire(),
        |d| NodeId::Module(d.clone()).to_wire(),
    );
    let nodes: Vec<GraphNode> = modules
        .iter()
        .filter(|m| m.depth == depth)
        .filter(|m| match &parent_dir {
            Some(dir) => m.dir.starts_with(&format!("{dir}/")),
            None => true,
        })
        .map(|m| module_node(m, Some(parent_id.clone())))
        .collect();

    let pairs: Vec<(String, String)> = edges
        .iter()
        .map(|e| (e.from.clone(), e.to.clone()))
        .collect();
    let edges = engram_graph::levels::lift_edges(&pairs, depth)
        .into_iter()
        .map(lifted_edge)
        .collect();
    (nodes, edges)
}

/// File nodes in scope, with the import edges among them.
fn file_level<'a>(
    i: &'a GraphInputs<'_>,
    edges: &'a [engram_store::ImportEdge],
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let scope: BTreeSet<&str> = match &i.focus {
        Some(NodeId::Module(dir)) => i
            .base
            .tree
            .paths
            .iter()
            .filter(|p| p.starts_with(&format!("{dir}/")))
            .map(String::as_str)
            .collect(),
        Some(NodeId::File(path) | NodeId::Symbol { file: path, .. }) => reachable(
            path,
            edges,
            match i.depth {
                Some(d) => d,
                None => DEFAULT_DEPTH,
            },
        ),
        Some(NodeId::Repo) | None => i.base.tree.paths.iter().map(String::as_str).collect(),
    };

    let nodes: Vec<GraphNode> = scope
        .iter()
        .map(|path| {
            let parent = path
                .rsplit_once('/')
                .map(|(dir, _)| NodeId::Module(dir.to_owned()).to_wire())
                .or_else(|| Some(NodeId::Repo.to_wire()));
            file_node(path, parent)
        })
        .collect();

    let edges: Vec<GraphEdge> = edges
        .iter()
        .filter(|e| scope.contains(e.from.as_str()) && scope.contains(e.to.as_str()))
        .map(|e| GraphEdge {
            from: NodeId::File(e.from.clone()).to_wire(),
            to: NodeId::File(e.to.clone()).to_wire(),
            kind: "imports".to_owned(),
            weight: 1,
            lang: Some(e.lang.clone()),
            how: Some(e.how.clone()),
            confidence: Some(e.confidence),
            symbols: e.symbols.clone(),
            symbols_known: !e.symbols.is_empty(),
        })
        .collect();
    (nodes, edges)
}

/// Symbol nodes for the files in scope, their parent file nodes, and the two edge kinds.
fn symbol_level(
    i: &GraphInputs<'_>,
    import_edges: &[engram_store::ImportEdge],
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();

    for (file, found) in &i.declarations {
        let file_id = NodeId::File(file.clone()).to_wire();
        nodes.push(file_node(file, None));
        for declaration in found {
            let symbol = NodeId::Symbol {
                file: file.clone(),
                name: declaration.name.clone(),
            };
            let id = symbol.to_wire();
            nodes.push(GraphNode {
                id: id.clone(),
                label: declaration.name.clone(),
                level: Level::Symbol.as_str().to_owned(),
                parent: Some(file_id.clone()),
                degree: 0,
                files_total: 0,
                descendants_total: 0,
            });
            edges.push(GraphEdge {
                from: file_id.clone(),
                to: id,
                kind: "contains".to_owned(),
                weight: 1,
                lang: None,
                how: None,
                confidence: None,
                symbols: Vec::new(),
                symbols_known: true,
            });
        }
    }

    // `file:A -> sym:B#S` where A's import of B names S. Not a call claim, and deliberately the
    // only cross-file edge at this level: a symbol-to-symbol arrow would be a call graph.
    let declared: BTreeMap<&str, BTreeSet<&str>> = i
        .declarations
        .iter()
        .map(|(file, found)| {
            (
                file.as_str(),
                found.iter().map(|d| d.name.as_str()).collect(),
            )
        })
        .collect();
    for edge in import_edges {
        let Some(names) = declared.get(edge.to.as_str()) else {
            continue;
        };
        for symbol in &edge.symbols {
            if !names.contains(symbol.as_str()) {
                continue;
            }
            edges.push(GraphEdge {
                from: NodeId::File(edge.from.clone()).to_wire(),
                to: NodeId::Symbol {
                    file: edge.to.clone(),
                    name: symbol.clone(),
                }
                .to_wire(),
                kind: "imports".to_owned(),
                weight: 1,
                lang: Some(edge.lang.clone()),
                how: Some(edge.how.clone()),
                confidence: Some(edge.confidence),
                symbols: vec![symbol.clone()],
                symbols_known: true,
            });
            nodes.push(file_node(&edge.from, None));
        }
    }

    (nodes, edges)
}

/// Files reachable from `path` within `depth` hops, treating import edges as undirected.
fn reachable<'a>(
    path: &'a str,
    edges: &'a [engram_store::ImportEdge],
    depth: u32,
) -> BTreeSet<&'a str> {
    let mut adjacency: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for e in edges {
        adjacency.entry(&e.from).or_default().insert(&e.to);
        adjacency.entry(&e.to).or_default().insert(&e.from);
    }

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    seen.insert(path);
    let mut frontier: Vec<&str> = vec![path];
    for _ in 0..depth {
        let mut next: Vec<&str> = Vec::new();
        for node in frontier {
            if let Some(neighbours) = adjacency.get(node) {
                for neighbour in neighbours {
                    if seen.insert(neighbour) {
                        next.push(neighbour);
                    }
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    seen
}

fn module_node(module: &Module, parent: Option<String>) -> GraphNode {
    GraphNode {
        id: NodeId::Module(module.dir.clone()).to_wire(),
        // "directories", not "modules": Engram has no build-system notion of a module and does
        // not infer one.
        label: module.dir.clone(),
        level: Level::Module.as_str().to_owned(),
        parent,
        degree: 0,
        files_total: module.files_total,
        descendants_total: module.descendants_total,
    }
}

fn file_node(path: &str, parent: Option<String>) -> GraphNode {
    GraphNode {
        id: NodeId::File(path.to_owned()).to_wire(),
        label: path.to_owned(),
        level: Level::File.as_str().to_owned(),
        parent,
        degree: 0,
        files_total: 1,
        descendants_total: 0,
    }
}

fn lifted_edge(e: engram_graph::levels::LiftedEdge) -> GraphEdge {
    GraphEdge {
        from: e.from.to_wire(),
        to: e.to.to_wire(),
        kind: "imports".to_owned(),
        weight: e.weight,
        lang: None,
        how: None,
        confidence: None,
        symbols: Vec::new(),
        // An aggregate edge stands for many file edges, whose symbol sets are not combined:
        // claiming to know the names would be claiming more than the aggregate holds.
        symbols_known: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::tests_support::{base_with, edge, scan_row};

    fn tree() -> Base {
        base_with(
            &[
                "README.md",
                "crates/a/src/lib.rs",
                "crates/a/src/util.rs",
                "crates/b/src/lib.rs",
            ],
            &[
                ("crates/a/src/lib.rs", scan_row()),
                ("crates/a/src/util.rs", scan_row()),
                ("crates/b/src/lib.rs", scan_row()),
            ],
            0,
            false,
        )
    }

    fn edges() -> Vec<engram_store::ImportEdge> {
        vec![
            edge("crates/a/src/lib.rs", "crates/a/src/util.rs"),
            edge("crates/b/src/lib.rs", "crates/a/src/lib.rs"),
        ]
    }

    fn inputs<'a>(
        base: &'a Base,
        edges: &'a [engram_store::ImportEdge],
        level: Level,
        focus: Option<NodeId>,
    ) -> GraphInputs<'a> {
        GraphInputs {
            base,
            edges,
            level,
            focus,
            depth: None,
            limit: DEFAULT_LIMIT,
            cursor: None,
            declarations: BTreeMap::new(),
            derivation: None,
            edges_truncated: false,
            edge_limit: engram_store::MAP_MAX_EDGES,
            edges_dropped_stale: 0,
            full_edges: None,
        }
    }

    #[test]
    fn the_level_comes_from_the_focus_id_when_no_level_was_given() {
        // A deep link carries the id and nothing else, and the Rust parser stays the only one.
        for (id, expected) in [
            ("repo:", Level::Repo),
            ("mod:crates/a", Level::Module),
            ("file:crates/a/src/lib.rs", Level::File),
            ("sym:crates/a/src/lib.rs#Thing", Level::Symbol),
        ] {
            let params = GraphParams {
                level: None,
                focus: Some(NodeId::parse(id).unwrap()),
                ..Default::default()
            };
            assert_eq!(params.resolved_level(), expected, "{id}");
        }

        assert_eq!(
            GraphParams::default().resolved_level(),
            Level::File,
            "no focus and no level is the file level"
        );
        let explicit = GraphParams {
            level: Some(Level::Module),
            focus: Some(NodeId::parse("file:a.rs").unwrap()),
            ..Default::default()
        };
        assert_eq!(
            explicit.resolved_level(),
            Level::Module,
            "an explicit level wins over the id's prefix"
        );
    }

    #[test]
    fn the_repo_level_is_the_repository_and_its_top_level_children() {
        let base = tree();
        let all = edges();
        let got = graph_from(&inputs(&base, &all, Level::Repo, None)).unwrap();
        let ids: Vec<&str> = got.nodes.iter().map(|n| n.id.as_str()).collect();
        assert!(ids.contains(&"repo:"));
        assert!(ids.contains(&"mod:crates"));
        assert!(
            ids.contains(&"file:README.md"),
            "a root-level file is a child too, or an edge touching it points at nothing"
        );

        let repo = got.nodes.iter().find(|n| n.id == "repo:").unwrap();
        assert_eq!(repo.files_total, 4, "repository-wide, not page-wide");
        assert_eq!(got.level, "repo");
    }

    #[test]
    fn the_module_level_descends_one_directory_at_a_time() {
        let base = tree();
        let all = edges();
        let top = graph_from(&inputs(&base, &all, Level::Module, None)).unwrap();
        assert_eq!(
            top.nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            vec!["mod:crates"]
        );

        let inside = graph_from(&inputs(
            &base,
            &all,
            Level::Module,
            Some(NodeId::Module("crates".to_owned())),
        ))
        .unwrap();
        assert_eq!(
            inside
                .nodes
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            vec!["mod:crates/a", "mod:crates/b"]
        );
        let a = inside
            .nodes
            .iter()
            .find(|n| n.id == "mod:crates/a")
            .unwrap();
        assert_eq!(a.parent.as_deref(), Some("mod:crates"));
        assert_eq!(a.files_total, 2, "repository-wide subtree count");
        assert_eq!(
            inside.edges.len(),
            1,
            "b imports a, lifted to the directory pair"
        );
        assert_eq!(inside.edges[0].weight, 1);
    }

    #[test]
    fn the_file_level_carries_the_import_facts_and_an_unknown_symbol_set() {
        let base = tree();
        let mut all = edges();
        all[0].symbols.clear();
        let got = graph_from(&inputs(&base, &all, Level::File, None)).unwrap();
        let glob = got
            .edges
            .iter()
            .find(|e| e.from == "file:crates/a/src/lib.rs")
            .unwrap();
        assert!(!glob.symbols_known, "empty is 'could not tell'");
        assert_eq!(glob.kind, "imports");
        assert_eq!(glob.lang.as_deref(), Some("rust"));
        assert_eq!(glob.confidence, Some(90));
    }

    #[test]
    fn a_focused_file_level_walks_only_as_far_as_the_depth_allows() {
        let base = base_with(&["a.rs", "b.rs", "c.rs"], &[], 0, false);
        let all = vec![edge("a.rs", "b.rs"), edge("b.rs", "c.rs")];

        let one = GraphInputs {
            depth: Some(1),
            ..inputs(
                &base,
                &all,
                Level::File,
                Some(NodeId::File("a.rs".to_owned())),
            )
        };
        let ids = |r: &GraphResult| r.nodes.iter().map(|n| n.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(&graph_from(&one).unwrap()),
            vec!["file:a.rs", "file:b.rs"]
        );

        let two = GraphInputs {
            depth: Some(2),
            ..inputs(
                &base,
                &all,
                Level::File,
                Some(NodeId::File("a.rs".to_owned())),
            )
        };
        assert_eq!(
            ids(&graph_from(&two).unwrap()),
            vec!["file:a.rs", "file:b.rs", "file:c.rs"]
        );
    }

    #[test]
    fn an_unknown_focus_is_not_found_and_names_the_id() {
        let base = tree();
        let all = edges();
        for id in ["file:nope.rs", "mod:nowhere"] {
            let err = graph_from(&inputs(
                &base,
                &all,
                Level::File,
                Some(NodeId::parse(id).unwrap()),
            ))
            .unwrap_err();
            assert_eq!(err.kind, engram_rpc::ErrorKind::NotFound);
            assert!(err.message.contains(id), "{}", err.message);
        }
    }

    #[test]
    fn totals_describe_the_repository_and_the_page_separately() {
        let base = tree();
        let all = edges();
        let page = GraphInputs {
            limit: 2,
            ..inputs(&base, &all, Level::File, None)
        };
        let got = graph_from(&page).unwrap();
        assert_eq!(got.nodes.len(), 2);
        assert_eq!(got.totals.nodes_at_level, 4, "the whole level");
        assert_eq!(got.totals.nodes_returned, 2, "and the page");
        assert!(
            got.next_cursor.is_some(),
            "a further page exists and the response says so"
        );
        assert_eq!(got.limit_applied, 2);
    }

    #[test]
    fn the_cursor_continues_where_the_page_stopped() {
        let base = tree();
        let all = edges();
        let first = graph_from(&GraphInputs {
            limit: 2,
            ..inputs(&base, &all, Level::File, None)
        })
        .unwrap();
        let cursor = first.next_cursor.clone().unwrap();

        let second = graph_from(&GraphInputs {
            limit: 2,
            cursor: Some(cursor.clone()),
            ..inputs(&base, &all, Level::File, None)
        })
        .unwrap();
        assert!(
            second.nodes.iter().all(|n| n.id > cursor),
            "a page never repeats a node the previous one emitted"
        );
        assert_eq!(second.nodes.len(), 2);
        assert!(second.next_cursor.is_none(), "and the last page says so");
    }

    #[test]
    fn an_edge_to_a_node_off_the_page_is_not_emitted() {
        let base = base_with(&["a.rs", "z.rs"], &[], 0, false);
        let all = vec![edge("a.rs", "z.rs")];
        let got = graph_from(&GraphInputs {
            limit: 1,
            ..inputs(&base, &all, Level::File, None)
        })
        .unwrap();
        assert_eq!(got.nodes.len(), 1);
        assert!(
            got.edges.is_empty(),
            "an arrow into a node the client does not hold is an arrow into nothing"
        );
        assert_eq!(got.totals.edges_at_level, 1, "while the level still has it");
    }

    fn declaration(name: &str) -> engram_graph::Declaration {
        engram_graph::Declaration {
            name: name.to_owned(),
            kind: engram_graph::Kind::Function,
            line: 1,
        }
    }

    #[test]
    fn the_symbol_level_has_contains_and_imports_edges_and_nothing_else() {
        let base = base_with(&["a.rs", "b.rs"], &[], 0, false);
        let mut named = edge("a.rs", "b.rs");
        named.symbols = vec!["beta".to_owned()];
        let all = vec![named];

        let mut declarations = BTreeMap::new();
        declarations.insert("b.rs".to_owned(), vec![declaration("beta")]);

        let got = graph_from(&GraphInputs {
            declarations,
            derivation: Some(Derivation::nothing()),
            ..inputs(
                &base,
                &all,
                Level::Symbol,
                Some(NodeId::File("b.rs".to_owned())),
            )
        })
        .unwrap();

        let kinds: BTreeSet<&str> = got.edges.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            ["contains", "imports"].into_iter().collect::<BTreeSet<_>>()
        );
        assert!(
            got.edges
                .iter()
                .all(|e| !(e.from.starts_with("sym:") && e.to.starts_with("sym:"))),
            "a symbol-to-symbol edge would be a call graph, which this product does not build"
        );
        let imports = got.edges.iter().find(|e| e.kind == "imports").unwrap();
        assert_eq!(imports.from, "file:a.rs");
        assert_eq!(imports.to, "sym:b.rs#beta");
        assert!(
            got.notes
                .iter()
                .any(|n| n.blind_spot.contains("not a call graph")),
            "and the statement travels with the answer"
        );
        assert!(got.derivation.is_some(), "the symbol level reads blobs");
    }

    #[test]
    fn the_three_levels_that_read_nothing_carry_no_ledger() {
        let base = tree();
        let all = edges();
        for level in [Level::Repo, Level::Module, Level::File] {
            let got = graph_from(&inputs(&base, &all, level, None)).unwrap();
            assert!(
                got.derivation.is_none(),
                "{}: nothing was derived, which is the honest statement",
                got.level
            );
        }
    }

    #[test]
    fn an_incomplete_import_graph_is_stated_at_every_level() {
        let base = base_with(&["a.rs"], &[], 0, true);
        let got = graph_from(&inputs(&base, &[], Level::File, None)).unwrap();
        assert!(
            got.notes
                .iter()
                .any(|n| n.subject == "import edges" && n.derived_from.contains("running")),
            "an empty graph during a scan is not an empty graph"
        );
    }

    #[test]
    fn the_node_order_is_deterministic() {
        let base = tree();
        let all = edges();
        let once = graph_from(&inputs(&base, &all, Level::File, None)).unwrap();
        let twice = graph_from(&inputs(&base, &all, Level::File, None)).unwrap();
        assert_eq!(
            once.nodes.iter().map(|n| n.id.clone()).collect::<Vec<_>>(),
            twice.nodes.iter().map(|n| n.id.clone()).collect::<Vec<_>>()
        );
        let ids: Vec<&str> = once.nodes.iter().map(|n| n.id.as_str()).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(
            ids, sorted,
            "sorted by wire id, so the client's layout is pure"
        );
    }

    #[test]
    fn a_capped_edge_set_reports_truncation_and_totals_count_every_edge() {
        // H2: the totals said "edges at this level in this repository" while counting only the
        // capped load.
        let base = tree();
        let all = edges();
        let capped = cap_edges(all.clone(), 1, &base);
        assert!(capped.truncated);
        assert_eq!(capped.kept.len(), 1);
        assert_eq!(capped.dropped_stale, 0);
        assert!(
            !cap_edges(all.clone(), 2, &base).truncated,
            "exactly the cap is not a cut"
        );

        let got = graph_from(&GraphInputs {
            edges_truncated: capped.truncated,
            edge_limit: 1,
            full_edges: Some(&all),
            ..inputs(&base, &capped.kept, Level::File, None)
        })
        .unwrap();
        assert_eq!(
            got.totals.edges_at_level, 2,
            "every edge, not the capped one"
        );
        assert_eq!(
            got.totals.edges_returned, 1,
            "while only the capped one is drawn"
        );
        assert!(got.edges_truncated);
        assert_eq!(got.edge_limit_applied, 1);
        let note = got
            .notes
            .iter()
            .find(|n| n.derived_from.contains("the first 1 import edges"))
            .expect("a capped graph must say so");
        assert!(
            note.derived_from.contains("totals"),
            "{}",
            note.derived_from
        );

        let whole = graph_from(&inputs(&base, &all, Level::File, None)).unwrap();
        assert!(!whole.edges_truncated);
        assert!(
            !whole
                .notes
                .iter()
                .any(|n| n.derived_from.contains("import edges in (from_path")),
            "an uncapped graph carries no cap note"
        );
    }

    #[test]
    fn an_edge_whose_endpoint_left_the_tree_is_counted_not_hidden() {
        let base = tree();
        let mut all = edges();
        all.push(edge("crates/a/src/gone.rs", "crates/a/src/lib.rs"));
        all.sort_by(|a, b| (&a.from, &a.to).cmp(&(&b.from, &b.to)));
        let capped = cap_edges(all, 10, &base);
        assert_eq!(capped.dropped_stale, 1);
        assert_eq!(capped.kept.len(), 2);
        let got = graph_from(&GraphInputs {
            edges_dropped_stale: capped.dropped_stale,
            ..inputs(&base, &capped.kept, Level::File, None)
        })
        .unwrap();
        assert_eq!(got.edges_dropped_stale, 1);
    }

    #[test]
    fn a_truncated_symbol_lookup_is_stated_as_the_importer_cap() {
        // The symbol level loads only the edges into its declared files (edges_into), so a cut
        // there is the importer lookup's and its totals are not claimed to count every edge.
        let base = base_with(&["a.rs", "b.rs"], &[], 0, false);
        let mut named = edge("a.rs", "b.rs");
        named.symbols = vec!["beta".to_owned()];
        let into = vec![named];
        let mut declarations = BTreeMap::new();
        declarations.insert("b.rs".to_owned(), vec![declaration("beta")]);
        let got = graph_from(&GraphInputs {
            declarations,
            derivation: Some(Derivation::nothing()),
            edges_truncated: true,
            edge_limit: 1,
            ..inputs(
                &base,
                &into,
                Level::Symbol,
                Some(NodeId::File("b.rs".to_owned())),
            )
        })
        .unwrap();
        assert!(got.edges_truncated);
        assert!(got.edges.iter().any(|e| e.to == "sym:b.rs#beta"));
        assert!(got.notes.iter().any(|n| n.subject == "import names"));
        assert!(
            !got.notes
                .iter()
                .any(|n| n.derived_from.contains("every edge in this repository")),
            "the symbol level does not recount its totals"
        );
    }

    #[test]
    fn a_budget_stopped_symbol_level_says_its_totals_are_lower_bounds() {
        let base = base_with(&["a.rs", "b.rs"], &[], 0, false);
        let mut declarations = BTreeMap::new();
        declarations.insert("b.rs".to_owned(), vec![declaration("beta")]);
        let mut stopped = Derivation {
            files_needed: 2,
            files_read: 1,
            files_over_budget: 1,
            budget_files: 1,
            budget_exhausted: true,
            ..Derivation::default()
        };
        stopped.settle();
        let file = Some(NodeId::File("b.rs".to_owned()));
        let build = |ledger: Derivation, truncated: bool| {
            graph_from(&GraphInputs {
                declarations: declarations.clone(),
                derivation: Some(ledger),
                edges_truncated: truncated,
                ..inputs(&base, &[], Level::Symbol, file.clone())
            })
            .unwrap()
        };
        assert!(build(stopped.clone(), false).totals.lower_bound);
        assert!(
            build(Derivation::nothing(), true).totals.lower_bound,
            "a cut importer lookup leaves the symbol totals short too"
        );
        assert!(!build(Derivation::nothing(), false).totals.lower_bound);

        // The repo, module and file levels count every edge, so they are never lower bounds.
        for level in [Level::Repo, Level::Module, Level::File] {
            let got = graph_from(&GraphInputs {
                edges_truncated: true,
                ..inputs(&base, &[], level, None)
            })
            .unwrap();
            assert!(!got.totals.lower_bound, "{}", got.level);
        }
    }

    #[test]
    fn the_bounds_are_the_documented_ones() {
        assert_eq!(DEFAULT_LIMIT, 2_000);
        assert_eq!(MAX_LIMIT, 5_000);
        assert_eq!(DEFAULT_DEPTH, 1);
        assert_eq!(MAX_DEPTH, 4);
    }
}
