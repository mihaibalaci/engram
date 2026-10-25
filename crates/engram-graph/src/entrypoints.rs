//! Entry points, content flags, and the three confidence tiers a dead-code **candidate** can
//! reach.
//!
//! # Two independent pieces
//!
//! An **exclusion** says a file is reached by something other than an import — it is a binary
//! target, a test, a generated file, a package's declared `main`. An excluded file is not a
//! candidate at all. A **tier** says how much confidence a candidate deserves, and the honest
//! fourth state, [`Tier::Unclassified`], says this request could not tell.
//!
//! # No blob is read here, and the signature is the guarantee
//!
//! [`exclusion_for`] and [`tier_for`] take [`ContentFlags`] rather than file content. The caller
//! reads blobs, under its own budget, for the page it is about to return — which is at most a few
//! hundred files rather than every file in the tree. Four of the five decisions need no content
//! at all: candidacy is SQL, path-shape exclusion is a string test, manifest-declared exclusion
//! reads manifests only, and the "never scanned" tier is SQL plus an extension test. Only the
//! `a`/`b` refinement needs the file, and only for paths that have already survived the rest.
//!
//! # Phrasing, which is part of the design
//!
//! The words `unused`, `safe to delete` and `dead` never appear unqualified. These are
//! *candidates*: dynamic reachability — reflection, a plugin registry, a framework naming
//! convention — is exactly what an import graph cannot see, which is why even tier `a` is a
//! candidate and never a verdict. There is no deletion action anywhere in this crate and no call
//! that could serve one.

use std::collections::{BTreeMap, BTreeSet};

use crate::Lang;
use crate::manifests::{self, ManifestFacts, ManifestKind, ParseFailure};

/// Why a file is reached by something other than an import, and therefore not a candidate.
///
/// Each variant is a *named rule*, so the view can list excluded files with the rule that fired
/// rather than an unexplained absence.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Exclusion {
    RustMain,
    RustLib,
    RustBuildScript,
    RustBinDir,
    /// A `path` declared in a `[[bin]]`, `[[example]]`, `[[bench]]` or `[[test]]` table. Carries
    /// the target so the reason reads "declared as `[[bin]]` engramd".
    RustManifestTarget(String),
    RustTestsDir,
    RustExamplesDir,
    RustBenchesDir,
    JsPackageMain,
    JsPackageModule,
    JsPackageBrowser,
    /// `types` / `typings`.
    JsPackageTypes,
    JsPackageBin,
    JsPackageExports,
    JsIndexAtPackageRoot,
    JsTestFile,
    JsConfigFile,
    PyInit,
    PyMain,
    PyConftest,
    PySetup,
    PyTestFile,
    /// A `[project.scripts]`, `[project.gui-scripts]`, `[project.entry-points.*]` or
    /// `[tool.poetry.scripts]` target, carrying the script name.
    PyManifestScript(String),
    GoPackageMain,
    GoTestFile,
    GoCmdDir,
    /// A generated-file banner in the first [`GENERATED_WINDOW`] bytes, carrying the marker found.
    GeneratedMarker(&'static str),
}

impl Exclusion {
    /// The wire token. Stable, and distinct per rule, so the UI can key a label off it.
    #[must_use]
    pub const fn token(&self) -> &'static str {
        match self {
            Self::RustMain => "rust_main",
            Self::RustLib => "rust_lib",
            Self::RustBuildScript => "rust_build_script",
            Self::RustBinDir => "rust_bin_dir",
            Self::RustManifestTarget(_) => "rust_manifest_target",
            Self::RustTestsDir => "rust_tests_dir",
            Self::RustExamplesDir => "rust_examples_dir",
            Self::RustBenchesDir => "rust_benches_dir",
            Self::JsPackageMain => "js_package_main",
            Self::JsPackageModule => "js_package_module",
            Self::JsPackageBrowser => "js_package_browser",
            Self::JsPackageTypes => "js_package_types",
            Self::JsPackageBin => "js_package_bin",
            Self::JsPackageExports => "js_package_exports",
            Self::JsIndexAtPackageRoot => "js_index_at_package_root",
            Self::JsTestFile => "js_test_file",
            Self::JsConfigFile => "js_config_file",
            Self::PyInit => "py_init",
            Self::PyMain => "py_main",
            Self::PyConftest => "py_conftest",
            Self::PySetup => "py_setup",
            Self::PyTestFile => "py_test_file",
            Self::PyManifestScript(_) => "py_manifest_script",
            Self::GoPackageMain => "go_package_main",
            Self::GoTestFile => "go_test_file",
            Self::GoCmdDir => "go_cmd_dir",
            Self::GeneratedMarker(_) => "generated_marker",
        }
    }

    /// The sentence the view shows beside the excluded file.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::RustMain => "a binary crate root: Cargo builds it as an entry point".to_owned(),
            Self::RustLib => "a library crate root: Cargo builds it as an entry point".to_owned(),
            Self::RustBuildScript => "a Cargo build script, run at build time".to_owned(),
            Self::RustBinDir => "in src/bin, which Cargo auto-discovers as a binary".to_owned(),
            Self::RustManifestTarget(target) => format!("declared as {target}"),
            Self::RustTestsDir => "a Cargo-discovered integration test target".to_owned(),
            Self::RustExamplesDir => "a Cargo-discovered example target".to_owned(),
            Self::RustBenchesDir => "a Cargo-discovered benchmark target".to_owned(),
            Self::JsPackageMain => "package.json main".to_owned(),
            Self::JsPackageModule => "package.json module".to_owned(),
            Self::JsPackageBrowser => "package.json browser".to_owned(),
            Self::JsPackageTypes => "package.json types".to_owned(),
            Self::JsPackageBin => "package.json bin".to_owned(),
            Self::JsPackageExports => "package.json exports".to_owned(),
            Self::JsIndexAtPackageRoot => {
                "an index file at a package root, which a directory import resolves to".to_owned()
            }
            Self::JsTestFile => "a test file, run by a test runner rather than imported".to_owned(),
            Self::JsConfigFile => "a tool configuration file, loaded by name".to_owned(),
            Self::PyInit => "a package __init__, imported by importing the package".to_owned(),
            Self::PyMain => "a __main__ module, run with python -m".to_owned(),
            Self::PyConftest => "a pytest conftest, loaded by the test runner".to_owned(),
            Self::PySetup => "a setup.py, run by the packaging tool".to_owned(),
            Self::PyTestFile => "a test file, collected by the test runner".to_owned(),
            Self::PyManifestScript(name) => format!("declared as the script {name}"),
            Self::GoPackageMain => "package main, which is a program entry point".to_owned(),
            Self::GoTestFile => "a Go test file, run by go test".to_owned(),
            Self::GoCmdDir => "under cmd/, the Go convention for program entry points".to_owned(),
            Self::GeneratedMarker(marker) => {
                format!("generated: the file says {marker} near its top")
            }
        }
    }
}

/// Tree-wide manifest facts, with every declared entry point already resolved to a tree path.
///
/// Entry-point exclusion is a **tree-wide** question, not a per-manifest one: a `[[bin]]` path in
/// `crates/engramd/Cargo.toml` is relative to that manifest's directory and `package.json`'s
/// `exports` leaves are relative to theirs. One manifest's facts cannot express that, and the
/// resolve-relative-to-the-manifest-directory step needs a home. This is it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeFacts {
    /// Every manifest read, keyed by its tree path, in path order.
    pub manifests: Vec<(String, ManifestFacts)>,
    /// Declared entry points, resolved against their own manifest's directory and **confirmed
    /// present in the tree**. Resolve-or-drop: a declared path that is not in the tree is dropped
    /// and counted, never excluded on faith.
    pub entry_paths: BTreeMap<String, Exclusion>,
    pub entry_paths_dropped: u32,
    /// Crate name -> the `src` directory it names, gated on a `lib.rs` or `main.rs` existing
    /// there. The gate is what keeps a stray or template manifest from inventing a resolution
    /// namespace.
    pub crate_roots: Vec<(String, String)>,
    pub go_module: Option<String>,
    /// Directories holding a manifest of any kind. Cargo's auto-discovered target directories are
    /// relative to one of these, so the set is computed once here rather than per classified path.
    pub manifest_dirs: BTreeSet<String>,
    /// Directories holding a `package.json`, which is what makes an `index.*` beside it an entry
    /// point rather than an ordinary module.
    pub package_dirs: BTreeSet<String>,
    pub failures: Vec<ParseFailure>,
}

/// Read every manifest in a tree and resolve what it declares.
///
/// `manifests` is `(tree path, text)` per manifest blob; `paths` is the tree's full path set,
/// used for the resolve-or-drop existence check. Pure: text and a path set in, facts out.
#[must_use]
pub fn tree_facts(manifests: &[(String, String)], paths: &BTreeSet<String>) -> TreeFacts {
    let mut out = TreeFacts::default();

    let mut ordered: Vec<(&String, &String)> = manifests.iter().map(|(p, t)| (p, t)).collect();
    ordered.sort_by(|a, b| a.0.cmp(b.0));

    for (path, text) in ordered {
        let Some(kind) = manifests::kind_of(path) else {
            continue;
        };
        let facts = manifests::parse(kind, path, text);
        let dir = manifests::parent_dir(path);
        out.manifest_dirs.insert(dir.to_owned());
        if kind == ManifestKind::PackageJson {
            out.package_dirs.insert(dir.to_owned());
        }

        out.failures.extend(facts.failures.iter().cloned());
        if let Some(module) = &facts.go_module
            && out.go_module.is_none()
        {
            out.go_module = Some(module.clone());
        }

        for (name, src) in &facts.crate_roots {
            // The existence gate, applied here because this is where the tree is known.
            let has_root = paths.contains(&format!("{src}/lib.rs"))
                || paths.contains(&format!("{src}/main.rs"));
            if has_root {
                out.crate_roots.push((name.clone(), src.clone()));
            }
        }

        for entry in &facts.entry_points {
            let candidate = match kind {
                // A Python script target is `pkg.mod:func`, so the module half becomes a path.
                ManifestKind::PyProjectToml => python_module_path(&entry.declared),
                _ => Some(entry.declared.clone()),
            };
            let resolved = candidate
                .as_deref()
                .and_then(|c| join_normalised(dir, c))
                .filter(|p| paths.contains(p));
            match resolved {
                Some(p) => {
                    out.entry_paths
                        .entry(p)
                        .or_insert_with(|| entry.exclusion.clone());
                }
                None => out.entry_paths_dropped += 1,
            }
        }

        out.manifests.push((path.clone(), facts));
    }

    out.crate_roots.sort();
    out.crate_roots.dedup();
    out
}

/// `pkg.mod:func` -> `pkg/mod.py`. `None` when the reference names no module.
fn python_module_path(declared: &str) -> Option<String> {
    let module = declared.split(':').next()?.trim();
    if module.is_empty() {
        return None;
    }
    Some(format!("{}.py", module.replace('.', "/")))
}

/// Join a manifest directory and a declared path, collapsing `.` and `..`.
///
/// `None` when the result escapes the tree root — a declared `../../x` is a manifest describing
/// something outside the repository, and excluding a path on that basis would be a guess.
#[must_use]
pub fn join_normalised(dir: &str, declared: &str) -> Option<String> {
    let declared = declared.trim();
    if declared.is_empty() || declared.contains('\0') {
        return None;
    }
    let declared = declared.replace('\\', "/");
    // An absolute declared path has no meaning inside a tree listing.
    if declared.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in dir.split('/').chain(declared.split('/')) {
        match segment {
            "" | "." => {}
            ".." => {
                // A `..` with nothing to pop escapes the tree root, which means the manifest is
                // describing something outside the repository.
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Bytes searched for the head-window content rules.
pub const GENERATED_WINDOW: usize = 512;

/// The generated-file markers, matched case-insensitively in the first [`GENERATED_WINDOW`] bytes.
///
/// A banner that is not near the top of the file is not a banner.
pub const GENERATED_MARKERS: [&str; 5] = [
    "@generated",
    "code generated by",
    "do not edit",
    "autogenerated",
    "this file was automatically generated",
];

/// Content-dependent facts, for **the paths this request actually read**.
///
/// Five sets rather than a struct per path, because the flags are sparse: a handful of generated
/// files and a few `cfg`-gated modules in a tree of thousands. `BTreeSet` keeps iteration order
/// deterministic.
///
/// `read` is the fifth set and the one that makes the type honest. A path in `read` and in none of
/// the flag sets was **looked at and found clean**; a path in neither was **never looked at**.
/// Without it, "not generated" and "not examined" would be the same value, which is the exact
/// defect this whole layer exists to avoid.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentFlags {
    read: BTreeSet<String>,
    go_package_main: BTreeSet<String>,
    generated: BTreeSet<String>,
    cfg_gated: BTreeSet<String>,
    cfg_test_only: BTreeSet<String>,
}

impl ContentFlags {
    /// Fold one file in. The only place the four window rules are implemented.
    ///
    /// | Flag | Window | Rule |
    /// |---|---|---|
    /// | `generated` | first 512 bytes | any [`GENERATED_MARKERS`] entry, case-insensitive |
    /// | `go_package_main` | first 512 bytes | first non-comment, non-blank line is `package main` |
    /// | `cfg_gated` | whole text | a line containing `#[cfg(`, `#[cfg_attr(`, `@pytest.mark` or `//go:build` |
    /// | `cfg_test_only` | whole text | an inner `#![cfg(test)]` before the first real item |
    ///
    /// The last two cannot be decided from the head: a `cfg` attribute sits on the item, and an
    /// item can be anywhere in the file.
    pub fn note_file(&mut self, path: &str, text: &str) {
        self.read.insert(path.to_owned());

        let head = head_bytes(text, GENERATED_WINDOW);
        let head_lower = head.to_ascii_lowercase();
        if GENERATED_MARKERS.iter().any(|m| head_lower.contains(*m)) {
            self.generated.insert(path.to_owned());
        }
        if first_code_line(head) == Some("package main") {
            self.go_package_main.insert(path.to_owned());
        }
        if text.lines().any(|l| {
            let t = l.trim_start();
            t.contains("#[cfg(")
                || t.contains("#[cfg_attr(")
                || t.contains("@pytest.mark")
                || t.starts_with("//go:build")
        }) {
            self.cfg_gated.insert(path.to_owned());
        }
        if is_cfg_test_only(text) {
            self.cfg_test_only.insert(path.to_owned());
        }
    }

    /// Whether this request read the file at all.
    ///
    /// The predicate that makes "looked at and clean" distinguishable from "never looked at", and
    /// the reason [`tier_for`] can return `Unclassified` instead of guessing.
    #[must_use]
    pub fn examined(&self, path: &str) -> bool {
        self.read.contains(path)
    }

    #[must_use]
    pub fn go_package_main(&self, path: &str) -> bool {
        self.go_package_main.contains(path)
    }

    #[must_use]
    pub fn generated(&self, path: &str) -> bool {
        self.generated.contains(path)
    }

    #[must_use]
    pub fn cfg_gated(&self, path: &str) -> bool {
        self.cfg_gated.contains(path)
    }

    #[must_use]
    pub fn cfg_test_only(&self, path: &str) -> bool {
        self.cfg_test_only.contains(path)
    }

    /// How many files were folded in. Published beside the tier counts so a reader can see how
    /// much of the page was actually examined.
    #[must_use]
    pub fn examined_count(&self) -> usize {
        self.read.len()
    }
}

/// The first `n` bytes of `text`, truncated at a character boundary.
fn head_bytes(text: &str, n: usize) -> &str {
    if text.len() <= n {
        return text;
    }
    let mut end = n;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The first line that is neither blank nor a comment.
fn first_code_line(text: &str) -> Option<&str> {
    let mut in_block = false;
    for raw in text.lines() {
        let line = raw.trim();
        if in_block {
            if let Some((_, after)) = line.split_once("*/") {
                in_block = false;
                let after = after.trim();
                if !after.is_empty() {
                    return Some(after);
                }
            }
            continue;
        }
        if line.is_empty() || line.starts_with("//") || line.starts_with('#') {
            continue;
        }
        if line.starts_with("/*") {
            if line.contains("*/") {
                continue;
            }
            in_block = true;
            continue;
        }
        return Some(line);
    }
    None
}

/// Whether a Rust file's entire content is test-only: an inner `#![cfg(test)]` appearing before
/// the first non-attribute, non-comment item.
fn is_cfg_test_only(text: &str) -> bool {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if line.starts_with("#![") {
            if line.replace(' ', "").contains("#![cfg(test)]") {
                return true;
            }
            continue;
        }
        if line.starts_with("#[") {
            continue;
        }
        // The first real item. A `#![cfg(test)]` after this point gates nothing file-wide.
        return false;
    }
    false
}

/// Directories a framework reaches by name rather than by import.
pub const FRAMEWORK_DIRS: [&str; 6] = [
    "migrations",
    "plugins",
    "handlers",
    "routes",
    "pages",
    "app",
];

/// Whether any directory component of `path` is a framework-convention directory.
#[must_use]
pub fn in_framework_dir(path: &str) -> bool {
    let Some((dir, _)) = path.rsplit_once('/') else {
        return false;
    };
    dir.split('/').any(|c| FRAMEWORK_DIRS.contains(&c))
}

/// Classify one path as an entry point, or `None` if nothing excludes it.
///
/// Pure: a [`TreeFacts::entry_paths`] lookup, path-shape rules, and membership tests against
/// [`ContentFlags`]. **No blob is read here** — the caller reads them, under budget, before
/// calling.
#[must_use]
pub fn exclusion_for(path: &str, facts: &TreeFacts, flags: &ContentFlags) -> Option<Exclusion> {
    // A manifest-declared target is the strongest statement available: the build system says
    // this file is an entry point.
    if let Some(rule) = facts.entry_paths.get(path) {
        return Some(rule.clone());
    }

    let name = path.rsplit('/').next().unwrap_or(path);

    match Lang::of(path) {
        Some(Lang::Rust) => {
            if name == "main.rs" {
                return Some(Exclusion::RustMain);
            }
            if name == "lib.rs" {
                return Some(Exclusion::RustLib);
            }
            if name == "build.rs" && facts.manifest_dirs.contains(manifests::parent_dir(path)) {
                return Some(Exclusion::RustBuildScript);
            }
            if let Some(rule) = rust_target_dir(path, &facts.manifest_dirs) {
                return Some(rule);
            }
            // A directory named `tests` at any depth. The whole-file `#![cfg(test)]` case is
            // deliberately **not** handled here: it is a tier-`b` condition in `tier_for`'s
            // decision order, which is where it carries its own reason.
            if path.split('/').any(|c| c == "tests") {
                return Some(Exclusion::RustTestsDir);
            }
        }
        Some(Lang::TypeScript) => {
            if js_test_file(name) {
                return Some(Exclusion::JsTestFile);
            }
            if js_config_file(name) {
                return Some(Exclusion::JsConfigFile);
            }
            if is_js_index(name) && facts.package_dirs.contains(manifests::parent_dir(path)) {
                return Some(Exclusion::JsIndexAtPackageRoot);
            }
            if path
                .split('/')
                .any(|c| c == "__tests__" || c == "__mocks__")
            {
                return Some(Exclusion::JsTestFile);
            }
        }
        Some(Lang::Python) => {
            match name {
                "__init__.py" => return Some(Exclusion::PyInit),
                "__main__.py" => return Some(Exclusion::PyMain),
                "conftest.py" => return Some(Exclusion::PyConftest),
                "setup.py" => return Some(Exclusion::PySetup),
                _ => {}
            }
            if py_test_file(name) || path.split('/').any(|c| c == "tests") {
                return Some(Exclusion::PyTestFile);
            }
        }
        Some(Lang::Go) => {
            if name.ends_with("_test.go") {
                return Some(Exclusion::GoTestFile);
            }
            if path.starts_with("cmd/") || path.split('/').any(|c| c == "cmd") {
                return Some(Exclusion::GoCmdDir);
            }
            if flags.go_package_main(path) {
                return Some(Exclusion::GoPackageMain);
            }
        }
        // An unscanned path reaches tier `c` on `tier_for`'s first condition, before any flag is
        // consulted, so there is nothing to exclude it from.
        None => return None,
    }

    // "Any scanned language", deliberately: asking this of every blob in a tree — images,
    // vendored bundles, markdown — would cost a full object decompression per file to decide a
    // flag that could not change the answer.
    if flags.generated(path) {
        return Some(Exclusion::GeneratedMarker("a generated-file banner"));
    }
    None
}

/// Cargo's auto-discovered target directories, relative to a manifest directory.
fn rust_target_dir(path: &str, manifest_dirs: &BTreeSet<String>) -> Option<Exclusion> {
    for dir in manifest_dirs {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let Some(rel) = path.strip_prefix(prefix.as_str()) else {
            continue;
        };
        if rel.starts_with("src/bin/") {
            return Some(Exclusion::RustBinDir);
        }
        if rel.starts_with("tests/") {
            return Some(Exclusion::RustTestsDir);
        }
        if rel.starts_with("examples/") {
            return Some(Exclusion::RustExamplesDir);
        }
        if rel.starts_with("benches/") {
            return Some(Exclusion::RustBenchesDir);
        }
    }
    None
}

fn is_js_index(name: &str) -> bool {
    let Some((stem, _)) = name.rsplit_once('.') else {
        return false;
    };
    stem == "index"
}

fn js_test_file(name: &str) -> bool {
    let without_ext = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    without_ext.ends_with(".test") || without_ext.ends_with(".spec")
}

fn js_config_file(name: &str) -> bool {
    let without_ext = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    without_ext.ends_with(".config")
}

fn py_test_file(name: &str) -> bool {
    name.starts_with("test_") || name.ends_with("_test.py")
}

/// Below this scanned share of a language's files, no file in that language reaches tier `a`.
pub const TIER_A_COVERAGE_MIN: u8 = 80;

/// Three confidence tiers and one honest fourth state.
///
/// `Unclassified` is **not** a tier and is never rendered as one: it means this request did not
/// establish enough to claim a tier. Its wire token is `null`, counted under `unclassified`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    A,
    B,
    C,
    Unclassified,
}

impl Tier {
    /// The wire token, or `None` for `Unclassified` — which serialises as `null` rather than as a
    /// fourth tier name.
    #[must_use]
    pub const fn token(self) -> Option<&'static str> {
        match self {
            Self::A => Some("a"),
            Self::B => Some("b"),
            Self::C => Some("c"),
            Self::Unclassified => None,
        }
    }

    /// The key this tier is counted under, including `Unclassified`.
    #[must_use]
    pub const fn count_key(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
            Self::C => "c",
            Self::Unclassified => "unclassified",
        }
    }
}

/// One classified candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub path: String,
    pub tier: Tier,
    /// The specific condition that produced the tier. Built from a `&'static str` per condition,
    /// so the strings live in one place.
    pub reason: String,
}

/// Everything [`tier_for`] needs, and nothing it does not.
///
/// Borrowed throughout, so tiering twenty thousand paths allocates only the candidates it
/// returns.
#[derive(Debug, Clone, Copy)]
pub struct TierFacts<'a> {
    /// The language recorded for this path in the scan table. `None` is a scan **miss**: the file
    /// was never looked at, which is a different ignorance from having no scanner.
    pub scanned: Option<&'a str>,
    /// Whether Engram has an import scanner for this path's extension at all. A `.java` file has
    /// none, and that gets its own reason text.
    pub has_scanner: bool,
    /// Scanned share of this path's language in the tree, 0..=100.
    pub language_coverage_pct: u8,
    /// The content flags for the paths this request read. No blob is read here.
    pub flags: &'a ContentFlags,
    /// The path sits under a framework-convention directory, so a framework may reach it by name.
    pub framework_dir: bool,
    /// Whether the repository's import graph is fully derived for the current scanner version.
    /// `false` while a full scan is running or while any file is stale or unscanned — and `false`
    /// makes every candidate `Unclassified`, because candidacy is a claim about a file's *inbound*
    /// edges, which other files' scans produce.
    pub import_graph_complete: bool,
    /// Every manifest in the tree was read and parsed. `false` keeps every candidate out of tier
    /// `a`: an entry point a failed manifest declares was never excluded, and its declaration may
    /// resolve anywhere in the tree.
    pub manifests_complete: bool,
}

const REASON_C_NO_SCANNER: &str = "never scanned, so there is no basis for a finding: Engram has no import scanner for this \
     file type";
const REASON_C_SCAN_MISS: &str =
    "never scanned, so there is no basis for a finding: this file has no scan record";
const REASON_UNCLASSIFIED_REDERIVING: &str =
    "the import graph is being re-derived; inbound edges for this file may not exist yet";
const REASON_UNCLASSIFIED_UNREAD: &str =
    "this request did not read the file; re-run to classify it";
const REASON_B_MANIFEST_FAILED: &str = "a manifest in this tree could not be read or parsed, so an entry point it declares may \
     not have been excluded";
const REASON_B_CFG_GATED: &str = "feature-gated: a cfg attribute means a build configuration this tool does not model may \
     reach it";
const REASON_B_CFG_TEST_ONLY: &str =
    "test-only: the whole file is behind #![cfg(test)], so a test build reaches it";
const REASON_B_GENERATED: &str =
    "generated: whatever produced it may reference it in a way this tool cannot see";
const REASON_B_FRAMEWORK_DIR: &str = "in a framework-convention directory, so a framework may reach it by name rather than by \
     import";
const REASON_B_LOW_COVERAGE: &str = "this language's import coverage in this tree is below 80%, so an importer may simply not \
     have been scanned";
const REASON_A: &str = "scanned, in a well-covered language, and nothing in this tree imports it — still a \
     candidate, because reflection and framework conventions are invisible to an import graph";

/// Tier one path.
///
/// `None` means **not a candidate**: it is excluded, or it has an inbound import edge. Both are
/// decided by the caller, which owns the edge data; this is a pure classification of a file
/// already known to be unreferenced and not an entry point.
///
/// Decision order, so the `a`/`b` split is not a judgement call:
///
/// 1. No scan record, or no scanner for the extension → **`c`**. First, so no flag is consulted
///    for a file Engram cannot read at all, and so this tier is unaffected by everything below it:
///    it is ignorance about *this* file rather than about its importers.
/// 2. The import graph is incomplete → **`Unclassified`**. Second, because no amount of knowledge
///    about this file repairs a missing *inbound* edge.
/// 3. The request did not read the file → **`Unclassified`**. Third, so every condition below can
///    trust that a `false` predicate means "looked and did not find".
/// 4. A failed manifest anywhere in the tree, then `cfg_gated`, then `cfg_test_only`, then
///    `generated`, then `framework_dir`, then coverage below [`TIER_A_COVERAGE_MIN`] → **`b`**,
///    with the **first** matching condition named.
/// 5. Otherwise **`a`**.
#[must_use]
pub fn tier_for(path: &str, facts: &TierFacts<'_>) -> Option<Candidate> {
    let candidate = |tier: Tier, reason: &str| {
        Some(Candidate {
            path: path.to_owned(),
            tier,
            reason: reason.to_owned(),
        })
    };

    if !facts.has_scanner {
        return candidate(Tier::C, REASON_C_NO_SCANNER);
    }
    if facts.scanned.is_none() {
        return candidate(Tier::C, REASON_C_SCAN_MISS);
    }
    if !facts.import_graph_complete {
        return candidate(Tier::Unclassified, REASON_UNCLASSIFIED_REDERIVING);
    }
    if !facts.flags.examined(path) {
        return candidate(Tier::Unclassified, REASON_UNCLASSIFIED_UNREAD);
    }
    if !facts.manifests_complete {
        return candidate(Tier::B, REASON_B_MANIFEST_FAILED);
    }
    if facts.flags.cfg_gated(path) {
        return candidate(Tier::B, REASON_B_CFG_GATED);
    }
    if facts.flags.cfg_test_only(path) {
        return candidate(Tier::B, REASON_B_CFG_TEST_ONLY);
    }
    if facts.flags.generated(path) {
        return candidate(Tier::B, REASON_B_GENERATED);
    }
    if facts.framework_dir {
        return candidate(Tier::B, REASON_B_FRAMEWORK_DIR);
    }
    if facts.language_coverage_pct < TIER_A_COVERAGE_MIN {
        return candidate(Tier::B, REASON_B_LOW_COVERAGE);
    }
    candidate(Tier::A, REASON_A)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AC-24's fixture tree: one manifest, the Cargo-discovered targets, a `cfg`-gated module, a
    /// file in a language with no scanner, and one genuinely unreferenced module.
    fn fixture() -> (TreeFacts, BTreeSet<String>) {
        let manifest = r#"
[package]
name = "thing"

[[bin]]
name = "helper"
path = "src/bin/helper.rs"
"#;
        let paths: BTreeSet<String> = [
            "Cargo.toml",
            "build.rs",
            "src/main.rs",
            "src/lib.rs",
            "src/bin/helper.rs",
            "src/gated.rs",
            "src/orphan.rs",
            "src/Widget.java",
            "tests/acceptance.rs",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let facts = tree_facts(&[("Cargo.toml".to_owned(), manifest.to_owned())], &paths);
        (facts, paths)
    }

    fn flags_for(entries: &[(&str, &str)]) -> ContentFlags {
        let mut flags = ContentFlags::default();
        for (path, text) in entries {
            flags.note_file(path, text);
        }
        flags
    }

    #[test]
    fn the_fixture_trees_entry_points_are_each_excluded_with_their_rule() {
        let (facts, _) = fixture();
        let flags = flags_for(&[
            ("src/gated.rs", "#[cfg(feature = \"x\")]\npub fn f() {}\n"),
            ("src/orphan.rs", "pub fn lonely() {}\n"),
        ]);

        let got = |p: &str| exclusion_for(p, &facts, &flags);
        assert_eq!(got("src/main.rs"), Some(Exclusion::RustMain));
        assert_eq!(got("src/lib.rs"), Some(Exclusion::RustLib));
        assert_eq!(got("build.rs"), Some(Exclusion::RustBuildScript));
        assert_eq!(
            got("src/bin/helper.rs"),
            Some(Exclusion::RustManifestTarget("[[bin]] helper".to_owned())),
            "a declared target beats the directory rule and names the target"
        );
        assert_eq!(got("tests/acceptance.rs"), Some(Exclusion::RustTestsDir));
        assert_eq!(
            got("src/Widget.java"),
            None,
            "an unscanned language is not excluded — it is tier c, which is a different claim"
        );
        assert_eq!(
            got("src/gated.rs"),
            None,
            "a cfg attribute is a tier-b condition, not an exclusion"
        );
        assert_eq!(got("src/orphan.rs"), None);

        // Every rule that fired explains itself.
        for p in [
            "src/main.rs",
            "src/lib.rs",
            "build.rs",
            "src/bin/helper.rs",
            "tests/acceptance.rs",
        ] {
            let reason = got(p).unwrap().reason();
            assert!(!reason.is_empty(), "{p}");
            assert!(!reason.contains("unused"), "{p}: {reason}");
        }
    }

    #[test]
    fn only_the_genuinely_unreferenced_module_reaches_tier_a() {
        let flags = flags_for(&[
            ("src/gated.rs", "pub fn f() {}\n#[cfg(test)]\nmod t {}\n"),
            ("src/orphan.rs", "pub fn lonely() {}\n"),
            ("src/Widget.java", "class Widget {}\n"),
        ]);
        let base = TierFacts {
            scanned: Some("rust"),
            has_scanner: true,
            language_coverage_pct: 100,
            flags: &flags,
            framework_dir: false,
            import_graph_complete: true,
            manifests_complete: true,
        };

        let orphan = tier_for("src/orphan.rs", &base).unwrap();
        assert_eq!(orphan.tier, Tier::A);
        assert!(orphan.reason.contains("candidate"), "{}", orphan.reason);

        let gated = tier_for("src/gated.rs", &base).unwrap();
        assert_eq!(gated.tier, Tier::B);
        assert!(gated.reason.contains("cfg"), "{}", gated.reason);

        let java = tier_for(
            "src/Widget.java",
            &TierFacts {
                scanned: None,
                has_scanner: false,
                ..base
            },
        )
        .unwrap();
        assert_eq!(java.tier, Tier::C);
        assert!(java.reason.contains("no import scanner"), "{}", java.reason);
    }

    #[test]
    fn incomplete_manifests_keep_a_candidate_out_of_tier_a() {
        // M3: a target declared only in a failed manifest lost its entry-point exclusion and
        // could reach tier a with no note.
        let flags = flags_for(&[("tool.js", "module.exports = 1;\n")]);
        let base = TierFacts {
            scanned: Some("typescript"),
            has_scanner: true,
            language_coverage_pct: 100,
            flags: &flags,
            framework_dir: false,
            import_graph_complete: true,
            manifests_complete: true,
        };
        assert_eq!(tier_for("tool.js", &base).unwrap().tier, Tier::A);

        let failed = TierFacts {
            manifests_complete: false,
            ..base
        };
        let got = tier_for("tool.js", &failed).unwrap();
        assert_eq!(got.tier, Tier::B);
        assert!(got.reason.contains("manifest"), "{}", got.reason);

        // Ignorance about the file itself still comes first.
        let unscanned = TierFacts {
            scanned: None,
            ..failed
        };
        assert_eq!(tier_for("tool.js", &unscanned).unwrap().tier, Tier::C);
    }

    #[test]
    fn the_decision_order_is_the_documented_one() {
        let flags = flags_for(&[(
            "src/migrations/0001.rs",
            "#[cfg(feature = \"pg\")]\npub fn up() {}\n",
        )]);

        // A scan miss wins over everything below it, including an incomplete import graph.
        let miss = TierFacts {
            scanned: None,
            has_scanner: true,
            language_coverage_pct: 100,
            flags: &flags,
            framework_dir: true,
            import_graph_complete: false,
            manifests_complete: true,
        };
        let c = tier_for("src/migrations/0001.rs", &miss).unwrap();
        assert_eq!(c.tier, Tier::C, "step 1 must precede step 2");

        // With a scan record, the incomplete graph wins over every content condition.
        let rederiving = TierFacts {
            scanned: Some("rust"),
            ..miss
        };
        let u = tier_for("src/migrations/0001.rs", &rederiving).unwrap();
        assert_eq!(u.tier, Tier::Unclassified);
        assert!(u.reason.contains("re-derived"), "{}", u.reason);

        // Complete graph: cfg_gated is named before framework_dir, and framework_dir before
        // coverage.
        let complete = TierFacts {
            import_graph_complete: true,
            manifests_complete: true,
            ..rederiving
        };
        let b = tier_for("src/migrations/0001.rs", &complete).unwrap();
        assert_eq!(b.tier, Tier::B);
        assert!(
            b.reason.contains("cfg"),
            "cfg must be named before the framework directory: {}",
            b.reason
        );

        let clean = flags_for(&[("src/migrations/0001.rs", "pub fn up() {}\n")]);
        let framework = TierFacts {
            flags: &clean,
            language_coverage_pct: 10,
            ..complete
        };
        let b = tier_for("src/migrations/0001.rs", &framework).unwrap();
        assert_eq!(b.tier, Tier::B);
        assert!(
            b.reason.contains("framework"),
            "the framework directory must be named before coverage: {}",
            b.reason
        );
    }

    #[test]
    fn coverage_one_below_the_floor_demotes_an_otherwise_clean_file() {
        let flags = flags_for(&[("src/orphan.rs", "pub fn lonely() {}\n")]);
        let at_floor = TierFacts {
            scanned: Some("rust"),
            has_scanner: true,
            language_coverage_pct: TIER_A_COVERAGE_MIN,
            flags: &flags,
            framework_dir: false,
            import_graph_complete: true,
            manifests_complete: true,
        };
        assert_eq!(tier_for("src/orphan.rs", &at_floor).unwrap().tier, Tier::A);

        let below = TierFacts {
            language_coverage_pct: TIER_A_COVERAGE_MIN - 1,
            ..at_floor
        };
        let demoted = tier_for("src/orphan.rs", &below).unwrap();
        assert_eq!(demoted.tier, Tier::B);
        assert!(demoted.reason.contains("below 80%"), "{}", demoted.reason);
    }

    #[test]
    fn an_incomplete_import_graph_unclassifies_what_would_be_a_or_b() {
        let gated = flags_for(&[
            ("src/orphan.rs", "pub fn lonely() {}\n"),
            ("src/gated.rs", "#[cfg(unix)]\npub fn f() {}\n"),
        ]);
        let incomplete = TierFacts {
            scanned: Some("rust"),
            has_scanner: true,
            language_coverage_pct: 100,
            flags: &gated,
            framework_dir: false,
            import_graph_complete: false,
            manifests_complete: true,
        };
        for p in ["src/orphan.rs", "src/gated.rs"] {
            let t = tier_for(p, &incomplete).unwrap();
            assert_eq!(t.tier, Tier::Unclassified, "{p}");
            assert!(t.reason.contains("re-derived"), "{p}: {}", t.reason);
        }
        // And a scan miss still reaches tier c, so step 1 genuinely precedes step 2.
        let miss = TierFacts {
            scanned: None,
            ..incomplete
        };
        assert_eq!(tier_for("src/orphan.rs", &miss).unwrap().tier, Tier::C);

        // The same facts with a complete graph do produce tier a.
        let complete = TierFacts {
            import_graph_complete: true,
            manifests_complete: true,
            ..incomplete
        };
        assert_eq!(tier_for("src/orphan.rs", &complete).unwrap().tier, Tier::A);
    }

    #[test]
    fn a_file_this_request_did_not_read_is_unclassified_and_never_a_or_b() {
        // The load-bearing case: this is the row a user would act on, and the only honest answer
        // when nothing read the file is that no tier can be claimed.
        let nothing = ContentFlags::default();
        let facts = TierFacts {
            scanned: Some("rust"),
            has_scanner: true,
            language_coverage_pct: 100,
            flags: &nothing,
            framework_dir: false,
            import_graph_complete: true,
            manifests_complete: true,
        };
        let t = tier_for("src/would_be_clean.rs", &facts).unwrap();
        assert_eq!(t.tier, Tier::Unclassified);
        assert!(t.reason.contains("did not read the file"), "{}", t.reason);
        assert_eq!(
            t.tier.token(),
            None,
            "Unclassified is not a tier on the wire"
        );
        assert_eq!(t.tier.count_key(), "unclassified");

        // Reading it is the only thing that changes.
        let read = flags_for(&[("src/would_be_clean.rs", "pub fn f() {}\n")]);
        let facts = TierFacts {
            flags: &read,
            ..facts
        };
        assert_eq!(
            tier_for("src/would_be_clean.rs", &facts).unwrap().tier,
            Tier::A
        );
    }

    #[test]
    fn tier_for_takes_no_file_content() {
        // A signature-level guarantee rather than a comment: `TierFacts` has no text field and no
        // reader, so no implementation of this function can read a blob. Asserted by constructing
        // the facts entirely from flags and a path.
        let flags = flags_for(&[("a.rs", "pub fn f() {}\n")]);
        let facts = TierFacts {
            scanned: Some("rust"),
            has_scanner: true,
            language_coverage_pct: 100,
            flags: &flags,
            framework_dir: false,
            import_graph_complete: true,
            manifests_complete: true,
        };
        // `TierFacts` is `Copy`, which it could not be if it owned file content.
        let copy = facts;
        assert_eq!(tier_for("a.rs", &copy).unwrap().tier, Tier::A);
    }

    // --- ContentFlags windows ----------------------------------------------

    #[test]
    fn a_generated_banner_is_only_a_banner_near_the_top() {
        let mut flags = ContentFlags::default();
        flags.note_file("top.rs", "// @generated by the thing\npub fn f() {}\n");
        assert!(flags.generated("top.rs"));

        let padded = format!("{}\n// @generated\n", "// padding\n".repeat(80));
        assert!(padded.find("@generated").unwrap() > 600);
        flags.note_file("late.rs", &padded);
        assert!(
            !flags.generated("late.rs"),
            "a banner 600 bytes in is not a banner"
        );
        assert!(
            flags.examined("late.rs"),
            "it was still read, which is what makes 'clean' meaningful"
        );
    }

    #[test]
    fn package_main_is_found_after_a_licence_block() {
        let mut flags = ContentFlags::default();
        flags.note_file(
            "cmd/serve/main.go",
            "// Copyright 2024 Someone\n// Licensed under Apache-2.0\n\npackage main\n\nfunc main() {}\n",
        );
        assert!(flags.go_package_main("cmd/serve/main.go"));

        flags.note_file("store/store.go", "package store\n\nfunc Get() {}\n");
        assert!(!flags.go_package_main("store/store.go"));
        assert!(flags.examined("store/store.go"));
    }

    #[test]
    fn a_cfg_attribute_on_the_last_line_is_still_found() {
        // The whole-text window, and the reason it is not the head window: a `cfg` attribute sits
        // on an item, and an item can be anywhere in the file.
        let mut flags = ContentFlags::default();
        let text = format!(
            "{}\n#[cfg(feature = \"late\")]\npub fn f() {{}}\n",
            "// x\n".repeat(300)
        );
        flags.note_file("late_cfg.rs", &text);
        assert!(flags.cfg_gated("late_cfg.rs"));

        flags.note_file("clean.rs", "pub fn f() {}\n");
        assert!(!flags.cfg_gated("clean.rs"));
    }

    #[test]
    fn an_inner_cfg_test_before_the_first_item_makes_the_whole_file_test_only() {
        let mut flags = ContentFlags::default();
        flags.note_file(
            "tests_only.rs",
            "//! helpers\n#![cfg(test)]\n\npub fn helper() {}\n",
        );
        assert!(flags.cfg_test_only("tests_only.rs"));

        // The same attribute after the first item gates nothing file-wide.
        flags.note_file("mixed.rs", "pub fn real() {}\n\n#[cfg(test)]\nmod t { }\n");
        assert!(!flags.cfg_test_only("mixed.rs"));
        assert!(
            flags.cfg_gated("mixed.rs"),
            "it is still cfg-gated, which is tier b"
        );
    }

    #[test]
    fn examined_separates_looked_at_and_clean_from_never_looked_at() {
        let mut flags = ContentFlags::default();
        flags.note_file("read.rs", "pub fn f() {}\n");
        assert!(flags.examined("read.rs"));
        assert!(!flags.generated("read.rs"));
        assert!(!flags.examined("never.rs"));
        assert!(
            !flags.generated("never.rs"),
            "the flag is false for both, which is exactly why `examined` has to exist"
        );
        assert_eq!(flags.examined_count(), 1);
    }

    #[test]
    fn the_pytest_marker_counts_as_a_gate() {
        let mut flags = ContentFlags::default();
        flags.note_file(
            "tests/thing.py",
            "import pytest\n\n@pytest.mark.skipif(True, reason=\"x\")\ndef test_thing():\n    pass\n",
        );
        assert!(flags.cfg_gated("tests/thing.py"));
    }

    #[test]
    fn a_go_build_constraint_counts_as_a_gate() {
        let mut flags = ContentFlags::default();
        flags.note_file("sys_linux.go", "//go:build linux\n\npackage sys\n");
        assert!(flags.cfg_gated("sys_linux.go"));
    }

    // --- tree_facts resolution ---------------------------------------------

    #[test]
    fn declared_entry_points_resolve_against_their_own_manifests_directory() {
        let root = "[package]\nname = \"root\"\n";
        let member =
            "[package]\nname = \"member\"\n\n[[bin]]\nname = \"m\"\npath = \"src/main.rs\"\n";
        let paths: BTreeSet<String> = [
            "Cargo.toml",
            "src/lib.rs",
            "crates/m/Cargo.toml",
            "crates/m/src/main.rs",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let facts = tree_facts(
            &[
                ("Cargo.toml".to_owned(), root.to_owned()),
                ("crates/m/Cargo.toml".to_owned(), member.to_owned()),
            ],
            &paths,
        );
        assert!(
            facts.entry_paths.contains_key("crates/m/src/main.rs"),
            "{:?}",
            facts.entry_paths
        );
        assert!(
            !facts.entry_paths.contains_key("src/main.rs"),
            "a member's [[bin]] must not exclude the root's path"
        );
        assert_eq!(facts.entry_paths_dropped, 0);
        assert_eq!(
            facts.crate_roots,
            vec![
                ("member".to_owned(), "crates/m/src".to_owned()),
                ("root".to_owned(), "src".to_owned()),
            ]
        );
    }

    #[test]
    fn a_declared_path_that_is_not_in_the_tree_is_dropped_and_counted() {
        // Resolve-or-drop, the same rule the import resolver already applies. Excluding a file on
        // the strength of a manifest line that points at nothing would be excluding on faith.
        let manifest =
            "[package]\nname = \"x\"\n\n[[bin]]\nname = \"gone\"\npath = \"src/bin/gone.rs\"\n";
        let paths: BTreeSet<String> = ["Cargo.toml", "src/lib.rs"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let facts = tree_facts(&[("Cargo.toml".to_owned(), manifest.to_owned())], &paths);
        assert!(facts.entry_paths.is_empty());
        assert_eq!(facts.entry_paths_dropped, 1);
    }

    #[test]
    fn a_crate_root_without_a_lib_or_main_is_not_registered() {
        // The gate that keeps a template manifest from inventing a resolution namespace.
        let manifest = "[package]\nname = \"template\"\n";
        let paths: BTreeSet<String> = ["Cargo.toml", "README.md"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let facts = tree_facts(&[("Cargo.toml".to_owned(), manifest.to_owned())], &paths);
        assert!(facts.crate_roots.is_empty());
    }

    #[test]
    fn a_python_script_target_maps_to_a_module_path_and_must_exist() {
        let manifest = "[project]\nname = \"thing\"\n\n[project.scripts]\nthing = \"thing.cli:main\"\nghost = \"nope.cli:main\"\n";
        let paths: BTreeSet<String> = ["pyproject.toml", "thing/cli.py", "thing/__init__.py"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let facts = tree_facts(
            &[("pyproject.toml".to_owned(), manifest.to_owned())],
            &paths,
        );
        assert_eq!(
            facts.entry_paths.get("thing/cli.py"),
            Some(&Exclusion::PyManifestScript("thing".to_owned()))
        );
        assert_eq!(facts.entry_paths_dropped, 1, "the ghost script is dropped");
    }

    #[test]
    fn a_declared_path_escaping_the_tree_is_refused() {
        assert_eq!(
            join_normalised("crates/m", "src/main.rs").as_deref(),
            Some("crates/m/src/main.rs")
        );
        assert_eq!(
            join_normalised("crates/m", "./src/main.rs").as_deref(),
            Some("crates/m/src/main.rs")
        );
        assert_eq!(
            join_normalised("crates/m", "../m2/src/main.rs").as_deref(),
            Some("crates/m2/src/main.rs")
        );
        assert_eq!(join_normalised("", "../outside.rs"), None);
        assert_eq!(join_normalised("crates/m", "../../../outside.rs"), None);
        assert_eq!(join_normalised("crates/m", "/etc/passwd"), None);
        assert_eq!(join_normalised("crates/m", ""), None);
    }

    #[test]
    fn javascript_and_python_conventions_are_recognised() {
        let pkg = r#"{ "name": "web", "main": "dist/index.js" }"#;
        let paths: BTreeSet<String> = [
            "web/package.json",
            "web/dist/index.js",
            "web/src/index.ts",
            "web/src/thing.test.ts",
            "web/vite.config.ts",
            "web/__tests__/helper.ts",
            "web/src/orphan.ts",
            "api/__init__.py",
            "api/__main__.py",
            "api/conftest.py",
            "api/test_views.py",
            "api/views_test.py",
            "api/tests/helper.py",
            "api/orphan.py",
            "svc/main_test.go",
            "cmd/serve/main.go",
            "svc/orphan.go",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let facts = tree_facts(&[("web/package.json".to_owned(), pkg.to_owned())], &paths);
        let flags = flags_for(&[("svc/orphan.go", "package svc\n\nfunc F() {}\n")]);
        let got = |p: &str| exclusion_for(p, &facts, &flags);

        assert_eq!(got("web/dist/index.js"), Some(Exclusion::JsPackageMain));
        assert_eq!(got("web/src/thing.test.ts"), Some(Exclusion::JsTestFile));
        assert_eq!(got("web/vite.config.ts"), Some(Exclusion::JsConfigFile));
        assert_eq!(got("web/__tests__/helper.ts"), Some(Exclusion::JsTestFile));
        assert_eq!(
            got("web/src/index.ts"),
            None,
            "an index file is only an entry point at a package root"
        );
        assert_eq!(got("web/src/orphan.ts"), None);

        assert_eq!(got("api/__init__.py"), Some(Exclusion::PyInit));
        assert_eq!(got("api/__main__.py"), Some(Exclusion::PyMain));
        assert_eq!(got("api/conftest.py"), Some(Exclusion::PyConftest));
        assert_eq!(got("api/test_views.py"), Some(Exclusion::PyTestFile));
        assert_eq!(got("api/views_test.py"), Some(Exclusion::PyTestFile));
        assert_eq!(got("api/tests/helper.py"), Some(Exclusion::PyTestFile));
        assert_eq!(got("api/orphan.py"), None);

        assert_eq!(got("svc/main_test.go"), Some(Exclusion::GoTestFile));
        assert_eq!(got("cmd/serve/main.go"), Some(Exclusion::GoCmdDir));
        assert_eq!(got("svc/orphan.go"), None);
    }

    #[test]
    fn an_index_at_a_package_root_is_an_entry_point() {
        let pkg = r#"{ "name": "web" }"#;
        let paths: BTreeSet<String> = ["web/package.json", "web/index.ts"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let facts = tree_facts(&[("web/package.json".to_owned(), pkg.to_owned())], &paths);
        assert_eq!(
            exclusion_for("web/index.ts", &facts, &ContentFlags::default()),
            Some(Exclusion::JsIndexAtPackageRoot)
        );
    }

    #[test]
    fn a_go_file_declaring_package_main_is_an_entry_point() {
        let flags = flags_for(&[("svc/tool.go", "package main\n\nfunc main() {}\n")]);
        assert_eq!(
            exclusion_for("svc/tool.go", &TreeFacts::default(), &flags),
            Some(Exclusion::GoPackageMain)
        );
    }

    #[test]
    fn a_generated_file_in_a_scanned_language_is_excluded_by_its_banner() {
        let flags = flags_for(&[(
            "src/proto.rs",
            "// Code generated by prost. DO NOT EDIT.\npub struct Msg;\n",
        )]);
        let rule = exclusion_for("src/proto.rs", &TreeFacts::default(), &flags).unwrap();
        assert_eq!(rule.token(), "generated_marker");
        assert!(rule.reason().contains("generated"));
    }

    #[test]
    fn every_exclusion_rule_has_a_distinct_token_and_a_non_empty_reason() {
        let all = [
            Exclusion::RustMain,
            Exclusion::RustLib,
            Exclusion::RustBuildScript,
            Exclusion::RustBinDir,
            Exclusion::RustManifestTarget("[[bin]] x".to_owned()),
            Exclusion::RustTestsDir,
            Exclusion::RustExamplesDir,
            Exclusion::RustBenchesDir,
            Exclusion::JsPackageMain,
            Exclusion::JsPackageModule,
            Exclusion::JsPackageBrowser,
            Exclusion::JsPackageTypes,
            Exclusion::JsPackageBin,
            Exclusion::JsPackageExports,
            Exclusion::JsIndexAtPackageRoot,
            Exclusion::JsTestFile,
            Exclusion::JsConfigFile,
            Exclusion::PyInit,
            Exclusion::PyMain,
            Exclusion::PyConftest,
            Exclusion::PySetup,
            Exclusion::PyTestFile,
            Exclusion::PyManifestScript("x".to_owned()),
            Exclusion::GoPackageMain,
            Exclusion::GoTestFile,
            Exclusion::GoCmdDir,
            Exclusion::GeneratedMarker("@generated"),
        ];
        let tokens: BTreeSet<&str> = all.iter().map(Exclusion::token).collect();
        assert_eq!(tokens.len(), all.len(), "two rules share a token");
        for rule in &all {
            assert!(!rule.reason().is_empty(), "{rule:?}");
        }
    }

    #[test]
    fn framework_directories_are_recognised_by_any_component() {
        assert!(in_framework_dir("src/migrations/0001.rs"));
        assert!(in_framework_dir("app/page.ts"));
        assert!(in_framework_dir("web/routes/index.ts"));
        assert!(!in_framework_dir("src/engine.rs"));
        assert!(
            !in_framework_dir("migrations"),
            "a bare file is not in a directory"
        );
    }
}
