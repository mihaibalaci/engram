// Engram team UI and management console (design §9.2, §9.3).
//
// Hand-written ES2020, no framework, no build step. Every string that came from a laptop or
// an identity provider is inserted as text (text nodes and textContent); nothing is ever
// parsed as HTML, and no URL is built from pushed data. The server applies the visibility
// rule and the role checks; this file only decides what to draw. The Console tab is created
// only for admins (its API answers 403 to everyone else anyway).
"use strict";

const state = { me: null, filters: null, consoleUsers: null, consoleUsersCut: false };

const AUDIT_ACTIONS = [
  "server_start", "login_success", "login_failure", "logout", "bootstrap_admin",
  "device_approved", "device_denied", "device_revoked", "device_code_lockout",
  "device_token_rejected", "user_approved", "user_role_changed", "user_disabled",
  "user_enabled", "team_created", "team_renamed", "team_deleted", "team_member_added",
  "team_member_removed", "repo_disabled", "repo_enabled",
];

// ---------------------------------------------------------------------------
// DOM helpers
// ---------------------------------------------------------------------------

// el("td", {class: "num"}, "text", childNode, null, [more]): children that are strings or
// numbers become text nodes; null/undefined/false are skipped.
function el(tag, props, ...kids) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k === "class") n.className = v;
    else if (k === "on") for (const [ev, fn] of Object.entries(v)) n.addEventListener(ev, fn);
    else if (k === "data") for (const [dk, dv] of Object.entries(v)) n.dataset[dk] = String(dv);
    else if (k === "hidden" || k === "disabled" || k === "selected") n[k] = Boolean(v);
    else if (k === "value") n.value = String(v);
    else n.setAttribute(k, String(v));
  }
  append(n, kids);
  return n;
}

function append(n, kids) {
  for (const k of kids.flat(Infinity)) {
    if (k === null || k === undefined || k === false) continue;
    n.append(typeof k === "string" || typeof k === "number" ? document.createTextNode(String(k)) : k);
  }
}

const $ = (id) => document.getElementById(id);

function fmtTime(us) {
  if (us === null || us === undefined) return "—";
  return new Date(us / 1000).toLocaleString();
}

// A number, or the "not measured" cell: unknown is never shown as 0 (the ledger rule).
function measured(v) {
  if (v === null || v === undefined) return el("span", { class: "nm" }, "not measured");
  return String(v);
}

// The note under a list the server cut (it caps every list; design R-SRV-7.4).
function cutNote(cut, id, text) {
  return cut ? el("p", { class: "muted truncated", id }, text) : null;
}

// "N more not shown" under one kind of an intent's related rows.
function notShown(n, what, id) {
  return cutNote(n > 0, id, n + " more " + what + " not shown: the page shows the oldest ones, up to the server's limit.");
}

function banner(text, kind) {
  const b = $("banner");
  b.textContent = text || "";
  b.className = kind || "";
  b.hidden = !text;
}

function confirmAction(text) {
  const d = $("confirm");
  $("confirm-text").textContent = text;
  d.returnValue = "cancel";
  return new Promise((resolve) => {
    d.addEventListener("close", () => resolve(d.returnValue === "ok"), { once: true });
    d.showModal();
  });
}

// ---------------------------------------------------------------------------
// API
// ---------------------------------------------------------------------------

async function api(path) {
  const r = await fetch(path, { credentials: "same-origin", headers: { Accept: "application/json" } });
  if (r.status === 401) {
    window.location.assign("/login");
    throw new Error("signed out");
  }
  let body = null;
  try {
    body = await r.json();
  } catch (_) {
    body = null;
  }
  return { status: r.status, ok: r.ok, body };
}

async function post(path, body) {
  const headers = { "X-Engram-CSRF": state.me.csrf };
  const init = { method: "POST", credentials: "same-origin", headers };
  if (body !== undefined) {
    headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(body);
  }
  const r = await fetch(path, init);
  let parsed = null;
  try {
    parsed = await r.json();
  } catch (_) {
    parsed = null;
  }
  return { status: r.status, ok: r.ok, body: parsed };
}

const ERROR_TEXT = {
  last_admin: "Refused: this would leave the server without an active admin.",
  name_taken: "A team with that name already exists.",
  not_pending: "That user is not waiting for approval.",
  not_disabled: "That user is pending; approve them instead.",
  forbidden: "Your role does not allow this.",
  not_found: "It no longer exists.",
  rate_limited: "Too many requests; wait a moment.",
};

function explain(res) {
  const word = res.body && res.body.error;
  if (word === "invalid" && res.body.field) return "Invalid " + res.body.field + ".";
  return ERROR_TEXT[word] || "The request failed (HTTP " + res.status + ").";
}

// Run a console or device mutation after a confirm dialog; redraw on success.
async function act(question, path, body, redraw) {
  if (!(await confirmAction(question))) return false;
  const res = await post(path, body);
  if (!res.ok) {
    banner(explain(res));
    return false;
  }
  banner(res.body && res.body.changed === false ? "Nothing to change." : "Done.", "info");
  if (redraw) await redraw();
  return true;
}

// ---------------------------------------------------------------------------
// Shell and routing (location.hash)
// ---------------------------------------------------------------------------

const TABS = [
  ["timeline", "Timeline"],
  ["risky", "Risky files"],
  ["devices", "My devices"],
];

function drawTabs() {
  const nav = $("tabs");
  nav.replaceChildren();
  const tabs = TABS.slice();
  if (state.me.role === "admin") tabs.push(["console", "Console"]);
  for (const [id, label] of tabs) {
    nav.append(el("button", { type: "button", id: "tab-" + id, on: { click: () => go(id) } }, label));
  }
}

function go(hash) {
  if (window.location.hash === "#" + hash) route();
  else window.location.hash = hash;
}

function markTab(id) {
  for (const b of $("tabs").querySelectorAll("button")) {
    if (b.id === "tab-" + id) b.setAttribute("aria-current", "page");
    else b.removeAttribute("aria-current");
  }
}

async function route() {
  banner("");
  const h = window.location.hash.replace(/^#/, "") || "timeline";
  const [top, sub, arg] = h.split("/");
  const view = $("view");
  view.replaceChildren();
  try {
    if (top === "intent" && sub) {
      markTab("timeline");
      await drawIntent(view, sub);
    } else if (top === "risky") {
      markTab("risky");
      await drawRisky(view);
    } else if (top === "devices") {
      markTab("devices");
      await drawMyDevices(view);
    } else if (top === "console" && state.me.role === "admin") {
      markTab("console");
      await drawConsole(view, sub || "activity", arg);
    } else {
      markTab("timeline");
      view.append(el("h1", null, "Team timeline"));
      await drawTimeline(view, "/api/v1/ui/timeline", {});
    }
  } catch (e) {
    if (String(e && e.message) !== "signed out") banner("Could not load this page: " + e.message);
  }
}

// ---------------------------------------------------------------------------
// Timeline (team UI, console "All activity" and user detail share it)
// ---------------------------------------------------------------------------

function dayStartMicros(value) {
  return Math.max(Date.parse(value + "T00:00:00") * 1000, 1577836800000000);
}

function dayEndMicros(value) {
  const end = (Date.parse(value + "T00:00:00") + 86400000 - 1) * 1000;
  return Math.min(end, (Date.now() + 23 * 3600 * 1000) * 1000);
}

async function loadFilters() {
  if (!state.filters) {
    const r = await api("/api/v1/ui/filters");
    state.filters = r.ok ? r.body : { users: [], repos: [] };
  }
  return state.filters;
}

function optionList(items, labelOf, selected, emptyLabel) {
  return [el("option", { value: "" }, emptyLabel)].concat(
    items.map((x) => el("option", { value: x.id, selected: String(x.id) === String(selected) }, labelOf(x))),
  );
}

// fixed: filters that are part of the view (user detail fixes `user`).
async function drawTimeline(container, endpoint, fixed) {
  const f = await loadFilters();
  const userSel = el("select", { name: "user", id: "f-user" },
    optionList(f.users, (u) => u.label, fixed.user, "All visible users"));
  const repoSel = el("select", { name: "repo", id: "f-repo" },
    optionList(f.repos, (r) => r.name, null, "All repositories"));
  const from = el("input", { type: "date", name: "from", id: "f-from" });
  const to = el("input", { type: "date", name: "to", id: "f-to" });
  const form = el("form", { class: "filters", id: "timeline-filters" },
    fixed.user ? null : el("label", null, "User", userSel),
    el("label", null, "Repository", repoSel),
    el("label", null, "From", from),
    el("label", null, "To", to),
    el("button", { type: "submit", class: "primary", id: "f-apply" }, "Apply"),
    el("button", { type: "button", id: "f-clear", on: { click: () => { form.reset(); load(true); } } }, "Clear"));
  const tbody = el("tbody", { id: "timeline-rows" });
  const table = el("table", { class: "timeline" },
    el("thead", null, el("tr", null,
      el("th", null, "Time"), el("th", null, "User"), el("th", null, "Repository"),
      el("th", null, "Kind"), el("th", null, "What"), el("th", null, "Agent"),
      el("th", { class: "num" }, "Files"), el("th", null, "Marker"))),
    tbody);
  const more = el("button", { type: "button", class: "more", id: "load-more", hidden: true }, "Load more");
  const empty = el("p", { class: "muted", id: "timeline-empty", hidden: true }, "No events match.");
  container.append(form, table, empty, more);

  let cursor = null;
  async function load(reset) {
    const p = new URLSearchParams();
    const user = fixed.user || userSel.value;
    if (user) p.set("user", user);
    if (repoSel.value) p.set("repo", repoSel.value);
    if (from.value) p.set("from", String(dayStartMicros(from.value)));
    if (to.value) p.set("to", String(dayEndMicros(to.value)));
    if (!reset && cursor) p.set("cursor", cursor);
    const r = await api(endpoint + "?" + p.toString());
    if (!r.ok) {
      banner(explain(r));
      return;
    }
    if (reset) tbody.replaceChildren();
    for (const row of r.body.rows) tbody.append(timelineRow(row));
    cursor = r.body.next_cursor;
    more.hidden = !cursor;
    empty.hidden = tbody.children.length > 0;
  }
  form.addEventListener("submit", (e) => {
    e.preventDefault();
    load(true);
  });
  more.addEventListener("click", () => load(false));
  await load(true);
}

function intentLink(id, text) {
  return el("button", { type: "button", class: "link", data: { intent: id }, on: { click: () => go("intent/" + id) } }, text);
}

function timelineRow(row) {
  const d = row.data || {};
  if (row.kind === "gap") {
    const n = row.gap ? row.gap.count : "?";
    return el("tr", { class: "gap", data: { kind: "gap" } },
      el("td", null, fmtTime(row.occurred_at)),
      el("td", { colspan: 7 },
        n + " events from " + row.device.name + " in " + row.repo.name +
        " were not synced (since " + fmtTime(row.gap ? row.gap.since : row.occurred_at) + ")"));
  }
  let kind = row.timeline_kind || row.kind;
  let what = "";
  let files = row.listed;
  let marker = null;
  if (row.kind === "intent") {
    const title = d.prompt_withheld ? "prompt withheld" : (d.title || "(untitled)");
    what = intentLink(row.id, title);
    files = row.rollup ? row.rollup.files : null;
  } else if (row.kind === "restore") {
    what = d.op + " · " + d.state + (d.scope ? " · " + d.scope : "");
    marker = el("span", { class: "badge " + d.op }, d.op);
    if (d.intent_id) what = [what, " · ", intentLink(d.intent_id, "intent")];
  } else if (row.kind === "snapshot") {
    kind = "checkpoint";
    what = d.label_withheld ? "label withheld" : (d.label || d.snapshot_kind);
    files = d.file_count;
  } else if (row.kind === "burst") {
    what = "unattributed edits" + (d.close_reason ? " · " + d.close_reason : "");
    files = d.file_change_count;
  }
  return el("tr", { class: "row", data: { kind: row.kind, id: row.id } },
    el("td", null, fmtTime(row.occurred_at)),
    el("td", null, row.user.label),
    el("td", null, row.repo.name),
    el("td", null, kind),
    el("td", null, what),
    el("td", null, d.agent || ""),
    el("td", { class: "num" }, files === null || files === undefined ? "" : String(files)),
    el("td", null, marker));
}

// ---------------------------------------------------------------------------
// Intent detail
// ---------------------------------------------------------------------------

function facts(pairs) {
  return el("dl", { class: "facts" }, pairs.flatMap(([k, v]) => [el("dt", null, k), el("dd", null, v)]));
}

async function drawIntent(view, id) {
  const r = await api("/api/v1/ui/intents/" + encodeURIComponent(id));
  view.append(el("p", null, el("button", { type: "button", class: "link", on: { click: () => go("timeline") } }, "← Timeline")));
  if (r.status === 404) {
    view.append(el("h1", null, "Intent not found"), el("p", { class: "muted" }, "It does not exist, or you cannot see it."));
    return;
  }
  if (!r.ok) {
    banner(explain(r));
    return;
  }
  const it = r.body.intent;
  const d = it.data;
  view.append(el("h1", { id: "intent-title" }, d.prompt_withheld ? "Prompt withheld" : (d.title || "(untitled)")));
  if (!d.prompt_withheld && d.body) {
    view.append(el("pre", { class: "prompt", id: "intent-body" }, d.body + (d.body_truncated ? "\n…[truncated]" : "")));
  }
  view.append(facts([
    ["User", it.user.label], ["Repository", it.repo.name], ["Device", it.device.name],
    ["Status", d.status], ["Outcome", d.outcome || "—"], ["Agent", d.agent || "—"],
    ["Model", d.model || "—"], ["Adapter", d.adapter || "—"], ["Source", d.source],
    ["Confidence", String(d.confidence)], ["Started", fmtTime(d.started_at)], ["Ended", fmtTime(d.ended_at)],
  ]));

  const ns = r.body.not_shown || {};
  view.append(el("h2", null, "Bursts (" + r.body.bursts.length + ")"));
  if (r.body.bursts.length === 0) view.append(el("p", { class: "muted" }, "No bursts."));
  else view.append(el("table", { id: "intent-bursts" },
    el("thead", null, el("tr", null, el("th", null, "Closed"), el("th", null, "Attribution"),
      el("th", { class: "num" }, "Changes"), el("th", null, "Files"))),
    el("tbody", null, r.body.bursts.map((b) => el("tr", null,
      el("td", null, fmtTime(b.data.closed_at || b.data.opened_at)),
      el("td", null, b.data.attribution + " (" + b.data.attribution_confidence + ")"),
      el("td", { class: "num" }, String(b.data.file_change_count)),
      el("td", null, el("ul", { class: "paths" }, b.data.files.map((f) => el("li", null, f.change_kind + "  " + f.path))),
        b.data.files_truncated ? el("span", { class: "muted" }, "list truncated") : null))))));
  append(view, [notShown(ns.bursts, "bursts", "bursts-not-shown")]);

  view.append(el("h2", null, "Snapshots (" + r.body.snapshots.length + ")"));
  if (r.body.snapshots.length === 0) view.append(el("p", { class: "muted" }, "No snapshots."));
  else view.append(el("table", { id: "intent-snapshots" },
    el("thead", null, el("tr", null, el("th", null, "Created"), el("th", null, "Kind"), el("th", null, "Fidelity"),
      el("th", { class: "num" }, "Files"), el("th", null, "Label"))),
    el("tbody", null, r.body.snapshots.map((s) => el("tr", null,
      el("td", null, fmtTime(s.data.created_at)), el("td", null, s.data.snapshot_kind),
      el("td", null, s.data.fidelity), el("td", { class: "num" }, String(s.data.file_count)),
      el("td", null, s.data.label_withheld ? "label withheld" : (s.data.label || "")))))));
  append(view, [notShown(ns.snapshots, "snapshots", "snapshots-not-shown")]);

  view.append(el("h2", null, "Restores (" + r.body.restores.length + ")"));
  if (r.body.restores.length === 0) view.append(el("p", { class: "muted" }, "No restore, undo or redo is linked to this intent."));
  for (const x of r.body.restores) view.append(restoreCard(x));
  append(view, [notShown(ns.restores, "restores", "restores-not-shown")]);
}

function restoreCard(x) {
  const d = x.data;
  let blastNote;
  if (d.blast_unavailable) blastNote = "Blast radius could not be computed on the laptop.";
  else if (d.blast_computed_at) blastNote = "Blast radius computed " + fmtTime(d.blast_computed_at) + (d.blast_truncated ? " (truncated)" : "");
  else blastNote = "Blast radius not computed.";
  return el("div", { class: "card restore", data: { id: x.id } },
    el("h3", null, el("span", { class: "badge " + d.op }, d.op), " ", d.state, " · ", d.scope),
    facts([["Started", fmtTime(d.started_at)], ["Finished", fmtTime(d.finished_at)],
      ["Operations", d.ops_applied + " of " + d.ops_total], ["Requested by", d.requested_by]]),
    el("h3", null, "Paths (" + d.paths.length + (d.paths_truncated ? ", truncated" : "") + ")"),
    el("ul", { class: "paths" }, d.paths.map((p) => el("li", null, p))),
    el("p", { class: "muted blast-computed" }, blastNote),
    d.blast_radius.length === 0 ? null : el("table", { class: "blast" },
      el("thead", null, el("tr", null, el("th", null, "Likely affected file"), el("th", null, "Basis"), el("th", null, "Risk"))),
      el("tbody", null, d.blast_radius.map((b) => el("tr", null, el("td", null, b.path), el("td", null, b.basis), el("td", null, b.risk))))));
}

// ---------------------------------------------------------------------------
// Risky files
// ---------------------------------------------------------------------------

const FACTORS = [
  ["churn_commits", "Churn commits"], ["dependents", "Dependents"], ["cochange_fanout", "Co-change fan-out"],
  ["engram_bursts", "Engram bursts"], ["fix_commits", "Fix commits"], ["rank", "Rank"], ["score", "Score"],
];

async function drawRisky(view) {
  view.append(el("h1", null, "Risky files across repositories"));
  const cards = el("div", { id: "risky-cards" });
  const more = el("button", { type: "button", class: "more", id: "risky-more", hidden: true }, "Load more");
  let cursor = null;
  async function load() {
    const r = await api("/api/v1/ui/risky-files" + (cursor ? "?cursor=" + encodeURIComponent(cursor) : ""));
    if (!r.ok) {
      banner(explain(r));
      return false;
    }
    for (const repo of r.body.repos) cards.append(riskyCard(repo));
    cursor = r.body.next_cursor;
    more.hidden = !cursor;
    return true;
  }
  if (!(await load())) return;
  if (cards.children.length === 0) {
    view.append(el("p", { class: "muted" }, "No visible repository has pushed a view summary yet."));
    return;
  }
  more.addEventListener("click", () => load());
  view.append(cards, more);
}

function riskyCard(repo) {
  const d = repo.data;
  let descending = true;
  const tbody = el("tbody");
  const rankHead = el("button", { type: "button", class: "link sort-rank" }, "Rank ▼");
  function draw() {
    const rows = d.rows.slice().sort((a, b) => {
      if (a.rank === null && b.rank === null) return 0;
      if (a.rank === null) return 1;
      if (b.rank === null) return -1;
      return descending ? b.rank - a.rank : a.rank - b.rank;
    });
    tbody.replaceChildren(...rows.map((row) => el("tr", null, el("td", null, row.path),
      FACTORS.map(([k]) => el("td", { class: "num" }, measured(k === "rank" && row.rank !== null ? Number(row.rank).toFixed(2) : row[k]))))));
    rankHead.textContent = descending ? "Rank ▼" : "Rank ▲";
  }
  rankHead.addEventListener("click", () => {
    descending = !descending;
    draw();
  });
  draw();
  return el("div", { class: "card risky", data: { repo: repo.repo.id } },
    el("h2", null, repo.repo.name),
    el("p", { class: "muted" }, "Pushed by " + repo.user.label + " · computed " + fmtTime(repo.computed_at) +
      " · window " + d.window_days + " days" + (d.history_measured ? "" : " · history not measured") +
      (d.rows_truncated ? " · top rows only" : "")),
    el("table", null,
      el("thead", null, el("tr", null, el("th", null, "Path"),
        FACTORS.map(([k, label]) => el("th", { class: "num" }, k === "rank" ? rankHead : label)))),
      tbody));
}

// ---------------------------------------------------------------------------
// My devices
// ---------------------------------------------------------------------------

function devicesTable(devices, revokePath, redraw, id) {
  return el("table", { id },
    el("thead", null, el("tr", null, el("th", null, "Name"), el("th", null, "Approved"), el("th", null, "Last used"),
      el("th", null, "Last IP"), el("th", null, "Client"), el("th", null, "Status"), el("th", null, ""))),
    el("tbody", null, devices.map((d) => el("tr", { data: { device: d.id } },
      el("td", null, d.name), el("td", null, fmtTime(d.created_at)), el("td", null, fmtTime(d.last_used_at)),
      el("td", null, d.last_ip || "—"), el("td", null, d.client_version || "—"),
      el("td", null, d.revoked_at ? el("span", { class: "badge revoked" }, "revoked " + fmtTime(d.revoked_at)) : "active"),
      el("td", null, d.revoked_at ? null : el("button", {
        type: "button", class: "danger", data: { action: "revoke" },
        on: { click: () => act("Revoke the device \u201c" + d.name + "\u201d? It stops syncing until it signs in again.",
          revokePath(d.id), undefined, redraw) },
      }, "Revoke"))))));
}

async function drawMyDevices(view) {
  view.append(el("h1", null, "My devices"));
  const r = await api("/api/v1/ui/my/devices");
  if (!r.ok) {
    banner(explain(r));
    return;
  }
  if (r.body.devices.length === 0) {
    view.append(el("p", { class: "muted" }, "No device is signed in. Run engram login on a laptop to add one."));
    return;
  }
  const redraw = async () => {
    view.replaceChildren();
    await drawMyDevices(view);
  };
  view.append(devicesTable(r.body.devices, (id) => "/api/v1/ui/my/devices/" + id + "/revoke", redraw, "my-devices"));
  append(view, [cutNote(r.body.truncated, "devices-truncated", "Only the newest " + r.body.devices.length + " devices are listed.")]);
}

// ---------------------------------------------------------------------------
// Console (admins only)
// ---------------------------------------------------------------------------

const CONSOLE_TABS = [
  ["activity", "All activity"], ["users", "Users"], ["teams", "Teams"], ["repos", "Repositories"], ["audit", "Audit log"],
];

async function consoleUsers(force) {
  if (!state.consoleUsers || force) {
    const r = await api("/api/v1/console/users");
    state.consoleUsers = r.ok ? r.body.users : [];
    state.consoleUsersCut = Boolean(r.ok && r.body.truncated);
  }
  return state.consoleUsers;
}

async function drawConsole(view, sub, arg) {
  view.append(el("h1", null, "Management console"));
  view.append(el("nav", { class: "subnav", id: "console-tabs" }, CONSOLE_TABS.map(([id, label]) =>
    el("button", { type: "button", id: "console-" + id, "aria-current": (sub === id || (sub === "user" && id === "users")) ? "page" : null,
      on: { click: () => go("console/" + id) } }, label))));
  const body = el("div", { id: "console-body" });
  view.append(body);
  const redraw = async () => {
    body.replaceChildren();
    await drawConsoleBody(body, sub, arg);
  };
  await drawConsoleBody(body, sub, arg, redraw);
}

async function drawConsoleBody(body, sub, arg, redrawIn) {
  const redraw = redrawIn || (async () => {
    body.replaceChildren();
    await drawConsoleBody(body, sub, arg);
  });
  if (sub === "users") return drawUsers(body, redraw);
  if (sub === "user" && arg) return drawUser(body, arg, redraw);
  if (sub === "teams") return drawTeams(body, redraw);
  if (sub === "repos") return drawRepos(body, redraw);
  if (sub === "audit") return drawAudit(body);
  body.append(el("h2", null, "All activity"));
  return drawTimeline(body, "/api/v1/console/activity", {});
}

async function drawUsers(body, redraw) {
  const users = await consoleUsers(true);
  body.append(el("h2", null, "Users (" + users.length + ")"));
  append(body, [cutNote(state.consoleUsersCut, "users-truncated", "Only the oldest " + users.length + " users are listed.")]);
  const after = async () => {
    state.filters = null;
    await redraw();
  };
  body.append(el("table", { id: "users" },
    el("thead", null, el("tr", null, el("th", null, "User"), el("th", null, "Provider"), el("th", null, "Email"),
      el("th", null, "Role"), el("th", null, "Status"), el("th", null, "Teams"), el("th", null, "Last login"),
      el("th", { class: "num" }, "Devices"), el("th", null, "Actions"))),
    el("tbody", null, users.map((u) => {
      const roleSel = el("select", { data: { role: u.id } }, ["admin", "member", "viewer"].map((r) =>
        el("option", { value: r, selected: r === u.role }, r)));
      const base = "/api/v1/console/users/" + u.id;
      return el("tr", { data: { user: u.id } },
        el("td", null, u.label), el("td", null, u.provider), el("td", null, u.email || "—"),
        el("td", null, roleSel),
        el("td", null, el("span", { class: "badge " + u.status }, u.status)),
        el("td", null, u.teams.join(", ") || "—"),
        el("td", null, fmtTime(u.last_login_at)),
        el("td", { class: "num" }, String(u.device_count)),
        el("td", { class: "inline" },
          u.status === "pending" ? el("button", { type: "button", class: "primary", data: { action: "approve" },
            on: { click: () => act("Approve " + u.label + " as " + u.role + "?", base + "/approve", undefined, after) } }, "Approve") : null,
          el("button", { type: "button", data: { action: "role" },
            on: { click: () => act("Change the role of " + u.label + " from " + u.role + " to " + roleSel.value + "?",
              base + "/role", { role: roleSel.value }, after) } }, "Change role"),
          u.status === "disabled"
            ? el("button", { type: "button", data: { action: "enable" },
              on: { click: () => act("Enable " + u.label + "? Their devices sync again.", base + "/enable", undefined, after) } }, "Enable")
            : el("button", { type: "button", class: "danger", data: { action: "disable" },
              on: { click: () => act("Disable " + u.label + "? They are signed out and their devices stop syncing.", base + "/disable", undefined, after) } }, "Disable"),
          el("button", { type: "button", data: { action: "details" }, on: { click: () => go("console/user/" + u.id) } }, "Details")));
    }))));
}

async function drawUser(body, id, redraw) {
  const r = await api("/api/v1/console/users/" + encodeURIComponent(id));
  if (!r.ok) {
    banner(explain(r));
    return;
  }
  const u = r.body;
  body.append(el("h2", { id: "user-title" }, u.label),
    facts([["Provider", u.provider], ["Login", u.login || "—"], ["Email", u.email || "—"], ["Role", u.role],
      ["Status", u.status], ["Teams", u.teams.join(", ") || "—"], ["Last login", fmtTime(u.last_login_at)],
      ["Last push", fmtTime(u.last_push_at)], ["Created", fmtTime(u.created_at)]]),
    el("h3", null, "Devices"));
  if (u.devices.length === 0) body.append(el("p", { class: "muted" }, "No devices."));
  else body.append(devicesTable(u.devices, (d) => "/api/v1/console/devices/" + d + "/revoke", redraw, "user-devices"));
  append(body, [cutNote(u.devices_truncated, "user-devices-truncated", "Only the newest " + u.devices.length + " devices are listed.")]);
  body.append(el("h3", null, "Activity"));
  await drawTimeline(body, "/api/v1/console/activity", { user: u.id });
}

async function drawTeams(body, redraw) {
  const [teams, users] = await Promise.all([api("/api/v1/console/teams"), consoleUsers(true)]);
  if (!teams.ok) {
    banner(explain(teams));
    return;
  }
  const after = async () => {
    state.filters = null;
    await redraw();
  };
  const name = el("input", { id: "team-name", maxlength: 64, placeholder: "Team name" });
  const create = el("form", { class: "inline", id: "team-create" }, el("label", null, "New team", name),
    el("button", { type: "submit", class: "primary" }, "Create"));
  create.addEventListener("submit", (e) => {
    e.preventDefault();
    act("Create the team \u201c" + name.value + "\u201d?", "/api/v1/console/teams", { name: name.value }, after);
  });
  body.append(el("h2", null, "Teams"), create);
  append(body, [cutNote(teams.body.truncated, "teams-truncated", "Some teams or members are not listed: the list reached the server's limit.")]);
  for (const t of teams.body.teams) {
    const base = "/api/v1/console/teams/" + t.id;
    const rename = el("input", { value: t.name, maxlength: 64, data: { rename: t.id } });
    const memberIds = new Set(t.members.map((m) => m.id));
    const addSel = el("select", { data: { add: t.id } }, optionList(users.filter((u) => !memberIds.has(u.id)), (u) => u.label, null, "Choose a user"));
    body.append(el("div", { class: "card team", data: { team: t.id, name: t.name } },
      el("h3", null, t.name),
      el("p", { class: "inline" }, rename,
        el("button", { type: "button", data: { action: "rename" },
          on: { click: () => act("Rename \u201c" + t.name + "\u201d to \u201c" + rename.value + "\u201d?", base + "/rename", { name: rename.value }, after) } }, "Rename"),
        el("button", { type: "button", class: "danger", data: { action: "delete" },
          on: { click: () => act("Delete the team \u201c" + t.name + "\u201d? Its members stop seeing each other's activity through it.", base + "/delete", undefined, after) } }, "Delete")),
      t.members.length === 0 ? el("p", { class: "muted" }, "No members.") :
        el("ul", null, t.members.map((m) => el("li", { data: { member: m.id } }, m.label, " ",
          el("button", { type: "button", class: "danger", data: { action: "remove" },
            on: { click: () => act("Remove " + m.label + " from \u201c" + t.name + "\u201d?", base + "/members/" + m.id + "/remove", undefined, after) } }, "Remove")))),
      el("p", { class: "inline" }, addSel,
        el("button", { type: "button", data: { action: "add" },
          on: { click: () => {
            if (!addSel.value) return;
            const label = addSel.options[addSel.selectedIndex].textContent;
            act("Add " + label + " to \u201c" + t.name + "\u201d?", base + "/members", { user_id: Number(addSel.value) }, after);
          } } }, "Add member"))));
  }
}

async function drawRepos(body, redraw) {
  const r = await api("/api/v1/console/repos");
  if (!r.ok) {
    banner(explain(r));
    return;
  }
  append(body, [el("h2", null, "Repositories (" + r.body.repos.length + ")"),
    el("p", { class: "muted" }, "A repository is registered on its first push. A disabled repository's pushes are refused."),
    cutNote(r.body.truncated, "repos-truncated", "Only the first " + r.body.repos.length + " repositories by name are listed."),
    el("table", { id: "repos" },
      el("thead", null, el("tr", null, el("th", null, "Name"), el("th", null, "Key"), el("th", null, "First push"),
        el("th", null, "Last push"), el("th", { class: "num" }, "Pushers"), el("th", null, "Status"), el("th", null, ""))),
      el("tbody", null, r.body.repos.map((x) => {
        const base = "/api/v1/console/repos/" + x.id;
        return el("tr", { data: { repo: x.id } },
          el("td", null, x.name), el("td", null, el("code", null, x.short_key)), el("td", null, fmtTime(x.first_push_at)),
          el("td", null, fmtTime(x.last_push_at)), el("td", { class: "num" }, String(x.pushers)),
          el("td", null, el("span", { class: "badge " + x.status }, x.status)),
          el("td", null, x.status === "enabled"
            ? el("button", { type: "button", class: "danger", data: { action: "disable" },
              on: { click: () => act("Disable " + x.name + "? Pushes for it are refused until it is enabled.", base + "/disable", undefined, redraw) } }, "Disable")
            : el("button", { type: "button", data: { action: "enable" },
              on: { click: () => act("Enable " + x.name + "?", base + "/enable", undefined, redraw) } }, "Enable")));
      })))]);
}

async function drawAudit(body) {
  const users = await consoleUsers(false);
  const actor = el("select", { id: "a-actor" }, optionList(users, (u) => u.label, null, "Any actor"));
  const action = el("select", { id: "a-action" }, [el("option", { value: "" }, "Any action")].concat(
    AUDIT_ACTIONS.map((a) => el("option", { value: a }, a))));
  const from = el("input", { type: "date", id: "a-from" });
  const to = el("input", { type: "date", id: "a-to" });
  const form = el("form", { class: "filters", id: "audit-filters" },
    el("label", null, "Actor", actor), el("label", null, "Action", action),
    el("label", null, "From", from), el("label", null, "To", to),
    el("button", { type: "submit", class: "primary" }, "Apply"));
  const tbody = el("tbody", { id: "audit-rows" });
  const more = el("button", { type: "button", class: "more", id: "audit-more", hidden: true }, "Load more");
  body.append(el("h2", null, "Audit log"), form, el("table", { id: "audit" },
    el("thead", null, el("tr", null, el("th", null, "Time"), el("th", null, "Actor"), el("th", null, "Action"),
      el("th", null, "Target"), el("th", null, "IP"), el("th", null, "Detail"))), tbody), more);
  let cursor = null;
  async function load(reset) {
    const p = new URLSearchParams();
    if (actor.value) p.set("actor", actor.value);
    if (action.value) p.set("action", action.value);
    if (from.value) p.set("from", String(dayStartMicros(from.value)));
    if (to.value) p.set("to", String(dayEndMicros(to.value)));
    if (!reset && cursor) p.set("cursor", cursor);
    const r = await api("/api/v1/console/audit?" + p.toString());
    if (!r.ok) {
      banner(explain(r));
      return;
    }
    if (reset) tbody.replaceChildren();
    for (const a of r.body.rows) {
      tbody.append(el("tr", { data: { action: a.action } },
        el("td", null, fmtTime(a.at)),
        el("td", null, a.actor ? (a.actor.label || "user " + a.actor.id) : "—"),
        el("td", null, a.action),
        el("td", null, a.target_type ? a.target_type + (a.target_id ? " " + a.target_id : "") : "—"),
        el("td", null, a.ip || "—"),
        el("td", null, el("code", null, JSON.stringify(a.detail)))));
    }
    cursor = r.body.next_cursor;
    more.hidden = !cursor;
  }
  form.addEventListener("submit", (e) => {
    e.preventDefault();
    load(true);
  });
  more.addEventListener("click", () => load(false));
  await load(true);
}

// ---------------------------------------------------------------------------
// Start
// ---------------------------------------------------------------------------

async function signOut() {
  try {
    await post("/auth/logout");
  } finally {
    window.location.assign("/login?error=signed_out");
  }
}

document.addEventListener("DOMContentLoaded", async () => {
  const r = await api("/api/v1/ui/me");
  if (!r.ok) {
    banner("Could not load your account (HTTP " + r.status + ").");
    return;
  }
  state.me = r.body;
  if (state.me.status === "pending") {
    window.location.assign("/pending");
    return;
  }
  const who = state.me.user.login || state.me.user.display_name || state.me.user.email || ("user " + state.me.user.id);
  $("whoami").textContent = who + " · " + state.me.role + (state.me.teams.length ? " · " + state.me.teams.join(", ") : "");
  $("signout").addEventListener("click", signOut);
  drawTabs();
  window.addEventListener("hashchange", route);
  await route();
});
