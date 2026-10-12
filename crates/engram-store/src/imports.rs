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

use engram_core::{Micros, RepoId};
use rusqlite::{Connection, params};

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

/// Replace every edge out of one file, and record that it was scanned.
///
/// One transaction, because a reader seeing a file with its old edges deleted and its new ones
/// not yet written would conclude it imports nothing — and report that as a finding.
pub fn replace_for_file(
    conn: &Connection,
    repo: RepoId,
    path: &str,
    lang: &str,
    blob_sha: &str,
    edges: &[ImportEdge],
) -> Result<()> {
    let now = Micros::now();
    let tx = conn.unchecked_transaction()?;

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
        "INSERT INTO file_import_scan(repo_id, path, lang, blob_sha, edges, scanned_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(repo_id, path) DO UPDATE SET
             lang = excluded.lang,
             blob_sha = excluded.blob_sha,
             edges = excluded.edges,
             scanned_at = excluded.scanned_at",
        params![
            repo,
            path,
            lang,
            blob_sha,
            i64::try_from(edges.len()).unwrap_or(i64::MAX),
            now
        ],
    )?;

    tx.commit()?;
    Ok(())
}

/// Forget a file entirely, in both directions.
///
/// Called when a path leaves the tree. Inbound edges go too: an edge pointing at a file that no
/// longer exists would surface as a dependency on nothing.
pub fn forget_file(conn: &Connection, repo: RepoId, path: &str) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM file_import WHERE repo_id = ?1 AND (from_path = ?2 OR to_path = ?2)",
        params![repo, path],
    )?;
    tx.execute(
        "DELETE FROM file_import_scan WHERE repo_id = ?1 AND path = ?2",
        params![repo, path],
    )?;
    tx.commit()?;
    Ok(())
}

/// The blob a file's edges were derived from, if it has been scanned.
///
/// An unchanged blob needs no rescan, which is what makes the refresh after each burst cheap
/// enough to run unconditionally.
pub fn scanned_blob(conn: &Connection, repo: RepoId, path: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT blob_sha FROM file_import_scan WHERE repo_id = ?1 AND path = ?2",
            params![repo, path],
            |r| r.get(0),
        )
        .ok())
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
        .query_map(params![repo, limit], |r| {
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
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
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

    fn put(s: &Store, r: RepoId, from: &str, blob: &str, edges: &[ImportEdge]) {
        replace_for_file(s.conn(), r, from, "rust", blob, edges).unwrap();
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
            scanned_blob(s.conn(), r, "src/leaf.rs").unwrap().as_deref(),
            Some("b1")
        );
        assert_eq!(scanned_blob(s.conn(), r, "src/never.rs").unwrap(), None);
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
        assert_eq!(scanned_blob(s.conn(), r, "src/gone.rs").unwrap(), None);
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
}
