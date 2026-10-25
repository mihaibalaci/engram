"use strict";

// Shared helpers for the three views, and nothing else.
//
// This file deliberately declares none of index.html's helpers: `api`, `el`, `svgEl`, `banner`,
// `ago`, `short` and `blastSvg` stay inline in the page, because the page calls `refresh()` at
// top level and would die with a ReferenceError if they lived out here. The three view scripts and
// this one are classic scripts, so everything declared here is reachable from them as a bare name
// through the global lexical scope.
//
// Two rules hold in every renderer below, and both are about zeros:
//
//   - An absent number is never printed as a zero. `null` on the wire means "not measured", so it
//     renders as an em dash with a legend saying what the dash means.
//   - An empty answer reads differently depending on the ledger. Zero rows with
//     `derivation.complete` is a measurement; zero rows without it is work that ran out of budget.
//     `vEmptiness` is the one place those two sentences are written.

// ---------------------------------------------------------------------------
// Label safety
// ---------------------------------------------------------------------------

// The distinguishing part of a path is its end, so truncation takes the tail — the same rule
// blastSvg already uses for its SVG labels.
const MAX_LABEL_CHARS = 64;

// Everything drawn on the canvas, used as an accessible name, or shown in a table cell passes
// through here first.
//
// `fillText` is inert and the DOM builders only ever append text nodes, so this is not an
// injection defence — it is a *legibility* defence, and the bidi half of it is a real one. A
// right-to-left override inside a file name visually reorders the label, so a path can be made to
// look like a different path than it is. In a view whose whole job is telling you which file to
// worry about, that misinforms rather than merely looks odd.
function sanitiseLabel(value, max) {
  const limit = max === undefined ? MAX_LABEL_CHARS : max;
  const text = value == null ? "" : String(value);
  let out = "";
  for (const ch of text) {
    const c = ch.codePointAt(0);
    // C0 and C1 control characters, including the newline and tab a hostile path may carry.
    if (c < 0x20 || (c >= 0x7f && c <= 0x9f)) continue;
    // The bidirectional overrides and isolates.
    if (c >= 0x202a && c <= 0x202e) continue;
    if (c >= 0x2066 && c <= 0x2069) continue;
    out += ch;
  }
  if (out.length > limit) return "…" + out.slice(-(limit - 1));
  return out;
}

// A repository path or symbol name, as a table cell: truncated for the column, with the whole
// thing — still control-stripped — on the title so nothing is hidden from a reader who hovers.
function pathCell(value, extra) {
  const full = sanitiseLabel(value, Infinity);
  return el("td", extra ? { class: extra, title: full } : { title: full },
    sanitiseLabel(value));
}

// ---------------------------------------------------------------------------
// Numbers, absences and times
// ---------------------------------------------------------------------------

const NOT_MEASURED_LEGEND =
  "— is not measured in this answer, never zero; each absence has its reason beside it.";

// What a count built from an incomplete read says beside itself (G7). The CLI prints the same
// words.
const LOWER_BOUND = "a lower bound: this answer did not read every file it needed";

// An optional number, as a table cell. The `absent` class is what makes a dash read as a dash
// rather than as a small number.
function vCell(value, extra) {
  const cls = "num" + (extra ? " " + extra : "");
  if (value === null || value === undefined) {
    return el("td", { class: cls + " absent", title: "not measured in this answer" }, "—");
  }
  return el("td", { class: cls }, String(value));
}

// A percentage on the same terms.
function vCellPct(value, extra) {
  const cls = "num" + (extra ? " " + extra : "");
  if (value === null || value === undefined) {
    return el("td", { class: cls + " absent", title: "not measured in this answer" }, "—");
  }
  return el("td", { class: cls }, value + "%");
}

// Basis points as the percentage they are. The composite's weights are shown numerically on
// screen rather than described in prose, so the arithmetic can be checked by eye.
const vWeight = (bp) => (bp / 100).toFixed(0) + "%";

// Git author time is in **seconds**; Engram's own timestamps are in **microseconds** and `ago()`
// in index.html takes those. Mixing the two silently dates every bucket to 1970 and prints an
// identical, plausible-looking age on every row, which is exactly what happened once in the CLI.
// Hence a second function with the unit in its name rather than a converted argument.
function agoSecs(seconds) {
  const s = Math.max(0, Math.floor(Date.now() / 1000 - seconds));
  if (s < 60) return "just now";
  if (s < 3600) return Math.floor(s / 60) + "m ago";
  if (s < 86400) return Math.floor(s / 3600) + "h ago";
  return Math.floor(s / 86400) + "d ago";
}

// The one line a zero-row answer gets, which is not the same line in both cases.
function vEmptiness(complete, what) {
  return complete
    ? "No " + what + ". This answer read everything it needed, so that is a measurement."
    : "No " + what + " — but this answer is incomplete, so that is not a finding. See the " +
      "derivation line below.";
}

// ---------------------------------------------------------------------------
// The blocks every response ends with
// ---------------------------------------------------------------------------

// The response's honesty statements. Data on the wire rather than prose in here, so the terminal
// and this page say the same sentence and cannot drift apart.
function notes(list) {
  if (!list || !list.length) return el("div", {});
  const block = el("div", { class: "notes" }, el("h3", {}, "What these numbers are, and are not"));
  for (const n of list) {
    block.append(el("dl", {},
      el("dt", {}, n.subject),
      el("dd", {}, "from: " + n.derived_from),
      el("dt", {}, ""),
      el("dd", {}, "cannot see: " + n.blind_spot)));
  }
  return block;
}

// How much of the repository the answer is based on.
function coverageBlock(c) {
  if (!c) return el("div", {});
  const lines = [el("p", { class: "caption" },
    c.files_scanned + " of " + c.files_in_tree + " file(s) scanned for imports, from snapshot " +
    short(c.snapshot_id) + " taken " + ago(c.captured_at) + ".")];
  if (c.unscanned_extensions && c.unscanned_extensions.length) {
    lines.push(el("p", { class: "caption" }, "no import scanner for: " +
      c.unscanned_extensions.slice(0, 8)
        .map((e) => sanitiseLabel(e.ext) + " (" + (e.files - e.scanned) + " of " + e.files + ")")
        .join(", ")));
  }
  // The three scan fields are one condition, read together and never individually: any of them
  // means the edge set is still being built, and an empty edge set then says nothing about
  // dependencies.
  const incomplete = c.scan_in_progress || c.scan_stale_files > 0 || c.scan_unscanned_files > 0;
  if (incomplete) {
    const why = [];
    if (c.scan_in_progress) why.push("a full import scan is running");
    if (c.scan_stale_files > 0) {
      why.push(c.scan_stale_files + " file(s) were scanned by an older scanner version");
    }
    if (c.scan_unscanned_files > 0) {
      why.push(c.scan_unscanned_files + " scanned-language file(s) have no scan row at all");
    }
    lines.push(banner("warn", "The import graph is incomplete: " + why.join("; ") +
      ". An empty edge set above means \u201cnot derived yet\u201d, not \u201cno dependencies\u201d."));
  }
  return el("div", { class: "notes" }, el("h3", {}, "Coverage"), ...lines);
}

// What the request managed to read, and whether that was everything it needed.
function derivationBlock(d) {
  if (!d) return el("div", {});
  if (d.complete) {
    return el("p", { class: "caption" },
      "Derivation: " + d.files_read + " of " + d.files_needed +
      " file(s) this answer needed were read. Complete.");
  }
  const lines = [el("p", { class: "caption" },
    "Derivation: " + d.files_read + " of " + d.files_needed +
    " file(s) this answer needed were read. INCOMPLETE, so every count above is a lower bound.")];
  if (d.files_over_budget > 0) {
    lines.push(el("p", { class: "caption" }, d.files_over_budget +
      " file(s) were not read: the budget of " + d.budget_files + " file(s) and " + d.budget_ms +
      " ms stopped first."));
  }
  if (d.files_unreadable > 0) {
    lines.push(el("p", { class: "caption" }, d.files_unreadable + " file(s) could not be read: " +
      d.unreadable_paths.slice(0, 10).map(sanitiseLabel).join(", ")));
  }
  return el("div", {}, ...lines);
}

// What Engram does not implement at all, with the reason, so a composite over five dimensions
// never reads as a judgement of the whole. Rendered under whichever dimension is showing.
function notAvailableBlock(notCovered) {
  if (!notCovered || !notCovered.length) return el("div", {});
  const dl = el("dl", {});
  for (const nc of notCovered) {
    dl.append(el("dt", {}, nc.name), el("dd", {}, nc.reason));
  }
  return el("div", { class: "not-available" },
    el("h3", {}, "Not available here, and why — never counted as zero"),
    dl);
}

// Both lists, always: what the score covers and what it does not.
function dimensionsBlock(dims) {
  if (!dims) return el("div", {});
  return el("div", {},
    el("p", { class: "caption" }, "Dimensions measured (" + dims.covered.length + "): " +
      dims.covered.map((d) => d.name).join(", ")),
    notAvailableBlock(dims.not_covered));
}

// ---------------------------------------------------------------------------
// The view shell
// ---------------------------------------------------------------------------

// A tab strip whose buttons carry `aria-selected`, so the selected tab is announced rather than
// merely coloured. Returns the strip and a `select(key)` that both renders and marks.
function tabStrip(tabs, onSelect) {
  const strip = el("div", { class: "tabs", role: "tablist" });
  const buttons = new Map();
  const select = (key) => {
    for (const [k, b] of buttons) b.setAttribute("aria-selected", String(k === key));
    onSelect(key);
  };
  for (const t of tabs) {
    const b = el("button", { type: "button", role: "tab", "aria-selected": "false" }, t.label);
    b.addEventListener("click", () => select(t.key));
    buttons.set(t.key, b);
    strip.append(b);
  }
  return { strip, select, buttons };
}

// The head of a view: title, a Refresh button, and a slot for per-view controls.
//
// Refresh is a button rather than a timer. These three views read a snapshot tree, walk git
// history and parse manifests inside the request; polling them would spend that cost on a page
// nobody is looking at.
function viewHead(title, onRefresh) {
  const refreshBtn = el("button", { type: "button" }, "Refresh");
  refreshBtn.addEventListener("click", onRefresh);
  const status = el("span", { class: "repo", role: "status" }, "");
  return {
    node: el("div", { class: "view-head" },
      el("h2", {}, title), status, el("span", { class: "spacer" }), refreshBtn),
    status,
    refreshBtn,
  };
}

// A table from a header list and a row builder. Numeric columns are declared by the caller so an
// absence lines up under the numbers it is absent from.
function rowsTable(caption, headers, rows) {
  const head = el("tr", {}, ...headers.map((h) =>
    el("th", h.num ? { class: "num" + (h.lens ? " lens" : "") } : (h.lens ? { class: "lens" } : {}),
      h.label)));
  return el("table", { class: "rows" },
    el("caption", {}, caption),
    el("thead", {}, head),
    el("tbody", {}, ...rows));
}

// A labelled checkbox, for the overlays and filters.
function checkbox(label, checked, onChange) {
  const input = el("input", checked ? { type: "checkbox", checked: "checked" } : { type: "checkbox" });
  input.addEventListener("change", () => onChange(input.checked));
  return { node: el("label", {}, input, label), input };
}

// A labelled select.
function selectBox(label, options, value, onChange) {
  const sel = el("select", {});
  for (const o of options) {
    const opt = el("option", { value: o.value }, o.label);
    if (o.value === value) opt.setAttribute("selected", "selected");
    sel.append(opt);
  }
  sel.addEventListener("change", () => onChange(sel.value));
  return { node: el("label", {}, label, sel), select: sel };
}

// A query string from an object, skipping null and undefined. Every value is encoded, because
// every one of them can be a repository path or a symbol name.
function query(params) {
  const parts = [];
  for (const [k, v] of Object.entries(params)) {
    if (v === null || v === undefined || v === "") continue;
    parts.push(encodeURIComponent(k) + "=" + encodeURIComponent(String(v)));
  }
  return parts.length ? "?" + parts.join("&") : "";
}

// One place that turns a failed request into something readable, used by all three views.
function failure(e) {
  return banner("danger", e.message);
}
