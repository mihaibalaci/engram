//! Which files move together, and what that means for a scoped restore.
//!
//! # The question this answers
//!
//! `restore --before <intent>` reverts the paths one session touched and deliberately leaves
//! everything else alone. That scoping is what makes the operation safe — it is why an
//! unrelated notes file survives — but it has a consequence nobody was being told about: if a
//! file *outside* the scope is tightly coupled to one *inside* it, the restore leaves the two
//! halves disagreeing. Reverting `auth.rs` while leaving the `token.rs` that was written
//! against it is locally correct and globally wrong.
//!
//! So this is not a code-comprehension feature. It is a correctness warning on the operation
//! Engram already owns, and it is the same class of defect as the whole-worktree `undo` bug:
//! an operation doing exactly what it was told and still leaving the tree in a state the user
//! did not want.
//!
//! # Why co-change rather than static analysis
//!
//! A call graph is the obvious answer and the wrong first move. Getting one right across the
//! languages people actually use is an enormous amount of work — the tools that do it well
//! validate against compiler output — and it would be a new dependency, a new parser per
//! language, and a new category of silent wrongness.
//!
//! Co-change needs none of that. `file_change` already records which paths were written in
//! which burst, and a burst is a **tighter** signal than the commit-level co-change other
//! tools use: it is the set of files an agent wrote inside one debounce window, attributed to
//! one declared intent. That data already exists and nobody else has it at this granularity.
//!
//! # What makes the signal honest
//!
//! Two filters, and both are load-bearing rather than tuning:
//!
//! - **Bulk bursts are excluded.** A `cargo fmt`, a codegen run or a branch switch touches
//!   hundreds of files at once and implies no coupling whatsoever. Left in, a single such
//!   burst makes every file in the repository appear coupled to every other — which is not a
//!   weak signal, it is a wrong one that drowns the real edges.
//! - **A single co-occurrence is discarded.** Two files being written together once is a
//!   coincidence. Support is the count of distinct bursts, and the floor is configurable
//!   precisely because it is the dial between noise and silence.
//!
//! # What this must never claim
//!
//! Co-change is correlational. It does not know that one file imports another and it never
//! will. Every rendering of this data says "historically changed together" and never
//! "depends on", for the same reason attribution carries a confidence instead of asserting
//! authorship: a tool that overclaims once is not trusted again.

use engram_core::{Micros, RepoId};
use rusqlite::{Connection, params};

use crate::error::Result;

/// Tuning for a neighbourhood query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Bursts touching more than this many paths are ignored entirely.
    pub max_fanout: u32,
    /// Minimum number of distinct bursts before a pairing counts at all.
    pub min_support: u32,
    /// Most neighbours to return, strongest first.
    pub limit: u32,
}

impl Default for Options {
    /// 40 paths, 2 bursts, 50 results.
    ///
    /// The fan-out ceiling is the important one. An agent session editing more than ~40 files
    /// in a single 1.2-second burst is doing something mechanical — a formatter, a codegen
    /// step, a dependency bump — and mechanical edits carry no coupling information. Set it
    /// much higher and one `cargo fmt` connects the entire repository to itself.
    fn default() -> Self {
        Self {
            max_fanout: 40,
            min_support: 2,
            limit: 50,
        }
    }
}

/// How strongly one path outside the scope tracks the paths inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coupling {
    pub path: String,
    /// Distinct bursts in which this path was written alongside the scope.
    pub support: u32,
    /// Distinct bursts in which this path was written at all.
    pub own_bursts: u32,
    /// `support / own_bursts` as a percentage.
    ///
    /// Directional on purpose. This is "when this file changes, how often is it alongside the
    /// restored set" — not the reverse. A file that only ever changes with the session's files
    /// is the one a partial restore is most likely to leave stranded, and that is true however
    /// large the session was.
    pub confidence: u8,
}

/// How much attention a coupling deserves.
///
/// Deliberately **not** `Ord`. The variants read best declared worst-first, which makes a
/// derived ordering rank `High` as the *smallest* value — and sorting "descending by risk"
/// then puts the weakest couplings on top. That bug existed for exactly one test run. Severity
/// is [`Risk::rank`], which says what it means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    /// Almost always moves with the restored set. A scoped restore probably strands it.
    High,
    /// Often moves with it. Worth a look.
    Medium,
    /// Weak or incidental.
    Low,
}

impl Risk {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }

    /// Severity, ascending. Higher is more serious.
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::High => 2,
            Self::Medium => 1,
            Self::Low => 0,
        }
    }
}

/// The risk thresholds, deliberately conservative, and shared by every consumer.
///
/// This banding appears on a confirmation dialog the user is already reading, immediately before
/// a data-affecting operation. A warning that fires on weak evidence is a warning people learn to
/// click through, and that costs more than the few genuine cases it catches — the same reasoning
/// that keeps `engram_restore` the only gated MCP tool.
///
/// Extracted from [`Coupling::risk`] rather than copied, so a second consumer cannot acquire a
/// second set of thresholds: there is one function, and everything delegates to it.
#[must_use]
pub const fn risk_of(confidence: u8, support: u32) -> Risk {
    if confidence >= 50 && support >= 3 {
        Risk::High
    } else if confidence >= 25 && support >= 2 {
        Risk::Medium
    } else {
        Risk::Low
    }
}

impl Coupling {
    /// How much attention this coupling deserves. Delegates to [`risk_of`].
    #[must_use]
    pub const fn risk(&self) -> Risk {
        risk_of(self.confidence, self.support)
    }
}

/// Tuning for an unordered-pair query over the whole repository.
///
/// Every bound here is **reported** in the [`PairSet`] it produces. A bound that silently shortens
/// an answer turns "we looked at a window" into "there is nothing there", and those are different
/// claims about a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairOptions {
    /// Bursts touching more than this many paths are ignored entirely. A correctness guard, not a
    /// tunable, and exposed on no surface.
    pub max_fanout: u32,
    /// Minimum distinct bursts before a pairing counts at all. Likewise.
    pub min_support: u32,
    /// Most pairs to return, strongest first.
    pub limit: u32,
    /// Oldest `file_change.at` considered. **This is the bound that keeps the self-join from
    /// spanning all of history** — without it the join is over every burst ever recorded.
    pub since: Option<Micros>,
    /// The window `since` expresses, in days, echoed into the result so the response can name it.
    pub window_days: u32,
    /// Hard ceiling on bursts entering the join, newest first.
    pub max_bursts: u32,
    /// Drop pairs that have a `file_import` edge in either direction.
    ///
    /// `true` is the Coupling tab's entire value: coupling the import graph **cannot** explain.
    /// `false` is the unfiltered signal, which is what the health view's fan-out dimension wants —
    /// a partner that is also an import is still a partner, and the edge explains why they move
    /// together rather than making the movement stop counting.
    pub exclude_import_edges: bool,
}

impl Default for PairOptions {
    /// 40 paths, 2 bursts, 500 results, a 90-day window, 5 000 bursts, import edges excluded.
    ///
    /// The window matches the health view's, so the two cannot disagree about what "recently"
    /// means. `exclude_import_edges` defaults to the Coupling tab's value because that is the
    /// only consumer of the filtered form; the fan-out dimension sets it to `false` explicitly.
    fn default() -> Self {
        Self {
            max_fanout: 40,
            min_support: 2,
            limit: 500,
            since: None,
            window_days: 90,
            max_bursts: 5_000,
            exclude_import_edges: true,
        }
    }
}

/// Two files that historically move together, as an unordered pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    /// `a < b`, so each unordered pair appears exactly once.
    pub a: String,
    pub b: String,
    /// Distinct in-window bursts in which both were written.
    pub support: u32,
    /// Distinct in-window bursts in which `a` was written at all.
    pub a_bursts: u32,
    pub b_bursts: u32,
    /// `support / min(a_bursts, b_bursts)` — the **stronger** direction.
    ///
    /// The pair is symmetric, so one of the two directional values has to be chosen, and
    /// reporting the weaker one would understate a file that never changes without its partner.
    /// Both directions are also reported, so the choice hides nothing.
    pub confidence: u8,
    pub confidence_a_to_b: u8,
    pub confidence_b_to_a: u8,
}

impl Pair {
    #[must_use]
    pub const fn risk(&self) -> Risk {
        risk_of(self.confidence, self.support)
    }
}

/// The pairs, and every bound that shaped them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PairSet {
    pub pairs: Vec<Pair>,
    /// Usable bursts **within the window**.
    pub bursts_considered: u32,
    /// Bulk bursts **within the window**. Same bound as everything else here, so the two counters
    /// describe one window — an in-window numerator over an all-history denominator would
    /// understate every confidence and silently re-band every risk.
    pub bursts_ignored_as_bulk: u32,
    /// Usable bursts that existed but fell outside `since` or beyond `max_bursts`. Non-zero means
    /// the answer is a window rather than the whole history, and the caller says so.
    pub bursts_outside_window: u32,
    pub window_days: u32,
    /// Pairs meeting `min_support` **before** the import filter, so "no coupling left" is
    /// distinguishable from "all of it was already in the import graph".
    pub pairs_before_import_filter: u32,
    /// The candidate ceiling was reached, so the list is a page rather than the whole answer.
    pub truncated: bool,
}

/// Unordered pairs of paths that historically move together, over a bounded window.
///
/// Mirrors [`neighbours`] — the same `usable` CTE, the same `origin NOT IN ('restore','scan')`
/// rule, the same fan-out ceiling — with three differences, each load-bearing:
///
/// 1. It has **no scope**, so the join needs a bound of its own. `since` and `max_bursts` bound
///    the CTE itself, which is where the join actually lives; `neighbours` gets away without one
///    because a restore scope is a handful of paths.
/// 2. It self-joins on `other.path > mine.path`, so each unordered pair is produced once.
/// 3. The import filter, which is the whole point of the Coupling tab.
///
/// Every denominator inherits the window from the CTE verbatim — `burst_id IN (SELECT burst_id
/// FROM usable)` — so there is no second place to get the bound wrong.
pub fn pairs(conn: &Connection, repo: RepoId, opts: PairOptions) -> Result<PairSet> {
    let since = opts.since.map_or(0, |m| m.0);
    let mut out = PairSet {
        window_days: opts.window_days,
        ..PairSet::default()
    };

    out.bursts_considered = conn.query_row(
        "SELECT COUNT(*) FROM (
             SELECT burst_id FROM file_change
              WHERE repo_id = ?1 AND origin NOT IN ('restore', 'scan') AND at >= ?2
              GROUP BY burst_id HAVING COUNT(*) BETWEEN 2 AND ?3
              ORDER BY burst_id DESC LIMIT ?4)",
        params![repo, since, opts.max_fanout, opts.max_bursts],
        |r| r.get(0),
    )?;

    out.bursts_ignored_as_bulk = conn.query_row(
        "SELECT COUNT(*) FROM (
             SELECT burst_id FROM file_change
              WHERE repo_id = ?1 AND origin NOT IN ('restore', 'scan') AND at >= ?2
              GROUP BY burst_id HAVING COUNT(*) > ?3
              ORDER BY burst_id DESC LIMIT ?4)",
        params![repo, since, opts.max_fanout, opts.max_bursts],
        |r| r.get(0),
    )?;

    // Usable bursts over the whole history, so the difference is the number of bursts the window
    // and the ceiling between them left out.
    let usable_all_time: u32 = conn.query_row(
        "SELECT COUNT(*) FROM (
             SELECT burst_id FROM file_change
              WHERE repo_id = ?1 AND origin NOT IN ('restore', 'scan')
              GROUP BY burst_id HAVING COUNT(*) BETWEEN 2 AND ?2)",
        params![repo, opts.max_fanout],
        |r| r.get(0),
    )?;
    out.bursts_outside_window = usable_all_time.saturating_sub(out.bursts_considered);

    out.pairs_before_import_filter = conn.query_row(
        &format!(
            "{USABLE_CTE}, {TOGETHER_CTE}
         SELECT COUNT(*) FROM together WHERE support >= ?5"
        ),
        params![
            repo,
            since,
            opts.max_fanout,
            opts.max_bursts,
            opts.min_support
        ],
        |r| r.get(0),
    )?;

    // Over-fetch for the same reason `neighbours` does: SQL can cheaply order by support, but the
    // ranking that matters is by risk, and risk needs the per-path denominators computed per
    // candidate row. Capping in SQL at `limit` would discard a 100%-confidence pair in favour of
    // a frequent-but-incidental one and the final sort would never see it.
    //
    // The ceiling is `max(MAX_CANDIDATES, limit)`, not `MAX_CANDIDATES`: the constant exists to
    // stop a *small* limit from unbounding the fetch, and a caller that asked for more than it —
    // the whole-repository fan-out dimension asks for 20 000 — is asking for a number it will
    // then use in full. Clamping it down to 2 000 would silently answer a different question.
    let ceiling = MAX_CANDIDATES.max(opts.limit);
    let fetch = opts.limit.saturating_mul(8).clamp(opts.limit, ceiling);

    let sql = format!(
        "{USABLE_CTE}, {TOGETHER_CTE}
         SELECT t.a, t.b, t.support,
                (SELECT COUNT(DISTINCT fc.burst_id) FROM file_change fc
                  WHERE fc.repo_id = ?1 AND fc.path = t.a
                    AND fc.origin NOT IN ('restore', 'scan')
                    AND fc.burst_id IN (SELECT burst_id FROM usable)) AS a_bursts,
                (SELECT COUNT(DISTINCT fc.burst_id) FROM file_change fc
                  WHERE fc.repo_id = ?1 AND fc.path = t.b
                    AND fc.origin NOT IN ('restore', 'scan')
                    AND fc.burst_id IN (SELECT burst_id FROM usable)) AS b_bursts
           FROM together t
          WHERE t.support >= ?5
            AND (?6 = 0 OR NOT EXISTS (
                    SELECT 1 FROM file_import fi
                     WHERE fi.repo_id = ?1
                       AND ((fi.from_path = t.a AND fi.to_path = t.b)
                         OR (fi.from_path = t.b AND fi.to_path = t.a))))
          ORDER BY t.support DESC, t.a, t.b
          LIMIT ?7"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![
            repo,
            since,
            opts.max_fanout,
            opts.max_bursts,
            opts.min_support,
            i64::from(opts.exclude_import_edges),
            fetch
        ],
        |r| {
            let a: String = r.get(0)?;
            let b: String = r.get(1)?;
            let support: u32 = r.get(2)?;
            let a_bursts: u32 = r.get(3)?;
            let b_bursts: u32 = r.get(4)?;
            Ok(Pair {
                a,
                b,
                support,
                a_bursts,
                b_bursts,
                confidence: percent(support, a_bursts.min(b_bursts)),
                confidence_a_to_b: percent(support, a_bursts),
                confidence_b_to_a: percent(support, b_bursts),
            })
        },
    )?;
    out.pairs = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    out.truncated = u32::try_from(out.pairs.len()).unwrap_or(u32::MAX) >= fetch;

    // Strongest coupling first, which is not the same as most frequent.
    out.pairs.sort_by(|x, y| {
        y.risk()
            .rank()
            .cmp(&x.risk().rank())
            .then(y.confidence.cmp(&x.confidence))
            .then(y.support.cmp(&x.support))
            .then(x.a.cmp(&y.a))
            .then(x.b.cmp(&y.b))
    });
    if out.pairs.len() > opts.limit as usize {
        out.pairs.truncate(opts.limit as usize);
        out.truncated = true;
    }
    Ok(out)
}

/// The window-bounded burst set every number in a [`PairSet`] is computed over.
///
/// `ORDER BY burst_id DESC` is a sound recency proxy because burst ids are monotonic ULIDs, so
/// "the newest `max_bursts` bursts" by id is the same set as by time without a second sort key.
/// `at >= ?since` is served by `file_change_at_ix (repo_id, at DESC)`, not by
/// `file_change_path_ix`: without a `path` equality the latter's `at` component is unreachable.
const USABLE_CTE: &str = "WITH usable AS (
    SELECT burst_id FROM file_change
     WHERE repo_id = ?1
       AND origin NOT IN ('restore', 'scan')
       AND at >= ?2
     GROUP BY burst_id
    HAVING COUNT(*) BETWEEN 2 AND ?3
     ORDER BY burst_id DESC
     LIMIT ?4
)";

/// Each unordered pair once, with its in-window support.
const TOGETHER_CTE: &str = "together AS (
    SELECT mine.path AS a, other.path AS b, COUNT(DISTINCT other.burst_id) AS support
      FROM file_change mine
      JOIN file_change other
        ON other.burst_id = mine.burst_id
       AND other.path > mine.path
     WHERE mine.repo_id = ?1
       AND mine.burst_id IN (SELECT burst_id FROM usable)
     GROUP BY mine.path, other.path
)";

/// Paths outside a scope that historically move with it.
#[derive(Debug, Clone, Default)]
pub struct Neighbourhood {
    pub couplings: Vec<Coupling>,
    /// Bursts the query drew evidence from.
    pub bursts_considered: u32,
    /// Bursts skipped for touching too many paths. Reported because a repository whose
    /// history is mostly bulk edits has no usable signal, and silence would look like
    /// "nothing is coupled" rather than "we cannot tell".
    pub bursts_ignored_as_bulk: u32,
}

impl Neighbourhood {
    /// Couplings worth putting in front of someone about to restore.
    pub fn notable(&self) -> impl Iterator<Item = &Coupling> {
        self.couplings
            .iter()
            .filter(|c| matches!(c.risk(), Risk::High | Risk::Medium))
    }

    #[must_use]
    pub fn has_notable(&self) -> bool {
        self.notable().next().is_some()
    }
}

/// Ensure the scratch table used to pass a path set into SQL exists and is empty.
///
/// Shared with [`crate::imports`], which asks the same shape of question against a different
/// table. Both are called under the store mutex, so the single scratch table is safe.
///
/// A temp table rather than generated placeholders: a restore scope can be thousands of paths,
/// and building a SQL string with thousands of `?` is both near SQLite's parameter ceiling and
/// a statement the query planner cannot reuse. The daemon owns exactly one writer connection,
/// so there is no interleaving to worry about.
pub(crate) fn load_scope(conn: &Connection, scope: &[String]) -> Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS blast_scope(path TEXT PRIMARY KEY) WITHOUT ROWID;
         DELETE FROM blast_scope;",
    )?;
    let mut stmt = conn.prepare("INSERT OR IGNORE INTO blast_scope(path) VALUES (?1)")?;
    for p in scope {
        stmt.execute(params![p])?;
    }
    Ok(())
}

/// Files outside `scope` that were historically written alongside it.
pub fn neighbours(
    conn: &Connection,
    repo: RepoId,
    scope: &[String],
    opts: Options,
) -> Result<Neighbourhood> {
    let mut out = Neighbourhood::default();
    if scope.is_empty() {
        return Ok(out);
    }
    load_scope(conn, scope)?;

    // Counted separately so "no coupling found" can be distinguished from "this repository's
    // history is all bulk edits, so we cannot tell".
    out.bursts_ignored_as_bulk = conn.query_row(
        "SELECT COUNT(*) FROM (
             SELECT burst_id FROM file_change
              WHERE repo_id = ?1 AND origin NOT IN ('restore', 'scan')
              GROUP BY burst_id HAVING COUNT(*) > ?2)",
        params![repo, opts.max_fanout],
        |r| r.get(0),
    )?;

    out.bursts_considered = conn.query_row(
        "SELECT COUNT(*) FROM (
             SELECT burst_id FROM file_change
              WHERE repo_id = ?1 AND origin NOT IN ('restore', 'scan')
              GROUP BY burst_id HAVING COUNT(*) BETWEEN 2 AND ?2)",
        params![repo, opts.max_fanout],
        |r| r.get(0),
    )?;

    // `origin NOT IN ('restore','scan')` matters: a restore's own writes and a full rescan are
    // not evidence of anything. Without it a restore manufactures the coupling that justifies
    // the next restore, and the signal feeds on itself.
    let mut stmt = conn.prepare(
        "WITH usable AS (
             SELECT burst_id FROM file_change
              WHERE repo_id = ?1 AND origin NOT IN ('restore', 'scan')
              GROUP BY burst_id
             HAVING COUNT(*) BETWEEN 2 AND ?2
         ),
         together AS (
             SELECT other.path AS path, COUNT(DISTINCT other.burst_id) AS support
               FROM file_change mine
               JOIN file_change other
                 ON other.burst_id = mine.burst_id
                AND other.path <> mine.path
              WHERE mine.repo_id = ?1
                AND mine.burst_id IN (SELECT burst_id FROM usable)
                AND mine.path IN (SELECT path FROM blast_scope)
                AND other.path NOT IN (SELECT path FROM blast_scope)
              GROUP BY other.path
         )
         SELECT t.path, t.support,
                (SELECT COUNT(DISTINCT fc.burst_id) FROM file_change fc
                  WHERE fc.repo_id = ?1 AND fc.path = t.path
                    AND fc.origin NOT IN ('restore', 'scan')
                    AND fc.burst_id IN (SELECT burst_id FROM usable)) AS own_bursts
           FROM together t
          WHERE t.support >= ?3
          ORDER BY t.support DESC, t.path
          LIMIT ?4",
    )?;

    // Over-fetch, because SQL can only cheaply order by support while the ranking that
    // matters is by risk, and risk depends on confidence — which needs `own_bursts`, computed
    // per candidate row. Capping in SQL at `limit` would therefore discard a 100%-confidence
    // coupling in favour of a frequent-but-incidental one and the final sort would never see
    // it. The multiplier keeps that from happening without unbounding the query.
    let fetch = opts
        .limit
        .saturating_mul(8)
        .clamp(opts.limit, MAX_CANDIDATES);

    let rows = stmt.query_map(
        params![repo, opts.max_fanout, opts.min_support, fetch],
        |r| {
            let path: String = r.get(0)?;
            let support: u32 = r.get(1)?;
            let own_bursts: u32 = r.get(2)?;
            Ok(Coupling {
                path,
                support,
                own_bursts,
                confidence: percent(support, own_bursts),
            })
        },
    )?;

    out.couplings = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    // Strongest coupling first, which is not the same as most frequent: a file that moves with
    // this session every single time it changes matters more than one that moves with it twice
    // out of fifty.
    out.couplings.sort_by(|a, b| {
        b.risk()
            .rank()
            .cmp(&a.risk().rank())
            .then(b.confidence.cmp(&a.confidence))
            .then(b.support.cmp(&a.support))
            .then(a.path.cmp(&b.path))
    });
    out.couplings.truncate(opts.limit as usize);
    Ok(out)
}

/// Ceiling on rows pulled back before ranking, however large `limit` is.
///
/// Bounds the one query here whose cost grows with repository history, in the same spirit as
/// the schema's rule that the timeline view is never selected from without a limit.
const MAX_CANDIDATES: u32 = 2_000;

/// `n / d` as a percentage, saturating and division-safe.
fn percent(n: u32, d: u32) -> u8 {
    if d == 0 {
        return 0;
    }
    let pct = (u64::from(n) * 100) / u64::from(d);
    u8::try_from(pct.min(100)).unwrap_or(100)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use engram_core::{BurstId, Micros};

    struct Fix {
        store: Store,
        repo: RepoId,
    }

    fn fixture() -> Fix {
        let store = Store::open_in_memory().unwrap();
        let repo = RepoId::new();
        store
            .conn()
            .execute(
                "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                                  needs_full_scan, created_at, updated_at)
                 VALUES (?1, '/w', '/w/.git', '/w/.git', '{}', 'p', 0, 0, 0)",
                params![repo],
            )
            .unwrap();
        Fix { store, repo }
    }

    impl Fix {
        /// One burst that wrote `paths`.
        fn burst(&self, paths: &[&str]) -> BurstId {
            self.burst_with_origin(paths, "fs_write")
        }

        fn burst_with_origin(&self, paths: &[&str], origin: &str) -> BurstId {
            let id = BurstId::new();
            let c = self.store.conn();
            c.execute(
                "INSERT INTO burst(id, repo_id, opened_at) VALUES (?1, ?2, ?3)",
                params![id, self.repo, Micros::now()],
            )
            .unwrap();
            for p in paths {
                c.execute(
                    "INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, origin)
                     VALUES (?1, ?2, ?3, ?4, 'modify', ?5)",
                    params![id, p, self.repo, Micros::now(), origin],
                )
                .unwrap();
            }
            id
        }

        fn neighbours(&self, scope: &[&str], opts: Options) -> Neighbourhood {
            let scope: Vec<String> = scope.iter().map(|s| (*s).to_owned()).collect();
            super::neighbours(self.store.conn(), self.repo, &scope, opts).unwrap()
        }

        fn paths(&self, scope: &[&str]) -> Vec<String> {
            self.neighbours(scope, Options::default())
                .couplings
                .into_iter()
                .map(|c| c.path)
                .collect()
        }
    }

    #[test]
    fn a_file_that_always_moves_with_the_scope_is_found() {
        let f = fixture();
        for _ in 0..4 {
            f.burst(&["src/auth.rs", "src/token.rs"]);
        }
        let n = f.neighbours(&["src/auth.rs"], Options::default());

        assert_eq!(n.couplings.len(), 1);
        let c = &n.couplings[0];
        assert_eq!(c.path, "src/token.rs");
        assert_eq!(c.support, 4);
        assert_eq!(c.own_bursts, 4);
        assert_eq!(c.confidence, 100);
        assert_eq!(
            c.risk(),
            Risk::High,
            "a file that never changes without the scope is exactly what a scoped restore strands"
        );
        assert!(n.has_notable());
    }

    #[test]
    fn files_already_in_the_scope_are_not_reported_back() {
        // They are being restored. Listing them as collateral would be nonsense, and on a
        // 2000-file session it would bury the handful of paths that are actually at risk.
        let f = fixture();
        for _ in 0..3 {
            f.burst(&["a.rs", "b.rs", "c.rs"]);
        }
        assert_eq!(f.paths(&["a.rs", "b.rs"]), vec!["c.rs"]);
    }

    #[test]
    fn a_bulk_burst_does_not_couple_the_whole_repository() {
        // The failure this prevents is not a weak signal, it is a wrong one. One `cargo fmt`
        // burst makes every file appear coupled to every other and drowns the real edges.
        let f = fixture();
        let everything: Vec<String> = (0..200).map(|i| format!("src/f{i}.rs")).collect();
        let refs: Vec<&str> = everything.iter().map(String::as_str).collect();
        f.burst(&refs);
        f.burst(&refs);
        f.burst(&refs);

        let n = f.neighbours(&["src/f0.rs"], Options::default());
        assert!(
            n.couplings.is_empty(),
            "a formatter run implies no coupling, but produced {} edges",
            n.couplings.len()
        );
        assert_eq!(n.bursts_ignored_as_bulk, 3);
        assert_eq!(
            n.bursts_considered, 0,
            "with nothing usable left, the caller must be able to say \"cannot tell\" rather \
             than \"nothing is coupled\""
        );
    }

    #[test]
    fn a_single_co_occurrence_is_treated_as_coincidence() {
        let f = fixture();
        f.burst(&["src/a.rs", "src/unrelated.rs"]);
        assert!(
            f.paths(&["src/a.rs"]).is_empty(),
            "two files written together once is not evidence"
        );

        // A second occurrence is.
        f.burst(&["src/a.rs", "src/unrelated.rs"]);
        assert_eq!(f.paths(&["src/a.rs"]), vec!["src/unrelated.rs"]);
    }

    #[test]
    fn confidence_is_directional_and_discounts_a_file_that_changes_on_its_own() {
        // `churn.rs` changes constantly and happens to overlap the scope twice. `tight.rs`
        // only ever changes with it. The second is the one a partial restore strands, and
        // ranking by raw support would get that backwards.
        let f = fixture();
        for _ in 0..3 {
            f.burst(&["src/core.rs", "src/churn.rs", "src/tight.rs"]);
        }
        for i in 0..20 {
            f.burst(&["src/churn.rs", &format!("src/other{i}.rs")]);
        }

        let n = f.neighbours(&["src/core.rs"], Options::default());
        let by = |p: &str| n.couplings.iter().find(|c| c.path == p).cloned().unwrap();

        let tight = by("src/tight.rs");
        let churn = by("src/churn.rs");
        assert_eq!(tight.support, churn.support, "equal raw co-occurrence");
        assert_eq!(tight.confidence, 100);
        assert!(
            churn.confidence < 20,
            "a file that mostly changes alone must be discounted, got {}",
            churn.confidence
        );
        assert_eq!(tight.risk(), Risk::High);
        assert_eq!(churn.risk(), Risk::Low);
        assert_eq!(
            n.couplings[0].path, "src/tight.rs",
            "the strongest coupling must sort first, not the most frequent"
        );
        assert_eq!(
            n.notable().count(),
            1,
            "only the tight coupling deserves a warning"
        );
    }

    #[test]
    fn total_confidence_on_thin_evidence_is_not_escalated_to_high() {
        // Two bursts at 100% is the boundary case, and it stays Medium on purpose. This
        // warning sits on a confirmation dialog in front of a data-affecting operation, and a
        // warning that fires on two observations is one people learn to click through.
        let f = fixture();
        for _ in 0..2 {
            f.burst(&["src/a.rs", "src/b.rs"]);
        }
        let n = f.neighbours(&["src/a.rs"], Options::default());
        assert_eq!(n.couplings[0].confidence, 100);
        assert_eq!(n.couplings[0].support, 2);
        assert_eq!(n.couplings[0].risk(), Risk::Medium);

        // A third observation is what makes it High.
        f.burst(&["src/a.rs", "src/b.rs"]);
        let n = f.neighbours(&["src/a.rs"], Options::default());
        assert_eq!(n.couplings[0].risk(), Risk::High);
    }

    #[test]
    fn risk_severity_does_not_depend_on_declaration_order() {
        // Regression guard. `Risk` once derived `Ord`, which ranked `High` as the smallest
        // value because it is declared first — so sorting descending by risk put the weakest
        // couplings at the top of a warning list.
        assert!(Risk::High.rank() > Risk::Medium.rank());
        assert!(Risk::Medium.rank() > Risk::Low.rank());
    }

    #[test]
    fn a_restores_own_writes_are_not_evidence() {
        // Otherwise a restore manufactures the coupling that justifies the next one, and the
        // signal feeds on itself until everything looks coupled to everything.
        let f = fixture();
        for _ in 0..5 {
            f.burst_with_origin(&["src/a.rs", "src/b.rs"], "restore");
        }
        assert!(f.paths(&["src/a.rs"]).is_empty());
        assert_eq!(
            f.neighbours(&["src/a.rs"], Options::default())
                .bursts_considered,
            0
        );
    }

    #[test]
    fn a_full_rescan_is_not_evidence_either() {
        // A scan burst contains the whole worktree by construction.
        let f = fixture();
        for _ in 0..3 {
            f.burst_with_origin(&["src/a.rs", "src/b.rs", "src/c.rs"], "scan");
        }
        assert!(f.paths(&["src/a.rs"]).is_empty());
    }

    #[test]
    fn an_empty_scope_asks_nothing_and_touches_no_tables() {
        let f = fixture();
        f.burst(&["a.rs", "b.rs"]);
        let n = f.neighbours(&[], Options::default());
        assert!(n.couplings.is_empty());
        assert_eq!(n.bursts_considered, 0);
    }

    #[test]
    fn a_path_with_no_history_has_no_neighbours() {
        let f = fixture();
        for _ in 0..3 {
            f.burst(&["src/a.rs", "src/b.rs"]);
        }
        assert!(f.paths(&["src/never-seen.rs"]).is_empty());
    }

    #[test]
    fn results_are_capped_and_the_strongest_survive_the_cap() {
        let f = fixture();
        for i in 0..30 {
            for _ in 0..2 {
                f.burst(&["src/hub.rs", &format!("src/leaf{i}.rs")]);
            }
        }
        // One neighbour that is far more tightly bound than the rest.
        for _ in 0..10 {
            f.burst(&["src/hub.rs", "src/critical.rs"]);
        }

        let n = f.neighbours(
            &["src/hub.rs"],
            Options {
                limit: 5,
                ..Options::default()
            },
        );
        assert_eq!(n.couplings.len(), 5);
        assert_eq!(
            n.couplings[0].path, "src/critical.rs",
            "a cap must not drop the one edge that mattered"
        );
    }

    #[test]
    fn repositories_do_not_leak_into_each_other() {
        let f = fixture();
        let other = RepoId::new();
        f.store
            .conn()
            .execute(
                "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                                  needs_full_scan, created_at, updated_at)
                 VALUES (?1, '/x', '/x/.git', '/x/.git', '{}', 'p', 0, 0, 0)",
                params![other],
            )
            .unwrap();
        for _ in 0..3 {
            f.burst(&["src/a.rs", "src/b.rs"]);
        }
        let scope = vec!["src/a.rs".to_owned()];
        let n = super::neighbours(f.store.conn(), other, &scope, Options::default()).unwrap();
        assert!(n.couplings.is_empty());
    }

    #[test]
    fn the_scope_table_is_reset_between_calls() {
        // It is a connection-lifetime temp table reused on every call. A stale row would
        // silently exclude a path from the next query's results.
        let f = fixture();
        for _ in 0..3 {
            f.burst(&["a.rs", "b.rs", "c.rs"]);
        }
        assert_eq!(f.paths(&["a.rs", "b.rs"]), vec!["c.rs"]);
        assert_eq!(f.paths(&["a.rs"]).len(), 2, "b.rs must be eligible again");
    }

    #[test]
    fn risk_of_agrees_with_the_coupling_method_it_was_extracted_from() {
        // A-9's "the existing thresholds rather than a second set", made structural: this table
        // is the guard that keeps the extraction behaviour-identical.
        for confidence in [0u8, 1, 24, 25, 26, 49, 50, 51, 99, 100] {
            for support in [0u32, 1, 2, 3, 4, 50] {
                let c = Coupling {
                    path: "a.rs".to_owned(),
                    support,
                    own_bursts: 100,
                    confidence,
                };
                assert_eq!(
                    c.risk(),
                    risk_of(confidence, support),
                    "confidence {confidence}, support {support}"
                );
            }
        }
        // And the bands themselves, spelled out so a change to them is a change to a test.
        assert_eq!(risk_of(50, 3), Risk::High);
        assert_eq!(risk_of(50, 2), Risk::Medium, "thin evidence stays Medium");
        assert_eq!(risk_of(49, 3), Risk::Medium);
        assert_eq!(risk_of(25, 2), Risk::Medium);
        assert_eq!(risk_of(24, 2), Risk::Low);
        assert_eq!(risk_of(100, 1), Risk::Low);
    }

    #[test]
    fn percentages_are_saturating_and_division_safe() {
        assert_eq!(percent(0, 0), 0);
        assert_eq!(percent(5, 0), 0);
        assert_eq!(percent(1, 4), 25);
        assert_eq!(percent(3, 4), 75);
        assert_eq!(percent(9, 4), 100, "must clamp rather than overflow");
    }
}

#[cfg(test)]
mod pair_tests {
    use super::*;
    use crate::Store;
    use engram_core::{BurstId, Micros};

    struct Fix {
        store: Store,
        repo: RepoId,
    }

    fn fixture() -> Fix {
        let store = Store::open_in_memory().unwrap();
        let repo = RepoId::new();
        store
            .conn()
            .execute(
                "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                                  needs_full_scan, created_at, updated_at)
                 VALUES (?1, '/w', '/w/.git', '/w/.git', '{}', 'p', 0, 0, 0)",
                params![repo],
            )
            .unwrap();
        Fix { store, repo }
    }

    const HOUR: i64 = 3_600 * 1_000_000;

    impl Fix {
        fn burst_at(&self, paths: &[&str], at: i64) -> BurstId {
            let id = BurstId::new();
            let c = self.store.conn();
            c.execute(
                "INSERT INTO burst(id, repo_id, opened_at) VALUES (?1, ?2, ?3)",
                params![id, self.repo, at],
            )
            .unwrap();
            for p in paths {
                c.execute(
                    "INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, origin)
                     VALUES (?1, ?2, ?3, ?4, 'modify', 'fs_write')",
                    params![id, p, self.repo, at],
                )
                .unwrap();
            }
            id
        }

        fn import(&self, from: &str, to: &str) {
            self.store
                .conn()
                .execute(
                    "INSERT INTO file_import(repo_id, from_path, to_path, lang, how, confidence,
                                             scanned_at)
                     VALUES (?1, ?2, ?3, 'rust', 'relative', 95, 0)",
                    params![self.repo, from, to],
                )
                .unwrap();
        }

        fn pairs(&self, opts: PairOptions) -> PairSet {
            super::pairs(self.store.conn(), self.repo, opts).unwrap()
        }
    }

    fn opts() -> PairOptions {
        PairOptions {
            since: Some(Micros(0)),
            ..PairOptions::default()
        }
    }

    #[test]
    fn each_unordered_pair_appears_once_with_both_directional_confidences() {
        let f = fixture();
        for i in 0..4 {
            f.burst_at(&["src/auth.rs", "src/token.rs"], (100 + i) * HOUR);
        }
        // `token.rs` also moves on its own, so the two directions differ.
        for i in 0..4 {
            f.burst_at(&["src/token.rs", "src/other.rs"], (200 + i) * HOUR);
        }

        let set = f.pairs(opts());
        let pair = set
            .pairs
            .iter()
            .find(|p| p.a == "src/auth.rs" && p.b == "src/token.rs")
            .unwrap();
        assert_eq!(pair.support, 4);
        assert_eq!(pair.a_bursts, 4);
        assert_eq!(pair.b_bursts, 8);
        assert_eq!(
            pair.confidence, 100,
            "the stronger direction: auth never moves without token"
        );
        assert_eq!(pair.confidence_a_to_b, 100);
        assert_eq!(pair.confidence_b_to_a, 50);
        assert_eq!(pair.risk(), Risk::High);

        // Produced once, not twice: no reversed duplicate.
        assert!(
            !set.pairs
                .iter()
                .any(|p| p.a == "src/token.rs" && p.b == "src/auth.rs")
        );
        for p in &set.pairs {
            assert!(p.a < p.b, "{p:?}");
        }
    }

    #[test]
    fn the_import_filter_removes_exactly_the_pairs_the_import_graph_explains() {
        // AC-10. One pair both co-changes and imports; one only co-changes. The filtered form is
        // the Coupling tab's entire value — coupling the import graph cannot explain — and the
        // unfiltered form has to still contain the explained pair, or "no coupling left" would be
        // indistinguishable from "all of it was already in the import graph".
        let f = fixture();
        for i in 0..4 {
            f.burst_at(&["src/a.rs", "src/b.rs"], (100 + i) * HOUR);
            f.burst_at(&["src/c.rs", "src/d.rs"], (100 + i) * HOUR);
        }
        f.import("src/a.rs", "src/b.rs");

        let unfiltered = f.pairs(PairOptions {
            exclude_import_edges: false,
            ..opts()
        });
        let names: Vec<(&str, &str)> = unfiltered
            .pairs
            .iter()
            .map(|p| (p.a.as_str(), p.b.as_str()))
            .collect();
        assert!(names.contains(&("src/a.rs", "src/b.rs")), "{names:?}");
        assert!(names.contains(&("src/c.rs", "src/d.rs")), "{names:?}");

        let filtered = f.pairs(PairOptions {
            exclude_import_edges: true,
            ..opts()
        });
        let names: Vec<(&str, &str)> = filtered
            .pairs
            .iter()
            .map(|p| (p.a.as_str(), p.b.as_str()))
            .collect();
        assert!(
            !names.contains(&("src/a.rs", "src/b.rs")),
            "the imported pair must be filtered out: {names:?}"
        );
        assert!(names.contains(&("src/c.rs", "src/d.rs")), "{names:?}");
        assert_eq!(
            filtered.pairs_before_import_filter, 2,
            "the unfiltered count is reported so 'nothing left' is explainable"
        );
        assert_eq!(filtered.pairs.len(), 1);
    }

    #[test]
    fn the_filter_matches_an_edge_in_either_direction() {
        let f = fixture();
        for i in 0..3 {
            f.burst_at(&["src/a.rs", "src/b.rs"], (100 + i) * HOUR);
        }
        // Declared the other way round: b imports a.
        f.import("src/b.rs", "src/a.rs");
        let filtered = f.pairs(PairOptions {
            exclude_import_edges: true,
            ..opts()
        });
        assert!(filtered.pairs.is_empty(), "{:?}", filtered.pairs);
        assert_eq!(filtered.pairs_before_import_filter, 1);
    }

    #[test]
    fn the_window_bounds_the_numerator_and_both_denominators() {
        // M6's rule: every number in a `PairSet` describes one window. An in-window numerator
        // over an all-history denominator would understate every confidence and silently re-band
        // every risk, which A-9 forbids.
        let f = fixture();
        // Old history: both files move a great deal, and never with each other.
        for i in 0..10 {
            f.burst_at(
                &["src/partner.rs", &format!("src/oldp{i}.rs")],
                (10 + i) * HOUR,
            );
        }
        for i in 0..5 {
            f.burst_at(
                &["src/core.rs", &format!("src/oldc{i}.rs")],
                (30 + i) * HOUR,
            );
        }
        // In-window: the two move together, twice and only with each other.
        for i in 0..2 {
            f.burst_at(&["src/core.rs", "src/partner.rs"], (500 + i) * HOUR);
        }

        let narrow = f.pairs(PairOptions {
            since: Some(Micros(400 * HOUR)),
            ..opts()
        });
        let pair = narrow
            .pairs
            .iter()
            .find(|p| p.b == "src/partner.rs")
            .unwrap();
        assert_eq!(pair.support, 2);
        assert_eq!(
            (pair.a_bursts, pair.b_bursts),
            (2, 2),
            "both denominators must inherit the window, not span all of history"
        );
        assert_eq!(pair.confidence, 100);
        assert_eq!(pair.confidence_b_to_a, 100);

        let wide = f.pairs(PairOptions {
            since: Some(Micros(0)),
            ..opts()
        });
        let pair = wide.pairs.iter().find(|p| p.b == "src/partner.rs").unwrap();
        assert_eq!(pair.support, 2, "the numerator is unchanged");
        assert_eq!((pair.a_bursts, pair.b_bursts), (7, 12));
        assert!(
            pair.confidence < narrow.pairs[0].confidence,
            "a wider window finds both files move mostly alone: {} vs {}",
            pair.confidence,
            narrow.pairs[0].confidence
        );
        assert_eq!(pair.confidence_b_to_a, 16);
    }

    #[test]
    fn bursts_left_out_by_the_window_or_the_ceiling_are_counted_and_reported() {
        let f = fixture();
        for i in 0..6 {
            f.burst_at(&["a.rs", "b.rs"], (10 + i) * HOUR);
        }
        for i in 0..3 {
            f.burst_at(&["a.rs", "b.rs"], (500 + i) * HOUR);
        }

        let narrow = f.pairs(PairOptions {
            since: Some(Micros(400 * HOUR)),
            ..opts()
        });
        assert_eq!(narrow.bursts_considered, 3);
        assert_eq!(
            narrow.bursts_outside_window, 6,
            "a windowed answer must say how much history it did not look at"
        );
        assert_eq!(narrow.window_days, 90);
        assert_eq!(narrow.pairs[0].support, 3);

        // The ceiling leaves bursts out the same way, and is reported the same way.
        let capped = f.pairs(PairOptions {
            since: Some(Micros(0)),
            max_bursts: 4,
            ..opts()
        });
        assert_eq!(capped.bursts_considered, 4);
        assert_eq!(capped.bursts_outside_window, 5);

        // And with no window at all, nothing is outside it.
        let all = f.pairs(opts());
        assert_eq!(all.bursts_considered, 9);
        assert_eq!(all.bursts_outside_window, 0);
    }

    #[test]
    fn bulk_bursts_are_excluded_and_tallied_within_the_same_window() {
        let f = fixture();
        let wide: Vec<String> = (0..200).map(|i| format!("src/f{i}.rs")).collect();
        let refs: Vec<&str> = wide.iter().map(String::as_str).collect();
        f.burst_at(&refs, 500 * HOUR);
        f.burst_at(&refs, 501 * HOUR);
        for i in 0..3 {
            f.burst_at(&["src/real1.rs", "src/real2.rs"], (502 + i) * HOUR);
        }
        // An old bulk burst, outside the window, which must not be counted in it.
        f.burst_at(&refs, 10 * HOUR);

        let set = f.pairs(PairOptions {
            since: Some(Micros(400 * HOUR)),
            ..opts()
        });
        assert_eq!(set.bursts_ignored_as_bulk, 2, "in-window bulk bursts only");
        assert_eq!(set.bursts_considered, 3);
        assert_eq!(set.pairs.len(), 1);
        assert_eq!(set.pairs[0].a, "src/real1.rs");
    }

    #[test]
    fn a_single_co_occurrence_is_coincidence_here_too() {
        let f = fixture();
        f.burst_at(&["a.rs", "b.rs"], 100 * HOUR);
        assert!(f.pairs(opts()).pairs.is_empty());
        f.burst_at(&["a.rs", "b.rs"], 101 * HOUR);
        assert_eq!(f.pairs(opts()).pairs.len(), 1);
    }

    #[test]
    fn restore_and_scan_writes_are_not_evidence() {
        let f = fixture();
        let id = BurstId::new();
        f.store
            .conn()
            .execute(
                "INSERT INTO burst(id, repo_id, opened_at) VALUES (?1, ?2, 0)",
                params![id, f.repo],
            )
            .unwrap();
        for origin in ["restore", "scan"] {
            for p in ["a.rs", "b.rs"] {
                f.store
                    .conn()
                    .execute(
                        "INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, origin)
                         VALUES (?1, ?2, ?3, ?4, 'modify', ?5)",
                        params![BurstId::new(), p, f.repo, 100 * HOUR, origin],
                    )
                    .ok();
            }
        }
        let set = f.pairs(opts());
        assert!(set.pairs.is_empty());
        assert_eq!(set.bursts_considered, 0);
    }

    #[test]
    fn the_limit_truncates_and_says_so_while_keeping_the_strongest() {
        let f = fixture();
        for i in 0..20 {
            for j in 0..2 {
                f.burst_at(
                    &["src/hub.rs", &format!("src/leaf{i:02}.rs")],
                    (100 + j) * HOUR,
                );
            }
        }
        for j in 0..10 {
            f.burst_at(&["src/hub.rs", "src/critical.rs"], (300 + j) * HOUR);
        }

        let set = f.pairs(PairOptions { limit: 3, ..opts() });
        assert_eq!(set.pairs.len(), 3);
        assert!(set.truncated, "a page must be able to say it is a page");
        assert_eq!(
            (set.pairs[0].a.as_str(), set.pairs[0].b.as_str()),
            ("src/critical.rs", "src/hub.rs"),
            "a cap must not drop the one edge that mattered"
        );
    }

    #[test]
    fn an_empty_repository_answers_with_nothing_rather_than_failing() {
        let f = fixture();
        let set = f.pairs(opts());
        assert!(set.pairs.is_empty());
        assert_eq!(set.bursts_considered, 0);
        assert_eq!(set.bursts_ignored_as_bulk, 0);
        assert_eq!(set.bursts_outside_window, 0);
        assert_eq!(set.pairs_before_import_filter, 0);
        assert!(!set.truncated);
    }

    #[test]
    fn repositories_do_not_leak_into_each_other() {
        let f = fixture();
        let other = RepoId::new();
        f.store
            .conn()
            .execute(
                "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                                  needs_full_scan, created_at, updated_at)
                 VALUES (?1, '/x', '/x/.git', '/x/.git', '{}', 'p', 0, 0, 0)",
                params![other],
            )
            .unwrap();
        for i in 0..3 {
            f.burst_at(&["a.rs", "b.rs"], (100 + i) * HOUR);
        }
        let set = super::pairs(f.store.conn(), other, opts()).unwrap();
        assert!(set.pairs.is_empty());
    }
}
