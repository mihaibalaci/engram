# Engram use cases

Five situations, each with the commands to run in order. Every command here was run for the
[user guide](USER-GUIDE.md), and the comment beside it names the guide section that documents it.
Most of those sections show that exact invocation with its real output. Three show a different
invocation of the same command, and their comments say which one.
`<intent>` and `<snapshot>` stand for full 26-character ids; the short ids `engram list` prints are
refused (G1, [README Known gaps](../README.md#known-gaps)).

Use cases 1 and 2 are why Engram exists. Cases 3 to 5 use the read-only views, which are a
convenience. For when Engram adds little and another tool fits better, see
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

## When to use something else

- **One agent, good built-in checkpoints, frequent commits.** The agent's own undo (Claude Code
  `/rewind`, Cursor checkpoints) plus `git` covers most of what Engram would. `/rewind` also
  rewinds the conversation, which Engram cannot. Engram still adds value here when the agent
  changes files through bash commands, which `/rewind` does not cover.
- **History shared across a team.** Engram's index is local to one machine; nothing syncs it.
- **A call graph, test impact or deep code-health analysis.** Engram's views are built from import
  edges, edit bursts and the git log, with no call sites. Use
  [Repowise](https://github.com/repowise-dev/repowise) for that.
