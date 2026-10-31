# Engram — Phase 1 Engineering Design

**Date:** 2026-09-23
**Status:** Draft for review. Steps 1–6 of §17 are built; step 7 is not. Later sections append
corrections rather than rewriting earlier text — the running log of what was believed and then
corrected is the point.
**Reassessed 2026-10-28:** the optional centralized tier (§13c, decisions #28 to #42) added a second
purpose, team visibility, beside recovery. See
[Recorded decision: purpose reassessment](#recorded-decision-purpose-reassessment-2026-10-28).
Statements below that say sync, a server or a remote do not exist are marked superseded where
they occur.
**Extended 2026-10-31:** `engram run`, `engram rewind` and a best-effort Claude Code conversation fork
(§13d, decisions #43 to #61, schema version 7). Statements below that say Engram cannot reach the
conversation are marked superseded where they occur.
**Parent:** [`DESIGN.md`](../DESIGN.md) — problem framing, prior art, phasing
**Diagrams:** [`diagrams/`](diagrams) — mermaid sources for the four embedded below
**Scope:** ~~the phase 1 slice only — daemon, storage, snapshot/restore, burst detection, MCP, CLI.
No UI, no blast radius, no GitHub. Those get their own documents.~~ The scope grew twice without
the documents splitting: a loopback web UI is §13a and restore-scoped blast radius is §6. GitHub
is still absent. Both additions were built out of §17's order, which is recorded there.

---

## 1. What phase 1 has to prove

The parent doc makes a bet: the painkiller is restore, not visualisation, and if restore isn't
magical from a terminal no UI will save it. Phase 1 exists to settle that bet, so it is scoped
to the narrowest thing that can settle it.

**Acceptance criteria.** A developer finishes an agent session that went subtly wrong. Without
reading documentation, and in under ten seconds of wall clock:

1. `engram list` shows the session by its prompt, not by a commit sha.
2. `engram diff <id>` shows what it did.
3. `engram restore --before <id>` puts the working tree back to before it started.
4. Every unrelated change made in that window survives, tracked or not.
5. `engram undo` reverses step 3 exactly.
6. `git log`, `git status -sb` and the current branch are byte-identical before and after,
   except for working-tree content.

Criterion 6 is the trust contract. If any of this tool's operations can surprise someone about
the state of their git repository, nothing else about it matters.

**Non-goals for phase 1.** Symbol graphs, test impact, any UI, GitHub, team sync, Windows,
JetBrains, and anything that pushes to a remote.
*Superseded in part (2026-10-28):* "team sync" and "anything that pushes to a remote" were later
built as the optional centralized tier (§13c). `local` mode, the default, still pushes nothing.
A web UI, symbol-level import narrowing and the three views were also built (§13a, §13b).

---

## 2. Architecture

```
  agents / editors                    engramd (one per machine)                 stores
  ────────────────                    ─────────────────────────                 ──────
  Claude Code ─┐                     ┌──────────────────────────┐
  Cursor ──────┤ MCP (stdio)         │  RpcServer  (UDS)        │
  Kiro ────────┼────────────────────▶│  McpBridge               │      ┌──────────────────┐
  aider ───────┘                     │                          │─────▶│ SQLite (WAL)     │
                                     │  RepoActor per worktree  │      │ index + journal  │
  VS Code ext ─── JSON-RPC ─────────▶│    ├ BurstMachine        │      └──────────────────┘
                                     │    ├ WorktreeCache       │
  engram CLI ──── JSON-RPC ─────────▶│    ├ Snapshotter ────────┼──┐   ┌──────────────────┐
                                     │    └ Restorer            │  └──▶│ git ODB          │
  session logs ── tail ─────────────▶│  AdapterPool             │      │ refs/engram/*    │
                                     │  GcWorker                │      └──────────────────┘
                                     └──────────────────────────┘
```

Three properties do the work:

**One writer.** `engramd` owns the SQLite file and the `refs/engram/*` namespace. Clients never
open either; they speak JSON-RPC. This is why a single-writer embedded database is the right
storage engine rather than a limitation to route around.

**One actor per worktree.** A `RepoActor` is a single Tokio task owning its burst state machine
and worktree cache outright. No locks, no shared mutable state between repos, and a panic in one
repo cannot corrupt another. Expensive work (hashing, blob writes) is dispatched to a bounded
blocking pool; the actor stays responsive.

**Git is the store, SQLite is the index.** Content lives in the repository's own object database
as ordinary commits, trees and blobs. SQLite holds everything you'd want to query — intents,
bursts, per-file deltas, the journal — none of which is efficiently answerable by walking trees.
If Engram is deleted tomorrow, `git log refs/engram/snapshot/*` still works and the data is
still there.

### What the diagram above leaves out, as built

Three things arrived after it was drawn: the loopback HTTP server and its embedded page (§13a),
the import-edge refresh that runs off the same burst completion (`engramd::imports`, §6), and a
ninth crate, `engram-graph`, to hold the scanner (§12). The daemon is still the only writer and
the actor-per-worktree shape is unchanged.

Two more arrived with the Architecture, Code Health and Knowledge Graph views (§13b). The first is
`engramd::views`, a composition layer inside the daemon that answers each view request on demand,
inside the request, and reports what it derived in a ledger. It has no thread, no cache and no
table of its own. The second is that the full import pass no longer runs on the watch thread: it
moved to a one-shot thread per repository (`imports::spawn_full_scan`) and is fenced against the
burst path's incremental refresh by a sequence number (§3, migration 0005).

The crate-level view, including the dependency direction and the three process roles, is in
§12. Source: [`diagrams/architecture.mmd`](diagrams/architecture.mmd).

### Process lifecycle

Launched on demand: the CLI, the extension and the MCP bridge all try to connect to the socket
and, on `ENOENT`/`ECONNREFUSED`, fork the daemon and retry with backoff. A stale socket is
detected by `flock` on a sibling lockfile, not by pinging the socket. Idle timeout: the daemon
exits after 30 minutes with no attached repos, never while a repo is being watched.

### On-disk layout

| Path | Contents |
|---|---|
| `$STATE/engram/engram.db` | the index. `$STATE` = `~/Library/Application Support` (macOS), `$XDG_DATA_HOME` (Linux) |
| `$STATE/engram/daemon.sock` | Unix domain socket. **Must stay under 104 bytes** — macOS `sun_path` limit, and this is a real constraint, not a theoretical one. Measured at 61 bytes on a typical account. Note this rules out the `directories` crate's default reverse-DNS naming, which would spend 11 bytes on `dev.engram.engram` for no benefit |
| `$STATE/engram/daemon.lock` | `flock` holder, PID + version |
| `$CONFIG/engram/config.toml` | machine-wide config and policy |
| `<repo>/engram.toml` | committed, team-shared policy. May only *narrow* capture (see §5) |
| `<repo>/.git/engram/local.toml` | per-clone overrides, uncommitted |
| `<repo>/.git/engram/tmp/` | staging for atomic restore writes — same filesystem, so `rename(2)` is atomic |

The index is per machine, not per repository, so `engram list` can answer across repos and so
state survives `git clean -xfd`. Repos are identified by realpath and re-attached by root commit
sha when a directory is moved.

---

## 3. Data model

DDL: [`schema/0001_init.sql`](../schema/0001_init.sql). Exercised by
[`schema/smoke_0001.sql`](../schema/smoke_0001.sql), which doubles as executable documentation of
the write order.

Four concepts, deliberately distinct:

| | Meaning | Lifetime |
|---|---|---|
| **intent** | what a human recognises — "add rate limiting" | spans many bursts |
| **burst** | one settled group of filesystem writes | seconds |
| **snapshot** | a git commit capturing the worktree at an instant | permanent until GC |
| **file_change** | one path's delta within a burst | with its burst |

The common mistake is collapsing intent and snapshot into one object. They have different
cardinalities (an intent has many snapshots), different confidence (a snapshot is a fact, an
intent is often an inference), and different privacy weight (a snapshot holds code the user
already has; an intent holds prompt text they may not want stored at all).

`file_change` is redundant with the git trees on purpose. "What happened to `src/auth.rs` and
which intent did it" must be one index scan, not a walk over a thousand tree pairs. Measured at
sub-millisecond for an exact path against 200k rows.

**Measured baseline** (this machine, 100k cache rows / 5k intents / 20k bursts / 200k file changes):

| Query | Time |
|---|---|
| persist a 30-path burst | 3 ms |
| timeline page, 50 newest, with rollups | 4 ms (1 ms LIMIT-first) |
| cursor page at depth 4000 | 1 ms, flat |
| per-file history, exact path | < 1 ms |
| FTS over 5k prompts | 7 ms |
| cold scan, persist 100k cache rows | 325 ms |
| **unbounded timeline view over 5k intents** | **138 ms — forbidden, see below** |

Storage is 3 ms of the 100 ms snapshot budget. The hot path is bound by hashing file bytes, so
optimisation effort belongs there, not in the database.

**One hard rule from that table:** the RPC layer must never select from `timeline_intent`
without a `LIMIT`. Its rollups are per-row, so cost is linear in rows returned and unbounded
selects degrade without bound as history grows. Paginate on `started_at < cursor`, never
`OFFSET`.

### What migrations 0002 to 0004 added

This section documented migration 0001 only. The schema is now at `SCHEMA_VERSION = 4`, and the
three later migrations each exist because a feature needed a fact the four original concepts could
not hold.

*Correction:* the schema is now at `SCHEMA_VERSION = 5`. Migration 0005 is described below, under
"What migration 0005 added".

| Migration | Adds | Because |
|---|---|---|
| `0002_notices.sql` | `agent_notice` | A restore the agent did not request has to survive the process that performed it. Held in memory, the fact dies with the short-lived `engram mcp` child (§9) |
| `0003_imports.sql` | `file_import`, `file_import_scan` | File-level import edges, and the coverage record that distinguishes "a leaf module" from "a language nobody scanned" (§6) |
| `0004_import_symbols.sql` | `file_import.symbols` | Which names an importer brings in, so a warning can narrow to the symbols a restore actually changed (§6) |

Three details in those tables are load-bearing rather than incidental:

- **`file_import_scan.blob_sha`** is what makes the per-burst refresh nearly free: an unchanged
  blob needs no rescan. Without the table at all, a file with no imports would be
  indistinguishable from a file that was never looked at, and "no dependencies found" would be a
  claim the data cannot support.
- **`file_import.symbols` NULL and empty string both mean "could not tell", never "none".** A
  glob import, a namespace import, a bare module import and every Go package import land here,
  and a reader must keep the whole-file warning. Being unable to refine must never look like
  being able to clear.
- **`agent_notice.delivery_count`** is the enforcement mechanism for at-least-once delivery, and
  the cap of three lives in the server rather than the schema.

#### What migration 0005 added

| Migration | Adds | Because |
|---|---|---|
| `0005_scan_version.sql` | `file_import_scan.scanner`, `file_import_scan.derived_seq`, `meta.derive_seq` | The memo has to know which scanner produced a row, and the fenced full pass needs an order that a clock cannot give |

The memo used to key on `blob_sha` alone, so an Engram upgrade that improved edge extraction never
re-derived edges for a file whose content had not changed. `scanner` records the
`engram_graph::SCANNER_VERSION` that derived each row, and the freshness test now needs both the
blob and the scanner to match. Both new columns are `INTEGER NOT NULL DEFAULT 0`, so every row an
upgrade inherits reads as older than any scanner this build ships, and the next full pass
re-derives it once. `derived_seq` is allocated from `meta.derive_seq` inside the write
transaction. The full pass writes or prunes a row only if the row is older than the sequence the
pass took before it read anything, so a burst's fresher row is never overwritten by a pass that
started earlier. A sequence was chosen over a timestamp because ordering is the correctness
mechanism and a wall clock can step backwards. The case study "The scan memo never re-derived
after an upgrade" in [`CASE-STUDIES.md`](CASE-STUDIES.md) has the history; §13b has the recorded
decision.

#### Known gap: `worktree_cache` is declared and never written

The table exists in 0001 and nothing inserts into it. `engram-git`'s production cache is in-memory
(`crates/engram-git/src/cache.rs`), so the stat cache is **lost on every daemon restart** and the
first capture after a start re-hashes what it touches. §4 describes the cache as the thing that
makes unchanged files free "forever"; across a restart that is currently false. Recorded here
rather than in a backlog, because a schema table with no writer is exactly the kind of thing a
reader would otherwise assume works.

#### Entity relationships at version 7

Source: [`diagrams/schema-er.mmd`](diagrams/schema-er.mmd). `intent.before_snapshot_id` carries no
foreign key on purpose — §8 explains why retention has to protect it by rule instead.

This heading said "at version 4" until migration 0005. The diagram was updated in place: what
changed from version 4 is `file_import_scan.scanner`, `file_import_scan.derived_seq`, and the
`derive_seq` key in `meta`.
*Updated 2026-10-28:* the heading now says version 6. The diagram gained `sync_config`, `sync_repo`,
`sync_outbox` and `sync_view_summary`, `repo.watch_error` and the restore columns `op`, `scope` and
`intent_id` from migration 0006 (§13c).

*Updated 2026-10-31:* the heading now says version 7. The diagram gained the `run` table from
migration 0007 (§13d); nothing else in it changed.

*Correction:* checked column by column against `schema/0001_init.sql` later, five attribute names
in the diagram were not the columns' names, and they were renamed in place: `intent.attribution`
is `intent.source` (attribution is a `burst` column, now shown there), `snapshot.pinned` is
`pinned_at` beside `retention_class`, `file_change.change` is `change_kind`, `journal.event` is
`op`, and `restore.requester` is `requested_by`.

```mermaid
erDiagram
    repo ||--o{ intent : "repo_id"
    repo ||--o{ snapshot : "repo_id"
    repo ||--o{ burst : "repo_id"
    repo ||--o{ file_change : "repo_id"
    repo ||--o{ restore : "repo_id"
    repo ||--o{ worktree_cache : "repo_id"
    repo ||--o{ journal : "repo_id"
    repo ||--o{ adapter_cursor : "repo_id"
    repo ||--o{ agent_notice : "repo_id"
    repo ||--o{ file_import : "repo_id"
    repo ||--o{ file_import_scan : "repo_id"
    repo ||--o| sync_repo : "repo_id"
    repo ||--o{ sync_outbox : "repo_id"
    repo ||--o{ sync_view_summary : "repo_id"

    repo ||--o{ run : "repo_id"
    intent ||--o| run : "intent_id"
    run }o--o| snapshot : "end_snapshot_id (ON DELETE SET NULL)"
    intent ||--o{ burst : "intent_id"
    intent }o--o| snapshot : "before_snapshot_id (no FK)"
    burst ||--o{ file_change : "burst_id"
    burst }o--o| burst : "continues_burst_id"
    burst }o--o| snapshot : "snapshot_id, before_snapshot_id"
    snapshot ||--o{ snapshot_omission : "snapshot_id"
    snapshot ||--o{ restore : "target_snapshot_id, pre_restore_snapshot_id"
    restore ||--o{ restore_op : "restore_id"
    restore }o--o| restore : "undoes_restore_id"

    meta {
        TEXT key PK "includes derive_seq, seeded by migration 0005"
        TEXT value
    }
    repo {
        TEXT id PK
        TEXT root_path
        TEXT git_dir
        TEXT common_dir
        TEXT policy_json
        TEXT policy_hash
        TEXT watch_error "migration 0006"
    }
    intent {
        TEXT id PK
        TEXT repo_id FK
        TEXT title
        TEXT source
        INTEGER confidence
        TEXT before_snapshot_id "restore --before resolves this"
    }
    run {
        TEXT intent_id PK, FK "migration 0007: one row per engram run"
        TEXT repo_id FK
        INTEGER started_at "child lifetime"
        INTEGER ended_at
        INTEGER window_start "read before the start scan"
        INTEGER window_end "read after the end scan; NULL while running"
        INTEGER last_seen_at "heartbeat"
        TEXT state "running, exited, signaled, not_started, abandoned"
        INTEGER exit_code
        INTEGER exit_signal
        TEXT argv0 "redacted"
        INTEGER argc
        TEXT cwd_rel
        TEXT end_snapshot_id FK
        INTEGER end_exact "0 when abandoned"
        INTEGER changed_paths
        TEXT agent_family "claude_code or NULL"
        TEXT args_json "NULL unless --record-args; local only"
    }
    snapshot {
        TEXT id PK
        TEXT repo_id FK
        TEXT commit_sha
        TEXT tree_sha
        TEXT ref_name "refs/engram/snapshot/ULID"
        TEXT kind
        TEXT fidelity
        TEXT retention_class "hot, thin, cold, pinned"
        INTEGER pinned_at
    }
    snapshot_omission {
        TEXT snapshot_id PK, FK
        TEXT path PK
        TEXT reason
    }
    burst {
        TEXT id PK
        TEXT repo_id FK
        TEXT intent_id FK
        TEXT snapshot_id FK
        TEXT before_snapshot_id FK
        TEXT continues_burst_id FK
        TEXT attribution
        TEXT close_reason
    }
    file_change {
        TEXT burst_id PK, FK
        TEXT path PK
        TEXT repo_id FK
        TEXT change_kind
        TEXT origin "editor_save vs fs_write"
    }
    journal {
        INTEGER seq PK
        TEXT repo_id FK
        TEXT op
    }
    restore {
        TEXT id PK
        TEXT repo_id FK
        TEXT target_snapshot_id FK
        TEXT pre_restore_snapshot_id FK "NOT NULL: restores are always undoable"
        TEXT undoes_restore_id FK "what makes redo possible"
        TEXT state
        TEXT requested_by "cli, extension, mcp, hook"
        TEXT op "migration 0006: restore, undo, redo"
        TEXT scope "migration 0006: before_intent, intent, snapshot, paths"
        TEXT intent_id "migration 0006"
    }
    restore_op {
        TEXT restore_id PK, FK
        INTEGER seq PK
        TEXT path "the undo scope"
        TEXT op
    }
    worktree_cache {
        TEXT repo_id PK, FK
        TEXT path PK
        TEXT blob_sha
        TEXT entry_kind "declared, never written"
    }
    adapter_cursor {
        TEXT adapter PK
        TEXT source_path PK
        TEXT repo_id FK
        INTEGER byte_offset
        TEXT head_checksum "hash plus its own prefix length"
    }
    intent_fts {
        TEXT title "FTS5; engram search not built"
        TEXT body
    }
    agent_notice {
        TEXT id PK
        TEXT repo_id FK
        TEXT kind "restore, undo, redo, gc"
        TEXT subject_id
        TEXT message
        TEXT payload_json
        INTEGER delivery_count "repeats until acked, capped at 3"
        INTEGER acknowledged_at
    }
    file_import {
        TEXT repo_id PK, FK
        TEXT from_path PK
        TEXT to_path PK
        TEXT lang "rust, python, typescript, go"
        TEXT how "relative, module_decl, rooted, package"
        INTEGER confidence
        TEXT symbols "migration 0004; NULL means cannot tell"
    }
    file_import_scan {
        TEXT repo_id PK, FK
        TEXT path PK
        TEXT lang
        TEXT blob_sha "unchanged blob needs no rescan"
        INTEGER edges
        INTEGER scanner "SCANNER_VERSION that derived the row; 0 = before 0005"
        INTEGER derived_seq "pass order, from meta.derive_seq"
    }
    sync_config {
        INTEGER id PK "singleton row"
        TEXT mode "local or client; no row means local"
        TEXT server_url
        TEXT identity "display only"
        TEXT token_state "none, ok, rejected"
        TEXT last_error_class "transient, misconfigured, device_rejected"
    }
    sync_repo {
        TEXT repo_id PK, FK
        INTEGER enabled "opt-in per repository; default off"
        TEXT prompts "include (the default) or exclude"
        INTEGER enabled_at "older events are never pushed"
        TEXT server_state "ok, disabled, forbidden"
        INTEGER gap_count
    }
    sync_outbox {
        INTEGER seq PK
        TEXT repo_id FK
        TEXT kind "intent, burst, snapshot, restore, view_summary"
        TEXT subject_id "ULID of the local row; payload built at push time"
        TEXT state "pending or dead"
        INTEGER touch "bumped when a later change folds in"
    }
    sync_view_summary {
        TEXT id PK
        TEXT repo_id FK
        INTEGER computed_at
        TEXT payload_json "hotspot summary, redacted at push"
    }
```

---

## 4. Snapshots

### Ref layout

One ref per snapshot: `refs/engram/snapshot/<ulid>`. ULIDs sort lexicographically in time order,
so the ref listing is chronological for free.

The snapshot commit's **parent is HEAD at capture time**. That link is load-bearing three ways:
it keeps the base commit permanently reachable so a restore target cannot be GC'd out from under
us; it makes `git diff refs/engram/snapshot/<id> HEAD` work with stock git; and it means
deleting one snapshot ref frees exactly that snapshot's objects and nothing else, which is what
makes retention (§8) tractable.

Rejected alternative: a single linear oplog chain with `refs/engram/oplog` at the tip. It gives
one GC anchor and a readable `git log`, but ancestors can't be dropped without rewriting every
descendant commit, which turns routine retention into a history rewrite that invalidates every
sha stored in SQLite. Ref-per-snapshot trades a larger `packed-refs` file for trivial deletion.
That's the right trade, and the ref count is bounded by the retention policy anyway.

Commit metadata carries enough to reconstruct everything without the database:

```
engram: burst 01JB0X8F2K9QWERTYUIOPASDFG

Intent: add rate limiting to the public API
Intent-Id: 01JI0X8F2K9QWERTYUIOPASDFG
Kind: burst
Fidelity: incremental
Repo-State: clean
Agent: claude-code/claude-opus-5
Empty-Dir: src/generated
Omitted: .env.local (denied_sensitive builtin:dotenv)
Filters-Bypassed: true
```

`Empty-Dir` exists because git trees cannot represent empty directories and agents create them.
Without this trailer, restore silently loses them.

Committer is always `Engram <engram@localhost>`, never the user's git identity — these must be
unmistakably not the user's commits. Author is the agent when known, so `git log --author` works.
Author date is burst open, commit date is burst close.

### Incremental tree construction

This is where the sub-second budget is won or lost. Building a tree by walking 100k files costs
seconds; we need tens of milliseconds.

```
snapshot(burst) =
  base   := tree of the previous snapshot            (already in the ODB, nothing to read)
  paths  := coalesced path set from the burst        (typically 1..50)
  for each path:
      stat it
      cache hit (size, mtime_ns, ctime_ns, ino, dev unchanged, and not racily-clean)?
          -> reuse cached blob_sha, zero I/O
      else -> read, hash, write blob if absent, update cache
  tree   := edit `base`, upserting only those paths  (gix-object tree editor)
  commit := { tree, parent: HEAD, trailers }
  ref    := refs/engram/snapshot/<ulid>              (one ref transaction)
```

Cost is O(changed paths × tree depth), independent of repository size. Unchanged files are free
*forever*, across branches and commits, because the cache key is stat identity and the dedup key
is the blob sha — the same insight the parent doc applies to symbol tables in §4.3.

Racily-clean handling is copied from git's index: an entry whose mtime is not strictly older
than the last scan timestamp cannot be trusted and must be re-hashed. Skipping this is the
classic source of "the tool lost my edit" bugs.

`fidelity` records which path produced a snapshot. `full` means a complete scan, `incremental`
means previous-tree-plus-mutations and is therefore only as correct as the watcher was complete.
A full rescan is forced — and `needs_full_scan` set — on daemon start, HEAD movement, watcher
overflow, and policy change. A reconciling `boundary` snapshot follows each rescan, so any
divergence becomes visible rather than silently inherited.

### Filters are bypassed, deliberately

Engram captures **raw working-tree bytes**. No clean filters, no CRLF conversion, no LFS
smudge/clean. Restore writes those same bytes back, so snapshot→restore is byte-exact, which is
the property that actually matters.

Consequence: for repositories using `.gitattributes` filters, a snapshot blob may differ from
what `git add` would have stored for the same file, so `git diff <snapshot> HEAD` can show
spurious changes. We detect this at capture time and set `filters_bypassed`, and the
snapshot↔snapshot diffs the product actually shows are unaffected because both sides use the same
convention. Byte-exact restore beats interoperability with `git checkout` here, but it's a real
limitation and `engram doctor` should say so on affected repos.

This also happens to sidestep a gitoxide gap: worktree checkout with clean/smudge conversion is
not implemented there, and we don't need it.

### Entry kinds

| Kind | Handling |
|---|---|
| regular file | blob, mode `0100644` / `0100755` |
| symlink | blob containing the target, mode `0120000`. Never followed |
| submodule | gitlink, mode `0160000`, commit sha recorded, never recursed. A dirty submodule is an omission, not a silent truncation |
| fifo, socket, device | omitted, `not_captured_kind` |
| empty directory | `Empty-Dir` trailer |

---

## 5. Capture policy and secret safety

The parent doc is blunt about this: "your tool copied my AWS keys into git objects" is
unrecoverable reputationally. So the policy is default-deny and the mechanism is visible.

**Tiers.** `tracked` | `tracked_plus_untracked` (default) | `plus_ignored_allowlist`.

The default captures files git already tracks plus untracked files that are *not* gitignored.
That covers the gap `doover` exists for — agent-created files git never saw — without wandering
into `node_modules` and `.env` territory, which is where both the bulk and the secrets live.
Ignored files require an explicit allowlist.

**Builtin deny rules**, applied to untracked and ignored candidates:

```toml
[capture]
tier = "tracked_plus_untracked"
max_file_bytes = 2_097_152
secret_scan = true          # newly-seen untracked files under 256 KiB

deny = [
  ".env", ".env.*", "!.env.example",
  "*.pem", "*.key", "*.p12", "*.pfx", "*.jks", "*.keystore",
  "id_rsa*", "id_ecdsa*", "id_ed25519*",
  ".npmrc", ".pypirc", ".netrc", ".git-credentials",
  "**/credentials", "**/.aws/**", "**/.ssh/**",
  "*.tfstate", "*.tfstate.backup",       # terraform state holds plaintext secrets
  "**/.terraform/**",
  "secrets.*", "*secret*.json", "*.sqlite", "*.db",
  ".git/**", "node_modules/**", "target/**", ".venv/**", "__pycache__/**",
  "dist/**", "build/**", ".next/**", ".turbo/**",
]
```

**Union-only widening.** A repo-committed `engram.toml` may *add* deny rules. It can never
remove a builtin one. Otherwise a compromised or careless repository config becomes an
exfiltration vector for everyone who clones it. Precedence for everything else is
builtin < global < repo < local < CLI flag; for `deny` it is union at every level.

**Secret scan.** Newly-seen untracked files under 256 KiB get a small pattern set — PEM private
key headers, `AKIA[0-9A-Z]{16}`, `ghp_`/`github_pat_`, `xoxb-`, `sk-`, JWT shape, high-entropy
assignments. A hit omits the file with reason `secret_scan_hit`. Only on first sight, so the cost
is bounded and steady-state capture is unaffected.

**Omission is recorded, never silent.** Every refusal writes a `snapshot_omission` row and an
`Omitted:` commit trailer. A restore from a snapshot with omissions prints what it cannot give
back, because the failure mode that destroys trust isn't refusing to capture a file — it's
letting someone believe a restore was complete when it wasn't.

`engram policy explain <path>` prints which rule decided, at which precedence level. Users need
to be able to interrogate this without reading source.

---

## 6. Restore

### Contract

- Never touches HEAD, branches, the index, the stash, reflog, or any ref outside `refs/engram/*`.
- Always preceded by its own snapshot. Enforced by `NOT NULL` on
  `restore.pre_restore_snapshot_id` — the storage layer refuses an un-undoable restore, so no
  future code path can regress it.
- Crash-recoverable, never half-applied without a record.
- Modifies the working tree only.

A consequence worth documenting loudly: after a restore, `git status` shows the restored content
as uncommitted modifications relative to HEAD. That is correct and intended. The tool moves
files, the user decides what to do with git.

### Algorithm

```
restore(target, path_filter):
  1  guard: refuse if repo_state != clean (merge/rebase/cherry-pick/bisect/am in progress)
            unless --force. Mid-operation worktrees are not safely rewritable.
  2  guard: every target path must normalise inside the worktree root. Reject traversal,
            reject writing through a symlink whose resolved parent escapes the root.
  3  suspend the watcher for this repo, recording the expected path set
  4  pre := snapshot(kind=pre_restore, fidelity=full)      -- fail here, abort everything
  5  plan := diff(current_worktree_tree, target_tree) ∩ path_filter
            -> ordered ops: mkdir, write, chmod, symlink, delete, rmdir-if-empty
  6  persist restore + restore_op rows, state=planned, and COMMIT before touching disk
  7  state := applying
  8  for each op:  write to .git/engram/tmp/<rand>, fsync, rename(2) into place
                   mark restore_op applied
  9  state := applied;  journal restore_commit
 10  resume watcher, discard events matching the expected set, force reconcile
```

Step 6 before step 8 is the whole crash story. If the daemon dies at op 200 of 500, startup finds
a restore in `applying`, and the op table plus the pre-restore snapshot are enough to either
finish forward or reverse cleanly. The user is asked which; neither option loses data.

Step 3 and step 10 exist so a restore isn't re-captured as a mysterious unattributed burst,
which would be both confusing and a slow infinite-ish loop of snapshots.

Per-file writes are atomic via `rename(2)` on the same filesystem. Whole-operation atomicity
across files is not achievable on a POSIX filesystem, so the design pursues recoverability
instead of pretending otherwise.

### The whole lifecycle, capture through undo

Source: [`diagrams/snapshot-restore-lifecycle.mmd`](diagrams/snapshot-restore-lifecycle.mmd). The
dashed box is the contract: everything in it is untouched by every operation above.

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

### Surface

| Command | Behaviour |
|---|---|
| `engram restore <snapshot>` | whole worktree to that snapshot |
| `engram restore --before <intent>` | to `intent.before_snapshot_id` — the headline operation |
| `engram restore <id> --paths <glob>...` | partial. "undo what it did to auth.rs, keep the rest" |
| `engram restore <id> --dry-run` | print the plan, touch nothing. Default for anything over 200 ops |
| `engram undo` | reverse the last restore, scoped to the paths it wrote. Itself snapshotted, so undo/redo composes |
| `engram redo` | re-apply the restore the last undo reversed |
| `engram extract <id> --into <dir>` | **not built.** materialise a snapshot elsewhere — the safety valve for "I just want to look" |

*Correction:* `--paths` takes exact paths, not globs, one per flag (`--paths a --paths b`). The
filter is a set of exact relative paths (`path_filter`, `crates/engramd/src/engine.rs`), so
`--paths 'src/*.ts'` matches nothing and the plan reports "Nothing to restore". `--dry-run` is not a
default: a plan over 200 operations (`CONFIRM_THRESHOLD`, `crates/engram-git/src/restore.rs`) asks
for confirmation instead, and refuses on a non-terminal stdin without `--yes`. The full scope rules,
including `restore <intent>` without `--before`, are in §13 under "What step 6 changed about restore
semantics".

#### `undo` is path-scoped, and that is a correction

This table originally said undo works "via its pre-image", and the first implementation read that
as a whole-worktree restore to it. That is wrong in a way that destroys user data. The pre-image is
captured immediately *before* the restore, so it predates anything created *after* it — undo
therefore deleted work done in between. It is the same failure that once removed an unrelated notes
file through `restore --before`, in a different code path, which is the sign it was a
misunderstanding of the operation rather than a slip.

The correct inverse of a restore is: put back the paths that restore touched, leave everything else
alone. `restore_op` recorded exactly that set before the first operation ran, which is the second
thing that journal turns out to be good for. `redo` recovers its scope the same way, from the
journal of the restore being re-applied, so it can never be wider than what was undone.

`undoes_restore_id` — in the schema since 0001 and never populated — is what makes `redo` possible
at all. An undo records what it reversed, and a redo records that it reversed the undo, so
alternating the two composes indefinitely rather than walking off the end of a stack.

`--paths` is not a nicety. Whole-worktree rollback is a blunt instrument and the common real case
is "the refactor was 80% right".

#### The cost of scoping, and what the plan now says about it

Scoping is what makes an intent restore safe — it is why an unrelated notes file survives — but
it has a consequence that went unreported for too long. If a file *outside* the scope is tightly
coupled to one inside it, the restore leaves the two halves disagreeing. Reverting `auth.rs`
while leaving the `token.rs` written against it is locally correct and globally wrong, and it is
the same shape of defect as the whole-worktree `undo` bug: an operation doing exactly what it
was told and still leaving the tree in a state nobody wanted.

So the plan now carries a `coupled` list: paths the restore will not touch that historically
moved with the ones it will. It appears in `--dry-run`, on the web UI's confirmation dialog and
on the MCP approval prompt — before the answer, because it can change the answer.

**From co-change, not static analysis, and that is a deliberate ceiling.** A call graph is the
obvious source and the wrong first move: getting one right across real languages is an enormous
amount of work, it would be several new parser dependencies, and it introduces a new category of
confident wrongness. `file_change` already records which paths were written in which burst, and
a burst is a *tighter* signal than the commit-level co-change other tools use — it is the files
an agent wrote inside one debounce window, attributed to one declared intent. That data already
exists and nobody else has it at this granularity.

Two filters carry the whole signal, and both are correctness rather than tuning:

- **Bursts above a fan-out ceiling are discarded.** A `cargo fmt` or codegen run touches
  hundreds of files and implies no coupling at all. Left in, one such burst makes every file in
  the repository appear coupled to every other — not a weak signal but a wrong one that drowns
  the real edges.
- **A single co-occurrence is coincidence.** Support is a count of distinct bursts and the floor
  is 2; the risk tiers additionally require 3 before anything is called `high`. This warning
  sits on a confirmation dialog in front of a data-affecting operation, and a warning that fires
  on thin evidence is one people learn to click through.

Restore-origin and scan-origin rows are excluded, or a restore manufactures the coupling that
justifies the next one and the signal feeds on itself.

#### Import edges, added after measuring the co-change signal

Co-change is correlation and cannot be made into anything else. `engram-graph` supplies the
causal half: file-level import edges for Rust, Python, TypeScript/JavaScript and Go, scanned from
source and resolved against a snapshot tree. Stored in `file_import` (migration 0003), refreshed
per file whenever its blob changes, and merged into the same answer.

The two signals are **not averaged**. A file appears for either reason, the basis is stated per
file, and a file that appears for both is the strongest warning available. An importer with no
shared edit history is *added* rather than discarded — that case is the whole point, since
co-change by definition cannot see it.

Three decisions worth recording:

- **No parser.** Finding an import statement is the easy half; resolving one to a file is the
  hard half, and no grammar helps with Rust's two module layouts, Python's package rules,
  TypeScript's `index` fallbacks or Go's module prefix. What makes a scanner safe instead is
  **resolve-or-drop**: an import becomes an edge only if it lands on a path in the tree, so
  mis-scanned lines, commented-out imports, specifiers inside string literals and external
  crates all produce nothing. The expensive failure here is a *wrong* edge, since it would put
  "depends on" in front of a destructive operation; a missing edge costs a warning nobody sees.
- **Scanned from a snapshot tree, not the worktree.** The capture policy is therefore already
  applied — a scanner reading tree blobs cannot open a `.env` the policy refused — there are no
  races, and the tree doubles as the existence check that resolution needs. Re-deciding the
  policy question in a second place is how two answers eventually disagree.
- **Two manifest facts are read**, and only two: Go's `module` line and Cargo's crate names.
  Measured necessity, not completeness — without the Cargo names only 94 of 800 import
  statements in this workspace resolve, because most coupling in a workspace is *between*
  members and `crate::` never reaches it. With them, 184, and files holding unresolvable
  imports drop from 276 to 73 (the remainder being `std`, `gix`, `serde` and friends, correctly
  absent). That 184 is the tier 2 number; symbol narrowing later fixed bare in-crate paths and
  took the same workspace to 194, which is the figure quoted below.

#### Symbol-level narrowing

File-level edges over-warn. A restore of `api.rs` flags every file importing it, but an importer
using `V` is unaffected when the restore only changes `W`. On a confirmation dialog in front of
a destructive operation that is not cosmetic: it is how people learn to click through the warning
that matters.

So each edge records the symbol names the importer brings in (migration 0004), each reverted file
is diffed symbol-by-symbol between the pre-image and the target, and the warning keeps only the
importers that use something the restore actually changes — naming it.

Change detection hashes a **block** per symbol rather than comparing name sets, because editing
the body of `fn thing()` leaves the name exactly where it was while changing everything an
importer depends on. Comments and string contents are stripped first, so churn in either cannot
register, and hashing ignores whitespace so a reformat is not a semantic change.

Three things it refuses to narrow, and each is a case where an absent symbol set means "cannot
tell" rather than "nothing used": an edge with no recorded symbols (a glob, a namespace import,
any Go package import), a reverted file from which no symbols could be extracted (macros,
generated code), and an unreadable blob. **Being unable to refine must never look like being able
to clear**, so every one of those keeps the whole-file warning.

Measured on this workspace: 194 edges, 178 of them carrying symbol names, so 92% are narrowable.

**Explicitly not built:** a general call graph, call-site analysis, type resolution, C4 views, or
an explorable architecture map. The tools that do call graphs well validate against compiler
output, and competing there from here would be years behind on the part hardest to be right
about — the CodeSee bet this document already warns against. What is here is the one narrow
question Engram is uniquely placed to ask: *what does a path-scoped restore strand?*

**Every co-change rendering says "changed together", never "depends on"**, and only an import
edge licenses the stronger word. Engram parses no code beyond import statements and will not
pretend otherwise, for the same reason attribution carries a confidence instead of asserting
authorship. The MCP payload field is `coupled_left_behind` with an explicit `"basis":
"co-change"`, so an agent cannot mistake it for an import graph.

`engram blast-radius <id> --format dot|mermaid` emits the graph as text. The web UI draws the
small case — one restore's scope against the handful of files it strands — as hand-written SVG
in two columns, which keeps the single-file, no-build-step decision in §13a intact. Anything
larger belongs in the user's own tooling, and a layout library would be megabytes of dependency
for a picture that fits in two sorted columns.

#### The three tiers end to end

Source: [`diagrams/blast-radius-tiers.mmd`](diagrams/blast-radius-tiers.mmd). Every box that
narrows the answer has a counterpart that refuses to, and the refusals are the reason the warning
is worth reading.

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

Two numbers from that diagram are worth stating as measured rather than designed. The fan-out
ceiling is **40** paths and minimum support is **2** bursts
(`engram_store::cochange::Options::default`), and `MAX_CANDIDATES` is **2000**: the query
over-fetches to that bound and truncates after sorting, because ranking is by confidence while
the only cheap SQL ordering is by support. Applying the limit in SQL discarded 100%-confidence
couplings before they were ranked at all, which is the defect recorded in §17 step 6b.

Go edges stay file-level. Narrowing a Go package import needs call sites to know which exported
name is used, and call sites are out of scope — so a Go importer keeps the whole-file warning,
correctly.

---

## 7. Burst detection and intent attribution

### Watcher

`notify` per worktree root, with gitignore matching applied **before** debounce accounting so
`node_modules` floods are dropped at the edge rather than buffered. Never recurse into ignored
directories: on Linux that's the difference between working and exhausting
`fs.inotify.max_user_watches`.

`.git/` is excluded from content watching but four paths are watched as *state* signals: `HEAD`,
`index`, `MERGE_HEAD`, `refs/heads/**`. A git command running is a strong intent boundary.

Platform reality: macOS FSEvents is directory-granular and coalesced, so every event requires a
`stat` to learn what actually changed, and `kFSEventStreamEventFlagMustScanSubDirs` means events
were dropped — that flag sets `needs_full_scan` and forces a reconciling scan. Linux inotify
needs per-directory watches and can hit user limits. Both are handled by the same fallback:
degrade to a scan, mark fidelity honestly, never pretend.

### Burst state machine

```
idle ──first qualifying event──▶ open ──quiet 1200ms────────▶ close(quiet)
                                  │
                                  ├─120s elapsed───────────▶ close(max_duration) → open continuation
                                  ├─HEAD/index changed─────▶ close(head_change|index_change)
                                  ├─MCP checkpoint─────────▶ close(declared)
                                  └─shutdown───────────────▶ close(shutdown)
```

Defaults: 1200 ms quiet period, 120 s hard cap. The cap splits a long agent run into a sequence
of linked bursts (`continues_burst_id`) rather than one opaque blob, which keeps restore
granularity usable.

**Every burst close takes a snapshot.** That is what makes "before" cheap: the previous burst's
closing snapshot *is* the pre-state of the next one. No speculative pre-capture needed, and the
100 ms budget is why this is affordable at all.

### Attribution

| Signal | `attribution` | Confidence |
|---|---|---|
| MCP handle passed by the agent | `declared` | 100 |
| FS writer traced to a known agent pid | `process` | 80 |
| Agent hook fired around the burst | `hook` | 75 |
| Session transcript activity overlapped in time | `adapter_window` | 50 |
| Nothing but timing | `heuristic` | 25 |
| No signal | `none` | 0 |

Confidence is stored and surfaced. The UI says "likely Claude Code" at 50, not "Claude Code".
Overclaiming attribution is how a tool like this loses credibility on day one.

Mixed human/agent bursts — the parent doc's open question — are handled at the file level, not
the burst level: `file_change.origin` distinguishes `editor_save` (the IDE extension reported a
save) from `fs_write` (a bare filesystem write with no editor event). That's the best
human-vs-agent discriminator available without kernel tracing, and it is per-path, so a burst
where someone hand-edited one file mid-session records exactly that. The smoke test exercises
this case.

### Adapters

Claude Code (`~/.claude/projects/*.jsonl`), Cursor (`state.vscdb`), aider, Cline, Continue.
Resumable tailing via `adapter_cursor`, with rotation detected by checksumming the first 4 KiB
rather than trusting inode numbers.

Adapters are **best-effort and must never affect correctness**. `parse_failures` increments, a
`degraded` status appears in `engram doctor`, and snapshots keep happening. The formats are
undocumented and will break; the design's response is that nothing load-bearing depends on them.

#### As built

Claude Code and Cursor are implemented, in `engramd::adapters` rather than `engram-intent`:
reading Cursor's state needs a SQLite driver, and `engram-intent` is deliberately
dependency-light. aider, Cline and Continue are not built.

Four things the implementation settled that this section did not:

- **Discovery is by content, not by filename.** Claude Code encodes the project path into a
  directory name by replacing separators with dashes. Reproducing that encoding would be faster
  and would silently miss every session the day it changes, so the adapter reads the `cwd`
  recorded *inside* each transcript and matches on that. A record with no `cwd` is never
  adopted — attributing it to whichever repository happened to be syncing would be a
  fabrication, and confidence 50 does not make a fabrication acceptable.
- **The rotation checksum has to record its own prefix length.** "Checksum the first 4 KiB" does
  not work as stated: for a transcript shorter than the window, appending a line changes the
  region covered, so every append looks like a rotation and the whole file is re-read on every
  sync. Storing the length alongside the hash lets the same prefix be re-hashed later, so an
  append compares equal and a rewrite does not.
- **A prompt is a `type: "user"` record whose `message.content` is a string.** Tool results are
  also `type: "user"` but carry an array of content blocks. Ingesting those turns one task into
  forty intents named `tool_result`.
- **Cursor is read from a copy.** Its databases are WAL-mode and held open by a running editor,
  so the committed data may live in the `-wal` file. The adapter copies the `.vscdb` and both
  sidecars to a temporary directory and reads the copy read-only — it cannot contend with, or
  write to, a live editor's state.

Adapter intents get a `before_snapshot_id` resolved to the nearest snapshot at or before the
session started, so `restore --before` works on them at all. That is an approximation, and the
confidence of 50 on the row is what says so.

**Still unvalidated against a live installation.** Neither `~/.claude` nor Cursor state exists on
this machine; the tests run against fixtures built from published format documentation. An
adapter that cannot find its product reports `unavailable` with a reason, which is how "not
installed" is distinguished from "installed and broken" — but neither has been seen working
against a real agent session.

---

## 8. Retention and GC

Answering the parent doc's first open question. Unbounded `refs/engram/*` growth is a real
problem, and the policy has to be legible enough that users trust what's being deleted.

| Age | Class | Kept |
|---|---|---|
| < 14 d | `hot` | everything |
| < 30 d | `thin` | explicit snapshots, plus the first and last snapshot of each session |
| older | `cold` | explicit snapshots only |
| ever | `pinned` | `engram pin <id>` — never collected |

"Explicit" means someone asked for it by name: `checkpoint`, `manual`, `pre_intent`. Those are the
snapshots a person navigates to. Intermediate `burst` and `boundary` snapshots are the ones that
accumulate in the thousands and that nobody reaches for individually.

#### As built, and where it deviates

The horizons are longer than the table originally specified — 14 d / 30 d rather than 48 h / 14 d.
The reason is that the first month of use must never delete something a user is likely to reach
for. "I broke it last Tuesday" has to work; "I broke it in March" is a question for git. 48 hours
of complete history is not enough to build trust in a tool whose entire pitch is getting work
back.

**Four things retention may never drop.** Each prevents a specific way the tool could lose data
or start lying, and each is a test:

1. **Anything a `restore` row references**, as target or pre-image. "Every restore is undoable" is
   advertised and enforced by `pre_restore_snapshot_id NOT NULL`; collecting a pre-image would
   make `engram undo` fail on a restore the user was told they could reverse.
2. **Anything an `intent.before_snapshot_id` points at.** That column is what
   `restore --before <intent>` resolves, and it carries no foreign key — a delete would leave a
   dangling pointer that only surfaces when someone tries to undo a session.
3. **`pinned`.** The user override exists so "keep this one" is expressible without arguing with
   the policy.
4. **The newest snapshot in the repo.** It is the incremental base the next capture builds on.
   Dropping it silently converts the following burst into a full scan — 101 seconds on a
   100k-file repository, per §13.

**Automatic sweeping is off by default**, which is a deliberate departure from "a nightly idle
sweep". Snapshot deletion is irreversible, and a background process that starts deleting a user's
history after an upgrade is not a trade this tool gets to make unasked. `ENGRAM_GC_INTERVAL_SECS`
turns it on, and when on it uses a policy strictly weaker than the manual one (30 d / 90 d) — an
unattended process may only delete things nobody could plausibly still want. There is a test
asserting the automatic policy never drops something the manual policy keeps.

The `max_store_bytes` budget is not implemented; the cap is on snapshot count instead, because
`repo.bytes_added` is explicitly approximate and thinning against an approximation would be
unpredictable in exactly the wrong direction.

GC deletes the ref **before** the row. A ref with no row is invisible and harmless; a row with no
ref points at objects that may already be gone, and a restore would fail having already told the
user it could proceed. A ref that will not delete leaves its row alone and is reported. It does
**not** run `git gc` on the user's repository — that's their call. The reported figure is "refs
dropped", and every caller says so rather than implying disk was freed.

**A security consequence that must be documented, not buried.** Because snapshot commits parent
onto HEAD-at-capture, they keep otherwise-dropped commits reachable. Someone who rewrites history
to remove a leaked secret will find it still reachable through `refs/engram/*`. That is
straightforwardly a footgun, and it needs `engram forget --purge <path|commit>` plus a prominent
mention in the security docs before any external user touches this.

**Second one, same category.** `git push --mirror` and `git push --all` will publish
`refs/engram/*`, including prompt text and captured untracked files. We cannot prevent this from
inside the tool, so `engram doctor` must warn when a remote's push refspec or mirror
configuration would include the namespace.

---

## 9. MCP server

MCP is the guaranteed intent path; adapters are the best-effort one. `engram mcp` is a stdio
server that is itself a thin client to the daemon, so agents add one command and nothing else.

The current spec revision (2026-07-28) changes the shape of this materially and the design has to
match it:

- **No `initialize` handshake; the protocol is stateless.** The server cannot rely on session
  identity to know which intent is open.
- **Cross-call state uses server-minted handles passed as ordinary tool arguments.** So
  `intent_begin` returns an `intent_id` that the agent passes to subsequent calls. Fallback for
  agents that forget: most recent open intent for this repo whose `actor_pid` is in the caller's
  process ancestry.
- **`server/discover` is mandatory**, advertising supported versions, capabilities and identity.
- **`tools/list` must be deterministically ordered** and carry `ttlMs` + `cacheScope`.
- **Human approval uses the Multi Round-Trip Request pattern** — return
  `InputRequiredResult` with `inputRequests`, and the client retries with `inputResponses`.

| Tool | Notes |
|---|---|
| `engram_intent_begin(title, body?, tags?)` | returns `intent_id`; takes a `pre_intent` snapshot |
| `engram_intent_end(intent_id, outcome)` | closes; sets `ended_at` |
| `engram_checkpoint(intent_id?, label?)` | snapshot now; closes the current burst as `declared` |
| `engram_list_intents(limit, since?)` | paginated, always |
| `engram_diff(id, path?, stat?)` | stat or unified. `stat` produces counts and no text |
| `engram_ack_notices(ids)` | stops a notice repeating. Not gated: it writes one column in Engram's own index and nothing in the repository |
| `engram_restore_plan(id, ...)` | read-only preview. Never gated — looking is safe |
| `engram_restore(...)` | **gated.** Returns `input_required` and requires human approval via MRTR |

That gate is the important line. An agent quietly reverting a developer's work because it decided
its own earlier edit was better is a nightmare scenario, and MRTR gives us a spec-native way to
put a human in the loop instead of inventing one. `extract` and `diff` stay ungated — reading is
safe, writing to someone's working tree is not.

### Telling an agent the tree moved under it

Not in the original design, and the most important thing added after it.

A restore the agent did not request invalidates everything it believes about the filesystem. It
will read from memory, build on work that no longer exists, or re-apply the very change the human
just reverted — so restore ends up fighting the agent whose damage it was undoing, which is worse
than not having restore at all.

There is no channel for this. Revision 2026-07-28 has no server-initiated messages, `discover`
advertises `tools.listChanged: false`, and `engram mcp` is a short-lived stdio child per session,
so nothing in this process reliably outlives the event. What does exist is the agent's **next tool
call**. So:

- The fact is durable and repo-scoped (`schema/0002_notices.sql`), not held in process memory.
- Every successful tool result carries any outstanding notice, with the prose **first in the text
  block**, ahead of the answer. Models read `content` top-down, and a warning that the filesystem
  moved is worth more than the result being waited on.
- Delivery is at-least-once and repeats until acknowledged, bounded at three. Repetition is the
  enforcement — an agent that silently drops one field of one response must not be left with a
  stale picture — and the bound is because an agent that has ignored the same warning three times
  will not read it the fourth, and the noise starts crowding out the answer.
- Notices are recorded for `cli`, `extension` and `hook` requesters, **not** for `mcp`. That caller
  already received the full result synchronously in the same response; telling it again would train
  agents to ignore the field.
- A notice names the affected paths, capped at 50. "Something changed" is not actionable.

*Correction (G6):* the `mcp` exclusion is written and never reached. `apply_to_tree` skips the
notice when `requester == Mcp` (`crates/engramd/src/engine.rs:1939`), but `Call::RestoreApply`
carries no requester, and `restore_apply`, `undo` and `redo` all pass `RestoreRequester::Cli`
(`engine.rs:1782`, `:1824`, `:1872`). An `engram_restore` the agent requests, and the human
approves, is therefore recorded as `requested_by = 'cli'` and does record a notice, which the
agent's next tool call delivers as "The user restored files in this repository since your last
call". Run on the synthetic scratch repository while the diagrams were checked: the approved
`engram_restore` returned no notice, `engram notices` then listed one, the next
`engram_list_intents` carried it, and the `restore` row read `cli|applied|1`. Nothing in the code
records `extension` or `hook` either, since no such client exists. Source of the diagram in
[`USER-GUIDE.md`](USER-GUIDE.md) §12: [`diagrams/mcp-notice-loop.mmd`](diagrams/mcp-notice-loop.mmd).

*Fixed (G6)* in `acb970b`, on `main`; the correction above describes the code
before it. `Call::RestoreApply` gained `#[serde(default)] requested_by:
Option<RestoreRequester>`. `engram mcp` sends `Some(Mcp)`; the CLI and the HTTP route send nothing,
which is recorded as `cli`, and the HTTP route never reads a requester from the request body.
`undo` and `redo` stay `cli`, since MCP has no tool for either. Any local client of the user-only
socket could claim `mcp`, and the only effect would be to suppress a notice to itself. Re-run on a
fresh scratch repository: the approved `engram_restore` applied one file, `engram notices` then
printed "No pending notices", the next `engram_list_intents` carried no `engram_notices`, and the
`restore` row read `mcp|applied|1`. The diagram's MCP branch was redrawn to match.

What this does **not** solve: conversation state. Claude Code's `/rewind`, Cursor's checkpoints and
Copilot CLI's `/undo` all roll back chat history alongside files, and Engram cannot reach inside an
agent host to do that. Telling the agent is strictly weaker than rewinding it, and that remains a
real gap rather than a closed one.
**Superseded in part (2026-10-31):** for Claude Code sessions, `engram rewind --conversation` now
forks the transcript into a new file up to a chosen prompt (§13d). That is a copy written beside the
original, not a rewind of the running host, and it is validated against fixtures only. For Cursor,
and for everything the host keeps outside its transcript, this paragraph still stands.

---

## 10. RPC and CLI

JSON-RPC 2.0, newline-delimited, over the Unix socket. One schema, three consumers: CLI,
extension, MCP bridge. Types are derived from the Rust definitions via `schemars` and emitted as
TypeScript, so the extension cannot drift from the daemon.

Methods mirror the CLI one-to-one — `repo.attach`, `repo.status`, `intent.list`, `intent.get`,
`snapshot.list`, `snapshot.diff`, `snapshot.pin`, `restore.plan`, `restore.apply`, `restore.undo`,
`restore.redo`, `policy.explain`, `gc.run`, `adapter.sync`, `notice.list`, `notice.ack`,
`doctor.run`. Every list method is cursor-paginated with a mandatory server-clamped limit; §3's
measurement is the reason that's a protocol-level rule rather than a client convention.

`Call` carries two independent predicates, not one. `is_mutating` means "can rewrite the user's
files" and drives restore confirmation; `is_destructive` means "destroys recorded history" and is
true only for a real `gc.run`. Folding GC into `is_mutating` would weaken the flag that gates
restore, and treating it as a plain read would let a browser click delete history — the web UI
refuses any destructive call outright, and the route table never builds one.

```
engram init | watch | status | doctor
engram list [--repo R] [--since T] [--limit N] [--json]
engram show <id>
engram diff <id> [--vs <id>] [--path P] [--stat]
engram restore <id> [--before] [--paths G...] [--dry-run] [--yes]
engram undo | redo
engram checkpoint [-m MSG]
engram pin <id> | unpin <id>
engram policy show | explain PATH
engram gc [--dry-run] [--keep-days N] [--thin-days N] [--max N]
engram adapters     # read agent session logs
engram notices      # restores no agent has been told about yet
engram ui [--print]
engram mcp          # stdio MCP server
engram stop

not built: engram extract | forget | search | policy show | watch | gc --repack
```

#### What the surface actually is, checked against the clap definitions

The block above predates three subcommands and is wrong in two places. As built
(`crates/engram-cli/src/main.rs`):

```
engram init | detach | status | doctor | stop
engram list | show <id> | snapshots | diff <id> | checkpoint
engram restore <id> [--before] [--paths G...] [--dry-run] [--yes]
engram undo | redo
engram pin <id> | unpin <id> | gc
engram blast-radius <id>
engram adapters | notices
engram policy explain PATH
engram ui | mcp
```

`snapshots`, `detach` and `blast-radius` were missing from the list. `policy` has only the
`explain` subcommand, so `policy show` belongs in the not-built line where it already is, and
`engram watch` does not exist as a subcommand — `init` attaches and starts watching.

*Superseded in part:* the first block's `list [--since T]` was never built (`list` takes `--limit`
and `--cursor`), and the "as built" block above predates the views and is itself out of date in
three places. It lacks the nine view command forms (below). `--paths G...` should read exact paths,
one per flag (`--paths P [--paths P ...]`), because the filter is a set of exact relative paths and a
glob matches nothing. `restore` also takes `--force` (proceed mid-merge or mid-rebase), and
`blast-radius` takes `--paths`, `--limit` and `--format text|dot|mermaid` as well as an id.

#### The view commands, checked against the clap definitions

As built at `801bc5f` (`crates/engram-cli/src/main.rs`, `ArchitectureCommand`, `Health`, `Graph`):

```
engram architecture map      [--scope files|communities] [--limit N] [--format text|dot|mermaid]
engram architecture coupling [--limit N] [--format text|dot|mermaid]
engram architecture deps     [--kind runtime|dev|build|optional|peer] [--manifest M] [--format text]
engram architecture symbols  [--kind K] [--file SUBSTRING] [--symbol NAME] [--limit N] [--cursor C] [--format text]
engram health [--hotspots | --ownership | --dead-code | --trend]
              [--lens churn|dependents|cochange_fanout|fix_history|ownership] [--window DAYS]
              [--limit N] [--format text|dot|mermaid]
engram graph  [--level repo|module|file|symbol] [--focus file:P|mod:P|sym:P#NAME] [--depth N]
              [--limit N] [--cursor C] [--format text|dot|mermaid]

engramd [--version | --help]
```

Nine forms: four `architecture` subcommands, four `health` dimensions, and `graph`. `deps` and
`symbols` accept `--format` and refuse `dot` and `mermaid` with a reason, as do the three `health`
dimensions other than hotspots. `--json` is bypassed by `--format dot|mermaid`, as on
`blast-radius`. Three flags are accepted and have no effect on some forms (known gap M4, review of
`801bc5f`, README Known gaps): `--window` on `health --dead-code`, `--limit` on `health --trend`, and
`--depth` everywhere except `graph --level file` with a `file:` or `sym:` focus. `--lens` has no
effect on `--format dot|mermaid` (N2). `engramd` takes at most one argument; anything else exits 1
before a path is resolved (§13b).
*Superseded (M4, `50d40e6`):* the three flags are no longer accepted where they have no effect.
Each is refused there, exit 1 (HTTP 400), with a sentence naming where it applies; see "What the
review fixes changed" in §13b. `--lens` with a graph format (N2) is still accepted.

Still not built, and each is a real hole rather than a rounding error:

| Missing | Consequence |
|---|---|
| `engram extract` | no way to look at a snapshot without rewriting the worktree (§6) |
| `engram forget --purge` | a history rewrite cannot remove a secret, because snapshot commits keep the old commits reachable (§8) |
| `engram search` | the FTS5 table in 0001 has no reader; §3's 7 ms measurement is of a query nothing calls |
| `engram policy show` | `explain <path>` answers for one path; there is no way to print the effective policy |
| `engram gc --repack` | GC drops refs and never reclaims disk; every caller says "refs dropped" rather than implying bytes were freed |

**`engram diff` shows content now, which it did not at first.** `DiffResult.unified` was
hard-coded `None` and the counts hard-coded `0`, so the command printed filenames — on a tool
whose central question is "what did the agent change". Unified output lives in
`crates/engram-git/src/textdiff.rs` and does its own tree-to-tree walk rather than reusing the
restore planner, because a `Plan` keeps only the target blob per path and a diff needs both
sides. Three limits are deliberate, since the same output goes into an agent's context window:
binary content is detected and not diffed, per-file and total byte budgets apply, and counts are
produced even when the text is suppressed so `--stat` never depends on the expensive path.

Human-readable by default, `--json` on everything. The CLI is still where most of the value is
reached, so its output quality is a feature rather than polish.

An interactive `engram gc` previews and asks before deleting; `--dry-run` skips to the report and
`--json` is presumed to be a script that knows what it asked for. The preview and the sweep call
the same survey function, so they cannot disagree about what would go.

---

## 11. Concurrency and resource bounds

The parent doc's warning applies: a dev tool that spins laptop fans gets uninstalled regardless
of how good its graphs are.

- **Implemented with OS threads and a mutex, not Tokio.** Every layer below the daemon is
  synchronous (`rusqlite`, `gix`, `notify`), so an async runtime would mean `spawn_blocking`
  around essentially every operation — the same serialization with more machinery and a harder
  failure mode to reason about. SQLite has exactly one writer, so a mutex around the store makes
  that invariant explicit rather than emergent. The lock deliberately does *not* cover hashing or
  tree building, which happen on a repo's own thread, so a cold rescan cannot block `engram list`.
- One thread per attached worktree, one per connection. Connections are few and short-lived —
  a CLI invocation, an editor, an MCP bridge — so a pool would be machinery without a problem.
- Background threads run at low priority: `QOS_CLASS_UTILITY` on macOS, `nice(+10)` plus
  `ionice` idle class on Linux. Foreground RPC work is never deprioritised.
- One writer connection, one `DbWriter` task, batched transactions. Read connections are
  read-only and concurrent under WAL.
- Bounded channels everywhere. Overflow sets `needs_full_scan` and degrades to a scan rather
  than growing memory — the correct failure direction.
- Budgets: idle RSS < 150 MB with five repos attached, idle CPU < 0.5%, cold scan bounded to
  50% of one core.

---

## 12. Crates and dependencies

```
crates/
  engram-core     domain types, ULIDs, policy engine, errors
  engram-store    rusqlite, migrations, queries        (the only module that knows SQL)
  engram-git      gitoxide wrappers: tree build, commit, refs, diff, worktree apply
  engram-graph    import edges: scan, resolve-or-drop, symbol extraction      (added later)
  engram-watch    notify + ignore + BurstMachine
  engram-intent   MCP server, session adapters, attribution
  engram-rpc      JSON-RPC types (schemars) + UDS transport
  engramd         daemon binary, supervisor, config
  engram-cli      `engram` binary, thin client
```

**Nine crates, not eight.** `engram-graph` was added for the import-edge half of the blast radius
(§6) and holds the whole of it: `src/scan.rs` finds import statements, `src/resolve.rs` turns a
specifier into a path in a snapshot tree or discards it, `src/symbols.rs` extracts top-level
declarations and the names an import brings in, and `tests/real_repositories.rs` runs the lot
against real checkouts. It is a separate crate because it depends on `engram-core` and nothing
else — no SQL, no gitoxide, no filesystem — which is what keeps the resolve-or-drop rule testable
without a repository.

*Correction:* "holds the whole of it" describes `engram-graph` before the three views (§13b). It
now also holds the pure analysis those views need: `community.rs` (label propagation),
`levels.rs` (the `repo:`/`mod:`/`file:`/`sym:` node-id grammar and level lifting), `health.rs`
(the composite score and the `NOT_COVERED` list), `entrypoints.rs` (dead-code tiers and the
entry-point rules) and `manifests.rs` (five manifest formats). It still has no SQL, no gitoxide and
no filesystem access. The rest of the views work went into existing crates: `engram-git` gained
`history.rs`, a bounded first-parent revwalk; `engram-store` gained `churn.rs`, the co-change pair
query and `queries::latest_snapshot`; and `engramd::views` composes them. No crate was added, and
the crate count is still nine.
*Superseded (2026-10-28):* the centralized tier added three: `engram-wire`, `engram-sync` and
`engram-server` (§13c). The workspace has twelve crates. `engram-wire` depends on `engram-core`
only; `engram-sync` on `engram-wire` only; `engramd` links both; `engram-server` links
`engram-core` and `engram-wire` only, and `engram-cli` still links `engram-core`, `engram-intent`
and `engram-rpc` only.

The session adapters live in `engramd::adapters`, not `engram-intent` as this list implies:
reading Cursor's state needs a SQLite driver and `engram-intent` is deliberately
dependency-light (§7).

### Dependency direction and process roles

Source: [`diagrams/architecture.mmd`](diagrams/architecture.mmd). Updated in place for the views
work: the `engram-graph`, `engram-git` and `engram-store` labels name what each gained, and the
`engramd::views` node with its three edges is new. Every earlier edge is unchanged.

```mermaid
graph TD
    subgraph roles["process roles on a laptop"]
        CLIBIN["engram CLI<br/>thin JSON-RPC client"]
        MCPBIN["engram mcp<br/>stdio MCP server,<br/>also a thin client"]
        DAEMON["engramd<br/>single writer"]
        VIEWS["engramd::views<br/>composition, on demand, derivation ledger"]
        SYNCT["sync thread (client mode only)<br/>reads the outbox, builds the payload at push time"]
    end

    subgraph crates["library crates"]
        CORE["engram-core<br/>domain types, ULIDs, policy, errors"]
        STORE["engram-store<br/>migrations, queries, journal, retention;<br/>churn, co-change pairs"]
        GIT["engram-git<br/>gitoxide: trees, commits, refs, diff, restore;<br/>bounded history walk"]
        GRAPH["engram-graph<br/>import scan, resolve, symbols;<br/>communities, levels, health, manifests, entry points"]
        WATCH["engram-watch<br/>notify, gitignore, BurstMachine"]
        INTENT["engram-intent<br/>MCP tools, approval, attribution"]
        RPC["engram-rpc<br/>wire types, UDS transport"]
        WIRE["engram-wire<br/>sync wire types: metadata only,<br/>limits, the shared validator"]
        SYNCC["engram-sync<br/>HTTPS transport (ureq + rustls),<br/>device login, backoff; linked only by engramd"]
    end

    subgraph surfaces["external surfaces on a laptop"]
        WT["working tree<br/>files only, never HEAD/index/stash"]
        ODB["git object store<br/>refs/engram/*"]
        DB["SQLite (WAL)<br/>index + journal + sync_outbox (schema v7)"]
        UI["web UI<br/>127.0.0.1 only, token-authenticated"]
    end

    subgraph central["OPTIONAL server tier (install mode server; one per team, not on the laptop)"]
        SERVER["engram-server<br/>tokio + axum; OIDC and GitHub sign-in,<br/>team UI, management console, audit log;<br/>links engram-core and engram-wire only"]
        PG[("PostgreSQL 16<br/>users, devices, events, audit_log")]
        SERVER --> PG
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
    DAEMON --> WIRE
    DAEMON --> SYNCC
    DAEMON --> SYNCT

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
    WIRE --> CORE
    SYNCC --> WIRE
    SERVER --> WIRE
    SERVER --> CORE

    GIT --> ODB
    GIT --> WT
    WATCH --> WT
    STORE --> DB
    DAEMON --> UI
    DB -->|"pending outbox rows"| SYNCT
    SYNCT ==>|"HTTPS push, METADATA ONLY: prompt text (unless excluded), repository-relative paths,<br/>timings, restore events. No file contents, no diffs, no snapshot objects.<br/>Opt-in per repository."| SERVER
    SERVER -.->|"acks and retry hints only;<br/>no route reaches a working tree"| SYNCT
```

Two edges in there look wrong and are not. **`engram-store` depends on `engram-git`** because the
restore journal persists a domain object defined there — persistence living beside the rest of the
persistence beats an adapter layer whose only job is to forward calls. And **`engram-cli` links
neither `engram-store` nor `engram-git`** (outside dev-dependencies): the CLI and the MCP bridge
are thin clients by construction, because a second process that could open the index would be a
second writer.

Verified against gitoxide's current crate status — what we need is supported, with two gaps that
shape the design:

| Need | Status |
|---|---|
| create commit from tree | supported |
| edit trees efficiently and write back | supported — this is the incremental snapshot primitive |
| tree↔tree and tree↔worktree diff, rename tracking | supported |
| loose object streaming write | supported |
| **reftable ref backend** | **not implemented.** Detect `extensions.refStorage=reftable` at attach and fall back to `git update-ref` via subprocess, or refuse with a clear message. Do not discover this at runtime in a user's repo |
| **checkout with clean/smudge conversion** | not implemented — and not needed, since §4 bypasses filters by design |

`rmcp`, the official Rust MCP SDK, targets the 2026-07-28 revision. Pin the version at
implementation time; the protocol moved twice in the last year and this is the fastest-moving
dependency in the tree.

---

## 13. Performance plan

Budgets from the parent doc, plus the ones phase 1 adds:

| Operation | Target | Measured |
|---|---|---|
| Storage: persist a 30-path burst | — | 3 ms |
| Timeline page, 50 newest | p99 < 200 ms | 4 ms |
| **Snapshot of a 30-file burst, 1k-file repo** | < 100 ms | **52 ms** |
| **Snapshot of a 30-file burst, 10k-file repo** | < 100 ms | **70 ms** |
| **Snapshot of a 30-file burst, 100k-file repo** | < 100 ms | **93 ms** |
| Cold scan, 100k files | minutes, once | 102 s (≈1 file/ms) |
| Restore, 500 files | < 1 s | unmeasured |
| Idle RSS, 5 repos | < 150 MB | unmeasured |

### Resolved: the real defect was in the daemon, not the library

The library benchmark had been pointing at the wrong thing. Isolating cost against burst size gave
a clean answer — **linear at ~3.3 ms per changed file**, with a ~3.5 ms floor:

| burst | 1 file | 30 files | 100 files | 500 files |
|---|---|---|---|---|
| time | 6.9 ms | 96 ms | 370 ms | 1.7 s |

That is not tree-size cost, it is loose-object writes: a changed file at depth 4 means writing its
blob plus the trees on its path, so ~3 objects per file at roughly 1 ms each. There is no fsync in
gitoxide's loose-object path, so ~1 ms is simply this filesystem's floor for create-plus-rename. The
growth with repository size in the original table was the benchmark deliberately spreading 30 edits
across 30 separate directories; a realistic burst touches a handful.

**The defect was elsewhere, and far worse.** `Engine::capture` called `capture_full`
unconditionally — beneath a comment claiming it chose incrementally — so every burst on a large
repository triggered a whole-worktree scan and all the incremental machinery built in step 2 went
unused. On a 100k-file corpus that is 101 seconds per burst. `engram checkpoint` and the pre-image
before every restore paid the same cost.

Capture now takes one of three paths, and which one is recorded in `fidelity`:

| Condition | Path | Cost |
|---|---|---|
| `needs_rescan`, or no base tree | full scan | seconds to minutes, rare |
| caller names the changed paths | incremental over those paths | ~3.3 ms per file |
| neither | re-commit the tree already held | microseconds |

The third case is what makes checkpoint and restore usable at scale: between rescans the daemon's
tree *is* its belief about the worktree, maintained by every burst since attach, so no walk is
needed. Its correctness is exactly the correctness of the incremental chain, which is why the rescan
triggers exist and why fidelity is recorded rather than assumed.

One gap that needed closing on the way: a capture can be requested at any moment, including while a
burst is still open, so re-committing the held tree would have missed edits the watcher had seen but
not yet settled. For a pre-restore image that means undo restores the wrong thing. `Watched` now
accumulates a dirty path set as the watcher sees writes, which every capture consumes and which is
restored on failure so nothing is lost.

**Measured end-to-end through the running daemon**, 20k-file repository
(`crates/engram-cli/tests/perf.rs`):

| Operation | Budget | Measured |
|---|---|---|
| edit burst → snapshot recorded | sub-second capture | 1.38 s wall, of which 1.2 s is the deliberate debounce |
| `engram checkpoint` | — | 55 ms |
| restore of 30 files | < 1 s | 304 ms |
| attach, cold full scan | minutes, once | 10.5 s (≈52 s extrapolated to 100k) |

Budgets met. The remaining honest caveat is that a *large* burst — 500 files — costs about 1.7 s
of capture, over the sub-second target. Reducing that means writing fewer objects than one blob
plus its tree path per file, which means packing rather than loose objects, and gitoxide cannot yet
write a pack index. Recorded as a known limit rather than a plan.

### Superseded: why the original measurement was misleading

§4 asserts that incremental capture costs O(changed paths × tree depth), *independent of
repository size*. The benchmark (`crates/engram-git/benches/snapshot.rs`, burst held at 30
files while the repository grows) does not support that as written:

- It **grows with repository size** — 52 → 70 → 93 ms across 1k → 10k → 100k files. Growth is
  strongly sub-linear (100× the files for 1.8× the time), so the design's instinct is
  directionally right, but "independent of repository size" is false and should not be
  repeated until it is earned.
- It sits **at the edge of the 100 ms budget** at 100k files, on a fast laptop, with no
  headroom for a slower machine or a busier one.
- The **52 ms at 1k files is the more informative number.** A 30-file burst in a small
  repository should cost single-digit milliseconds. Expensive when tiny, growing slowly, is the
  signature of fixed per-snapshot overhead rather than tree-size-dependent cost.

Suspects, in the order worth investigating: 30 individual loose-object writes per burst;
`has_object` lookups against an object database that the benchmark grows as it runs; the commit
and ref write; and the fact that the current API opens its ODB view per call rather than
holding one across captures. Likely fixes are batching object writes, reusing a single
`Repository` handle and ODB view, and deferring the commit write — none of which change the
data model, so nothing downstream has to be unpicked.

**Status: open.** Step 3 proceeds because the burst machine and watcher do not depend on
snapshot latency, but this must be resolved before step 4 builds restore on top of it, and
before any claim about sub-second updates is made in public. The component-level measurement
(all-cache-hit captures, and cost versus burst size) was started and not finished.

Harness discipline stands: wire these benchmarks into CI on a fixed runner now, because a
sub-second budget that isn't continuously measured is a sub-second budget you have already
lost.

---

### What step 4 added to the restore design

Three things the implementation established that §6 had left implicit.

**Every operation is idempotent, and recovery depends on it.** A process can die between
writing a file and recording that it did, so the journal is always allowed to be one
operation behind reality. Rather than trying to close that window, every operation is safe to
repeat: deleting an absent path succeeds, writing a file that already holds the target
content is a no-op. Recovery is then free to redo anything it is unsure about, and a test
applies the same plan three times asserting an unchanged result.

**`failed` is an unresolved state, not a finished one.** A restore that failed at operation 3
of 10 left the working tree exactly as half-rewritten as one that was killed; the process
merely lived long enough to say so. The startup scan therefore looks for `planned`,
`applying` *and* `failed` — only `applied` and `rolled_back` mean the worktree is somewhere
the user asked for. `RestoreState` now distinguishes `needs_recovery` (crash states) from
`is_unresolved` (worktree may be partial), because conflating them meant a failed restore was
never reported again.

**Rollback is computed as a fresh diff, not by inverting the operation list.** A partially
applied restore sits somewhere between the pre-image and the target, and an inverted op list
assumes it knows where. Diffing target → pre-image produces a superset of what is needed,
which idempotency makes harmless, whereas an under-approximation would leave the worktree
wrong.

The symlinked-parent guard deserves a note because a string check cannot catch it.
`RelPath` rejects `..` at construction, but a path whose *parent directory is a symlink* —
`escape/` pointing outside the worktree, so writing `escape/victim.txt` lands elsewhere —
passes every textual test. Every intermediate component is therefore verified to be a real
directory, and there is a test that plants such a link over a real directory and asserts the
file outside the worktree is untouched.

### Four daemon bugs found by deploying to a remote host

None of these was reachable from the test suite as it stood, and all four were found within
minutes of installing on a real machine. Recorded because the *kind* of bug is the lesson: each one
was the daemon carrying on while an assumption underneath it had quietly stopped being true.

**`engram stop` did not stop the daemon.** The accept loop blocked until the next connection
arrived, so the shutdown flag went unread. The command reported success and the process lived on —
four orphaned daemons in one run. Fixed with a non-blocking accept and a 50 ms poll.

**A daemon whose socket file was removed ran forever.** One daemon shut down and deleted the
socket; another kept polling `accept()` on its own now-unlinked listener at 20 polls a second,
unreachable by any client, with nothing able to tell it to stop.

**The `flock` single-instance guard was defeatable by `rm`.** `flock` binds to an inode, so
deleting the lock file leaves the holder locked to an unlinked inode while the next daemon creates
a fresh file at the same path and locks *that*. Two processes, each certain it was the only writer
to the index. This was not hypothetical — a cleanup command did exactly this on the deployed host
and produced two live daemons.

**The idle timeout was specified and never implemented.** §2 says the daemon exits after 30 minutes
with no attached repositories. It never exited.

All four now go through `lifecycle::Sentinel`, which re-checks on an interval that the socket and
lock paths still resolve to *this* process's inodes, and that an unattached daemon has not been
idle past its timeout. Two design points worth keeping:

- **Identity, not existence.** Checking that the lock file still exists would not have caught the
  two-daemon case; checking that it is still the same inode does.
- **Losing a resource must not delete its replacement.** Whatever now sits at that path belongs to
  another daemon that is doing nothing wrong, so `SocketLost` and `LockLost` exit *without*
  cleaning up, while `Requested` and `Idle` clean up normally.

A fifth, smaller one: `engram init` printed "Watching <path>" before the watch thread had entered
its loop, so the message could be false and `engram doctor` would immediately contradict it.
`attach` now waits (bounded) for the watcher to actually be running, and says so plainly when it
is not.

### What step 6 changed about restore semantics

Running against a real repository immediately broke acceptance criterion 4 — "every unrelated
change made in that window survives, tracked or not". An unrelated note file was **deleted**,
because `restore --before <intent>` was a whole-worktree restore to the pre-intent snapshot, and
that snapshot predates anything created afterwards. The acceptance test had created such a file
and then never asserted it survived, so the suite was green while the product was wrong. That is
the argument for demoing on real code early, stated as cheaply as it can be.

The two operations now mean different things, deliberately:

| Command | Meaning | Scope |
|---|---|---|
| `engram restore --before <intent>` | undo what that session did | only the paths the intent touched |
| `engram restore <snapshot>` | make the worktree match that snapshot | whole worktree |
| either, with `--paths` | narrow further | exactly those paths |

*Correction:* the table leaves out one form and is loose about another. Checked against
`resolve_tree` and `effective_filter` in `crates/engramd/src/engine.rs`, and run against a synthetic
scratch repository for [`USER-GUIDE.md`](USER-GUIDE.md) §5:

| Command | Target | Scope |
|---|---|---|
| `engram restore <intent>` (no `--before`) | the intent's most recent burst snapshot, its after-state. If that snapshot is gone, the before-snapshot, **with nothing in the output saying the target changed** | only the paths the intent touched |
| any of the three, with `--paths p --paths q` | unchanged | exactly those paths, one per flag; replaces the intent scope rather than narrowing it. A glob is not expanded and matches nothing |

The fallback in the first row is reachable. `engram gc` protects an intent's before-snapshot and
does not protect its burst snapshots, and `burst.snapshot_id` is `ON DELETE SET NULL`
(`schema/0001_init.sql:235`). In the scratch run, `restore <intent> --dry-run` printed "Nothing to
restore" before a `gc --keep-days 0 --thin-days 0` sweep and "Restoring to snapshot 1C6CBEF9" after
it. 1C6CBEF9 is the intent's `pre_intent` snapshot, so the command had quietly become
`restore --before <intent>`. Found while writing the user guide, after the review of `801bc5f`, and
listed in README's Known gaps.

*Correction (G5):* "only the paths the intent touched" has one exception, for `restore <intent>`
without `--before`. When the intent recorded no paths, `effective_filter` returns the whole
worktree (`crates/engramd/src/engine.rs:1364-1374`); with `--before` the scope is empty and nothing
is restored. Run on the synthetic scratch repository while the diagrams were checked: an intent
begun and closed over MCP with no edits in between, then `LATER.txt` written by hand.
`restore --before <intent> --dry-run` printed "Nothing to restore", and `restore <intent> --dry-run`
planned `1 delete` for `LATER.txt`, a file the intent never saw. The diagram's `restore <intent>`
box was updated in place to say so.

*Fixed (G5)* in `5abd3a6`, on `main`; the correction above is superseded. Both
intent forms now refuse an intent that recorded no paths, so the exception is gone and "only the
paths the intent touched" holds without one. The diagram's `restore <intent>` box no longer says
"the whole worktree"; a box shared by both intent forms says they refuse. The rule and the re-run
are under "What the review fixes changed" in §13b.

Source: [`diagrams/restore-decision.mmd`](diagrams/restore-decision.mmd).

```mermaid
graph TD
    START{"What do you want back?"}

    START -->|"undo one agent session or one engram run"| BEFORE["engram restore --before &lt;intent or run&gt;<br/>the intent's before-snapshot,<br/>only the paths that intent touched (for a run: the paths its start and end snapshots differ in,<br/>minus contested ones); other changes are counted and left alone"]
    START -->|"a session's end state"| AFTER["engram restore &lt;intent&gt;<br/>the intent's last burst snapshot, same paths;<br/>falls back to the before-snapshot,<br/>without saying so, once gc has dropped it"]
    START -->|"the whole tree as it was at a moment"| SNAP["engram restore &lt;snapshot&gt;<br/>whole worktree;<br/>deletes files created after that snapshot"]
    START -->|"go back to just before one prompt of a session"| REWIND["engram rewind --session &lt;id&gt; --to &lt;prompt&gt; --code<br/>restore --before over that prompt's files and every later prompt's, after a plan and a confirmation;<br/>--conversation and --both also fork the Claude Code transcript into a new file"]
    START -->|"I just restored and regret it"| UNDO["engram undo<br/>only the paths that restore wrote (restore_op);<br/>files written since are left alone"]
    UNDO -->|"changed my mind again"| REDO["engram redo<br/>re-applies the undone restore, same paths"]

    EMPTY["an intent that recorded no file changes:<br/>both intent forms refuse and change nothing,<br/>and name engram restore &lt;snapshot&gt; for the whole tree"]
    BEFORE -.- EMPTY
    AFTER -.- EMPTY

    PATHS["any of the three restores + --paths p --paths q<br/>exact paths, one per flag, replaces the scope;<br/>a glob matches no path"]
    BEFORE -.- PATHS
    AFTER -.- PATHS
    SNAP -.- PATHS

    LOOK["look first: --dry-run prints the plan and touches nothing;<br/>engram diff &lt;id&gt; · engram blast-radius &lt;id&gt;"]
    START -.- LOOK

    NEVER["never touched by any of these:<br/>your branch · HEAD · staged changes"]
    BEFORE --- NEVER
    AFTER --- NEVER
    SNAP --- NEVER
    UNDO --- NEVER
    REWIND --- NEVER
```

**Mixed authorship: the limitation is real and is surfaced, not hidden.** Burst detection groups
writes by time, so a developer editing alongside an agent lands in the same burst and is
attributed to the agent's intent. §7's answer is `file_change.origin`, and it is now spent:
a path saved from an editor is excluded from an intent-scoped restore. Without an editor
reporting saves every write looks like `fs_write`, so a file written inside the burst window by a
shell command *will* be reverted with the session. The restore plan lists every path it would
touch, `--dry-run` exists, and large plans require confirmation — so the user can see it and
narrow. The IDE extension in phase 2 is what actually closes the gap. There is a test asserting
this behaviour so it cannot change silently.

A second finding worth recording: the intent stays open until `intent_end`, so *everything*
written before then is attributed to it. Correct while an agent is working, wrong the moment it
stops — which makes a well-behaved agent calling `engram_intent_end` load-bearing rather than
merely tidy.

### Two security bugs found by the step 3 pipeline tests

Both were in the seam between components, both would have shipped credentials into the
object database, and neither was reachable by a unit test of any single module. Recorded
because the pattern is more instructive than the fixes.

**A reduced `&self` code path that skipped the expensive checks.** `CapturePolicy::decide`
takes `&self`, but gitignore evaluation and the secret scan need mutable access for their
caches. The first implementation therefore had `decide` fall back to builtin-deny plus the
size gate, with a comment reasoning that this was "correct, just slower". It was not
slower, it was *less safe*: `decide` is the method the snapshotter actually calls, so a full
scan through it captured gitignored files and credential-bearing source. Fixed by moving the
caches behind `RefCell` — memoisation of a logically pure function, which is what they are —
so there is exactly one implementation and `decide` is a projection of it. **The general
lesson: a "degraded but correct" variant of a security check is a security hole with a
reassuring comment on it.**

**A memo that cached the wrong thing.** The secret scanner is documented as running on
first sight only, for cost reasons. It cached *that* a path had been scanned rather than the
*result*. The pipeline evaluates every path exactly twice — once in the watcher to decide
capturability, once in the snapshotter to stage it — so the second evaluation found the memo,
skipped the scan, and wrote the blob. Fixed by caching the verdict: a refusal is sticky
regardless of later content, and a clean result is keyed on stat identity so a file that
becomes a secret after first sight is still caught. Both directions fail closed.

`descend` had the same shape of gap — it consulted only the builtin directory list, so a
full scan would walk into a `node_modules` that was merely gitignored and reject its files
one at a time, which is exactly the cost §5 says pruning exists to avoid. Now consults
gitignore too.

### Corrections found while implementing the scaffold

Two claims in the draft above were wrong, and are corrected here rather than quietly
edited, because both were load-bearing.

**ULIDs are not monotonic by default.** The design leans on ULIDs sorting in creation
order — it is why `refs/engram/snapshot/<ulid>` lists chronologically and why `ORDER BY
id` is a valid tiebreak. A plain `Ulid::new()` re-rolls 80 random bits per id, so ids
minted inside the same millisecond sort *randomly*. Closing a burst mints several ids
that fast, so this was a real defect, not a theoretical one. All ids now come from a
single process-wide monotonic generator that increments rather than re-rolls within a
millisecond; the daemon is the only minter, so one generator suffices. There is a
regression test that mints 512 ids in a tight loop and asserts both numeric and textual
ordering, and it fails against the naive implementation.

**`PRAGMA journal_mode = WAL` cannot run inside a transaction.** It was originally in
the migration file, on the reasoning that it is a persistent property and therefore
belongs beside the DDL. But migrations are transactional, and SQLite refuses the change
inside one, so the first open failed. WAL now belongs to the connection-open path and
runs before migrating — otherwise the very first migration writes in rollback-journal
mode. The schema file carries a comment saying where it went and why, plus a reminder
that `foreign_keys` is off by default in the `sqlite3` CLI, which makes cascades look
broken when inspecting by hand.

---

## 13a. The web UI

Built out of order. §17 says to use the CLI for a week before writing any UI, and that step was
skipped on request — so the risk the parent doc names (a map admired once and never reopened) has
not been retired, it has been deferred. What *is* honoured is the part of §4.9 that matters: the
homepage is a vertical list of intents, newest first, and there is no graph anywhere in it.

**Served by the daemon on loopback, at `/`.** `engram ui` prints or opens the URL. The page is a
single self-contained HTML file embedded in the binary with `include_str!`.

*Correction (views work, `afed9a4`):* the page is now `index.html` plus five checked-in assets
under `crates/engramd/ui/` (`app.css`, `common.js` and one script per view), served from a
compile-time exact-match allow-list (`asset_reply`, `crates/engramd/src/http.rs`) behind the same
query token as the page. The CSP widened from "self-contained" to `'self'` for scripts and styles
only: `default-src 'none'; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline';
connect-src 'self'`. Still no npm, no bundler, no build step and no external request.

### Recorded decision: one HTML file, not React + Vite

§4.9 nominated React, Vite, shadcn, React Flow and Sigma. This is one file with no build step, no
npm, and no external requests. The surface is a list, a detail pane and a confirm dialog — there is
no graph to render, because blast radius is phase 3 — and a release staying at two binaries with
nothing else to install is worth more than a component library. The npm supply chain is also a real
consideration for a tool whose pitch is that code never leaves the laptop.
*Since (2026-10-28):* the pitch is still true of code, diffs and snapshot objects in every mode.
In `client` mode prompt text and paths do leave the laptop (§13c), so "nothing leaves the laptop"
is true only of `local` mode.

Revisit when the VS Code webview arrives and the surface genuinely grows. The decision is cheap to
reverse: the HTTP API is the contract, and the page is replaceable without touching it.

*Correction, and the decision survives it.* "There is no graph to render, because blast radius is
phase 3" stopped being true when §6 was built. The decision held anyway, because what blast radius
needs to show is one restore's scope against the handful of files it strands — two sorted columns,
drawn as hand-written SVG. A layout library would be megabytes of dependency for a picture that
fits in two columns, and anything larger than that belongs in the user's own tooling via
`engram blast-radius --format dot|mermaid`.

### Recorded decision: a hand-written HTTP server

Everything beneath this layer is synchronous threads, so `axum` would mean adding Tokio to a process
with no other use for it. Eight routes, one page, one user, loopback only. (*Correction:* the views
added seven `GET` routes, six view routes plus `/api/blast-radius`, and the asset routes. All seven
are read-only and sit in the `false` arms of `is_mutating` and `is_destructive`. A `POST` to one of
them falls through to 404.) The tradeoff is explicit
and stated in the module: it parses only what it needs, is not a general-purpose server, and must
never be exposed beyond loopback — which is enforced by construction, since there is no option to
bind anything else.

### Four defences, because this API rewrites files

`POST /api/restore` deletes and overwrites files in a working tree, and `GET /api/intent/:id`
returns prompt text. That makes it the most dangerous surface in the product.

| Defence | Attack it stops |
|---|---|
| Bound to `127.0.0.1`, no option otherwise | Anything originating off-machine. Remote access is an SSH tunnel, which leaves authentication with sshd rather than reinventing it here |
| 256-bit bearer token, fresh per daemon start, written `0600` | Another local process or a web page you are visiting driving the API. **Loopback is not an authorisation boundary** |
| `Origin` and `Host` validation | A page on the internet POSTing to `127.0.0.1`, and DNS rebinding — where the browser resolves an attacker's domain to loopback and treats its origin as ours |
| `confirm: true` required on restore | A restore arriving without the UI having shown a plan first, whether from a bug or from something driving the API directly |

Verified against a running daemon: unauthenticated `401`, wrong token `401`, cross-origin `403`,
rebinding `403`, unconfirmed restore `400`, and the page itself `401` without a token.

The token travels in the URL so a single click works, then the page moves it into memory and strips
it from the address bar, so it does not linger in history. A restrictive CSP (`default-src 'none'`)
costs nothing because the page is entirely self-contained, and there is a test asserting it stays
that way — an external reference would simply be blocked and break confusingly.

*Correction:* "entirely self-contained" stopped being true with the five assets described at the
top of this section, and the CSP gained `'self'` for scripts and styles to load them. The test
still asserts `default-src 'none'`, so images, fonts, frames and objects remain blocked.

Verified again for the user guide against a scratch daemon at `801bc5f`
([`USER-GUIDE.md`](USER-GUIDE.md) §11): the page with the token `200`, without it `401`, with a
foreign `Origin` `403`, `/api/status` without the bearer header `401`, and a `POST` to
`/api/arch/map` `404`.

### Recorded decision: views fetch on activation and Refresh only

Each of the three views fetches when its tab is activated and when its own Refresh button is
pressed, and at no other time. A view request reads a snapshot tree, walks git history or parses
manifests inside the request, so a timer would turn an idle browser tab into steady background load
on the daemon. The new assets contain no `setInterval` or `setTimeout`.

This is a statement about the views, not the page. The timeline underneath still refreshes every
5 s (`index.html`'s pre-existing interval) and keeps doing so while a view tab is showing; `main` is
hidden, not stopped. README and DESIGN §4.9 said "never poll" / "never on a timer" without that
qualifier until this correction (known item from the review of `801bc5f`).

### Recorded decision: Canvas 2D with a deterministic grid, not a layout library

The Knowledge Graph draws on a Canvas 2D context with a hand-written camera, a nested-grid layout
computed from the node ids, and a spatial index for hit testing. A force-directed layout would draw
the same repository differently on every load, and a layout library would be the first npm
dependency in the product. Directory clusters carry counts that come from the server, so a
zoomed-out cluster states a number the daemon measured rather than one the page counted from a
partial page. A keyboard-navigable DOM list beside the canvas mirrors it, because a canvas has no
accessibility tree. Measured frame times are in §13b.

## 13b. Architecture, Code Health and Knowledge Graph views

Built in `7958227` (pure analysis), `ea1f252` and `0b01d45` (the daemon's views layer), `8e6ebf0`
(CLI), `afed9a4` (UI) and `801bc5f` (the symbol-index fix), with `d8e8032` first fixing two defects
these views would otherwise have inherited. The three views are modelled on the dashboard
[Repowise documents](https://github.com/repowise-dev/repowise/blob/main/docs/start/DASHBOARD.md)
(architecture diagram, code health, knowledge graph), built over data Engram already held: import
edges, its own edit bursts, the repository's git log and the snapshot tree. No new data source and
no call graph. User-facing documentation: [`USER-GUIDE.md`](USER-GUIDE.md) §8–§11.

A code review of `801bc5f` returned **NEEDS_CHANGES**: 2 HIGH, 6 MEDIUM, 4 LOW and 8 NIT findings,
none fixed yet. README's "Known gaps in the views" defines each finding id used below.

### Recorded decision: no new crate

Every piece went into the crate that already owned its kind of work:

| Kind of work | Where | What was added |
|---|---|---|
| Pure analysis, no I/O, no SQL | `engram-graph` | `community.rs`, `levels.rs`, `health.rs`, `entrypoints.rs`, `manifests.rs`; symbol kinds in `symbols.rs`; `SCANNER_VERSION` in `scan.rs` |
| SQL | `engram-store` | `churn.rs`, the co-change pair query in `cochange.rs`, fenced memo writes in `imports.rs`, `queries::latest_snapshot` |
| Git history | `engram-git` | `history.rs`, a first-parent revwalk capped at 2 000 commits that reports `cap_hit` |
| Composition, budgets, ledger | `engramd::views` | `mod.rs`, `ledger.rs`, `derive.rs`, `wire.rs`, `architecture.rs`, `health.rs`, `graph.rs` |
| Wire types and DOT/Mermaid emitters | `engram-rpc` | six `Call` variants and their responses, converted from the analysis types in `views/wire.rs` |

`git diff` of `Cargo.lock` and every `Cargo.toml` over the range is empty: no dependency was added
and no manifest line changed. A separate crate for the views would have needed `engram-store`,
`engram-git` and `engram-graph` all at once, which is the daemon's position in the graph already.

### Recorded decision: on demand, under a stated budget

Every view computes its answer inside the request. There is no derived table, no in-memory cache
and no background warm-up. The work a request may do is bounded by constants in
`crates/engramd/src/views/derive.rs`:

| Constant | Value | Bounds |
|---|---|---|
| `SYMBOL_FILES_PER_REQUEST` | 1 000 | blobs read for `architecture symbols` and `graph --level symbol` |
| `DEADCODE_FILES_PER_REQUEST` | 500 | blobs read for `health --dead-code`; the row limit lowers it when smaller (50 by default) |
| `DERIVE_BUDGET_MS` | 1 200 | wall clock spent reading blobs in one request |
| `MAX_BLOB_BYTES` | 1 MiB | one blob; a larger one is counted as over budget without using up the file budget |

The budget is checked before each read, and every path it refused is counted, so a request that
ran out says how many files it did not read. A symbol index over a tree with more than 1 000
scanned files and no `--file` or `--symbol` is refused outright with the flags that narrow it.

~~Revision 3 of the views design had two content-keyed in-memory caches (`SymbolIndex`,
`TreeFlagsCache`), a `HistoryDigest`, a `views/cache.rs` module and a warm-up on the repository's
`Housekeeping` thread to fill them.~~ **Superseded before it was built.** Four of that revision's
review findings were symptoms of the one decision: an incremental rebuild path that could not be
implemented, an unstated blob set, unbounded cold work on the thread that closes bursts, and an
unstated key source. The caches and the warm-up were deleted rather than patched. The evidence that
nothing is cached is behavioural: no endpoint gets faster over three repeated requests (Measured,
below).

How one request runs, from the command or the tab to the answer. Source:
[`diagrams/view-request-sequence.mmd`](diagrams/view-request-sequence.mmd), drawn from
`crates/engramd/src/server.rs` and `http.rs` (a thread per connection, the GET routes),
`engine.rs` (`dispatch`, and `check_window`, `check_limit` and `graph_depth` for the refusal),
`crates/engramd/ui/view-health.js` and `view-architecture.js` (the sequence counters that drop a
late response), `views/mod.rs` (`base`, `tree_source`), `views/derive.rs` (the four
constants and `read_texts`), `views/health.rs` with `crates/engram-git/src/history.rs` (the
history walk and its 2 000-commit cap) and `crates/engramd/src/repo.rs` (what the watch thread
runs, which is none of this).

```mermaid
sequenceDiagram
    actor U as You
    participant C as engram CLI or web UI tab
    participant T as engramd connection thread
    participant V as engramd::views
    participant S as engram-store (SQLite)
    participant G as git object database
    participant B as watch thread (closes bursts)

    alt CLI
        U->>C: engram architecture, health or graph
        C->>T: JSON-RPC Call over the Unix socket, one thread per connection
    else web UI
        U->>C: open the tab, or press Refresh
        C->>T: HTTP GET /api/arch/*, /api/health or /api/graph on 127.0.0.1, one thread per connection
    end
    T->>V: Engine::dispatch(Call)
    alt --window on dead code, --limit on trend, or --depth anywhere but a file level with a file: or sym: focus
        V-->>C: refused by Engine::dispatch before anything is read, naming where the parameter applies (HTTP 400)
    end
    V->>S: newest snapshot row, scan rows, stale-scan count
    alt no snapshot captured yet
        V-->>C: refused: run engram checkpoint
    end
    V->>G: list the newest snapshot tree, never the working tree
    opt health --hotspots, --ownership, --trend
        V->>G: first-parent git log walk over --window days (default 90), at most 2 000 commits, cap_hit when reached
    end
    opt architecture symbols, health --dead-code, graph --level symbol
        V->>G: derive::read_texts, budget checked before every read
        Note over V,G: SYMBOL_FILES_PER_REQUEST = 1 000 files (symbols, graph symbol level)<br/>DEADCODE_FILES_PER_REQUEST = 500, or the row limit when smaller<br/>DERIVE_BUDGET_MS = 1 200 ms wall clock<br/>MAX_BLOB_BYTES = 1 MiB, a larger blob is not read and counts as over budget
    end
    V->>V: views::ledger: Derivation settles complete or incomplete
    V-->>T: answer + Derivation + honesty notes + coverage
    T-->>C: one response, rendered by either surface
    Note over C: a Code Health or Architecture tab drops a response that arrives after you moved on,<br/>and shows a missing field as a bug in Engram, never as an empty measurement
    C-->>U: measured, absent with a reason (—), or INCOMPLETE as a lower bound

    Note over V,G: computed inside this request: no cache, no derived table, no warm-up
    Note over B: nothing above runs on the watch thread that closes bursts
```

The diagram draws what the code does on `main`. Two steps were added with the
review fixes: the refusal of a parameter that cannot change the answer (M4, `50d40e6`), which
happens in `Engine::dispatch` before anything is read, and the web UI tabs dropping a response that
arrives after the user moved on (M6, `dbabd01`). What changed and why is under "What the review
fixes changed", at the end of this section.

### Recorded decision: the derivation ledger

Every number a view publishes is meant to be either measured or absent with a reason. A response
carries a `Derivation` (files needed, files read, files over budget, whether the budget ran out,
build time, `complete`) and notes that each name a subject, what it was derived from and what it
cannot see. `views::ledger::publishable` is the single gate: an incomplete derivation drops the
value and names the budget, and a missing value with a complete derivation becomes an absence with
a reason. Renderers print `—` for a value the response marks absent.

The three states and how each reaches the screen. Source:
[`diagrams/derivation-ledger-states.mmd`](diagrams/derivation-ledger-states.mmd), drawn from
`views/ledger.rs` (`Derivation`, `settle`, `Absence`, `publishable`, `MAX_NAMED_UNREADABLE`),
`views/derive.rs` (`read_texts`) and the renderers, `derivation`, `emptiness` and `cell` in
`crates/engram-cli/src/render.rs` and `vEmptiness` in `crates/engramd/ui/common.js`. In the code
`publishable` itself is called for the hotspot composite (`views/health.rs`); the symbol index,
dead code and the graph's symbol level carry the `Derivation` and add a budget note instead
(`views/architecture.rs`, `views/graph.rs`, `views/health.rs`, and `tier_for` in
`crates/engram-graph/src/entrypoints.rs` for the `Unclassified` row).

```mermaid
graph TD
    REQ["one view request"]
    NEED{"does the answer need file content?"}
    REQ --> NEED

    NEED -->|"no: index rows, the tree listing, git history"| NOREAD["no blob is read<br/>Derivation::nothing(): 0 of 0 needed, complete;<br/>graph repo, module and file levels carry no ledger at all"]
    NEED -->|"yes: architecture symbols,<br/>health --dead-code, graph --level symbol"| READ["derive::read_texts under the budget<br/>files_needed is set before the first read"]

    READ --> SETTLE{"Derivation::settle():<br/>files_over_budget = 0 and files_unreadable = 0?"}
    SETTLE -->|"yes"| COMPLETE["complete = true"]
    SETTLE -->|"no"| INCOMPLETE["complete = false<br/>over-budget count, the budget by value,<br/>up to 20 unreadable paths named"]

    NOREAD --> VALUE{"did the analysis produce this value?"}
    COMPLETE --> VALUE
    VALUE -->|"yes"| MEASURED["MEASURED<br/>the number is printed;<br/>an empty list reads 'No … This answer read<br/>everything it needed, so that is a measurement.'"]
    VALUE -->|"no"| NODATA["EXPLICITLY ABSENT: Absence::NoData(reason)<br/>— in the cell, never 0, with the reason beside it<br/>(no git history, a language with no scanner, …)"]

    INCOMPLETE --> PARTIAL["INCOMPLETE: a count over the files read is published<br/>as a lower bound, with lower_bound: true on the wire<br/>architecture symbols: declarations of the files read, and a next cursor;<br/>graph --level symbol: the totals from the files read;<br/>health --dead-code: tiers a and b and the excluded list;<br/>a file not read is Unclassified,<br/>'this request did not read the file; re-run to classify it'"]
    PARTIAL --> SHOWN["'at least N … — a lower bound: this answer did not read<br/>every file it needed' on the same line as the count;<br/>a budget note; 'INCOMPLETE, so every count above is a lower bound';<br/>an empty list reads '… that is not a finding'"]

    GATE["views::ledger::publishable(value, ledger, reason)<br/>the gate for a value that is not a count: there is no Ok(None) outcome.<br/>Called only for the hotspot composite, whose ledger is always complete"]
    NOTDERIVED["kept for a value that is not a count<br/>(a composite, a share, a denominator):<br/>an incomplete ledger drops it as Absence::NotDerived.<br/>No current response builds such a value from a partial read"]
    GATE -.- VALUE
    GATE -.- NOTDERIVED
```

The diagram draws what the code does, including the `NotDerived` box, which was redrawn for the G7
decision recorded below. Separately, the review of `801bc5f` found cases where the code breaks
the ledger's rule: the eight paths below, also listed in
[README, Known gaps in the views](../README.md#known-gaps-in-the-views-review-of-801bc5f). One more
departure was found in the review of this diagram (G7, in
[README, Known gaps](../README.md#known-gaps)): no response ever carries `Absence::NotDerived`.
The only production call to `publishable` passes the hotspot ledger, which is always complete, so
the "drop the value" arm of the gate is reached only by its unit tests. The blob-reading surfaces
publish the files they read as a lower bound instead, which is what the INCOMPLETE box draws.
*Superseded* by the correction (G7) at the end of this section, which keeps that behaviour and
makes it the rule for counts.

**The gate holds where it is used. Eight paths do not go through it**, and on each of them a view
publishes something the ledger never saw (README, Known gaps in the views). *Superseded in part:*
six of the eight are fixed on `main`, each marked below with its commit; L1
and L2 are open.

- **H1.** The symbol index's "named by" list drops every importer that is itself in the request's
  file scope (`importers_of` excludes `from_path IN targets`, `crates/engram-store/src/imports.rs:457`).
  The scope is every scanned file matching `--file`, or every scanned file when `--file` is absent,
  so `architecture symbols --symbol Client` prints "named by: no import statement in this tree" for
  a struct two files import, and says `Complete`. Only `--file <one exact file>` gives a right
  answer. The user guide's §8 shows both. *Fixed in `13503b3`:* the index loads every edge into
  the page's files with `imports::edges_into`, which has no `from_path` exclusion, and a lookup cut
  at `EDGES_INTO_LIMIT` (5 000) is flagged per row (`importers_truncated`) and on the answer.
- **H2.** `graph` loads at most 20 000 import edges (`MAP_MAX_EDGES`) and reports the truncated
  count as the repository total, with no flag and no note. *Fixed in `85b4263`:* the cap is
  reported (`edges_truncated`, `edge_limit_applied`, `edges_dropped_stale`), and when it is reached
  the totals are recounted from every `(from, to)` pair.
- **M1.** With no usable git history (an unborn branch), `health --trend` prints twelve weeks of
  zero commits and `--ownership` prints "This answer read everything it needed, so that is a
  measurement", while the same output says "History: not measured — no commits on HEAD".
  *Fixed in `9743ba8`:* `trend`, `ownership` and `history` are `null` and the renderers print
  "not measured — <reason>".
- **M2.** `Maxima::over` folds an unmeasured dimension into a zero maximum, and the
  uniform-dimension note then says that dimension was "measured for every file in this answer, and
  identical across all of them". *Fixed in `2adcfca`:* the maxima are `Option`, a part over an
  unmeasured maximum has no denominator, and co-change fan-out is unmeasured until a burst exists.
- **M3.** Dead-code tiering skips a manifest it could not read or parse without saying so, so a
  file declared only there as an entry point can become a tier `a` candidate. *Fixed in
  `bc029c6`:* failures are listed as `manifest_failures`, and while any manifest failed every
  candidate is at most tier `b`, because a declared path may resolve anywhere in the tree.
- **M6.** The Code Health page has no request sequencing and dispatches on the current tab, so a
  slow response landing under another tab renders as a measured empty. *Fixed in `dbabd01`,* on
  the Code Health and Architecture pages: a sequence counter drops a stale response, dispatch is
  on the response's own dimension, and a missing field is reported as a bug.
- **L1.** `graph --level symbol` cannot page past the first 1 000 files of its focus; narrowing
  `--focus` is the only way to reach the rest.
- **L2.** `dependents` is printed as a confident number while the import graph is incomplete.

The grep guard `views::tests::no_number_under_views_is_defaulted_to_zero`
(`crates/engramd/src/views/mod.rs:726`) is narrower than it looks (N6). It searches seven files for
three spellings (`unwrap_or(0)`, `unwrap_or(0.0)`, `unwrap_or_default()`), so it cannot see
`match … None => 0`, the `unwrap_or(0)` in `engram-graph` that M2 comes from, the CLI, or the
JavaScript. It runs only under a local `cargo test`: this repository has no CI configuration.
The two instances named here were removed by the M1 and M2 fixes; the guard is as narrow as
before, and N6 stays open.

*Correction (G7):* decided on `main`, in `c0e3958` with follow-ups
`94926e9`, `61a03b1` and `6e21258`. For counts, this section's opening rule ("an incomplete
derivation drops the value") is superseded. **A count built from an incomplete read is published
with `lower_bound: true` beside it on the wire, and the CLI and the UI print "at least N … — a
lower bound: this answer did not read every file it needed" on the same line as the number.** A
count over the files read can only grow as more files are read, so a labelled lower bound is a true
statement and more use than nothing. Dropping a budget-stopped page would also break
`architecture symbols` paging, whose `next_cursor` exists to resume after a budget stop. **A value
that is not a count, such as a composite, a share, a normalised value or a maximum used as a
denominator, can be wrong rather than small on a partial read. It must go through `publishable`
and is dropped as `Absence::NotDerived`.** `NotDerived` is kept for that case, with this reason in
its doc comment. No current response builds such a value from a partial read, and
`ledger::tests::an_incomplete_derivation_drops_the_value_and_names_the_budget` pins the gate. The
fields: `SymbolsResult.lower_bound` (the rows on the page and their `imported_by` lists),
`GraphTotals.lower_bound` (symbol level only, also set when the importer lookup was cut; the repo,
module and file totals count every edge since H2) and `DeadCode.lower_bound` (tiers `a` and `b`
and the excluded list; tier `c` and `unclassified` are exact, because tier `c` is decided without
reading the file). The `derivation budget` note now reads "a count here covers only the files that
were read, so it is a lower bound and says so (lower_bound: true); a value that is not a count is
absent with a reason rather than computed from the part that was." The diagram's INCOMPLETE and
`NotDerived` boxes were redrawn to this rule.

### Recorded decision: version the scan memo (migration 0005)

The views are built on import edges, and the import-scan memo keyed on blob SHA alone, so an
upgrade that improved the scanner never re-derived an unchanged file. `SCANNER_VERSION` joined the
memo key (`is_fresh(state, blob, SCANNER_VERSION)`, `crates/engramd/src/imports.rs`), and migration
0005's `DEFAULT 0` makes every inherited row stale exactly once (§3). Two tests pin it:
`a_scanner_bump_re_derives_edges_with_no_file_content_changing` and
`a_database_at_version_four_upgrades_in_place_and_back_fills_the_scanner`.

The full pass moved off the watch thread to `imports::spawn_full_scan`, once per process from
`Housekeeping::tick`, so it now runs concurrently with the burst path's incremental refresh. It is
fenced on `derived_seq`: it writes or prunes a row only if that row is older than the sequence the
pass took before reading. Measured live on a 20 522-file corpus, release build: the pass logged
`writes_declined=30`, one per file a burst had rewritten during the pass, and `scan_stale_files`
settled to 0. `prunes_skipped` was never seen non-zero on a running daemon; the
delete-then-recreate race it counts is covered by
`imports::tests::the_full_prune_fences_a_path_it_wrote_on_its_own_write` only. The count also
overstates the fence (N7): `forget_file_if_not_newer` returns `false` when there is no row at all
(`crates/engram-store/src/imports.rs:281`), and the pass counts that as a skipped prune
(`crates/engramd/src/imports.rs:311`). While the pass runs, views report `scan_stale_files` and
`scan_in_progress`.

The pass and a burst writing the same path, in order. Source:
[`diagrams/scan-memo-fence.mmd`](diagrams/scan-memo-fence.mmd), drawn from
`crates/engramd/src/imports.rs` (`is_fresh`, `ScanMode`, `scan_tree`, `prune_fence`,
`spawn_full_scan`, `full_scan`), `crates/engram-store/src/imports.rs` (`replace_for_file`,
`replace_for_file_if_older`, `forget_file_if_not_newer`, `stale_scans`),
`crates/engramd/src/repo.rs` (`Housekeeping::tick`, `capture_burst`) and
`schema/0005_scan_version.sql`. A row a burst writes after the pass took `pass_seq` wins either
way: written before the pass reaches that path, it makes the pass decline; written after, it
overwrites the pass's row unconditionally.

```mermaid
sequenceDiagram
    participant H as watch thread: Housekeeping::tick
    participant P as engram-scan thread: imports::spawn_full_scan
    participant S as file_import_scan + meta.derive_seq
    participant B as watch thread: capture_burst

    Note over S: memo key = (blob_sha, scanner). After an upgrade, every row with<br/>scanner #lt; SCANNER_VERSION is stale. Migration 0005 back-filled scanner = 0
    H->>P: first tick with a snapshot: spawn the one full pass for this repository in this process
    Note over H: the tick's cost is a thread spawn, so bursts keep closing
    P->>S: begin_pass(): pass_seq = next derive_seq, taken before anything is read
    P->>S: resolve the newest snapshot tree
    loop every source file in that tree
        P->>S: scan_state(path)
        alt blob_sha and scanner both match (is_fresh)
            P->>P: unchanged, skipped
        else stale or never scanned
            P->>P: read the blob and derive its edges, holding no store lock
        end
    end

    B->>S: a burst rewrote path X during the pass: replace_for_file,<br/>unconditional, derived_seq = next, so newer than pass_seq
    P->>S: replace_for_file_if_older(X, pass_seq)
    S-->>P: X's derived_seq ≥ pass_seq: declined, writes_declined + 1
    P->>S: every other path: written, derived_seq = next
    Note over B,S: a burst that writes X after the pass did also wins: its write is unconditional

    P->>S: prune: re-read the newest snapshot. For each scanned path no longer in it,<br/>forget_file_if_not_newer than pass_seq, or than the pass's own write of that path
    P->>P: log "scanned imports": files, edges, unchanged, writes_declined, prunes_skipped
    Note over P,S: while the pass runs, views report scan_in_progress and<br/>scan_stale_files (rows with scanner #lt; SCANNER_VERSION)
```

The burst path is not untouched (L3). `replace_for_file` now allocates a `derived_seq` (an upsert
and a select on `meta`) per rescanned file inside its transaction, and the full pass and view SQL
contend with it for the same store mutex.

### Recorded decision: engramd parses argv strictly

`engramd`'s `main()` never read its arguments, so `engramd --version` booted the daemon against the
default state directory and once applied a migration to a live index out of order (case study 1 in
[`CASE-STUDIES.md`](CASE-STUDIES.md)). `parse_args` is now the first statement in `main()`, before
the tracing subscriber and before `Paths::resolve()`. It accepts nothing, `--version`/`-V` or
`--help`/`-h`, and exits 1 with the usage text on anything else, including a second argument.
Probed for the user guide with `ENGRAM_STATE_DIR` pointing at a directory that did not exist:
`--version`, `-V`, `--help` and `-h` exit 0; `--bogus`, `-v` and `--version --help` exit 1; the
directory was still absent afterwards. One edge remains (N5): a non-UTF-8 argument panics with exit
101, still before any state is touched.

### What is deliberately absent

| Absent | Why |
|---|---|
| Call graph | Engram parses import statements and never sees a call site. Presenting an import as a call would be the most misleading thing these views could do, so the UI and CLI say "not a call graph" where a reader would assume one, and `architecture symbols` refuses `--format dot` because there are no call edges to draw |
| Test coverage | no coverage format is parsed, so there is no coverage number to report |
| Security findings | no static analysis and no secret scanning run here (the capture-time secret policy is a separate concern) |
| Performance | no profile data exists, and a guess about hot code would be worse than silence |
| Documentation drift | prose-to-code semantics are not modelled, so drift cannot be detected |
| Complexity | there is no parser here, so no cyclomatic or cognitive metric is available |
| Transitive dependency trees | only declared dependencies are read; resolving a lock graph is a package manager's job |
| Registry or vulnerability data | the daemon makes no outbound request; a stale security claim is worse than none |
| Build-system modelling | no `tsconfig` paths, no `sys.path`, no Cargo features: a resolver that guesses at configuration invents edges |

The five middle rows are `engram_graph::health::NOT_COVERED` (`crates/engram-graph/src/health.rs:400`),
a constant with no code path that could emit a number for any of them. Every health response
prints them under "Not covered by Engram at all, and never counted as zero".

### Measured

From the views' verification record. Debug build on this workspace (166-file snapshot tree, 260
import edges, 23 commits in the 90-day window): every endpoint answered in 11–91 ms except
`/api/arch/symbols` at about 300 ms, which reads 96 blobs. The published edge count (260) equalled
`SELECT COUNT(*) FROM file_import`.

Release build, `crates/engram-cli/tests/perf.rs` (`#[ignore]`d), end-to-end CLI wall clock, three
runs each, on a generated 20 522-file tree with 40 020 import edges and one commit:

| Command | Slowest of three | Ledger |
|---|---|---|
| `architecture map --limit 20000` | 378 ms | `edges_truncated true` |
| `architecture symbols --file sub00000` | 292 ms | 41/41 read, complete |
| `health --hotspots` | **453 ms**, the slowest endpoint | — |
| `health --dead-code` | 242 ms | complete |
| `graph --level symbol --focus mod:src/mod0000` | 111 ms | 1000/1026 read, `complete false` |

Every endpoint is inside the 2 s ceiling, and no endpoint gets faster across its three runs. On a
600-file tree with 2 000 commits over 18 months, the history dimensions took 455–505 ms at the
revwalk cap and reported `cap_hit true`; at the default 90 days, 435 commits and `cap_hit false`. No
corpus was large in both files and history at once, so that case is extrapolated, not measured.

Canvas: at the minimum zoom, 182 animation frames in three seconds of continuous pan and zoom, p50
0.30–0.40 ms and p95 0.40–0.70 ms per frame. Diagrams: 16 `--format dot|mermaid` outputs through
Graphviz 14.1.3 and mermaid-cli 12.0.0, and 12 documentation diagrams, all without errors.

**The capture path.** The capture path was measured before and after on debug builds only. The
`engram checkpoint` median moved from 83 ms to 101 ms and burst-to-snapshot from 1 339 ms to
1 413 ms, with samples that overlap, so the data shows neither a regression nor its absence. A
release run with a concurrent full pass and a concurrent view request (L3) has not been made.

### What was not verified

- No corpus large in both tree size and history (above).
- `Housekeeping::tick`'s own duration before and after: structural only (the full scan was
  replaced by a thread spawn), not timed.
- `prunes_skipped` non-zero on a running daemon (above).
- The incomplete-ledger sentence in the browser: the daemon has produced `complete: false`, but
  nobody has looked at how the page renders it.
- The Knowledge Graph's partial-page fallback ("count unavailable on a partial page") in a
  browser. The browser run was against this workspace, where no response carried a cursor.
- A screen reader. The DOM mirror was inspected, not used with assistive technology.
- The capture-path timing in release (above).
- The SSH tunnel to the UI. `engram ui --print` prints the `ssh -N -L` line; it was not run for
  the user guide, because no sshd was listening on the machine that produced the examples.

### What the review fixes changed

Eleven findings were fixed on `main`, based on `c5b9080`, one commit per
finding plus follow-ups: G5, G6, H1, H2, M5, M2, M1, M3, M4, G7 and M6, in that order. The suite
went from 808 passed and 5 ignored to 844 passed and 6 ignored (the new ignored test is the
20 000-file H2 perf test), clippy is clean at `-D warnings`, the schema stays at version 5 and no
dependency was added. Three of the fixes changed a rule rather than a code path, and are recorded
here.

**An intent restore with no paths refuses (G5, `5abd3a6`).** `effective_filter` treated "no paths"
as "no scope", and no scope meant the whole worktree, so `restore <intent>` on an intent that
recorded nothing planned to delete every file created after its snapshot (§13, "Correction (G5)").
It now returns `Refused` for both `restore <intent>` and `restore --before <intent>` when the intent
recorded no file changes and no `--paths` was given. The `--before` form used to print "Nothing to
restore"; it refuses the same way, so the two forms agree. The check runs before the pre-restore
capture, so a refused plan writes no snapshot. `--paths` still replaces the scope, and
`restore <snapshot>` is unchanged. Every surface goes through `effective_filter`: the CLI exits 1,
`/api/plan` and `/api/restore` answer 409, `engram_restore` over MCP returns a JSON-RPC error, and
the web UI's restore dialog shows the error. Re-run on a fresh scratch repository: an intent begun
and ended over MCP with no edits, then `LATER.txt` written by hand:

```text
$ engram restore 01M5SX26TP1AJMA7F16ZPPZZ46 --yes
engram: intent 01M5SX26TP1AJMA7F16ZPPZZ46 recorded no file changes, so a restore scoped to it has no paths and nothing was changed. To make the whole working tree match a snapshot, run `engram restore 01M5SX26THP47Y1Z895PDMRYK8`; it deletes files created after that snapshot.
[exit 1]
$ cat LATER.txt
written after the intent closed
[exit 0]
```

The snapshot the message names is the intent's before-snapshot. Test:
`gap_features::an_intent_restore_with_no_recorded_paths_is_refused_and_deletes_nothing`, which
fails on the old code with `LATER.txt` deleted.

**A count from a partial read is a lower bound, and says so (G7).** Recorded in full as the
correction (G7) under "the derivation ledger", above. In short: a count is published with
`lower_bound: true` and "at least N … — a lower bound" on the same line; a value that is not a
count is dropped as `Absence::NotDerived`. Two follow-ups came from checking the output rather than
the code: tier `c` was at first labelled "at least" although it is decided without reading the
file (`94926e9`), and the budget note still said every number from a partial read was absent, the
opposite of the rule (`61a03b1`).

**A parameter that cannot change the answer is rejected, not ignored (M4, `50d40e6`).** `--window`
on `health --dead-code`, `--limit` on `health --trend` and `--depth` off the file level were
accepted and had no effect, so a user could believe they had narrowed or widened an answer they
had not. The views design gives `window` to the history walk, and dead code walks none; trend is
always twelve weekly buckets, so a row limit cannot apply; and `depth` bounds a walk out from a
start node, which only the file level with a `file:` or `sym:` focus has. So each is refused where
it cannot apply, by three checks in `crates/engramd/src/engine.rs` next to `parse_lens`
(`check_window`, `check_limit`, `graph_depth`). Because they sit in the engine, the CLI, RPC and
HTTP give the same sentence; HTTP answers 400. The JSON stops echoing a value nothing used:
`limit_applied` is `null` on trend, and `depth` is `null` wherever no walk happens. The web UI hides
the window control on Dead-code and the limit control on Trend, and sends `depth` only where it
applies. The sentences:

```text
$ engram health --dead-code --window 7
engram: window applies to hotspots, ownership and trend, which walk git history; dead_code walks none
[exit 1]
$ engram health --trend --limit 3
engram: limit does not apply to trend, which always returns 12 weekly buckets
[exit 1]
$ engram graph --level repo --depth 3
engram: depth 3 applies only at the file level with a file: or sym: focus, where it bounds the walk out from that file
[exit 1]
```

`--lens` with `--format dot|mermaid` (N2) is still accepted and has no effect; it was out of scope.

The other eight, each recorded where its defect was described:

- **G6** (`acb970b`): an agent's own MCP restore is recorded as `mcp` and leaves no notice (§9).
- **H1** (`13503b3`), **H2** (`85b4263`), **M1** (`9743ba8`), **M2** (`2adcfca`), **M3**
  (`bc029c6`), **M6** (`dbabd01`): marked fixed in the list under "the derivation ledger", above.
- **M5** (`ae7ac13`): `architecture map --scope communities --format dot|mermaid` draws one node per
  community and one undirected edge per pair, labelled with the number of file edges it stands for.
  JSON gains `scope`.

Not seen live: the H2 CLI line ("import edges drawn from the first 20000 (limit reached); totals
count all of them"). The 40 000-edge corpus is built only by the ignored perf test, which asserts
the JSON (`edges_at_level` 40 020, `edges_truncated` true); the CLI line is covered by a render
unit test. The dead-code "at least" line has not been seen on a real budget-stopped page either,
because the dead-code file budget equals the page size, so only the 1 200 ms clock can stop it.

## 13c. Centralized tier

An optional tier for teams of up to a few hundred developers, chosen at install time:
`local` (everything above, unchanged), `client` (local plus a background push of metadata to a
central server) and `server` (the new `engram-server` binary with PostgreSQL 16, SSO login, a team
web UI and a management console). Restore never depends on the network, and the server has no
route that could cause a worktree change. Decisions #28 to #42 in §14 record the choices.

Source: [`diagrams/central-tier.mmd`](diagrams/central-tier.mmd), drawn from
`crates/engramd/src/sync/`, `crates/engramd/src/sync_gate.rs`, `crates/engram-sync/src/`,
`crates/engram-wire/src/` and `crates/engram-server/src/`.

```mermaid
graph LR
    subgraph laptop["laptop in client mode (one per developer)"]
        WATCH["watch thread per repository<br/>bursts, snapshots, restores<br/>(no network code; one gate check)"]
        RPCT["RPC threads<br/>engram login / logout / sync …<br/>SyncLoginStart, SyncLoginPoll"]
        SQLITE[("SQLite index, schema v7<br/>sync_outbox row written in the<br/>same transaction as its event")]
        SYNC["engram-sync thread<br/>read-only connection; builds the<br/>engram-wire payload at push time,<br/>redacts secrets; backoff, offline catch-up"]
        TOKEN["device.token<br/>0600, state dir 0700"]
        WATCH -->|"insert intent / burst / snapshot / restore<br/>+ outbox reference row"| SQLITE
        SQLITE -->|"pending rows"| SYNC
        SYNC -->|"acks: accepted / duplicate / rejected"| SQLITE
        RPCT --> TOKEN
        SYNC --- TOKEN
    end

    subgraph host["server host"]
        SERVER["engram-server (tokio + axum)<br/>127.0.0.1:8480 by default; TLS mode for a network address<br/>push ingest, device login, team UI, console,<br/>CSRF + session checks, rate limits, audit log"]
        PG[("PostgreSQL 16<br/>localhost only, peer auth<br/>users, devices, events, audit_log")]
        CFG["/etc/engram/server.toml<br/>0600 engram:engram<br/>provider client secrets"]
        SERVER -->|"Unix socket"| PG
        CFG --> SERVER
    end

    subgraph idps["identity providers"]
        OIDC["company OIDC<br/>(Okta, Entra ID, Google, Keycloak)<br/>code flow + PKCE"]
        GH["GitHub OAuth2<br/>user API for id, login, orgs"]
    end

    BROWSER["browser<br/>team UI and console<br/>session cookie, CSRF token"]

    SYNC ==>|"HTTPS POST /api/v1/sync/push<br/>Bearer device token; metadata only:<br/>no file contents, no diffs, no snapshot objects"| SERVER
    RPCT ==>|"POST /api/v1/device/authorize, /device/token"| SERVER
    BROWSER ==>|"sign in, approve the device code at /device,<br/>timeline, risky files, console"| SERVER
    SERVER -->|"redirect for sign-in"| OIDC
    SERVER -->|"redirect for sign-in"| GH
    SERVER -.->|"acks and retry hints only;<br/>no route can reach a worktree"| SYNC

    classDef boundary stroke-dasharray: 5 5
    class laptop,host,idps boundary
```

### Architecture

Three crates were added. `engram-wire` is the contract: metadata-only request and response types
(`deny_unknown_fields` at every level), the size limits and the one validator both ends run.
`engram-sync` is the laptop's HTTPS transport (`ureq` 3 with rustls on ring, no redirects, no
proxy, an optional CA bundle as the only trusted roots), the device-login calls and the backoff
arithmetic. Only `engramd` links it, so the HTTPS stack is in one laptop binary and the CLI
reaches it over the existing socket. `engram-server` is the server binary and its library, linked
against `engram-core` (default features, so no SQLite) and `engram-wire` only. It is built in its
own cargo invocation so `engram-core`'s `sql` feature cannot be unified into it.

### Outbox (migration 0006)

`schema/0006_sync.sql` brings the local schema to version 6. `sync_config` is a singleton row with
the mode (no row, or `local`, means local, so every existing install is local after the upgrade),
the server URL, the identity, the token state and the last error. `sync_repo` holds the per-repo
opt-in, prompt setting, server state and gap count. `sync_outbox` holds one constant-size
reference row per event to push: kind, subject id, repository, state (`pending` or `dead`), and a
`touch` counter. The row is written inside the same transaction as the event it records, by every
writer of a syncable row (intent begin and end, burst, snapshot, finished restore, adapter
ingest), and only when `sync_gate` says the machine is a client and the repository is opted in.
That check is two atomic loads, the only sync code on the watch thread. At most one pending row
exists per subject: a later change bumps `touch` instead of adding a row, and the ack-side delete
is conditional on `touch`, so a version written while a push was in flight is never lost (#38).
Over `OUTBOX_CAP` pending rows, new events are counted as a gap instead, and the server shows a
gap marker.

### Sync thread and wire

One thread per daemon, started only in client mode, reads pending rows through its own read-only
connection, builds each payload from the source rows at push time (#29), redacts every text field
with `engram_core::secrets::redact` (#30), and posts batches of up to 200 events to
`POST /api/v1/sync/push` with exponential backoff and jitter. Acks are `accepted`, `duplicate`
(idempotent on the ULIDs) or `rejected`. The response classification decides what the laptop
does, and nothing else in a response is obeyed. A 400 says whether one event or the whole batch is
at fault (#39). A 401 marks the token rejected until `engram login`. A 403 keeps the token, pauses
pushing and probes `GET /api/v1/sync/status` hourly (#41). Every event is kept under 256 KiB and
every batch under 960 KiB by truncating list fields and marking them (#42). Hotspot summaries (up
to 50 rows of numbers) are computed on the sync thread every 6 hours.

### Server

tokio and axum 0.8, bound to `127.0.0.1:8480` by default. A non-loopback `listen` is refused
without `[tls]` (rustls 0.23 with ring through hyper-util, HTTP/1.1 and HTTP/2). PostgreSQL 16 is
reached through tokio-postgres with deadpool, over the Unix socket with peer authentication; a
`database.host` that is not local is refused, because the pool does not encrypt. Postgres
migrations each run in a transaction under an advisory lock, like the local ones. Every route has
its guard (public, session, CSRF-checked session, admin, device token) declared in one table that
a test enumerates, and the authorization matrix test runs every route against every principal.
Push ingest validates the whole batch, then upserts each event. The user and the device come from
the bearer token, never from the body, so nothing can be pushed as another user. Rate limits cover
login, device authorization, device-code lookups and push.

### Authentication

Generic OIDC (discovery, authorization code with PKCE, nonce, ID-token validation by
`openidconnect`) and GitHub OAuth2 with its user API. A new identity is `pending` until an admin
approves it, unless an auto-approve rule matches (an email domain or a GitHub organization). The
first admin comes from `bootstrap_admins` in the config only while no admin exists, and a used
spec is never matched again (#40). Sessions are server-side, idle 2 h and absolute 12 h, with a
CSRF token derived from the session. Laptops sign in with a device login modelled on RFC 8628:
`engram login URL` prints a code, the user approves it at `/device` while signed in, and the
daemon stores a per-device token (`engd_` and 64 hex characters, file mode 0600) that the server
keeps only as a hash and an admin can revoke.

### Visibility and audit

Roles are admin, member and viewer. A member or viewer sees their own events and the events of
users who share a team with them; a user in no team sees only their own; admins see everything
(#34). The rule is in SQL in every read query, reached only through types the session guard
constructs (#33). Console mutations write their audit row in the same transaction as the change;
`UPDATE`, `DELETE` and `TRUNCATE` on `audit_log` fail through triggers (#35).

*Added 2026-10-28, from re-reading the code against these paragraphs.* The visibility rule covers
the full intent body, so a teammate in the same team reads the prompt text (`db/read.rs`,
`intent_detail`), not only the admins. The audit actions are the ones in `db/audit.rs`: server
start, login and logout, bootstrap admin, device approve, deny, revoke, lockout and token
rejection, user approve, role, disable and enable, team and member changes, and repository enable
and disable. The console routes that list activity, one user's activity and users have no audit
action, so reads by an admin are not recorded. Nothing synced is deleted by any server code path:
the `DELETE`s that exist touch login flows, sessions, device codes, rejection counters, teams and
team members.

### Installer

`engram install --mode local|client` plans a list of actions, prints it with `--dry-run`, and
skips what is already done, so a second run has nothing to do. It stops a running daemon with
`engram stop` only when a binary or a unit it runs from changes, and aborts, before anything is
replaced, if the daemon does not stop within 30 s. With `--service` it writes the launchd agent or
the systemd unit (idle timeout off, `SendSIGKILL=no`, #37) and `service.json`. Client mode runs
the device login and enrolls each `--enroll` repository. `engram install --mode server` hands its
flags to `engram-server install`, which checks that Postgres listens on localhost only, creates
the system user, the role and the database, writes `/etc/engram/server.toml` atomically as 0600
owned by the service user, migrates, and installs the hardened `engram-server.service` (#36).

### Measured

On macOS at the end of the work: `cargo test --workspace` 1 137 passed, 0 failed, 80 ignored (the
6 ignored before, 73 Postgres tests and the load test); the Postgres tests 73 of 73 against
PostgreSQL 16.15; 129 browser assertions in headless Chrome, including a mock-provider login and
the installer in client mode. The server load test over 1 000 000 events (database reached
through an SSH tunnel) answered the timeline at p95 42 ms, and a 200-event push at p95 4.8 s,
which misses its 500 ms target there and is still to be measured with a local database. Release
capture timing before and after is in README, "The centralized tier".
*Added 2026-10-28:* the full run on `c787f5e` is 1 138 passed, 0 failed, 82 ignored (76 of the
ignored are in `engram-server`: 75 need a real Postgres, plus the load test).

### What was not verified

The Linux-only tests (other-uid socket rejection, the installer's root config rewrite), the
systemd units on a real host, the real GitHub login, TLS mode on a network address, and push
latency with a local database. README lists the open gaps of the tier.

### Recorded decision: purpose reassessment (2026-10-28)

**Context.** Between 2026-10-26 and 2026-10-28 the optional centralized tier was built (53 commits
after `3a3ca44`, to `c787f5e`) and deployed once to a test host. The documents were then
re-read for purpose. Statements such as "Engram is local-only today", "nothing syncs it" and
"phase 5 not started" had become false or half false, and several sentences presented the
whole repository as supporting recovery, which the tier does not. The `.agents` working folder
that holds the full analysis is not committed, so its substance is recorded here.

**Finding 1: there are two purposes, and they share the capture pipeline only.**

- *Recovery* (`local` mode) serves the developer whose agent changed the files. Success is a
  restore that works. The data stays on their machine. This is the original thesis: the painkiller
  is restore, not the map.
- *Team visibility* (`client` and `server` modes) serves a teammate or an admin, who is not the
  person whose work is recorded. Success is that someone else can see it. The data (prompt
  text, paths, timings, restore events) is copied to a server. This is oversight.
- The tier adds no recovery feature. Restore, undo and capture are unchanged and the server has
  no route that reaches a worktree. The one data link is that restore events with a file-level
  blast-radius summary are synced, so a team can see that someone restored and what it stranded.
- The tier is closer to governance than to recovery. A product that lets a manager read each
  engineer's prompts and see their file activity is a different category from a tool that lets an
  engineer undo an agent's mistake.

**Finding 2: the tier does not test the thesis, and it was built before the thesis was tested.**
It is a fourth surface built before step 7 (after the web UI, the three views and blast
radius). The warning in `DESIGN.md` §9 that every surface built first makes the answer more
expensive to act on applies to it more than to the others: it adds a service, a database, an
identity integration, an installer and 53 commits. Maintenance went up: twelve crates, a second
database, an HTTP and TLS stack on both sides, 215 crates in `engram-server`'s tree.

**Finding 3: the evidence is for the software, not for the need.**

| Level | What the record supports | What it does not |
|---|---|---|
| Built and tested | Local product, steps 1 to 6; 1 137 passed, 0 failed, 80 ignored at `c667c91` and 1 138, 0, 82 at `c787f5e`; 73 Postgres tests; an authorization matrix of 43 routes by 11 principals; 22 laptop sync tests; 129 browser assertions against a mock provider; design review round 3 approved; four per-phase reviews and the whole-branch security review approved with 4 low findings and 1 info open; capture timing within +5 % in all 12 medians | Capture cost of the work alone (the 5 % includes a fixed 1.2 s debounce; closest median +4.2 %, about 58 ms against about 177 ms of work; the daemon-side metric was never extracted) |
| Verified on a real host | One Ubuntu 24.04 host, server and client on the same machine, one demo repository, two Dex users, one device; seven events from two test edits and a checkpoint reached Postgres and the console; a data-only `pg_dump` contained no text from the test file | Real GitHub login (skipped twice), a company provider, TLS on a network address, the two Linux-only tests, push latency with a local database (4 775 ms p95 through a tunnel against 500 ms), intent, restore, undo and redo events, console actions on the host, the launchd agent and systemd user unit |
| Used for real work | Nothing. Step 7 is not done. The repositories used on the host are test repositories | Everything about whether anyone needs it |

The session adapters for Claude Code and Cursor have run only against fixtures, and intent
grouping, the main differentiator, depends on them or on an agent calling the MCP tools. A team
timeline of bursts with no intents has no prompt text to show. No developer or team is on record
asking for the tier; the request came from the project owner. That demand exists is an
assumption.

**Finding 4: obligations the tier adds that the earlier text states too softly or not at all.**

1. The prompt default is `include` (`prompts TEXT NOT NULL DEFAULT 'include'` in
   `schema/0006_sync.sql`). Decision #2's "Prompt bodies redacted by default" and the open
   question in §15 read as if the privacy-preserving default had been chosen; it was decided
   otherwise with the user (OQ-2), and the notes under the decisions table say so.
2. Excluding prompts does not exclude paths, agent names or model names. Only titles, bodies and
   checkpoint labels are withheld.
3. Redaction is a list of literal token prefixes (14 capture patterns plus `engd_` and
   `postgresql://`), not detection. It does not cover generic passwords, JWTs, other connection
   strings, customer data or code pasted into a prompt, and it over-redacts words that start with a
   prefix.
4. Visibility is wider than admins: teammates in the same team read the full prompt text.
5. Admin reads are not audited; the log records who changed things and who logged in.
6. Nothing synced is ever deleted; there is no retention and no per-user or per-repository purge.
7. Nothing in the software tells the people being observed. If an install is mandated by an
   employer, the opt-in is the employer's decision.
8. A committed `engram.toml` can only restrict sync, and the line-based reader can miss a root
   `sync = {...}` after a multi-line value (SEC-F4, open).

**Decision recorded: the documents are corrected, and the positioning is left open.**

- README, `DESIGN.md` and the user guide now state both purposes, say the tier supports
  oversight and not recovery, and say what is proven and what is not.
- *Positioning (open, for the project owner):* is Engram a recovery tool with an optional team
  view, or a team oversight tool with local recovery? Position A keeps "the painkiller is restore"
  as the headline and needs step 7. Position B makes the tier the headline and needs step 7, a
  pilot, a demand signal the record lacks, and employee notice, retention, deletion, read-audit
  and legal review first. The documents present recovery first only because that is what is
  tested. They do not choose.
- *Also open:* whether the prompt default should be `exclude`; who may see prompt text (same
  team, admins only, own only); whether console reads are audited; server retention and
  deletion; and whether employees are told before the console is enabled for them.
- *Next step is unchanged:* step 7, a week of real use. Proposed, as an assumption and not a
  decision: if a week of heavy agent use shows no restore and no case where Engram beat git or the
  agent's own checkpoint, do not roll the tier out.
- *Before any rollout of the tier:* a pilot team in `client` mode with the prompt policy decided
  first; real company sign-in and GitHub sign-in; TLS on a real host name; push latency against a
  local database; the Linux-only tests run on Linux; the open low findings closed or accepted
  (SEC-F1 to SEC-F4, M-10, SYNC-9 to SYNC-11, UI-7 to UI-9, R-3); server retention, deletion and a
  backup and restore drill; a read-audit and visibility decision; a written employee notice; and
  the legal and policy review that these documents cannot supply.

**Not decided here, and not claimed:** compliance with any employee-monitoring, privacy or works
council rule; that any team wants the tier; that the sync adds under 5 % to the capture work.

## 13d. `engram run`, `engram rewind` and the conversation fork
*Added 2026-10-31, in the running-log style of §13c: earlier sections are unchanged apart from the
"superseded" markers placed where they said the conversation cannot be reached.*

**Why.** Two tools do jobs Engram did not: StepBack (its listing: wrap Claude Code, Codex, aider or
any command; checkpoint every settled edit burst; rewind the working tree exactly, with best-effort
conversation rewind, without touching branch, HEAD, index, staging area or commit history), and
Claude Code's `/rewind` (a checkpoint per prompt, a menu of prompts, and the actions Restore code
and conversation, Restore conversation, Restore code, Summarize from here and Summarize up to
here; a file that only Bash commands changed is not tracked, and subagent edits, external edits and
symlinked or hard-linked files are not restored). Engram already snapshotted every settled burst,
restored path-scoped and undoably, and built intents from Claude Code and Cursor transcripts. The
work below makes it do the same jobs inside its own safety model. It copies neither tool. The
comparison, with what Engram still lacks, is in [DESIGN.md §2](../DESIGN.md#newer-tools-and-where-engram-now-stands-recorded-2026-10-31).

**What was built.**
- `engram run [--agent N] [--label T] [--record-args] [--quiet] -- <command> [args...]` runs any
  command as a supervised child and records it as one intent, with or without a session adapter.
- `engram rewind` lists a repository's sessions (agent sessions and runs), then a session's
  prompts, newest first, with the files each changed and the snapshot before it. Actions:
  `--code`, `--conversation`, `--both`. It shows a plan and asks to confirm unless `--yes`.
- For Claude Code sessions only, `--conversation` writes a new transcript file holding the
  conversation up to just before the chosen prompt, and prints the `claude --resume` commands.
  **Validated against synthetic fixtures only**, never against a real Claude Code install.
- Local schema version 7: `schema/0007_run.sql`, one table and one index.

**Not built, on purpose.** Summarize from here / up to here. Conversation rewind for Cursor, whose
state is in a SQLite store Engram must not write. An auto-rollback guard. A pseudo-terminal.

### The data model (decisions #43, #47, #57)
A run is one `intent` row (`source = 'manual'`, `adapter = 'run'`, confidence 50) plus one `run`
row keyed by the intent id. The extra table exists because a run has facts that `intent` has no
column for: the end snapshot, the child's exit status or signal, a heartbeat that tells a live run
from an orphan, the argument count and the working directory. Putting them in `journal.payload_json`
was rejected (it cannot be queried by time window and is prunable), and adding a value to
`intent.source` would have meant rebuilding `intent` and changing the enum the central server
validates. Migration 0007 is additive, so a version 6 database migrates in place and ends with an
empty `run`. A version 7 database cannot be opened by an older binary, and there is no downgrade
path: keep a copy of the state directory if rollback matters.

### Attribution (decisions #44, #45, #51, #58)
A run owns no bursts. Its start and end are full scans of the worktree, each recorded as a snapshot
by a path that does not touch the burst-settling thread and does not change the scan memory, the
dirty set or `needs_rescan`.

> **D(R)** is the set of paths whose entry differs between the tree of the start snapshot and the
> tree of the end snapshot. `restore --before <run>` is scoped to **D(R) minus contested paths minus
> paths saved from an editor**.

A path is *contested* when it is also in the diff of another run whose overlap window intersects
this run's, when an MCP-declared intent touched it in the window, or when an Engram restore
rewrote it in the window. The overlap window runs from just before the start scan to just after the
end scan, so a change made during a scan, or after the child exited and before the end scan, is
inside the window that decides who else could have caused it. Intersections are over windows that
contain the scans, so two sequential runs never contest each other, and two overlapping runs
always contest a path they both changed, even if each change was in fact single-owner. Engram
over-reports and does not under-report.

Source for the diagram: `run_scope` in `crates/engramd/src/engine/runs.rs`.

```mermaid
graph TD
    CMD["engram run -- &lt;command&gt;"]
    S0["start snapshot S0<br/>a full scan of the worktree, on an RPC thread,<br/>never on the burst-settling thread"]
    CHILD["the command runs<br/>terminal inherited, no pty, output never captured<br/>SIGINT, SIGQUIT, SIGHUP and SIGTERM are forwarded"]
    S1["end snapshot S1<br/>a full scan again, after the command exits or is killed"]
    DIFF["D = the paths that differ between the tree of S0 and the tree of S1<br/>a tree diff; no burst row is read"]
    OVL{"does another run's overlap window<br/>intersect this run's overlap window?"}
    PEND{"is that run still running,<br/>or did it end without an end snapshot?"}
    REFUSE["restore --before refuses<br/>and names the run it cannot yet tell apart"]
    CONT["contested paths: in another overlapping run's diff,<br/>declared by an MCP intent in the window,<br/>or rewritten by an Engram restore in the window<br/>listed, never restored automatically, include one with --paths"]
    EXCL["paths saved from an editor during the window<br/>are excluded and listed"]
    AUTO["automatic scope = D minus contested minus excluded"]
    PLAN["restore plan, then a pre-restore snapshot, then the restore<br/>engram undo reverses it"]
    WIN["overlap window: from before the start scan to after the end scan<br/>child lifetime: from the command's start to its exit"]
    ADAPT["Claude Code prompt intents, written by the adapter as before<br/>linked to the run when read: same repository, agent family claude,<br/>prompt time inside the child lifetime<br/>two matching runs: shown as ambiguous and linked to none"]
    CMD --> S0
    S0 --> CHILD
    CHILD --> S1
    S1 --> DIFF
    DIFF --> OVL
    OVL -->|"no"| CONT
    OVL -->|"yes"| PEND
    PEND -->|"yes"| REFUSE
    PEND -->|"no"| CONT
    CONT --> EXCL
    EXCL --> AUTO
    AUTO --> PLAN
    S0 -.- WIN
    S1 -.- WIN
    CHILD -.- ADAPT
```
Source: [`diagrams/run-attribution.mmd`](diagrams/run-attribution.mmd).

What this does not guarantee, and says so on every surface:
- Attribution is by time window. Engram cannot tell which process wrote a file, so your own edits
  during the run are in the diff (unless they were editor saves).
- If an overlapping run is still running, or ended without an end snapshot, `restore --before`
  refuses and names it, because the contested set is not yet knowable.
- A run that is abandoned (the supervisor vanished) is found by a stale heartbeat (#49). Its end
  snapshot is approximate and the plan says so.
- A path restored for run 1 may have been changed again by run 2; the plan notes "changed again
  after this run" for up to 20 paths.

### Adapter prompts and runs (decision #50)
The run is not merged with the adapter's prompt intents. The adapter writes `adapter =
'claude_code'` rows exactly as before; a run never writes one. The prompt-to-run link is computed
when read: same repository, run agent family `claude_code` (the agent name `claude`, `claude-code` or
`claude_code`), and the prompt's start inside the child's lifetime. One matching run links the prompt
(`in run <id>`); two or more matching runs show as ambiguous and link to none; none leaves the
prompt unlinked. Evidence is limited to repository, family and time. Another Claude Code session
started by hand in the same repository during the run cannot be told apart and is linked too.
Re-ingesting a transcript, or ingesting a fork, creates no new intent because the natural key
`(adapter, source_ref)` does not change.

### Supervision (decisions #46, #47, #60)
The child inherits the terminal and the environment untouched: no pty, no output capture, nothing
added to its environment. It stays in the supervisor's process group. `SIGINT`, `SIGQUIT`, `SIGHUP`
and `SIGTERM` sent to the supervisor are forwarded, with a rule that avoids delivering a terminal
signal twice when the supervisor's group is the foreground group. Signals are handled in three
phases (setup, running, closing) so none is swallowed. Exit status is the child's, 128+N for a
signal, 125 when recording failed and the command was not run (fail closed), 126 and 127 as in a
shell. The daemon is started in its own process group, so a `^C` aimed at the child does not reach
it. Known limits: a signal handler replaces an inherited `SIG_IGN`, so `nohup engram run -- job &`
is not shielded from the hangup (use `engram run -- nohup job`, decision #60); an external `kill
-INT` of a foreground supervisor is not forwarded. Terminal behaviour (`^Z`, resize, TUIs) was
checked only by pty-driven tests, not by hand with a real agent.

### Arguments and secrets (decision #48)
By default only `argv[0]` (after the secret scanner) and the argument count are recorded; the
other arguments are never read for storage. `--record-args` also stores them locally, never synced,
after the scanner and a mask for the value of a flag whose name contains key, token, secret,
password, auth or credential. The scanner knows token prefixes, so a secret in a positional
argument or after a short flag such as `-p` is stored as typed when `--record-args` is on. In
`client` mode a run syncs as an ordinary intent: the redacted label and agent (by default the
basename of `argv[0]`), times and snapshot ids. The full path, argument count, working directory,
exit status and the `run` table are never synced.

### Rewind (decisions #52, #59)
`engram rewind` is a separate command from `restore` so that `restore <snapshot>` (whole tree) and
`restore --before` (path-scoped) keep exactly their meaning. `--code` is `restore --before` over the
files of the chosen prompt and of every later prompt of the same session, so a rewind undoes the
chosen prompt and everything after it; files no prompt recorded are left alone. It always asks to
confirm unless `--yes`, takes a pre-restore snapshot, and pins the applied paths to the planned
ones. A run is rewound exactly as `restore --before <run id>` is. The MCP approval gate is not
involved and no MCP tool or HTTP route was added: an agent cannot start a rewind or a fork. The web
UI restore dialog gained a list of contested paths and notes for runs.

### The conversation fork (decisions #53 to #56)
The fork reads the original transcript read-only and writes a new file in the same project
directory under a new random session id. It keeps the ancestor chain of the chosen prompt (the
records reachable by `parentUuid` from the record before the prompt), copies those lines byte for
byte except the top-level `sessionId`, and keeps every `uuid` and `parentUuid` unchanged. Keeping
the uuids means Engram's own `(adapter, source_ref)` key does not change, so a fork creates no
duplicate intents. The file is published with a hard link so an existing file is never overwritten,
and its mode is the source's mode masked to `0600`. The fork is refused, with the reason and
nothing written, when no transcript record maps to the prompt, when it is the first prompt, when
the record is a sidechain or not a plain prompt, when a `parentUuid` in the chain is missing, when
the file does not look like what Engram understands (a chain that loops, a repeated record id, a
file that mixes sessions), or when the conversation before the prompt ends in a tool call with no
result. Engram never runs `claude`.

What it cannot do, and says on every surface: the fork keeps the conversation text up to the chosen
point. It cannot reconstruct the model's context beyond that, tool state, permission grants,
`--mcp-config`, `--settings` or `--add-dir` choices, subagent transcripts, or anything Claude Code
keeps outside the transcript, including its own file backups. It is a second copy of a transcript
that may contain secrets, and Engram's secret scan is not applied to transcripts. It is not an
equivalent of `/rewind`.

```mermaid
graph TD
    LIST["engram rewind<br/>the repository's sessions, newest first:<br/>agent sessions and runs"]
    PROMPTS["engram rewind --session &lt;id&gt;<br/>prompts, newest first, with the files each changed<br/>and the snapshot taken before it"]
    PICK["--to &lt;prompt id&gt; with --code, --conversation or --both<br/>on a terminal: numbered lists instead of flags"]
    PLAN["the plan is printed<br/>--dry-run stops here"]
    CONFIRM{"confirm<br/>always, unless --yes"}
    NOCHANGE["nothing changed, exit 0<br/>not a terminal and no --yes: exit 1, nothing changed"]
    WHICH{"which action?"}
    FORK["conversation fork, Claude Code only<br/>reads the original transcript, writes one new file<br/>validated against fixtures only"]
    FOK{"can the fork be made?"}
    REFUSED["exit 1, nothing written<br/>no record maps to the prompt, first prompt,<br/>unanswered tool call, Cursor session, or a run<br/>with --both, no file is restored either"]
    NEWFILE["new session id, mode 0600, original untouched<br/>prints the claude --resume commands"]
    CODE["code restore: restore --before over the files of the chosen prompt<br/>and of every later prompt of the session<br/>a pre-restore snapshot is taken first"]
    COK{"did the restore succeed?"}
    DONE["done, exit 0<br/>engram undo reverses the code restore"]
    FAILED["exit 1 when nothing was changed<br/>exit 3 when --both had already written the fork:<br/>the unused fork file is named"]
    LIST --> PROMPTS
    PROMPTS --> PICK
    PICK --> PLAN
    PLAN --> CONFIRM
    CONFIRM -->|"no"| NOCHANGE
    CONFIRM -->|"yes"| WHICH
    WHICH -->|"--code"| CODE
    WHICH -->|"--conversation"| FORK
    WHICH -->|"--both: fork first"| FORK
    FORK --> FOK
    FOK -->|"no"| REFUSED
    FOK -->|"yes"| NEWFILE
    NEWFILE -->|"--conversation"| DONE
    NEWFILE -->|"--both"| CODE
    CODE --> COK
    COK -->|"yes"| DONE
    COK -->|"no"| FAILED
```
Source: [`diagrams/rewind-flow.mmd`](diagrams/rewind-flow.mmd), drawn from `crates/engram-cli/src/rewind.rs`
and the `fork` module beside it.

### Cost, measured
Release builds on one laptop, 8 alternating baseline/after pairs against the unmodified `main`
(20 000-file repository, 30-file burst), medians: attach 7.196 s against 7.273 s, checkpoint 59.5 ms
against 62.9 ms (+5.5 %, within the baseline's own range of 57.9 to 76.7 ms), snapshots listing
42.4 ms against 40.5 ms, restore of 30 files 282.1 ms against 280.8 ms, and edit to snapshot
1.383 s against 1.527 s (+0.144 s, +10.4 %). That last figure is polled every 200 ms and its values fall
in two clusters about one poll step apart, so +0.144 s is one step, and 5 of 8 high values against
2 of 8 is not statistically distinguishable at n = 8. The conclusion is that no slowdown was
demonstrated and a small one, up to about one poll step, is not ruled out. The machine was not
quiet (load average 9 to 28). `git diff 262098c..HEAD` touches nothing in `engram-watch` or
`engram-git`. A run itself scans the worktree twice; its cost is covered by the ignored test
`engram_run_overhead_on_a_large_repository`, which was not run for these numbers.

### Not verified
- Anything about a real Claude Code: that `claude --resume` loads a fork, that the full history
  shows, that duplicate record uuids across two files in one project are accepted, that dropping
  `ai-title` and `queue-operation` records is harmless, how a real compacted transcript looks. No
  `claude` is installed on the machine that built this and no model was called.
- Terminal behaviour of `engram run` with a real interactive agent.
- Linux. PostgreSQL acceptance of a run-shaped intent. How the web UI restore dialog renders in a
  browser.
- That the adapters' intents match what real sessions did (unchanged: fixtures only).
- Step 7, real use for a week.


## 14. Recorded decisions

| # | Decision | Rationale |
|---|---|---|
| 1 | SQLite, not a server database | Measured: 3 ms of a 100 ms budget. Per-laptop writes are already perfectly sharded across N developers; centralising them converts an embarrassingly parallel workload into a contended one and puts a network hop in the path that must never fail. See #2 for the company-scale need |
| 2 | `MetadataSink` seam in phase 1, implementations later | Company-scale aggregation is a real requirement but it's a read/analytics workload on ~1% of the row volume (≈15 writes/sec across 500 engineers). It belongs behind a batched, redacted, idempotent push from a durable local buffer — which is what SQLite is. Prompt bodies redacted by default. MySQL or Postgres can implement the sink; nothing local changes |
| 3 | Ref per snapshot, not an oplog chain | Retention requires dropping old snapshots. In a chain that's a history rewrite invalidating every stored sha |
| 4 | Snapshot commit parents onto HEAD | Base commit stays reachable; stock git can diff snapshots. Cost: dropped commits stay reachable, needing `forget --purge` (§8) |
| 5 | Raw worktree bytes, filters bypassed | Byte-exact restore beats `git checkout` interoperability. Also avoids a gitoxide gap |
| 6 | Snapshot every burst close | Makes "before" free: the previous close is the next burst's pre-state |
| 7 | Deny rules union-only across config levels | A repo config that could *remove* a builtin deny is an exfiltration vector for everyone who clones it |
| 8 | Omissions recorded and surfaced, never silent | Believing a restore was complete when it wasn't is worse than being told a file couldn't be captured |
| 9 | `pre_restore_snapshot_id NOT NULL` | Makes "restores are always undoable" a storage invariant no future code path can regress |
| 10 | Agent-initiated restore gated behind MRTR approval | An agent silently reverting a developer's work is the worst failure this tool can have |
| 11 | Per-machine index, not per-repo | Cross-repo queries; survives `git clean -xfd`; repo identity re-attaches after a move |
| 12 | macOS + Linux only in phase 1 | Windows needs named pipes, different mode/symlink semantics, and path casing work. Real effort, no phase 1 learning |

Added after the original twelve, in the order they were taken:

| # | Decision | Rationale |
|---|---|---|
| 13 | Retention horizons 14 d / 30 d, not 48 h / 14 d | The first month of use must never delete something a user could still reach for. 48 hours of complete history does not build trust in a tool whose pitch is getting work back (§8) |
| 14 | Automatic GC off by default, `Policy::conservative()` when on | Snapshot deletion is irreversible. A background sweep that starts after an upgrade is not a trade to make unasked, and when asked for it may only drop what nobody could plausibly want — strictly weaker than manual GC, with a test asserting it (§8) |
| 15 | Notices delivered on the agent's next tool call, not pushed | Revision 2026-07-28 has no server-initiated messages and `discover` advertises `tools.listChanged: false`. Push was **rejected as unavailable**, not as undesirable. Repeat until acked, capped at three; no notice for an `mcp` requester, which already had the result (§9) |
| 16 | `is_mutating` and `is_destructive` are separate predicates | GC touches no file in the worktree and yet deletes history irreversibly. Folding it into `is_mutating` weakens the flag that gates restore; treating it as a read lets a browser click delete history. The same split is why `engram_ack_notices` is non-mutating — it writes Engram's index, not the repository (§10) |
| 17 | A scanner with resolve-or-drop, not tree-sitter | Finding an import is the easy half; resolving one to a file is the hard half and no grammar helps with it. An edge exists only if it lands on a path in the snapshot tree, so a mis-scan produces nothing. A *wrong* edge would put "depends on" in front of a destructive operation (§6) |
| 18 | Symbol change as a hashed block per symbol, not a name-set diff | Editing the body of `fn thing()` leaves the name exactly where it was while changing everything an importer depends on. Comments and strings stripped, whitespace ignored; `impl T` attributes to `T` (§6) |
| 19 | Import edges scanned from the snapshot tree, not the worktree | Capture policy is already applied, so the scanner cannot open a file the policy refused; there are no races against a running agent; and the tree doubles as the existence check resolution needs. Re-deciding the policy question in a second place is how two answers eventually disagree (§6) |
| 20 | One self-contained HTML file, hand-written HTTP server, loopback only | §13a. The surface is a list, a detail pane and a confirm dialog; the API is a remote file-deletion primitive, so there is no option to bind anything but `127.0.0.1` |
| 21 | MCP approval token is a random handle, not an HMAC | A 256-bit index into a table this process owns carries no claims, so there is nothing to forge — a tampered token simply fails to resolve. HMAC would add a key to manage for no gain |
| 22 | No new crate for the views | Pure analysis in `engram-graph`, SQL in `engram-store`, history in `engram-git`, composition in `engramd::views`. A views crate would need all three, which is where the daemon already sits (§13b) |
| 23 | Views computed on demand under stated budgets, no cache and no warm-up | 1 000 symbol files, 500 dead-code files, 1 200 ms and 1 MiB per blob per request. Revision 3's caches and warm-up produced four review findings from one decision, so the decision was reversed (§13b) |
| 24 | A derivation ledger on every view answer | A number is measured or absent with a reason, and `views::ledger::publishable` is the one gate. Paths that bypass it are open defects, listed in §13b and README |
| 25 | Scan memo keyed on blob and `SCANNER_VERSION`; full pass fenced on a sequence, not a clock | An upgrade must re-derive edges for unchanged files, and two concurrent writers need an order a wall clock cannot promise (§3, §13b) |
| 26 | `engramd` parses argv strictly, before any path is resolved | An ignored argument once made `engramd --version` migrate a live index. An argument the daemon does not understand means the caller wanted something it is not doing (§13b) |
| 27 | Not-covered health dimensions are a constant, not stubs | `NOT_COVERED` lists test coverage, security findings, performance, documentation drift and complexity with reasons, and no code path can emit a number for them (§13b) |
| 28 | The outbox row is written in the same transaction as its event | A crash between the two would either push an event that was rolled back or never push one that committed. In one transaction it is both or neither; the burst path pays one small insert, and only when the repository is opted in (§13c) |
| 29 | The payload is built at push time, not at enqueue time | The outbox holds a reference, so capture does no serialization or redaction, the payload carries the latest version of a mutable intent, and a row can be rebuilt after a client upgrade (§13c) |
| 30 | The secret patterns moved to `engram-core` | Redaction runs on both ends, and `engram-core` is the one crate every binary already links. `engram-watch` re-exports it, so capture's scanner is unchanged. The two redact-only patterns (`engd_`, `postgresql://`) are not added to capture's refusals, which would change local mode |
| 31 | Blocking `ureq` with rustls in the daemon | The daemon is synchronous threads. A blocking client on the sync thread adds no runtime; `reqwest::blocking` would start tokio inside `engramd` |
| 32 | tokio and axum only in the server | A multi-user, network-facing service needs a maintained HTTP stack. The loopback UI of §13a stays hand-written, and `engramd` links no async runtime (checked with `cargo tree`) |
| 33 | Visibility is enforced in the query layer | Every read takes a `Viewer` or an `Admin` that only the session guard can construct, and the SQL carries the rule, so a new route cannot forget it. Route guards check the role first, as a second line |
| 34 | Same team sees same team; admins see all | The default the task asked for. A member or viewer sees their own events and those of users sharing a team; no team means only their own; repositories are not a boundary |
| 35 | The audit log is append-only by trigger | `UPDATE`, `DELETE` and `TRUNCATE` fail in the database, not only in code. The table owner can drop the trigger, which is the accepted residual risk of a compromised server host |
| 36 | The installer is two subcommands, not a shell script | Units and config are rendered from checked-in templates and unit-tested in Rust; secrets are never interpolated into a shell; client mode needs the daemon's login RPC, which only the CLI speaks; one binary per tier means the installer always matches the build it installs |
| 37 | `SendSIGKILL=no` in the systemd units, and the installer stops the daemon with `engram stop` | A stop that times out must not kill a daemon mid-restore. launchd escalates to SIGKILL after `ExitTimeOut` and that cannot be turned off, so the installer and the docs stop the daemon first |
| 38 | An outbox `touch` counter | At most one pending row per subject. A change during a push bumps `touch`, and the ack deletes only the version it sent, so the newer version goes out next instead of being lost |
| 39 | Batch-scope versus event-scope rejections | Only a value fault inside one event dead-letters that event. A version skew, or a rule tightened for every event, is batch-scope: the outbox is kept and `doctor` is degraded, instead of every event being bisected into a dead letter |
| 40 | `bootstrap_admins` makes the first admin only | It applies only while no admin exists, under an advisory lock, and a used spec is recorded and never matched again, so a reused GitHub login or email cannot become admin later. Deployments use `github-id:<n>`, which GitHub does not reassign |
| 41 | 401 for the token's state, 403 for the user's state, with an hourly probe | A deviation from R-SYNC-7.3, which had one rule for both (design review LOW-9). A 401 (token revoked or expired) stops pushing until `engram login`. A 403 (user disabled, pending or made a viewer) is something an admin can undo, so the token is kept, pushing pauses, and `GET /api/v1/sync/status` is probed hourly; pushing resumes within an hour of a re-enable, with no new login and no second device |
| 42 | 256 KiB per event and 960 KiB per batch, with list truncation | The server's body cap is 1 MiB, and one valid event with 1 000 long paths could otherwise exceed it and block the outbox. File lists, paths and blast-radius rows are cut and the event says so (`files_truncated` and the like): detail is lost, never the event |
| 43 | A run is an `intent` (`manual`/`run`) plus a `run` table | A run has facts `intent` has no column for (end snapshot, exit status, heartbeat, argument count, working directory). `journal.payload_json` cannot be queried by time window, and a new `intent.source` value would change the enum the server validates. Migration 0007, additive |
| 44 | Attribution is the diff between the start and end snapshot trees | No burst row is read, so the result does not depend on when the watcher delivered events, on burst boundaries or on a daemon restart. It cannot tell which process wrote a path, and says so |
| 45 | Boundary snapshots are warm full scans on RPC threads | Correctness over speed: an incremental end snapshot is faster and can miss late watcher events. Cost scales with the repository and is stated in `--help` |
| 46 | The child shares the supervisor's process group; no pty; four signals forwarded; a foreground rule | The child sees the same terminal it would see without the wrapper. The cost is one corner: an external `kill -INT` of a foreground supervisor is not forwarded. The alternative (own group plus job control) needs a pty test rig |
| 47 | The daemon starts in its own process group | Terminal signals go to the foreground group, and the child shares the supervisor's group, so a daemon started in that group would receive a `^C` aimed at the child |
| 48 | Arguments are not stored unless `--record-args`, then redacted and local only | Command lines carry keys. The scanner knows prefixes, so a flag-name mask is added, and neither closes the gap for positional secrets. Documented next to the flag |
| 49 | Orphaned runs are found by heartbeat staleness | A killed supervisor cannot write its own end. Readers reconcile stale runs to `abandoned` with an approximate end snapshot, and a late `RunEnd` corrects it |
| 50 | The prompt-to-run link is derived when read, never written | Adapter and run never create each other's rows, so duplicates cannot exist. Two matching runs are shown as ambiguous, never picked |
| 51 | Contested paths are excluded from the automatic scope and listed | Over-report rather than guess: a path both of two overlapping runs changed is restored only with `--paths` |
| 52 | `rewind` always confirms; its code scope is the chosen prompt and every later prompt of the session | A rewind undoes the prompt and what followed it, as `/rewind` users expect. It confirms even for small plans, unlike `restore` |
| 53 | `rewind --both` forks first and exits 3 on a partial result | The fork only adds a file; the restore rewrites the tree. The only possible partial result is an unused file, which is named |
| 54 | The fork keeps the ancestor chain, copies bytes except the top-level `sessionId`, and refuses on doubt | A prefix of the file would keep sidechains and abandoned branches. A dangling `parentUuid` is refused rather than repaired. Validated against fixtures only |
| 55 | The fork is published with a hard link beside the source, with the source's mode masked to `0600` | A link fails if the target exists, so nothing is overwritten; a transcript copy must not be more permissive than `0600` |
| 56 | A cut that leaves an unanswered tool call is refused, checked over the whole kept chain | The safe direction costs a refusal, not a corrupted fork. It may refuse cuts a real Claude Code would accept; relax after a real-install check |
| 57 | Boundary snapshots are pure side snapshots | No `last_tree`, dirty set or `needs_rescan` change, so a run cannot make the next burst snapshot wrong. Shown by a state-equality test and a 50-iteration stress test |
| 58 | The overlap window includes both scans (`window_start`, `window_end`) | A change made during a scan or after the child exited is in the diff, so it must be in the window that decides who else could have caused it. The child lifetime is kept for display and prompt linking |
| 59 | The web UI restore dialog shows contested paths and notes; apply is recomputed and bounded by D(R); `rewind` pins planned paths | A run can be restored from the browser, and the dialog would otherwise hide the contested list. No route was added |
| 60 | `engram run` handles signals in three phases and does not preserve an inherited `SIG_IGN` (`nohup`) | The only way to keep it is an audited `unsafe` call that the crate forbids. Documented in `--help`: use `engram run -- nohup job` |
| 61 | The run code is a child module of the daemon's `engine` | It needs the engine's private helpers. The tripwire tests `sync_boundary.rs` and `run_boundary.rs` check that nothing on the sync path reads the `run` table |

**Note on #2 (`MetadataSink`), added with the centralized tier.** The seam is built, without a
trait, in three parts: `sync_outbox`, the durable buffer written in the event's transaction (#28);
`engram-wire`, the typed metadata-only contract with the validator both ends share; and
`engram-sync::push`, the transport. Capture code writes a reference row and never calls into a
sink, so the table is the seam. The server is PostgreSQL, as the rationale of #2 allowed. Prompt
bodies are not "redacted by default" in the sense #2 wrote: they are synced with secret-shaped
tokens redacted, and a repository can exclude prompt text entirely (`engram sync prompts exclude`,
or `[sync] prompts = "exclude"` in a committed `engram.toml`). That was decided with the user for
this work (OQ-2). *Added 2026-10-28:* the stored default is `include`, so a repository that is
opted in with no other flag sends prompt text; and excluding prompts withholds only titles,
bodies and checkpoint labels, not paths, agent names or model names.

---

## 15. Open questions from the parent doc

**Retention and GC for `refs/intent/*`** — answered in §8 and **implemented**. Tiered decay with
pinning, four hard protections around anything undo depends on, and no unprompted `git gc`. The
byte budget became a snapshot-count cap, because `repo.bytes_added` is approximate by design.
Automatic sweeping is off unless asked for.

**Restore versus a live agent's context** — not in the parent doc at all, and it should have been.
Answered in §9: a durable notice queue delivered on the agent's next tool call, because MCP gives
the server no way to interrupt one. The conversation-state half is **not** answered and cannot be
from outside an agent host. *Superseded in part (2026-10-31):* a Claude Code transcript can be
forked into a new file up to a chosen prompt (§13d); the host's live context still cannot be reached.

**Should intent be pushed to the remote?** Local-only in phase 1, designed so it needn't stay
that way: ULID identity, a narrow publishable subset, bodies redacted by default. Publishing is
decision #2's sink, opt-in per repo. Prompt text is the most privacy-sensitive data this tool
holds and the default has to reflect that.

*Superseded (2026-10-28), answered by the centralized tier (§13c).* Intent is pushed, opt-in per
repository, from `client` installs. "Local-only in phase 1" was true then and is true of `local`
mode now. "Bodies redacted by default" was not what was built: the default is `include`, with
secret-shaped tokens redacted, and a repository can exclude prompts. The sentence "the default
has to reflect that" was not honoured, by a decision made with the user (OQ-2); whether it should
be changed is open (see the purpose reassessment in §13c).

**Multi-repo / monorepo boundaries** — phase 1 scopes to the git worktree, with linked worktrees
as sibling rows sharing an object database. Monorepo project boundaries matter for blast radius,
which is phase 3; it'll need a `project` table and an `engram.toml` `projects` declaration, and
that's a migration, not a redesign.

*Correction:* blast radius did not wait for phase 3 and is built (§6), but in a form that does
not need project boundaries — it answers a question scoped to one restore in one worktree rather
than a question about the shape of a codebase. The `project` table is still what a monorepo view
would need, and nothing has been built that presumes its absence.

**Attributing a human edit mid-agent-burst** — answered in §7 via per-path
`file_change.origin`. Editor saves and bare FS writes are distinguishable, confidence is stored
rather than asserted, and post-hoc burst splitting stays available later.

**Cheap per-test coverage** — unresolved, and phase 1 shouldn't pretend otherwise. It stays a
labelled heuristic in phase 3. Promoting it to a headline feature requires evidence from at
least two ecosystems that per-test coverage is obtainable without meaningfully slowing anyone's
test suite.

---

## 16. Risks

| Risk | Mitigation | Residual |
|---|---|---|
| Snapshotting untracked files captures secrets | Default-deny, union-only widening, secret scan on first sight, recorded omissions, `policy explain` | Novel secret shapes get through. Needs review before the first external user |
| History rewrites don't remove secrets, because `refs/engram/*` keeps them reachable | `engram forget --purge`, documented prominently | Users who don't know to run it |
| `git push --mirror` publishes prompts and untracked files | `doctor` warns on mirror/push-refspec configs | Cannot be prevented from inside the tool |
| Agent log formats break | MCP is the guaranteed path; adapters degrade loudly and never affect correctness | Coverage gaps for agents without MCP |
| Watcher misses events → `incremental` snapshot is wrong | Overflow detection, `needs_full_scan`, boundary snapshots, honest `fidelity` | A window between the miss and the next reconcile |
| Restore destroys uncommitted work | Mandatory pre-image enforced by schema, planned ops committed before applying, resumable, `--dry-run` default over 200 ops | Non-atomic across files; recoverable, not preventable |
| Reftable repos | Detect at attach, subprocess fallback or refuse clearly | Falls back to shelling out |
| Background indexing spins fans | Capped pools, low-priority threads, explicit budgets | Needs continuous measurement to stay true |
| Nobody wants it | Phase 1 is deliberately UI-free so the painkiller is tested naked, at terminal-speed, before anything is built on top | The parent doc's CodeSee warning stands |

Four more, added as the implementation found them. None is mitigated to zero and none should be
read as closed:

| Risk | Mitigation | Residual |
|---|---|---|
| The session adapters have never run against a live Claude Code or Cursor install | Fixtures built from published format documentation; nothing load-bearing depends on an adapter; `unavailable` is distinguished from `degraded` | **"Works with any agent" is a claim about the MCP path and an untested hope about the rest** (§7) |
| `worktree_cache` is declared and never written, so the stat cache dies with the daemon | None. The in-memory cache is correct within a run | First capture after every restart re-hashes what it touches; §4's "free forever" is false across a restart (§3) |
| A large burst is over the latency budget | None available: cost is one blob plus its tree path per file, and packing needs a pack-index writer gitoxide does not have | **≈1.7 s for 500 files, against a sub-second target** (§13) |
| The web UI was built before step 7 ran | It is a list with no graph, loopback-only, and the HTTP API is the contract so the page is replaceable | The CodeSee risk is deferred rather than retired — nobody has used the CLI for a week (§13a, §17) |
| Restore semantics differ between two commands that look alike | `--before` is path-scoped, a bare snapshot restore is whole-worktree, `undo` is path-scoped from `restore_op`; plans are printed and large ones require confirmation | A user who reads one as the other. This cost a real file once (§6) |

Added with the centralized tier and its reassessment (2026-10-28, §13c). None is closed:

| Risk | Mitigation | Residual |
|---|---|---|
| Prompt text and paths are readable by teammates and admins, and the developer is the observed party | Sync is off until a repository is opted in; `local` mode sends nothing; `--no-prompts`, `engram sync prompts exclude` and a committed `[sync] prompts = "exclude"` withhold prompt text; a committed `engram.toml` can only restrict | The default is `include`; paths, agent and model names are sent even with prompts excluded; no employee notice exists; employee-monitoring rules in a given setting are unknown |
| Nothing synced is deleted, and console reads are not audited | None built | No retention, no purge, no read-audit; any deletion request or data-protection duty has nothing to act on |
| The server is a network-facing store of prompts and paths | Authorization matrix, CSRF and Origin/Host checks, TLS mode, hashed tokens, append-only audit log by trigger, two security reviews | The server host and its admin are trusted (A-3); the audit trigger can be dropped by the table owner; real GitHub login, TLS on a network address and production hosting are untested; SEC-F1 to SEC-F4 and M-10 are open |
| The tier's value is unproven and it was built before the bet was tested | None; this row is the statement | No developer or team is on record asking for it; if step 7 fails the tier shows a team data that is not useful |
| Recovery and oversight pull the product in different directions | Recovery code paths are unchanged and the server cannot reach a worktree | Positioning is open; a governance feature may lower developers' willingness to use the local half (an assumption, unmeasured) |
| Redaction is a list of literal token prefixes | Runs on both ends; both ends use one pattern list | Does not detect code, passwords, JWTs or customer data in a prompt; over-redacts words that start with a prefix |

Added with the views (§13b):

| Risk | Mitigation | Residual |
|---|---|---|
| A view publishes a confident number the ledger never saw | `views::ledger::publishable` as the single gate; `—` for absences; notes that name each blind spot | ~~**Open:** H1, H2, M1 and M2 (review of `801bc5f`) each publish a wrong or unmeasured answer as complete.~~ Fixed on `main` (§13b, "What the review fixes changed"). **Open:** L1 (the graph's symbol level cannot page past 1 000 files) and L2 (`dependents` printed as firm while the import graph is incomplete). Listed in README's Known gaps |
| The zero-default grep guard is the only enforcement of "never zero-filled" | `no_number_under_views_is_defaulted_to_zero` and the file-list guard beside it | It covers three spellings in seven files and runs only under a local `cargo test`; this repository has no CI |
| `restore <intent>` silently becomes `restore --before <intent>` | The plan names the target snapshot, and `engram show` names the before-snapshot | After `gc` drops an intent's burst snapshot, nothing in the output says the target changed (§13) |

---

## 17. Build order

- [x] **1. Workspace + `engram-store`.** Eight crates at the time — nine now, `engram-graph`
  arrived in step 6c — migration 0001 applying to a real
  file, and a conformance test that drives every `engram-core` enum through the live
  `CHECK` constraints in both directions — so a variant added without a migration fails
  the build rather than failing on a user's laptop. `engram-watch`'s burst machine and
  `engram-intent`'s attribution rule are also done, being pure logic that needs no I/O to
  test. 44 tests, clippy clean at `-D warnings`.
- [x] **2. `engram-git`.** Full and incremental capture, content-addressed blob dedup,
  commit and ref writing, capture policy trait, commit trailers. 63 tests. The safety
  contract is verified against real repositories: snapshotting leaves HEAD, the branch,
  `git status --porcelain=v2`, the reflog and the index byte-identical, `git fsck --strict`
  accepts every tree, and no reflog is created under `refs/engram/*` (which would pin
  objects past retention and defeat GC). **Benchmarked — and the headline claim did not
  hold; see §13.**
- [x] **3. `engram-watch` filesystem adapter.** `notify` wiring, event translation,
  gitignore evaluation, the real capture policy, and the content secret scanner, feeding
  the burst machine from step 1. The reconcile path is in from the start: `notify`'s rescan
  flag and watch-limit errors both land on a single `Rescan` event, which the daemon turns
  into `needs_full_scan`. 64 tests including 8 end-to-end pipeline tests that drive real
  filesystem writes through a real watcher into a real git snapshot. **Two security bugs
  found by those pipeline tests — see below.**
- [x] **4. Restore**, with crash recovery and a durable SQLite journal. 29 tests. The
  fault-injection tests kill a **real child process** with `abort()` mid-apply — no
  unwinding, no destructors, no flush — then drive recovery over whatever survived on disk,
  in both directions. A separate test aborts at six different points and asserts every file
  is either wholly the old content or wholly the new one, never torn. Simulating a crash
  with an error return would have tested the recovery logic while quietly guaranteeing the
  filesystem was left tidy, which is the part a crash does not guarantee.
- [x] **5. MCP server** against the 2026-07-28 revision, with agent-initiated restore gated
  behind MRTR approval. 59 tests, most of them adversarial: trying to skip the prompt, forge a
  token, replay an approval, and redeem a one-file approval against a 400-file plan. Verified
  live as a subprocess over stdio. `engram mcp` is wired, with a backend that fails honestly
  until the daemon's RPC server exists (step 6) — the MCP process must never open the index
  itself, or it becomes a second writer.
- [x] **6. Daemon RPC server and CLI.** 260 tests, including 8 acceptance tests that drive the
  real `engram` and `engramd` binaries over a real socket against real git repositories and
  assert all six criteria from §1. Verified by hand against a clone of this repository: an agent
  declares an intent over MCP, edits three files, the developer then makes two unrelated changes,
  and `engram restore --before <intent>` reverts exactly the agent's three while reporting the
  other two as left alone — with HEAD, the branch, history and the index unmoved, and `engram
  undo` bringing the session back.
- [x] **6a. Competitive gap closure.** Prompted by a survey of what shipped while this was being
  built: Claude Code's `/rewind`, Cursor's automatic checkpoints, Copilot CLI's `/undo`, VS Code's
  per-edit Keep/Undo, Windsurf and Cline. Restore is no longer a differentiator on its own, and
  `DESIGN.md` §2's prior art does not mention any of it. Five gaps closed — 383 tests:
  - Retention and GC (§8), the only gap that got worse with use.
  - Telling a live agent the tree moved (§9), the gap that made restore actively fight the agent.
  - `engram redo`, plus `undo` corrected from whole-worktree to path-scoped (§6) — a data-loss
    bug, verified by reverting the fix and watching the test fail.
  - Session adapters for Claude Code and Cursor (§7), the difference between "works with any
    agent" as a claim and as a fact.
  - `engram diff` content (§6), which had listed filenames and nothing else.

  Two defects found in passing: `DiffFile.change` reported deletions as `"add"` because it was
  derived from a restore plan, which describes the inverse transformation; and an `engram-rpc`
  test was flaky one run in forty because a server thread could drop its listener before the
  client connected.
  *Added 2026-10-31:* §13d records a second round of the same kind, against StepBack and `/rewind`.
- [x] **6b. Restore-scoped blast radius.** Prompted by looking at what Repowise ships. Their
  blast radius is symbol-level, from a compiler-validated call graph across 26 languages, and
  answers "what breaks if I change this" before an edit — competing with that directly would be
  a bad trade and this does not try to. The question here is the one Engram alone can ask:
  *what does a path-scoped restore leave stranded*, answered from burst-level co-change in data
  the tool already stores. See §6. 408 tests.

  Found while building it: `Risk` derived `Ord` with its variants declared worst-first, so
  ranking "descending by risk" sorted the **weakest** couplings to the top of a warning list.
  The enum no longer derives `Ord` and severity is an explicit `rank()`. Also, the result cap
  was applied in SQL ordered by support while the real ranking is by confidence, so a
  100%-confidence coupling could be discarded before it was ever ranked; the query now
  over-fetches and truncates after sorting.

  ~~**Not built, deliberately:** symbol-level or import-level static edges. The co-change signal
  should be used in anger first — it is already strong enough to find the test file that moves
  with a handler — and the evidence for adding a parser should come from it falling short.~~
  **Superseded by 6c.** The evidence arrived from the same place the deferral expected it to:
  co-change is correlation and cannot be made into anything else, so it can never say "depends
  on" in front of a destructive operation. What changed is the cost estimate — a resolver with
  no parser turned out to be the cheap part, and it is the parser that was never needed.
- [x] **6c. Import edges, then symbol narrowing.** `engram-graph` (§12), migrations 0003 and
  0004, wired into the same blast-radius answer as co-change: a file appears for either reason,
  the basis is stated per file, and appearing for both is the strongest warning available. 503
  tests, clippy clean at `-D warnings`.

  Measured on this workspace rather than asserted: Cargo crate names and `go.mod`'s `module`
  line take resolved edges from 94 to 184, and files holding unresolvable imports from 276 to 73
  (the rest being `std`, `gix`, `serde` and friends, correctly absent). The 184 is a tier 2
  measurement; this step's resolver fix for bare in-crate paths such as `use ids::SnapshotId`
  added ten more, so the figure to quote now is 194. Of those 194, 178 carry symbol names, so
  92% are narrowable; Go stays file-level because narrowing a package import needs call sites.

  Found while building it: a line-oriented declaration matcher credits a method body edit to the
  *method* rather than to the type its `impl` block describes, so an importer of the type is told
  nothing it used had changed. Brace-depth tracking is what keeps "top level" meaning top level,
  and `impl T` folds into `T` for change detection.
- [x] **6d. Architecture, Code Health and Knowledge Graph views.** Commits `d8e8032`..`801bc5f`,
  §13b. 808 tests passing, 5 ignored, clippy clean at `-D warnings`. Two defects the views would
  otherwise have inherited were fixed on the way: the scan memo that never re-derived after an
  upgrade (migration 0005) and `engramd`'s ignored argv. A third, the symbol index publishing
  "1 000 of 1 000, complete" after dropping 101 files, was found by the large-corpus verification
  and fixed in `801bc5f`. The code review of `801bc5f` returned NEEDS_CHANGES (2 HIGH, 6 MEDIUM),
  and none of its findings is fixed yet. *Superseded:* all eight, with G5–G7, are fixed on `main`
  (`5abd3a6`..`6e21258`, §13b "What the review fixes changed"); 844 tests
  passing, 6 ignored.
- [x] **6e. `engram run`, `engram rewind` and the conversation fork** (§13d, decisions #43 to #61).
  Built on the branch `feature/run-rewind` after the work above and before step 7: 1 587 tests
  passed, 0 failed, 94 ignored at `a4066ba` (macOS).
- [ ] **7. Use it for a week** before writing a single line of UI. This is the step the whole
  phase exists to reach. **Still not done**, and two things have now been built ahead of it — the
  web UI (§13a) and blast radius (§6). Each makes the eventual answer more expensive to act on,
  which is the cost of building out of order, recorded rather than argued away.

  *Correction:* three things are now built ahead of it. The three views (§13b) are the third.
  *Correction (2026-10-28):* four. The optional centralized tier (§13c) is the fourth. It does not
  test the restore bet and it adds a server and a privacy surface; the answer to step 7 now has
  more to unwind if it is negative.
