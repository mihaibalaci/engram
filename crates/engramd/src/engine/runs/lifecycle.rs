//! The life of a supervised run: begin, heartbeat, end, arguments, and reconciliation of runs
//! whose supervisor vanished.
//!
//! Every function here is called from an RPC connection thread (or from the daemon's main
//! thread once at start). None runs on the burst-settling thread, and none touches the
//! incremental capture chain: the start and end snapshots are [`Engine::capture_boundary`]
//! side snapshots.
//!
//! # What a run stores
//!
//! One `intent` row and one `run` row, written in one transaction together with the sync
//! outbox reference. The label, agent and `argv[0]` are redacted here a second time (the CLI
//! did it first); the arguments are stored only when the CLI sent them, which it does only for
//! `--record-args`, and then only in `run.args_json`.
use std::collections::BTreeSet;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use engram_core::{IntentId, Micros, RepoId, RunState, SnapshotKind};
use engram_rpc::{ContestedPath, ErrorKind, RedactedArgs, RunEnded, RunExit, RunStarted};
use engram_store::runs;

use crate::engine::{Engine, RpcResult, internal, invalid, not_found, refused};
use crate::repo::Watched;
use crate::sync_gate::{self, Decision};

/// A repository may have this many runs open at once.
pub(in crate::engine) const MAX_OPEN_RUNS: usize = 32;
/// Longest label kept, in characters.
const LABEL_CHARS: usize = 200;
/// Longest agent name accepted, in characters.
const AGENT_CHARS: usize = 64;
/// Longest `argv[0]` kept, in characters.
const ARGV0_CHARS: usize = 256;
/// Most arguments stored with `--record-args`.
const ARGS_MAX: usize = 64;
/// Most bytes of arguments stored with `--record-args`.
const ARGS_BYTES: usize = 4096;
/// Longest working directory accepted, in bytes. A longer one is stored as "outside the repo".
const CWD_BYTES: usize = 4096;
/// Stale heartbeat threshold when nothing overrides it.
const DEFAULT_STALE_SECS: i64 = 120;
/// How many contested paths the end summary names.
const SAMPLE: usize = 10;

// ---- configuration --------------------------------------------------------------------

fn configured_stale() -> Micros {
    static STALE: OnceLock<Micros> = OnceLock::new();
    *STALE.get_or_init(|| {
        let secs = std::env::var("ENGRAM_RUN_STALE_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .map_or(DEFAULT_STALE_SECS, |s| s.max(1));
        Micros(secs.saturating_mul(1_000_000))
    })
}

/// How old a heartbeat may be before the run counts as abandoned: 120 s, or the value of
/// `ENGRAM_RUN_STALE_SECS` (minimum 1) read once at start. A knob in the style of
/// `ENGRAM_ADAPTER_INTERVAL_SECS`, meant for tests.
///
/// Tests cannot set an environment variable without affecting every other test in the process,
/// so under `cfg(test)` a threshold can be installed for one repository instead.
pub(in crate::engine) fn stale_for(repo: Option<RepoId>) -> Micros {
    #[cfg(test)]
    if let Some(repo) = repo
        && let Some(stale) = test_stale::lookup(repo)
    {
        return stale;
    }
    let _ = repo;
    configured_stale()
}

// ---- the per-run "ending" set ----------------------------------------------------------

/// Run ids whose `run_end` is in progress. A retry that arrives after the client's read timeout
/// waits here for the first call, then finds the terminal state it left, instead of taking a
/// second end snapshot. `reconcile_stale_runs` skips these ids: their heartbeat thread has
/// already stopped, and their end scan may take longer than the stale threshold.
static ENDING: Mutex<BTreeSet<IntentId>> = Mutex::new(BTreeSet::new());
static ENDING_DONE: Condvar = Condvar::new();

/// Holds one run id in [`ENDING`]; released on drop, so a panic in `run_end` cannot wedge a
/// later call for the same id.
struct Ending(IntentId);

impl Ending {
    fn acquire(id: IntentId) -> Self {
        let mut set = ENDING.lock().unwrap_or_else(PoisonError::into_inner);
        while set.contains(&id) {
            set = ENDING_DONE
                .wait(set)
                .unwrap_or_else(PoisonError::into_inner);
        }
        set.insert(id);
        Self(id)
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        ENDING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
        ENDING_DONE.notify_all();
    }
}

fn ending_ids() -> Vec<IntentId> {
    ENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .copied()
        .collect()
}

// ---- validation -------------------------------------------------------------------------

/// Redact, drop control characters, and cut at a character boundary.
fn clean(text: &str, max_chars: usize) -> String {
    let redacted = engram_core::secrets::redact(text);
    redacted
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

/// `claude`, `claude-code` and `claude_code` are the Claude Code family; the prompt link keys on
/// it. Anything else has no family.
fn family_of(agent: &str) -> Option<&'static str> {
    match agent.to_ascii_lowercase().as_str() {
        "claude" | "claude-code" | "claude_code" => Some("claude_code"),
        _ => None,
    }
}

/// The recorded arguments as a JSON array: each redacted again, at most [`ARGS_MAX`] items and
/// [`ARGS_BYTES`] bytes, the excess replaced by one `"…(N more)"` marker.
fn args_json(args: &RedactedArgs) -> RpcResult<String> {
    let mut kept: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    for (i, a) in args.as_slice().iter().enumerate() {
        let a = clean(a, 256);
        if kept.len() >= ARGS_MAX || bytes + a.len() > ARGS_BYTES {
            kept.push(format!("…({} more)", args.len() - i));
            break;
        }
        bytes += a.len();
        kept.push(a);
    }
    serde_json::to_string(&kept).map_err(internal)
}

/// `RunBegin` as the engine receives it.
pub(in crate::engine) struct RunBeginArgs {
    pub path: Option<String>,
    pub cwd: String,
    pub label: String,
    pub agent: String,
    pub argv0: String,
    pub argc: u32,
    pub args: Option<RedactedArgs>,
    pub pid: u32,
}

struct Validated {
    title: String,
    agent: String,
    argv0: String,
    family: Option<&'static str>,
    args_json: Option<String>,
}

fn validate(req: &RunBeginArgs) -> RpcResult<Validated> {
    if !(1..=1_000_000).contains(&req.argc) {
        return Err(invalid("argc must be between 1 and 1000000"));
    }
    let agent = clean(&req.agent, usize::MAX);
    if agent.is_empty() || agent.chars().count() > AGENT_CHARS {
        return Err(invalid(format!(
            "an agent name is 1 to {AGENT_CHARS} characters"
        )));
    }
    let argv0 = clean(&req.argv0, ARGV0_CHARS);
    let mut title = clean(&req.label, LABEL_CHARS);
    if title.trim().is_empty() {
        // The CLI never sends an empty label; a direct caller gets the command name.
        title = argv0
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("run")
            .to_owned();
    }
    let args_json = req.args.as_ref().map(args_json).transpose()?;
    let family = family_of(&agent);
    Ok(Validated {
        title,
        agent,
        argv0,
        family,
        args_json,
    })
}

/// The working directory relative to the repository root (`""` is the root), or `None` when it
/// lies outside the repository or is unreasonably long.
fn cwd_rel(root: &std::path::Path, cwd: &str) -> Option<String> {
    if cwd.len() > CWD_BYTES {
        return None;
    }
    let path = std::path::Path::new(cwd);
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let rel = canonical.strip_prefix(root).ok()?;
    let rel = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    Some(rel)
}

/// `RunExit` as the columns it fills. Out-of-range values are an error, not a clamp.
fn exit_columns(exit: RunExit) -> RpcResult<(RunState, Option<i64>, Option<i64>)> {
    match exit {
        RunExit::Exited { code } if (0..=255).contains(&code) => {
            Ok((RunState::Exited, Some(i64::from(code)), None))
        }
        RunExit::Signaled { signal } if (1..=64).contains(&signal) => {
            Ok((RunState::Signaled, None, Some(i64::from(signal))))
        }
        RunExit::NotStarted => Ok((RunState::NotStarted, None, None)),
        RunExit::Exited { .. } => Err(invalid("an exit code is 0 to 255")),
        RunExit::Signaled { .. } => Err(invalid("a signal number is 1 to 64")),
    }
}

fn parse_run_id(id: &str) -> RpcResult<IntentId> {
    id.parse().map_err(|_| invalid("malformed run id"))
}

impl Engine {
    // ---- begin -----------------------------------------------------------------------------

    /// Start a run: the start snapshot, then the `intent` and `run` rows.
    ///
    /// Order (design 4.3): read the clock for `window_start` before anything else, so the start
    /// scan is inside the overlap window; resolve and, if needed, attach; reconcile stale runs of
    /// the repository; refuse the 33rd open run before any scan; only then scan.
    pub(in crate::engine) fn run_begin(
        self: &Arc<Self>,
        req: RunBeginArgs,
    ) -> RpcResult<RunStarted> {
        let window_start = Micros::now();
        let v = validate(&req)?;
        let target = req.path.clone().unwrap_or_else(|| req.cwd.clone());
        let (w, attached_now) = match self.resolve(Some(&target)) {
            Ok(w) => (w, false),
            Err(e) if e.kind == ErrorKind::NotFound => {
                self.attach(&target)?;
                (self.resolve(Some(&target))?, true)
            }
            Err(e) => return Err(e),
        };
        self.reconcile_quietly(Some(w.repo_id));
        let now = Micros::now();
        let open = self.with_store(|s| {
            runs::open_count(s.conn(), w.repo_id, now, stale_for(Some(w.repo_id))).map_err(internal)
        })?;
        if open >= MAX_OPEN_RUNS {
            return Err(refused(format!(
                "{MAX_OPEN_RUNS} runs are already open in this repository. Wait for one to finish."
            )));
        }

        // Generated before the scan so the boundary commit's trailer can carry it.
        let id = IntentId::new();
        let scan = Instant::now();
        let start = self.capture_boundary(&w, SnapshotKind::PreIntent, id, "engram run: start")?;
        let snapshot_ms = u64::try_from(scan.elapsed().as_millis()).unwrap_or(u64::MAX);

        let decision = self.sync_gate.decide(&w);
        let rel = cwd_rel(&w.root, &req.cwd);
        let now = Micros::now();
        let started = self.with_store(|s| {
            let tx = s.conn().unchecked_transaction().map_err(internal)?;
            let started = runs::insert(
                &tx,
                &runs::NewRun {
                    id,
                    repo: w.repo_id,
                    title: &v.title,
                    agent: &v.agent,
                    pid: Some(req.pid),
                    before_snapshot: start.id,
                    window_start,
                    now,
                    argv0: &v.argv0,
                    argc: i64::from(req.argc),
                    cwd_rel: rel.as_deref(),
                    agent_family: v.family,
                    args_json: v.args_json.as_deref(),
                },
            )
            .map_err(internal)?;
            let n = sync_gate::write(
                &tx,
                decision,
                w.repo_id,
                engram_core::OutboxKind::Intent,
                &id.to_string(),
                now,
            )
            .map_err(internal)?;
            tx.commit().map_err(internal)?;
            self.sync_gate.note_enqueued(u64::from(n));
            Ok(started)
        })?;
        // Fixed payload: no label, agent or argument ever enters the journal.
        self.journal(
            Some(w.repo_id),
            "intent_begin",
            "cli",
            Some(&id.to_string()),
            &serde_json::json!({ "run": true, "run_id": id.to_string() }).to_string(),
        )?;
        Ok(RunStarted {
            run_id: id.to_string(),
            repo_root: w.root.display().to_string(),
            before_snapshot: start.id.to_string(),
            started_at: started.0,
            attached_now,
            snapshot_ms,
        })
    }

    // ---- heartbeat -------------------------------------------------------------------------

    /// "The supervisor is alive." A terminal run ignores it; an unknown id is `not_found`.
    pub(in crate::engine) fn run_heartbeat(&self, run_id: &str) -> RpcResult<()> {
        let id = parse_run_id(run_id)?;
        let now = Micros::now();
        let beat = self.with_store(|s| {
            if runs::heartbeat(s.conn(), id, now).map_err(internal)? {
                return Ok(true);
            }
            Ok(runs::get(s.conn(), id).map_err(internal)?.is_some())
        })?;
        if beat {
            Ok(())
        } else {
            Err(not_found(format!("no run {run_id}")))
        }
    }

    // ---- arguments -------------------------------------------------------------------------

    /// The arguments recorded by `--record-args`, or none.
    pub(in crate::engine) fn run_args(&self, id: &str) -> RpcResult<Vec<String>> {
        let id = parse_run_id(id)?;
        self.with_store(|s| {
            if runs::get(s.conn(), id).map_err(internal)?.is_none() {
                return Err(not_found(format!("no run {id}")));
            }
            let json = runs::args_json(s.conn(), id).map_err(internal)?;
            Ok(json
                .and_then(|j| serde_json::from_str::<Vec<String>>(&j).ok())
                .unwrap_or_default())
        })
    }

    // ---- end -------------------------------------------------------------------------------

    /// Close a run: the end snapshot, then one transaction closing the `run` and `intent` rows.
    ///
    /// Idempotent: a run already `exited`, `signaled` or `not_started` returns its summary and
    /// changes nothing. An `abandoned` run is converted (a late, real end beats a guessed one).
    /// A failed end snapshot is not an error: the run still closes, with `end_error` saying why.
    pub(in crate::engine) fn run_end(
        self: &Arc<Self>,
        run_id: &str,
        exited_at: i64,
        exit: RunExit,
    ) -> RpcResult<RunEnded> {
        let id = parse_run_id(run_id)?;
        let (state, code, signal) = exit_columns(exit)?;
        let _ending = Ending::acquire(id);
        let row = self
            .with_store(|s| runs::get(s.conn(), id).map_err(internal))?
            .ok_or_else(|| not_found(format!("no run {run_id}")))?;
        let (root, watch_state) = self.repo_root_of(row.repo)?;
        let w = self.watched_for_end(&root, &watch_state);

        if matches!(
            row.state,
            RunState::Exited | RunState::Signaled | RunState::NotStarted
        ) {
            return Ok(self.run_ended(w.as_ref(), &row, None, 0));
        }

        // Keeps a reader from abandoning the run while its end scan runs.
        let now = Micros::now();
        self.with_store(|s| runs::heartbeat(s.conn(), id, now).map_err(internal))?;

        let mut end_snapshot = None;
        let mut end_error = None;
        let mut snapshot_ms = 0;
        if state != RunState::NotStarted {
            match &w {
                Some(w) => {
                    let scan = Instant::now();
                    match self.capture_boundary(w, SnapshotKind::Checkpoint, id, "engram run: end")
                    {
                        Ok(snap) => end_snapshot = Some(snap.id),
                        Err(e) => {
                            tracing::warn!(error = %e.message, "the end snapshot of a run failed");
                            end_error = Some(e.message);
                        }
                    }
                    snapshot_ms = u64::try_from(scan.elapsed().as_millis()).unwrap_or(u64::MAX);
                }
                None => end_error = Some("repository is not attached".to_owned()),
            }
        }
        // After the end scan returned: the scan is inside the overlap window.
        let window_end = Micros::now();

        let attached = self.attached_decision(row.repo)?;
        let closed = self.with_store(|s| {
            let tx = s.conn().unchecked_transaction().map_err(internal)?;
            let closed = runs::close(
                &tx,
                &runs::Close {
                    id,
                    state,
                    exit_code: code,
                    exit_signal: signal,
                    exited_at: Micros(exited_at),
                    window_end,
                    end_snapshot,
                    now: window_end,
                },
            )
            .map_err(internal)?;
            if closed {
                let decision = self.decision_in(&tx, attached, row.repo)?;
                let n = sync_gate::write(
                    &tx,
                    decision,
                    row.repo,
                    engram_core::OutboxKind::Intent,
                    &id.to_string(),
                    window_end,
                )
                .map_err(internal)?;
                self.sync_gate.note_enqueued(u64::from(n));
            }
            tx.commit().map_err(internal)?;
            Ok(closed)
        })?;
        if closed {
            // Fixed payload: no label, no argv.
            self.journal(
                Some(row.repo),
                "intent_end",
                "cli",
                Some(&id.to_string()),
                &serde_json::json!({
                    "run": true,
                    "state": state.as_str(),
                    "code": code,
                    "signal": signal,
                })
                .to_string(),
            )?;
        }
        let row = self
            .with_store(|s| runs::get(s.conn(), id).map_err(internal))?
            .ok_or_else(|| not_found(format!("no run {run_id}")))?;
        Ok(self.run_ended(w.as_ref(), &row, end_error, snapshot_ms))
    }

    /// The summary of a closed run. A failure to compute the change set is reported in
    /// `diff_error`; the run is already closed.
    fn run_ended(
        self: &Arc<Self>,
        w: Option<&Arc<Watched>>,
        row: &runs::RunRow,
        end_error: Option<String>,
        snapshot_ms: u64,
    ) -> RunEnded {
        let mut out = RunEnded {
            run_id: row.id.to_string(),
            state: row.state.as_str().to_owned(),
            end_snapshot: row.end_snapshot.map(|s| s.to_string()),
            end_error,
            changed_paths: 0,
            auto_paths: 0,
            contested_paths: 0,
            contested_sample: Vec::new(),
            overlap_pending: Vec::new(),
            head_moved: false,
            snapshot_ms,
            diff_ms: 0,
            diff_error: None,
        };
        if row.state == RunState::NotStarted {
            return out;
        }
        let Some(w) = w else {
            out.diff_error = Some("repository is not attached".to_owned());
            return out;
        };
        let started = Instant::now();
        match self.run_scope(w, row.id) {
            Ok(scope) => {
                out.changed_paths = u32::try_from(scope.changed.len()).unwrap_or(u32::MAX);
                out.head_moved = scope.head_moved;
                out.overlap_pending = scope.pending.iter().map(ToString::to_string).collect();
                if scope.pending.is_empty() {
                    out.auto_paths = u32::try_from(scope.auto.len()).unwrap_or(u32::MAX);
                    out.contested_paths = u32::try_from(scope.contested.len()).unwrap_or(u32::MAX);
                    out.contested_sample = scope
                        .contested
                        .iter()
                        .take(SAMPLE)
                        .map(|c| ContestedPath {
                            path: c.path.clone(),
                            reason: c.reason.clone(),
                        })
                        .collect();
                }
                let n = i64::from(out.changed_paths);
                if let Err(e) = self
                    .with_store(|s| runs::set_changed_paths(s.conn(), row.id, n).map_err(internal))
                {
                    tracing::warn!(error = %e.message, "could not store a run's changed-path count");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e.message, "could not compute what a run changed");
                out.diff_error = Some(e.message);
            }
        }
        out.diff_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        out
    }

    // ---- reconciliation --------------------------------------------------------------------

    /// Turn every stale `running` run (of one repository, or of all) into `abandoned`.
    ///
    /// Triggers, none of them the burst thread: daemon start, `run_begin`, and the readers that
    /// need a run's end (`restore_plan`, `restore_apply`, `intent_get`, `run_scope`). Idempotent.
    /// Returns how many runs were abandoned.
    pub fn reconcile_stale_runs(&self, repo: Option<RepoId>) -> RpcResult<usize> {
        let now = Micros::now();
        let attached: Vec<(RepoId, Decision)> = self
            .repos
            .lock()
            .map_err(|_| internal("repos lock"))?
            .values()
            .map(|w| (w.repo_id, self.sync_gate.decide(w)))
            .collect();
        let skip = ending_ids();
        let done = self.with_store(|s| {
            let tx = s.conn().unchecked_transaction().map_err(internal)?;
            let done =
                runs::reconcile_stale(&tx, repo, now, stale_for(repo), &skip).map_err(internal)?;
            let mut enqueued = 0u32;
            for r in &done {
                let decision = self.decision_in(
                    &tx,
                    attached
                        .iter()
                        .find(|(id, _)| *id == r.repo)
                        .map(|(_, d)| *d),
                    r.repo,
                )?;
                enqueued += sync_gate::write(
                    &tx,
                    decision,
                    r.repo,
                    engram_core::OutboxKind::Intent,
                    &r.id.to_string(),
                    now,
                )
                .map_err(internal)?;
            }
            tx.commit().map_err(internal)?;
            self.sync_gate.note_enqueued(u64::from(enqueued));
            Ok(done)
        })?;
        Ok(done.len())
    }

    /// [`Engine::reconcile_stale_runs`] where a failure must not fail the caller.
    pub(in crate::engine) fn reconcile_quietly(&self, repo: Option<RepoId>) {
        if let Err(e) = self.reconcile_stale_runs(repo) {
            tracing::warn!(error = %e.message, "could not reconcile stale runs");
        }
    }

    // ---- helpers ---------------------------------------------------------------------------

    /// The repository row's root and watch state.
    fn repo_root_of(&self, repo: RepoId) -> RpcResult<(String, String)> {
        self.with_store(|s| {
            s.conn()
                .query_row(
                    "SELECT root_path, watch_state FROM repo WHERE id = ?1",
                    rusqlite::params![repo],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|_| not_found("the repository of this run is not recorded"))
        })
    }

    /// The run's repository as an attached worktree: from memory, or re-attached when the daemon
    /// restarted and the row says `active`. `None` for a repository the user detached.
    fn watched_for_end(self: &Arc<Self>, root: &str, watch_state: &str) -> Option<Arc<Watched>> {
        if let Ok(w) = self.resolve(Some(root)) {
            return Some(w);
        }
        if watch_state == "active" && self.attach(root).is_ok() {
            return self.resolve(Some(root)).ok();
        }
        None
    }

    /// The sync decision for a repository that is attached right now. Read before the store lock
    /// is taken: the `repos` lock is never held while the store lock is.
    fn attached_decision(&self, repo: RepoId) -> RpcResult<Option<Decision>> {
        Ok(self
            .repos
            .lock()
            .map_err(|_| internal("repos lock"))?
            .values()
            .find(|w| w.repo_id == repo)
            .map(|w| self.sync_gate.decide(w)))
    }

    /// The decision to apply inside an open transaction. A repository that is not attached has no
    /// `Watched`: its opt-in is read from SQL, which an RPC thread may do.
    fn decision_in(
        &self,
        tx: &rusqlite::Connection,
        attached: Option<Decision>,
        repo: RepoId,
    ) -> RpcResult<Decision> {
        match attached {
            Some(d) => Ok(d),
            None if self.sync_gate.is_client() => Ok(self
                .sync_gate
                .decide_for(engram_store::sync_config::is_enabled(tx, repo).map_err(internal)?)),
            None => Ok(Decision::Skip),
        }
    }

    /// Whether `id` names a supervised run. `intent_end` uses it to refuse closing one.
    pub(in crate::engine) fn is_run(&self, id: IntentId) -> RpcResult<bool> {
        self.with_store(|s| Ok(runs::get(s.conn(), id).map_err(internal)?.is_some()))
    }
}

#[cfg(test)]
pub(in crate::engine) mod test_stale {
    use super::{Micros, Mutex, PoisonError, RepoId};

    static STALE: Mutex<Vec<(RepoId, Micros)>> = Mutex::new(Vec::new());

    /// Removes the override when dropped.
    pub struct Installed(RepoId);

    impl Drop for Installed {
        fn drop(&mut self) {
            STALE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(id, _)| *id != self.0);
        }
    }

    pub fn install(repo: RepoId, stale: Micros) -> Installed {
        STALE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((repo, stale));
        Installed(repo)
    }

    pub fn lookup(repo: RepoId) -> Option<Micros> {
        STALE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(id, _)| *id == repo)
            .map(|(_, s)| *s)
    }
}
