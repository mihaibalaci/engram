//! The node-id grammar, the four levels, and the aggregation the canvas labels its clusters
//! with.
//!
//! # Why the grammar lives in Rust
//!
//! The ids are produced by the daemon, written into a URL, read back out of one, and compared
//! against snapshot-tree paths. That is a parser, and a parser needs a test — of which there is
//! exactly one runner in this project, `cargo test`. So the grammar is defined and tested here
//! and the page never derives anything from an id's shape: it hands the string back and the
//! daemon says what level it names.
//!
//! # The grammar
//!
//! ```text
//! repo:
//! mod:<dir>            crates/engram-store/src      — a directory prefix, no trailing slash
//! file:<path>          crates/engram-store/src/imports.rs
//! sym:<path>#<name>    crates/engram-graph/src/levels.rs#NodeId
//! ```
//!
//! `sym:` splits at the **last** `#`. A repository path may legitimately contain `#`, so the
//! split point cannot be "find the `#`"; a symbol name containing one is therefore
//! unrepresentable and is rejected. That is the right way round: no language this crate extracts
//! from allows `#` in an identifier, while a `#` in a filename is merely unusual.
//!
//! # Modules are directories
//!
//! Engram has no build-system notion of a module and does not infer one. A "module" here is a
//! directory prefix of a snapshot-tree path, and the view says *directories* where it would be
//! tempting to say modules.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Which of the four zoom levels a node belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Repo,
    Module,
    File,
    Symbol,
}

impl Level {
    /// The wire token, which is also the accepted value of `--level` and `?level=`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Module => "module",
            Self::File => "file",
            Self::Symbol => "symbol",
        }
    }

    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        Some(match token {
            "repo" => Self::Repo,
            "module" => Self::Module,
            "file" => Self::File,
            "symbol" => Self::Symbol,
            _ => return None,
        })
    }

    /// Every level, in zoom order. The source the validation message is built from, so the
    /// accepted values cannot drift from the enum.
    pub const ALL: [Self; 4] = [Self::Repo, Self::Module, Self::File, Self::Symbol];
}

/// A node on the knowledge-graph canvas.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NodeId {
    Repo,
    /// A directory prefix, with no trailing slash.
    Module(String),
    File(String),
    Symbol {
        file: String,
        name: String,
    },
}

/// Why an id is not an id. One variant per rule, each naming the grammar it violated, because
/// "invalid node id" tells a caller nothing it can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdError {
    /// No `:` at all.
    MissingPrefix,
    /// A `:` with something before it that is not one of the four prefixes.
    UnknownPrefix,
    /// `mod:`, `file:` or `sym:` with nothing after the colon.
    EmptyBody,
    /// `sym:` with no `#` separating the path from the symbol name.
    SymbolMissingHash,
    /// `sym:<path>#` — a `#` with no name after it.
    SymbolNameEmpty,
    /// A path beginning with `/`. These ids are compared against snapshot-tree paths, which are
    /// always relative.
    PathLeadingSlash,
    /// A path containing `\`. Tree paths use `/`, and a backslash is either a Windows path that
    /// has not been normalised or an escape attempt.
    PathBackslash,
    /// A path containing a `..` segment.
    PathDotDot,
    /// A path containing a NUL byte.
    PathNul,
}

impl IdError {
    /// The message, naming the expected grammar. One place, so the CLI and the HTTP surface
    /// cannot disagree about what they accept.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::MissingPrefix => {
                "node id needs a prefix: repo:, mod:<dir>, file:<path> or sym:<path>#<name>"
            }
            Self::UnknownPrefix => "unknown node-id prefix; expected repo:, mod:, file: or sym:",
            Self::EmptyBody => {
                "node id has an empty body; expected mod:<dir>, file:<path> or sym:<path>#<name>"
            }
            Self::SymbolMissingHash => {
                "sym: needs a # separating the file path from the symbol name: sym:<path>#<name>"
            }
            Self::SymbolNameEmpty => "sym: has an empty symbol name; expected sym:<path>#<name>",
            Self::PathLeadingSlash => {
                "node-id paths are repository-relative and must not start with /"
            }
            Self::PathBackslash => "node-id paths use / and must not contain \\",
            Self::PathDotDot => "node-id paths must not contain a .. segment",
            Self::PathNul => "node-id paths must not contain a NUL byte",
        }
    }
}

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for IdError {}

/// Reject the path shapes that have no business in an id.
///
/// Defence in depth: these ids are only ever compared against the contents of a snapshot tree
/// and never joined to a filesystem path, so none of this can currently reach an `open`.
/// Rejecting at the boundary means a traversal-shaped id cannot reach any *later* code either.
fn check_path(p: &str) -> Result<(), IdError> {
    if p.is_empty() {
        return Err(IdError::EmptyBody);
    }
    if p.starts_with('/') {
        return Err(IdError::PathLeadingSlash);
    }
    if p.contains('\\') {
        return Err(IdError::PathBackslash);
    }
    if p.contains('\0') {
        return Err(IdError::PathNul);
    }
    if p.split('/').any(|seg| seg == "..") {
        return Err(IdError::PathDotDot);
    }
    Ok(())
}

impl NodeId {
    /// Parse a wire id.
    pub fn parse(s: &str) -> Result<Self, IdError> {
        let Some((prefix, body)) = s.split_once(':') else {
            return Err(IdError::MissingPrefix);
        };
        match prefix {
            "repo" => Ok(Self::Repo),
            "mod" => {
                check_path(body)?;
                Ok(Self::Module(body.trim_end_matches('/').to_owned()))
            }
            "file" => {
                check_path(body)?;
                Ok(Self::File(body.to_owned()))
            }
            "sym" => {
                if body.is_empty() {
                    return Err(IdError::EmptyBody);
                }
                // The LAST `#`: everything before it is the path, everything after is the name.
                let Some((file, name)) = body.rsplit_once('#') else {
                    return Err(IdError::SymbolMissingHash);
                };
                check_path(file)?;
                if name.is_empty() {
                    return Err(IdError::SymbolNameEmpty);
                }
                Ok(Self::Symbol {
                    file: file.to_owned(),
                    name: name.to_owned(),
                })
            }
            _ => Err(IdError::UnknownPrefix),
        }
    }

    /// The wire form. Round-trips through [`NodeId::parse`] for every value this can build.
    #[must_use]
    pub fn to_wire(&self) -> String {
        match self {
            Self::Repo => "repo:".to_owned(),
            Self::Module(d) => format!("mod:{d}"),
            Self::File(p) => format!("file:{p}"),
            Self::Symbol { file, name } => format!("sym:{file}#{name}"),
        }
    }

    /// The level this id names — which is how a deep link can carry only `?node=` and let the
    /// daemon decide the level, keeping this the only parser.
    #[must_use]
    pub const fn level(&self) -> Level {
        match self {
            Self::Repo => Level::Repo,
            Self::Module(_) => Level::Module,
            Self::File(_) => Level::File,
            Self::Symbol { .. } => Level::Symbol,
        }
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_wire())
    }
}

/// One directory prefix, with the counts the canvas labels a cluster with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    /// The directory, with no trailing slash.
    pub dir: String,
    /// How many path components deep: `crates` is 1, `crates/engram-graph` is 2.
    pub depth: usize,
    /// Files sitting directly in this directory.
    pub files_direct: u32,
    /// Files anywhere beneath it. **Repository-wide**, never a count of the page in hand — a
    /// cluster labelled with the page's own count describes the page and not the repository.
    pub files_total: u32,
    /// Immediate child directories.
    pub child_dirs: u32,
    /// Every node beneath: child directories at any depth plus the files under them.
    pub descendants_total: u32,
}

/// Every distinct directory prefix of `paths`, with its counts.
///
/// Sorted by `dir`, so the output order is the path order and not a hash order.
#[must_use]
pub fn modules(paths: &BTreeSet<String>) -> Vec<Module> {
    // files_total and descendants-of-directories are accumulated per prefix as the paths are
    // walked, so the whole thing is one pass plus the final assembly.
    let mut files_direct: BTreeMap<&str, u32> = BTreeMap::new();
    let mut files_total: BTreeMap<&str, u32> = BTreeMap::new();
    let mut dirs: BTreeSet<&str> = BTreeSet::new();

    for path in paths {
        for dir in ancestors(path) {
            dirs.insert(dir);
            *files_total.entry(dir).or_default() += 1;
        }
        if let Some((parent, _)) = path.rsplit_once('/') {
            *files_direct.entry(parent).or_default() += 1;
        }
    }

    // Child counts come from the directory set itself: a directory's immediate children are the
    // prefixes one component longer.
    let mut child_dirs: BTreeMap<&str, u32> = BTreeMap::new();
    let mut descendant_dirs: BTreeMap<&str, u32> = BTreeMap::new();
    for dir in &dirs {
        if let Some((parent, _)) = dir.rsplit_once('/') {
            *child_dirs.entry(parent).or_default() += 1;
        }
        for ancestor in ancestors(dir) {
            *descendant_dirs.entry(ancestor).or_default() += 1;
        }
    }

    dirs.iter()
        .map(|dir| Module {
            dir: (*dir).to_owned(),
            depth: dir.split('/').count(),
            files_direct: files_direct.get(dir).copied().unwrap_or(0),
            files_total: files_total.get(dir).copied().unwrap_or(0),
            child_dirs: child_dirs.get(dir).copied().unwrap_or(0),
            descendants_total: files_total.get(dir).copied().unwrap_or(0)
                + descendant_dirs.get(dir).copied().unwrap_or(0),
        })
        .collect()
}

/// Every directory prefix of a path, shortest first, excluding the path itself.
///
/// `a/b/c.rs` yields `a`, `a/b`. A path with no `/` yields nothing: it sits at the repository
/// root, which is the repo node and not a directory.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.char_indices()
        .filter(|(_, c)| *c == '/')
        .map(move |(i, _)| &path[..i])
}

/// The directory prefix of `path` at `depth` components, or `None` when the path is shallower
/// than that — a file at the root has no ancestor at depth 1.
#[must_use]
pub fn dir_at_depth(path: &str, depth: usize) -> Option<&str> {
    if depth == 0 {
        return None;
    }
    let mut end = None;
    let mut seen = 0usize;
    for (i, c) in path.char_indices() {
        if c == '/' {
            seen += 1;
            if seen == depth {
                end = Some(i);
                break;
            }
        }
    }
    end.map(|i| &path[..i])
}

/// An edge between two nodes at one level, with the number of underlying file edges it stands
/// for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LiftedEdge {
    pub from: NodeId,
    pub to: NodeId,
    /// Underlying file-import edges. A weight, not a confidence.
    pub weight: u32,
}

/// Lift file-level edges to the directory nodes at `depth`.
///
/// A file with no ancestor at that depth is lifted to **itself**, as a file node, so no edge is
/// lost by being shallow. Self-pairs — both endpoints inside the same directory — are dropped:
/// a box with an arrow to itself says nothing a reader can use, and the intra-directory coupling
/// is what zooming in is for.
#[must_use]
pub fn lift_edges(edges: &[(String, String)], depth: usize) -> Vec<LiftedEdge> {
    let mut weights: BTreeMap<(NodeId, NodeId), u32> = BTreeMap::new();
    for (from, to) in edges {
        let a = lift_one(from, depth);
        let b = lift_one(to, depth);
        if a == b {
            continue;
        }
        *weights.entry((a, b)).or_default() += 1;
    }
    weights
        .into_iter()
        .map(|((from, to), weight)| LiftedEdge { from, to, weight })
        .collect()
}

fn lift_one(path: &str, depth: usize) -> NodeId {
    match dir_at_depth(path, depth) {
        Some(dir) => NodeId::Module(dir.to_owned()),
        None => NodeId::File(path.to_owned()),
    }
}

/// One cluster the canvas draws in place of the nodes beneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cluster {
    pub id: NodeId,
    /// Files beneath this cluster, **repository-wide**. This is the number the label shows, and
    /// it is authored here rather than counted from whatever subset the client holds: a paginated
    /// level would otherwise label the same directory differently on page one and page two while
    /// looking entirely correct.
    pub files_total: u32,
}

/// Aggregate the file level up to directories at `depth`.
///
/// The invariant that makes a cluster label trustworthy: **the counts always sum to the total
/// number of files**, at every depth, because a file too shallow to have an ancestor at `depth`
/// becomes its own cluster rather than being dropped.
#[must_use]
pub fn aggregate_files(paths: &BTreeSet<String>, depth: usize) -> Vec<Cluster> {
    let mut counts: BTreeMap<NodeId, u32> = BTreeMap::new();
    for path in paths {
        *counts.entry(lift_one(path, depth)).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(id, files_total)| Cluster { id, files_total })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn edges(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    #[test]
    fn every_id_round_trips_through_its_wire_form() {
        let ids = [
            NodeId::Repo,
            NodeId::Module("crates/engram-store/src".to_owned()),
            NodeId::File("crates/engram-store/src/imports.rs".to_owned()),
            NodeId::Symbol {
                file: "crates/engram-graph/src/levels.rs".to_owned(),
                name: "NodeId".to_owned(),
            },
        ];
        for id in ids {
            let wire = id.to_wire();
            assert_eq!(NodeId::parse(&wire).unwrap(), id, "{wire}");
            assert_eq!(wire, id.to_string());
        }
    }

    #[test]
    fn the_level_comes_from_the_ids_own_prefix() {
        // This is what lets a deep link carry `?node=` and nothing else, keeping the Rust
        // parser the only parser.
        for (wire, level) in [
            ("repo:", Level::Repo),
            ("mod:crates/engram-graph", Level::Module),
            ("file:src/main.rs", Level::File),
            ("sym:src/main.rs#main", Level::Symbol),
        ] {
            assert_eq!(NodeId::parse(wire).unwrap().level(), level, "{wire}");
            assert_eq!(Level::parse(level.as_str()), Some(level));
        }
        assert_eq!(Level::ALL.len(), 4);
        assert_eq!(Level::parse("symbols"), None);
    }

    #[test]
    fn sym_splits_at_the_last_hash_so_a_path_may_contain_one() {
        let id = NodeId::parse("sym:a#b.rs#Thing").unwrap();
        assert_eq!(
            id,
            NodeId::Symbol {
                file: "a#b.rs".to_owned(),
                name: "Thing".to_owned(),
            }
        );
        assert_eq!(id.to_wire(), "sym:a#b.rs#Thing");
    }

    #[test]
    fn every_id_error_has_its_own_case_and_its_own_message() {
        let cases = [
            ("repo", IdError::MissingPrefix),
            ("", IdError::MissingPrefix),
            ("node:x", IdError::UnknownPrefix),
            ("mod:", IdError::EmptyBody),
            ("file:", IdError::EmptyBody),
            ("sym:", IdError::EmptyBody),
            ("sym:src/main.rs", IdError::SymbolMissingHash),
            ("sym:src/main.rs#", IdError::SymbolNameEmpty),
            ("file:/etc/passwd", IdError::PathLeadingSlash),
            ("mod:/abs", IdError::PathLeadingSlash),
            ("file:src\\main.rs", IdError::PathBackslash),
            ("file:../../etc/passwd", IdError::PathDotDot),
            ("mod:a/../b", IdError::PathDotDot),
            ("file:src/\0.rs", IdError::PathNul),
            ("sym:../x.rs#T", IdError::PathDotDot),
        ];
        let mut messages = BTreeSet::new();
        for (input, want) in cases {
            assert_eq!(NodeId::parse(input), Err(want), "{input:?}");
            messages.insert(want.message());
        }
        // Each rule says which rule it is, so a caller can fix the id rather than guess.
        assert_eq!(messages.len(), 9, "{messages:?}");
        for m in messages {
            assert!(!m.is_empty());
        }
    }

    #[test]
    fn a_trailing_slash_on_a_directory_is_normalised_away() {
        assert_eq!(
            NodeId::parse("mod:crates/engram-graph/").unwrap(),
            NodeId::Module("crates/engram-graph".to_owned())
        );
    }

    #[test]
    fn module_prefixes_are_every_distinct_directory() {
        let p = paths(&[
            "README.md",
            "crates/a/src/lib.rs",
            "crates/a/src/other.rs",
            "crates/b/src/lib.rs",
        ]);
        let mods = modules(&p);
        let names: Vec<&str> = mods.iter().map(|m| m.dir.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "crates",
                "crates/a",
                "crates/a/src",
                "crates/b",
                "crates/b/src"
            ]
        );

        let by = |d: &str| mods.iter().find(|m| m.dir == d).unwrap().clone();
        let crates = by("crates");
        assert_eq!(crates.depth, 1);
        assert_eq!(crates.files_direct, 0, "nothing sits directly in crates/");
        assert_eq!(crates.files_total, 3);
        assert_eq!(crates.child_dirs, 2);
        assert_eq!(
            crates.descendants_total, 7,
            "four directories beneath plus three files"
        );

        let a_src = by("crates/a/src");
        assert_eq!(a_src.files_direct, 2);
        assert_eq!(a_src.files_total, 2);
        assert_eq!(a_src.child_dirs, 0);
        assert_eq!(a_src.descendants_total, 2);
    }

    #[test]
    fn a_root_file_belongs_to_no_directory() {
        let mods = modules(&paths(&["README.md"]));
        assert!(mods.is_empty(), "{mods:?}");
    }

    #[test]
    fn edges_lift_to_directories_and_self_pairs_are_dropped() {
        let e = edges(&[
            ("crates/a/x.rs", "crates/b/y.rs"),
            ("crates/a/x.rs", "crates/b/z.rs"),
            ("crates/a/x.rs", "crates/a/w.rs"),
            ("crates/b/y.rs", "crates/a/x.rs"),
        ]);
        let lifted = lift_edges(&e, 2);
        assert_eq!(
            lifted,
            vec![
                LiftedEdge {
                    from: NodeId::Module("crates/a".to_owned()),
                    to: NodeId::Module("crates/b".to_owned()),
                    weight: 2,
                },
                LiftedEdge {
                    from: NodeId::Module("crates/b".to_owned()),
                    to: NodeId::Module("crates/a".to_owned()),
                    weight: 1,
                },
            ],
            "the intra-directory edge must be dropped and the two a->b edges merged"
        );
    }

    #[test]
    fn a_file_too_shallow_to_lift_stays_a_file_node() {
        let lifted = lift_edges(&edges(&[("main.rs", "crates/a/x.rs")]), 2);
        assert_eq!(lifted.len(), 1);
        assert_eq!(lifted[0].from, NodeId::File("main.rs".to_owned()));
        assert_eq!(lifted[0].to, NodeId::Module("crates/a".to_owned()));
    }

    #[test]
    fn dir_at_depth_is_bounded_by_the_paths_own_shape() {
        assert_eq!(dir_at_depth("a/b/c.rs", 1), Some("a"));
        assert_eq!(dir_at_depth("a/b/c.rs", 2), Some("a/b"));
        assert_eq!(dir_at_depth("a/b/c.rs", 3), None);
        assert_eq!(dir_at_depth("c.rs", 1), None);
        assert_eq!(dir_at_depth("a/b/c.rs", 0), None);
    }

    #[test]
    fn cluster_counts_sum_to_the_file_total_at_every_depth() {
        // The server half of the aggregation invariant: a cluster label is only trustworthy
        // because these numbers are repository-wide and total, whatever depth the canvas has
        // aggregated to and whichever page it is holding.
        let p = paths(&[
            "README.md",
            "crates/a/src/lib.rs",
            "crates/a/src/deep/nested/x.rs",
            "crates/a/tests/t.rs",
            "crates/b/src/lib.rs",
            "web/app.js",
        ]);
        let total = u32::try_from(p.len()).unwrap();
        for depth in 1..=6 {
            let clusters = aggregate_files(&p, depth);
            let sum: u32 = clusters.iter().map(|c| c.files_total).sum();
            assert_eq!(
                sum, total,
                "depth {depth} lost or invented files: {clusters:?}"
            );
        }
    }

    #[test]
    fn repeated_aggregation_preserves_the_total_and_the_module_totals_agree() {
        let p = paths(&[
            "crates/a/src/lib.rs",
            "crates/a/src/other.rs",
            "crates/a/tests/t.rs",
            "crates/b/src/lib.rs",
        ]);
        let total = u32::try_from(p.len()).unwrap();

        // Aggregating from the finest level upward, one step at a time, never changes the sum.
        let mut previous: Option<Vec<Cluster>> = None;
        for depth in (1..=3).rev() {
            let clusters = aggregate_files(&p, depth);
            assert_eq!(
                clusters.iter().map(|c| c.files_total).sum::<u32>(),
                total,
                "depth {depth}"
            );
            if let Some(prev) = &previous {
                assert!(
                    clusters.len() <= prev.len(),
                    "a coarser level cannot have more clusters"
                );
            }
            previous = Some(clusters);
        }

        // And the cluster count for a directory is the same number `modules` publishes as that
        // directory's `files_total`, so the canvas and the module level cannot disagree.
        let mods = modules(&p);
        for cluster in aggregate_files(&p, 2) {
            let NodeId::Module(dir) = &cluster.id else {
                continue;
            };
            let m = mods.iter().find(|m| &m.dir == dir).unwrap();
            assert_eq!(m.files_total, cluster.files_total, "{dir}");
        }
    }

    #[test]
    fn aggregating_an_empty_tree_is_empty_and_not_an_error() {
        assert!(aggregate_files(&BTreeSet::new(), 1).is_empty());
        assert!(modules(&BTreeSet::new()).is_empty());
        assert!(lift_edges(&[], 1).is_empty());
    }
}
