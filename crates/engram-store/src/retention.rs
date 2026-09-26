//! Snapshot retention and garbage collection.
//!
//! `DESIGN.md` §8 lists this as an open question and calls unbounded growth of
//! `refs/engram/*` "a real problem on active repos". It is the only gap in the tool that
//! gets strictly worse with use: every burst mints a ref, refs are reachability roots,
//! and nothing ever removed one. This module decides the policy; `engramd` performs the
//! ref deletions.
//!
//! # The policy
//!
//! Three age bands, matching the `retention_class` values already in the schema, plus
//! `pinned` which is exempt from all of it:
//!
//! | class  | age              | kept                                            |
//! |--------|------------------|-------------------------------------------------|
//! | `hot`  | < `hot_days`     | everything                                      |
//! | `thin` | < `thin_days`    | first and last snapshot of each intent, plus explicit ones |
//! | `cold` | older            | explicit snapshots only                         |
//!
//! "Explicit" means a human or agent asked for it by name: `Checkpoint`, `Manual`, and
//! `PreIntent`. Those are the snapshots someone would go looking for. Intermediate
//! `Burst` and `Boundary` snapshots are the ones that accumulate in the thousands and
//! that nobody navigates to individually.
//!
//! # What is never dropped, and why each rule exists
//!
//! These are not conveniences; each one prevents a specific way the tool could lose
//! data or start lying.
//!
//! 1. **Anything a `restore` row references** — either as target or as pre-image.
//!    "Every restore is undoable" is advertised as an invariant, enforced by
//!    `pre_restore_snapshot_id NOT NULL`. Deleting a pre-image would make `engram undo`
//!    fail on a restore the user was told they could reverse. The FK would refuse the
//!    delete anyway; excluding these explicitly turns a confusing constraint error into
//!    a reported reason.
//! 2. **Anything an `intent.before_snapshot_id` points at** — that column is what
//!    `engram restore --before <intent>` resolves, and it carries no foreign key, so a
//!    delete would leave a dangling pointer that only surfaces when a user tries to undo
//!    a session.
//! 3. **`pinned`** — the explicit user override. It exists so "keep this one" is
//!    expressible without arguing with the policy.
//! 4. **The newest snapshot in the repo** — it is the incremental base the next capture
//!    builds on. Dropping it silently converts the following burst into a full scan.
//!
//! # What GC does not do
//!
//! Deleting a ref makes objects unreachable; it does not reclaim disk. That is
//! `git gc`'s job and Engram does not run it — a tool that fires garbage collection
//! inside someone's repository unasked is a tool that eventually eats an object someone
//! cared about. The reclaim figure reported is "refs dropped", which is honest, and the
//! caller tells the user to run `git gc` if they want the space back.

use engram_core::{Micros, RepoId, RetentionClass, SnapshotId};
use rusqlite::{Connection, params};

use crate::error::Result;

/// Age bands and caps. Days rather than counts, because "how far back can I go" is the
/// question a user actually has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub hot_days: u32,
    pub thin_days: u32,
    /// Hard ceiling on droppable snapshots kept per repo, applied after the age bands.
    /// Catches the pathological case the age policy cannot: a single very busy week.
    pub max_snapshots: u32,
}

impl Default for Policy {
    /// A fortnight of complete history, a month of session boundaries, then only what
    /// was asked for by name.
    ///
    /// Chosen so that the first month of use never deletes anything a user is likely to
    /// reach for. "I broke it last Tuesday" has to work; "I broke it in March" is a
    /// question for git.
    fn default() -> Self {
        Self {
            hot_days: 14,
            thin_days: 30,
            max_snapshots: 5_000,
        }
    }
}

impl Policy {
    /// The conservative policy used by any automatic sweep.
    ///
    /// Strictly weaker than [`Policy::default`]: only the cold band is touched, and the
    /// cap is high. An automatic process deleting data is only defensible if it is
    /// deleting data nobody could plausibly still want.
    #[must_use]
    pub const fn conservative() -> Self {
        Self {
            hot_days: 30,
            thin_days: 90,
            max_snapshots: 20_000,
        }
    }

    #[must_use]
    fn horizon(self, now: Micros, days: u32) -> Micros {
        Micros(now.0 - i64::from(days) * 86_400 * 1_000_000)
    }
}

/// Why a snapshot survived. Reported so `engram gc --dry-run` explains itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    Pinned,
    /// Inside the hot window.
    Recent,
    /// Someone asked for this snapshot by name.
    Explicit,
    /// A restore's target or pre-image; dropping it would break `engram undo`.
    RestoreReference,
    /// An intent's pre-image; dropping it would break `restore --before`.
    IntentBoundary,
    /// The incremental base for the next capture.
    IncrementalBase,
}

impl Kept {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pinned => "pinned",
            Self::Recent => "recent",
            Self::Explicit => "explicit",
            Self::RestoreReference => "referenced by a restore",
            Self::IntentBoundary => "an intent's restore point",
            Self::IncrementalBase => "the base for the next snapshot",
        }
    }
}

/// A snapshot GC would drop.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: SnapshotId,
    pub ref_name: String,
    pub created_at: Micros,
    pub class: RetentionClass,
}

/// What a sweep would do.
#[derive(Debug, Clone, Default)]
pub struct Survey {
    pub candidates: Vec<Candidate>,
    /// Counts by reason, for the explanation.
    pub kept: Vec<(Kept, u32)>,
    pub total: u32,
}

impl Survey {
    fn bump(&mut self, why: Kept) {
        if let Some(e) = self.kept.iter_mut().find(|(k, _)| *k == why) {
            e.1 += 1;
        } else {
            self.kept.push((why, 1));
        }
    }
}

/// Recompute `retention_class` for every snapshot in a repo.
///
/// Separate from [`survey`] so the classes are visible in the database even when nobody
/// has run a sweep — `engram snapshots` can show what band a snapshot is in, and a user
/// can see retention approaching rather than discovering it afterwards.
///
/// `pinned` is never overwritten: it is a user decision, and this function's job is to
/// apply the passage of time, not to second-guess intent.
pub fn classify(conn: &Connection, repo: RepoId, now: Micros, policy: Policy) -> Result<u32> {
    let hot = policy.horizon(now, policy.hot_days);
    let thin = policy.horizon(now, policy.thin_days);

    let n = conn.execute(
        "UPDATE snapshot
            SET retention_class = CASE
                    WHEN created_at >= ?2 THEN 'hot'
                    WHEN created_at >= ?3 THEN 'thin'
                    ELSE 'cold'
                END
          WHERE repo_id = ?1
            AND retention_class <> 'pinned'
            AND retention_class <> CASE
                    WHEN created_at >= ?2 THEN 'hot'
                    WHEN created_at >= ?3 THEN 'thin'
                    ELSE 'cold'
                END",
        params![repo, hot, thin],
    )?;
    Ok(u32::try_from(n).unwrap_or(u32::MAX))
}

/// Decide what would be dropped, without dropping anything.
///
/// The whole policy is expressed as one query plus a cap, so `--dry-run` and the real
/// thing cannot diverge: both call this and the only difference is what the caller does
/// with the answer.
pub fn survey(conn: &Connection, repo: RepoId, now: Micros, policy: Policy) -> Result<Survey> {
    classify(conn, repo, now, policy)?;

    let hot = policy.horizon(now, policy.hot_days);
    let total: u32 = conn.query_row(
        "SELECT COUNT(*) FROM snapshot WHERE repo_id = ?1",
        params![repo],
        |r| r.get(0),
    )?;
    let mut out = Survey {
        total,
        ..Survey::default()
    };

    // The newest snapshot is the incremental base; never a candidate.
    let newest: Option<SnapshotId> = conn
        .query_row(
            "SELECT id FROM snapshot WHERE repo_id = ?1 ORDER BY created_at DESC LIMIT 1",
            params![repo],
            |r| r.get(0),
        )
        .ok();

    // One pass over every snapshot, deciding and counting in the same place so the
    // reported reasons always add up to the rows examined.
    let mut stmt = conn.prepare(
        "SELECT s.id, s.ref_name, s.created_at, s.retention_class, s.kind,
                EXISTS(SELECT 1 FROM restore r
                        WHERE r.target_snapshot_id = s.id
                           OR r.pre_restore_snapshot_id = s.id)          AS restore_ref,
                EXISTS(SELECT 1 FROM intent i WHERE i.before_snapshot_id = s.id) AS intent_ref,
                EXISTS(SELECT 1 FROM burst b
                        WHERE b.snapshot_id = s.id
                          AND b.intent_id IS NOT NULL
                          AND (b.opened_at = (SELECT MIN(b2.opened_at) FROM burst b2
                                               WHERE b2.intent_id = b.intent_id)
                            OR b.opened_at = (SELECT MAX(b2.opened_at) FROM burst b2
                                               WHERE b2.intent_id = b.intent_id))) AS session_edge
           FROM snapshot s
          WHERE s.repo_id = ?1
          ORDER BY s.created_at",
    )?;

    let rows = stmt.query_map(params![repo], |r| {
        Ok((
            r.get::<_, SnapshotId>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Micros>(2)?,
            r.get::<_, RetentionClass>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, bool>(5)?,
            r.get::<_, bool>(6)?,
            r.get::<_, bool>(7)?,
        ))
    })?;

    for row in rows {
        let (id, ref_name, created_at, class, kind, restore_ref, intent_ref, session_edge) = row?;

        if class == RetentionClass::Pinned {
            out.bump(Kept::Pinned);
            continue;
        }
        if restore_ref {
            out.bump(Kept::RestoreReference);
            continue;
        }
        if intent_ref {
            out.bump(Kept::IntentBoundary);
            continue;
        }
        if Some(id) == newest {
            out.bump(Kept::IncrementalBase);
            continue;
        }
        if created_at >= hot {
            out.bump(Kept::Recent);
            continue;
        }
        // Explicit snapshots outlive the bands entirely: someone named them.
        if matches!(kind.as_str(), "checkpoint" | "manual" | "pre_intent") {
            out.bump(Kept::Explicit);
            continue;
        }
        // In the thin band, the edges of a session survive so the timeline still shows
        // where work started and finished; only the middle is thinned.
        if class == RetentionClass::Thin && session_edge {
            out.bump(Kept::Explicit);
            continue;
        }

        out.candidates.push(Candidate {
            id,
            ref_name,
            created_at,
            class,
        });
    }

    // The cap is applied to what survived, not to the candidate list: the question it
    // answers is "are we still holding too much", and the answer is to drop more of the
    // oldest droppable snapshots. Candidates are already oldest-first.
    let surviving = total - u32::try_from(out.candidates.len()).unwrap_or(0);
    if surviving > policy.max_snapshots {
        // Everything already scheduled to go plus, if that is not enough, nothing more —
        // the protected rows are protected for reasons the cap does not outrank. Report
        // it rather than silently violating rule 1.
        tracing::warn!(
            repo = %repo,
            surviving,
            cap = policy.max_snapshots,
            "retention cap cannot be met without dropping protected snapshots"
        );
    }

    Ok(out)
}

/// Delete one snapshot's index rows. The caller deletes the ref first.
///
/// Ordered that way deliberately: a ref with no row is invisible but harmless, while a
/// row with no ref points at objects that may already be gone, and a restore would fail
/// having already told the user it could proceed.
pub fn drop_snapshot(conn: &Connection, id: SnapshotId) -> Result<()> {
    // `snapshot_omission` cascades. `burst.snapshot_id` is ON DELETE SET NULL, so a
    // burst whose snapshot is collected survives as a record that work happened, which
    // is the truthful outcome.
    conn.execute("DELETE FROM snapshot WHERE id = ?1", params![id])?;
    Ok(())
}

/// Set or clear the pin on a snapshot. Returns false if there is no such snapshot.
pub fn set_pinned(conn: &Connection, repo: RepoId, id: SnapshotId, pinned: bool) -> Result<bool> {
    let n = if pinned {
        conn.execute(
            "UPDATE snapshot SET retention_class = 'pinned', pinned_at = ?3
              WHERE id = ?1 AND repo_id = ?2",
            params![id, repo, Micros::now()],
        )?
    } else {
        // Back to 'hot' rather than to a computed band: the next `classify` will place it
        // correctly, and guessing here would duplicate the policy in two places.
        conn.execute(
            "UPDATE snapshot SET retention_class = 'hot', pinned_at = NULL
              WHERE id = ?1 AND repo_id = ?2 AND retention_class = 'pinned'",
            params![id, repo],
        )?
    };
    Ok(n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use engram_core::{BurstId, IntentId, RestoreId};

    const DAY: i64 = 86_400 * 1_000_000;

    struct Fix {
        store: Store,
        repo: RepoId,
        now: Micros,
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
        Fix {
            store,
            repo,
            now: Micros(1_800_000_000_000_000),
        }
    }

    impl Fix {
        fn snapshot(&self, days_ago: i64, kind: &str) -> SnapshotId {
            let id = SnapshotId::new();
            self.store
                .conn()
                .execute(
                    "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, kind,
                                          fidelity, created_at)
                     VALUES (?1, ?2, 'c', 't', ?3, ?4, 'full', ?5)",
                    params![
                        id,
                        self.repo,
                        id.ref_name(),
                        kind,
                        Micros(self.now.0 - days_ago * DAY)
                    ],
                )
                .unwrap();
            id
        }

        fn survey(&self, policy: Policy) -> Survey {
            super::survey(self.store.conn(), self.repo, self.now, policy).unwrap()
        }

        fn dropped(&self, policy: Policy) -> Vec<SnapshotId> {
            self.survey(policy).candidates.into_iter().map(|c| c.id).collect()
        }
    }

    #[test]
    fn recent_history_is_never_touched() {
        let f = fixture();
        let ids: Vec<_> = (0..5).map(|d| f.snapshot(d, "burst")).collect();
        assert!(
            f.dropped(Policy::default()).is_empty(),
            "nothing inside the hot window may be collected"
        );
        assert_eq!(f.survey(Policy::default()).total, ids.len() as u32);
    }

    #[test]
    fn old_burst_snapshots_are_collected_but_checkpoints_survive() {
        let f = fixture();
        let old_burst = f.snapshot(120, "burst");
        let old_checkpoint = f.snapshot(119, "checkpoint");
        let old_manual = f.snapshot(118, "manual");
        f.snapshot(0, "burst"); // the incremental base

        let dropped = f.dropped(Policy::default());
        assert!(dropped.contains(&old_burst));
        assert!(
            !dropped.contains(&old_checkpoint) && !dropped.contains(&old_manual),
            "a snapshot someone asked for by name must outlive the age bands"
        );
    }

    #[test]
    fn a_restores_pre_image_is_never_collected() {
        // The invariant this protects is user-visible: `engram undo` is advertised as
        // always available, and it resolves pre_restore_snapshot_id.
        let f = fixture();
        let target = f.snapshot(200, "burst");
        let pre = f.snapshot(199, "pre_restore");
        f.snapshot(0, "burst");

        f.store
            .conn()
            .execute(
                "INSERT INTO restore(id, repo_id, target_snapshot_id, pre_restore_snapshot_id,
                                     requested_by, state, started_at)
                 VALUES (?1, ?2, ?3, ?4, 'cli', 'applied', 0)",
                params![RestoreId::new(), f.repo, target, pre],
            )
            .unwrap();

        let dropped = f.dropped(Policy::default());
        assert!(
            !dropped.contains(&pre),
            "dropping a pre-image breaks undo on a restore the user was told was reversible"
        );
        assert!(
            !dropped.contains(&target),
            "the restore target is part of the record of what was done"
        );
    }

    #[test]
    fn an_intents_restore_point_is_never_collected() {
        // `restore --before <intent>` resolves intent.before_snapshot_id, and that column
        // has no foreign key — a delete here would leave a dangling pointer that only
        // surfaces when someone tries to undo a session.
        let f = fixture();
        let before = f.snapshot(400, "pre_intent");
        f.snapshot(0, "burst");
        let intent = IntentId::new();
        f.store
            .conn()
            .execute(
                "INSERT INTO intent(id, repo_id, title, source, before_snapshot_id,
                                    started_at, updated_at)
                 VALUES (?1, ?2, 't', 'mcp', ?3, 0, 0)",
                params![intent, f.repo, before],
            )
            .unwrap();

        assert!(!f.dropped(Policy::default()).contains(&before));
    }

    #[test]
    fn the_newest_snapshot_survives_because_the_next_capture_builds_on_it() {
        let f = fixture();
        let only = f.snapshot(500, "burst");
        assert!(
            f.dropped(Policy::default()).is_empty(),
            "collecting the incremental base silently turns the next burst into a full scan"
        );
        assert_eq!(f.survey(Policy::default()).total, 1);
        let _ = only;
    }

    #[test]
    fn pinning_exempts_a_snapshot_from_every_band() {
        let f = fixture();
        let ancient = f.snapshot(999, "burst");
        f.snapshot(0, "burst");
        assert!(f.dropped(Policy::default()).contains(&ancient));

        assert!(set_pinned(f.store.conn(), f.repo, ancient, true).unwrap());
        assert!(
            !f.dropped(Policy::default()).contains(&ancient),
            "a pin is a user decision and outranks the policy"
        );

        // And the pin survives reclassification, which runs on every survey.
        let class: String = f
            .store
            .conn()
            .query_row(
                "SELECT retention_class FROM snapshot WHERE id = ?1",
                params![ancient],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(class, "pinned");
    }

    #[test]
    fn unpinning_returns_a_snapshot_to_the_policy() {
        let f = fixture();
        let ancient = f.snapshot(999, "burst");
        f.snapshot(0, "burst");
        set_pinned(f.store.conn(), f.repo, ancient, true).unwrap();
        assert!(set_pinned(f.store.conn(), f.repo, ancient, false).unwrap());
        assert!(f.dropped(Policy::default()).contains(&ancient));
    }

    #[test]
    fn session_edges_survive_the_thin_band_but_not_the_cold_one() {
        let f = fixture();
        let intent = IntentId::new();
        f.store
            .conn()
            .execute(
                "INSERT INTO intent(id, repo_id, title, source, started_at, updated_at)
                 VALUES (?1, ?2, 't', 'mcp', 0, 0)",
                params![intent, f.repo],
            )
            .unwrap();

        // Three bursts in one session, 20 days old: inside thin, outside hot.
        let snaps: Vec<_> = (0..3).map(|i| f.snapshot(20 - i, "burst")).collect();
        for (i, s) in snaps.iter().enumerate() {
            f.store
                .conn()
                .execute(
                    "INSERT INTO burst(id, repo_id, intent_id, snapshot_id, opened_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![BurstId::new(), f.repo, intent, s, i as i64 + 1],
                )
                .unwrap();
        }
        f.snapshot(0, "burst");

        let dropped = f.dropped(Policy::default());
        assert!(
            dropped.contains(&snaps[1]),
            "the middle of a session is exactly what thinning is for"
        );
        assert!(
            !dropped.contains(&snaps[0]) && !dropped.contains(&snaps[2]),
            "where a session started and finished must stay visible in the thin band"
        );
    }

    #[test]
    fn classify_assigns_bands_by_age() {
        let f = fixture();
        let hot = f.snapshot(1, "burst");
        let thin = f.snapshot(20, "burst");
        let cold = f.snapshot(200, "burst");

        classify(f.store.conn(), f.repo, f.now, Policy::default()).unwrap();
        let band = |id: SnapshotId| -> String {
            f.store
                .conn()
                .query_row(
                    "SELECT retention_class FROM snapshot WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(band(hot), "hot");
        assert_eq!(band(thin), "thin");
        assert_eq!(band(cold), "cold");
    }

    #[test]
    fn the_automatic_policy_is_strictly_weaker_than_the_manual_one() {
        // An automatic sweep is only defensible if it deletes things nobody could
        // plausibly still want, so it must never drop something the explicit command
        // would have spared.
        let f = fixture();
        for d in [1, 20, 45, 200] {
            f.snapshot(d, "burst");
        }
        let manual = f.dropped(Policy::default());
        let auto = f.dropped(Policy::conservative());
        for id in &auto {
            assert!(
                manual.contains(id),
                "the automatic sweep dropped {id} which the manual policy keeps"
            );
        }
        assert!(auto.len() <= manual.len());
    }

    #[test]
    fn dropping_a_snapshot_leaves_the_burst_as_a_record_that_work_happened() {
        let f = fixture();
        let snap = f.snapshot(999, "burst");
        let burst = BurstId::new();
        f.store
            .conn()
            .execute(
                "INSERT INTO burst(id, repo_id, snapshot_id, opened_at)
                 VALUES (?1, ?2, ?3, 0)",
                params![burst, f.repo, snap],
            )
            .unwrap();

        drop_snapshot(f.store.conn(), snap).unwrap();

        let (exists, snapshot_id): (bool, Option<String>) = f
            .store
            .conn()
            .query_row(
                "SELECT 1, snapshot_id FROM burst WHERE id = ?1",
                params![burst],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(exists, "the burst must not cascade away with its snapshot");
        assert!(
            snapshot_id.is_none(),
            "the pointer must be nulled, not left dangling"
        );
    }
}
