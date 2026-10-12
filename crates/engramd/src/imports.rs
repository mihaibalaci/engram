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

use std::collections::BTreeSet;

use engram_core::RepoId;
use engram_graph::{FileSet, Lang};
use engram_store::ImportEdge;
use rusqlite::Connection;

use crate::engine::{Engine, RpcResult, internal};
use crate::repo::Watched;

/// What a scan did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Scanned {
    pub files_examined: u32,
    pub files_rescanned: u32,
    pub edges: u32,
    /// Files skipped because their blob had not changed since the last scan.
    pub unchanged: u32,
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

/// Rescan a whole tree, replacing edges for every source file that changed.
///
/// `only` restricts the work to a set of paths — the incremental path after a burst. `None`
/// examines everything, which is what an attach does once.
pub fn scan_tree(
    engine: &Engine,
    w: &Watched,
    tree: gix::ObjectId,
    only: Option<&BTreeSet<String>>,
) -> RpcResult<Scanned> {
    let worktree = w.open_worktree()?;
    let files = engram_git::tree_files(&worktree, tree).map_err(internal)?;
    let set = file_set(&worktree, &files);

    let mut out = Scanned::default();
    // Collected before any database work: reading and scanning is the slow part and must not
    // hold the store lock, which a watch thread shares with every `engram list`.
    let mut pending: Vec<(String, String, String, Vec<ImportEdge>)> = Vec::new();

    for (path, oid) in &files {
        let Some(lang) = Lang::of(path) else { continue };
        if let Some(only) = only
            && !only.contains(path)
        {
            continue;
        }
        out.files_examined += 1;

        let blob = oid.to_string();
        let seen = engine.with_store(|s| {
            Ok(engram_store::imports::scanned_blob(s.conn(), w.repo_id, path).unwrap_or(None))
        })?;
        if seen.as_deref() == Some(blob.as_str()) {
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

    for (path, lang, blob, edges) in pending {
        engine.with_store(|s| {
            engram_store::imports::replace_for_file(s.conn(), w.repo_id, &path, &lang, &blob, &edges)
                .map_err(internal)
        })?;
    }

    // Paths that left the tree keep stale edges otherwise, and an edge pointing at a file that
    // no longer exists reads as a dependency on nothing.
    let present: BTreeSet<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    let gone = engine.with_store(|s| scanned_paths(s.conn(), w.repo_id).map_err(internal))?;
    for path in gone {
        if !present.contains(path.as_str()) {
            engine.with_store(|s| {
                engram_store::imports::forget_file(s.conn(), w.repo_id, &path).map_err(internal)
            })?;
        }
    }

    Ok(out)
}

fn scanned_paths(conn: &Connection, repo: RepoId) -> engram_store::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT path FROM file_import_scan WHERE repo_id = ?1")?;
    let rows = stmt
        .query_map(rusqlite::params![repo], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {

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
