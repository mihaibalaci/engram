//! What a run changed, and which of it is safe to call the run's own: `run_scope`.
//!
//! A run owns no burst rows (design D1). Its change set `D(R)` is the tree difference between
//! its start and end snapshots, two full disk scans. Its automatic scope `A(R)` is `D(R)` minus
//! the paths that something else may have caused during the run's overlap window: another run
//! whose window intersects, an MCP-declared intent, an Engram restore, or an editor save. Those
//! are listed, never silently dropped or included.
//!
//! Everything here is a pure function of immutable inputs (two snapshot trees, a window, and
//! the tables that record the other activity), recomputed on every read, so an ambiguity can
//! never go stale or disagree with the snapshots.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use engram_core::{IntentId, Micros, RunState};
use engram_git::PathFilter;
use engram_rpc::{ContestedPath, ErrorKind, RunInfo};
use engram_store::runs::{self, PromptLink, RunRow};

use super::lifecycle::stale_for;
use crate::engine::{Engine, RpcResult, internal, not_found, refused};
use crate::repo::Watched;

/// More changed paths than this and a run is too large to scope automatically.
pub(in crate::engine) const SCOPE_CAP: usize = 20_000;
/// A margin around the window for editor saves and declared bursts. Their rows are stamped by
/// the daemon when it processes the event, which lags the write; the margin errs toward more
/// exclusion.
const MARGIN: Micros = Micros(2_000_000);
/// A burst that closes late must not make a run look "changed again later".
const LATER_MARGIN: Micros = Micros(3_000_000);
/// At most this many automatic paths are checked for later changes.
const LATER_CHECKED: usize = 500;
/// At most this many "changed again later" notes are returned.
const LATER_NOTES: usize = 20;
/// At most this many contested paths are listed by `show`.
const SHOW_CONTESTED: usize = 50;
/// A run's linked prompts are read at most this many at a time.
pub(in crate::engine) const LINKED_CAP: i64 = 200;

/// One path of `D(R)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::engine) struct Changed {
    pub path: String,
    /// `delete` when the run removed the file, `modify` for everything else (the plan of a
    /// restore prints the exact operation).
    pub kind: &'static str,
}

#[derive(Debug, Default)]
pub(in crate::engine) struct RunScope {
    /// `D(R)`, sorted by path.
    pub changed: Vec<Changed>,
    /// `A(R)`: changed, not contested, not editor-saved.
    pub auto: Vec<String>,
    pub contested: Vec<ContestedPath>,
    pub editor_excluded: Vec<String>,
    pub notes: Vec<String>,
    /// `D(R)` was larger than the cap; `auto` is empty.
    pub truncated: bool,
    /// Overlapping runs that have not finished. Their changes are not yet known.
    pub pending: Vec<IntentId>,
    /// Overlapping runs that ended without an 'after' snapshot. Their changes never will be.
    pub unknown_neighbours: Vec<IntentId>,
    pub head_moved: bool,
}

/// The refusal for a run with no paths to restore automatically.
///
/// Two different causes get different words: the run changed nothing, or everything it changed
/// is contested or was saved in an editor (those are named so the user can choose with `--paths`).
pub(in crate::engine) fn empty_run_restore(id: &str, scope: &RunScope) -> engram_rpc::RpcError {
    if scope.changed.is_empty() {
        return refused(format!(
            "run {id} recorded no file changes, so a restore scoped to it has no paths and \
             nothing was changed. To make the whole working tree match a snapshot, run \
             `engram restore <snapshot>`; it deletes files created after that snapshot."
        ));
    }
    let named: Vec<String> = scope
        .contested
        .iter()
        .take(10)
        .map(|c| format!("{} ({})", c.path, c.reason))
        .chain(
            scope
                .editor_excluded
                .iter()
                .take(10)
                .map(|p| format!("{p} (saved in an editor)")),
        )
        .collect();
    refused(format!(
        "run {id} changed {} path(s), but every one is contested or was saved in an editor, so \
         a restore scoped to it has no paths and nothing was changed: {}. Pass `--paths` to \
         choose. Attribution is by time window; Engram cannot tell which process wrote a file.",
        scope.changed.len(),
        named.join(", ")
    ))
}

/// The refusal text for a run that recorded nothing at all (never started).
pub(in crate::engine) fn never_started(id: &str) -> engram_rpc::RpcError {
    refused(format!(
        "run {id} recorded no file changes, so a restore scoped to it has no paths and nothing \
         was changed. To make the whole working tree match a snapshot, run \
         `engram restore <snapshot>`; it deletes files created after that snapshot."
    ))
}

/// The refusal for a run whose changes cannot be told apart yet or ever.
pub(in crate::engine) fn run_restore_refusal(
    id: &str,
    scope: &RunScope,
) -> Option<engram_rpc::RpcError> {
    if let Some(p) = scope.pending.first() {
        return Some(refused(format!(
            "run {p} overlaps this run and has not finished, so Engram cannot yet tell which of \
             the changed paths are yours. Wait for it, or restore explicit paths with `--paths`."
        )));
    }
    if let Some(u) = scope.unknown_neighbours.first() {
        return Some(refused(format!(
            "run {u} overlaps this run and ended without an 'after' snapshot, so its changes are \
             unknown and will not become known. Restore explicit paths with `--paths`."
        )));
    }
    if scope.truncated {
        return Some(refused(format!(
            "run {id} changed more than {SCOPE_CAP} paths, which is too many to scope \
             automatically. Restore explicit paths with `--paths`, or make the whole working tree \
             match a snapshot with `engram restore <snapshot>`."
        )));
    }
    None
}

impl Engine {
    /// [`Engine::run_scope_capped`] with the production cap.
    pub(in crate::engine) fn run_scope(
        &self,
        w: &Arc<Watched>,
        id: IntentId,
    ) -> RpcResult<RunScope> {
        self.run_scope_capped(w, id, SCOPE_CAP)
    }

    /// Compute `D(R)` and `A(R)` for one run (design 5.3). Reconciles stale runs of the
    /// repository first, so a killed supervisor's run has its approximate end by the time it is
    /// looked at.
    ///
    /// Errors, all `refused` unless noted: the run is still running; it recorded no file
    /// changes (`not_started`); it ended without an 'after' snapshot; its snapshots were
    /// removed. An unknown id is `not_found`.
    pub(in crate::engine) fn run_scope_capped(
        &self,
        w: &Arc<Watched>,
        id: IntentId,
        cap: usize,
    ) -> RpcResult<RunScope> {
        self.reconcile_quietly(Some(w.repo_id));
        let now = Micros::now();
        let stale = stale_for(Some(w.repo_id));
        let row = self
            .with_store(|s| runs::get(s.conn(), id).map_err(internal))?
            .ok_or_else(|| not_found(format!("no run {id}")))?;
        let sid = id.to_string();
        match row.state {
            RunState::Running => {
                return Err(refused(format!(
                    "run {sid} is still running. Wait for it, interrupt it, or restore explicit \
                     paths with `--paths`."
                )));
            }
            RunState::NotStarted => return Err(never_started(&sid)),
            _ => {}
        }
        let Some(end_snapshot) = row.end_snapshot else {
            return Err(refused(format!(
                "run {sid} ended without an 'after' snapshot, so its changes are unknown and \
                 cannot be told apart from anyone else's. Restore explicit paths with `--paths`, \
                 or make the whole working tree match a snapshot with `engram restore <snapshot>`."
            )));
        };
        let worktree = w.open_worktree()?;
        let (start_snapshot, tree0, tree1) = self.run_trees(w, id, &end_snapshot.to_string())?;

        let changed = self.changed_between(&worktree, tree0, tree1)?;
        let mut scope = RunScope::default();
        if !row.end_exact {
            scope.notes.push(format!(
                "run {sid} ended abnormally (its supervisor stopped reporting), so its end \
                 snapshot is the nearest earlier one and its change set is approximate."
            ));
        }
        scope.head_moved = self.head_moved(&start_snapshot, &end_snapshot.to_string())?;
        if scope.head_moved {
            scope.notes.push(
                "HEAD moved during this run (a checkout, commit or rebase), so the changed paths \
                 include files git rewrote."
                    .to_owned(),
            );
        }
        if changed.len() > cap {
            scope.truncated = true;
            scope.changed = changed;
            return Ok(scope);
        }
        let changed_set: BTreeSet<&str> = changed.iter().map(|c| c.path.as_str()).collect();

        // The overlap window: both scans are inside it.
        let ow_start = row.window_start;
        let ow_end = row.effective_end(now, stale).unwrap_or(now);

        let mut contested: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let neighbours = self.with_store(|s| {
            runs::overlapping(
                s.conn(),
                w.repo_id,
                ow_start,
                Some(ow_end),
                Some(id),
                now,
                stale,
            )
            .map_err(internal)
        })?;
        for n in neighbours {
            if n.is_fresh(now, stale) {
                scope.pending.push(n.id);
                continue;
            }
            let Some(n_end) = n.end_snapshot else {
                scope.unknown_neighbours.push(n.id);
                continue;
            };
            let other = match self.run_trees(w, n.id, &n_end.to_string()) {
                Ok((_, t0, t1)) => self.changed_between(&worktree, t0, t1)?,
                Err(_) => {
                    scope.unknown_neighbours.push(n.id);
                    continue;
                }
            };
            if !n.end_exact {
                scope.notes.push(format!(
                    "run {} ended abnormally, its change set is approximate.",
                    n.id
                ));
            }
            for c in other {
                if changed_set.contains(c.path.as_str()) {
                    contested
                        .entry(c.path)
                        .or_default()
                        .push(format!("also changed during run {}", n.id));
                }
            }
        }

        // Declared bursts: an MCP-declared intent keeps its paths.
        for (path, intent) in
            self.declared_paths(w, minus(ow_start, MARGIN), plus(ow_end, MARGIN))?
        {
            if changed_set.contains(path.as_str()) {
                contested
                    .entry(path)
                    .or_default()
                    .push(format!("declared by MCP intent {intent}"));
            }
        }
        // Engram's own restores write no burst rows (the watcher is suspended), so read the
        // restore tables instead.
        for (path, restore) in
            self.restored_paths(w, minus(ow_start, MARGIN), plus(ow_end, MARGIN), now)?
        {
            if changed_set.contains(path.as_str()) {
                contested
                    .entry(path)
                    .or_default()
                    .push(format!("restored by restore {restore} during this run"));
            }
        }
        // A human's editor save is never reverted by a restore.
        let editor: BTreeSet<String> = self
            .editor_saved_paths(w, minus(ow_start, MARGIN), plus(ow_end, MARGIN))?
            .into_iter()
            .collect();

        scope.contested = contested
            .into_iter()
            .map(|(path, reasons)| ContestedPath {
                path,
                reason: reasons.join("; "),
            })
            .collect();
        let contested_set: BTreeSet<&str> =
            scope.contested.iter().map(|c| c.path.as_str()).collect();
        for c in &changed {
            if editor.contains(&c.path) && !contested_set.contains(c.path.as_str()) {
                scope.editor_excluded.push(c.path.clone());
            }
        }
        // `editor` may also contain contested paths; those are listed as contested only.
        let excluded: BTreeSet<&str> = scope.editor_excluded.iter().map(String::as_str).collect();
        scope.auto = changed
            .iter()
            .map(|c| c.path.as_str())
            .filter(|p| !contested_set.contains(p) && !excluded.contains(p))
            .map(str::to_owned)
            .collect();
        scope.changed = changed;

        let later = self.changed_again_later(w, &scope.auto, row.window_end.unwrap_or(ow_end))?;
        scope.notes.extend(later);
        Ok(scope)
    }

    /// Start and end tree of a run: `(start snapshot id, start tree, end tree)`.
    fn run_trees(
        &self,
        w: &Arc<Watched>,
        run: IntentId,
        end: &str,
    ) -> RpcResult<(String, gix::ObjectId, gix::ObjectId)> {
        let gone = |what: &str| {
            refused(format!(
                "run {run}: {what}, so its changes can no longer be computed. Restore explicit \
                 paths with `--paths`."
            ))
        };
        let start = self
            .intent_pre_snapshot(run)?
            .ok_or_else(|| gone("it has no start snapshot"))?;
        let (_, t0) = self
            .snapshot_tree(w, &start)
            .map_err(|_| gone("its snapshots are gone"))?;
        let (_, t1) = self
            .snapshot_tree(w, end)
            .map_err(|_| gone("its snapshots are gone"))?;
        Ok((start, t0, t1))
    }

    /// The paths that differ between two trees, from the point of view of the run that took
    /// `from` to `to`: `delete` when the file is gone in `to`, `modify` otherwise.
    fn changed_between(
        &self,
        worktree: &engram_git::Worktree,
        from: gix::ObjectId,
        to: gix::ObjectId,
    ) -> RpcResult<Vec<Changed>> {
        let plan = engram_git::plan(worktree, from, to, &PathFilter::All).map_err(internal)?;
        let mut out: Vec<Changed> = plan
            .ops
            .iter()
            .map(|op| Changed {
                path: op.path.to_string(),
                kind: if op.kind == engram_core::RestoreOpKind::Delete {
                    "delete"
                } else {
                    "modify"
                },
            })
            .collect();
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out.dedup_by(|a, b| a.path == b.path);
        Ok(out)
    }

    /// Whether HEAD differs between two snapshots.
    fn head_moved(&self, start: &str, end: &str) -> RpcResult<bool> {
        self.with_store(|s| {
            let head = |id: &str| -> Option<String> {
                s.conn()
                    .query_row(
                        "SELECT head_sha FROM snapshot WHERE id = ?1",
                        rusqlite::params![id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .ok()
                    .flatten()
            };
            Ok(head(start) != head(end))
        })
    }

    /// Paths written by bursts an MCP agent declared, with the declaring intent.
    fn declared_paths(
        &self,
        w: &Arc<Watched>,
        from: Micros,
        to: Micros,
    ) -> RpcResult<Vec<(String, IntentId)>> {
        self.with_store(|s| {
            let mut stmt = s
                .conn()
                .prepare_cached(
                    "SELECT DISTINCT fc.path, b.intent_id
                       FROM burst b JOIN file_change fc ON fc.burst_id = b.id
                      WHERE b.repo_id = ?1 AND b.attribution = 'declared'
                        AND b.intent_id IS NOT NULL AND b.opened_at BETWEEN ?2 AND ?3",
                )
                .map_err(internal)?;
            let rows = stmt
                .query_map(rusqlite::params![w.repo_id, from, to], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .map_err(internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(internal)?;
            Ok(rows)
        })
    }

    /// Paths an Engram restore, undo or redo wrote or was about to write, with the restore id.
    fn restored_paths(
        &self,
        w: &Arc<Watched>,
        from: Micros,
        to: Micros,
        now: Micros,
    ) -> RpcResult<Vec<(String, engram_core::RestoreId)>> {
        self.with_store(|s| {
            let mut stmt = s
                .conn()
                .prepare_cached(
                    "SELECT DISTINCT ro.path, r.id
                       FROM restore r JOIN restore_op ro ON ro.restore_id = r.id
                      WHERE r.repo_id = ?1 AND r.started_at <= ?3
                        AND COALESCE(r.finished_at, ?4) >= ?2
                        AND ro.state IN ('applied','pending')",
                )
                .map_err(internal)?;
            let rows = stmt
                .query_map(rusqlite::params![w.repo_id, from, to, now], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .map_err(internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(internal)?;
            Ok(rows)
        })
    }

    /// Paths a human saved in an editor during the window.
    fn editor_saved_paths(
        &self,
        w: &Arc<Watched>,
        from: Micros,
        to: Micros,
    ) -> RpcResult<Vec<String>> {
        self.with_store(|s| {
            let mut stmt = s
                .conn()
                .prepare_cached(
                    "SELECT DISTINCT fc.path
                       FROM burst b JOIN file_change fc ON fc.burst_id = b.id
                      WHERE b.repo_id = ?1 AND fc.origin = 'editor_save'
                        AND b.opened_at BETWEEN ?2 AND ?3",
                )
                .map_err(internal)?;
            let rows = stmt
                .query_map(rusqlite::params![w.repo_id, from, to], |r| {
                    r.get::<_, String>(0)
                })
                .map_err(internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(internal)?;
            Ok(rows)
        })
    }

    /// Notes for automatic paths that something changed again after the run ended. Restoring
    /// such a path also reverts that later change, which matters when run 2 built on run 1 and
    /// the user rewinds run 1.
    fn changed_again_later(
        &self,
        w: &Arc<Watched>,
        auto: &[String],
        window_end: Micros,
    ) -> RpcResult<Vec<String>> {
        let after = plus(window_end, LATER_MARGIN);
        let mut hits: Vec<(String, Micros)> = Vec::new();
        self.with_store(|s| {
            let mut stmt = s
                .conn()
                .prepare_cached(
                    "SELECT MAX(at) FROM file_change
                      WHERE repo_id = ?1 AND path = ?2 AND at > ?3",
                )
                .map_err(internal)?;
            for p in auto.iter().take(LATER_CHECKED) {
                let at: Option<Micros> = stmt
                    .query_row(rusqlite::params![w.repo_id, p, after], |r| r.get(0))
                    .map_err(internal)?;
                if let Some(at) = at {
                    hits.push((p.clone(), at));
                }
            }
            Ok(())
        })?;
        let mut notes: Vec<String> = hits
            .iter()
            .take(LATER_NOTES)
            .map(|(p, at)| {
                format!(
                    "{p} was changed again after this run ({}); restoring it also reverts that \
                     change.",
                    utc(*at)
                )
            })
            .collect();
        if hits.len() > LATER_NOTES {
            notes.push(format!(
                "and {} more paths were changed again after this run.",
                hits.len() - LATER_NOTES
            ));
        }
        Ok(notes)
    }

    // ---- show, list ------------------------------------------------------------------------

    /// What `show` knows about a run beyond its intent row. `None` when `id` is not a run.
    /// Reconciles first, so a killed supervisor's run shows as abandoned with its approximate end.
    pub(in crate::engine) fn run_info(
        &self,
        w: Option<&Arc<Watched>>,
        id: IntentId,
    ) -> RpcResult<Option<(Box<RunInfo>, Vec<Changed>)>> {
        let Some(row) = self.with_store(|s| runs::get(s.conn(), id).map_err(internal))? else {
            return Ok(None);
        };
        if let Some(w) = w {
            self.reconcile_quietly(Some(w.repo_id));
        } else {
            self.reconcile_quietly(Some(row.repo));
        }
        // Re-read: the reconcile may have changed it.
        let Some(row) = self.with_store(|s| runs::get(s.conn(), id).map_err(internal))? else {
            return Ok(None);
        };
        let now = Micros::now();
        let stale = stale_for(Some(row.repo));
        let mut info = RunInfo {
            state: row.state.as_str().to_owned(),
            argv0: row.argv0.clone(),
            argc: u32::try_from(row.argc).unwrap_or(u32::MAX),
            cwd_rel: row.cwd_rel.clone(),
            exit_code: row.exit_code.and_then(|c| i32::try_from(c).ok()),
            exit_signal: row.exit_signal.and_then(|c| i32::try_from(c).ok()),
            end_snapshot: row.end_snapshot.map(|s| s.to_string()),
            end_exact: row.end_exact,
            changed_paths: row.changed_paths.and_then(|n| u32::try_from(n).ok()),
            auto_paths: 0,
            contested: Vec::new(),
            contested_total: 0,
            editor_excluded_total: 0,
            overlap_pending: Vec::new(),
            notes: Vec::new(),
            head_moved: false,
            linked_prompts: Vec::new(),
            snapshots_in_window: 0,
            args_recorded: false,
        };
        let mut changed = Vec::new();
        match w {
            Some(w) => match self.run_scope(w, id) {
                Ok(scope) => {
                    info.changed_paths =
                        Some(u32::try_from(scope.changed.len()).unwrap_or(u32::MAX));
                    info.auto_paths = u32::try_from(scope.auto.len()).unwrap_or(u32::MAX);
                    info.contested_total = u32::try_from(scope.contested.len()).unwrap_or(u32::MAX);
                    info.contested = scope
                        .contested
                        .iter()
                        .take(SHOW_CONTESTED)
                        .cloned()
                        .collect();
                    info.editor_excluded_total =
                        u32::try_from(scope.editor_excluded.len()).unwrap_or(u32::MAX);
                    info.overlap_pending = scope.pending.iter().map(ToString::to_string).collect();
                    info.head_moved = scope.head_moved;
                    info.notes = scope.notes;
                    if scope.truncated {
                        info.notes.push(format!(
                            "more than {SCOPE_CAP} paths changed; no automatic scope was computed."
                        ));
                    }
                    changed = scope.changed;
                }
                // A running run, one with no end snapshot, or one whose snapshots are gone has
                // no change set to show. Say why instead of failing `show`.
                Err(e) if e.kind == ErrorKind::Refused => info.notes.push(e.message),
                Err(e) => return Err(e),
            },
            None => info.notes.push(
                "the repository is not attached, so the change set was not computed".to_owned(),
            ),
        }
        let (in_window, linked) = self.with_store(|s| {
            let c = s.conn();
            let snap_time = |id: Option<String>| -> Option<Micros> {
                c.query_row(
                    "SELECT created_at FROM snapshot WHERE id = ?1",
                    rusqlite::params![id?],
                    |r| r.get(0),
                )
                .ok()
            };
            let start = c
                .query_row(
                    "SELECT before_snapshot_id FROM intent WHERE id = ?1",
                    rusqlite::params![id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten();
            let in_window = match (
                snap_time(start),
                snap_time(row.end_snapshot.map(|s| s.to_string())),
            ) {
                (Some(a), Some(b)) => {
                    runs::burst_snapshots_between(c, row.repo, a, b).map_err(internal)?
                }
                _ => 0,
            };
            let linked = linked_prompt_ids(c, &row, now, stale)
                .map_err(internal)?
                .into_iter()
                .map(|p| p.to_string())
                .collect();
            Ok((u32::try_from(in_window).unwrap_or(u32::MAX), linked))
        })?;
        info.snapshots_in_window = in_window;
        info.linked_prompts = linked;
        info.args_recorded = self
            .with_store(|s| runs::args_json(s.conn(), id).map_err(internal))?
            .is_some();
        Ok(Some((Box::new(info), changed)))
    }

    /// Fill the run-specific parts of an `IntentDetail`: `kind`, the change set as `paths`, the
    /// `files` count, the end snapshot and the `RunInfo` block.
    pub(in crate::engine) fn add_run_info(
        &self,
        detail: &mut engram_rpc::IntentDetail,
        id: IntentId,
    ) -> RpcResult<()> {
        let Some(row) = self.run_row(id)? else {
            return Ok(());
        };
        let w = self.watched_by_repo(row.repo);
        let Some((info, changed)) = self.run_info(w.as_ref(), id)? else {
            return Ok(());
        };
        detail.summary.kind = Some("run".to_owned());
        detail.summary.files = info.changed_paths.unwrap_or(0);
        detail.summary.latest_snapshot = info.end_snapshot.clone();
        detail.paths = changed
            .into_iter()
            .map(|c| engram_rpc::PathChange {
                path: c.path,
                change: c.kind.to_owned(),
                // A run has no per-path origin.
                origin: "unknown".to_owned(),
            })
            .collect();
        detail.run = Some(info);
        Ok(())
    }

    /// The `contested` and `notes` of a restore plan, for a run restored by its automatic scope.
    /// Empty for anything else, and when the caller named explicit paths.
    pub(in crate::engine) fn run_plan_extras(
        &self,
        w: &Arc<Watched>,
        id: &str,
        paths: &[String],
    ) -> RpcResult<(Vec<ContestedPath>, Vec<String>)> {
        if !paths.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let Ok(intent) = id.parse::<IntentId>() else {
            return Ok((Vec::new(), Vec::new()));
        };
        if self.run_row(intent)?.is_none() {
            return Ok((Vec::new(), Vec::new()));
        }
        let scope = self.run_scope(w, intent)?;
        Ok((scope.contested, scope.notes))
    }

    /// The attached repository with this id, if it is attached.
    pub(in crate::engine) fn watched_by_repo(
        &self,
        repo: engram_core::RepoId,
    ) -> Option<Arc<Watched>> {
        self.repos
            .lock()
            .ok()?
            .values()
            .find(|w| w.repo_id == repo)
            .cloned()
    }

    /// The `end_snapshot_id` of a run, for `restore <run>` (the state after the run).
    pub(in crate::engine) fn run_end_snapshot(&self, id: IntentId) -> RpcResult<Option<String>> {
        self.with_store(|s| {
            Ok(runs::get(s.conn(), id)
                .map_err(internal)?
                .and_then(|r| r.end_snapshot)
                .map(|s| s.to_string()))
        })
    }

    /// Row of a run, for the wiring code that only needs to know whether `id` is one.
    pub(in crate::engine) fn run_row(&self, id: IntentId) -> RpcResult<Option<RunRow>> {
        self.with_store(|s| runs::get(s.conn(), id).map_err(internal))
    }
}

/// The adapter prompts that belong to a run, oldest first, at most [`LINKED_CAP`] (design 6.2):
/// Claude Code prompts of the same repository inside the run's link window whose only candidate
/// run is this one. Empty for a run of any other agent family.
pub(in crate::engine) fn linked_prompt_ids(
    conn: &rusqlite::Connection,
    row: &RunRow,
    now: Micros,
    stale: Micros,
) -> engram_store::Result<Vec<IntentId>> {
    if row.agent_family.as_deref() != Some("claude_code") {
        return Ok(Vec::new());
    }
    let end = row.link_end(now, stale).unwrap_or(now);
    let mut stmt = conn.prepare_cached(
        "SELECT id, started_at FROM intent
          WHERE repo_id = ?1 AND source = 'adapter' AND adapter = 'claude_code'
            AND started_at BETWEEN ?2 AND ?3
          ORDER BY started_at, id LIMIT ?4",
    )?;
    let prompts = stmt
        .query_map(
            rusqlite::params![row.repo, row.started_at, end, LINKED_CAP],
            |r| Ok((r.get::<_, IntentId>(0)?, r.get::<_, Micros>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut linked = Vec::new();
    for (pid, at) in prompts {
        let cands = runs::runs_containing(conn, row.repo, at, "claude_code", now, stale)?;
        if runs::link(cands) == PromptLink::In(row.id) {
            linked.push(pid);
        }
    }
    Ok(linked)
}

fn plus(a: Micros, b: Micros) -> Micros {
    Micros(a.0.saturating_add(b.0))
}

fn minus(a: Micros, b: Micros) -> Micros {
    Micros(a.0.saturating_sub(b.0))
}

/// Fill the run-related fields of a page of the intent list (design 5.7 and 6.4): `kind`,
/// `files` and `latest_snapshot` for a run, `in_run` or `run_candidates` for an adapter prompt
/// of the Claude Code family. One indexed lookup per row; the page is at most 200 rows.
///
/// Does not reconcile: a stale `running` run is shown as `abandoned?`, computed from its
/// heartbeat, and nothing is written.
pub(in crate::engine) fn enrich_intents(
    conn: &rusqlite::Connection,
    repo: engram_core::RepoId,
    items: &mut [engram_rpc::IntentSummary],
) -> engram_store::Result<()> {
    let now = Micros::now();
    let stale = stale_for(Some(repo));
    for item in items.iter_mut() {
        let Ok(id) = item.id.parse::<IntentId>() else {
            continue;
        };
        if let Some(run) = runs::get(conn, id)? {
            item.kind = Some("run".to_owned());
            item.files = run
                .changed_paths
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0);
            item.latest_snapshot = run.end_snapshot.map(|s| s.to_string());
            if run.state == RunState::Running && !run.is_fresh(now, stale) {
                item.status = "abandoned?".to_owned();
            }
            continue;
        }
        if item.source != "adapter" {
            continue;
        }
        let adapter: Option<String> = conn
            .prepare_cached("SELECT adapter FROM intent WHERE id = ?1")?
            .query_row(rusqlite::params![id], |r| r.get(0))?;
        if adapter.as_deref() != Some("claude_code") {
            continue;
        }
        let candidates = runs::runs_containing(
            conn,
            repo,
            Micros(item.started_at),
            "claude_code",
            now,
            stale,
        )?;
        match runs::link(candidates) {
            PromptLink::Unlinked => {}
            PromptLink::In(run) => item.in_run = Some(run.to_string()),
            PromptLink::Ambiguous(all) => {
                item.run_candidates = all.iter().map(ToString::to_string).collect();
            }
        }
    }
    Ok(())
}

/// `YYYY-MM-DD HH:MM:SS UTC` for a microsecond timestamp. Civil date from days since the epoch
/// (Howard Hinnant's algorithm), so the daemon needs no time crate.
fn utc(at: Micros) -> String {
    let secs = at.0.div_euclid(1_000_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formats_known_instants() {
        assert_eq!(utc(Micros(0)), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(Micros(951_782_400_000_000)), "2000-02-29 00:00:00 UTC");
        assert_eq!(
            utc(Micros(1_700_000_000_000_000)),
            "2023-11-14 22:13:20 UTC"
        );
    }
}
