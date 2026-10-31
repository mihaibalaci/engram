# Engram user guide

One section per capability. Each section says what the capability does, shows the commands with
their output, lists the flags that exist, and states the limits that apply to it.

**Every output in this guide is real.** It was produced by the release binaries built from commit
`801bc5f` and pasted unedited, with two exceptions: long outputs are shortened at lines marked
`[… N lines cut]`, and the web UI's bearer token is replaced with `TOKEN`. Two kinds of repository
were used:

- **A synthetic scratch repository** (TypeScript, synthetic authors `Dev A`/`Dev B`/`Dev C`) under
  `/tmp/engram-docs/scratch`, for everything that writes: restore, undo, redo, gc and notices. It
  is not a real project and not a user's story. The script that builds it is at the end of this
  guide, so every example here can be reproduced.
- **A clone of this repository at `801bc5f`** under `/tmp/engram-docs/engram-clone`, for the views
  over real code. A clone rather than the working copy, because `engram init` makes the daemon
  write snapshot commits and `refs/engram/*` refs into the repository it watches.

Each run had its own `ENGRAM_STATE_DIR` under `/tmp`, so no real Engram index was opened.
Relative times ("1m ago") and ids are the ones those runs printed.

**Examples re-run for the review fixes.** Every example whose output changed with the
review fixes was re-run with the debug binaries built from `6e21258` and replaced; each
says "re-run at `6e21258`" where it is introduced. Those runs used a fresh copy of the scratch
repository built by the script in §18 (same history, so the same rows, but without `AFTER.txt`
from §6, so its coverage line says 9 files rather than 10), the same clone checked out at `801bc5f`,
and four small repositories made for one example each: one whose intent recorded no paths (§5),
one where an agent restores over MCP (§12), one with no commits and one with a broken
`package.json` (§9), and one with 1 100 generated `.rs` files (§8, §10). Their ids and ages differ
from the rest of the guide.

Finding ids such as **H1** or **M4** refer to the code review of `801bc5f`, **G1–G4** to gaps
found while writing this guide, and **G5–G7** to gaps found while checking its diagrams against
the code. All of them are in
[README, Known gaps](../README.md#known-gaps). G5–G7, H1, H2 and M1–M6 are fixed on
`main`, and the sections below show the fixed behaviour; the others are open. The
commands for one scenario at a time are in [`USE-CASES.md`](USE-CASES.md).

**Which sections apply to which install mode.** Sections 0 to 18 describe the `local` product, which
is what `client` mode also runs on a laptop: capture, restore, undo, the views and the loopback web
UI never need a network and are the same in every mode. Sections 20 and 21 describe `engram run` and `engram rewind`, which work in every mode; their
outputs come from release binaries built from `a4066ba`, not from `801bc5f`, and they say so. Section 19 describes the optional
centralized tier (`client` and `server` modes). Its outputs come from other runs (debug binaries on
a branch, and one real Linux host), and §19 says which. Read §19 before enabling sync: it copies
metadata, including prompt text unless you exclude it, to a server where teammates and admins can read it.

## Contents

0. [Before you start](#0-before-you-start)
1. [Attach and init](#1-attach-and-init)
2. [Timeline](#2-timeline)
3. [Checkpoint](#3-checkpoint)
4. [Diff](#4-diff)
5. [Restore](#5-restore)
6. [Undo and redo](#6-undo-and-redo)
7. [Blast radius](#7-blast-radius)
8. [Architecture](#8-architecture)
9. [Code Health](#9-code-health)
10. [Knowledge Graph](#10-knowledge-graph)
11. [Web UI and the SSH tunnel](#11-web-ui-and-the-ssh-tunnel)
12. [MCP for an agent](#12-mcp-for-an-agent)
13. [Notices](#13-notices)
14. [GC and retention](#14-gc-and-retention)
15. [Doctor, policy and adapters](#15-doctor-policy-and-adapters)
16. [Stopping and cleaning up](#16-stopping-and-cleaning-up)
17. [Command reference](#17-command-reference)
18. [The scratch repository script](#18-the-scratch-repository-script)
19. [The centralized tier](#19-the-centralized-tier): install modes, sign-in providers (GitHub and company SSO), `engram login`, `engram sync`, the team UI and the console, [who can see what, and what to tell the people who push](#who-can-see-what-and-what-to-tell-the-people-who-push), and [a real server and client install on one Linux host](#example-a-real-server-and-client-install-on-one-linux-host)
20. [`engram run`: record any command as one intent](#20-engram-run-record-any-command-as-one-intent)
21. [`engram rewind` and the conversation fork](#21-engram-rewind-and-the-conversation-fork)

## 0. Before you start

In `local` and `client` modes Engram is two binaries. `engram` is the CLI and the MCP server;
`engramd` is the daemon, which `engram` starts on first use and finds next to itself, then on
`PATH`. The optional server (§19) is a third binary, `engram-server`, installed on one Linux host
and not needed on a laptop.

```sh
cargo build --release          # target/release/engram and target/release/engramd
export PATH="$PWD/target/release:$PATH"
```

```text
$ engram --version
engram 0.1.0
[exit 0]
$ engramd --version
engramd 0.1.0
[exit 0]
```

`engramd` takes at most one argument, and anything it does not recognise exits 1 before any
directory, database, socket or lock is created. Run here with `ENGRAM_STATE_DIR` set to a directory
that did not exist:

```text
$ engramd --help
engramd — the Engram daemon. Normally started by the `engram` CLI, not by hand.

Usage: engramd [--version | --help]

Options:
  -V, --version  Print version and exit
  -h, --help     Print this message and exit

Environment:
  ENGRAM_STATE_DIR  Directory holding engram.db, the socket and the lock
  ENGRAM_LOG        Tracing filter (default: info)
[exit 0]
$ engramd --bogus
engramd: unrecognised argument: --bogus
[… 11 lines cut]
[exit 1]
$ engramd --version --help
engramd: expected at most one argument
[… 11 lines cut]
[exit 1]
$ ls -d /tmp/engram-docs/argv-probe
ls: /tmp/engram-docs/argv-probe: No such file or directory
[exit 1]
```

What `engramd` does at start, in order. Source:
[`diagrams/engramd-startup.mmd`](diagrams/engramd-startup.mmd), drawn from `main()` and
`Paths::resolve` in `crates/engramd/src/main.rs`, `Store::open_writer` in
`crates/engram-store/src/open.rs` and `server::run` in `crates/engramd/src/server.rs`. Only a start
with no argument reaches the database. A second daemon opens the index and applies any pending
migration before it finds the lock taken, then exits 0 with "another daemon already holds the
lock".

```mermaid
graph TD
    START["engramd starts"]
    PARSE{"parse_args(std::env::args().skip(1))<br/>the first statement in main()"}
    START --> PARSE

    PARSE -->|"--version or -V"| VER["print 'engramd VERSION' to stdout<br/>exit 0"]
    PARSE -->|"--help or -h"| HELP["print the usage text to stdout<br/>exit 0"]
    PARSE -->|"any other argument,<br/>or a second argument"| BAD["print the error and the usage text to stderr<br/>exit 1"]
    PARSE -->|"a non-UTF-8 argument (N5)"| PANIC["std::env::args() panics<br/>exit 101"]

    NOTHING["nothing has been created:<br/>no state directory, database, socket or lock"]
    VER -.- NOTHING
    HELP -.- NOTHING
    BAD -.- NOTHING
    PANIC -.- NOTHING

    PARSE -->|"no argument"| TRACE["start tracing on stderr (ENGRAM_LOG)"]
    TRACE --> PATHS["Paths::resolve()<br/>ENGRAM_STATE_DIR, or the platform data directory;<br/>create_dir_all"]
    PATHS -->|"error"| PATHSFAIL["print the error<br/>exit 1"]
    PATHS --> FITS{"socket path within the sockaddr_un limit?"}
    FITS -->|"no"| TOOLONG["exit 1"]
    FITS -->|"yes"| OPEN["Store::open_writer(engram.db)<br/>apply pragmas, then migrations up to SCHEMA_VERSION 7"]
    OPEN -->|"error"| OPENFAIL["engramd: cannot open index<br/>exit 1"]
    OPEN -->|"index ready"| LOCK{"server::run: flock on the lock file"}
    LOCK -->|"another daemon holds it"| RUNNING["another daemon already holds the lock<br/>exit 0"]
    LOCK -->|"acquired"| SERVE["bind the Unix socket, web UI on 127.0.0.1,<br/>lifecycle::Sentinel, then serve"]
```

Environment variables, each read in the file named:

| Variable | Effect | Read in |
|---|---|---|
| `ENGRAM_STATE_DIR` | Directory for the index (`engram.db`), the socket, the lock, the daemon log and the UI token. Unset, it is `~/Library/Application Support/engram` on macOS and the XDG data directory on Linux. Set it to try Engram without touching a real index | `crates/engramd/src/main.rs`, `crates/engram-cli/src/client.rs` |
| `ENGRAM_LOG` | Daemon tracing filter, default `info`; the log is `engramd.log` in the state directory | `crates/engramd/src/main.rs` |
| `ENGRAM_UI_PORT` | Web UI port; unset or `0` lets the OS pick one | `crates/engramd/src/server.rs` |
| `ENGRAM_IDLE_TIMEOUT_SECS` | How long a daemon with no attached repository waits before exiting; default 30 minutes | `crates/engramd/src/lifecycle.rs` |
| `ENGRAM_GC_INTERVAL_SECS` | Turns on automatic retention sweeps at this interval; unset or `0` is off | `crates/engramd/src/repo.rs` |
| `ENGRAM_AGENT` | Agent name recorded on intents declared through `engram mcp` | `crates/engram-cli/src/mcp_backend.rs` |

Two global flags work on every command: `--json` prints the daemon's answer as JSON, and
`--repo <path>` picks a repository when more than one is attached.

**Ids.** Every command that takes an id needs the full 26-character id. The 8-character ids that
`list`, `snapshots` and `show` print are refused (G1):

```text
$ engram restore --before 7G42J0GF --dry-run
engram: malformed id 7G42J0GF
[exit 1]
```

Copy full ids from `engram show <intent>` or from `--json` output.

## 1. Attach and init

`engram init` attaches the current directory (or `--repo <path>`) and starts watching it. Edits
are grouped into bursts and each settled burst is snapshotted as a git commit under
`refs/engram/*`. `detach` stops watching; recorded history stays.

```text
$ engram init
Watching /private/tmp/engram-docs/scratch

Edits are grouped into bursts and snapshotted as they settle.
Nothing touches your branch, HEAD or the index.

  engram list       see what has been recorded
  engram status     check the daemon
[exit 0]
$ engram status
/private/tmp/engram-docs/scratch
  watching    yes
  head        refs/heads/main @ 8912eca
  recorded    0 intent(s), 1 snapshot(s)
[exit 0]
$ engram --repo /tmp/engram-docs/scratch status
/private/tmp/engram-docs/scratch
  watching    yes
  head        refs/heads/main @ 8912eca
  recorded    0 intent(s), 1 snapshot(s)
[exit 0]
```

After three edits a few seconds apart, each touching `src/handler.ts` and `docs/api.md`:

```text
$ engram status
/private/tmp/engram-docs/scratch
  watching    yes
  head        refs/heads/main @ 8912eca
  recorded    0 intent(s), 4 snapshot(s)
[exit 0]
```

Flags: none of its own; `init`, `detach`, `status` and `doctor` honour `--repo`.

Limits: `init` writes into the repository's `.git` (snapshot commits and `refs/engram/*`), and
`git push --mirror` would publish those refs.

## 2. Timeline

The timeline is a list of *intents*, newest first. An intent is what an agent declared it was
doing (over MCP, §12) or what an adapter read from a session log (§15). In this run an agent
declared two: "add a header to the report", then "change makeUser to trim names".

```text
$ engram list
7G42J0GF  change makeUser to trim names
          2 file(s)  ·  22s ago
YQ0GGJTY  add a header to the report
          1 file(s)  ·  33s ago

Restore before one of these:  engram restore --before <id>
[exit 0]
```

`--limit` pages. The human output says more is available; the cursor for the next page is in the
JSON output as `next_cursor`:

```text
$ engram list --limit 1
7G42J0GF  change makeUser to trim names
          2 file(s)  ·  22s ago

More available: engram list --limit 100

Restore before one of these:  engram restore --before <id>
[exit 0]
$ engram --json list --limit 1
{
  "intents": {
    "intents": [
      {
        "id": "01M5R2GVWRDFRR22PV7G42J0GF",
        "title": "change makeUser to trim names",
        "source": "mcp",
        "agent": null,
        "status": "closed",
        "confidence": 100,
        "started_at": 1792883060632523,
        "ended_at": 1792883073121181,
        "files": 2,
        "bursts": 1,
        "before_snapshot": "01M5R2GVWK507X9W6F1C6CBEF9",
        "latest_snapshot": null
      }
    ],
    "next_cursor": "1792883060632523:01M5R2GVWRDFRR22PV7G42J0GF"
  }
}
[exit 0]
$ engram list --limit 1 --cursor 1792883060632523:01M5R2GVWRDFRR22PV7G42J0GF
YQ0GGJTY  add a header to the report
          1 file(s)  ·  42s ago

Restore before one of these:  engram restore --before <id>
[exit 0]
```

`show` gives one intent, including the snapshot `restore --before` would go back to:

```text
$ engram show 01M5R2GVWRDFRR22PV7G42J0GF
change makeUser to trim names

  id          01M5R2GVWRDFRR22PV7G42J0GF
  source      mcp
  status      closed
  started     30s ago
  restore to  1C6CBEF9   (engram restore --before 7G42J0GF)

  2 file(s):
    modify   docs/api.md
    modify   src/models.ts
[exit 0]
```

`snapshots` lists every capture. A `pre_intent` snapshot is taken when an intent begins and is
that intent's restore point:

```text
$ engram snapshots --limit 5
9XTDKQMK  burst           1 file(s)  16s ago  [incremental]
W4JT031F  burst           2 file(s)  19s ago  [incremental]
          change makeUser to trim names
1C6CBEF9  pre_intent      0 file(s)  30s ago  [incremental]
0ZM3AQXP  burst           1 file(s)  32s ago  [incremental]
          add a header to the report
JYBMQ824  pre_intent      0 file(s)  42s ago  [incremental]
[exit 0]
```

Flags: `list --limit N --cursor C`; `snapshots --limit N`; `show <intent>`.

Limits: the short ids in this output are display only (G1). `engram search` over prompt text is
not built.

## 3. Checkpoint

`engram checkpoint` snapshots the working tree now, without waiting for a burst to settle.

```text
$ engram checkpoint -m 'before the risky bit'
Snapshot HAK21RHR — 0 file(s).
[exit 0]
$ engram snapshots
HAK21RHR  checkpoint      0 file(s)  just now  [incremental]
9XTDKQMK  burst           1 file(s)  16s ago  [incremental]
[… 10 lines cut]
[exit 0]
```

Flags: `-m`/`--message <text>`. An agent can do the same through the `engram_checkpoint` MCP tool.

## 4. Diff

`engram diff <id>` shows what an intent or snapshot changed, with the lines.

```text
$ engram diff 01M5R2GVWRDFRR22PV7G42J0GF --stat
1C6CBEF9 → W4JT031F

  modify   docs/api.md  +1 -0
  modify   src/models.ts  +1 -1

2 file(s) changed, 2 insertion(s), 1 deletion(s)
[exit 0]
$ engram diff 01M5R2GVWRDFRR22PV7G42J0GF --path src/models.ts
1C6CBEF9 → W4JT031F

  modify   src/models.ts  +1 -1

1 file(s) changed, 1 insertion(s), 1 deletion(s)

diff --git a/src/models.ts b/src/models.ts
--- a/src/models.ts
+++ b/src/models.ts
@@ -1,5 +1,5 @@
 export class User { constructor(public name: string) {} }
-export function makeUser(name: string): User { return new User(name); }
+export function makeUser(name: string): User { return new User(name.trim()); }
 // tidy
 // guard
 // edge
[exit 0]
```

Between two snapshots, here the first capture and the checkpoint from §3:

```text
$ engram diff 01M5R2FS0S0FXWYKEWTC86R74B --vs 01M5R2HSSKC97DZZ8EHAK21RHR --stat
TC86R74B → HAK21RHR

  add      NOTES.txt  +1 -0
  modify   docs/api.md  +4 -0
  modify   src/handler.ts  +3 -0
  modify   src/models.ts  +1 -1
  modify   src/report.ts  +1 -0

5 file(s) changed, 10 insertion(s), 1 deletion(s)
[exit 0]
```

Without `--vs`, a snapshot is compared with the newest snapshot, which here is the same
checkpoint:

```text
$ engram diff 01M5R2FS0S0FXWYKEWTC86R74B --stat
TC86R74B → HAK21RHR

  add      NOTES.txt  +1 -0
  modify   docs/api.md  +4 -0
  modify   src/handler.ts  +3 -0
  modify   src/models.ts  +1 -1
  modify   src/report.ts  +1 -0

5 file(s) changed, 10 insertion(s), 1 deletion(s)
[exit 0]
```

Flags: `--vs <id>`, `--path <path>` (one path), `--stat`.

Limits: binary content is detected and not diffed, and per-file and total byte budgets apply, so a
large diff is cut; `--stat` counts are always produced.

## 5. Restore

`engram restore` rewrites files in the working tree. It never moves HEAD, your branch or the
index, so after a restore `git status` shows the restored content as uncommitted changes. Every
restore is preceded by its own snapshot, which is what `undo` uses.

There are three forms, and they differ in what they touch. To go back to just before one prompt of
an agent session, or just before an `engram run`, with a menu and an optional conversation fork,
see [§21 `engram rewind`](#21-engram-rewind-and-the-conversation-fork); to restore what an
`engram run` changed, `restore --before <run id>` works as for any intent ([§20](#20-engram-run-record-any-command-as-one-intent)). Source:
[`diagrams/restore-decision.mmd`](diagrams/restore-decision.mmd).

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

The state of the scratch repository before the examples below: two agent sessions, then a file
the agent never touched, `NOTES.txt`, written by the user.

```text
$ git status --short
 M docs/api.md
 M src/handler.ts
 M src/models.ts
 M src/report.ts
?? NOTES.txt
[exit 0]
```

### `restore --before <intent>`: undo one session

Goes back to the snapshot taken when the intent began, for **only the paths the intent touched**.
`--dry-run` prints the plan and changes nothing:

```text
$ engram restore --before 01M5R2GVWRDFRR22PV7G42J0GF --dry-run
Restoring to snapshot 1C6CBEF9 would change 2 file(s):
  2 write, 0 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  docs/api.md
  src/models.ts

1 other change(s) are outside your path filter and will be left alone.

2 file(s) outside this restore are connected to the ones inside it, so reverting
only part of the set may leave them inconsistent:
  high   src/cli.ts                                 uses makeUser, which this changes
  high   src/report.ts                              uses makeUser, which this changes

2 of those use a symbol this restore changes. Files that import the same file
but only use symbols it leaves alone have already been left out.
Add any of them with --paths if they should go back too.

Your branch, HEAD and staged changes are not touched. This is undoable.
[exit 0]
```

How to read that plan:

- **"1 other change(s) are outside your path filter and will be left alone"** is `NOTES.txt`.
  The earlier session's `src/report.ts` and the edits made before this intent began are not in the
  plan either, because they are not changes since the intent's restore point.
- **The connected-files list is blast radius tier 3** (§7). `src/handler.ts` imports `models.ts`
  too, but only `User`, which this restore leaves alone, so it was left out. `cli.ts` and
  `report.ts` use `makeUser`, which the restore changes.

### `restore <snapshot>`: the whole tree at a moment

Makes the whole working tree match the snapshot, including deleting files that did not exist yet.
Against the first snapshot of the scratch repository, the plan **deletes `NOTES.txt`**:

```text
$ engram restore 01M5R2FS0S0FXWYKEWTC86R74B --dry-run
Restoring to snapshot TC86R74B would change 5 file(s):
  4 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  NOTES.txt
  docs/api.md
  src/handler.ts
  src/models.ts
  src/report.ts

Your branch, HEAD and staged changes are not touched. This is undoable.
[exit 0]
```

### `restore <intent>`: a session's end state

Without `--before`, an intent id targets the snapshot of that intent's most recent burst, still
scoped to the intent's paths. Right after the session nothing differs, so:

```text
$ engram restore 01M5R2GVWRDFRR22PV7G42J0GF --dry-run
Nothing to restore: the working tree already matches that snapshot.
[exit 0]
```

**Watch out (G2).** If the intent has no burst snapshot, the command falls back to the
before-snapshot without saying so. `gc` does not protect burst snapshots. After the sweep in §14
had dropped this intent's burst snapshot, and with a hand edit to `src/models.ts` and
`NOTES.txt`, the same command targeted `1C6CBEF9`, the intent's `pre_intent` snapshot, which makes
it identical to `restore --before`:

```text
$ engram restore 01M5R2GVWRDFRR22PV7G42J0GF --dry-run
Restoring to snapshot 1C6CBEF9 would change 2 file(s):
  2 write, 0 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

[… 15 lines cut]
[exit 0]
$ engram restore --before 01M5R2GVWRDFRR22PV7G42J0GF --dry-run
Restoring to snapshot 1C6CBEF9 would change 2 file(s):
  2 write, 0 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

[… 15 lines cut]
[exit 0]
```

Compare the snapshot named in the first line of the plan with `restore to` in `engram show`.

### An intent that recorded no paths is refused

An intent that recorded no file changes has no paths to scope a restore to. Both intent forms
refuse it, with or without `--dry-run`, and change nothing (G5, fixed in `5abd3a6`). Before the
fix, `restore <intent>` restored the **whole worktree** in that case and deleted files created after
the intent's snapshot. Re-run at `6e21258`, on a fresh scratch repository: an intent begun and
ended over MCP with no edits in between, then `LATER.txt` written by hand:

```text
$ engram show 01M5SX26TP1AJMA7F16ZPPZZ46
closed with no edits
  id          01M5SX26TP1AJMA7F16ZPPZZ46
  source      mcp
  status      closed
  started     21s ago
  restore to  5PDMRYK8   (engram restore --before 6ZPPZZ46)
[exit 0]
$ engram restore --before 01M5SX26TP1AJMA7F16ZPPZZ46 --dry-run
engram: intent 01M5SX26TP1AJMA7F16ZPPZZ46 recorded no file changes, so a restore scoped to it has no paths and nothing was changed. To make the whole working tree match a snapshot, run `engram restore 01M5SX26THP47Y1Z895PDMRYK8`; it deletes files created after that snapshot.
[exit 1]
$ engram restore 01M5SX26TP1AJMA7F16ZPPZZ46 --dry-run
engram: intent 01M5SX26TP1AJMA7F16ZPPZZ46 recorded no file changes, so a restore scoped to it has no paths and nothing was changed. To make the whole working tree match a snapshot, run `engram restore 01M5SX26THP47Y1Z895PDMRYK8`; it deletes files created after that snapshot.
[exit 1]
$ engram restore 01M5SX26TP1AJMA7F16ZPPZZ46 --yes
engram: intent 01M5SX26TP1AJMA7F16ZPPZZ46 recorded no file changes, so a restore scoped to it has no paths and nothing was changed. To make the whole working tree match a snapshot, run `engram restore 01M5SX26THP47Y1Z895PDMRYK8`; it deletes files created after that snapshot.
[exit 1]
$ cat LATER.txt
written after the intent closed
[exit 0]
```

`engram show` has no file list for this intent, which is the sign. The id the refusal names is
the intent's before-snapshot, and running it is a different operation: `restore <snapshot>` is
whole-worktree, and its plan says it would delete `LATER.txt`:

```text
$ engram restore 01M5SX26THP47Y1Z895PDMRYK8 --dry-run
Restoring to snapshot 5PDMRYK8 would change 1 file(s):
  0 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  LATER.txt

Your branch, HEAD and staged changes are not touched. This is undoable.
[exit 0]
```

The other surfaces refuse with the same sentence. Over HTTP (`$TOKEN` is the token from
`engram ui --print`, `PORT` its port), `/api/plan` answers 409, and so does `/api/restore`; over
MCP, `engram_restore` returns a JSON-RPC error. `LATER.txt` was still there after both:

```text
# curl -s -w '\n%{http_code}\n' -X POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' -d '{"id":"01M5SX26TP1AJMA7F16ZPPZZ46"}' http://127.0.0.1:PORT/api/plan
{"error":"intent 01M5SX26TP1AJMA7F16ZPPZZ46 recorded no file changes, so a restore scoped to it has no paths and nothing was changed. To make the whole working tree match a snapshot, run `engram restore 01M5SX26THP47Y1Z895PDMRYK8`; it deletes files created after that snapshot."}
409
$ printf '%s\n' '{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{"elicitation":{}}},"name":"engram_restore","arguments":{"id":"01M5SX26TP1AJMA7F16ZPPZZ46"}}}' | engram mcp
{"error":{"code":-32010,"message":"intent 01M5SX26TP1AJMA7F16ZPPZZ46 recorded no file changes, so a restore scoped to it has no paths and nothing was changed. To make the whole working tree match a snapshot, run `engram restore 01M5SX26THP47Y1Z895PDMRYK8`; it deletes files created after that snapshot."},"id":9,"jsonrpc":"2.0"}
[exit 0]
```

`/api/restore` was checked in the fixes' own browser run, not here.

### `--paths`: exact paths, one per flag

`--paths` replaces the scope with exactly the paths given. It takes one path per flag and does not
expand globs:

```text
$ engram restore 01M5R2FS0S0FXWYKEWTC86R74B --dry-run --paths src/models.ts --paths docs/api.md
Restoring to snapshot TC86R74B would change 2 file(s):
  2 write, 0 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  docs/api.md
  src/models.ts

3 other change(s) are outside your path filter and will be left alone.

2 file(s) outside this restore are connected to the ones inside it, so reverting
only part of the set may leave them inconsistent:
  high   src/cli.ts                                 uses makeUser, which this changes
  high   src/report.ts                              uses makeUser, which this changes

2 of those use a symbol this restore changes. Files that import the same file
but only use symbols it leaves alone have already been left out.
Add any of them with --paths if they should go back too.

Your branch, HEAD and staged changes are not touched. This is undoable.
[exit 0]
$ engram restore 01M5R2FS0S0FXWYKEWTC86R74B --dry-run --paths 'src/*.ts'
Nothing to restore: the working tree already matches that snapshot.
[exit 0]
```

The second plan is empty because no file is called `src/*.ts`; it does not mean the tree already
matches.

### Applying it

```text
$ git log -1 --oneline
8912eca report: add header
[exit 0]
$ engram restore --before 01M5R2GVWRDFRR22PV7G42J0GF --yes
Restored 2 file(s) to snapshot 1C6CBEF9.

Your working tree now differs from HEAD — `git status` will show the restored
content as uncommitted changes. Engram moves files; git is yours to drive.

Undo this:  engram undo
[exit 0]
$ git log -1 --oneline
8912eca report: add header
[exit 0]
$ git diff src/models.ts
[exit 0]
$ cat NOTES.txt
my own notes, nothing to do with the agent
[exit 0]
```

HEAD did not move, `src/models.ts` is back to its committed content, and `NOTES.txt` survived.

Flags: `--before`, `--paths <path>` (repeat), `--dry-run`, `--yes`/`-y`, `--force` (proceed
mid-merge or mid-rebase; not exercised here).

Limits:

- A plan of more than 200 operations asks for confirmation, and on a non-terminal stdin it refuses
  unless `--yes` is given (`CONFIRM_THRESHOLD`, `crates/engram-git/src/restore.rs`). Smaller plans
  apply without asking.
- Writes made by a shell command while an intent is open are attributed to that intent and are
  reverted with it. Only saves an editor reports are excluded, and no editor integration exists
  yet (DESIGN-PHASE1 §13, "mixed authorship").
- `engram extract`, which would materialise a snapshot elsewhere without touching the worktree,
  is not built.

## 6. Undo and redo

`engram undo` reverses the last restore, for **only the paths that restore wrote** (recorded in
`restore_op` before it ran). Anything written since is left alone. `engram redo` re-applies what
the last undo reversed, over the same paths.

After the restore in §5, a new file is written, then the restore is undone:

```text
$ engram undo
Restored 2 file(s) to snapshot Q5RH1KEH.

Your working tree now differs from HEAD — `git status` will show the restored
content as uncommitted changes. Engram moves files; git is yours to drive.

Undo this:  engram undo
[exit 0]
$ ls AFTER.txt NOTES.txt
AFTER.txt
NOTES.txt
[exit 0]
$ git diff --stat
 docs/api.md    | 4 ++++
 src/handler.ts | 3 +++
 src/models.ts  | 2 +-
 src/report.ts  | 1 +
 4 files changed, 9 insertions(+), 1 deletion(-)
[exit 0]
$ engram redo
Restored 2 file(s) to snapshot 1C6CBEF9.

Your working tree now differs from HEAD — `git status` will show the restored
content as uncommitted changes. Engram moves files; git is yours to drive.

Undo this:  engram undo
[exit 0]
$ engram undo
Restored 2 file(s) to snapshot 1Y021D1S.

Your working tree now differs from HEAD — `git status` will show the restored
content as uncommitted changes. Engram moves files; git is yours to drive.

Undo this:  engram undo
[exit 0]
$ git status --short
 M docs/api.md
 M src/handler.ts
 M src/models.ts
 M src/report.ts
?? AFTER.txt
?? NOTES.txt
[exit 0]
```

`AFTER.txt`, created after the restore, survived the undo, the redo and the second undo. The
snapshot each undo names (`Q5RH1KEH`, `1Y021D1S`) is the pre-image taken just before the restore it
reverses. Undo is itself snapshotted, so undo and redo alternate indefinitely.

The same sequence, step by step. Source:
[`diagrams/undo-redo-sequence.mmd`](diagrams/undo-redo-sequence.mmd), drawn from `undo`, `redo`
and `apply_to_tree` in `crates/engramd/src/engine.rs` and `last_restore` and `restore_op_paths` in
`crates/engram-store/src/restores.rs`.

```mermaid
sequenceDiagram
    actor U as You
    participant D as engramd
    participant J as index: restore, restore_op
    participant W as working tree

    U->>D: engram restore --before #lt;intent#gt; --yes
    D->>D: capture pre-restore snapshot P1
    D->>J: restore R1: target T, pre_restore_snapshot_id P1 (NOT NULL)<br/>restore_op: one row per planned path, committed before any write
    D->>W: write the restore_op(R1) paths, nothing else

    Note over U,W: You create AFTER.txt. No restore_op row names it.

    U->>D: engram undo
    D->>J: last applied restore is R1, scope = restore_op(R1) paths
    D->>D: capture pre-restore snapshot P2
    D->>J: restore R2: target P1, undoes_restore_id R1
    D->>W: put the restore_op(R1) paths back as they were in P1
    Note over W: AFTER.txt is outside that scope and survives

    U->>D: engram redo
    D->>J: last applied restore is R2, which undoes R1, scope = restore_op(R1) paths
    D->>D: capture pre-restore snapshot P3
    D->>J: restore R3: target T again, undoes_restore_id R2
    D->>W: re-apply T over the restore_op(R1) paths

    U->>D: engram undo
    D->>J: last applied restore is R3, scope = restore_op(R3) paths, target P3
    D->>W: put those paths back. AFTER.txt is still untouched

    Note over U,J: redo straight after a restore that is not an undo is refused:<br/>"the last thing that happened was a restore, not an undo"
```

Flags: none.

## 7. Blast radius

`engram blast-radius` answers one question: if you restore these paths, which files outside them
are likely to be left inconsistent? It answers in three tiers:

1. **Co-change:** files that were written in the same edit bursts, from Engram's own history.
   This is correlation, printed as "historically change alongside it".
2. **Import edges:** files whose import statements resolve to a file in the set, printed as
   "Files that import it". An import that does not resolve to a file in the tree is dropped, never
   guessed.
3. **Symbol narrowing:** inside a restore plan, importers that use only symbols the restore leaves
   alone are removed from the warning (the `src/handler.ts` case in §5). Where the importer's names
   are unknown, the whole-file warning stays.

```text
$ engram blast-radius 01M5R2GVWRDFRR22PV7G42J0GF
Change set: 2 file(s) — docs/api.md, src/models.ts

Files that import it:

  high   src/handler.ts                               relative  also co-changes 100%
  high   src/cli.ts                                   relative
  high   src/report.ts                                relative

From 4 edit burst(s); 0 ignored as bulk edits.

Import edges come from the source: a file listed above references one of
these. Resolution never guesses — an import that does not land on a file in
this tree is dropped rather than approximated.
[exit 0]
$ engram blast-radius --paths src/handler.ts
Change set: 1 file(s) — src/handler.ts

Files that import it:

  high   src/cli.ts                                   relative

Files that historically change alongside it:

  high   docs/api.md                                  75%  (3 of 4 bursts)

From 4 edit burst(s); 0 ignored as bulk edits.

Import edges come from the source: a file listed above references one of
these. Resolution never guesses — an import that does not land on a file in
this tree is dropped rather than approximated.
Co-change is correlation from your own edit history. A high percentage means
that file rarely changes without these — not that it imports them.
[exit 0]
```

In the second answer `src/cli.ts` appears because it imports `handler.ts` (tier 2), and
`docs/api.md` because the two changed together in 3 of 4 bursts (tier 1). No import edge connects
`docs/api.md` to anything, which is exactly the case co-change exists for.

Graph formats bypass `--json`. They connect every file in the change set to every file in the
radius, labelled with its score; the basis per file is only in the text form.

```text
$ engram blast-radius 01M5R2GVWRDFRR22PV7G42J0GF --format mermaid
flowchart LR
  s0["docs/api.md"]
  s1["src/models.ts"]
  n0["src/handler.ts"]
  n1["src/cli.ts"]
  n2["src/report.ts"]
  s0 --- |100%| n0
  s0 --- |95%| n1
  s0 --- |95%| n2
  s1 --- |100%| n0
  s1 --- |95%| n1
  s1 --- |95%| n2
  style n0 fill:#ffc9c9
  style n1 fill:#ffc9c9
  style n2 fill:#ffc9c9
[exit 0]
```

`--format dot` piped through Graphviz parsed (`dot -Tsvg`, exit 0 in the transcript).

Flags: `[<id>]`, `--paths <path>` (repeat), `--limit N`, `--format text|dot|mermaid`.

Limits: co-change needs Engram to have watched the edits; a fresh attach has none. Restores
consult the same answer, so the plan's connected-files list is this command with tier 3 applied.

## 8. Architecture

Four read-only answers about the structure of the code, built from import edges, Engram's edit
bursts and the manifests in the latest snapshot. None of them is a call graph: Engram parses import
statements and never sees a call site.

Every view answer ends with **honesty notes** (a subject, what it was derived from, what it cannot
see) and a **coverage** line saying how many files were scanned for imports and which file types
have no scanner. `—` in a table means not measured, never zero. The notes are cut from most
examples below; the first example keeps them.

How one view request runs, inside its budget and with no cache, is drawn in
[DESIGN-PHASE1 §13b, "on demand, under a stated budget"](DESIGN-PHASE1.md#recorded-decision-on-demand-under-a-stated-budget);
what "complete", "incomplete" and `—` mean is drawn under
["the derivation ledger"](DESIGN-PHASE1.md#recorded-decision-the-derivation-ledger) in the same
section. Both show current behaviour. A count built from a read the budget stopped is printed as
"at least N … — a lower bound" on the same line as the number (G7, see
[A page the budget stopped](#a-page-the-budget-stopped-counts-are-lower-bounds) below).

### `architecture map`: the import graph and its communities

On the scratch repository, in full:

```text
$ engram architecture map
Import graph — 4 file(s) and 5 edge(s) in this answer, in 1 community(ies).
  edge limit       20000 — not reached
  stale edges      0 dropped: an endpoint is no longer in the snapshot tree
  grouping         label_propagation, 2 iteration(s) — converged

Communities:
    id  files  internal  external  label
     0      4         5         0  src

Files — dependents and deps are repository-wide; in and out are this answer:
  depts  deps   in  out  comm  path
      0     3    0    3     0  src/cli.ts
      1     1    1    1     0  src/handler.ts
      3     0    3    0     0  src/models.ts
      1     1    1    1     0  src/report.ts
  — is not measured in this answer, never zero; each absence has its reason above.

Import edges — "A's own import statement names B". Not a call:
  src/cli.ts -> src/handler.ts   typescript relative 95%  handle
  src/cli.ts -> src/models.ts   typescript relative 95%  makeUser
  src/cli.ts -> src/report.ts   typescript relative 95%  report
  src/handler.ts -> src/models.ts   typescript relative 95%  User
  src/report.ts -> src/models.ts   typescript relative 95%  makeUser

import edges
  from        import statements scanned from source and resolved against the snapshot tree
  cannot see  an import that does not resolve to a file in this tree is dropped, so edges are missing rather than guessed. Build configuration is not read.
import symbols
  from        the names an import statement brings in
  cannot see  empty means could not tell — a glob, namespace or package import reaches everything — never that no symbol is used.
community grouping
  from        label propagation over the import graph, treated as undirected
  cannot see  a visual grouping, not an architectural boundary. Engram has no build-system notion of a module.
map annotations
  from        the import graph and the snapshot tree
  cannot see  churn and dead-code tier are absent here rather than zero: this view walks no history and reads no file content, and both numbers come from the Code Health view.

Coverage: 5 of 10 file(s) scanned for imports, from snapshot CRCRC3CA taken 1m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (2 of 2 file(s))
[exit 0]
```

`depts` (dependents) and `deps` count the whole repository; `in` and `out` count this answer.
On the clone, with the edge limit set low to show what reaching it looks like:

```text
$ engram architecture map --limit 12
Import graph — 10 file(s) and 12 edge(s) in this answer, in 2 community(ies).
  edge limit       12 — REACHED, so this is a partial set; raise it with --limit
  stale edges      0 dropped: an endpoint is no longer in the snapshot tree
  grouping         label_propagation, 2 iteration(s) — converged

Communities:
    id  files  internal  external  label
     0      6         9         0  crates
     1      4         3         0  crates/engram-core/src

Files — dependents and deps are repository-wide; in and out are this answer:
  depts  deps   in  out  comm  path
      2     —    2    1     0  crates/engram-cli/src/client.rs
      0     —    0    4     0  crates/engram-cli/src/main.rs
      1     —    1    3     0  crates/engram-cli/src/mcp_backend.rs
      1     —    1    1     0  crates/engram-cli/src/render.rs
      1     —    1    1     1  crates/engram-core/src/enums.rs
      3     —    2    0     1  crates/engram-core/src/error.rs
      1     —    0    1     1  crates/engram-core/src/ids.rs
     30     —    0    1     1  crates/engram-core/src/lib.rs
      4     —    1    0     0  crates/engram-intent/src/mcp/server.rs
     12     —    4    0     0  crates/engram-rpc/src/lib.rs
  — is not measured in this answer, never zero; each absence has its reason above.

Import edges — "A's own import statement names B". Not a call:
  crates/engram-cli/src/client.rs -> crates/engram-rpc/src/lib.rs   rust rooted 85%  Call, Connection, Envelope, Outcome +3
  crates/engram-cli/src/main.rs -> crates/engram-cli/src/client.rs   rust module_decl 95%  Client, ClientError
  crates/engram-cli/src/main.rs -> crates/engram-cli/src/mcp_backend.rs   rust module_decl 95%  names unknown — a glob, namespace or package import
  crates/engram-cli/src/main.rs -> crates/engram-cli/src/render.rs   rust module_decl 95%  names unknown — a glob, namespace or package import
  crates/engram-cli/src/main.rs -> crates/engram-rpc/src/lib.rs   rust rooted 85%  Call, Response
  crates/engram-cli/src/mcp_backend.rs -> crates/engram-cli/src/client.rs   rust rooted 85%  Client, ClientError
  crates/engram-cli/src/mcp_backend.rs -> crates/engram-intent/src/mcp/server.rs   rust rooted 85%  Backend, BackendError, RestorePreview, RestoreRequest
[… 8 lines cut]
Coverage: 96 of 125 file(s) scanned for imports, from snapshot JAX79G74 taken 2m ago.
  no import scanner for: css (1 of 1 file(s)), gitignore (1 of 1 file(s)), html (1 of 1 file(s)), lock (1 of 1 file(s)), md (3 of 3 file(s)), mmd (5 of 5 file(s)), sql (6 of 6 file(s)), toml (11 of 11 file(s))
[exit 0]
```

`--scope communities` aggregates files into communities and the edges between them:

```text
$ engram architecture map --scope communities
Import graph — 0 file(s) and 0 edge(s) in this answer, in 3 community(ies).
  (no per-file rows: --scope communities aggregates them away)
  edge limit       20000 — not reached
  stale edges      0 dropped: an endpoint is no longer in the snapshot tree
  grouping         label_propagation, 5 iteration(s) — converged

Communities:
    id  files  internal  external  label
     0      4         4         5  crates/engram-cli/src
     1     62       166        29  crates
     2     20        61        24  crates

Imports between communities, with the file edges each one stands for:
  0 — 1   5 edge(s)
  1 — 2   24 edge(s)

[… 12 lines cut: the honesty notes]

Coverage: 96 of 125 file(s) scanned for imports, from snapshot JAX79G74 taken 2m ago.
  no import scanner for: css (1 of 1 file(s)), gitignore (1 of 1 file(s)), html (1 of 1 file(s)), lock (1 of 1 file(s)), md (3 of 3 file(s)), mmd (5 of 5 file(s)), sql (6 of 6 file(s)), toml (11 of 11 file(s))
[exit 0]
```

The communities are a visual grouping from label propagation, not module boundaries. With
`--scope communities`, the graph formats draw one node per community and one undirected edge per
pair of communities, labelled with the number of file edges it stands for (M5, fixed in `ae7ac13`;
before it, both formats printed an empty diagram). Re-run at `6e21258` on the clone:

```text
$ engram architecture map --scope communities --format dot
graph arch_communities {
  node [shape=box];
  c0 [label="crates/engram-cli/src (4 files)"];
  c1 [label="crates (62 files)"];
  c2 [label="crates (20 files)"];
  c0 -- c1 [label="5"];
  c1 -- c2 [label="24"];
}
[exit 0]
$ engram architecture map --scope communities --format mermaid
flowchart LR
  c0["crates/engram-cli/src (4 files)"]
  c1["crates (62 files)"]
  c2["crates (20 files)"]
  c0 --- |5| c1
  c1 --- |24| c2
[exit 0]
```

Both outputs render: the Mermaid one through mermaid-cli and the DOT one through Graphviz's
`dot -Tsvg`, with the three community labels in the SVG. Without `--scope`, the formats draw the
file scope:

```text
$ engram architecture map --format mermaid
flowchart LR
  n0["src/cli.ts"]
  n1["src/handler.ts"]
  n2["src/models.ts"]
  n3["src/report.ts"]
  n0 --> |relative| n1
  n0 --> |relative| n2
  n0 --> |relative| n3
  n1 --> |relative| n2
  n3 --> |relative| n2
[exit 0]
```

Flags: `--scope files|communities`, `--limit N` (edges loaded, default 20 000; reaching it is
reported), `--format text|dot|mermaid`.

### `architecture coupling`: files that change together without importing each other

```text
$ engram architecture coupling
Files that change together with no import edge between them.
  window           90 day(s)
  bursts           5 considered, 0 ignored as bulk edits, 0 outside the window
  pairs            2 before the import-edge filter, 2 after it

  risk    conf   a→b   b→a  together  pair
  high    100%   60%  100%    3 of 5/3  docs/api.md  +  src/handler.ts
  medium  100%   40%  100%    2 of 5/2  docs/api.md  +  src/models.ts

[… 6 lines cut: the honesty notes]

Coverage: 5 of 10 file(s) scanned for imports, from snapshot CRCRC3CA taken 1m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (2 of 2 file(s))
[exit 0]
```

`docs/api.md` and `src/handler.ts` changed together in all 3 bursts that touched `handler.ts`, and
no import edge explains it. `a→b` is the share of `a`'s bursts that also touched `b`. The pairs come
from Engram's edit bursts, not from git commits, so a repository Engram has just attached has none,
and says so:

```text
$ engram architecture coupling --limit 5
Files that change together with no import edge between them.
  window           90 day(s)
  bursts           0 considered, 0 ignored as bulk edits, 0 outside the window
  pairs            0 before the import-edge filter, 0 after it

No usable edit history yet: no edit burst has been recorded in this
window, so there is no basis to say anything either way.

[… 6 lines cut: the honesty notes]

Coverage: 96 of 125 file(s) scanned for imports, from snapshot JAX79G74 taken 2m ago.
  no import scanner for: css (1 of 1 file(s)), gitignore (1 of 1 file(s)), html (1 of 1 file(s)), lock (1 of 1 file(s)), md (3 of 3 file(s)), mmd (5 of 5 file(s)), sql (6 of 6 file(s)), toml (11 of 11 file(s))
[exit 0]
```

Bulk bursts are excluded and counted on the `bursts` line. Flags: `--limit N` (default and maximum
500), `--format text|dot|mermaid`.

### `architecture deps`: declared dependencies, verbatim

```text
$ engram architecture deps
Declared dependencies — what the manifests say, verbatim.
  manifests        1 read, 0 unparsable

  kind       version         name
  runtime    1.3.0           left-pad                            package.json
  dev        ^5.4.0          typescript                          package.json

[… 6 lines cut: the honesty notes]

Coverage: 5 of 10 file(s) scanned for imports, from snapshot CRCRC3CA taken 1m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (2 of 2 file(s))
[exit 0]
$ engram architecture deps --kind dev
Declared dependencies — what the manifests say, verbatim.
  manifests        10 read, 0 unparsable

  kind       version         name
  dev        not stated      engram-git                          crates/engram-cli/Cargo.toml
             version from workspace_inherited
  dev        3.27.0          tempfile                            crates/engram-cli/Cargo.toml
[… 17 lines cut]
Coverage: 96 of 125 file(s) scanned for imports, from snapshot JAX79G74 taken 2m ago.
  no import scanner for: css (1 of 1 file(s)), gitignore (1 of 1 file(s)), html (1 of 1 file(s)), lock (1 of 1 file(s)), md (3 of 3 file(s)), mmd (5 of 5 file(s)), sql (6 of 6 file(s)), toml (11 of 11 file(s))
[exit 0]
```

Declared names and versions only: no lock-file resolution, no transitive tree, no registry lookup,
no vulnerability data. A list is not a graph, so the graph formats are refused:

```text
$ engram architecture deps --format dot
engram: --format dot is not available for `architecture deps`: this is a list of what the manifests declare, which is a table rather than a graph. Engram resolves no dependency tree, so there are no edges between these names to draw.
Graph formats apply to `architecture map`, `architecture coupling`, `health --hotspots`, `engram graph`, and `engram blast-radius`.
[exit 1]
```

Flags: `--kind runtime|dev|build|optional|peer`, `--manifest <path>`, `--format text`.

### `architecture symbols`: declarations, and who names them

For one file: `src/models.ts`, and `client.rs` on the clone. Re-run at `6e21258`, which added the
`declarations` line (G7):

```text
$ engram architecture symbols --file src/models.ts
Declarations, and the files whose import statements name each one.
  declarations     2 on this page
  limit            500

  class          1  User   (src/models.ts)
                    named by: src/handler.ts
  function       2  makeUser   (src/models.ts)
                    named by: src/cli.ts, src/report.ts

Derivation: 1 of 1 file(s) this answer needed were read. Complete.

[… 6 lines cut: the honesty notes]

Coverage: 5 of 9 file(s) scanned for imports, from snapshot NK87CAY2 taken 1m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (1 of 1 file(s))
[exit 0]
$ engram architecture symbols --file crates/engram-cli/src/client.rs
Declarations, and the files whose import statements name each one.
  declarations     8 on this page
  limit            500

  struct        11  Client   (crates/engram-cli/src/client.rs)
                    named by: crates/engram-cli/src/main.rs, crates/engram-cli/src/mcp_backend.rs
  enum          17  ClientError   (crates/engram-cli/src/client.rs)
                    named by: crates/engram-cli/src/main.rs, crates/engram-cli/src/mcp_backend.rs
[… 22 lines cut]
Coverage: 96 of 125 file(s) scanned for imports, from snapshot 6EMXDGH2 taken 43s ago.
  no import scanner for: css (1 of 1 file(s)), gitignore (1 of 1 file(s)), html (1 of 1 file(s)), lock (1 of 1 file(s)), md (3 of 3 file(s)), mmd (5 of 5 file(s)), sql (6 of 6 file(s)), toml (11 of 11 file(s))
[exit 0]
```

A directory, a `--symbol` or a `--kind` query names importers too, including files on the same
page (H1, fixed in `13503b3`). Before the fix, "named by" left out every importer inside the
request's own file scope, so the query below printed "no import statement in this tree" under all
five names and still said `Complete`. Re-run at `6e21258`:

```text
$ engram architecture symbols --file src/
Declarations, and the files whose import statements name each one.
  declarations     5 on this page
  limit            500

  function       2  handle   (src/handler.ts)
                    named by: src/cli.ts
  function       1  oldThing   (src/legacy.ts)
                    named by: no import statement in this tree
  class          1  User   (src/models.ts)
                    named by: src/handler.ts
  function       2  makeUser   (src/models.ts)
                    named by: src/cli.ts, src/report.ts
  function       2  report   (src/report.ts)
                    named by: src/cli.ts

Derivation: 5 of 5 file(s) this answer needed were read. Complete.

[… 6 lines cut: the honesty notes]

Coverage: 5 of 9 file(s) scanned for imports, from snapshot NK87CAY2 taken 1m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (1 of 1 file(s))
[exit 0]
$ engram architecture symbols --symbol Client
Declarations, and the files whose import statements name each one.
  declarations     1 on this page
  limit            500

  struct        11  Client   (crates/engram-cli/src/client.rs)
                    named by: crates/engram-cli/src/main.rs, crates/engram-cli/src/mcp_backend.rs

Derivation: 96 of 96 file(s) this answer needed were read. Complete.

[… 6 lines cut: the honesty notes]

Coverage: 96 of 125 file(s) scanned for imports, from snapshot 6EMXDGH2 taken 43s ago.
  no import scanner for: css (1 of 1 file(s)), gitignore (1 of 1 file(s)), html (1 of 1 file(s)), lock (1 of 1 file(s)), md (3 of 3 file(s)), mmd (5 of 5 file(s)), sql (6 of 6 file(s)), toml (11 of 11 file(s))
[exit 0]
```

`oldThing` is the one name nothing imports, which is also why `health --dead-code` lists
`src/legacy.ts` as a tier `a` candidate (§9).

The importers come from one lookup of at most 5 000 import edges into the page's files. When the
lookup stops at that limit, the header gains the line
`importers        looked up from the first 5000 import edges into this page (limit reached); later files may have more`,
and each row past the cut reads `named by: could not tell — the importer lookup stopped at its limit of 5000 edges before finishing this file`
(or, when some importers were found, ends `… so this list is a lower bound`). No repository used
for this guide has that many edges into one page, so those lines were not reproduced here; they
are pinned by `render::tests::a_cut_importer_lookup_never_reads_as_nobody_names_it`.

**Watch out (N8).** "Derivation: 0 of 0 file(s) this answer needed were read. Complete." does not
tell two empties apart. A `--file` filter that matches only files in a language with no scanner
(`docs/` here) prints it, and so does a filter that matches no file at all. The coverage line's
"no import scanner for" list covers the whole tree, not the filter. Not run for this guide; from
the code (`derive_symbols`, `crates/engramd/src/views/derive.rs:197`) and the review.

A tree with more than 1 000 scanned files must be narrowed with `--file` or `--symbol`, and a
page that the 1 000-file read budget stopped says so and prints a `-- more:` line with the cursor
for the next page. There are no call edges to draw:

```text
$ engram architecture symbols --format dot
engram: --format dot is not available for `architecture symbols`: this is a definition and import-name index, not a graph. Engram never sees call sites, so there are no call edges to draw.
Graph formats apply to `architecture map`, `architecture coupling`, `health --hotspots`, `engram graph`, and `engram blast-radius`.
[exit 1]
```

Flags: `--kind <kind>`, `--file <substring>`, `--symbol <exact name>`, `--limit N` (default 500,
maximum 5 000), `--cursor C`, `--format text`.

### A page the budget stopped: counts are lower bounds

A request reads at most 1 000 files and spends at most 1 200 ms reading them. When that budget
stops it, the answer publishes what it read, and every count built from that read says on its own
line that it is a lower bound (G7, decided in `c0e3958`): "at least N … — a lower bound: this
answer did not read every file it needed". The JSON carries `lower_bound: true` beside the count.
Re-run at `6e21258` on a generated repository of 1 100 `.rs` files, one function each. The whole
tree is refused first, then a `--file` filter that matches all 1 100 files is read until the budget
stops:

```text
$ engram architecture symbols
engram: this tree has 1100 files in scanned languages, which is more than one request reads (1000); narrow it with `file` or `symbol`
[exit 1]
$ engram architecture symbols --file src/ --limit 5000
Declarations, and the files whose import statements name each one.
  declarations     at least 1000 on this page — a lower bound: this answer did not read every file it needed
  limit            5000

  function       1  f0000   (src/m0000.rs)
                    named by: no import statement in this tree
  function       1  f0001   (src/m0001.rs)
                    named by: no import statement in this tree
[… 116 lines cut]
  ... and 940 more on this page

Derivation: 1000 of 1100 file(s) this answer needed were read. INCOMPLETE, so every count above is a lower bound.
  100 file(s) were not read: the budget of 1000 file(s) and 1200 ms stopped first.
  Narrow the request — with --file, --symbol or --focus — to finish it.

[… 6 lines cut: the honesty notes]
derivation budget
  from        1000 of 1100 files were read under a per-request budget of 1000
  cannot see  a count here covers only the files that were read, so it is a lower bound and says so (lower_bound: true); a value that is not a count is absent with a reason rather than computed from the part that was.

Coverage: 1100 of 1100 file(s) scanned for imports, from snapshot ZMKW3NTK taken 17m ago.

-- more: engram architecture symbols --file src/ --limit 5000 --cursor 'src/m0999.rsf0999'
[exit 0]
```

The `-- more:` line resumes after the last file read. The graph's symbol level does the same with
its totals, on the same repository:

```text
$ engram graph --level symbol --focus mod:src --limit 5
Knowledge graph — the symbol level.
  focus            mod:src
  this page        5 node(s), 0 edge(s)
  repository       at least 2000 node(s), 1000 edge(s) at this level — a lower bound: this answer did not read every file it needed
  limit            5
[… 28 lines cut]
-- more: engram graph --level symbol --focus mod:src --limit 5 --cursor file:src/m0004.rs
[exit 0]
```

Dead code labels its tier `a` and `b` counts and its excluded list the same way
(`counted by tier  a: at least N · …` and `Excluded as entry points (at least N — a lower bound: …)`).
Its file budget equals the page size, so only the 1 200 ms clock can stop it; that was not
reproduced for this guide.

## 9. Code Health

`engram health` answers one dimension at a time: `--hotspots` (the default), `--ownership`,
`--dead-code` or `--trend`. At most one dimension flag:

```text
$ engram health --ownership --trend
error: the argument '--ownership' cannot be used with '--trend'

Usage: engram health --ownership

For more information, try '--help'.
[exit 2]
```

Every answer lists the five dimensions it measures and the five it does not measure at all, with
the reason for each.

### Hotspots

```text
$ engram health
Hotspots — ranked by churn × dependents × co-change fan-out, over the factors that
were measured for each file.
  limit            50
  weights          churn 30% · dependents 25% · co-change fan-out 15% · fix history 20% · ownership 10%
  normalised by    4 commit(s) · 3 dependents · 2 fan-out · 2 fix(es) · 100% top author

    #     rank  score  churn  depts  fanout  bursts  fixes  top%  path
    1     40.0     87      4      3       1       3      2    50  src/models.ts
    2     12.0     35      2      1       1       3      0    50  src/handler.ts
    3      6.0     43      1      —       2       5      0   100  docs/api.md
       score over 75% of the weights; unmeasured here: dependents
    4      6.0     33      2      1       0       1      0   100  src/report.ts
    5      2.0     23      1      —       0       0      0   100  .gitignore
       score over 75% of the weights; unmeasured here: dependents
    6      2.0     23      1      —       0       0      0   100  package.json
       score over 75% of the weights; unmeasured here: dependents
    7      2.0     17      1      0       0       0      0   100  src/cli.ts
    8      2.0     17      1      0       0       0      0   100  src/legacy.ts
  — is not measured in this answer, never zero; each absence has its reason above.

History: 6 commit(s) examined over 90 day(s), bounded by git author date.
  Engram first observed a burst in this repository 5m ago.

Dimensions measured: Churn, Dependents, Co-change fan-out, Fix history, Ownership concentration
Not covered by Engram at all, and never counted as zero:
  Test coverage           no coverage format is parsed, so there is no coverage number to report
  Security findings       no static analysis and no secret scanning run here
  Performance             no profile data exists, and a guess about hot code would be worse than silence
  Documentation drift     prose-to-code semantics are not modelled, so drift cannot be detected
  Complexity              there is no parser here, so no cyclomatic or cognitive metric is available

Derivation: 0 of 0 file(s) this answer needed were read. Complete.

[… 18 lines cut: the honesty notes]

Coverage: 5 of 10 file(s) scanned for imports, from snapshot CRCRC3CA taken 2m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (2 of 2 file(s))
[exit 0]
```

Each input of the composite is its own column: `churn` (non-bulk git commits in the window),
`depts` (files importing it), `fanout` (co-change partners), `bursts` (Engram's own bursts, a
separate signal never added to churn), `fixes` (commit subjects that look like fixes) and `top%`
(the top author's share). `docs/api.md` has no `depts` because Markdown has no import scanner, and
its score is over the 75% of the weights that were measured.

`--lens` puts one component first. It never changes the order:

```text
$ engram health --lens churn --window 30
Hotspots — ranked by churn × dependents × co-change fan-out, over the factors that
were measured for each file.
  limit            50
  weights          churn 30% · dependents 25% · co-change fan-out 15% · fix history 20% · ownership 10%
  normalised by    4 commit(s) · 3 dependents · 2 fan-out · 2 fix(es) · 100% top author

Leading with Churn, raw and normalised to 0-100, because --lens asked for it.
The ordering is still rank: a lens changes which values come first, never the
order of the rows.

    #     rank      Churn raw/norm  score  churn  depts  fanout  bursts  fixes  top%  path
[… 30 lines cut]
[exit 0]
```

On the clone, top ten by the default ranking. Re-run at `6e21258`:

```text
$ engram health --limit 10
Hotspots — ranked by churn × dependents × co-change fan-out, over the factors that
were measured for each file.
  limit            10
  weights          churn 30% · dependents 25% · co-change fan-out 15% · fix history 20% · ownership 10%
  normalised by    11 commit(s) · 30 dependents · — fan-out · 3 fix(es) · 100% top author

    #     rank  score  churn  depts  fanout  bursts  fixes  top%  path
    1    130.0     59      9     12       —       —      1   100  crates/engram-rpc/src/lib.rs
       score over 85% of the weights; unmeasured here: cochange_fanout
    2    120.0     79     11      9       —       —      3   100  crates/engramd/src/engine.rs
       score over 85% of the weights; unmeasured here: cochange_fanout
    3     96.0     44      7     11       —       —      0   100  crates/engram-git/src/lib.rs
       score over 85% of the weights; unmeasured here: cochange_fanout
    4     93.0     47      2     30       —       —      0   100  crates/engram-core/src/lib.rs
       score over 85% of the weights; unmeasured here: cochange_fanout
    5     64.0     48      7      7       —       —      1   100  crates/engram-store/src/lib.rs
       score over 85% of the weights; unmeasured here: cochange_fanout
    6     48.0     49      5      7       —       —      2   100  crates/engramd/src/repo.rs
       score over 85% of the weights; unmeasured here: cochange_fanout
    7     30.0     26      2      9       —       —      0   100  crates/engram-git/src/testing.rs
       score over 85% of the weights; unmeasured here: cochange_fanout
    8     24.0     43      7      2       —       —      1   100  crates/engramd/src/http.rs
       score over 85% of the weights; unmeasured here: cochange_fanout
    9     22.0     24      1     10       —       —      0   100  crates/engram-git/src/snapshot.rs
       score over 85% of the weights; unmeasured here: cochange_fanout
   10     22.0     24      1     10       —       —      0   100  crates/engram-store/src/error.rs
       score over 85% of the weights; unmeasured here: cochange_fanout
[… 36 lines cut]
[exit 0]
```

A clone Engram has just attached has no bursts, so co-change fan-out is not measured: it prints `—`
in every row and on the "normalised by" line, and each score says it is over the 85% of the weights
that were measured (M2, fixed in `2adcfca`). Before the fix, fan-out printed 0 on every row and the
notes called it "measured for every file … and identical". Leaving fan-out out of the score also
changes the scores (`crates/engram-rpc/src/lib.rs` scored 50 with fan-out counted as 0, and scores
59 now); the rank column is unchanged. Still open: "Engram has
observed no burst here" is printed by the ownership and trend dimensions even where bursts exist
(G4); compare the scratch repository's hotspots output above, which says when the first burst was
seen.

The graph formats print one node per row and no edges, and `--lens` changes nothing in them (N2):

```text
$ engram health --hotspots --format mermaid
flowchart TD
  n0["src/models.ts"]
  n1["src/handler.ts"]
  n2["docs/api.md"]
  n3["src/report.ts"]
  n4[".gitignore"]
  n5["package.json"]
  n6["src/cli.ts"]
  n7["src/legacy.ts"]
[exit 0]
```

### Ownership

```text
$ engram health --ownership
Ownership — the author distribution of each file's commits. A distribution, not a
judgement about who understands the code.
  limit            50

  .gitignore
      1 attributable commit(s), 0 excluded as bulk edits, bus factor 1 (the fewest authors reaching 50% of the attributable commits)
      100%     1 commit(s)  Dev A <a@example.invalid>
  docs/api.md
      1 attributable commit(s), 0 excluded as bulk edits, bus factor 1 (the fewest authors reaching 50% of the attributable commits)
      100%     1 commit(s)  Dev A <a@example.invalid>
  package.json
      1 attributable commit(s), 0 excluded as bulk edits, bus factor 1 (the fewest authors reaching 50% of the attributable commits)
      100%     1 commit(s)  Dev A <a@example.invalid>
  src/cli.ts
      1 attributable commit(s), 0 excluded as bulk edits, bus factor 1 (the fewest authors reaching 50% of the attributable commits)
      100%     1 commit(s)  Dev A <a@example.invalid>
  src/handler.ts
      2 attributable commit(s), 0 excluded as bulk edits, bus factor 1 (the fewest authors reaching 50% of the attributable commits)
       50%     1 commit(s)  Dev A <a@example.invalid>
       50%     1 commit(s)  Dev B <b@example.invalid>
  src/legacy.ts
      1 attributable commit(s), 0 excluded as bulk edits, bus factor 1 (the fewest authors reaching 50% of the attributable commits)
      100%     1 commit(s)  Dev A <a@example.invalid>
[… 26 lines cut]
[exit 0]
```

Raw git identity, with no mailmap, so one person with two addresses appears twice. Bulk commits
over 100 files are excluded and counted. Ownership is a table, so the graph formats are refused:

```text
$ engram health --ownership --format dot
engram: --format dot is not available for --ownership: an author distribution is a table, not a graph. --hotspots draws a file with its dependents.
Graph formats apply to `architecture map`, `architecture coupling`, `health --hotspots`, `engram graph`, and `engram blast-radius`.
[exit 1]
```

### Dead code

```text
$ engram health --dead-code
Dead-code candidates — files with no inbound import edge, once known entry points
are excluded. Every row is a candidate for a person to judge, never a conclusion.
  limit            50
  counted by tier  a: 1 · c: 5

  tier a   src/legacy.ts
           scanned, in a well-covered language, and nothing in this tree imports it — still a candidate, because reflection and framework conventions are invisible to an import graph
  tier c   .gitignore
           never scanned, so there is no basis for a finding: Engram has no import scanner for this file type
  tier c   AFTER.txt
           never scanned, so there is no basis for a finding: Engram has no import scanner for this file type
  tier c   NOTES.txt
           never scanned, so there is no basis for a finding: Engram has no import scanner for this file type
  tier c   docs/api.md
           never scanned, so there is no basis for a finding: Engram has no import scanner for this file type
  tier c   package.json
           never scanned, so there is no basis for a finding: Engram has no import scanner for this file type

Excluded as entry points (1):
  src/cli.ts  [js_package_bin]
           package.json bin

History: this dimension walks no history, so there is no window to report.

Dimensions measured: Churn, Dependents, Co-change fan-out, Fix history, Ownership concentration
Not covered by Engram at all, and never counted as zero:
  Test coverage           no coverage format is parsed, so there is no coverage number to report
  Security findings       no static analysis and no secret scanning run here
  Performance             no profile data exists, and a guess about hot code would be worse than silence
  Documentation drift     prose-to-code semantics are not modelled, so drift cannot be detected
  Complexity              there is no parser here, so no cyclomatic or cognitive metric is available

Derivation: 1 of 1 file(s) this answer needed were read. Complete.

[… 6 lines cut: the honesty notes]

Coverage: 5 of 10 file(s) scanned for imports, from snapshot CRCRC3CA taken 2m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (2 of 2 file(s))
[exit 0]
```

Tier `a` is "scanned, nothing imports it"; tier `c` is "never scanned, so no basis". `src/cli.ts`
is imported by nothing either and is excluded because `package.json` declares it as a `bin`. On
the clone the excluded list names the Cargo rule for each:

```text
$ engram health --dead-code --limit 10
Dead-code candidates — files with no inbound import edge, once known entry points
are excluded. Every row is a candidate for a person to judge, never a conclusion.
  limit            10
  counted by tier  a: 4 · c: 6

  tier a   crates/engramd/ui/common.js
           scanned, in a well-covered language, and nothing in this tree imports it — still a candidate, because reflection and framework conventions are invisible to an import graph
  tier a   crates/engramd/ui/view-architecture.js
           scanned, in a well-covered language, and nothing in this tree imports it — still a candidate, because reflection and framework conventions are invisible to an import graph
  tier a   crates/engramd/ui/view-graph.js
           scanned, in a well-covered language, and nothing in this tree imports it — still a candidate, because reflection and framework conventions are invisible to an import graph
[… 53 lines cut]
[exit 0]
```

The four `ui/*.js` files are loaded at run time by `index.html`, which creates a `<script>`
element for each (`loadAsset`). No import scanner sees that: a real example of why every row is a candidate and never a verdict.

**A manifest that could not be read or parsed keeps every candidate out of tier `a`** (M3, fixed
in `bc029c6`). An entry point declared only in such a manifest cannot be excluded, so before the
fix it could reach tier `a`. Now the answer lists each failure, and while any manifest failed,
every candidate is at most tier `b`, with that reason. Re-run at `6e21258` on a three-file
repository whose `package.json` is cut off after `{"bin": {"t": "tool.js"`:

```text
$ engram health --dead-code
Dead-code candidates — files with no inbound import edge, once known entry points
are excluded. Every row is a candidate for a person to judge, never a conclusion.
  limit            50
  counted by tier  b: 2 · c: 1
  manifests        1 could not be read or parsed, so no candidate is tier a:
    package.json (no line reported) — expected , or } at byte 23

  tier b   lib.js
           a manifest in this tree could not be read or parsed, so an entry point it declares may not have been excluded
  tier b   tool.js
           a manifest in this tree could not be read or parsed, so an entry point it declares may not have been excluded
  tier c   package.json
           never scanned, so there is no basis for a finding: Engram has no import scanner for this file type

[… 18 lines cut: the History line, the dimension lists, the derivation and two notes]
entry points
  from        the manifests in this tree, of which 1 could not be read or parsed
  cannot see  an entry point a failed manifest declares was not excluded, so every candidate is at most tier b while any manifest failed; the failures are listed in manifest_failures.

Coverage: 2 of 3 file(s) scanned for imports, from snapshot WECBCXNS taken just now.
  no import scanner for: json (1 of 1 file(s))
[exit 0]
```

`architecture deps` lists the same failure under its `manifests` line. Without the fix,
`tool.js` here would be tier `a`, although the broken manifest declares it as a `bin`.

`--window` is refused here, because dead code walks no history (M4, fixed in `50d40e6`; it used
to be accepted and ignored). Re-run at `6e21258` on the scratch repository:

```text
$ engram health --dead-code --window 7
engram: window applies to hotspots, ownership and trend, which walk git history; dead_code walks none
[exit 1]
```

### Trend

```text
$ engram health --trend
Trend — 12 bucket(s) of 7 day(s), oldest first.
  commits          25 examined, against a cap of 2000

     starting  commits  fixes  files  bulk excluded
      84d ago        0      0      0               0
      77d ago        0      0      0               0
      70d ago        0      0      0               0
      63d ago        0      0      0               0
      56d ago        0      0      0               0
      49d ago        0      0      0               0
      42d ago        0      0      0               0
      35d ago       11      4     88               0
      28d ago        0      0      0               0
      21d ago        0      0      0               0
      14d ago        9      3     50               0
       7d ago        5      1     26               0

[… 17 lines cut]
[exit 0]
```

Churn and fix history bucketed by week from git; dependents and co-change cannot be back-dated
and are absent. `--limit` is refused, because the answer is always twelve weekly buckets (M4,
fixed in `50d40e6`; it used to be accepted and ignored). Re-run at `6e21258`:

```text
$ engram health --trend --limit 3
engram: limit does not apply to trend, which always returns 12 weekly buckets
[exit 1]
```

**No usable history is reported as not measured** (M1 and M2, fixed in `9743ba8` and `2adcfca`).
On a repository with no commits, trend and ownership say "not measured" and why, and print no
weeks and no table. Before the fix, trend printed twelve zero-commit weeks and ownership called
its empty answer "a measurement". Re-run at `6e21258` on a repository with an unborn branch and
two TypeScript files:

```text
$ engram health --trend
Trend: not measured — no commits on HEAD. There is no history to bucket, so no weeks are shown.

History: not measured — no commits on HEAD

[… 14 lines cut: the dimension lists and two notes]
churn
  from        git commit metadata, which could not be read
  cannot see  no commits on HEAD. The history dimensions are absent rather than zero, and the Engram burst count is shown as its own signal.

Coverage: 2 of 2 file(s) scanned for imports, from snapshot ZDMB83SV taken 1m ago.
[exit 0]
$ engram health --ownership
Ownership: not measured — no commits on HEAD.

History: not measured — no commits on HEAD

[… 11 lines cut: the dimension lists and a note]
churn
  from        git commit metadata, which could not be read
  cannot see  no commits on HEAD. The history dimensions are absent rather than zero, and the Engram burst count is shown as its own signal.

Coverage: 2 of 2 file(s) scanned for imports, from snapshot ZDMB83SV taken 1m ago.
[exit 0]
```

Hotspots keep the one dimension that was measured, dependents, and print `—` for the rest,
including on the "normalised by" line. No dimension is called uniform:

```text
$ engram health
Hotspots — ranked by churn × dependents × co-change fan-out, over the factors that
were measured for each file.
  limit            50
  weights          churn 30% · dependents 25% · co-change fan-out 15% · fix history 20% · ownership 10%
  normalised by    — commit(s) · 1 dependents · — fan-out · — fix(es) · —% top author

    #     rank  score  churn  depts  fanout  bursts  fixes  top%  path
    1      2.0    100      —      1       —       —      —     —  src/b.ts
       score over 25% of the weights; unmeasured here: churn, cochange_fanout, fix_history, ownership
    2      1.0      0      —      0       —       —      —     —  src/a.ts
       score over 25% of the weights; unmeasured here: churn, cochange_fanout, fix_history, ownership
  — is not measured in this answer, never zero; each absence has its reason above.

History: not measured — no commits on HEAD

[… 32 lines cut: the dimension lists, the derivation and the notes]
Coverage: 2 of 2 file(s) scanned for imports, from snapshot ZDMB83SV taken 1m ago.
[exit 0]
```

In the JSON, `trend`, `ownership` and `history` are `null` and `history_unmeasured_reason` says
why; on trend, `limit_applied` is `null` too.

### Refusals

```text
$ engram health --limit 501
engram: limit of 501 is more than the maximum of 500 for this view
[exit 1]
$ engram health --lens bogus
engram: unknown lens bogus: expected one of churn, dependents, cochange_fanout, fix_history, ownership
[exit 1]
```

Flags: `--hotspots | --ownership | --dead-code | --trend`;
`--lens churn|dependents|cochange_fanout|fix_history|ownership` (hotspots only); `--window DAYS`
(default 90); `--limit N` (default 50, maximum 500, above is an error); `--format text|dot|mermaid`
(graph formats on hotspots only).

## 10. Knowledge Graph

`engram graph` prints one level of the graph: `repo`, `module`, `file` (the default) or `symbol`.
Nodes have ids `repo:`, `mod:<dir>`, `file:<path>` and `sym:<path>#<name>`. Edges are `contains`
(structure) and `imports` (an import statement). There are no call edges.

```text
$ engram graph --level file
Knowledge graph — the file level.
  this page        10 node(s), 5 edge(s)
  repository       10 node(s), 5 edge(s) at this level
  limit            2000

  degree  files  descendants  id
       0      1            0  file:.gitignore   (.gitignore)
       0      1            0  file:AFTER.txt   (AFTER.txt)
       0      1            0  file:NOTES.txt   (NOTES.txt)
       0      1            0  file:docs/api.md   (docs/api.md)
       0      1            0  file:package.json   (package.json)
       3      1            0  file:src/cli.ts   (src/cli.ts)
       2      1            0  file:src/handler.ts   (src/handler.ts)
       0      1            0  file:src/legacy.ts   (src/legacy.ts)
       3      1            0  file:src/models.ts   (src/models.ts)
       2      1            0  file:src/report.ts   (src/report.ts)
  files and descendants are repository-wide, not page counts.

Edges — `contains` is structure; `imports` is an import statement naming the
other end. Engram never sees a call site, so there are no call edges here:
  imports   file:src/cli.ts -> file:src/handler.ts  x1  relative 95%  names handle
  imports   file:src/cli.ts -> file:src/models.ts  x1  relative 95%  names makeUser
  imports   file:src/cli.ts -> file:src/report.ts  x1  relative 95%  names report
  imports   file:src/handler.ts -> file:src/models.ts  x1  relative 95%  names User
  imports   file:src/report.ts -> file:src/models.ts  x1  relative 95%  names makeUser

This level reads no file content, so there is no derivation ledger: nothing
was derived, which is the honest statement rather than a ledger of zeros.

[… 6 lines cut: the honesty notes]

Coverage: 5 of 10 file(s) scanned for imports, from snapshot CRCRC3CA taken 2m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (2 of 2 file(s))
[exit 0]
$ engram graph --level module
Knowledge graph — the module level.
  this page        3 node(s), 0 edge(s)
  repository       3 node(s), 0 edge(s) at this level
  limit            2000

  degree  files  descendants  id
       0    107          137  mod:crates   (crates)
       0      6            7  mod:docs   (docs)
       0      6            6  mod:schema   (schema)
  files and descendants are repository-wide, not page counts.

This level reads no file content, so there is no derivation ledger: nothing
was derived, which is the honest statement rather than a ledger of zeros.

[… 6 lines cut: the honesty notes]

Coverage: 96 of 125 file(s) scanned for imports, from snapshot JAX79G74 taken 3m ago.
  no import scanner for: css (1 of 1 file(s)), gitignore (1 of 1 file(s)), html (1 of 1 file(s)), lock (1 of 1 file(s)), md (3 of 3 file(s)), mmd (5 of 5 file(s)), sql (6 of 6 file(s)), toml (11 of 11 file(s))
[exit 0]
```

`--focus` scopes to one node and its neighbourhood. The symbol level needs one. Re-run at
`6e21258`, where the focus line no longer prints a hop count at this level, because `--depth`
does not apply here (M4):

```text
$ engram graph --level symbol
engram: the symbol level needs a focus: pass `focus` with a file or module id — the symbol level of a whole repository is neither readable nor bounded
[exit 1]
$ engram graph --level symbol --focus file:src/models.ts
Knowledge graph — the symbol level.
  focus            file:src/models.ts
  this page        6 node(s), 5 edge(s)
  repository       6 node(s), 5 edge(s) at this level
  limit            2000

  degree  files  descendants  id
       1      1            0  file:src/cli.ts   (src/cli.ts)
       1      1            0  file:src/handler.ts   (src/handler.ts)
       2      1            0  file:src/models.ts   (src/models.ts)
       1      1            0  file:src/report.ts   (src/report.ts)
       2      0            0  sym:src/models.ts#User   (User)
       3      0            0  sym:src/models.ts#makeUser   (makeUser)
  files and descendants are repository-wide, not page counts.

Edges — `contains` is structure; `imports` is an import statement naming the
other end. Engram never sees a call site, so there are no call edges here:
  imports   file:src/cli.ts -> sym:src/models.ts#makeUser  x1  relative 95%  names makeUser
  imports   file:src/handler.ts -> sym:src/models.ts#User  x1  relative 95%  names User
  contains  file:src/models.ts -> sym:src/models.ts#User  x1
  contains  file:src/models.ts -> sym:src/models.ts#makeUser  x1
  imports   file:src/report.ts -> sym:src/models.ts#makeUser  x1  relative 95%  names makeUser

Derivation: 1 of 1 file(s) this answer needed were read. Complete.

[… 9 lines cut: the honesty notes]

Coverage: 5 of 9 file(s) scanned for imports, from snapshot NK87CAY2 taken 1m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (1 of 1 file(s))
[exit 0]
```

The symbol level shows `cli.ts`, `handler.ts` and `report.ts` importing names from `models.ts`.
Since the H1 fix, `architecture symbols --file src/` names the same importers (§8). A page cut by
`--limit` prints the `-- more:` line to copy (re-run at `6e21258` on the clone):

```text
$ engram graph --level symbol --focus file:crates/engramd/src/http.rs --limit 10
Knowledge graph — the symbol level.
  focus            file:crates/engramd/src/http.rs
  this page        10 node(s), 9 edge(s)
  repository       25 node(s), 24 edge(s) at this level
  limit            10
[… 40 lines cut]

-- more: engram graph --level symbol --focus file:crates/engramd/src/http.rs --limit 10 --cursor 'sym:crates/engramd/src/http.rs#check_origin'
[exit 0]
```

`--depth` is hops out from the focus, and applies only at `--level file` with a `file:` or `sym:`
focus, the one place a walk out from a start node happens. Anywhere else it is refused (M4, fixed
in `50d40e6`; it used to be accepted and ignored), and the JSON's `depth` is `null` where no walk
happens. Re-run at `6e21258`:

```text
$ engram graph --level file --focus file:src/models.ts --depth 2
Knowledge graph — the file level.
  focus            file:src/models.ts, 2 hop(s) out
  this page        4 node(s), 5 edge(s)
  repository       4 node(s), 5 edge(s) at this level
  limit            2000

  degree  files  descendants  id
       3      1            0  file:src/cli.ts   (src/cli.ts)
       2      1            0  file:src/handler.ts   (src/handler.ts)
       3      1            0  file:src/models.ts   (src/models.ts)
       2      1            0  file:src/report.ts   (src/report.ts)
  files and descendants are repository-wide, not page counts.

Edges — `contains` is structure; `imports` is an import statement naming the
other end. Engram never sees a call site, so there are no call edges here:
  imports   file:src/cli.ts -> file:src/handler.ts  x1  relative 95%  names handle
  imports   file:src/cli.ts -> file:src/models.ts  x1  relative 95%  names makeUser
  imports   file:src/cli.ts -> file:src/report.ts  x1  relative 95%  names report
  imports   file:src/handler.ts -> file:src/models.ts  x1  relative 95%  names User
  imports   file:src/report.ts -> file:src/models.ts  x1  relative 95%  names makeUser

This level reads no file content, so there is no derivation ledger: nothing
was derived, which is the honest statement rather than a ledger of zeros.

[… 6 lines cut: the honesty notes]

Coverage: 5 of 9 file(s) scanned for imports, from snapshot NK87CAY2 taken 1m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (1 of 1 file(s))
[exit 0]
$ engram graph --level repo --depth 3
engram: depth 3 applies only at the file level with a file: or sym: focus, where it bounds the walk out from that file
[exit 1]
$ engram graph --level module --depth 2
engram: depth 2 applies only at the file level with a file: or sym: focus, where it bounds the walk out from that file
[exit 1]
$ engram graph --level symbol --focus file:src/models.ts --depth 2
engram: depth 2 applies only at the file level with a file: or sym: focus, where it bounds the walk out from that file
[exit 1]
```

```text
$ engram graph --level file --format mermaid
flowchart LR
  n0[".gitignore"]
  n1["AFTER.txt"]
  n2["NOTES.txt"]
  n3["docs/api.md"]
  n4["package.json"]
  n5["src/cli.ts"]
  n6["src/handler.ts"]
  n7["src/legacy.ts"]
  n8["src/models.ts"]
  n9["src/report.ts"]
  n5 --> |imports| n6
  n5 --> |imports| n8
  n5 --> |imports| n9
  n6 --> |imports| n8
  n9 --> |imports| n8
[exit 0]
$ engram graph --format bogus
engram: unknown --format bogus; expected text, dot or mermaid
[exit 1]
```

The web UI's Knowledge Graph tab draws the same levels on a canvas. Each level is a separate
request, and zooming only changes how the loaded level is drawn. Source:
[`diagrams/graph-zoom-levels.mmd`](diagrams/graph-zoom-levels.mmd), drawn from
`crates/engramd/ui/view-graph.js` (`CAMERA_MIN_SCALE` 0.05, `CAMERA_MAX_SCALE` 8.0,
`LOD_REPO_BELOW` 0.25, `LOD_MODULE_BELOW` 0.90, `MAX_NODES_PER_FRAME` 2000, `MAX_EDGES_PER_FRAME`
4000, `MAX_LABELS_PER_FRAME` 300, `LABEL_MIN_SCALE` 0.60, `LABEL_MIN_PX` 36; `depthForScale`,
`drawSet`, `paint`, `descend`, `ascend`) and `crates/engramd/src/views/graph.rs` (`DEFAULT_LIMIT`,
`MAX_LIMIT`, `MAP_MAX_EDGES`, `EDGES_INTO_LIMIT`, `cap_edges`). `view-graph.js` also declares `LOD_FILE_BELOW = 3.00`, and nothing
reads it.

```mermaid
graph TD
    subgraph levels["levels: each one is its own GET /api/graph request"]
        REPO["repo<br/>repo:"]
        MOD["module, a directory<br/>mod:DIR"]
        FILE["file, the default<br/>file:PATH"]
        SYM["symbol<br/>sym:PATH#35;NAME<br/>needs a focus; reads blobs under the 1 000-file budget"]
        REPO -->|"descend"| MOD
        MOD -->|"descend into mod:DIR:<br/>the file level focused on it"| FILE
        FILE -->|"descend into file:PATH"| SYM
        SYM -.->|"ascend"| FILE
        FILE -.->|"ascend"| MOD
        MOD -.->|"ascend"| REPO
    end

    PAGE["one page from the daemon: up to 2 000 nodes by default, 5 000 at most;<br/>repo, module and file levels drawn from at most 20 000 import edges, totals counted from all of them;<br/>the symbol level from at most 5 000 edges into its files; reaching either cap is reported"]
    levels --> PAGE

    subgraph canvas["on the canvas, inside the loaded level: camera scale 0.05 to 8.0"]
        SCALE{"camera scale"}
        D1["below 0.25:<br/>clusters at directory depth 1"]
        D2["0.25 to below 0.90:<br/>clusters at directory depth 2"]
        LEAF{"0.90 and above:<br/>more than 2 000 nodes in view?"}
        DRAW["draw the level's own nodes"]
        UP["aggregate upward, one directory depth at a time,<br/>until it fits or depth 1 is reached"]
        SCALE --> D1
        SCALE --> D2
        SCALE --> LEAF
        LEAF -->|"no"| DRAW
        LEAF -->|"yes"| UP
        D2 -->|"more than 2 000 boxes and loose nodes in view"| UP
    end
    PAGE --> SCALE

    CLUSTER["a cluster box is labelled with its count, ×N,<br/>or 'count unavailable on a partial page'"]
    EDGES["edges are summed through the clusters;<br/>over 4 000 in a frame, the 4 000 heaviest are drawn,<br/>and the caption says how many were drawn of how many in view"]
    LABELS["labels only at scale 0.60 and above, on boxes at least 36 px wide,<br/>at most 300 per frame"]
    D1 -.- CLUSTER
    D2 -.- CLUSTER
    UP -.- CLUSTER
    canvas -.- EDGES
    canvas -.- LABELS
```

Flags: `--level repo|module|file|symbol`, `--focus file:P|mod:P|sym:P#NAME`, `--depth N` (default 1,
maximum 4, file level with a `file:` or `sym:` focus only), `--limit N` (default 2 000, maximum
5 000), `--cursor C`, `--format text|dot|mermaid`.

Limits:

- **The edge cap is stated (H2, fixed in `85b4263`).** The repo, module and file levels draw from
  at most 20 000 import edges, and the symbol level from at most 5 000 edges into its files. When a
  cap is reached, the header gains the line
  `import edges     drawn from the first 20000 (limit reached); totals count all of them` (at the
  symbol level, `importers looked up from the first 5000 edges into these files (limit reached);
  later files may have more`), and the JSON carries `edges_truncated: true` and
  `edge_limit_applied`. The repository totals at the repo, module and file levels count every edge
  even then; before the fix they were counted from the first 20 000 and did not say so. An edge
  whose endpoint has left the tree is counted on a `stale edges` line. None of the repositories in
  this guide reaches the cap; the fixes' 20 000-file perf test does (40 020 edges, `edges_truncated`
  true), and a unit test pins the printed lines.
- **L1.** The symbol level reads at most 1 000 files of its focus, always the first 1 000 in path
  order, and the cursor cannot reach the rest. Narrow `--focus` instead.

## 11. Web UI and the SSH tunnel

The daemon serves a web UI on `127.0.0.1` only, with a bearer token minted at each daemon start.
This is the local UI and it is the same in every install mode. The central server's team UI and
console are separate pages served by `engram-server`, described in [§19](#the-team-ui).
`engram ui` opens it in a browser; `--print` prints the URL instead (token replaced here):

```text
$ engram ui --print
http://127.0.0.1:56433/?token=TOKEN

The token in that URL is this daemon's; it changes when the daemon
restarts. The server listens on loopback only — to reach it from
another machine, forward the port over SSH:

  ssh -N -L 56433:127.0.0.1:56433 <user>@<host>
[exit 0]
```

The defences, checked with `curl` against that daemon (`$URL` is the printed URL, `$TOKEN` the
token):

```text
# curl -s -o /dev/null -w 'with token: %{http_code}\n' "$URL"
with token: 200
# curl -s -o /dev/null -w 'no token: %{http_code}\n' "http://127.0.0.1:56433/"
no token: 401
# curl -s -o /dev/null -w 'foreign Origin: %{http_code}\n' -H 'Origin: http://evil.example' "$URL"
foreign Origin: 403
# curl -s -o /dev/null -w 'api without bearer: %{http_code}\n' "http://127.0.0.1:56433/api/status"
api without bearer: 401
# curl -s -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:56433/api/health?dimension=trend" | head -c 300
{"health":{"dimension":"trend","hotspots":null,"ownership":null,"dead_code":null,"trend":{"buckets":[{"starts_at":1785625813,"ends_at":1786230613,"commits":0,"fix_commits":0,"files_touched":0,"bulk_commits_excluded":0},{"starts_at":1786230613,"ends_at":1786835413,"commits":0,"fix_commits":0,"files_t
# curl -s -o /dev/null -w 'POST to a view route: %{http_code}\n' -X POST -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:56433/api/arch/map"
POST to a view route: 404
```

The page takes the token from the URL; the API takes it as `Authorization: Bearer <token>`. A
`POST` to a view route is a 404 because the view routes are `GET` only. A restore through the API
needs `confirm: true`.

**From another machine,** run the `ssh -N -L` line that `engram ui --print` prints on the machine
you sit at, replacing `<user>@<host>`, then open the printed URL there. The server cannot be bound
to anything but loopback. This line was not run for this guide: no SSH server was listening on the
machine that produced these examples, and connecting to any other host was out of scope for this run.

The path a request takes through the tunnel. `PORT`, `TOKEN` and `USER@HOST` are placeholders for
what `engram ui --print` prints. Source: [`diagrams/ui-ssh-tunnel.mmd`](diagrams/ui-ssh-tunnel.mmd),
drawn from `start`, `check_origin`, `authorised` and `asset_reply` in `crates/engramd/src/http.rs`
and `ui_port` in `crates/engramd/src/server.rs`. The bind was checked with `lsof` on a scratch
daemon, which listened on `127.0.0.1` only; the tunnel itself is still unrun.

```mermaid
graph LR
    subgraph yours["the machine you sit at"]
        BROWSER["browser<br/>http://127.0.0.1:PORT/?token=TOKEN"]
        CLIENT["ssh -N -L PORT:127.0.0.1:PORT USER@HOST<br/>the line engram ui --print prints"]
    end

    subgraph host["the host running engramd"]
        SSHD["sshd"]
        UI["engramd web UI<br/>bound to 127.0.0.1:PORT only;<br/>PORT is ENGRAM_UI_PORT, or one the OS picks"]
        CHECKS["every request: a loopback Host, a loopback Origin if one is sent,<br/>and the token: ?token= for the page, Authorization: Bearer for /api/*;<br/>a new token at each daemon start"]
        UI --- CHECKS
    end

    BROWSER -->|"loopback on your machine"| CLIENT
    CLIENT ==>|"one SSH connection"| SSHD
    SSHD -->|"loopback on the host"| UI

    OTHER["any other machine"] -.->|"nothing listens on a non-loopback address"| UI
```

What the page shows: a timeline of intents as its home page, with a restore button behind a plan
and a confirmation, plus three tabs, **Architecture** (map, coupling, deps, symbols), **Code
Health** (hotspots, ownership, dead code, trend, and the blast radius of a chosen path) and
**Knowledge Graph** (the levels of §10 on a zoomable canvas, with a keyboard-navigable list beside
it). Each tab is the same answer the CLI prints, carries the same notes, and fetches only when the
tab is opened or its Refresh button is pressed. The timeline underneath keeps refreshing every
5 s. The tabs were not opened for this guide; their behaviour is from the views' verification
record and the code.

Since the review fixes, the Code Health and Architecture tabs drop an answer that arrives after you
have moved to another tab, and show a missing field as "a bug in Engram rather than an empty
result" instead of an empty measurement (M6, fixed in `dbabd01`). The Code Health tab shows the
window control only on Hotspots, Ownership and Trend, and the limit control only on Hotspots,
Ownership and Dead code (M4). Both were checked in headless Chrome by the fixes' own verification,
not for this guide. The Knowledge Graph tab has no such sequencing; M6 named the other two.

## 12. MCP for an agent

`engram mcp` is an MCP server on stdin/stdout, protocol revision `2026-07-28`, which has no
`initialize` handshake. To add it to an agent, register a stdio server with:

| Setting | Value |
|---|---|
| command | `engram` (or the full path to `target/release/engram`) |
| args | `mcp` |
| working directory | the repository; tools default to it |
| environment, optional | `ENGRAM_AGENT=<name>` to label intents; `ENGRAM_STATE_DIR` if the daemon uses a non-default one |

Where that goes depends on the agent. No agent's configuration file was tested for this guide.

Driving it by hand, one request per process:

```text
$ printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}}' | engram mcp
{"id":1,"jsonrpc":"2.0","result":{"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"engram","version":"0.1.0"}},"capabilities":{"extensions":{},"tools":{"listChanged":false}},"instructions":"Engram records what you change, grouped by intent, and can put the working tree back. Call engram_intent_begin before you start editing so the session gets a restore point. Restoring requires human approval.","resultType":"complete","serverInfo":{"name":"engram","version":"0.1.0"},"supportedVersions":["2026-07-28"]}}
[exit 0]
$ printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}' | engram mcp | python3 -c 'import json,sys; [print(t["name"], "-", t["title"]) for t in json.load(sys.stdin)["result"]["tools"]]'
engram_intent_begin - Declare an intent
engram_intent_end - Close an intent
engram_checkpoint - Snapshot now
engram_list_intents - List recent intents
engram_diff - Show what changed
engram_ack_notices - Acknowledge an Engram notice
engram_restore_plan - Preview a restore
engram_restore - Restore the working tree (requires human approval)
[exit 0]
```

An agent starts a task with `engram_intent_begin`, which also takes the restore point, and ends it
with `engram_intent_end`:

```text
$ printf '%s\n' '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"name":"engram_intent_begin","arguments":{"title":"change makeUser to trim names"}}}' | engram mcp
{"id":5,"jsonrpc":"2.0","result":{"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"engram","version":"0.1.0"}},"content":[{"text":"{\n  \"before_snapshot_id\": \"01M5R2GVWK507X9W6F1C6CBEF9\",\n  \"intent_id\": \"01M5R2GVWRDFRR22PV7G42J0GF\",\n  \"note\": \"A snapshot was taken before this intent. `engram restore --before` targets it.\",\n  \"title\": \"change makeUser to trim names\"\n}","type":"text"}],"isError":false,"resultType":"complete","structuredContent":{"before_snapshot_id":"01M5R2GVWK507X9W6F1C6CBEF9","intent_id":"01M5R2GVWRDFRR22PV7G42J0GF","note":"A snapshot was taken before this intent. `engram restore --before` targets it.","title":"change makeUser to trim names"}}}
[exit 0]
$ printf '%s\n' '{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"name":"engram_intent_end","arguments":{"intent_id":"01M5R2GVWRDFRR22PV7G42J0GF","outcome":"success"}}}' | engram mcp
{"id":6,"jsonrpc":"2.0","result":{"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"engram","version":"0.1.0"}},"content":[{"text":"{\n  \"closed\": true,\n  \"intent_id\": \"01M5R2GVWRDFRR22PV7G42J0GF\"\n}","type":"text"}],"isError":false,"resultType":"complete","structuredContent":{"closed":true,"intent_id":"01M5R2GVWRDFRR22PV7G42J0GF"}}}
[exit 0]
```

Everything written while an intent is open is attributed to it, so calling `engram_intent_end`
matters. `engram_restore` asks for human approval first; the approval is single-use, expires in two
minutes, and is bound to the exact plan. That path was not exercised for the outputs in this guide.
A later probe on the scratch repository drove it once (first call `input_required` with a
`confirm_restore` request, then an accepted retry that applied one file), which is how G6 below
was confirmed; the re-run after its fix is below.

How the agent hears about a restore it did not make, and what happens with one it did make.
Source: [`diagrams/mcp-notice-loop.mmd`](diagrams/mcp-notice-loop.mmd), drawn from `call_tool` and
`gated_restore` in `crates/engram-intent/src/mcp/server.rs` (notices ride on every successful result except
`engram_ack_notices` and the gated `engram_restore`), `take_notices` and `apply_restore` in
`crates/engram-cli/src/mcp_backend.rs`, `apply_to_tree` and `record_restore_notice` in
`crates/engramd/src/engine.rs`, and `pending`, `peek`, `acknowledge` and `MAX_DELIVERIES = 3` in
`crates/engram-store/src/notices.rs`.

```mermaid
sequenceDiagram
    participant A as agent
    participant M as engram mcp (stdio)
    participant D as engramd
    participant N as agent_notice
    actor U as You (CLI or web UI)

    A->>M: engram_intent_begin, then edits and other tool calls
    U->>D: engram restore, undo or redo, or the web UI's restore, undo, redo
    D->>D: apply it (recorded with requested_by = cli)
    D->>N: record a notice: kind restore, undo or redo, message, up to 50 paths named

    loop each later successful tool call, except engram_ack_notices and engram_restore
        A->>M: tools/call
        M->>D: the tool's own Call
        M->>D: NoticeList, consume = true
        D->>N: pending(): unacknowledged and delivered fewer than 3 times.<br/>Count this delivery, retire any that reached 3
        D-->>M: notices
        M-->>A: result, with "[engram] The user restored files …" first in the text
    end

    A->>M: engram_ack_notices(ids)
    M->>D: NoticeAck
    D->>N: acknowledged_at = now, unknown ids ignored
    M-->>A: {"acknowledged": number of ids sent}, with no notice attached

    Note over U,N: engram notices and the web UI only peek: they never spend a delivery

    opt the agent restores through MCP itself
        A->>M: engram_restore, then the approved retry
        M->>D: RestoreApply with requested_by = mcp
        D->>D: recorded as requested_by = mcp, so no notice is recorded
        M-->>A: the restore result, with no notice attached
        A->>M: next tool call
        M-->>A: its result, with no notice about the agent's own restore
    end
```

**An agent's own restore leaves it no notice (G6, fixed in `acb970b`).** `engram mcp` sends
`requested_by = mcp` with the restore, and the daemon records no notice for it. Before the fix
every restore was recorded as `cli`, so the agent's next call told it "The user restored files"
about its own restore. Re-run at `6e21258` on a fresh scratch repository: a small Python driver
held one `engram mcp` process open (approvals live in that process's memory), began an intent,
appended a line to `src/report.ts`, called `engram_restore` with `before: true`, accepted the
`confirm_restore` request on the retry, then made one more tool call. The driver's printout,
the first request's JSON cut at 300 characters:

```text
first call resultType: input_required
first call inputRequests: {"confirm_restore": {"method": "elicitation/create", "params": {"message": "Restore 1 file(s) to snapshot 01M5SX3TXDJ87C6ATVP0PV82B4: 1 write, 0 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink. Your branch, HEAD and staged changes are not touched, and this is undoable.", "mode": "form", "requestedSchem
retry applied: True | engram_notices on it: False
next call engram_notices: None
intent 01M5SX3TXHMDR706VMYMMPXPMM
```

Then, from the terminal:

```text
$ engram notices
No pending notices: no agent is owed news of a restore.
[exit 0]
$ git status --short
[exit 0]
```

The file is back to its committed content, and the `restore` row in the index reads
`requested_by = mcp`, `applied`. A restore from the CLI or the web UI still records a notice, as
§13 shows.

Limits: `engram mcp` writes only JSON-RPC to stdout. The Claude Code and Cursor session adapters
(§15) have been tested against fixtures only.

## 13. Notices

When you restore, undo or redo behind an agent's back, Engram queues a notice. It is delivered
with the agent's next tool call, repeated up to three times until the agent acknowledges it. A
restore the agent itself requested over MCP records none (G6, fixed in `acb970b`; §12 shows it).
`engram notices` looks without spending a delivery.

After the restore, undo, redo and undo in §5–§6:

```text
$ engram notices
4 notice(s) waiting to be delivered to an agent:

  7CA8K3V3  15s ago
    The user restored files in this repository since your last call. 2 file(s) on disk were rewritten and no longer match anything you did earlier. Re-read any file you are about to edit; do not re-apply edits from memory. Affected: docs/api.md, src/models.ts.
[… 14 lines cut]
A notice stops repeating once an agent acknowledges it, or after the
last delivery. Nothing here affects your files.
[exit 0]
```

The agent's next tool call carries them ahead of its answer (one long JSON line, cut here):

```text
$ printf '%s\n' '{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"name":"engram_list_intents","arguments":{"limit":1}}}' | engram mcp
{"id":7,"jsonrpc":"2.0","result":{"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"engram","version":"0.1.0"}},"content":[{"text":"[engram] The user restored files in this repository since your last call. 2 file(s) on disk were rewritten and no longer match anything you did earlier. Re-read any file you are about to edit; do not re-apply edits from memory. Affected: docs/api.md, src/models.ts.\n[engram] The user reversed a restore in this repository since your last call. 2 file(s) on disk were rewritten and no longer match anything you did earlier. Re-read any file you are about to edit; do not re-apply edits from memory. Affe
[… 6711 characters cut]
[exit 0]
```

```text
$ engram notices
4 notice(s) waiting to be delivered to an agent:

  7CA8K3V3  26s ago
[… 15 lines cut]
A notice stops repeating once an agent acknowledges it, or after the
last delivery. Nothing here affects your files.
[exit 0]
$ printf '%s\n' '{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"name":"engram_ack_notices","arguments":{"ids":["01M5R2KMCXXWEJHY9Q7CA8K3V3","01M5R2KQN78MS369VYEXQFZGFG","01M5R2KQVQND7CC147S0XWFK83","01M5R2KQYQ43A171B3QMK18P44"]}}}' | engram mcp
{"id":8,"jsonrpc":"2.0","result":{"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"engram","version":"0.1.0"}},"content":[{"text":"{\n  \"acknowledged\": 4\n}","type":"text"}],"isError":false,"resultType":"complete","structuredContent":{"acknowledged":4}}}
[exit 0]
$ engram notices
No pending notices: no agent is owed news of a restore.
[exit 0]
```

Limits: a notice only tells the agent that the files moved; it does not rewind the agent's conversation.
For Claude Code sessions, `engram rewind --conversation` writes a best-effort copy of the transcript up to a chosen
prompt into a new file (validated against fixtures only; [§21](#21-engram-rewind-and-the-conversation-fork)).
It does not change what the running agent knows.

## 14. GC and retention

Snapshots are kept by age: everything younger than 14 days; between 14 and 30 days, the first and
last snapshot of each intent plus explicit ones (checkpoints); after that, explicit ones only. Four
things are never dropped: a snapshot a restore references (undo needs it), an intent's restore point, a pinned
snapshot, and the newest snapshot. Automatic sweeping is off unless `ENGRAM_GC_INTERVAL_SECS` is
set.

The order in which one pass decides. Source: [`diagrams/retention-gc.mmd`](diagrams/retention-gc.mmd),
drawn from `Policy::default`, `Policy::conservative` and `survey` in
`crates/engram-store/src/retention.rs`, `gc` in `crates/engramd/src/engine.rs` and
`Housekeeping` in `crates/engramd/src/repo.rs`. An automatic sweep uses the conservative policy
(30 d / 90 d), never the 14 d / 30 d one above, and `--max` only logs a warning: it never drops a
snapshot the bands would keep.

```mermaid
graph TD
    MANUAL["engram gc, by hand<br/>--dry-run · --keep-days N · --thin-days N · --max N<br/>Policy::default(): hot 14 d, thin 30 d, max 5 000"]
    AUTO["automatic sweep, on the repository's watch thread<br/>off by default: ENGRAM_GC_INTERVAL_SECS unset or 0<br/>when on: Policy::conservative(), hot 30 d, thin 90 d, max 20 000"]
    SURVEY["retention::survey()<br/>every snapshot, oldest first; the first rule that matches decides"]
    MANUAL --> SURVEY
    AUTO --> SURVEY

    subgraph never["never dropped, whatever the policy or --max"]
        PIN{"pinned?"}
        RREF{"a restore's target or pre-image?"}
        IREF{"an intent.before_snapshot_id?"}
        NEWEST{"the newest snapshot?"}
    end

    SURVEY --> PIN
    PIN -->|"yes"| K1["kept: pinned"]
    PIN -->|"no"| RREF
    RREF -->|"yes"| K2["kept: referenced by a restore<br/>(undo needs it)"]
    RREF -->|"no"| IREF
    IREF -->|"yes"| K3["kept: an intent's restore point<br/>(restore --before needs it; no FK protects it)"]
    IREF -->|"no"| NEWEST
    NEWEST -->|"yes"| K4["kept: the base for the next snapshot"]
    NEWEST -->|"no"| HOT{"younger than the hot horizon?"}

    HOT -->|"yes"| K5["kept: recent"]
    HOT -->|"no"| NAMED{"checkpoint, manual or pre_intent?"}
    NAMED -->|"yes"| K6["kept: explicit"]
    NAMED -->|"no"| EDGE{"in the thin band and the first or last<br/>burst snapshot of an intent?"}
    EDGE -->|"yes"| K7["kept, counted as explicit"]
    EDGE -->|"no"| DROP["dropped: the ref, then the snapshot row;<br/>burst.snapshot_id becomes NULL"]

    DROP --> DISK["objects stay on disk until you run git gc;<br/>Engram never runs it"]
    CAP["--max / max_snapshots: if more than this survive,<br/>a warning is logged and nothing more is dropped"]
    SURVEY -.- CAP
    DRY["--dry-run: the same survey, nothing deleted"]
    SURVEY -.- DRY
```

```text
$ engram gc --dry-run
Retention preview — nothing has been deleted.
24 snapshot(s) examined, 0 would be dropped.

Kept:
      17  recent
       1  an intent's restore point
       5  referenced by a restore
       1  the base for the next snapshot

Nothing was deleted. 0 snapshot(s) would be dropped; run without --dry-run to apply.
[exit 0]
$ engram gc --dry-run --keep-days 0 --thin-days 0
Retention preview — nothing has been deleted.
24 snapshot(s) examined, 16 would be dropped.

Kept:
       1  an intent's restore point
       5  referenced by a restore
       1  explicit
[… 20 lines cut]
[exit 0]
$ engram pin 01M5R2HSSKC97DZZ8EHAK21RHR
Pinned snapshot HAK21RHR — retention will not drop it.
[exit 0]
$ engram unpin 01M5R2HSSKC97DZZ8EHAK21RHR
Unpinned snapshot HAK21RHR — it is subject to retention again.
[exit 0]
$ engram pin 01M5R2HSSKC97DZZ8EHAK21RHR
Pinned snapshot HAK21RHR — retention will not drop it.
[exit 0]
```

An interactive `gc` previews, then asks. Without a terminal it refuses (here with stdin from
`/dev/null`); its message suggests `--yes`, which `gc` does not have (G3):

```text
# engram gc --keep-days 0 --thin-days 0 < /dev/null
Retention preview — nothing has been deleted.
24 snapshot(s) examined, 16 would be dropped.

Kept:
       1  an intent's restore point
       5  referenced by a restore
       1  pinned
       1  the base for the next snapshot
[… 18 lines cut]
Nothing was deleted. 16 snapshot(s) would be dropped; run without --dry-run to apply.

engram: Delete 16 snapshot(s)? This cannot be undone. — not a terminal, so nothing was changed. Re-run with --yes to confirm.
[exit 1]
$ engram gc --yes
error: unexpected argument '--yes' found

Usage: engram gc [OPTIONS]

For more information, try '--help'.
[exit 2]
```

A script uses `--json`, which skips the prompt. This sweep really deleted 16 snapshot refs from the
scratch repository; the four protections held, and `--max 5` did not override them:

```text
$ engram --json gc --keep-days 0 --thin-days 0 --max 5
{
  "gc": {
    "dry_run": false,
    "examined": 24,
    "dropped": 16,
    "failures": [],
    "kept": [
      {
        "reason": "an intent's restore point",
        "count": 1
      },
      {
        "reason": "referenced by a restore",
        "count": 5
      },
      {
        "reason": "pinned",
        "count": 1
      },
      {
        "reason": "the base for the next snapshot",
[… 20 lines cut]
    ],
    "note": "Dropped 16 snapshot ref(s). Their objects are now unreachable but still on disk; run `git gc` yourself if you want the space back."
  }
}
[exit 0]
$ engram snapshots
CRCRC3CA  burst           0 file(s)  3m ago  [partial, 1 omitted]
K428WVEY  pre_restore    10 file(s)  4m ago
1Y021D1S  pre_restore    10 file(s)  4m ago
9W6DAN5T  pre_restore     0 file(s)  4m ago  [incremental]
Q5RH1KEH  pre_restore     0 file(s)  4m ago  [incremental]
HAK21RHR  checkpoint      0 file(s)  5m ago  [incremental]
1C6CBEF9  pre_intent      0 file(s)  6m ago  [incremental]
JYBMQ824  pre_intent      0 file(s)  6m ago  [incremental]
[exit 0]
```

That sweep dropped the burst snapshot of "change makeUser to trim names", which is what makes the
G2 fallback in §5 reachable.

Flags: `gc --dry-run --keep-days N --thin-days N --max N`; `pin <snapshot>`; `unpin <snapshot>`.

Limits: GC drops refs and never reclaims disk (`gc --repack` is not built). `engram forget --purge`
is not built, so snapshot commits keep commits you dropped from history reachable:

```text
$ engram forget --purge
error: unrecognized subcommand 'forget'

Usage: engram [OPTIONS] <COMMAND>

For more information, try '--help'.
[exit 2]
```

## 15. Doctor, policy and adapters

```text
$ engram doctor
ok   ref backend            files
ok   content filters        none declared
ok   remote mirror          no mirror refspec on origin
ok   unresolved restores    none
ok   watcher                running

No problems found.
[exit 0]
```

`policy explain` says why a path is or is not captured. `.env` here contains `EXAMPLE=1`:

```text
$ engram policy explain .env
.env
  refused: builtin rule `builtin:file:.env` (cannot be disabled)
[exit 0]
$ engram policy explain src/models.ts
src/models.ts
  captured: tracked by git
[exit 0]
$ engram policy explain node_modules/x.js
engram: /private/tmp/engram-docs/scratch/node_modules/x.js: No such file or directory (os error 2)
[exit 1]
```

The refusal shows in the snapshot list as `partial, 1 omitted`:

```text
$ engram snapshots --limit 1
CRCRC3CA  burst           0 file(s)  4m ago  [partial, 1 omitted]
[exit 0]
```

`policy explain` needs the path to exist. `policy show`, to print the whole effective policy, is
not built.

`engram adapters` reads Claude Code and Cursor session logs, when present, into intents:

```text
$ engram adapters
claude_code
  unavailable  not present: /Users/mbalaci/.claude/projects does not exist; Claude Code has not run on this machine
cursor
  unavailable  not present: Cursor's user-data directory was not found; Cursor is not installed here
No agent session logs were found. Engram still records everything it
watches; sessions declared over MCP are unaffected by this.
[exit 0]
```

## 16. Stopping and cleaning up

```text
$ engram detach
Stopped watching.
[exit 0]
$ engram status
No repositories attached.

Run `engram init` inside a git repository to start watching it.
[exit 0]
$ engram stop
Daemon stopped.
[exit 0]
$ pgrep -x engramd
[exit 1]
$ ls /tmp/engram-docs/state-scratch
daemon.lock
engram.db
engram.db-shm
engram.db-wal
engramd.log
ui.addr
ui.token
[exit 0]
```

What stays behind: the state directory (index, log, last UI address and token) and the
`refs/engram/*` refs and their objects inside each repository's `.git`:

```text
$ git for-each-ref '--format=%(refname)' refs/engram
refs/engram/snapshot/01M5R30DTSPJ686B8KJAX79G74
[exit 0]
```

## 17. Command reference

Checked against `engram --help` and `engram <command> --help` from a debug build of `c787f5e`
(2026-10-28) as well as `crates/engram-cli/src/main.rs`. Global: `--json`, `--repo <path>`.
The `run`, `rewind` and `show --args` rows were checked against `engram run --help`, `engram rewind --help` and
`engram show --help` from the release binary built from `a4066ba`.

| Command | Arguments and flags | Section |
|---|---|---|
| `init`, `detach`, `status`, `doctor`, `stop` | — | §1, §15, §16 |
| `list` | `--limit N`, `--cursor C` | §2 |
| `snapshots` | `--limit N` | §2 |
| `checkpoint` | `-m`/`--message <text>` | §3 |
| `diff` | `<id>`, `--vs <id>`, `--path <path>`, `--stat` | §4 |
| `restore` | `<id>`, `--before`, `--paths <path>` (repeat), `--dry-run`, `--yes`/`-y`, `--force` | §5 |
| `undo`, `redo` | — | §6 |
| `run` | `--agent <name>`, `--label <text>`, `--record-args`, `-q`/`--quiet`, then `--` and the command | §20 |
| `show` | `<intent>`, `--args` (for a run started with `--record-args`) | §2, §20 |
| `rewind` | `--session <id>`, `--to <prompt id>`, `--code`/`--conversation`/`--both`, `--yes`/`-y`, `--dry-run`, `--limit N` | §21 |
| `blast-radius` | `[<id>]`, `--paths <path>` (repeat), `--limit N`, `--format text\|dot\|mermaid` | §7 |
| `architecture map` | `--scope files\|communities`, `--limit N`, `--format text\|dot\|mermaid` | §8 |
| `architecture coupling` | `--limit N`, `--format text\|dot\|mermaid` | §8 |
| `architecture deps` | `--kind runtime\|dev\|build\|optional\|peer`, `--manifest <path>`, `--format text` | §8 |
| `architecture symbols` | `--kind K`, `--file <substring>`, `--symbol <name>`, `--limit N`, `--cursor C`, `--format text` | §8 |
| `health` | `--hotspots\|--ownership\|--dead-code\|--trend`, `--lens L`, `--window DAYS`, `--limit N`, `--format text\|dot\|mermaid` | §9 |
| `graph` | `--level repo\|module\|file\|symbol`, `--focus ID`, `--depth N`, `--limit N`, `--cursor C`, `--format text\|dot\|mermaid` | §10 |
| `ui` | `--print` | §11 |
| `mcp` | — | §12 |
| `notices` | — | §13 |
| `gc` | `--dry-run`, `--keep-days N`, `--thin-days N`, `--max N` | §14 |
| `pin`, `unpin` | `<snapshot>` | §14 |
| `policy explain` | `<path>` | §15 |
| `adapters` | — | §15 |
| `engramd` | `--version`/`-V`, `--help`/`-h`, or nothing | §0 |
| `install` | `--mode local\|client\|server`, `--prefix DIR`, `--state-dir DIR`, `--service`/`--no-service`, `--server-url URL`, `--device-name N`, `--ca-bundle PEM`, `--enroll PATH` (repeat), `--no-prompts`, `--no-browser`, `--yes`, `--dry-run` (added with the centralized tier) | §19 |
| `login` | `<url>`, `--device-name N`, `--ca-bundle PEM`, `--no-browser` | §19 |
| `logout` | — | §19 |
| `sync enable` | `--no-prompts`, `--display-name N` | §19 |
| `sync disable`, `sync status` | — (`status` also `--json`) | §19 |
| `sync prompts` | `include\|exclude` | §19 |
| `sync dead-letters` | `--clear`, `--yes` | §19 |

The server binary has four subcommands (`engram-server --help`): `serve [--config PATH]`,
`migrate [--config PATH]`, `check-config [--config PATH]` and `install [flags]`, plus `--version`
and `--help`. `engram-server install` takes `--config PATH`, `--prefix DIR`, `--service-user NAME`,
`--db-name NAME`, `--db-user NAME`, `--install-postgres`, `--listen ADDR`, `--public-url URL`,
`--github-client-id ID`, `--github-client-secret-stdin`, `--github-allowed-org ORG` (repeat),
`--bootstrap-admin SPEC` (repeat), `--yes` and `--dry-run`; it runs on Linux, as root. §19 has them in use.

Not built: `extract`, `forget --purge`, `search`, `policy show`, `watch`, `gc --repack`.

## 18. The scratch repository script

The synthetic repository used above was built with this script. `gcommit`, defined on its second
line, stages everything and commits with the given author name, email and message. Synthetic
code, synthetic authors, `.invalid` email addresses:

```sh
# Builds the synthetic scratch repository. Synthetic code, synthetic authors.
gcommit() { git add -A; git -c user.name="$1" -c user.email="$2" commit -q -m "$3"; }
S=/tmp/engram-docs/scratch
mkdir -p "$S/src" "$S/docs"; cd "$S" && git init -q -b main
cat > package.json <<'EOF'
{ "name": "scratch", "version": "0.1.0", "bin": { "scratch": "src/cli.ts" },
  "dependencies": { "left-pad": "1.3.0" }, "devDependencies": { "typescript": "^5.4.0" } }
EOF
cat > src/models.ts <<'EOF'
export class User { constructor(public name: string) {} }
export function makeUser(name: string): User { return new User(name); }
EOF
cat > src/handler.ts <<'EOF'
import { User } from "./models";
export function handle(u: User): string { return "hello " + u.name; }
EOF
cat > src/report.ts <<'EOF'
import { makeUser } from "./models";
export function report(): string { return makeUser("report").name; }
EOF
cat > src/cli.ts <<'EOF'
import { handle } from "./handler";
import { report } from "./report";
import { makeUser } from "./models";
console.log(handle(makeUser("cli")), report());
EOF
echo 'export function oldThing(): number { return 1; }' > src/legacy.ts
echo '# API' > docs/api.md; echo 'node_modules/' > .gitignore
gcommit "Dev A" a@example.invalid "initial layout"
echo '// tidy' >> src/models.ts;  gcommit "Dev A" a@example.invalid "tidy models"
echo '// guard' >> src/models.ts; gcommit "Dev B" b@example.invalid "fix: guard empty names"
echo '// copy' >> src/handler.ts; gcommit "Dev B" b@example.invalid "reword greeting"
echo '// edge' >> src/models.ts;  gcommit "Dev C" c@example.invalid "fix: trim names before use"
echo '// more' >> src/report.ts;  gcommit "Dev A" a@example.invalid "report: add header"
```

Then, with `ENGRAM_STATE_DIR` pointing at a scratch directory: `engram init`, three bursts of
`echo "// rev $i" >> src/handler.ts; echo "rev $i" >> docs/api.md; sleep 3`, two MCP sessions as
in §12 (one appending a line to `src/report.ts`, one changing `makeUser` to trim and appending to
`docs/api.md`), then `echo "my own notes, nothing to do with the agent" > NOTES.txt`. The full
command-by-command record is kept with the documentation work, outside the repository.

The re-runs at `6e21258` used the same script and steps for the scratch repository, each small
repository below with its own `ENGRAM_STATE_DIR`, and `engram init` in each:

- **No recorded paths (§5):** the script, then `engram_intent_begin` and `engram_intent_end` over
  MCP with nothing in between, a 2 s pause, and `echo "written after the intent closed" > LATER.txt`.
- **Agent restore (§12):** the script, then the Python driver described in §12.
- **No commits (§9):** `git init -b main` and two uncommitted files,
  `src/a.ts` (`import { b } from "./b"; export const a = b;`) and `src/b.ts`
  (`export const b = 1;`).
- **Broken manifest (§9):** a committed `package.json` containing only `{"bin": {"t": "tool.js"`,
  plus `tool.js` and `lib.js`, one line each.
- **1 100 files (§8, §10):** `for i in $(seq -w 0 1099); do echo "pub fn f$i() {}" > "src/m$i.rs"; done`,
  committed.

## 19. The centralized tier

An optional central server shares metadata about what agents did across a team: a team timeline,
risky files across repositories, and a management console. It is chosen at install time.
Capture, restore and undo stay local and never need the network.
[README, The centralized tier](../README.md#the-centralized-tier) has the architecture diagram.

**Where the outputs come from.** This section was written with the debug binaries built from the
centralized-tier branch (`feature/central-server` at `4c78fb2`), not with the release binaries
of the sections above. Each run used a scratch prefix and state
directory under `/tmp`, and client mode ran against a scratch `engram-server` on
`127.0.0.1:18480`, with a mock OIDC provider standing in for company SSO and
`ENGRAM_SYNC_FAST_TIMERS=1` so that pushes and probes happen within seconds. The identity
`oidc:mock:carol` is that mock provider's. The last subsection,
[Example: a real server and client install on one Linux host](#example-a-real-server-and-client-install-on-one-linux-host),
is different: it is the test deployment on an Ubuntu 24.04 host with the release binaries, the
normal timers and a real local OIDC provider.

### Install modes

| Mode | Command | What it sets up |
|---|---|---|
| `local` | `engram install --mode local` | `engram` and `engramd`, nothing synced |
| `client` | `engram install --mode client --server-url URL [--enroll PATH]...` | `local`, then a device login to the server, then each `--enroll` repository opted in |
| `server` | `engram install --mode server [flags]` | hands the flags to `engram-server install` (Linux, as root) |

Flags of `engram install`: `--prefix DIR` (default `/usr/local/bin` as root, else
`~/.local/bin`), `--state-dir DIR` (default `ENGRAM_STATE_DIR`, else the platform default),
`--service` or `--no-service` (default: a service when systemd or launchd is present),
`--server-url URL`, `--device-name NAME`, `--ca-bundle PATH`, `--enroll PATH` (repeat),
`--no-prompts` (enrolled repositories send no prompt text), `--no-browser`, `--yes` (do not ask
before applying), `--dry-run` (print the plan, change nothing). Unpack the binaries into one
directory and run the installer from there: it copies `engram` and `engramd` from beside itself.

**Local.** A first run, then the same command again, on a Mac:

```text
$ engram install --mode local --prefix $S/bin --state-dir $S/state --no-service --yes
[1/3] stop engramd if running (because /tmp/engram-inst-CmpM/bin/engram, /tmp/engram-inst-CmpM/bin/engramd change)
      skipped: engramd is not running
[2/3] copy /Users/mbalaci/AI_projects/engram/.worktrees/central-server/target/debug/engram -> /tmp/engram-inst-CmpM/bin/engram (0755)
[3/3] copy /Users/mbalaci/AI_projects/engram/.worktrees/central-server/target/debug/engramd -> /tmp/engram-inst-CmpM/bin/engramd (0755)
Installed: engram and engramd in /tmp/engram-inst-CmpM/bin, state in /tmp/engram-inst-CmpM/state.
/tmp/engram-inst-CmpM/bin is not on PATH; add it, or run /tmp/engram-inst-CmpM/bin/engram.
exit=0
$ engram install --mode local --prefix $S/bin --state-dir $S/state --no-service --yes
Nothing to do: engram is already installed as asked (binaries in /tmp/engram-inst-CmpM/bin, state in /tmp/engram-inst-CmpM/state).
exit=0
```

The stop is planned because the binaries change, and decided when it runs: no daemon was
listening, so nothing was stopped. When one is, the installer asks it to shut down (what
`engram stop` does) and waits up to 30 s; if it is still answering, the run stops with "engramd
did not stop; nothing was replaced". It never sends a signal.

**As a service.** `--service --dry-run` prints the launch agent it would write on macOS, and
changes nothing (the plist is cut here; it passes `plutil -lint`):

```text
$ engram install --mode local --prefix $S/bin --state-dir $S/state --service --dry-run
engram install --mode local (dry run: nothing is changed)
  binaries:  /tmp/engram-inst-CmpM/bin
  state:     /tmp/engram-inst-CmpM/state
  service:   launchd

 1. stop engramd if running (because /Users/mbalaci/Library/LaunchAgents/dev.engram.engramd.plist changes)
 2. write /Users/mbalaci/Library/LaunchAgents/dev.engram.engramd.plist (0644)
      | <?xml version="1.0" encoding="UTF-8"?>
[… 31 lines cut]
 3. write /tmp/engram-inst-CmpM/state/service.json (0600)
      | {"manager":"launchd","unit":"dev.engram.engramd"}
 4. run: launchctl enable gui/504/dev.engram.engramd
 5. run: launchctl bootstrap gui/504 /Users/mbalaci/Library/LaunchAgents/dev.engram.engramd.plist
 6. run: launchctl kickstart gui/504/dev.engram.engramd (unless engramd is already answering)
 7. check that engramd answers on /tmp/engram-inst-CmpM/state/daemon.sock
```

On Linux the same flag writes `engramd@<user>.service` with a drop-in naming the state directory
(as root), or `~/.config/systemd/user/engramd.service` (as a user). Every unit sets
`ENGRAM_IDLE_TIMEOUT_SECS=0` and stops the daemon with `engram stop`. `service.json` tells `engram`
to start the daemon through the service manager rather than forking one. Under systemd the
daemon's log is in the journal (`journalctl -u engramd@<user>`), not in `engramd.log`.

**Client.** The dry run first, then the install. The installer prints the device-login code and
waits; carol approved it in her browser at `/device`, signed in through the mock provider:

```text
$ engram install --mode client --server-url http://127.0.0.1:18480 --enroll $REPO --device-name carol-laptop --prefix $BIN --state-dir $STATE --no-service --no-browser --yes --dry-run
engram install --mode client (dry run: nothing is changed)
  binaries:  /tmp/engram-carol-bin-tzFXt5/bin
  state:     /tmp/engram-carol-state-Jrs4Vm
  service:   none (engram starts engramd when needed)

 1. stop engramd if running (because /tmp/engram-carol-bin-tzFXt5/bin/engram, /tmp/engram-carol-bin-tzFXt5/bin/engramd change)
 2. copy /Users/mbalaci/AI_projects/engram/.worktrees/central-server/target/debug/engram -> /tmp/engram-carol-bin-tzFXt5/bin/engram (0755)
 3. copy /Users/mbalaci/AI_projects/engram/.worktrees/central-server/target/debug/engramd -> /tmp/engram-carol-bin-tzFXt5/bin/engramd (0755)
 4. device login to http://127.0.0.1:18480 (the URL is validated by the daemon at login)
 5. enroll /private/tmp/engram-carol-repo-lGEENu: attach it and enable sync (prompt text included, redacted)
$ engram install --mode client --server-url http://127.0.0.1:18480 --enroll $REPO --device-name carol-laptop --prefix $BIN --state-dir $STATE --no-service --no-browser --yes
[1/5] stop engramd if running (because /tmp/engram-carol-bin-tzFXt5/bin/engram, /tmp/engram-carol-bin-tzFXt5/bin/engramd change)
      skipped: engramd is not running
[2/5] copy /Users/mbalaci/AI_projects/engram/.worktrees/central-server/target/debug/engram -> /tmp/engram-carol-bin-tzFXt5/bin/engram (0755)
[3/5] copy /Users/mbalaci/AI_projects/engram/.worktrees/central-server/target/debug/engramd -> /tmp/engram-carol-bin-tzFXt5/bin/engramd (0755)
[4/5] device login to http://127.0.0.1:18480 (the URL is validated by the daemon at login)
To sign this device in to http://127.0.0.1:18480, open

  http://localhost:18480/device

and enter the code   HPZW-WMGX

Waiting for approval…

Signed in as oidc:mock:carol on http://127.0.0.1:18480. If that is not you, run 'engram logout' now.

Nothing is sent until you opt a repository in: `engram sync enable`.
[5/5] enroll /private/tmp/engram-carol-repo-lGEENu: attach it and enable sync (prompt text included, redacted)
      Sync enabled for engram-carol-repo-lGEENu (prompts include). Only events from now on are sent.

Installed: engram and engramd in /tmp/engram-carol-bin-tzFXt5/bin, state in /tmp/engram-carol-state-Jrs4Vm.
/tmp/engram-carol-bin-tzFXt5/bin is not on PATH; add it, or run /tmp/engram-carol-bin-tzFXt5/bin/engram.
```

The same command again, once signed in and enrolled:

```text
$ engram install --mode client --server-url http://127.0.0.1:18480 --enroll $REPO --device-name carol-laptop --prefix $BIN --state-dir $STATE --no-service --no-browser --yes
Nothing to do: engram is already installed as asked (binaries in /tmp/engram-carol-bin-tzFXt5/bin, state in /tmp/engram-carol-state-Jrs4Vm).
```

Without `--server-url`, `--mode client` asks for it on a terminal; with `--yes` it refuses:

```text
$ engram install --mode client --prefix $S/bin --state-dir $S/state --no-service --yes   # no --server-url
engram: --mode client needs --server-url URL
exit=1
```

**Back to local.** `--mode local` on a client machine signs it out: the queued events and the
device token are deleted, and the opt-ins are kept switched off:

```text
$ engram install --mode local --prefix $BIN --state-dir $STATE --no-service --yes
[1/1] switch the daemon to local mode if it is a client (engram logout: deletes queued events and the device token)
      Signed out. This machine is in local mode; nothing further leaves it. Deleted 1 queued event(s) that had not reached the server.

Installed: engram and engramd in /tmp/engram-carol-bin-tzFXt5/bin, state in /tmp/engram-carol-state-Jrs4Vm.
/tmp/engram-carol-bin-tzFXt5/bin is not on PATH; add it, or run /tmp/engram-carol-bin-tzFXt5/bin/engram.
$ engram sync status
mode         local (nothing leaves this machine)
last server  http://127.0.0.1:18480 (signed out)

Run `engram login <server-url>` to sync metadata of opted-in repositories.
```

**Server.** `engram install --mode server` runs `engram-server install` from the same directory
with the remaining flags. It needs Linux and root, so on a Mac it stops before doing anything,
and it never takes the GitHub client secret from the command line:

```text
$ engram install --mode server --dry-run --github-client-id Iv1.example
engram-server install: the server installer runs on Linux only
exit=1
$ engram-server install --github-client-secret s3cret
engram-server install: the GitHub client secret is never taken from argv: use --github-client-secret-stdin or ENGRAM_SERVER_GITHUB_CLIENT_SECRET
usage: engram-server install [--config PATH] [--prefix DIR]
    [--service-user NAME] [--db-name NAME] [--db-user NAME] [--install-postgres]
    [--listen ADDR] [--public-url URL]
    [--github-client-id ID] [--github-client-secret-stdin] [--github-allowed-org ORG]...
    [--bootstrap-admin SPEC]... [--yes] [--dry-run]

Linux only, as root. The GitHub client secret is read from stdin with
--github-client-secret-stdin, or from ENGRAM_SERVER_GITHUB_CLIENT_SECRET; never from argv.
exit=2
```

On a Linux host it checks for `systemctl`, installs Postgres with `--install-postgres`
(`apt-get install -y postgresql`), refuses a Postgres whose `listen_addresses` is anything but
`localhost`, `127.0.0.1` or `::1`, creates the system user `engram`, the role and the database,
copies `engram-server`, writes `/etc/engram/server.toml` (0600, owned by `engram`; a re-run
changes only the keys its flags name, and `--dry-run` lists them as `key: old → new` with secrets
shown as `(redacted)`), runs the migrations as `engram`, installs `engram-server.service`, starts
it, and waits up to 20 s for `/healthz`. It ends by printing the UI URL and the callback URLs to
register with the identity providers (`<public_url>/auth/github/callback` and
`<public_url>/auth/oidc/<id>/callback`). The first run on a real host, with its output, is in
[Example: a real server and client install on one Linux host](#example-a-real-server-and-client-install-on-one-linux-host).

### Sign-in providers: GitHub and company SSO

The server can offer GitHub, company SSO through OpenID Connect, or both at once. The login page
shows one button per configured provider ("Sign in with GitHub", "Sign in with Company SSO") and
none for a provider that is not configured; users pick one. With no provider configured the page
says "No sign-in provider is configured." Both live in `/etc/engram/server.toml` (0600, owned by
the service user), and a change takes effect at `systemctl restart engram-server`.

**GitHub.** Create an OAuth App on GitHub with the Authorization callback URL
`<public_url>/auth/github/callback`, then let the installer write the keys; the secret is read
from stdin, never from the command line:

```text
# engram-server install --github-client-id <client id> --github-client-secret-stdin --bootstrap-admin github-id:<your numeric GitHub id>
```

That gives this table (`allowed_orgs`, `oauth_base` and `api_base` are optional; the bases are
for GitHub Enterprise Server):

```toml
[github]
client_id = "<client id>"
client_secret = "<secret>"          # or ENGRAM_SERVER_GITHUB_CLIENT_SECRET
allowed_orgs = []                   # non-empty: only active members of one of these orgs may sign in
```

**Company SSO (OIDC).** Register an application at the provider (Okta, Entra ID, Google
Workspace, Keycloak) with the redirect URI `<public_url>/auth/oidc/<id>/callback`, using an `id`
you choose. Then add an `[[oidc]]` table to `server.toml` and restart. Every installer-written
`server.toml` ends with this block commented out, so adding a provider means uncommenting it and
filling it in:

```toml
[[oidc]]
id = "company"                  # 1-32 of a-z, 0-9, -; part of the callback URL
display_name = "Company SSO"    # the button says "Sign in with <display_name>" (default: id)
discovery_url = "https://sso.example.com/.well-known/openid-configuration"
client_id = "..."
client_secret = "..."           # or ENGRAM_SERVER_OIDC_COMPANY_CLIENT_SECRET (id upper-cased, - as _)
scopes = ["openid", "email", "profile"]   # the default; must include openid
```

Repeat the table with another `id` for a second provider. `discovery_url` must be `https` (or
`http` on a loopback host: `localhost`, `127.0.0.1`, `::1`) and end in
`/.well-known/openid-configuration`; the issuer is the part before it. The server contacts the
provider at the first sign-in, not at start, so a provider that is down does not stop the server.
`engram-server check-config --config /etc/engram/server.toml` (as the service user) prints
`providers: github, oidc:company` when the file is right. In the `[provisioning]` table,
`auto_approve_email_domains = ["example.com"]` activates accounts whose verified OIDC email is
in one of those domains, and `bootstrap_admins` also accepts `oidc:<id>:sub:<sub>` and
`oidc:<id>:email:<email>`. The installer rewrites `server.toml` when its flags change a key, and
the rewrite drops comments you added (the `[[oidc]]` example is written again), but it keeps
every `[[oidc]]` table.

**One person, two providers.** An account belongs to one provider identity: GitHub's numeric
user id, or the OIDC provider's issuer and subject. Accounts are never linked by email. Someone
who signs in through GitHub and then through company SSO gets two accounts. The second is
pending unless an auto-approve rule matches it. Each account has its own devices, events and team
memberships. There is no merge. To keep one account, the admin approves the account to keep, adds
it to the teams, and disables the other in the console (Users → Disable). That signs the other
account out and stops its devices from syncing; its events stay in the timeline under that
account. Ask people to use one provider, and say which one, to avoid duplicates in the first
place.

### `engram login` and `engram logout`

`engram login URL [--device-name NAME] [--ca-bundle PEM] [--no-browser]` is the device login the
client installer runs. The server URL must be `https://`, or `http://` to this machine only. The
code is approved at `/device` on the server by someone signed in there; the printed identity is
the account that approved it:

```text
To sign this device in to http://127.0.0.1:18480, open

  http://localhost:18480/device

and enter the code   HPZW-WMGX

Waiting for approval…

Signed in as oidc:mock:carol on http://127.0.0.1:18480. If that is not you, run 'engram logout' now.

Nothing is sent until you opt a repository in: `engram sync enable`.
```

While signed in to one server, a login to a different one is refused before it is contacted:
"already signed in to <A> as <identity>; run `engram logout` first". Switching servers is
`engram logout`, then `engram login`. A login to the same server again (after a rejected token,
say) keeps the queue and the opt-ins. `engram logout` deletes every queued event and the device
token, revokes the device on the server when it can reach it, and prints how many queued events
were dropped: "Deleted N queued event(s) that had not reached the server."

### `engram sync`

Sync is opt-in per repository, and only events after the opt-in are sent.

Engram never sends file contents, diffs or snapshot objects. Prompt text, intent titles and
checkpoint labels are sent as written, with secret-shaped tokens redacted, so code that you or an
agent pasted into a prompt is included unless the repository excludes prompts
(`engram sync prompts exclude`, or `[sync] prompts = "exclude"` in a committed `engram.toml`).

| Command | Effect |
|---|---|
| `engram sync enable [--no-prompts] [--display-name N]` | Opt this repository in. The name defaults to the directory name; `--no-prompts` withholds titles, prompt bodies and checkpoint labels |
| `engram sync disable` | Opt out and delete what is queued for this repository |
| `engram sync prompts include\|exclude` | Change whether prompt text is sent; exclusion also applies to what is already queued |
| `engram sync status [--json]` | Mode, server, identity, device state, queue, last push, last error, and each repository |
| `engram sync dead-letters [--clear] [--yes]` | Events the server refused for good, newest first; `--clear` removes them from the outbox |

From the scratch server, after an opt-in:

```text
$ engram sync enable --display-name alice-service
Sync enabled for alice-service.
```

and after a checkpoint was pushed:

```text
$ engram sync status
mode         client
server       http://127.0.0.1:18480
signed in as oidc:mock:carol (device carol-laptop)
device       ok
sync thread  running
queued       0 event(s)
last push    just now

engram-carol-repo-lGEENu
  path       /private/tmp/engram-carol-repo-lGEENu
  sync       on
  prompts    included, secrets redacted
  queued     0
```

A committed `engram.toml` can decide for everyone who clones the repository: `[sync] allow =
false` keeps it from being synced at all, and `[sync] prompts = "exclude"` keeps prompt text out
whatever the local setting says. The file must be a regular file (not a symlink) of at most
64 KiB; one Engram cannot read is treated as "not allowed".

Offline, events wait in the outbox and are sent when the server answers again, in order and once;
a push whose answer was lost is sent again and acknowledged as a duplicate. A very large burst
(more than 1 000 paths, or an event over 256 KiB) is sent with its file list cut short and marked
`files_truncated`; the team UI shows "list truncated" on that burst. Detail is lost, never the
event.

### "Device rejected": the two cases

`engram sync status` and `engram doctor` say "device rejected" in two different situations, with
different remedies.

**The account was disabled, is still pending, or was made a viewer** (the server answers 403).
The token is kept, pushing pauses, events keep queueing, and Engram asks the server once an hour
whether the account may push again. Ask an admin; pushing resumes within an hour of the account
being enabled again, with no new login. From the scratch run, after the admin disabled carol in
the console:

```text
$ engram sync status
mode         client
server       http://127.0.0.1:18480
signed in as oidc:mock:carol (device carol-laptop)
device       device rejected
sync thread  running
queued       1 event(s), oldest just now
last push    just now
last error   device rejected: the server refused this device's user (disabled, pending or viewer); ask an admin, or run engram login

engram-carol-repo-lGEENu
  path       /private/tmp/engram-carol-repo-lGEENu
  sync       on
  prompts    included, secrets redacted
  queued     1
$ engram doctor
ok   ref backend            files
ok   content filters        none declared
ok   remote mirror          no mirror refspec on origin
ok   unresolved restores    none
ok   watcher                running
warn sync device            device rejected: the server refused this device's user (disabled, pending or viewer); ask an admin, or run engram login
ok   sync server            last attempt: device rejected: the server refused this device's user (disabled, pending or viewer); ask an admin, or run engram login
ok   sync backlog           1 event(s) waiting
ok   sync dead letters      none

Some checks need attention. Nothing above stops Engram working.
```

After the admin enabled her again, the next probe succeeded and the queue drained
(`device ok`, `queued 0 event(s)`). With the fast test timers that took seconds; with the normal
timers it takes up to an hour.

**The device was revoked, or its token expired** (the server answers 401). The token is no longer
valid, pushing stops, and events keep queueing until `engram login`:

```text
$ engram sync status
mode         client
server       http://127.0.0.1:18480
signed in as oidc:mock:carol (device carol-laptop)
device       device rejected
sync thread  running
queued       1 event(s), oldest just now
last push    just now
last error   device rejected: this device's token is no longer valid; run `engram login`
[… 6 lines cut]
$ engram doctor
[… 5 lines cut]
warn sync device            device rejected: this device's token is no longer valid; run `engram login`
ok   sync server            last attempt: device rejected: this device's token is no longer valid; run `engram login`
ok   sync backlog           1 event(s) waiting
ok   sync dead letters      none

Some checks need attention. Nothing above stops Engram working.
```

### The team UI

Open the server's URL and sign in with the configured provider (company SSO through OIDC, or
GitHub). A new account waits on a page that says "Your account is waiting for an administrator's
approval." until an admin approves it, unless an auto-approve rule in the server's configuration
matches it. The tabs:

- **Timeline**: intents, bursts, checkpoints, restores, undos and redos across the people you can
  see, newest first, filterable by user, repository and date range. A gap row says how many events
  a device could not queue.
- **Intent detail**: the title and prompt (or "prompt withheld"), its bursts with their paths, its
  snapshots, and its restores with the blast-radius table and when it was computed ("Blast radius
  computed 26/10/2026, 23:12:09" in the scratch run). Very long intents show up to 1 000 rows of
  each kind and say how many more there are: "8 more snapshots not shown: the page shows the
  oldest ones, up to the server's limit."
- **Risky files**: per repository, the latest hotspot summary pushed by someone you can see, with
  every factor in its own column; a factor nobody measured says "not measured", never 0. The
  header names the pusher, the time and the window ("Pushed by alice · computed 26/10/2026,
  23:11:58 · window 90 days"). 200 repositories per page, with Load more.
- **My devices**: your devices, with Revoke.

What you see: your own events and those of everyone who shares a team with you. In the scratch
run carol (team Blue) saw none of team Red's events, filtering her timeline to alice returned an
empty page rather than an error, and opening alice's intent said "Intent not found". Bob (team
Red) saw his own and alice's events. Admins see everyone's.

### The console

Admins get a Console tab:

- **All activity**: everyone's timeline. **User detail**: one person's activity, devices, last
  login and last push.
- **Users**: approve, change role, disable, enable, revoke a device. Every action asks first, in
  the scratch run for example "Change the role of bob from member to viewer?", "Disable carol?
  They are signed out and their devices stop syncing." and "Revoke the device “bob-laptop”? It
  stops syncing until it signs in again." The last active admin cannot be demoted or disabled:
  "Refused: this would leave the server without an active admin."
- **Teams**: create, rename, delete, add and remove members.
- **Repositories**: each repository's short key, pushers and status; disable stops pushes for it
  ("Disable alice-service? Pushes for it are refused until it is enabled.").
- **Audit log**: every login and every administrative change (user, team, device and repository
  actions), filterable by actor, action and time. It cannot be edited or deleted, not even through
  SQL. It does not record reads: opening All activity, a user's activity or the users list writes no
  row, so the log cannot say which admin looked at whose activity.

### Who can see what, and what to tell the people who push

This subsection is about the people whose work is recorded. It states what the code does; it is
not legal advice and makes no compliance claim.

- **What leaves a laptop** is the table under [`engram sync`](#engram-sync) and in the README's
  [What is synced](../README.md#what-is-synced-and-what-never-is). Nothing leaves in `local` mode, or in
  `client` mode for a repository you have not opted in.
- **The default sends prompt text.** A repository opted in with no other flag sends intent titles,
  prompt bodies and checkpoint labels, with secret-shaped tokens redacted. Redaction matches
  literal token prefixes; it does not detect passwords, JWTs, customer data or code pasted into a
  prompt. `--no-prompts` (at install or `sync enable`), `engram sync prompts exclude` or a
  committed `[sync] prompts = "exclude"` withholds prompt text.
- **Withholding prompts does not withhold paths.** Repository-relative paths, agent names and model
  names are still sent, and paths alone show what someone worked on.
- **Teammates read prompt text.** A member or viewer sees the full intent body, bursts, snapshots
  and restores of every user who shares a team with them, not only their own. A user in no team
  sees only their own events. Repositories are not a boundary. Admins see everything.
- **Nothing is deleted.** The server has no retention and no per-user or per-repository purge.
  `engram sync disable` and `engram logout` delete what is still queued on the laptop; they do not
  delete what the server already holds. Disabling a repository in the console stops new events only.
- **Admin reads are not audited** (see the console above).
- **The console shows metadata, not files.** It cannot show file contents or diffs, because they are
  never sent. It shows which paths changed, when, under which intent and prompt, and by whom.
- **Open decisions, for the project owner and the organisation, not settled by the software:**
  whether employees are told before the console is enabled for them and how; whether the prompt
  default should be `exclude`; who may see prompt text; whether console reads are audited; how long
  the server keeps data. If an employer mandates the install, the opt-in is the employer's decision.

### Example: a real server and client install on one Linux host

This is the test deployment of 27 and 28 October 2026 (host clock UTC), on Ubuntu 24.04.5,
x86_64. The release binaries were cross-built on a Mac with
`cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.39`: `engram` and `engramd` from
`fef7c07`, `engram-server` from `959e35d` (`engram-server --version` prints `features: none`).
The server and the client run on the same host. The server listens on `127.0.0.1:8480` only,
with TLS off, and a browser reaches it through an SSH tunnel. Every `engram` call that was not
meant to touch the live index ran with `ENGRAM_STATE_DIR` set to a fresh `mktemp -d`.

**Server mode.** Postgres 16 was already installed from the Ubuntu packages, bound to
localhost, so `--install-postgres` was not needed. The dry run (same command with `--dry-run`)
printed the same 11 steps. The run, as root, from the directory the binaries were unpacked into
(two lines are shortened where they show `...`):

```text
# ENGRAM_STATE_DIR=$S ./engram install --mode server --listen 127.0.0.1:8480 --public-url http://localhost:8480 --yes
[1/11] create system user engram: useradd --system --home-dir /var/lib/engram-server --shell /usr/sbin/nologin engram
[2/11] create Postgres role engram (LOGIN, no superuser, no createdb)
[3/11] create database engram owned by engram: createdb -O engram engram
[4/11] copy /root/engram-central-20261027-1113/engram-server -> /usr/local/bin/engram-server (0755 root)
[5/11] directory /etc/engram (0750 root:engram)
[6/11] write /etc/engram/server.toml (0600 engram:engram)
[7/11] migrate: runuser -u engram -- /usr/local/bin/engram-server migrate --config /etc/engram/server.toml
... INFO engram_server::db::migrate: applied migration version=1 name="init"
database at schema version 1
[8/11] write /etc/systemd/system/engram-server.service (0644)
[9/11] run: systemctl daemon-reload
[10/11] run: systemctl enable --now engram-server.service (...)
Created symlink /etc/systemd/system/multi-user.target.wants/engram-server.service -> /etc/systemd/system/engram-server.service.
[11/11] wait up to 20 s for GET /healthz to answer 200
      GET http://127.0.0.1:8480/healthz: 200
```

Postgres authenticates the `engram` role by peer authentication over the Unix socket, so no
database password exists anywhere. The role is not a superuser and cannot create databases or
roles. Upgrading to a newer `engram-server` was `engram-server install --yes` run from the new
binary's directory: 4 steps (copy the binary, migrate, which was a no-op at version 1, restart,
wait for `/healthz`). Re-running it with only `--bootstrap-admin github-id:9979225` changed one
key, which its dry run listed as `provisioning.bootstrap_admins: (unset) → ["github-id:9979225"]`,
and wrote the commented-out `[[oidc]]` example at the end of the file.
A GitHub client id without a secret is refused before anything changes:
`--github-client-id <id> --dry-run` alone answers "github.client_secret is missing".

What the host looked like afterwards:

| Check | Command | Result |
|---|---|---|
| service | `systemctl status engram-server` | active (running), enabled; runs as user and group `engram` |
| listeners | `ss -ltnp` | `127.0.0.1:8480` (engram-server); Postgres `127.0.0.1:5432` and `[::1]:5432` |
| health | `GET http://127.0.0.1:8480/healthz` | `200 {"ok":true}` |
| config | `runuser -u engram -- engram-server check-config --config /etc/engram/server.toml` | `ok (listen 127.0.0.1:8480, public_url http://localhost:8480, tls off, providers: none)` |
| modes | `stat` | `/etc/engram` 750 root:engram; `server.toml` 600 engram:engram |
| login page | `GET /login` with `Host: localhost:8480` | no sign-in button, "No sign-in provider is configured." |

The unit sets `User=engram`, `UMask=0077`, `NoNewPrivileges`, `ProtectSystem=strict`,
`ProtectHome`, `PrivateTmp`, `PrivateDevices`, an empty `CapabilityBoundingSet=`,
`MemoryDenyWriteExecute`, `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6`,
`ReadOnlyPaths=/etc/engram` and `After=network.target postgresql.service`.

**A sign-in provider.** GitHub was not configured in this deployment. To give the server
named local users, a local OpenID Connect provider ([Dex](https://dexidp.io/) v2.45.1, users and
bcrypt password hashes in its own config) runs on the same host as `dex.service`, bound to
`127.0.0.1:5556`, and stands in for company SSO. engram-server needed no change: it is one
`[[oidc]]` table. These are the keys that were set in `/etc/engram/server.toml` (the secret is
not shown; it was copied from Dex's 0600 `client_secret` file):

```toml
[[oidc]]
id = "local"
display_name = "Local users"
discovery_url = "http://localhost:5556/dex/.well-known/openid-configuration"   # http: loopback host
client_id = "engram-server"
client_secret = "..."

[provisioning]
bootstrap_admins = ["github-id:9979225", "oidc:local:email:admin@engram.balaci.eu"]
auto_approve_email_domains = ["engram.balaci.eu"]
```

After `systemctl restart engram-server`, `check-config` printed
`ok (listen 127.0.0.1:8480, public_url http://localhost:8480, tls off, providers: oidc:local)`
and the login page had one button, "Sign in with Local users". The redirect URI registered at
the provider is `http://localhost:8480/auth/oidc/local/callback`. The first sign-in of
admin@engram.balaci.eu matched the bootstrap spec and became the admin (audit action
`bootstrap_admin`). The second, mihai@engram.balaci.eu, matched the auto-approve domain and
became an active member (`login_success` with `auto_approved: true`). Because an admin now exists,
the `github-id:9979225` spec would no longer make anyone an admin.

**Reaching it from a laptop.** The browser on the Mac uses an SSH tunnel; port 5556 is only
needed for the Dex sign-in page:

```text
$ ssh -o PubkeyAuthentication=no -o PreferredAuthentications=password -N -L 8480:127.0.0.1:8480 -L 5556:127.0.0.1:5556 root@172.16.10.41
```

then opens `http://localhost:8480/`.

**Client mode.** The host already had a local install with an index at schema v5 and a daemon
watching `/root/demo`. Before the upgrade, the index was backed up with python3
`sqlite3.Connection.backup()`, migration 0006 was rehearsed on a copy (row counts,
`integrity_check` and `foreign_key_check` compared), and the old daemon was stopped with
`engram stop`. The dry run, from the directory with the new binaries:

```text
# ./engram install --mode client --server-url http://127.0.0.1:8480 --enroll /root/demo --device-name kyloren-root --prefix /usr/local/bin --state-dir /root/.local/share/engram --service --no-browser --yes --dry-run
engram install --mode client (dry run: nothing is changed)
  binaries:  /usr/local/bin
  state:     /root/.local/share/engram
  service:   systemd-system
 1. stop engramd if running (because /usr/local/bin/engram, /usr/local/bin/engramd, /etc/systemd/system/engramd@.service, /etc/systemd/system/engramd@root.service.d/engram.conf change)
 2. copy /root/engram-central-20261027-1113/engram -> /usr/local/bin/engram (0755)
 3. copy /root/engram-central-20261027-1113/engramd -> /usr/local/bin/engramd (0755)
 4. write /etc/systemd/system/engramd@.service (0644)
      | [Unit]
      | Description=Engram daemon for %i
      | After=local-fs.target
      | 
      | [Service]
      | Type=simple
      | User=%i
      | ExecStart=/usr/local/bin/engramd
      | ExecStop=/usr/local/bin/engram stop
      | Environment=ENGRAM_IDLE_TIMEOUT_SECS=0
      | # ENGRAM_STATE_DIR comes from the per-instance drop-in written by the installer
      | KillSignal=SIGTERM
      | TimeoutStopSec=60
      | SendSIGKILL=no
      | Restart=on-failure
      | RestartSec=5
      | 
      | [Install]
      | WantedBy=multi-user.target
 5. write /etc/systemd/system/engramd@root.service.d/engram.conf (0644)
      | [Service]
      | Environment=ENGRAM_STATE_DIR=/root/.local/share/engram
 6. write /root/.local/share/engram/service.json (0600)
      | {"manager":"systemd-system","unit":"engramd@root.service"}
 7. run: systemctl daemon-reload
 8. run: systemctl enable engramd@root.service (unless `systemctl is-enabled --quiet engramd@root.service` succeeds)
 9. run: systemctl start engramd@root.service (unless `systemctl is-active --quiet engramd@root.service` succeeds)
10. check that engramd answers on /root/.local/share/engram/daemon.sock
11. device login to http://127.0.0.1:8480 (the URL is validated by the daemon at login)
12. enroll /root/demo: attach it and enable sync (prompt text included, redacted)
```

The same command without `--dry-run`. It stops at step 11 until the code is approved:

```text
[1/12] stop engramd if running (because /usr/local/bin/engram, /usr/local/bin/engramd, /etc/systemd/system/engramd@.service, /etc/systemd/system/engramd@root.service.d/engram.conf change)
      skipped: engramd is not running
[2/12] copy /root/engram-central-20261027-1113/engram -> /usr/local/bin/engram (0755)
[3/12] copy /root/engram-central-20261027-1113/engramd -> /usr/local/bin/engramd (0755)
[4/12] write /etc/systemd/system/engramd@.service (0644)
[5/12] write /etc/systemd/system/engramd@root.service.d/engram.conf (0644)
[6/12] write /root/.local/share/engram/service.json (0600)
[7/12] run: systemctl daemon-reload
[8/12] run: systemctl enable engramd@root.service (unless `systemctl is-enabled --quiet engramd@root.service` succeeds)
Created symlink /etc/systemd/system/multi-user.target.wants/engramd@root.service -> /etc/systemd/system/engramd@.service.
[9/12] run: systemctl start engramd@root.service (unless `systemctl is-active --quiet engramd@root.service` succeeds)
[10/12] check that engramd answers on /root/.local/share/engram/daemon.sock
      engramd is answering
[11/12] device login to http://127.0.0.1:8480 (the URL is validated by the daemon at login)
To sign this device in to http://127.0.0.1:8480, open
  http://localhost:8480/device
and enter the code   XSZL-SXPH
Waiting for approval…
Signed in as oidc:local:mihai@engram.balaci.eu on http://127.0.0.1:8480. If that is not you, run 'engram logout' now.
Nothing is sent until you opt a repository in: `engram sync enable`.
[12/12] enroll /root/demo: attach it and enable sync (prompt text included, redacted)
      Sync enabled for demo (prompts include). Only events from now on are sent.
Installed: engram and engramd in /usr/local/bin, state in /root/.local/share/engram, engramd under systemd-system.
```

The daemon applied migration 6 when the service started (`applying migration version=6
name="sync"`) and re-attached `/root/demo` on its own. The state directory is now 0700 and
`daemon.sock` 0600 (both were 755 under the old binaries), and every other state file is 0600.

**The device login.** mihai opened `http://localhost:8480/device` through the tunnel, already
signed in through "Local users", and entered `XSZL-SXPH`. The page named the requesting device,
`kyloren-root`, before asking for approval, and after Approve it said "Approved. The laptop
finishes signing in within a few seconds." The installer then printed the "Signed in as" line
above. The server keeps the device as id 1 for user mihai, stores only a hash of its token, and
wrote an audit row `device_approved` with `{"device_name": "kyloren-root"}`. The token itself is
in `/root/.local/share/engram/device.token` (0600). The device appears under mihai's **My
devices** and in the console's user detail (client 0.1.0, last IP 127.0.0.1, active).

**After the install.** `systemctl restart engramd@root` stopped the daemon through `engram stop`
and started a new one, which logged `re-attached root=/root/demo watching=true` and
`sync thread started`. `engram status` in `/root/demo` said `watching yes`, with no `engram init`.
`engram sync status` reported mode `client`, server `http://127.0.0.1:8480`, signed in as
`oidc:local:mihai@engram.balaci.eu (device kyloren-root)`, device `ok`, sync thread `running`,
and `demo` with sync on and prompts included and redacted. Two edits to a new file
`.engram-sync-check.txt` and `engram checkpoint -m "deploy-client sync check: .engram-sync-check.txt"`
were pushed within about 15 s each with the normal timers, and the queue went back to
`queued 0 event(s)`. Signed in as mihai, the team timeline showed three rows for repository
`demo`, newest first: the checkpoint with that label and the two bursts. The admin's console
showed the same three rows under All activity, both accounts under Users, mihai's device under
his user detail, and `demo` under Repositories with one pusher. The bursts carry paths, change
kinds and counts only; a data-only dump of the server database contained no text from the file
and no code or commit message from the repository.
## 20. `engram run`: record any command as one intent
`engram run -- <command> [args...]` runs a command as a supervised child and records it as one
intent. It needs no session adapter, so it works for an agent Engram has no adapter for (Codex,
aider, a script), and `engram restore --before <run id>` then puts back what the run changed. It
is a wrapper in the sense of StepBack's listing ("wrap Claude Code, Codex, aider, or any
command"); how the two compare is in [DESIGN.md §2](../DESIGN.md#newer-tools-and-where-engram-now-stands-recorded-2026-10-31),
and the value of either is untested until step 7.

**Where the outputs in §20 and §21 come from.** They were produced by the release binaries built from
`a4066ba` on the branch `feature/run-rewind` (the docs commit changes no code), on macOS, in two
synthetic scratch repositories, `/tmp/engram-docs/runs` (§20) and `/tmp/engram-docs/rewind` (§21), with
one scratch `ENGRAM_STATE_DIR=/tmp/engram-docs/state`. Because that state holds two repositories,
the commands in the second repository say `--repo`. `HOME` and `CLAUDE_CONFIG_DIR` pointed under
`/tmp/engram-docs`, so nothing under the real `~/.claude` was read or written. The commands were run
as shown, and the output is pasted as the terminal printed it (the `[exit N]` line in three short refusal blocks of §21.6 was added by hand from the exit code printed in that session). Only two things differ: the three helper scripts
the commands call (`edit.sh`, `agent-a.sh`, `agent-b.sh`) were run from `/tmp/engram-docs`, and two
commands that called a helper script by its working path (`sigint.py`, `session2.py`) are shown by
their file name. Times ("14s ago"), ids and the clock in UTC are the ones those runs printed.
No `claude` was run and no model was called. The Claude Code transcripts in §21 are **synthetic**,
written by a script (listed at the end of §21).

The helper scripts, so that every example can be reproduced. `edit.sh` stands in for an agent with
no adapter:
```sh
#!/bin/sh
sleep 1
sed -i '' 's/retries = 1/retries = 5/' config.ini
printf 'def retry():\n    return 5\n' > src/retry.py
echo '# retry added' >> src/app.py
sleep 1
```
The scratch repository had one commit with `config.ini` (`retries = 1`, `timeout = 30`), `src/app.py`
and `README.md`.

### 20.1 Run a command
Flags: `--agent <name>` (default: the command name in lowercase; `claude` links the run to Claude
Code sessions), `--label <text>` (default: the command name), `--record-args`, `-q`/`--quiet`, and the
global `--json` and `--repo <path>`. Everything after `--` is the command. The first run in a
repository attaches it, which is `engram init`.
```text
$ engram run --label 'add retries' -- /tmp/engram-docs/edit.sh
engram run: finished (exit 0) in 2.4s
  run       01M69AEJ4K3A545FD4WXP7KMD9   label "add retries"   agent edit.sh
  snapshots start 01M69AEJ4NW976989AJD4JFZK0  end 01M69AEMFWT9S62BDM0WBDJQ8E
  changed   3 path(s) between the two snapshots; 3 would be restored automatically, 0 contested
  undo      engram restore --before 01M69AEJ4K3A545FD4WXP7KMD9 --dry-run
  limits    attribution is by time window: Engram cannot tell which process wrote a file, so
            your own edits during the run are included; ignored files and files the secret scan
            refused are not captured; contested paths are never restored automatically.
[exit 0]
```
The summary goes to stderr, so it does not mix with the command's own output. The command's
standard input, output and error are inherited untouched: there is no pty and nothing is captured,
so interactive programs behave as they do without `engram`. The environment is passed on unchanged
and nothing is added to it. `engram run` scans the worktree before and after, so a large repository
adds seconds at each end.

The run is an intent like any other:
```text
$ engram list
WXP7KMD9  add retries
          3 file(s)  ·  16s ago  ·  likely edit.sh  ·  run

Restore before one of these:  engram restore --before <id>
[exit 0]
```
```text
$ engram show 01M69AEJ4K3A545FD4WXP7KMD9
add retries

  id          01M69AEJ4K3A545FD4WXP7KMD9
  source      manual (likely edit.sh)
  status      closed
  started     33s ago
  restore to  JD4JFZK0   (engram restore --before WXP7KMD9)

  run         exited (exit 0)
  command     /tmp/engram-docs/edit.sh (1 word(s) including the command name; arguments are not stored)
  started in  the repository root
  start       snapshot 01M69AEJ4NW976989AJD4JFZK0
  end         snapshot 01M69AEMFWT9S62BDM0WBDJQ8E
  changed     3 path(s); 3 restorable automatically, 0 contested, 0 edited in an editor
  snapshots   0 burst snapshot(s) taken between the two
  undo        engram restore --before 01M69AEJ4K3A545FD4WXP7KMD9 --dry-run
  limits      attribution is by time window; Engram cannot tell which process wrote a file.

  3 file(s):
    modify   config.ini
    modify   src/app.py
    modify   src/retry.py
[exit 0]
```
`show` says what was recorded: the command name and the number of words, not the arguments (§20.6),
both snapshots, and how many changed paths are restorable automatically. The three paths are
listed as `modify` because a run's change set does not separate a new file from a changed one;
the restore plan below shows the exact operation.

### 20.2 Restore only that run's files
After the run, a file the run never touched (`NOTES.txt`) was created in the same repository. The
restore leaves it alone:
```text
$ git status --short
 M config.ini
 M src/app.py
?? NOTES.txt
?? src/retry.py
[exit 0]
$ engram restore --before 01M69AEJ4K3A545FD4WXP7KMD9 --dry-run
Restoring to snapshot JD4JFZK0 would change 3 file(s):
  2 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  src/retry.py
  config.ini
  src/app.py

1 other change(s) are outside your path filter and will be left alone.

Your branch, HEAD and staged changes are not touched. This is undoable.
[exit 0]
$ engram restore --before 01M69AEJ4K3A545FD4WXP7KMD9 --yes
Restored 3 file(s) to snapshot JD4JFZK0.

Your working tree now differs from HEAD — `git status` will show the restored
content as uncommitted changes. Engram moves files; git is yours to drive.

Undo this:  engram undo
[exit 0]
$ git status --short
?? NOTES.txt
[exit 0]
$ cat config.ini
retries = 1
timeout = 30
[exit 0]
```
`--dry-run` printed the plan and changed nothing. The restore then removed `src/retry.py`, which did not exist before the run, put back `config.ini` and `src/app.py`, and left `NOTES.txt` alone. HEAD, the branch and the index were not touched. Engram took its own snapshot first, so the restore can be undone:
```text
$ engram undo
Restored 3 file(s) to snapshot GCKVMR2X.

Your working tree now differs from HEAD — `git status` will show the restored
content as uncommitted changes. Engram moves files; git is yours to drive.

Undo this:  engram undo
[exit 0]
$ cat config.ini
retries = 5
timeout = 30
[exit 0]
$ git status --short
 M config.ini
 M src/app.py
?? NOTES.txt
?? src/retry.py
[exit 0]
```

### 20.3 Exit status and refusals
`engram run` returns the command's own exit status, so it can sit in a script or a CI step. 128+N
means the command was ended by signal N. 125 means `engram run` could not supervise and the command
was **not** run (recording fails closed). 126 means the command could not be executed, and 127 that it was not
found. A command that itself exits with 125, 126 or 127 is indistinguishable from those cases. A
usage error is 2.
```text
$ engram run -- sh -c 'echo half-done > partial.txt; exit 7'
engram run: finished (exit 7) in 0.1s
  run       01M69AGA96NWTBXVNCTPM265QW   label "sh"   agent sh
  snapshots start 01M69AGA99SC64WBGQ6RMX45C0  end 01M69AGAAQES5DNK7SPBSP5CB6
  changed   1 path(s) between the two snapshots; 1 would be restored automatically, 0 contested
  undo      engram restore --before 01M69AGA96NWTBXVNCTPM265QW --dry-run
  limits    attribution is by time window: Engram cannot tell which process wrote a file, so
            your own edits during the run are included; ignored files and files the secret scan
            refused are not captured; contested paths are never restored automatically.
[exit 7]
$ engram run -- definitely-not-a-command
engram run: definitely-not-a-command: command not found
[exit 127]
$ engram run
error: the following required arguments were not provided:
  <COMMAND>...

Usage: engram run -- <COMMAND>...

For more information, try '--help'.
[exit 2]
```
The command that exited 7 was still recorded as a run, and its file is in the run's change set.

### 20.4 A run that is interrupted
`SIGINT`, `SIGQUIT`, `SIGHUP` and `SIGTERM` sent to `engram run` are forwarded to the command, which
decides what to do; `engram run` never escalates to `SIGKILL`. Here a driver script (below) started
`engram run` in its own session, waited 4 s and sent it `SIGINT`. The command was `sh -c 'echo
partial > partial2.txt; exec sleep 30'`, which dies from the signal:
```python
import subprocess, time, signal
p = subprocess.Popen(["engram", "run", "--label", "long job", "--", "sh", "-c",
                      "echo partial > partial2.txt; exec sleep 30"], start_new_session=True)
time.sleep(4)
p.send_signal(signal.SIGINT)
print("engram run exit status:", p.wait())
```
```text
$ python3 sigint.py
engram run: killed by signal 2 (SIGINT) in 4.0s
  run       01M69AH3XGGS926DW6V6MKEGVP   label "long job"   agent sh
  snapshots start 01M69AH3XHP2BHDNNG962JA9HY  end 01M69AH7V9WD4YCA2PA4EYJ2DR
  changed   1 path(s) between the two snapshots; 1 would be restored automatically, 0 contested
  undo      engram restore --before 01M69AH3XGGS926DW6V6MKEGVP --dry-run
  limits    attribution is by time window: Engram cannot tell which process wrote a file, so
            your own edits during the run are included; ignored files and files the secret scan
            refused are not captured; contested paths are never restored automatically.
engram run exit status: 130
[exit 0]
$ engram list --limit 1
V6MKEGVP  long job
          1 file(s)  ·  just now  ·  likely sh  ·  run

More available: engram list --limit 100

Restore before one of these:  engram restore --before <id>
[exit 0]
```
The exit status is 130, which is 128+2. The run was ended, its end snapshot was taken and its
file is restorable. If the supervisor itself is killed with `SIGKILL`, nothing can record the end:
a heartbeat that goes stale marks the run `abandoned`, and its end snapshot is then the nearest
earlier one, which the restore plan says.

### 20.5 Two runs at once
Two runs in one repository both work. Attribution is by time window, so what each is credited with
depends on the other. Here `agent-a.sh` ran for about 5 s (it wrote `a.txt`, then `shared.txt`),
and `agent-b.sh` started 1.5 s later and wrote `b.txt` and `shared.txt`:
```sh
# agent-a.sh                                # agent-b.sh
sleep 0.5; echo "a" > a.txt                 sleep 0.5; echo "b" > b.txt
sleep 1.5; echo "from a" > shared.txt       sleep 1.5; echo "from b" > shared.txt
sleep 3                                     sleep 1
```
B ended first. At that moment A was still running, so B said it could not yet tell what was contested:
```text
$ engram run --label "agent B" -- /tmp/engram-docs/agent-b.sh
engram run: finished (exit 0) in 3.4s
  run       01M69AGBY2GJMPQYMMKGHQ19BX   label "agent B"   agent agent-b.sh
  snapshots start 01M69AGBYA9KJQT89F5ZCJKN01  end 01M69AGF9K5Q6YE3PFJESKA4YF
  changed   2 path(s) between the two snapshots; contested paths unknown until run 01M69AGAE2Q29M4NY6KV39BQ98 finishes
  undo      engram restore --before 01M69AGBY2GJMPQYMMKGHQ19BX --dry-run
  limits    attribution is by time window: Engram cannot tell which process wrote a file, so
            your own edits during the run are included; ignored files and files the secret scan
            refused are not captured; contested paths are never restored automatically.
[exit 0]
```
A ended last, so its answer is final. `b.txt` and `shared.txt` changed in both windows and are contested for both:
```text
$ engram run --label "agent A" -- /tmp/engram-docs/agent-a.sh
engram run: finished (exit 0) in 5.6s
  run       01M69AGAE2Q29M4NY6KV39BQ98   label "agent A"   agent agent-a.sh
  snapshots start 01M69AGAE4TWA2AA5SWFFPZ7K0  end 01M69AGFXEMWWASJZYJNYFYPCY
  changed   3 path(s) between the two snapshots; 1 would be restored automatically, 2 contested
  contested b.txt (also changed during run 01M69AGBY2GJMPQYMMKGHQ19BX)
  contested shared.txt (also changed during run 01M69AGBY2GJMPQYMMKGHQ19BX)
  undo      engram restore --before 01M69AGAE2Q29M4NY6KV39BQ98 --dry-run
  limits    attribution is by time window: Engram cannot tell which process wrote a file, so
            your own edits during the run are included; ignored files and files the secret scan
            refused are not captured; contested paths are never restored automatically.
[exit 0]
```

Restoring A takes only what is unambiguously A's. Restoring B is refused, because every path B
changed is contested, and the refusal says what to do. `--paths` includes a contested path on purpose:
```text
$ engram restore --before 01M69AGAE2Q29M4NY6KV39BQ98 --dry-run
Restoring to snapshot WFFPZ7K0 would change 1 file(s):
  0 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  a.txt

2 other change(s) are outside your path filter and will be left alone.

2 path(s) changed during this run are contested and will NOT be restored:
  b.txt       also changed during run 01M69AGBY2GJMPQYMMKGHQ19BX
  shared.txt  also changed during run 01M69AGBY2GJMPQYMMKGHQ19BX
To include one anyway:  engram restore --before 01M69AGAE2Q29M4NY6KV39BQ98 --paths b.txt
Attribution is by time window. Engram cannot tell which process wrote a file.

Your branch, HEAD and staged changes are not touched. This is undoable.
[exit 0]
$ engram restore --before 01M69AGBY2GJMPQYMMKGHQ19BX --dry-run
engram: run 01M69AGBY2GJMPQYMMKGHQ19BX changed 2 path(s), but every one is contested or was saved in an editor, so a restore scoped to it has no paths and nothing was changed: b.txt (also changed during run 01M69AGAE2Q29M4NY6KV39BQ98), shared.txt (also changed during run 01M69AGAE2Q29M4NY6KV39BQ98). Pass `--paths` to choose. Attribution is by time window; Engram cannot tell which process wrote a file.
[exit 1]
$ engram restore --before 01M69AGAE2Q29M4NY6KV39BQ98 --paths shared.txt --dry-run
Restoring to snapshot WFFPZ7K0 would change 1 file(s):
  0 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  shared.txt

2 other change(s) are outside your path filter and will be left alone.

Your branch, HEAD and staged changes are not touched. This is undoable.
[exit 0]
```
`show` lists the contested paths with the run they clash with, and marks them in the file list:
```text
$ engram show 01M69AGBY2GJMPQYMMKGHQ19BX
agent B

  id          01M69AGBY2GJMPQYMMKGHQ19BX
  source      manual (likely agent-b.sh)
  status      closed
  started     12s ago
  restore to  5ZCJKN01   (engram restore --before KGHQ19BX)

  run         exited (exit 0)
  command     /tmp/engram-docs/agent-b.sh (1 word(s) including the command name; arguments are not stored)
  started in  the repository root
  start       snapshot 01M69AGBYA9KJQT89F5ZCJKN01
  end         snapshot 01M69AGF9K5Q6YE3PFJESKA4YF
  changed     2 path(s); 0 restorable automatically, 2 contested, 0 edited in an editor
  contested   b.txt  also changed during run 01M69AGAE2Q29M4NY6KV39BQ98
  contested   shared.txt  also changed during run 01M69AGAE2Q29M4NY6KV39BQ98
  snapshots   2 burst snapshot(s) taken between the two
  undo        engram restore --before 01M69AGBY2GJMPQYMMKGHQ19BX --dry-run
  limits      attribution is by time window; Engram cannot tell which process wrote a file.

  2 file(s):
    modify   b.txt (contested)
    modify   shared.txt (contested)
[exit 0]
```
What the overlap rule guarantees, and where it stops:
- A path that changed only before the run's start scan, or only after its end scan, is never in the run's change set.
- A path in both of two overlapping runs' change sets is contested for **both**, and is never in either automatic scope. It may have been one change or two; Engram cannot tell, so it over-reports.
- Two runs that do not overlap in time never contest each other, even if they changed the same file. The plan for the earlier one notes "changed again after this run" instead.
- Nothing is attributed by guessing. Contested paths, paths saved from an editor, and paths an MCP-declared intent or an Engram restore touched in the window are listed, not silently included or dropped.
- If an overlapping run is still running, `restore --before` refuses and names it. If it ended without an end snapshot it refuses and says so.

The decision procedure, drawn from `run_scope` in `crates/engramd/src/engine/runs.rs`. Source:
[`diagrams/run-attribution.mmd`](diagrams/run-attribution.mmd).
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

### 20.6 Arguments and secrets
Command lines often carry keys, so the arguments are not stored by default. Only `argv[0]` (after
the secret scanner) and the number of arguments are recorded, and only those leave the machine in
`client` mode (the label and agent, by default the basename of `argv[0]`). The first run below had
a made-up key on its command line; `show --args` has nothing to show:
```text
$ engram run --quiet -- sh -c true deploy --api-key sk-FAKEFAKEFAKEFAKEFAKE0000
[exit 0]
$ engram show 01M69AH3A0Z6E0Q0FQWK70M5KF --args
No arguments were recorded for this run.
They are stored only when the run was started with `engram run --record-args`.
[exit 0]
```
`--record-args` stores the arguments in this machine's database only, never synced, after the secret
scanner and a mask for the value of a flag whose name contains key, token, secret, password, auth
or credential:
```text
$ engram run --quiet --record-args -- sh -c true deploy --api-key sk-FAKEFAKEFAKEFAKEFAKE0000 --region eu
[exit 0]
$ engram show 01M69AH3J0321N8Z924Z8AFJK5 --args
7 recorded argument(s), after the secret scanner and the flag mask:
  -c
  true
  deploy
  --api-key
  [MASKED]
  --region
  eu

Stored on this machine only; never synced. The scanner knows token prefixes, so a
secret in a positional argument or after a short flag such as -p is stored as typed.
[exit 0]
```
Both limits are in `engram run --help`: the scanner knows token prefixes, so a secret in a positional
argument or after a short flag such as `-p` is stored as typed, and the label is text you type that
the scanner does not understand.

### 20.7 Limits
- **Attribution is by time window.** Engram cannot tell which process wrote a file. Your own edits
  during the run are part of the change set (unless the editor reported them as saves), and a restore
  of the run reverts them too. Read the plan before you confirm it.
- **The worktree is scanned twice per run.** The cost scales with the repository and is added at
  both ends. A first run in a repository attaches it first.
- **Each run keeps two snapshots** (`pre_intent` at the start, `checkpoint` at the end) that `engram gc`
  retains outside the hot band, so heavy use grows the store like any other kept snapshot (§14).
- **`nohup engram run -- job &` is not shielded from the hangup.** A signal handler replaces an
  inherited "ignore". Use `engram run -- nohup job`.
- **An external `kill -INT` of a supervisor that is in the foreground is not forwarded**, because the
  terminal already delivered it to the whole group. `SIGTERM` is always forwarded once.
- **Files Engram does not capture are not in a run's change set**: ignored files and files the secret
  scan refused.
- **Time in `rewind` output is shown in UTC** next to a relative time; there is no local time zone.
- **The web UI can restore a run** and shows the contested paths in the restore dialog. How that dialog
  renders in a browser was not checked.
- **Version 7.** The first start of the new daemon migrates the index to schema version 7. An older binary cannot open a version 7
  database; there is no downgrade, so copy the state directory first if you may need to go back.
- **Terminal behaviour with a real interactive agent** (`^Z`, resizing, a full-screen UI) was checked
  by pty-driven tests, not by hand with an agent.

## 21. `engram rewind` and the conversation fork
`engram rewind` goes back to just before one prompt of an agent session, or just before an
`engram run`. It lists a session's prompts, newest first, with the files each changed and the snapshot
taken before it; you pick one and an action. It is the flow `/rewind` users know (a menu of prompts,
then Restore code, Restore conversation or both), built over Engram's own data. It does not have
`/rewind`'s Summarize actions, and for the conversation it does something different, described in §21.4.

Actions, one at a time (or none, to list):
- `--code` restores the files: `restore --before <prompt>` over the files of that prompt **and of every
  later prompt of the same session**, so a rewind undoes the chosen prompt and everything after it. Files no prompt recorded are left
  alone. The state before a prompt is the newest snapshot at or before it, so it is approximate.
- `--conversation` forks a Claude Code conversation into a new transcript file (§21.4).
- `--both` forks first, then restores the files.

Flags: `--session <id>` (an agent session id, or the id of an `engram run`), `--to <prompt id>` (the full
id the list prints; not needed for a run), `--code`, `--conversation`, `--both` (at most one),
`-y`/`--yes`, `--dry-run`, `--limit <N>` (sessions: default 20, at most 100; prompts: default 50, at
most 200), and the global `--json` and `--repo`. Exit status: 0 done, cancelled or listed; 1 refused or
failed with nothing changed; 2 usage error; 3 `--both` made the fork but could not restore the files.
`restore`, `undo` and `redo` print a pointer to `rewind` in their `--help`. The flow:

Source: [`diagrams/rewind-flow.mmd`](diagrams/rewind-flow.mmd), drawn from `crates/engram-cli/src/rewind.rs`
and the `fork` module beside it.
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

### 21.1 The scratch session
The outputs below come from `/tmp/engram-docs/rewind`. A script (listed at the end of this section)
wrote a **synthetic** Claude Code transcript while it edited files the way an agent would: three
prompts, each followed by a tool call, its result and a reply, with 3 to 5 s between prompts so
each edit burst settles. Every text in it starts with "Synthetic". Its session id is
`d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f`, in a project directory under `$CLAUDE_CONFIG_DIR/projects/`.
`engram adapters` ingests transcripts (the daemon also does every 60 s), and `rewind` does it once
before listing.
```text
$ engram --repo /tmp/engram-docs/rewind adapters
claude_code
  sources      1
  intents      0 new, 0 updated

cursor
  unavailable  not present: Cursor's user-data directory was not found; Cursor is not installed here
[exit 0]
$ engram --repo /tmp/engram-docs/rewind rewind
  1  claude_code 55s ago (2026-10-31 15:51:56 UTC)  3 prompt(s)  conversation: yes
     session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f  ·  claude-code


Prompts of one session:  engram rewind --session <session id>
Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.
[exit 0]
```
With `--json`, or when standard input is not a terminal, `engram rewind` prints the list and exits 0
instead of asking. The next level down is one session's prompts:
```text
$ engram --repo /tmp/engram-docs/rewind rewind --session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f
Session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f (claude_code, 3 prompt(s), conversation: yes)

  1  55s ago (2026-10-31 15:51:56 UTC)  Synthetic prompt three: call the helper from app and tidy the readme
     id 01M69AKT7WX8SY8W8AA7TB749S  ·  2 file(s): README.md, src/app.py  ·  before BX7651MW (approximate)
  2  1m ago (2026-10-31 15:51:51 UTC)  Synthetic prompt two: add a retry helper module
     id 01M69AKT7VX7GPE8AS2WX79VJ2  ·  1 file(s): src/retry.py  ·  before CENT0HSH (approximate)
  3  1m ago (2026-10-31 15:51:46 UTC)  Synthetic prompt one: raise the retry count
     id 01M69AHZMHPVWYV138HAGJHN3T  ·  1 file(s): config.ini  ·  before SS5S1D30 (approximate)


Rewind the files:  engram rewind --session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f --to <prompt id> --code
Sidechain and queued mid-turn prompts cannot be told apart in Engram's records, so the list may show them.
Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.
[exit 0]
```
Every prompt row shows its id, the files it changed, and the snapshot before it (`before CENT0HSH`),
marked approximate. The sidechain note is there because Engram cannot tell a subagent's prompt or a
message queued mid-turn from an ordinary prompt; the list may show them, and the conversation
action refuses them.

### 21.2 Plan the code rewind
`--dry-run` prints the plan and changes no file. It takes one snapshot of the working tree while
planning, as `engram restore --dry-run` does. Rewinding to prompt two undoes prompts two and three:
```text
$ engram --repo /tmp/engram-docs/rewind rewind --session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f --to 01M69AKT7VX7GPE8AS2WX79VJ2 --code --dry-run
Rewinding to just before: Synthetic prompt two: add a retry helper module  (1m ago (2026-10-31 15:51:51 UTC))  ·  session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f
This prompt and 1 later prompt(s) of this session are undone: 3 file(s) recorded.

Restoring to snapshot CENT0HSH would change 3 file(s):
  2 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  src/retry.py
  README.md
  src/app.py

Your branch, HEAD and staged changes are not touched. This is undoable.

The state before a prompt is the newest snapshot at or before it, so it is approximate.
`engram undo` reverses this.

Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.

Dry run: nothing was restored. Planning captured one pre-restore snapshot of the working tree, as `engram restore --dry-run` does.
[exit 0]
```

### 21.3 Plan the conversation fork, and a refusal
```text
$ engram --repo /tmp/engram-docs/rewind rewind --session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f --to 01M69AKT7VX7GPE8AS2WX79VJ2 --conversation --dry-run
Rewinding to just before: Synthetic prompt two: add a retry helper module  (1m ago (2026-10-31 15:51:51 UTC))  ·  session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f

Conversation (Claude Code). Best effort. Validated against synthetic fixtures only, never against a real Claude Code install.
  original     /private/tmp/engram-docs/claude/projects/-private-tmp-engram-docs-rewind/d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f.jsonl   (opened read-only, never modified)
  fork would be /private/tmp/engram-docs/claude/projects/-private-tmp-engram-docs-rewind/a85f6b51-5f0a-47c1-a2d1-94c7361b0a5f.jsonl   (new file, mode 0600)
  new session  a85f6b51-5f0a-47c1-a2d1-94c7361b0a5f
  keeps        4 records: 4 chain
  drops        8: 8 after the cut
  resume       cd /private/tmp/engram-docs/rewind && claude --resume a85f6b51-5f0a-47c1-a2d1-94c7361b0a5f
               claude --resume /private/tmp/engram-docs/claude/projects/-private-tmp-engram-docs-rewind/a85f6b51-5f0a-47c1-a2d1-94c7361b0a5f.jsonl
  limits       The fork keeps the conversation text up to this prompt. It cannot reconstruct the model's context beyond that, tool state, permission grants, --mcp-config/--settings/--add-dir choices, subagent transcripts, or Claude Code's own file backups (so Claude's /rewind code restore inside the fork may report nothing to restore). It is a new file holding the earlier part of the conversation, not an equivalent of /rewind. It is a second copy of a transcript that may contain secrets; Engram's secret scan is not applied to transcripts. A session that is still being written is forked as of the bytes read now.

Dry run: no fork was written and no file was changed.

Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.
[exit 0]
```
The fork would keep 4 records (the chain up to the reply before prompt two) and drop 8 (everything
from prompt two on). The first prompt has nothing before it, so the fork is refused, with the reason
and the fact that nothing was written; the code action for the same prompt still works:
```text
$ engram --repo /tmp/engram-docs/rewind rewind --session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f --to 01M69AHZMHPVWYV138HAGJHN3T --conversation --dry-run
engram rewind: this is the first prompt of the session; there is nothing earlier to keep. Nothing was changed. `engram rewind --code` still restores the files.
[exit 1]
```
Other refusals, each with its reason and "Nothing was changed": no transcript record maps to the
prompt, the record is a sidechain or not a plain prompt, the chain has a `parentUuid` that is not in
the file, the file has a shape Engram does not understand (a chain that loops, a repeated record id,
a file that mixes sessions), the conversation before the prompt ends in a tool call with no result,
and the session is a Cursor session or a run, which have no conversation to fork.

### 21.4 The conversation fork
**Validated against synthetic fixtures only, never against a real Claude Code install.** What that
means:
- The fork keeps the conversation text up to the chosen point, as a **new** transcript file in the
  same project directory, with a new random session id, and prints the exact `claude --resume`
  commands. The original is opened read-only and never modified. Engram never runs `claude`.
- It cannot reconstruct the model's context beyond that text, tool state, permission grants, the
  `--mcp-config`, `--settings` and `--add-dir` choices, subagent transcripts, or anything Claude Code keeps outside
  the transcript, including its own file backups: Claude Code's `/rewind` code restore inside the
  fork may report nothing to restore.
- It is a second copy of a transcript that may contain secrets. Engram's secret scan is not applied
  to transcripts. The fork file's mode is the source's mode masked to `0600`.
- Whether a real `claude --resume` loads the fork, shows the full history, and accepts record ids that
  are repeated across two files in one project was **not** checked: no `claude` was installed and no model
  was called.

The combined action, with `--yes` so it does not ask. The fork is written first and the files are
restored second. With `--yes` the plan is printed, the restore result follows, and the fork block is
printed once at the end as the summary:
```text
$ engram --repo /tmp/engram-docs/rewind rewind --session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f --to 01M69AKT7VX7GPE8AS2WX79VJ2 --both --yes
Rewinding to just before: Synthetic prompt two: add a retry helper module  (1m ago (2026-10-31 15:51:51 UTC))  ·  session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f
This prompt and 1 later prompt(s) of this session are undone: 3 file(s) recorded.

Restoring to snapshot CENT0HSH would change 3 file(s):
  2 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  src/retry.py
  README.md
  src/app.py

Your branch, HEAD and staged changes are not touched. This is undoable.

The state before a prompt is the newest snapshot at or before it, so it is approximate.
`engram undo` reverses this.

Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.

Restored 3 file(s) to snapshot CENT0HSH.

Your working tree now differs from HEAD — `git status` will show the restored
content as uncommitted changes. Engram moves files; git is yours to drive.

Undo this:  engram undo
The working tree as it was just before this rewind is snapshot 01M69AMPN70X2721AVEKN2P714 (what `engram undo` goes back to).

Conversation (Claude Code). Best effort. Validated against synthetic fixtures only, never against a real Claude Code install.
  original     /private/tmp/engram-docs/claude/projects/-private-tmp-engram-docs-rewind/d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f.jsonl   (opened read-only, never modified)
  fork         /private/tmp/engram-docs/claude/projects/-private-tmp-engram-docs-rewind/0951c231-e1f6-4dd2-945a-721e6cbd88d7.jsonl   (new file, mode 0600)
  new session  0951c231-e1f6-4dd2-945a-721e6cbd88d7
  keeps        4 records: 4 chain
  drops        8: 8 after the cut
  resume       cd /private/tmp/engram-docs/rewind && claude --resume 0951c231-e1f6-4dd2-945a-721e6cbd88d7
               claude --resume /private/tmp/engram-docs/claude/projects/-private-tmp-engram-docs-rewind/0951c231-e1f6-4dd2-945a-721e6cbd88d7.jsonl
  limits       The fork keeps the conversation text up to this prompt. It cannot reconstruct the model's context beyond that, tool state, permission grants, --mcp-config/--settings/--add-dir choices, subagent transcripts, or Claude Code's own file backups (so Claude's /rewind code restore inside the fork may report nothing to restore). It is a new file holding the earlier part of the conversation, not an equivalent of /rewind. It is a second copy of a transcript that may contain secrets; Engram's secret scan is not applied to transcripts. A session that is still being written is forked as of the bytes read now.

Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.
[exit 0]
```
The original transcript is byte-identical to what it was before (its SHA-256 was
`d034e9c03fa95c9df09f6e317cde711d666c54ef809bdde2389242773a3aeb9b` before the rewind and is the same below), the fork is a new `0600` file with 4
records, every record of the fork carries the new session id, and the fork equals the first four lines of the
original with the session id replaced:
```text
$ cd $CLAUDE_CONFIG_DIR/projects/-private-tmp-engram-docs-rewind
$ shasum -a 256 d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f.jsonl
d034e9c03fa95c9df09f6e317cde711d666c54ef809bdde2389242773a3aeb9b  d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f.jsonl
[exit 0]
$ stat -f '%Sp %z bytes  %N' 0951c231-e1f6-4dd2-945a-721e6cbd88d7.jsonl d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f.jsonl
-rw------- 1736 bytes  0951c231-e1f6-4dd2-945a-721e6cbd88d7.jsonl
-rw-r--r-- 5318 bytes  d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f.jsonl
[exit 0]
$ wc -l 0951c231-e1f6-4dd2-945a-721e6cbd88d7.jsonl d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f.jsonl
       4 0951c231-e1f6-4dd2-945a-721e6cbd88d7.jsonl
      12 d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f.jsonl
      16 total
[exit 0]
$ head -n 4 d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f.jsonl | sed s/d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f/0951c231-e1f6-4dd2-945a-721e6cbd88d7/ | cmp - 0951c231-e1f6-4dd2-945a-721e6cbd88d7.jsonl
[exit 0]
```
The files really are back (prompt one's edit stayed, prompts two and three are gone), and one command
puts them back again:
```text
$ git status --short
 M config.ini
[exit 0]
$ cat config.ini
retries = 5
timeout = 30
[exit 0]
```
```text
$ engram --repo /tmp/engram-docs/rewind undo
Restored 3 file(s) to snapshot EKN2P714.

Your working tree now differs from HEAD — `git status` will show the restored
content as uncommitted changes. Engram moves files; git is yours to drive.

Undo this:  engram undo
[exit 0]
$ git status --short
 M README.md
 M config.ini
 M src/app.py
?? src/retry.py
[exit 0]
```
If `--both` makes the fork and the file restore then fails, the exit status is 3 and the unused fork
file is named. If the fork is refused, no file is restored and the exit status is 1.

### 21.5 The picker
On a terminal `engram rewind` asks instead. The output below was captured through a pseudo-terminal
by a small Python driver that typed `1`, `2`, `c` and `n`; the answer `n` cancelled, so nothing was
changed. `rewind` always asks to confirm (unless `--yes`), even for a small plan:
```text
$ engram --repo /tmp/engram-docs/rewind rewind
  1  claude_code 1m ago (2026-10-31 15:51:56 UTC)  3 prompt(s)  conversation: yes
     session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f  ·  claude-code


Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.
Choose a session [1-1, q to quit]: 1
Session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f (claude_code, 3 prompt(s), conversation: yes)

  1  1m ago (2026-10-31 15:51:56 UTC)  Synthetic prompt three: call the helper from app and tidy the readme
     id 01M69AKT7WX8SY8W8AA7TB749S  ·  2 file(s): README.md, src/app.py  ·  before BX7651MW (approximate)
  2  1m ago (2026-10-31 15:51:51 UTC)  Synthetic prompt two: add a retry helper module
     id 01M69AKT7VX7GPE8AS2WX79VJ2  ·  1 file(s): src/retry.py  ·  before CENT0HSH (approximate)
  3  2m ago (2026-10-31 15:51:46 UTC)  Synthetic prompt one: raise the retry count
     id 01M69AHZMHPVWYV138HAGJHN3T  ·  3 file(s): config.ini, src/app.py, +1  ·  before SS5S1D30 (approximate)


Sidechain and queued mid-turn prompts cannot be told apart in Engram's records, so the list may show them.
Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.
Rewind to just before which prompt? [1-3, q to quit]: 2
[c] restore code  [v] restore conversation  [b] both  [q] cancel: c
Rewinding to just before: Synthetic prompt two: add a retry helper module  (2m ago (2026-10-31 15:51:51 UTC))  ·  session d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f
This prompt and 1 later prompt(s) of this session are undone: 3 file(s) recorded.

Restoring to snapshot CENT0HSH would change 3 file(s):
  2 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  src/retry.py
  README.md
  src/app.py

Your branch, HEAD and staged changes are not touched. This is undoable.

The state before a prompt is the newest snapshot at or before it, so it is approximate.
`engram undo` reverses this.

Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.

Rewind: restore 3 file(s)? [y/N] n
Nothing changed.
[exit 0]
```
Prompt one lists three files here and one in §21.1. This listing was taken after the `--both` rewind and
`engram undo` above: bursts written after prompt one began, including the files put back by the undo,
were attributed to prompt one, which the adapter had not closed (it shows as `[open]` in `engram
list`). So an open prompt's file list can grow after you rewind, and a rewind to prompt one would include
those files. The mechanism was not traced further.

### 21.6 Rewind a run
A run is a session with one row, the whole run. Its code rewind is exactly `engram restore --before <run id>`,
contested paths and all. The conversation action is refused for a run (it has no conversation):
```text
$ engram --repo /tmp/engram-docs/runs rewind --limit 4
  1  run         3m ago (2026-10-31 15:51:26 UTC)  whole run  conversation: no
     session 01M69AH3XGGS926DW6V6MKEGVP  ·  sh
  2  run         3m ago (2026-10-31 15:51:22 UTC)  whole run  conversation: no
     session 01M69AH3J0321N8Z924Z8AFJK5  ·  sh
  3  run         3m ago (2026-10-31 15:51:22 UTC)  whole run  conversation: no
     session 01M69AH3A0Z6E0Q0FQWK70M5KF  ·  sh
  4  run         3m ago (2026-10-31 15:51:01 UTC)  whole run  conversation: no
     session 01M69AGBY2GJMPQYMMKGHQ19BX  ·  agent-b.sh

Showing the newest 4. More:  engram rewind --limit 100

Prompts of one session:  engram rewind --session <session id>
Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.
[exit 0]
$ engram --repo /tmp/engram-docs/runs rewind --session 01M69AEJ4K3A545FD4WXP7KMD9 --code --dry-run
Rewinding to just before the run: add retries  (4m ago (2026-10-31 15:49:59 UTC))  ·  run 01M69AEJ4K3A545FD4WXP7KMD9
The run and everything it changed are undone; its own files only.

Restoring to snapshot JD4JFZK0 would change 3 file(s):
  2 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  src/retry.py
  config.ini
  src/app.py

6 other change(s) are outside your path filter and will be left alone.

Note: src/app.py was changed again after this run (2026-10-31 15:50:32 UTC); restoring it also reverts that change.

Note: src/retry.py was changed again after this run (2026-10-31 15:50:32 UTC); restoring it also reverts that change.

Your branch, HEAD and staged changes are not touched. This is undoable.
`engram undo` reverses this.

Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.

Dry run: nothing was restored. Planning captured one pre-restore snapshot of the working tree, as `engram restore --dry-run` does.
[exit 0]
$ engram --repo /tmp/engram-docs/runs rewind --session 01M69AEJ4K3A545FD4WXP7KMD9 --code --dry-run --json
{"plan":{"code":{"coupled":[],"filtered_out":6,"needs_confirmation":false,"notes":["src/app.py was changed again after this run (2026-10-31 15:50:32 UTC); restoring it also reverts that change.","src/retry.py was changed again after this run (2026-10-31 15:50:32 UTC); restoring it also reverts that change."],"omissions":[],"ops":3,"paths":["src/retry.py","config.ini","src/app.py"],"pre_image_tree":"6688510bb887d5255dc581f098e2856047d4822e","summary":"2 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink","target_snapshot":"01M69AEJ4NW976989AJD4JFZK0"},"conversation":null}}
[exit 0]
$ engram --repo /tmp/engram-docs/runs rewind --session 01M69AEJ4K3A545FD4WXP7KMD9 --conversation --dry-run
engram rewind: the conversation of this session cannot be rewound: a run has no conversation. Nothing was changed. `engram rewind --code` still restores the files.
[exit 1]
```
The two `Note:` lines appear because, in this scratch session, `src/app.py` and `src/retry.py` were
written again after the run: the restore and `undo` of §20.2 put them back. The note is accurate, and the
restore would revert those later writes too. `--json` carries the same plan.

Without a terminal and without `--yes` or `--dry-run`, the code action refuses rather than waiting:
```text
$ engram --repo /tmp/engram-docs/runs rewind --session 01M69AEJ4K3A545FD4WXP7KMD9 --code < /dev/null
engram rewind: not a terminal, so nothing was changed. Re-run with --yes to confirm, or --dry-run to see the plan
[exit 1]
```
A usage mistake, a missing `--session`, and an unknown session:
```text
$ engram --repo /tmp/engram-docs/runs rewind --code < /dev/null
engram rewind: choose the session with --session <id> (list them with `engram rewind`)
[exit 2]
$ engram --repo /tmp/engram-docs/runs rewind --session nope < /dev/null
engram rewind: no such session nope in this repository
[exit 1]
```

### 21.7 A run and a Claude Code session together
`engram run --agent claude -- <script>` records a run for a Claude Code session without writing any
prompt itself. When the session's transcript is ingested, each prompt that started inside the run is linked
to it by repository, agent family and time. The run and its prompts are separate intents: one
run, one intent per prompt, no duplicates, and `restore --before <prompt>` works as without the run. The script here
(`session2.py`) wrote a second synthetic transcript, with two prompts, while the run was open:
```text
$ engram --repo /tmp/engram-docs/rewind run --agent claude --label 'claude session under run' -- python3 session2.py
transcript: /tmp/engram-docs/claude/projects/-private-tmp-engram-docs-rewind/7e2b9a40-3c15-4d8e-b6f7-5a1c0e9d2b48.jsonl
engram run: finished (exit 0) in 10.1s
  run       01M69AWBDV1W5M33SSKSD5W708   label "claude session under run"   agent claude
  snapshots start 01M69AWBDYXASDMMSVDQ5SXZA3  end 01M69AWNB5M6W8Q7KTYXCXP2YC
  changed   2 path(s) between the two snapshots; 2 would be restored automatically, 0 contested
  undo      engram restore --before 01M69AWBDV1W5M33SSKSD5W708 --dry-run
  prompts   prompts the agent's session adapter has not ingested yet are not linked to this run; `engram adapters` pulls them in now.
  limits    attribution is by time window: Engram cannot tell which process wrote a file, so
            your own edits during the run are included; ignored files and files the secret scan
            refused are not captured; contested paths are never restored automatically.
[exit 0]
$ engram --repo /tmp/engram-docs/rewind adapters
claude_code
  sources      3
  intents      2 new, 0 updated
  attributed   2 burst(s) by time overlap (likely, not declared)

cursor
  unavailable  not present: Cursor's user-data directory was not found; Cursor is not installed here
[exit 0]
$ engram --repo /tmp/engram-docs/rewind list --limit 4
EFSWQWXZ  Synthetic prompt B: add a docs line [open]
          1 file(s)  ·  just now  ·  likely claude-code  ·  in run 01M69AWBDV1W5M33SSKSD5W708
EFSWQWXY  Synthetic prompt A: add a timeout setting
          1 file(s)  ·  10s ago  ·  likely claude-code  ·  in run 01M69AWBDV1W5M33SSKSD5W708
KSD5W708  claude session under run
          2 file(s)  ·  10s ago  ·  likely claude  ·  run
A7TB749S  Synthetic prompt three: call the helper from app and tidy the readme [open]
          2 file(s)  ·  5m ago  ·  likely claude-code

More available: engram list --limit 100

Restore before one of these:  engram restore --before <id>
[exit 0]
```
`sources 3` in the `adapters` output is the first transcript, the fork from §21.4 and the new transcript; reading the fork
created no extra intent, because the fork keeps the original record ids. The run lists its prompts, and `rewind` shows
the link on each prompt:
```text
$ engram --repo /tmp/engram-docs/rewind show 01M69AWBDV1W5M33SSKSD5W708
claude session under run

  id          01M69AWBDV1W5M33SSKSD5W708
  source      manual (likely claude)
  status      closed
  started     21s ago
  restore to  DQ5SXZA3   (engram restore --before KSD5W708)

  run         exited (exit 0)
  command     python3 (2 word(s) including the command name; arguments are not stored)
  started in  the repository root
  start       snapshot 01M69AWBDYXASDMMSVDQ5SXZA3
  end         snapshot 01M69AWNB5M6W8Q7KTYXCXP2YC
  changed     2 path(s); 2 restorable automatically, 0 contested, 0 edited in an editor
  prompts     2 linked by time window and agent family: EFSWQWXY, EFSWQWXZ
  snapshots   2 burst snapshot(s) taken between the two
  undo        engram restore --before 01M69AWBDV1W5M33SSKSD5W708 --dry-run
  limits      attribution is by time window; Engram cannot tell which process wrote a file.

  2 file(s):
    modify   config.ini
    modify   docs.txt
[exit 0]
$ engram --repo /tmp/engram-docs/rewind rewind --session 7e2b9a40-3c15-4d8e-b6f7-5a1c0e9d2b48
Session 7e2b9a40-3c15-4d8e-b6f7-5a1c0e9d2b48 (claude_code, 2 prompt(s), conversation: yes)

  1  16s ago (2026-10-31 15:57:36 UTC)  Synthetic prompt B: add a docs line
     id 01M69AWNCX5JEQJNPFEFSWQWXZ  ·  1 file(s): docs.txt  ·  before 2N9Q4SAE (approximate)  ·  in run 01M69AWBDV1W5M33SSKSD5W708
  2  21s ago (2026-10-31 15:57:31 UTC)  Synthetic prompt A: add a timeout setting
     id 01M69AWNCX5JEQJNPFEFSWQWXY  ·  1 file(s): config.ini  ·  before DQ5SXZA3 (approximate)  ·  in run 01M69AWBDV1W5M33SSKSD5W708


Rewind the files:  engram rewind --session 7e2b9a40-3c15-4d8e-b6f7-5a1c0e9d2b48 --to <prompt id> --code
Sidechain and queued mid-turn prompts cannot be told apart in Engram's records, so the list may show them.
Engram restores files and forks a copy of the transcript; it cannot reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.
[exit 0]
```
Linking has limits. Two Claude runs whose lifetimes both contain a prompt make it show as
ambiguous (`ambiguous: in runs …`) and link to neither. Another Claude Code session started by hand in the
same repository during a run cannot be told apart and is linked too. A prompt that an
adapter has not ingested yet is not linked until it is (`engram adapters` pulls them in).

### 21.8 Limits of `rewind`
- **The code rewind covers the files that Engram recorded for the chosen prompt and later prompts of
  the session**, from burst attribution by time. A prompt's file list can be empty or too long (§21.5),
  because the adapter attributes by time overlap and the sessions it reads were validated against fixtures only.
- **Prompt and session ids are the full ids the command prints.**
- **The conversation action is Claude Code only.** Cursor keeps its state in a SQLite store Engram
  must not write. There is no Summarize action.
- **Too large a plan is refused**: more than 200 later prompts or more than 5 000 files in one prompt.
  The refusal names `restore --before <prompt id>`, which restores just that prompt's files.
- **MCP and the web UI cannot start a rewind or a fork.** The MCP approval gate for `engram_restore`
  is unchanged.
- **Not checked against a real Claude Code**: everything in the first bullet of §21.4.

The script that wrote the synthetic session (the second one, `session2.py`, is the same with another
session id, record ids that start `11111111-`, two prompts, and different file edits):
```python
# Writes a SYNTHETIC Claude Code transcript while editing files like an agent would.
# Every text is invented; ids are made up; nothing is copied from a real session.
import json, os, time, datetime, uuid
REPO = "/private/tmp/engram-docs/rewind"
SID = "d0c5f1e2-7a3b-4c9d-8e1f-0a1b2c3d4e5f"
proj = os.path.join(os.environ["CLAUDE_CONFIG_DIR"], "projects", "-private-tmp-engram-docs-rewind")
os.makedirs(proj, exist_ok=True)
path = os.path.join(proj, SID + ".jsonl")
n = [0]
last = [None]
def now():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"
def rec(kind, message, **extra):
    n[0] += 1
    u = "00000000-0000-4000-8000-%012d" % n[0]
    r = {"parentUuid": last[0], "isSidechain": False, "type": kind, "uuid": u, "timestamp": now(),
         "cwd": REPO, "sessionId": SID, "version": "synthetic-1", "gitBranch": "main", "message": message}
    r.update(extra)
    last[0] = u
    with open(path, "a") as f:
        f.write(json.dumps(r) + "\n")
    return u
def prompt(text): return rec("user", {"role": "user", "content": text})
def say(text): return rec("assistant", {"role": "assistant", "content": [{"type": "text", "text": text}]})
def tool(tid, name, inp): return rec("assistant", {"role": "assistant", "content": [{"type": "tool_use", "id": tid, "name": name, "input": inp}]})
def result(tid, text): return rec("user", {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tid, "content": text}]})
def write(p, s, mode="w"):
    with open(os.path.join(REPO, p), mode) as f: f.write(s)

prompt("Synthetic prompt one: raise the retry count")
time.sleep(1)
tool("toolu_synth_1", "Edit", {"file_path": "config.ini"})
write("config.ini", "retries = 5\ntimeout = 30\n")
result("toolu_synth_1", "ok")
say("Synthetic reply one: retries is now 5.")
time.sleep(4)

prompt("Synthetic prompt two: add a retry helper module")
time.sleep(1)
tool("toolu_synth_2", "Write", {"file_path": "src/retry.py"})
write("src/retry.py", "def retry():\n    return 5\n")
result("toolu_synth_2", "ok")
say("Synthetic reply two: added src/retry.py.")
time.sleep(4)

prompt("Synthetic prompt three: call the helper from app and tidy the readme")
time.sleep(1)
tool("toolu_synth_3", "Edit", {"file_path": "src/app.py"})
write("src/app.py", "from retry import retry\n\ndef main():\n    return retry()\n")
write("README.md", "# notes\nretry helper added\n")
result("toolu_synth_3", "ok")
say("Synthetic reply three: main now calls retry().")
time.sleep(4)
print("transcript:", path)
```
