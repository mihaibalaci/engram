# Intent-Centric Code Map & Time Machine — Design

**Date:** 2026-09-23
**Status:** Design proposal. Phase 1 is built; parts of this document have been superseded by
what the implementation learned. Superseded text is kept and marked, never deleted — the record
of what was believed and then corrected is the more useful half.
**Reassessed:** 2026-10-28, after the optional centralized tier was added (§10). Two purposes now
share this repository, recovery and team visibility; §2, §3, §5, §7, §8 and §9 carry dated notes,
and the full reassessment is the recorded decision in
[DESIGN-PHASE1 §13c](docs/DESIGN-PHASE1.md#recorded-decision-purpose-reassessment-2026-10-28).
**Implementation:** [`docs/DESIGN-PHASE1.md`](docs/DESIGN-PHASE1.md) is the engineering design and
carries the running log of corrections. **Diagrams:** [`docs/diagrams/`](docs/diagrams).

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

**As built, all four stages exist, and the third is far narrower than this line implies.** Intent
comes from MCP declarations and best-effort session adapters, code delta from per-burst snapshot
commits, restore point from the ref namespace — and "structural blast radius" turned out to be
worth building only in one direction: *what does a path-scoped restore strand*, asked at the
moment of the restore. Not "what breaks if I change this", and not an explorable map. See §4.3,
which is the section this document got most wrong.

*Since (2026-10-28), on scope:* this section describes a single developer's problem, and the
product that answers it is the `local` install. A second purpose has been added that is not
about this problem: letting someone other than the developer, a teammate or an admin, see what
agents did across people and repositories (§10). It uses the same capture pipeline and answers a
different question (oversight, not recovery). The problem statement above is unchanged and is
still the only one the tool has been tested against.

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
| **Entire CLI** ([entireio/cli](https://github.com/entireio/cli)) | Added 2026-10-31. Its listing says it hooks into your Git workflow to capture AI agent sessions as you work, with sessions indexed alongside commits as a searchable record of how code was written. Its security page says transcripts, prompts and checkpoint metadata are committed to your own git repository, outside your working branches' history. The organisation page also says you can "rewind safely"; what that rewinds was not read. |
| **git-ai** ([git-ai-project/git-ai](https://github.com/git-ai-project/git-ai)) | Added 2026-10-31. Its README says it is an open source git extension that tracks AI-generated code and links every AI-written line to the agent, model and transcripts behind it. Its spec says the metadata is attached to commits with Git Notes. |
| **partio** ([partio.io](https://partio.io/)) | Added 2026-10-31. Its site says it hooks into Git to capture AI agent sessions alongside every commit. Nothing else was read. |
| **AgentNote** ([wasabeef/AgentNote](https://github.com/wasabeef/AgentNote)) | Added 2026-10-31. Its listing says it saves the AI conversation and the changed files for each commit and, when enough detail is available, estimates how much of the change came from AI. |

*Added 2026-10-31:* the four rows above record provenance tools found since this section was
written. None of the four listings describes a restore of the working tree. Only the short
descriptions in the listings were read; none of the four tools was installed or run, so nothing
here says how well they work.

### Agent time-travel (newest, most fragmented)
| Tool | Notes |
|---|---|
| **promptrail** | Prompt-level version control — timeline of prompt → file changes, rollback *by intent*. Closest to the intent concept. |
| **agentvc** | Millisecond workspace snapshots, fork parallel attempts onto branches, MCP-native |
| **stepback** | Its listing: "Wrap Claude Code, Codex, aider, or any command; checkpoints every settled edit burst and rewinds the working tree exactly, with best-effort conversation rewind, without touching branch, HEAD, index, staging area or commit history." Its PyPI page could not be read, so nothing beyond that sentence is claimed. Compared with Engram below |
| agent-undo | Snapshots every file write, attributes to agents |
| **doover** | Undo for agent *shell* commands, including files git never tracked |
| bento | OCI-artifact checkpoints of agent workspaces |
| **GitButler** | Operations history with per-action revert (oplog model) |
| Jujutsu (jj) | VCS whose core model makes history manipulation safe |

### Restore has been commoditised since this was written

The table above is the state of the world at the time of writing, and it is now wrong in a way
that matters: it treats agent time-travel as a fringe of small tools. Every major coding agent
now ships some form of it, and this document did not mention any of them.

| Tool | What it ships |
|---|---|
| **Claude Code `/rewind`** | A checkpoint per prompt (the 100 most recent per session are kept; snapshots are swept about 30 days after the session). A menu lists the session's prompts, with the actions Restore code and conversation, Restore conversation, Restore code, Summarize from here and Summarize up to here. Limits, from its [checkpointing docs](https://code.claude.com/docs/en/checkpointing): a file that only Bash commands changed is not tracked, but changes Bash makes to a file Claude had already edited are rewound; subagent edits, external edits and symlinked or hard-linked files are also not restored |
| **Cursor** | Automatic checkpoints per agent step |
| **Copilot CLI** | `/undo` |
| **VS Code** | Per-edit Keep / Undo on agent edits |
| Windsurf, Cline, aider | Auto-commit each agent change |
| **GitButler** | `oplog`, `undo`, `redo` |
| **jujutsu (jj)** | `jj op log`, `jj undo`, `jj op revert` |

**Restore alone is therefore not a differentiator.** What survives the comparison is the part
none of them do structurally: one timeline across every agent rather than one per host, state
that outlives a single session, coverage of writes that no agent's own edit tracking sees (a file
only a shell command, a subagent or another process wrote, which is the limit `/rewind` documents)
rather than only tool-mediated ones, and a secret scan before bytes reach an object. What they
do and Engram only partly does is rewind the conversation: see "Newer tools, and where Engram now
stands" below, "What this does not do" in the README, and §8.

### Newer tools, and where Engram now stands (recorded 2026-10-31)

StepBack and rewind-ai were found after the table above was written, and Engram has since gained
`engram run` and `engram rewind` in response. The descriptions below are what each tool's own
listing says; none of them was installed or run for this note.

- **StepBack.** The listing is quoted in the stepback row of the table above. Its PyPI page could
  not be read, so nothing is claimed about how it works, how it stores checkpoints, or how its
  conversation rewind behaves.
- **rewind-ai** ([dakshgulecha/rewind-ai](https://github.com/dakshgulecha/rewind-ai)). Its README
  describes a watcher that detects bursts of file writes and takes a checkpoint of the working tree
  for each, stored as shadow git commits under `refs/rewind/`, without touching the branch or the
  staged files. It has per-file undo (`rewind undo <file>`), takes a pre-restore backup before a
  jump or an undo, and has `rewind guard "<command>"`, which runs a test command after a checkpoint
  and rolls the working tree back automatically if the command fails.
- **The provenance tools** (Entire CLI, git-ai, partio, AgentNote) are in the AI provenance table
  above. They record how a commit came about, and their listings do not describe restoring the
  working tree.

**How Engram compares now.** The `engram run -- <command>` and `engram rewind` work
([DESIGN-PHASE1 §13d](docs/DESIGN-PHASE1.md#13d-engram-run-engram-rewind-and-the-conversation-fork))
was built to close the functional gap to StepBack and `/rewind`, inside Engram's own safety model.
What Engram now matches, as far as the listings say:

- wrapping any command, with or without a session adapter (`engram run`), which the StepBack
  listing also describes;
- a snapshot per settled edit burst, which StepBack's and rewind-ai's descriptions also give, and
  which Engram already had;
- a pre-restore backup before every restore, which rewind-ai also describes, with undo and redo on
  top of it;
- a per-prompt list with the files each prompt changed, and three actions: restore code, restore
  conversation, restore both (`engram rewind`). These correspond to the first three actions of
  `/rewind`'s menu.

What it still lacks:

- **Summarize from here / up to here.** Not built.
- **Conversation rewind for Cursor.** Cursor keeps its state in a SQLite store Engram must not write.
- **An auto-rollback guard** like rewind-ai's `guard`. Not built.
- **A polished wrapper experience.** `engram run` is a supervisor with no pseudo-terminal. It scans
  the whole worktree twice, and the first run in a repository attaches it first. Attribution is by
  time window, so a change made by someone else during a run is attributed to it (contested only
  when another run overlaps). Nothing here has been compared with StepBack's or `/rewind`'s
  behaviour.
- **An in-place conversation rewind.** Engram's conversation action writes a *new* Claude Code
  transcript file holding the conversation up to the chosen prompt, with a new session id, and
  prints the `claude --resume` command. The original is never modified. It cannot rebuild the
  model's context beyond that text, tool state, or anything Claude Code keeps outside the
  transcript. It has been **validated against synthetic fixtures only**, never against a real
  Claude Code install.

**The value is still unproven.** Step 7, real use for a week, has not happened, so nothing above
shows that a developer would use `engram run` or `engram rewind` instead of the wrapper, the
agent's own menu or git. The session adapters that `rewind` lists prompts from, and the conversation
fork, have been checked only against fixtures. This section is a statement of what was built and
what the listings say, not a finding that Engram is better than any of these tools.

### Repowise — a complement, not a competitor

Found after phase 1 was built, and worth recording precisely because the instinct to treat it as
a rival is the wrong one. [Repowise](https://github.com/repowise-dev/repowise) (AGPL-3.0, v0.55.0,
roughly 906k lines across 3485 Python files, 19 MCP tools) is read-only codebase intelligence: a
call graph over 26 languages, 53 health detectors, dead-code detection, blast radius, test impact,
and decisions mined from agent transcripts.

It has **no restore, no snapshot and no undo at all.** Engram has no call graph and no health
model. The two do not overlap on a single feature — Repowise occupies almost exactly what this
document deferred to phase 3, and it does so with compiler-validated precision and two orders of
magnitude more code on the graph than Engram spends on everything. That is the evidence behind
§4.3's revision: the graph half is a real product, someone is already building it properly, and
CodeSee made that bet with better funding.

*Since:* Engram's three read-only views (§4.9) were modelled on the dashboard
[Repowise documents](https://github.com/repowise-dev/repowise/blob/main/docs/start/DASHBOARD.md):
an architecture diagram, code health and a knowledge graph. They are built over Engram's own data
(import edges, edit bursts, the git log, the snapshot tree), with no call graph, no health
detectors beyond five scored dimensions, and no test impact. Engram still has no call graph and
still does not compete with Repowise on precision, so the complement this section describes stands.

### The gap

Nobody joins these stages. CodeScene knows hotspots but nothing about which agent session
produced them. GitClear knows which model wrote a line but shows no feature graph.
promptrail tracks prompt→diff but has no architectural view. The undo tools snapshot state
but have no concept of a *feature*. Repowise understands the structure and cannot put anything
back.

### Strategic warning

**CodeSee** — the closest product to this vision (auto-updating codebase maps + PR review
visualisation) — shut down in 2024 after raising ~$10M. Post-mortem framing: visualisation is
a vitamin, not a painkiller. People admire a map once and never reopen it.

The painkiller here is the **restore** half, not the map half. Build the time machine, earn the
visualisation. When choosing between a prettier map and a faster restore, pick restore.

### Where the value rests, as built (2026-10)
With restore commoditised, Engram's value rests on four things the tools above do not combine:
capture from the filesystem, so shell-driven and non-agent writes are covered; restore scoped to
one intent's paths rather than to a point in time; a storage invariant that makes every restore
undoable, with HEAD, the index and the stash never touched; and blast radius before a partial
revert. The three views built since (§4.9) are a convenience that overlaps Repowise, not the
reason to use Engram. This still follows the warning above.

The second point carries most of the weight and is the least proven. Intent grouping depends on
session adapters that have been tested only against fixtures, and step 7, real use for a week,
has not happened. Without intents, Engram is a filesystem snapshotter with a good undo. The full
statement, with when *not* to use Engram, is in the README's
["Why use it"](README.md#why-use-it).

*Since (2026-10-28):* the paragraph above is about the single developer and `local` mode only. It
is not an argument for the centralized tier, which adds no recovery feature (§10).

### The centralized tier and the "vitamin, not a painkiller" warning (recorded 2026-10-28)

The warning above is kept at full strength. This note records how the optional team tier (§10)
does and does not answer it.

- **What it does not answer.** The tier does not show that restore is the painkiller, and it does
  not make a restore better. It is a fourth surface built before step 7: after the web UI, the
  three views and blast radius. The warning's logic, that people admire a view once and do not
  reopen it, applies to a team timeline and a console at least as much as to a map. The record
  has no usage of either. The only request for the tier came from the project owner, not from
  a developer or a team, so demand from a team or an organisation is an assumption.
- **What it does answer, partly.** A team timeline is not a map: it is a list of what happened,
  with an audit log and a way to turn off a lost laptop. Someone who has to review agent activity
  across a team has a recurring task, which a one-off architecture picture does not. That is a
  reason the tier might be used more than the views. It is an argument, not a measurement.
- **What it changes.** Its purpose is oversight by someone other than the person whose work is
  recorded, so the "painkiller" is a different person's pain. A developer who would use the local
  half may use it less once prompts and paths can be read by teammates and admins. That is a
  risk, not an observed effect (§7).
- **What stays.** The decision rule in the warning stands: when choosing between a better
  surface and a faster restore, pick restore. Which of the two purposes is Engram's headline is an
  **open decision for the project owner**; it is not made here.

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

*Since (2026-10-28):* the optional tier exists (§10), and the bullet "Code never leaves the laptop →
sidesteps the enterprise security review" is no longer a clean description of a `client` install.
Code, diffs and snapshot objects still never leave. Prompt text (unless a repository excludes
it), repository-relative paths, agent and model names, timings and restore events do, for
repositories opted in with `engram sync enable`. In `local` mode, and in `client` mode before a
repository is opted in, nothing leaves. A server and its database also bring their own security
review, which is not sidestepped. "Never a dependency" holds: nothing on the laptop needs the
server to work.

### Daemon language: Rust

Not a fashion choice. The four libraries needed most are best-in-class in Rust, and this
process runs continuously on a laptop, so memory and startup cost matter:
`gitoxide` (git), `tree-sitter` (parsing), `notify` (file watching), `rusqlite` (storage).
Ships as a single static binary with no runtime to install.

**As built: three of those four.** There is no `tree-sitter` anywhere in the dependency tree, and
the reasoning is recorded in §4.3 — finding import statements is the easy half of the problem and
no grammar helps with the hard half. The choice of Rust stands on the other three.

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

**As built.** The MCP path is complete and is the only guaranteed one. Of the adapters, Claude
Code (`~/.claude/projects/*.jsonl`) and Cursor (`state.vscdb`) are implemented; aider, Cline and
Continue are not. Burst detection settled on a 1.2 s quiet period with a 120 s hard cap.

Two honest caveats. **The adapters have only ever been validated against fixtures** — neither has
been run against a live Claude Code or Cursor installation, so "works with any agent" is a claim
about the MCP path and a hope about the rest. And the rotation detector specified as "checksum the
first 4 KiB" was wrong as stated: hashing `min(len, 4096)` bytes means every append to a short
transcript changes the hashed region, so every append looked like a rotation and re-read the whole
file. `adapter_cursor.head_checksum` now stores the prefix length alongside the hash so the same
prefix can be re-hashed later, which is what `head_matches` checks.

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

**As built.** The namespace is `refs/engram/snapshot/<ulid>`, one ref per snapshot, not
`refs/intent/<id>` — the reasoning is in DESIGN-PHASE1 §4. All three non-negotiables hold and
each is tested against real repositories. Unified text diff lives in
`crates/engram-git/src/textdiff.rs`; there is no structural diff, and nothing in the tree parses
a language beyond import statements and top-level declaration sites.

Two things the implementation added to this subsystem that the design did not have:

- **`undo` and `redo`, both path-scoped from the `restore_op` journal.** The journal records the
  exact path set before the first operation runs, which is the inverse of a restore. A
  whole-worktree reversal to the pre-image deletes anything created after it, and that was a real
  data-loss bug rather than a hypothetical one.
- **`pre_restore_snapshot_id NOT NULL`**, so "restores are always undoable" is a storage
  invariant rather than a convention that a later refactor could quietly drop.

Source: [`docs/diagrams/snapshot-restore-lifecycle.mmd`](docs/diagrams/snapshot-restore-lifecycle.mmd).

```mermaid
graph TD
    FS["filesystem event<br/>(notify, per worktree root)"]
    IGN["gitignore match<br/>applied before debounce accounting"]
    BURST["burst detection<br/>1.2 s quiet period, 120 s hard cap"]
    POL["capture policy<br/>gitignore tier + builtin deny rules<br/>+ secret scan on first sight"]
    OMIT["snapshot_omission row<br/>+ Omitted: commit trailer"]
    TREE["incremental tree build<br/>stat cache hit reuses blob_sha;<br/>edit previous tree, upsert changed paths"]
    COMMIT["snapshot commit<br/>parent = HEAD at capture time<br/>committer Engram &lt;engram@localhost&gt;"]
    REF["ref refs/engram/snapshot/&lt;ulid&gt;<br/>one ref transaction"]
    ROWS["snapshot + burst + file_change rows"]

    FS --> IGN
    IGN --> BURST
    BURST -->|"burst closes"| POL
    POL -->|"refused"| OMIT
    POL -->|"captured"| TREE
    TREE --> COMMIT
    COMMIT --> REF
    REF --> ROWS

    PLAN["restore plan<br/>diff(worktree tree, target tree) ∩ path filter"]
    PRE["pre-restore snapshot<br/>kind=pre_restore; restore.pre_restore_snapshot_id NOT NULL"]
    JOURNAL["restore + restore_op rows<br/>state=planned, committed before any write"]
    APPLY["restore apply<br/>tmp file in .git/engram/tmp, fsync, rename(2)"]
    APPLIED["state=applied<br/>+ restore_commit journal entry"]
    UNDO["undo<br/>path-scoped to restore_op paths"]
    REDO["redo<br/>scope recovered from the undone restore"]
    NOTICE["agent_notice row<br/>delivered on the agent's next MCP tool call"]

    ROWS --> PLAN
    PLAN --> PRE
    PRE --> JOURNAL
    JOURNAL --> APPLY
    APPLY --> APPLIED
    APPLIED --> UNDO
    UNDO --> REDO
    REDO --> UNDO
    APPLIED --> NOTICE

    APPLY -->|"writes files only"| WT["working tree"]

    UNTOUCHED["never touched:<br/>HEAD · the index · the stash · the reflog ·<br/>branches · any ref outside refs/engram/*"]
    WT -.-> UNTOUCHED
    COMMIT -.-> UNTOUCHED
```

**Restore semantics, stated precisely, because imprecision here cost a user's file:**

| Command | Scope |
|---|---|
| `engram restore --before <intent>` | path-scoped — only the paths that intent touched |
| `engram restore <snapshot>` | whole worktree |
| `engram undo` | path-scoped, from the `restore_op` paths of the restore being reversed |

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

#### Superseded: none of those three tiers was built, and the question changed

Everything above this line is the design that was *not* implemented. It is kept because the
reasoning behind dropping it only makes sense against it.

**Rejected: tree-sitter, SCIP, LSP, the blob-keyed symbol table, test impact, C4 views and an
explorable architecture map.** The decisive argument is the one §2 now records about Repowise:
doing this well means a call graph validated against compiler output, which is roughly 906k lines
of someone else's product, and CodeSee made exactly this bet with better funding and lost. Test
impact additionally depends on per-test coverage being cheap across ecosystems, which is still
unevidenced (§8).

**Tree-sitter specifically.** Finding an import statement is the easy half of the problem;
resolving one to a file is the hard half, and no grammar helps with Rust's two module layouts,
Python's package rules, TypeScript's `index` fallbacks or Go's module prefix. A grammar would have
bought precision on the half that was never in doubt.

What replaced all of it is a narrower question, asked at a single moment: **what does a
path-scoped restore strand?** That question is answerable from data Engram already holds, it has
an obvious place to appear — the confirmation dialog in front of a destructive operation — and
being wrong about it costs a warning rather than a wrong architectural claim.

#### As built: three tiers, none of them the ones above

Source: [`docs/diagrams/blast-radius-tiers.mmd`](docs/diagrams/blast-radius-tiers.mmd).

| Tier | Signal | Claim it licenses |
|---|---|---|
| 1 — co-change | `file_change` rows joined within a burst | "changed together" — correlation, labelled as such |
| 2 — import edges | scanned from the snapshot tree, resolve-or-drop | "depends on" — the only tier allowed that phrase |
| 3 — symbol narrowing | hashed block per symbol vs. the importer's symbol list | "depends on *this name*, which this restore changes" |

```mermaid
graph TD
    SCOPE["restore scope<br/>the paths this restore will rewrite"]

    subgraph t1["tier 1 — co-change (correlation)"]
        FC["file_change rows<br/>joined within a burst"]
        FAN["fan-out ceiling: bursts over 40 paths discarded<br/>(a formatter implies no coupling)"]
        SUP["minimum support: 2 distinct bursts<br/>(one co-occurrence is coincidence)"]
        OVER["SQL over-fetches to MAX_CANDIDATES = 2000,<br/>then truncates after sorting by confidence"]
        FC --> FAN --> SUP --> OVER
    end

    subgraph t2["tier 2 — import edges (causation)"]
        SCAN["scan the snapshot tree, not the worktree<br/>(capture policy already applied, no races)"]
        MANI["two manifest facts only:<br/>go.mod module line, Cargo crate names"]
        RES["resolve-or-drop<br/>no parser, no tree-sitter;<br/>an edge that lands on no tree path is discarded"]
        EDGE["file_import rows (migration 0003)<br/>rust · python · typescript · go"]
        SCAN --> MANI --> RES --> EDGE
    end

    subgraph t3["tier 3 — symbol narrowing"]
        SYMD["per-symbol hashed block<br/>comments and strings stripped, whitespace ignored<br/>(a body edit keeps the name)"]
        IMPL["impl T blocks attribute to T"]
        IMPS["importer symbol list<br/>file_import.symbols (migration 0004)"]
        MATCH["keep importers using a symbol the restore changed,<br/>and name it"]
        CANT["no symbols recorded, no symbols extractable,<br/>or unreadable blob → keep the whole-file warning"]
        SYMD --> IMPL --> MATCH
        IMPS --> MATCH
        IMPS --> CANT
    end

    WARN["risk-ranked warning set<br/>basis stated per file; co-change says<br/>'changed together', only an import edge says 'depends on'"]

    SCOPE --> FC
    SCOPE --> SCAN
    OVER --> WARN
    EDGE --> SYMD
    EDGE --> IMPS
    MATCH --> WARN
    CANT --> WARN
```

Four properties are load-bearing, and each is a correctness measure rather than a tuning knob:

- **Fan-out ceiling of 40 paths per burst, and minimum support of 2.** A `cargo fmt` or codegen
  burst implies no coupling at all; left in, one such burst makes every file appear coupled to
  every other, which is not a weak signal but a wrong one. A single co-occurrence is coincidence.
- **Ranking is by confidence, so the SQL over-fetches** to `MAX_CANDIDATES = 2000` and truncates
  after sorting. Applying `LIMIT` in SQL on support order while ranking by confidence discarded
  100%-confidence couplings before they were ever ranked — a real bug, not a theoretical one.
- **Resolve-or-drop.** An import that does not land on a path present in the snapshot tree is
  discarded rather than guessed. A *wrong* edge would put "depends on" in front of a destructive
  operation; a missing edge costs a warning nobody sees.
- **Scanned from the snapshot tree, not the worktree.** Capture policy is therefore already
  applied — a scanner reading tree blobs cannot open a `.env` the policy refused — there are no
  races against a running agent, and the tree doubles as the existence check resolution needs.

Exactly two manifest facts are read, and the reason is measurement rather than completeness:
`go.mod`'s `module` line and Cargo crate names. Without them 94 of this workspace's import
statements resolve; with them, 184 — measured when tier 2 landed, before the tier 3 resolver work
below took the same workspace to 194.

Symbol change is detected as a **hashed block per symbol**, not a name-set diff, because editing
the body of `fn thing()` leaves the name exactly where it was while changing everything an
importer depends on. `impl T` blocks attribute to `T`. Measured on this workspace after tier 3:
194 edges resolve — the ten above tier 2's 184 come from fixing bare in-crate paths such as
`use ids::SnapshotId`, which had been silently dropped — and 178 of them carry symbol names, so
92% are narrowable. Go edges stay file-level — narrowing a
package import needs call sites, which is out of scope.

**Not built, and not planned:** a general call graph, call-site analysis, type resolution, C4
views, test impact.

**Since built, from the same data and no new data source: an architecture view.** The line above
used to say "an architecture map" too. Three read-only views — Architecture, Code Health and the
Knowledge Graph — now compose the same `file_import` edges, the same burst history and the
repository's own git log into a map, a composite health score and a navigable graph (§4.9). They
add no tier: the edges are still tier 2's resolve-or-drop import edges, the co-change is still
tier 1's correlation, and no call graph was built. What is new is composition, nine CLI command
forms (`engram architecture map|coupling|deps|symbols`, `engram health` with four dimension flags,
`engram graph`) and a presentation rule — every number is measured or explicitly absent with a
reason.

### 4.5 Storage — SQLite, and only SQLite at first

WAL mode via `rusqlite`. System of record for journal, intents, symbols, edges. Zero config,
inspectable, fast enough for millions of rows. FTS5 covers search initially.

Add **DuckDB** only when analytical queries (churn over time, aggregations) actually hurt — it
attaches directly to SQLite files, so this is a later, cheap migration. Do not run two stores
on day one. Skip embeddings until users ask "which feature is this?"

**As built: SQLite only, schema version 4.** No DuckDB, no embeddings, no second store. Four
migrations in [`schema/`](schema): `0001_init.sql`, `0002_notices.sql` (the agent-notice mailbox),
`0003_imports.sql` (`file_import`, `file_import_scan`) and `0004_import_symbols.sql`
(`file_import.symbols`). The ER diagram is in
[`docs/diagrams/schema-er.mmd`](docs/diagrams/schema-er.mmd) and embedded in DESIGN-PHASE1 §3.

**Superseded:** "schema version 4" above. **As built now: schema version 5, five migrations.**
`0005_scan_version.sql` adds `file_import_scan.scanner` and `file_import_scan.derived_seq` and seeds
`meta.derive_seq`, so the import-scan memo knows which scanner version derived each row (an upgrade
re-derives unchanged files once) and the concurrent full pass has an order that a wall clock cannot
give it (DESIGN-PHASE1 §3, §13b).

**Superseded:** "schema version 5, five migrations" above. **As built now: schema version 6, six
migrations.** `0006_sync.sql` adds the client side of the optional centralized tier
(`sync_config`, `sync_repo`, `sync_outbox`, `sync_view_summary`), `repo.watch_error`, and the
restore columns `op`, `scope` and `intent_id`. SQLite is still the only store on a laptop. The
centralized tier adds a second store on a different machine, PostgreSQL 16 behind `engram-server`;
it receives metadata pushed from laptops and is never in the capture or restore path (§10).

**Superseded:** "schema version 6, six migrations" above. **As built now: schema version 7, seven
migrations.** `0007_run.sql` adds the `run` table, one row per `engram run`, beside the run's
`intent` row (DESIGN-PHASE1 §13d). It is additive; a version 7 database cannot be opened by an
older binary.
The FTS5 table exists and `engram search` does not, so "FTS5 covers search initially" is a
statement about the schema and not about the product.

### 4.6 API surface

JSON-RPC over a Unix domain socket for IDE clients (gRPC is fine but adds build complexity for
marginal gain at this scale), plus a loopback HTTP server for the web UI.
One schema, three consumers.

**As built**, with one refinement worth recording. A call carries **two independent predicates,
not one**: `is_mutating` means "can rewrite the user's files" and gates restore confirmation;
`is_destructive` means "destroys recorded history" and is true only of a non-dry-run `gc.run`.
They are deliberately separate because GC touches no file in the worktree and yet deletes history
irreversibly, so folding it into `is_mutating` would weaken the flag that gates restore, and
treating it as a plain read would let a browser click delete history. `engram_ack_notices` is the
mirror case: declared non-mutating, because it writes one column of Engram's own index and nothing
in the repository.

### 4.7 IDE integration

- **VS Code** (TypeScript) first — thin client, no logic in the extension
- **JetBrains** (Kotlin) second — budget real effort, it is not a port
- **Neovim** (Lua) — cheap, buys credibility with a vocal crowd

**One React app in a webview**, shared between VS Code and the standalone UI. Native tree views
only where they must feel native. Do not build the UI three times.

**As built: none of it.** There is no VS Code extension, no JetBrains plugin and no Neovim
client. The only UI is the loopback web page described under §4.9.

### 4.8 GitHub / GitLab

- **GitHub App**, not an OAuth app — fine-grained permissions and installation tokens are what
  security teams approve. `octocrab` (Rust) or `octokit` (extension).
- **GitLab** via project access tokens.
- For v1, **poll on demand** rather than running webhook infrastructure. Local-first means no
  public endpoint; standing up a relay to receive hooks is premature.
- **Distribution channel: a PR check run** posting blast radius plus a restore-point link.
  This is how the tool reaches people who never install the extension.

**As built: none of it.** No GitHub App, no GitLab integration, nothing that talks to a remote.
Phase 1 pushes nothing anywhere by design.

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

**As built, and the stack is not this one.** The web UI is **one self-contained HTML file**
embedded in the daemon binary with `include_str!`, served by a hand-written HTTP server — no
React, no Vite, no npm, no build step, no external requests. The reasoning is in DESIGN-PHASE1
§13a: the surface is a list, a detail pane and a confirm dialog, and a release that stays at two
binaries with nothing else to install is worth more than a component library. Revisit when a
VS Code webview actually arrives; the HTTP API is the contract, so the page is replaceable
without touching it.

What is honoured from this section is the part that mattered: the homepage is a vertical list of
intents, newest first, and there is no graph on it. Blast radius appears only as the handful of
stranded files beside one restore's scope, drawn as hand-written SVG in two columns.

**The three views that followed, and what they are honestly worth.** Three read-only views —
Architecture, Code Health and Knowledge Graph — now sit behind nav tabs beside the timeline, as
five hand-written checked-in assets under `crates/engramd/ui/` served from a compile-time
allow-list by the same hand-written server. Still no React, no npm, no bundler and no build step;
the Knowledge Graph is Canvas 2D with a hand-written camera, a deterministic nested-grid layout
and a spatial index, which is why the "Sigma.js for 10k+ nodes" row above stayed unspent. The
views compute on demand inside the request under a stated budget — no derived table, no warm-up,
nothing added to the capture path — and they fetch when a tab is activated or Refresh is pressed,
never on a timer.

*Correction:* two parts of that paragraph are too strong. "Never on a timer" is true of the three
views and not of the page: the timeline underneath still refreshes every 5 s, including while a
view tab is showing. "Nothing added to the capture path" is not quite true either: the burst path's
incremental import refresh now allocates a `derived_seq` per rescanned file and contends for the
store mutex with the full pass and with view queries (L3, review of `801bc5f`; see
[README Known gaps](README.md#known-gaps-in-the-views-review-of-801bc5f)). Its cost was measured on
debug builds only, and the data shows neither a regression nor its absence.

Every number they publish is either measured or explicitly absent with a reason, which is the one
discipline that makes them worth shipping at all. The limitations are on screen, not in a footnote:

- **No call graph.** Engram parses import statements and never sees a call site, so there is no
  symbol-to-symbol edge anywhere in the product. The graph legend and the node detail say so.
- **Co-change is correlation**, measured from Engram's own edit bursts, with bulk bursts excluded
  and counted — not a proven dependency.
- **Dead code is a list of candidates** in confidence tiers, each with its reason and the entry
  points that were excluded by a named rule. No row says "unused", and no button deletes anything.
- **Ownership is raw git identity**, case-folded on the email, with no mailmap merging, so one
  person with two addresses appears twice.
- **Fix history is a word match on commit subjects** — a heuristic, not ground truth.
- **The composite score covers five dimensions and names five it does not cover** (test coverage,
  security findings, performance, documentation drift, complexity), each with the reason it is
  absent. A dimension with no measurement is dropped from numerator *and* denominator, never
  counted as zero.

*Correction:* "never counted as zero" has exceptions in the code at `801bc5f`, found by its review
and reproduced for the user guide. On a repository with no usable git history, `health --trend`
prints twelve weeks of zero commits and `health --ownership` calls its empty answer "a
measurement" (M1). In hotspots, a dimension that no row measured gets a maximum of zero and a note
saying it was "measured for every file … and identical" (M2). The Knowledge Graph loads at most
20 000 import edges and labels the capped count as the repository's total (H2), and the symbol
index's "named by" list drops importers that are inside the request's own file scope (H1). Each is
in [README Known gaps](README.md#known-gaps-in-the-views-review-of-801bc5f) with its code location.
*Fixed* on `main`: M1 in `9743ba8` (no usable history prints "not measured"
with the reason, and no weeks), M2 in `2adcfca` (an unmeasured dimension has no maximum and is
never called uniform), H2 in `85b4263` (the cap is reported and the totals count every edge) and
H1 in `13503b3` (same-page importers are named).

**Security shape of that surface, since it rewrites files.** Bound to `127.0.0.1` with no option
to bind anything else — `0.0.0.0` was rejected because the API is a remote file-deletion
primitive, and remote access is an SSH tunnel so authentication stays with sshd. A 256-bit bearer
token is minted per daemon start and written `0600`; `Origin` and `Host` are validated against
DNS rebinding; and a restore without `confirm: true` is refused. The MCP approval token is a
separate thing with the same shape: a 256-bit random in-process handle, **not** an HMAC, so it
carries no claims and a forged one simply fails to resolve.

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
| 5 | Team sync, analytics, GitLab, JetBrains. **Superseded in part (2026-10-28):** team sync is built in test form, see the table below; analytics, GitLab and JetBrains are not started |

**Where this actually stands.** Phase 1 is built — steps 1 through 6 of the
[build order](docs/DESIGN-PHASE1.md#17-build-order), 503 tests, clippy clean — plus three things
that were not in the plan:

| | Status |
|---|---|
| Phase 1 proper | built; **step 7, "use it for a week", is not done** |
| Gap closure after the §2 survey | built: retention + GC, agent notices, `redo` and path-scoped `undo`, session adapters, `engram diff` content |
| Restore-scoped blast radius, three tiers | built — but it is *not* phase 3 as specified above (no tree-sitter, no test impact) |
| A loopback web UI | built out of order, before step 7 |
| Architecture, Code Health and Knowledge Graph views | built (commits `d8e8032`..`801bc5f`, DESIGN-PHASE1 §13b); the review of `801bc5f` found 2 HIGH and 6 MEDIUM issues, all open. **Superseded:** all eight are fixed on `main` (`5abd3a6`..`6e21258`); the lower findings L1 to L4 and N5 to N8 are open |
| Phase 2 (VS Code), phase 4 (GitHub), phase 5 (team) | not started. **Superseded for phase 5:** see below |

**Superseded:** "503 tests" above was the count at step 6c. At `801bc5f` the suite is 808 passed,
0 failed, 5 ignored.

**Superseded:** "Phase 5 (team) … not started" in the table above. Team sync is built, as an
optional centralized tier chosen at install time (`local`, `client`, `server`), described in §10
and in [DESIGN-PHASE1 §13c](docs/DESIGN-PHASE1.md#13c-centralized-tier). Analytics, GitLab and
JetBrains from the phase 5 row are not started. At the end of that work the suite is 1 137
passed, 0 failed, 80 ignored on macOS (the 6 ignored before it, 73 tests that need a real
Postgres, and the server load test); the Postgres tests pass against PostgreSQL 16.

Phase 3 as written in that table remains unbuilt, and §2's Repowise entry is the argument for
leaving it that way.

**Running log, 2026-10-31: `engram run`, `engram rewind` and the conversation fork.** Not a phase
in the table above, and built before step 7 like the web UI and the tier. It was done on the
branch `feature/run-rewind`, in response to StepBack and `/rewind` (§2, "Newer tools"): `engram
run -- <command>` supervises any command and records it as one intent; `engram rewind` lists a
session's prompts and restores code, conversation or both; the conversation action forks a Claude
Code transcript into a new file. On that branch the suite is **1 587 passed, 0 failed, 94 ignored**
on macOS (measured again for the docs at `a4066ba`, the commit before the docs commit, which changes no code). The
conversation fork is validated against fixtures only. Summarize, Cursor conversation rewind and an
auto-rollback guard are not built. The earlier counts in this section stay as they were written.

**Phase 5 (team sync), as of 2026-10-28.** The 1 137 above was the count when the tier was
finished. On `c787f5e` the suite is **1 138 passed, 0 failed, 82 ignored** on macOS.

| | Status |
|---|---|
| Built and tested | Install modes `local`, `client`, `server` (`engram install`); the laptop outbox and sync thread (metadata only, opt-in per repository); `engram login`, `logout` and `sync ...`; `engram-server` on PostgreSQL 16; sign-in through generic OIDC and GitHub OAuth2; roles admin, member and viewer; the team timeline, intent detail and risky files; the management console (all activity, per-user activity, user management, device revocation, teams, repository enable and disable, audit log); the TLS mode (tested in `tests/tls.rs`) |
| Deployed | Once, as a test, on one Ubuntu 24.04 host: server and client on the same machine, one demo repository, two users from Dex, one device, seven events from two test edits and a checkpoint |
| Partly built | Server-side redaction is a list of literal token prefixes. Company sign-in works by configuration (`[[oidc]]`) and has never been used with a company provider. Teams are created by hand; they cannot come from IdP groups |
| Not built or not done | Company OIDC provider (none chosen). TLS deployed on a network address. Production hosting, server backups and a restore drill, monitoring, an upgrade procedure. Retention and deletion on the server (nothing synced is ever deleted). Audit of console reads. Off-host audit shipping and admin MFA policy. Proxy support on the laptop. A separate migration owner role. Real GitHub login (never exercised). Push latency with a local database (4.8 s p95 through a tunnelled database against a 500 ms target). The two Linux-only tests run on a Linux host. Not exercised on the host: the hourly 403 re-probe with normal timers, the browser-open path of `engram login`, the "list truncated" label in a browser, `systemd-analyze verify` on the units. The test sign-in is weak: both Dex users have a 6-character password equal to the host's root password, and Dex has no rate limiting in that setup. Cleanup left to the owner: `/tmp/engram-deploy` on the Mac (host credentials), the host's `/tmp/engram-rehearsal-*` copies and `/root/engram-central-20261027-1113/`. Any use by a developer, a team or an organisation |
| Not started | Analytics, GitLab, JetBrains (phase 5 row), phases 2 and 4 |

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

**Measured, end to end through the running daemon** (20k-file repository, this machine;
`crates/engram-cli/tests/perf.rs`). Full detail and the two defects the measurements uncovered are
in DESIGN-PHASE1 §13.

| Operation | Target | Measured |
|---|---|---|
| edit burst → snapshot recorded | sub-second | **1.38 s wall clock — over the stated target**; 1.2 s of it is the deliberate debounce, leaving ≈180 ms of work |
| `engram checkpoint` | — | 55 ms |
| restore of 30 files | < 1 s | 304 ms |
| attach, cold full scan | minutes, once | 10.5 s (≈52 s extrapolated to 100k files) |
| capture of a 500-file burst | < 1 s | **≈1.7 s — over budget** |

Two rows miss the sub-second target and both are marked. The burst row misses it on wall clock
only: subtract the 1.2 s debounce that exists to avoid snapshotting a half-written tree and the
work itself is ≈180 ms, comfortably inside budget. Whether the budget should have been written
against wall clock or against work is a question the original table did not ask; the measurement
is reported both ways rather than picking the flattering one.

The 500-file figure is a real miss, and is stated rather than smoothed over. Capture costs roughly one blob plus its
tree path as loose objects per changed file, so a large burst is linear and expensive; writing
fewer objects means packing, and gitoxide cannot yet write a pack index. Recorded as a known
limit, not a plan.

**Release-build comparison, `30b1594` (the build deployed before) against `26f5bf2`** (perf.rs plus
daemon-log timing, 3 to 9 alternating pairs, 2026-10-25):

| Operation | `30b1594` median | `26f5bf2` median | |
|---|---|---|---|
| 30-file burst work, landing during the first import scan of a 20k-file repo | 8 899 ms | 163 ms | the full scan left the watch thread; `30b1594` fails perf.rs's 8 s limit |
| 30-file burst work after that scan, daemon-log timed (−1.2 s debounce) | 64.4 ms | 69.1 ms | +7.3%, slower in 3/3 pairs (README gap L3) |
| 500-file burst, `engram checkpoint` | — | — | within a few percent, mixed directions |
| restore of 500 files | ≈3.7 s | ≈3.8 s | **over the "500-file restore under a second" budget** that perf.rs quotes from DESIGN-PHASE1 §13, on both builds |

The 500-file restore row is a miss that the table above did not show, because it lists only the
30-file restore. The time is spent inside the daemon (`restore.apply ms=3620` and `ms=4120` in
single runs), not in the CLI. Recorded as a known limit.

**Measured for the views** (release build, `crates/engram-cli/tests/perf.rs`, end-to-end CLI wall
clock, slowest of three runs; detail in DESIGN-PHASE1 §13b). On a generated 20 522-file tree with
40 020 import edges, every view command answered inside the 2 s ceiling, and the slowest was
`health --hotspots` at 453 ms. `architecture map --limit 20000` reported `edges_truncated true`
rather than truncating silently. On a 600-file tree with 2 000 commits, the history dimensions took
455–505 ms at the revwalk cap and reported `cap_hit true`. No endpoint got faster across its three
runs, which is what a design with no cache should show.

The capture path was measured before and after the views work on debug builds only. The
`engram checkpoint` median moved from 83 ms to 101 ms and burst-to-snapshot from 1 339 ms to
1 413 ms, with samples that overlap, so the data shows neither a regression nor its absence. A
release run with a concurrent full pass and a concurrent view request has not been made.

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

**Restore is no longer a differentiator on its own.** Added after §2's survey: every major agent
now ships a checkpointer. The defensible claims narrowed to the four in §2, and anything written
about this tool should make those claims rather than "it has undo".

**The adapters are unvalidated.** They have run against fixtures and never against a live Claude
Code or Cursor install. Mitigated by nothing load-bearing depending on them — an adapter that
cannot find its product reports `unavailable` with a reason — but "works with any agent" is not
yet a fact.

*Added 2026-10-28, with the centralized tier (§10).* None of these is mitigated to zero.

**Privacy and oversight.** A `client` install copies prompt text, paths, agent and model names and
restore events to a server where teammates in the same team, and every admin, can read them.
The defaults favour sharing: prompt text is sent unless excluded; excluding it does not remove
paths, agent names or model names; redaction is a list of literal token prefixes, not detection;
nothing synced is deleted; the audit log does not record console reads. The original risk list
protected the developer ("your tool copied my AWS keys into git objects"); this one concerns the
developer being observed. Nothing in the software or the documents provides an employee notice,
and whether employee-monitoring rules apply in a given setting is unknown. Mitigation: sync is
off until a repository is opted in; a committed `engram.toml` can only restrict it; `local` mode
sends nothing.

**Differentiation may erode on the local side.** The recovery pitch depends on a developer
trusting the tool with their working tree. A tool that can also report their prompts to a
manager may be avoided or worked around. Unmeasured; an assumption, not an observation.

**The value of the tier is unproven, and it was built before the bet was tested.** No developer,
team or organisation is on record asking for it; the evidence for it is that it is carefully
built and reviewed, not that anyone needs it. If step 7 shows restore is rarely needed, or
intents do not match what agents did, the team timeline shows a team data that is not useful, at
the cost of a server and a privacy surface. It also raised maintenance: 12 crates, a second
database, an HTTP and TLS stack on both sides, and 215 crates in `engram-server`'s dependency
tree.

**Server security surface.** A network-facing service holds every opted-in user's prompts and
paths. Its host and its admin are trusted (accepted risk A-3 in the build's threat model; the
audit log's immutability rests on database triggers that the table owner can drop). Four low
findings from the security reviews are still open, and the real GitHub login, TLS on a network
address and production hosting are untested. A security review of the server was necessary and
found real defects before release (CASE-STUDIES 8 to 13); it does not make the surface small.
The test deployment's own sign-in is weak: both Dex users have a 6-character password equal to
the host's root password, Dex keeps its keys in memory and has no rate limiting in that setup, and
that password appeared once in a remote command's argument list. The deployment's credentials and
scratch copies (`/tmp/engram-deploy` on the Mac, `/tmp/engram-rehearsal-*` and
`/root/engram-central-20261027-1113/` on the host) are still to be cleaned up by the owner. An
admin MFA policy and a separate migration owner role are not built.

---

## 8. Open questions

- ~~Snapshot retention and garbage collection policy for `refs/intent/*` — unbounded growth is
  a real problem on active repos~~ **Answered.** Three age bands (`hot` / `thin` / `cold`) plus
  `pinned`, with four things retention may never drop: anything a `restore` row references
  (or `engram undo` breaks on a restore the user was told was reversible), anything an
  `intent.before_snapshot_id` points at (or `restore --before` breaks), pinned snapshots, and
  the newest snapshot (the incremental base). Implemented in `engram-store::retention` and
  exposed as `engram gc`, `engram pin`, `engram unpin`. Automatic sweeping is **off by
  default**, controlled by `ENGRAM_GC_INTERVAL_SECS` (0 = off), and when enabled it runs
  `Policy::conservative()` — 30 d / 90 d, strictly weaker than what a manual `engram gc` will
  do, because an unattended process may only delete what nobody could plausibly still want. See
  the note in that module on why a background process that silently deletes a user's history is
  not a trade this tool makes unasked.

  The horizons as built are **14 d / 30 d, not the 48 h / 14 d** first specified: the first month
  of use must never delete something a user could still reach for. "I broke it last Tuesday" has
  to work; "I broke it in March" is a question for git.
- **Restore versus a live agent's context.** A restore the agent did not request invalidates
  everything it believes about the filesystem, and MCP revision 2026-07-28 has no
  server-initiated messages to tell it. Answered by a durable notice queue delivered on the
  agent's next tool call (`schema/0002_notices.sql`), which is the only channel available.
  Delivery is at-least-once, repeats until acknowledged through an `engram_ack_notices` tool, and
  is bounded at three repeats — an agent that has ignored the same warning three times will not
  read the fourth, and the noise starts crowding out the answer. **Server-initiated push was
  rejected** rather than overlooked: revision 2026-07-28 has no such mechanism and the server
  advertises `tools.listChanged: false`, so the agent's next tool call is the only channel that
  exists. A restore the agent itself requested over MCP records no notice, because that caller
  already received the result synchronously. *Correction (G6):* that is the design, and the code
  does not do it. The daemon records every restore as requested by `cli`, so an `engram_restore`
  the agent made does queue a notice, delivered on its next call as news of a restore by "the
  user" ([DESIGN-PHASE1 §9](docs/DESIGN-PHASE1.md#telling-an-agent-the-tree-moved-under-it)).
  *Fixed (G6)* in `acb970b` on `main`: `Call::RestoreApply` carries an
  optional `requested_by`, `engram mcp` sets it to `mcp`, and an approved `engram_restore` now
  records no notice. CLI and web-UI restores still record one.

  Still open: the same problem for *conversation* state, which Engram cannot reach at all —
  the agent's own history lives inside the host, and every in-agent checkpointer rewinds it
  as part of the same operation. That is a real remaining gap, not a solved one, and it is
  **unreachable from outside an agent host** rather than merely unimplemented.
  **Superseded in part (2026-10-31):** for Claude Code sessions only, `engram rewind --conversation`
  now writes a best-effort *copy* of the transcript up to the chosen prompt into a new file and
  prints the command to resume it. It does not rewind the running host, it cannot rebuild the
  model's context or tool state, and it is validated against fixtures only. Cursor conversations
  remain unreachable, because Cursor keeps them in a SQLite store Engram must not write.
- ~~Structural blast radius: how much precision is worth paying for~~ **Answered, by narrowing
  the question.** Three tiers are built and none is the tier this document specified: burst
  co-change, resolved import edges, and symbol-level narrowing, all scoped to "what does this
  restore strand". A call graph, test impact, type resolution ~~and an architecture map~~ are
  rejected rather than deferred — see §4.3 and the Repowise entry in §2. **Superseded in part:**
  an architecture map was built, over import edges and Engram's own edit history (§4.9). A call
  graph, test impact and type resolution stay rejected.
- ~~Whether intent should be a first-class object pushed to the remote (team visibility) or stay
  local-only (privacy, simplicity)~~ **Answered (2026-10-28), as an option rather than either/or.**
  Intents are pushed, with a narrow metadata-only subset, only for repositories opted in per
  clone, only from `client` installs, and a committed `engram.toml` can forbid it or exclude
  prompt text. Prompt text is included by default, which is the privacy-leaning half of the
  question answered towards sharing. Still open, and the owner's: whether the default should be
  `exclude`, who may see prompt text (same team, admins only, or own only), whether console reads
  should be audited, and how long the server keeps anything.
- Is Engram's headline recovery or team oversight? **Added 2026-10-28; open, for the project
  owner.** Both are built. The documents present recovery first because it is what is tested.
- Multi-repo / monorepo boundaries for blast radius
- How to attribute intent when a human edits on top of an agent session mid-burst
- Whether per-test coverage can be obtained cheaply enough across ecosystems to make test
  impact a headline feature rather than a heuristic. **Still unevidenced**, and §4.3 no longer
  depends on the answer.

---

## 9. Next step

~~Write the SQLite schema and the snapshot/restore logic for phase 1 — the piece where design
details actually bite, and small enough to get concrete quickly.~~ **Done**, and so is the rest of
phase 1.

The next step is the one that has been skipped twice: **use it for a week.** Not a feature. The
bet this document opens with — that the painkiller is restore — has not been settled by anything
built so far, and every additional surface built before it is settled makes the eventual answer
more expensive to act on. A web UI and three tiers of blast radius exist; a week of daily use
does not. *Since:* so do the Architecture, Code Health and Knowledge Graph views (§4.9). Step 7 is
still not done.

*Since (2026-10-28):* so does the centralized tier (§10): a server, a database, an identity
integration, an installer, and 53 commits. The sentence above, that every surface built before
the bet is settled makes the answer more expensive to act on, applies to it more than to the
earlier ones. The next step is still step 7. The tier is deployed for test only and should not
be rolled out to a team first.

**Count in the week, in addition to what the README lists:** how many intents came from a live
adapter or MCP and how many sessions had none; whether any restore was needed that `/rewind` or
`git` could not have done; whether capture was noticeable; whether anything was captured that
should have been refused. A proposed rule (an assumption, not a decision): if a week of heavy
agent use has no restore and no case where Engram beat git or the agent's own checkpoint, the
recovery thesis is unproven and the tier should not be rolled out.

**Before any rollout of the tier,** in this order of dependence: a pilot of a few developers in
`client` mode, one real repository each, with the prompt policy decided first; real company
sign-in and real GitHub sign-in; TLS on a real host name; push latency against a local
database; the two Linux-only tests run on Linux; the open low findings closed or accepted
(README Known gaps); server retention, deletion, backup and a restore drill; a decision on
auditing console reads and on who may see prompt text; a written notice to the people observed,
and whatever legal or policy review the organisation needs, which these documents cannot supply.

Known gaps that should be closed on the way, each stated in DESIGN-PHASE1 rather than hidden:
`worktree_cache` is declared and never written, so the stat cache dies with the daemon;
`engram forget --purge` does not exist, so snapshot commits keep dropped commits reachable; and
`extract`, `search`, `policy show` and `gc --repack` are unbuilt.

---

## 10. The centralized tier (running log, 2026-10)

Phase 5's "team sync" was built as an optional tier for hundreds of users, chosen when Engram is
installed. The engineering design, the recorded decisions (#28 onward) and the measurements are in
[DESIGN-PHASE1 §13c](docs/DESIGN-PHASE1.md#13c-centralized-tier); this section states how it
changes the bets above.

- **Restore is still local.** Capture, restore and undo do not depend on the network, and the
  server has no route that could cause a worktree change. §3's single-writer daemon is unchanged;
  sync is a reader of the index on its own thread, and the burst path only checks two atomic flags
  before writing one outbox row in the event's transaction. Release-build capture timing was
  measured before and after (DESIGN-PHASE1 §13c).
- **§4.5's "SQLite, and only SQLite" holds on the laptop.** The server uses PostgreSQL 16, because
  it is a multi-user service with concurrent writers (about 15 writes per second for 500
  developers), not because the laptop store was outgrown. DESIGN-PHASE1 decision #1 is
  unchanged; decision #2's `MetadataSink` seam is now built as the outbox, the wire types and a
  push transport, with no trait.
- **What leaves a laptop is metadata only.** Intents with their prompt text (secret-shaped tokens
  redacted, or withheld per repository), paths, timings, snapshot, restore and undo events, and
  hotspot summaries. Never file contents, diffs or snapshot objects (README, "What is synced and
  what never is"). "Metadata" is not "harmless": the default includes prompt text, withholding
  prompts keeps paths, agent and model names, teammates in a team read each other's prompts, and
  nothing is deleted on the server.
- **New third-party code, by binary.** `engramd` gained `ureq` with rustls (ring) for a blocking
  HTTPS client on its sync thread, plus `nix` and `signal-hook`. The `engram` CLI gained only
  `nix`. `engram-server` uses tokio, axum, hyper-util, rustls, tokio-postgres with deadpool,
  openidconnect and oauth2 over reqwest 0.12. The loopback web UI of §4.9 is unchanged and still
  hand-written.
- **The open bet is the same.** The tier makes the team timeline possible; it does not show that
  restore is the painkiller. Step 7, a week of real use, is still not done.
- **The tier is a second purpose (2026-10-28).** Recovery serves the developer whose work was
  changed; the tier serves someone else, and is closer to oversight than to recovery. It adds no
  recovery feature. The one data link is that restore events with a file-level blast-radius
  summary are synced, so a team can see that someone restored and what it stranded. See the note
  under §2 on the "vitamin, not a painkiller" warning, and the open questions in §8.
