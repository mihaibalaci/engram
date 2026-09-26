# Intent-Centric Code Map & Time Machine — Design

**Date:** 2026-09-23
**Status:** Design proposal, pre-implementation

---

## 1. Problem

In an AI-heavy development workflow, the commit is no longer a meaningful unit of history.
An agent session may touch 40 files across several logical concerns, and `git log` becomes a
wall of machine-authored commits with no recoverable intent. Two concrete pains follow:

1. **Loss of feature traceability** — it is unclear which change introduced or altered a feature.
2. **Loss of a safe restore point** — when an agent refactor is subtly wrong, there is no
   reliable "take me back to just before that session" operation.

### Pipeline to build

```
intent (prompt / PR) → code delta → structural blast radius → restore point
```

### Requirements

- Fast (sub-second incremental updates)
- IDE-integrated (VS Code first, JetBrains second)
- GitHub / GitLab integrated
- Easy to use, friendly UI

---

## 2. Prior art

Nothing combines all four stages. The landscape splits into four categories.

### Architecture / structure maps
| Tool | Notes |
|---|---|
| CodeBoarding | Open source, auto-generated interactive component maps, drill-down |
| CodeCharta (MaibornWolff) | 3D city metaphor over code metrics, mature, actively maintained |
| CodeMap, codecohesion | CLI → self-contained interactive HTML; codecohesion adds timeline playback |
| Sourcetrail | Archived, but its symbol-graph model is worth studying |

### Code evolution over git history
| Tool | Notes |
|---|---|
| **CodeScene** | The serious competitor. Behavioral code analysis: hotspots weighted by git activity, change coupling, knowledge maps, bus-factor simulation. Commercial, research-validated. |
| code-maat | CodeScene's open-source predecessor (Adam Tornhill) |
| Hercules | Deep git history analysis |
| git-of-theseus | Code survival curves |
| **gitevo** | Closest technical precedent — tree-sitter CST metrics computed across history (Python/JS/TS/Java). Read before implementing. |
| Gource | Animated history visualisation |

### AI provenance and churn
| Tool | Notes |
|---|---|
| **GitClear** (GitKraken) | Line-level attribution to Copilot / Cursor / Claude Code / Codex / Augment / Gemini, scored via "Diff Delta" against rework and duplication. Their 2026 research over 211M changed lines reports within-commit copy/paste +41%, duplicated blocks +81%, refactoring down ~70%, two-week churn +15%. Vendor-published — treat framing with care, direction is credible. |

### Agent time-travel (newest, most fragmented)
| Tool | Notes |
|---|---|
| **promptrail** | Prompt-level version control — timeline of prompt → file changes, rollback *by intent*. Closest to the intent concept. |
| **agentvc** | Millisecond workspace snapshots, fork parallel attempts onto branches, MCP-native |
| **stepback** | Wraps Claude Code / Codex / aider, checkpoints each settled edit burst, explicitly does not touch branch / HEAD / index / history |
| agent-undo | Snapshots every file write, attributes to agents |
| **doover** | Undo for agent *shell* commands, including files git never tracked |
| bento | OCI-artifact checkpoints of agent workspaces |
| **GitButler** | Operations history with per-action revert (oplog model) |
| Jujutsu (jj) | VCS whose core model makes history manipulation safe |

### The gap

Nobody joins these stages. CodeScene knows hotspots but nothing about which agent session
produced them. GitClear knows which model wrote a line but shows no feature graph.
promptrail tracks prompt→diff but has no architectural view. The undo tools snapshot state
but have no concept of a *feature*.

### Strategic warning

**CodeSee** — the closest product to this vision (auto-updating codebase maps + PR review
visualisation) — shut down in 2024 after raising ~$10M. Post-mortem framing: visualisation is
a vitamin, not a painkiller. People admire a map once and never reopen it.

The painkiller here is the **restore** half, not the map half. Build the time machine, earn the
visualisation. When choosing between a prettier map and a faster restore, pick restore.

---

## 3. Core architectural decision

**Local-first daemon with thin clients.**

A single background process on the developer's machine owns the index and snapshots. IDE
extensions, CLI and web UI are thin clients over a local Unix socket.

Rationale:
- Agent session transcripts are local files
- "Fast" means no network in the hot path
- Code never leaves the laptop → sidesteps the enterprise security review that kills dev tools

Cloud sync is added later for team features, as an option, never a dependency.

### Daemon language: Rust

Not a fashion choice. The four libraries needed most are best-in-class in Rust, and this
process runs continuously on a laptop, so memory and startup cost matter:
`gitoxide` (git), `tree-sitter` (parsing), `notify` (file watching), `rusqlite` (storage).
Ships as a single static binary with no runtime to install.

- **Go** is defensible if hiring matters more, but `go-git` is markedly slower than gitoxide
  for history walks.
- **Node** for the daemon would be a mistake — memory footprint and FS watching at scale.

---

## 4. Components

### 4.1 Intent capture

| Source | Mechanism |
|---|---|
| Agent sessions | Adapters for Claude Code (`~/.claude/projects/*.jsonl`), Cursor (`state.vscdb` SQLite), Aider chat history, Cline, Continue |
| Agent hooks | Claude Code PreToolUse / PostToolUse — the only reliable signal today |
| **MCP server** | Primary path. Agents *declare* intent: `checkpoint(intent: "add rate limiting")` |
| Editor | VS Code `onDidSaveTextDocument` + workspace edit events |
| PRs | GitHub App webhooks / GitLab project hooks |

**Make MCP-native the guaranteed path.** Session-file scraping is needed for coverage today,
but those formats are undocumented and will break. Ship adapters as best-effort.
(`agentvc` already went MCP-native — that is where this settles.)

**Edit-burst detection:** use `notify`, debounce into *settled bursts*. An agent writing 30
files over 8 seconds is one intent, not 30. This grouping heuristic is most of the product's
perceived intelligence.

### 4.2 Code delta + 4.4 Restore point (one subsystem)

Store snapshots as **real git objects under a private ref namespace** — `refs/intent/<id>` —
written via gitoxide. This is GitButler's oplog approach and it is the right call:
content-addressed dedup for free, unchanged files cost nothing, and standard git tooling can
read the data if the tool dies.

**Three non-negotiables**, each learned from a tool that got it wrong:

1. **Include untracked and ignored files, selectively.** Agents create files git never sees
   (`doover` exists because of this gap). Gate by size and path policy, default-deny for
   sensitive patterns.
2. **Never touch HEAD, branch, index or staging.** This is the trust contract — `stepback`
   makes it their headline promise. Restore rewrites the working tree only.
3. **Snapshot before every restore.** Restores must themselves be undoable. Append-only journal.

Diffing: git's own diff for text, `similar` crate where control is needed, tree-sitter for
structural diff later.

### 4.3 Structural blast radius — three tiers

The hard part, and where naive designs die.

| Tier | Technology | Role |
|---|---|---|
| 1 — always on | **tree-sitter** | Symbol extraction + import graph. 100+ grammars, incremental, fast, approximate. |
| 2 — background | **SCIP** (`scip-typescript`, `scip-python`, `scip-java`, `scip-go`) | Precise cross-file references. Adopt the standard rather than inventing a format. |
| 3 — interactive | **LSP already running in the editor** | Free precision for on-demand queries, zero indexing cost. |

**Critical caching decision:** key the symbol table on `(blob_sha, language, grammar_version)`.
Because the key is the blob SHA, unchanged files are free *forever* — across branches and
commits. This single decision is most of the performance story.

**Test impact** is what converts a diagram into a decision: changed symbols → covering tests.
Cheap version uses imports and naming conventions; real version consumes per-test coverage.

> "This session touched code covered by 14 tests, 3 of which don't run in CI"

That is a sentence people act on. A pretty graph is not.

### 4.5 Storage — SQLite, and only SQLite at first

WAL mode via `rusqlite`. System of record for journal, intents, symbols, edges. Zero config,
inspectable, fast enough for millions of rows. FTS5 covers search initially.

Add **DuckDB** only when analytical queries (churn over time, aggregations) actually hurt — it
attaches directly to SQLite files, so this is a later, cheap migration. Do not run two stores
on day one. Skip embeddings until users ask "which feature is this?"

### 4.6 API surface

JSON-RPC over a Unix domain socket for IDE clients (gRPC is fine but adds build complexity for
marginal gain at this scale), plus a loopback HTTP server for the web UI.
One schema, three consumers.

### 4.7 IDE integration

- **VS Code** (TypeScript) first — thin client, no logic in the extension
- **JetBrains** (Kotlin) second — budget real effort, it is not a port
- **Neovim** (Lua) — cheap, buys credibility with a vocal crowd

**One React app in a webview**, shared between VS Code and the standalone UI. Native tree views
only where they must feel native. Do not build the UI three times.

### 4.8 GitHub / GitLab

- **GitHub App**, not an OAuth app — fine-grained permissions and installation tokens are what
  security teams approve. `octocrab` (Rust) or `octokit` (extension).
- **GitLab** via project access tokens.
- For v1, **poll on demand** rather than running webhook infrastructure. Local-first means no
  public endpoint; standing up a relay to receive hooks is premature.
- **Distribution channel: a PR check run** posting blast radius plus a restore-point link.
  This is how the tool reaches people who never install the extension.

### 4.9 UI — lead with a timeline, not a graph

The CodeSee lesson, made concrete. Primary surface is a **vertical list of intents**, newest
first: prompt or PR title, files touched, symbols affected, tests at risk, restore button.
Boring, scannable, useful daily. The graph is a drill-down, never the homepage.

| Need | Pick |
|---|---|
| Shell | React + TypeScript + Vite |
| Intent timeline | React Flow (xyflow) — small N, DAG-ish, looks great |
| Blast-radius graph | Sigma.js + graphology — WebGL, handles 10k+ nodes |
| Diff viewer | Monaco (already in a VS Code webview) or CodeMirror 6 standalone |
| Components | shadcn/ui or Radix + Tailwind |
| Long lists | TanStack Virtual |

Two graph libraries deliberately: React Flow is lovely and falls over past a few hundred nodes;
Sigma scales but looks utilitarian. Matching each to its job is cheaper than forcing one into
both roles.

**Skip 3D.** Every tool that led with a city or solar-system metaphor was admired once and
then abandoned.

---

## 5. Phasing

The sequence matters more than the stack — it determines how early you learn whether the
painkiller works.

| Phase | Scope |
|---|---|
| **1 (weeks 1–6) — no UI at all** | Rust daemon, SQLite, shadow-ref snapshots, burst detection, Claude Code + Cursor adapters, MCP server, CLI: `list` / `show` / `diff` / `restore`. If `restore` isn't magical from a terminal, no UI will save it. |
| 2 | VS Code extension: timeline, one-click restore, Monaco diff |
| 3 | Tier-1 tree-sitter blast radius + test impact |
| 4 | GitHub App, PR check runs, SCIP for precision |
| 5 | Team sync, analytics, GitLab, JetBrains |

---

## 6. Performance budget (set now, measure continuously)

| Operation | Target |
|---|---|
| Cold index, 100k-file repo | Minutes, once |
| Incremental update after edit burst | **Sub-second** |
| Open timeline | p99 < 200 ms |
| Snapshot of a typical burst | < 100 ms |

Background indexing must be CPU-bounded and niced. A dev tool that spins laptop fans gets
uninstalled regardless of how good the graphs are.

---

## 7. Risks

**Agent log formats will break.** Undocumented, change without notice. MCP is the hedge:
adapters best-effort, MCP path guaranteed.

**Snapshotting untracked files is a security surface.** You will capture `.env` files and
credentials unless policy is explicit and default-deny for known-sensitive patterns. Get this
right before the first external user — "your tool copied my AWS keys into git objects" is
unrecoverable reputationally.

**Restore can destroy uncommitted work.** Always snapshot first, always be reversible, never
touch refs.

**The market killed the last entrant.** CodeSee had better funding and a beautiful product.
Differentiation must stay on the recovery side — "which agent change did this, get me back" —
not the visualisation side.

---

## 8. Open questions

- ~~Snapshot retention and garbage collection policy for `refs/intent/*` — unbounded growth is
  a real problem on active repos~~ **Answered.** Three age bands (`hot` / `thin` / `cold`) plus
  `pinned`, with four things retention may never drop: anything a `restore` row references
  (or `engram undo` breaks on a restore the user was told was reversible), anything an
  `intent.before_snapshot_id` points at (or `restore --before` breaks), pinned snapshots, and
  the newest snapshot (the incremental base). Implemented in `engram-store::retention` and
  exposed as `engram gc`, `engram pin`, `engram unpin`. Automatic sweeping is **off by
  default** — see the note in that module on why a background process that silently deletes
  a user's history is not a trade this tool makes unasked.
- **Restore versus a live agent's context.** A restore the agent did not request invalidates
  everything it believes about the filesystem, and MCP revision 2026-07-28 has no
  server-initiated messages to tell it. Answered by a durable notice queue delivered on the
  agent's next tool call (`schema/0002_notices.sql`), which is the only channel available.
  Still open: the same problem for *conversation* state, which Engram cannot reach at all —
  the agent's own history lives inside the host, and every in-agent checkpointer rewinds it
  as part of the same operation. That is a real remaining gap, not a solved one.
- Whether intent should be a first-class object pushed to the remote (team visibility) or stay
  local-only (privacy, simplicity)
- Multi-repo / monorepo boundaries for blast radius
- How to attribute intent when a human edits on top of an agent session mid-burst
- Whether per-test coverage can be obtained cheaply enough across ecosystems to make test
  impact a headline feature rather than a heuristic

---

## 9. Next step

Write the SQLite schema and the snapshot/restore logic for phase 1 — the piece where design
details actually bite, and small enough to get concrete quickly.
