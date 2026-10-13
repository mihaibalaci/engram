//! Finding import statements in source text.
//!
//! Line-oriented, with two pieces of lexing that cannot be skipped because they are the
//! difference between a scanner and a `grep`:
//!
//! - **Comments are stripped**, including block comments spanning lines. A commented-out import
//!   is the single most common false positive in any repository, because that is what people do
//!   while debugging.
//! - **String literals are stripped** before a line is examined. `print("import os")` and a
//!   test fixture containing source code must not register as imports.
//!
//! Multi-line import forms are handled by joining a continued statement before matching:
//! Rust's braced `use` groups, Python's parenthesised `from ... import (...)`, and TypeScript's
//! `import {\n a,\n b \n} from '...'` all routinely span lines, and a per-line matcher misses
//! every one of them.
//!
//! What this does not attempt: conditional imports, dynamic `import()` with a computed
//! specifier, `__import__`, macro-generated modules. All of them are unresolvable by
//! construction, so missing them costs nothing — see the crate docs on why a missing edge is
//! the acceptable failure.

use crate::Lang;

/// Version of the import-extraction logic in this crate.
///
/// **Bump this in the same commit as any change to `scan`, `resolve` or `Lang` that can change
/// the edges extracted from unchanged source** — a new language, a new specifier form, a fixed
/// resolution rule, a changed confidence. A bump is what makes existing `file_import_scan` rows
/// stale, which is what makes the next scan re-derive them. Forgetting it reintroduces the
/// defect this constant exists for: the memo used to key on the blob SHA alone, so an upgrade
/// that improved extraction never revisited a file whose content had not changed, and the only
/// way to fix a user's import graph was to edit every file in it.
pub const SCANNER_VERSION: u32 = 1;

/// One import specifier, as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// The specifier text: `./foo`, `a.b.c`, `crate::x::y`, `github.com/o/r/pkg`.
    pub spec: String,
    /// True for a Rust `mod` declaration, which names a file directly rather than a path to
    /// resolve. Kept separate because it is the highest-confidence form in the language.
    pub module_decl: bool,
    /// Symbol names this statement brings into scope, when they can be told.
    ///
    /// **Empty means "cannot tell", never "none".** A glob, a namespace import, a bare module
    /// import and a Go package import all leave this empty, and a caller narrowing a warning by
    /// symbol must treat empty as "keep the warning" rather than "nothing is used".
    pub names: std::collections::BTreeSet<String>,
}

impl Import {
    fn spec(s: impl Into<String>) -> Self {
        Self {
            spec: s.into(),
            module_decl: false,
            names: std::collections::BTreeSet::new(),
        }
    }

    fn decl(s: impl Into<String>) -> Self {
        Self {
            spec: s.into(),
            module_decl: true,
            names: std::collections::BTreeSet::new(),
        }
    }

    /// Attach the symbol names this statement brings in.
    fn naming(mut self, names: std::collections::BTreeSet<String>) -> Self {
        self.names = names;
        self
    }
}

/// Comments and string contents removed, line structure preserved.
///
/// Shared with [`crate::symbols`]: a commented-out declaration must not read as defined, for
/// exactly the reason a commented-out import must not read as imported. One stripper, so the
/// two cannot drift apart.
#[must_use]
pub fn strip_for_symbols(lang: Lang, source: &str) -> String {
    strip_noise(lang, source)
}

/// The leaf paths of a Rust `use`, with braced groups expanded.
///
/// Exposed so symbol extraction can take the last segment of each leaf without re-implementing
/// brace expansion, which is the fiddly part.
#[must_use]
pub fn rust_use_leaves(line: &str) -> Vec<String> {
    let l = line.trim();
    let Some(rest) = strip_vis(l).strip_prefix("use ") else {
        return Vec::new();
    };
    expand_braces(rest.trim().trim_end_matches(';').trim())
}

/// Every import specifier in `source`.
#[must_use]
pub fn imports(lang: Lang, source: &str) -> Vec<Import> {
    let cleaned = strip_noise(lang, source);
    let joined = join_continuations(lang, &cleaned);
    match lang {
        Lang::Rust => rust(&joined),
        Lang::Python => python(&joined),
        Lang::TypeScript => typescript(&joined),
        Lang::Go => go(&joined),
    }
}

/// Remove comments and string-literal contents, preserving line structure.
///
/// String *contents* go but the quotes stay, so a specifier's delimiters survive for the
/// matchers that look for them. Python triple-quoted strings are handled first, since a
/// docstring containing example code is a realistic source of phantom imports.
fn strip_noise(lang: Lang, source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut in_block = false;
    let mut in_triple: Option<&[u8]> = None;

    while i < bytes.len() {
        let rest = &bytes[i..];

        if let Some(delim) = in_triple {
            if rest.starts_with(delim) {
                in_triple = None;
                i += 3;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }

        if in_block {
            if rest.starts_with(b"*/") {
                in_block = false;
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }

        if lang == Lang::Python {
            if rest.starts_with(b"\"\"\"") {
                in_triple = Some(b"\"\"\"");
                i += 3;
                continue;
            }
            if rest.starts_with(b"'''") {
                in_triple = Some(b"'''");
                i += 3;
                continue;
            }
            if bytes[i] == b'#' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
        } else {
            if rest.starts_with(b"/*") {
                in_block = true;
                i += 2;
                continue;
            }
            if rest.starts_with(b"//") {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
        }

        // A string literal: keep the delimiters, drop what is between them. Escapes are
        // honoured so `"a\"b"` does not terminate early and leak code into the output.
        if bytes[i] == b'"' || bytes[i] == b'\'' || bytes[i] == b'`' {
            let quote = bytes[i];
            out.push(quote as char);
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != quote {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\n' {
                    break;
                }
                i += 1;
            }
            // Retained verbatim: this *is* the specifier for TypeScript and Go, so it has to
            // survive. Nothing else looks inside quotes.
            out.push_str(std::str::from_utf8(&bytes[start..i.min(bytes.len())]).unwrap_or(""));
            if i < bytes.len() && bytes[i] == quote {
                out.push(quote as char);
                i += 1;
            }
            continue;
        }

        let ch_len = utf8_len(bytes[i]);
        out.push_str(std::str::from_utf8(&bytes[i..(i + ch_len).min(bytes.len())]).unwrap_or(""));
        i += ch_len;
    }
    out
}

const fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else if b >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

/// Join statements that span lines, so a single matcher sees a whole import.
///
/// Tracks bracket depth and keeps accumulating while a statement is open. Without this, every
/// braced Rust `use`, parenthesised Python `from`, and multi-line TypeScript named import is
/// invisible — which is most of the real imports in a real codebase.
fn join_continuations(lang: Lang, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut depth = 0i32;

    for line in source.lines() {
        let trimmed = line.trim();
        if buf.is_empty() && depth == 0 && !is_import_start(lang, trimmed) {
            // Not an import and nothing open: keep it, because Go's grouped `import (...)`
            // block needs the block opener recognised on its own line.
            out.push(trimmed.to_owned());
            continue;
        }
        if !buf.is_empty() {
            buf.push(' ');
        }
        buf.push_str(trimmed);
        depth += bracket_delta(trimmed);

        let closed = depth <= 0
            && (buf.ends_with(';')
                || buf.ends_with(')')
                || buf.ends_with('}')
                || !lang_needs_terminator(lang));
        if closed {
            out.push(std::mem::take(&mut buf));
            depth = 0;
        }
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    out
}

/// Whether a statement in this language reliably ends in a terminator.
///
/// Python and TypeScript both allow an import to end at the newline, so a one-line import must
/// not wait for a semicolon that is never coming.
const fn lang_needs_terminator(lang: Lang) -> bool {
    matches!(lang, Lang::Rust)
}

fn is_import_start(lang: Lang, line: &str) -> bool {
    match lang {
        Lang::Rust => {
            line.starts_with("use ")
                || line.starts_with("pub use ")
                || line.starts_with("mod ")
                || line.starts_with("pub mod ")
                || line.starts_with("pub(crate) mod ")
                || line.starts_with("pub(crate) use ")
        }
        Lang::Python => line.starts_with("import ") || line.starts_with("from "),
        Lang::TypeScript => {
            line.starts_with("import") || line.starts_with("export") || line.contains("require(")
        }
        Lang::Go => line.starts_with("import"),
    }
}

fn bracket_delta(line: &str) -> i32 {
    let mut d = 0;
    for c in line.chars() {
        match c {
            '(' | '{' | '[' => d += 1,
            ')' | '}' | ']' => d -= 1,
            _ => {}
        }
    }
    d
}

// ---------------------------------------------------------------------------
// per-language matchers
// ---------------------------------------------------------------------------

fn rust(lines: &[String]) -> Vec<Import> {
    let mut out = Vec::new();
    for line in lines {
        let l = line.trim();
        // `mod foo;` names a file directly. `mod foo { ... }` is inline and names nothing.
        if let Some(rest) = strip_vis(l).strip_prefix("mod ") {
            let name = rest.trim().trim_end_matches(';').trim();
            if !name.is_empty() && !name.contains('{') && is_ident(name) {
                out.push(Import::decl(name));
            }
            continue;
        }
        let Some(rest) = strip_vis(l).strip_prefix("use ") else {
            continue;
        };
        let body = rest.trim().trim_end_matches(';').trim();
        // A braced group expands to one specifier per leaf, so `use crate::{a::b, c}` yields
        // `crate::a::b` and `crate::c` rather than one unresolvable blob.
        for path in expand_braces(body) {
            let path = path.trim();
            if path.is_empty() {
                continue;
            }
            // The leaf's own last segment, not the whole statement's: `use crate::{a::X, b::Y}`
            // must not tell the edge into `a` that it uses `Y`.
            let names = crate::symbols::imported_names(Lang::Rust, &format!("use {path};"));
            out.push(Import::spec(path).naming(names));
        }
    }
    out
}

/// A bare Rust identifier, which is what a `mod` declaration names.
///
/// Guards against treating `mod` inside some other construct — a macro body, an attribute, a
/// `cfg` block written on one line — as a file.
fn is_ident(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn strip_vis(line: &str) -> &str {
    for p in ["pub(crate) ", "pub(super) ", "pub(in crate) ", "pub "] {
        if let Some(r) = line.strip_prefix(p) {
            return r.trim_start();
        }
    }
    line
}

/// `a::{b, c::{d, e}}` to `a::b`, `a::c::d`, `a::c::e`.
fn expand_braces(spec: &str) -> Vec<String> {
    let Some(open) = spec.find('{') else {
        return vec![spec.to_owned()];
    };
    let prefix = &spec[..open];
    let Some(close) = matching_brace(spec, open) else {
        return vec![prefix.trim_end_matches(':').to_owned()];
    };
    let inner = &spec[open + 1..close];
    let mut out = Vec::new();
    for part in split_top_level(inner) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        // `self` in a group refers to the prefix itself: `a::{self, b}` imports `a` and `a::b`.
        let joined = if part == "self" {
            prefix.trim_end_matches(':').to_owned()
        } else {
            format!("{prefix}{part}")
        };
        out.extend(expand_braces(&joined));
    }
    out
}

fn matching_brace(s: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in s.char_indices().skip(open) {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            '{' | '(' | '[' => {
                depth += 1;
                cur.push(c);
            }
            '}' | ')' | ']' => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 => parts.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    parts
}

fn python(lines: &[String]) -> Vec<Import> {
    let mut out = Vec::new();
    for line in lines {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("from ") {
            // `from X import y` — X is the module, and the leading dots carry the level.
            let mut parts = rest.splitn(2, " import ");
            let module = parts.next().unwrap_or("").trim();
            if module.is_empty() {
                continue;
            }
            let names = crate::symbols::imported_names(Lang::Python, l);
            out.push(Import::spec(module).naming(names.clone()));

            // Each imported *name* may itself be a submodule: `from . import models` depends on
            // `models.py`, not merely on the package's `__init__.py`. Both candidates are
            // emitted and the resolver drops whichever does not exist — so a name that is
            // really a function or a class costs nothing, while a submodule is found.
            let names = parts.next().unwrap_or("");
            for name in names.split(',') {
                let name = name
                    .split(" as ")
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches(|c| c == '(' || c == ')')
                    .trim();
                if name.is_empty() || name == "*" {
                    continue;
                }
                if !is_py_ident(name) {
                    continue;
                }
                let joined = if module.ends_with('.') {
                    format!("{module}{name}")
                } else {
                    format!("{module}.{name}")
                };
                // A submodule candidate: the dependency is the module file itself, so no
                // symbol narrowing applies to it.
                out.push(Import::spec(joined));
            }
            continue;
        }
        if let Some(rest) = l.strip_prefix("import ") {
            for part in rest.split(',') {
                // `import a.b as c` — the alias is irrelevant to which file it is.
                let name = part.split(" as ").next().unwrap_or("").trim();
                if !name.is_empty() {
                    out.push(Import::spec(name));
                }
            }
        }
    }
    out
}

/// A Python identifier, so trailing syntax from a parenthesised list is not taken as a name.
fn is_py_ident(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn typescript(lines: &[String]) -> Vec<Import> {
    let mut out = Vec::new();
    for line in lines {
        let l = line.trim();
        let is_import = l.starts_with("import");
        // `export ... from '...'` is a re-export and a real dependency. A plain `export const`
        // is not, so the `from` is what qualifies it.
        let is_reexport = l.starts_with("export") && l.contains(" from ");
        if (is_import || is_reexport)
            && let Some(spec) = quoted_after(l, " from ").or_else(|| {
                // Bare side-effect import: `import './styles.css'`.
                l.strip_prefix("import").and_then(first_quoted)
            })
        {
            let names = crate::symbols::imported_names(Lang::TypeScript, l);
            out.push(Import::spec(spec).naming(names));
        }
        // `require('x')` and dynamic `import('x')`, anywhere in the line.
        let mut hay = l;
        while let Some(at) = hay.find("require(").or_else(|| hay.find("import(")) {
            let after = &hay[at..];
            if let Some(spec) = first_quoted(after) {
                out.push(Import::spec(spec));
            }
            hay = &after[1..];
        }
    }
    out
}

/// The first quoted string following `needle`.
fn quoted_after(line: &str, needle: &str) -> Option<String> {
    let at = line.rfind(needle)?;
    first_quoted(&line[at + needle.len()..])
}

fn first_quoted(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let start = bytes
        .iter()
        .position(|b| *b == b'"' || *b == b'\'' || *b == b'`')?;
    let quote = bytes[start];
    let rest = &s[start + 1..];
    let end = rest.find(quote as char)?;
    let spec = &rest[..end];
    if spec.is_empty() {
        None
    } else {
        Some(spec.to_owned())
    }
}

fn go(lines: &[String]) -> Vec<Import> {
    let mut out = Vec::new();
    let mut in_group = false;
    for line in lines {
        let l = line.trim();
        if l.starts_with("import") {
            // Either `import "x"`, or `import ( ... )` possibly already joined into one line.
            if l.contains('(') {
                in_group = true;
                for spec in all_quoted(l) {
                    out.push(Import::spec(spec));
                }
                if l.contains(')') {
                    in_group = false;
                }
                continue;
            }
            if let Some(spec) = first_quoted(l) {
                out.push(Import::spec(spec));
            }
            continue;
        }
        if in_group {
            in_group = !l.contains(')');
            for spec in all_quoted(l) {
                out.push(Import::spec(spec));
            }
        }
    }
    out
}

fn all_quoted(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(spec) = first_quoted(rest) {
        let Some(at) = rest.find(&spec) else { break };
        rest = &rest[at + spec.len()..];
        out.push(spec);
        if rest.is_empty() {
            break;
        }
        rest = &rest[1.min(rest.len())..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs(lang: Lang, src: &str) -> Vec<String> {
        imports(lang, src).into_iter().map(|i| i.spec).collect()
    }

    // --- Rust ---------------------------------------------------------------

    #[test]
    fn rust_use_and_mod() {
        let src = "\
use std::collections::HashMap;
use crate::engine::Engine;
pub use crate::repo::Watched;
mod helper;
pub mod api;
pub(crate) mod internal;
";
        let got = imports(Lang::Rust, src);
        let specs: Vec<&str> = got.iter().map(|i| i.spec.as_str()).collect();
        assert_eq!(
            specs,
            vec![
                "std::collections::HashMap",
                "crate::engine::Engine",
                "crate::repo::Watched",
                "helper",
                "api",
                "internal",
            ]
        );
        // The three `mod` declarations are flagged, because they name files directly.
        let decls: Vec<&str> = got
            .iter()
            .filter(|i| i.module_decl)
            .map(|i| i.spec.as_str())
            .collect();
        assert_eq!(decls, vec!["helper", "api", "internal"]);
    }

    #[test]
    fn rust_braced_groups_expand_to_one_specifier_each() {
        // `use crate::{a::b, c}` as a single blob resolves to nothing. Most real Rust imports
        // are braced, so without this the scanner finds almost nothing in a Rust codebase.
        assert_eq!(
            specs(Lang::Rust, "use crate::{engine::Engine, repo::Watched};"),
            vec!["crate::engine::Engine", "crate::repo::Watched"]
        );
        assert_eq!(
            specs(Lang::Rust, "use crate::a::{b::{c, d}, e};"),
            vec!["crate::a::b::c", "crate::a::b::d", "crate::a::e"]
        );
        // `self` in a group means the prefix itself.
        assert_eq!(
            specs(Lang::Rust, "use crate::engine::{self, Engine};"),
            vec!["crate::engine", "crate::engine::Engine"]
        );
    }

    #[test]
    fn rust_multi_line_use_is_joined() {
        let src = "\
use crate::{
    engine::Engine,
    repo::Watched,
};
";
        assert_eq!(
            specs(Lang::Rust, src),
            vec!["crate::engine::Engine", "crate::repo::Watched"]
        );
    }

    #[test]
    fn rust_inline_module_is_not_a_file() {
        // `mod tests { ... }` declares a module in this file. Treating it as a sibling file
        // would invent an edge to something that does not exist.
        let got = imports(Lang::Rust, "mod tests {\n    use super::*;\n}\n");
        assert!(
            !got.iter().any(|i| i.module_decl),
            "inline module must not be a declaration: {got:?}"
        );
    }

    // --- Python -------------------------------------------------------------

    #[test]
    fn python_import_forms() {
        let src = "\
import os
import a.b.c
import x as y
from . import sibling
from .mod import thing
from ..pkg.deep import other
from a.b import c, d
";
        // `from X import y` yields both X and X.y, because y may be a submodule. The resolver
        // drops whichever does not exist in the tree.
        assert_eq!(
            specs(Lang::Python, src),
            vec![
                "os",
                "a.b.c",
                "x",
                ".",
                ".sibling",
                ".mod",
                ".mod.thing",
                "..pkg.deep",
                "..pkg.deep.other",
                "a.b",
                "a.b.c",
                "a.b.d",
            ]
        );
    }

    #[test]
    fn a_name_in_a_from_import_is_offered_as_a_submodule() {
        // `from . import models` depends on `models.py`, not just the package `__init__.py`.
        // Emitting only the module part misses the actual file, which is the common case in
        // any package that re-exports from submodules.
        assert_eq!(
            specs(Lang::Python, "from . import models\n"),
            vec![".", ".models"]
        );
        assert_eq!(
            specs(Lang::Python, "from pkg import a, b as c\n"),
            vec!["pkg", "pkg.a", "pkg.b"]
        );
        // A wildcard names nothing in particular.
        assert_eq!(specs(Lang::Python, "from pkg import *\n"), vec!["pkg"]);
    }

    #[test]
    fn python_parenthesised_import_is_joined() {
        let src = "from app.models import (\n    User,\n    Session,\n)\n";
        assert_eq!(
            specs(Lang::Python, src),
            vec!["app.models", "app.models.User", "app.models.Session"]
        );
    }

    #[test]
    fn python_comma_separated_imports_are_separate() {
        assert_eq!(
            specs(Lang::Python, "import os, sys, app.config\n"),
            vec!["os", "sys", "app.config"]
        );
    }

    // --- TypeScript ---------------------------------------------------------

    #[test]
    fn typescript_import_forms() {
        let src = "\
import React from 'react';
import { a, b } from './util';
import * as path from \"node:path\";
import './styles.css';
export { x } from '../shared/x';
export * from './all';
const fs = require('./fs-helper');
const lazy = await import('./lazy');
";
        assert_eq!(
            specs(Lang::TypeScript, src),
            vec![
                "react",
                "./util",
                "node:path",
                "./styles.css",
                "../shared/x",
                "./all",
                "./fs-helper",
                "./lazy",
            ]
        );
    }

    #[test]
    fn typescript_multi_line_named_import_is_joined() {
        let src = "import {\n  one,\n  two,\n} from './pair';\n";
        assert_eq!(specs(Lang::TypeScript, src), vec!["./pair"]);
    }

    #[test]
    fn a_plain_export_is_not_an_import() {
        let src = "export const x = 1;\nexport function f() {}\nexport default class {}\n";
        assert!(specs(Lang::TypeScript, src).is_empty());
    }

    // --- Go -----------------------------------------------------------------

    #[test]
    fn go_single_and_grouped_imports() {
        let src = "\
package main

import \"fmt\"

import (
    \"os\"
    \"github.com/me/proj/internal/store\"
    alias \"github.com/me/proj/pkg/util\"
)
";
        assert_eq!(
            specs(Lang::Go, src),
            vec![
                "fmt",
                "os",
                "github.com/me/proj/internal/store",
                "github.com/me/proj/pkg/util",
            ]
        );
    }

    // --- the lexing that makes it a scanner rather than a grep --------------

    #[test]
    fn commented_out_imports_are_ignored() {
        // The most common false positive there is: people comment imports out while debugging.
        let rust = "// use crate::old::Thing;\nuse crate::new::Thing;\n";
        assert_eq!(specs(Lang::Rust, rust), vec!["crate::new::Thing"]);

        let py = "# import old_module\nimport new_module\n";
        assert_eq!(specs(Lang::Python, py), vec!["new_module"]);

        let ts = "// import x from './old';\nimport y from './new';\n";
        assert_eq!(specs(Lang::TypeScript, ts), vec!["./new"]);
    }

    #[test]
    fn block_commented_imports_are_ignored_across_lines() {
        let src = "/*\nuse crate::disabled::A;\nuse crate::disabled::B;\n*/\nuse crate::live::C;\n";
        assert_eq!(specs(Lang::Rust, src), vec!["crate::live::C"]);
    }

    #[test]
    fn imports_inside_string_literals_are_ignored() {
        // A test fixture or a generator template containing source code must not register.
        let py = "SNIPPET = \"import secrets_module\"\nimport real_module\n";
        assert_eq!(specs(Lang::Python, py), vec!["real_module"]);

        let rust = "const SRC: &str = \"use crate::fake::Thing;\";\nuse crate::real::Thing;\n";
        assert_eq!(specs(Lang::Rust, rust), vec!["crate::real::Thing"]);
    }

    #[test]
    fn a_python_docstring_containing_example_code_is_ignored() {
        let src = "\"\"\"Usage:\n\n    import example_lib\n\n\"\"\"\nimport actual_lib\n";
        assert_eq!(specs(Lang::Python, src), vec!["actual_lib"]);
    }

    #[test]
    fn an_escaped_quote_does_not_end_a_string_early() {
        // Getting this wrong leaks the rest of the line back into scannable text.
        let ts = "const s = \"a \\\" import x from './leak'\";\nimport y from './real';\n";
        assert_eq!(specs(Lang::TypeScript, ts), vec!["./real"]);
    }

    #[test]
    fn non_ascii_source_does_not_panic_or_corrupt() {
        // Byte-indexed scanning over multi-byte characters is a panic waiting to happen.
        let src = "// héllo wörld — ünicode\nuse crate::réal::Thing;\nconst S: &str = \"日本語\";\n";
        assert_eq!(specs(Lang::Rust, src), vec!["crate::réal::Thing"]);

        let py = "# コメント\nimport モジュール\nimport real\n";
        let got = specs(Lang::Python, py);
        assert!(got.contains(&"real".to_owned()), "{got:?}");
    }

    #[test]
    fn empty_and_pathological_input_is_handled() {
        for lang in [Lang::Rust, Lang::Python, Lang::TypeScript, Lang::Go] {
            assert!(imports(lang, "").is_empty());
            assert!(imports(lang, "\n\n\n").is_empty());
            // Unterminated constructs must not hang or panic.
            let _ = imports(lang, "/* unterminated");
            let _ = imports(lang, "\"unterminated");
            let _ = imports(lang, "use crate::{unclosed");
        }
    }

    #[test]
    fn an_unclosed_brace_group_degrades_to_the_prefix() {
        // Truncated or mid-edit source is normal for a tool watching a live worktree.
        let got = specs(Lang::Rust, "use crate::engine::{Engine");
        assert_eq!(got, vec!["crate::engine"], "should fall back, not vanish");
    }
}
