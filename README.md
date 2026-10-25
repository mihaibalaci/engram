# Engram

Intent-centric time machine for AI-heavy development.

When an agent session touches 40 files across three concerns, `git log` becomes a wall of
machine-authored commits with no recoverable intent. Two things get lost: which change
introduced a feature, and how to get back to just before the session that broke something.

Engram captures the second one first. A local daemon watches the working tree, groups
agent writes into *intents* rather than commits, and snapshots each settled edit burst as
a real git commit under a private ref namespace. Restore rewrites the working tree and
never touches HEAD, your branch, or the index.

```
engram list                      # find the session by its prompt, not by a sha
engram diff <id>                 # see what it did, with the actual lines
engram restore --before <id>     # put it back
engram undo                      # and that was reversible too
engram redo                      # changed your mind again
```

## Status

**Working, unpolished.** Implementation steps 1 through 6 of the
[build order](docs/DESIGN-PHASE1.md#17-build-order) are done, plus the gap-closure, blast-radius
and codemap-views work that followed them. 808 tests (808 passed, 5 ignored), including acceptance tests that drive the
real binaries against real git repositories; clippy clean at `-D warnings`. Step 7 — *use it for
a week before building any UI* — is **not** done, and it is the step the whole phase exists to
reach.

You can point it at a repository today:

```sh
cargo build --release
engram init                          # start watching this repo
engram list                          # what has been recorded
engram restore --before <intent>     # undo a session
engram undo                          # and undo that

engram blast-radius <intent>         # what a scoped restore would strand
engram adapters                      # pull in Claude Code / Cursor sessions
engram gc --dry-run                  # what retention would drop, and why
engram pin <snapshot>                # keep one regardless
engram notices                       # restores no agent has been told about yet
engram snapshots                     # every capture, newest first
engram checkpoint -m "before the risky bit"
engram policy explain <path>         # which rule decided, at which level
engram doctor                        # what is degraded, and why
```

Structure and triage, from the same data and no new data source:

```sh
engram architecture map              # the import graph, grouped into communities
engram architecture map --scope communities   # the communities and the edges between them
engram architecture coupling         # files that change together (correlation, not dependency)
engram architecture deps             # declared dependencies, verbatim from the manifests
engram architecture symbols --file crates/engram-cli/src/client.rs   # one file's declarations, and who names them

engram health --hotspots             # churn × dependents × co-change fan-out, plus a composite
engram health --hotspots --lens churn --window 30
engram health --ownership            # the author distribution per file, and the bus factor
engram health --dead-code            # candidates in confidence tiers, with the reason for each
engram health --trend                # churn and fix history bucketed from git

engram graph --level file            # one level of the graph: repo, module, file or symbol
engram graph --level symbol --focus file:crates/engramd/src/http.rs
```

`--format dot` and `--format mermaid` work on `architecture map`, `architecture coupling`,
`health --hotspots` and `graph`. The other forms carry the flag and refuse those two values with
a reason rather than printing a graph of something that is not one.

Four things about those forms that the output will not tell you:

- **`named by` excludes importers inside the request's own file scope (H1).** The scope is every
  scanned file matching `--file`, or every scanned file when `--file` is absent. So
  `architecture symbols --symbol Client` prints "no import statement in this tree" for a struct
  two files import, and says `Complete`. For one file's importers, pass that file itself to `--file`.
- **On `architecture map`, the graph formats draw the file scope only.** With
  `--scope communities`, `--format dot` prints an empty `digraph` (M5).
- **`health --hotspots --format dot|mermaid` prints one node per row and no edges.** `--lens` has
  no effect on those two formats (N2).
- **Three flags are accepted and ignored on some forms (M4):** `--window` on `health --dead-code`,
  `--limit` on `health --trend` (always twelve rows), and `--depth` everywhere except
  `graph --level file` with a `file:` or `sym:` focus.

The [user guide](docs/USER-GUIDE.md) shows each command with its real output.

`restore --before <intent>` and `restore <intent>` are both scoped to the paths that intent
touched; the first goes back to before the session, the second to the session's last burst (or,
once `gc` has dropped that burst's snapshot, silently to before the session; see Known gaps).
`restore <snapshot>` is whole-worktree and will delete files created after that snapshot.
[USER-GUIDE §5](docs/USER-GUIDE.md#5-restore) has a decision diagram and real dry-runs of all three.
Every id argument must be the full 26-character id: the 8-character short ids that `list` and
`snapshots` print are rejected as malformed.

`undo` and `redo` are scoped to the paths the restore touched, not the whole worktree. That
distinction matters: the pre-image was captured immediately before the restore, so a
whole-tree reversal would delete anything you created afterwards.

Add it to an agent as an MCP server with `engram mcp` (protocol revision 2026-07-28) and the
agent can declare intents, which is what makes the timeline readable and gives each session a
restore point.

There is a web UI, served by the daemon on loopback:

```sh
engram ui        # prints or opens the URL, token included
```

It leads with a timeline of intents, not a graph — see the strategic bet below. It binds
`127.0.0.1` with no option to bind anything else, so remote access is an SSH tunnel; the API is a
remote file-deletion primitive, and `0.0.0.0` was never going to be a flag.

Three read-only views sit behind nav tabs beside the timeline, and they are the same answers the
commands above print:

| View | What it shows | What it is not |
|---|---|---|
| **Architecture** | The import graph as a map with community grouping, co-change pairs, declared dependencies, and the symbol index | Not a call graph. Engram parses import statements and never sees a call site, so there is no symbol-to-symbol edge anywhere |
| **Code Health** | Hotspots with every input of the composite as its own column, ownership distributions, dead-code candidates in tiers, a weekly trend, and the blast radius of a chosen path | Not a verdict. Five dimensions are measured, five are named as not measured with the reason, and a dimension with no measurement is never counted as zero, except on a repository with no usable history, where trend prints zero-commit weeks and the uniform-dimension note calls unmeasured dimensions measured (M1, M2) |
| **Knowledge Graph** | Repository, directory, file and symbol levels on a Canvas 2D camera with continuous zoom, directory clusters whose counts come from the server, and a keyboard-navigable DOM mirror beside the canvas | Not a layout engine and not a 3D city. The grid is deterministic, so the same repository draws the same picture twice |

The three views fetch when their tab is activated and when their own Refresh button is pressed.
The three views never poll, because each one reads a snapshot tree, walks git history or parses
manifests inside the request. The timeline under them still refreshes every 5 s, including while a
view is showing. The UI remains hand-written HTML, CSS and ES2020 with no npm, no bundler and
no build step; `crates/engramd/ui/` holds five checked-in assets served from a compile-time
allow-list, token-gated exactly as the page is.

**What is still not a code map.** No call graph, no call-site analysis, no type resolution, no
C4 views and no test impact ([DESIGN.md §4.3](DESIGN.md#43-structural-blast-radius--three-tiers)).
Blast radius is still one question — what a path-scoped restore strands — answered in three
tiers: burst co-change, resolved import edges and symbol-level narrowing.

## Using it

| Document | Contents |
|---|---|
| [`docs/USER-GUIDE.md`](docs/USER-GUIDE.md) | One section per capability, from attach to doctor, each with commands and their real output |
| [`docs/USE-CASES.md`](docs/USE-CASES.md) | Five scenarios: the need, the commands in order, what to read in the output, what to watch out for |
| [`docs/CASE-STUDIES.md`](docs/CASE-STUDIES.md) | Defects found while building Engram: what happened, the mechanism, the fix and what is guaranteed now |

## Design

| Document | Contents |
|---|---|
| [`DESIGN.md`](DESIGN.md) | Problem, prior art, strategic bet, phasing |
| [`docs/DESIGN-PHASE1.md`](docs/DESIGN-PHASE1.md) | Phase 1 engineering design: architecture, snapshot/restore algorithms, capture policy, MCP, recorded decisions |
| [`docs/diagrams/`](docs/diagrams) | Mermaid sources for the diagrams embedded in these documents, including [`codemap-views.mmd`](docs/diagrams/codemap-views.mmd) — where each view's numbers come from — and [`restore-decision.mmd`](docs/diagrams/restore-decision.mmd) — which restore to run. Each diagram's section names the code it was drawn from; [`docs/diagrams/README.md`](docs/diagrams/README.md) lists them all |
| [`schema/0001_init.sql`](schema/0001_init.sql) | The data model, with the measurements that justify its shape |
| [`schema/0002_notices.sql`](schema/0002_notices.sql) | `agent_notice` — telling an agent the tree moved under it |
| [`schema/0003_imports.sql`](schema/0003_imports.sql) | `file_import`, `file_import_scan` — import edges |
| [`schema/0004_import_symbols.sql`](schema/0004_import_symbols.sql) | `file_import.symbols` — what an import brings in |
| [`schema/0005_scan_version.sql`](schema/0005_scan_version.sql) | `file_import_scan.scanner`, `file_import_scan.derived_seq` — the memo knows which scanner derived it, and which pass |
| [`schema/smoke_0001.sql`](schema/smoke_0001.sql) | Executable documentation of the write order |

Schema version 5, five migrations.

The strategic bet, stated plainly because it drives every other decision: **the painkiller
is restore, not visualisation.** CodeSee built the beautiful map, raised ~$10M, and shut
down in 2024. Phase 1 was therefore specified to ship no UI at all — if `restore` isn't
compelling from a terminal, no amount of graph is going to save it.

The web UI above was built out of that order, on request, before step 7 ran. That does not retire
the risk the bet names, it defers it: nobody has yet used the CLI for a week. What is honoured is
the part that matters — the homepage is a list of intents and there is no graph on it.

## The safety contract

This tool writes to your working tree, so the contract is the product:

- **Never touches HEAD, branches, the index, the stash, or any ref outside
  `refs/engram/*`.** After a restore, `git status` shows the restored content as
  uncommitted changes. Engram moves files; you decide what git does about it.
- **Every restore is preceded by its own snapshot**, so every restore is undoable. This is
  enforced by a `NOT NULL` in the schema, not by application code that could be refactored
  away.
- **The web UI is loopback-only and token-authenticated.** The API can rewrite files, so it binds
  `127.0.0.1` with no option otherwise, requires a bearer token minted per daemon start, validates
  `Origin` and `Host` against DNS rebinding, and refuses a restore that was not confirmed. To reach
  it from another machine, forward the port over SSH rather than exposing it.
- **An agent cannot restore without a human saying yes.** `engram_restore` over MCP returns a
  confirmation request first, and the approval is single-use, expires in two minutes, and is
  bound to a digest of the exact plan — so an approval for one file cannot be redeemed against
  a plan that rewrites four hundred.
- **Undoing a session leaves your own work alone.** `restore --before <intent>` is scoped to the
  paths that session touched, and says how many other changes it is leaving untouched. Files you
  saved from your editor during the session are excluded outright.
- **A crash cannot leave a torn file.** Every write goes to a temporary file inside `.git`,
  is fsynced, then `rename(2)`d into place, so a reader sees the old content or the new one
  and never half of either. The fault-injection tests kill a real process mid-restore and
  check exactly this.
- **Secrets are default-deny.** Untracked-file capture skips `.env*`, keys, `*.tfstate` and
  friends, and a repo-committed config can only *add* deny rules, never remove a builtin
  one. Every refusal is recorded and surfaced, because letting you believe a restore was
  complete when it wasn't is worse than telling you a file couldn't be captured.

- **An agent is told when you restore behind its back.** A restore invalidates everything a
  running agent believes about the filesystem, and MCP has no way for a server to interrupt
  one. So the news rides along on the agent's next tool call, durably, and repeats until the
  agent calls `engram_ack_notices` — bounded at three repeats, because an agent that ignored the
  warning three times will not read the fourth. A restore the agent itself requested over MCP was
  meant to record no notice, since that caller already had the full result in the same response;
  today it records one anyway (G6, below). Without this, restore fights the agent whose damage it
  was undoing.
- **A scoped restore says what it is leaving behind.** Reverting one session's files can
  strand a file outside the scope that moves with them. The restore plan names those files, and
  states its basis per file: co-change from your own edit history says *changed together*, and
  only a resolved import edge says *depends on*. Where the importer's symbols are known, the
  warning is narrowed to the symbols the restore actually changed — and where they are not, the
  whole-file warning is kept, because being unable to refine must never look like being able to
  clear.
- **Retention never deletes anything undo depends on.** `engram gc` will not drop a restore's
  pre-image, an intent's restore point, a pinned snapshot, or the newest snapshot. Automatic
  sweeping is off unless you set `ENGRAM_GC_INTERVAL_SECS`; deleting history in the
  background is not something an upgrade should start doing on your behalf.

Two known footguns are documented rather than hidden, in
[§8](docs/DESIGN-PHASE1.md#8-retention-and-gc): snapshot commits keep otherwise-dropped
commits reachable, so rewriting history to remove a secret needs `engram forget --purge`
as well; and `git push --mirror` would publish `refs/engram/*`.

## What this does not do

Worth stating, because every major coding agent now ships some form of restore:

- **It does not rewind the conversation.** Claude Code's `/rewind`, Cursor's checkpoints and
  Copilot CLI's `/undo` all roll back chat state alongside files. Engram cannot reach inside
  an agent host, so it tells the agent instead. That is weaker, and it is unreachable from
  outside an agent host rather than merely unbuilt.
- **It does not branch.** The timeline is linear; you can go back, not sideways.
- **It has no call graph.** No call-site analysis, no type resolution, no C4 views, no test
  impact. There is an architecture view now, and its edges are import statements: Engram knows
  which names a file brings in and which it declares, never which it calls. An import is not a
  call, and the views say so where a reader would otherwise assume otherwise.
- **Its analysis carries its own caveats, on screen.** Co-change is correlation from edit
  history, not dependency. Dead code is a list of candidates in confidence tiers with the reason
  for each, never a finding, and nothing in the UI deletes anything. Ownership is raw git
  identity with no mailmap merging, so one person with two email addresses appears twice. Fix
  history is a word match on commit subjects. Churn is counted in commits, never lines.
- **It parses no code beyond import statements.** There is no tree-sitter and no language server
  in the tree. Symbols are names a file declares at its top level, and the edges are the ones
  that resolve to a file actually captured in the snapshot.

What it has that in-agent checkpointers structurally cannot: one timeline across every agent,
work that outlives a single session, coverage of shell commands and untracked files rather
than just tool-mediated writes, and secret scanning before anything reaches an object.

### Known gaps

Stated rather than hidden, because a reader finding these on their own would be right to
distrust the rest:

- **The session adapters have never been run against a live installation.** Claude Code and
  Cursor are implemented and tested against fixtures only; neither has been seen working against
  a real agent session on a real machine.
- **The stat cache does not survive a restart.** `worktree_cache` is declared in the schema and
  never written, so the first capture after a daemon start re-hashes what it touches.
- **A 500-file burst costs about 1.7 s to capture**, over the sub-second budget. The cost is one
  blob plus its tree path per file as loose objects; fixing it means packing, and gitoxide cannot
  yet write a pack index.
- **Not built:** `engram extract`, `engram forget --purge`, `engram search` (the FTS5 schema
  exists), `engram policy show`, `engram gc --repack`.
- **Snapshot commits are parented on HEAD**, so commits you dropped stay reachable through
  `refs/engram/*` until `engram forget --purge` exists. Rewriting history to remove a secret is
  not complete without it.

Found while writing the [user guide](docs/USER-GUIDE.md), each reproduced there with its output:

- **G1. Short ids are printed and refused.** `list`, `snapshots` and `show` print 8-character ids,
  and `show` even suggests `engram restore --before <short id>`, but every command that takes an id
  answers a short one with "malformed id". Use the full id from `engram show` or `--json`.
- **G2. `restore <intent>` can silently become `restore --before <intent>`.** It targets the
  intent's last burst snapshot, falling back to the before-snapshot when there is none. `gc`
  protects the before-snapshot and not the burst snapshots, and `burst.snapshot_id` is
  `ON DELETE SET NULL`, so after a sweep the same command restores to before the session. The plan
  names the target snapshot and nothing else says it changed (`resolve_tree`,
  `crates/engramd/src/engine.rs`).
- **G3. Interactive `gc` without a terminal says "Re-run with --yes".** `gc` has no `--yes`; the
  non-interactive form is `engram --json gc …`.
- **G4. `health --ownership` and `--trend` always say "Engram has observed no burst here"**, even
  where `--hotspots` on the same repository reports when the first burst was seen. Both pass
  `None` for the first-burst time (`crates/engramd/src/views/health.rs:636`, `:748`).

Found while checking the diagrams against the code, each reproduced on the scratch repository of
the user guide:

- **G5. `restore <intent>` on an intent with no recorded paths restores the whole worktree.**
  `effective_filter` falls through to the whole tree when the intent touched nothing and `--before`
  was not given (`crates/engramd/src/engine.rs:1364-1374`). Its plan deletes files created after
  the target snapshot. `restore --before` on the same intent restores nothing.
- **G6. A restore the agent requests over MCP still sends that agent a notice.** The daemon records
  every restore as `requested_by = 'cli'` (`crates/engramd/src/engine.rs:1782`, `:1824`, `:1872`),
  so the `requester != Mcp` check never skips one. After an approved `engram_restore`, the agent's
  next tool call is told "The user restored files in this repository".

Found while fixing the review of those diagrams, by reading the code:
- **G7. No view response carries `Absence::NotDerived`.** The design drops a value built on a
  partial read (`views::ledger::publishable`), but the only production call passes the hotspot
  ledger, which is always complete (`crates/engramd/src/views/health.rs:489-507`). When the read
  budget runs out, `architecture symbols`, `graph --level symbol` and `health --dead-code` publish
  what they read as a lower bound with a budget note, and dead code marks a file it did not read
  `Unclassified`. Not reproduced.

### Known gaps in the views (review of `801bc5f`)

A code review of `801bc5f` returned NEEDS_CHANGES. None of these is fixed. The ids are the
review's and are used across these documents.

- **H1. The symbol index drops importers inside its own scope.** `importers_of` excludes
  `from_path IN targets` (`crates/engram-store/src/imports.rs:457`), and the targets are every file
  in the request's scope (`crates/engramd/src/views/architecture.rs:547`). `--file <directory>`,
  `--symbol` and `--kind` without a one-file `--file` therefore print "named by: no import
  statement in this tree" for names a file in that scope imports, and the answer says `Complete`.
  Rows past the lookup's 5 000-row limit are also dropped without a flag.
- **H2. The Knowledge Graph's edge cap is silent.** `graph` loads at most 20 000 import edges
  (`crates/engramd/src/views/graph.rs:82`) and prints the remainder as "repository … edge(s) at
  this level". `architecture map` reports the same cap as `edges_truncated`; `graph` does not.
- **M1. Unmeasured history is published as zeros.** With no usable history (an unborn branch),
  `health --trend` prints twelve zero-commit weeks and `health --ownership` says its empty answer
  "is a measurement" (`crates/engramd/src/views/health.rs:667`, `:618`).
- **M2. An unmeasured dimension is called "measured … and identical".** `Maxima::over` treats
  `None` as 0 (`crates/engram-graph/src/health.rs:141`), and the uniform-dimension note then lists
  the dimension as measured. Seen on an unborn branch for churn, fix history and ownership, and on
  a freshly attached repository for co-change fan-out, which prints 0 while `bursts` prints `—`.
- **M3. Dead-code tiering ignores manifests it could not read or parse**
  (`crates/engramd/src/views/health.rs:806`). Entry points declared only in such a manifest lose
  their exclusion and can reach tier `a`. `architecture deps` reports the same failures as
  `manifests_failed`.
- **M4. Three parameters are accepted and ignored:** `--window` on `health --dead-code`, `--limit`
  on `health --trend`, and `--depth` except at `graph --level file` with a `file:` or `sym:` focus.
  The web UI shows the window and limit controls on those tabs.
- **M5. `architecture map --scope communities --format dot|mermaid` prints an empty diagram.**
- **M6. The Code Health page can render a stale or wrong-dimension response as a measured
  empty**: there is no request sequencing, and it dispatches on the current tab rather than the
  response (`crates/engramd/ui/view-health.js:460`).
- **L1. `graph --level symbol` cannot page past the first 1 000 files of its focus.** Use a
  narrower `--focus` to reach the rest.
- **L2. `dependents` is printed as a confident number while the import graph is incomplete**
  (hotspots and the map; dead code already suppresses tier `a` for that reason).
- **L3. The burst path gained work.** Its incremental import refresh allocates a `derived_seq` per
  rescanned file inside its transaction, and contends for the store mutex with the full pass and
  view queries. Not measured in a release build.
- **L4. The DOT and Mermaid emitters strip no bidi or C1 characters and cap no label length**, and
  their output does not mention truncation, `next_cursor` or absences.
- **N5. A non-UTF-8 argument makes `engramd` panic** with exit 101 instead of printing the usage
  text, because `std::env::args()` panics on it (`crates/engramd/src/main.rs:90`). It happens
  before any state directory, database, socket or lock is created.
- **N6. The zero-default guard is narrow.** `no_number_under_views_is_defaulted_to_zero` covers
  three spellings in seven files and runs only under a local `cargo test`; there is no CI here.
- **N7. `prunes_skipped` counts an absent row.** `forget_file_if_not_newer` returns `false` both
  when the fence declines and when there is no row (`crates/engram-store/src/imports.rs:281`), and
  the full pass counts both as skipped prunes (`crates/engramd/src/imports.rs:311`), so the logged
  number can overstate the fence.
- **N8. Two different empties read the same on the symbols surface.** `derive_symbols` drops files
  in languages with no scanner before the budget counts what is needed
  (`crates/engramd/src/views/derive.rs:197`), so an `architecture symbols --file` filter that
  matches only such files prints "0 of 0 file(s) … Complete", the same as a filter that matches
  nothing.

Not verified at all, as opposed to verified and broken: the capture path was measured before and
after on debug builds only, and its medians moved (checkpoint 83 → 101 ms, burst-to-snapshot
1 339 → 1 413 ms) with overlapping samples, so neither a regression nor its absence is proven. The
incomplete-ledger sentence has never been seen rendered in a browser. The Knowledge Graph's
partial-page fallback has never been browser-tested. No screen reader has been used on the views.

## Building

Rust stable, no other prerequisites — SQLite is compiled in.

```sh
cargo test --workspace        # 808 passed, 5 ignored
cargo clippy --workspace --all-targets -- -D warnings
target/release/engramd --version   # prints the version, opens nothing
```

`engramd` is normally spawned by `engram` and serves until stopped or, with no repository
attached, idle for 30 minutes (`ENGRAM_IDLE_TIMEOUT_SECS`; `0` turns the timeout off); run with
no argument, it opens the index in the default state directory. `ENGRAM_STATE_DIR` relocates all of
its state (index, socket, lock, UI token), which is how every example in the user guide was run
without touching a real index. An argument other than `--version`, `-V`, `--help` or `-h` exits 1
before anything is opened.

Phase 1 targets macOS and Linux. Windows needs named pipes, different mode and symlink
semantics, and path-casing work; it buys no phase 1 learning.

## Layout

Nine crates, three process roles.

```
crates/engram-core     domain types; enums mirroring the SQL CHECK constraints
crates/engram-store    the schema, the restore journal, retention, notices, co-change;
                       churn, co-change pairs
crates/engram-git      snapshot and restore against the git object database, unified diff,
                       bounded first-parent history walk
crates/engram-graph    import edges: scan, resolve-or-drop, symbol extraction; communities,
                       manifests, entry points, dead-code tiers, health scoring, node ids
crates/engram-watch    watching, burst detection, capture policy, secret scan
crates/engram-intent   MCP server and attribution
crates/engram-rpc      wire types and transport shared by daemon, CLI and MCP
crates/engramd         the daemon: socket server, watch threads, single writer, web UI
                       (index.html plus five checked-in assets under ui/), the views
                       composition layer, session adapters for Claude Code and Cursor
crates/engram-cli      the `engram` binary, and the MCP server entry point
```

Source: [`docs/diagrams/architecture.mmd`](docs/diagrams/architecture.mmd).

```mermaid
graph TD
    subgraph roles["process roles"]
        CLIBIN["engram CLI<br/>thin JSON-RPC client"]
        MCPBIN["engram mcp<br/>stdio MCP server,<br/>also a thin client"]
        DAEMON["engramd<br/>single writer"]
        VIEWS["engramd::views<br/>composition, on demand, derivation ledger"]
    end

    subgraph crates["library crates"]
        CORE["engram-core<br/>domain types, ULIDs, policy, errors"]
        STORE["engram-store<br/>migrations, queries, journal, retention;<br/>churn, co-change pairs"]
        GIT["engram-git<br/>gitoxide: trees, commits, refs, diff, restore;<br/>bounded history walk"]
        GRAPH["engram-graph<br/>import scan, resolve, symbols;<br/>communities, levels, health, manifests, entry points"]
        WATCH["engram-watch<br/>notify, gitignore, BurstMachine"]
        INTENT["engram-intent<br/>MCP tools, approval, attribution"]
        RPC["engram-rpc<br/>wire types, UDS transport"]
    end

    subgraph surfaces["external surfaces"]
        WT["working tree<br/>files only, never HEAD/index/stash"]
        ODB["git object store<br/>refs/engram/*"]
        DB["SQLite (WAL)<br/>index + journal"]
        UI["web UI<br/>127.0.0.1 only, token-authenticated"]
    end

    CLIBIN --> CORE
    CLIBIN --> INTENT
    CLIBIN --> RPC

    MCPBIN --> INTENT
    MCPBIN -. "JSON-RPC over UDS" .-> DAEMON
    CLIBIN -. "JSON-RPC over UDS" .-> DAEMON

    DAEMON --> CORE
    DAEMON --> STORE
    DAEMON --> GIT
    DAEMON --> GRAPH
    DAEMON --> WATCH
    DAEMON --> INTENT
    DAEMON --> RPC
    DAEMON --> VIEWS

    VIEWS --> GRAPH
    VIEWS --> STORE
    VIEWS --> GIT

    STORE --> CORE
    STORE --> GIT
    GIT --> CORE
    GRAPH --> CORE
    WATCH --> CORE
    WATCH --> GIT
    INTENT --> CORE
    RPC --> CORE

    GIT --> ODB
    GIT --> WT
    WATCH --> WT
    STORE --> DB
    DAEMON --> UI
```

Dependencies point one way: `engram-core` depends on nothing internal, `engramd` depends on
everything. `engram-store` depends on `engram-git` because the restore journal persists a domain
object defined there. `engram-cli` links only `engram-core`, `engram-intent` and `engram-rpc` — it
never opens the index or the object database, because that would make it a second writer.

## License

Apache-2.0
