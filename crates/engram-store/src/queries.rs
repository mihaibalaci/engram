//! Canonical queries.
//!
//! The timeline read is here rather than in the RPC layer because its shape is a
//! measured constraint, not a style preference. From `docs/DESIGN-PHASE1.md` §3, on
//! 5k intents / 20k bursts / 200k file changes:
//!
//! | shape | cost |
//! |---|---|
//! | `timeline_intent` with `LIMIT 50` | 4 ms |
//! | `timeline_intent` unbounded | 138 ms, and grows without bound |
//! | rollups applied only to the page (below) | 1 ms |
//! | cursor page at depth 4000 | 1 ms, flat |
//!
//! So: page first, roll up second, and keyset-paginate rather than `OFFSET`. The
//! limit is clamped server-side so no client can ask for the 138 ms shape.

use engram_core::{Attribution, IntentId, IntentSource, IntentStatus, Micros, RepoId, SnapshotId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{Error, Result};

/// Largest page any client may request. Not a preference — see the table above.
pub const MAX_PAGE_LIMIT: u32 = 200;

pub const DEFAULT_PAGE_LIMIT: u32 = 50;

/// Keyset cursor. `(started_at, id)` because timestamps collide: a burst of agent
/// activity can open several intents within the same microsecond, and ULID order
/// breaks the tie deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineCursor {
    pub started_at: Micros,
    pub id: IntentId,
}

#[derive(Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// `Some` when more rows may exist. Pass back verbatim to continue.
    pub next: Option<TimelineCursor>,
}

#[derive(Debug, Clone)]
pub struct IntentSummary {
    pub id: IntentId,
    pub title: String,
    pub source: IntentSource,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub status: IntentStatus,
    pub confidence: u8,
    pub started_at: Micros,
    pub ended_at: Option<Micros>,
    /// What `engram restore --before <intent>` targets. `None` means the daemon had
    /// no trustworthy observation of the pre-state, and the UI must not offer the
    /// operation.
    pub before_snapshot_id: Option<SnapshotId>,
    pub burst_count: u32,
    pub file_count: u32,
}

impl IntentSummary {
    /// Whether `restore --before` can be offered for this intent.
    #[must_use]
    pub const fn is_restorable_before(&self) -> bool {
        self.before_snapshot_id.is_some()
    }
}

/// Clamp a client-supplied limit, rejecting rather than silently truncating.
///
/// Silently clamping would make a client think it had reached the end of history
/// when it had not, which in this product means "your restore point isn't listed".
pub fn clamp_limit(requested: Option<u32>) -> Result<u32> {
    match requested {
        None => Ok(DEFAULT_PAGE_LIMIT),
        Some(0) => Ok(DEFAULT_PAGE_LIMIT),
        Some(n) if n > MAX_PAGE_LIMIT => Err(Error::PageLimitTooLarge {
            requested: n,
            max: MAX_PAGE_LIMIT,
        }),
        Some(n) => Ok(n),
    }
}

/// One page of the intent timeline, newest first.
pub fn intent_timeline(
    conn: &Connection,
    repo: RepoId,
    cursor: Option<TimelineCursor>,
    limit: Option<u32>,
) -> Result<Page<IntentSummary>> {
    let limit = clamp_limit(limit)?;
    // Fetch one extra row to learn whether a further page exists without a count(*).
    let probe = i64::from(limit) + 1;

    let (cursor_at, cursor_id) = match cursor {
        Some(c) => (c.started_at.0, c.id.to_string()),
        // Sentinels ordering after every real row, so the first page needs no
        // separate query.
        None => (i64::MAX, "\u{10FFFF}".to_owned()),
    };

    let sql = "
        WITH page AS (
            SELECT id, title, source, agent, model, status, confidence,
                   started_at, ended_at, before_snapshot_id
              FROM intent
             WHERE repo_id = ?1
               AND (started_at < ?2 OR (started_at = ?2 AND id < ?3))
             ORDER BY started_at DESC, id DESC
             LIMIT ?4
        )
        SELECT p.id, p.title, p.source, p.agent, p.model, p.status, p.confidence,
               p.started_at, p.ended_at, p.before_snapshot_id,
               (SELECT COUNT(*) FROM burst b WHERE b.intent_id = p.id),
               (SELECT COUNT(DISTINCT fc.path)
                  FROM burst b JOIN file_change fc ON fc.burst_id = b.id
                 WHERE b.intent_id = p.id)
          FROM page p
         ORDER BY p.started_at DESC, p.id DESC";

    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map(params![repo, cursor_at, cursor_id, probe], |r| {
        Ok(IntentSummary {
            id: r.get(0)?,
            title: r.get(1)?,
            source: r.get(2)?,
            agent: r.get(3)?,
            model: r.get(4)?,
            status: r.get(5)?,
            confidence: r.get(6)?,
            started_at: r.get(7)?,
            ended_at: r.get(8)?,
            before_snapshot_id: r.get(9)?,
            burst_count: r.get(10)?,
            file_count: r.get(11)?,
        })
    })?;

    let mut items: Vec<IntentSummary> = rows.collect::<rusqlite::Result<_>>()?;
    let has_more = items.len() > limit as usize;
    items.truncate(limit as usize);
    let next = if has_more {
        items.last().map(|i| TimelineCursor {
            started_at: i.started_at,
            id: i.id,
        })
    } else {
        None
    };

    Ok(Page { items, next })
}

/// Snapshot a restore would target for `engram restore --before <intent>`.
pub fn restore_before_target(conn: &Connection, intent: IntentId) -> Result<Option<SnapshotId>> {
    Ok(conn
        .query_row(
            "SELECT before_snapshot_id FROM intent WHERE id = ?1",
            params![intent],
            |r| r.get::<_, Option<SnapshotId>>(0),
        )
        .optional()?
        .flatten())
}

/// The newest snapshot recorded for a repository: the tree derived data is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRef {
    pub id: SnapshotId,
    pub tree_sha: String,
    pub commit_sha: String,
    pub created_at: Micros,
    pub file_count: u32,
}

/// The newest snapshot for a repository, or `None` if it has never captured one.
///
/// One named read instead of the same `SELECT` inline per caller, and the key comes from durable
/// state: the latest `snapshot` row is written by the capture path, so it survives a restart, a
/// watcher that failed to start, and a `Watched` whose in-memory tree is merely the attach
/// boundary. `None` is a real state — a freshly initialised repository before its first capture —
/// and never a defaulted empty answer.
pub fn latest_snapshot(conn: &Connection, repo: RepoId) -> Result<Option<SnapshotRef>> {
    Ok(conn
        .query_row(
            "SELECT id, tree_sha, commit_sha, created_at, file_count
               FROM snapshot
              WHERE repo_id = ?1
              ORDER BY created_at DESC
              LIMIT 1",
            params![repo],
            |r| {
                Ok(SnapshotRef {
                    id: r.get(0)?,
                    tree_sha: r.get(1)?,
                    commit_sha: r.get(2)?,
                    created_at: r.get(3)?,
                    file_count: r.get(4)?,
                })
            },
        )
        .optional()?)
}

/// Paths an intent touched, with the strongest attribution observed for each.
pub fn intent_paths(conn: &Connection, intent: IntentId) -> Result<Vec<(String, Attribution)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT fc.path, b.attribution
           FROM burst b JOIN file_change fc ON fc.burst_id = b.id
          WHERE b.intent_id = ?1
          GROUP BY fc.path
          ORDER BY fc.path",
    )?;
    let rows = stmt.query_map(params![intent], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use engram_core::RepoId;

    #[test]
    fn the_latest_snapshot_is_none_before_the_first_capture_and_the_newest_row_after() {
        // `None` is a real state — a freshly initialised repository — and the views are built on
        // being able to tell it apart from "there is a tree and it happens to be empty".
        let store = Store::open_in_memory().unwrap();
        let repo = RepoId::new();
        let other = RepoId::new();
        for (id, root) in [(repo, "/w"), (other, "/x")] {
            store
                .conn()
                .execute(
                    "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json,
                                      policy_hash, needs_full_scan, created_at, updated_at)
                     VALUES (?1, ?2, '/w/.git', '/w/.git', '{}', 'p', 0, 0, 0)",
                    params![id, root],
                )
                .unwrap();
        }

        assert_eq!(latest_snapshot(store.conn(), repo).unwrap(), None);

        let put = |which: RepoId, tree: &str, at: i64, files: u32| {
            let id = SnapshotId::new();
            store
                .conn()
                .execute(
                    "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, kind,
                                          fidelity, file_count, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'burst', 'full', ?6, ?7)",
                    params![
                        id,
                        which,
                        format!("commit-{tree}"),
                        tree,
                        format!("refs/engram/snapshot/{id}"),
                        files,
                        at
                    ],
                )
                .unwrap();
            id
        };

        put(repo, "tree-old", 100, 7);
        let newest = put(repo, "tree-new", 200, 9);
        // A newer snapshot in a different repository must not be returned.
        put(other, "tree-other", 300, 11);

        let got = latest_snapshot(store.conn(), repo).unwrap().unwrap();
        assert_eq!(got.id, newest);
        assert_eq!(got.tree_sha, "tree-new");
        assert_eq!(got.commit_sha, "commit-tree-new");
        assert_eq!(got.created_at, Micros(200));
        assert_eq!(got.file_count, 9);
    }

    #[test]
    fn limit_is_clamped_loudly_not_silently() {
        assert_eq!(clamp_limit(None).unwrap(), DEFAULT_PAGE_LIMIT);
        assert_eq!(clamp_limit(Some(0)).unwrap(), DEFAULT_PAGE_LIMIT);
        assert_eq!(clamp_limit(Some(10)).unwrap(), 10);
        assert_eq!(clamp_limit(Some(MAX_PAGE_LIMIT)).unwrap(), MAX_PAGE_LIMIT);
        // Silently truncating would make a client believe it reached the end of
        // history, i.e. "my restore point isn't listed".
        assert!(clamp_limit(Some(MAX_PAGE_LIMIT + 1)).is_err());
    }
}
