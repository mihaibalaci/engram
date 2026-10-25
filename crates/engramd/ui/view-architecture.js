"use strict";

// The Architecture view: four tabs over the import graph, the co-change history, the declared
// dependencies and the symbol index.
//
// What the edges here are, stated once because the whole view rests on it:
//
//   The edges are **imports** — "this file's own import statement names that file".
//   This is not a call graph. Engram never sees a call site, so it cannot know whether an
//   imported name is ever used, and an import is not a call. There is no symbol-to-symbol edge
//   anywhere in this product, and drawing one would be a claim the data cannot support.
//
// Fetches happen on tab activation and on Refresh. Nothing in this file polls.

(() => {
  const ARCH_TABS = [
    { key: "map", label: "Map" },
    { key: "coupling", label: "Coupling" },
    { key: "deps", label: "Third-party" },
    { key: "symbols", label: "Symbols" },
  ];

  // The verbatim statement AC-17 asks for, kept as one constant so it cannot drift between the
  // place it is shown and the place it is asserted.
  const NOT_A_CALL_GRAPH =
    "Not a call graph. Engram never sees call sites, and an import is not a call. These rows are " +
    "top-level declarations and the import statements that name them — no macro expansion, no " +
    "re-export chasing, no type resolution.";

  const EDGES_ARE_IMPORTS =
    "Every edge below is an import statement, not a call: Engram parses import syntax and never " +
    "sees a call site.";

  const state = {
    tab: "map",
    map: {
      scope: "files", limit: 500, selected: null, data: null,
      // The two overlays. `/api/arch/map` deliberately carries neither churn nor candidacy — it
      // walks no history and reads no file content — so each overlay is its own Code Health
      // request, issued when the box is ticked and never again until it is ticked once more.
      hot: false, hotData: null, hotError: null,
      candidates: false, candidateData: null, candidateError: null,
      overlayLimit: 200,
    },
    coupling: { limit: 50, data: null },
    deps: { kind: "", manifest: "", data: null },
    symbols: { kind: "", file: "", symbol: "", limit: 200, cursor: null, data: null },
  };

  let root = null;
  let body = null;
  let head = null;
  let strip = null;

  // -------------------------------------------------------------------------
  // Map
  // -------------------------------------------------------------------------

  function mapControls() {
    const scope = selectBox("zoom ", [
      { value: "files", label: "files" },
      { value: "communities", label: "communities" },
    ], state.map.scope, (v) => { state.map.scope = v; state.map.selected = null; load(); });

    const limit = el("input", { type: "number", min: "1", max: "20000", value: String(state.map.limit) });
    limit.addEventListener("change", () => {
      const n = Number(limit.value);
      if (Number.isFinite(n) && n > 0) { state.map.limit = Math.floor(n); load(); }
    });

    // Two overlays, independently toggleable. Each one is a Code Health request, because the map
    // endpoint publishes neither number: it walks no history and reads no file content, and
    // inventing a zero for either would be exactly the lie these views exist to avoid.
    const hot = checkbox(" hot files (git commits in the window)", state.map.hot, (v) => {
      state.map.hot = v;
      if (v && !state.map.hotData) loadOverlay("hotspots");
      else renderMap();
    });
    const cand = checkbox(" dead-code candidates", state.map.candidates, (v) => {
      state.map.candidates = v;
      if (v && !state.map.candidateData) loadOverlay("dead_code");
      else renderMap();
    });

    return el("div", { class: "controls" },
      scope.node, el("label", {}, "edge limit ", limit), hot.node, cand.node);
  }

  function edgeSymbols(e) {
    if (!e.symbols_known) {
      return "could not tell which names — a glob, namespace or package import reaches everything";
    }
    if (!e.symbols.length) {
      return "could not tell which names — the importer named none that could be resolved";
    }
    return e.symbols.map((s) => sanitiseLabel(s)).join(", ");
  }

  function mapDetail(path) {
    const m = state.map.data;
    const inbound = m.edges.filter((e) => e.to === path);
    const outbound = m.edges.filter((e) => e.from === path);
    const node = m.nodes.find((n) => n.path === path);

    const pane = el("div", { class: "detail" },
      el("h3", {}, sanitiseLabel(path, Infinity)));

    if (node) {
      pane.append(el("p", { class: "caption" },
        "Repository-wide: " +
        (node.dependents === null ? "dependents not measured (never scanned)" : node.dependents + " dependent(s)") +
        ", " +
        (node.dependencies === null ? "dependencies not measured (never scanned)" : node.dependencies + " dependency(ies)") +
        ". In this answer: " + node.in_degree + " inbound, " + node.out_degree + " outbound edge(s)."));
    }

    pane.append(el("h3", {}, "Imported by (" + inbound.length + ")"));
    pane.append(inbound.length
      ? el("ul", {}, ...inbound.map((e) => el("li", {},
          sanitiseLabel(e.from) + "  →  names: " + edgeSymbols(e))))
      : el("p", { class: "caption" },
          "No file in this answer imports it. Whether anything outside this answer does is the " +
          "repository-wide dependents number above."));

    pane.append(el("h3", {}, "Imports (" + outbound.length + ")"));
    pane.append(outbound.length
      ? el("ul", {}, ...outbound.map((e) => el("li", {},
          sanitiseLabel(e.to) + "  →  names: " + edgeSymbols(e) +
          "  [" + e.how + ", confidence " + e.confidence + "%]")))
      : el("p", { class: "caption" }, "No outbound import edge in this answer."));

    pane.append(el("p", { class: "legend" }, EDGES_ARE_IMPORTS));
    return pane;
  }

  function renderMap() {
    const m = state.map.data;
    if (!m) return;
    const out = [];

    out.push(el("p", {},
      "Import graph — " + m.nodes.length + " file(s) and " + m.edges.length +
      " edge(s) in this answer, in " + m.communities.length + " community(ies)."));
    out.push(el("p", { class: "caption" },
      "edge limit in force: " + m.limit_applied +
      (m.edges_truncated ? " — REACHED, so this is a partial set; raise the limit" : " — not reached") +
      "; " + m.edges_dropped_stale +
      " edge(s) dropped for pointing outside the snapshot tree; grouping: " +
      m.detection.algorithm + ", " + m.detection.iterations + " iteration(s)" +
      (m.detection.converged ? ", converged" : ", stopped at the iteration cap, so the grouping is approximate")));

    if (m.communities.length) {
      out.push(rowsTable("Communities — a visual grouping over the import graph, not an architectural boundary.",
        [{ label: "id", num: true }, { label: "label" }, { label: "files", num: true },
         { label: "internal edges", num: true }, { label: "external edges", num: true }],
        m.communities.map((c) => el("tr", {},
          el("td", { class: "num" }, String(c.id)),
          pathCell(c.label),
          el("td", { class: "num" }, String(c.size)),
          el("td", { class: "num" }, String(c.internal_edges)),
          el("td", { class: "num" }, String(c.external_edges))))));
      if (m.community_edges.length) {
        out.push(rowsTable("Edges between communities, weighted by the file edges they stand for.",
          [{ label: "from", num: true }, { label: "to", num: true }, { label: "file edges", num: true }],
          m.community_edges.map((e) => el("tr", {},
            el("td", { class: "num" }, String(e.a)),
            el("td", { class: "num" }, String(e.b)),
            el("td", { class: "num" }, String(e.weight))))));
      }
    }

    if (!m.nodes.length) {
      out.push(el("p", {}, m.communities.length
        ? "No per-file rows: the communities zoom aggregates them away."
        : "No files with import edges in this answer."));
    } else {
      const headers = [
        { label: "file" }, { label: "community", num: true }, { label: "dependents", num: true },
        { label: "dependencies", num: true }, { label: "in", num: true }, { label: "out", num: true },
        { label: "commits", num: true },
      ];
      if (state.map.hot || state.map.candidates) headers.push({ label: "overlay" });

      const rows = m.nodes.map((n) => {
        const cells = [
          pathCell(n.path),
          vCell(n.community),
          vCell(n.dependents),
          vCell(n.dependencies),
          el("td", { class: "num" }, String(n.in_degree)),
          el("td", { class: "num" }, String(n.out_degree)),
          vCell(n.churn_commits),
        ];
        if (state.map.hot || state.map.candidates) {
          const marks = [];
          if (state.map.hot && state.map.hotData) {
            const row = state.map.hotData.get(n.path);
            if (row) {
              marks.push(el("span", { class: "overlay-hot" }, row.churn_commits === null
                ? "in the hotspot list, commits not measured"
                : "hot: " + row.churn_commits + " commit(s)"));
            }
          }
          if (state.map.candidates && state.map.candidateData) {
            const cand = state.map.candidateData.candidates.get(n.path);
            const excluded = state.map.candidateData.excluded.get(n.path);
            if (cand) {
              marks.push(el("span", {
                class: "tier " + (cand.tier || "unclassified"),
                title: cand.reason,
              }, cand.tier === null
                ? "dead-code candidate, not classified in that response"
                : "dead-code candidate, tier " + cand.tier));
            } else if (excluded) {
              marks.push(el("span", { class: "tier", title: excluded.reason },
                "entry point (" + excluded.rule + ")"));
            }
          }
          cells.push(el("td", {}, ...(marks.length ? marks : [el("span", { class: "absent" }, "—")])));
        }
        const tr = el("tr", { role: "button", tabindex: "0" }, ...cells);
        if (state.map.selected === n.path) tr.setAttribute("aria-selected", "true");
        const pick = () => { state.map.selected = n.path; renderMap(); };
        tr.addEventListener("click", pick);
        tr.addEventListener("keydown", (ev) => { if (ev.key === "Enter") pick(); });
        return tr;
      });

      out.push(rowsTable(
        "Files — dependents and dependencies are repository-wide; in and out are this answer. " +
        "Select a row for its edges.", headers, rows));
      out.push(el("p", { class: "legend" }, NOT_MEASURED_LEGEND));
      out.push(el("p", { class: "legend" },
        "This answer carries no commit count and no candidacy of its own: `arch/map` walks no git " +
        "history and reads no file content. Both columns above are therefore absent here rather " +
        "than zero, and the two overlays fetch them from Code Health."));
      if (state.map.hot) {
        if (state.map.hotError) {
          out.push(banner("warn", "The hot-files overlay could not load: " + state.map.hotError));
        } else if (!state.map.hotData) {
          out.push(el("p", { class: "caption" }, "Loading the hot-files overlay…"));
        } else {
          const marked = m.nodes.filter((n) => state.map.hotData.has(n.path)).length;
          out.push(el("p", { class: "legend" },
            "hot = present in Code Health's hotspot ranking for the same repository, over the " +
            "top " + state.map.overlayLimit + " by rank. " + marked + " of the " + m.nodes.length +
            " file(s) above are in it. Churn is measured in commits, not lines, and a file absent " +
            "from the ranking is unranked here — not a file with no commits."));
          if (marked === 0) {
            out.push(el("p", { class: "legend" },
              "Nothing is marked because no file above appears in that ranking. On a repository " +
              "with little git history inside the window, that is an absence of history rather " +
              "than a finding about these files."));
          }
        }
      }
      if (state.map.candidates) {
        if (state.map.candidateError) {
          out.push(banner("warn", "The dead-code candidate overlay could not load: " + state.map.candidateError));
        } else if (!state.map.candidateData) {
          out.push(el("p", { class: "caption" }, "Loading the dead-code candidate overlay…"));
        } else {
          const d = state.map.candidateData;
          const marked = m.nodes.filter((n) => d.candidates.has(n.path)).length;
          out.push(el("p", { class: "legend" },
            "A dead-code candidate is a file with no inbound import edge after known entry points " +
            "are excluded, and every one is a candidate requiring human judgement: dynamic " +
            "reachability, feature gates, reflection and languages with no import scanner all " +
            "look the same as unreferenced from here. Tier a is the narrowest claim, tier c the " +
            "broadest; a row with no tier was not classified in that response. " + marked + " of " +
            "the " + m.nodes.length + " file(s) above are candidates, out of " + d.total +
            " in that answer; files marked as entry points are excluded by the named rule."));
        }
      }
    }

    if (state.map.selected) out.push(mapDetail(state.map.selected));
    out.push(el("p", { class: "legend" }, EDGES_ARE_IMPORTS));
    out.push(notes(m.notes));
    out.push(coverageBlock(m.coverage));
    body.replaceChildren(mapControls(), ...out);
  }

  // -------------------------------------------------------------------------
  // Coupling
  // -------------------------------------------------------------------------

  function renderCoupling() {
    const c = state.coupling.data;
    if (!c) return;
    const out = [];
    out.push(el("p", {},
      "Co-change — " + c.pairs.length + " pair(s) of files that are written together, over " +
      c.window_days + " day(s)."));
    out.push(el("p", { class: "legend" },
      "This is correlation measured from Engram's own edit bursts, not a proven dependency: " +
      "these files moved together, which does not show that one uses the other. Pairs the import " +
      "graph already explains are filtered out."));
    out.push(el("p", { class: "caption" },
      c.bursts_considered + " burst(s) considered; " + c.bursts_ignored_as_bulk +
      " ignored for touching too many files at once; " + c.bursts_outside_window +
      " outside the window; " + c.pairs_before_import_filter +
      " pair(s) before the import-edge filter; limit in force " + c.limit_applied +
      (c.truncated ? " — REACHED" : " — not reached") + "."));

    if (!c.pairs.length) {
      out.push(el("p", {}, c.bursts_considered === 0
        ? "No usable burst history yet, so there is nothing to correlate. That is an absence of " +
          "observation, not an absence of coupling."
        : "No pair above the reporting threshold that the import graph does not already explain."));
    } else {
      out.push(rowsTable("Pairs, strongest first.",
        [{ label: "file A" }, { label: "file B" }, { label: "together", num: true },
         { label: "A bursts", num: true }, { label: "B bursts", num: true },
         { label: "confidence", num: true }, { label: "A→B", num: true }, { label: "B→A", num: true },
         { label: "risk" }],
        c.pairs.map((p) => el("tr", {},
          pathCell(p.a), pathCell(p.b),
          el("td", { class: "num" }, String(p.support)),
          el("td", { class: "num" }, String(p.a_bursts)),
          el("td", { class: "num" }, String(p.b_bursts)),
          el("td", { class: "num" }, p.confidence + "%"),
          el("td", { class: "num" }, p.confidence_a_to_b + "%"),
          el("td", { class: "num" }, p.confidence_b_to_a + "%"),
          el("td", {}, p.risk)))));
      out.push(el("p", { class: "legend" },
        "together = bursts in which both files were written. confidence = the smaller of the two " +
        "directional rates; A→B is how often B moves when A does."));
    }
    out.push(notes(c.notes));
    out.push(coverageBlock(c.coverage));
    body.replaceChildren(...out);
  }

  // -------------------------------------------------------------------------
  // Third-party
  // -------------------------------------------------------------------------

  function depsControls() {
    const kind = selectBox("kind ", [
      { value: "", label: "all" },
      { value: "runtime", label: "runtime" },
      { value: "dev", label: "dev" },
      { value: "build", label: "build" },
      { value: "optional", label: "optional" },
      { value: "peer", label: "peer" },
    ], state.deps.kind, (v) => { state.deps.kind = v; load(); });
    const manifest = el("input", { type: "text", value: state.deps.manifest, placeholder: "manifest path" });
    manifest.addEventListener("change", () => { state.deps.manifest = manifest.value; load(); });
    return el("div", { class: "controls" }, kind.node, el("label", {}, "manifest ", manifest));
  }

  function renderDeps() {
    const d = state.deps.data;
    if (!d) return;
    const out = [];
    out.push(el("p", {}, "Declared dependencies — what the manifests say, verbatim."));
    out.push(el("p", { class: "legend" },
      "Declared names and declared version strings only: no lock-file resolution, no transitive " +
      "closure, no registry lookup and no advisory data."));
    out.push(el("p", { class: "caption" },
      d.manifests_read + " manifest(s) read, " + d.manifests_failed + " failed to parse."));

    if (d.failures.length) {
      out.push(el("ul", {}, ...d.failures.map((f) => el("li", {},
        sanitiseLabel(f.manifest) + (f.line === null ? "" : " (line " + f.line + ")") + " — " + f.reason))));
    }
    if (d.references_not_followed.length) {
      out.push(el("p", { class: "caption" },
        "recorded but never read, because a manifest pointing at another file is not followed: " +
        d.references_not_followed.map((r) => sanitiseLabel(r)).join(", ")));
    }

    if (!d.dependencies.length) {
      out.push(el("p", {}, d.manifests_read === 0
        ? "No manifest was read, so there is nothing to list. That is ignorance about this " +
          "repository's dependencies, not a finding that it has none."
        : "The manifests that were read declare no dependency of this kind."));
    } else {
      out.push(rowsTable("Dependencies, as declared.",
        [{ label: "name" }, { label: "version" }, { label: "kind" }, { label: "manifest" },
         { label: "note" }],
        d.dependencies.map((row) => el("tr", {},
          pathCell(row.name),
          row.version === null
            ? el("td", { class: "absent", title: row.version_source }, "unknown — " + row.version_source)
            : el("td", { title: row.version_source }, sanitiseLabel(row.version)),
          el("td", {}, row.kind),
          pathCell(row.manifest),
          el("td", {}, row.note === null ? "" : sanitiseLabel(row.note, Infinity))))));
      out.push(el("p", { class: "legend" },
        "A version shown as unknown is one the manifest does not state; it is never invented, and " +
        "the row is never dropped for it."));
    }
    out.push(notes(d.notes));
    out.push(coverageBlock(d.coverage));
    body.replaceChildren(depsControls(), ...out);
  }

  // -------------------------------------------------------------------------
  // Symbols
  // -------------------------------------------------------------------------

  function symbolControls() {
    const kind = selectBox("kind ", [
      { value: "", label: "all" },
      { value: "function", label: "function" },
      { value: "struct", label: "struct" },
      { value: "enum", label: "enum" },
      { value: "trait", label: "trait" },
      { value: "type", label: "type" },
      { value: "const", label: "const" },
      { value: "class", label: "class" },
    ], state.symbols.kind, (v) => { state.symbols.kind = v; state.symbols.cursor = null; load(); });

    const file = el("input", { type: "text", value: state.symbols.file, placeholder: "file prefix" });
    file.addEventListener("change", () => {
      state.symbols.file = file.value; state.symbols.cursor = null; load();
    });
    const symbol = el("input", { type: "text", value: state.symbols.symbol, placeholder: "symbol name" });
    symbol.addEventListener("change", () => {
      state.symbols.symbol = symbol.value; state.symbols.cursor = null; load();
    });
    return el("div", { class: "controls" }, kind.node,
      el("label", {}, "file ", file), el("label", {}, "symbol ", symbol));
  }

  function importerText(row, limit) {
    // The lookup that fills imported_by stopped at its limit at or before this file, so the
    // list is a lower bound and an empty one is "could not tell".
    const cut = "the importer lookup stopped at its limit of " + limit +
      " edges before finishing this file";
    if (row.imported_by.length) {
      const who = row.imported_by.map((p) => sanitiseLabel(p)).join(", ");
      return row.importers_truncated ? who + " (and " + cut + ", so this list is a lower bound)" : who;
    }
    if (row.importers_truncated) return "could not tell — " + cut;
    // Two different answers, and conflating them is the defect this field exists to prevent.
    return row.importers_unknown
      ? "could not tell — an importer of this file brings in names that could not be resolved"
      : "no importer names this symbol";
  }

  function renderSymbols() {
    const s = state.symbols.data;
    if (!s) return;
    const out = [];
    out.push(el("p", {}, s.lower_bound
      ? "Symbol index — at least " + s.symbols.length + " top-level declaration(s) in this answer — " +
        LOWER_BOUND + "."
      : "Symbol index — " + s.symbols.length + " top-level declaration(s) in this answer."));
    out.push(el("p", { class: "legend" }, NOT_A_CALL_GRAPH));
    if (s.importer_lookup_truncated) {
      out.push(el("p", { class: "caption" },
        "Importers were looked up from the first " + s.importer_lookup_limit +
        " import edges into this page (limit reached); later files may have more."));
    }

    if (!s.symbols.length) {
      out.push(el("p", {}, vEmptiness(s.derivation.complete, "declarations")));
    } else {
      out.push(rowsTable("Declarations, and the files whose import statements name them.",
        [{ label: "file" }, { label: "symbol" }, { label: "kind" }, { label: "line", num: true },
         { label: "named by" }],
        s.symbols.map((row) => el("tr", {},
          pathCell(row.file), pathCell(row.name), el("td", {}, row.kind),
          el("td", { class: "num" }, String(row.line)),
          el("td", {}, importerText(row, s.importer_lookup_limit))))));
    }

    out.push(derivationBlock(s.derivation));
    if (s.next_cursor) {
      const more = el("button", { type: "button" }, "Load the next page");
      more.addEventListener("click", () => { state.symbols.cursor = s.next_cursor; load(); });
      out.push(el("p", {}, more));
      out.push(el("p", { class: "caption" },
        "Paged because this answer reads file contents inside the request. Pressing the button is " +
        "the only thing that fetches the next page."));
    }
    out.push(notes(s.notes));
    out.push(coverageBlock(s.coverage));
    body.replaceChildren(symbolControls(), ...out);
  }

  // -------------------------------------------------------------------------
  // Loading
  // -------------------------------------------------------------------------

  // Request sequencing. Each load bumps its counter before it awaits, and a response whose
  // number is no longer current is dropped rather than drawn under another tab's heading. A map
  // load bumps both overlay counters too, because it discards the overlays it would mark.
  let archSeq = 0;
  const overlaySeq = { hotspots: 0, dead_code: 0 };

  // A field missing from a response is a bug, never an empty measurement.
  function bugSentence(what) {
    return "The daemon answered with no " + what + " field. That is a bug in Engram rather " +
      "than an empty result; please report it.";
  }

  // One Code Health request per overlay, when its box is ticked. Not on a timer, and not again
  // until the box is ticked once more or the view is refreshed.
  async function loadOverlay(dimension) {
    const seq = ++overlaySeq[dimension];
    if (state.tab === "map") renderMap();
    let data = null;
    let error = null;
    try {
      const r = await api("/api/health" + query({ dimension, limit: state.map.overlayLimit }));
      const h = r && r.health;
      if (!h || h.dimension !== dimension) {
        error = "the daemon answered a " + (h ? h.dimension : "malformed") + " request when " +
          dimension + " was asked for; that is a bug in Engram";
      } else if (dimension === "hotspots") {
        if (Array.isArray(h.hotspots)) data = new Map(h.hotspots.map((row) => [row.path, row]));
        else error = bugSentence("hotspots");
      } else if (h.dead_code) {
        const d = h.dead_code;
        data = {
          candidates: new Map(d.candidates.map((c) => [c.path, c])),
          excluded: new Map(d.excluded.map((x) => [x.path, x])),
          total: d.candidates.length,
        };
      } else {
        error = bugSentence("dead_code");
      }
    } catch (e) {
      error = e.message;
    }
    // A newer overlay request or map load replaced this one, or the view went away.
    if (seq !== overlaySeq[dimension] || !body) return;
    if (dimension === "hotspots") {
      state.map.hotData = data;
      state.map.hotError = error;
    } else {
      state.map.candidateData = data;
      state.map.candidateError = error;
    }
    // Kept for the map, but drawn only while the map is what is showing.
    if (state.tab === "map") renderMap();
  }

  // The response key each tab's endpoint answers under.
  const RESPONSE_KEY = {
    map: "arch_map", coupling: "arch_coupling", deps: "arch_deps", symbols: "arch_symbols",
  };

  async function load() {
    const seq = ++archSeq;
    const tab = state.tab;
    if (tab === "map") {
      overlaySeq.hotspots += 1;
      overlaySeq.dead_code += 1;
    }
    head.status.textContent = "loading…";
    body.replaceChildren(el("p", { class: "caption" }, "Loading…"));
    let r;
    try {
      if (tab === "map") {
        r = await api("/api/arch/map" + query({ scope: state.map.scope, limit: state.map.limit }));
      } else if (tab === "coupling") {
        r = await api("/api/arch/coupling" + query({ limit: state.coupling.limit }));
      } else if (tab === "deps") {
        r = await api("/api/arch/deps" + query({ kind: state.deps.kind, manifest: state.deps.manifest }));
      } else {
        r = await api("/api/arch/symbols" + query({
          kind: state.symbols.kind,
          file: state.symbols.file,
          symbol: state.symbols.symbol,
          limit: state.symbols.limit,
          cursor: state.symbols.cursor,
        }));
      }
    } catch (e) {
      if (seq !== archSeq || !body) return;
      head.status.textContent = "";
      body.replaceChildren(failure(e));
      return;
    }
    // Stale (the user moved to another tab, or refreshed) or torn down.
    if (seq !== archSeq || !body) return;
    head.status.textContent = "";
    const key = RESPONSE_KEY[tab];
    if (!r || !r[key]) {
      body.replaceChildren(banner("danger", bugSentence(key)));
      return;
    }
    if (tab === "map") {
      state.map.data = r.arch_map;
      // A refresh re-reads the overlays too, rather than drawing new rows with old marks.
      state.map.hotData = null;
      state.map.hotError = null;
      state.map.candidateData = null;
      state.map.candidateError = null;
      renderMap();
      if (state.map.hot) loadOverlay("hotspots");
      if (state.map.candidates) loadOverlay("dead_code");
    } else if (tab === "coupling") {
      state.coupling.data = r.arch_coupling;
      renderCoupling();
    } else if (tab === "deps") {
      state.deps.data = r.arch_deps;
      renderDeps();
    } else {
      state.symbols.data = r.arch_symbols;
      renderSymbols();
    }
  }

  window.EngramViews.architecture = {
    mount(host) {
      root = host;
      head = viewHead("Architecture", () => load());
      body = el("div", {});
      strip = tabStrip(ARCH_TABS, (key) => {
        state.tab = key;
        if (key === "symbols") state.symbols.cursor = null;
        load();
      });
      root.append(el("div", { class: "view" }, head.node, strip.strip, body));
      strip.select(state.tab);
    },
    refresh() { load(); },
    teardown() { root = null; body = null; head = null; strip = null; },
  };
})();
