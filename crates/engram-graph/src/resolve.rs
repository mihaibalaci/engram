//! Turning an import specifier into a path in this repository.
//!
//! This is the part no grammar helps with, and the part that decides whether the crate is
//! useful. Each language resolves differently and each has fallbacks that matter in practice:
//! TypeScript's extension and `index` lookups, Python's package `__init__`, Rust's two-layout
//! module tree, Go's module prefix.
//!
//! # The one rule everything rests on
//!
//! **A specifier that does not land on a file in [`FileSet`] produces nothing.** No guessing, no
//! synthesising a plausible path, no partial credit. External packages, standard libraries,
//! build-tool aliases, mis-scanned lines and commented code all fail this test and are dropped.
//!
//! That is what lets a scanner stand in for a parser: the expensive failure for this feature is
//! a *wrong* edge, because it would promote a correlation to "depends on" on a confirmation
//! dialog in front of a destructive operation. A *missing* edge costs a warning nobody sees.
//! The design chooses to fail in the second direction every time.
//!
//! # No configuration is read
//!
//! No `tsconfig.json` path aliases, no `sys.path`, no build files beyond Go's module line.
//! A resolver that guesses at configuration invents edges, and an invented edge is the one
//! outcome worth avoiding. Aliased imports are simply missed, and the co-change signal is still
//! there to catch the coupling by other means.

use std::collections::BTreeSet;

use crate::{How, Import, Lang};

/// The paths that exist, which is what every resolution is checked against.
///
/// Repo-relative, `/`-separated, matching `file_change.path`.
#[derive(Debug, Default, Clone)]
pub struct FileSet {
    files: BTreeSet<String>,
    /// The `module` line from `go.mod`, when the repository has one. Go import paths are
    /// absolute and only resolvable against it; without it, Go imports are all external.
    go_module: Option<String>,
    /// Crate name (underscored, as it appears in a `use`) to the directory holding its root.
    ///
    /// Measured necessity rather than completeness for its own sake: scanning this workspace
    /// resolved 94 edges from 800 import statements, because in a Rust workspace most coupling
    /// is *between* members and `crate::` only ever reaches within one. Without this,
    /// `engram_core::RepoId` in the daemon — a real dependency on a real file — is invisible.
    ///
    /// Supplied by the caller from `Cargo.toml`, on the same footing as Go's module line: one
    /// declared fact read from a manifest, not an attempt to model a build system.
    crate_roots: std::collections::BTreeMap<String, String>,
}

impl FileSet {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }


    #[must_use]
    pub fn with_go_module(mut self, module: impl Into<String>) -> Self {
        let m = module.into();
        if !m.is_empty() {
            self.go_module = Some(m);
        }
        self
    }

    /// Register a crate by the name a `use` would spell, and the directory holding its root.
    ///
    /// `engram-core` is written `engram_core` in source, so the name is normalised here and the
    /// caller may pass either form.
    #[must_use]
    pub fn with_crate_root(mut self, name: &str, root_dir: impl Into<String>) -> Self {
        self.crate_roots
            .insert(name.replace('-', "_"), root_dir.into());
        self
    }

    #[must_use]
    pub fn crate_root_of(&self, name: &str) -> Option<&str> {
        self.crate_roots.get(name).map(String::as_str)
    }

    pub fn insert(&mut self, path: impl Into<String>) {
        self.files.insert(path.into());
    }

    #[must_use]
    pub fn contains(&self, path: &str) -> bool {
        self.files.contains(path)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    #[must_use]
    pub fn go_module(&self) -> Option<&str> {
        self.go_module.as_deref()
    }

    /// Files directly inside `dir`, not recursing. Used for Go, whose unit is the package.
    #[must_use]
    pub fn files_in(&self, dir: &str) -> Vec<&str> {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        self.files
            .range(prefix.clone()..)
            .take_while(|p| p.starts_with(&prefix))
            .filter(|p| !p[prefix.len()..].contains('/'))
            .map(String::as_str)
            .collect()
    }
}

impl<S: Into<String>> FromIterator<S> for FileSet {
    /// Build from a path list. The standard trait rather than an inherent `from_iter`, so
    /// `.collect()` works and nothing shadows a name readers already know.
    fn from_iter<I: IntoIterator<Item = S>>(paths: I) -> Self {
        Self {
            files: paths.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }
}

/// Every path an import resolves to, with how it was resolved.
///
/// Usually zero or one. Go returns several, because importing a package depends on all of its
/// files and there is no file-level information in the specifier.
#[must_use]
pub fn resolve(lang: Lang, from: &str, import: &Import, files: &FileSet) -> Vec<(String, How)> {
    match lang {
        Lang::TypeScript => typescript(from, &import.spec, files),
        Lang::Python => python(from, &import.spec, files),
        Lang::Rust => rust(from, import, files),
        Lang::Go => go(&import.spec, files),
    }
}

/// The directory part of a path, or `""` at the root.
fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

/// Collapse `.` and `..` segments. Returns `None` if it would escape the repository root.
fn normalise(path: &str) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                // A specifier climbing past the root is either not ours or malformed; either
                // way there is nothing in the tree to point at.
                out.pop()?;
            }
            s => out.push(s),
        }
    }
    Some(out.join("/"))
}

/// Try a base path with each of the language's extensions, then as a directory index.
fn try_file(base: &str, lang: Lang, files: &FileSet, index: &[&str]) -> Option<String> {
    // An explicit, recognised extension is taken as written.
    if let Some((_, ext)) = base.rsplit_once('.')
        && lang.extensions().contains(&ext)
        && files.contains(base)
    {
        return Some(base.to_owned());
    }
    for ext in lang.extensions() {
        let candidate = format!("{base}.{ext}");
        if files.contains(&candidate) {
            return Some(candidate);
        }
    }
    for stem in index {
        for ext in lang.extensions() {
            let candidate = format!("{base}/{stem}.{ext}");
            if files.contains(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// TypeScript / JavaScript
// ---------------------------------------------------------------------------

fn typescript(from: &str, spec: &str, files: &FileSet) -> Vec<(String, How)> {
    // Only relative specifiers are resolvable without reading build configuration. A bare
    // specifier is a package, and a `tsconfig` alias is configuration we deliberately do not
    // parse.
    if !spec.starts_with("./") && !spec.starts_with("../") {
        return Vec::new();
    }
    let Some(joined) = normalise(&format!("{}/{}", dir_of(from), spec)) else {
        return Vec::new();
    };

    // A specifier may carry a `.js` extension while the file on disk is `.ts`, which is the
    // normal shape of an ESM TypeScript project.
    let stripped = joined
        .strip_suffix(".js")
        .or_else(|| joined.strip_suffix(".mjs"))
        .unwrap_or(&joined);

    for base in [joined.as_str(), stripped] {
        if let Some(hit) = try_file(base, Lang::TypeScript, files, &["index"]) {
            return vec![(hit, How::Relative)];
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// Python
// ---------------------------------------------------------------------------

fn python(from: &str, spec: &str, files: &FileSet) -> Vec<(String, How)> {
    let dots = spec.chars().take_while(|c| *c == '.').count();
    let rest = &spec[dots..];
    let segments: Vec<&str> = rest.split('.').filter(|s| !s.is_empty()).collect();

    if dots > 0 {
        // Relative: one dot is the importing file's own package, each extra dot climbs one.
        let mut base = dir_of(from).to_owned();
        for _ in 1..dots {
            base = dir_of(&base).to_owned();
            if base.is_empty() {
                break;
            }
        }
        let joined = if segments.is_empty() {
            base.clone()
        } else {
            format!("{base}/{}", segments.join("/"))
        };
        let Some(joined) = normalise(&joined) else {
            return Vec::new();
        };
        // `from . import x` names the package itself, so its `__init__` is the dependency.
        if let Some(hit) = try_file(&joined, Lang::Python, files, &["__init__"]) {
            return vec![(hit, How::Relative)];
        }
        return Vec::new();
    }

    if segments.is_empty() {
        return Vec::new();
    }

    // Absolute. Which directories are on `sys.path` is a runtime property we refuse to guess
    // at, so every ancestor of the importing file is tried as a root, nearest first — which
    // covers a flat layout and a `src/` layout without reading any configuration. Anything
    // that matches nothing is a third-party or standard-library module and is dropped.
    let target = segments.join("/");
    let mut base = dir_of(from).to_owned();
    loop {
        let candidate = if base.is_empty() {
            target.clone()
        } else {
            format!("{base}/{target}")
        };
        if let Some(hit) = try_file(&candidate, Lang::Python, files, &["__init__"]) {
            return vec![(hit, How::Rooted)];
        }
        if base.is_empty() {
            break;
        }
        base = dir_of(&base).to_owned();
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// Rust
// ---------------------------------------------------------------------------

fn rust(from: &str, import: &Import, files: &FileSet) -> Vec<(String, How)> {
    if import.module_decl {
        return rust_mod(from, &import.spec, files)
            .map(|p| vec![(p, How::ModuleDecl)])
            .unwrap_or_default();
    }

    let spec = &import.spec;
    let segments: Vec<&str> = spec.split("::").filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return Vec::new();
    }

    // The three roots a path can be relative to. Anything else names an external crate or the
    // standard library and is not in this tree.
    let (base, rest): (String, &[&str]) = match segments[0] {
        "crate" => match crate_root(from, files) {
            Some(root) => (root, &segments[1..]),
            None => return Vec::new(),
        },
        "self" => (module_dir(from), &segments[1..]),
        "super" => {
            // Every consecutive `super` climbs one module, so they must all be consumed:
            // handling only the first turns `super::super::sibling` into a lookup for a
            // module literally named `super`.
            let levels = segments.iter().take_while(|s| **s == "super").count();
            let mut base = module_dir(from);
            for _ in 0..levels {
                base = dir_of(&base).to_owned();
            }
            (base, &segments[levels..])
        }
        // A sibling crate in the same workspace. This is where most of a Rust workspace's real
        // coupling lives, and it is only resolvable because the caller read the manifests —
        // same standing as Go's module line.
        name => match files.crate_root_of(name) {
            Some(root) => (root.to_owned(), &segments[1..]),
            // Otherwise a bare path may still name a *local* module: `use ids::SnapshotId` is
            // valid at a crate root and is the idiomatic form there, so skipping it lost the
            // symbol names on exactly the edges most worth narrowing. An external crate falls
            // through the same branch and resolves to nothing, because no file matches it.
            None => {
                for base in [module_dir(from), crate_root(from, files).unwrap_or_default()] {
                    for take in (1..=segments.len()).rev() {
                        let candidate = format!("{base}/{}", segments[..take].join("/"));
                        let Some(candidate) = normalise(&candidate) else {
                            continue;
                        };
                        if let Some(hit) = try_file(&candidate, Lang::Rust, files, &["mod"]) {
                            return vec![(hit, How::Rooted)];
                        }
                    }
                }
                return Vec::new();
            }
        },
    };

    if rest.is_empty() {
        // `use crate::...` with nothing after it, or `use super::*`.
        return Vec::new();
    }

    // Longest prefix wins, dropping trailing segments one at a time. A path names a module
    // followed by items inside it — `crate::engine::Engine` is `engine.rs` plus a type — and
    // only the module part corresponds to a file. Trying longest-first means a real submodule
    // is preferred over its parent.
    for take in (1..=rest.len()).rev() {
        let candidate = format!("{base}/{}", rest[..take].join("/"));
        let Some(candidate) = normalise(&candidate) else {
            continue;
        };
        if let Some(hit) = try_file(&candidate, Lang::Rust, files, &["mod"]) {
            return vec![(hit, How::Rooted)];
        }
    }

    // A sibling crate whose path named no submodule file: `engram_core::RepoId` is an item
    // re-exported from that crate's root, so the root is the dependency. Only for the
    // crate-name form — for `crate::`/`self::`/`super::` a path that resolves to nothing is
    // genuinely nothing, and falling back to the local root would attach a spurious edge to
    // every `lib.rs` in the tree.
    if files.crate_root_of(segments[0]).is_some() {
        for root in ["lib.rs", "main.rs"] {
            let candidate = format!("{base}/{root}");
            if files.contains(&candidate) {
                return vec![(candidate, How::Rooted)];
            }
        }
    }
    Vec::new()
}

/// Where a `mod name;` inside `from` puts its child.
///
/// Two layouts, and the distinction is the whole rule: a file that *is* a module root
/// (`lib.rs`, `main.rs`, `mod.rs`) has its children beside it; any other file has them in a
/// directory named after itself.
fn rust_mod(from: &str, name: &str, files: &FileSet) -> Option<String> {
    let dir = module_dir(from);
    let base = if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    };
    try_file(&base, Lang::Rust, files, &["mod"])
}

/// The directory that a file's child modules live in.
fn module_dir(from: &str) -> String {
    let dir = dir_of(from);
    let stem = from
        .rsplit_once('/')
        .map_or(from, |(_, f)| f)
        .trim_end_matches(".rs");
    if matches!(stem, "lib" | "main" | "mod") {
        dir.to_owned()
    } else if dir.is_empty() {
        stem.to_owned()
    } else {
        format!("{dir}/{stem}")
    }
}

/// The directory holding this file's crate root, found by walking up to a `lib.rs`/`main.rs`.
///
/// A workspace has several, so this must be the *nearest* one rather than a fixed `src/`:
/// resolving `crate::` in one member against another member's root would be a wrong edge
/// between two crates that do not depend on each other that way.
fn crate_root(from: &str, files: &FileSet) -> Option<String> {
    let mut dir = dir_of(from).to_owned();
    loop {
        for root in ["lib.rs", "main.rs"] {
            let candidate = if dir.is_empty() {
                root.to_owned()
            } else {
                format!("{dir}/{root}")
            };
            if files.contains(&candidate) {
                return Some(dir);
            }
        }
        if dir.is_empty() {
            return None;
        }
        dir = dir_of(&dir).to_owned();
    }
}

// ---------------------------------------------------------------------------
// Go
// ---------------------------------------------------------------------------

fn go(spec: &str, files: &FileSet) -> Vec<(String, How)> {
    let Some(module) = files.go_module() else {
        return Vec::new();
    };
    // Only imports inside this module are ours. Everything else is a dependency.
    let dir = if spec == module {
        String::new()
    } else if let Some(rest) = spec.strip_prefix(&format!("{module}/")) {
        rest.to_owned()
    } else {
        return Vec::new();
    };

    // Go's unit is the package, so the specifier names a directory and the dependency is on
    // every file in it. Coarser than the other languages, and reported as such via
    // `How::Package` rather than dressed up as a file-level fact.
    files
        .files_in(&dir)
        .into_iter()
        .filter(|p| p.ends_with(".go") && !p.ends_with("_test.go"))
        .map(|p| (p.to_owned(), How::Package))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Import, edges_from};

    fn imp(spec: &str) -> Import {
        Import {
            spec: spec.to_owned(),
            module_decl: false,
            names: BTreeSet::new(),
        }
    }

    fn decl(spec: &str) -> Import {
        Import {
            spec: spec.to_owned(),
            module_decl: true,
            names: BTreeSet::new(),
        }
    }

    // --- TypeScript ---------------------------------------------------------

    #[test]
    fn typescript_relative_specifiers_resolve() {
        let files = FileSet::from_iter([
            "web/app.ts",
            "web/util.ts",
            "web/sub/index.ts",
            "shared/types.ts",
            "web/styles.css",
        ]);
        let r = |spec: &str| resolve(Lang::TypeScript, "web/app.ts", &imp(spec), &files);

        assert_eq!(r("./util"), vec![("web/util.ts".into(), How::Relative)]);
        assert_eq!(
            r("../shared/types"),
            vec![("shared/types.ts".into(), How::Relative)]
        );
        // A directory resolves through its index file.
        assert_eq!(r("./sub"), vec![("web/sub/index.ts".into(), How::Relative)]);
        // An explicit extension is honoured when we recognise it.
        assert_eq!(r("./util.ts"), vec![("web/util.ts".into(), How::Relative)]);
    }

    #[test]
    fn a_js_specifier_resolves_to_the_typescript_source() {
        // The normal shape of an ESM TypeScript project: the import says `.js`, the file is
        // `.ts`. Failing here would miss essentially every import in such a codebase.
        let files = FileSet::from_iter(["web/app.ts", "web/util.ts"]);
        assert_eq!(
            resolve(Lang::TypeScript, "web/app.ts", &imp("./util.js"), &files),
            vec![("web/util.ts".into(), How::Relative)]
        );
    }

    #[test]
    fn bare_and_aliased_specifiers_are_dropped() {
        // External packages and `tsconfig` aliases. Inventing a path for either is exactly the
        // wrong edge this design exists to avoid.
        let files = FileSet::from_iter(["web/app.ts", "web/util.ts", "react.ts", "src/util.ts"]);
        for spec in ["react", "node:path", "@scope/pkg", "@/util", "~/util"] {
            assert!(
                resolve(Lang::TypeScript, "web/app.ts", &imp(spec), &files).is_empty(),
                "{spec} should not resolve"
            );
        }
    }

    #[test]
    fn a_specifier_pointing_at_nothing_resolves_to_nothing() {
        let files = FileSet::from_iter(["web/app.ts"]);
        assert!(resolve(Lang::TypeScript, "web/app.ts", &imp("./missing"), &files).is_empty());
    }

    #[test]
    fn a_specifier_escaping_the_repository_is_refused() {
        let files = FileSet::from_iter(["app.ts", "util.ts"]);
        assert!(
            resolve(Lang::TypeScript, "app.ts", &imp("../../outside/util"), &files).is_empty()
        );
    }

    // --- Python -------------------------------------------------------------

    #[test]
    fn python_relative_imports_resolve() {
        let files = FileSet::from_iter([
            "app/api.py",
            "app/models.py",
            "app/__init__.py",
            "app/sub/__init__.py",
            "shared/util.py",
        ]);
        let r = |spec: &str| resolve(Lang::Python, "app/api.py", &imp(spec), &files);

        assert_eq!(r(".models"), vec![("app/models.py".into(), How::Relative)]);
        // `from . import x` depends on the package itself.
        assert_eq!(r("."), vec![("app/__init__.py".into(), How::Relative)]);
        assert_eq!(r(".sub"), vec![("app/sub/__init__.py".into(), How::Relative)]);
        // Two dots climb out of `app/`.
        assert_eq!(
            r("..shared.util"),
            vec![("shared/util.py".into(), How::Relative)]
        );
    }

    #[test]
    fn python_absolute_imports_resolve_without_reading_sys_path() {
        // Both a flat layout and a `src/` layout, with no configuration consulted.
        let flat = FileSet::from_iter(["app/api.py", "app/models.py", "app/__init__.py"]);
        assert_eq!(
            resolve(Lang::Python, "app/api.py", &imp("app.models"), &flat),
            vec![("app/models.py".into(), How::Rooted)]
        );

        let src = FileSet::from_iter([
            "src/pkg/api.py",
            "src/pkg/models.py",
            "src/pkg/__init__.py",
        ]);
        assert_eq!(
            resolve(Lang::Python, "src/pkg/api.py", &imp("pkg.models"), &src),
            vec![("src/pkg/models.py".into(), How::Rooted)]
        );
    }

    #[test]
    fn python_third_party_imports_are_dropped() {
        let files = FileSet::from_iter(["app/api.py"]);
        for spec in ["os", "sys", "django.db", "numpy"] {
            assert!(
                resolve(Lang::Python, "app/api.py", &imp(spec), &files).is_empty(),
                "{spec} should not resolve"
            );
        }
    }

    // --- Rust ---------------------------------------------------------------

    #[test]
    fn rust_mod_declaration_finds_both_layouts() {
        // Children of a module root sit beside it; children of any other file sit in a
        // directory named after it. Getting this backwards resolves nothing in either layout.
        let files = FileSet::from_iter([
            "src/lib.rs",
            "src/engine.rs",
            "src/repo/mod.rs",
            "src/engine/inner.rs",
        ]);
        assert_eq!(
            resolve(Lang::Rust, "src/lib.rs", &decl("engine"), &files),
            vec![("src/engine.rs".into(), How::ModuleDecl)]
        );
        assert_eq!(
            resolve(Lang::Rust, "src/lib.rs", &decl("repo"), &files),
            vec![("src/repo/mod.rs".into(), How::ModuleDecl)]
        );
        // From a non-root file, the child is under a directory of the same name.
        assert_eq!(
            resolve(Lang::Rust, "src/engine.rs", &decl("inner"), &files),
            vec![("src/engine/inner.rs".into(), How::ModuleDecl)]
        );
    }

    #[test]
    fn rust_crate_paths_resolve_to_the_module_not_the_item() {
        // `crate::engine::Engine` is a file plus a type inside it. Only the file part exists.
        let files = FileSet::from_iter(["src/lib.rs", "src/engine.rs", "src/repo/mod.rs"]);
        assert_eq!(
            resolve(
                Lang::Rust,
                "src/main.rs",
                &imp("crate::engine::Engine"),
                &files
            ),
            vec![("src/engine.rs".into(), How::Rooted)]
        );
        assert_eq!(
            resolve(Lang::Rust, "src/lib.rs", &imp("crate::repo::Watched"), &files),
            vec![("src/repo/mod.rs".into(), How::Rooted)]
        );
    }

    #[test]
    fn rust_prefers_a_submodule_over_its_parent() {
        // Longest prefix first. `crate::a::b` must find `a/b.rs` rather than stopping at `a.rs`.
        let files = FileSet::from_iter(["src/lib.rs", "src/a.rs", "src/a/b.rs"]);
        assert_eq!(
            resolve(Lang::Rust, "src/lib.rs", &imp("crate::a::b"), &files),
            vec![("src/a/b.rs".into(), How::Rooted)]
        );
    }

    #[test]
    fn rust_self_and_super_resolve_relative_to_the_module() {
        let files = FileSet::from_iter([
            "src/lib.rs",
            "src/engine.rs",
            "src/engine/inner.rs",
            "src/sibling.rs",
        ]);
        assert_eq!(
            resolve(Lang::Rust, "src/engine.rs", &imp("self::inner"), &files),
            vec![("src/engine/inner.rs".into(), How::Rooted)]
        );
        assert_eq!(
            resolve(
                Lang::Rust,
                "src/engine/inner.rs",
                &imp("super::super::sibling"),
                &files
            ),
            vec![("src/sibling.rs".into(), How::Rooted)]
        );
    }

    #[test]
    fn rust_crates_outside_the_workspace_are_dropped() {
        // No manifest registered them, so there is no root to resolve against and no file in
        // this tree to point at.
        let files = FileSet::from_iter(["src/lib.rs", "serde/lib.rs"]);
        for spec in [
            "std::collections::HashMap",
            "serde::Serialize",
            "engram_core::RepoId",
        ] {
            assert!(
                resolve(Lang::Rust, "src/lib.rs", &imp(spec), &files).is_empty(),
                "{spec} should not resolve"
            );
        }
    }

    #[test]
    fn a_sibling_workspace_crate_resolves_once_its_manifest_is_known() {
        // The measured gap: in a workspace most coupling is between members, and `crate::`
        // never reaches it. 94 edges out of 800 imports before this.
        let files = FileSet::from_iter([
            "crates/app/src/lib.rs",
            "crates/core/src/lib.rs",
            "crates/core/src/ids.rs",
        ])
        .with_crate_root("engram-core", "crates/core/src");

        // A path naming a submodule resolves to that module's file.
        assert_eq!(
            resolve(
                Lang::Rust,
                "crates/app/src/lib.rs",
                &imp("engram_core::ids::RepoId"),
                &files
            ),
            vec![("crates/core/src/ids.rs".into(), How::Rooted)]
        );
        // An item re-exported from the crate root depends on the root.
        assert_eq!(
            resolve(
                Lang::Rust,
                "crates/app/src/lib.rs",
                &imp("engram_core::RepoId"),
                &files
            ),
            vec![("crates/core/src/lib.rs".into(), How::Rooted)]
        );
        // The dash form in the manifest and the underscore form in source are the same crate.
        assert!(files.crate_root_of("engram_core").is_some());
    }

    #[test]
    fn a_failed_crate_path_does_not_fall_back_to_the_local_root() {
        // The root fallback exists for sibling crates only. Applying it to `crate::` would
        // attach an edge to `lib.rs` from every unresolvable local path in the tree.
        let files = FileSet::from_iter(["src/lib.rs", "src/real.rs"]);
        assert!(
            resolve(Lang::Rust, "src/lib.rs", &imp("crate::nonexistent"), &files).is_empty()
        );
        assert!(resolve(Lang::Rust, "src/lib.rs", &imp("self::nope"), &files).is_empty());
    }

    #[test]
    fn rust_crate_resolves_against_the_nearest_root_in_a_workspace() {
        // A workspace has many crate roots. Resolving one member's `crate::` against another
        // member's root would invent an edge between crates that do not depend on each other.
        let files = FileSet::from_iter([
            "crates/a/src/lib.rs",
            "crates/a/src/thing.rs",
            "crates/b/src/lib.rs",
            "crates/b/src/thing.rs",
        ]);
        assert_eq!(
            resolve(
                Lang::Rust,
                "crates/b/src/lib.rs",
                &imp("crate::thing"),
                &files
            ),
            vec![("crates/b/src/thing.rs".into(), How::Rooted)],
            "must resolve within crate b, not crate a"
        );
    }

    // --- Go -----------------------------------------------------------------

    #[test]
    fn go_imports_inside_the_module_resolve_to_the_package_files() {
        let files = FileSet::from_iter([
            "main.go",
            "internal/store/store.go",
            "internal/store/query.go",
            "internal/store/store_test.go",
        ])
        .with_go_module("github.com/me/proj");

        let got = resolve(
            Lang::Go,
            "main.go",
            &imp("github.com/me/proj/internal/store"),
            &files,
        );
        assert_eq!(
            got,
            vec![
                ("internal/store/query.go".into(), How::Package),
                ("internal/store/store.go".into(), How::Package),
            ],
            "a package import depends on its files, and tests are not part of it"
        );
    }

    #[test]
    fn go_external_imports_and_a_missing_module_line_resolve_to_nothing() {
        let with = FileSet::from_iter(["main.go", "internal/x/x.go"])
            .with_go_module("github.com/me/proj");
        assert!(resolve(Lang::Go, "main.go", &imp("fmt"), &with).is_empty());
        assert!(
            resolve(Lang::Go, "main.go", &imp("github.com/other/proj/x"), &with).is_empty()
        );

        // Without go.mod every Go import is unresolvable, and that is the honest answer.
        let without = FileSet::from_iter(["main.go", "internal/x/x.go"]);
        assert!(
            resolve(
                Lang::Go,
                "main.go",
                &imp("github.com/me/proj/internal/x"),
                &without
            )
            .is_empty()
        );
    }

    #[test]
    fn files_in_does_not_recurse() {
        let files = FileSet::from_iter([
            "pkg/a.go",
            "pkg/b.go",
            "pkg/deep/c.go",
            "other/d.go",
        ]);
        assert_eq!(files.files_in("pkg"), vec!["pkg/a.go", "pkg/b.go"]);
        assert_eq!(files.files_in("pkg/deep"), vec!["pkg/deep/c.go"]);
    }

    // --- end to end ---------------------------------------------------------

    #[test]
    fn scanning_and_resolving_compose_into_edges() {
        let files = FileSet::from_iter([
            "src/lib.rs",
            "src/engine.rs",
            "src/repo/mod.rs",
            "src/helper.rs",
        ]);
        let source = "\
use std::collections::HashMap;
use crate::{engine::Engine, repo::Watched};
mod helper;
// use crate::disabled::Thing;
";
        let edges = edges_from("src/lib.rs", source, &files);
        let pairs: Vec<(&str, &str, How)> = edges
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str(), e.how))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("src/lib.rs", "src/engine.rs", How::Rooted),
                ("src/lib.rs", "src/helper.rs", How::ModuleDecl),
                ("src/lib.rs", "src/repo/mod.rs", How::Rooted),
            ],
            "std is external, the commented import is not an import"
        );
    }
}
