//! The three views, end to end: `engram architecture`, `engram health`, `engram graph`.
//!
//! These drive the real binaries against a real git repository with a real daemon, because the
//! failure these commands are most exposed to only exists when the pieces are wired together:
//! a flag that the CLI accepts, prints in `--help`, and then never puts on the request. That
//! has happened in this product before — `--repo` was accepted and silently dropped on three
//! subcommands because the request types had no `path` field — so `every_flag_reaches_the_request`
//! is not a formality here, it is the regression test for a shipped defect.
//!
//! The analysis itself is unit-tested in `engram-graph`, `engram-store` and `engramd::views`
//! against fixtures with no daemon. What is tested here is only the wiring and the rendering.

mod harness;

use std::collections::BTreeSet;

use harness::Harness;
use serde_json::Value;

/// A repository with import edges, two authors, a manifest and a file nothing imports.
///
/// Deliberately small: every view's own numbers are asserted in unit tests, and what these
/// tests need is a tree where each view has *something* to say.
fn fixture() -> Harness {
    let h = Harness::new();
    h.write("Cargo.toml", CARGO_TOML);
    h.write("src/lib.rs", "mod a;\nmod b;\n");
    h.write(
        "src/a.rs",
        "use crate::b::helper;\n\npub struct Widget;\n\npub fn work() {\n    helper();\n}\n",
    );
    h.write("src/b.rs", "pub fn helper() {}\n");
    // Imported by nothing, and not an entry point: the dead-code dimension needs a candidate.
    h.write("src/orphan.rs", "pub fn on_its_own() {}\n");
    h.git(&["add", "-A"]);
    commit_as(
        &h,
        "Ann Example",
        "ann@example.invalid",
        "add the fixture tree",
    );

    // A second author and a second commit, so ownership is a distribution rather than one row,
    // and the fix heuristic has a subject to match on.
    h.write("src/b.rs", "pub fn helper() {\n    // nothing yet\n}\n");
    h.git(&["add", "-A"]);
    commit_as(
        &h,
        "Bo Example",
        "bo@example.invalid",
        "fix the off-by-one in helper",
    );
    h
}

const CARGO_TOML: &str = "[package]\n\
                          name = \"fixture\"\n\
                          version = \"0.1.0\"\n\
                          edition = \"2021\"\n\
                          \n\
                          [dependencies]\n\
                          serde = \"1.0.145\"\n\
                          \n\
                          [dev-dependencies]\n\
                          tempfile = \"3.27.0\"\n";

/// Commit as somebody in particular, without touching the repository's own config.
fn commit_as(h: &Harness, name: &str, email: &str, subject: &str) {
    let name = format!("user.name={name}");
    let email = format!("user.email={email}");
    h.git(&[
        "-c", &name, "-c", &email, "commit", "--quiet", "-m", subject,
    ]);
}

/// Attach, then wait for the import graph to be whole.
///
/// The full scan runs on its own thread, and until it finishes every view says so rather than
/// answering — `coverage.scan_in_progress`, `scan_stale_files` and `scan_unscanned_files` are
/// one condition and the views read all three. A test asserting on edges has to wait for the
/// same condition the product reports, which is why this polls the response rather than sleeping.
fn attach_and_scan(h: &Harness) {
    h.ok(&["init"]);
    assert!(
        h.poll(|h| {
            let c = &h.json(&["architecture", "map"])["arch_map"]["coverage"];
            c["scan_in_progress"] == Value::Bool(false)
                && c["scan_stale_files"] == 0
                && c["scan_unscanned_files"] == 0
        }),
        "the import scan never settled, so no view can be asserted against"
    );
}

/// Run a command that must fail, returning its stderr.
fn must_fail(h: &Harness, args: &[&str]) -> String {
    let (stdout, stderr, ok) = h.engram(args);
    assert!(
        !ok,
        "engram {args:?} should have exited non-zero:\n{stdout}\n{stderr}"
    );
    stderr
}

// ---------------------------------------------------------------------------
// The nine command forms
// ---------------------------------------------------------------------------

#[test]
fn every_command_form_answers_with_its_documented_keys() {
    let h = fixture();
    attach_and_scan(&h);

    let map = &h.json(&["architecture", "map"])["arch_map"];
    for key in [
        "scope",
        "nodes",
        "edges",
        "communities",
        "community_edges",
        "detection",
        "limit_applied",
        "edges_truncated",
        "edges_dropped_stale",
        "notes",
        "coverage",
    ] {
        assert!(!map[key].is_null(), "arch map has no {key}: {map}");
    }
    let edges: Vec<String> = map["edges"]
        .as_array()
        .expect("edges")
        .iter()
        .map(|e| {
            format!(
                "{} -> {}",
                e["from"].as_str().unwrap(),
                e["to"].as_str().unwrap()
            )
        })
        .collect();
    assert!(
        edges.contains(&"src/lib.rs -> src/a.rs".to_owned()),
        "the `mod a;` edge is missing: {edges:?}"
    );

    // The communities scope answers with the aggregate and no per-file rows, which is the whole
    // difference between the two scopes.
    let grouped = &h.json(&["architecture", "map", "--scope", "communities"])["arch_map"];
    assert!(grouped["nodes"].as_array().expect("nodes").is_empty());
    assert!(
        !grouped["communities"]
            .as_array()
            .expect("communities")
            .is_empty()
    );

    let coupling = &h.json(&["architecture", "coupling"])["arch_coupling"];
    for key in [
        "pairs",
        "bursts_considered",
        "bursts_ignored_as_bulk",
        "bursts_outside_window",
        "window_days",
        "pairs_before_import_filter",
        "limit_applied",
        "truncated",
        "notes",
        "coverage",
    ] {
        assert!(
            !coupling[key].is_null(),
            "coupling has no {key}: {coupling}"
        );
    }

    let deps = &h.json(&["architecture", "deps"])["arch_deps"];
    assert!(deps["manifests_read"].as_u64().expect("manifests_read") >= 1);
    let names: Vec<&str> = deps["dependencies"]
        .as_array()
        .expect("dependencies")
        .iter()
        .map(|d| d["name"].as_str().expect("name"))
        .collect();
    assert!(names.contains(&"serde"), "{names:?}");
    assert!(names.contains(&"tempfile"), "{names:?}");
    for key in ["failures", "references_not_followed", "notes", "coverage"] {
        assert!(!deps[key].is_null(), "deps has no {key}");
    }

    let symbols = &h.json(&["architecture", "symbols"])["arch_symbols"];
    for key in [
        "symbols",
        "derivation",
        "limit_applied",
        "notes",
        "coverage",
    ] {
        assert!(!symbols[key].is_null(), "symbols has no {key}");
    }
    let declared: Vec<&str> = symbols["symbols"]
        .as_array()
        .expect("symbols")
        .iter()
        .map(|s| s["name"].as_str().expect("name"))
        .collect();
    assert!(declared.contains(&"Widget"), "{declared:?}");
    assert!(
        symbols["derivation"]["complete"] == Value::Bool(true),
        "a five-file tree is well inside the budget: {}",
        symbols["derivation"]
    );

    // All four health dimensions, each with exactly one dimension field filled in.
    for (flags, dimension) in [
        (vec!["health"], "hotspots"),
        (vec!["health", "--ownership"], "ownership"),
        (vec!["health", "--dead-code"], "dead_code"),
        (vec!["health", "--trend"], "trend"),
    ] {
        let got = h.json(&flags);
        let r = &got["health"];
        assert_eq!(r["dimension"], dimension, "{flags:?} answered: {r}");
        let filled: Vec<&str> = ["hotspots", "ownership", "dead_code", "trend"]
            .into_iter()
            .filter(|key| !r[*key].is_null())
            .collect();
        assert_eq!(
            filled,
            vec![dimension],
            "exactly one dimension field is Some per response: {filled:?}"
        );
        for key in ["dimensions", "derivation", "notes", "coverage"] {
            assert!(!r[key].is_null(), "{dimension} has no {key}");
        }
        // Trend is always twelve weekly buckets and refuses a limit, so it applies none.
        assert_eq!(
            r["limit_applied"].is_null(),
            dimension == "trend",
            "limit_applied on the wrong dimension: {dimension}"
        );
        // Both lists, always: a composite of five that did not name the five it cannot see
        // would read as a judgement of the whole.
        assert!(
            !r["dimensions"]["covered"]
                .as_array()
                .expect("covered")
                .is_empty()
        );
        assert_eq!(
            r["dimensions"]["not_covered"]
                .as_array()
                .expect("not_covered")
                .len(),
            5,
            "the five dimensions Engram does not cover are a constant list"
        );
        // `weights` and `maxima` are the composite's, so they belong to hotspots alone.
        assert_eq!(
            r["weights"].is_null(),
            dimension != "hotspots",
            "weights on the wrong dimension: {dimension}"
        );
        assert_eq!(r["maxima"].is_null(), dimension != "hotspots");
        // Dead code walks no history, and zero commits examined would be the absence of a walk
        // dressed up as a measurement.
        assert_eq!(
            r["history"].is_null(),
            dimension == "dead_code",
            "history on the wrong dimension: {dimension}"
        );
    }

    let graph = &h.json(&["graph"])["graph"];
    // An unfocused file level has no walk for a depth to bound.
    assert!(graph["depth"].is_null(), "{}", graph["depth"]);
    for key in [
        "level",
        "nodes",
        "edges",
        "totals",
        "limit_applied",
        "edges_truncated",
        "edge_limit_applied",
        "edges_dropped_stale",
        "notes",
        "coverage",
    ] {
        assert!(!graph[key].is_null(), "graph has no {key}: {graph}");
    }
    assert_eq!(
        graph["edges_truncated"], false,
        "the fixture is far below the cap"
    );
    assert_eq!(graph["level"], "file");
    // Repository-wide totals and page totals are different numbers and both are reported.
    for key in [
        "nodes_at_level",
        "edges_at_level",
        "nodes_returned",
        "edges_returned",
    ] {
        assert!(!graph["totals"][key].is_null(), "totals has no {key}");
    }
    // The file level reads no blob, so there is no ledger: an absent ledger is the honest
    // statement, and a ledger of zeros would not be.
    assert!(graph["derivation"].is_null(), "{}", graph["derivation"]);
    // There is no call graph anywhere in this product.
    let kinds: BTreeSet<&str> = graph["edges"]
        .as_array()
        .expect("edges")
        .iter()
        .map(|e| e["kind"].as_str().expect("kind"))
        .collect();
    assert!(
        kinds.iter().all(|k| *k == "imports" || *k == "contains"),
        "an edge kind that is neither contains nor imports would be a call claim: {kinds:?}"
    );

    // And the symbol level, which does read blobs and therefore does carry a ledger.
    let symbol_level = h.json(&["graph", "--level", "symbol", "--focus", "file:src/a.rs"]);
    let s = &symbol_level["graph"];
    assert_eq!(s["level"], "symbol");
    assert!(
        !s["derivation"].is_null(),
        "the symbol level reads files: {s}"
    );
    assert!(
        s["nodes"]
            .as_array()
            .expect("nodes")
            .iter()
            .any(|n| n["id"] == "sym:src/a.rs#Widget"),
        "the focused file's declarations are missing: {s}"
    );
}

#[test]
fn the_graph_formats_are_available_exactly_where_there_is_a_graph() {
    let h = fixture();
    attach_and_scan(&h);

    for args in [
        vec!["architecture", "map"],
        vec!["architecture", "coupling"],
        vec!["health", "--hotspots"],
        vec!["graph"],
    ] {
        let mut dot = args.clone();
        dot.extend(["--format", "dot"]);
        let out = h.ok(&dot);
        // `digraph`, except for coupling: co-change has no direction, so its emitter writes an
        // undirected `graph` with `--` edges. Asserting `digraph` everywhere would be asserting
        // a direction the data does not have.
        assert!(
            out.starts_with("digraph ") || out.starts_with("graph coupling "),
            "{dot:?} produced: {out}"
        );
        assert_eq!(
            out.matches('{').count(),
            out.matches('}').count(),
            "unbalanced braces from {dot:?}: {out}"
        );

        let mut mermaid = args.clone();
        mermaid.extend(["--format", "mermaid"]);
        let out = h.ok(&mermaid);
        assert!(out.starts_with("flowchart "), "{mermaid:?} produced: {out}");
    }
}

#[test]
fn an_unknown_format_names_the_three_it_could_have_been() {
    let h = fixture();
    attach_and_scan(&h);

    // AC-7, on every command that takes the flag — including the ones that go on to refuse the
    // graph formats, because "that is not a format" and "that format does not apply here" are
    // two different mistakes and the first one is the user's typo.
    for args in [
        vec!["architecture", "map", "--format", "svg"],
        vec!["architecture", "coupling", "--format", "svg"],
        vec!["architecture", "deps", "--format", "svg"],
        vec!["architecture", "symbols", "--format", "svg"],
        vec!["health", "--format", "svg"],
        vec!["health", "--ownership", "--format", "svg"],
        vec!["graph", "--format", "svg"],
    ] {
        let stderr = must_fail(&h, &args);
        assert!(
            stderr.contains("unknown --format svg")
                && stderr.contains("text")
                && stderr.contains("dot")
                && stderr.contains("mermaid"),
            "{args:?} said: {stderr}"
        );
    }
}

#[test]
fn an_answer_that_is_a_table_refuses_the_graph_formats_with_a_reason() {
    let h = fixture();
    attach_and_scan(&h);

    // A degenerate one-node diagram would be worse than a refusal: it would look like an
    // answer. Each refusal says why this answer is not a graph and where the formats do apply.
    let symbols = must_fail(&h, &["architecture", "symbols", "--format", "dot"]);
    assert!(
        symbols.contains("not available for `architecture symbols`"),
        "{symbols}"
    );
    assert!(
        symbols.contains("never sees call sites") && symbols.contains("no call edges"),
        "the symbols refusal is the moment to say Engram has no call graph: {symbols}"
    );
    assert!(symbols.contains("architecture map"), "{symbols}");

    let deps = must_fail(&h, &["architecture", "deps", "--format", "dot"]);
    assert!(
        deps.contains("not available for `architecture deps`"),
        "{deps}"
    );
    assert!(deps.contains("table"), "{deps}");

    for (flag, dimension) in [
        ("--ownership", "--ownership"),
        ("--dead-code", "--dead-code"),
        ("--trend", "--trend"),
    ] {
        for format in ["dot", "mermaid"] {
            let stderr = must_fail(&h, &["health", flag, "--format", format]);
            assert!(
                stderr.contains(&format!(
                    "--format {format} is not available for {dimension}"
                )),
                "{flag} {format} said: {stderr}"
            );
            assert!(stderr.contains("--hotspots"), "{stderr}");
        }
    }
}

#[test]
fn health_takes_one_dimension_at_a_time_and_a_lens_only_on_hotspots() {
    let h = fixture();
    attach_and_scan(&h);

    // Zero dimension flags is the hotspots dimension: the clap group is not required, and the
    // HTTP parameter defaults the same way, so the two surfaces agree.
    assert_eq!(h.json(&["health"])["health"]["dimension"], "hotspots");
    assert_eq!(
        h.json(&["health", "--hotspots"])["health"]["dimension"],
        "hotspots"
    );

    // Two is a clap error rather than a silent precedence rule nobody can predict.
    let stderr = must_fail(&h, &["health", "--ownership", "--trend"]);
    assert!(stderr.contains("cannot be used with"), "{stderr}");

    // A lens is echoed where it applies...
    let lensed = h.json(&["health", "--lens", "dependents"]);
    assert_eq!(lensed["health"]["lens"], "dependents");

    // ...and is an error where it does not. Never dropped: a parameter accepted and ignored is
    // a lie about what the answer was computed from.
    for dimension in ["--ownership", "--dead-code", "--trend"] {
        let stderr = must_fail(&h, &["health", dimension, "--lens", "churn"]);
        assert!(
            stderr.contains("applies to the hotspots dimension only"),
            "{dimension} said: {stderr}"
        );
    }
    let stderr = must_fail(&h, &["health", "--lens", "nonsense"]);
    assert!(stderr.contains("unknown lens nonsense"), "{stderr}");
    assert!(
        stderr.contains("churn"),
        "an unknown token lists the real ones: {stderr}"
    );

    // The hotspots response carries the composite's weights and the ordering key, and the two
    // disagree by design — so the renderer must not re-sort, and the test must not either.
    let hot = h.json(&["health", "--hotspots"]);
    let r = &hot["health"];
    assert!(!r["weights"].is_null() && !r["maxima"].is_null(), "{r}");
    for row in r["hotspots"].as_array().expect("hotspots") {
        assert!(
            row.get("rank").is_some(),
            "every row carries the sort key: {row}"
        );
    }
}

#[test]
fn every_flag_reaches_the_request() {
    let h = fixture();
    attach_and_scan(&h);

    // --repo, on all nine forms. The scar: it was once accepted and dropped, so the answer came
    // from whichever repository happened to be attached. An unattached path is refused by name,
    // which a dropped flag could not produce.
    let elsewhere = tempfile::tempdir().expect("another directory");
    let elsewhere = elsewhere.path().canonicalize().expect("canonicalize");
    let elsewhere = elsewhere.to_str().expect("utf-8 path");
    for args in [
        vec!["architecture", "map"],
        vec!["architecture", "coupling"],
        vec!["architecture", "deps"],
        vec!["architecture", "symbols"],
        vec!["health"],
        vec!["health", "--ownership"],
        vec!["health", "--dead-code"],
        vec!["health", "--trend"],
        vec!["graph"],
    ] {
        let mut with_repo = vec!["--repo", elsewhere];
        with_repo.extend(args.iter().copied());
        let stderr = must_fail(&h, &with_repo);
        assert!(
            stderr.contains(elsewhere) && stderr.contains("is not attached"),
            "--repo did not reach {args:?}: {stderr}"
        );
    }

    // And every filter and bound, each checked by something the response echoes or by an effect
    // on the rows. A flag that changes nothing observable is the same defect wearing a
    // different name.
    assert_eq!(
        h.json(&["architecture", "map", "--limit", "1"])["arch_map"]["limit_applied"],
        1
    );
    assert!(
        h.json(&["architecture", "map", "--scope", "communities"])["arch_map"]["nodes"]
            .as_array()
            .expect("nodes")
            .is_empty()
    );
    assert_eq!(
        h.json(&["architecture", "coupling", "--limit", "7"])["arch_coupling"]["limit_applied"],
        7
    );

    let dev_only = h.json(&["architecture", "deps", "--kind", "dev"]);
    let kinds: BTreeSet<&str> = dev_only["arch_deps"]["dependencies"]
        .as_array()
        .expect("dependencies")
        .iter()
        .map(|d| d["kind"].as_str().expect("kind"))
        .collect();
    assert_eq!(kinds, BTreeSet::from(["dev"]), "--kind did not filter");
    let one_manifest = h.json(&["architecture", "deps", "--manifest", "Cargo.toml"]);
    assert_eq!(one_manifest["arch_deps"]["manifests_read"], 1);

    let one_file = h.json(&["architecture", "symbols", "--file", "src/a.rs"]);
    let files: BTreeSet<&str> = one_file["arch_symbols"]["symbols"]
        .as_array()
        .expect("symbols")
        .iter()
        .map(|s| s["file"].as_str().expect("file"))
        .collect();
    assert_eq!(files, BTreeSet::from(["src/a.rs"]), "--file did not filter");
    let one_symbol = h.json(&["architecture", "symbols", "--symbol", "Widget"]);
    let named: BTreeSet<&str> = one_symbol["arch_symbols"]["symbols"]
        .as_array()
        .expect("symbols")
        .iter()
        .map(|s| s["name"].as_str().expect("name"))
        .collect();
    assert_eq!(named, BTreeSet::from(["Widget"]), "--symbol did not filter");
    let one_kind = h.json(&["architecture", "symbols", "--kind", "struct"]);
    let only_structs: BTreeSet<&str> = one_kind["arch_symbols"]["symbols"]
        .as_array()
        .expect("symbols")
        .iter()
        .map(|s| s["kind"].as_str().expect("kind"))
        .collect();
    assert!(
        only_structs.is_empty() || only_structs == BTreeSet::from(["struct"]),
        "--kind did not filter: {only_structs:?}"
    );
    assert_eq!(
        h.json(&["architecture", "symbols", "--limit", "2"])["arch_symbols"]["limit_applied"],
        2
    );

    assert_eq!(
        h.json(&["health", "--window", "7"])["health"]["history"]["window_days"],
        7
    );
    assert_eq!(
        h.json(&["health", "--limit", "3"])["health"]["limit_applied"],
        3
    );

    assert_eq!(
        h.json(&["graph", "--level", "module"])["graph"]["level"],
        "module"
    );
    let focused = h.json(&["graph", "--focus", "file:src/a.rs", "--depth", "2"]);
    assert_eq!(focused["graph"]["focus"], "file:src/a.rs");
    assert_eq!(focused["graph"]["depth"], 2);
    assert_eq!(
        h.json(&["graph", "--limit", "4"])["graph"]["limit_applied"],
        4
    );

    // A limit above the maximum is an error naming the maximum, never a silent clamp: a clamped
    // request answers a question the caller did not ask and does not say so.
    let stderr = must_fail(&h, &["architecture", "map", "--limit", "99999"]);
    assert!(
        stderr.contains("more than the maximum of 20000"),
        "{stderr}"
    );

    // An unknown focus names the id (AC-30), and a malformed one names the grammar.
    let stderr = must_fail(&h, &["graph", "--focus", "file:no/such/file.rs"]);
    assert!(stderr.contains("file:no/such/file.rs"), "{stderr}");
    let stderr = must_fail(&h, &["graph", "--focus", "nonsense:x"]);
    assert!(stderr.contains("nonsense:x"), "{stderr}");
}

#[test]
fn the_map_limit_is_reported_rather_than_applied_in_silence() {
    let h = fixture();
    attach_and_scan(&h);

    let capped = h.json(&["architecture", "map", "--limit", "1"]);
    let m = &capped["arch_map"];
    assert_eq!(m["limit_applied"], 1);
    assert_eq!(m["edges_truncated"], Value::Bool(true));
    assert!(!m["edges_dropped_stale"].is_null());
    let subjects: Vec<&str> = m["notes"]
        .as_array()
        .expect("notes")
        .iter()
        .map(|n| n["subject"].as_str().expect("subject"))
        .collect();
    assert!(
        subjects.contains(&"import edges"),
        "a truncated set carries its own note: {subjects:?}"
    );

    let whole = h.json(&["architecture", "map"]);
    assert_eq!(whole["arch_map"]["edges_truncated"], Value::Bool(false));
    assert_eq!(whole["arch_map"]["limit_applied"], 20_000);

    // And the three numbers are in the human rendering too, which is the surface most people
    // read: a reconciliation nobody can see is not a reconciliation.
    let text = h.ok(&["architecture", "map", "--limit", "1"]);
    assert!(text.contains("edge limit       1"), "{text}");
    assert!(text.contains("REACHED"), "{text}");
    assert!(text.contains("stale edges      0"), "{text}");
}

#[test]
fn the_two_paginated_views_page_without_overlap_or_gap() {
    let h = fixture();
    attach_and_scan(&h);

    // Symbols: the whole set, then the same set two at a time.
    let whole = h.json(&["architecture", "symbols"]);
    let unpaged = symbol_triples(&whole["arch_symbols"]);
    assert!(unpaged.len() > 2, "the fixture needs several declarations");

    let mut paged = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = match &cursor {
            None => h.json(&["architecture", "symbols", "--limit", "2"]),
            Some(token) => h.json(&["architecture", "symbols", "--limit", "2", "--cursor", token]),
        };
        let r = &page["arch_symbols"];
        paged.extend(symbol_triples(r));
        pages += 1;
        assert!(pages < 20, "paging did not terminate");
        match r["next_cursor"].as_str() {
            Some(token) => cursor = Some(token.to_owned()),
            None => break,
        }
    }
    assert!(
        pages > 1,
        "a limit of 2 over {} rows is one page",
        unpaged.len()
    );
    assert_eq!(
        paged, unpaged,
        "the pages concatenated must equal the unpaged set, in order, with no overlap and no gap"
    );

    // The continuation line is printed while there is a next page, and not on the last one.
    let first = h.ok(&["architecture", "symbols", "--limit", "2"]);
    assert!(
        first.contains("-- more: engram architecture symbols --limit 2 --cursor "),
        "the line repeats the invocation's own flags so it can be copied: {first}"
    );
    let last = h.ok(&["architecture", "symbols"]);
    assert!(
        !last.contains("-- more:"),
        "a complete answer must not offer a next page: {last}"
    );

    // The same for the graph level, whose cursor is a node id rather than a pair.
    let whole = h.json(&["graph", "--level", "file"]);
    let unpaged: Vec<String> = node_ids(&whole["graph"]);
    assert!(unpaged.len() > 2, "the fixture needs several files");

    let mut paged: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = match &cursor {
            None => h.json(&["graph", "--level", "file", "--limit", "2"]),
            Some(token) => h.json(&[
                "graph", "--level", "file", "--limit", "2", "--cursor", token,
            ]),
        };
        let r = &page["graph"];
        paged.extend(node_ids(r));
        pages += 1;
        assert!(pages < 20, "paging did not terminate");
        match r["next_cursor"].as_str() {
            Some(token) => cursor = Some(token.to_owned()),
            None => break,
        }
    }
    assert!(
        pages > 1,
        "a limit of 2 over {} nodes is one page",
        unpaged.len()
    );
    assert_eq!(paged, unpaged, "graph paging dropped or repeated a node");

    let first = h.ok(&["graph", "--level", "file", "--limit", "2"]);
    assert!(
        first.contains("-- more: engram graph --level file --limit 2 --cursor "),
        "{first}"
    );
    let last = h.ok(&["graph", "--level", "file"]);
    assert!(!last.contains("-- more:"), "{last}");

    // A cursor that is not one gets the single sentence the daemon owns, not a silent restart
    // from the beginning.
    let stderr = must_fail(
        &h,
        &["graph", "--level", "file", "--cursor", "not-a-node-id"],
    );
    assert!(stderr.contains("malformed cursor"), "{stderr}");
}

#[test]
fn a_symbol_imported_by_a_file_on_the_same_page_names_that_file() {
    // H1. `src/a.rs` imports `helper` from `src/b.rs`, and `--file src/` puts both on one page.
    // The symbol index used to reuse the blast-radius lookup, which leaves out importers inside
    // the target set, so the import vanished and `helper` was "named by" nothing.
    let h = fixture();
    attach_and_scan(&h);
    let r = &h.json(&["architecture", "symbols", "--file", "src/"])["arch_symbols"];
    let helper = r["symbols"]
        .as_array()
        .unwrap_or_else(|| panic!("no symbols: {r}"))
        .iter()
        .find(|s| s["file"] == "src/b.rs" && s["name"] == "helper")
        .unwrap_or_else(|| panic!("helper is declared in src/b.rs: {r}"));
    let by: Vec<&str> = helper["imported_by"]
        .as_array()
        .unwrap_or_else(|| panic!("imported_by is a list: {helper}"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        by.contains(&"src/a.rs"),
        "src/a.rs imports helper and is on the same page: {helper}"
    );

    let text = h.ok(&["architecture", "symbols", "--file", "src/"]);
    let after_helper = text
        .split_once(" helper ")
        .map(|(_, rest)| rest.lines().take(2).collect::<Vec<_>>().join("\n"))
        .unwrap_or_else(|| panic!("helper is listed:\n{text}"));
    assert!(
        !after_helper.contains("no import statement in this tree"),
        "a sibling imports helper, so this is false:\n{after_helper}"
    );
    assert!(after_helper.contains("src/a.rs"), "{after_helper}");
}

#[test]
fn the_communities_scope_draws_communities_in_both_graph_formats() {
    // M5. The emitters walked only `nodes`/`edges`, which the communities scope leaves empty,
    // so `--scope communities --format dot|mermaid` printed an empty diagram.
    let h = fixture();
    attach_and_scan(&h);
    let grouped = &h.json(&["architecture", "map", "--scope", "communities"])["arch_map"];
    let label = grouped["communities"][0]["label"]
        .as_str()
        .unwrap_or_else(|| panic!("the fixture has a community: {grouped}"))
        .to_owned();

    let dot = h.ok(&[
        "architecture",
        "map",
        "--scope",
        "communities",
        "--format",
        "dot",
    ]);
    assert!(dot.contains("c0"), "{dot}");
    assert!(dot.contains(&label), "{dot}");
    assert!(!dot.starts_with("digraph arch_map"), "{dot}");

    let mermaid = h.ok(&[
        "architecture",
        "map",
        "--scope",
        "communities",
        "--format",
        "mermaid",
    ]);
    assert!(mermaid.contains("c0["), "{mermaid}");
    assert!(mermaid.contains(&label), "{mermaid}");
    assert_eq!(grouped["scope"], "communities");
}

#[test]
fn a_repository_with_no_commits_reports_history_as_not_measured() {
    // M1. With no commits on HEAD nothing was walked, yet trend published twelve zero-commit
    // weeks and ownership said its empty table was "a measurement" (design E-12).
    let h = Harness::new();
    h.write("src/lib.rs", "mod a;\n");
    h.write("src/a.rs", "pub fn a() {}\n");
    attach_and_scan(&h);

    let trend = &h.json(&["health", "--trend"])["health"];
    assert!(
        trend["history_unmeasured_reason"]
            .as_str()
            .is_some_and(|r| r.contains("no commits")),
        "the reason travels with the answer: {trend}"
    );
    assert!(
        trend["trend"].is_null(),
        "no history was walked, so there are no weeks to publish: {}",
        trend["trend"]
    );

    let ownership = &h.json(&["health", "--ownership"])["health"];
    assert!(
        ownership["ownership"].is_null(),
        "no history was walked, so there is no ownership table: {}",
        ownership["ownership"]
    );

    let text = h.ok(&["health", "--ownership"]);
    assert!(!text.contains("that is a measurement"), "{text}");
    assert!(text.contains("not measured"), "{text}");

    let text = h.ok(&["health", "--trend"]);
    assert!(text.contains("not measured"), "{text}");
    assert!(
        !text.contains("starting  commits"),
        "no bucket table:\n{text}"
    );

    let hot = &h.json(&["health", "--hotspots"])["health"];
    for row in hot["hotspots"].as_array().expect("hotspot rows") {
        assert!(
            row["commits_excluded_as_bulk"].is_null(),
            "bulk exclusion was never measured: {row}"
        );
    }
}

#[test]
fn a_broken_manifest_keeps_its_target_out_of_tier_a() {
    // M3. `package.json` declares `tool.js` as a bin, but it is truncated, so the parse fails and
    // the entry-point exclusion is lost. Dead-code tiering skipped the failure silently, and
    // `tool.js` reached tier a — the most confident tier — with no note.
    let h = Harness::new();
    h.write(
        "package.json",
        "{\"name\": \"t\", \"bin\": {\"t\": \"tool.js\"",
    );
    h.write("tool.js", "module.exports = function () { return 1; };\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "a tool with a broken manifest"]);
    attach_and_scan(&h);

    let r = &h.json(&["health", "--dead-code"])["health"];
    let dc = &r["dead_code"];
    assert!(
        dc["manifests_failed"].as_u64().is_some_and(|n| n >= 1),
        "the failed manifest must be named on the response: {dc}"
    );
    assert!(
        dc["manifest_failures"]
            .as_array()
            .is_some_and(|f| f.iter().any(|m| m["manifest"] == "package.json")),
        "{dc}"
    );
    let tool = dc["candidates"]
        .as_array()
        .and_then(|c| c.iter().find(|c| c["path"] == "tool.js"))
        .unwrap_or_else(|| panic!("tool.js is imported by nothing: {dc}"));
    assert_ne!(
        tool["tier"], "a",
        "its exclusion depended on the failed manifest: {tool}"
    );
    assert_eq!(tool["tier"], "b", "{tool}");
    assert!(
        tool["reason"]
            .as_str()
            .is_some_and(|r| r.contains("manifest")),
        "{tool}"
    );

    let text = h.ok(&["health", "--dead-code"]);
    assert!(
        text.contains("package.json"),
        "the CLI names the failure:\n{text}"
    );
}

#[test]
fn a_parameter_with_no_effect_is_refused_naming_where_it_applies() {
    // M4. `window` on dead_code, `limit` on trend and `depth` anywhere but a file-level file:/sym:
    // focus were validated and then ignored. The same class of defect as `--repo` silently
    // dropped on three subcommands: a parameter accepted and not acted on.
    let h = fixture();
    attach_and_scan(&h);

    let e = must_fail(&h, &["health", "--dead-code", "--window", "7"]);
    assert!(
        e.contains("window applies to hotspots, ownership and trend"),
        "{e}"
    );
    let e = must_fail(&h, &["health", "--trend", "--limit", "5"]);
    assert!(e.contains("limit does not apply to trend"), "{e}");
    let e = must_fail(&h, &["graph", "--level", "module", "--depth", "2"]);
    assert!(e.contains("depth 2 applies only at the file level"), "{e}");
    let e = must_fail(
        &h,
        &[
            "graph",
            "--level",
            "symbol",
            "--focus",
            "file:src/a.rs",
            "--depth",
            "2",
        ],
    );
    assert!(e.contains("depth 2 applies only at the file level"), "{e}");

    // Where they apply they are still applied, and echoed.
    let g = &h.json(&["graph", "--focus", "file:src/a.rs", "--depth", "2"])["graph"];
    assert_eq!(g["depth"], 2, "{g}");
    let g = &h.json(&["graph", "--level", "module"])["graph"];
    assert!(g["depth"].is_null(), "no depth was applied: {}", g["depth"]);
    let t = &h.json(&["health", "--trend"])["health"];
    assert!(
        t["limit_applied"].is_null(),
        "trend has no row limit: {}",
        t["limit_applied"]
    );
    let d = &h.json(&["health", "--dead-code", "--limit", "3"])["health"];
    assert_eq!(d["limit_applied"], 3);
    let o = &h.json(&["health", "--ownership", "--window", "30"])["health"];
    assert_eq!(o["history"]["window_days"], 30);
}

fn symbol_triples(r: &Value) -> Vec<(String, String, u64)> {
    r["symbols"]
        .as_array()
        .expect("symbols")
        .iter()
        .map(|s| {
            (
                s["file"].as_str().expect("file").to_owned(),
                s["name"].as_str().expect("name").to_owned(),
                s["line"].as_u64().expect("line"),
            )
        })
        .collect()
}

fn node_ids(r: &Value) -> Vec<String> {
    r["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .map(|n| n["id"].as_str().expect("id").to_owned())
        .collect()
}

#[test]
fn the_dead_code_dimension_limits_rows_without_inventing_a_tier() {
    let h = fixture();
    // Five more files nothing imports, so the limit has something to cut.
    for i in 0..5 {
        h.write(&format!("src/spare{i}.rs"), "pub fn spare() {}\n");
    }
    h.git(&["add", "-A"]);
    commit_as(
        &h,
        "Ann Example",
        "ann@example.invalid",
        "add spare modules",
    );
    attach_and_scan(&h);

    let limited = h.json(&["health", "--dead-code", "--limit", "2"]);
    let dc = &limited["health"]["dead_code"];
    let candidates = dc["candidates"].as_array().expect("candidates");
    assert!(candidates.len() <= 2, "--limit did not reach the rows");
    assert_eq!(limited["health"]["limit_applied"], 2);

    // The rows that did not fit are still counted, and the counts invent no tier: every key is
    // one of the four the product defines, and `null` is counted as unclassified rather than
    // shown as a tier.
    let counts = dc["tier_counts"].as_object().expect("tier_counts");
    let total: u64 = counts.values().map(|v| v.as_u64().expect("count")).sum();
    assert!(
        total >= candidates.len() as u64,
        "tier_counts must cover the rows the limit cut: {counts:?}"
    );
    for tier in counts.keys() {
        assert!(
            ["a", "b", "c", "unclassified"].contains(&tier.as_str()),
            "invented tier {tier}"
        );
    }
    for candidate in candidates {
        assert!(
            !candidate["reason"].as_str().expect("reason").is_empty(),
            "every candidate carries its reason: {candidate}"
        );
    }

    // And the human rendering never presents a candidate as a conclusion.
    let text = h.ok(&["health", "--dead-code", "--limit", "2"]);
    assert!(text.contains("candidate"), "{text}");
    for forbidden in ["safe to delete", "is unused", "unused code"] {
        assert!(!text.contains(forbidden), "{text}");
    }
}

#[test]
fn a_symbol_index_too_large_to_derive_refuses_and_names_the_flags_that_narrow_it() {
    // The budget is per request and stated as a constant: above
    // `SYMBOL_FILES_PER_REQUEST` (1 000 files) an unnarrowed symbol index is refused rather
    // than silently truncated, because a truncated declaration list looks exactly like a
    // complete one.
    let h = Harness::new();
    h.write("Cargo.toml", CARGO_TOML);
    let mut lib = String::new();
    for i in 0..1_001 {
        h.write(&format!("src/m{i}.rs"), "pub fn f() {}\n");
        lib.push_str(&format!("mod m{i};\n"));
    }
    h.write("src/lib.rs", &lib);
    h.git(&["add", "-A"]);
    commit_as(&h, "Ann Example", "ann@example.invalid", "a wide tree");
    attach_and_scan(&h);

    let stderr = must_fail(&h, &["architecture", "symbols"]);
    assert!(
        stderr.contains("file") && stderr.contains("symbol"),
        "the refusal must name the two flags that narrow it: {stderr}"
    );

    // Narrowed, it answers — and says that what it read was everything it needed.
    let narrowed = h.json(&["architecture", "symbols", "--file", "src/m1.rs"]);
    let r = &narrowed["arch_symbols"];
    assert_eq!(r["derivation"]["complete"], Value::Bool(true), "{r}");
    assert!(!r["symbols"].as_array().expect("symbols").is_empty(), "{r}");
    assert_eq!(r["lower_bound"], false, "a complete read is exact");

    // Narrowed *wide*, past the file budget, it pages. A filter matching more files than one
    // request reads is the case the budget exists for, and the budget owes the caller both a
    // reason and a next page: this used to answer "1 000 of 1 000, complete" with
    // `next_cursor: null`, so the files beyond the budget were unreachable and unmentioned.
    let first = h.json(&[
        "architecture",
        "symbols",
        "--file",
        "src/",
        "--limit",
        "5000",
    ]);
    let r = &first["arch_symbols"];
    assert_eq!(
        r["derivation"]["complete"],
        Value::Bool(false),
        "a page the budget stopped is not complete: {r}"
    );
    // G7: its counts are published, labelled as lower bounds beside the number.
    assert_eq!(r["lower_bound"], true, "{}", r["lower_bound"]);
    let text = h.ok(&[
        "architecture",
        "symbols",
        "--file",
        "src/",
        "--limit",
        "5000",
    ]);
    assert!(
        text.lines().any(|l| l.contains("declarations")
            && l.contains("at least")
            && l.contains("lower bound")),
        "the lower-bound label sits on the count's own line"
    );
    assert!(
        r["derivation"]["files_needed"]
            .as_u64()
            .is_some_and(|n| n > 1_000),
        "the denominator is the filter's own match count, not the budget: {}",
        r["derivation"]
    );
    assert!(
        r["derivation"]["files_over_budget"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "every file the budget refused must be counted: {}",
        r["derivation"]
    );

    let mut triples = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = match &cursor {
            None => h.json(&[
                "architecture",
                "symbols",
                "--file",
                "src/",
                "--limit",
                "5000",
            ]),
            Some(token) => h.json(&[
                "architecture",
                "symbols",
                "--file",
                "src/",
                "--limit",
                "5000",
                "--cursor",
                token,
            ]),
        };
        let r = &page["arch_symbols"];
        triples.extend(symbol_triples(r));
        pages += 1;
        assert!(pages < 10, "paging did not terminate");
        match r["next_cursor"].as_str() {
            Some(token) => cursor = Some(token.to_owned()),
            None => break,
        }
    }
    assert!(
        pages > 1,
        "1 002 scanned files over a 1 000-file budget is more than one page"
    );
    let mut ordered = triples.clone();
    ordered.sort();
    ordered.dedup();
    assert_eq!(
        ordered, triples,
        "the pages must concatenate in order with no overlap and no gap"
    );
    let files: BTreeSet<&str> = triples.iter().map(|(f, _, _)| f.as_str()).collect();
    assert!(
        files.contains("src/m999.rs"),
        "the last file in tree-path order is past the budget, so only a second page reaches it"
    );
}

#[test]
fn a_burst_that_lands_while_the_first_scan_runs_keeps_its_edges() {
    // The full import scan runs on its own thread from attach, concurrently with the
    // incremental scan a burst does. The fence that makes the burst always win is unit-tested
    // deterministically in `engramd::imports` — five cases, including the exact tie. This is
    // the end-to-end half, and it asserts only what must hold whichever way the two
    // interleaved: a file created right after attach has its edges, nothing it imports is
    // reported as a dead-code candidate, and no row is left stale.
    let h = fixture();
    h.ok(&["init"]);

    h.write(
        "src/late.rs",
        "use crate::b::helper;\n\npub fn late() {\n    helper();\n}\n",
    );
    h.write("src/lib.rs", "mod a;\nmod b;\nmod late;\n");
    assert!(
        h.poll(|h| {
            let tree = h.json(&["architecture", "map"]);
            let c = &tree["arch_map"]["coverage"];
            let settled = c["scan_in_progress"] == Value::Bool(false)
                && c["scan_stale_files"] == 0
                && c["scan_unscanned_files"] == 0;
            settled
                && tree["arch_map"]["nodes"]
                    .as_array()
                    .expect("nodes")
                    .iter()
                    .any(|n| n["path"] == "src/late.rs")
        }),
        "the burst's new file never reached the snapshot the views read"
    );

    let map = h.json(&["architecture", "map"]);
    let edges: Vec<String> = map["arch_map"]["edges"]
        .as_array()
        .expect("edges")
        .iter()
        .map(|e| {
            format!(
                "{} -> {}",
                e["from"].as_str().unwrap(),
                e["to"].as_str().unwrap()
            )
        })
        .collect();
    assert!(
        edges.contains(&"src/late.rs -> src/b.rs".to_owned()),
        "the burst's edges were lost to the full pass: {edges:?}"
    );
    assert_eq!(map["arch_map"]["coverage"]["scan_stale_files"], 0);

    let dead = h.json(&["health", "--dead-code"]);
    let candidates: Vec<&str> = dead["health"]["dead_code"]["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .map(|c| c["path"].as_str().expect("path"))
        .collect();
    assert!(
        !candidates.contains(&"src/b.rs"),
        "a file the burst's edges point at must not be a candidate: {candidates:?}"
    );

    // The other direction: a file the burst deletes leaves no edge behind, in either position.
    std::fs::remove_file(h.path().join("src/a.rs")).expect("delete src/a.rs");
    h.write("src/lib.rs", "mod b;\nmod late;\n");
    assert!(
        h.poll(|h| {
            let map = h.json(&["architecture", "map"]);
            !map["arch_map"]["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .any(|n| n["path"] == "src/a.rs")
        }),
        "the deleted file is still a node in the map"
    );
    let map = h.json(&["architecture", "map"]);
    for edge in map["arch_map"]["edges"].as_array().expect("edges") {
        assert_ne!(edge["from"], "src/a.rs", "an edge out of a deleted file");
        assert_ne!(edge["to"], "src/a.rs", "an edge into a deleted file");
    }
}

// ---------------------------------------------------------------------------
// `engramd` as a program, not as a daemon
// ---------------------------------------------------------------------------

#[test]
fn engramd_prints_its_version_without_opening_anything() {
    // The recorded incident this is a test for: `engramd --version` booted the daemon against
    // the default state directory, which opened a live database and applied a migration out of
    // order. The empty-directory assertion is the part that matters.
    harness::ensure_daemon_built();
    let state = tempfile::tempdir().expect("state dir");

    let out = std::process::Command::new(harness::daemon_binary())
        .arg("--version")
        .env("ENGRAM_STATE_DIR", state.path())
        .output()
        .expect("run engramd --version");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "engramd 0.1.0");
    assert_eq!(
        std::fs::read_dir(state.path())
            .expect("read state dir")
            .count(),
        0,
        "--version created something in the state directory"
    );

    let out = std::process::Command::new(harness::daemon_binary())
        .arg("--nope")
        .env("ENGRAM_STATE_DIR", state.path())
        .output()
        .expect("run engramd --nope");
    assert!(
        !out.status.success(),
        "an unknown argument must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Usage: engramd"),
        "usage goes to stderr: {stderr}"
    );
    assert!(String::from_utf8_lossy(&out.stdout).is_empty());
    assert_eq!(
        std::fs::read_dir(state.path())
            .expect("read state dir")
            .count(),
        0,
        "a rejected argument created something in the state directory"
    );
}
