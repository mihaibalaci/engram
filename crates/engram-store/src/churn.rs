//! Engram-observed change frequency, kept rigorously separate from git's.
//!
//! # Why this is not "churn"
//!
//! There are two change signals in this product and they measure different things over different
//! periods. Git churn counts commits over the last ninety days of *project* history. This counts
//! **bursts** — the files an agent wrote inside one debounce window — and its window starts at
//! attach, so a repository attached yesterday has almost nothing here however old it is.
//!
//! Adding them would produce a number that means nothing, and substituting one for the other when
//! the first is unavailable would be worse: it would put a confident figure in a column whose
//! heading promised something else. So they are separate columns with separate headings, and
//! [`observed_since`] is what lets a view say "Engram has been watching this repository since
//! <date>" — the difference between "this file is quiet" and "we have not been here long".
//!
//! # `Some(0)` is a measurement
//!
//! [`burst_churn_for`] returns every path it was asked about, with `0` for a path that has no
//! qualifying burst. A watched repository always has an answer. The ranked [`burst_churn`] below
//! must **never** be used to fill a per-path field: a path outside its top N would come back
//! absent, and absent means "not measured", which would be a different and false claim.

use std::collections::{BTreeMap, BTreeSet};

use engram_core::{Micros, RepoId};
use rusqlite::{Connection, params};

use crate::cochange::{PairOptions, pairs};
use crate::error::Result;

/// Engram-observed burst count for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BurstChurn {
    pub path: String,
    pub bursts: u32,
    /// Most recent qualifying `file_change.at`.
    pub last_at: i64,
}

/// Ceiling on pairs pulled back for the fan-out dimension.
///
/// Higher than the Coupling tab's displayed page because this call is whole-repository rather
/// than a page someone reads. **Reaching it makes the dimension absent for every row** rather
/// than short for some: a fan-out count computed from a truncated pair set is wrong for an
/// unknown subset of rows, and a wrong number is worse than a missing one.
pub const FANOUT_MAX_PAIRS: u32 = 20_000;

/// The busiest paths by burst count within a window, most active first.
///
/// `limit` makes this a **ranked list**, which is the one thing it must not be used as a lookup
/// table for. See the module docs.
pub fn burst_churn(
    conn: &Connection,
    repo: RepoId,
    since: Micros,
    limit: u32,
) -> Result<Vec<BurstChurn>> {
    let mut stmt = conn.prepare(
        "SELECT path, COUNT(DISTINCT burst_id) AS bursts, MAX(at) AS last_at
           FROM file_change
          WHERE repo_id = ?1
            AND origin NOT IN ('restore', 'scan')
            AND at >= ?2
          GROUP BY path
          ORDER BY bursts DESC, path
          LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(params![repo, since.0, limit], |r| {
            Ok(BurstChurn {
                path: r.get(0)?,
                bursts: r.get(1)?,
                last_at: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Burst counts for **exactly these paths**, which is what a page of rows needs.
///
/// Every requested path is present in the result, with `0` where nothing qualified. Chunked at
/// [`IN_CHUNK`] placeholders so SQLite's variable limit is never the thing that decides
/// correctness on a large page.
pub fn burst_churn_for(
    conn: &Connection,
    repo: RepoId,
    since: Micros,
    paths: &BTreeSet<String>,
) -> Result<BTreeMap<String, u32>> {
    // Seeded with zeroes first: the measurement for a watched path with no bursts is zero, and
    // the caller must not have to guess which absences mean that.
    let mut out: BTreeMap<String, u32> = paths.iter().map(|p| (p.clone(), 0)).collect();
    if paths.is_empty() {
        return Ok(out);
    }

    let listed: Vec<&String> = paths.iter().collect();
    for chunk in listed.chunks(IN_CHUNK) {
        let placeholders = (0..chunk.len())
            .map(|i| format!("?{}", i + 3))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT path, COUNT(DISTINCT burst_id)
               FROM file_change
              WHERE repo_id = ?1
                AND origin NOT IN ('restore', 'scan')
                AND at >= ?2
                AND path IN ({placeholders})
              GROUP BY path"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bound: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 2);
        bound.push(&repo);
        bound.push(&since.0);
        for p in chunk {
            bound.push(*p);
        }
        let rows = stmt.query_map(bound.as_slice(), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
        })?;
        for row in rows {
            let (path, count) = row?;
            out.insert(path, count);
        }
    }
    Ok(out)
}

/// Paths per `IN` list. Well under SQLite's default variable ceiling, and a page is at most a few
/// hundred rows anyway, so this is a guard rather than a routine code path.
const IN_CHUNK: usize = 400;

/// Distinct co-change partners per path, with whether the pair ceiling was reached.
///
/// The flag travels **with** the map deliberately. The rule it exists for — reaching
/// [`FANOUT_MAX_PAIRS`] makes the dimension absent for every row — cannot be enforced by a caller
/// that only received the counts, and a second query to discover the truncation would be a second
/// place for the two to disagree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fanout {
    pub per_path: BTreeMap<String, u32>,
    /// The pair ceiling was reached, so the counts are a lower bound for an unknown subset of
    /// paths and the dimension must be published as unmeasured for all of them.
    pub truncated: bool,
}

/// Distinct co-change partners per path, at the standard guards.
///
/// Called by the health view with `exclude_import_edges: false` — the **unfiltered** signal — for
/// the reason recorded on `PairOptions`: this dimension measures how widely a file co-changes,
/// not how much novel coupling it has. The filtered form has exactly one consumer in the product,
/// and it is not this one.
pub fn cochange_fanout(conn: &Connection, repo: RepoId, opts: PairOptions) -> Result<Fanout> {
    let set = pairs(conn, repo, opts)?;
    let mut out = Fanout {
        truncated: set.truncated,
        ..Fanout::default()
    };
    for pair in &set.pairs {
        *out.per_path.entry(pair.a.clone()).or_default() += 1;
        *out.per_path.entry(pair.b.clone()).or_default() += 1;
    }
    Ok(out)
}

/// Earliest `file_change.at` for the repository — where the Engram window begins.
///
/// `None` means Engram has observed nothing at all, and it is the one field whose absence makes
/// the whole burst dimension unmeasured rather than zero.
pub fn observed_since(conn: &Connection, repo: RepoId) -> Result<Option<i64>> {
    // `MIN` over an empty set is SQL NULL, which is why the row always exists and the
    // `Option` comes from the column rather than from the row count.
    Ok(conn.query_row(
        "SELECT MIN(at) FROM file_change WHERE repo_id = ?1",
        params![repo],
        |r| r.get::<_, Option<i64>>(0),
    )?)
}

/// Files in the tree whose extension has no import scanner, counted per extension.
///
/// The census behind "this repository is 80% Java and Engram scanned none of it", which is the
/// difference between a finding and an admission of ignorance. Takes the tree listing rather than
/// reading one, because the tree is the caller's to choose.
#[must_use]
pub fn unscanned_census<'a>(
    tree_paths: impl IntoIterator<Item = &'a str>,
    is_scanned_extension: impl Fn(&str) -> bool,
) -> BTreeMap<String, u32> {
    let mut out: BTreeMap<String, u32> = BTreeMap::new();
    for path in tree_paths {
        if is_scanned_extension(path) {
            continue;
        }
        let ext = path
            .rsplit_once('/')
            .map_or(path, |(_, name)| name)
            .rsplit_once('.')
            .map_or("(no extension)", |(_, e)| e);
        *out.entry(ext.to_owned()).or_default() += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use engram_core::BurstId;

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
        /// One burst that wrote `paths` at `at`.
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
    }

    const HOUR: i64 = 3_600 * 1_000_000;

    #[test]
    fn burst_counts_respect_the_window() {
        let f = fixture();
        f.burst_at(&["a.rs", "b.rs"], 100 * HOUR);
        f.burst_at(&["a.rs", "b.rs"], 200 * HOUR);
        f.burst_at(&["a.rs"], 300 * HOUR);

        let all = burst_churn(f.store.conn(), f.repo, Micros(0), 10).unwrap();
        assert_eq!(all[0].path, "a.rs");
        assert_eq!(all[0].bursts, 3);
        assert_eq!(all[0].last_at, 300 * HOUR);
        assert_eq!(all[1].path, "b.rs");
        assert_eq!(all[1].bursts, 2);

        let recent = burst_churn(f.store.conn(), f.repo, Micros(250 * HOUR), 10).unwrap();
        assert_eq!(recent.len(), 1, "{recent:?}");
        assert_eq!(recent[0].path, "a.rs");
        assert_eq!(recent[0].bursts, 1);
    }

    #[test]
    fn a_watched_path_with_no_bursts_measures_zero_rather_than_disappearing() {
        // The distinction the whole layer exists for. An absent key would mean "not measured",
        // which about a watched repository is false.
        let f = fixture();
        f.burst_at(&["a.rs", "b.rs"], 100 * HOUR);
        let asked: BTreeSet<String> = ["a.rs", "quiet.rs"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let got = burst_churn_for(f.store.conn(), f.repo, Micros(0), &asked).unwrap();
        assert_eq!(got.get("a.rs"), Some(&1));
        assert_eq!(
            got.get("quiet.rs"),
            Some(&0),
            "a file nobody has touched is a measured zero"
        );
        assert_eq!(got.len(), 2, "no path the caller asked about is dropped");
    }

    #[test]
    fn an_empty_path_set_asks_nothing() {
        let f = fixture();
        f.burst_at(&["a.rs", "b.rs"], 100 * HOUR);
        let got = burst_churn_for(f.store.conn(), f.repo, Micros(0), &BTreeSet::new()).unwrap();
        assert!(got.is_empty());
    }

    #[test]
    fn a_path_set_larger_than_one_chunk_is_answered_in_full() {
        let f = fixture();
        let owned: Vec<String> = (0..IN_CHUNK + 50)
            .map(|i| format!("src/f{i:04}.rs"))
            .collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        f.burst_at(&refs, 100 * HOUR);
        let asked: BTreeSet<String> = owned.iter().cloned().collect();
        let got = burst_churn_for(f.store.conn(), f.repo, Micros(0), &asked).unwrap();
        assert_eq!(got.len(), owned.len());
        assert!(
            got.values().all(|v| *v == 1),
            "a chunk boundary lost a count"
        );
    }

    #[test]
    fn the_observed_window_starts_at_the_first_change_and_is_none_before_any() {
        let f = fixture();
        assert_eq!(
            observed_since(f.store.conn(), f.repo).unwrap(),
            None,
            "nothing observed is not the same as observed-and-quiet"
        );
        f.burst_at(&["a.rs", "b.rs"], 500 * HOUR);
        f.burst_at(&["a.rs", "b.rs"], 100 * HOUR);
        assert_eq!(
            observed_since(f.store.conn(), f.repo).unwrap(),
            Some(100 * HOUR)
        );
    }

    #[test]
    fn the_fan_out_dimension_counts_distinct_partners_per_path() {
        let f = fixture();
        for _ in 0..3 {
            f.burst_at(&["hub.rs", "x.rs"], 100 * HOUR);
            f.burst_at(&["hub.rs", "y.rs"], 100 * HOUR);
        }
        let opts = PairOptions {
            exclude_import_edges: false,
            limit: FANOUT_MAX_PAIRS,
            ..PairOptions::default()
        };
        let fanout = cochange_fanout(f.store.conn(), f.repo, opts).unwrap();
        assert!(!fanout.truncated);
        assert_eq!(fanout.per_path.get("hub.rs"), Some(&2));
        assert_eq!(fanout.per_path.get("x.rs"), Some(&1));
        assert_eq!(fanout.per_path.get("y.rs"), Some(&1));
    }

    #[test]
    fn the_unscanned_census_names_the_extensions_nothing_looked_at() {
        let paths = [
            "src/main.rs",
            "src/Widget.java",
            "src/Other.java",
            "README.md",
            "Makefile",
        ];
        let census = unscanned_census(paths.iter().copied(), |p| p.ends_with(".rs"));
        assert_eq!(census.get("java"), Some(&2));
        assert_eq!(census.get("md"), Some(&1));
        assert_eq!(census.get("(no extension)"), Some(&1));
        assert_eq!(census.get("rs"), None, "a scanned extension is not a gap");
    }
}
