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

**Working, unpolished.** All six implementation steps of the
[build order](docs/DESIGN-PHASE1.md#17-build-order) are done. 383 tests, including acceptance
tests that drive the real binaries against real git repositories.

You can point it at a repository today:

```sh
cargo build --release
engram init                          # start watching this repo
engram list                          # what has been recorded
engram restore --before <intent>     # undo a session
engram undo                          # and undo that

engram blast-radius <intent>         # what else usually moves with these files
engram adapters                      # pull in Claude Code / Cursor sessions
engram gc --dry-run                  # what retention would drop, and why
engram pin <snapshot>                # keep one regardless
engram notices                       # restores no agent has been told about yet
```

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

It leads with a timeline of intents, not a graph — see the strategic bet below. **There is still no
code map**; structural blast radius is phase 3.

## Design

| Document | Contents |
|---|---|
| [`DESIGN.md`](DESIGN.md) | Problem, prior art, strategic bet, phasing |
| [`docs/DESIGN-PHASE1.md`](docs/DESIGN-PHASE1.md) | Phase 1 engineering design: architecture, snapshot/restore algorithms, capture policy, MCP, recorded decisions |
| [`schema/0001_init.sql`](schema/0001_init.sql) | The data model, with the measurements that justify its shape |
| [`schema/smoke_0001.sql`](schema/smoke_0001.sql) | Executable documentation of the write order |

The strategic bet, stated plainly because it drives every other decision: **the painkiller
is restore, not visualisation.** CodeSee built the beautiful map, raised ~$10M, and shut
down in 2024. Phase 1 therefore ships no UI at all — if `restore` isn't compelling from a
terminal, no amount of graph is going to save it.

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
  one. So the news rides along on the agent's next tool call, and repeats until it is
  acknowledged. Without this, restore fights the agent whose damage it was undoing.
- **A scoped restore says what it is leaving behind.** Reverting one session's files can
  strand a file outside the scope that always changes with them. The restore plan names those
  files from your own edit history — correlation, not static analysis, and labelled as such.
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
  an agent host, so it tells the agent instead. That is weaker.
- **It does not branch.** The timeline is linear; you can go back, not sideways.
- **It has no code map.** Structural blast radius is phase 3.

What it has that in-agent checkpointers structurally cannot: one timeline across every agent,
work that outlives a single session, coverage of shell commands and untracked files rather
than just tool-mediated writes, and secret scanning before anything reaches an object.

## Building

Rust stable, no other prerequisites — SQLite is compiled in.

```sh
cargo test --workspace        # 383 tests
cargo clippy --workspace --all-targets -- -D warnings
cargo run --bin engramd       # creates and migrates the index, then exits
```

Phase 1 targets macOS and Linux. Windows needs named pipes, different mode and symlink
semantics, and path-casing work; it buys no phase 1 learning.

## Layout

```
crates/engram-core     domain types; enums mirroring the SQL CHECK constraints
crates/engram-store    the schema, the restore journal, retention, notices
crates/engram-git      snapshot and restore against the git object database
crates/engram-watch    watching, burst detection, capture policy, secret scan
crates/engram-intent   MCP server and attribution
crates/engram-rpc      wire types and transport shared by daemon, CLI and MCP
crates/engramd         the daemon: socket server, watch threads, single writer,
                       session adapters for Claude Code and Cursor
crates/engram-cli      the `engram` binary, and the MCP server entry point
```

## License

Apache-2.0
