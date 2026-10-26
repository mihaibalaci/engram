//! The blast radius of a pushed restore, computed at push time on the sync thread's
//! read-only connection (design §6.5).
//!
//! Not persisted at apply time on purpose: that would add a co-change and an import query
//! inside the restore's lock-held path, on every restore, in every mode. Here it runs on the
//! scratch reader with no `Engine`, no `Watched` and no writer lock, using the same two store
//! queries and the same merge rule (`engine::merge_import_edges`) as `engram blast-radius`.
//! The inputs are index rows, so a detached repository gets a normal summary.

use engram_core::RepoId;
use engram_wire::{BlastBasis, BlastEntry, BlastRisk};
use rusqlite::Connection;

use crate::engine::{coupled_from, merge_import_edges};

/// At most this many files.
pub const BLAST_LIMIT: u32 = 50;

/// File-level only: symbols are not sent, and narrowing by symbol reads blobs, so the summary
/// can over-warn and never under-warn.
pub(super) fn blast_summary(
    reader: &Connection,
    repo: RepoId,
    paths: &[String],
) -> engram_store::Result<Vec<BlastEntry>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let found = engram_store::cochange::neighbours(
        reader,
        repo,
        paths,
        engram_store::CoChangeOptions {
            limit: BLAST_LIMIT,
            ..Default::default()
        },
    )?;
    let mut out: Vec<engram_rpc::Coupled> = found.couplings.into_iter().map(coupled_from).collect();
    let edges = engram_store::imports::importers_of(reader, repo, paths, 200)?;
    merge_import_edges(edges, &mut out, BLAST_LIMIT);
    Ok(out
        .into_iter()
        .map(|c| BlastEntry {
            basis: match (c.imports.is_empty(), c.support) {
                (true, _) => BlastBasis::CoChange,
                (false, 0) => BlastBasis::Import,
                (false, _) => BlastBasis::Both,
            },
            risk: match c.risk.as_str() {
                "high" => BlastRisk::High,
                "medium" => BlastRisk::Medium,
                _ => BlastRisk::Low,
            },
            path: c.path,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use engram_core::{BurstId, IntentId, Micros};
    use engram_store::Store;
    use rusqlite::params;

    struct Fx {
        _dir: tempfile::TempDir,
        db: std::path::PathBuf,
        repo: RepoId,
    }

    /// `a.rs` and `b.rs` co-change in three bursts; `c.rs` imports `a.rs`; `b.rs` also
    /// imports `a.rs`.
    fn fx() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("engram.db");
        let s = Store::open_writer(&db).unwrap();
        let c = s.conn();
        let repo = RepoId::new();
        c.execute(
            "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                              created_at, updated_at)
             VALUES (?1, '/w', '/w/.git', '/w/.git', '{}', 'p', 0, 0)",
            [repo],
        )
        .unwrap();
        for i in 0..3 {
            let b = BurstId::new();
            let intent = IntentId::new();
            c.execute(
                "INSERT INTO intent(id, repo_id, title, source, started_at, updated_at)
                 VALUES (?1, ?2, 't', 'mcp', ?3, ?3)",
                params![intent, repo, Micros::now().0 - 1_000 + i],
            )
            .unwrap();
            c.execute(
                "INSERT INTO burst(id, repo_id, intent_id, attribution, opened_at, closed_at,
                                   file_change_count)
                 VALUES (?1, ?2, ?3, 'declared', ?4, ?4, 2)",
                params![b, repo, intent, Micros::now().0 - 1_000 + i],
            )
            .unwrap();
            for p in ["a.rs", "b.rs"] {
                c.execute(
                    "INSERT INTO file_change(burst_id, path, repo_id, at, change_kind)
                     VALUES (?1, ?2, ?3, ?4, 'modify')",
                    params![b, p, repo, Micros::now().0 - 1_000 + i],
                )
                .unwrap();
            }
        }
        for (from, conf) in [("c.rs", 90), ("b.rs", 60)] {
            c.execute(
                "INSERT INTO file_import(repo_id, from_path, to_path, lang, how, confidence,
                                         scanned_at)
                 VALUES (?1, ?2, 'a.rs', 'rust', 'module_decl', ?3, 0)",
                params![repo, from, conf],
            )
            .unwrap();
        }
        drop(s);
        Fx {
            _dir: dir,
            db,
            repo,
        }
    }

    #[test]
    fn co_change_import_and_both_on_the_scratch_reader() {
        let f = fx();
        let reader = Store::open_scratch_reader(&f.db).unwrap();
        let rows = blast_summary(reader.conn(), f.repo, &["a.rs".to_owned()]).unwrap();
        let by = |p: &str| rows.iter().find(|r| r.path == p).cloned();
        let c = by("c.rs").expect("the importer is in the radius");
        assert_eq!((c.basis, c.risk), (BlastBasis::Import, BlastRisk::High));
        let b = by("b.rs").expect("the co-changing importer is in the radius");
        assert_eq!(b.basis, BlastBasis::Both);
        assert!(rows.len() <= BLAST_LIMIT as usize);
    }

    #[test]
    fn a_detached_repository_is_summarised_from_its_rows() {
        // Nothing here needs an attached repository: the inputs are index rows.
        let f = fx();
        let reader = Store::open_scratch_reader(&f.db).unwrap();
        assert!(
            !blast_summary(reader.conn(), f.repo, &["a.rs".into()])
                .unwrap()
                .is_empty()
        );
        assert!(
            blast_summary(reader.conn(), f.repo, &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_failing_query_is_an_error_the_caller_turns_into_blast_unavailable() {
        let f = fx();
        let reader = Store::open_scratch_reader(&f.db).unwrap();
        // The temp table the co-change query builds is refused, so the query fails.
        reader
            .conn()
            .execute_batch("PRAGMA query_only = ON;")
            .unwrap();
        assert!(blast_summary(reader.conn(), f.repo, &["a.rs".into()]).is_err());
    }
}
