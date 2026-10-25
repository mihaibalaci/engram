//! The boundary between analysis types and wire types.
//!
//! # Why the boundary exists
//!
//! `engram-rpc` depends on `engram-core`, `serde`, `serde_json` and `thiserror`. `engram-graph`
//! depends on `engram-core` alone and has no `serde`; neither does `engram-git` or
//! `engram-store`. So a result type in `engram-rpc` that *contained* `health::Score` or
//! `manifests::Dependency` would need two new `[dependencies]` entries, and this task adds none.
//!
//! `engramd` is the only crate that depends on both sides, which makes it the only possible
//! home for the conversion. This is not a new pattern — it is the one the product already used
//! for `engram_store::Coupling` -> `engram_rpc::Coupled`, grown up into one module instead of
//! being scattered through `engine.rs`.
//!
//! # Three rules that come with it
//!
//! 1. **Field names agree across each pair.** The tests below serialise a fully populated mirror
//!    and compare its JSON key set against a hand-written expected set, so a rename on either
//!    side fails a test instead of silently changing the wire shape.
//! 2. **Conversion is total and infallible.** Every function here returns the mirror, never a
//!    `Result`. There is nothing to fail: both sides hold the same facts.
//! 3. **Enum-to-token mappings are exhaustive matches**, which live beside their enums in
//!    `engram-graph` and are called from here. A new variant is therefore a compile error at the
//!    enum rather than an `"unknown"` string on the wire — and the tests here assert the tokens
//!    stay distinct, so a copy-paste that duplicates one fails too.

use engram_graph::entrypoints::{Candidate, Exclusion, Tier};
use engram_graph::health::{Dimension, Dimensions, Maxima, Part, Score, Weights};
use engram_graph::manifests::{Dependency, ParseFailure};
use engram_graph::symbols::Declaration;
use engram_store::cochange::Pair;

use super::health::Ownership;
use super::ledger::{Absence, Derivation};

/// The wire token for one dimension.
///
/// A `String` rather than a mirrored enum: serde would put an enum's name in a wrapping key, and
/// what a client needs here is the token it passes back as `--lens`.
#[must_use]
pub fn dimension(d: Dimension) -> String {
    d.token().to_owned()
}

#[must_use]
pub fn dimensions(d: &Dimensions) -> engram_rpc::Dimensions {
    engram_rpc::Dimensions {
        covered: d
            .covered
            .iter()
            .map(|i| engram_rpc::DimensionInfo {
                token: i.token.to_owned(),
                name: i.name.to_owned(),
            })
            .collect(),
        not_covered: d
            .not_covered
            .iter()
            .map(|n| engram_rpc::NotCovered {
                name: n.name.to_owned(),
                reason: n.reason.to_owned(),
            })
            .collect(),
    }
}

#[must_use]
pub fn score_part(p: &Part) -> engram_rpc::ScorePart {
    engram_rpc::ScorePart {
        dimension: dimension(p.dimension),
        weight_bp: p.weight_bp,
        raw: p.raw,
        normalised: p.normalised,
        max: p.max,
    }
}

#[must_use]
pub fn score(s: &Score) -> engram_rpc::Score {
    engram_rpc::Score {
        value: s.value,
        parts: s.parts.iter().map(score_part).collect(),
        unmeasured: s.unmeasured.iter().copied().map(dimension).collect(),
        weight_available_bp: s.weight_available_bp,
        weight_total_bp: s.weight_total_bp,
    }
}

#[must_use]
pub fn weights(w: &Weights) -> engram_rpc::Weights {
    engram_rpc::Weights {
        churn_bp: w.churn_bp,
        dependents_bp: w.dependents_bp,
        cochange_fanout_bp: w.cochange_fanout_bp,
        fix_history_bp: w.fix_history_bp,
        ownership_bp: w.ownership_bp,
    }
}

#[must_use]
pub fn maxima(m: &Maxima) -> engram_rpc::Maxima {
    engram_rpc::Maxima {
        churn_commits: m.churn_commits,
        dependents: m.dependents,
        cochange_fanout: m.cochange_fanout,
        fix_commits: m.fix_commits,
        top_author_share: m.top_author_share,
    }
}

#[must_use]
pub fn dependency(d: &Dependency) -> engram_rpc::DependencyRow {
    engram_rpc::DependencyRow {
        name: d.name.clone(),
        version: d.version.clone(),
        version_source: d.version_source.as_str().to_owned(),
        kind: d.kind.as_str().to_owned(),
        manifest: d.manifest.clone(),
        note: d.note.clone(),
    }
}

#[must_use]
pub fn manifest_failure(f: &ParseFailure) -> engram_rpc::ManifestFailure {
    engram_rpc::ManifestFailure {
        manifest: f.manifest.clone(),
        line: f.line,
        reason: f.reason.clone(),
    }
}

/// An exclusion becomes a stable rule token plus its rendered sentence.
///
/// The enum does not cross the wire: a client needs to know *that* a file is an entry point and
/// why, and adding a variant must not break it.
#[must_use]
pub fn excluded_file(path: &str, rule: &Exclusion) -> engram_rpc::ExcludedFile {
    engram_rpc::ExcludedFile {
        path: path.to_owned(),
        rule: rule.token().to_owned(),
        reason: rule.reason(),
    }
}

/// A tier becomes `"a"` | `"b"` | `"c"`, or **`null`** for `Unclassified`.
///
/// `null` is deliberately not a fourth token: a name would invite treating it as a tier, and it
/// is the absence of one.
#[must_use]
pub fn tier(t: Tier) -> Option<String> {
    t.token().map(std::borrow::ToOwned::to_owned)
}

#[must_use]
pub fn candidate(c: &Candidate) -> engram_rpc::DeadCodeCandidate {
    engram_rpc::DeadCodeCandidate {
        path: c.path.clone(),
        tier: tier(c.tier),
        reason: c.reason.clone(),
    }
}

#[must_use]
pub fn ownership(o: &Ownership) -> engram_rpc::OwnershipRow {
    engram_rpc::OwnershipRow {
        path: o.path.clone(),
        authors: o
            .authors
            .iter()
            .map(|a| engram_rpc::AuthorShare {
                email: a.email.clone(),
                name: a.name.clone(),
                commits: a.commits,
                share_pct: a.share_pct,
            })
            .collect(),
        attributable_commits: o.attributable_commits,
        commits_excluded_as_bulk: o.commits_excluded_as_bulk,
        bus_factor: o.bus_factor,
        attributable: o.attributable,
        reason_unattributable: o.reason_unattributable.clone(),
    }
}

#[must_use]
pub fn coupling_pair(p: &Pair) -> engram_rpc::CouplingPair {
    engram_rpc::CouplingPair {
        a: p.a.clone(),
        b: p.b.clone(),
        support: p.support,
        a_bursts: p.a_bursts,
        b_bursts: p.b_bursts,
        confidence: p.confidence,
        confidence_a_to_b: p.confidence_a_to_b,
        confidence_b_to_a: p.confidence_b_to_a,
        risk: p.risk().as_str().to_owned(),
    }
}

/// One declaration, with the reverse lookup the caller resolved.
///
/// `importers_unknown` is the A-5 distinction carried through: an empty `imported_by` beside a
/// `true` here means "could not tell", never "nobody names it".
#[must_use]
pub fn symbol_row(
    file: &str,
    d: &Declaration,
    imported_by: Vec<String>,
    importers_unknown: bool,
    importers_truncated: bool,
) -> engram_rpc::SymbolRow {
    engram_rpc::SymbolRow {
        file: file.to_owned(),
        name: d.name.clone(),
        kind: d.kind.wire().to_owned(),
        line: d.line,
        imported_by,
        importers_unknown,
        importers_truncated,
    }
}

#[must_use]
pub fn derivation(d: &Derivation) -> engram_rpc::Derivation {
    engram_rpc::Derivation {
        files_needed: d.files_needed,
        files_read: d.files_read,
        files_over_budget: d.files_over_budget,
        files_unreadable: d.files_unreadable,
        unreadable_paths: d.unreadable_paths.clone(),
        budget_files: d.budget_files,
        budget_ms: d.budget_ms,
        budget_exhausted: d.budget_exhausted,
        complete: d.complete,
        build_ms: d.build_ms,
    }
}

/// An absence becomes the sentence beside the field it explains.
///
/// The variant stays internal on purpose: a client renders the reason, and adding a variant must
/// not break one.
#[must_use]
pub fn absence(a: Option<&Absence>) -> Option<String> {
    a.map(Absence::reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use engram_graph::entrypoints::ContentFlags;
    use engram_graph::health::Inputs;
    use engram_graph::manifests::{DepKind, VersionSource};
    use engram_graph::symbols::Kind;
    use std::collections::{BTreeMap, BTreeSet};

    /// The JSON keys a mirror serialises to.
    ///
    /// A macro rather than a generic function because `engramd` depends on `serde_json` and not
    /// on `serde`, so the `Serialize` bound cannot be *named* here — and adding the dependency
    /// to say it would break the very rule this module exists to keep.
    macro_rules! keys {
        ($value:expr) => {
            match serde_json::to_value($value).expect("a mirror serialises") {
                serde_json::Value::Object(map) => map.keys().cloned().collect::<BTreeSet<String>>(),
                other => panic!("expected an object, got {other}"),
            }
        };
    }

    fn expected(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn dependency_row_keys_agree_with_the_analysis_type() {
        let d = Dependency {
            name: "serde".into(),
            version: Some("1.0".into()),
            version_source: VersionSource::Literal,
            kind: DepKind::Runtime,
            manifest: "Cargo.toml".into(),
            note: Some("indirect".into()),
        };
        assert_eq!(
            keys!(&dependency(&d)),
            expected(&[
                "name",
                "version",
                "version_source",
                "kind",
                "manifest",
                "note"
            ])
        );
        assert_eq!(dependency(&d).kind, "runtime");
        assert_eq!(dependency(&d).version_source, "literal");
    }

    #[test]
    fn a_dependency_with_no_stated_version_keeps_its_row() {
        // Never omitted and never invented: the row says what the manifest said, and
        // `version_source` says why the version is absent.
        let d = Dependency {
            name: "local".into(),
            version: None,
            version_source: VersionSource::PathSource,
            kind: DepKind::Dev,
            manifest: "Cargo.toml".into(),
            note: None,
        };
        let row = dependency(&d);
        assert!(row.version.is_none());
        assert_eq!(row.version_source, "path");
    }

    #[test]
    fn manifest_failure_keys_agree() {
        let f = ParseFailure {
            manifest: "package.json".into(),
            line: Some(3),
            reason: "unterminated string".into(),
        };
        assert_eq!(
            keys!(&manifest_failure(&f)),
            expected(&["manifest", "line", "reason"])
        );
    }

    #[test]
    fn score_keys_agree_and_parts_carry_their_dimension_token() {
        let inputs = Inputs {
            churn_commits: Some(4),
            dependents: Some(2),
            cochange_fanout: None,
            fix_commits: Some(1),
            top_author_share: Some(50),
        };
        let maxima_in = Maxima::over([&inputs]);
        let s = engram_graph::score(&inputs, &maxima_in, &Weights::default());
        let mirror = score(&s);
        assert_eq!(
            keys!(&mirror),
            expected(&[
                "value",
                "parts",
                "unmeasured",
                "weight_available_bp",
                "weight_total_bp"
            ])
        );
        assert_eq!(
            keys!(&mirror.parts[0]),
            expected(&["dimension", "weight_bp", "raw", "normalised", "max"])
        );
        assert_eq!(mirror.unmeasured, vec!["cochange_fanout".to_owned()]);
        assert_eq!(mirror.weight_total_bp, engram_graph::WEIGHT_TOTAL_BP);
    }

    #[test]
    fn weights_and_maxima_keys_agree() {
        assert_eq!(
            keys!(&weights(&Weights::default())),
            expected(&[
                "churn_bp",
                "dependents_bp",
                "cochange_fanout_bp",
                "fix_history_bp",
                "ownership_bp"
            ])
        );
        assert_eq!(
            keys!(&maxima(&Maxima::default())),
            expected(&[
                "churn_commits",
                "dependents",
                "cochange_fanout",
                "fix_commits",
                "top_author_share"
            ])
        );
    }

    #[test]
    fn dimensions_keys_agree_and_not_covered_is_non_empty() {
        let mirror = dimensions(&Dimensions::all());
        assert_eq!(keys!(&mirror), expected(&["covered", "not_covered"]));
        assert_eq!(keys!(&mirror.covered[0]), expected(&["token", "name"]));
        assert_eq!(keys!(&mirror.not_covered[0]), expected(&["name", "reason"]));
        assert!(
            !mirror.not_covered.is_empty(),
            "what the view does not measure is part of what it says"
        );
    }

    #[test]
    fn every_dimension_token_round_trips() {
        let mut seen = BTreeSet::new();
        for d in Dimension::ALL {
            let token = dimension(d);
            assert_eq!(
                Dimension::parse(&token),
                Some(d),
                "{token} does not parse back"
            );
            assert!(seen.insert(token), "duplicate dimension token");
        }
        assert_eq!(seen.len(), Dimension::ALL.len());
    }

    #[test]
    fn every_exclusion_maps_to_a_distinct_rule_token_with_a_reason() {
        // The mapping itself is an exhaustive match beside the enum, so a new variant is a
        // compile error there. What this asserts is the part a match cannot: that the tokens
        // stay distinct and that every one carries a sentence a view can show.
        let all = vec![
            Exclusion::RustMain,
            Exclusion::RustLib,
            Exclusion::RustBuildScript,
            Exclusion::RustBinDir,
            Exclusion::RustManifestTarget("engramd".into()),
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
            Exclusion::PyManifestScript("cli".into()),
            Exclusion::GoPackageMain,
            Exclusion::GoTestFile,
            Exclusion::GoCmdDir,
            Exclusion::GeneratedMarker("@generated"),
        ];
        let mut tokens = BTreeSet::new();
        for rule in &all {
            let row = excluded_file("src/main.rs", rule);
            assert_eq!(
                keys!(&row),
                expected(&["path", "rule", "reason"]),
                "ExcludedFile keys"
            );
            assert!(!row.rule.is_empty(), "every rule has a token");
            assert!(!row.reason.is_empty(), "every rule has a sentence");
            assert!(tokens.insert(row.rule.clone()), "duplicate rule token");
        }
        assert_eq!(
            tokens.len(),
            27,
            "a new exclusion variant must be mirrored here too"
        );
    }

    #[test]
    fn an_unclassified_tier_is_null_and_never_a_fourth_token() {
        assert_eq!(tier(Tier::A).as_deref(), Some("a"));
        assert_eq!(tier(Tier::B).as_deref(), Some("b"));
        assert_eq!(tier(Tier::C).as_deref(), Some("c"));
        assert_eq!(tier(Tier::Unclassified), None);

        let c = Candidate {
            path: "src/orphan.rs".into(),
            tier: Tier::Unclassified,
            reason: "this request did not read the file".into(),
        };
        let row = candidate(&c);
        assert_eq!(keys!(&row), expected(&["path", "tier", "reason"]));
        assert!(row.tier.is_none());
        assert!(!row.reason.is_empty(), "an absence always carries a reason");
    }

    #[test]
    fn candidate_keys_agree_for_a_real_tier() {
        let flags = ContentFlags::default();
        let facts = engram_graph::TierFacts {
            scanned: Some("rust"),
            has_scanner: true,
            language_coverage_pct: 100,
            flags: &flags,
            framework_dir: false,
            import_graph_complete: true,
            manifests_complete: true,
        };
        let got = engram_graph::tier_for("src/orphan.rs", &facts).unwrap();
        let row = candidate(&got);
        assert_eq!(keys!(&row), expected(&["path", "tier", "reason"]));
        assert_eq!(row.path, "src/orphan.rs");
    }

    #[test]
    fn ownership_keys_agree() {
        let o = Ownership {
            path: "src/a.rs".into(),
            authors: vec![super::super::health::Author {
                email: "a@example.com".into(),
                name: "A".into(),
                commits: 3,
                share_pct: 75,
            }],
            attributable_commits: 4,
            commits_excluded_as_bulk: 1,
            bus_factor: Some(1),
            attributable: true,
            reason_unattributable: None,
        };
        let row = ownership(&o);
        assert_eq!(
            keys!(&row),
            expected(&[
                "path",
                "authors",
                "attributable_commits",
                "commits_excluded_as_bulk",
                "bus_factor",
                "attributable",
                "reason_unattributable"
            ])
        );
        assert_eq!(
            keys!(&row.authors[0]),
            expected(&["email", "name", "commits", "share_pct"])
        );
    }

    #[test]
    fn coupling_pair_keys_agree_and_the_risk_band_is_the_shared_one() {
        let p = Pair {
            a: "src/a.rs".into(),
            b: "src/b.rs".into(),
            support: 5,
            a_bursts: 6,
            b_bursts: 7,
            confidence: 83,
            confidence_a_to_b: 83,
            confidence_b_to_a: 71,
        };
        let row = coupling_pair(&p);
        assert_eq!(
            keys!(&row),
            expected(&[
                "a",
                "b",
                "support",
                "a_bursts",
                "b_bursts",
                "confidence",
                "confidence_a_to_b",
                "confidence_b_to_a",
                "risk"
            ])
        );
        assert_eq!(row.risk, p.risk().as_str());
    }

    #[test]
    fn symbol_row_keys_agree_and_an_unknown_importer_set_is_carried() {
        let d = Declaration {
            name: "alpha".into(),
            kind: Kind::Function,
            line: 7,
        };
        let row = symbol_row("src/a.rs", &d, vec![], true, false);
        assert_eq!(
            keys!(&row),
            expected(&[
                "file",
                "name",
                "kind",
                "line",
                "imported_by",
                "importers_unknown",
                "importers_truncated"
            ])
        );
        assert_eq!(row.kind, "function");
        assert!(
            row.imported_by.is_empty() && row.importers_unknown,
            "empty plus unknown is 'could not tell', not 'nobody names it'"
        );
    }

    #[test]
    fn every_symbol_kind_token_round_trips() {
        let mut seen = BTreeSet::new();
        for kind in Kind::ALL {
            let token = kind.wire();
            assert_eq!(
                Kind::parse(token),
                Some(kind),
                "{token} does not parse back"
            );
            assert!(seen.insert(token), "duplicate kind token");
        }
    }

    #[test]
    fn derivation_keys_agree() {
        let mut d = Derivation {
            files_needed: 10,
            files_read: 4,
            files_over_budget: 6,
            budget_files: 4,
            budget_ms: 1_200,
            budget_exhausted: true,
            build_ms: 3,
            ..Derivation::default()
        };
        d.note_unreadable("src/broken.rs");
        d.settle();
        assert_eq!(
            keys!(&derivation(&d)),
            expected(&[
                "files_needed",
                "files_read",
                "files_over_budget",
                "files_unreadable",
                "unreadable_paths",
                "budget_files",
                "budget_ms",
                "budget_exhausted",
                "complete",
                "build_ms"
            ])
        );
        assert!(!derivation(&d).complete);
    }

    #[test]
    fn view_coverage_keys_agree_with_the_snapshot_row() {
        // The last pair in §7.2.0's table: `store::queries::SnapshotRef` is mirrored by
        // `ViewCoverage`'s `snapshot_id` / `tree` / `captured_at`. The conversion lives in
        // `views::coverage_of` rather than here — it needs the tree listing and the scan rows,
        // which no other mirror does — but the key agreement is asserted with the rest of the
        // table, because this is where a wire rename is meant to fail.
        let tree = crate::views::tests_support::tree_of(&["src/a.rs"]);
        let got = crate::views::coverage_of(&tree, &BTreeMap::new(), 0, false);
        assert_eq!(
            keys!(&got),
            expected(&[
                "files_in_tree",
                "files_scanned",
                "unscanned_extensions",
                "snapshot_id",
                "tree",
                "captured_at",
                "scan_in_progress",
                "scan_stale_files",
                "scan_unscanned_files"
            ])
        );
        assert_eq!(got.snapshot_id, tree.snapshot.id.to_string());
        assert_eq!(got.tree, tree.snapshot.tree_sha);
        assert_eq!(got.captured_at, tree.snapshot.created_at.0);
    }

    #[test]
    fn an_absence_crosses_the_wire_as_its_sentence_and_not_its_variant() {
        let a = Absence::NoData("no git history in this repository");
        assert_eq!(
            absence(Some(&a)).as_deref(),
            Some("no git history in this repository")
        );
        assert_eq!(absence(None), None);
        assert!(
            absence(Some(&Absence::NotDerived {
                reason: "the budget stopped here"
            }))
            .is_some()
        );
    }
}
