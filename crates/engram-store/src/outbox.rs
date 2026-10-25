//! The sync outbox: every SQL statement that touches `sync_outbox`.
//!
//! An outbox row is a constant-size reference (`kind`, `subject_id`) written in the same
//! transaction as the event it records. It never holds a payload: the sync thread builds
//! the metadata-only payload at push time from the source row as it is then, so a prompt
//! setting changed after the event still applies, and the outbox is never a second copy
//! of anything sensitive.
//!
//! The write side ([`enqueue`], [`record_gap`]) runs on whatever thread wrote the event,
//! including the burst-settling thread, so both are one constant-size statement on the
//! caller's connection. They never begin or commit: the caller's open transaction
//! (`unchecked_transaction` derefs to the `Connection`) is what makes the event and its
//! reference atomic.
//!
//! The read and ack side runs on the sync thread and the RPC threads only.

use engram_core::{Micros, OutboxKind, RepoId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::Result;

/// One reference to write.
#[derive(Debug, Clone, Copy)]
pub struct Enqueue<'a> {
    pub repo: RepoId,
    pub kind: OutboxKind,
    /// ULID of the local row (`intent.id`, `burst.id`, …).
    pub subject: &'a str,
    pub now: Micros,
}

/// Write (or fold into) the pending reference for one subject.
///
/// `Ok(true)` when a new pending row was inserted; `Ok(false)` when a pending row for the
/// same subject already existed and its `touch` counter was bumped instead. The counter
/// is how a change made while that row's push is in flight survives the ack: the ack is
/// conditional on the `touch` value the sync thread read (see [`ack_delete`]).
///
/// A row in state `dead` does not match the partial unique index, so a new change to a
/// dead-lettered subject gets a fresh pending row.
pub fn enqueue(conn: &Connection, e: &Enqueue<'_>) -> Result<bool> {
    let touch: i64 = conn
        .prepare_cached(
            "INSERT INTO sync_outbox(repo_id, kind, subject_id, enqueued_at) VALUES (?1, ?2, ?3, ?4)
               ON CONFLICT(kind, subject_id) WHERE state = 'pending'
               DO UPDATE SET touch = touch + 1
             RETURNING touch",
        )?
        .query_row(params![e.repo, e.kind, e.subject, e.now], |r| r.get(0))?;
    Ok(touch == 0)
}

/// Count one event that was not enqueued because the outbox is at its cap.
///
/// Constant-size like [`enqueue`]. The next batch for the repository carries the count, so
/// the server can say "at least N events were not synced" instead of silently missing them.
pub fn record_gap(conn: &Connection, repo: RepoId, now: Micros) -> Result<()> {
    conn.prepare_cached(
        "UPDATE sync_repo SET gap_count = gap_count + 1, gap_since = COALESCE(gap_since, ?2)
          WHERE repo_id = ?1",
    )?
    .execute(params![repo, now])?;
    Ok(())
}

/// Pending rows on the whole machine. Dead letters are not counted (nor capped).
pub fn pending_count(conn: &Connection) -> Result<u64> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_outbox WHERE state = 'pending'",
        [],
        |r| r.get(0),
    )?;
    Ok(u64::try_from(n).unwrap_or(0))
}

/// A pending row as the sync thread read it. `(seq, touch)` is what every ack-side change
/// is conditional on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRow {
    pub seq: i64,
    pub touch: i64,
    pub repo: RepoId,
    pub kind: OutboxKind,
    pub subject: String,
}

fn pending_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PendingRow> {
    Ok(PendingRow {
        seq: r.get(0)?,
        touch: r.get(1)?,
        repo: r.get(2)?,
        kind: r.get(3)?,
        subject: r.get(4)?,
    })
}

/// The oldest pending rows of repositories that are opted in and not refused by the
/// server or the committed config, oldest `seq` first.
pub fn pending_batch(conn: &Connection, limit: u32) -> Result<Vec<PendingRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT o.seq, o.touch, o.repo_id, o.kind, o.subject_id
           FROM sync_outbox o
          WHERE o.state = 'pending'
            AND o.repo_id IN (SELECT repo_id FROM sync_repo
                               WHERE enabled = 1 AND server_state = 'ok')
          ORDER BY o.seq
          LIMIT ?1",
    )?;
    let rows = stmt
        .query_map([limit], pending_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The oldest pending row of one repository, whatever its state. Used to probe a
/// repository the server disabled: there is no server-to-client message, so the only
/// way to learn it was re-enabled is to try one event.
pub fn oldest_pending_of(conn: &Connection, repo: RepoId) -> Result<Option<PendingRow>> {
    Ok(conn
        .prepare_cached(
            "SELECT seq, touch, repo_id, kind, subject_id FROM sync_outbox
              WHERE state = 'pending' AND repo_id = ?1 ORDER BY seq LIMIT 1",
        )?
        .query_row([repo], pending_row)
        .optional()?)
}

/// Accepted or duplicate: the row is done, unless a newer change was folded into it while
/// the push was in flight (then `touch` moved, nothing matches, and it goes out again).
pub fn ack_delete(conn: &Connection, seq: i64, touch: i64) -> Result<bool> {
    let n = conn
        .prepare_cached(
            "DELETE FROM sync_outbox WHERE seq = ?1 AND touch = ?2 AND state = 'pending'",
        )?
        .execute(params![seq, touch])?;
    Ok(n == 1)
}

/// Rejected for good. `reason` must already be sanitised (≤ 128 printable ASCII). Same
/// `touch` condition as [`ack_delete`]: a version changed in flight gets another chance.
pub fn ack_dead(
    conn: &Connection,
    seq: i64,
    touch: i64,
    reason: &str,
    now: Micros,
) -> Result<bool> {
    let n = conn
        .prepare_cached(
            "UPDATE sync_outbox
                SET state = 'dead', dead_reason = ?3, dead_at = ?4, attempts = attempts + 1
              WHERE seq = ?1 AND touch = ?2 AND state = 'pending'",
        )?
        .execute(params![seq, touch, reason, now])?;
    Ok(n == 1)
}

/// Delete one repository's rows: pending first, so the caller can subtract exactly the
/// pending count from its in-memory counter, then dead letters. Returns `(pending, dead)`.
pub fn delete_for_repo(conn: &Connection, repo: RepoId) -> Result<(u64, u64)> {
    let pending = conn.execute(
        "DELETE FROM sync_outbox WHERE repo_id = ?1 AND state = 'pending'",
        [repo],
    )?;
    let dead = conn.execute("DELETE FROM sync_outbox WHERE repo_id = ?1", [repo])?;
    Ok((pending as u64, dead as u64))
}

/// Delete one repository's pending rows only (dead letters stay listed).
pub fn delete_pending_for_repo(conn: &Connection, repo: RepoId) -> Result<u64> {
    let n = conn.execute(
        "DELETE FROM sync_outbox WHERE repo_id = ?1 AND state = 'pending'",
        [repo],
    )?;
    Ok(n as u64)
}

/// Delete every row (logout: nothing further may leave the machine).
pub fn delete_all(conn: &Connection) -> Result<u64> {
    Ok(conn.execute("DELETE FROM sync_outbox", [])? as u64)
}

/// A dead-lettered row, for `engram sync dead-letters`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadLetter {
    pub seq: i64,
    pub repo: RepoId,
    pub kind: OutboxKind,
    pub subject: String,
    pub reason: Option<String>,
    pub dead_at: Option<Micros>,
}

/// Dead letters, newest first, at most `limit`.
pub fn dead_letters(conn: &Connection, limit: u32) -> Result<Vec<DeadLetter>> {
    let mut stmt = conn.prepare(
        "SELECT seq, repo_id, kind, subject_id, dead_reason, dead_at FROM sync_outbox
          WHERE state = 'dead' ORDER BY dead_at DESC, seq DESC LIMIT ?1",
    )?;
    let rows = stmt
        .query_map([limit], |r| {
            Ok(DeadLetter {
                seq: r.get(0)?,
                repo: r.get(1)?,
                kind: r.get(2)?,
                subject: r.get(3)?,
                reason: r.get(4)?,
                dead_at: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Delete every dead letter. Touches no event row, worktree or history.
pub fn clear_dead(conn: &Connection) -> Result<u64> {
    Ok(conn.execute("DELETE FROM sync_outbox WHERE state = 'dead'", [])? as u64)
}

/// Counts for `sync status` and `doctor`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub pending: u64,
    pub dead: u64,
    /// Dead letters whose `dead_at` is at or after the `recent_since` argument.
    pub dead_recent: u64,
    pub oldest_pending: Option<Micros>,
}

pub fn counts(conn: &Connection, recent_since: Micros) -> Result<Counts> {
    let (pending, dead, recent, oldest): (i64, i64, i64, Option<Micros>) = conn.query_row(
        "SELECT COALESCE(SUM(state = 'pending'), 0),
                COALESCE(SUM(state = 'dead'), 0),
                COALESCE(SUM(state = 'dead' AND dead_at >= ?1), 0),
                MIN(CASE WHEN state = 'pending' THEN enqueued_at END)
           FROM sync_outbox",
        [recent_since],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(Counts {
        pending: u64::try_from(pending).unwrap_or(0),
        dead: u64::try_from(dead).unwrap_or(0),
        dead_recent: u64::try_from(recent).unwrap_or(0),
        oldest_pending: oldest,
    })
}

/// Pending rows of one repository.
pub fn pending_of(conn: &Connection, repo: RepoId) -> Result<u64> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_outbox WHERE repo_id = ?1 AND state = 'pending'",
        [repo],
        |r| r.get(0),
    )?;
    Ok(u64::try_from(n).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    fn repo(conn: &Connection) -> RepoId {
        let id = RepoId::new();
        conn.execute(
            "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                              created_at, updated_at)
             VALUES (?1, '/w/' || ?1, '/w/.git', '/w/.git', '{}', 'p', 0, 0)",
            [id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sync_repo(repo_id, enabled, display_name, enabled_at, updated_at)
             VALUES (?1, 1, 'w', 0, 0)",
            [id],
        )
        .unwrap();
        id
    }

    fn e(repo: RepoId, kind: OutboxKind, subject: &str) -> Enqueue<'_> {
        Enqueue {
            repo,
            kind,
            subject,
            now: Micros(10),
        }
    }

    fn touch_of(conn: &Connection, subject: &str) -> Vec<(String, i64)> {
        let mut s = conn
            .prepare("SELECT state, touch FROM sync_outbox WHERE subject_id = ?1 ORDER BY seq")
            .unwrap();
        s.query_map([subject], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn a_first_enqueue_inserts_and_a_second_touches_the_same_row() {
        let s = Store::open_in_memory().unwrap();
        let c = s.conn();
        let r = repo(c);
        assert!(enqueue(c, &e(r, OutboxKind::Intent, "I1")).unwrap());
        assert!(!enqueue(c, &e(r, OutboxKind::Intent, "I1")).unwrap());
        assert_eq!(touch_of(c, "I1"), vec![("pending".to_owned(), 1)]);
        // Same subject id under another kind is another row.
        assert!(enqueue(c, &e(r, OutboxKind::Burst, "I1")).unwrap());
        assert_eq!(pending_count(c).unwrap(), 2);
    }

    #[test]
    fn a_dead_row_does_not_block_a_new_pending_row_and_is_not_counted() {
        let s = Store::open_in_memory().unwrap();
        let c = s.conn();
        let r = repo(c);
        enqueue(c, &e(r, OutboxKind::Burst, "B1")).unwrap();
        let row = pending_batch(c, 10).unwrap().remove(0);
        assert!(ack_dead(c, row.seq, row.touch, "bad_path", Micros(20)).unwrap());
        assert_eq!(pending_count(c).unwrap(), 0);
        assert!(enqueue(c, &e(r, OutboxKind::Burst, "B1")).unwrap());
        assert_eq!(
            touch_of(c, "B1"),
            vec![("dead".to_owned(), 0), ("pending".to_owned(), 0)]
        );
        assert_eq!(pending_count(c).unwrap(), 1);
        let counts = counts(c, Micros(15)).unwrap();
        assert_eq!((counts.pending, counts.dead, counts.dead_recent), (1, 1, 1));
        assert_eq!(counts.oldest_pending, Some(Micros(10)));
    }

    #[test]
    fn an_ack_for_a_touched_row_leaves_it_pending() {
        let s = Store::open_in_memory().unwrap();
        let c = s.conn();
        let r = repo(c);
        enqueue(c, &e(r, OutboxKind::Intent, "I1")).unwrap();
        let read = pending_batch(c, 10).unwrap().remove(0);
        // A change lands while the push is in flight.
        enqueue(c, &e(r, OutboxKind::Intent, "I1")).unwrap();
        assert!(!ack_delete(c, read.seq, read.touch).unwrap());
        assert!(!ack_dead(c, read.seq, read.touch, "x", Micros(1)).unwrap());
        assert_eq!(touch_of(c, "I1"), vec![("pending".to_owned(), 1)]);
        let again = pending_batch(c, 10).unwrap().remove(0);
        assert!(ack_delete(c, again.seq, again.touch).unwrap());
        assert_eq!(pending_count(c).unwrap(), 0);
    }

    #[test]
    fn the_batch_skips_repositories_that_are_not_enabled_or_not_ok() {
        let s = Store::open_in_memory().unwrap();
        let c = s.conn();
        let on = repo(c);
        let off = repo(c);
        let refused = repo(c);
        c.execute("UPDATE sync_repo SET enabled = 0 WHERE repo_id = ?1", [off])
            .unwrap();
        c.execute(
            "UPDATE sync_repo SET server_state = 'disabled' WHERE repo_id = ?1",
            [refused],
        )
        .unwrap();
        enqueue(c, &e(off, OutboxKind::Intent, "A")).unwrap();
        enqueue(c, &e(on, OutboxKind::Intent, "B")).unwrap();
        enqueue(c, &e(refused, OutboxKind::Intent, "C")).unwrap();
        enqueue(c, &e(on, OutboxKind::Burst, "D")).unwrap();
        let subjects: Vec<_> = pending_batch(c, 10)
            .unwrap()
            .into_iter()
            .map(|r| r.subject)
            .collect();
        assert_eq!(subjects, ["B", "D"]);
        assert_eq!(oldest_pending_of(c, refused).unwrap().unwrap().subject, "C");
    }

    #[test]
    fn gaps_accumulate_and_keep_their_first_time() {
        let s = Store::open_in_memory().unwrap();
        let c = s.conn();
        let r = repo(c);
        record_gap(c, r, Micros(5)).unwrap();
        record_gap(c, r, Micros(9)).unwrap();
        let (n, since): (i64, Option<i64>) = c
            .query_row(
                "SELECT gap_count, gap_since FROM sync_repo WHERE repo_id = ?1",
                [r],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((n, since), (2, Some(5)));
    }

    #[test]
    fn deleting_a_repository_reports_pending_and_dead_separately() {
        let s = Store::open_in_memory().unwrap();
        let c = s.conn();
        let r = repo(c);
        enqueue(c, &e(r, OutboxKind::Intent, "A")).unwrap();
        enqueue(c, &e(r, OutboxKind::Intent, "B")).unwrap();
        let row = pending_batch(c, 1).unwrap().remove(0);
        ack_dead(c, row.seq, row.touch, "bad_enum", Micros(3)).unwrap();
        assert_eq!(dead_letters(c, 10).unwrap().len(), 1);
        assert_eq!(delete_for_repo(c, r).unwrap(), (1, 1));
        assert_eq!(pending_count(c).unwrap(), 0);
        assert!(dead_letters(c, 10).unwrap().is_empty());
    }
}
