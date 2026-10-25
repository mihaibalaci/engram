//! Persistence for import edges, and the reverse lookup the blast radius needs.
//!
//! The question a restore plan asks is the *reverse* of the one source code answers. Source
//! says "this file imports those files"; the plan needs "which files import the ones I am about
//! to revert", because those are the files left disagreeing with what changed. That is why
//! `file_import_to_ix` exists and why it is the only index here that matters for latency.
//!
//! Edges are stored per source file and replaced wholesale when that file is rescanned. Nothing
//! merges or accumulates: a file's imports are entirely determined by its current contents, so
//! a partial update would leave edges behind for imports that had been deleted — a stale
//! "depends on" being precisely the claim this feature must not make.

use std::collections::BTreeMap;

use engram_core::{Micros, RepoId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::Result;

/// One stored edge, as the blast radius consumes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportEdge {
    pub from: String,
    pub to: String,
    pub lang: String,
    pub how: String,
    pub confidence: u8,
    /// Symbol names the importing file brings in from `to`.
    ///
    /// Empty means **"could not tell"**, never "none": a glob or namespace import reaches
    /// everything, so a caller narrowing by symbol must keep the whole-file warning.
    pub symbols: Vec<String>,
}

/// How much of a repository has been scanned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Files scanned, whatever the outcome.
    pub files_scanned: u32,
    /// Edges currently recorded.
    pub edges: u32,
}

/// The memo state for one path: the blob its edges came from **and the scanner version that
/// produced them**.
///
/// Both halves are the key. Keying on the blob alone is the defect this type exists to fix: an
/// upgrade that improved edge extraction never re-derived a file whose content had not changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanState {
    pub blob_sha: String,
    pub scanner: u32,
}

/// One file's derivation, as a writer receives it.
///
/// Grouped rather than passed as seven positional parameters, because the fenced writer needs all
/// of them *plus* its fence and a caller cannot be expected to keep eight positions straight. The
/// five fields travel together everywhere: they are what one pass over one file produced.
#[derive(Debug, Clone, Copy)]
pub struct Derivation<'a> {
    pub path: &'a str,
    pub lang: &'a str,
    /// Blob the edges were derived from.
    pub blob_sha: &'a str,
    pub edges: &'a [ImportEdge],
    /// Version of the extraction logic that produced `edges`. Passed in from `engramd` rather
    /// than read from `engram-graph` here, because `engram-store` does not depend on
    /// `engram-graph` and this work adds no dependency.
    pub scanner: u32,
}

/// What is recorded about one file's derivation.
///
/// `lang` is what the dead-code tiering reads; `scanner` is what `stale_scans` counts against;
/// `derived_seq` is the fence the one-shot full pass compares against, and `scanned_at` is the
/// human-facing "when", which is **not** used for ordering — see [`next_derive_seq`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRow {
    pub lang: String,
    pub scanner: u32,
    pub scanned_at: Micros,
    pub derived_seq: i64,
}

/// Allocate the next derivation sequence, inside the caller's transaction.
///
/// Two writers touch `file_import_scan`: the incremental refresh a settling burst performs on the
/// watch thread, and the one-shot full pass on its own thread. They can overlap, and they do not
/// have equal claim on the truth — the burst's row comes from the newest snapshot tree in
/// existence, the pass's from whatever tree was latest when it started. So the pass's writes and
/// prunes are conditional on the row being older than the pass, and "older" has to be something
/// more dependable than a wall clock: `Micros::now()` is `SystemTime`-based and saturating, and a
/// clock stepping backwards mid-pass would let a stale write win while carrying the current
/// `scanner`, which is the one failure that is wrong *and* indistinguishable from right.
///
/// A monotone counter in `meta` has neither problem. It is allocated in the same transaction as
/// the row, so a committed row's sequence is always greater than the sequence of every row
/// committed before it, whatever the clock did.
fn next_derive_seq(tx: &Connection) -> Result<i64> {
    tx.execute(
        "INSERT INTO meta(key, value) VALUES('derive_seq', '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)",
        [],
    )?;
    Ok(tx.query_row(
        "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'derive_seq'",
        [],
        |r| r.get(0),
    )?)
}

/// Allocate the derivation sequence that fences one full scan pass, before it reads anything.
///
/// The ordering argument the fence rests on: every `file_import_scan` row committed before this
/// call carries a strictly smaller `derived_seq`, and every row committed after it carries a
/// strictly larger one. So `row.derived_seq < pass_seq` means "derived from a tree the pass's own
/// tree is at least as new as", which is safe to overwrite, and anything else means a concurrent
/// writer got there with something at least as new, which is not. There is no third case.
pub fn begin_pass(conn: &Connection) -> Result<i64> {
    let tx = conn.unchecked_transaction()?;
    let seq = next_derive_seq(&tx)?;
    tx.commit()?;
    Ok(seq)
}

/// The derivation sequence currently recorded for `path`, if it has been scanned.
fn derived_seq_of(conn: &Connection, repo: RepoId, path: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT derived_seq FROM file_import_scan WHERE repo_id = ?1 AND path = ?2",
            params![repo, path],
            |r| r.get(0),
        )
        .optional()?)
}

/// Write one file's edges and its scan row. Caller owns the transaction and the fence.
fn write_edges(tx: &Connection, repo: RepoId, d: &Derivation<'_>, seq: i64) -> Result<()> {
    let Derivation {
        path,
        lang,
        blob_sha,
        edges,
        scanner,
    } = *d;
    let now = Micros::now();

    tx.execute(
        "DELETE FROM file_import WHERE repo_id = ?1 AND from_path = ?2",
        params![repo, path],
    )?;
    {
        let mut stmt = tx.prepare(
            "INSERT OR REPLACE INTO file_import(repo_id, from_path, to_path, lang, how,
                                                confidence, symbols, scanned_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for e in edges {
            // NULL rather than an empty string when nothing could be told, so the two cases
            // are distinguishable in the database as well as in the type.
            let symbols = if e.symbols.is_empty() {
                None
            } else {
                Some(e.symbols.join(","))
            };
            stmt.execute(params![
                repo,
                e.from,
                e.to,
                e.lang,
                e.how,
                i64::from(e.confidence),
                symbols,
                now
            ])?;
        }
    }
    tx.execute(
        "INSERT INTO file_import_scan(repo_id, path, lang, blob_sha, edges, scanned_at,
                                      scanner, derived_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(repo_id, path) DO UPDATE SET
             lang = excluded.lang,
             blob_sha = excluded.blob_sha,
             edges = excluded.edges,
             scanned_at = excluded.scanned_at,
             scanner = excluded.scanner,
             derived_seq = excluded.derived_seq",
        params![
            repo,
            path,
            lang,
            blob_sha,
            i64::try_from(edges.len()).unwrap_or(i64::MAX),
            now,
            scanner,
            seq
        ],
    )?;
    Ok(())
}

/// Replace every edge out of one file, and record that it was scanned and by which scanner.
///
/// One transaction, because a reader seeing a file with its old edges deleted and its new ones
/// not yet written would conclude it imports nothing — and report that as a finding. `scanner`
/// goes into the same statement as `blob_sha`, so a row and its provenance can never disagree.
///
/// Unconditional: this is the form the burst path uses, and a burst's derivation is from the
/// newest tree there is, so it must never lose and must never pay for a comparison. The full
/// pass uses [`replace_for_file_if_older`] instead.
pub fn replace_for_file(conn: &Connection, repo: RepoId, d: &Derivation<'_>) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let seq = next_derive_seq(&tx)?;
    write_edges(&tx, repo, d, seq)?;
    tx.commit()?;
    Ok(())
}

/// [`replace_for_file`], but it declines when a fresher derivation already exists.
///
/// Writes only when there is no `file_import_scan` row, or the row's `derived_seq` is strictly
/// older than `not_after`. A tie declines, because declining is the safe direction: the other
/// writer's row is derived from a tree at least as new as this caller's.
///
/// The comparison and both writes are in one transaction, so a burst committing between the
/// check and the write cannot be overwritten.
///
/// Returns the sequence it allocated, or `None` if it declined — a number rather than an
/// invisible no-op, and the sequence is what the caller's own prune has to fence against
/// (§6.3.1 rule 3).
pub fn replace_for_file_if_older(
    conn: &Connection,
    repo: RepoId,
    d: &Derivation<'_>,
    not_after: i64,
) -> Result<Option<i64>> {
    let tx = conn.unchecked_transaction()?;
    if let Some(existing) = derived_seq_of(&tx, repo, d.path)?
        && existing >= not_after
    {
        return Ok(None);
    }
    let seq = next_derive_seq(&tx)?;
    write_edges(&tx, repo, d, seq)?;
    tx.commit()?;
    Ok(Some(seq))
}

/// Forget a file entirely, in both directions.
///
/// Called when a path leaves the tree. Inbound edges go too: an edge pointing at a file that no
/// longer exists would surface as a dependency on nothing.
pub fn forget_file(conn: &Connection, repo: RepoId, path: &str) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    delete_file(&tx, repo, path)?;
    tx.commit()?;
    Ok(())
}

/// [`forget_file`], but it declines when the row is newer than `not_after`.
///
/// The prune half of the fence, and it is needed for the same reason the write half is: the full
/// pass decides what to delete from a tree listing it read a moment ago, and a burst can create a
/// path between that read and the delete. Deleting is the destructive direction — `forget_file` is
/// bidirectional, so it takes every edge *into* the path with it and nothing re-derives them — so
/// a row the pass cannot prove is stale is left alone.
///
/// `not_after` is `pass_seq` for a path the pass did not write, and the sequence of its own write
/// for a path it did. Returns whether it deleted.
pub fn forget_file_if_not_newer(
    conn: &Connection,
    repo: RepoId,
    path: &str,
    not_after: i64,
) -> Result<bool> {
    let tx = conn.unchecked_transaction()?;
    match derived_seq_of(&tx, repo, path)? {
        // No row to prune. Not a decline to report and not a deletion either.
        None => return Ok(false),
        Some(existing) if existing > not_after => return Ok(false),
        Some(_) => {}
    }
    delete_file(&tx, repo, path)?;
    tx.commit()?;
    Ok(true)
}

fn delete_file(tx: &Connection, repo: RepoId, path: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM file_import WHERE repo_id = ?1 AND (from_path = ?2 OR to_path = ?2)",
        params![repo, path],
    )?;
    tx.execute(
        "DELETE FROM file_import_scan WHERE repo_id = ?1 AND path = ?2",
        params![repo, path],
    )?;
    Ok(())
}

/// The blob a file's edges were derived from and the scanner that derived them, if it has been
/// scanned.
///
/// Both fields, never just the blob: an unchanged blob needs no rescan *only if* the code that
/// read it has not changed either, which is what makes the refresh after each burst cheap without
/// freezing a file's edges at the version of the scanner that first saw it.
pub fn scan_state(conn: &Connection, repo: RepoId, path: &str) -> Result<Option<ScanState>> {
    Ok(conn
        .query_row(
            "SELECT blob_sha, scanner FROM file_import_scan WHERE repo_id = ?1 AND path = ?2",
            params![repo, path],
            |r| {
                Ok(ScanState {
                    blob_sha: r.get(0)?,
                    scanner: r.get(1)?,
                })
            },
        )
        .optional()?)
}

/// Paths with a `file_import_scan` row, and what is recorded about each derivation.
///
/// A map rather than a list of paths so its callers each get what they need from one query: the
/// prune compares `derived_seq`, the coverage statement counts rows, and the dead-code tiering
/// asks "was it scanned, and as what language".
pub fn scanned_paths(conn: &Connection, repo: RepoId) -> Result<BTreeMap<String, ScanRow>> {
    let mut stmt = conn.prepare(
        "SELECT path, lang, scanner, scanned_at, derived_seq
           FROM file_import_scan
          WHERE repo_id = ?1
          ORDER BY path",
    )?;
    let rows = stmt
        .query_map(params![repo], |r| {
            Ok((
                r.get::<_, String>(0)?,
                ScanRow {
                    lang: r.get(1)?,
                    scanner: r.get(2)?,
                    scanned_at: r.get(3)?,
                    derived_seq: r.get(4)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    Ok(rows)
}

/// Rows derived by a scanner older than `scanner`.
///
/// What is left to re-derive after an upgrade, so a view can say "edges are still being
/// re-derived" instead of publishing a confident partial graph. It counts rows, so it
/// structurally cannot see a file that has no row at all — a `SCANNER_VERSION` bump that adds a
/// language produces exactly those, and the caller counts them separately.
pub fn stale_scans(conn: &Connection, repo: RepoId, scanner: u32) -> Result<u32> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM file_import_scan WHERE repo_id = ?1 AND scanner < ?2",
        params![repo, scanner],
        |r| r.get(0),
    )?)
}

/// Scanned-file counts per language, for the coverage statement.
///
/// Counts rows in the scan table rather than files in the tree, so it answers "how much did we
/// look at" and never "how much is there" — the caller pairs it with the tree listing, and the
/// difference between the two is the number a reader needs before trusting a map.
pub fn scanned_languages(conn: &Connection, repo: RepoId) -> Result<BTreeMap<String, u32>> {
    let mut stmt = conn.prepare(
        "SELECT lang, COUNT(*) FROM file_import_scan WHERE repo_id = ?1 GROUP BY lang ORDER BY lang",
    )?;
    let rows = stmt
        .query_map(params![repo], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    Ok(rows)
}

/// The architecture map's ceiling, and `limit`'s validated maximum.
pub const MAP_MAX_EDGES: u32 = 20_000;

/// Every edge in the repository, ordered for determinism.
///
/// `limit` guards against an unbounded response on a huge repository and is the caller's choice
/// rather than a hidden constant. **Reaching it is reported, never silent**: the caller compares
/// the returned length against the limit it passed and says the map was truncated, because a
/// quietly short edge list reads as a sparsely-coupled repository.
///
/// Ordered by `(from_path, to_path)`, which is the primary key order, so the table's own index
/// serves it and two requests over the same data return byte-identical lists.
pub fn all_edges(conn: &Connection, repo: RepoId, limit: u32) -> Result<Vec<ImportEdge>> {
    let mut stmt = conn.prepare(
        "SELECT from_path, to_path, lang, how, confidence, symbols
           FROM file_import
          WHERE repo_id = ?1
          ORDER BY from_path, to_path
          LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(params![repo, limit], read_edge)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Every edge's `(from_path, to_path)`, uncapped, in primary-key order.
///
/// For counting a whole level when [`all_edges`] reached its cap: two text columns per row and
/// nothing else, so the knowledge graph's totals can describe the repository rather than the
/// capped subset. Only called on that path, so an ordinary request pays nothing for it.
pub fn edge_endpoints(conn: &Connection, repo: RepoId) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT from_path, to_path FROM file_import WHERE repo_id = ?1 ORDER BY from_path, to_path",
    )?;
    let rows = stmt
        .query_map(params![repo], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Inbound edge count per path — the dependents dimension.
///
/// A path with edges pointing at it is in the map; a scanned path with none is **absent here and
/// `Some(0)` to its caller**, which is a measurement. The caller must not read an absence from
/// this map as "not measured": that distinction comes from [`scanned_paths`], which says whether
/// the file was looked at in the first place.
pub fn dependents(conn: &Connection, repo: RepoId) -> Result<BTreeMap<String, u32>> {
    let mut stmt = conn.prepare(
        "SELECT to_path, COUNT(*) FROM file_import WHERE repo_id = ?1 GROUP BY to_path ORDER BY to_path",
    )?;
    let rows = stmt
        .query_map(params![repo], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    Ok(rows)
}

/// One edge row, read the one way.
fn read_edge(r: &rusqlite::Row<'_>) -> rusqlite::Result<ImportEdge> {
    Ok(ImportEdge {
        from: r.get(0)?,
        to: r.get(1)?,
        lang: r.get(2)?,
        how: r.get(3)?,
        confidence: u8::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
        symbols: r
            .get::<_, Option<String>>(5)?
            .map(|s| s.split(',').map(str::to_owned).collect())
            .unwrap_or_default(),
    })
}

/// Files that import any of `targets`, excluding files in `targets` themselves.
///
/// The blast-radius query. Scoped paths are excluded because they are the ones being restored —
/// an edge between two files inside the change set says nothing about what is left stranded.
pub fn importers_of(
    conn: &Connection,
    repo: RepoId,
    targets: &[String],
    limit: u32,
) -> Result<Vec<ImportEdge>> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    crate::cochange::load_scope(conn, targets)?;

    let mut stmt = conn.prepare(
        "SELECT from_path, to_path, lang, how, confidence, symbols
           FROM file_import
          WHERE repo_id = ?1
            AND to_path IN (SELECT path FROM blast_scope)
            AND from_path NOT IN (SELECT path FROM blast_scope)
          ORDER BY confidence DESC, from_path, to_path
          LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(params![repo, limit], read_edge)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The cap on [`edges_into`] that the views use.
///
/// Generous because it is one indexed query over a page's files, and short because an answer
/// that needed more than this would be listing a file imported by thousands of others, where the
/// list is not the useful part. Reaching it is reported through [`EdgesInto::truncated`].
pub const EDGES_INTO_LIMIT: u32 = 5_000;

/// The answer of [`edges_into`]: the edges, and whether the limit cut the list short.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EdgesInto {
    /// Ordered by `(to_path, from_path)`. When `truncated`, every target strictly before the last
    /// edge's `to` is complete; the last `to` and every target after it may be missing importers.
    pub edges: Vec<ImportEdge>,
    pub truncated: bool,
}

/// Every edge into any of `targets`, **including** edges between two targets.
///
/// The "who names this symbol" query. Unlike [`importers_of`] (the blast radius, where an edge
/// inside the change set says nothing about what is left stranded), a sibling on the same page
/// importing a symbol is exactly the answer. Reads `limit + 1` rows so a cut is reported rather
/// than silent.
pub fn edges_into(
    conn: &Connection,
    repo: RepoId,
    targets: &[String],
    limit: u32,
) -> Result<EdgesInto> {
    if targets.is_empty() {
        return Ok(EdgesInto::default());
    }
    crate::cochange::load_scope(conn, targets)?;

    let mut stmt = conn.prepare(
        "SELECT from_path, to_path, lang, how, confidence, symbols
           FROM file_import
          WHERE repo_id = ?1
            AND to_path IN (SELECT path FROM blast_scope)
          ORDER BY to_path, from_path
          LIMIT ?2",
    )?;
    let mut edges = stmt
        .query_map(params![repo, i64::from(limit) + 1], read_edge)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let truncated = edges.len() > limit as usize;
    edges.truncate(limit as usize);
    Ok(EdgesInto { edges, truncated })
}

/// How much of this repository has been scanned.
pub fn coverage(conn: &Connection, repo: RepoId) -> Result<Coverage> {
    let files_scanned: u32 = conn.query_row(
        "SELECT COUNT(*) FROM file_import_scan WHERE repo_id = ?1",
        params![repo],
        |r| r.get(0),
    )?;
    let edges: u32 = conn.query_row(
        "SELECT COUNT(*) FROM file_import WHERE repo_id = ?1",
        params![repo],
        |r| r.get(0),
    )?;
    Ok(Coverage {
        files_scanned,
        edges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    fn fixture() -> (Store, RepoId) {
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
        (store, repo)
    }

    fn edge(from: &str, to: &str, how: &str, confidence: u8) -> ImportEdge {
        ImportEdge {
            from: from.to_owned(),
            to: to.to_owned(),
            lang: "rust".to_owned(),
            how: how.to_owned(),
            confidence,
            symbols: vec![],
        }
    }

    /// The current scanner, for the callers that do not care which one wrote the row.
    ///
    /// `engram-store` does not depend on `engram-graph` and must not start to, so the real
    /// `SCANNER_VERSION` is passed in from `engramd`. One is the value it ships at.
    const NOW: u32 = 1;

    fn put(s: &Store, r: RepoId, from: &str, blob: &str, edges: &[ImportEdge]) {
        put_as(s, r, from, blob, edges, NOW);
    }

    fn put_as(s: &Store, r: RepoId, from: &str, blob: &str, edges: &[ImportEdge], scanner: u32) {
        replace_for_file(s.conn(), r, &derivation(from, blob, edges, scanner)).unwrap();
    }

    fn derivation<'a>(
        path: &'a str,
        blob: &'a str,
        edges: &'a [ImportEdge],
        scanner: u32,
    ) -> Derivation<'a> {
        Derivation {
            path,
            lang: "rust",
            blob_sha: blob,
            edges,
            scanner,
        }
    }

    /// The memo decision, as `engramd` makes it: blob **and** scanner must both match.
    fn fresh(s: &Store, r: RepoId, path: &str, blob: &str, scanner: u32) -> bool {
        scan_state(s.conn(), r, path)
            .unwrap()
            .is_some_and(|st| st.blob_sha == blob && st.scanner == scanner)
    }

    #[test]
    fn importers_of_answers_the_reverse_question() {
        // Source says a imports b. The restore plan needs the other direction.
        let (s, r) = fixture();
        put(
            &s,
            r,
            "src/a.rs",
            "blob1",
            &[edge("src/a.rs", "src/b.rs", "rooted", 85)],
        );
        put(
            &s,
            r,
            "src/c.rs",
            "blob2",
            &[edge("src/c.rs", "src/b.rs", "relative", 95)],
        );

        let got = importers_of(s.conn(), r, &["src/b.rs".to_owned()], 50).unwrap();
        let froms: Vec<&str> = got.iter().map(|e| e.from.as_str()).collect();
        assert_eq!(froms, vec!["src/c.rs", "src/a.rs"], "strongest first");
    }

    #[test]
    fn files_inside_the_scope_are_not_reported_as_collateral() {
        // They are being restored. An edge between two files in the change set says nothing
        // about what the restore leaves behind.
        let (s, r) = fixture();
        put(
            &s,
            r,
            "src/a.rs",
            "b1",
            &[edge("src/a.rs", "src/b.rs", "rooted", 85)],
        );
        put(
            &s,
            r,
            "src/outside.rs",
            "b2",
            &[edge("src/outside.rs", "src/b.rs", "rooted", 85)],
        );

        let scope = vec!["src/b.rs".to_owned(), "src/a.rs".to_owned()];
        let got = importers_of(s.conn(), r, &scope, 50).unwrap();
        let froms: Vec<&str> = got.iter().map(|e| e.from.as_str()).collect();
        assert_eq!(froms, vec!["src/outside.rs"]);
    }

    #[test]
    fn edges_into_keeps_importers_inside_the_target_set_and_reports_its_limit() {
        // The symbol index's question. Two files on one page importing each other are each
        // other's importers; the blast-radius query drops both edges.
        let (s, r) = fixture();
        put(
            &s,
            r,
            "src/a.rs",
            "b1",
            &[edge("src/a.rs", "src/b.rs", "rooted", 85)],
        );
        put(
            &s,
            r,
            "src/b.rs",
            "b2",
            &[edge("src/b.rs", "src/a.rs", "rooted", 85)],
        );
        put(
            &s,
            r,
            "src/outside.rs",
            "b3",
            &[edge("src/outside.rs", "src/b.rs", "rooted", 85)],
        );
        let page = vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()];

        let got = edges_into(s.conn(), r, &page, 50).unwrap();
        let pairs: Vec<(&str, &str)> = got
            .edges
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("src/b.rs", "src/a.rs"),
                ("src/a.rs", "src/b.rs"),
                ("src/outside.rs", "src/b.rs"),
            ],
            "ordered by (to, from), and the two edges inside the page are kept"
        );
        assert!(!got.truncated);

        let cut = edges_into(s.conn(), r, &page, 1).unwrap();
        assert_eq!(cut.edges.len(), 1);
        assert!(cut.truncated, "a cut must be reported, never silent");

        let exact = edges_into(s.conn(), r, &page, 3).unwrap();
        assert_eq!(exact.edges.len(), 3);
        assert!(!exact.truncated, "exactly the limit is not a cut");

        let pairs = edge_endpoints(s.conn(), r).unwrap();
        assert_eq!(
            pairs.len(),
            3,
            "edge_endpoints is uncapped and repository-wide"
        );
        assert_eq!(pairs[0], ("src/a.rs".to_owned(), "src/b.rs".to_owned()));
    }

    #[test]
    fn rescanning_replaces_edges_rather_than_accumulating() {
        // A file's imports are fully determined by its contents, so a deleted import must
        // disappear. A stale "depends on" is the one claim this feature must not make.
        let (s, r) = fixture();
        put(
            &s,
            r,
            "src/a.rs",
            "b1",
            &[
                edge("src/a.rs", "src/b.rs", "rooted", 85),
                edge("src/a.rs", "src/c.rs", "rooted", 85),
            ],
        );
        assert_eq!(coverage(s.conn(), r).unwrap().edges, 2);

        // The import of c.rs was removed from the source.
        put(
            &s,
            r,
            "src/a.rs",
            "b2",
            &[edge("src/a.rs", "src/b.rs", "rooted", 85)],
        );
        let cov = coverage(s.conn(), r).unwrap();
        assert_eq!(cov.edges, 1, "the removed import must be gone");
        assert_eq!(cov.files_scanned, 1, "still one scanned file, not two");
        assert!(
            importers_of(s.conn(), r, &["src/c.rs".to_owned()], 50)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_scanned_file_with_no_imports_is_distinguishable_from_an_unscanned_one() {
        // Otherwise "no dependencies" cannot be told apart from "never looked", and the first
        // is a finding while the second is ignorance.
        let (s, r) = fixture();
        put(&s, r, "src/leaf.rs", "b1", &[]);

        assert_eq!(
            scan_state(s.conn(), r, "src/leaf.rs")
                .unwrap()
                .map(|st| st.blob_sha),
            Some("b1".to_owned())
        );
        assert_eq!(scan_state(s.conn(), r, "src/never.rs").unwrap(), None);
        let cov = coverage(s.conn(), r).unwrap();
        assert_eq!((cov.files_scanned, cov.edges), (1, 0));
    }

    #[test]
    fn forgetting_a_file_removes_edges_in_both_directions() {
        // An inbound edge to a deleted file would surface as a dependency on nothing.
        let (s, r) = fixture();
        put(
            &s,
            r,
            "src/a.rs",
            "b1",
            &[edge("src/a.rs", "src/gone.rs", "rooted", 85)],
        );
        put(
            &s,
            r,
            "src/gone.rs",
            "b2",
            &[edge("src/gone.rs", "src/b.rs", "rooted", 85)],
        );

        forget_file(s.conn(), r, "src/gone.rs").unwrap();

        assert_eq!(coverage(s.conn(), r).unwrap().edges, 0, "both directions");
        assert_eq!(scan_state(s.conn(), r, "src/gone.rs").unwrap(), None);
    }

    #[test]
    fn a_row_from_an_older_scanner_is_stale_and_one_at_the_current_version_is_fresh() {
        // The defect this column exists for: with the blob alone as the memo key, an upgrade
        // that improved extraction never revisited a file whose content had not changed.
        let (s, r) = fixture();
        put_as(&s, r, "src/a.rs", "b1", &[], 0);

        assert!(
            !fresh(&s, r, "src/a.rs", "b1", 1),
            "scanner 0 must be stale against scanner 1, identical blob or not"
        );
        assert!(
            fresh(&s, r, "src/a.rs", "b1", 0),
            "and fresh against the scanner that actually wrote it"
        );
        assert!(
            !fresh(&s, r, "src/a.rs", "b2", 0),
            "a changed blob is still stale, whatever the scanner"
        );
        assert!(
            !fresh(&s, r, "src/never.rs", "b1", 0),
            "no row, no freshness"
        );
    }

    #[test]
    fn replace_for_file_writes_the_scanner_version_it_is_given() {
        let (s, r) = fixture();
        put_as(&s, r, "src/a.rs", "b1", &[], 7);
        assert_eq!(
            scan_state(s.conn(), r, "src/a.rs")
                .unwrap()
                .unwrap()
                .scanner,
            7
        );
    }

    #[test]
    fn a_scanner_bump_re_derives_edges_with_no_file_content_changing() {
        // The required re-derivation test. The blob is byte-identical across both scans — only
        // the scanner version differs — so this is exactly the upgrade case: nothing on disk
        // moved, and the edge set still has to be rebuilt.
        let (s, r) = fixture();
        let blob = "b-unchanged";
        put_as(
            &s,
            r,
            "src/a.rs",
            blob,
            &[edge("src/a.rs", "src/b.rs", "rooted", 85)],
            0,
        );
        assert_eq!(coverage(s.conn(), r).unwrap().edges, 1);

        // The upgrade. The memo must now report stale for the same blob.
        assert!(!fresh(&s, r, "src/a.rs", blob, 1));

        // The rescan a stale memo triggers. The new scanner resolves a specifier the old one
        // dropped, which is the whole reason a bump exists.
        put_as(
            &s,
            r,
            "src/a.rs",
            blob,
            &[
                edge("src/a.rs", "src/b.rs", "rooted", 85),
                edge("src/a.rs", "src/c.rs", "relative", 95),
            ],
            1,
        );

        let st = scan_state(s.conn(), r, "src/a.rs").unwrap().unwrap();
        assert_eq!(st.blob_sha, blob, "the file never changed");
        assert_eq!(st.scanner, 1, "but the derivation did");
        assert_eq!(
            coverage(s.conn(), r).unwrap().edges,
            2,
            "the edge the new scanner resolves must appear without any edit"
        );
        assert!(fresh(&s, r, "src/a.rs", blob, 1), "and now it is current");
        assert_eq!(stale_scans(s.conn(), r, 1).unwrap(), 0);
    }

    #[test]
    fn stale_scans_counts_exactly_the_older_rows() {
        let (s, r) = fixture();
        put_as(&s, r, "src/old1.rs", "b1", &[], 0);
        put_as(&s, r, "src/old2.rs", "b2", &[], 0);
        put_as(&s, r, "src/current.rs", "b3", &[], 1);
        // A row from a *newer* scanner than ours is not stale either — it is ahead, and
        // counting it would report work this build cannot do.
        put_as(&s, r, "src/ahead.rs", "b4", &[], 2);

        assert_eq!(stale_scans(s.conn(), r, 1).unwrap(), 2);
        assert_eq!(stale_scans(s.conn(), r, 2).unwrap(), 3);
        assert_eq!(stale_scans(s.conn(), r, 0).unwrap(), 0);
        assert_eq!(
            stale_scans(s.conn(), RepoId::new(), 1).unwrap(),
            0,
            "scoped to the repository"
        );
    }

    #[test]
    fn scanned_paths_reports_what_produced_each_row() {
        let (s, r) = fixture();
        put_as(&s, r, "src/a.rs", "b1", &[], 0);
        put_as(&s, r, "src/b.rs", "b2", &[], 1);

        let rows = scanned_paths(s.conn(), r).unwrap();
        assert_eq!(
            rows.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["src/a.rs", "src/b.rs"],
            "ordered, so nothing downstream depends on hash order"
        );
        assert_eq!(rows["src/a.rs"].scanner, 0);
        assert_eq!(rows["src/b.rs"].scanner, 1);
        assert_eq!(rows["src/a.rs"].lang, "rust");
        assert!(
            rows["src/a.rs"].derived_seq < rows["src/b.rs"].derived_seq,
            "the later write must carry the later sequence"
        );
    }

    #[test]
    fn a_pass_sequence_separates_rows_written_before_it_from_rows_written_after() {
        let (s, r) = fixture();
        put(&s, r, "src/before.rs", "b1", &[]);
        let pass = begin_pass(s.conn()).unwrap();
        put(&s, r, "src/after.rs", "b2", &[]);

        let rows = scanned_paths(s.conn(), r).unwrap();
        assert!(rows["src/before.rs"].derived_seq < pass);
        assert!(rows["src/after.rs"].derived_seq > pass);
    }

    #[test]
    fn a_fenced_write_declines_against_a_newer_row_and_against_an_exact_tie() {
        // The spawned pass derives from whatever tree was latest when it started, so its write
        // must lose to anything newer. A tie declines because the other writer's row is derived
        // from a tree at least as new as this one's.
        let (s, r) = fixture();
        let fresh_edges = [edge("src/a.rs", "src/new.rs", "rooted", 85)];
        let pass_edges = [edge("src/a.rs", "src/old.rs", "rooted", 85)];

        // Newer row: a burst wrote after the pass began.
        let pass = begin_pass(s.conn()).unwrap();
        put(&s, r, "src/a.rs", "burst-blob", &fresh_edges);
        let pass_write = derivation("src/a.rs", "pass-blob", &pass_edges, NOW);
        let wrote = replace_for_file_if_older(s.conn(), r, &pass_write, pass).unwrap();
        assert_eq!(wrote, None, "a stale write must not land");
        assert_eq!(
            scan_state(s.conn(), r, "src/a.rs")
                .unwrap()
                .unwrap()
                .blob_sha,
            "burst-blob",
            "and must not have replaced the burst's row"
        );
        let edges = importers_of(s.conn(), r, &["src/new.rs".to_owned()], 50).unwrap();
        assert_eq!(edges.len(), 1, "nor the burst's edges");

        // Exact tie: the row's sequence is the pass's own fence.
        let tie = scanned_paths(s.conn(), r).unwrap()["src/a.rs"].derived_seq;
        assert_eq!(
            replace_for_file_if_older(s.conn(), r, &pass_write, tie).unwrap(),
            None,
            "a tie declines"
        );
    }

    #[test]
    fn a_fenced_write_lands_against_an_older_row_and_against_a_missing_one() {
        let (s, r) = fixture();
        let pass_edges = [edge("src/a.rs", "src/b.rs", "rooted", 85)];

        // Older row.
        put_as(&s, r, "src/a.rs", "old-blob", &[], 0);
        let pass = begin_pass(s.conn()).unwrap();
        let seq = replace_for_file_if_older(
            s.conn(),
            r,
            &derivation("src/a.rs", "pass-blob", &pass_edges, NOW),
            pass,
        )
        .unwrap();
        assert!(seq.is_some(), "an older row is the pass's to replace");
        assert!(
            seq.unwrap() > pass,
            "and its own write is sequenced after its fence"
        );
        let st = scan_state(s.conn(), r, "src/a.rs").unwrap().unwrap();
        assert_eq!((st.blob_sha.as_str(), st.scanner), ("pass-blob", NOW));

        // Missing row.
        assert!(
            replace_for_file_if_older(
                s.conn(),
                r,
                &derivation("src/fresh.rs", "blob", &[], NOW),
                pass,
            )
            .unwrap()
            .is_some(),
            "no row means nothing to lose to"
        );
    }

    #[test]
    fn a_fenced_prune_deletes_a_row_older_than_the_pass_and_declines_a_newer_one() {
        let (s, r) = fixture();
        put(&s, r, "src/stale.rs", "b1", &[]);
        let pass = begin_pass(s.conn()).unwrap();
        put(&s, r, "src/fresh.rs", "b2", &[]);

        assert!(
            forget_file_if_not_newer(s.conn(), r, "src/stale.rs", pass).unwrap(),
            "a row predating the pass is the pass's to prune"
        );
        assert!(
            !forget_file_if_not_newer(s.conn(), r, "src/fresh.rs", pass).unwrap(),
            "a row written after the pass began must survive it"
        );
        assert_eq!(
            scanned_paths(s.conn(), r)
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["src/fresh.rs"]
        );
        assert!(
            !forget_file_if_not_newer(s.conn(), r, "src/absent.rs", pass).unwrap(),
            "nothing to prune is not a deletion"
        );
    }

    #[test]
    fn a_prune_of_a_path_the_pass_itself_wrote_cannot_take_a_later_re_creation_with_it() {
        // MEDIUM 1, and the reason the prune fence is not a bare set-membership test: the pass
        // writes P, a burst deletes P, a second burst re-creates P with a correct row, and the
        // pass's prune then runs with a tree listing that predates the re-creation. Pruning on
        // membership alone would delete the burst's fresh row *and* every edge into P, with
        // nothing left to re-derive it.
        let (s, r) = fixture();
        let pass = begin_pass(s.conn()).unwrap();

        // The pass's own write, and the sequence it is fenced with from here on.
        let pass_edges = [edge("src/p.rs", "src/b.rs", "rooted", 85)];
        let own = replace_for_file_if_older(
            s.conn(),
            r,
            &derivation("src/p.rs", "pass-blob", &pass_edges, NOW),
            pass,
        )
        .unwrap()
        .expect("the pass writes a path with no row");

        // A burst deletes P, then a second burst re-creates it.
        forget_file(s.conn(), r, "src/p.rs").unwrap();
        put(
            &s,
            r,
            "src/p.rs",
            "burst-blob",
            &[edge("src/p.rs", "src/c.rs", "relative", 95)],
        );

        assert!(
            !forget_file_if_not_newer(s.conn(), r, "src/p.rs", own).unwrap(),
            "the pass must decline to prune a row newer than its own write"
        );
        let st = scan_state(s.conn(), r, "src/p.rs").unwrap().unwrap();
        assert_eq!(st.blob_sha, "burst-blob", "the burst's row survives");
        assert_eq!(
            importers_of(s.conn(), r, &["src/c.rs".to_owned()], 50)
                .unwrap()
                .len(),
            1,
            "and so do its edges"
        );
    }

    #[test]
    fn edges_do_not_leak_between_repositories() {
        let (s, r) = fixture();
        let other = RepoId::new();
        s.conn()
            .execute(
                "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                                  needs_full_scan, created_at, updated_at)
                 VALUES (?1, '/x', '/x/.git', '/x/.git', '{}', 'p', 0, 0, 0)",
                params![other],
            )
            .unwrap();
        put(
            &s,
            r,
            "src/a.rs",
            "b1",
            &[edge("src/a.rs", "src/b.rs", "rooted", 85)],
        );

        assert!(
            importers_of(s.conn(), other, &["src/b.rs".to_owned()], 50)
                .unwrap()
                .is_empty()
        );
        assert_eq!(coverage(s.conn(), other).unwrap().edges, 0);
    }

    #[test]
    fn an_empty_scope_asks_nothing() {
        let (s, r) = fixture();
        put(
            &s,
            r,
            "src/a.rs",
            "b1",
            &[edge("src/a.rs", "src/b.rs", "rooted", 85)],
        );
        assert!(importers_of(s.conn(), r, &[], 50).unwrap().is_empty());
    }

    #[test]
    fn deleting_a_repository_takes_its_edges_with_it() {
        let (s, r) = fixture();
        put(
            &s,
            r,
            "src/a.rs",
            "b1",
            &[edge("src/a.rs", "src/b.rs", "rooted", 85)],
        );
        s.conn()
            .execute("DELETE FROM repo WHERE id = ?1", params![r])
            .unwrap();
        let left: u32 = s
            .conn()
            .query_row("SELECT COUNT(*) FROM file_import", [], |x| x.get(0))
            .unwrap();
        assert_eq!(left, 0, "the cascade must reach both import tables");
    }

    #[test]
    fn the_whole_graph_loads_in_primary_key_order_and_reaching_the_limit_is_visible() {
        let (s, r) = fixture();
        put(
            &s,
            r,
            "src/z.rs",
            "z1",
            &[edge("src/z.rs", "src/a.rs", "relative", 95)],
        );
        put(
            &s,
            r,
            "src/a.rs",
            "a1",
            &[
                edge("src/a.rs", "src/m.rs", "rooted", 85),
                edge("src/a.rs", "src/b.rs", "package", 60),
            ],
        );

        let all = all_edges(s.conn(), r, MAP_MAX_EDGES).unwrap();
        let shape: Vec<(&str, &str)> = all
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("src/a.rs", "src/b.rs"),
                ("src/a.rs", "src/m.rs"),
                ("src/z.rs", "src/a.rs"),
            ],
            "ordered by (from_path, to_path), which is the index the table already has"
        );
        assert_eq!(all[0].how, "package");
        assert_eq!(all[0].confidence, 60);

        // Reaching the limit is the caller's to notice, by comparing against what it asked for —
        // which is why the limit is a parameter rather than a hidden constant.
        let page = all_edges(s.conn(), r, 2).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page.len() as u32, 2, "the caller sees it reached its limit");
    }

    #[test]
    fn dependents_counts_inbound_edges_and_omits_a_file_nothing_points_at() {
        let (s, r) = fixture();
        put(
            &s,
            r,
            "src/a.rs",
            "a1",
            &[edge("src/a.rs", "src/hub.rs", "rooted", 85)],
        );
        put(
            &s,
            r,
            "src/b.rs",
            "b1",
            &[edge("src/b.rs", "src/hub.rs", "relative", 95)],
        );
        put(&s, r, "src/leaf.rs", "l1", &[]);

        let counts = dependents(s.conn(), r).unwrap();
        assert_eq!(counts.get("src/hub.rs"), Some(&2));
        assert_eq!(
            counts.get("src/leaf.rs"),
            None,
            "absence here is zero inbound edges; whether the file was scanned at all comes from \
             scanned_paths, which is a different question"
        );
        assert!(
            scanned_paths(s.conn(), r)
                .unwrap()
                .contains_key("src/leaf.rs"),
            "and the scan table is what makes that zero a measurement"
        );
    }

    #[test]
    fn scanned_languages_counts_rows_per_language() {
        let (s, r) = fixture();
        put(&s, r, "src/a.rs", "a1", &[]);
        put(&s, r, "src/b.rs", "b1", &[]);
        replace_for_file(
            s.conn(),
            r,
            &Derivation {
                path: "web/app.ts",
                lang: "typescript",
                blob_sha: "t1",
                edges: &[],
                scanner: NOW,
            },
        )
        .unwrap();

        let langs = scanned_languages(s.conn(), r).unwrap();
        assert_eq!(langs.get("rust"), Some(&2));
        assert_eq!(langs.get("typescript"), Some(&1));
        assert_eq!(langs.get("java"), None);
    }
}
