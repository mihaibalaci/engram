# Engram case studies

Each entry is something that happened while Engram was being built, taken from the commit messages
and the design record in this repository. No user, company or outcome here is invented, and where
the record is silent, so is this file. Every entry has the same parts: what happened, the
mechanism, how it was found, what changed, what Engram guarantees now, and its sources.

Finding ids (H1, M1, …) refer to the code review of `801bc5f` and are defined in
[README, Known gaps in the views](../README.md#known-gaps-in-the-views-review-of-801bc5f).

## 1. `engramd --version` migrated a live index

**What happened.** Someone ran `engramd --version` expecting a version string. The daemon started
instead, opened a live index in the default state directory, and applied a migration to it out of
order. The design record calls that database "a live production database". Where it ran, and the
steps taken afterwards to recover it, are not written down in this repository, so they are not
described here.

**Mechanism.** `engramd`'s `main()` never read `std::env::args()`. Every argument, including
`--version`, `--help` and typos, was ignored, and the process did what it does with no argument:
resolve the state directory, open the index, migrate it, and serve.

**How it was found.** From the incident itself: the command was run and did the wrong thing.

**What changed.** `parse_args` became the first statement in `main()`, before the tracing
subscriber and before `Paths::resolve()`, which is the call that creates directories. It accepts
nothing, `--version`/`-V` or `--help`/`-h`. Anything else, including a second argument, prints
the usage text to stderr and exits 1.

**What Engram guarantees now.** No database, state directory, socket or lock is created on any
path that does not serve. Probed for this documentation with `ENGRAM_STATE_DIR` set to a directory
that did not exist:

```text
$ engramd --version
engramd 0.1.0
[exit 0]
$ engramd -v
engramd: unrecognised argument: -v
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

One edge remains: a non-UTF-8 argument panics with exit 101, still before any state is touched
(N5).

The start sequence as it is now. Source: [`diagrams/engramd-startup.mmd`](diagrams/engramd-startup.mmd),
drawn from `main()` and `Paths::resolve` in `crates/engramd/src/main.rs`, `Store::open_writer` in
`crates/engram-store/src/open.rs` and `server::run` in `crates/engramd/src/server.rs`. Before the
fix, every path in it led to the "no argument" branch.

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

**Sources.** Commit `d8e8032` (item 2); the `parse_args` doc comment in
`crates/engramd/src/main.rs`; test `engramd_prints_its_version_without_opening_anything`
(`crates/engram-cli/tests/views.rs`), which asserts an empty `ENGRAM_STATE_DIR` stays empty;
[DESIGN-PHASE1 §13b](DESIGN-PHASE1.md#recorded-decision-engramd-parses-argv-strictly).

## 2. The import-scan memo never re-derived after an upgrade

**What happened.** An Engram upgrade that improved how import edges are extracted had no effect on
files that had not changed since the old version first scanned them. A user's import graph stayed
at whatever scanner version had first seen each file.

**Mechanism.** `file_import_scan` memoised the scan on `blob_sha` alone: an unchanged blob needs no
rescan. That is right for content and wrong for code, because the thing that changed was the
scanner. A derived consequence, not an observation: migration 0004 added `file_import.symbols` as a
nullable column with no back-fill, so rows written before 0004 carried no symbol names, and the
blob-only memo meant an unchanged file would never be re-scanned to fill them in. Symbol narrowing
keeps the whole-file warning for such an edge, so this lost precision, not safety.

**How it was found.** While designing the views, which are all built on those edges. The design
record lists it as "a production defect these views would otherwise inherit".

**What changed.** Migration 0005 added `file_import_scan.scanner`, and `engram_graph::SCANNER_VERSION`
joined the memo key. `DEFAULT 0` makes every inherited row older than any scanner a build ships, so
the next full pass re-derives each file once. That pass also moved off the thread that closes
bursts to a one-shot thread per repository, which made it concurrent with the burst path's own
refresh. It is fenced by `derived_seq`, allocated from `meta.derive_seq` inside the write
transaction: the pass writes or prunes a row only if that row is older than the sequence the pass
took before reading anything. A sequence and not a clock, because ordering is the correctness
mechanism and a wall clock can step backwards.

**What Engram guarantees now.** An upgrade that bumps `SCANNER_VERSION` re-derives every file once,
with no file edited, and while that pass runs the views report `scan_in_progress` and
`scan_stale_files` rather than a stale graph presented as current. Measured on a 20 522-file corpus,
release build: the pass declined 30 writes, one per file a burst had rewritten while it ran
(`writes_declined=30`), and `scan_stale_files` settled to 0.

The upgrade and the fence, in order. Source: [`diagrams/scan-memo-fence.mmd`](diagrams/scan-memo-fence.mmd),
drawn from `crates/engramd/src/imports.rs`, `crates/engram-store/src/imports.rs`,
`crates/engramd/src/repo.rs` and `schema/0005_scan_version.sql`. Each of the 30 declined writes is
the `replace_for_file_if_older` step in the middle of it.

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

**Sources.** Commit `d8e8032` (item 1); `schema/0005_scan_version.sql` header;
`schema/0004_import_symbols.sql`; tests `a_scanner_bump_re_derives_edges_with_no_file_content_changing`
(`crates/engram-store/src/imports.rs`) and
`a_database_at_version_four_upgrades_in_place_and_back_fills_the_scanner`
(`crates/engram-store/tests/schema_conformance.rs`);
[DESIGN-PHASE1 §3](DESIGN-PHASE1.md#what-migration-0005-added) and
[§13b](DESIGN-PHASE1.md#recorded-decision-version-the-scan-memo-migration-0005).

## 3. `restore --before` deleted an unrelated notes file

**What happened.** The first time the CLI was pointed at a real repository, a clone of this one,
`restore --before <intent>` deleted a notes file the developer had written during the agent's
session and that the agent never touched.

**Mechanism.** `restore --before <intent>` was a whole-worktree restore to the snapshot taken when
the intent began. That snapshot predates anything created afterwards, so restoring the whole tree
to it deleted every file created since, including the developer's own.

**How it was found.** By running the product on real code. The acceptance test had created exactly
such a file and never asserted that it survived, so the suite was green while the product broke
acceptance criterion 4: every unrelated change made in that window survives.

**What changed.** The two operations were split. `restore --before <intent>` undoes what that
session did and is scoped to the paths the intent touched. `restore <snapshot>` makes the worktree
match a snapshot, whole. `--paths` overrides both. The acceptance test now asserts the notes file
(`NOTES.txt` in the fixture) survives, unchanged and untracked.

**What Engram guarantees now.** An intent restore touches only the intent's paths and says how many
other changes it leaves alone. The synthetic walkthrough below shows it. The residual risk is
recorded: a file written by a shell command inside the session window is attributed to the
session and reverted with it, because only editor saves can be told apart and no editor reports
them yet.

**Sources.** Commit `05ccd7e`; the `effective_filter` doc comment in `crates/engramd/src/engine.rs`;
the `NOTES.txt` assertions in `crates/engram-cli/tests/acceptance.rs`;
[DESIGN-PHASE1 §13, "What step 6 changed about restore semantics"](DESIGN-PHASE1.md#what-step-6-changed-about-restore-semantics).

## 4. A whole-tree `undo` deleted work done after the restore

**What happened.** `engram undo` deleted files created between a restore and its undo.

**Mechanism.** The design said undo works "via its pre-image", and the first implementation read
that as a whole-worktree restore to the pre-image. The pre-image is captured immediately before the
restore, so it predates anything created after it, and restoring the whole tree to it removed that
work. The same misunderstanding as case 3, in a different code path.

**How it was found.** The record does not say how it was first noticed. It was fixed in the
gap-closure commit that also added `redo`, and the fix was verified by reverting it and watching
the test fail.

**What changed.** Undo puts back only the paths the restore touched, read from `restore_op`, which
records that set before the first operation runs. `redo` recovers its scope the same way, so it can
never be wider than what was undone. `restore.undoes_restore_id`, in the schema since 0001 and
never populated until then, records what each undo reversed, so undo and redo alternate
indefinitely.

**What Engram guarantees now.** A file created after a restore survives `undo`, `redo` and a
second `undo` (synthetic walkthrough below).

**Sources.** Commit `c04aea1`;
[DESIGN-PHASE1 §6, "`undo` is path-scoped, and that is a correction"](DESIGN-PHASE1.md#undo-is-path-scoped-and-that-is-a-correction);
§17 step 6a; `undoes_restore_id` in `crates/engram-store/src/restores.rs`.

## 5. Symbol narrowing cleared an importer it should have warned about

**What happened.** A restore that changed a method of a Rust type told an importer of that type
that nothing it used had changed. That is a false *clear*, the one direction narrowing must never
fail in, because it removes a warning from in front of a destructive operation.

**Mechanism.** The declaration matcher was line-oriented, so methods inside an `impl` block were
picked up as top-level symbols. A method edit was credited to the method, not to the type the
`impl` describes, and an importer of the type was told its symbol was unchanged.

**How it was found.** It was one of four bugs fixed in the same commit, whose message says three
of the four were found by running the feature rather than by testing it; it does not say which
three. A sibling in the same commit:
`changed.is_empty()` conflated "could not analyse" with "definitely nothing changed", so a
whitespace-only reformat warned about every importer in the repository.

**What changed.** The matcher tracks brace depth, so "top level" means top level, and an `impl T`
block is attributed to `T` (`rust_impl_target`). Change detection hashes a block per symbol, with
comments and strings stripped and whitespace ignored.

**What Engram guarantees now.** Three cases refuse to narrow and keep the whole-file warning: an
edge with no recorded symbols (a glob, a namespace import, any Go package import), a file from
which no symbols could be extracted, and an unreadable blob. "Being unable to refine must never
look like being able to clear." The guide shows narrowing removing an importer that used only an
unchanged symbol ([USER-GUIDE §5](USER-GUIDE.md#restore---before-intent-undo-one-session)).

**Sources.** Commit `30b1594`; `rust_impl_target` in `crates/engram-graph/src/symbols.rs`;
[DESIGN-PHASE1 §6, "Symbol-level narrowing"](DESIGN-PHASE1.md#symbol-level-narrowing), §14
decision 18, §17 step 6c.

## 6. The symbol index said `complete: true` after dropping 101 files

**What happened.** On a 1 101-file fixture, `engram architecture symbols --file src/a/ --limit 5000`
published "1 000 of 1 000 files read, complete", with no next page. 101 matching files were dropped,
counted nowhere, and unreachable.

**Mechanism.** `views::architecture::symbols` took the first `SYMBOL_FILES_PER_REQUEST` (1 000)
files of the filtered set before handing it to the read budget. The budget sets "files needed" from
the list it is given, so cutting the list first hid the shortfall from the ledger that exists to
report it.

**How it was found.** By the cross-feature verification on a generated large corpus. Earlier
verification had only run small pages, where the cut never happens.

**What changed.** The file filter and the cursor narrow the scope and the budget bounds it, with no
cut in between. `next_cursor` is set when the row limit stopped the page or when the ledger is
incomplete. On the same fixture the answer became "1 000 of 1 101, 101 over budget, complete false"
with a next page holding the remaining 100 rows, no overlap and no gap.

**What Engram guarantees now.** A page the file budget stopped says so and offers the next page.
**The same class of defect is still open elsewhere.** The review of `801bc5f` treats "an empty or
partial answer published as complete" as a recurring class and found more instances of it: H1 (the symbol index
drops importers inside its own scope and still says `Complete`), H2 (the graph's 20 000-edge cap is
unreported), M1 and M2 (unmeasured history shown as zeros or as "measured"), M3 (unread manifests
ignored by dead-code tiering) and L1 (the graph's symbol level cannot page past its budget). None of
those is fixed. *Since then:* H1, H2, M1, M2 and M3 are fixed on branch `fix/review-findings`
(`13503b3`, `85b4263`, `9743ba8`, `2adcfca`, `bc029c6`), and a count from a budget-stopped read now
says on its own line that it is a lower bound (G7). L1 is still open.

**Sources.** Commit `801bc5f` (item 1); test
`a_page_the_file_budget_stopped_offers_a_next_page_and_not_only_a_reason`
(`crates/engramd/src/views/architecture.rs`);
[DESIGN-PHASE1 §13b, "the derivation ledger"](DESIGN-PHASE1.md#recorded-decision-the-derivation-ledger).

## 7. Four daemon lifecycle bugs found on a remote test host

**What happened.** Within minutes of installing Engram on a remote test host, four daemon bugs
appeared that the test suite could not reach. `engram stop` reported success while the daemon kept
running, leaving four orphaned daemons in one run. A daemon whose socket file had been removed kept
running, unreachable. A cleanup command that deleted the lock file produced two live daemons, each
certain it was the only writer to the index. And an idle daemon never exited.

**Mechanism.** The same shape each time: the daemon carried on while an assumption under it had
stopped being true. The accept loop blocked, so the shutdown flag went unread. `flock` binds to an
inode, so deleting the lock file left the holder locking an unlinked inode while the next daemon
locked a fresh file at the same path. The idle timeout was specified and never implemented.

**How it was found.** By deploying to a real machine, not by tests.

**What changed.** All four go through `lifecycle::Sentinel`, which re-checks on an interval that
the socket and lock paths still resolve to this process's own inodes, and that an unattached daemon
has not been idle past its timeout. Losing a resource exits without deleting whatever now sits at
that path, because it belongs to another daemon. A fifth, smaller fix: `engram init` waits, bounded,
for the watcher to be running before it prints "Watching".

**What Engram guarantees now.** One writer per index, checked by identity rather than existence.
`engram stop` stops the daemon; every example in the user guide ends with `engram stop` followed by
an empty `pgrep -x engramd`.

The case as a timeline. It holds only what this entry states: the record does not say in which
order the four bugs appeared, so the diagram gives them one period. Source:
[`diagrams/deploy-incident-timeline.mmd`](diagrams/deploy-incident-timeline.mmd), drawn from this
entry alone.

```mermaid
timeline
    Installed on a remote test host : the test suite could not reach any of what follows
    Within minutes, four bugs (the record gives no order) : engram stop reported success while the daemon kept running, leaving four orphaned daemons in one run : a daemon whose socket file had been removed kept running, unreachable : a cleanup command that deleted the lock file produced two live daemons, each certain it was the only writer : an idle daemon never exited
    The fix : all four go through the lifecycle Sentinel, which re-checks that the socket and lock paths still resolve to this process's own inodes, and the idle timeout of an unattached daemon : losing a resource exits without deleting whatever now sits at that path : a fifth fix, engram init waits, bounded, for the watcher before it prints Watching
    What is guaranteed now : one writer per index, checked by identity rather than existence : engram stop stops the daemon
```

**Sources.** Commit `b189137`; tests `a_removed_socket_stops_the_daemon`,
`a_replaced_lock_file_stops_the_daemon` and
`losing_the_socket_or_lock_must_not_delete_the_replacement` in `crates/engramd/src/lifecycle.rs`;
[DESIGN-PHASE1 §13, "Four daemon bugs found by deploying to a remote host"](DESIGN-PHASE1.md#four-daemon-bugs-found-by-deploying-to-a-remote-host).

## Synthetic walkthrough: cases 3 and 4, reproduced

**Synthetic and reproducible. Not a customer story.** A scratch repository built by the script in
[USER-GUIDE §18](USER-GUIDE.md#18-the-scratch-repository-script), with its own `ENGRAM_STATE_DIR`
under `/tmp`. An agent session "change makeUser to trim names" edits `src/models.ts` and
`docs/api.md` over MCP; afterwards the user writes `NOTES.txt`.

Case 3: an intent restore leaves `NOTES.txt` alone, and a snapshot restore would delete it.

```text
$ engram restore --before 01M5R2GVWRDFRR22PV7G42J0GF --dry-run
Restoring to snapshot 1C6CBEF9 would change 2 file(s):
  2 write, 0 delete, 0 chmod, 0 mkdir, 0 rmdir, 0 symlink

  docs/api.md
  src/models.ts
[… 12 lines cut]
Your branch, HEAD and staged changes are not touched. This is undoable.
[exit 0]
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
$ engram restore --before 01M5R2GVWRDFRR22PV7G42J0GF --yes
Restored 2 file(s) to snapshot 1C6CBEF9.

Your working tree now differs from HEAD — `git status` will show the restored
content as uncommitted changes. Engram moves files; git is yours to drive.

Undo this:  engram undo
[exit 0]
$ cat NOTES.txt
my own notes, nothing to do with the agent
[exit 0]
```

Case 4: a file written after the restore survives undo, redo and undo.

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
