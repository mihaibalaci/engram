//! Facts an agent has to be told before it touches the filesystem again.
//!
//! # The problem this solves
//!
//! `engram restore` rewrites the working tree. An agent that is mid-session when that
//! happens still believes its edits are on disk: it will read from memory, build on
//! work that no longer exists, or re-apply the very change the human just reverted.
//! Restore then actively fights the agent whose damage it was undoing, which is worse
//! than not having restore at all.
//!
//! # Why a table, and why delivery is at-least-once
//!
//! MCP revision 2026-07-28 has no server-initiated messages, and `engram mcp` is a
//! short-lived stdio child per agent session — there is no channel to push down and no
//! process that reliably outlives the event. The only guaranteed contact is the agent's
//! *next* tool call, so the fact has to be durable and repo-scoped rather than held in
//! the memory of whichever process observed it.
//!
//! Delivery therefore works like a mailbox, not a signal. A notice stays pending until
//! acknowledged, and is attached to every tool result in between. That repetition is
//! deliberate: an agent silently dropping one field of one response must not be left
//! with a stale picture of the filesystem. It is also bounded — after
//! [`MAX_DELIVERIES`] the notice retires itself, because an agent that has ignored the
//! same warning three times will not read it the fourth time and the noise starts
//! crowding out the answer it asked for.

use engram_core::{Micros, NoticeId, NoticeKind, RepoId};
use rusqlite::{Connection, params};

use crate::error::Result;

/// How many tool results may carry the same unacknowledged notice.
///
/// Three is enough to survive an agent that ignores the field on the call that happened
/// to be in flight, without turning every subsequent response into a lecture.
pub const MAX_DELIVERIES: u32 = 3;

/// One thing that happened while the agent was not looking.
#[derive(Debug, Clone)]
pub struct Notice {
    pub id: NoticeId,
    pub kind: NoticeKind,
    pub at: Micros,
    pub subject_id: Option<String>,
    /// Prose written at record time. Stored rather than regenerated so the wording can
    /// never drift away from the facts it described.
    pub message: String,
    pub payload_json: String,
    pub delivery_count: u32,
}

/// Record something an agent needs to know.
///
/// Returns the id so the caller can correlate it in the journal. Recording is
/// unconditional and cheap: deciding *who* should hear about it is the delivery side's
/// job, and a notice nobody collects costs one row.
pub fn record(
    conn: &Connection,
    repo: RepoId,
    kind: NoticeKind,
    subject_id: Option<&str>,
    message: &str,
    payload_json: &str,
) -> Result<NoticeId> {
    let id = NoticeId::new();
    conn.execute(
        "INSERT INTO agent_notice(id, repo_id, at, kind, subject_id, message, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            id,
            repo,
            Micros::now(),
            kind,
            subject_id,
            message,
            payload_json
        ],
    )?;
    Ok(id)
}

/// Notices to attach to the next tool result, oldest first.
///
/// Increments `delivery_count` as a side effect, because a notice that was handed out
/// and not counted would repeat for ever. Notices that have reached [`MAX_DELIVERIES`]
/// are retired here rather than returned: retiring them at read time means a repo whose
/// agent has gone away does not accumulate a backlog that ambushes the next session.
pub fn pending(conn: &Connection, repo: RepoId) -> Result<Vec<Notice>> {
    let tx = conn.unchecked_transaction()?;

    let rows: Vec<Notice> = {
        let mut stmt = tx.prepare(
            "SELECT id, kind, at, subject_id, message, payload_json, delivery_count
               FROM agent_notice
              WHERE repo_id = ?1 AND acknowledged_at IS NULL AND delivery_count < ?2
              ORDER BY at",
        )?;
        stmt.query_map(params![repo, MAX_DELIVERIES], |r| {
            Ok(Notice {
                id: r.get(0)?,
                kind: r.get(1)?,
                at: r.get(2)?,
                subject_id: r.get(3)?,
                message: r.get(4)?,
                payload_json: r.get(5)?,
                delivery_count: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?
    };

    let now = Micros::now();
    for n in &rows {
        tx.execute(
            "UPDATE agent_notice
                SET delivery_count = delivery_count + 1, last_delivered_at = ?2
              WHERE id = ?1",
            params![n.id, now],
        )?;
    }

    // Retire anything that has now had its three chances. Done in the same transaction
    // as the increment so a crash cannot leave a notice both delivered and eligible.
    tx.execute(
        "UPDATE agent_notice SET acknowledged_at = ?2
          WHERE repo_id = ?1 AND acknowledged_at IS NULL AND delivery_count >= ?3",
        params![repo, now, MAX_DELIVERIES],
    )?;

    tx.commit()?;
    Ok(rows)
}

/// Unacknowledged notices, without counting a delivery.
///
/// The read for `engram status` and the web UI. Separate from [`pending`] because
/// glancing at a dashboard must not spend one of an agent's three deliveries — a reporting
/// path that consumes state is a reporting path that changes the answer by asking.
pub fn peek(conn: &Connection, repo: RepoId) -> Result<Vec<Notice>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, at, subject_id, message, payload_json, delivery_count
           FROM agent_notice
          WHERE repo_id = ?1 AND acknowledged_at IS NULL
          ORDER BY at",
    )?;
    let rows = stmt
        .query_map(params![repo], |r| {
            Ok(Notice {
                id: r.get(0)?,
                kind: r.get(1)?,
                at: r.get(2)?,
                subject_id: r.get(3)?,
                message: r.get(4)?,
                payload_json: r.get(5)?,
                delivery_count: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Mark notices as seen. Unknown ids are ignored rather than rejected.
///
/// Tolerant on purpose: an agent replaying an id it saw twice, or acknowledging one that
/// already retired itself, is doing the right thing and should not get an error for it.
pub fn acknowledge(conn: &Connection, ids: &[String]) -> Result<usize> {
    let now = Micros::now();
    let mut n = 0;
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "UPDATE agent_notice SET acknowledged_at = ?2
              WHERE id = ?1 AND acknowledged_at IS NULL",
        )?;
        for id in ids {
            n += stmt.execute(params![id, now])?;
        }
    }
    tx.commit()?;
    Ok(n)
}

/// Unacknowledged notices for a repo, without touching delivery counts.
///
/// For `engram status` and the web UI, which report state and must not consume it.
pub fn outstanding(conn: &Connection, repo: RepoId) -> Result<u32> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM agent_notice WHERE repo_id = ?1 AND acknowledged_at IS NULL",
        params![repo],
        |r| r.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    fn repo(s: &Store) -> RepoId {
        let id = RepoId::new();
        s.conn()
            .execute(
                "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                                  needs_full_scan, created_at, updated_at)
                 VALUES (?1, '/w/a', '/w/a/.git', '/w/a/.git', '{}', 'p', 0, 0, 0)",
                params![id],
            )
            .unwrap();
        id
    }

    fn notice(s: &Store, r: RepoId, msg: &str) -> NoticeId {
        record(s.conn(), r, NoticeKind::Restore, None, msg, "{}").unwrap()
    }

    #[test]
    fn a_notice_repeats_until_acknowledged() {
        let s = Store::open_in_memory().unwrap();
        let r = repo(&s);
        notice(&s, r, "the tree was reverted");

        // Two separate tool calls, both must carry it: an agent that ignored the first
        // response has not learned anything yet.
        assert_eq!(pending(s.conn(), r).unwrap().len(), 1);
        let second = pending(s.conn(), r).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(
            second[0].delivery_count, 1,
            "the count must reflect deliveries already made, not including this one"
        );
    }

    #[test]
    fn acknowledging_stops_the_repetition() {
        let s = Store::open_in_memory().unwrap();
        let r = repo(&s);
        let id = notice(&s, r, "the tree was reverted");

        assert_eq!(pending(s.conn(), r).unwrap().len(), 1);
        assert_eq!(acknowledge(s.conn(), &[id.to_string()]).unwrap(), 1);
        assert!(
            pending(s.conn(), r).unwrap().is_empty(),
            "an acknowledged notice must never be delivered again"
        );
        assert_eq!(outstanding(s.conn(), r).unwrap(), 0);
    }

    #[test]
    fn delivery_is_bounded_so_an_ignoring_agent_is_not_lectured_forever() {
        let s = Store::open_in_memory().unwrap();
        let r = repo(&s);
        notice(&s, r, "the tree was reverted");

        for i in 0..MAX_DELIVERIES {
            assert_eq!(
                pending(s.conn(), r).unwrap().len(),
                1,
                "delivery {i} should still carry it"
            );
        }
        assert!(
            pending(s.conn(), r).unwrap().is_empty(),
            "after MAX_DELIVERIES the notice retires itself"
        );
        assert_eq!(
            outstanding(s.conn(), r).unwrap(),
            0,
            "retiring must clear it from the outstanding count too, or status lies forever"
        );
    }

    #[test]
    fn acknowledging_an_unknown_id_is_not_an_error() {
        // An agent replaying an id, or acking one that already retired, is behaving
        // correctly and must not be punished for it.
        let s = Store::open_in_memory().unwrap();
        assert_eq!(
            acknowledge(s.conn(), &["01JUNKJUNKJUNKJUNKJUNKJUNK".into()]).unwrap(),
            0
        );
    }

    #[test]
    fn notices_are_scoped_to_one_repository() {
        let s = Store::open_in_memory().unwrap();
        let a = repo(&s);
        let b = {
            let id = RepoId::new();
            s.conn()
                .execute(
                    "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json,
                                      policy_hash, needs_full_scan, created_at, updated_at)
                     VALUES (?1, '/w/b', '/w/b/.git', '/w/b/.git', '{}', 'p', 0, 0, 0)",
                    params![id],
                )
                .unwrap();
            id
        };
        notice(&s, a, "a was restored");

        assert!(
            pending(s.conn(), b).unwrap().is_empty(),
            "an agent working in one repo must not be told about another"
        );
        assert_eq!(pending(s.conn(), a).unwrap().len(), 1);
    }

    #[test]
    fn looking_at_a_notice_does_not_spend_a_delivery() {
        // The web UI polls. If peeking counted, opening the dashboard would consume the
        // agent's warnings before the agent ever saw one.
        let s = Store::open_in_memory().unwrap();
        let r = repo(&s);
        notice(&s, r, "the tree was reverted");

        for _ in 0..10 {
            assert_eq!(peek(s.conn(), r).unwrap().len(), 1);
        }
        assert_eq!(
            peek(s.conn(), r).unwrap()[0].delivery_count,
            0,
            "peeking must leave the count alone"
        );
        assert_eq!(pending(s.conn(), r).unwrap().len(), 1);
    }

    #[test]
    fn oldest_first_so_the_agent_reads_events_in_order() {
        let s = Store::open_in_memory().unwrap();
        let r = repo(&s);
        notice(&s, r, "first");
        notice(&s, r, "second");
        let got: Vec<String> = pending(s.conn(), r)
            .unwrap()
            .into_iter()
            .map(|n| n.message)
            .collect();
        assert_eq!(got, vec!["first", "second"]);
    }
}
