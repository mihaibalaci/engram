//! The per-request work budget, and the only loop that reads file content for a view.
//!
//! # Why a budget at all
//!
//! These views compute on demand: there is no derived cache, no background warm-up and no
//! derived table. That is a decision rather than a hope only if the work one request may do is
//! bounded, stated and reported — which is what this module is. The budget is passed by value
//! into every derivation and comes back on the response as the [`Derivation`] ledger.
//!
//! # Why the reader is a trait
//!
//! The enforcement rules are the valuable part: the budget is checked *before* each read, an
//! over-size blob is not read and does not consume the file budget, a read error is counted and
//! named. All three are properties of this loop, and a loop that could only be driven by a real
//! git repository could only be tested by building one. So content arrives through
//! [`BlobReader`], the daemon passes [`WorktreeBlobs`], and the tests pass a map.

use std::collections::BTreeMap;

use engram_graph::Lang;
use engram_graph::entrypoints::ContentFlags;
use engram_graph::symbols::Declaration;

use super::ledger::Derivation;

/// How much file content one request may read.
///
/// Both bounds are enforced; whichever is reached first stops the pass, and which one it was is
/// reported in [`Derivation::budget_exhausted`] together with the budget by value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub max_files: u32,
    pub max_ms: u32,
    pub max_blob_bytes: u64,
}

/// Blob reads per symbol request. Deterministic, so a test can assert on it.
pub const SYMBOL_FILES_PER_REQUEST: u32 = 1_000;

/// Dead-code reads at most one page of candidates, and `limit`'s own maximum is 500.
pub const DEADCODE_FILES_PER_REQUEST: u32 = 500;

/// Wall-clock guard, under the two-second response ceiling with room for the SQL and the
/// serialisation.
///
/// **Never the bound a test asserts on** — `max_files` is, because wall clock is not
/// reproducible in CI.
pub const DERIVE_BUDGET_MS: u32 = 1_200;

/// Largest blob a view will read.
///
/// One megabyte is the same order as the rest of the product's budgets and two orders above the
/// largest source file in this workspace. The cap exists for vendored bundles and checked-in
/// generated output, which are precisely the files these views have nothing useful to say about.
pub const MAX_BLOB_BYTES: u64 = 1 << 20;

impl Budget {
    /// The symbol surfaces' budget.
    #[must_use]
    pub const fn symbols() -> Self {
        Self {
            max_files: SYMBOL_FILES_PER_REQUEST,
            max_ms: DERIVE_BUDGET_MS,
            max_blob_bytes: MAX_BLOB_BYTES,
        }
    }

    /// The dead-code dimension's budget, bounded by the page the caller asked for.
    #[must_use]
    pub const fn dead_code(limit: u32) -> Self {
        Self {
            max_files: if limit < DEADCODE_FILES_PER_REQUEST {
                limit
            } else {
                DEADCODE_FILES_PER_REQUEST
            },
            max_ms: DERIVE_BUDGET_MS,
            max_blob_bytes: MAX_BLOB_BYTES,
        }
    }
}

/// Where file content comes from.
///
/// `size` must answer **without** reading the content, or the cap it serves would be paid for by
/// the read it exists to prevent.
pub trait BlobReader {
    fn size(&self, path: &str, oid: gix::ObjectId) -> Result<u64, String>;
    fn read(&self, path: &str, oid: gix::ObjectId) -> Result<Vec<u8>, String>;
}

/// The daemon's reader: the object database of the snapshot tree, never the working tree.
///
/// A snapshot tree has the capture policy already applied, so a view reading from it cannot open
/// a `.env` the policy refused — and immutable objects cannot change under a request.
pub struct WorktreeBlobs<'a>(pub &'a engram_git::Worktree);

impl BlobReader for WorktreeBlobs<'_> {
    fn size(&self, _path: &str, oid: gix::ObjectId) -> Result<u64, String> {
        engram_git::blob_size(self.0, oid).map_err(|e| e.to_string())
    }

    fn read(&self, _path: &str, oid: gix::ObjectId) -> Result<Vec<u8>, String> {
        engram_git::read_blob(self.0, oid).map_err(|e| e.to_string())
    }
}

/// Decoded text for the files a request's budget allowed, with the ledger that explains the rest.
pub struct Texts {
    /// Path to decoded content, in tree-path order.
    pub texts: BTreeMap<String, String>,
    pub ledger: Derivation,
}

/// Read and decode the content of `files`, under `budget`.
///
/// `files` is consumed in the order given, which every caller has already made deterministic
/// (tree-path ascending, or the page order the endpoint chose). The rules, in the order the loop
/// applies them:
///
/// - `files_needed` is set from `files.len()` **before** the loop, so the denominator is the real
///   one rather than the number the budget happened to allow.
/// - Before each read: if the file budget or the time budget is spent, the loop stops, every
///   remaining path is counted in `files_over_budget`, and `budget_exhausted` is set.
/// - A blob larger than `max_blob_bytes` is **not read**, counts in `files_over_budget`, and does
///   **not** consume `max_files` — one vendored bundle cannot push real files out of the budget.
/// - A read error, or a size that cannot be determined, counts in `files_unreadable` and names
///   the path.
/// - Decoding is `from_utf8_lossy`, matching the import scanner: a file with one invalid byte
///   still has readable declarations, and giving up on it silently loses all of them.
///
/// One read and one decode per file, whatever the caller does with the text — which is the one
/// property of the deleted warm-up worth keeping.
pub fn read_texts(
    files: &[(String, gix::ObjectId)],
    budget: Budget,
    blobs: &dyn BlobReader,
) -> Texts {
    let started = std::time::Instant::now();
    let mut ledger = Derivation {
        files_needed: u32::try_from(files.len()).unwrap_or(u32::MAX),
        budget_files: budget.max_files,
        budget_ms: budget.max_ms,
        ..Derivation::default()
    };
    let mut texts = BTreeMap::new();

    for (i, (path, oid)) in files.iter().enumerate() {
        let out_of_files = ledger.files_read >= budget.max_files;
        let out_of_time =
            u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX) >= budget.max_ms;
        if out_of_files || out_of_time {
            ledger.budget_exhausted = true;
            ledger.files_over_budget += u32::try_from(files.len() - i).unwrap_or(u32::MAX);
            break;
        }

        match blobs.size(path, *oid) {
            Ok(size) if size > budget.max_blob_bytes => {
                // Not read, and the file budget is untouched: this path cost nothing, so it
                // must not cost a real file its place.
                ledger.files_over_budget += 1;
                continue;
            }
            Ok(_) => {}
            Err(_) => {
                ledger.note_unreadable(path);
                continue;
            }
        }

        match blobs.read(path, *oid) {
            Ok(bytes) => {
                ledger.files_read += 1;
                texts.insert(path.clone(), String::from_utf8_lossy(&bytes).into_owned());
            }
            Err(_) => ledger.note_unreadable(path),
        }
    }

    ledger.settle();
    ledger.build_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
    Texts { texts, ledger }
}

/// Top-level declarations for the files a request's budget allowed.
///
/// A path whose extension has no scanner yields no declarations and is not read: there is
/// nothing to parse, and reading it would spend budget a scanned file needs.
pub fn derive_symbols(
    files: &[(String, gix::ObjectId)],
    budget: Budget,
    blobs: &dyn BlobReader,
) -> (BTreeMap<String, Vec<Declaration>>, Derivation) {
    let scanned: Vec<(String, gix::ObjectId)> = files
        .iter()
        .filter(|(p, _)| Lang::of(p).is_some())
        .cloned()
        .collect();
    let Texts { texts, ledger } = read_texts(&scanned, budget, blobs);
    let mut out = BTreeMap::new();
    for (path, text) in &texts {
        if let Some(lang) = Lang::of(path) {
            out.insert(path.clone(), engram_graph::declarations(lang, text));
        }
    }
    (out, ledger)
}

/// The content flags the dead-code tiering needs, for the files a request's budget allowed.
///
/// `examined` is what makes the result honest: a path folded in and in none of the flag sets was
/// looked at and found clean, while a path never folded in was never looked at, and those are
/// different answers.
pub fn derive_flags(
    files: &[(String, gix::ObjectId)],
    budget: Budget,
    blobs: &dyn BlobReader,
) -> (ContentFlags, Derivation) {
    let Texts { texts, ledger } = read_texts(files, budget, blobs);
    let mut flags = ContentFlags::default();
    for (path, text) in &texts {
        flags.note_file(path, text);
    }
    (flags, ledger)
}

/// Read every manifest in `wanted` from the snapshot tree, keeping what could not be read.
///
/// Shared by `arch/deps` and the dead-code dimension, so both name the same failures: a manifest
/// that cannot be read declares nothing, and an answer built without it has to say so rather
/// than skip it. Bounded by the manifest count, not by a request budget; an over-size blob is
/// refused rather than read. A manifest path with no blob id in `oids` is not in the tree and is
/// skipped.
pub fn read_manifests(
    blobs: &dyn BlobReader,
    wanted: &[(String, engram_graph::manifests::ManifestKind)],
    oids: &BTreeMap<&str, gix::ObjectId>,
) -> (Vec<(String, String)>, Vec<engram_rpc::ManifestFailure>) {
    let mut texts = Vec::new();
    let mut unreadable = Vec::new();
    for (path, _kind) in wanted {
        let Some(oid) = oids.get(path.as_str()).copied() else {
            continue;
        };
        match read_manifest(blobs, path, oid) {
            Ok(text) => texts.push((path.clone(), text)),
            Err(reason) => unreadable.push(engram_rpc::ManifestFailure {
                manifest: path.clone(),
                line: None,
                reason,
            }),
        }
    }
    (texts, unreadable)
}

/// Read one manifest blob, refusing an over-size one rather than reading it.
fn read_manifest(blobs: &dyn BlobReader, path: &str, oid: gix::ObjectId) -> Result<String, String> {
    let size = blobs.size(path, oid)?;
    if size > MAX_BLOB_BYTES {
        return Err(format!("blob larger than {MAX_BLOB_BYTES} bytes, not read"));
    }
    let bytes = blobs.read(path, oid)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reader over a map, so the budget rules are testable without a git repository.
    struct Fake {
        /// Path to (reported size, content). `None` content is a read that fails.
        files: BTreeMap<String, (u64, Option<String>)>,
        /// Paths whose size cannot be determined.
        sizeless: Vec<String>,
    }

    impl BlobReader for Fake {
        fn size(&self, path: &str, _oid: gix::ObjectId) -> Result<u64, String> {
            if self.sizeless.iter().any(|p| p == path) {
                return Err("no header".into());
            }
            self.files
                .get(path)
                .map(|(size, _)| *size)
                .ok_or_else(|| "absent".to_owned())
        }

        fn read(&self, path: &str, _oid: gix::ObjectId) -> Result<Vec<u8>, String> {
            match self.files.get(path) {
                Some((_, Some(text))) => Ok(text.clone().into_bytes()),
                Some((_, None)) => Err("corrupt object".into()),
                None => Err("absent".into()),
            }
        }
    }

    fn oid() -> gix::ObjectId {
        gix::ObjectId::empty_blob(gix::hash::Kind::Sha1)
    }

    fn listing(paths: &[&str]) -> Vec<(String, gix::ObjectId)> {
        paths.iter().map(|p| ((*p).to_owned(), oid())).collect()
    }

    fn fake(entries: &[(&str, u64, Option<&str>)]) -> Fake {
        Fake {
            files: entries
                .iter()
                .map(|(p, size, text)| {
                    (
                        (*p).to_owned(),
                        (*size, text.map(std::borrow::ToOwned::to_owned)),
                    )
                })
                .collect(),
            sizeless: vec![],
        }
    }

    fn budget(max_files: u32) -> Budget {
        Budget {
            max_files,
            max_ms: u32::MAX,
            max_blob_bytes: MAX_BLOB_BYTES,
        }
    }

    #[test]
    fn the_file_budget_is_enforced_not_advisory() {
        let paths: Vec<String> = (0..10).map(|i| format!("src/f{i}.rs")).collect();
        let entries: Vec<(&str, u64, Option<&str>)> = paths
            .iter()
            .map(|p| (p.as_str(), 100u64, Some("pub fn f() {}")))
            .collect();
        let reader = fake(&entries);
        let listing: Vec<(String, gix::ObjectId)> =
            paths.iter().map(|p| (p.clone(), oid())).collect();

        let Texts { texts, ledger } = read_texts(&listing, budget(4), &reader);
        assert_eq!(texts.len(), 4, "exactly the budget, not one more");
        assert_eq!(ledger.files_read, 4);
        assert_eq!(ledger.files_over_budget, 6);
        assert_eq!(ledger.files_needed, 10, "the pre-loop total");
        assert_eq!(ledger.budget_files, 4, "the bound travels by value");
        assert!(ledger.budget_exhausted);
        assert!(!ledger.complete);
    }

    #[test]
    fn an_over_size_blob_is_skipped_without_consuming_the_file_budget() {
        // A vendored bundle must not push real files out of the page. The over-size path is
        // reported as over budget, and four real files are still read.
        let reader = fake(&[
            ("vendor/bundle.js", MAX_BLOB_BYTES + 1, Some("x")),
            ("src/a.rs", 10, Some("pub fn a() {}")),
            ("src/b.rs", 10, Some("pub fn b() {}")),
            ("src/c.rs", 10, Some("pub fn c() {}")),
            ("src/d.rs", 10, Some("pub fn d() {}")),
        ]);
        let listing = listing(&[
            "src/a.rs",
            "src/b.rs",
            "vendor/bundle.js",
            "src/c.rs",
            "src/d.rs",
        ]);

        let Texts { texts, ledger } = read_texts(&listing, budget(4), &reader);
        assert_eq!(ledger.files_read, 4, "four real files still fit");
        assert!(
            texts.contains_key("src/d.rs"),
            "the last real file was not displaced"
        );
        assert!(!texts.contains_key("vendor/bundle.js"));
        assert_eq!(ledger.files_over_budget, 1);
        assert!(!ledger.complete);
    }

    #[test]
    fn a_read_error_is_counted_and_the_path_is_named() {
        let reader = fake(&[
            ("src/a.rs", 10, Some("pub fn a() {}")),
            ("src/broken.rs", 10, None),
        ]);
        let listing = listing(&["src/a.rs", "src/broken.rs"]);

        let Texts { texts, ledger } = read_texts(&listing, budget(10), &reader);
        assert_eq!(ledger.files_read, 1);
        assert_eq!(ledger.files_unreadable, 1);
        assert_eq!(ledger.unreadable_paths, vec!["src/broken.rs".to_owned()]);
        assert_eq!(ledger.files_over_budget, 0, "unreadable is not over budget");
        assert!(!ledger.complete);
        assert_eq!(texts.len(), 1);
    }

    #[test]
    fn a_size_that_cannot_be_determined_is_unreadable_rather_than_assumed_small() {
        let mut reader = fake(&[("src/a.rs", 10, Some("pub fn a() {}"))]);
        reader.sizeless.push("src/a.rs".to_owned());
        let Texts { texts, ledger } = read_texts(&listing(&["src/a.rs"]), budget(10), &reader);
        assert!(texts.is_empty(), "nothing was read");
        assert_eq!(ledger.files_unreadable, 1);
        assert_eq!(ledger.unreadable_paths, vec!["src/a.rs".to_owned()]);
    }

    #[test]
    fn a_complete_pass_reports_complete() {
        let reader = fake(&[("src/a.rs", 10, Some("pub fn a() {}"))]);
        let Texts { ledger, .. } = read_texts(&listing(&["src/a.rs"]), budget(10), &reader);
        assert!(ledger.complete);
        assert!(!ledger.budget_exhausted);
        assert_eq!(ledger.files_needed, 1);
        assert_eq!(ledger.files_read, 1);
    }

    #[test]
    fn declarations_come_only_from_scanned_languages_and_cost_only_those_files() {
        let reader = fake(&[
            ("src/a.rs", 10, Some("pub fn alpha() {}")),
            ("README.md", 10, Some("# not a language with a scanner")),
        ]);
        let listing = listing(&["README.md", "src/a.rs"]);
        let (declarations, ledger) = derive_symbols(&listing, budget(10), &reader);
        assert_eq!(ledger.files_needed, 1, "the markdown file was never needed");
        assert_eq!(ledger.files_read, 1);
        assert!(ledger.complete);
        assert_eq!(
            declarations.get("src/a.rs").map(Vec::len),
            Some(1),
            "one declaration from the one scanned file"
        );
    }

    #[test]
    fn flags_distinguish_examined_from_never_looked_at() {
        let reader = fake(&[
            ("src/clean.rs", 10, Some("pub fn f() {}")),
            (
                "src/gated.rs",
                10,
                Some("#[cfg(feature = \"x\")]\npub fn f() {}"),
            ),
            ("src/unread.rs", 10, Some("pub fn f() {}")),
        ]);
        let listing = listing(&["src/clean.rs", "src/gated.rs", "src/unread.rs"]);
        let (flags, ledger) = derive_flags(&listing, budget(2), &reader);
        assert!(flags.examined("src/clean.rs"));
        assert!(!flags.cfg_gated("src/clean.rs"));
        assert!(flags.cfg_gated("src/gated.rs"));
        assert!(
            !flags.examined("src/unread.rs"),
            "past the budget is not the same as clean"
        );
        assert_eq!(ledger.files_over_budget, 1);
    }

    #[test]
    fn the_dead_code_budget_never_exceeds_the_page_the_caller_asked_for() {
        assert_eq!(Budget::dead_code(10).max_files, 10);
        assert_eq!(
            Budget::dead_code(5_000).max_files,
            DEADCODE_FILES_PER_REQUEST
        );
        assert_eq!(Budget::symbols().max_files, SYMBOL_FILES_PER_REQUEST);
    }
}
