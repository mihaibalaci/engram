//! What a manifest **declares**: dependency names, verbatim version strings, entry points.
//!
//! # The whole claim, and its boundary
//!
//! `parse` is a pure function of `(path, text)`. It reports the names a manifest declares and
//! the version strings it spells, exactly as written. It does not resolve a dependency tree, does
//! not read a lock file, does not reach the network and has no vulnerability data — not as a
//! limitation to be lifted later, but because each of those is a package manager's job and a
//! half-built version of one would be worse than its absence.
//!
//! A dependency whose version cannot be determined is **listed, with its source stated and the
//! version shown as unknown**. It is never omitted and never invented: `version: Option<String>`
//! plus [`VersionSource`] is the type-level form of that rule.
//!
//! An unparsable manifest yields named [`ParseFailure`]s and the caller still succeeds. A miss,
//! never a wrong answer — the same trade the import scanner already makes.
//!
//! # Why the readers are hand-written
//!
//! This crate has no `serde` and cannot gain one. Two small readers are written instead, both
//! private, both deliberately subsets:
//!
//! - [`toml_lite`] understands `[table]` and `[[array.of.table]]` headers, `key = value` lines
//!   whose value is a basic or literal string, an integer, a boolean, an array of strings or a
//!   single-line inline table, and dotted keys such as `version.workspace = true`. Multi-line
//!   strings, datetimes and multi-line inline tables are **not** understood, and a line it cannot
//!   read becomes a `ParseFailure` naming the line rather than a guessed value.
//! - [`json_lite`] is a recursive-descent reader for the JSON value grammar with full string
//!   escape handling, a depth cap and an input cap. Exceeding either is a failure, not a panic
//!   and not a stack overflow.

use std::collections::{BTreeMap, BTreeSet};

use crate::entrypoints::Exclusion;

/// A manifest format this crate can read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ManifestKind {
    CargoToml,
    PackageJson,
    GoMod,
    RequirementsTxt,
    PyProjectToml,
}

impl ManifestKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CargoToml => "Cargo.toml",
            Self::PackageJson => "package.json",
            Self::GoMod => "go.mod",
            Self::RequirementsTxt => "requirements.txt",
            Self::PyProjectToml => "pyproject.toml",
        }
    }
}

/// Which dependency table a declaration came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DepKind {
    Runtime,
    Dev,
    Build,
    Optional,
    Peer,
}

impl DepKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Runtime => "runtime",
            Self::Dev => "dev",
            Self::Build => "build",
            Self::Optional => "optional",
            Self::Peer => "peer",
        }
    }
}

/// Where a version string came from — or why there is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VersionSource {
    /// Spelled out in this manifest.
    Literal,
    /// `workspace = true`, `workspace:*` — the version lives in another manifest and this crate
    /// does not follow it.
    WorkspaceInherited,
    GitSource,
    PathSource,
    /// Declared with no version and no recognised source.
    Unspecified,
    /// The declaration was present but could not be read.
    Unparsable,
}

impl VersionSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Literal => "literal",
            Self::WorkspaceInherited => "workspace_inherited",
            Self::GitSource => "git",
            Self::PathSource => "path",
            Self::Unspecified => "unspecified",
            Self::Unparsable => "unparsable",
        }
    }
}

/// One declared dependency.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Dependency {
    /// The name **as the manifest spells it**. A Cargo `package = "real-name"` rename keeps the
    /// declared key here and records the real name in `note`, because the declared key is what
    /// the manifest says and what a reader will search for.
    pub name: String,
    /// Verbatim declared version string. `None` means it could not be determined.
    pub version: Option<String>,
    pub version_source: VersionSource,
    pub kind: DepKind,
    /// The manifest path this came from.
    pub manifest: String,
    /// Anything else the declaration stated that the fields above cannot carry: an `// indirect`
    /// marker, a rename, a Python extras list, an environment marker.
    pub note: Option<String>,
}

/// A line, or a whole manifest, that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ParseFailure {
    pub manifest: String,
    pub line: Option<u32>,
    pub reason: String,
}

/// An entry point **as declared**, before resolution.
///
/// `tree_facts` turns these into tree paths by resolving `declared` against the manifest's own
/// directory and checking the result is in the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryPoint {
    /// The path or module reference exactly as the manifest spells it.
    pub declared: String,
    /// Which rule produced it, carried through to the "excluded because …" text.
    pub exclusion: Exclusion,
}

/// One manifest's declarations, relative to **its own** directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestFacts {
    pub dependencies: Vec<Dependency>,
    pub entry_points: Vec<EntryPoint>,
    /// `[package] name` -> the manifest-relative `src` directory it implies. A *candidate*: the
    /// `lib.rs`/`main.rs` existence gate is applied where the tree is known.
    pub crate_roots: Vec<(String, String)>,
    pub go_module: Option<String>,
    /// `-r other.txt` and friends. Recorded, never followed.
    pub references: Vec<String>,
    pub failures: Vec<ParseFailure>,
}

/// The manifest kind a tree path names, if any.
#[must_use]
pub fn kind_of(path: &str) -> Option<ManifestKind> {
    let name = path.rsplit('/').next().unwrap_or(path);
    Some(match name {
        "Cargo.toml" => ManifestKind::CargoToml,
        "package.json" => ManifestKind::PackageJson,
        "go.mod" => ManifestKind::GoMod,
        "requirements.txt" => ManifestKind::RequirementsTxt,
        "pyproject.toml" => ManifestKind::PyProjectToml,
        _ => return None,
    })
}

/// Read one manifest.
///
/// Pure: no I/O, no clock, no environment. The same text always yields the same facts, which is
/// what makes every fixture here deterministic without a repository.
#[must_use]
pub fn parse(kind: ManifestKind, path: &str, text: &str) -> ManifestFacts {
    match kind {
        ManifestKind::CargoToml => cargo(path, text),
        ManifestKind::PackageJson => package_json(path, text),
        ManifestKind::GoMod => go_mod(path, text),
        ManifestKind::RequirementsTxt => requirements(path, text),
        ManifestKind::PyProjectToml => pyproject(path, text),
    }
}

// --- Cargo.toml -------------------------------------------------------------

fn cargo(path: &str, text: &str) -> ManifestFacts {
    let doc = toml_lite::parse(text);
    let mut facts = ManifestFacts {
        failures: doc
            .failures
            .iter()
            .map(|(line, reason)| ParseFailure {
                manifest: path.to_owned(),
                line: Some(*line),
                reason: reason.clone(),
            })
            .collect(),
        ..ManifestFacts::default()
    };

    for section in &doc.sections {
        let header: Vec<&str> = section.path.iter().map(String::as_str).collect();
        let kind = match header.as_slice() {
            ["dependencies"] | ["workspace", "dependencies"] => Some(DepKind::Runtime),
            ["dev-dependencies"] | ["workspace", "dev-dependencies"] => Some(DepKind::Dev),
            ["build-dependencies"] | ["workspace", "build-dependencies"] => Some(DepKind::Build),
            // `[target.'cfg(unix)'.dependencies]` and its dev/build variants.
            ["target", _, rest] => match *rest {
                "dependencies" => Some(DepKind::Runtime),
                "dev-dependencies" => Some(DepKind::Dev),
                "build-dependencies" => Some(DepKind::Build),
                _ => None,
            },
            _ => None,
        };
        if let Some(kind) = kind {
            for (name, value) in group_dotted(section) {
                facts
                    .dependencies
                    .push(cargo_dependency(path, &name, &value, kind));
            }
            continue;
        }

        match header.as_slice() {
            ["package"] => {
                if let Some(toml_lite::Value::Str(name)) = section.get("name") {
                    // The `src` directory the crate name implies. A candidate only: the
                    // `lib.rs`/`main.rs` gate is applied where the tree is in hand, which is what
                    // keeps a template manifest from inventing a resolution namespace.
                    let dir = parent_dir(path);
                    let src = if dir.is_empty() {
                        "src".to_owned()
                    } else {
                        format!("{dir}/src")
                    };
                    facts.crate_roots.push((name.clone(), src));
                }
            }
            // The auto-discovered-target overrides. `name` is the target's name, which is what
            // the exclusion reason reads out; `path` is what gets resolved against the tree.
            ["bin"] | ["example"] | ["bench"] | ["test"] => {
                let target = match header[0] {
                    "bin" => "[[bin]]",
                    "example" => "[[example]]",
                    "bench" => "[[bench]]",
                    _ => "[[test]]",
                };
                let name = match section.get("name") {
                    Some(toml_lite::Value::Str(n)) => n.clone(),
                    _ => String::new(),
                };
                if let Some(toml_lite::Value::Str(p)) = section.get("path") {
                    facts.entry_points.push(EntryPoint {
                        declared: p.clone(),
                        exclusion: Exclusion::RustManifestTarget(format!("{target} {name}")),
                    });
                }
            }
            _ => {}
        }
    }

    facts.dependencies.sort();
    facts
}

/// Build one Cargo dependency from its declared value.
fn cargo_dependency(manifest: &str, name: &str, value: &DepValue, kind: DepKind) -> Dependency {
    let mut dep = Dependency {
        name: name.to_owned(),
        version: None,
        version_source: VersionSource::Unspecified,
        kind,
        manifest: manifest.to_owned(),
        note: None,
    };
    match value {
        DepValue::Str(s) => {
            dep.version = Some(s.clone());
            dep.version_source = VersionSource::Literal;
        }
        DepValue::Table(fields) => {
            let get = |k: &str| fields.get(k);
            if matches!(get("workspace"), Some(toml_lite::Value::Bool(true))) {
                dep.version_source = VersionSource::WorkspaceInherited;
            } else if let Some(toml_lite::Value::Str(v)) = get("version") {
                dep.version = Some(v.clone());
                dep.version_source = VersionSource::Literal;
            } else if get("git").is_some() {
                dep.version_source = VersionSource::GitSource;
            } else if get("path").is_some() {
                dep.version_source = VersionSource::PathSource;
            }
            if matches!(get("optional"), Some(toml_lite::Value::Bool(true))) {
                dep.kind = DepKind::Optional;
            }
            if let Some(toml_lite::Value::Str(real)) = get("package") {
                dep.note = Some(format!("renamed from {real}"));
            }
        }
        DepValue::Unreadable(reason) => {
            dep.version_source = VersionSource::Unparsable;
            dep.note = Some(reason.clone());
        }
    }
    dep
}

/// A dependency's declared value, with dotted keys already folded into the table form.
enum DepValue {
    Str(String),
    Table(BTreeMap<String, toml_lite::Value>),
    Unreadable(String),
}

/// Group a section's entries by their first key segment, folding `name.version = ...` dotted keys
/// and `name = { ... }` inline tables into one value per dependency name.
fn group_dotted(section: &toml_lite::Section) -> Vec<(String, DepValue)> {
    let mut out: BTreeMap<String, DepValue> = BTreeMap::new();
    for entry in &section.entries {
        let Some(first) = entry.key.first() else {
            continue;
        };
        if entry.key.len() == 1 {
            let value = match &entry.value {
                toml_lite::Value::Str(s) => DepValue::Str(s.clone()),
                toml_lite::Value::Table(fields) => DepValue::Table(fields.clone()),
                other => DepValue::Unreadable(format!(
                    "{first} is declared as {} rather than a version string or a table",
                    other.type_name()
                )),
            };
            out.insert(first.clone(), value);
        } else {
            // `serde.workspace = true`, `serde.version = "1"`.
            let slot = out
                .entry(first.clone())
                .or_insert_with(|| DepValue::Table(BTreeMap::new()));
            if let DepValue::Table(fields) = slot {
                fields.insert(entry.key[1..].join("."), entry.value.clone());
            }
        }
    }
    out.into_iter().collect()
}

// --- package.json -----------------------------------------------------------

fn package_json(path: &str, text: &str) -> ManifestFacts {
    let mut facts = ManifestFacts::default();
    let value = match json_lite::parse(text) {
        Ok(v) => v,
        Err(reason) => {
            facts.failures.push(ParseFailure {
                manifest: path.to_owned(),
                line: None,
                reason,
            });
            return facts;
        }
    };
    let Some(root) = value.as_object() else {
        facts.failures.push(ParseFailure {
            manifest: path.to_owned(),
            line: None,
            reason: "package.json must be a JSON object".to_owned(),
        });
        return facts;
    };

    for (field, kind) in [
        ("dependencies", DepKind::Runtime),
        ("devDependencies", DepKind::Dev),
        ("peerDependencies", DepKind::Peer),
        ("optionalDependencies", DepKind::Optional),
    ] {
        let Some(map) = root.get(field).and_then(json_lite::Value::as_object) else {
            continue;
        };
        for (name, spec) in map {
            let Some(raw) = spec.as_str() else {
                facts.failures.push(ParseFailure {
                    manifest: path.to_owned(),
                    line: None,
                    reason: format!("{field}.{name} is not a version string"),
                });
                continue;
            };
            facts.dependencies.push(Dependency {
                name: name.clone(),
                version: Some(raw.to_owned()),
                version_source: npm_source(raw),
                kind,
                manifest: path.to_owned(),
                note: None,
            });
        }
    }

    // Entry points. Every one of these is a path npm or a bundler resolves, so a file named here
    // is reachable however little the import graph says about it.
    for (field, rule) in [
        ("main", Exclusion::JsPackageMain),
        ("module", Exclusion::JsPackageModule),
        ("browser", Exclusion::JsPackageBrowser),
        ("types", Exclusion::JsPackageTypes),
        ("typings", Exclusion::JsPackageTypes),
    ] {
        if let Some(p) = root.get(field).and_then(json_lite::Value::as_str) {
            facts.entry_points.push(EntryPoint {
                declared: p.to_owned(),
                exclusion: rule,
            });
        }
    }
    match root.get("bin") {
        Some(json_lite::Value::Str(p)) => facts.entry_points.push(EntryPoint {
            declared: p.clone(),
            exclusion: Exclusion::JsPackageBin,
        }),
        Some(json_lite::Value::Object(map)) => {
            for p in map.values().filter_map(json_lite::Value::as_str) {
                facts.entry_points.push(EntryPoint {
                    declared: p.to_owned(),
                    exclusion: Exclusion::JsPackageBin,
                });
            }
        }
        _ => {}
    }
    if let Some(exports) = root.get("exports") {
        let mut leaves = Vec::new();
        json_lite::string_leaves(exports, &mut leaves);
        for p in leaves {
            facts.entry_points.push(EntryPoint {
                declared: p,
                exclusion: Exclusion::JsPackageExports,
            });
        }
    }

    facts.dependencies.sort();
    facts
}

/// npm's specifier forms that are not literal versions.
fn npm_source(raw: &str) -> VersionSource {
    if raw.starts_with("workspace:") {
        VersionSource::WorkspaceInherited
    } else if raw.starts_with("file:") || raw.starts_with("link:") {
        VersionSource::PathSource
    } else if raw.starts_with("git+")
        || raw.starts_with("github:")
        || raw.starts_with("git:")
        || raw.starts_with("git@")
    {
        VersionSource::GitSource
    } else {
        VersionSource::Literal
    }
}

// --- go.mod -----------------------------------------------------------------

fn go_mod(path: &str, text: &str) -> ManifestFacts {
    let mut facts = ManifestFacts::default();
    let mut in_require = false;

    for (i, raw) in text.lines().enumerate() {
        let line_no = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let (body, comment) = split_go_comment(raw);
        let line = body.trim();
        if line.is_empty() {
            continue;
        }

        if in_require {
            if line == ")" {
                in_require = false;
                continue;
            }
            match go_requirement(path, line, comment) {
                Ok(dep) => facts.dependencies.push(dep),
                Err(reason) => facts.failures.push(ParseFailure {
                    manifest: path.to_owned(),
                    line: Some(line_no),
                    reason,
                }),
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("module ") {
            facts.go_module = Some(rest.trim().trim_matches('"').to_owned());
        } else if line == "require (" {
            in_require = true;
        } else if let Some(rest) = line.strip_prefix("require ") {
            match go_requirement(path, rest.trim(), comment) {
                Ok(dep) => facts.dependencies.push(dep),
                Err(reason) => facts.failures.push(ParseFailure {
                    manifest: path.to_owned(),
                    line: Some(line_no),
                    reason,
                }),
            }
        } else if line.starts_with("replace") || line.starts_with("exclude") {
            // Recorded as a note on no dependency and never applied: resolving a `replace` is a
            // package manager's job, and rewriting a declared version here would misstate the
            // manifest.
        }
    }

    if in_require {
        facts.failures.push(ParseFailure {
            manifest: path.to_owned(),
            line: None,
            reason: "require ( block is never closed".to_owned(),
        });
    }
    facts.dependencies.sort();
    facts
}

fn split_go_comment(line: &str) -> (&str, Option<&str>) {
    match line.split_once("//") {
        Some((body, comment)) => (body, Some(comment.trim())),
        None => (line, None),
    }
}

fn go_requirement(manifest: &str, line: &str, comment: Option<&str>) -> Result<Dependency, String> {
    let mut parts = line.split_whitespace();
    let Some(name) = parts.next() else {
        return Err("require line names no module".to_owned());
    };
    let Some(version) = parts.next() else {
        return Err(format!("require {name} has no version"));
    };
    Ok(Dependency {
        name: name.to_owned(),
        version: Some(version.to_owned()),
        version_source: VersionSource::Literal,
        // An indirect requirement is still *declared* in this file, so dropping it would
        // misstate the manifest. The marker goes in the note instead.
        kind: DepKind::Runtime,
        manifest: manifest.to_owned(),
        note: comment
            .filter(|c| c.contains("indirect"))
            .map(|_| "indirect".to_owned()),
    })
}

// --- requirements.txt -------------------------------------------------------

fn requirements(path: &str, text: &str) -> ManifestFacts {
    let mut facts = ManifestFacts::default();
    for (i, raw) in text.lines().enumerate() {
        let line_no = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("-r ")
            .or_else(|| line.strip_prefix("--requirement "))
        {
            // Recorded, not followed: following it is the first step of transitive resolution.
            facts.references.push(rest.trim().to_owned());
            continue;
        }
        if line == "-e" || line.starts_with("-e ") || line.starts_with("--editable") {
            let target = line
                .trim_start_matches("--editable")
                .trim_start_matches("-e")
                .trim();
            facts.dependencies.push(Dependency {
                name: if target.is_empty() {
                    "-e".to_owned()
                } else {
                    target.to_owned()
                },
                version: None,
                version_source: VersionSource::PathSource,
                kind: DepKind::Runtime,
                manifest: path.to_owned(),
                note: Some("editable install".to_owned()),
            });
            continue;
        }
        if line.starts_with('-') {
            facts.failures.push(ParseFailure {
                manifest: path.to_owned(),
                line: Some(line_no),
                reason: format!("unsupported requirements option: {line}"),
            });
            continue;
        }
        match pep508(path, line) {
            Some(dep) => facts.dependencies.push(dep),
            None => facts.failures.push(ParseFailure {
                manifest: path.to_owned(),
                line: Some(line_no),
                reason: format!("cannot read requirement: {line}"),
            }),
        }
    }
    facts.dependencies.sort();
    facts
}

/// One PEP 508 requirement line.
///
/// The name is the leading identifier; the version string is everything from the first comparator
/// up to the environment marker; extras and markers are recorded in the note rather than folded
/// into either, because they are neither a name nor a version.
fn pep508(manifest: &str, line: &str) -> Option<Dependency> {
    let (requirement, marker) = match line.split_once(';') {
        Some((r, m)) => (r.trim(), Some(m.trim().to_owned())),
        None => (line, None),
    };

    // A URL requirement: `name @ https://…`.
    if let Some((name, url)) = requirement.split_once('@') {
        let name = name.trim();
        let url = url.trim();
        if !name.is_empty() && !url.is_empty() && !url.starts_with('=') {
            let source = if url.starts_with("git+") || url.starts_with("git@") {
                VersionSource::GitSource
            } else if url.starts_with("file:") || url.starts_with('.') || url.starts_with('/') {
                VersionSource::PathSource
            } else {
                VersionSource::GitSource
            };
            let (bare, extras) = split_extras(name);
            return Some(Dependency {
                name: bare.to_owned(),
                version: None,
                version_source: source,
                kind: DepKind::Runtime,
                manifest: manifest.to_owned(),
                note: Some(note_of(extras, marker.as_deref(), Some(url))),
            });
        }
    }

    let end = requirement
        .find(['=', '<', '>', '!', '~'])
        .unwrap_or(requirement.len());
    let (head, version) = requirement.split_at(end);
    let (bare, extras) = split_extras(head.trim());
    if bare.is_empty()
        || !bare
            .chars()
            .all(|c| c.is_alphanumeric() || "-_.".contains(c))
    {
        return None;
    }
    let version = version.trim();
    Some(Dependency {
        name: bare.to_owned(),
        version: (!version.is_empty()).then(|| version.to_owned()),
        version_source: if version.is_empty() {
            VersionSource::Unspecified
        } else {
            VersionSource::Literal
        },
        kind: DepKind::Runtime,
        manifest: manifest.to_owned(),
        note: Some(note_of(extras, marker.as_deref(), None)).filter(|n| !n.is_empty()),
    })
}

/// `name[extra1,extra2]` -> `("name", Some("extra1,extra2"))`.
fn split_extras(s: &str) -> (&str, Option<&str>) {
    match s.split_once('[') {
        Some((name, rest)) => (name.trim(), Some(rest.trim_end_matches(']'))),
        None => (s, None),
    }
}

fn note_of(extras: Option<&str>, marker: Option<&str>, url: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Some(e) = extras {
        parts.push(format!("extras: {e}"));
    }
    if let Some(m) = marker {
        parts.push(format!("marker: {m}"));
    }
    if let Some(u) = url {
        parts.push(format!("url: {u}"));
    }
    parts.join("; ")
}

// --- pyproject.toml ---------------------------------------------------------

fn pyproject(path: &str, text: &str) -> ManifestFacts {
    let doc = toml_lite::parse(text);
    let mut facts = ManifestFacts {
        failures: doc
            .failures
            .iter()
            .map(|(line, reason)| ParseFailure {
                manifest: path.to_owned(),
                line: Some(*line),
                reason: reason.clone(),
            })
            .collect(),
        ..ManifestFacts::default()
    };

    for section in &doc.sections {
        let header: Vec<&str> = section.path.iter().map(String::as_str).collect();
        match header.as_slice() {
            // PEP 621: an array of PEP 508 strings.
            ["project"] => {
                if let Some(toml_lite::Value::Array(items)) = section.get("dependencies") {
                    push_pep508_array(&mut facts, path, items, DepKind::Runtime);
                }
            }
            ["project", "optional-dependencies"] => {
                for entry in &section.entries {
                    if let toml_lite::Value::Array(items) = &entry.value {
                        push_pep508_array(&mut facts, path, items, DepKind::Optional);
                    }
                }
            }
            // Poetry: a table of `name = spec`.
            ["tool", "poetry", "dependencies"] => {
                poetry_table(&mut facts, path, section, DepKind::Runtime);
            }
            ["tool", "poetry", "group", _, "dependencies"] => {
                poetry_table(&mut facts, path, section, DepKind::Dev);
            }
            ["project", "scripts"] | ["project", "gui-scripts"] | ["tool", "poetry", "scripts"] => {
                for entry in &section.entries {
                    if let toml_lite::Value::Str(target) = &entry.value {
                        facts.entry_points.push(EntryPoint {
                            declared: target.clone(),
                            exclusion: Exclusion::PyManifestScript(entry.key.join(".")),
                        });
                    }
                }
            }
            ["project", "entry-points", _] => {
                for entry in &section.entries {
                    if let toml_lite::Value::Str(target) = &entry.value {
                        facts.entry_points.push(EntryPoint {
                            declared: target.clone(),
                            exclusion: Exclusion::PyManifestScript(entry.key.join(".")),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    facts.dependencies.sort();
    facts
}

fn push_pep508_array(
    facts: &mut ManifestFacts,
    path: &str,
    items: &[toml_lite::Value],
    kind: DepKind,
) {
    for item in items {
        let toml_lite::Value::Str(spec) = item else {
            facts.failures.push(ParseFailure {
                manifest: path.to_owned(),
                line: None,
                reason: "a dependency entry is not a string".to_owned(),
            });
            continue;
        };
        match pep508(path, spec) {
            Some(mut dep) => {
                dep.kind = kind;
                facts.dependencies.push(dep);
            }
            None => facts.failures.push(ParseFailure {
                manifest: path.to_owned(),
                line: None,
                reason: format!("cannot read requirement: {spec}"),
            }),
        }
    }
}

fn poetry_table(
    facts: &mut ManifestFacts,
    path: &str,
    section: &toml_lite::Section,
    kind: DepKind,
) {
    for (name, value) in group_dotted(section) {
        let mut dep = cargo_dependency(path, &name, &value, kind);
        if name == "python" {
            // Declared, so it is reported; flagged, because it is the interpreter constraint
            // rather than a package.
            dep.note = Some("interpreter constraint, not a package".to_owned());
        }
        facts.dependencies.push(dep);
    }
}

// --- shared helpers ---------------------------------------------------------

/// The directory part of a tree path, or `""` for a path at the root.
#[must_use]
pub fn parent_dir(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((dir, _)) => dir,
        None => "",
    }
}

/// Every manifest path in a tree, in path order.
#[must_use]
pub fn manifest_paths(paths: &BTreeSet<String>) -> Vec<(String, ManifestKind)> {
    paths
        .iter()
        .filter_map(|p| kind_of(p).map(|k| (p.clone(), k)))
        .collect()
}

// --- toml_lite --------------------------------------------------------------

/// A deliberately partial TOML reader.
///
/// It understands what manifests are actually written with and refuses the rest **by name**: a
/// line it cannot read becomes a failure carrying the line number, never a guessed value. The
/// same trade the import scanner makes, with the same failure mode — a miss, not a wrong answer.
pub(crate) mod toml_lite {
    use std::collections::BTreeMap;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Value {
        Str(String),
        Int(i64),
        Bool(bool),
        Array(Vec<Value>),
        Table(BTreeMap<String, Value>),
    }

    impl Value {
        pub fn type_name(&self) -> &'static str {
            match self {
                Self::Str(_) => "a string",
                Self::Int(_) => "an integer",
                Self::Bool(_) => "a boolean",
                Self::Array(_) => "an array",
                Self::Table(_) => "a table",
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Entry {
        /// Key segments: `version.workspace` is `["version", "workspace"]`.
        pub key: Vec<String>,
        pub value: Value,
        pub line: u32,
    }

    /// One `[table]` or `[[array.of.table]]`, or the implicit root section.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Section {
        pub path: Vec<String>,
        pub is_array: bool,
        pub entries: Vec<Entry>,
    }

    impl Section {
        pub fn get(&self, key: &str) -> Option<&Value> {
            self.entries
                .iter()
                .find(|e| e.key.len() == 1 && e.key[0] == key)
                .map(|e| &e.value)
        }
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct Doc {
        pub sections: Vec<Section>,
        pub failures: Vec<(u32, String)>,
    }

    pub fn parse(text: &str) -> Doc {
        let mut doc = Doc::default();
        let mut current = Section {
            path: Vec::new(),
            is_array: false,
            entries: Vec::new(),
        };

        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0usize;
        while i < lines.len() {
            let line_no = u32::try_from(i + 1).unwrap_or(u32::MAX);
            let line = strip_comment(lines[i]).trim();
            i += 1;
            if line.is_empty() {
                continue;
            }

            if let Some(rest) = line.strip_prefix("[[") {
                let Some(name) = rest.strip_suffix("]]") else {
                    doc.failures
                        .push((line_no, format!("unterminated table header: {line}")));
                    continue;
                };
                doc.sections.push(std::mem::replace(
                    &mut current,
                    Section {
                        path: split_header(name),
                        is_array: true,
                        entries: Vec::new(),
                    },
                ));
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                let Some(name) = rest.strip_suffix(']') else {
                    doc.failures
                        .push((line_no, format!("unterminated table header: {line}")));
                    continue;
                };
                doc.sections.push(std::mem::replace(
                    &mut current,
                    Section {
                        path: split_header(name),
                        is_array: false,
                        entries: Vec::new(),
                    },
                ));
                continue;
            }

            let Some((key, mut value_text)) = line.split_once('=') else {
                doc.failures
                    .push((line_no, format!("not a key = value line: {line}")));
                continue;
            };
            let key = split_header(key.trim());
            if key.iter().any(String::is_empty) {
                doc.failures
                    .push((line_no, format!("empty key segment: {line}")));
                continue;
            }

            // Bracket-balanced continuation, which is how manifests spell a multi-line array.
            let mut owned = value_text.trim().to_owned();
            if unbalanced(&owned) {
                let mut joined = owned.clone();
                let mut consumed = false;
                while i < lines.len() && unbalanced(&joined) {
                    joined.push(' ');
                    joined.push_str(strip_comment(lines[i]).trim());
                    i += 1;
                    consumed = true;
                }
                if consumed {
                    owned = joined;
                }
            }
            value_text = owned.trim();

            match read_value(value_text) {
                Ok(value) => current.entries.push(Entry {
                    key,
                    value,
                    line: line_no,
                }),
                Err(reason) => doc.failures.push((line_no, reason)),
            }
        }
        doc.sections.push(current);
        doc
    }

    /// Whether a value text has unclosed brackets or braces, ignoring those inside strings.
    fn unbalanced(s: &str) -> bool {
        let mut depth = 0i32;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for c in s.chars() {
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if c == '\\' && q == '"' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            match c {
                '"' | '\'' => quote = Some(c),
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                _ => {}
            }
        }
        depth > 0
    }

    /// Split a dotted header or key, honouring quoted segments.
    fn split_header(s: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut buf = String::new();
        let mut quote: Option<char> = None;
        for c in s.chars() {
            match (quote, c) {
                (Some(q), c) if c == q => quote = None,
                (Some(_), c) => buf.push(c),
                (None, '"' | '\'') => quote = Some(c),
                (None, '.') => out.push(std::mem::take(&mut buf).trim().to_owned()),
                (None, c) => buf.push(c),
            }
        }
        out.push(buf.trim().to_owned());
        out
    }

    fn strip_comment(line: &str) -> &str {
        let bytes = line.as_bytes();
        let mut quote: Option<u8> = None;
        let mut escaped = false;
        for (i, b) in bytes.iter().enumerate() {
            match quote {
                Some(q) => {
                    if escaped {
                        escaped = false;
                    } else if *b == b'\\' && q == b'"' {
                        escaped = true;
                    } else if *b == q {
                        quote = None;
                    }
                }
                None => match *b {
                    b'"' | b'\'' => quote = Some(*b),
                    b'#' => return &line[..i],
                    _ => {}
                },
            }
        }
        line
    }

    fn read_value(s: &str) -> Result<Value, String> {
        let s = s.trim();
        if s.is_empty() {
            return Err("a key with no value".to_owned());
        }
        if let Some(rest) = s.strip_prefix('"') {
            let body = rest
                .strip_suffix('"')
                .ok_or_else(|| format!("unterminated string: {s}"))?;
            if body.contains('"') && !body.contains("\\\"") {
                return Err(format!("unsupported multi-line or nested string: {s}"));
            }
            return Ok(Value::Str(unescape(body)));
        }
        if let Some(rest) = s.strip_prefix('\'') {
            let body = rest
                .strip_suffix('\'')
                .ok_or_else(|| format!("unterminated literal string: {s}"))?;
            return Ok(Value::Str(body.to_owned()));
        }
        if s == "true" {
            return Ok(Value::Bool(true));
        }
        if s == "false" {
            return Ok(Value::Bool(false));
        }
        if let Some(rest) = s.strip_prefix('[') {
            let body = rest
                .strip_suffix(']')
                .ok_or_else(|| format!("unterminated array: {s}"))?;
            let mut items = Vec::new();
            for part in split_top_level(body) {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                items.push(read_value(part)?);
            }
            return Ok(Value::Array(items));
        }
        if let Some(rest) = s.strip_prefix('{') {
            let body = rest
                .strip_suffix('}')
                .ok_or_else(|| format!("unterminated inline table: {s}"))?;
            let mut fields = BTreeMap::new();
            for part in split_top_level(body) {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                let Some((k, v)) = part.split_once('=') else {
                    return Err(format!("not a key = value pair in an inline table: {part}"));
                };
                fields.insert(k.trim().trim_matches('"').to_owned(), read_value(v)?);
            }
            return Ok(Value::Table(fields));
        }
        if let Ok(n) = s.replace('_', "").parse::<i64>() {
            return Ok(Value::Int(n));
        }
        Err(format!(
            "unsupported value (this reader handles strings, integers, booleans, \
             arrays of values and single-line inline tables): {s}"
        ))
    }

    /// Split on commas that are not inside a string, an array or an inline table.
    fn split_top_level(s: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut depth = 0i32;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        let mut start = 0usize;
        for (i, c) in s.char_indices() {
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if c == '\\' && q == '"' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            match c {
                '"' | '\'' => quote = Some(c),
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(&s[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        out.push(&s[start..]);
        out
    }

    fn unescape(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        }
        out
    }
}

// --- json_lite --------------------------------------------------------------

/// A recursive-descent JSON value reader with a depth cap and an input cap.
///
/// Hostile input is the point: a `package.json` comes out of a repository nobody vetted. A depth
/// bomb must be a named failure rather than a stack overflow, an unterminated string must be a
/// named failure rather than a panic, and a multi-megabyte file must be refused rather than
/// chewed on.
pub(crate) mod json_lite {
    use std::collections::BTreeMap;

    /// Nesting beyond this is refused. Deeper than any real `exports` map and shallow enough that
    /// the recursion cannot exhaust a thread stack.
    pub const MAX_DEPTH: usize = 32;
    /// Input beyond this is refused unread.
    pub const MAX_BYTES: usize = 4 << 20;

    #[derive(Debug, Clone, PartialEq)]
    pub enum Value {
        Null,
        Bool(bool),
        Num(f64),
        Str(String),
        Array(Vec<Value>),
        /// A `BTreeMap`, so iteration order is key order rather than insertion or hash order.
        Object(BTreeMap<String, Value>),
    }

    impl Value {
        #[must_use]
        pub fn as_str(&self) -> Option<&str> {
            match self {
                Self::Str(s) => Some(s.as_str()),
                _ => None,
            }
        }

        #[must_use]
        pub fn as_object(&self) -> Option<&BTreeMap<String, Value>> {
            match self {
                Self::Object(m) => Some(m),
                _ => None,
            }
        }
    }

    /// Every string leaf of a value, in key order — which is how `exports` is traversed without
    /// a special case per conditional key.
    pub fn string_leaves(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Str(s) => out.push(s.clone()),
            Value::Array(items) => {
                for v in items {
                    string_leaves(v, out);
                }
            }
            Value::Object(map) => {
                for v in map.values() {
                    string_leaves(v, out);
                }
            }
            _ => {}
        }
    }

    pub fn parse(text: &str) -> Result<Value, String> {
        if text.len() > MAX_BYTES {
            return Err(format!(
                "JSON input is {} bytes, over the {MAX_BYTES}-byte cap",
                text.len()
            ));
        }
        let bytes = text.as_bytes();
        let mut p = Parser { bytes, at: 0 };
        p.skip_ws();
        let value = p.value(0)?;
        p.skip_ws();
        if p.at != bytes.len() {
            return Err(format!(
                "trailing content after the top-level value at byte {}",
                p.at
            ));
        }
        Ok(value)
    }

    struct Parser<'a> {
        bytes: &'a [u8],
        at: usize,
    }

    impl Parser<'_> {
        fn skip_ws(&mut self) {
            while let Some(b) = self.bytes.get(self.at) {
                if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                    self.at += 1;
                } else {
                    break;
                }
            }
        }

        fn value(&mut self, depth: usize) -> Result<Value, String> {
            if depth > MAX_DEPTH {
                return Err(format!("JSON nested deeper than {MAX_DEPTH} levels"));
            }
            let Some(b) = self.bytes.get(self.at).copied() else {
                return Err("JSON ended where a value was expected".to_owned());
            };
            match b {
                b'{' => self.object(depth),
                b'[' => self.array(depth),
                b'"' => self.string().map(Value::Str),
                b't' => self.literal("true", Value::Bool(true)),
                b'f' => self.literal("false", Value::Bool(false)),
                b'n' => self.literal("null", Value::Null),
                _ => self.number(),
            }
        }

        fn literal(&mut self, word: &str, value: Value) -> Result<Value, String> {
            if self.bytes[self.at..].starts_with(word.as_bytes()) {
                self.at += word.len();
                Ok(value)
            } else {
                Err(format!("expected {word} at byte {}", self.at))
            }
        }

        fn object(&mut self, depth: usize) -> Result<Value, String> {
            self.at += 1; // '{'
            let mut map = BTreeMap::new();
            self.skip_ws();
            if self.bytes.get(self.at) == Some(&b'}') {
                self.at += 1;
                return Ok(Value::Object(map));
            }
            loop {
                self.skip_ws();
                if self.bytes.get(self.at) != Some(&b'"') {
                    return Err(format!("expected an object key at byte {}", self.at));
                }
                let key = self.string()?;
                self.skip_ws();
                if self.bytes.get(self.at) != Some(&b':') {
                    return Err(format!("expected : after a key at byte {}", self.at));
                }
                self.at += 1;
                self.skip_ws();
                let value = self.value(depth + 1)?;
                // Last occurrence wins, matching `JSON.parse`.
                map.insert(key, value);
                self.skip_ws();
                match self.bytes.get(self.at) {
                    Some(b',') => self.at += 1,
                    Some(b'}') => {
                        self.at += 1;
                        return Ok(Value::Object(map));
                    }
                    _ => return Err(format!("expected , or }} at byte {}", self.at)),
                }
            }
        }

        fn array(&mut self, depth: usize) -> Result<Value, String> {
            self.at += 1; // '['
            let mut items = Vec::new();
            self.skip_ws();
            if self.bytes.get(self.at) == Some(&b']') {
                self.at += 1;
                return Ok(Value::Array(items));
            }
            loop {
                self.skip_ws();
                items.push(self.value(depth + 1)?);
                self.skip_ws();
                match self.bytes.get(self.at) {
                    Some(b',') => self.at += 1,
                    Some(b']') => {
                        self.at += 1;
                        return Ok(Value::Array(items));
                    }
                    _ => return Err(format!("expected , or ] at byte {}", self.at)),
                }
            }
        }

        fn string(&mut self) -> Result<String, String> {
            self.at += 1; // '"'
            let mut out = String::new();
            loop {
                let Some(b) = self.bytes.get(self.at).copied() else {
                    return Err("unterminated string".to_owned());
                };
                self.at += 1;
                match b {
                    b'"' => return Ok(out),
                    b'\\' => {
                        let Some(esc) = self.bytes.get(self.at).copied() else {
                            return Err("unterminated escape".to_owned());
                        };
                        self.at += 1;
                        match esc {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'b' => out.push('\u{8}'),
                            b'f' => out.push('\u{c}'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'u' => out.push(self.unicode_escape()?),
                            other => {
                                return Err(format!(
                                    "unknown escape \\{} at byte {}",
                                    other as char, self.at
                                ));
                            }
                        }
                    }
                    // Multi-byte UTF-8 is copied through byte by byte, which is safe because the
                    // input is already a `&str`.
                    _ => {
                        let start = self.at - 1;
                        let len = utf8_len(b);
                        let end = (start + len).min(self.bytes.len());
                        match std::str::from_utf8(&self.bytes[start..end]) {
                            Ok(s) => out.push_str(s),
                            Err(_) => return Err("invalid UTF-8 in a string".to_owned()),
                        }
                        self.at = end;
                    }
                }
            }
        }

        /// `\uXXXX`, including surrogate pairs. A lone surrogate is a named failure rather than a
        /// replacement character, because silently substituting one would change a path.
        fn unicode_escape(&mut self) -> Result<char, String> {
            let hi = self.hex4()?;
            if (0xD800..0xDC00).contains(&hi) {
                if !self.bytes[self.at..].starts_with(b"\\u") {
                    return Err(format!("lone high surrogate U+{hi:04X}"));
                }
                self.at += 2;
                let lo = self.hex4()?;
                if !(0xDC00..0xE000).contains(&lo) {
                    return Err(format!(
                        "high surrogate U+{hi:04X} not followed by a low one"
                    ));
                }
                let c = 0x1_0000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                return char::from_u32(c).ok_or_else(|| format!("invalid code point U+{c:04X}"));
            }
            if (0xDC00..0xE000).contains(&hi) {
                return Err(format!("lone low surrogate U+{hi:04X}"));
            }
            char::from_u32(hi).ok_or_else(|| format!("invalid code point U+{hi:04X}"))
        }

        fn hex4(&mut self) -> Result<u32, String> {
            let end = self.at + 4;
            if end > self.bytes.len() {
                return Err("truncated \\u escape".to_owned());
            }
            let text = std::str::from_utf8(&self.bytes[self.at..end])
                .map_err(|_| "invalid \\u escape".to_owned())?;
            let value =
                u32::from_str_radix(text, 16).map_err(|_| format!("invalid \\u escape: {text}"))?;
            self.at = end;
            Ok(value)
        }

        fn number(&mut self) -> Result<Value, String> {
            let start = self.at;
            while let Some(b) = self.bytes.get(self.at) {
                if b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E') {
                    self.at += 1;
                } else {
                    break;
                }
            }
            if start == self.at {
                return Err(format!("expected a value at byte {start}"));
            }
            let text = std::str::from_utf8(&self.bytes[start..self.at])
                .map_err(|_| "invalid number".to_owned())?;
            text.parse::<f64>()
                .map(Value::Num)
                .map_err(|_| format!("invalid number: {text}"))
        }
    }

    const fn utf8_len(first: u8) -> usize {
        if first < 0x80 {
            1
        } else if first < 0xE0 {
            2
        } else if first < 0xF0 {
            3
        } else {
            4
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dep<'a>(facts: &'a ManifestFacts, name: &str) -> &'a Dependency {
        facts
            .dependencies
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("no dependency {name} in {:?}", facts.dependencies))
    }

    #[test]
    fn manifest_kinds_come_from_the_file_name_at_any_depth() {
        assert_eq!(kind_of("Cargo.toml"), Some(ManifestKind::CargoToml));
        assert_eq!(
            kind_of("crates/engram-graph/Cargo.toml"),
            Some(ManifestKind::CargoToml)
        );
        assert_eq!(kind_of("web/package.json"), Some(ManifestKind::PackageJson));
        assert_eq!(kind_of("go.mod"), Some(ManifestKind::GoMod));
        assert_eq!(
            kind_of("requirements.txt"),
            Some(ManifestKind::RequirementsTxt)
        );
        assert_eq!(kind_of("pyproject.toml"), Some(ManifestKind::PyProjectToml));
        assert_eq!(kind_of("src/main.rs"), None);
        assert_eq!(kind_of("Cargo.lock"), None, "no lock file is ever read");
    }

    #[test]
    fn a_workspace_manifest_and_an_inheriting_member_both_read() {
        let workspace = r#"
[workspace]
members = ["crates/a"]

[workspace.dependencies]
serde = "1.0.200"
rusqlite = { version = "0.40.2", features = ["bundled"] }
engram-core = { path = "crates/engram-core" }

[workspace.dev-dependencies]
tempfile = "3.27.0"
"#;
        let facts = parse(ManifestKind::CargoToml, "Cargo.toml", workspace);
        assert!(facts.failures.is_empty(), "{:?}", facts.failures);
        assert_eq!(dep(&facts, "serde").version.as_deref(), Some("1.0.200"));
        assert_eq!(dep(&facts, "serde").version_source, VersionSource::Literal);
        assert_eq!(
            dep(&facts, "rusqlite").version.as_deref(),
            Some("0.40.2"),
            "a table with a version is still a literal version"
        );
        assert_eq!(
            dep(&facts, "engram-core").version_source,
            VersionSource::PathSource
        );
        assert_eq!(
            dep(&facts, "engram-core").version,
            None,
            "a path dependency has no declared version, and none is invented"
        );
        assert_eq!(dep(&facts, "tempfile").kind, DepKind::Dev);

        let member = r#"
[package]
name = "engram-a"
version.workspace = true

[dependencies]
serde = { workspace = true }
engram-core.workspace = true
tracing = { version = "0.1.41", optional = true }
renamed = { package = "real-crate", version = "2" }

[build-dependencies]
cc = "1"

[dev-dependencies]
proptest = "1"

[target.'cfg(unix)'.dependencies]
libc = "0.2"
"#;
        let facts = parse(ManifestKind::CargoToml, "crates/a/Cargo.toml", member);
        assert!(facts.failures.is_empty(), "{:?}", facts.failures);
        assert_eq!(
            facts.crate_roots,
            vec![("engram-a".to_owned(), "crates/a/src".to_owned())]
        );
        assert_eq!(
            dep(&facts, "serde").version_source,
            VersionSource::WorkspaceInherited,
            "an inherited version is stated as inherited, not copied from elsewhere"
        );
        assert_eq!(dep(&facts, "serde").version, None);
        assert_eq!(
            dep(&facts, "engram-core").version_source,
            VersionSource::WorkspaceInherited,
            "the dotted form inherits too"
        );
        assert_eq!(dep(&facts, "tracing").kind, DepKind::Optional);
        assert_eq!(dep(&facts, "renamed").version.as_deref(), Some("2"));
        assert_eq!(
            dep(&facts, "renamed").note.as_deref(),
            Some("renamed from real-crate")
        );
        assert_eq!(dep(&facts, "cc").kind, DepKind::Build);
        assert_eq!(dep(&facts, "proptest").kind, DepKind::Dev);
        assert_eq!(dep(&facts, "libc").kind, DepKind::Runtime);
    }

    #[test]
    fn cargo_manifest_targets_become_entry_points_with_their_target_named() {
        let text = r#"
[package]
name = "engramd"

[[bin]]
name = "engramd"
path = "src/main.rs"

[[bin]]
name = "helper"
path = "src/bin/helper.rs"

[[bench]]
name = "snapshot"
path = "benches/snapshot.rs"
harness = false
"#;
        let facts = parse(ManifestKind::CargoToml, "crates/engramd/Cargo.toml", text);
        assert!(facts.failures.is_empty(), "{:?}", facts.failures);
        let declared: Vec<&str> = facts
            .entry_points
            .iter()
            .map(|e| e.declared.as_str())
            .collect();
        assert_eq!(
            declared,
            vec!["src/main.rs", "src/bin/helper.rs", "benches/snapshot.rs"]
        );
        assert_eq!(
            facts.entry_points[0].exclusion,
            Exclusion::RustManifestTarget("[[bin]] engramd".to_owned())
        );
        assert!(
            facts.crate_roots.len() == 1,
            "a [[bin]] name must not become a crate root"
        );
    }

    #[test]
    fn package_json_reads_all_four_maps_a_bin_object_and_nested_exports() {
        let text = r#"{
  "name": "web",
  "main": "dist/index.js",
  "module": "dist/index.mjs",
  "types": "dist/index.d.ts",
  "bin": { "web": "bin/cli.js", "web-dev": "bin/dev.js" },
  "exports": {
    ".": { "import": "./dist/index.mjs", "require": "./dist/index.cjs" },
    "./sub": { "node": { "default": "./dist/sub.js" } }
  },
  "dependencies": { "react": "^18.2.0", "local": "file:../local" },
  "devDependencies": { "vite": "5.x" },
  "peerDependencies": { "react-dom": ">=18" },
  "optionalDependencies": { "fsevents": "~2.3.2" }
}"#;
        let facts = parse(ManifestKind::PackageJson, "web/package.json", text);
        assert!(facts.failures.is_empty(), "{:?}", facts.failures);

        assert_eq!(dep(&facts, "react").version.as_deref(), Some("^18.2.0"));
        assert_eq!(dep(&facts, "react").kind, DepKind::Runtime);
        assert_eq!(dep(&facts, "vite").kind, DepKind::Dev);
        assert_eq!(dep(&facts, "react-dom").kind, DepKind::Peer);
        assert_eq!(dep(&facts, "fsevents").kind, DepKind::Optional);
        assert_eq!(
            dep(&facts, "local").version_source,
            VersionSource::PathSource
        );
        assert_eq!(
            dep(&facts, "local").version.as_deref(),
            Some("file:../local"),
            "the version string is verbatim even when the source is not a registry"
        );

        let declared: BTreeSet<&str> = facts
            .entry_points
            .iter()
            .map(|e| e.declared.as_str())
            .collect();
        for want in [
            "dist/index.js",
            "dist/index.mjs",
            "dist/index.d.ts",
            "bin/cli.js",
            "bin/dev.js",
            "./dist/index.mjs",
            "./dist/index.cjs",
            "./dist/sub.js",
        ] {
            assert!(declared.contains(want), "{want} missing from {declared:?}");
        }
    }

    #[test]
    fn go_mod_reads_single_and_block_require_and_keeps_indirect_declared() {
        let text = "\
module github.com/me/proj

go 1.22

require github.com/pkg/errors v0.9.1

require (
\tgithub.com/spf13/cobra v1.8.0
\tgolang.org/x/sys v0.18.0 // indirect
)

replace github.com/pkg/errors => ./vendor/errors
";
        let facts = parse(ManifestKind::GoMod, "go.mod", text);
        assert!(facts.failures.is_empty(), "{:?}", facts.failures);
        assert_eq!(facts.go_module.as_deref(), Some("github.com/me/proj"));
        assert_eq!(
            dep(&facts, "github.com/pkg/errors").version.as_deref(),
            Some("v0.9.1")
        );
        assert_eq!(
            dep(&facts, "github.com/spf13/cobra").version.as_deref(),
            Some("v1.8.0")
        );
        let indirect = dep(&facts, "golang.org/x/sys");
        assert_eq!(indirect.version.as_deref(), Some("v0.18.0"));
        assert_eq!(
            indirect.note.as_deref(),
            Some("indirect"),
            "an indirect requirement is still declared here, so it is reported with its marker"
        );
        assert_eq!(
            dep(&facts, "github.com/pkg/errors").version.as_deref(),
            Some("v0.9.1"),
            "a replace directive must not rewrite a declared version"
        );
    }

    #[test]
    fn requirements_txt_covers_references_editables_extras_markers_and_urls() {
        let text = "\
# the base set
-r base.txt
-e .
requests[security,socks]>=2.31,<3
django == 4.2.1 ; python_version >= '3.10'
pandas
pkg @ https://example.invalid/pkg-1.0.tar.gz
";
        let facts = parse(ManifestKind::RequirementsTxt, "requirements.txt", text);
        assert!(facts.failures.is_empty(), "{:?}", facts.failures);
        assert_eq!(facts.references, vec!["base.txt".to_owned()]);

        let editable = dep(&facts, ".");
        assert_eq!(editable.version_source, VersionSource::PathSource);

        let requests = dep(&facts, "requests");
        assert_eq!(requests.version.as_deref(), Some(">=2.31,<3"));
        assert!(
            requests.note.as_deref().unwrap().contains("security,socks"),
            "{:?}",
            requests.note
        );

        let django = dep(&facts, "django");
        assert_eq!(django.version.as_deref(), Some("== 4.2.1"));
        assert!(django.note.as_deref().unwrap().contains("python_version"));

        let pandas = dep(&facts, "pandas");
        assert_eq!(
            pandas.version, None,
            "a requirement with no version is listed with its version unknown"
        );
        assert_eq!(pandas.version_source, VersionSource::Unspecified);

        let url = dep(&facts, "pkg");
        assert_eq!(url.version, None);
        assert_eq!(url.version_source, VersionSource::GitSource);
        assert!(url.note.as_deref().unwrap().contains("example.invalid"));
    }

    #[test]
    fn pyproject_reads_both_the_pep_621_and_the_poetry_shape() {
        let pep621 = r#"
[project]
name = "thing"
dependencies = [
  "requests>=2.31",
  "tomli; python_version < '3.11'",
]

[project.optional-dependencies]
dev = ["pytest>=8"]

[project.scripts]
thing = "thing.cli:main"
"#;
        let facts = parse(ManifestKind::PyProjectToml, "pyproject.toml", pep621);
        assert!(facts.failures.is_empty(), "{:?}", facts.failures);
        assert_eq!(dep(&facts, "requests").version.as_deref(), Some(">=2.31"));
        assert_eq!(dep(&facts, "requests").kind, DepKind::Runtime);
        assert_eq!(dep(&facts, "tomli").kind, DepKind::Runtime);
        assert_eq!(dep(&facts, "pytest").kind, DepKind::Optional);
        assert_eq!(facts.entry_points.len(), 1);
        assert_eq!(facts.entry_points[0].declared, "thing.cli:main");

        let poetry = r#"
[tool.poetry]
name = "thing"

[tool.poetry.dependencies]
python = "^3.11"
requests = "^2.31"
httpx = { version = "^0.27", optional = true }

[tool.poetry.group.dev.dependencies]
pytest = "^8"

[tool.poetry.scripts]
thing = "thing.cli:main"
"#;
        let facts = parse(ManifestKind::PyProjectToml, "pyproject.toml", poetry);
        assert!(facts.failures.is_empty(), "{:?}", facts.failures);
        assert_eq!(dep(&facts, "requests").version.as_deref(), Some("^2.31"));
        assert_eq!(dep(&facts, "httpx").kind, DepKind::Optional);
        assert_eq!(dep(&facts, "pytest").kind, DepKind::Dev);
        let python = dep(&facts, "python");
        assert_eq!(python.version.as_deref(), Some("^3.11"));
        assert!(
            python.note.as_deref().unwrap().contains("interpreter"),
            "the interpreter constraint is reported and flagged, not silently a package"
        );
        assert_eq!(facts.entry_points.len(), 1);
    }

    #[test]
    fn a_malformed_manifest_of_every_kind_names_its_failure_and_does_not_panic() {
        let cases = [
            (
                ManifestKind::CargoToml,
                "Cargo.toml",
                "[dependencies\nserde = \"1\"\nbroken line without an equals\n",
            ),
            (
                ManifestKind::PackageJson,
                "package.json",
                "{ \"dependencies\": { \"a\": ",
            ),
            (ManifestKind::GoMod, "go.mod", "require (\n  only-a-name\n"),
            (
                ManifestKind::RequirementsTxt,
                "requirements.txt",
                "--index-url https://example.invalid/simple\n!!!broken!!!\n",
            ),
            (
                ManifestKind::PyProjectToml,
                "pyproject.toml",
                "[project]\ndependencies = [\"ok\"\nname = \n",
            ),
        ];
        for (kind, path, text) in cases {
            let facts = parse(kind, path, text);
            assert!(
                !facts.failures.is_empty(),
                "{kind:?} swallowed a malformed manifest"
            );
            for f in &facts.failures {
                assert_eq!(f.manifest, path);
                assert!(!f.reason.is_empty());
            }
        }
    }

    #[test]
    fn a_partly_broken_manifest_still_yields_what_it_could_read() {
        // The failure mode that matters: one unreadable line must not discard the rest, because
        // the caller's alternative is no dependency list at all.
        let text =
            "[dependencies]\nserde = \"1\"\nweird = 2024-01-01T00:00:00Z\nrusqlite = \"0.40\"\n";
        let facts = parse(ManifestKind::CargoToml, "Cargo.toml", text);
        assert_eq!(facts.failures.len(), 1, "{:?}", facts.failures);
        assert_eq!(facts.failures[0].line, Some(3));
        assert_eq!(dep(&facts, "serde").version.as_deref(), Some("1"));
        assert_eq!(dep(&facts, "rusqlite").version.as_deref(), Some("0.40"));
    }

    #[test]
    fn parsing_is_a_pure_function_of_the_text() {
        let text = "[dependencies]\nserde = \"1\"\n";
        let a = parse(ManifestKind::CargoToml, "Cargo.toml", text);
        let b = parse(ManifestKind::CargoToml, "Cargo.toml", text);
        assert_eq!(a, b);
    }

    #[test]
    fn manifest_paths_are_listed_in_path_order() {
        let paths: BTreeSet<String> = [
            "Cargo.toml",
            "crates/a/Cargo.toml",
            "src/main.rs",
            "web/package.json",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let listed = manifest_paths(&paths);
        let found: Vec<&str> = listed.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            found,
            vec!["Cargo.toml", "crates/a/Cargo.toml", "web/package.json"]
        );
    }

    // --- json_lite hostile input -------------------------------------------

    #[test]
    fn a_depth_bomb_is_a_named_failure_rather_than_a_stack_overflow() {
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        let err = json_lite::parse(&deep).unwrap_err();
        assert!(err.contains("deeper than"), "{err}");
    }

    #[test]
    fn an_unterminated_string_is_a_named_failure() {
        let err = json_lite::parse("{\"a\": \"unclosed").unwrap_err();
        assert!(err.contains("unterminated"), "{err}");
    }

    #[test]
    fn a_lone_surrogate_is_refused_rather_than_substituted() {
        let err = json_lite::parse("\"\\uD800\"").unwrap_err();
        assert!(err.contains("surrogate"), "{err}");
        // A valid pair is accepted and decoded.
        assert_eq!(
            json_lite::parse("\"\\uD83D\\uDE00\"").unwrap(),
            json_lite::Value::Str("\u{1F600}".to_owned())
        );
    }

    #[test]
    fn an_oversize_input_is_refused_unread() {
        let big = "a".repeat(json_lite::MAX_BYTES + 1);
        let err = json_lite::parse(&big).unwrap_err();
        assert!(err.contains("over the"), "{err}");

        // Five mebibytes of real JSON, refused the same way.
        let five_mib = format!("[{}]", "1,".repeat((5 << 20) / 2));
        let err = json_lite::parse(&five_mib).unwrap_err();
        assert!(err.contains("over the"), "{err}");
    }

    #[test]
    fn trailing_content_and_duplicate_keys_follow_json_parse() {
        assert!(json_lite::parse("{} {}").is_err());
        let v = json_lite::parse("{\"a\": 1, \"a\": 2}").unwrap();
        assert_eq!(
            v.as_object().unwrap().get("a"),
            Some(&json_lite::Value::Num(2.0)),
            "the last occurrence wins, as JSON.parse does"
        );
    }

    #[test]
    fn json_escapes_are_handled_in_full() {
        let v = json_lite::parse(r#""a\"b\\c\/d\be\ff\ng\rh\ti""#).unwrap();
        assert_eq!(v.as_str(), Some("a\"b\\c/d\u{8}e\u{c}f\ng\rh\ti"));
    }

    // --- toml_lite ---------------------------------------------------------

    #[test]
    fn toml_lite_reads_the_value_forms_manifests_use() {
        let doc = toml_lite::parse(
            "s = \"text\"\nl = 'literal'\ni = 1_000\nb = true\na = [\"x\", \"y\"]\n\
             t = { version = \"1\", optional = true }\nd.e = false\n",
        );
        assert!(doc.failures.is_empty(), "{:?}", doc.failures);
        let root = doc.sections.last().unwrap();
        assert_eq!(
            root.get("s"),
            Some(&toml_lite::Value::Str("text".to_owned()))
        );
        assert_eq!(
            root.get("l"),
            Some(&toml_lite::Value::Str("literal".to_owned()))
        );
        assert_eq!(root.get("i"), Some(&toml_lite::Value::Int(1_000)));
        assert_eq!(root.get("b"), Some(&toml_lite::Value::Bool(true)));
        assert!(matches!(root.get("a"), Some(toml_lite::Value::Array(v)) if v.len() == 2));
        assert!(matches!(root.get("t"), Some(toml_lite::Value::Table(_))));
        assert_eq!(root.entries.last().unwrap().key, vec!["d", "e"]);
    }

    #[test]
    fn toml_lite_joins_a_multi_line_array_and_ignores_comments() {
        let doc = toml_lite::parse(
            "members = [\n  \"crates/a\",  # the first\n  \"crates/b\",\n]\nname = \"x\" # trailing\n",
        );
        assert!(doc.failures.is_empty(), "{:?}", doc.failures);
        let root = doc.sections.last().unwrap();
        let Some(toml_lite::Value::Array(items)) = root.get("members") else {
            panic!("{root:?}");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(
            root.get("name"),
            Some(&toml_lite::Value::Str("x".to_owned()))
        );
    }

    #[test]
    fn toml_lite_names_what_it_cannot_read_instead_of_guessing() {
        let doc = toml_lite::parse("when = 2024-01-01\nmulti = \"\"\"\nbody\n\"\"\"\n");
        assert!(!doc.failures.is_empty());
        for (line, reason) in &doc.failures {
            assert!(*line > 0);
            assert!(!reason.is_empty());
        }
    }

    #[test]
    fn a_hash_inside_a_string_is_not_a_comment() {
        let doc = toml_lite::parse("url = \"https://example.invalid/#frag\"\n");
        assert!(doc.failures.is_empty(), "{:?}", doc.failures);
        assert_eq!(
            doc.sections.last().unwrap().get("url"),
            Some(&toml_lite::Value::Str(
                "https://example.invalid/#frag".to_owned()
            ))
        );
    }
}
