"use strict";

// The Code Health view: four dimension tabs over git history and Engram's own records, plus the
// blast-radius tab, which reuses the computation the restore dialog already uses.
//
// Three things this view will not do, and each is a decision rather than an omission:
//
//   - It will not show a number for a dimension Engram does not measure. The "not available here,
//     and why" block names every one of them, and none of them is counted as zero.
//   - It will not call a file dead. The dead-code dimension lists *candidates* with the reason
//     each one is a candidate, and there is no action on this page that deletes anything.
//   - It will not compute its own blast radius. The blast tab issues the same `/api/blast-radius`
//     call the restore dialog does and draws it with the same `blastSvg`, so there is exactly one
//     implementation of that answer in the product.
//
// Fetches happen on tab activation, on Refresh, and when a control changes. Nothing here polls.

(() => {
  const HEALTH_TABS = [
    { key: "hotspots", label: "Hotspots" },
    { key: "ownership", label: "Ownership" },
    { key: "dead_code", label: "Dead-code candidates" },
    { key: "trend", label: "Trend" },
    { key: "blast", label: "Blast radius" },
  ];

  const LENS_OPTIONS = [
    { value: "", label: "none" },
    { value: "churn", label: "churn" },
    { value: "dependents", label: "dependents" },
    { value: "cochange_fanout", label: "co-change fan-out" },
    { value: "fix_history", label: "fix history" },
    { value: "ownership", label: "ownership" },
  ];

  const state = {
    tab: "hotspots",
    window: 90,
    limit: 50,
    lens: "",
    singleOwnerOnly: false,
    data: null,
    dimensions: null,
    blast: { paths: "", data: null, error: null },
  };

  let root = null;
  let body = null;
  let head = null;
  let strip = null;

  // Request sequencing. Every load bumps its counter before it awaits, and a response whose
  // number is no longer current is dropped: the user has moved to another tab (or refreshed),
  // and rendering it would show one dimension's answer under another's heading.
  let healthSeq = 0;
  let blastSeq = 0;

  // A dimension field missing from the response is a bug, never an empty measurement. The CLI
  // says the same sentence.
  function missingField(dim) {
    finishError("The daemon answered the " + dim + " dimension with no " + dim + " field. That " +
      "is a bug in Engram rather than an empty result; please report it.");
  }

  function finishError(message) {
    body.replaceChildren(controls(), banner("danger", message));
  }

  // The lens recolours client-side over the parts the response already carries. It never
  // reorders, never filters and never issues a second request.
  const LENS_COLUMN = {
    churn: "commits",
    dependents: "dependents",
    cochange_fanout: "co-change fan-out",
    fix_history: "fix commits",
    ownership: "top author",
  };

  // Where each control changes the answer. The daemon refuses a parameter anywhere else, so the
  // page neither shows nor sends it there: dead_code walks no history, and trend is always
  // twelve weekly buckets.
  const WINDOW_TABS = new Set(["hotspots", "ownership", "trend"]);
  const LIMIT_TABS = new Set(["hotspots", "ownership", "dead_code"]);

  function controls() {
    const kids = [];
    if (WINDOW_TABS.has(state.tab)) {
      const win = el("input", { type: "number", min: "1", max: "3650", value: String(state.window) });
      win.addEventListener("change", () => {
        const n = Number(win.value);
        if (Number.isFinite(n) && n > 0) { state.window = Math.floor(n); load(); }
      });
      kids.push(el("label", {}, "window (days) ", win));
    }
    if (LIMIT_TABS.has(state.tab)) {
      const lim = el("input", { type: "number", min: "1", max: "500", value: String(state.limit) });
      lim.addEventListener("change", () => {
        const n = Number(lim.value);
        if (Number.isFinite(n) && n > 0) { state.limit = Math.floor(n); load(); }
      });
      kids.push(el("label", {}, "limit ", lim));
    }

    if (state.tab === "hotspots") {
      // The lens applies to this dimension only — it names a component of the composite, and
      // hotspots is the only dimension that publishes one.
      const lens = selectBox("lead with ", LENS_OPTIONS, state.lens, (v) => {
        state.lens = v;
        if (state.data && state.data.dimension === "hotspots") renderHotspots();
        else load();
      });
      kids.push(lens.node);
    }
    if (state.tab === "ownership") {
      const single = checkbox(" single-owner files only", state.singleOwnerOnly, (v) => {
        state.singleOwnerOnly = v; renderOwnership();
      });
      kids.push(single.node);
    }
    return el("div", { class: "controls" }, ...kids);
  }

  // -------------------------------------------------------------------------
  // Hotspots
  // -------------------------------------------------------------------------

  function weightsLine(w) {
    if (!w) return null;
    return el("p", { class: "caption" },
      "Composite weights, as used: churn " + vWeight(w.churn_bp) +
      ", dependents " + vWeight(w.dependents_bp) +
      ", co-change fan-out " + vWeight(w.cochange_fanout_bp) +
      ", fix history " + vWeight(w.fix_history_bp) +
      ", ownership concentration " + vWeight(w.ownership_bp) +
      ". A dimension with no measurement for a file is dropped from both the numerator and the " +
      "denominator, never treated as zero.");
  }

  function maximaLine(m) {
    if (!m) return null;
    // null is a dimension no file here measured: it has no denominator, which is not 0.
    const v = (x) => (x === null || x === undefined ? "—" : String(x));
    return el("p", { class: "caption" },
      "Normalisation denominators in this answer: churn " + v(m.churn_commits) +
      " commit(s), dependents " + v(m.dependents) + ", co-change fan-out " + v(m.cochange_fanout) +
      ", fix commits " + v(m.fix_commits) + ", top-author share " + v(m.top_author_share) +
      (m.top_author_share === null ? "." : "%."));
  }

  function scoreCell(row) {
    if (!row.score) {
      return el("td", { class: "num absent", title: "no dimension was measured for this file" }, "—");
    }
    const partial = row.score.weight_available_bp < row.score.weight_total_bp;
    return el("td", {
      class: "num",
      title: "weight used " + vWeight(row.score.weight_available_bp) + " of " +
        vWeight(row.score.weight_total_bp) +
        (row.score.unmeasured.length ? "; unmeasured here: " + row.score.unmeasured.join(", ") : ""),
    }, String(row.score.value) + (partial ? "*" : ""));
  }

  function renderHotspots() {
    const h = state.data;
    if (!h || h.dimension !== "hotspots") return;
    if (!Array.isArray(h.hotspots)) { missingField("hotspots"); return; }
    const rows = h.hotspots;
    const out = [];
    out.push(el("p", {},
      "Hotspots — ranked by churn × dependents × co-change fan-out, over the factors that were " +
      "actually measured. The composite is a column, never the ordering."));
    const w = weightsLine(h.weights);
    if (w) out.push(w);
    const m = maximaLine(h.maxima);
    if (m) out.push(m);

    if (!rows.length) {
      out.push(el("p", {}, vEmptiness(h.derivation.complete, "hotspots")));
    } else {
      const lensCol = state.lens ? LENS_COLUMN[state.lens] : null;
      const headers = [
        { label: "file" },
        { label: "rank", num: true },
        { label: "commits", num: true },
        { label: "dependents", num: true },
        { label: "co-change fan-out", num: true },
        { label: "engram bursts", num: true },
        { label: "fix commits", num: true },
        { label: "top author", num: true },
        { label: "bulk excluded", num: true },
        { label: "composite", num: true },
      ].map((col) => (col.label === lensCol ? Object.assign({}, col, { lens: true }) : col));

      out.push(rowsTable(
        "Every input of the composite is its own column, so the score can be checked against its " +
        "parts.", headers,
        rows.map((row) => el("tr", {},
          pathCell(row.path),
          row.rank === null
            ? el("td", { class: "num absent" }, "—")
            : el("td", { class: "num" }, row.rank.toFixed(1)),
          vCell(row.churn_commits, lensCol === "commits" ? "lens" : null),
          vCell(row.dependents, lensCol === "dependents" ? "lens" : null),
          vCell(row.cochange_fanout, lensCol === "co-change fan-out" ? "lens" : null),
          vCell(row.engram_bursts),
          vCell(row.fix_commits, lensCol === "fix commits" ? "lens" : null),
          vCellPct(row.top_author_share, lensCol === "top author" ? "lens" : null),
          vCell(row.commits_excluded_as_bulk),
          scoreCell(row)))));
      out.push(el("p", { class: "legend" }, NOT_MEASURED_LEGEND));
      out.push(el("p", { class: "legend" },
        "A composite marked * used less than the full weight, because one of its dimensions has " +
        "no measurement for that file. engram bursts is Engram's own count over its own window and " +
        "is never added to the git commit count."));
      const absences = rows.filter((r) => r.absence).slice(0, 6);
      if (absences.length) {
        out.push(el("ul", {}, ...absences.map((r) => el("li", { class: "caption" },
          sanitiseLabel(r.path) + " — " + r.absence))));
      }
    }
    finish(out);
  }

  // A history dimension whose history was not walked: absent with its reason. Never the empty
  // table, which would read as a measurement of a history nobody looked at.
  function historyNotMeasured(h, sentence) {
    finish([el("p", {}, sentence + " — " + h.history_unmeasured_reason + ".")]);
  }

  // -------------------------------------------------------------------------
  // Ownership
  // -------------------------------------------------------------------------

  function renderOwnership() {
    const h = state.data;
    if (!h || h.dimension !== "ownership") return;
    if (!Array.isArray(h.ownership)) {
      if (h.history_unmeasured_reason) historyNotMeasured(h, "Ownership: not measured");
      else missingField("ownership");
      return;
    }
    let rows = h.ownership;
    const out = [];
    out.push(el("p", {},
      "Ownership — the author distribution of each file's commits. A distribution with counts, " +
      "never a verdict about who understands the file."));
    out.push(el("p", { class: "legend" },
      "Raw git author identity, case-folded on the email. No mailmap, so one person using two " +
      "addresses appears twice. Commits touching more than 100 files are excluded as bulk changes " +
      "and the excluded count is always shown."));

    if (state.singleOwnerOnly) {
      rows = rows.filter((r) => r.bus_factor === 1);
      out.push(el("p", { class: "caption" },
        "Filtered to files whose bus factor is 1 — one author holds at least half of the " +
        "attributable commits."));
    }

    // The bus-factor distribution, from the rows this answer holds.
    const dist = new Map();
    for (const r of h.ownership) {
      const key = r.bus_factor === null ? "not attributable" : String(r.bus_factor);
      dist.set(key, (dist.get(key) || 0) + 1);
    }
    if (dist.size) {
      out.push(el("p", { class: "caption" }, "Bus-factor distribution in this answer: " +
        [...dist.entries()].map(([k, v]) => k + " → " + v + " file(s)").join(", ") +
        ". Bus factor is the smallest number of authors whose combined share reaches half of the " +
        "attributable commits."));
    }

    if (!rows.length) {
      out.push(el("p", {}, vEmptiness(h.derivation.complete, "ownership rows")));
    } else {
      out.push(rowsTable("Files and their authors.",
        [{ label: "file" }, { label: "authors" }, { label: "attributable commits", num: true },
         { label: "bulk excluded", num: true }, { label: "bus factor", num: true }],
        rows.map((r) => el("tr", {},
          pathCell(r.path),
          el("td", {}, r.attributable
            ? r.authors.map((a) => sanitiseLabel(a.name) + " " + a.share_pct + "% (" + a.commits + ")").join(", ")
            : "no attributable owner — " + (r.reason_unattributable || "every commit touching it was a bulk change")),
          el("td", { class: "num" }, String(r.attributable_commits)),
          el("td", { class: "num" }, String(r.commits_excluded_as_bulk)),
          vCell(r.bus_factor)))));
      out.push(el("p", { class: "legend" }, NOT_MEASURED_LEGEND));
    }
    finish(out);
  }

  // -------------------------------------------------------------------------
  // Dead-code candidates
  // -------------------------------------------------------------------------

  function renderDeadCode() {
    const h = state.data;
    if (!h || h.dimension !== "dead_code") return;
    const d = h.dead_code;
    if (!d) { missingField("dead_code"); return; }
    const out = [];
    out.push(el("p", {},
      "Dead-code candidates — files with no inbound import edge, after known entry points are " +
      "excluded."));
    out.push(el("p", { class: "legend" },
      "Every row below is a candidate requiring human judgement, not a finding. Dynamic " +
      "reachability, feature gates, reflection and languages with no import scanner all look the " +
      "same as unreferenced from here. There is no action on this page that removes a file."));

    if (!d.candidates.length) {
      out.push(el("p", {}, vEmptiness(h.derivation.complete, "candidates")));
    } else {
      // A budget-stopped page labels its a/b counts beside the numbers (G7): only those depend
      // on reading a file. c is decided without a read, and unclassified counts the unread.
      const least = (k) => (d.lower_bound && (k === "a" || k === "b") ? "at least " : "");
      out.push(el("p", { class: "caption" }, "tiers in this answer: " +
        Object.entries(d.tier_counts).map(([k, v]) => k + " → " + least(k) + v).join(", ") +
        (d.lower_bound ? " — " + LOWER_BOUND : "") +
        ". Tier a is the narrowest claim, tier c the broadest; a row with no tier was not " +
        "classified in this response and says why."));
      out.push(rowsTable("Candidates, with the reason each one is a candidate.",
        [{ label: "file" }, { label: "tier" }, { label: "reason" }],
        d.candidates.map((c) => el("tr", {},
          pathCell(c.path),
          el("td", {}, c.tier === null
            ? el("span", { class: "tier unclassified" }, "not classified in this response")
            : el("span", { class: "tier " + c.tier }, "tier " + c.tier)),
          el("td", {}, c.reason)))));
    }

    if (d.excluded.length) {
      // On a budget-stopped page only the files that were read could match a generated-file
      // banner, so this list is a lower bound too (G7).
      out.push(rowsTable(
        "Excluded as entry points (" + (d.lower_bound ? "at least " : "") + d.excluded.length +
          (d.lower_bound ? " — " + LOWER_BOUND : "") +
          ") — these are not candidates, and the rule that excluded each one.",
        [{ label: "file" }, { label: "rule" }, { label: "why" }],
        d.excluded.map((x) => el("tr", {},
          pathCell(x.path), el("td", {}, x.rule), el("td", {}, x.reason)))));
    }
    if (d.manifests_failed > 0) {
      out.push(el("p", { class: "caption" }, d.manifests_failed +
        " manifest(s) could not be read or parsed, so an entry point one of them declares may not " +
        "have been excluded, and no candidate is tier a:"));
      out.push(el("ul", {}, ...d.manifest_failures.map((f) => el("li", { class: "caption" },
        sanitiseLabel(f.manifest) + " (" + (f.line === null ? "no line reported" : "line " + f.line) +
        ") — " + f.reason))));
    }
    if (d.entry_paths_dropped > 0) {
      out.push(el("p", { class: "caption" }, d.entry_paths_dropped +
        " declared entry point(s) did not resolve to a path in the snapshot tree, so they could " +
        "exclude nothing."));
    }
    finish(out);
  }

  // -------------------------------------------------------------------------
  // Trend
  // -------------------------------------------------------------------------

  function renderTrend() {
    const h = state.data;
    if (!h || h.dimension !== "trend") return;
    const t = h.trend;
    if (!t) {
      if (h.history_unmeasured_reason) {
        finish([el("p", {}, "Trend: not measured — " + h.history_unmeasured_reason +
          ". There is no history to bucket, so no weeks are shown.")]);
      } else {
        missingField("trend");
      }
      return;
    }
    const out = [];
    out.push(el("p", {}, "Trend — churn and fix history, bucketed from git commits."));
    out.push(el("p", { class: "legend" },
      "Dependents and co-change are present-state and cannot be back-dated, so they are absent " +
      "from the trend rather than estimated."));

    if (!t.buckets.length) {
      out.push(el("p", {}, vEmptiness(h.derivation.complete, "history buckets")));
    } else {
      out.push(el("p", { class: "caption" }, t.bucket_count + " bucket(s) of " + t.bucket_days +
        " day(s); " + t.commits_examined + " commit(s) examined against a cap of " + t.commits_cap +
        ", so the counts are a bound rather than a total."));
      // starts_at and ends_at are git author time in SECONDS. agoSecs, not ago: Engram's own
      // timestamps are microseconds, and feeding seconds to the microsecond formatter dates every
      // bucket to 1970 and prints the same plausible-looking age on every row.
      out.push(rowsTable("Buckets, oldest first.",
        [{ label: "bucket starts" }, { label: "commits", num: true }, { label: "fix commits", num: true },
         { label: "files touched", num: true }, { label: "bulk excluded", num: true }],
        t.buckets.map((b) => el("tr", {},
          el("td", {}, new Date(b.starts_at * 1000).toISOString().slice(0, 10) + " (" + agoSecs(b.starts_at) + ")"),
          el("td", { class: "num" }, String(b.commits)),
          el("td", { class: "num" }, String(b.fix_commits)),
          el("td", { class: "num" }, String(b.files_touched)),
          el("td", { class: "num" }, String(b.bulk_commits_excluded))))));
    }
    finish(out);
  }

  // -------------------------------------------------------------------------
  // Blast radius — the reused computation
  // -------------------------------------------------------------------------

  function renderBlast() {
    const out = [];
    out.push(el("p", {},
      "Blast radius — what else usually moves when these files move."));
    out.push(el("p", { class: "legend" },
      "The same answer the restore dialog shows, from the same `/api/blast-radius` call and the " +
      "same drawing code. Correlation from edit history, except where a file demonstrably imports " +
      "one of the paths, which is labelled as an import."));

    const input = el("input", { type: "text", value: state.blast.paths,
      placeholder: "one path per line", size: "60" });
    const go = el("button", { type: "button" }, "Compute");
    const run = () => { state.blast.paths = input.value; loadBlast(); };
    go.addEventListener("click", run);
    out.push(el("div", { class: "controls" }, el("label", {}, "paths ", input), go));

    if (state.blast.error) out.push(banner("danger", state.blast.error));

    const b = state.blast.data;
    if (b) {
      out.push(el("p", { class: "caption" }, b.bursts_considered + " burst(s) considered, " +
        b.bursts_ignored_as_bulk + " ignored for touching too many files at once."));
      if (!b.neighbours.length) {
        out.push(el("p", {}, b.bursts_considered === 0
          ? "No usable burst history yet, so there is nothing to correlate."
          : "Nothing else moves with those files in the recorded history."));
      } else {
        out.push(blastSvg(b.scope, b.neighbours));
        out.push(rowsTable("Neighbours.",
          [{ label: "file" }, { label: "together", num: true }, { label: "own bursts", num: true },
           { label: "confidence", num: true }, { label: "risk" }, { label: "basis" }],
          b.neighbours.map((n) => el("tr", {},
            pathCell(n.path),
            el("td", { class: "num" }, String(n.support)),
            el("td", { class: "num" }, String(n.own_bursts)),
            el("td", { class: "num" }, n.confidence + "%"),
            el("td", {}, n.risk),
            el("td", {}, n.imports && n.imports.length
              ? "imports " + n.imports.map((p) => sanitiseLabel(p)).join(", ") +
                (n.import_how ? " (" + n.import_how + ")" : "")
              : "edit history only")))));
      }
    }

    // The not-available block travels with whichever dimension is showing, and this tab shows
    // whatever the last dimension response carried.
    if (state.dimensions) out.push(notAvailableBlock(state.dimensions.not_covered));
    body.replaceChildren(controlsForBlast(), ...out);
  }

  // The window and limit controls mean nothing to this tab, so it does not show them.
  function controlsForBlast() {
    return el("div", {});
  }

  async function loadBlast() {
    const seq = ++blastSeq;
    const paths = state.blast.paths.split("\n").map((p) => p.trim()).filter((p) => p.length);
    state.blast.error = null;
    if (!paths.length) {
      state.blast.data = null;
      state.blast.error = "Give at least one path.";
      renderBlast();
      return;
    }
    let data = null;
    let error = null;
    try {
      // Unit-separator joined, because a path may contain a comma, a space or a newline.
      const r = await api("/api/blast-radius" + query({ paths: paths.join("\u001f") }));
      if (r && r.blast) data = r.blast;
      else error = "The daemon answered the blast radius with no blast field. That is a bug in " +
        "Engram rather than an empty result; please report it.";
    } catch (e) {
      error = e.message;
    }
    // A newer Compute, or a move to another tab, makes this answer stale.
    if (seq !== blastSeq || !body || state.tab !== "blast") return;
    state.blast.data = data;
    state.blast.error = error;
    renderBlast();
  }

  // -------------------------------------------------------------------------
  // Shared tail
  // -------------------------------------------------------------------------

  function historyBlock(h) {
    if (h.history_unmeasured_reason) {
      return el("p", { class: "caption" }, "History: not measured — " + h.history_unmeasured_reason);
    }
    if (!h.history) {
      return el("p", { class: "caption" },
        "History: this dimension walks no history, so there is no window to report.");
    }
    const m = h.history;
    const lines = [el("p", { class: "caption" },
      "History: " + m.commits_examined + " commit(s) examined over " + m.window_days +
      " day(s), bounded by " + m.window_follows + "." +
      (m.cap_hit
        ? " The walk stopped at its commit cap, so every count above is exact over those commits " +
          "and a lower bound on the window."
        : ""))];
    lines.push(el("p", { class: "caption" }, m.engram_observed_since === null
      ? "Engram has observed no burst here, so any Engram burst count is unmeasured rather than zero."
      : "Engram first observed a burst in this repository " + ago(m.engram_observed_since) + "."));
    return el("div", {}, ...lines);
  }

  // Everything every dimension ends with: the window, the ledger, the covered and not-covered
  // dimension lists, the honesty statements and the coverage block.
  function finish(out) {
    const h = state.data;
    out.push(historyBlock(h));
    out.push(derivationBlock(h.derivation));
    out.push(dimensionsBlock(h.dimensions));
    out.push(notes(h.notes));
    out.push(coverageBlock(h.coverage));
    body.replaceChildren(controls(), ...out);
  }

  async function load() {
    // Captured before the await: what this request is for, and which request it is.
    const seq = ++healthSeq;
    const tab = state.tab;
    if (tab === "blast") {
      renderBlast();
      return;
    }
    head.status.textContent = "loading…";
    body.replaceChildren(el("p", { class: "caption" }, "Loading…"));
    let r;
    try {
      r = await api("/api/health" + query({
        dimension: tab,
        window: WINDOW_TABS.has(tab) ? state.window : null,
        limit: LIMIT_TABS.has(tab) ? state.limit : null,
        lens: tab === "hotspots" ? state.lens : "",
      }));
    } catch (e) {
      if (seq !== healthSeq || !body) return;
      head.status.textContent = "";
      body.replaceChildren(controls(), failure(e));
      return;
    }
    // Stale (the user moved on, or refreshed) or torn down: this answer is not for this page.
    if (seq !== healthSeq || !body) return;
    head.status.textContent = "";
    const h = r && r.health;
    if (!h || h.dimension !== tab) {
      finishError("The daemon answered a " + (h ? h.dimension : "malformed") + " request when " +
        tab + " was asked for; that is a bug in Engram.");
      return;
    }
    state.data = h;
    state.dimensions = h.dimensions;
    // Dispatched on the answer's own dimension, which the check above tied to the request.
    if (h.dimension === "hotspots") renderHotspots();
    else if (h.dimension === "ownership") renderOwnership();
    else if (h.dimension === "dead_code") renderDeadCode();
    else renderTrend();
  }

  window.EngramViews.health = {
    mount(host) {
      root = host;
      head = viewHead("Code Health", () => load());
      body = el("div", {});
      strip = tabStrip(HEALTH_TABS, (key) => { state.tab = key; load(); });
      root.append(el("div", { class: "view" }, head.node, strip.strip, body));
      strip.select(state.tab);
    },
    refresh() { load(); },
    teardown() { root = null; body = null; head = null; strip = null; },
  };
})();
