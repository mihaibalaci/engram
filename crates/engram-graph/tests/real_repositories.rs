//! The scanner and resolver against real source trees.
//!
//! Unit tests prove the rules on fixtures chosen to exercise them. This file points the whole
//! thing at actual repositories and asks a different question: on code nobody wrote for the
//! benefit of this crate, does it find real edges, and does it find *only* real edges.
//!
//! The second half matters more. A resolver that misses imports costs a warning; one that
//! invents them promotes a guess to "depends on" in front of a destructive operation. So every
//! test here checks a specific known-true edge and then asserts that nothing resolved to a file
//! that does not exist.

use std::collections::BTreeSet;
use std::path::Path;

use engram_graph::{Edge, FileSet, Lang, edges_from};

/// Walk a directory into a `FileSet`, skipping anything a build produced.
fn collect(root: &Path) -> (FileSet, Vec<(String, String)>) {
    let mut files = FileSet::new();
    let mut sources = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if matches!(
                    name.as_str(),
                    ".git" | "target" | "node_modules" | ".venv" | "__pycache__" | "dist" | "build"
                ) {
                    continue;
                }
                stack.push(path);
                continue;
            }
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            files.insert(rel.clone());
            if Lang::of(&rel).is_some()
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                sources.push((rel, text));
            }
        }
    }
    (files, sources)
}

/// Crate name to root directory, from every `Cargo.toml` in the tree.
///
/// The same one declared fact the daemon reads: a manifest's `name`, paired with the directory
/// holding the `lib.rs` or `main.rs` beside it.
fn crate_roots(root: &Path, files: &FileSet) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if !matches!(name.as_str(), ".git" | "target" | "node_modules") {
                    stack.push(path);
                }
                continue;
            }
            if name != "Cargo.toml" {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some(crate_name) = text
                .lines()
                .map(str::trim)
                .find_map(|l| l.strip_prefix("name = "))
                .map(|v| v.trim().trim_matches('"').to_owned())
            else {
                continue;
            };
            let rel_dir = path
                .parent()
                .and_then(|p| p.strip_prefix(root).ok())
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let src = if rel_dir.is_empty() {
                "src".to_owned()
            } else {
                format!("{rel_dir}/src")
            };
            if files.contains(&format!("{src}/lib.rs")) || files.contains(&format!("{src}/main.rs"))
            {
                out.push((crate_name, src));
            }
        }
    }
    out
}

fn all_edges(root: &Path, go_module: Option<&str>) -> (FileSet, Vec<Edge>) {
    let (mut files, sources) = collect(root);
    if let Some(m) = go_module {
        files = files.with_go_module(m);
    }
    for (name, dir) in crate_roots(root, &files) {
        files = files.with_crate_root(&name, dir);
    }
    let mut edges = Vec::new();
    for (path, text) in &sources {
        edges.extend(edges_from(path, text, &files));
    }
    (files, edges)
}

/// The invariant that makes a scanner acceptable in place of a parser.
fn assert_every_edge_lands_on_a_real_file(files: &FileSet, edges: &[Edge]) {
    for e in edges {
        assert!(
            files.contains(&e.to),
            "edge {} -> {} points at a file that does not exist",
            e.from,
            e.to
        );
        assert!(
            files.contains(&e.from),
            "edge from a file that does not exist: {}",
            e.from
        );
        assert_ne!(e.from, e.to, "self-edge on {}", e.from);
    }
}

#[test]
fn engrams_own_source_tree() {
    // The repository this crate lives in: a Rust workspace with eight members, which exercises
    // the nearest-crate-root rule that a single-crate fixture cannot.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    assert!(root.join("Cargo.toml").is_file(), "expected the workspace root");

    let (files, edges) = all_edges(&root, None);
    assert_every_edge_lands_on_a_real_file(&files, &edges);

    assert!(
        edges.len() > 40,
        "a workspace this size should yield plenty of edges, got {}",
        edges.len()
    );

    let has = |from: &str, to: &str| {
        edges
            .iter()
            .any(|e| e.from == from && e.to == to)
    };

    // `mod` declarations in the daemon's entry point. These are the highest-confidence form
    // and the easiest to get wrong, because they depend on the module-root layout rule.
    assert!(
        has("crates/engramd/src/main.rs", "crates/engramd/src/engine.rs"),
        "mod engine; should resolve"
    );
    assert!(
        has("crates/engramd/src/main.rs", "crates/engramd/src/repo.rs"),
        "mod repo; should resolve"
    );
    // A `mod` pointing at a directory module rather than a sibling file.
    assert!(
        has(
            "crates/engramd/src/main.rs",
            "crates/engramd/src/adapters/mod.rs"
        ),
        "mod adapters; should resolve to adapters/mod.rs"
    );

    // Cross-member edges, which are where most of a workspace's real coupling lives and which
    // only appear once the manifests have been read.
    assert!(
        edges.iter().any(|e| {
            crate_of(&e.from) == Some("engramd") && crate_of(&e.to) == Some("engram-core")
        }),
        "the daemon uses engram_core types; that is a real dependency on a real file"
    );

    // A crate nobody declared stays external. `std::` and `serde::` have no root to resolve
    // against, so they cannot produce an edge however they are spelled.
    assert!(
        !edges.iter().any(|e| e.to.starts_with("std/")
            || e.to.contains("/serde")
            || e.to.starts_with("serde")),
        "a third-party crate must never become a file edge"
    );
}

/// Which workspace member a path belongs to, if any.
fn crate_of(path: &str) -> Option<&str> {
    path.strip_prefix("crates/")?.split('/').next()
}

#[test]
fn a_python_package_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };

    // A `src/` layout with relative and absolute imports, third-party imports, and a docstring
    // containing example code.
    write("src/app/__init__.py", "");
    write(
        "src/app/api.py",
        "\"\"\"Example:\n\n    import requests\n\n\"\"\"\nimport os\nimport requests\nfrom . import models\nfrom .store import Store\nfrom app.util import helper\n",
    );
    write("src/app/models.py", "from .store import Store\n");
    write("src/app/store.py", "import sqlite3\n");
    write("src/app/util.py", "def helper(): pass\n");

    let (files, edges) = all_edges(root, None);
    assert_every_edge_lands_on_a_real_file(&files, &edges);

    let from_api: BTreeSet<&str> = edges
        .iter()
        .filter(|e| e.from == "src/app/api.py")
        .map(|e| e.to.as_str())
        .collect();
    assert_eq!(
        from_api,
        BTreeSet::from([
            "src/app/__init__.py",
            "src/app/models.py",
            "src/app/store.py",
            "src/app/util.py",
        ]),
        "os, sqlite3, requests and the docstring example must all be absent"
    );
}

#[test]
fn a_typescript_project() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };

    write(
        "src/app.ts",
        "import React from 'react';\nimport { load } from './store';\nimport type { User } from './types';\nimport { fmt } from '../shared/fmt.js';\nimport './app.css';\nexport * from './util';\n",
    );
    write("src/store.ts", "import { db } from './db';\n");
    write("src/types.ts", "export interface User { id: string }\n");
    write("src/util.ts", "export const u = 1;\n");
    write("src/db/index.ts", "export const db = null;\n");
    write("src/app.css", "body {}\n");
    write("shared/fmt.ts", "export const fmt = (s: string) => s;\n");

    let (files, edges) = all_edges(root, None);
    assert_every_edge_lands_on_a_real_file(&files, &edges);

    let from_app: BTreeSet<&str> = edges
        .iter()
        .filter(|e| e.from == "src/app.ts")
        .map(|e| e.to.as_str())
        .collect();
    assert_eq!(
        from_app,
        BTreeSet::from(["src/store.ts", "src/types.ts", "src/util.ts", "shared/fmt.ts"]),
        "react is external; a .css import is not a scanned language"
    );

    // A directory import resolving through its index file.
    assert!(
        edges
            .iter()
            .any(|e| e.from == "src/store.ts" && e.to == "src/db/index.ts"),
        "./db should resolve to db/index.ts"
    );
}

#[test]
fn a_go_module() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };

    write("go.mod", "module github.com/me/proj\n\ngo 1.22\n");
    write(
        "main.go",
        "package main\n\nimport (\n\t\"fmt\"\n\t\"github.com/me/proj/internal/store\"\n\t\"github.com/other/dep/pkg\"\n)\n\nfunc main() { fmt.Println(store.X) }\n",
    );
    write("internal/store/store.go", "package store\n\nvar X = 1\n");
    write("internal/store/query.go", "package store\n");
    write("internal/store/store_test.go", "package store\n");

    let (files, edges) = all_edges(root, Some("github.com/me/proj"));
    assert_every_edge_lands_on_a_real_file(&files, &edges);

    let from_main: BTreeSet<&str> = edges
        .iter()
        .filter(|e| e.from == "main.go")
        .map(|e| e.to.as_str())
        .collect();
    assert_eq!(
        from_main,
        BTreeSet::from(["internal/store/query.go", "internal/store/store.go"]),
        "a package import covers its files but not its tests, and external modules are out"
    );
}

#[test]
fn a_tree_with_no_resolvable_imports_yields_nothing_rather_than_noise() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("main.py"),
        "import os\nimport sys\nimport numpy as np\nfrom django.db import models\n",
    )
    .unwrap();

    let (files, edges) = all_edges(root, None);
    assert_every_edge_lands_on_a_real_file(&files, &edges);
    assert!(
        edges.is_empty(),
        "every import here is third-party: {edges:?}"
    );
}
