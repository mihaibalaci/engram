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

use engram_core::RepoId;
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

impl Coupling {
    /// Thresholds, deliberately conservative.
    ///
    /// This warning appears on a confirmation dialog the user is already reading, immediately
    /// before a data-affecting operation. A warning that fires on weak evidence is a warning
    /// people learn to click through, and that costs more than the few genuine cases it
    /// catches — the same reasoning that keeps `engram_restore` the only gated MCP tool.
    #[must_use]
    pub const fn risk(&self) -> Risk {
        if self.confidence >= 50 && self.support >= 3 {
            Risk::High
        } else if self.confidence >= 25 && self.support >= 2 {
            Risk::Medium
        } else {
            Risk::Low
        }
    }
}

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
        assert_eq!(f.neighbours(&["src/a.rs"], Options::default()).bursts_considered, 0);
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
    fn percentages_are_saturating_and_division_safe() {
        assert_eq!(percent(0, 0), 0);
        assert_eq!(percent(5, 0), 0);
        assert_eq!(percent(1, 4), 25);
        assert_eq!(percent(3, 4), 75);
        assert_eq!(percent(9, 4), 100, "must clamp rather than overflow");
    }
}
