# Engram use cases

Eleven situations. Cases 1 to 5, and 9 to 11 (added 2026-10-31 for `engram run` and `engram rewind`), are for one developer on a `local` install, each with the commands to
run in order. Cases 6 to 8 are for the optional team tier ([guide §19](USER-GUIDE.md#19-the-centralized-tier)):
a team lead, an admin and a security reviewer, who need a server (`engram install --mode server`)
and laptops in `client` mode. Cases 6 to 8 are screens and a few commands, and say how much of each
has been verified. Every command in cases 1 to 5 was run for the
[user guide](USER-GUIDE.md), and the comment beside it names the guide section that documents it.
Most of those sections show that exact invocation with its real output. Three show a different
invocation of the same command, and their comments say which one.
`<intent>` and `<snapshot>` stand for full 26-character ids; the short ids `engram list` prints are
refused (G1, [README Known gaps](../README.md#known-gaps)).

Use cases 1 and 2 are why Engram exists. Cases 3 to 5 use the read-only views, which are a
convenience. Cases 6 to 8 are oversight, not recovery: they serve someone other than the person
whose work is recorded, and the tier adds no recovery feature. For when Engram adds little and another tool fits better, see
[When to use something else](#when-to-use-something-else) at the end, and the README's
["Why use it"](../README.md#why-use-it).

## 1. An agent's edit went wrong and you want the tree back

**Need.** An agent session changed several files, something broke, and you want to put back what
that session did without losing anything else you have done since.

**Commands.**

```sh
engram list                                   # find the session by its title      (guide §2)
engram show <intent>                          # full id, files, restore point     (guide §2)
engram diff <intent> --stat                   # what it changed                   (guide §4)
engram restore --before <intent> --dry-run    # the plan, nothing touched         (guide §5)
engram restore --before <intent> --yes        # do it                             (guide §5)
git status --short                            # restored content shows as uncommitted changes
engram undo                                   # if that was wrong                 (guide §6)
```

**What to read in the output.** The plan's file list is the whole scope; check it before applying.
"N other change(s) are outside your path filter and will be left alone" counts your own changes
the restore will not touch. The connected-files list names files outside the scope that use a
symbol the restore changes; add them with `--paths` if they should go back too.

**Watch out for.**

- `engram restore <snapshot>` is a different operation: it makes the whole tree match the snapshot
  and deletes files created since. In the guide's run its plan deleted `NOTES.txt`, which the agent
  never touched ([guide §5](USER-GUIDE.md#restore-snapshot-the-whole-tree-at-a-moment)).
- Files written by a shell command while the intent was open count as the agent's and are reverted
  with it ([DESIGN-PHASE1 §13](DESIGN-PHASE1.md#what-step-6-changed-about-restore-semantics),
  "mixed authorship").
- `undo` reverses only the paths the restore wrote, so files you create after restoring survive
  it ([guide §6](USER-GUIDE.md#6-undo-and-redo)).
- If an agent is still running, tell it, or let Engram do so: the next tool call it makes carries a
  notice ([guide §13](USER-GUIDE.md#13-notices)). If the agent restored through MCP itself, it gets
  no notice, because it already has the result.
- If `engram show <intent>` lists no files, the session recorded no changes and there is nothing
  to undo. Both intent forms then refuse and change nothing (G5). From the guide's re-run, where
  the only change after the intent was a hand-written `LATER.txt`
  ([guide §5](USER-GUIDE.md#an-intent-that-recorded-no-paths-is-refused)):

  ```text
  $ engram restore --before 01M5SX26TP1AJMA7F16ZPPZZ46 --dry-run
  engram: intent 01M5SX26TP1AJMA7F16ZPPZZ46 recorded no file changes, so a restore scoped to it has no paths and nothing was changed. To make the whole working tree match a snapshot, run `engram restore 01M5SX26THP47Y1Z895PDMRYK8`; it deletes files created after that snapshot.
  [exit 1]
  ```

  The command it names is `restore <snapshot>`, the whole-tree form in the first point above:
  dry-run it before applying it.

## 2. You want to restore one file and need to know what else breaks

**Need.** Most of a refactor was right. You want one file back and need to know which other files
were written against the version you are about to throw away.

**Commands.**

```sh
engram blast-radius --paths src/models.ts       # guide §7 shows --paths src/handler.ts
engram restore <snapshot> --dry-run --paths src/models.ts --paths docs/api.md   # guide §5
```

**What to read in the output.** "Files that import it" are import edges resolved against the tree
("depends on"). "Files that historically change alongside it" is co-change from Engram's own edit
bursts, a correlation. In the restore plan, an importer is listed only if it uses a symbol the
restore changes: in the guide, `src/handler.ts` imports `models.ts` but only `User`, which the
restore leaves alone, so it was left out, while `cli.ts` and `report.ts` use `makeUser` and stayed.

**Watch out for.**

- `--paths` takes exact paths, one per flag. `--paths 'src/*.ts'` matches nothing, and the plan
  then says "Nothing to restore" ([guide §5](USER-GUIDE.md#--paths-exact-paths-one-per-flag)).
- An importer whose imported names Engram could not read (a glob import, any Go package import)
  keeps the whole-file warning. Narrowing never clears what it cannot see.
- Co-change needs Engram to have watched the edits. A repository attached a minute ago has none.

## 3. You are new to a repository and want its structure

**Need.** A first look at how a codebase hangs together: the groups of files, the dependencies it
declares, what a given file defines and who uses it.

**Commands.**

```sh
engram architecture map --scope communities                      # guide §8
engram architecture map --scope communities --format mermaid     # guide §8
engram architecture map --limit 12                               # guide §8
engram graph --level module                                      # guide §10
engram architecture deps --kind dev                              # guide §8
engram architecture symbols --file crates/engram-cli/src/client.rs   # guide §8
engram graph --level symbol --focus file:crates/engramd/src/http.rs --limit 10   # guide §10
```

**What to read in the output.** Communities are a visual grouping from label propagation over
import edges, not module boundaries. `depts` is how many files import a file, across the whole
repository. "named by" in a one-file symbol query lists the files whose import statements name each
declaration. Every answer ends with a coverage line: file types with no import scanner contribute
nothing, which is ignorance and not a finding.

**Watch out for.**

- A count that reads "at least N … — a lower bound" comes from a request the read budget stopped
  (1 000 files or 1 200 ms). Narrow it with `--file`, `--symbol` or `--focus`, or follow the
  `-- more:` line
  ([guide §8](USER-GUIDE.md#a-page-the-budget-stopped-counts-are-lower-bounds)).
- On a repository with more than 20 000 import edges, `graph` draws the first 20 000 and says so on
  an `import edges` line; its repository totals still count every edge (H2, fixed).
- `architecture map --scope communities --format dot|mermaid` draws the communities and the
  edges between them, for a picture of the groups rather than the files (M5, fixed;
  [guide §8](USER-GUIDE.md#architecture-map-the-import-graph-and-its-communities)).
- `architecture symbols` with a directory, `--symbol` or `--kind` names importers on the same page
  too (H1, fixed). If an importer lookup reached its 5 000-edge limit, the rows past it say "could
  not tell" rather than "no import statement".
- There is no call graph anywhere. An import is not a call.

## 4. You are about to refactor and want the risky files first

**Need.** Before changing a module, find the files that change often, that many others depend on,
and that one person mostly wrote.

**Commands.**

```sh
engram health --limit 10                                          # guide §9
engram health --hotspots --lens churn --window 30 --limit 10      # guide §9 shows --lens churn --window 30
engram health --ownership                                         # guide §9
engram blast-radius --paths src/handler.ts                        # guide §7
```

**What to read in the output.** Each input of the score is its own column, and `—` means not
measured, never zero. A row's "score over 75% of the weights" says which dimensions were missing for
that file. `--lens` changes which value is printed first, never the order. Ownership is the author
distribution from git, with a bus factor per file.

**Watch out for.**

- On a repository Engram has just attached, co-change fan-out is `—`, because no edit burst has
  been seen yet, and each score says it is over the 85% of the weights that were measured. On a
  repository with no commits, trend and ownership print "not measured — no commits on HEAD" and no
  table (M1, M2, fixed; [guide §9](USER-GUIDE.md#9-code-health)).
- `health --trend --limit N` and `health --dead-code --window N` are refused, because neither
  flag can change those answers (M4, fixed).
- **L2:** `depts` is printed as a firm number even while the import graph is incomplete.
- Fix history is a word match on commit subjects. Ownership is raw git identity with no mailmap.
- Test coverage, security findings, performance, documentation drift and complexity are not
  measured at all, and every health answer says so.

## 5. You suspect files change together without importing each other

**Need.** Find pairs like a handler and its documentation, or code and a fixture, that always move
together but that no import statement connects.

**Commands.**

```sh
engram architecture coupling                                      # guide §8
engram architecture coupling --format mermaid                     # guide §8 shows it without --format
engram blast-radius --paths src/handler.ts                        # guide §7
```

**What to read in the output.** `a→b` is the share of `a`'s edit bursts that also wrote `b`; the
guide's run found `docs/api.md` written in every burst that wrote `src/handler.ts`. The `bursts`
line says how many bursts were considered and how many were ignored as bulk edits. Pairs that an
import edge already explains are filtered out, and the `pairs` line counts both.

**Watch out for.**

- The pairs come from bursts Engram watched, not from git history. A clone attached a minute ago
  answers "No usable edit history yet" ([guide §8](USER-GUIDE.md#architecture-coupling-files-that-change-together-without-importing-each-other)).
- Co-change is correlation, not dependency.

## 6. A team lead wants to see what agents did across the team last week

**Need.** See what agents changed across several people and repositories in the last week: which
sessions, on which paths, and which files look risky.

**Before it works.** Each developer is in `client` mode (`engram install --mode client` or
`engram login`) and has opted the repository in (`engram sync enable`). Only events after the
opt-in reach the server, so a repository enabled today shows nothing from last week. Nobody who has
not opted in appears. An account that is not in your team, or that no team shares with you, is
invisible to you unless you are an admin
([guide §19](USER-GUIDE.md#the-team-ui)).

**Steps (screens, in the team UI).**

1. Sign in at the server's URL with the configured provider. A new account waits for an admin to
   approve it.
2. **Timeline**: filter by user, repository and a date range covering last week. Rows are intents,
   bursts, checkpoints, restores, undos and redos, newest first. A gap row says how many events
   a device could not queue.
3. Open an intent for its title and prompt (or "prompt withheld"), the paths its bursts touched, its
   snapshots, and its restores with the blast-radius table.
4. **Risky files**: per repository, the latest hotspot summary pushed by someone you can see, with
   every factor in its own column; a factor nobody measured says "not measured".

**What to read.** A restore row with a blast-radius table tells you someone restored and what that
restore left behind. It does not tell you whether the restore was right.

**What it cannot answer.**

- It shows metadata, not files. There are no file contents or diffs on the server, so you cannot
  see what a change did, only which paths changed, when and under which prompt. For the change
  itself you need the developer's repository.
- It shows only opted-in repositories and only events after the opt-in. A quiet timeline can mean
  nobody opted in.
- A member or viewer sees the same team only. Prompt text is withheld where the developer
  excluded prompts, but paths and agent and model names are still shown.
- Intents appear only if the work was grouped into one. The Claude Code and Cursor adapters have
  run only against fixtures, so a session may show as bursts with no prompt text.
- The risky files figures are churn, dependents and fan-out. They are not a quality verdict.

**Verified.** The timeline, intent detail and risky files were exercised on a scratch server with a
mock identity provider and in headless Chrome, including filtering by user and the visibility
rules. On the one test host, seven events from a test file (bursts, snapshots and a checkpoint)
reached the timeline. Intent and restore rows were never synced on that host.

## 7. An admin onboards a user and revokes a lost laptop

**Need.** Give a new developer access, put them in a team, and, when a laptop is lost, stop that
laptop from pushing.

**Steps (console, as an admin; [guide §19](USER-GUIDE.md#the-console)).**

1. The new person signs in at the server URL. Unless an auto-approve rule in the server's
   configuration matches (an email domain or a GitHub organisation), the account is `pending`.
2. **Console, Users**: approve the account and set a role (admin, member or viewer). A viewer
   cannot push. The console asks for confirmation before each action.
3. **Console, Teams**: add the person to a team. Until then they see only their own events.
4. On the developer's laptop: `engram login <server-url>`, approve the printed code at the
   server's `/device` page while signed in, then `engram sync enable` in each repository.
5. A lost laptop: **Console, Users**, revoke the device (for example "Revoke the device
   “bob-laptop”? It stops syncing until it signs in again."). To remove the person, disable the
   account: they are signed out and their devices stop syncing. The last active admin cannot be
   demoted or disabled.

**What to read.** After a revoke, the laptop's `engram sync status` and `engram doctor` say "device
rejected: this device's token is no longer valid; run `engram login`". Events keep queueing on the
laptop and stop being sent.

**What it cannot do.**

- Revoking a device stops pushing. It does not touch the laptop's files and cannot reach its
  working tree, and it does not delete what the server already holds.
- A device that is offline learns of the revoke when it next contacts the server.
- Disabling a user and disabling a repository stop new events; nothing already synced is deleted.
- Teams are managed by hand. They do not come from identity-provider groups.

**Verified.** The device login, the console actions (approve, roles, disable and enable, revoke,
teams) and the device-rejected states were exercised on the Mac against a scratch server with a
mock provider and with accelerated timers. On the test host only the device login (approved at
`/device`) and the sign-in through Dex were done; console actions were not exercised there. Real
GitHub login and company single sign-on have not been exercised at all.

## 8. A security reviewer wants the audit trail

**Need.** Know who signed in, who approved which device or user, who changed a role, and when.

**Steps (console, as an admin; [guide §19](USER-GUIDE.md#the-console)).**

1. **Console, Audit log**.
2. Filter by actor, action and time.

**What the log records.** Server start, logins (success and failure), logout, bootstrap admin,
device approve, deny, revoke, lockout and token rejection, user approve, role change, disable and
enable, team create, rename, delete and member changes, and repository enable and disable. It is
append-only: `UPDATE`, `DELETE` and `TRUNCATE` on it fail through database triggers.

**What it cannot answer.**

- **Which admin read whose activity or prompts, and when.** Console reads (all activity, a user's
  activity, the users list) write no audit row. If your review needs read-access evidence, it is
  not available, and whether to add it is an open decision.
- **It cannot tell you what a prompt said or what a change did.** It holds actions, not content.
- **It is not tamper-proof against the server's own host.** The triggers can be dropped by the
  database table owner, and the log is not shipped off the host (accepted risk A-3; no
  off-host shipping exists).
- **Retention.** Nothing is deleted, which suits an audit log and also means nothing synced can be
  purged for a deletion request.

**Verified.** The append-only behaviour and one audit row per action were tested against
PostgreSQL 16 (`tests/audit.rs` and the console tests). On the test host the audit log recorded
the device approval. Console actions beyond that were exercised on the Mac only.

## 9. You run an agent Engram has no adapter for, and want to be able to undo the run
**Need.** Codex, aider or a script edits your tree. Engram has no session adapter for it, so there is
no prompt to find, and you want to go back to just before it started.
**Steps ([guide §20](USER-GUIDE.md#20-engram-run-record-any-command-as-one-intent)).**
1. Run it under `engram run`, with a label you will recognise: `engram run --label "add retries" -- <command> [args...]`.
   The first run in a repository attaches it. Use `--agent <name>` if the command name is not the agent's name.
2. When it ends, read the summary: how many paths changed between the start and end snapshots, and how
   many would be restored automatically.
3. `engram list` shows it with the marker `run`; `engram show <run id>` lists the paths.
4. `engram restore --before <run id> --dry-run`, then `engram restore --before <run id>`. `engram undo` reverses it.
**What to read in the output.** The plan lists the run's paths only. Anything outside them is counted
and left alone. If a path was changed by someone else while the run was going, it is still in the
plan: read it before you confirm.
**What it cannot do.**
- Attribution is by time window, so your own edits during the run are attributed to it. Engram cannot tell which process wrote a file.
- The worktree is scanned before and after, which adds seconds on a large repository.
- Arguments are not stored (only the command name and the count) unless you pass `--record-args`, and a secret
  in a positional argument is then stored as typed.
- `nohup engram run -- job &` is not shielded from the hangup; use `engram run -- nohup job`.
**Verified.** With shell scripts standing in for the agent (user guide §20.1 to §20.4). No real Codex or aider was run.
## 10. Two agents ran at once, and you want to undo one of them
**Need.** Two runs overlapped in the same repository, one produced a bad change, and you do not want the
restore to take the other's work with it.
**Steps ([guide §20.5](USER-GUIDE.md#20-engram-run-record-any-command-as-one-intent)).**
1. Start both under `engram run`, each with its own `--label`.
2. Read the end block of the run that finished last. It lists contested paths: files both runs changed.
   The run that finished first says the contested paths are unknown until the other one ends.
3. `engram restore --before <run id> --dry-run` for the run you want to undo. The plan shows the paths that are only
   that run's, and lists the contested ones with the other run's id.
4. To include a contested path on purpose, add `--paths <path>`.
**What to read in the output.** A restore of the run whose paths are all contested is refused and says
so. An overlapping run that is still going makes the restore refuse and name it.
**What it cannot do.** It cannot say which of two runs wrote a contested file; it over-reports rather than
guess. Two runs that do not overlap in time never contest each other even if they changed the same file;
the earlier run's plan then says the file was changed again after it.
**Verified.** Two shell scripts that wrote overlapping files (user guide §20.5). Not verified with real agents.
## 11. You want to go back to before one prompt, files and conversation
**Need.** A Claude Code session did three things; the second one took a wrong turn. You want the files
as they were before it, and a conversation you can resume from before it.
**Steps ([guide §21](USER-GUIDE.md#21-engram-rewind-and-the-conversation-fork)).**
1. `engram adapters` (once, so the session is ingested), then `engram rewind` to list sessions.
2. `engram rewind --session <session id>` lists the prompts, newest first, with the files each changed.
3. `engram rewind --session <session id> --to <prompt id> --both --dry-run` shows both plans and writes nothing.
4. Run it without `--dry-run` and confirm (or add `--yes`). It writes the conversation fork first, then restores the
   files, and prints `claude --resume <new session id>`.
5. `engram undo` brings the files back. To drop the fork, delete the new transcript file it names.
**What to read in the output.** The code scope is the chosen prompt **and every later prompt of the session**.
The conversation plan says how many records it keeps and drops and prints the limits. The state "before a prompt" is
the newest snapshot at or before it, so it is approximate.
**What it cannot do.** The fork keeps the conversation text up to the chosen point. It cannot reconstruct the
model's context beyond that, tool state, or anything Claude Code keeps outside the transcript. It is a new
file, not a rewind of the running session. There are no Summarize actions, and Cursor sessions cannot be forked.
It is refused for the first prompt, for a prompt with no matching transcript record, and when the conversation
before the prompt ends in a tool call with no result.
**Verified.** Against a synthetic transcript written by a script (user guide §21): the fork is created, the original
is byte-identical, the new session id is in every record. **Not verified: that a real `claude --resume` loads the
fork.** No `claude` was installed on the machine and no model was called.
## When to use something else

- **One agent, good built-in checkpoints, frequent commits.** The agent's own undo (Claude Code
  `/rewind`, Cursor checkpoints) plus `git` covers most of what Engram would. `/rewind` also
  rewinds the conversation in place and can summarise it; Engram only writes a best-effort copy of
  a Claude Code transcript (case 11). Per Claude Code's
  [checkpointing docs](https://code.claude.com/docs/en/checkpointing), `/rewind` does not track a file
  that only Bash commands changed (changes Bash makes to a file Claude had already edited are
  rewound), and does not restore subagent edits, external edits, or symlinked or hard-linked files.
  Engram can still add value here when the agent changes files that way, because it watches the
  filesystem.
- **History shared across a team.** *Superseded (2026-10-28):* in `local` mode the index stays on one
  machine and nothing syncs it. In `client` mode, metadata for repositories you opt in is pushed to
  your team's server (cases 6 to 8). The server never has file contents or diffs, so it is not a way to
  share the code or its history. Use git for that.
- **A team that cannot accept prompts and paths on a central server.** Stay in `local` mode, or use
  `client` mode with prompts excluded and weigh that paths, agent names and model names are still sent.
- **A hosted product with a vendor, support and a compliance statement.** Engram's server is
  self-hosted and has been deployed once as a test. It has no production hosting, no company
  sign-in integration, no retention and no support.
- **A measured verdict on how well agents work.** The team views show activity, not quality.
- **A call graph, test impact or deep code-health analysis.** Engram's views are built from import
  edges, edit bursts and the git log, with no call sites. Use
  [Repowise](https://github.com/repowise-dev/repowise) for that.
