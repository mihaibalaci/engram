//! Symbols a file defines, and symbols an import brings in.
//!
//! # Why this exists, narrowly
//!
//! File-level import edges over-warn. A restore of `api.rs` currently flags every file that
//! imports it, but if the restore only changes `W` and the importer uses `V`, that importer is
//! unaffected and the warning is noise. Noise on a confirmation dialog in front of a
//! destructive operation is not a cosmetic problem: it is how people learn to click through the
//! warning that matters.
//!
//! So the question here is deliberately not "what is the call graph". It is:
//!
//! > Which symbols does this file define, and which does that file import from it?
//!
//! Intersect the second with the symbols a restore actually changes, and the warning shrinks to
//! the files genuinely affected.
//!
//! # What this is not
//!
//! No call sites, no type resolution, no scoping, no inheritance, no re-export chasing. A
//! symbol is a name a file declares at its top level, and an imported symbol is a name written
//! in an import statement. Both are shallow syntax, both are checkable against each other, and
//! neither pretends to be a semantic model of the language.
//!
//! The same resolve-or-drop discipline applies: a symbol intersection only ever *narrows* a
//! warning that file-level edges already raised. If symbol extraction finds nothing — an
//! unsupported construct, a macro, a generated file — the caller keeps the file-level warning
//! rather than losing it. Being unable to refine is never allowed to look like being able to
//! clear.

use std::collections::{BTreeMap, BTreeSet};

use crate::Lang;

/// What kind of thing a declaration declares.
///
/// **The variant set is exactly what the four matchers can produce**, which is why there is no
/// `Method` variant (`go_def` returns early for a receiver, and a Rust method is not a top-level
/// declaration) and no `Module` variant (`rust_def` has no `mod` branch, so a module declaration
/// is not extracted at all). A wire token for a value nothing can emit is the same defect as a
/// zero standing in for unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Function,
    Struct,
    Enum,
    Trait,
    TypeAlias,
    Const,
    Static,
    Union,
    Macro,
    Class,
    Interface,
    Variable,
    /// Python's module-level binding case: `NAME = ...` could be a constant or a configured
    /// object, and this extractor genuinely cannot tell. A real variant rather than a default, so
    /// "cannot tell" is a value rather than a guess.
    Unknown,
}

impl Kind {
    /// Every kind, which is the source `--kind`'s accepted values are listed from.
    pub const ALL: [Self; 13] = [
        Self::Function,
        Self::Struct,
        Self::Enum,
        Self::Trait,
        Self::TypeAlias,
        Self::Const,
        Self::Static,
        Self::Union,
        Self::Macro,
        Self::Class,
        Self::Interface,
        Self::Variable,
        Self::Unknown,
    ];

    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::TypeAlias => "type_alias",
            Self::Const => "const",
            Self::Static => "static",
            Self::Union => "union",
            Self::Macro => "macro",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Variable => "variable",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.wire() == token)
    }
}

/// One top-level declaration.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Declaration {
    pub name: String,
    pub kind: Kind,
    /// One-based line in the original source.
    pub line: u32,
}

/// Top-level declarations with their kinds, ordered by `(line, name)`.
///
/// The widening [`defined`] is built on. Same matchers, same brace-depth rule, same
/// strip-comments-and-strings pass — the only difference is that the keyword each matcher
/// branched on is no longer thrown away.
#[must_use]
pub fn declarations(lang: Lang, source: &str) -> Vec<Declaration> {
    let cleaned = crate::scan::strip_for_symbols(lang, source);
    let lines: Vec<&str> = cleaned.lines().collect();
    // `include_impl_targets = false`: an `impl` in this file does not *declare* the type. Only
    // change detection folds impls in.
    let mut out: Vec<Declaration> = declaration_sites(lang, &lines, false)
        .into_iter()
        .map(|(line, name, kind)| Declaration {
            name,
            kind,
            line: u32::try_from(line + 1).unwrap_or(u32::MAX),
        })
        .collect();
    out.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.name.cmp(&b.name)));
    out
}

/// Names declared at a file's top level.
///
/// A `BTreeSet` so intersections are cheap and output order is stable. A thin wrapper over
/// [`declarations`]: this is a widening, not a change, and every existing assertion about it
/// holds unaltered.
#[must_use]
pub fn defined(lang: Lang, source: &str) -> BTreeSet<String> {
    declarations(lang, source)
        .into_iter()
        .map(|d| d.name)
        .collect()
}

/// Top-level declaration sites, as `(line index, name)` in source order.
///
/// # Why brace depth is tracked
///
/// Only Python has an indentation rule. In Rust, TypeScript and Go a method inside a block is
/// spelled exactly like a free function, so a line-oriented matcher picks up every method as a
/// top-level symbol. That broke change attribution in the worst direction: a method body edit
/// was credited to the *method* rather than to the type its `impl` block describes, so an
/// importer of the type was told nothing it used had changed. Depth tracking is what keeps a
/// declaration site meaning "top level".
fn declaration_sites(
    lang: Lang,
    lines: &[&str],
    include_impl_targets: bool,
) -> Vec<(usize, String, Kind)> {
    let mut sites = Vec::new();
    let mut depth = 0i32;

    for (i, raw) in lines.iter().enumerate() {
        let l = raw.trim();
        let top_level = depth <= 0;

        if top_level {
            let mut found = BTreeMap::new();
            match lang {
                Lang::Rust => {
                    rust_def(l, &mut found);
                    // An `impl T` block belongs to `T`. Without this a method change is
                    // attributed to whatever declaration preceded the block, so editing a
                    // method on an imported type looked like touching nothing the importer
                    // uses — a false *clear*, the one direction this must never fail in.
                    if include_impl_targets && let Some(target) = rust_impl_target(l) {
                        // An `impl` is not a declaration of the type, so the kind it carries
                        // here is never published: `declarations` passes `false` and this entry
                        // only ever reaches the block hashing, which discards it.
                        found.insert(target, Kind::Unknown);
                    }
                }
                // Indentation is the only thing separating a module-level binding from a local
                // or a method, so Python needs the untrimmed line.
                Lang::Python => {
                    if !raw.starts_with([' ', '\t']) {
                        python_def(l, &mut found);
                    }
                }
                Lang::TypeScript => typescript_def(l, &mut found),
                Lang::Go => go_def(l, &mut found),
            }
            for (name, kind) in found {
                sites.push((i, name, kind));
            }
        }

        if lang != Lang::Python {
            depth += l.matches(['{', '(', '[']).count() as i32;
            depth -= l.matches(['}', ')', ']']).count() as i32;
            depth = depth.max(0);
        }
    }
    sites
}

/// Each top-level symbol paired with a hash of its source block.
///
/// # Why blocks and not just names
///
/// Narrowing has to answer "did this symbol change", and a name set cannot: editing the body of
/// `fn thing()` leaves the name exactly where it was while changing everything an importer
/// depends on. So each declaration owns the lines from its own line up to the next top-level
/// declaration, and that block is hashed.
///
/// The block boundary is crude: anything this extractor does not recognise as a declaration —
/// an `impl` block, a macro invocation, free statements — attaches to whichever symbol came
/// before it, so editing such a region reports that symbol as changed. The direction of that
/// crudeness is deliberate. Over-warning costs a second look; telling someone a symbol is
/// untouched when its file moved underneath it is what makes a warning untrustworthy.
///
/// Comments and string contents are stripped before hashing, so churn in either cannot
/// register as a symbol change.
#[must_use]
pub fn symbol_blocks(lang: Lang, source: &str) -> std::collections::BTreeMap<String, u64> {
    let cleaned = crate::scan::strip_for_symbols(lang, source);
    let lines: Vec<&str> = cleaned.lines().collect();
    let sites = declaration_sites(lang, &lines, true);

    // Blocks are accumulated per name rather than overwritten: a type's `struct` declaration
    // and each of its `impl` blocks all contribute to whether that type changed.
    let mut blocks: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for (idx, (start, name, _kind)) in sites.iter().enumerate() {
        let end = sites
            .get(idx + 1)
            .map_or(lines.len(), |(next, _, _)| (*next).max(*start + 1));
        let block = lines[*start..end.min(lines.len())].join("\n");
        blocks.entry(name.clone()).or_default().push_str(&block);
    }

    blocks
        .into_iter()
        // Whitespace-insensitive: a reformat is not a semantic change, and reporting every
        // symbol as changed after a `cargo fmt` would make the whole signal useless.
        .map(|(name, text)| (name, hash_ignoring_whitespace(&text)))
        .collect()
}

/// The type an `impl` block is for, if the line opens one.
///
/// `impl Thing`, `impl<T> Thing<T>`, `impl Trait for Thing` — in every case the block describes
/// `Thing`, which is the name an importer would have brought in.
fn rust_impl_target(l: &str) -> Option<String> {
    let rest = l.strip_prefix("impl")?;
    // Skip generics on the impl itself: `impl<'a, T: Bound>`.
    let rest = if rest.starts_with('<') {
        let mut depth = 0i32;
        let mut end = None;
        for (i, c) in rest.char_indices() {
            match c {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        &rest[end?..]
    } else if rest.starts_with(char::is_whitespace) {
        rest
    } else {
        // `implementation_detail` — not an `impl` at all.
        return None;
    };

    // `impl Trait for Thing` names Thing; a bare `impl Thing` names Thing.
    let body = rest.trim();
    // `impl Trait for Thing` names Thing, so the segment after the last `for` wins.
    let target = body
        .rsplit(" for ")
        .next()
        .unwrap_or(body)
        .trim_start_matches('&')
        .trim();
    // Stop at a generic argument, a where-clause or the opening brace.
    let target = target
        .split(['<', '{', ' '])
        .next()
        .unwrap_or("")
        .trim_end_matches(':');
    is_symbolish(target).then(|| target.to_owned())
}

/// Symbols that differ between two versions of a file.
///
/// Added, removed, or changed in place. The union is what a restore of this file would disturb.
#[must_use]
pub fn changed_symbols(lang: Lang, old: &str, new: &str) -> BTreeSet<String> {
    let before = symbol_blocks(lang, old);
    let after = symbol_blocks(lang, new);
    let mut out = BTreeSet::new();
    for (name, hash) in &before {
        if after.get(name) != Some(hash) {
            out.insert(name.clone());
        }
    }
    for name in after.keys() {
        if !before.contains_key(name) {
            out.insert(name.clone());
        }
    }
    out
}

/// FNV-1a over non-whitespace bytes. Not a security primitive; it only needs to detect change.
fn hash_ignoring_whitespace(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes().filter(|b| !b.is_ascii_whitespace()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The names an import statement brings into scope.
///
/// Empty means "could not tell" — a glob import, a bare module import, a side-effect import —
/// and the caller must treat that as "cannot narrow", never as "imports nothing".
#[must_use]
pub fn imported_names(lang: Lang, spec_line: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let l = spec_line.trim();
    match lang {
        Lang::Rust => {
            // The last path segment of a `use` is the item, unless it is a glob or a module.
            // `use crate::api::V` brings in `V`; `use crate::api::*` brings in everything.
            for part in crate::scan::rust_use_leaves(l) {
                if let Some(last) = part.rsplit("::").next()
                    && is_symbolish(last)
                {
                    out.insert(last.to_owned());
                }
            }
        }
        Lang::Python => {
            // `from x import a, b as c` brings in `a` and `b`.
            if let Some((_, names)) = l.split_once(" import ") {
                for name in names.split(',') {
                    let name = name
                        .split(" as ")
                        .next()
                        .unwrap_or("")
                        .trim()
                        .trim_matches(|c| c == '(' || c == ')')
                        .trim();
                    if is_symbolish(name) {
                        out.insert(name.to_owned());
                    }
                }
            }
        }
        Lang::TypeScript => {
            // `import { a, b as c } from '...'` and `import d from '...'`.
            if let Some(open) = l.find('{')
                && let Some(close) = l[open..].find('}')
            {
                for name in l[open + 1..open + close].split(',') {
                    let name = name.split(" as ").next().unwrap_or("").trim();
                    // `type` modifiers on individual specifiers.
                    let name = name.strip_prefix("type ").unwrap_or(name).trim();
                    if is_symbolish(name) {
                        out.insert(name.to_owned());
                    }
                }
            }
            if let Some(rest) = l.strip_prefix("import ") {
                let head = rest.split(" from ").next().unwrap_or("").trim();
                // A default import: `import Foo from './foo'`. A namespace import (`* as x`)
                // brings in everything and must stay unnarrowable.
                if !head.contains('{') && !head.contains('*') && is_symbolish(head) {
                    out.insert(head.to_owned());
                }
            }
        }
        // Go imports a package and refers to its members as `pkg.Name`, so the import statement
        // itself names no symbols. Narrowing Go would need call-site analysis, which is out of
        // scope by design — Go edges therefore stay file-level.
        Lang::Go => {}
    }
    out
}

/// Plausible as a symbol name: an identifier, not a keyword-ish fragment or a glob.
fn is_symbolish(s: &str) -> bool {
    !s.is_empty()
        && s != "*"
        && s != "self"
        && s != "super"
        && s != "crate"
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Strip a leading visibility or modifier keyword, returning the rest.
fn after_keywords<'a>(line: &'a str, keywords: &[&str]) -> Option<&'a str> {
    let mut rest = line;
    loop {
        let before = rest;
        for kw in keywords {
            if let Some(r) = rest.strip_prefix(*kw) {
                rest = r.trim_start();
            }
        }
        if rest == before {
            return if rest.is_empty() { None } else { Some(rest) };
        }
    }
}

/// The identifier at the start of `s`, stopping at the first non-identifier character.
fn leading_ident(s: &str) -> Option<&str> {
    let end = s
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    let ident = &s[..end];
    is_symbolish(ident).then_some(ident)
}

fn rust_def(l: &str, out: &mut BTreeMap<String, Kind>) {
    // Visibility only. `const`, `async` and `unsafe` are deliberately absent: `const` is both a
    // modifier (`const fn f`) and a declaration keyword (`const LIMIT: u32`), and stripping it
    // up front turned every `pub const NAME` into an unrecognised line.
    const VIS: &[&str] = &[
        "pub(crate) ",
        "pub(super) ",
        "pub(in crate) ",
        "pub ",
        "default ",
    ];
    let Some(rest) = after_keywords(l, VIS) else {
        return;
    };

    for (kw, kind) in [
        ("struct ", Kind::Struct),
        ("enum ", Kind::Enum),
        ("trait ", Kind::Trait),
        ("type ", Kind::TypeAlias),
        ("const ", Kind::Const),
        ("static ", Kind::Static),
        ("union ", Kind::Union),
        ("macro_rules!", Kind::Macro),
    ] {
        if let Some(after) = rest.strip_prefix(kw)
            && let Some(name) = leading_ident(after.trim_start())
        {
            out.insert(name.to_owned(), kind);
            return;
        }
    }

    // Functions, whose modifiers are consumed only on this path so they cannot swallow a
    // `const` that was introducing a constant.
    let mut r = rest;
    loop {
        let before = r;
        for m in ["const ", "async ", "unsafe ", "extern \"C\" ", "extern "] {
            if let Some(x) = r.strip_prefix(m) {
                r = x.trim_start();
            }
        }
        if r == before {
            break;
        }
    }
    if let Some(after) = r.strip_prefix("fn ")
        && let Some(name) = leading_ident(after.trim_start())
    {
        out.insert(name.to_owned(), Kind::Function);
    }
}

fn python_def(l: &str, out: &mut BTreeMap<String, Kind>) {
    for (kw, kind) in [
        ("def ", Kind::Function),
        ("class ", Kind::Class),
        ("async def ", Kind::Function),
    ] {
        if let Some(after) = l.strip_prefix(kw)
            && let Some(name) = leading_ident(after.trim_start())
        {
            out.insert(name.to_owned(), kind);
            return;
        }
    }
    // A module-level binding: `NAME = ...`, which is how Python exposes constants. Only
    // unindented lines reach here, so this does not pick up local variables.
    if let Some((lhs, _)) = l.split_once('=')
        && !l.starts_with('=')
        && !lhs.contains('(')
        && !lhs.ends_with(['!', '<', '>', '+', '-', '*', '/'])
        && let Some(name) = leading_ident(lhs.trim())
        && lhs.trim() == name
    {
        // A module-level binding could be a constant or a configured object, and nothing on this
        // line says which. `Unknown` is the honest answer.
        out.insert(name.to_owned(), Kind::Unknown);
    }
}

fn typescript_def(l: &str, out: &mut BTreeMap<String, Kind>) {
    const MODS: &[&str] = &["export ", "default ", "declare ", "abstract ", "async "];
    let Some(rest) = after_keywords(l, MODS) else {
        return;
    };
    for (kw, kind) in [
        ("function ", Kind::Function),
        ("class ", Kind::Class),
        ("interface ", Kind::Interface),
        ("type ", Kind::TypeAlias),
        ("enum ", Kind::Enum),
        ("const ", Kind::Const),
        ("let ", Kind::Variable),
        ("var ", Kind::Variable),
    ] {
        if let Some(after) = rest.strip_prefix(kw)
            && let Some(name) = leading_ident(after.trim_start())
        {
            out.insert(name.to_owned(), kind);
            return;
        }
    }
}

fn go_def(l: &str, out: &mut BTreeMap<String, Kind>) {
    for (kw, kind) in [
        ("func ", Kind::Function),
        ("type ", Kind::TypeAlias),
        ("const ", Kind::Const),
        ("var ", Kind::Variable),
    ] {
        if let Some(after) = l.strip_prefix(kw) {
            let after = after.trim_start();
            // A method has a receiver: `func (s *Store) Get()`. The exported name is `Get`,
            // but it is reached as a method rather than imported, so it is not a file symbol.
            if after.starts_with('(') {
                return;
            }
            if let Some(name) = leading_ident(after) {
                // `type X struct {` / `type X interface {` resolve further: the token after the
                // name says which, and a bare `type X = Y` stays an alias.
                let kind = if kw == "type " {
                    go_type_kind(&after[name.len()..])
                } else {
                    kind
                };
                out.insert(name.to_owned(), kind);
            }
            return;
        }
    }
}

/// What follows a Go `type X` name decides the kind.
fn go_type_kind(after_name: &str) -> Kind {
    let rest = after_name.trim_start().trim_start_matches('=').trim_start();
    if rest.starts_with("struct") {
        Kind::Struct
    } else if rest.starts_with("interface") {
        Kind::Interface
    } else {
        Kind::TypeAlias
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defs(lang: Lang, src: &str) -> Vec<String> {
        defined(lang, src).into_iter().collect()
    }

    #[test]
    fn rust_declarations() {
        let src = "\
pub fn visible() {}
fn private_too() {}
pub struct Thing { field: u8 }
pub(crate) enum Kind { A, B }
pub trait Doer { fn go(&self); }
pub type Alias = u8;
pub const LIMIT: u32 = 5;
static GLOBAL: u8 = 0;
pub async fn fetch() {}
impl Thing { pub fn method(&self) {} }
";
        let got = defs(Lang::Rust, src);
        for want in [
            "visible",
            "private_too",
            "Thing",
            "Kind",
            "Doer",
            "Alias",
            "LIMIT",
            "GLOBAL",
            "fetch",
        ] {
            assert!(got.contains(&want.to_owned()), "missing {want}: {got:?}");
        }
        // A method inside an impl is reached through its type, not imported by name.
        assert!(!got.contains(&"method".to_owned()), "{got:?}");
    }

    #[test]
    fn python_declarations() {
        let src = "\
def handler(request):
    helper = 1
    return helper

class User:
    def method(self):
        pass

LIMIT = 100
_private = 2
";
        let got = defs(Lang::Python, src);
        assert!(got.contains(&"handler".to_owned()), "{got:?}");
        assert!(got.contains(&"User".to_owned()), "{got:?}");
        assert!(got.contains(&"LIMIT".to_owned()), "{got:?}");
        // Indented names are locals and members, not module symbols.
        assert!(!got.contains(&"helper".to_owned()), "{got:?}");
        assert!(!got.contains(&"method".to_owned()), "{got:?}");
    }

    #[test]
    fn typescript_declarations() {
        let src = "\
export function load() {}
export const VALUE = 1;
export class Store {}
export interface User { id: string }
export type Id = string;
export enum Kind { A }
function notExported() {}
export default class App {}
";
        let got = defs(Lang::TypeScript, src);
        for want in [
            "load",
            "VALUE",
            "Store",
            "User",
            "Id",
            "Kind",
            "notExported",
            "App",
        ] {
            assert!(got.contains(&want.to_owned()), "missing {want}: {got:?}");
        }
    }

    #[test]
    fn go_declarations() {
        let src = "\
package store

func Get() {}
func (s *Store) Method() {}
type Store struct {}
const Limit = 5
var Default = 1
";
        let got = defs(Lang::Go, src);
        for want in ["Get", "Store", "Limit", "Default"] {
            assert!(got.contains(&want.to_owned()), "missing {want}: {got:?}");
        }
        assert!(
            !got.contains(&"Method".to_owned()),
            "a method is reached through its receiver, not imported: {got:?}"
        );
    }

    #[test]
    fn declarations_in_comments_and_strings_are_ignored() {
        // Same discipline as the import scanner. A commented-out function must not look
        // defined, or a restore that removes the comment reads as removing a symbol.
        let rust =
            "// pub fn ghost() {}\nconst SRC: &str = \"pub fn fake() {}\";\npub fn real() {}\n";
        let got = defs(Lang::Rust, rust);
        assert!(got.contains(&"real".to_owned()), "{got:?}");
        assert!(!got.contains(&"ghost".to_owned()), "{got:?}");
        assert!(!got.contains(&"fake".to_owned()), "{got:?}");

        let py = "# def ghost(): pass\n'''\ndef docstring_example(): pass\n'''\ndef real(): pass\n";
        let got = defs(Lang::Python, py);
        assert!(got.contains(&"real".to_owned()), "{got:?}");
        assert!(!got.contains(&"ghost".to_owned()), "{got:?}");
        assert!(!got.contains(&"docstring_example".to_owned()), "{got:?}");
    }

    // --- imported names -----------------------------------------------------

    #[test]
    fn rust_imported_names() {
        let names = |l: &str| {
            imported_names(Lang::Rust, l)
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(names("use crate::api::V;"), vec!["V"]);
        assert_eq!(
            names("use crate::api::{V, W};"),
            vec!["V", "W"],
            "a braced group names several symbols"
        );
        assert_eq!(
            names("use crate::api::nested::{Deep, Deeper};"),
            vec!["Deep", "Deeper"]
        );
        // A glob brings in everything, so nothing can be narrowed away.
        assert!(
            names("use crate::api::*;").is_empty(),
            "a glob must be unnarrowable, not empty-meaning-nothing"
        );
    }

    #[test]
    fn python_imported_names() {
        let names = |l: &str| {
            imported_names(Lang::Python, l)
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(names("from .models import User"), vec!["User"]);
        assert_eq!(
            names("from .models import User, Session as S"),
            vec!["Session", "User"]
        );
        assert!(names("from .models import *").is_empty());
        assert!(
            names("import models").is_empty(),
            "a module import names no symbols and cannot be narrowed"
        );
    }

    #[test]
    fn typescript_imported_names() {
        let names = |l: &str| {
            imported_names(Lang::TypeScript, l)
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(names("import { load } from './store';"), vec!["load"]);
        assert_eq!(
            names("import { load, save as put } from './store';"),
            vec!["load", "save"]
        );
        assert_eq!(names("import { type User } from './types';"), vec!["User"]);
        assert_eq!(names("import App from './app';"), vec!["App"]);
        assert!(
            names("import * as path from 'node:path';").is_empty(),
            "a namespace import reaches everything"
        );
        assert!(names("import './styles.css';").is_empty());
    }

    #[test]
    fn go_imports_name_no_symbols_by_design() {
        // Go refers to package members as `pkg.Name`, so narrowing would need call sites,
        // which is out of scope. Go edges stay file-level and that is reported, not hidden.
        assert!(imported_names(Lang::Go, "\"github.com/me/proj/store\"").is_empty());
    }

    // --- kinds --------------------------------------------------------------

    fn kinds(lang: Lang, src: &str) -> Vec<(String, Kind)> {
        declarations(lang, src)
            .into_iter()
            .map(|d| (d.name, d.kind))
            .collect()
    }

    #[test]
    fn rust_kinds_come_from_the_keyword_each_matcher_already_branched_on() {
        let src = "\
pub fn visible() {}
pub struct Thing { field: u8 }
pub(crate) enum Kind { A, B }
pub trait Doer { fn go(&self); }
pub type Alias = u8;
pub const LIMIT: u32 = 5;
static GLOBAL: u8 = 0;
pub union Both { a: u8 }
macro_rules! shout { () => {} }
pub async fn fetch() {}
";
        let got = kinds(Lang::Rust, src);
        for want in [
            ("visible", Kind::Function),
            ("Thing", Kind::Struct),
            ("Kind", Kind::Enum),
            ("Doer", Kind::Trait),
            ("Alias", Kind::TypeAlias),
            ("LIMIT", Kind::Const),
            ("GLOBAL", Kind::Static),
            ("Both", Kind::Union),
            ("shout", Kind::Macro),
            ("fetch", Kind::Function),
        ] {
            assert!(
                got.contains(&(want.0.to_owned(), want.1)),
                "missing {want:?} in {got:?}"
            );
        }
    }

    #[test]
    fn python_kinds_include_the_honest_unknown() {
        let got = kinds(
            Lang::Python,
            "def handler(request):\n    pass\n\nclass User:\n    pass\n\nLIMIT = 100\n",
        );
        assert!(
            got.contains(&("handler".to_owned(), Kind::Function)),
            "{got:?}"
        );
        assert!(got.contains(&("User".to_owned(), Kind::Class)), "{got:?}");
        assert!(
            got.contains(&("LIMIT".to_owned(), Kind::Unknown)),
            "a module-level binding could be a constant or a configured object, and this \
             extractor cannot tell: {got:?}"
        );
    }

    #[test]
    fn typescript_kinds_cover_its_declaration_keywords() {
        let src = "\
export function load() {}
export const VALUE = 1;
export let mutable = 2;
export var legacy = 3;
export class Store {}
export interface User { id: string }
export type Id = string;
export enum Colour { A }
";
        let got = kinds(Lang::TypeScript, src);
        for want in [
            ("load", Kind::Function),
            ("VALUE", Kind::Const),
            ("mutable", Kind::Variable),
            ("legacy", Kind::Variable),
            ("Store", Kind::Class),
            ("User", Kind::Interface),
            ("Id", Kind::TypeAlias),
            ("Colour", Kind::Enum),
        ] {
            assert!(
                got.contains(&(want.0.to_owned(), want.1)),
                "missing {want:?} in {got:?}"
            );
        }
    }

    #[test]
    fn go_type_declarations_resolve_to_what_follows_the_name() {
        let src = "\
package store

func Get() {}
type Store struct {}
type Reader interface {}
type Id = string
const Limit = 5
var Default = 1
";
        let got = kinds(Lang::Go, src);
        for want in [
            ("Get", Kind::Function),
            ("Store", Kind::Struct),
            ("Reader", Kind::Interface),
            ("Id", Kind::TypeAlias),
            ("Limit", Kind::Const),
            ("Default", Kind::Variable),
        ] {
            assert!(
                got.contains(&(want.0.to_owned(), want.1)),
                "missing {want:?} in {got:?}"
            );
        }
        // A receiver method is not a declaration, so there is no `Method` variant to give it.
        assert!(!got.iter().any(|(n, _)| n == "Method"), "{got:?}");
    }

    #[test]
    fn every_kind_round_trips_through_its_wire_token() {
        let mut seen = BTreeSet::new();
        for k in Kind::ALL {
            assert_eq!(Kind::parse(k.wire()), Some(k), "{k:?}");
            assert!(seen.insert(k.wire()), "{k:?} shares a token");
        }
        assert_eq!(seen.len(), 13);
        assert_eq!(
            Kind::parse("method"),
            None,
            "a method is never a declaration"
        );
        assert_eq!(Kind::parse("module"), None, "no matcher extracts a module");
    }

    #[test]
    fn declarations_are_ordered_by_line_then_name() {
        let src = "pub struct B;\npub struct A;\npub fn c() {}\n";
        let got = declarations(Lang::Rust, src);
        assert_eq!(
            got.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            vec!["B", "A", "c"]
        );
        assert_eq!(got[0].line, 1);
        assert_eq!(got[1].line, 2);
        assert_eq!(got[2].line, 3);
    }

    #[test]
    fn defined_is_exactly_the_names_declarations_reports() {
        // The widening is a widening: `defined` must stay the name set it always was.
        let src = "pub fn a() {}\npub struct B;\nconst C: u8 = 1;\n";
        let names: BTreeSet<String> = declarations(Lang::Rust, src)
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(defined(Lang::Rust, src), names);
    }

    #[test]
    fn pathological_input_is_safe() {
        for lang in [Lang::Rust, Lang::Python, Lang::TypeScript, Lang::Go] {
            assert!(defined(lang, "").is_empty());
            let _ = defined(lang, "pub fn \u{1F600}() {}");
            let _ = defined(lang, "const ");
            let _ = imported_names(lang, "");
            let _ = imported_names(lang, "use {{{");
        }
    }
}

#[cfg(test)]
mod change_tests {
    use super::*;

    #[test]
    fn a_body_edit_is_a_change_even_though_the_name_is_identical() {
        // The reason blocks are hashed rather than names compared. An importer of `thing`
        // cares very much that its body changed, and a name set cannot see it.
        let old = "pub fn thing() -> u32 { 1 }\npub fn other() -> u32 { 2 }\n";
        let new = "pub fn thing() -> u32 { 99 }\npub fn other() -> u32 { 2 }\n";
        let changed = changed_symbols(Lang::Rust, old, new);
        assert!(changed.contains("thing"), "{changed:?}");
        assert!(
            !changed.contains("other"),
            "an untouched symbol must not be reported: {changed:?}"
        );
    }

    #[test]
    fn additions_and_removals_both_count() {
        let old = "pub fn kept() {}\npub fn removed() {}\n";
        let new = "pub fn kept() {}\npub fn added() {}\n";
        let changed = changed_symbols(Lang::Rust, old, new);
        assert!(changed.contains("removed"), "{changed:?}");
        assert!(changed.contains("added"), "{changed:?}");
        assert!(!changed.contains("kept"), "{changed:?}");
    }

    #[test]
    fn identical_files_change_nothing() {
        let src = "pub fn a() {}\npub struct B;\npub const C: u8 = 1;\n";
        assert!(changed_symbols(Lang::Rust, src, src).is_empty());
    }

    #[test]
    fn reformatting_is_not_a_semantic_change() {
        // Otherwise one `cargo fmt` reports every symbol in the repository as changed and the
        // narrowing is worth nothing.
        let old = "pub fn thing() -> u32 { 1 }\n";
        let new = "pub fn thing() -> u32 {\n    1\n}\n";
        assert!(
            changed_symbols(Lang::Rust, old, new).is_empty(),
            "whitespace-only differences must not register"
        );
    }

    #[test]
    fn python_and_typescript_changes_are_detected_too() {
        let changed = changed_symbols(
            Lang::Python,
            "def handler():\n    return 1\n\nLIMIT = 10\n",
            "def handler():\n    return 2\n\nLIMIT = 10\n",
        );
        assert!(changed.contains("handler"), "{changed:?}");
        assert!(!changed.contains("LIMIT"), "{changed:?}");

        let changed = changed_symbols(
            Lang::TypeScript,
            "export const A = 1;\nexport const B = 2;\n",
            "export const A = 1;\nexport const B = 3;\n",
        );
        assert!(changed.contains("B"), "{changed:?}");
        assert!(!changed.contains("A"), "{changed:?}");
    }

    #[test]
    fn a_file_with_no_recognised_symbols_reports_no_change_and_the_caller_must_not_clear() {
        // Unsupported constructs, generated code, a macro-heavy file. The empty answer here
        // means "cannot refine", and the caller is required to keep the file-level warning —
        // that contract is stated in the module docs and asserted at the engine layer.
        let old = "macro_generated! { stuff }\n";
        let new = "macro_generated! { different }\n";
        assert!(changed_symbols(Lang::Rust, old, new).is_empty());
        assert!(symbol_blocks(Lang::Rust, old).is_empty());
    }

    #[test]
    fn a_comment_edit_is_not_a_symbol_change() {
        // Comments are stripped before anything is hashed, so an edit to one cannot register —
        // better than the block attribution alone would give, and worth pinning down because
        // comment churn around a symbol would otherwise look like the symbol changing.
        let old = "pub fn a() {}\n// note\npub fn b() {}\n";
        let new = "pub fn a() {}\n// a thoroughly different note\npub fn b() {}\n";
        assert!(changed_symbols(Lang::Rust, old, new).is_empty());
    }

    #[test]
    fn unrecognised_code_attaches_to_the_preceding_symbol_and_over_warns() {
        // The real consequence of coarse block boundaries. A macro invocation at the top level
        // declares nothing this extractor can name, so its lines belong to whichever
        // declaration came before — and editing it reports that declaration as changed.
        //
        // That is the direction to be wrong in. Over-warning costs a user a second look;
        // claiming a symbol is untouched when its file moved underneath it is the failure that
        // makes the whole warning untrustworthy.
        let old = "pub fn a() {}\ngenerate_things!(alpha);\npub fn b() {}\n";
        let new = "pub fn a() {}\ngenerate_things!(beta);\npub fn b() {}\n";
        let changed = changed_symbols(Lang::Rust, old, new);
        assert!(
            changed.contains("a"),
            "coarse attribution must err towards warning: {changed:?}"
        );
        assert!(!changed.contains("b"), "{changed:?}");
    }

    #[test]
    fn an_impl_block_is_attributed_to_its_type_not_to_the_declaration_above_it() {
        // Stronger than the coarse fallback, and the case that matters: a method edit must land
        // on the type an importer brought in, not on whatever happened to precede the block.
        let old = "pub fn before() {}\n\nimpl Thing {\n    fn q(&self) -> u8 { 1 }\n}\n";
        let new = "pub fn before() {}\n\nimpl Thing {\n    fn q(&self) -> u8 { 2 }\n}\n";
        let changed = changed_symbols(Lang::Rust, old, new);
        assert!(changed.contains("Thing"), "{changed:?}");
        assert!(
            !changed.contains("before"),
            "the preceding declaration is untouched and must not be blamed: {changed:?}"
        );
        assert!(
            !changed.contains("q"),
            "a method is not a top-level symbol an importer can name: {changed:?}"
        );
    }
}

#[cfg(test)]
mod impl_tests {
    use super::*;

    #[test]
    fn impl_targets_are_recognised_in_their_usual_forms() {
        assert_eq!(rust_impl_target("impl Thing {").as_deref(), Some("Thing"));
        assert_eq!(
            rust_impl_target("impl<'a> Thing<'a> {").as_deref(),
            Some("Thing")
        );
        assert_eq!(
            rust_impl_target("impl Display for Thing {").as_deref(),
            Some("Thing")
        );
        assert_eq!(
            rust_impl_target("impl<T: Clone> Trait<T> for Thing<T> {").as_deref(),
            Some("Thing")
        );
        // Not an impl at all.
        assert_eq!(rust_impl_target("implementation_note();"), None);
        assert_eq!(rust_impl_target("pub fn f() {}"), None);
    }

    #[test]
    fn a_method_change_counts_as_a_change_to_its_type() {
        // The bug this fixes was a false *clear*: a method edit was attributed to whatever
        // declaration preceded the impl block, so an importer of the type was told nothing it
        // used had changed.
        let old = "\
pub struct Snapshot;

impl Snapshot {
    pub fn ref_name(&self) -> String { String::new() }
}

pub fn unrelated() {}
";
        let new = old.replace("String::new()", "String::from(\"x\")");
        let changed = changed_symbols(Lang::Rust, old, &new);
        assert!(
            changed.contains("Snapshot"),
            "a method edit must register against its type: {changed:?}"
        );
        assert!(
            !changed.contains("unrelated"),
            "and must not bleed onto the next declaration: {changed:?}"
        );
    }

    #[test]
    fn a_trait_impl_change_counts_against_the_type_not_the_trait() {
        let old = "pub struct T;\nimpl Display for T {\n    fn fmt(&self) -> u8 { 1 }\n}\n";
        let new = "pub struct T;\nimpl Display for T {\n    fn fmt(&self) -> u8 { 2 }\n}\n";
        let changed = changed_symbols(Lang::Rust, old, new);
        assert!(changed.contains("T"), "{changed:?}");
        assert!(!changed.contains("Display"), "{changed:?}");
    }

    #[test]
    fn an_impl_block_does_not_make_the_type_look_declared_here() {
        // `defined` answers "what does this file declare", and an impl in another file does not
        // declare the type. Only `symbol_blocks` folds impls in, for change detection.
        let src = "impl Thing {\n    pub fn method(&self) {}\n}\n";
        assert!(
            !defined(Lang::Rust, src).contains("Thing"),
            "an impl is not a declaration"
        );
        assert!(
            symbol_blocks(Lang::Rust, src).contains_key("Thing"),
            "but it must contribute to whether Thing changed"
        );
    }
}
