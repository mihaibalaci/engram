# Engram

Intent-centric time machine for AI-heavy development, with an optional team tier.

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

## What Engram is for

Engram has two purposes. They share the capture pipeline and nothing else that matters.

| | **Recovery** (the original purpose) | **Team visibility** (optional, added later) |
|---|---|---|
| Install mode | `local`, the default | `client` on laptops, `server` on one Linux host |
| Who it serves | The developer whose agent changed the files | A teammate or an admin, who is not the person whose work is recorded |
| What success is | A restore that works, and can be undone | Someone else can see what agents did across people and repositories |
| Where the data goes | Stays on the machine | Metadata is copied to a server: prompt text (unless excluded), repository-relative paths, timings, restore events. Never file contents or diffs |
| Built, tested | Yes, steps 1 to 6 of the build order | Yes, in test form (see [Status](#status)) |
| Used for real work | **No.** Step 7, a week of real use, is not done | **No.** Run once on a test host with a test repository |

How they relate:

- The team tier adds no recovery feature. Capture, restore and undo are unchanged and never need
  the network, and no server route reaches a working tree. The only link is data: a restore event,
  with a file-level blast-radius summary, is one of the things a client pushes, so a team can see
  that someone restored and what that restore stranded. That is oversight of recovery, not
  recovery.
- The tier is closer to monitoring than to recovery. A server where an admin, and teammates in the
  same team, can read the prompts and file paths of the people who push is a different kind of
  product from a tool that lets one engineer undo an agent's mistake, and the original pitch,
  "code never leaves the laptop", no longer describes a `client` install: code still does not
  leave, but prompts and paths do. Whether that makes developers less willing to use the local
  half has not been measured.
- Which of the two is the headline is **an open decision for the project owner**, not settled in
  these documents (see [DESIGN-PHASE1 §13c](docs/DESIGN-PHASE1.md#recorded-decision-purpose-reassessment-2026-10-28)).

What is proven and what is not:

| Claim | Evidence | Not shown |
|---|---|---|
| Restore is path-scoped, undoable, and leaves HEAD, the index and the stash alone | Acceptance and fault-injection tests against real git repositories ([Status](#status)) | Use on a real project |
| Restore is the painkiller | None. The thesis is untested | Step 7 |
| Intents match what agents did | Fixtures, and an agent calling the MCP tools | A live Claude Code or Cursor session ([Known gaps](#known-gaps)) |
| The server and the sync work | 73 Postgres tests at the last full recording (two more were added later), an authorization matrix of 43 routes by 11 principals, 129 browser assertions against a mock identity provider, two reviews of the whole branch | Real GitHub login, company SSO, TLS on a network address, production hosting, server-side retention |
| The sync adds under 5 % to capture | Release builds on one laptop, 12 medians, closest +4.2 % | The 5 % is measured against a figure that includes a fixed 1.2 s debounce; the cost of the capture work alone is not measured |
| Someone needs a team view | One request, from the project owner | Any developer, team or organisation asking for it |

## Why use it

The reasons below are about **recovery in `local` mode**. The team tier does not support any of
them: it adds visibility for someone other than you, at the price of copying metadata to a server.
Engram's recovery value is recovery from AI agent changes that works no matter which tool made
them. It works at the level of "what that agent was asked to do", and it never touches your git
state or your own work.

1. **It covers changes that in-agent checkpoints miss.** Engram watches the filesystem, not one
   tool's edit history. Per its
   [documentation](https://code.claude.com/docs/en/checkpointing), Claude Code's `/rewind` does not
   track a file that only Bash commands changed (changes Bash makes to a file Claude had already
   edited are rewound), and it does not restore subagent edits, external edits, or symlinked or
   hard-linked files; Cursor's checkpoints cover only Cursor. Engram captures writes to the working
   tree from any agent, a script, or you, apart from gitignored files and files the secret scan
   refuses, and keeps the history after the agent session ends
   ([DESIGN.md §2](DESIGN.md#restore-has-been-commoditised-since-this-was-written)).
2. **You undo a task, not a point in time.** `restore --before <intent>` reverts only the files
   that one agent session touched. A whole-tree rollback, `git reset` or `/rewind` would also take
   out unrelated work done in the meantime. Engram shipped that bug twice, and both fixes made
   restore path-scoped ([case studies 3 and 4](docs/CASE-STUDIES.md#3-restore---before-deleted-an-unrelated-notes-file)).
3. **A restore cannot make things worse.** Engram never touches HEAD, the index or the stash.
   Every restore can be undone, because the database will not record one without a snapshot of
   what it replaced. Secrets are filtered out before capture. An agent connected over MCP is told
   when someone else restored files under it.
4. **You see what a partial revert will break before you do it.** Blast radius lists files that
   usually change together with the target, files that import it, and whether they use the
   specific symbols being reverted. Rolling back one file and leaving its importers broken is the
   usual way a partial revert fails ([use case 2](docs/USE-CASES.md#2-you-want-to-restore-one-file-and-need-to-know-what-else-breaks)).

The Architecture, Code Health and Knowledge Graph views help you get oriented and find risky files.
They overlap with [Repowise](https://github.com/repowise-dev/repowise), which goes much deeper,
so they are a convenience, not the reason to use Engram.

**Where it adds little, or another tool fits better:**

- You use one agent with good built-in checkpoints and commit often.
- You need the conversation rewound in place, summarised, branched or searched, or you use Cursor.
  Engram can only write a best-effort copy of a Claude Code transcript up to a chosen prompt,
  validated against fixtures only (see [Run and rewind](#run-and-rewind) and
  [What this does not do](#what-this-does-not-do)).
- You need a call graph or test-impact analysis. Use Repowise.
- You need the code itself shared across a team. Engram never syncs file contents or diffs.
- Your team cannot or will not accept prompts and file paths on a central server. Use `local`
  mode, or `client` mode with prompts excluded, and note that paths, agent names and model names
  are still sent when prompts are excluded.
- You want a hosted product with a vendor, support and a compliance story. The server is
  self-hosted, has been deployed once for testing, and has no production hosting, no company
  sign-in integration, no retention and no support.
- You want a measured verdict on the quality or productivity of agents. The hotspot figures are
  churn, dependents and fan-out, and the views say which five dimensions are not measured.
- You use Windows. macOS and Linux only.

**The value is still a hypothesis, for both purposes.** Engram has not been used for real work yet;
that is step 7 of the [build order](docs/DESIGN-PHASE1.md#17-build-order). Grouping changes by
intent is the main difference from other tools, and it depends on session adapters that have been
tested only against fixtures, never against a live Claude Code or Cursor installation
([Known gaps](#known-gaps)). Without that grouping, Engram is a careful filesystem snapshotter
with a good undo, and a team timeline built from it has no prompt text to show. That is useful,
but easier to replace. The team tier was built and deployed to a test host before the
single-developer value was tested, so it carries the same unproven premise plus a server, a
database, an identity integration and a privacy surface.

A week of real use would settle the single-developer question. What to count:

- how often you restored
- how long recovery took compared with doing it in git
- whether intents matched what the agents actually did
- how many blast-radius warnings were right, and how many were noise
- how many intents came from a live adapter or MCP, and how many sessions had none
- whether any restore was needed that `/rewind` or `git` could not have done
- whether capture was ever noticeable, and what `engram doctor` said at the end

Before any wider rollout of the tier, the list in
[DESIGN.md §9](DESIGN.md#9-next-step) applies as well.

## Run and rewind

Two commands, added 2026-10-31 to do the same jobs as StepBack's wrapper and `/rewind`'s menu inside
Engram's safety model (nothing is copied from either; how they compare is in
[DESIGN.md §2](DESIGN.md#newer-tools-and-where-engram-now-stands-recorded-2026-10-31)).

```sh
engram run -- <command> [args...]    # any command or agent, no session adapter needed
engram restore --before <run id>     # put back what that run changed
engram rewind                        # sessions; then --session <id> for the prompts of one
engram rewind --session <id> --to <prompt id> --code            # restore the files
engram rewind --session <id> --to <prompt id> --conversation    # fork the Claude Code conversation
engram rewind --session <id> --to <prompt id> --both
```

- **`engram run`** supervises the command with its terminal untouched (no pty, nothing captured) and
  records it as one intent between a snapshot at its start and one at its end. Attribution is by time
  window: Engram cannot tell which process wrote a file, so your own edits during the run are included,
  and files changed by an overlapping run are listed as contested and never restored automatically.
  It scans the worktree twice. Arguments are not stored (only `argv[0]` and the count) unless you pass
  `--record-args`, and then only locally, after the secret scanner, which does not catch a positional secret.
- **`engram rewind`** lists a session's prompts with the files each changed, shows a plan and asks to
  confirm. `--code` is `restore --before` over the chosen prompt and every later prompt of the
  session; it takes a pre-restore snapshot, and `engram undo` reverses it.
- **The conversation fork is validated against fixtures only.** For Claude Code sessions,
  `--conversation` writes a new transcript file holding the conversation up to just before the
  chosen prompt, with a new session id, and prints the `claude --resume` command. The original is never
  modified. It keeps the conversation text up to that point and cannot reconstruct the model's
  context beyond it, tool state, or anything Claude Code keeps outside the transcript. It has not been
  tried with a real Claude Code.
- **Not built:** Summarize from here / up to here, conversation rewind for Cursor, an auto-rollback guard,
  a pseudo-terminal wrapper. **Unproven:** like the rest of Engram, none of this has had step 7, a week of real use.

Walk-through with real output: [user guide §20](docs/USER-GUIDE.md#20-engram-run-record-any-command-as-one-intent)
and [§21](docs/USER-GUIDE.md#21-engram-rewind-and-the-conversation-fork). The attribution rule and the
fork are in [DESIGN-PHASE1 §13d](docs/DESIGN-PHASE1.md#13d-engram-run-engram-rewind-and-the-conversation-fork);
the diagrams are [`run-attribution.mmd`](docs/diagrams/run-attribution.mmd) and
[`rewind-flow.mmd`](docs/diagrams/rewind-flow.mmd).

## Status

**Working, unpolished.** Implementation steps 1 through 6 of the
[build order](docs/DESIGN-PHASE1.md#17-build-order) are done, plus the gap-closure, blast-radius
and codemap-views work that followed them, the fixes for the review of those views, and the
optional [centralized tier](#the-centralized-tier) with its installer. Step 7, *use it for
a week before building any UI*, is **not** done, and it is the step the whole phase exists to
reach.

Tests, from `cargo test --workspace` on macOS at `a4066ba` (the branch `feature/run-rewind`, before
the docs commit, which changes no code): **1 587 passed, 0 failed, 94 ignored.** At `c787f5e`, before
`engram run` and `engram rewind`, it was 1 138 passed, 0 failed, 82 ignored. Of the 94 ignored, 76 are in `engram-server`: 75 that need a real PostgreSQL and the
server load test, which is run by name against a scratch database. The other 18 are 6 performance
tests, 10 pseudo-terminal tests for `engram run` and `engram rewind` (which need a python3 pty
driver), one crash test and one in `engramd`; the 6 performance tests include the new run-overhead test. The Postgres tests last passed
against PostgreSQL 16.15 at 73 of 73, before two more were added; the later server tests passed
against the host's Postgres, and that count was not recorded. The suite includes acceptance tests that drive the real binaries
against real git repositories. `cargo clippy --workspace --all-targets -- -D warnings` is clean
on macOS, and was clean for the Linux target at the end of the tier work.

What the centralized tier has and has not had:

| Done | Not done |
|---|---|
| Built; reviewed (design review round 3 approved; four per-phase reviews and a whole-branch security review approved, with 4 LOW findings and 1 INFO from the whole-branch review still open; the open LOW items from all reviews are listed under [Known gaps](#known-gaps)) | Real GitHub login: skipped twice, no OAuth App was ever configured |
| Deployed once, as a test, on one Ubuntu 24.04 host: server and client on the same machine, one demo repository, two users from Dex, one device. Seven events from two test edits and a checkpoint reached Postgres and showed in the team timeline and the console | Company SSO: no provider has been chosen |
| Sign-in tested through Dex (a real OIDC provider, on the host) and a mock provider | TLS on a network address: tested in `tests/tls.rs`, never deployed |
| Authorization matrix, 43 routes by 11 principals, all as expected | Production hosting, server backups and restore drill, server-side retention or deletion |
| Capture timing before and after, 12 medians inside the +5 % budget | Push latency with a local database (4.8 s p95 through an SSH-tunnelled database, against a 500 ms target); the two Linux-only tests have been compiled but not run; intents, restores, undo and redo were never synced on the host; the launchd agent and systemd user unit were never loaded |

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
engram run -- <command>              # record any command as one intent
engram rewind                        # go back to just before one prompt of a session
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

A flag that cannot change an answer is refused with a sentence naming where it applies:
`--window` on `health --dead-code`, `--limit` on `health --trend` (always twelve weekly buckets),
and `--depth` everywhere except `graph --level file` with a `file:` or `sym:` focus. A count built
from a read the budget stopped is printed as "at least N … — a lower bound" on the same line.

One thing about those forms that the output will not tell you:
`health --hotspots --format dot|mermaid` prints one node per row and no edges, and `--lens` has
no effect on those two formats (N2).

The [user guide](docs/USER-GUIDE.md) shows each command with its real output.

`restore --before <intent>` and `restore <intent>` are both scoped to the paths that intent
touched; the first goes back to before the session, the second to the session's last burst (or,
once `gc` has dropped that burst's snapshot, silently to before the session; see Known gaps).
An intent that recorded no file changes has no paths to scope to, so both forms refuse, change
nothing, and name the snapshot command that would restore the whole tree.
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
| **Code Health** | Hotspots with every input of the composite as its own column, ownership distributions, dead-code candidates in tiers, a weekly trend, and the blast radius of a chosen path | Not a verdict. Five dimensions are measured, five are named as not measured with the reason, and a dimension with no measurement is never counted as zero. With no usable history, trend and ownership say "not measured" and why |
| **Knowledge Graph** | Repository, directory, file and symbol levels on a Canvas 2D camera with continuous zoom, directory clusters whose counts come from the server, and a keyboard-navigable DOM mirror beside the canvas | Not a layout engine and not a 3D city. The grid is deterministic, so the same repository draws the same picture twice |

The three views fetch when their tab is activated and when their own Refresh button is pressed.
The three views never poll, because each one reads a snapshot tree, walks git history or parses
manifests inside the request. The timeline under them still refreshes every 5 s, including while a
view is showing. The UI remains hand-written HTML, CSS and ES2020 with no npm, no bundler and
no build step; `crates/engramd/ui/` holds five checked-in assets served from a compile-time
allow-list, token-gated exactly as the page is.
The central server's team UI and console are a different, separate page set under
`crates/engram-server/ui/` (seven files, also compile-time allow-listed); see
[The centralized tier](#the-centralized-tier).

**What is still not a code map.** No call graph, no call-site analysis, no type resolution, no
C4 views and no test impact ([DESIGN.md §4.3](DESIGN.md#43-structural-blast-radius--three-tiers)).
Blast radius is still one question — what a path-scoped restore strands — answered in three
tiers: burst co-change, resolved import edges and symbol-level narrowing.

## Install modes

`engram install` is the installer. The mode is chosen when you install:

| Mode | What you get | Command |
|---|---|---|
| `local` | Today's Engram, unchanged: the daemon, the CLI, the loopback web UI. Nothing leaves the machine | `engram install --mode local` |
| `client` | `local`, plus a background sync of metadata for the repositories you opt in, to a central server you sign in to with company SSO or GitHub | `engram install --mode client --server-url URL [--enroll PATH]...` |
| `server` | The central service: `engram-server` with Postgres, SSO login, a team web UI and a management console, as a systemd service on Linux | `engram install --mode server ...` (runs `engram-server install`) |

Unpack the release binaries into one directory and run the installer from there. It plans first
and prints the plan with `--dry-run`; a run with the same flags a second time has nothing to do.
`--service` (the default when systemd or launchd is present) installs `engramd` as a service with
the idle timeout off; `--no-service` keeps the model where `engram` starts `engramd` when it is
needed. The installer never touches the index, `refs/engram/*`, backups or `daemon.lock`, and
stops a running daemon with `engram stop` only when a binary or unit it runs from changes.

Local mode on a Mac, with a scratch prefix and state directory (from the run recorded for this
release):

```text
$ engram install --mode local --prefix $S/bin --state-dir $S/state --no-service --yes
[1/3] stop engramd if running (because /tmp/engram-inst-CmpM/bin/engram, /tmp/engram-inst-CmpM/bin/engramd change)
      skipped: engramd is not running
[2/3] copy /Users/mbalaci/AI_projects/engram/.worktrees/central-server/target/debug/engram -> /tmp/engram-inst-CmpM/bin/engram (0755)
[3/3] copy /Users/mbalaci/AI_projects/engram/.worktrees/central-server/target/debug/engramd -> /tmp/engram-inst-CmpM/bin/engramd (0755)
Installed: engram and engramd in /tmp/engram-inst-CmpM/bin, state in /tmp/engram-inst-CmpM/state.
/tmp/engram-inst-CmpM/bin is not on PATH; add it, or run /tmp/engram-inst-CmpM/bin/engram.
$ engram install --mode local --prefix $S/bin --state-dir $S/state --no-service --yes
Nothing to do: engram is already installed as asked (binaries in /tmp/engram-inst-CmpM/bin, state in /tmp/engram-inst-CmpM/state).
```

Client and server installs, the device login and the console are in
[USER-GUIDE §19](docs/USER-GUIDE.md#19-the-centralized-tier).

Source: [`docs/diagrams/install-modes.mmd`](docs/diagrams/install-modes.mmd).

```mermaid
graph LR
    subgraph local["mode local (the default; the original product)"]
        L_BIN["engram + engramd"]
        L_IDX[("SQLite index<br/>refs/engram/*")]
        L_UI["loopback web UI"]
        L_BIN --- L_IDX
        L_BIN --- L_UI
    end

    subgraph client["mode client = local + sync (laptop)"]
        C_BIN["engram + engramd<br/>unchanged capture, restore, undo"]
        C_OUT[("sync_outbox<br/>written only for repositories<br/>opted in with engram sync enable")]
        C_SYNC["sync thread<br/>after engram login (device token)"]
        C_BIN --> C_OUT
        C_OUT --> C_SYNC
    end

    subgraph server["mode server = engram-server (one Linux host per team)"]
        S_BIN["engram-server<br/>systemd service"]
        S_PG[("PostgreSQL 16")]
        S_UI["team UI and management console<br/>admin / member / viewer"]
        S_IDP["sign-in: company OIDC and/or GitHub<br/>(test deployment: Dex, local users)"]
        S_BIN --- S_PG
        S_BIN --- S_UI
        S_BIN --- S_IDP
    end

    NOTHING(["nothing leaves the machine"])
    local --- NOTHING
    C_SYNC ==>|"METADATA ONLY, HTTPS<br/>prompt text (unless excluded),<br/>relative paths, timings,<br/>restore events<br/>NEVER file contents,<br/>diffs or snapshot objects"| S_BIN
    S_BIN -.->|"acks and retry hints only"| C_SYNC
```

### Who should use which mode

| You are | Use | Why, and what to know first |
|---|---|---|
| One developer who wants recovery | `local` | Nothing leaves the machine. This is the whole recovery product |
| A developer on a team that runs a server, and you accept that teammates in your team and the admins can read what you push | `client`, with `engram sync enable` per repository | Only repositories you opt in are sent, and only events after the opt-in. The default sends prompt text; `--no-prompts` withholds it, but paths, agent names and model names are still sent |
| A developer on a team that runs a server, and you do not want your prompts or paths there | `local`, or `client` with no repository opted in | Installing `client` mode alone sends nothing until a repository is enabled |
| An admin or platform engineer who wants a team timeline, risky files across repositories and an audit log | `server`, on one Linux host, after reading [open decisions](#open-decisions-before-a-rollout) | One test deployment exists. There is no production hosting, no company sign-in, no TLS deployment, no retention |
| A team that needs a vendor, support or a compliance statement | Something else | None exists for Engram's server |

### Open decisions before a rollout

These belong to the project owner or the organisation. The documents record them and do not decide them.

- **Positioning.** Is Engram a recovery tool with an optional team view, or a team oversight tool with
  local recovery? The README opens with recovery because that is what is built and tested, not
  because the question is settled.
- **Telling the people who are observed.** Nothing in the software or the documents requires or
  provides an employee notice. If an install is mandated by an employer, the opt-in is the
  employer's decision. Anyone whose prompts and file paths are visible to teammates or admins
  should be told before it starts, in terms that match [what is synced](#what-is-synced-and-what-never-is),
  who can see it, how to exclude prompts, and that nothing is deleted. Whether employee-monitoring rules or works-council
  consultation apply is unknown; these documents make no compliance claim.
- **The prompt default.** Prompt text is sent unless excluded. Whether the default should be
  `exclude` is undecided.
- **Whether console reads are audited.** The audit log records logins and changes; reading
  someone's activity is not recorded.
- **Visibility.** Today teammates in the same team see each other's prompts; the alternatives are
  admin-only or own-only.
- **Retention and deletion on the server.** None exists.

## The centralized tier

An optional server, designed for teams of up to a few hundred developers (that scale has not been
measured with a local database; see [Status](#status)). Laptops in `client` mode push
metadata about what agents did; the server stores it in Postgres and shows it to the people
allowed to see it. Capture, restore and undo stay fully local: a restore never needs the network,
the server never writes to a laptop, and no server route can cause a worktree change. The laptop
acts only on per-event acknowledgements and retry hints.

Source: [`docs/diagrams/central-tier.mmd`](docs/diagrams/central-tier.mmd), drawn from
`crates/engramd/src/sync/`, `crates/engram-sync/src/`, `crates/engram-wire/src/` and
`crates/engram-server/src/`.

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

- **On the laptop.** Migration `0006_sync.sql` adds a `sync_outbox` table. When the machine is a
  client and the repository is opted in, every intent, burst, snapshot and finished restore
  writes a small reference row into the outbox in the same SQLite transaction as the event. One
  sync thread per daemon reads the outbox, builds the payload at push time, redacts secret-shaped
  tokens and pushes batches over HTTPS with backoff. Offline, the outbox fills (up to its cap) and
  drains when the server is back; a duplicate push is acknowledged as `duplicate`. In `local`
  mode no outbox row is written and no sync thread runs. Nothing sync-related runs on the burst
  thread beyond two atomic loads.
- **Sign-in.** Company SSO through generic OIDC (authorization code with PKCE and discovery, so
  Okta, Entra ID, Google Workspace or Keycloak work by configuration), GitHub OAuth2, or both:
  the login page shows one "Sign in with …" button per configured provider and users pick one.
  GitHub is a `[github]` table in `/etc/engram/server.toml` (the installer writes it from
  `--github-client-id` and `--github-client-secret-stdin`); each OIDC provider is an `[[oidc]]`
  table (`id`, `display_name`, `discovery_url`, `client_id`, `client_secret`, `scopes`), added by
  editing the file and restarting the service. The installer leaves a commented-out `[[oidc]]`
  example at the end of the file. An account belongs to one provider identity, so one person
  signing in through both gets two accounts ([user guide](docs/USER-GUIDE.md#sign-in-providers-github-and-company-sso)).
  Laptops get a per-device token through a device login (`engram login URL`, approve a code in
  the browser), revocable from the console.
- **Who sees what.** Roles are admin, member and viewer. A member or viewer sees their own events
  and the events of users who share a team with them, **including the full prompt text of those
  intents**; a user in no team sees only their own; admins see everything. Repositories are not a
  boundary. Viewers cannot push. The rule is applied in every query, not in the UI.
- **Team UI and console.** A timeline of intents and events across the team, filterable by user,
  repository and time; intent detail; risky files from the pushed hotspot summaries. The console
  adds all activity, per-user activity, user management (approve, roles, disable and enable,
  revoke devices), teams, repository enable and disable, and an append-only audit log of logins
  and admin actions (changes and logins, not reads).
- **Security.** TLS for any non-loopback address (the server refuses to listen off loopback
  without it); Postgres bound to localhost, reached over the Unix socket with peer
  authentication; session cookies with CSRF tokens and Origin and Host checks; authorization on
  every route, tested as a matrix over every route and principal; rate limits on login, device
  login and push; strict input validation of every pushed batch; secrets only in a 0600 config
  file or environment variables, never in logs; the audit log cannot be updated or deleted
  through SQL (triggers).

**Capture timing, before and after.** Release builds, `crates/engram-cli/tests/perf.rs` on a
20 000-file repository, three runs per configuration, medians against the same command at
`3a3ca44` before this work (budget +5 %):

| Metric | Before | Local mode | Client, server reachable | Client, server unreachable |
|---|---|---|---|---|
| edit burst (30 files) to snapshot, including the 1.2 s debounce | 1 377.3 ms | 1 373.8 ms | 1 435.4 ms (+4.2 %) | 1 365.1 ms |
| checkpoint | 58.5 ms | 58.1 ms | 60.5 ms (+3.5 %) | 59.3 ms |
| restore of 30 files | 304.5 ms | 314.1 ms (+3.1 %) | 312.3 ms (+2.6 %) | 290.7 ms |
| attach, cold full scan | 9 164.8 ms | 8 672.8 ms | 7 162.0 ms | 7 642.5 ms |

All twelve medians are inside the budget. The client-mode burst is the closest, at +4.2 %; its
three runs were 1 449.3, 1 401.7 and 1 435.4 ms.

## What is synced and what never is

Engram never sends file contents, diffs or snapshot objects. Prompt text, intent titles and
checkpoint labels are sent as written, with secret-shaped tokens redacted, so code that you or an
agent pasted into a prompt is included unless the repository excludes prompts
(`engram sync prompts exclude`, or `[sync] prompts = "exclude"` in a committed `engram.toml`).

Sync is opt-in per repository (`engram sync enable`), and only events after the opt-in are sent.

| Sent, for opted-in repositories | Never sent |
|---|---|
| Intents: title and prompt body (redacted, or withheld when prompts are excluded), source, status, outcome, agent and model names, start and end times | File contents, diffs, git objects or object ids |
| Bursts: repository-relative paths with change kind and origin, counts, times | Local absolute paths, remotes, HEAD and branch names |
| Snapshots: kind, file and omission counts, capture time, checkpoint label (redacted or withheld) | Snapshot commits and trees, omitted paths |
| Restores, undos and redos: scope, state, counts, paths, and a file-level blast-radius summary | The restore's error text, blob ids, modes, symbol names |
| Hotspot summaries (up to 50 rows of numbers per repository, every 6 hours) | Author names and emails, ownership rows |
| A repository key (a hash of the root commit) and a display name | The device token in a body, `ui.token`, MCP approvals, notices, adapter transcripts, environment variables, log lines |

Four things the table does not make obvious:

1. **The default sends prompt text.** A repository opted in with no other flag has `prompts =
   include` (`schema/0006_sync.sql`). Excluding prompts takes `--no-prompts` at install or
   `engram sync enable`, `engram sync prompts exclude`, or a committed `[sync] prompts = "exclude"`.
2. **Excluding prompts does not exclude paths.** Only intent titles and bodies and checkpoint labels
   are withheld. Repository-relative paths in bursts, restores, blast-radius rows and hotspot
   summaries, and the agent and model names, are still sent. Paths alone show what someone worked on.
3. **Teammates see prompt text, not only admins.** A member or viewer sees the full intent body of
   every user who shares a team with them. Admins see all.
4. **Nothing is deleted and console reads are not audited.** The server has no retention and no
   per-user or per-repository purge. The audit log records logins and administrative changes; an
   admin reading someone's activity leaves no row.

Redaction runs on the laptop before the push and again on the server before storage. It
recognises the token shapes the capture scanner already refuses (PEM private keys, AWS, GitHub,
Slack, OpenAI, Anthropic, Google, Stripe and npm tokens, Postgres URLs with a password) plus
Engram device tokens and `postgresql://` URLs with a password. It matches literal token prefixes. It does
not detect source code, generic passwords, JWTs or customer data pasted into a prompt, and it
redacts any word that begins with a listed prefix.

## Using it

| Document | Contents |
|---|---|
| [`docs/USER-GUIDE.md`](docs/USER-GUIDE.md) | One section per capability, from attach to doctor, each with commands and their real output |
| [`docs/USE-CASES.md`](docs/USE-CASES.md) | Five single-developer scenarios and three team-tier scenarios: the need, the commands in order, what to read in the output, what to watch out for |
| [`docs/CASE-STUDIES.md`](docs/CASE-STUDIES.md) | Defects found while building Engram, including six from the centralized tier: what happened, the mechanism, the fix and what is guaranteed now |

## Design

| Document | Contents |
|---|---|
| [`DESIGN.md`](DESIGN.md) | Problem, prior art, strategic bet, phasing, risks, and §10 on the centralized tier |
| [`docs/DESIGN-PHASE1.md`](docs/DESIGN-PHASE1.md) | Phase 1 engineering design: architecture, snapshot/restore algorithms, capture policy, MCP, recorded decisions |
| [`docs/diagrams/`](docs/diagrams) | Mermaid sources for the diagrams embedded in these documents, including [`codemap-views.mmd`](docs/diagrams/codemap-views.mmd) — where each view's numbers come from — [`restore-decision.mmd`](docs/diagrams/restore-decision.mmd) — which restore to run — [`run-attribution.mmd`](docs/diagrams/run-attribution.mmd) — how `engram run` attributes changes — and [`rewind-flow.mmd`](docs/diagrams/rewind-flow.mmd) — the `engram rewind` flow. Each diagram's section names the code it was drawn from; [`docs/diagrams/README.md`](docs/diagrams/README.md) lists them all |
| [`schema/0001_init.sql`](schema/0001_init.sql) | The data model, with the measurements that justify its shape |
| [`schema/0002_notices.sql`](schema/0002_notices.sql) | `agent_notice` — telling an agent the tree moved under it |
| [`schema/0003_imports.sql`](schema/0003_imports.sql) | `file_import`, `file_import_scan` — import edges |
| [`schema/0004_import_symbols.sql`](schema/0004_import_symbols.sql) | `file_import.symbols` — what an import brings in |
| [`schema/0005_scan_version.sql`](schema/0005_scan_version.sql) | `file_import_scan.scanner`, `file_import_scan.derived_seq` — the memo knows which scanner derived it, and which pass |
| [`schema/0006_sync.sql`](schema/0006_sync.sql) | `sync_outbox`, `sync_config`, `sync_repo`, `sync_view_summary`; `repo.watch_error`; restore `op`/`scope`/`intent_id` — the client side of the centralized tier |
| [`schema/0007_run.sql`](schema/0007_run.sql) | `run` — one row per `engram run`: end snapshot, exit status, heartbeat, argument count, overlap window |
| [`schema/smoke_0001.sql`](schema/smoke_0001.sql) | Executable documentation of the write order |
| [`crates/engram-server/migrations/0001_init.sql`](crates/engram-server/migrations/0001_init.sql) | The server's Postgres schema: users, teams, sessions, devices, repositories, events, gaps, the append-only audit log |

Local schema version 7, seven migrations. The server's Postgres schema is at version 1.

The strategic bet, stated plainly because it drives every other decision: **the painkiller
is restore, not visualisation.** CodeSee built the beautiful map, raised ~$10M, and shut
down in 2024. Phase 1 was therefore specified to ship no UI at all — if `restore` isn't
compelling from a terminal, no amount of graph is going to save it.

The web UI above was built out of that order, on request, before step 7 ran. That does not retire
the risk the bet names, it defers it: nobody has yet used the CLI for a week. What is honoured is
the part that matters — the homepage is a list of intents and there is no graph on it.

*Since:* the three views and then the centralized tier were also built before step 7. The tier does
not test the bet (it adds no recovery feature) and it is a third surface built ahead of it, which
makes the eventual answer more expensive to act on ([DESIGN.md §2](DESIGN.md#strategic-warning),
[§9](DESIGN.md#9-next-step)).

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
  saved from your editor during the session are excluded outright. A session that recorded no
  paths is refused rather than widened to the whole tree.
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
  warning three times will not read the fourth. A restore the agent itself requested over MCP
  records no notice, since that caller already had the full result in the same response; restores
  from the CLI or the web UI always record one. Without this, restore fights the agent whose
  damage it was undoing.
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

- **It does not rewind the conversation in place.** Claude Code's `/rewind`, Cursor's checkpoints and
  Copilot CLI's `/undo` roll back chat state alongside files. Engram cannot reach inside a running
  agent host, so it tells the agent about a restore instead, which is weaker. What it can do, for
  Claude Code sessions only, is write a best-effort **copy** of the transcript up to a chosen prompt
  into a new file and print the command to resume it (`engram rewind --conversation`). That keeps the
  conversation text up to that point and cannot reconstruct the model's context, tool state or anything
  Claude Code keeps outside the transcript. It is validated against synthetic fixtures only. Cursor
  conversations are out of reach (their state is in a SQLite store Engram must not write), and there are
  no Summarize actions and no auto-rollback guard.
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
work that outlives a single session, coverage of writes that no agent's own edit tracking sees (a file
only a shell command, a subagent or another process wrote) rather than just tool-mediated writes,
and secret scanning before anything reaches an object.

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

In the centralized tier (the ids in brackets are the ones the build's reviews gave the finding):

- **TLS mode is implemented and tested, not deployed.** The test install binds `127.0.0.1` and
  is reached over an SSH tunnel; enabling a network address needs a certificate, a firewall
  decision and a host name.
- **The real GitHub login has never been exercised.** No GitHub OAuth App was configured in either
  deployment step. Sign-in was tested through Dex on the host and a mock provider on the Mac. The
  systemd units for the server and the daemon did run on the host; the launchd agent and the
  systemd user unit were never loaded.
- **No company sign-in.** No OIDC provider has been chosen; teams cannot come from IdP groups.
- **No proxy support.** The laptop connects to the server directly; `HTTPS_PROXY` is not read.
- **No server-side deletion, retention, backup drill or off-host audit shipping.** Nothing synced
  is ever deleted on the server. Disabling a repository stops new events only.
- **Console reads are not audited.** The audit log records logins and admin changes (user,
  team, device and repository actions). Reading all activity or one person's activity writes no row.
- **Prompt text is sent by default and teammates can read it.** See
  [What is synced](#what-is-synced-and-what-never-is). Redaction is a list of literal token prefixes, and
  it does not detect code pasted into a prompt.
- **A committed `engram.toml` restriction can be missed (SEC-F4).** The line-based reader can miss
  a root `sync = {...}` that follows a multi-line value and then read the file as open. Sync is
  still opt-in per clone, so this only drops a committed restriction.
- **Linux-only tests run only on a Linux host.** The other-uid socket rejection
  (`peer::tests::linux_other_uid_is_rejected`) and the installer's root config rewrite
  (`install::tests::config_rewrite_keeps_service_owner`) are compiled and linted for Linux on the
  Mac and never run.
- **Push latency with a local database is not measured.** Through an SSH-tunnelled database a
  200-event push took 4.8 s at p95 (target 500 ms); ingest makes about three database round trips
  per event. Admin risky files at 1 M events was 294 ms p95 against a 300 ms budget and grows with history (UI-7).
- **Capture overhead of the sync code is not fully established.** The +5 % budget was met on a
  figure that includes the fixed 1.2 s debounce; the daemon-side burst work metric was never
  extracted, so a regression in the capture work itself is possible (R-1).
- **A new file's first burst was reported as `change_kind: "modify"`, not `add`,** on the host. Not investigated.
- **Open LOW review findings.** SEC-F1 (no regression test for a foreign `iss` or future `iat` in an
  ID token), SEC-F2 (a cross-site GET can count misses and lock a victim's device-approval lookup for
  10 minutes), SEC-F3 (`service.json` is trusted without an owner or mode check), M-10 (HTTP/2 idle
  connections stay open), SYNC-9 (gap counts survive logout), SYNC-10 (`sync disable` does not stop a
  bisect already in flight), SYNC-11 (no test for the over-cap restore gap fix), UI-7 (risky-files
  cost grows with history), UI-8 (cut filter lists are not shown), UI-9 (Load more has no in-flight
  guard), R-3 (a `local` re-run against a stopped daemon starts a daemon and prints one skipped
  action instead of "Nothing to do").
- **Two more low items from the earlier reviews.** A refused peer on the daemon socket can produce
  a lot of log lines (one warning per refused connection, no rate limit), and the automatic
  re-attach at daemon start can pick up a directory that another user deleted and recreated as a
  git repository under a world-writable parent, without an `engram init` (fix-first review; reaching
  either needs the 0700 state directory or the parent to be wrong first).
- **The test deployment's sign-in is weak.** Both Dex test users have a 6-character password that
  equals the test host's root password; the helper's 12-character minimum was lowered to accept it.
  The password also appeared once in a remote command's argument list (it was not written to a
  file or log). Dex keeps its keys and sessions in memory and has no rate limiting in this setup.
  Both passwords need changing before anyone else is given access
  (`/usr/local/lib/engram-dex/set-password.sh <email>` on the host).
- **Hardening still undone (A-3).** A separate migration owner role and an admin MFA policy are not
  built, in addition to the off-host audit shipping named above. A host or database administrator
  can still alter the audit log.
- **Cleanup left to the owner.** `/tmp/engram-deploy` on the Mac (it holds the host's
  credentials), the host's rehearsal copies `/tmp/engram-rehearsal-20261027-153051/` and
  `/tmp/engram-rehearsal-20261028-100914/`, the staging directory
  `/root/engram-central-20261027-1113/`, the test file `/root/demo/.engram-sync-check.txt`, the
  stale `/tmp/demo` repository row on the host, and the `engram_test` role in the host's Postgres.
- **Not exercised on the host:** syncing intents, restores, undo and redo; console actions
  (disable, revoke, role change); the hourly re-probe after a 403 with normal timers (it ran on
  the Mac with fast timers); the browser-open path of `engram login` (`--no-browser` was used
  everywhere); the "list truncated" label for a burst over 1 000 paths in a browser (unit and
  integration tests only); `systemd-analyze verify` on the units; `--ca-bundle` through the
  installer; browsers other than Chrome.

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
  `None` for the first-burst time (`crates/engramd/src/views/health.rs:649`, `:756`).

Fixed on `main`, found while checking the diagrams against the code (G5, G6)
and while fixing the review of those diagrams (G7). The ids stay because the other documents use
them:

- **G5. `restore <intent>` on an intent with no recorded paths restored the whole worktree.**
  Fixed in `5abd3a6`. `restore <intent>` and `restore --before <intent>`, with or without
  `--dry-run`, now refuse when the intent recorded no file changes, change nothing, and name the
  `engram restore <snapshot>` command that does restore the whole tree. A refused plan writes no
  pre-restore snapshot. HTTP answers 409 and MCP a JSON-RPC error with the same sentence
  ([USER-GUIDE §5](docs/USER-GUIDE.md#5-restore) shows it).
- **G6. A restore the agent requested over MCP sent that agent a notice.** Fixed in `acb970b`.
  `Call::RestoreApply` carries an optional `requested_by`; `engram mcp` sets it to `mcp`, so an
  approved `engram_restore` is recorded as `requested_by = 'mcp'` and leaves no notice. CLI and
  web-UI restores leave the requester unset, are recorded as `cli`, and still notify.
- **G7. No view response carried `Absence::NotDerived`.** Decided and labelled in `c0e3958`, with
  follow-ups `94926e9`, `61a03b1` and `6e21258`. A count built from a read the budget stopped
  stays published, with `lower_bound: true` on the wire and "at least N … — a lower bound" on the
  same line in the CLI and the UI (`architecture symbols`, `graph --level symbol` totals, and dead
  code's tiers `a` and `b` and its excluded list). `Absence::NotDerived` is kept as the gate for a
  value that is not a count; no current response builds one from a partial read
  ([DESIGN-PHASE1 §13b](docs/DESIGN-PHASE1.md#recorded-decision-the-derivation-ledger)).

### Known gaps in the views (review of `801bc5f`)

A code review of `801bc5f` returned NEEDS_CHANGES. H1, H2 and M1–M6 are fixed on `main`
and listed at the end of this section; the rest are open. The ids are the
review's and are used across these documents.

- **L1. `graph --level symbol` cannot page past the first 1 000 files of its focus.** Use a
  narrower `--focus` to reach the rest.
- **L2. `dependents` is printed as a confident number while the import graph is incomplete**
  (hotspots and the map; dead code already suppresses tier `a` for that reason).
- **L3. The burst path gained work.** Its incremental import refresh allocates a `derived_seq` per
  rescanned file inside its transaction, and contends for the store mutex with the full pass and
  view queries. Measured in release builds, `30b1594` against `26f5bf2`, 3 alternating pairs: once
  the first import scan has finished, a 30-file burst's capture work, timed from the daemon log,
  went from 64.4 to 69.1 ms median (+7.3%, about 5 ms), slower in all 3 pairs. The 500-file burst
  and `engram checkpoint` moved a few percent either way. The same change made a burst that lands
  during the first scan much faster (8 899 → 163 ms median), because the full scan no longer runs
  on the watch thread; `30b1594` fails perf.rs's own 8 s burst limit there.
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

Fixed on `main`, one commit each:

- **H1. The symbol index dropped importers inside its own scope.** Fixed in `13503b3`. The index
  now asks for every edge into the page's files, so `--file <directory>`, `--symbol` and `--kind`
  name importers on the same page. A lookup cut at its 5 000-edge limit says so in a header line
  and on each row past the cut ("could not tell — the importer lookup stopped at its limit").
- **H2. The Knowledge Graph's edge cap was silent.** Fixed in `85b4263`. `graph` reports
  `edges_truncated`, `edge_limit_applied` and `edges_dropped_stale`, prints "import edges drawn
  from the first 20000 (limit reached); totals count all of them", and the repository totals count
  every edge.
- **M1. Unmeasured history was published as zeros.** Fixed in `9743ba8`. With no usable history,
  `health --trend` prints "Trend: not measured — <reason>" and no weeks, `--ownership` prints
  "Ownership: not measured — <reason>", and the JSON fields are `null`.
- **M2. An unmeasured dimension was called "measured … and identical".** Fixed in `2adcfca`. A
  dimension no row measured has no maximum (`—` on the "normalised by" line), is never called
  uniform, and co-change fan-out is `—` until Engram has observed a burst.
- **M3. Dead-code tiering ignored manifests it could not read or parse.** Fixed in `bc029c6`. The
  answer lists each failed manifest, and while any failed, no candidate is tier `a`.
- **M4. Three parameters were accepted and ignored.** Fixed in `50d40e6`. Each is refused where it
  has no effect (exit 1, HTTP 400), and the web UI hides the window control on Dead-code and the
  limit control on Trend.
- **M5. `architecture map --scope communities --format dot|mermaid` printed an empty diagram.**
  Fixed in `ae7ac13`. Both formats draw one node per community and one edge per pair of
  communities, labelled with the file edges it stands for.
- **M6. The Code Health page could render a stale or wrong-dimension response as a measured
  empty.** Fixed in `dbabd01`, for the Code Health and Architecture pages: a response that arrives
  after you moved on is dropped, and a missing field shows as a bug in Engram.

Not verified at all, as opposed to verified and broken: the capture path was measured before and
after on debug builds only, and its medians moved (checkpoint 83 → 101 ms, burst-to-snapshot
1 339 → 1 413 ms) with overlapping samples, so neither a regression nor its absence is proven. The
incomplete-ledger sentence has never been seen rendered in a browser. The Knowledge Graph's
partial-page fallback has never been browser-tested. No screen reader has been used on the views.

## Building

Rust stable, no other prerequisites — SQLite is compiled in.

```sh
cargo test --workspace        # 1587 passed, 94 ignored (macOS, a4066ba)
cargo clippy --workspace --all-targets -- -D warnings
target/release/engramd --version   # prints the version, opens nothing
```

The server's integration tests need a real PostgreSQL 16 and a role with `CREATEDB`; each test
creates and drops its own `engram_test_<ulid>` database. Without the variable they fail rather
than pass silently. The load test is run separately, by name, against a database named
`engram_load_<ts>`:

```sh
ENGRAM_TEST_DATABASE_URL=postgres://<role>:<password>@127.0.0.1:5432/postgres \
  cargo test -p engram-server -- --ignored --skip r_srv_7_5_load      # 73 passed
```

Build `engram-server` in its own cargo invocation (`cargo build --release -p engram-server`):
building it together with `engramd` unifies `engram-core`'s `sql` feature and links SQLite into
the server. A release build prints `features: none` on the second line of
`engram-server --version`; a build with the `testing` feature (the mock identity providers and
the injected clock) says `features: testing` and must never be deployed.

`engramd` is normally spawned by `engram` and serves until stopped or, with no repository
attached, idle for 30 minutes (`ENGRAM_IDLE_TIMEOUT_SECS`; `0` turns the timeout off); run with
no argument, it opens the index in the default state directory. `ENGRAM_STATE_DIR` relocates all of
its state (index, socket, lock, UI token), which is how every example in the user guide was run
without touching a real index. An argument other than `--version`, `-V`, `--help` or `-h` exits 1
before anything is opened.

Phase 1 targets macOS and Linux. Windows needs named pipes, different mode and symlink
semantics, and path-casing work; it buys no phase 1 learning.

## Layout

Twelve crates, four process roles (the fourth is the optional `engram-server`).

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
crates/engram-cli      the `engram` binary, the MCP server entry point, and `engram install`
crates/engram-wire     the sync wire protocol v1: metadata-only types, limits, the validator
                       shared by laptop and server
crates/engram-sync     the laptop's HTTPS transport (ureq + rustls), device login, backoff;
                       linked only by engramd
crates/engram-server   the central server: axum, Postgres, OIDC and GitHub sign-in, device
                       login, team UI, console, audit log, `engram-server install`;
                       its web UI is seven checked-in files under ui/ (index.html,
                       device.html, app.js, device.js, pending.js, app.css, login.css)
```

Source: [`docs/diagrams/architecture.mmd`](docs/diagrams/architecture.mmd).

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

Dependencies point one way: `engram-core` depends on nothing internal, `engramd` depends on
every library crate (and `engram-sync` and `engram-wire` for the sync thread), and `engram-server`
links `engram-core` and `engram-wire` only. `engram-store` depends on `engram-git` because the restore journal persists a domain
object defined there. `engram-cli` links only `engram-core`, `engram-intent` and `engram-rpc` — it
never opens the index or the object database, because that would make it a second writer.

## License

Apache-2.0
