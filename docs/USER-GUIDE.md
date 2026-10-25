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

Finding ids such as **H1** or **M4** refer to the code review of `801bc5f`, **G1–G4** to gaps
found while writing this guide, and **G5–G7** to gaps found while checking its diagrams against
the code. All of them are in
[README, Known gaps](../README.md#known-gaps). The commands for one scenario at a time are in
[`USE-CASES.md`](USE-CASES.md).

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

## 0. Before you start

Engram is two binaries. `engram` is the CLI and the MCP server; `engramd` is the daemon, which
`engram` starts on first use and finds next to itself, then on `PATH`.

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
    FITS -->|"yes"| OPEN["Store::open_writer(engram.db)<br/>apply pragmas, then migrations up to SCHEMA_VERSION 5"]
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

There are three forms, and they differ in what they touch. Source:
[`diagrams/restore-decision.mmd`](diagrams/restore-decision.mmd).

```mermaid
graph TD
    START{"What do you want back?"}

    START -->|"undo one agent session"| BEFORE["engram restore --before &lt;intent&gt;<br/>the intent's before-snapshot,<br/>only the paths that intent touched;<br/>other changes are counted and left alone"]
    START -->|"a session's end state"| AFTER["engram restore &lt;intent&gt;<br/>the intent's last burst snapshot, same paths;<br/>falls back to the before-snapshot,<br/>without saying so, once gc has dropped it;<br/>an intent with no recorded paths:<br/>the whole worktree (G5)"]
    START -->|"the whole tree as it was at a moment"| SNAP["engram restore &lt;snapshot&gt;<br/>whole worktree;<br/>deletes files created after that snapshot"]
    START -->|"I just restored and regret it"| UNDO["engram undo<br/>only the paths that restore wrote (restore_op);<br/>files written since are left alone"]
    UNDO -->|"changed my mind again"| REDO["engram redo<br/>re-applies the undone restore, same paths"]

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

**Watch out (G5).** An intent that recorded no paths has no scope to restrict to, and
`restore <intent>` then restores the **whole worktree**. On a second run of the scratch repository,
an intent was begun and ended over MCP with no edits, and `LATER.txt` was written afterwards
(transcript kept with the documentation work, outside the repository):

```text
$ engram restore --before 01M5R6KFX8S9GAA6WJQKP73PG5 --dry-run
Nothing to restore: the working tree already matches that snapshot.
[exit 0]
$ engram restore 01M5R6KFX8S9GAA6WJQKP73PG5 --dry-run
Restoring to snapshot RA2EEAVX would change 1 file(s):
  0 write, 1 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  LATER.txt

Your branch, HEAD and staged changes are not touched. This is undoable.
[exit 0]
```

Check that `engram show <intent>` lists files before running `restore <intent>`.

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
section. The first shows the intended design, which the findings marked in this guide depart
from. The second shows current behaviour, apart from one box marked "design only" (G7).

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

The communities are a visual grouping from label propagation, not module boundaries. The graph
formats draw the file scope only. With `--scope communities` they print an empty diagram (M5):

```text
$ engram architecture map --scope communities --format dot
digraph arch_map {
  rankdir=LR;
  node [shape=box];
}
[exit 0]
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

For one file, the answer is right. Here `src/models.ts`, and `client.rs` on the clone:

```text
$ engram architecture symbols --file src/models.ts
Declarations, and the files whose import statements name each one.
  limit            500

  class          1  User   (src/models.ts)
                    named by: src/handler.ts
  function       2  makeUser   (src/models.ts)
                    named by: src/cli.ts, src/report.ts

Derivation: 1 of 1 file(s) this answer needed were read. Complete.

[… 6 lines cut: the honesty notes]

Coverage: 5 of 10 file(s) scanned for imports, from snapshot CRCRC3CA taken 2m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (2 of 2 file(s))
[exit 0]
$ engram architecture symbols --file crates/engram-cli/src/client.rs
Declarations, and the files whose import statements name each one.
  limit            500

  struct        11  Client   (crates/engram-cli/src/client.rs)
                    named by: crates/engram-cli/src/main.rs, crates/engram-cli/src/mcp_backend.rs
  enum          17  ClientError   (crates/engram-cli/src/client.rs)
                    named by: crates/engram-cli/src/main.rs, crates/engram-cli/src/mcp_backend.rs
[… 17 lines cut]
Coverage: 96 of 125 file(s) scanned for imports, from snapshot JAX79G74 taken 2m ago.
  no import scanner for: css (1 of 1 file(s)), gitignore (1 of 1 file(s)), html (1 of 1 file(s)), lock (1 of 1 file(s)), md (3 of 3 file(s)), mmd (5 of 5 file(s)), sql (6 of 6 file(s)), toml (11 of 11 file(s))
[exit 0]
```

**Watch out (H1).** "named by" leaves out every importer that is itself inside the request's file
scope. The scope is every scanned file matching `--file`, or every scanned file when there is no
`--file`. So a directory, a `--symbol` or a `--kind` query reports nobody for names that files in
the tree import, and still says `Complete`:

```text
$ engram architecture symbols --file src/
Declarations, and the files whose import statements name each one.
  limit            500

  function       2  handle   (src/handler.ts)
                    named by: no import statement in this tree
  function       1  oldThing   (src/legacy.ts)
                    named by: no import statement in this tree
  class          1  User   (src/models.ts)
                    named by: no import statement in this tree
  function       2  makeUser   (src/models.ts)
                    named by: no import statement in this tree
  function       2  report   (src/report.ts)
                    named by: no import statement in this tree

Derivation: 5 of 5 file(s) this answer needed were read. Complete.

[… 6 lines cut: the honesty notes]

Coverage: 5 of 10 file(s) scanned for imports, from snapshot CRCRC3CA taken 2m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (2 of 2 file(s))
[exit 0]
$ engram architecture symbols --symbol Client
Declarations, and the files whose import statements name each one.
  limit            500

  struct        11  Client   (crates/engram-cli/src/client.rs)
                    named by: no import statement in this tree

Derivation: 96 of 96 file(s) this answer needed were read. Complete.

[… 6 lines cut: the honesty notes]

Coverage: 96 of 125 file(s) scanned for imports, from snapshot JAX79G74 taken 2m ago.
  no import scanner for: css (1 of 1 file(s)), gitignore (1 of 1 file(s)), html (1 of 1 file(s)), lock (1 of 1 file(s)), md (3 of 3 file(s)), mmd (5 of 5 file(s)), sql (6 of 6 file(s)), toml (11 of 11 file(s))
[exit 0]
```

Compare with the `client.rs` answer above, where `Client` is named by `main.rs` and
`mcp_backend.rs`. To find who names a symbol, pass the exact file that declares it to `--file`.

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

On the clone, top ten by the default ranking:

```text
$ engram health --limit 10
Hotspots — ranked by churn × dependents × co-change fan-out, over the factors that
were measured for each file.
  limit            10
  weights          churn 30% · dependents 25% · co-change fan-out 15% · fix history 20% · ownership 10%
  normalised by    11 commit(s) · 30 dependents · 0 fan-out · 3 fix(es) · 100% top author

    #     rank  score  churn  depts  fanout  bursts  fixes  top%  path
    1    130.0     50      9     12       0       —      1   100  crates/engram-rpc/src/lib.rs
    2    120.0     67     11      9       0       —      3   100  crates/engramd/src/engine.rs
    3     96.0     37      7     11       0       —      0   100  crates/engram-git/src/lib.rs
    4     93.0     40      2     30       0       —      0   100  crates/engram-core/src/lib.rs
    5     64.0     41      7      7       0       —      1   100  crates/engram-store/src/lib.rs
    6     48.0     42      5      7       0       —      2   100  crates/engramd/src/repo.rs
    7     30.0     22      2      9       0       —      0   100  crates/engram-git/src/testing.rs
    8     24.0     37      7      2       0       —      1   100  crates/engramd/src/http.rs
    9     22.0     20      1     10       0       —      0   100  crates/engram-git/src/snapshot.rs
   10     22.0     20      1     10       0       —      0   100  crates/engram-store/src/error.rs
[… 19 lines cut]
[exit 0]
```

Two things in that output are wrong in ways the review recorded. `fanout` is 0 on every row while
`bursts` is `—`: a clone Engram has just attached has no bursts, so co-change fan-out was not
measured, yet it prints as 0 and the notes (cut here) say it was "measured for every file … and
identical" (M2). And "Engram has observed no burst here" is printed by the ownership and trend
dimensions even where bursts exist (G4); compare the scratch repository's hotspots output above,
which says when the first burst was seen.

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

**Watch out (M3).** A manifest that cannot be read or parsed is skipped without a word, and the
entry points it declares lose their exclusion. `architecture deps` reports such manifests as
unparsable. **M4:** `--window` is accepted and ignored here:

```text
$ engram health --dead-code --window 7
Dead-code candidates — files with no inbound import edge, once known entry points
are excluded. Every row is a candidate for a person to judge, never a conclusion.
  limit            50
  counted by tier  a: 1 · c: 5

[… 33 lines cut]
[exit 0]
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
and are absent. **M4:** `--limit` is ignored, and the answer is always twelve weeks:

```text
$ engram health --trend --limit 3
Trend — 12 bucket(s) of 7 day(s), oldest first.
  commits          6 examined, against a cap of 2000

     starting  commits  fixes  files  bulk excluded
      84d ago        0      0      0               0
      77d ago        0      0      0               0
      70d ago        0      0      0               0
      63d ago        0      0      0               0
      56d ago        0      0      0               0
      49d ago        0      0      0               0
      42d ago        0      0      0               0
      35d ago        0      0      0               0
      28d ago        0      0      0               0
      21d ago        0      0      0               0
      14d ago        0      0      0               0
       7d ago        6      2      8               0
[… 18 lines cut]
[exit 0]
```

**Watch out (M1, M2).** On a repository with no commits, history is not measured, and the output
says so and prints zeros anyway. From a synthetic repository with an unborn branch:

```text
$ engram health --trend
Trend — 12 bucket(s) of 7 day(s), oldest first.
  commits          0 examined, against a cap of 2000

     starting  commits  fixes  files  bulk excluded
      84d ago        0      0      0               0
      77d ago        0      0      0               0
      70d ago        0      0      0               0
      63d ago        0      0      0               0
      56d ago        0      0      0               0
      49d ago        0      0      0               0
      42d ago        0      0      0               0
      35d ago        0      0      0               0
      28d ago        0      0      0               0
      21d ago        0      0      0               0
      14d ago        0      0      0               0
       7d ago        0      0      0               0

[… 15 lines cut]
[exit 0]
$ engram health --ownership
Ownership — the author distribution of each file's commits. A distribution, not a
judgement about who understands the code.
  limit            50

No files with attributable commits. This answer read everything it needed, so that is a measurement.
[… 16 lines cut]
[exit 0]
```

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

`--focus` scopes to one node and its neighbourhood. The symbol level needs one:

```text
$ engram graph --level symbol
engram: the symbol level needs a focus: pass `focus` with a file or module id — the symbol level of a whole repository is neither readable nor bounded
[exit 1]
$ engram graph --level symbol --focus file:src/models.ts
Knowledge graph — the symbol level.
  focus            file:src/models.ts, 1 hop(s) out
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

Coverage: 5 of 10 file(s) scanned for imports, from snapshot CRCRC3CA taken 2m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (2 of 2 file(s))
[exit 0]
```

Unlike `architecture symbols` (H1), the symbol level does show `cli.ts`, `handler.ts` and
`report.ts` importing names from `models.ts`, because it builds those edges from the import table
directly. A page cut by `--limit` prints the `-- more:` line to copy:

```text
$ engram graph --level symbol --focus file:crates/engramd/src/http.rs --limit 10
Knowledge graph — the symbol level.
  focus            file:crates/engramd/src/http.rs, 1 hop(s) out
  this page        10 node(s), 9 edge(s)
  repository       25 node(s), 24 edge(s) at this level
  limit            10

[… 31 lines cut]

-- more: engram graph --level symbol --focus file:crates/engramd/src/http.rs --limit 10 --cursor 'sym:crates/engramd/src/http.rs#check_origin'
[exit 0]
```

`--depth` is hops out from the focus, and takes effect only at `--level file` with a `file:` or
`sym:` focus (M4). Elsewhere it is accepted and ignored:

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

Coverage: 5 of 10 file(s) scanned for imports, from snapshot CRCRC3CA taken 2m ago.
  no import scanner for: gitignore (1 of 1 file(s)), json (1 of 1 file(s)), md (1 of 1 file(s)), txt (2 of 2 file(s))
[exit 0]
$ engram graph --level repo --depth 3
Knowledge graph — the repo level.
  this page        7 node(s), 0 edge(s)
  repository       7 node(s), 0 edge(s) at this level
[… 19 lines cut]
[exit 0]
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
`MAX_LIMIT`, `MAP_MAX_EDGES`). `view-graph.js` also declares `LOD_FILE_BELOW = 3.00`, and nothing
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

    PAGE["one page from the daemon: up to 2 000 nodes by default, 5 000 at most;<br/>built from at most 20 000 import edges, and the cap is not reported (H2)"]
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
maximum 4), `--limit N` (default 2 000, maximum 5 000), `--cursor C`, `--format text|dot|mermaid`.

Limits:

- **H2.** At most 20 000 import edges are loaded, and the "repository … at this level" totals are
  then counted from what was loaded, with no flag and no note. On a repository with more import
  edges than that, the totals are a lower bound that does not say so; `architecture map` reports
  the same cap.
- **L1.** The symbol level reads at most 1 000 files of its focus, always the first 1 000 in path
  order, and the cursor cannot reach the rest. Narrow `--focus` instead.

## 11. Web UI and the SSH tunnel

The daemon serves a web UI on `127.0.0.1` only, with a bearer token minted at each daemon start.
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

Limits: on the Code Health tab a slow answer can land under a different tab and render as an empty
measurement (M6). The window and limit controls stay visible on tabs that ignore them (M4).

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
was confirmed.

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

    opt the agent restores through MCP itself (G6)
        A->>M: engram_restore, then the approved retry
        M->>D: RestoreApply. The Call carries no requester
        D->>D: recorded as requested_by = cli, so the requester != mcp check passes
        D->>N: a notice IS recorded
        M-->>A: the restore result, with no notice attached
        A->>M: next tool call
        M-->>A: "[engram] The user restored files …" about the agent's own restore
    end
```

**Watch out (G6).** The design says a restore the agent itself requests over MCP records no
notice. The daemon records every restore as requested by `cli`, so it does, and the agent's next
call tells it "The user restored files". From the probe:

```text
$ engram notices
1 notice(s) waiting to be delivered to an agent:

  9F9XEH43  just now
    The user restored files in this repository since your last call. 1 file(s) on disk were rewritten and no longer match anything you did earlier. Re-read any file you are about to edit; do not re-apply edits from memory. Affected: src/report.ts.
    delivered 0 of 3 time(s)

A notice stops repeating once an agent acknowledges it, or after the
last delivery. Nothing here affects your files.
[exit 0]
```

Limits: `engram mcp` writes only JSON-RPC to stdout. The Claude Code and Cursor session adapters
(§15) have been tested against fixtures only.

## 13. Notices

When you restore, undo or redo behind an agent's back, Engram queues a notice. It is delivered
with the agent's next tool call, repeated up to three times until the agent acknowledges it. A
restore the agent itself requested was meant to record none, and today records one (G6, §12).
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

Limits: Engram cannot rewind the agent's conversation, only tell it the files moved.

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

Checked against `crates/engram-cli/src/main.rs` at `801bc5f`. Global: `--json`, `--repo <path>`.

| Command | Arguments and flags | Section |
|---|---|---|
| `init`, `detach`, `status`, `doctor`, `stop` | — | §1, §15, §16 |
| `list` | `--limit N`, `--cursor C` | §2 |
| `show` | `<intent>` | §2 |
| `snapshots` | `--limit N` | §2 |
| `checkpoint` | `-m`/`--message <text>` | §3 |
| `diff` | `<id>`, `--vs <id>`, `--path <path>`, `--stat` | §4 |
| `restore` | `<id>`, `--before`, `--paths <path>` (repeat), `--dry-run`, `--yes`/`-y`, `--force` | §5 |
| `undo`, `redo` | — | §6 |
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
