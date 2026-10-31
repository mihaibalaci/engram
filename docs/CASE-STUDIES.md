# Engram case studies

Each entry is something that happened while Engram was being built, taken from the commit messages
and the design record in this repository. No user, company or outcome here is invented, and where
the record is silent, so is this file. Every entry has the same parts: what happened, the
mechanism, how it was found, what changed, what Engram guarantees now, and its sources.

Finding ids (H1, M1, …) refer to the code review of `801bc5f` and are defined in
[README, Known gaps in the views](../README.md#known-gaps-in-the-views-review-of-801bc5f).

Cases 8 to 13 are from the centralized-tier build (2026-10-26 to 2026-10-28). Their finding ids
(M-1, M-2, SEC-UI-1, SYNC-1 and so on) are the ones the build's own design and code reviews gave;
those review notes are task notes that are not committed to this repository, so each entry cites the
commit whose message states the finding and the test that now guards it. Where the commit and the
repository do not say something, the entry says so. None of these cases involves a user, a customer
or a production system: the server has been deployed once, for testing.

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
    FITS -->|"yes"| OPEN["Store::open_writer(engram.db)<br/>apply pragmas, then migrations up to SCHEMA_VERSION 7"]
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
those is fixed. *Since then:* H1, H2, M1, M2 and M3 are fixed on `main`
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

## 8. The Postgres tests were blocked, and the user chose the test host's database

**What happened.** The brief for the server required integration tests against a real PostgreSQL
and said not to skip them silently. At the first server phase the Mac had none: `which postgres
psql pg_ctl` found nothing, `brew list` had no Postgres formula, `docker info` showed a client with
the daemon stopped, and nothing listened on 5432. The build paused and asked whether to install
one on the Mac. The user answered to do the installation on the test host, 172.16.10.41. PostgreSQL
16.15 went there (listening on localhost only), with a test-only role that could create databases.
The tests reached it from the Mac through an SSH tunnel on `127.0.0.1:15432`. At a later phase the
same question came up again, and the user chose the same host's database through the same tunnel
rather than installing anything on the Mac.

**Mechanism.** The server's tests create and drop a database per test, so they need a server
with a role that can create databases. Without `ENGRAM_TEST_DATABASE_URL` the harness fails with
"set ENGRAM_TEST_DATABASE_URL" instead of passing, which is how a missing database became a
question to the user and not a green run that had tested nothing.

**How it was found.** By checking for Postgres before writing the first test that needs it, as the
brief said to.

**What changed.** The Postgres-gated tests are marked `#[ignore]` and run with
`ENGRAM_TEST_DATABASE_URL` set. 73 passed against PostgreSQL 16.15 at the end of the work, and all of
them passed again after `959e35d` (that later count was not recorded).

**What this left behind, as the record states it.**

- The 200-event push latency was measured through the SSH-tunnelled database: p95 4 775 ms against a
  500 ms target. That figure includes the tunnel, so it neither meets nor misses the target for a
  local database. It is listed as not verified.
- A test role, `engram_test`, remains on the host, and two files with the host credentials remain
  in `/tmp/engram-deploy` on the Mac. Both are listed in the final report for the user to
  decide on.

**What is guaranteed now.** The Postgres tests cannot silently pass without a database. In the record they
have only run against that one host's database.

**Sources.** Commit `f2d872f` (the test database harness) and the README's "Building" section; the
build's verification and final-report notes, sections "Real Postgres", "Not verified" and U-4 (not
committed). The two answers are paraphrased from those notes.

## 9. Every browser route answered 400 once TLS was on

**What happened.** In TLS mode the server's Host check rejected every request that arrived over
HTTP/2. HTTP/2 has no `Host` header: a browser sends the `:authority` pseudo-header instead, which
hyper exposes in the request's URI authority. The check read only `Host`, so each browser route
would have answered `400 bad_host`. The test suite had not caught it. The record does not say why;
the fix commit says only that `tests/tls.rs` "now negotiates h2", which suggests the earlier test
client did not use HTTP/2 (an inference).

**Mechanism.** The Host check exists to defeat DNS rebinding. It compared the request's `Host` to
the configured public URL and did not look anywhere else. Over ALPN-negotiated HTTP/2 the header is
absent, so the comparison failed for a legitimate browser.

**How it was found.** The first behaviour review of the server core, and the security review of the
same phase, both raised it as a blocking finding (M-1 in one, SEC-2 in the other).

**What changed.** `host_matches` now reads the `Host` header and the URI authority. At least one
must be present, every one present must match the configured authority, and two `Host` headers are
refused. A side effect: an absolute-form HTTP/1.1 request whose URI authority differs from `Host`
is now refused too. The TLS test now negotiates HTTP/2 with a dev-only client. The commit records
that `/login` over HTTP/2 answers 200, that a foreign `:authority` answers 400 `bad_host`, and that
the new test fails (400 against 200) when the old Host-only check is put back. The same commit
bounded silent TLS connections (a first-request deadline of 10 s, an HTTP/1.1 header and idle
timeout of 30 s, HTTP/2 keep-alive pings).

**What is guaranteed now.** Over HTTP/1.1 and HTTP/2 alike, a request is accepted only if every
authority it carries matches the configured public URL. **Not guaranteed:** M-10, found later by
the second review, is still open. After the first request an HTTP/2 connection is not closed for
idleness (hyper's keep-alive pings keep a live peer's connection open), although the review found
a module comment that says idle time is bounded. TLS mode has been tested (`tests/tls.rs`, 5 of 5 passed) and never
deployed on a network address.

**Sources.** Commit `8596726`; `host_matches` in `crates/engram-server/src/http/guard.rs`; tests
`host_or_authority_must_match_and_both_must_agree` (same file) and
`silent_tls_clients_are_closed_at_every_phase` in `crates/engram-server/tests/tls.rs`; README Known
gaps (TLS mode, M-10).

## 10. A path segment written itself into the append-only audit log

**What happened.** The login callbacks take the identity provider's id from the URL path. When the
id was not a configured provider, the server still used it as the "provider key" in a warning log
line and in the `detail` of an `audit_log` row. A request with a long id, or one containing an
encoded newline, could therefore put text of the sender's choosing, of any length, into the log and
into the audit table.

**Mechanism.** The callback handlers did their work (limiter, state check, failure handling) before
checking that the provider existed, so the untrusted segment reached the writers. The audit log is
append-only by trigger (decision #35 in [DESIGN-PHASE1 §14](DESIGN-PHASE1.md#14-recorded-decisions)), so a
row written this way cannot be edited or deleted through SQL.

**How it was found.** The first behaviour and security reviews of the server core (M-2 and SEC-1).

**What changed.** `complete()` now answers 404 for an unconfigured OIDC id, and for the GitHub
callback when `[github]` is absent, before the login limiter, the state check and any log or audit
write. So every provider key that reaches `tracing` or `audit_log.detail` is a configured id. The
test `a_callback_for_an_unconfigured_provider_is_404_and_writes_nothing` sends an id of more than 300
characters containing `%0A`, an unknown short id, and the GitHub callback; all three get 404, no
`login_failure` row is written, 25 more requests are not counted by the limiter, and a configured
provider still writes its row.

**What is guaranteed now.** Only configured provider ids reach the log and the audit log. A
companion fix in the same phase (M-8, `50897fd`) made configuration parse errors stop quoting the
offending line, so a secret in `server.toml` cannot reach the log through an error.

**Sources.** Commit `646a971`; `pages::complete` in `crates/engram-server/src/http/pages.rs`; test
in `crates/engram-server/tests/oidc.rs`; commit `50897fd`.

## 11. One intent detail could return hundreds of megabytes

**What happened.** The server's intent-detail response returned every burst, snapshot and restore
row of an intent, and the risky-files view returned all the visible repositories in one response. A single
intent with many events, or an account that could see many repositories, could make one request
read and send a very large response. The security review rated it MEDIUM and blocking (SEC-UI-1).
Its estimate of the worst case for intent detail was about 512 MB; after the fix, about 7 MiB.

**Mechanism.** The queries had no row or byte cap on what they returned. The fix adds them.

**How it was found.** The review of the server UI phase (SEC-UI-1, with UI-1, UI-3 and UI-5).

**What changed.** Each kind in intent detail (bursts, snapshots, restores) is capped at 1 000 rows
and at 2 MiB of bodies, computed in SQL over the body sizes so that only the rows shown leave the
database. The response says how many it cut (`not_shown`, `truncated`) and the page prints "N more
snapshots not shown". Risky files are paged, at most 200 repositories and 8 MiB per page, with a
cursor and a Load more button. Lists of users, teams, repositories, devices and filters are cut at
5 000 with a truncated flag. The tests `intent_detail_is_bounded_per_kind_and_counts_what_it_cut`
and `risky_files_pages_by_name_within_a_row_and_byte_budget` fail when the budgets are set to the
largest value: one run showed 13 rows with 0 cut, the other a page of 10 052 453 bytes.

**What is guaranteed now.** A request to these endpoints is bounded in rows and bytes, and the
screen says what it left out. **Not guaranteed:** UI-7, admin risky files at 1 million events
took 294 ms p95 against a 300 ms budget and grows with history; UI-8 and UI-9 are open (cut filter
lists are not shown; Load more has no in-flight guard).

**Sources.** Commit `d607b33`; `intent_detail` and `DETAIL_ROWS` and `DETAIL_BYTES_PER_KIND` in
`crates/engram-server/src/db/read.rs`; tests in `crates/engram-server/tests/visibility.rs`.

## 12. A committed `[sync]` restriction was missed, and one spelling still is

**What happened.** A repository can commit an `engram.toml` with `[sync] allow = false` or
`[sync] prompts = "exclude"`, and the laptop must obey it. The reader that decides this is line
based, not a TOML parser. The security review of the laptop-side sync found that valid TOML
spellings of the header were not read as the sync table: the fix lists `[sync] # c`, `["sync"]`,
`['sync']`, `[[sync]]` and a header with a leading byte-order mark. A restriction written that
way would be skipped, and the consequence the review named is that a committed restriction is
ignored and prompt text is sent. A second finding: the file was read without checking what it was,
so a symlink or a very large file was not refused up front. The fix's test uses a symlink to
`/dev/zero`. (The first-round review text
is not in the repository; this is from the fix's commit message and the second-round review.)

**Mechanism.** A reader that recognises the literal `[sync]` fails open on anything it does not
recognise, which for a restriction means no restriction.

**How it was found.** The security review of the sync phase (SYNC-1, MEDIUM and blocking; SYNC-2).

**What changed.** Headers are reduced to their key path, with comments, whitespace and quotes
removed, so all those spellings open the table. A header it cannot understand, `[sync.x]`, or any
top-level key whose first part is, or may be, `sync` (including `sync = { ... }`) closes sync
instead. The file is read only if it is a regular file (checked with `symlink_metadata` and again
on the open handle), at most 64 KiB, and UTF-8; anything else closes sync. Tests:
`every_spelling_of_the_sync_header_opens_the_table`, and a `/dev/zero` symlink that must be refused
in under 2 seconds.

**What is guaranteed now.** The unreadable or unrecognised cases fail closed. **Not guaranteed
(SEC-F4, open, low):** the reader has no notion of multi-line values. A line that starts with `[`
inside a multi-line string or array ends the root table for it, so a later root-level `sync = {
allow = false }` is ignored and the file reads as open. It needs a contrived file, and sync stays
opt-in per clone, so the effect is that a committed restriction is dropped. It is not fixed.

**Sources.** Commit `a510f73`; `crates/engramd/src/sync/toml_gate.rs` and its tests; README Known
gaps (SEC-F4); [USER-GUIDE §19, `engram sync`](USER-GUIDE.md#engram-sync).

## 13. Logging in to a second server while signed in to the first

**What happened.** The review of the laptop-side sync raised, as a behaviour finding (SYNC-3,
MEDIUM), what should happen when `engram login` is run against a different server while the
machine is already a client. The reason it matters is in the data model: the queued events and the
per-repository opt-ins belong to the server they were opted in for, and the outbox holds up to
200 000 pending rows. The review's original wording is not in the repository, so this entry does
not claim what the old code did beyond what the fix changes. Because the fix changed what the user
sees, the build stopped and asked the user, and the user chose "option A".

**Mechanism.** One outbox, one set of opt-ins and one device token per laptop, and no record of
which server a queued event was meant for. A login to another server would have to keep, move or
drop them.

**How it was found.** The review of the sync phase (SYNC-3).

**What changed.** While in client mode, a login to any server other than the configured one is
refused before that server is contacted: "already signed in to <A> as <identity>; run `engram
logout` first". The check runs again when an approval completes. Servers are compared in normalised
form (scheme, lower-cased host, effective port, path without a trailing slash). A login to the same
server keeps the queue and the opt-ins, which is the recovery path after a rejected token. Switching
servers is `engram logout`, which deletes what was queued and now says how many: "Deleted N queued
event(s) that had not reached the server." The test
`a_login_to_another_server_is_refused_and_changes_nothing` checks the message, that sign-in,
opt-ins and outbox rows are unchanged, and that the second server received zero requests.

**What is guaranteed now.** Queued events and opt-ins are never carried from one server to another
by a login. **Not guaranteed (SYNC-9, open, low):** gap counts survive logout, so after switching,
the first batch to the new server can report a gap earned on the old one (a count and a time, not
content).

**Sources.** Commit `574a6f4`; `refuse_other_server` in `crates/engramd/src/sync/rpc.rs`; tests in
`crates/engram-cli/tests/sync_client.rs` and `crates/engramd/src/sync/rpc.rs`;
[USER-GUIDE §19, `engram login` and `engram logout`](USER-GUIDE.md#engram-login-and-engram-logout).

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
