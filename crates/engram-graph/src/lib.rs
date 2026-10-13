//! File-level import edges, scanned from source and resolved against the worktree.
//!
//! # What this is for
//!
//! `engram-store`'s co-change signal can say two files move together. It cannot say *why*, and
//! it never will — it is correlation over edit history. This crate supplies the causal half:
//! `a.rs` imports `b.rs`, so reverting one without the other is a choice with a knowable
//! consequence rather than a statistical hunch.
//!
//! The two are merged when a restore is planned. An edge that is both imported *and*
//! historically co-changed is the strongest warning the tool can give; co-change alone stays
//! hedged, as it should.
//!
//! # Why there is no parser here
//!
//! The obvious objection to a hand-written scanner is precision, and it would be a good
//! objection if finding the import statement were the hard part. It is not. The hard part is
//! **resolving** a specifier to a file: Rust's module tree, Python's package rules,
//! TypeScript's extension and `index` fallbacks, Go's module prefix. No grammar helps with any
//! of that, so a parser dependency would buy a more reliable answer to the easy question and
//! leave the difficult one exactly as it was.
//!
//! What makes the trade safe is [`resolve`]'s contract: **an import becomes an edge only if it
//! resolves to a path that exists in the tree.** A mis-scanned line, a specifier inside a
//! string literal, a commented-out import, an external crate — none of them resolve to a real
//! file, so none of them become edges. The failure mode is a missing edge, which costs a
//! warning. The failure mode a parser would also have — a *wrong* edge, promoting a guess to
//! "depends on" on a confirmation dialog — is the one this design rules out structurally.
//!
//! Every edge records how it was resolved, so the caller can weight a sibling-file match
//! differently from a package-directory one rather than treating all edges as equal.
//!
//! # What it does not do
//!
//! No symbol resolution, no call graph, no type information. `a` imports `b` is the entire
//! claim. Build-tool configuration is not read — no `tsconfig` path aliases, no Python
//! `sys.path` games — because a resolver that guesses at configuration is a resolver that
//! invents edges.

#![forbid(unsafe_code)]

pub mod community;
pub mod entrypoints;
pub mod health;
pub mod levels;
pub mod manifests;
pub mod resolve;
pub mod scan;
pub mod symbols;

use std::collections::BTreeSet;

pub use community::{Communities, MAX_ITERATIONS, detect};
pub use entrypoints::{
    Candidate, ContentFlags, Exclusion, TIER_A_COVERAGE_MIN, Tier, TierFacts, TreeFacts,
    exclusion_for, tier_for, tree_facts,
};
pub use health::{
    Dimension, Dimensions, HOTSPOT_FACTORS, Inputs, Maxima, Score, WEIGHT_TOTAL_BP, Weights,
    hotspot_rank, is_bulk_commit, looks_like_a_fix, score,
};
pub use levels::{Level, NodeId};
pub use manifests::{Dependency, ManifestFacts, ManifestKind, ParseFailure};
pub use resolve::{FileSet, resolve};
pub use scan::{Import, SCANNER_VERSION, imports};
pub use symbols::{
    Declaration, Kind, changed_symbols, declarations, defined, imported_names, symbol_blocks,
};

/// Languages with an import scanner.
///
/// Chosen for coverage rather than preference: these four account for the large majority of
/// repositories anyone would point this at, and each has import rules that resolve to files
/// deterministically enough to be worth following.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Lang {
    Rust,
    Python,
    /// TypeScript and JavaScript, including JSX variants. One scanner: the import syntax is
    /// the same and the resolution rules differ only in which extensions are tried.
    TypeScript,
    Go,
}

impl Lang {
    /// The language of a path, by extension. `None` means "not scanned", not "unknown".
    #[must_use]
    pub fn of(path: &str) -> Option<Self> {
        let ext = path.rsplit_once('.').map(|(_, e)| e)?;
        Some(match ext {
            "rs" => Self::Rust,
            "py" | "pyi" => Self::Python,
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => Self::TypeScript,
            "go" => Self::Go,
            _ => return None,
        })
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::TypeScript => "typescript",
            Self::Go => "go",
        }
    }

    /// Extensions tried, in order, when a specifier omits one.
    #[must_use]
    pub const fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &["rs"],
            Self::Python => &["py", "pyi"],
            // TypeScript before JavaScript: in a mixed tree the `.ts` source is the file a
            // developer edits, and the `.js` beside it is usually build output.
            Self::TypeScript => &["ts", "tsx", "mts", "js", "jsx", "mjs", "cjs", "cts"],
            Self::Go => &["go"],
        }
    }
}

/// How an import specifier was turned into a path.
///
/// Carried through to the caller so a precise match and a coarse one are not presented as the
/// same claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum How {
    /// An explicit relative specifier — `./x`, `../y`, `from .mod`. The strongest form: the
    /// author wrote a path and it pointed at this file.
    Relative,
    /// A Rust `mod` declaration, which names a sibling file or directory directly.
    ModuleDecl,
    /// Resolved from a root — Rust's `crate::`, a Python top-level package, Go's module prefix.
    Rooted,
    /// The specifier named a directory and this is a file in it. Coarser: the importer depends
    /// on the package, not demonstrably on this file of it.
    Package,
}

impl How {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Relative => "relative",
            Self::ModuleDecl => "module_decl",
            Self::Rooted => "rooted",
            Self::Package => "package",
        }
    }

    /// How much to trust this edge, 0..=100.
    ///
    /// Not a probability. It is an ordering over resolution kinds, so a caller can require a
    /// floor before it says "depends on" out loud. A relative specifier that resolved to a real
    /// file is about as certain as this crate gets without parsing; a package-directory match
    /// is a genuine dependency on the package and only a plausible one on the file.
    #[must_use]
    pub const fn confidence(self) -> u8 {
        match self {
            Self::Relative | Self::ModuleDecl => 95,
            Self::Rooted => 85,
            Self::Package => 60,
        }
    }
}

/// One file depends on another.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub lang: Lang,
    pub how: How,
    /// Symbol names the importing file brings in from `to`, when they can be told.
    ///
    /// **Empty means "cannot tell".** See [`scan::Import::names`]: a glob or namespace import
    /// reaches everything, so a caller must keep the whole-file warning rather than concluding
    /// that no symbol is used.
    pub symbols: BTreeSet<String>,
}

/// Every edge out of one file.
///
/// `source` is the file's text; the caller reads it, because this crate does no I/O. That keeps
/// it testable against string fixtures and keeps the capture policy — which paths may even be
/// read — where it already lives.
#[must_use]
pub fn edges_from(path: &str, source: &str, files: &FileSet) -> Vec<Edge> {
    let Some(lang) = Lang::of(path) else {
        return Vec::new();
    };

    // Keyed on the path pair, not on the whole edge. A file may import the same target from
    // several statements — `import { a } from './x'` and `import { b } from './x'` — and those
    // are one dependency whose symbol set is the union. Deduplicating on the full edge instead
    // left near-duplicates differing only in `symbols`, which is both wrong and would store two
    // rows for one relationship.
    let mut merged: std::collections::BTreeMap<(String, String), (How, BTreeSet<String>)> =
        std::collections::BTreeMap::new();

    for import in imports(lang, source) {
        for (to, how) in resolve(lang, path, &import, files) {
            // Self-edges are noise: a file re-exporting from itself, or a resolver landing back
            // where it started, says nothing about what a restore would strand.
            if to == path {
                continue;
            }
            let slot = merged
                .entry((path.to_owned(), to))
                .or_insert_with(|| (how, BTreeSet::new()));
            // The strongest resolution wins: one statement resolving relatively is better
            // evidence than another reaching the same file through a package directory.
            if how.confidence() > slot.0.confidence() {
                slot.0 = how;
            }
            slot.1.extend(import.names.iter().cloned());
        }
    }

    merged
        .into_iter()
        .map(|((from, to), (how, symbols))| Edge {
            from,
            to,
            lang,
            how,
            symbols,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_detection_covers_the_extensions_people_use() {
        assert_eq!(Lang::of("src/main.rs"), Some(Lang::Rust));
        assert_eq!(Lang::of("app/models.py"), Some(Lang::Python));
        assert_eq!(Lang::of("lib/types.pyi"), Some(Lang::Python));
        assert_eq!(Lang::of("web/App.tsx"), Some(Lang::TypeScript));
        assert_eq!(Lang::of("web/index.mjs"), Some(Lang::TypeScript));
        assert_eq!(Lang::of("cmd/serve.go"), Some(Lang::Go));
        // Not scanned, and that is a different thing from unrecognised.
        assert_eq!(Lang::of("README.md"), None);
        assert_eq!(Lang::of("Makefile"), None);
        assert_eq!(Lang::of("src/no_extension"), None);
        assert_eq!(Lang::of(""), None);
    }

    #[test]
    fn typescript_is_preferred_over_its_build_output() {
        // In a tree holding both `x.ts` and `x.js`, the first is what someone edits and the
        // second is usually generated. Resolving to the generated file would point a warning at
        // a file nobody changes by hand.
        let exts = Lang::TypeScript.extensions();
        let ts = exts.iter().position(|e| *e == "ts").unwrap();
        let js = exts.iter().position(|e| *e == "js").unwrap();
        assert!(ts < js);
    }

    #[test]
    fn resolution_kinds_are_ordered_by_how_much_they_claim() {
        assert!(How::Relative.confidence() > How::Rooted.confidence());
        assert!(How::Rooted.confidence() > How::Package.confidence());
        assert_eq!(How::ModuleDecl.confidence(), How::Relative.confidence());
    }

    #[test]
    fn a_file_never_depends_on_itself() {
        // `export * from './index'` inside `index.ts` resolves back to the file it came from.
        let files = FileSet::from_iter(["web/index.ts"]);
        let edges = edges_from("web/index.ts", "export * from './index';", &files);
        assert!(edges.is_empty(), "{edges:?}");
    }

    #[test]
    fn an_unscanned_file_produces_nothing_rather_than_guessing() {
        let files = FileSet::from_iter(["a.md", "b.md"]);
        assert!(edges_from("a.md", "import b from './b'", &files).is_empty());
    }

    #[test]
    fn edges_are_deduplicated_and_ordered() {
        // The same module imported twice is one edge, and the order is stable so callers and
        // tests see the same thing every run.
        let files = FileSet::from_iter(["src/a.ts", "src/b.ts", "src/c.ts"]);
        let src = "import x from './c';\nimport y from './b';\nimport z from './c';\n";
        let edges = edges_from("src/a.ts", src, &files);
        let tos: Vec<&str> = edges.iter().map(|e| e.to.as_str()).collect();
        assert_eq!(tos, vec!["src/b.ts", "src/c.ts"]);
    }
}
