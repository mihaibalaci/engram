//! Supervised runs (`engram run`): the `run` table and the pure rules built on it.
//!
//! A run is one `intent` row (source `manual`, adapter `run`) plus one `run` row. This
//! module writes both together, so no caller can leave a run without its intent or the
//! reverse. Nothing here begins a transaction: the daemon wraps these calls in its own,
//! together with the sync outbox reference, so the event and its reference commit as one.
//!
//! Two windows exist per run and they are different on purpose:
//!
//! - the **overlap window** `[window_start, window_end]` contains both boundary scans. It
//!   decides which other runs may have caused a change in the run's diff
//!   ([`overlapping`]);
//! - the **link window** `[started_at, ended_at]` is the child's lifetime. It decides
//!   which adapter prompts belong to the run ([`runs_containing`]), because the scans
//!   are not part of a conversation.
//!
//! A run whose supervisor stops sending heartbeats is stale. [`reconcile_stale`] turns it
//! into `abandoned`, ending it at the last heartbeat and pointing it at the nearest
//! snapshot taken before that. Readers compute the same staleness through
//! [`RunRow::effective_end`] without writing anything.
use engram_core::{IntentId, Micros, RepoId, RunState, SnapshotId};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::error::Result;

/// A heartbeat older than this makes a `running` run stale (four missed 30 s beats).
pub const DEFAULT_STALE: Micros = Micros(120_000_000);

/// Most overlapping or containing runs one query returns. A repository has at most 32
/// open runs; closed runs overlapping one window are a handful. The bound exists so a
/// pathological database cannot make a read unbounded.
pub const QUERY_LIMIT: i64 = 1000;

const COLUMNS: &str = "intent_id, repo_id, started_at, ended_at, window_start, window_end, \
     last_seen_at, state, exit_code, exit_signal, argv0, argc, cwd_rel, end_snapshot_id, \
     end_exact, changed_paths, agent_family";

/// One `run` row. `args_json` is not part of it: arguments are read only through
/// [`args_json`], so no code path that lists or serialises runs can carry them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub id: IntentId,
    pub repo: RepoId,
    pub started_at: Micros,
    pub ended_at: Option<Micros>,
    pub window_start: Micros,
    pub window_end: Option<Micros>,
    pub last_seen_at: Micros,
    pub state: RunState,
    pub exit_code: Option<i64>,
    pub exit_signal: Option<i64>,
    pub argv0: String,
    pub argc: i64,
    pub cwd_rel: Option<String>,
    pub end_snapshot: Option<SnapshotId>,
    /// False when the end snapshot is only the nearest earlier one (an abandoned run).
    pub end_exact: bool,
    pub changed_paths: Option<i64>,
    pub agent_family: Option<String>,
}

fn row(r: &Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        id: r.get(0)?,
        repo: r.get(1)?,
        started_at: r.get(2)?,
        ended_at: r.get(3)?,
        window_start: r.get(4)?,
        window_end: r.get(5)?,
        last_seen_at: r.get(6)?,
        state: r.get(7)?,
        exit_code: r.get(8)?,
        exit_signal: r.get(9)?,
        argv0: r.get(10)?,
        argc: r.get(11)?,
        cwd_rel: r.get(12)?,
        end_snapshot: r.get(13)?,
        end_exact: r.get::<_, i64>(14)? != 0,
        changed_paths: r.get(15)?,
        agent_family: r.get(16)?,
    })
}

impl RunRow {
    /// True while the supervisor is believed alive: state `running` and a heartbeat no
    /// older than `stale`.
    #[must_use]
    pub fn is_fresh(&self, now: Micros, stale: Micros) -> bool {
        self.state == RunState::Running && now.0.saturating_sub(self.last_seen_at.0) <= stale.0
    }

    /// End of the overlap window as every reader must see it: `window_end` when set,
    /// `None` (open-ended) for a run whose heartbeat is fresh, else the last heartbeat.
    #[must_use]
    pub fn effective_end(&self, now: Micros, stale: Micros) -> Option<Micros> {
        if let Some(e) = self.window_end {
            return Some(e);
        }
        if self.is_fresh(now, stale) {
            None
        } else {
            Some(self.last_seen_at)
        }
    }

    /// End of the link window: the child's exit time, open-ended while the run is fresh,
    /// the last heartbeat for a stale one.
    #[must_use]
    pub fn link_end(&self, now: Micros, stale: Micros) -> Option<Micros> {
        if let Some(e) = self.ended_at {
            return Some(e);
        }
        if self.is_fresh(now, stale) {
            None
        } else {
            Some(self.last_seen_at)
        }
    }
}

// ---- clamps ---------------------------------------------------------------------------
// Every stamp comes from a separate `Micros::now()` read, so a backward clock step could
// otherwise break the table's CHECKs and fail an insert or a close. Clamp, never fail.

/// `started_at` must not precede `window_start`.
#[must_use]
pub fn clamp_started(now: Micros, window_start: Micros) -> Micros {
    now.max(window_start)
}

/// `window_end` must not precede `window_start`.
#[must_use]
pub fn clamp_window_end(now: Micros, window_start: Micros) -> Micros {
    now.max(window_start)
}

/// The supervisor-reported exit time, forced into `[started_at, now]`; when the clock is
/// behind `started_at` the result is `started_at`.
#[must_use]
pub fn clamp_exited(exited_at: Micros, started_at: Micros, now: Micros) -> Micros {
    exited_at.min(now).max(started_at)
}

/// A heartbeat never moves backwards.
#[must_use]
pub fn bump_last_seen(previous: Micros, now: Micros) -> Micros {
    previous.max(now)
}

// ---- writes ---------------------------------------------------------------------------

/// Everything `run_begin` knows when it writes the `intent` and `run` rows.
#[derive(Debug, Clone)]
pub struct NewRun<'a> {
    pub id: IntentId,
    pub repo: RepoId,
    /// Already redacted and truncated by the caller.
    pub title: &'a str,
    pub agent: &'a str,
    pub pid: Option<u32>,
    pub before_snapshot: SnapshotId,
    /// Read from the clock before the start scan began.
    pub window_start: Micros,
    pub now: Micros,
    pub argv0: &'a str,
    pub argc: i64,
    pub cwd_rel: Option<&'a str>,
    pub agent_family: Option<&'a str>,
    /// Redacted argument array as JSON, only when the user passed `--record-args`.
    pub args_json: Option<&'a str>,
}

/// Insert the `intent` row (source `manual`, adapter `run`, confidence 50, no body) and
/// the `run` row. Returns the stamped `started_at`.
pub fn insert(conn: &Connection, n: &NewRun<'_>) -> Result<Micros> {
    let started = clamp_started(n.now, n.window_start);
    conn.execute(
        "INSERT INTO intent(id, repo_id, title, body, source, adapter, source_ref, agent,
                            actor_pid, status, confidence, before_snapshot_id,
                            started_at, updated_at)
         VALUES (?1, ?2, ?3, NULL, 'manual', 'run', ?1, ?4, ?5, 'open', 50, ?6, ?7, ?7)",
        params![
            n.id,
            n.repo,
            n.title,
            n.agent,
            n.pid,
            n.before_snapshot,
            started
        ],
    )?;
    conn.execute(
        "INSERT INTO run(intent_id, repo_id, started_at, window_start, last_seen_at, state,
                         argv0, argc, cwd_rel, agent_family, args_json)
         VALUES (?1, ?2, ?3, ?4, ?3, 'running', ?5, ?6, ?7, ?8, ?9)",
        params![
            n.id,
            n.repo,
            started,
            n.window_start,
            n.argv0,
            n.argc,
            n.cwd_rel,
            n.agent_family,
            n.args_json
        ],
    )?;
    Ok(started)
}

/// The run row for an id, or `None`.
pub fn get(conn: &Connection, id: IntentId) -> Result<Option<RunRow>> {
    Ok(conn
        .prepare_cached(&format!("SELECT {COLUMNS} FROM run WHERE intent_id = ?1"))?
        .query_row(params![id], row)
        .optional()?)
}

/// The recorded arguments as the JSON array they were stored in, or `None` when the user
/// did not pass `--record-args`. The daemon decodes it; this crate keeps no JSON parser.
pub fn args_json(conn: &Connection, id: IntentId) -> Result<Option<String>> {
    let json: Option<Option<String>> = conn
        .query_row(
            "SELECT args_json FROM run WHERE intent_id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(json.flatten())
}

/// Record a heartbeat. Only a `running` run is touched; `Ok(false)` means the run is
/// unknown or no longer running.
pub fn heartbeat(conn: &Connection, id: IntentId, now: Micros) -> Result<bool> {
    let n = conn
        .prepare_cached(
            "UPDATE run SET last_seen_at = MAX(last_seen_at, ?2)
              WHERE intent_id = ?1 AND state = 'running'",
        )?
        .execute(params![id, now])?;
    Ok(n == 1)
}

/// How a run ended, as `run_end` reports it.
#[derive(Debug, Clone, Copy)]
pub struct Close {
    pub id: IntentId,
    /// `Exited`, `Signaled` or `NotStarted`.
    pub state: RunState,
    pub exit_code: Option<i64>,
    pub exit_signal: Option<i64>,
    /// Supervisor-reported exit time; clamped here.
    pub exited_at: Micros,
    /// Read after the end scan returned; clamped here.
    pub window_end: Micros,
    pub end_snapshot: Option<SnapshotId>,
    pub now: Micros,
}

/// Close a run and its intent. Applies to `running` and `abandoned` runs (a late, real
/// end beats a guessed one). `Ok(false)` when the run is in a terminal state already.
pub fn close(conn: &Connection, c: &Close) -> Result<bool> {
    let Some(r) = get(conn, c.id)? else {
        return Ok(false);
    };
    if !matches!(r.state, RunState::Running | RunState::Abandoned) {
        return Ok(false);
    }
    let ended = clamp_exited(c.exited_at, r.started_at, c.now);
    let window_end = clamp_window_end(c.window_end, r.window_start).max(ended);
    let last_seen = bump_last_seen(r.last_seen_at, c.now);
    let outcome = match c.state {
        RunState::Exited if c.exit_code == Some(0) => "success",
        RunState::Exited | RunState::NotStarted => "failure",
        _ => "unknown",
    };
    let n = conn.execute(
        "UPDATE run SET state = ?2, exit_code = ?3, exit_signal = ?4, ended_at = ?5,
                        window_end = ?6, end_snapshot_id = ?7, end_exact = 1,
                        last_seen_at = ?8
          WHERE intent_id = ?1 AND state IN ('running','abandoned')",
        params![
            c.id,
            c.state,
            c.exit_code,
            c.exit_signal,
            ended,
            window_end,
            c.end_snapshot,
            last_seen
        ],
    )?;
    if n != 1 {
        return Ok(false);
    }
    conn.execute(
        "UPDATE intent SET status = 'closed', outcome = ?2, ended_at = ?3, updated_at = ?4
          WHERE id = ?1",
        params![c.id, outcome, ended, c.now],
    )?;
    Ok(true)
}

/// Store the number of paths that differ between a run's start and end snapshot.
pub fn set_changed_paths(conn: &Connection, id: IntentId, n: i64) -> Result<()> {
    conn.execute(
        "UPDATE run SET changed_paths = ?2 WHERE intent_id = ?1",
        params![id, n],
    )?;
    Ok(())
}

/// A run that [`reconcile_stale`] turned into `abandoned`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reconciled {
    pub id: IntentId,
    pub repo: RepoId,
}

/// Turn every stale `running` run (optionally of one repository) into `abandoned`.
///
/// The run ends at its last heartbeat. Its end snapshot is the repository's newest
/// snapshot taken at or before that moment, flagged `end_exact = 0`; the intent becomes
/// `abandoned` with outcome `unknown`. Ids in `skip` are left alone (a `run_end` for them
/// is in progress and the heartbeat thread has already stopped). Idempotent: the update is
/// guarded by the same staleness test, so a run that was just revived or closed is not
/// touched. The caller writes the outbox reference for each returned run.
pub fn reconcile_stale(
    conn: &Connection,
    repo: Option<RepoId>,
    now: Micros,
    stale: Micros,
    skip: &[IntentId],
) -> Result<Vec<Reconciled>> {
    let cutoff = Micros(now.0.saturating_sub(stale.0));
    let candidates: Vec<(IntentId, RepoId, Micros)> = conn
        .prepare_cached(
            "SELECT intent_id, repo_id, last_seen_at FROM run
              WHERE state = 'running' AND last_seen_at < ?1 AND (?2 IS NULL OR repo_id = ?2)
              LIMIT ?3",
        )?
        .query_map(params![cutoff, repo, QUERY_LIMIT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut done = Vec::new();
    for (id, repo_id, last_seen) in candidates {
        if skip.contains(&id) {
            continue;
        }
        let end_snapshot: Option<SnapshotId> = conn
            .prepare_cached(
                "SELECT id FROM snapshot WHERE repo_id = ?1 AND created_at <= ?2
                  ORDER BY created_at DESC, id DESC LIMIT 1",
            )?
            .query_row(params![repo_id, last_seen], |r| r.get(0))
            .optional()?;
        let n = conn.execute(
            "UPDATE run SET state = 'abandoned', ended_at = ?2, window_end = MAX(?2, window_start),
                            end_snapshot_id = ?3, end_exact = 0
              WHERE intent_id = ?1 AND state = 'running' AND last_seen_at < ?4",
            params![id, last_seen, end_snapshot, cutoff],
        )?;
        if n != 1 {
            continue;
        }
        conn.execute(
            "UPDATE intent SET status = 'abandoned', outcome = 'unknown', ended_at = ?2,
                               updated_at = ?3
              WHERE id = ?1",
            params![id, last_seen, now],
        )?;
        done.push(Reconciled { id, repo: repo_id });
    }
    Ok(done)
}

// ---- reads ----------------------------------------------------------------------------

/// Runs of `repo` whose overlap window intersects `[start, end]` (`end = None` is open).
///
/// Non-strict at both ends: two windows that share a single microsecond overlap, which is
/// the safe direction (more things contested, never fewer). A `not_started` run took no
/// part in anything and is skipped. `exclude` leaves one run out (the run being asked
/// about). The window used is `[window_start, effective_end]`, not the child's lifetime:
/// a run whose child lived 10:00:10 to 10:00:11 but whose scans ran 10:00:05 to 10:00:20 is
/// returned for a query at 10:00:19.
pub fn overlapping(
    conn: &Connection,
    repo: RepoId,
    start: Micros,
    end: Option<Micros>,
    exclude: Option<IntentId>,
    now: Micros,
    stale: Micros,
) -> Result<Vec<RunRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM run
          WHERE repo_id = ?1 AND state != 'not_started'
            AND (?3 IS NULL OR window_start <= ?3)
            AND (window_end IS NULL OR window_end >= ?2)
            AND (?4 IS NULL OR intent_id != ?4)
          ORDER BY window_start, intent_id
          LIMIT ?5"
    ))?;
    let rows = stmt
        .query_map(params![repo, start, end, exclude, QUERY_LIMIT], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|r| r.effective_end(now, stale).is_none_or(|e| e >= start))
        .collect())
}

/// Runs of `repo` whose agent family is `family` and whose child lifetime contains `at`
/// (inclusive at both ends). Used to link an adapter prompt to a run.
pub fn runs_containing(
    conn: &Connection,
    repo: RepoId,
    at: Micros,
    family: &str,
    now: Micros,
    stale: Micros,
) -> Result<Vec<IntentId>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM run
          WHERE repo_id = ?1 AND agent_family = ?2 AND state != 'not_started'
            AND window_start <= ?3 AND started_at <= ?3
            AND (ended_at IS NULL OR ended_at >= ?3)
          ORDER BY started_at, intent_id
          LIMIT ?4"
    ))?;
    let rows = stmt
        .query_map(params![repo, family, at, QUERY_LIMIT], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|r| r.link_end(now, stale).is_none_or(|e| e >= at))
        .map(|r| r.id)
        .collect())
}

/// Runs of `repo` that are `running` with a fresh heartbeat. A repository may have at most
/// 32 of them.
pub fn open_count(conn: &Connection, repo: RepoId, now: Micros, stale: Micros) -> Result<usize> {
    let cutoff = Micros(now.0.saturating_sub(stale.0));
    let n: i64 = conn
        .prepare_cached(
            "SELECT COUNT(*) FROM run
              WHERE repo_id = ?1 AND state = 'running' AND last_seen_at >= ?2",
        )?
        .query_row(params![repo, cutoff], |r| r.get(0))?;
    Ok(usize::try_from(n).unwrap_or(0))
}

/// Number of `burst`-kind snapshots of `repo` created in `[from, to]`, for `show`.
pub fn burst_snapshots_between(
    conn: &Connection,
    repo: RepoId,
    from: Micros,
    to: Micros,
) -> Result<i64> {
    Ok(conn
        .prepare_cached(
            "SELECT COUNT(*) FROM snapshot
              WHERE repo_id = ?1 AND kind = 'burst' AND created_at BETWEEN ?2 AND ?3",
        )?
        .query_row(params![repo, from, to], |r| r.get(0))?)
}

// ---- the prompt link ---------------------------------------------------------------------

/// How one adapter prompt relates to runs (design 6.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptLink {
    /// No run contains the prompt: a session started by hand.
    Unlinked,
    /// Exactly one run contains it.
    In(IntentId),
    /// Two or more runs contain it. Linked to none; shown as ambiguous, never picked.
    Ambiguous(Vec<IntentId>),
}

/// The pure link rule over the candidates [`runs_containing`] returned: `|C|` = 0, 1 or
/// 2 and more.
#[must_use]
pub fn link(mut candidates: Vec<IntentId>) -> PromptLink {
    match candidates.len() {
        0 => PromptLink::Unlinked,
        1 => PromptLink::In(candidates.remove(0)),
        _ => PromptLink::Ambiguous(candidates),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    const S: Micros = Micros(120_000_000);
    const SEC: i64 = 1_000_000;

    struct Fx {
        store: Store,
        repo: RepoId,
    }

    fn fx() -> Fx {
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
        Fx { store, repo }
    }

    impl Fx {
        fn snapshot(&self, created_at: i64) -> SnapshotId {
            let id = SnapshotId::new();
            self.store
                .conn()
                .execute(
                    "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, kind,
                                          fidelity, created_at)
                     VALUES (?1, ?2, 'c', 't', 'r', 'checkpoint', 'full', ?3)",
                    params![id, self.repo, created_at],
                )
                .unwrap();
            id
        }

        /// A run begun at `start` (window_start `start - 1 s`), with a fresh heartbeat at `start`.
        fn begin(&self, start: i64, family: Option<&str>) -> IntentId {
            let id = IntentId::new();
            let snap = self.snapshot(start - SEC / 2);
            insert(
                self.store.conn(),
                &NewRun {
                    id,
                    repo: self.repo,
                    title: "t",
                    agent: "a",
                    pid: Some(1),
                    before_snapshot: snap,
                    window_start: Micros(start - SEC),
                    now: Micros(start),
                    argv0: "sh",
                    argc: 1,
                    cwd_rel: Some(""),
                    agent_family: family,
                    args_json: None,
                },
            )
            .unwrap();
            id
        }

        fn end(&self, id: IntentId, exited: i64, window_end: i64, state: RunState) {
            let snap = self.snapshot(window_end - SEC / 2);
            assert!(
                close(
                    self.store.conn(),
                    &Close {
                        id,
                        state,
                        exit_code: (state == RunState::Exited).then_some(0),
                        exit_signal: (state == RunState::Signaled).then_some(15),
                        exited_at: Micros(exited),
                        window_end: Micros(window_end),
                        end_snapshot: Some(snap),
                        now: Micros(window_end),
                    }
                )
                .unwrap()
            );
        }

        fn get(&self, id: IntentId) -> RunRow {
            get(self.store.conn(), id).unwrap().unwrap()
        }

        fn overlapping(&self, start: i64, end: Option<i64>, now: i64) -> Vec<IntentId> {
            overlapping(
                self.store.conn(),
                self.repo,
                Micros(start),
                end.map(Micros),
                None,
                Micros(now),
                S,
            )
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect()
        }

        fn intent_status(&self, id: IntentId) -> (String, Option<String>) {
            self.store
                .conn()
                .query_row(
                    "SELECT status, outcome FROM intent WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        }
    }

    fn row_with(
        state: RunState,
        window_end: Option<i64>,
        ended_at: Option<i64>,
        last_seen: i64,
    ) -> RunRow {
        RunRow {
            id: IntentId::new(),
            repo: RepoId::new(),
            started_at: Micros(100 * SEC),
            ended_at: ended_at.map(Micros),
            window_start: Micros(99 * SEC),
            window_end: window_end.map(Micros),
            last_seen_at: Micros(last_seen),
            state,
            exit_code: None,
            exit_signal: None,
            argv0: "sh".into(),
            argc: 1,
            cwd_rel: None,
            end_snapshot: None,
            end_exact: true,
            changed_paths: None,
            agent_family: None,
        }
    }

    #[test]
    fn effective_end_of_an_ended_run_is_its_window_end() {
        let r = row_with(
            RunState::Exited,
            Some(200 * SEC),
            Some(190 * SEC),
            150 * SEC,
        );
        // Far in the future: an ended run is not affected by staleness.
        assert_eq!(
            r.effective_end(Micros(9_999 * SEC), S),
            Some(Micros(200 * SEC))
        );
        assert_eq!(r.link_end(Micros(9_999 * SEC), S), Some(Micros(190 * SEC)));
    }

    #[test]
    fn effective_end_of_a_fresh_running_run_is_open() {
        let r = row_with(RunState::Running, None, None, 150 * SEC);
        assert_eq!(
            r.effective_end(Micros(150 * SEC + S.0), S),
            None,
            "exactly stale is still fresh"
        );
        assert_eq!(r.link_end(Micros(160 * SEC), S), None);
        assert!(r.is_fresh(Micros(160 * SEC), S));
    }

    #[test]
    fn effective_end_of_a_stale_running_run_is_its_last_heartbeat() {
        let r = row_with(RunState::Running, None, None, 150 * SEC);
        let now = Micros(150 * SEC + S.0 + 1);
        assert_eq!(r.effective_end(now, S), Some(Micros(150 * SEC)));
        assert_eq!(r.link_end(now, S), Some(Micros(150 * SEC)));
        assert!(!r.is_fresh(now, S));
    }

    #[test]
    fn clamps_never_produce_a_value_the_table_would_reject() {
        // A clock that steps backwards.
        assert_eq!(clamp_started(Micros(5), Micros(10)), Micros(10));
        assert_eq!(clamp_window_end(Micros(5), Micros(10)), Micros(10));
        assert_eq!(clamp_exited(Micros(50), Micros(10), Micros(5)), Micros(10));
        assert_eq!(clamp_exited(Micros(1), Micros(10), Micros(100)), Micros(10));
        assert_eq!(
            clamp_exited(Micros(500), Micros(10), Micros(100)),
            Micros(100)
        );
        assert_eq!(
            clamp_exited(Micros(50), Micros(10), Micros(100)),
            Micros(50)
        );
        assert_eq!(bump_last_seen(Micros(10), Micros(5)), Micros(10));
    }

    #[test]
    fn a_backwards_clock_step_clamps_instead_of_violating_a_check() {
        let f = fx();
        let id = IntentId::new();
        let snap = f.snapshot(1);
        // `now` is before `window_start`: the unclamped insert would break
        // CHECK (window_start <= started_at).
        let started = insert(
            f.store.conn(),
            &NewRun {
                id,
                repo: f.repo,
                title: "t",
                agent: "a",
                pid: None,
                before_snapshot: snap,
                window_start: Micros(100 * SEC),
                now: Micros(90 * SEC),
                argv0: "sh",
                argc: 1,
                cwd_rel: None,
                agent_family: None,
                args_json: None,
            },
        )
        .unwrap();
        assert_eq!(started, Micros(100 * SEC));
        // The close happens with a clock even further back.
        assert!(
            close(
                f.store.conn(),
                &Close {
                    id,
                    state: RunState::Exited,
                    exit_code: Some(0),
                    exit_signal: None,
                    exited_at: Micros(50 * SEC),
                    window_end: Micros(60 * SEC),
                    end_snapshot: None,
                    now: Micros(70 * SEC),
                }
            )
            .unwrap()
        );
        let r = f.get(id);
        assert_eq!(r.ended_at, Some(Micros(100 * SEC)));
        assert_eq!(r.window_end, Some(Micros(100 * SEC)));
        assert_eq!(
            r.last_seen_at,
            Micros(100 * SEC),
            "last_seen never moves back"
        );
    }

    #[test]
    fn insert_writes_the_intent_and_the_run_together() {
        let f = fx();
        let id = f.begin(10 * SEC, Some("claude_code"));
        let (status, outcome) = f.intent_status(id);
        assert_eq!((status.as_str(), outcome), ("open", None));
        let (source, adapter, sref, conf, body): (String, String, String, i64, Option<String>) = f
            .store
            .conn()
            .query_row(
                "SELECT source, adapter, source_ref, confidence, body FROM intent WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            (source.as_str(), adapter.as_str(), conf),
            ("manual", "run", 50)
        );
        assert_eq!(sref, id.to_string());
        assert_eq!(body, None);
        let r = f.get(id);
        assert_eq!(r.state, RunState::Running);
        assert_eq!(r.window_start, Micros(9 * SEC));
        assert_eq!(r.started_at, Micros(10 * SEC));
        assert_eq!(r.last_seen_at, Micros(10 * SEC));
        assert_eq!(r.agent_family.as_deref(), Some("claude_code"));
        assert_eq!(args_json(f.store.conn(), id).unwrap(), None);
    }

    #[test]
    fn args_are_read_only_through_args_json() {
        let f = fx();
        let id = IntentId::new();
        let snap = f.snapshot(1);
        insert(
            f.store.conn(),
            &NewRun {
                id,
                repo: f.repo,
                title: "t",
                agent: "a",
                pid: None,
                before_snapshot: snap,
                window_start: Micros(1),
                now: Micros(2),
                argv0: "sh",
                argc: 3,
                cwd_rel: None,
                agent_family: None,
                args_json: Some(r#"["-c","echo"]"#),
            },
        )
        .unwrap();
        assert_eq!(
            args_json(f.store.conn(), id).unwrap().as_deref(),
            Some(r#"["-c","echo"]"#)
        );
        assert_eq!(args_json(f.store.conn(), IntentId::new()).unwrap(), None);
    }

    #[test]
    fn heartbeat_touches_only_a_running_run() {
        let f = fx();
        let id = f.begin(10 * SEC, None);
        assert!(heartbeat(f.store.conn(), id, Micros(40 * SEC)).unwrap());
        assert_eq!(f.get(id).last_seen_at, Micros(40 * SEC));
        // Never backwards.
        assert!(heartbeat(f.store.conn(), id, Micros(20 * SEC)).unwrap());
        assert_eq!(f.get(id).last_seen_at, Micros(40 * SEC));
        f.end(id, 50 * SEC, 51 * SEC, RunState::Exited);
        let seen = f.get(id).last_seen_at;
        assert!(!heartbeat(f.store.conn(), id, Micros(90 * SEC)).unwrap());
        assert_eq!(f.get(id).last_seen_at, seen);
        assert!(!heartbeat(f.store.conn(), IntentId::new(), Micros(1)).unwrap());
    }

    #[test]
    fn close_records_state_outcome_and_the_end() {
        let f = fx();
        let ok = f.begin(10 * SEC, None);
        f.end(ok, 20 * SEC, 21 * SEC, RunState::Exited);
        let r = f.get(ok);
        assert_eq!(r.state, RunState::Exited);
        assert_eq!(r.exit_code, Some(0));
        assert_eq!(r.ended_at, Some(Micros(20 * SEC)));
        assert_eq!(r.window_end, Some(Micros(21 * SEC)));
        assert!(r.end_snapshot.is_some() && r.end_exact);
        assert_eq!(
            f.intent_status(ok),
            ("closed".into(), Some("success".into()))
        );

        let killed = f.begin(30 * SEC, None);
        f.end(killed, 31 * SEC, 32 * SEC, RunState::Signaled);
        assert_eq!(
            f.intent_status(killed),
            ("closed".into(), Some("unknown".into()))
        );
        assert_eq!(f.get(killed).exit_signal, Some(15));

        let never = f.begin(40 * SEC, None);
        f.end(never, 40 * SEC, 41 * SEC, RunState::NotStarted);
        assert_eq!(
            f.intent_status(never),
            ("closed".into(), Some("failure".into()))
        );
    }

    #[test]
    fn close_is_a_no_op_for_a_terminal_run() {
        let f = fx();
        let id = f.begin(10 * SEC, None);
        f.end(id, 20 * SEC, 21 * SEC, RunState::Exited);
        let again = close(
            f.store.conn(),
            &Close {
                id,
                state: RunState::Signaled,
                exit_code: None,
                exit_signal: Some(9),
                exited_at: Micros(99 * SEC),
                window_end: Micros(99 * SEC),
                end_snapshot: None,
                now: Micros(99 * SEC),
            },
        )
        .unwrap();
        assert!(!again);
        assert_eq!(f.get(id).state, RunState::Exited);
        assert!(
            !close(
                f.store.conn(),
                &Close {
                    id: IntentId::new(),
                    state: RunState::Exited,
                    exit_code: Some(0),
                    exit_signal: None,
                    exited_at: Micros(1),
                    window_end: Micros(1),
                    end_snapshot: None,
                    now: Micros(1),
                }
            )
            .unwrap()
        );
    }

    #[test]
    fn reconcile_stale_abandons_at_the_last_heartbeat_with_the_nearest_earlier_snapshot() {
        let f = fx();
        let id = f.begin(10 * SEC, None);
        heartbeat(f.store.conn(), id, Micros(40 * SEC)).unwrap();
        let early = f.snapshot(30 * SEC); // before the last heartbeat
        let _late = f.snapshot(70 * SEC); // after it: must not be chosen
        let now = Micros(40 * SEC + S.0 + SEC);
        let done = reconcile_stale(f.store.conn(), Some(f.repo), now, S, &[]).unwrap();
        assert_eq!(done, vec![Reconciled { id, repo: f.repo }]);
        let r = f.get(id);
        assert_eq!(r.state, RunState::Abandoned);
        assert_eq!(r.ended_at, Some(Micros(40 * SEC)));
        assert_eq!(r.window_end, Some(Micros(40 * SEC)));
        assert_eq!(r.end_snapshot, Some(early));
        assert!(!r.end_exact);
        assert_eq!(
            f.intent_status(id),
            ("abandoned".into(), Some("unknown".into()))
        );
        // Idempotent.
        assert!(
            reconcile_stale(f.store.conn(), None, now, S, &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn reconcile_stale_leaves_fresh_closed_skipped_and_other_repo_runs_alone() {
        let f = fx();
        let fresh = f.begin(100 * SEC, None);
        let closed = f.begin(10 * SEC, None);
        f.end(closed, 20 * SEC, 21 * SEC, RunState::Exited);
        let skipped = f.begin(10 * SEC, None);
        let now = Micros(100 * SEC + S.0 / 2);
        assert!(
            reconcile_stale(f.store.conn(), Some(f.repo), now, S, &[skipped])
                .unwrap()
                .is_empty(),
            "skipped is in the ending set; the others are fresh or closed"
        );
        assert_eq!(f.get(fresh).state, RunState::Running);
        assert_eq!(f.get(closed).state, RunState::Exited);
        let far = Micros(1_000 * SEC);
        let other = RepoId::new();
        assert!(
            reconcile_stale(f.store.conn(), Some(other), far, S, &[])
                .unwrap()
                .is_empty()
        );
        assert_eq!(f.get(skipped).state, RunState::Running);
        let done = reconcile_stale(f.store.conn(), Some(f.repo), far, S, &[skipped]).unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].id, fresh);
        assert_eq!(f.get(skipped).state, RunState::Running);
    }

    #[test]
    fn a_late_end_converts_an_abandoned_run_to_exited() {
        let f = fx();
        let id = f.begin(10 * SEC, None);
        let now = Micros(10 * SEC + S.0 + SEC);
        reconcile_stale(f.store.conn(), None, now, S, &[]).unwrap();
        assert_eq!(f.get(id).state, RunState::Abandoned);
        f.end(id, 300 * SEC, 301 * SEC, RunState::Exited);
        let r = f.get(id);
        assert_eq!(r.state, RunState::Exited);
        assert!(r.end_exact);
        assert_eq!(r.window_end, Some(Micros(301 * SEC)));
        assert_eq!(
            f.intent_status(id),
            ("closed".into(), Some("success".into()))
        );
    }

    #[test]
    fn overlapping_is_non_strict_at_a_shared_microsecond() {
        let f = fx();
        let a = f.begin(10 * SEC, None); // window 9 s ..
        f.end(a, 12 * SEC, 13 * SEC, RunState::Exited); // .. 13 s
        let now = 500 * SEC;
        // One microsecond of shared time overlaps.
        assert_eq!(f.overlapping(13 * SEC, Some(20 * SEC), now), vec![a]);
        assert!(f.overlapping(13 * SEC + 1, Some(20 * SEC), now).is_empty());
        assert_eq!(f.overlapping(0, Some(9 * SEC), now), vec![a]);
        assert!(f.overlapping(0, Some(9 * SEC - 1), now).is_empty());
    }

    #[test]
    fn overlapping_handles_nested_open_and_other_repo_runs() {
        let f = fx();
        let outer = f.begin(10 * SEC, None);
        f.end(outer, 50 * SEC, 51 * SEC, RunState::Exited);
        let inner = f.begin(20 * SEC, None);
        f.end(inner, 30 * SEC, 31 * SEC, RunState::Exited);
        let open = f.begin(100 * SEC, None);
        let now = 105 * SEC;
        // Nested: a query inside the outer window returns both closed runs.
        assert_eq!(
            f.overlapping(25 * SEC, Some(26 * SEC), now),
            vec![outer, inner]
        );
        // A query that reaches the open run (fresh, open ended).
        assert_eq!(f.overlapping(60 * SEC, Some(200 * SEC), now), vec![open]);
        // An open query end matches everything that has not ended before the start.
        assert_eq!(f.overlapping(40 * SEC, None, now), vec![outer, open]);
        // exclude leaves the asked-about run out.
        let got = overlapping(
            f.store.conn(),
            f.repo,
            Micros(0),
            None,
            Some(open),
            Micros(now),
            S,
        )
        .unwrap();
        assert_eq!(got.len(), 2);
        // Another repository sees nothing.
        let other = RepoId::new();
        assert!(
            overlapping(f.store.conn(), other, Micros(0), None, None, Micros(now), S)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn overlapping_uses_the_scan_window_not_the_child_lifetime() {
        let f = fx();
        // Window 9 s .. 20 s, child lived 10 s .. 11 s.
        let a = f.begin(10 * SEC, None);
        f.end(a, 11 * SEC, 20 * SEC, RunState::Exited);
        let now = 500 * SEC;
        // A query at 19 s is after the child exited but inside the end scan.
        assert_eq!(f.overlapping(19 * SEC, Some(19 * SEC), now), vec![a]);
        // And at 9.5 s: after window_start, before the child started (inside the start scan).
        assert_eq!(
            f.overlapping(9 * SEC + SEC / 2, Some(9 * SEC + SEC / 2), now),
            vec![a]
        );
    }

    #[test]
    fn overlapping_skips_not_started_runs_and_ends_a_stale_run_at_its_last_heartbeat() {
        let f = fx();
        let never = f.begin(10 * SEC, None);
        f.end(never, 10 * SEC, 11 * SEC, RunState::NotStarted);
        assert!(f.overlapping(0, None, 500 * SEC).is_empty());
        let stale = f.begin(100 * SEC, None);
        let now = 100 * SEC + S.0 + 10 * SEC;
        // Stale: ends at its last heartbeat (100 s), so a query after that does not see it.
        assert!(f.overlapping(101 * SEC, None, now).is_empty());
        assert_eq!(f.overlapping(100 * SEC, None, now), vec![stale]);
        // Fresh: still open ended.
        assert_eq!(
            f.overlapping(101 * SEC, None, 100 * SEC + S.0 / 2),
            vec![stale]
        );
    }

    #[test]
    fn runs_containing_uses_the_child_lifetime_family_and_inclusive_bounds() {
        let f = fx();
        // Window 9 s .. 20 s; child 10 s .. 11 s.
        let a = f.begin(10 * SEC, Some("claude_code"));
        f.end(a, 11 * SEC, 20 * SEC, RunState::Exited);
        let rc = |at: i64, fam: &str| {
            runs_containing(
                f.store.conn(),
                f.repo,
                Micros(at),
                fam,
                Micros(500 * SEC),
                S,
            )
            .unwrap()
        };
        assert_eq!(
            rc(10 * SEC, "claude_code"),
            vec![a],
            "inclusive at the start"
        );
        assert_eq!(rc(11 * SEC, "claude_code"), vec![a], "inclusive at the end");
        assert!(rc(10 * SEC - 1, "claude_code").is_empty());
        assert!(
            rc(11 * SEC + 1, "claude_code").is_empty(),
            "the end scan is not the conversation"
        );
        assert!(rc(10 * SEC, "aider").is_empty(), "family must match");
    }

    #[test]
    fn runs_containing_returns_zero_one_or_several_candidates() {
        let f = fx();
        let a = f.begin(10 * SEC, Some("claude_code"));
        let b = f.begin(20 * SEC, Some("claude_code"));
        let plain = f.begin(15 * SEC, None);
        let now = Micros(25 * SEC);
        let rc = |at: i64| {
            runs_containing(f.store.conn(), f.repo, Micros(at), "claude_code", now, S).unwrap()
        };
        assert!(rc(5 * SEC).is_empty());
        assert_eq!(link(rc(12 * SEC)), PromptLink::In(a));
        assert_eq!(link(rc(22 * SEC)), PromptLink::Ambiguous(vec![a, b]));
        let _ = plain;
        // A stale run ends at its last heartbeat, a fresh one stays open.
        let later = Micros(10 * SEC + S.0 + 60 * SEC);
        let got = runs_containing(
            f.store.conn(),
            f.repo,
            Micros(25 * SEC),
            "claude_code",
            later,
            S,
        )
        .unwrap();
        assert!(
            got.is_empty(),
            "both stale runs ended at their last heartbeat"
        );
    }

    #[test]
    fn link_covers_zero_one_and_many() {
        let (a, b) = (IntentId::new(), IntentId::new());
        assert_eq!(link(vec![]), PromptLink::Unlinked);
        assert_eq!(link(vec![a]), PromptLink::In(a));
        assert_eq!(link(vec![a, b]), PromptLink::Ambiguous(vec![a, b]));
    }

    #[test]
    fn open_count_counts_only_fresh_running_runs() {
        let f = fx();
        let a = f.begin(100 * SEC, None);
        let b = f.begin(100 * SEC, None);
        f.end(b, 101 * SEC, 102 * SEC, RunState::Exited);
        let _stale = f.begin(SEC, None);
        let now = Micros(100 * SEC + S.0 / 2);
        assert_eq!(open_count(f.store.conn(), f.repo, now, S).unwrap(), 1);
        let _ = a;
        assert_eq!(
            open_count(f.store.conn(), RepoId::new(), now, S).unwrap(),
            0
        );
    }

    #[test]
    fn set_changed_paths_and_burst_snapshot_count() {
        let f = fx();
        let id = f.begin(10 * SEC, None);
        set_changed_paths(f.store.conn(), id, 7).unwrap();
        assert_eq!(f.get(id).changed_paths, Some(7));
        // The helper snapshots are `checkpoint` kind, not `burst`.
        assert_eq!(
            burst_snapshots_between(f.store.conn(), f.repo, Micros(0), Micros(1_000 * SEC))
                .unwrap(),
            0
        );
        f.store
            .conn()
            .execute(
                "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, kind, fidelity, created_at)
                 VALUES (?1, ?2, 'c', 't', 'r', 'burst', 'full', ?3)",
                params![SnapshotId::new(), f.repo, 12 * SEC],
            )
            .unwrap();
        assert_eq!(
            burst_snapshots_between(f.store.conn(), f.repo, Micros(10 * SEC), Micros(20 * SEC))
                .unwrap(),
            1
        );
    }
}
