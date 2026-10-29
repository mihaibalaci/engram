//! The daemon's state and request handling.
//!
//! # Concurrency: the mutex *is* the single-writer invariant
//!
//! `docs/DESIGN-PHASE1.md` §11 specified a Tokio runtime with an actor per worktree. The
//! implementation went with OS threads and a mutex instead, and the reason is worth recording:
//! SQLite has exactly one writer, and every crate below this one is synchronous
//! (`rusqlite`, `gix`, `notify`). An async runtime would mean `spawn_blocking` around
//! essentially every operation, which is the same serialization with more machinery and a
//! harder failure mode to reason about. A mutex around the store makes the invariant explicit
//! rather than emergent.
//!
//! What matters is what the lock does *not* cover. Hashing files and building trees — the
//! expensive part, seconds on a cold scan — happens on a repo's own thread with the lock
//! released. The lock is taken only to write rows, which is milliseconds. A watcher thread
//! doing a full rescan therefore cannot block `engram list`.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use engram_core::{
    Attribution, IntentId, IntentSource, Micros, NoticeKind, RepoId, RestoreRequester, SnapshotId,
    SnapshotKind,
};
use engram_git::snapshot::{CaptureContext, Snapshotter};
use engram_git::{RelPath, Worktree};
use engram_rpc::{
    Call, DiffFile, DiffResult, DoctorCheck, DoctorResult, ErrorKind, IntentDetail, IntentPage,
    IntentSummary, PathChange, PlanResult, PolicyResult, RepoInfo, Response, RestoreResult,
    RpcError, SnapshotInfo,
};
use engram_store::Store;
use engram_watch::policy::{Policy, PolicyConfig};

use crate::repo::{RepoThread, Watched};
use crate::sync_gate::{self, Decision, SyncGate};

mod runs;
use runs::{RunBeginArgs, empty_run_restore, enrich_intents, run_restore_refusal};

pub type RpcResult<T> = Result<T, RpcError>;

pub fn refused(msg: impl Into<String>) -> RpcError {
    RpcError {
        kind: ErrorKind::Refused,
        message: msg.into(),
    }
}
pub fn not_found(msg: impl Into<String>) -> RpcError {
    RpcError {
        kind: ErrorKind::NotFound,
        message: msg.into(),
    }
}
pub fn invalid(msg: impl Into<String>) -> RpcError {
    RpcError {
        kind: ErrorKind::InvalidArgument,
        message: msg.into(),
    }
}
/// Short form of a ULID for an error message: enough to identify, short enough to retype.
///
/// ULIDs sort in creation order, so the characters that distinguish recent ids are at the end.
#[must_use]
pub fn short_id(id: &str) -> &str {
    if id.len() <= 8 {
        id
    } else {
        &id[id.len() - 8..]
    }
}

pub fn internal(msg: impl std::fmt::Display) -> RpcError {
    RpcError {
        kind: ErrorKind::Internal,
        message: msg.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Validation for the three views
//
// Per-endpoint maxima, not the timeline's `MAX_PAGE_LIMIT` — these answers are shaped quite
// differently from a page of intents. What *is* borrowed from `queries::clamp_limit` is its
// behaviour: a limit above the maximum is an error naming the maximum, never a silent clamp,
// because a client that asked for 10 000 and received 500 without being told has no way to know
// its answer is a page.
// ---------------------------------------------------------------------------

pub const COUPLING_DEFAULT_LIMIT: u32 = 500;
pub const COUPLING_MAX_LIMIT: u32 = 500;
pub const SYMBOLS_DEFAULT_LIMIT: u32 = 500;
pub const SYMBOLS_MAX_LIMIT: u32 = 5_000;
pub const HEALTH_DEFAULT_LIMIT: u32 = 50;
pub const HEALTH_MAX_LIMIT: u32 = 500;

/// History window, in days.
pub const DEFAULT_WINDOW_DAYS: u32 = 90;
/// Ten years. Beyond this the walk's own commit cap decides the answer anyway.
pub const MAX_WINDOW_DAYS: u32 = 3_650;

/// Byte ceilings on the string arguments, so an absurd one is refused before it reaches a query.
pub const MAX_PATH_ARG: usize = 512;
pub const MAX_SYMBOL_ARG: usize = 256;
pub const MAX_CURSOR_ARG: usize = 1_024;
pub const MAX_FOCUS_ARG: usize = 1_024;

/// The one sentence a malformed cursor gets, wherever it arrives from.
pub const MALFORMED_CURSOR: &str = "malformed cursor; omit it to start from the beginning";

/// Resolve a requested limit against a per-endpoint default and maximum.
fn view_limit(requested: Option<u32>, default: u32, max: u32) -> RpcResult<u32> {
    match requested {
        None | Some(0) => Ok(default),
        Some(n) if n > max => Err(invalid(format!(
            "limit of {n} is more than the maximum of {max} for this view"
        ))),
        Some(n) => Ok(n),
    }
}

/// Refuse a string argument longer than its ceiling, naming the ceiling.
fn bounded(value: &str, max: usize, what: &str) -> RpcResult<()> {
    if value.len() > max {
        return Err(invalid(format!(
            "{what} is {} bytes, more than the maximum of {max}",
            value.len()
        )));
    }
    Ok(())
}

fn parse_dep_kind(token: &str) -> RpcResult<engram_graph::manifests::DepKind> {
    use engram_graph::manifests::DepKind;
    match token {
        "runtime" => Ok(DepKind::Runtime),
        "dev" => Ok(DepKind::Dev),
        "build" => Ok(DepKind::Build),
        "optional" => Ok(DepKind::Optional),
        "peer" => Ok(DepKind::Peer),
        other => Err(invalid(format!(
            "unknown dependency kind {other}: expected one of runtime, dev, build, optional, peer"
        ))),
    }
}

fn symbol_kind_tokens() -> String {
    engram_graph::symbols::Kind::ALL
        .iter()
        .map(|k| k.wire())
        .collect::<Vec<_>>()
        .join(", ")
}

fn lens_tokens() -> String {
    engram_graph::Dimension::ALL
        .iter()
        .map(|d| d.token())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve `lens` against the dimension that accepts it (§12).
///
/// `lens` names a component of the composite, and the hotspots dimension is the only one that
/// publishes a composite. Quietly dropping it elsewhere would be a parameter accepted and
/// ignored, which is a lie to the caller. A free function rather than a block inside
/// `health_report`, because the rule is worth a test and the method around it needs a resolved
/// repository before it reaches this point.
fn parse_lens(
    dimension: crate::views::health::HealthDimension,
    lens: Option<&str>,
) -> RpcResult<Option<engram_graph::Dimension>> {
    use crate::views::health::HealthDimension;

    match lens {
        None => Ok(None),
        Some(token) if dimension != HealthDimension::Hotspots => Err(invalid(format!(
            "lens {token} applies to the hotspots dimension only: it names a component of the \
             composite score, and hotspots is the only dimension that publishes one"
        ))),
        Some(token) => {
            let covered = engram_graph::Dimensions::all();
            if !covered.covers(token) {
                return Err(invalid(format!(
                    "unknown lens {token}: expected one of {}",
                    lens_tokens()
                )));
            }
            Ok(engram_graph::Dimension::parse(token))
        }
    }
}

/// Refuse `window` on the dimension that walks no history (M4).
///
/// The window bounds the git walk, and `dead_code` walks none (design parameter table), so a
/// window there would be accepted and ignored. Same rule as [`parse_lens`].
fn check_window(
    dimension: crate::views::health::HealthDimension,
    window_days: Option<u32>,
) -> RpcResult<()> {
    use crate::views::health::HealthDimension;
    if dimension == HealthDimension::DeadCode && window_days.is_some() {
        return Err(invalid(
            "window applies to hotspots, ownership and trend, which walk git history; dead_code \
             walks none",
        ));
    }
    Ok(())
}

/// Refuse `limit` on the dimension it cannot change (M4).
///
/// Trend is always twelve weekly buckets (design §13), so a row limit has nothing to bound.
fn check_limit(
    dimension: crate::views::health::HealthDimension,
    limit: Option<u32>,
) -> RpcResult<()> {
    use crate::views::health::HealthDimension;
    if dimension == HealthDimension::Trend && limit.is_some() {
        return Err(invalid(
            "limit does not apply to trend, which always returns 12 weekly buckets",
        ));
    }
    Ok(())
}

/// The BFS depth a graph request uses, or a refusal where it would change nothing (M4).
///
/// Depth bounds the walk out from a start node, and only the file level with a `file:` or
/// `sym:` focus has one in its node set (design K-1): the repo, module and symbol node sets are
/// fixed by containment, and an unfocused or `mod:`-focused file level lists its scope whole.
/// So it is `Some` exactly there (the default when omitted), `None` elsewhere when omitted, and
/// refused elsewhere when given.
fn graph_depth(
    level: engram_graph::Level,
    focus: Option<&engram_graph::NodeId>,
    depth: Option<u32>,
) -> RpcResult<Option<u32>> {
    use crate::views::graph::{DEFAULT_DEPTH, MAX_DEPTH};
    use engram_graph::{Level, NodeId};
    let walks =
        level == Level::File && matches!(focus, Some(NodeId::File(_) | NodeId::Symbol { .. }));
    match depth {
        Some(d) if !walks => Err(invalid(format!(
            "depth {d} applies only at the file level with a file: or sym: focus, where it bounds \
             the walk out from that file"
        ))),
        Some(d) if d > MAX_DEPTH => Err(invalid(format!(
            "depth {d} is more than the maximum of {MAX_DEPTH}"
        ))),
        Some(d) => Ok(Some(d)),
        None if walks => Ok(Some(DEFAULT_DEPTH)),
        None => Ok(None),
    }
}

/// Longest `repo.watch_error` kept, in bytes. The reason is a one-line display text; this bounds
/// what an odd filesystem error can put in the index and on every `status`.
pub const MAX_WATCH_ERROR: usize = 512;

/// Shared daemon state.
pub struct Engine {
    store: Mutex<Store>,
    repos: Mutex<HashMap<PathBuf, Arc<Watched>>>,
    threads: Mutex<Vec<RepoThread>>,
    pub shutdown: AtomicBool,
    /// Held for the whole of [`Engine::attach`]. Two attaches of one root could otherwise both
    /// pass the `lookup` check and start two watch threads for it; `engram init` racing the
    /// re-attach thread at start makes that likely rather than theoretical.
    attach_lock: Mutex<()>,
    /// Roots recorded as attached that the re-attach thread has not reached yet, so `status`
    /// can say "re-attaching" instead of showing nothing (R-FX-1.2).
    reattaching: Mutex<BTreeSet<PathBuf>>,
    /// Whether events are written to the sync outbox. Two atomics, read on every capture.
    pub sync_gate: SyncGate,
    /// The sync thread's handle and wake-up channel. Never touched on a capture path.
    pub sync: crate::sync::SyncState,
}

impl Engine {
    pub fn new(store: Store) -> Arc<Self> {
        let sync_gate = load_sync_gate(&store);
        Arc::new(Self {
            store: Mutex::new(store),
            repos: Mutex::new(HashMap::new()),
            threads: Mutex::new(Vec::new()),
            shutdown: AtomicBool::new(false),
            attach_lock: Mutex::new(()),
            reattaching: Mutex::new(BTreeSet::new()),
            sync_gate,
            sync: crate::sync::SyncState::new(),
        })
    }

    /// Every attached repository, with the `repos` lock released before returning.
    pub fn watched_list(&self) -> Vec<Arc<Watched>> {
        self.repos
            .lock()
            .map(|r| r.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Turn one repository's sync gate on or off, if it is attached.
    pub fn set_repo_sync_enabled(&self, repo: RepoId, enabled: bool) {
        if let Ok(repos) = self.repos.lock() {
            for w in repos.values().filter(|w| w.repo_id == repo) {
                w.set_sync_enabled(enabled);
            }
        }
    }

    /// Run a closure with the writer connection held.
    ///
    /// Every database access goes through here, and the closure should do nothing but database
    /// work — see the module note on what the lock deliberately does not cover.
    pub fn with_store<T>(&self, f: impl FnOnce(&Store) -> RpcResult<T>) -> RpcResult<T> {
        let guard = self
            .store
            .lock()
            .map_err(|_| internal("store lock poisoned"))?;
        f(&guard)
    }

    /// How many worktrees are being watched.
    ///
    /// Drives the idle timeout: a daemon watching something is never idle, because somebody is
    /// relying on it to capture their edits.
    #[must_use]
    pub fn attached_count(&self) -> usize {
        // A repository still waiting to be re-attached counts: it is about to be watched, and an
        // idle exit in between would forget it again until the next start.
        let watching = self.repos.lock().map(|r| r.len()).unwrap_or(0);
        watching + self.reattaching.lock().map(|r| r.len()).unwrap_or(0)
    }

    /// Stop every watch thread and wait for them.
    ///
    /// Joined rather than abandoned: a watch thread mid-snapshot holds the store lock, and
    /// exiting the process under it would leave a half-written burst behind.
    pub fn shutdown_watchers(&self) {
        if let Ok(mut repos) = self.repos.lock() {
            for w in repos.values() {
                w.stop();
            }
            repos.clear();
        }
        let threads = match self.threads.lock() {
            Ok(mut g) => std::mem::take(&mut *g),
            Err(_) => return,
        };
        for t in threads {
            t.join();
        }
    }

    pub fn dispatch(self: &Arc<Self>, call: Call) -> RpcResult<Response> {
        match call {
            Call::RepoAttach { path } => self.attach(&path).map(Response::Attached),
            Call::RepoDetach { path } => self.detach(&path).map(|()| Response::Detached),
            Call::RepoStatus { path } => self.status(path.as_deref()).map(Response::Status),

            Call::IntentBegin {
                path,
                title,
                body,
                agent,
                source,
            } => self
                .intent_begin(
                    path.as_deref(),
                    &title,
                    body.as_deref(),
                    agent.as_deref(),
                    source.as_deref(),
                )
                .map(Response::Intent),
            Call::IntentEnd { intent_id, outcome } => self
                .intent_end(&intent_id, &outcome)
                .map(|()| Response::Done),
            Call::IntentList {
                path,
                limit,
                cursor,
            } => self
                .intent_list(path.as_deref(), limit, cursor.as_deref())
                .map(Response::Intents),
            Call::IntentGet { id } => self.intent_get(&id).map(Response::Intent),

            Call::SnapshotCheckpoint {
                path,
                intent_id,
                label,
            } => self
                .checkpoint(path.as_deref(), intent_id.as_deref(), label.as_deref())
                .map(Response::Snapshot),
            Call::SnapshotList { path, limit } => self
                .snapshot_list(path.as_deref(), limit)
                .map(Response::Snapshots),
            Call::SnapshotDiff {
                path,
                id,
                vs,
                path_filter,
                stat,
            } => self
                .diff(
                    path.as_deref(),
                    &id,
                    vs.as_deref(),
                    path_filter.as_deref(),
                    stat,
                )
                .map(Response::Diff),
            Call::SnapshotPin { path, id, pinned } => self
                .pin(path.as_deref(), &id, pinned)
                .map(Response::Snapshot),

            Call::RestorePlan {
                path,
                id,
                before,
                paths,
            } => self
                .restore_plan(path.as_deref(), &id, before, &paths)
                .map(Response::Plan),
            Call::RestoreApply {
                path,
                id,
                before,
                paths,
                force,
                requested_by,
            } => self
                .restore_apply(
                    path.as_deref(),
                    &id,
                    before,
                    &paths,
                    force,
                    requested_by.unwrap_or(RestoreRequester::Cli),
                )
                .map(Response::Restored),
            Call::RestoreUndo { path } => self.undo(path.as_deref()).map(Response::Restored),
            Call::RestoreRedo { path } => self.redo(path.as_deref()).map(Response::Restored),

            Call::GcRun {
                path,
                dry_run,
                keep_days,
                thin_days,
                max_snapshots,
            } => self
                .gc(
                    path.as_deref(),
                    dry_run,
                    keep_days,
                    thin_days,
                    max_snapshots,
                )
                .map(Response::Gc),

            Call::AdapterSync { path } => {
                self.adapter_sync(path.as_deref()).map(Response::Adapters)
            }

            Call::BlastRadius {
                path,
                id,
                paths,
                limit,
            } => self
                .blast_radius(path.as_deref(), id.as_deref(), &paths, limit)
                .map(Response::Blast),

            // The three views. Every arm validates in its method and composes in `views::*`;
            // none of them writes anything.
            Call::ArchMap { path, scope, limit } => self
                .arch_map(path.as_deref(), scope.as_deref(), limit)
                .map(Response::ArchMap),
            Call::ArchCoupling { path, limit } => self
                .arch_coupling(path.as_deref(), limit)
                .map(Response::ArchCoupling),
            Call::ArchDeps {
                path,
                kind,
                manifest,
            } => self
                .arch_deps(path.as_deref(), kind.as_deref(), manifest.as_deref())
                .map(Response::ArchDeps),
            Call::ArchSymbols {
                path,
                kind,
                file,
                symbol,
                limit,
                cursor,
            } => self
                .arch_symbols(
                    path.as_deref(),
                    kind.as_deref(),
                    file.as_deref(),
                    symbol.as_deref(),
                    limit,
                    cursor.as_deref(),
                )
                .map(Response::ArchSymbols),
            Call::HealthReport {
                path,
                dimension,
                window_days,
                lens,
                limit,
            } => self
                .health_report(
                    path.as_deref(),
                    dimension.as_deref(),
                    window_days,
                    lens.as_deref(),
                    limit,
                )
                .map(|r| Response::Health(Box::new(r))),
            Call::GraphLevel {
                path,
                level,
                focus,
                depth,
                limit,
                cursor,
            } => self
                .graph_level(
                    path.as_deref(),
                    level.as_deref(),
                    focus.as_deref(),
                    depth,
                    limit,
                    cursor.as_deref(),
                )
                .map(Response::Graph),

            Call::NoticeList { path, consume } => self
                .notice_list(path.as_deref(), consume)
                .map(Response::Notices),
            Call::NoticeAck { ids } => self.notice_ack(&ids).map(|()| Response::Done),

            Call::PolicyExplain { path, target } => self
                .policy_explain(path.as_deref(), &target)
                .map(Response::Policy),
            Call::DoctorRun { path } => {
                let mut result = self.doctor(path.as_deref())?;
                // Client mode only: in local mode this adds nothing.
                result.checks.extend(crate::sync::rpc::doctor_checks(self)?);
                Ok(Response::Doctor(result))
            }

            Call::SyncLoginStart {
                server_url,
                device_name,
                ca_bundle,
            } => crate::sync::rpc::login_start(
                self,
                &server_url,
                device_name.as_deref(),
                ca_bundle.as_deref(),
            )
            .map(Response::SyncLogin),
            Call::SyncLoginPoll => crate::sync::rpc::login_poll(self).map(Response::SyncPoll),
            Call::SyncLogout => crate::sync::rpc::logout(self).map(Response::SyncCleared),
            Call::SyncEnable {
                path,
                prompts,
                display_name,
            } => crate::sync::rpc::enable(
                self,
                path.as_deref(),
                prompts.as_deref(),
                display_name.as_deref(),
            )
            .map(Response::SyncRepo),
            Call::SyncDisable { path } => {
                crate::sync::rpc::disable(self, path.as_deref()).map(Response::SyncRepo)
            }
            Call::SyncPrompts { path, prompts } => {
                crate::sync::rpc::set_prompts(self, path.as_deref(), &prompts)
                    .map(Response::SyncRepo)
            }
            Call::SyncStatus => crate::sync::rpc::status(self).map(Response::SyncStatus),
            Call::SyncDeadLetters => {
                crate::sync::rpc::dead_letters(self).map(Response::SyncDeadLetters)
            }
            Call::SyncClearDead => crate::sync::rpc::clear_dead(self).map(Response::SyncCleared),
            Call::RunBegin {
                path,
                cwd,
                label,
                agent,
                argv0,
                argc,
                args,
                pid,
            } => self
                .run_begin(RunBeginArgs {
                    path,
                    cwd,
                    label,
                    agent,
                    argv0,
                    argc,
                    args,
                    pid,
                })
                .map(Response::RunStarted),
            Call::RunHeartbeat { run_id } => self.run_heartbeat(&run_id).map(|()| Response::Done),
            Call::RunEnd {
                run_id,
                exited_at,
                exit,
            } => self
                .run_end(&run_id, exited_at, exit)
                .map(Response::RunEnded),
            Call::RunArgs { id } => self.run_args(&id).map(Response::RunArgs),
            Call::SessionList { path, limit } => self
                .session_list(path.as_deref(), limit)
                .map(Response::Sessions),
            Call::SessionPrompts {
                path,
                session,
                limit,
                files_cap,
                from,
            } => self
                .session_prompts(path.as_deref(), &session, limit, files_cap, from.as_deref())
                .map(Response::SessionView),
            Call::Shutdown => {
                self.shutdown.store(true, Ordering::SeqCst);
                Ok(Response::Done)
            }
        }
    }

    // -----------------------------------------------------------------------
    // repositories
    // -----------------------------------------------------------------------

    /// Attach a worktree, starting its watcher. Idempotent.
    pub fn attach(self: &Arc<Self>, path: &str) -> RpcResult<RepoInfo> {
        let worktree = Worktree::discover(path).map_err(|e| invalid(e.to_string()))?;
        worktree
            .check_supported()
            .map_err(|e| refused(e.to_string()))?;
        let _serial = self
            .attach_lock
            .lock()
            .map_err(|_| internal("attach lock"))?;
        self.attach_locked(&worktree, false)
    }

    /// The body of [`Engine::attach`], for a caller holding `attach_lock`.
    ///
    /// `reattach` marks the journal row as the daemon's own re-attach at start rather than an
    /// `engram init`; everything else, the boundary snapshot included, is the same code path
    /// (R-FX-1.5).
    fn attach_locked(self: &Arc<Self>, worktree: &Worktree, reattach: bool) -> RpcResult<RepoInfo> {
        let root = worktree.root().to_path_buf();

        if let Some(existing) = self.lookup(&root)? {
            return self.repo_info(&existing);
        }

        let git_dir = worktree.git_dir().to_path_buf();
        let repo_id = self.upsert_repo_row(&root, &git_dir, worktree)?;

        let policy = Policy::new(
            PolicyConfig::default(),
            &root,
            &git_dir,
            tracked_paths(worktree),
        );

        let watched = Arc::new(Watched::new(repo_id, root.clone(), git_dir, policy));
        // Before the boundary snapshot, so an opted-in repository's boundary is enqueued like
        // every later event (design §4.1).
        let opted_in = self.with_store(|s| {
            engram_store::sync_config::is_enabled(s.conn(), repo_id).map_err(internal)
        })?;
        watched.set_sync_enabled(opted_in);

        // A boundary snapshot on attach. This is the state `restore --before` targets for the
        // very first intent, so without it the first agent session has no restore point.
        let boundary = {
            let snapshotter = Snapshotter::new(worktree, watched.policy());
            let mut cache = watched.cache.lock().map_err(|_| internal("cache lock"))?;
            snapshotter
                .capture_full(
                    SnapshotKind::Boundary,
                    &CaptureContext {
                        subject: Some("boundary attach".into()),
                        ..Default::default()
                    },
                    &mut *cache,
                )
                .map_err(internal)?
        };
        self.record_snapshot(
            repo_id,
            &boundary,
            None,
            None,
            self.sync_gate.decide(&watched),
        )?;
        watched.set_last_tree(boundary.tree);

        self.repos
            .lock()
            .map_err(|_| internal("repos lock"))?
            .insert(root.clone(), watched.clone());

        let thread = RepoThread::spawn(self.clone(), watched.clone());
        self.threads
            .lock()
            .map_err(|_| internal("threads lock"))?
            .push(thread);

        // Wait for the watcher to actually be watching before reporting success. `engram init`
        // prints "Watching <path>", and that had better be true when it returns — otherwise edits
        // made in the next second are silently missed and `engram doctor` contradicts the message
        // the user just read. Bounded, because a watcher that cannot start must surface as a
        // not-watching repository rather than hanging the command.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !watched.is_running() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if !watched.is_running() {
            tracing::warn!(
                root = %root.display(),
                "attached, but the watcher did not start; edits will not be captured"
            );
        }

        let payload = if reattach {
            serde_json::json!({ "root": root.display().to_string(), "reattach": true }).to_string()
        } else {
            format!("{{\"root\":{:?}}}", root.display().to_string())
        };
        self.journal(Some(repo_id), "repo_attach", "daemon", None, &payload)?;
        self.repo_info(&watched)
    }

    /// Re-attach every repository recorded as attached, oldest first. Runs once, on the
    /// `engram-reattach` thread, after the socket is answering (design §2.1).
    ///
    /// A root that is gone, or is no longer a supported git worktree, keeps its row and history
    /// and is marked `error` with the reason, for `status` and `doctor` to show; `engram init`
    /// there clears it. Any other failure is logged and leaves the row `active`, so the next
    /// start tries again: that is the direction that never loses a watch.
    pub fn reattach_all(self: &Arc<Self>) {
        let roots = self.with_store(|s| {
            let mut stmt = s
                .conn()
                .prepare(
                    "SELECT root_path FROM repo WHERE watch_state = 'active' ORDER BY updated_at",
                )
                .map_err(internal)?;
            stmt.query_map([], |r| r.get::<_, String>(0))
                .map_err(internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(internal)
        });
        let roots: Vec<PathBuf> = match roots {
            Ok(r) => r.into_iter().map(PathBuf::from).collect(),
            Err(e) => {
                tracing::warn!(error = %e.message, "could not read the repositories to re-attach");
                return;
            }
        };
        if roots.is_empty() {
            return;
        }
        tracing::info!(
            count = roots.len(),
            "re-attaching repositories recorded as attached"
        );
        if let Ok(mut pending) = self.reattaching.lock() {
            pending.extend(roots.iter().cloned());
        }
        for root in &roots {
            // Stop between repositories, never inside one: a shutdown waits for at most the
            // boundary snapshot in progress.
            if self.shutdown.load(Ordering::SeqCst) {
                break;
            }
            self.reattach_one(root);
            if let Ok(mut pending) = self.reattaching.lock() {
                pending.remove(root);
            }
        }
        if let Ok(mut pending) = self.reattaching.lock() {
            pending.clear();
        }
    }

    fn reattach_one(self: &Arc<Self>, root: &Path) {
        let Ok(_serial) = self.attach_lock.lock() else {
            return;
        };
        // Detached while it waited its turn: `detach` took it out of the set under this lock.
        if !self.reattaching.lock().is_ok_and(|p| p.contains(root)) {
            return;
        }
        let shown = root.display().to_string();
        let worktree = match Worktree::discover(&shown) {
            Ok(w) => w,
            Err(e) => return self.mark_watch_error(root, &e.to_string()),
        };
        if let Err(e) = worktree.check_supported() {
            return self.mark_watch_error(root, &e.to_string());
        }
        // Discovery walks upwards, so a removed repository nested in another one would otherwise
        // quietly re-attach as its parent.
        if worktree.root() != root {
            return self.mark_watch_error(
                root,
                &format!(
                    "no longer the root of a git worktree (the nearest one is {})",
                    worktree.root().display()
                ),
            );
        }
        match self.attach_locked(&worktree, true) {
            Ok(info) => tracing::info!(root = %shown, watching = info.watching, "re-attached"),
            Err(e) => tracing::warn!(
                root = %shown,
                error = %e.message,
                "could not re-attach; it stays recorded as attached and is retried at the next start"
            ),
        }
    }

    /// Record why a recorded root could not be re-attached (R-FX-1.3). The row is kept.
    fn mark_watch_error(&self, root: &Path, reason: &str) {
        let reason = truncate_on_char(reason, MAX_WATCH_ERROR);
        tracing::warn!(
            root = %root.display(),
            reason,
            "could not re-attach a repository recorded as attached"
        );
        let result = self.with_store(|s| {
            s.conn()
                .execute(
                    "UPDATE repo SET watch_state = 'error', watch_error = ?2, updated_at = ?3
                      WHERE root_path = ?1 AND watch_state = 'active'",
                    rusqlite::params![root.display().to_string(), reason, Micros::now()],
                )
                .map_err(internal)
        });
        if let Err(e) = result {
            tracing::warn!(error = %e.message, "could not record the re-attach error");
        }
    }

    fn detach(&self, path: &str) -> RpcResult<()> {
        // A root whose directory is gone cannot be canonicalised, and that is exactly the
        // repository `doctor` tells the user to detach, so the recorded path is matched as given.
        let (root, resolved) = match canonical(path) {
            Ok(root) => (root, None),
            Err(e) => (PathBuf::from(path), Some(e)),
        };
        // Serialised with attach, so a detach cannot land between the re-attach thread's check
        // and its attach, and neither can be lost.
        let _serial = self
            .attach_lock
            .lock()
            .map_err(|_| internal("attach lock"))?;
        let removed = self
            .repos
            .lock()
            .map_err(|_| internal("repos lock"))?
            .remove(&root);
        let pending = self
            .reattaching
            .lock()
            .map_err(|_| internal("reattaching lock"))?
            .remove(&root);
        if let Some(w) = removed {
            w.stop();
            return self.persist_detach(w.repo_id);
        }
        // Recorded but not watched: still waiting to be re-attached, or re-attaching failed.
        let recorded: Option<RepoId> = self.with_store(|s| {
            s.conn()
                .query_row(
                    "SELECT id FROM repo
                      WHERE root_path = ?1
                        AND (watch_state = 'error' OR (?2 AND watch_state = 'active'))",
                    rusqlite::params![root.display().to_string(), pending],
                    |r| r.get(0),
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    e => Err(internal(e)),
                })
        })?;
        match (recorded, resolved) {
            (Some(id), _) => self.persist_detach(id),
            (None, Some(e)) => Err(e),
            (None, None) => Err(not_found(format!("{} is not attached", root.display()))),
        }
    }

    /// `watch_state = 'detached'` and the `repo_detach` journal row, in one transaction, so a
    /// restart can never see one without the other (design §2.1).
    fn persist_detach(&self, repo: RepoId) -> RpcResult<()> {
        self.with_store(|s| {
            let tx = s.conn().unchecked_transaction().map_err(internal)?;
            tx.execute(
                "UPDATE repo SET watch_state = 'detached', watch_error = NULL, updated_at = ?2
                  WHERE id = ?1",
                rusqlite::params![repo, Micros::now()],
            )
            .map_err(internal)?;
            tx.execute(
                "INSERT INTO journal(repo_id, at, op, actor, subject_id, payload_json)
                 VALUES (?1, ?2, 'repo_detach', 'cli', NULL, '{}')",
                rusqlite::params![repo, Micros::now()],
            )
            .map_err(internal)?;
            tx.commit().map_err(internal)
        })
    }

    fn status(&self, path: Option<&str>) -> RpcResult<Vec<RepoInfo>> {
        let filter = path.map(canonical).transpose()?;
        let selected = |root: &Path| filter.as_ref().is_none_or(|f| f.starts_with(root));

        let repos = self.repos.lock().map_err(|_| internal("repos lock"))?;
        let watched: Vec<Arc<Watched>> = repos
            .iter()
            .filter(|(k, _)| selected(k))
            .map(|(_, v)| v.clone())
            .collect();
        let in_memory: BTreeSet<PathBuf> = repos.keys().cloned().collect();
        drop(repos);
        let pending: Vec<PathBuf> = self
            .reattaching
            .lock()
            .map_err(|_| internal("reattaching lock"))?
            .iter()
            .filter(|r| selected(r) && !in_memory.contains(*r))
            .cloned()
            .collect();

        let mut out = watched
            .iter()
            .map(|w| self.repo_info(w))
            .collect::<RpcResult<Vec<_>>>()?;
        for (id, root, error) in self.recorded_not_watched(&pending)? {
            if !selected(Path::new(&root)) || in_memory.contains(Path::new(&root)) {
                continue;
            }
            let (snapshots, intents, needs_full_scan) = self.repo_counts(id)?;
            out.push(RepoInfo {
                repo_id: id.to_string(),
                root,
                watching: false,
                head_ref: None,
                head: None,
                repo_state: "unknown".into(),
                snapshots,
                intents,
                needs_full_scan,
                state: if error.is_some() {
                    engram_rpc::repo_state::ERROR
                } else {
                    engram_rpc::repo_state::REATTACHING
                }
                .into(),
                error,
            });
        }
        Ok(out)
    }

    /// Rows recorded as attached that no watch thread is serving: those in `pending` (waiting to
    /// be re-attached, error `None`) and every `error` row (error `Some(reason)`).
    fn recorded_not_watched(
        &self,
        pending: &[PathBuf],
    ) -> RpcResult<Vec<(RepoId, String, Option<String>)>> {
        self.with_store(|s| {
            let mut out = Vec::new();
            let mut stmt = s
                .conn()
                .prepare(
                    "SELECT id, root_path, COALESCE(watch_error, 'unknown error') FROM repo
                      WHERE watch_state = 'error' ORDER BY root_path",
                )
                .map_err(internal)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, Some(r.get(2)?))))
                .map_err(internal)?;
            for row in rows {
                out.push(row.map_err(internal)?);
            }
            for root in pending {
                let id: Option<RepoId> = s
                    .conn()
                    .query_row(
                        "SELECT id FROM repo WHERE root_path = ?1 AND watch_state = 'active'",
                        rusqlite::params![root.display().to_string()],
                        |r| r.get(0),
                    )
                    .ok();
                if let Some(id) = id {
                    out.push((id, root.display().to_string(), None));
                }
            }
            Ok(out)
        })
    }

    /// Resolve the repository a command applies to.
    ///
    /// Defaults to the only attached repository when there is exactly one, which is the common
    /// case and saves typing. With several attached, ambiguity is an error rather than a guess:
    /// picking the wrong repository for a restore would be unforgivable.
    pub fn resolve(&self, path: Option<&str>) -> RpcResult<Arc<Watched>> {
        let repos = self.repos.lock().map_err(|_| internal("repos lock"))?;
        if let Some(p) = path {
            let root = canonical(p)?;
            if let Some(w) = repos
                .iter()
                .filter(|(k, _)| root.starts_with(k.as_path()))
                // Deepest match wins, so a linked worktree inside another repo resolves to itself.
                .max_by_key(|(k, _)| k.components().count())
                .map(|(_, v)| v.clone())
            {
                return Ok(w);
            }
            return Err(not_found(format!(
                "{} is not attached. Run `engram init` there first.",
                root.display()
            )));
        }
        match repos.len() {
            0 => Err(not_found(
                "no repository attached. Run `engram init` in a repository.",
            )),
            1 => Ok(repos.values().next().expect("len checked").clone()),
            _ => Err(invalid(format!(
                "{} repositories attached; say which one with --repo",
                repos.len()
            ))),
        }
    }

    fn lookup(&self, root: &Path) -> RpcResult<Option<Arc<Watched>>> {
        Ok(self
            .repos
            .lock()
            .map_err(|_| internal("repos lock"))?
            .get(root)
            .cloned())
    }

    fn repo_info(&self, w: &Watched) -> RpcResult<RepoInfo> {
        let worktree = w.open_worktree()?;
        let (snapshots, intents, needs_full_scan) = self.repo_counts(w.repo_id)?;
        let watching = w.is_running();

        Ok(RepoInfo {
            repo_id: w.repo_id.to_string(),
            root: w.root.display().to_string(),
            watching,
            head_ref: worktree.head_ref_name(),
            head: worktree.head_commit().map(|c| c.to_string()),
            repo_state: worktree.state().to_string(),
            snapshots,
            intents,
            needs_full_scan,
            state: if watching {
                engram_rpc::repo_state::WATCHING
            } else {
                engram_rpc::repo_state::NOT_WATCHING
            }
            .into(),
            error: None,
        })
    }

    /// Snapshots, intents, and whether a rescan is pending, for one repository row.
    fn repo_counts(&self, repo: RepoId) -> RpcResult<(u64, u64, bool)> {
        self.with_store(|s| {
            let c = s.conn();
            let snapshots: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM snapshot WHERE repo_id = ?1",
                    rusqlite::params![repo],
                    |r| r.get(0),
                )
                .map_err(internal)?;
            let intents: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM intent WHERE repo_id = ?1",
                    rusqlite::params![repo],
                    |r| r.get(0),
                )
                .map_err(internal)?;
            let needs: i64 = c
                .query_row(
                    "SELECT needs_full_scan FROM repo WHERE id = ?1",
                    rusqlite::params![repo],
                    |r| r.get(0),
                )
                .map_err(internal)?;
            Ok((snapshots.unsigned_abs(), intents.unsigned_abs(), needs == 1))
        })
    }

    fn upsert_repo_row(
        &self,
        root: &Path,
        git_dir: &Path,
        worktree: &Worktree,
    ) -> RpcResult<RepoId> {
        let now = Micros::now();
        self.with_store(|s| {
            let existing: Option<RepoId> = s
                .conn()
                .query_row(
                    "SELECT id FROM repo WHERE root_path = ?1",
                    rusqlite::params![root.display().to_string()],
                    |r| r.get(0),
                )
                .ok();
            if let Some(id) = existing {
                s.conn()
                    .execute(
                        "UPDATE repo SET watch_state = 'active', watch_error = NULL, updated_at = ?2
                          WHERE id = ?1",
                        rusqlite::params![id, now],
                    )
                    .map_err(internal)?;
                return Ok(id);
            }
            let id = RepoId::new();
            s.conn()
                .execute(
                    "INSERT INTO repo(id, root_path, git_dir, common_dir, object_hash, ref_backend,
                                      policy_json, policy_hash, needs_full_scan, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{\"tier\":\"tracked_plus_untracked\"}', 'v1', 0, ?7, ?7)",
                    rusqlite::params![
                        id,
                        root.display().to_string(),
                        git_dir.display().to_string(),
                        worktree.common_dir().display().to_string(),
                        if worktree.object_hash() == gix::hash::Kind::Sha1 { "sha1" } else { "sha256" },
                        worktree.ref_backend(),
                        now,
                    ],
                )
                .map_err(internal)?;
            Ok(id)
        })
    }

    // -----------------------------------------------------------------------
    // intents
    // -----------------------------------------------------------------------

    fn intent_begin(
        self: &Arc<Self>,
        path: Option<&str>,
        title: &str,
        body: Option<&str>,
        agent: Option<&str>,
        source: Option<&str>,
    ) -> RpcResult<IntentDetail> {
        if title.trim().is_empty() {
            return Err(invalid("an intent needs a title"));
        }
        let w = self.resolve(path)?;
        let source: IntentSource = source
            .unwrap_or("mcp")
            .parse()
            .map_err(|_| invalid("unknown intent source"))?;

        // Snapshot before the intent does anything. This is what `restore --before` targets,
        // so an intent without it cannot be undone and the UI must not offer to.
        let pre = self.capture(&w, SnapshotKind::PreIntent, None, Some(title), None)?;

        let id = IntentId::new();
        let now = Micros::now();
        let decision = self.sync_gate.decide(&w);
        let enqueued = self.with_store(|s| {
            // The intent row and its outbox reference commit together (AC-11).
            let tx = s.conn().unchecked_transaction().map_err(internal)?;
            tx.execute(
                "INSERT INTO intent(id, repo_id, title, body, source, agent, status,
                                    confidence, before_snapshot_id, started_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open', ?7, ?8, ?9, ?9)",
                rusqlite::params![
                    id,
                    w.repo_id,
                    title,
                    body,
                    source,
                    agent,
                    i64::from(if source == IntentSource::Mcp {
                        100u8
                    } else {
                        50u8
                    }),
                    pre.id,
                    now,
                ],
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
            Ok(n)
        })?;
        self.sync_gate.note_enqueued(u64::from(enqueued));

        w.set_open_intent(Some(id));
        self.journal(
            Some(w.repo_id),
            "intent_begin",
            source_actor(source),
            Some(&id.to_string()),
            &serde_json::json!({ "title": title, "agent": agent }).to_string(),
        )?;
        self.intent_get(&id.to_string())
    }

    fn intent_end(&self, intent_id: &str, outcome: &str) -> RpcResult<()> {
        let id: IntentId = intent_id
            .parse()
            .map_err(|_| invalid("malformed intent id"))?;
        let outcome: engram_core::IntentOutcome =
            outcome.parse().map_err(|_| invalid("unknown outcome"))?;
        if self.is_run(id)? {
            return Err(refused("a run is closed by its supervisor"));
        }
        let now = Micros::now();
        // The gate needs the intent's repository, and the `repos` lock is never held while the
        // store lock is taken: read the id, then find its `Watched`, then write (design §4.1).
        let repo: Option<RepoId> = self.with_store(|s| {
            use rusqlite::OptionalExtension;
            s.conn()
                .query_row(
                    "SELECT repo_id FROM intent WHERE id = ?1",
                    rusqlite::params![id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(internal)
        })?;
        let Some(repo) = repo else {
            return Err(not_found(format!("no open intent {intent_id}")));
        };
        let attached: Option<Decision> = self
            .repos
            .lock()
            .map_err(|_| internal("repos lock"))?
            .values()
            .find(|w| w.repo_id == repo)
            .map(|w| self.sync_gate.decide(w));
        let enqueued = self.with_store(|s| {
            let tx = s.conn().unchecked_transaction().map_err(internal)?;
            let changed = tx
                .execute(
                    "UPDATE intent SET status = 'closed', outcome = ?2, ended_at = ?3,
                                       updated_at = ?3
                     WHERE id = ?1 AND status = 'open'",
                    rusqlite::params![id, outcome, now],
                )
                .map_err(internal)?;
            if changed != 1 {
                // Already closed (or gone): nothing changed, so nothing is re-sent. Dropping
                // `tx` rolls back.
                return Ok(None);
            }
            // A repository that is not attached (detached, or still re-attaching) has no
            // `Watched`: its opt-in is read from SQL here, which this RPC thread may do.
            let decision = match attached {
                Some(d) => d,
                None if self.sync_gate.is_client() => self.sync_gate.decide_for(
                    engram_store::sync_config::is_enabled(&tx, repo).map_err(internal)?,
                ),
                None => Decision::Skip,
            };
            let n = sync_gate::write(
                &tx,
                decision,
                repo,
                engram_core::OutboxKind::Intent,
                &id.to_string(),
                now,
            )
            .map_err(internal)?;
            tx.commit().map_err(internal)?;
            Ok(Some(n))
        })?;
        let Some(enqueued) = enqueued else {
            return Err(not_found(format!("no open intent {intent_id}")));
        };
        self.sync_gate.note_enqueued(u64::from(enqueued));
        // Whichever repo it belonged to should stop attributing bursts to it.
        if let Ok(repos) = self.repos.lock() {
            for w in repos.values() {
                if w.open_intent() == Some(id) {
                    w.set_open_intent(None);
                }
            }
        }
        self.journal(None, "intent_end", "mcp", Some(intent_id), "{}")?;
        Ok(())
    }

    fn intent_list(
        &self,
        path: Option<&str>,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> RpcResult<IntentPage> {
        let w = self.resolve(path)?;
        let limit =
            engram_store::queries::clamp_limit(limit).map_err(|e| invalid(e.to_string()))?;
        let cursor = match cursor {
            Some(c) => Some(parse_cursor(c)?),
            None => None,
        };
        self.with_store(|s| {
            let page =
                engram_store::queries::intent_timeline(s.conn(), w.repo_id, cursor, Some(limit))
                    .map_err(internal)?;
            let mut intents: Vec<IntentSummary> = page.items.iter().map(summary_from).collect();
            enrich_intents(s.conn(), w.repo_id, &mut intents).map_err(internal)?;
            Ok(IntentPage {
                intents,
                next_cursor: page.next.map(|c| format!("{}:{}", c.started_at.0, c.id)),
            })
        })
    }

    fn intent_get(&self, id: &str) -> RpcResult<IntentDetail> {
        let intent: IntentId = id.parse().map_err(|_| invalid("malformed intent id"))?;
        // A run whose supervisor vanished is abandoned before it is read, so `show` agrees with
        // `restore`.
        if let Some(run) = self.run_row(intent)? {
            self.reconcile_quietly(Some(run.repo));
        }
        let mut detail = self.with_store(|s| {
            let c = s.conn();
            let (summary, body) = c
                .query_row(
                    "SELECT id, title, source, agent, status, confidence, started_at, ended_at,
                            before_snapshot_id, body,
                            (SELECT COUNT(*) FROM burst b WHERE b.intent_id = i.id),
                            (SELECT COUNT(DISTINCT fc.path) FROM burst b
                               JOIN file_change fc ON fc.burst_id = b.id WHERE b.intent_id = i.id),
                            (SELECT b.snapshot_id FROM burst b WHERE b.intent_id = i.id
                              AND b.snapshot_id IS NOT NULL ORDER BY b.opened_at DESC LIMIT 1)
                       FROM intent i WHERE id = ?1",
                    rusqlite::params![intent],
                    |r| {
                        Ok((
                            IntentSummary {
                                id: r.get::<_, String>(0)?,
                                title: r.get(1)?,
                                source: r.get(2)?,
                                agent: r.get(3)?,
                                status: r.get(4)?,
                                confidence: r.get(5)?,
                                started_at: r.get(6)?,
                                ended_at: r.get(7)?,
                                before_snapshot: r.get(8)?,
                                bursts: r.get(10)?,
                                files: r.get(11)?,
                                latest_snapshot: r.get(12)?,
                                kind: None,
                                in_run: None,
                                run_candidates: Vec::new(),
                            },
                            r.get::<_, Option<String>>(9)?,
                        ))
                    },
                )
                .map_err(|_| not_found(format!("no intent {id}")))?;

            let mut stmt = c
                .prepare(
                    "SELECT fc.path, fc.change_kind, fc.origin
                       FROM burst b JOIN file_change fc ON fc.burst_id = b.id
                      WHERE b.intent_id = ?1
                      GROUP BY fc.path ORDER BY fc.path",
                )
                .map_err(internal)?;
            let paths = stmt
                .query_map(rusqlite::params![intent], |r| {
                    Ok(PathChange {
                        path: r.get(0)?,
                        change: r.get(1)?,
                        origin: r.get(2)?,
                    })
                })
                .map_err(internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(internal)?;

            Ok(IntentDetail {
                summary,
                body,
                paths,
                run: None,
            })
        })?;
        self.add_run_info(&mut detail, intent)?;
        Ok(detail)
    }

    // -----------------------------------------------------------------------
    // snapshots
    // -----------------------------------------------------------------------

    /// Capture, with the expensive work done outside the store lock.
    /// Capture the working tree.
    ///
    /// # The three paths, and why the choice matters so much
    ///
    /// Measured on a synthetic 100k-file repository: a full scan costs **101 seconds**, an
    /// incremental capture of a 30-file burst **96 ms**, and re-committing an unchanged tree
    /// **microseconds**. An earlier version of this function called `capture_full`
    /// unconditionally — under a comment claiming otherwise — which made every burst on a large
    /// repository a 101-second stall and left the whole incremental machinery unused. That was the
    /// real performance defect, not the 96 ms the benchmark had been pointing at.
    ///
    /// - **`needs_rescan` set** → full scan. The watcher admitted it lost events, so the
    ///   incremental view cannot be trusted and has to be rebuilt from the filesystem.
    /// - **`changed` given** → incremental over exactly those paths. The burst path.
    /// - **neither** → re-commit the tree we already hold. Between rescans the daemon's tree *is*
    ///   its belief about the worktree, maintained by every burst since attach, so a checkpoint or
    ///   a pre-restore image needs no walk at all.
    ///
    /// The third case is what makes `engram checkpoint` and every restore usable on a large
    /// repository; previously each of them paid for a full scan. Its correctness is exactly the
    /// correctness of the incremental chain, which is why `fidelity` records which path was taken
    /// and why the rescan triggers in §4 exist.
    pub fn capture(
        &self,
        w: &Arc<Watched>,
        kind: SnapshotKind,
        intent: Option<IntentId>,
        title: Option<&str>,
        changed: Option<&std::collections::BTreeSet<RelPath>>,
    ) -> RpcResult<engram_git::Snapshot> {
        let worktree = w.open_worktree()?;
        let ctx = CaptureContext {
            intent_title: title.map(str::to_owned),
            intent_id: intent.map(|i| i.to_string()),
            agent: None,
            ..Default::default()
        };

        let base = w.last_tree();
        let must_rescan = w.needs_rescan() || base.is_none();

        // Everything the watcher has seen since the last capture, plus whatever the caller named.
        // Taken before the capture so a write arriving mid-capture is not lost — it lands in the
        // next set rather than being dropped between the two.
        let mut paths = w.take_dirty();
        if let Some(changed) = changed {
            paths.extend(changed.iter().map(|p| p.as_str().to_owned()));
        }
        let examine = engram_git::changed_set(paths.iter().map(String::as_str));

        let snapshot = {
            let snapshotter = Snapshotter::new(&worktree, w.policy());
            let mut cache = w.cache.lock().map_err(|_| internal("cache lock"))?;

            if must_rescan {
                // Also re-scan for secrets: a full rescan is exactly when a file that became
                // sensitive since first sight should be reconsidered.
                w.policy().reset_scan_memory();
                let snap = match snapshotter.capture_full(kind, &ctx, &mut *cache) {
                    Ok(snap) => snap,
                    Err(e) => {
                        drop(cache);
                        w.restore_dirty(paths);
                        return Err(internal(e));
                    }
                };
                w.clear_needs_rescan();
                snap
            } else {
                let base = base.expect("checked above");
                match snapshotter.capture_incremental(base, &examine, kind, &ctx, &mut *cache) {
                    Ok(snap) => snap,
                    Err(e) => {
                        // Put the paths back: a failed capture must not lose track of what changed,
                        // or the next snapshot would silently omit it.
                        drop(cache);
                        w.restore_dirty(paths);
                        return Err(internal(e));
                    }
                }
            }
        };

        // The `engram checkpoint -m` label, kept in the row so a synced snapshot can carry it
        // without reading the commit object (design §4).
        let note = match kind {
            SnapshotKind::Checkpoint | SnapshotKind::Manual => title,
            _ => None,
        };
        self.record_snapshot(w.repo_id, &snapshot, intent, note, self.sync_gate.decide(w))?;
        w.set_last_tree(snapshot.tree);
        Ok(snapshot)
    }

    /// Record a snapshot row, its omissions and (per `sync`) its outbox reference, in one
    /// transaction. `note` is the checkpoint label; `sync` is the caller's gate decision,
    /// taken before this call from the `Watched` it holds.
    pub fn record_snapshot(
        &self,
        repo: RepoId,
        snap: &engram_git::Snapshot,
        intent: Option<IntentId>,
        note: Option<&str>,
        sync: Decision,
    ) -> RpcResult<()> {
        let enqueued = self.with_store(|s| {
            let tx = s.conn().unchecked_transaction().map_err(internal)?;
            let c: &rusqlite::Connection = &tx;
            let now = Micros::now();
            c.execute(
                "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, head_sha,
                                      head_ref, repo_state, kind, fidelity, file_count,
                                      blobs_written, bytes_written, omission_count,
                                      filters_bypassed, capture_ms, created_at, note)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
                rusqlite::params![
                    snap.id,
                    repo,
                    snap.commit.to_string(),
                    snap.tree.to_string(),
                    snap.ref_name,
                    snap.head.map(|h| h.to_string()),
                    snap.head_ref,
                    snap.repo_state,
                    snap.kind,
                    snap.fidelity,
                    snap.file_count,
                    snap.blobs_written,
                    i64::try_from(snap.bytes_written).unwrap_or(i64::MAX),
                    u32::try_from(snap.omissions.len()).unwrap_or(u32::MAX),
                    i64::from(snap.filters_bypassed),
                    snap.capture_ms,
                    now,
                    note,
                ],
            )
            .map_err(internal)?;

            for o in &snap.omissions {
                c.execute(
                    "INSERT OR IGNORE INTO snapshot_omission(snapshot_id, path, reason, rule, size_bytes)
                     VALUES (?1,?2,?3,?4,?5)",
                    rusqlite::params![
                        snap.id,
                        o.path,
                        o.reason,
                        o.rule,
                        o.size_bytes.map(|b| i64::try_from(b).unwrap_or(i64::MAX))
                    ],
                )
                .map_err(internal)?;
            }
            let _ = intent;
            let n = sync_gate::write(
                c,
                sync,
                repo,
                engram_core::OutboxKind::Snapshot,
                &snap.id.to_string(),
                now,
            )
            .map_err(internal)?;
            tx.commit().map_err(internal)?;
            Ok(n)
        })?;
        self.sync_gate.note_enqueued(u64::from(enqueued));
        Ok(())
    }

    fn checkpoint(
        self: &Arc<Self>,
        path: Option<&str>,
        intent_id: Option<&str>,
        label: Option<&str>,
    ) -> RpcResult<SnapshotInfo> {
        let w = self.resolve(path)?;
        let intent = match intent_id {
            Some(i) => Some(i.parse().map_err(|_| invalid("malformed intent id"))?),
            None => w.open_intent(),
        };
        let snap = self.capture(&w, SnapshotKind::Checkpoint, intent, label, None)?;
        self.journal(
            Some(w.repo_id),
            "snapshot",
            "cli",
            Some(&snap.id.to_string()),
            &serde_json::json!({ "kind": "checkpoint", "files": snap.file_count }).to_string(),
        )?;
        Ok(snapshot_info(&snap, intent))
    }

    fn snapshot_list(
        &self,
        path: Option<&str>,
        limit: Option<u32>,
    ) -> RpcResult<Vec<SnapshotInfo>> {
        let w = self.resolve(path)?;
        let limit = i64::from(limit.unwrap_or(50).min(200));
        self.with_store(|s| {
            let mut stmt = s
                .conn()
                .prepare(
                    "SELECT s.id, s.commit_sha, s.tree_sha, s.kind, s.fidelity, s.created_at,
                            s.file_count, s.omission_count, b.intent_id, i.title
                       FROM snapshot s
                       LEFT JOIN burst b ON b.snapshot_id = s.id
                       LEFT JOIN intent i ON i.id = b.intent_id
                      WHERE s.repo_id = ?1
                      ORDER BY s.created_at DESC LIMIT ?2",
                )
                .map_err(internal)?;
            let rows = stmt
                .query_map(rusqlite::params![w.repo_id, limit], |r| {
                    Ok(SnapshotInfo {
                        id: r.get(0)?,
                        commit: r.get(1)?,
                        tree: r.get(2)?,
                        kind: r.get(3)?,
                        fidelity: r.get(4)?,
                        created_at: r.get(5)?,
                        files: r.get(6)?,
                        omissions: r.get(7)?,
                        intent_id: r.get(8)?,
                        intent_title: r.get(9)?,
                    })
                })
                .map_err(internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(internal)?;
            Ok(rows)
        })
    }

    // -----------------------------------------------------------------------
    // diff and restore
    // -----------------------------------------------------------------------

    /// Resolve an id that may be a snapshot or an intent into a tree.
    fn resolve_tree(
        &self,
        w: &Arc<Watched>,
        id: &str,
        before: bool,
    ) -> RpcResult<(SnapshotId, gix::ObjectId)> {
        // Intent ids and snapshot ids are both ULIDs, so parsing cannot tell them apart — the
        // only thing that distinguishes them is which table the row is in. An earlier version
        // tried `parse::<IntentId>()` first and treated every snapshot id as an intent, which
        // made `engram restore <snapshot>` fail with "no snapshot to restore to". Check
        // existence, never the shape.
        if let Ok(intent) = id.parse::<IntentId>()
            && self.intent_exists(intent)?
        {
            let pre = self.intent_pre_snapshot(intent)?;
            let snap = if before {
                // The state before the intent started. This is the operation users actually want.
                pre
            } else {
                // The state the intent left behind: its most recent burst snapshot. Falling back
                // to the pre-image when an intent produced no bursts means "restore to this
                // intent" still resolves to something sensible rather than erroring.
                self.intent_latest_snapshot(intent)?.or(pre)
            };
            let snap = snap.ok_or_else(|| {
                not_found(format!(
                    "intent {id} has no snapshot to restore {}, so there is nothing to go back to",
                    if before { "before" } else { "to" }
                ))
            })?;
            return self.snapshot_tree(w, &snap);
        }
        self.snapshot_tree(w, id)
    }

    fn intent_exists(&self, intent: IntentId) -> RpcResult<bool> {
        self.with_store(|s| {
            s.conn()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM intent WHERE id = ?1)",
                    rusqlite::params![intent],
                    |r| r.get::<_, i64>(0),
                )
                .map(|n| n == 1)
                .map_err(internal)
        })
    }

    fn intent_pre_snapshot(&self, intent: IntentId) -> RpcResult<Option<String>> {
        self.with_store(|s| {
            Ok(s.conn()
                .query_row(
                    "SELECT before_snapshot_id FROM intent WHERE id = ?1",
                    rusqlite::params![intent],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten())
        })
    }

    fn intent_latest_snapshot(&self, intent: IntentId) -> RpcResult<Option<String>> {
        // A run's "after" is its end snapshot; it has no bursts to ask.
        if let Some(end) = self.run_end_snapshot(intent)? {
            return Ok(Some(end));
        }
        self.with_store(|s| {
            Ok(s.conn()
                .query_row(
                    "SELECT snapshot_id FROM burst
                      WHERE intent_id = ?1 AND snapshot_id IS NOT NULL
                      ORDER BY opened_at DESC LIMIT 1",
                    rusqlite::params![intent],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten())
        })
    }

    fn snapshot_tree(&self, w: &Arc<Watched>, id: &str) -> RpcResult<(SnapshotId, gix::ObjectId)> {
        let sid: SnapshotId = id
            .parse()
            .map_err(|_| invalid(format!("malformed id {id}")))?;
        let tree: String = self.with_store(|s| {
            s.conn()
                .query_row(
                    "SELECT tree_sha FROM snapshot WHERE id = ?1 AND repo_id = ?2",
                    rusqlite::params![sid, w.repo_id],
                    |r| r.get(0),
                )
                .map_err(|_| not_found(format!("no snapshot {id} in this repository")))
        })?;
        let oid = gix::ObjectId::from_hex(tree.as_bytes()).map_err(internal)?;
        Ok((sid, oid))
    }

    /// The "after" side of `engram diff <id>` when no `--vs` was given.
    ///
    /// For an **intent**, that is the state the intent left behind, so the diff answers "what did
    /// this session do".
    ///
    /// For a **snapshot**, the question is "what changed since then", and the honest answer is the
    /// newest snapshot in the repository. An earlier version resolved both sides through the same
    /// path, which for a snapshot id produced the snapshot itself on both sides and therefore
    /// always reported no differences — a command that silently answered a different question than
    /// the one asked. The current worktree would be better still, but `diff` is a read and
    /// capturing a snapshot to serve it would make an inspection command mutate the index; the
    /// newest snapshot trails disk by one debounce interval, which is a knowable and small error.
    fn diff_target(
        &self,
        w: &Arc<Watched>,
        id: &str,
    ) -> RpcResult<(SnapshotId, gix::ObjectId)> {
        if let Ok(intent) = id.parse::<IntentId>()
            && self.intent_exists(intent)?
        {
            return self.resolve_tree(w, id, false);
        }

        // A snapshot. Compare against the newest one recorded.
        let newest: Option<String> = self.with_store(|s| {
            Ok(s.conn()
                .query_row(
                    "SELECT id FROM snapshot WHERE repo_id = ?1 ORDER BY created_at DESC LIMIT 1",
                    rusqlite::params![w.repo_id],
                    |r| r.get(0),
                )
                .ok())
        })?;

        match newest {
            Some(newest) if newest != id => self.snapshot_tree(w, &newest),
            // The named snapshot *is* the newest. Returning it on both sides would render as "no
            // differences", which reads as "nothing changed" rather than "there is nothing after
            // this to compare with".
            _ => Err(refused(format!(
                "{} is the most recent snapshot, so there is nothing after it to compare against. \
                 Use `engram diff {} --vs <older-snapshot>`, or name an intent to see what a \
                 session changed.",
                crate::engine::short_id(id),
                crate::engine::short_id(id),
            ))),
        }
    }

    /// What changed between two trees, with line-level content.
    ///
    /// Previously this reused the restore planner, which had two consequences worth
    /// recording. A plan carries only the *target* blob for each path, so there was no
    /// second side to diff against and `unified` was hard-coded `None` — the command
    /// listed filenames and nothing else. And because a plan describes turning the new
    /// tree back into the old one, the change kinds came out inverted: a deletion was
    /// reported as `"add"`. Both are fixed by diffing the trees directly; see
    /// `engram_git::textdiff`.
    fn diff(
        &self,
        repo: Option<&str>,
        id: &str,
        vs: Option<&str>,
        path_filter: Option<&str>,
        stat: bool,
    ) -> RpcResult<DiffResult> {
        let w = self.resolve(repo)?;
        let (from_id, from) = self.resolve_tree(&w, id, true)?;
        let (to_id, to) = match vs {
            Some(v) => self.snapshot_tree(&w, v)?,
            None => self.diff_target(&w, id)?,
        };

        let worktree = w.open_worktree()?;
        let filter = match path_filter {
            Some(p) => engram_git::PathFilter::Only(
                [RelPath::new(p).map_err(|e| invalid(e.to_string()))?]
                    .into_iter()
                    .collect(),
            ),
            None => engram_git::PathFilter::All,
        };
        let budget = if stat {
            engram_git::Budget::stat()
        } else {
            engram_git::Budget::default()
        };
        let d = engram_git::diff_trees(&worktree, from, to, &filter, budget).map_err(internal)?;

        Ok(DiffResult {
            from: from_id.to_string(),
            to: to_id.to_string(),
            added: d.total_added(),
            removed: d.total_removed(),
            truncated: d.truncated,
            unified: d.unified(),
            files: d
                .files
                .iter()
                .map(|f| DiffFile {
                    path: f.path.clone(),
                    change: f.change.as_str().to_owned(),
                    added: f.added,
                    removed: f.removed,
                    suppressed: f.suppressed.map(|s| s.as_str().to_owned()),
                })
                .collect(),
        })
    }

    /// Paths an intent touched that an intent-scoped restore may revert.
    ///
    /// Excludes any path saved from an editor during the intent. Burst detection groups writes by
    /// time, so a developer editing alongside an agent lands in the same burst and gets attributed
    /// to the agent's intent — the mixed-authorship problem the design leaves open in §7. The
    /// answer it specifies is `file_change.origin`, and this is where that answer is spent: a file
    /// the developer saved is theirs, and undoing a session must not revert it.
    ///
    /// **Known limitation, and it is real.** Without an editor reporting saves, every write looks
    /// like `fs_write` and is indistinguishable from the agent's. A file created inside the burst
    /// window by a shell command will be attributed to the intent and reverted with it. That is
    /// why the restore plan lists every path and why `--dry-run` and confirmation exist: the user
    /// can see it and narrow with `--paths`. The IDE extension in phase 2 is what closes the gap.
    fn intent_touched_paths(&self, intent: IntentId) -> RpcResult<Vec<String>> {
        self.with_store(|s| {
            let mut stmt = s
                .conn()
                .prepare(
                    "SELECT fc.path
                       FROM burst b JOIN file_change fc ON fc.burst_id = b.id
                      WHERE b.intent_id = ?1
                      GROUP BY fc.path
                     HAVING SUM(CASE WHEN fc.origin = 'editor_save' THEN 1 ELSE 0 END) = 0
                      ORDER BY fc.path",
                )
                .map_err(internal)?;
            let rows = stmt
                .query_map(rusqlite::params![intent], |r| r.get::<_, String>(0))
                .map_err(internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(internal)?;
            Ok(rows)
        })
    }

    /// The path filter a restore should actually use.
    ///
    /// # Why an intent restore is scoped and a snapshot restore is not
    ///
    /// Acceptance criterion 4 is that every unrelated change made during an agent session
    /// survives a restore, tracked or not. A whole-worktree restore cannot satisfy that: the
    /// pre-intent snapshot predates anything the developer created afterwards, so restoring the
    /// entire tree to it *deletes their work*. That is precisely what happened the first time this
    /// was run against a real repository — an unrelated note file was removed — and it is the one
    /// failure that would make the tool unusable.
    ///
    /// So the two operations mean different things, deliberately:
    ///
    /// - `restore --before <intent>` means **undo what that session did**, and is scoped to the
    ///   paths the intent touched. Everything else is left exactly as it is.
    /// - `restore <snapshot>` means **make the worktree look like that snapshot**, whole. Blunt,
    ///   explicit, and the user named a snapshot rather than a session to get it.
    ///
    /// An explicit `--paths` always wins over both.
    ///
    /// # An intent that recorded no paths is refused
    ///
    /// An intent with no recorded file changes has nothing to scope a restore to. Treating "no
    /// paths" as "no scope" once made `restore <intent>` restore the whole worktree and delete
    /// every file created after the intent's snapshot, while `restore --before <intent>` on the
    /// same intent did nothing. Both forms now refuse, and the message names the snapshot
    /// restore for a user who did mean the whole tree. `target` is the snapshot the id resolved
    /// to, named in full because short ids are refused.
    fn effective_filter(
        &self,
        w: &Arc<Watched>,
        id: &str,
        paths: &[String],
        target: &SnapshotId,
    ) -> RpcResult<engram_git::PathFilter> {
        if !paths.is_empty() {
            return path_filter(paths);
        }
        if let Ok(intent) = id.parse::<IntentId>()
            && self.intent_exists(intent)?
        {
            // A run owns no bursts: its scope is the difference between its start and end
            // snapshots, minus what something else may have caused (design 5.3).
            if self.run_row(intent)?.is_some() {
                let scope = self.run_scope(w, intent)?;
                if let Some(refusal) = run_restore_refusal(id, &scope) {
                    return Err(refusal);
                }
                if scope.auto.is_empty() {
                    return Err(empty_run_restore(id, &scope));
                }
                return path_filter(&scope.auto);
            }
            let touched = self.intent_touched_paths(intent)?;
            if touched.is_empty() {
                return Err(empty_intent_restore(id, target));
            }
            return path_filter(&touched);
        }
        Ok(engram_git::PathFilter::All)
    }

    fn restore_plan(
        &self,
        repo: Option<&str>,
        id: &str,
        before: bool,
        paths: &[String],
    ) -> RpcResult<PlanResult> {
        let w = self.resolve(repo)?;
        // Before the target is resolved: a killed run's end snapshot appears here.
        self.reconcile_quietly(Some(w.repo_id));
        let (target_id, target) = self.resolve_tree(&w, id, before)?;
        let worktree = w.open_worktree()?;
        // Before the capture, so a refused plan writes no pre-restore snapshot.
        let filter = self.effective_filter(&w, id, paths, &target_id)?;

        // The current state, captured as a real snapshot: it is both the diff base and the
        // pre-image the restore would be undone from.
        let pre = self.capture(
            &w,
            SnapshotKind::PreRestore,
            None,
            Some("pre-restore"),
            None,
        )?;
        let plan = engram_git::plan(&worktree, pre.tree, target, &filter).map_err(internal)?;

        let touched: Vec<String> = plan.ops.iter().map(|o| o.path.to_string()).collect();

        // Only meaningful when the restore is scoped. A whole-worktree restore has no outside,
        // so every coupling is already inside the change set and reporting them would be
        // noise on the one operation where the user has least need of it.
        let mut coupled = if filter.is_partial() {
            self.coupled_outside(&w, &touched, None)?
        } else {
            Vec::new()
        };
        if !coupled.is_empty() {
            self.narrow_by_symbol(&w, pre.tree, target, &touched, &mut coupled);
        }

        let omissions = self.omissions_for(&target_id)?;
        let (contested, notes) = self.run_plan_extras(&w, id, paths)?;
        Ok(PlanResult {
            target_snapshot: target_id.to_string(),
            pre_image_tree: pre.tree.to_string(),
            ops: u32::try_from(plan.len()).unwrap_or(u32::MAX),
            summary: plan.summary().to_string(),
            paths: touched,
            filtered_out: u32::try_from(plan.filtered_out).unwrap_or(u32::MAX),
            omissions,
            needs_confirmation: plan.needs_confirmation(),
            contested,
            notes,
            coupled,
        })
    }

    // -----------------------------------------------------------------------
    // blast radius
    // -----------------------------------------------------------------------

    /// Paths outside `scope` that historically moved with it.
    ///
    /// Returns an empty list rather than failing if the query cannot run. A restore plan that
    /// refuses to render because an advisory signal was unavailable would be a worse outcome
    /// than a plan without the advice.
    fn coupled_outside(
        &self,
        w: &Arc<Watched>,
        scope: &[String],
        limit: Option<u32>,
    ) -> RpcResult<Vec<engram_rpc::Coupled>> {
        if scope.is_empty() {
            return Ok(Vec::new());
        }
        let opts = engram_store::CoChangeOptions {
            limit: limit.unwrap_or(engram_store::CoChangeOptions::default().limit),
            ..Default::default()
        };
        let found = self.with_store(|s| {
            Ok(
                engram_store::cochange::neighbours(s.conn(), w.repo_id, scope, opts)
                    .unwrap_or_default(),
            )
        })?;
        let mut out: Vec<engram_rpc::Coupled> =
            found.couplings.into_iter().map(coupled_from).collect();
        self.merge_imports(w, scope, &mut out, opts.limit)?;
        Ok(out)
    }

    /// Fold import edges into a co-change neighbourhood.
    ///
    /// The two signals answer different questions and are deliberately not averaged. Co-change
    /// is "these moved together", which is correlation; an import is "this one references that
    /// one", which is causation. A file can appear for either reason, and one that appears for
    /// both is the strongest warning the tool can give — so an importer with no co-change
    /// history is *added* rather than discarded, and its risk is set from the import alone.
    fn merge_imports(
        &self,
        w: &Arc<Watched>,
        scope: &[String],
        out: &mut Vec<engram_rpc::Coupled>,
        limit: u32,
    ) -> RpcResult<()> {
        let edges = self.with_store(|s| {
            Ok(
                engram_store::imports::importers_of(s.conn(), w.repo_id, scope, limit.max(200))
                    .unwrap_or_default(),
            )
        })?;
        merge_import_edges(edges, out, limit);
        Ok(())
    }

    /// Drop importers that use none of the symbols this restore would change.
    ///
    /// # What this is for
    ///
    /// File-level edges over-warn. A restore of `api.rs` flags every file importing it, but an
    /// importer that uses `V` is unaffected when the restore only changes `W`. On a
    /// confirmation dialog in front of a destructive operation that noise is not cosmetic — it
    /// is how people learn to click through the warning that matters.
    ///
    /// # Where it refuses to narrow
    ///
    /// Three cases keep the whole-file warning, and each is a case where an absent symbol set
    /// means "cannot tell" rather than "nothing used":
    ///
    /// - the edge records no symbols (a glob, a namespace import, a Go package import);
    /// - symbol extraction found nothing in the reverted file (macros, generated code, a
    ///   language construct this does not model);
    /// - either side's blob could not be read.
    ///
    /// Being unable to refine must never look like being able to clear, so every failure here
    /// leaves the warning exactly as the file-level pass raised it. Co-change-only entries are
    /// untouched: they never claimed a symbol relationship to narrow.
    fn narrow_by_symbol(
        &self,
        w: &Arc<Watched>,
        from_tree: gix::ObjectId,
        to_tree: gix::ObjectId,
        reverted: &[String],
        coupled: &mut Vec<engram_rpc::Coupled>,
    ) {
        let Ok(worktree) = w.open_worktree() else {
            return;
        };
        let Ok(before) = engram_git::tree_files(&worktree, from_tree) else {
            return;
        };
        let Ok(after) = engram_git::tree_files(&worktree, to_tree) else {
            return;
        };
        let find = |files: &[(String, gix::ObjectId)], p: &str| {
            files.iter().find(|(q, _)| q == p).map(|(_, o)| *o)
        };

        // Which symbols the restore disturbs, per reverted file.
        //
        // A **present key means the file could be analysed**, and its set may legitimately be
        // empty — that is "nothing changed", which clears the warning. An **absent key means we
        // could not tell**, which keeps it. Collapsing those two into one empty map was a bug:
        // a whitespace-only reformat changes no symbol, and treating that as "cannot tell"
        // warned about every importer in the repository after a `cargo fmt`.
        let mut changed: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
            std::collections::BTreeMap::new();
        for path in reverted {
            let Some(lang) = engram_graph::Lang::of(path) else {
                continue;
            };
            let read = |oid: Option<gix::ObjectId>| -> Option<String> {
                let oid = oid?;
                let bytes = engram_git::read_blob(&worktree, oid).ok()?;
                Some(String::from_utf8_lossy(&bytes).into_owned())
            };
            // A file added or deleted by the restore has one side missing, and an empty string
            // is the right stand-in: every symbol on the other side reads as changed.
            let old = read(find(&before, path)).unwrap_or_default();
            let new = read(find(&after, path)).unwrap_or_default();

            // Analysable only if at least one side yielded symbols. Neither side yielding any
            // means macros, generated code or a construct this does not model, and refusing to
            // narrow is the honest outcome.
            if engram_graph::symbol_blocks(lang, &old).is_empty()
                && engram_graph::symbol_blocks(lang, &new).is_empty()
            {
                continue;
            }
            changed.insert(path.clone(), engram_graph::changed_symbols(lang, &old, &new));
        }
        if changed.is_empty() {
            return;
        }

        coupled.retain_mut(|c| {
            if c.imports.is_empty() {
                // Co-change only. It never claimed a symbol relationship, so there is nothing
                // to narrow and nothing to drop.
                return true;
            }
            // Only the targets whose symbols we could actually determine take part. One
            // unanalysable target keeps the whole edge.
            let mut analysable = false;
            let mut hit: Vec<String> = Vec::new();
            for target in &c.imports {
                match changed.get(target) {
                    Some(names) => {
                        analysable = true;
                        if c.symbols.is_empty() {
                            // The importer's own names are unknown — a glob, or a `mod`
                            // declaration that includes the whole file. Any *actual* change
                            // counts, but no change still clears: pushing unconditionally here
                            // meant a reformat kept warning about every module declaration.
                            if !names.is_empty() {
                                hit.push(target.clone());
                            }
                        } else {
                            for s in &c.symbols {
                                if names.contains(s) {
                                    hit.push(format!("{target}:{s}"));
                                }
                            }
                        }
                    }
                    None => return true,
                }
            }
            if !analysable {
                return true;
            }
            if hit.is_empty() {
                return false;
            }
            c.changed_symbols = hit;
            true
        });
    }

    fn blast_radius(
        &self,
        path: Option<&str>,
        id: Option<&str>,
        paths: &[String],
        limit: Option<u32>,
    ) -> RpcResult<engram_rpc::BlastResult> {
        let w = self.resolve(path)?;

        // An explicit path list wins, then an intent's touched set, then a snapshot's diff
        // against the one before it. Same precedence as a restore's scoping, so the radius
        // describes the change set a restore would actually act on.
        let scope: Vec<String> = if !paths.is_empty() {
            paths.to_vec()
        } else if let Some(id) = id {
            self.scope_of(&w, id)?
        } else {
            return Err(invalid(
                "name an intent or snapshot, or pass --paths: a blast radius needs a change \
                 set to be about",
            ));
        };

        if scope.is_empty() {
            return Err(not_found(
                "that change set has no recorded file changes, so there is nothing to compute a \
                 radius around",
            ));
        }

        let opts = engram_store::CoChangeOptions {
            limit: limit.unwrap_or(engram_store::CoChangeOptions::default().limit),
            ..Default::default()
        };
        let found = self.with_store(|s| {
            engram_store::cochange::neighbours(s.conn(), w.repo_id, &scope, opts).map_err(internal)
        })?;

        // Both answers come from the same two signals, so both paths must merge them. An
        // earlier version merged imports only into the restore plan, which left
        // `engram blast-radius` reporting "no usable history" on a repository whose import
        // edges were sitting in the database.
        let mut neighbours: Vec<engram_rpc::Coupled> =
            found.couplings.into_iter().map(coupled_from).collect();
        self.merge_imports(&w, &scope, &mut neighbours, opts.limit)?;

        Ok(engram_rpc::BlastResult {
            scope,
            bursts_considered: found.bursts_considered,
            bursts_ignored_as_bulk: found.bursts_ignored_as_bulk,
            neighbours,
        })
    }

    /// The file set an id stands for: an intent's touched paths, or a snapshot's own changes.
    fn scope_of(&self, w: &Arc<Watched>, id: &str) -> RpcResult<Vec<String>> {
        if let Ok(intent) = id.parse::<IntentId>()
            && self.intent_exists(intent)?
        {
            // A run owns no bursts; its files are its automatic scope.
            if self.run_row(intent)?.is_some() {
                return Ok(self.run_scope(w, intent)?.auto);
            }
            return self.intent_touched_paths(intent);
        }

        // A snapshot stands for the files the burst that produced it wrote. Derived from
        // `file_change` rather than a tree diff, because the co-change signal is burst-shaped
        // and mixing a tree diff into it would compare two different notions of "changed".
        let sid: SnapshotId = id
            .parse()
            .map_err(|_| invalid(format!("malformed id {id}")))?;
        self.with_store(|s| {
            let mut stmt = s
                .conn()
                .prepare(
                    "SELECT DISTINCT fc.path
                       FROM burst b JOIN file_change fc ON fc.burst_id = b.id
                      WHERE b.snapshot_id = ?1 AND b.repo_id = ?2
                      ORDER BY fc.path",
                )
                .map_err(internal)?;
            let rows = stmt
                .query_map(rusqlite::params![sid, w.repo_id], |r| r.get::<_, String>(0))
                .map_err(internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(internal)?;
            Ok(rows)
        })
    }

    fn restore_apply(
        &self,
        repo: Option<&str>,
        id: &str,
        before: bool,
        paths: &[String],
        force: bool,
        requester: RestoreRequester,
    ) -> RpcResult<RestoreResult> {
        let w = self.resolve(repo)?;
        self.reconcile_quietly(Some(w.repo_id));
        let (target_id, target) = self.resolve_tree(&w, id, before)?;
        // The same scoping rule the plan used. Applying something wider than what was previewed
        // would make `--dry-run` a lie.
        let filter = self.effective_filter(&w, id, paths, &target_id)?;
        // What the restore was, for the synced event (design §6.5). The same existence check
        // `resolve_tree` used: an id is an intent only if such a row exists.
        let intent = match id.parse::<IntentId>() {
            Ok(i) if self.intent_exists(i)? => Some(i),
            _ => None,
        };
        let label = engram_store::RestoreLabel::for_request(intent, before, !paths.is_empty());
        self.apply_to_tree(
            &w,
            target_id,
            target,
            filter,
            force,
            requester,
            None,
            NoticeKind::Restore,
            label,
        )
    }

    /// Reverse the last applied restore.
    ///
    /// # Why this is path-scoped
    ///
    /// The obvious implementation — restore the whole worktree to the pre-image — is
    /// wrong, for exactly the reason `restore --before` had to become path-scoped. The
    /// pre-image was captured immediately before the restore, so it predates anything
    /// created *after* it. A whole-tree undo therefore deletes work the user did in
    /// between, which is the same class of bug that once removed an unrelated notes file.
    ///
    /// The correct inverse is: put back the paths that restore touched, and leave
    /// everything else alone. `restore_op` recorded exactly that set before the first
    /// operation ran, which is the one thing the journal was always going to be good for.
    fn undo(&self, path: Option<&str>) -> RpcResult<RestoreResult> {
        let w = self.resolve(path)?;
        let last = self
            .with_store(|s| engram_store::last_restore(s.conn(), w.repo_id).map_err(internal))?
            .ok_or_else(|| not_found("nothing to undo: no restore has been applied"))?;

        let touched = self
            .with_store(|s| engram_store::restore_op_paths(s.conn(), last.id).map_err(internal))?;
        let filter = if touched.is_empty() {
            // A restore that planned nothing changed nothing; reversing the whole tree
            // would be a surprising reading of "undo a no-op".
            engram_git::PathFilter::Only(Default::default())
        } else {
            path_filter(&touched)?
        };

        let (snap_id, tree) = self.snapshot_tree(&w, &last.pre_restore_snapshot.to_string())?;
        self.apply_to_tree(
            &w,
            snap_id,
            tree,
            filter,
            false,
            RestoreRequester::Cli,
            Some(last.id),
            NoticeKind::Undo,
            engram_store::RestoreLabel::reversing(engram_core::RestoreOp::Undo),
        )
    }

    /// Re-apply the restore that the last undo reversed.
    ///
    /// Redo is only meaningful directly after an undo, and `restore.undoes_restore_id` is
    /// the only record of that. Because an undo is itself a restore that records what it
    /// reversed, and a redo records that it reversed the undo, alternating the two
    /// composes indefinitely instead of walking off the end of a stack.
    fn redo(&self, path: Option<&str>) -> RpcResult<RestoreResult> {
        let w = self.resolve(path)?;
        let last = self
            .with_store(|s| engram_store::last_restore(s.conn(), w.repo_id).map_err(internal))?
            .ok_or_else(|| not_found("nothing to redo: no restore has been applied"))?;

        let undone = last.undoes.ok_or_else(|| {
            refused(
                "nothing to redo: the last thing that happened was a restore, not an undo. \
                 Run `engram undo` to reverse it, or `engram restore <id>` to go somewhere else.",
            )
        })?;

        let original = self
            .with_store(|s| engram_store::restores::restore_by_id(s.conn(), undone).map_err(internal))?
            .ok_or_else(|| not_found("the restore that was undone is no longer recorded"))?;

        // The same scope the original restore used, recovered from its own journal rather
        // than recomputed: re-applying something wider than what was undone would make
        // redo a different operation from the one the user reversed.
        let touched = self.with_store(|s| {
            engram_store::restore_op_paths(s.conn(), original.id).map_err(internal)
        })?;
        let filter = if touched.is_empty() {
            engram_git::PathFilter::Only(Default::default())
        } else {
            path_filter(&touched)?
        };

        let (snap_id, tree) = self.snapshot_tree(&w, &original.target_snapshot.to_string())?;
        self.apply_to_tree(
            &w,
            snap_id,
            tree,
            filter,
            false,
            RestoreRequester::Cli,
            Some(last.id),
            NoticeKind::Redo,
            engram_store::RestoreLabel::reversing(engram_core::RestoreOp::Redo),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_to_tree(
        &self,
        w: &Arc<Watched>,
        target_id: SnapshotId,
        target: gix::ObjectId,
        filter: engram_git::PathFilter,
        force: bool,
        requester: RestoreRequester,
        undoes: Option<engram_core::RestoreId>,
        notice_kind: NoticeKind,
        label: engram_store::RestoreLabel,
    ) -> RpcResult<RestoreResult> {
        let worktree = w.open_worktree()?;
        // Decided before the restore starts, like every other event (design §4.1). The
        // restore itself never touches the network: this only decides whether its terminal
        // state change also writes a reference row in the same transaction.
        let sync = self.sync_gate.decide(w);

        // Suspend the watcher so the restore is not re-captured as a mysterious unattributed
        // burst, which would also snapshot repeatedly as it went.
        w.suspend();
        let result = (|| {
            // The pre-image, and the diff base. Captured before the lock is taken, because
            // hashing is the expensive part.
            let pre = self.capture(w, SnapshotKind::PreRestore, None, Some("pre-restore"), None)?;
            let plan = engram_git::plan(&worktree, pre.tree, target, &filter).map_err(internal)?;
            let omissions = self.omissions_for(&target_id)?;

            // The restore runs *inside* the store lock, which is the one place that lock is held
            // across filesystem work. That is deliberate: the journal must record every
            // operation as it happens, and a half-journalled restore is unrecoverable in a way
            // a briefly blocked `engram list` is not. Restores are interactive and rare.
            let (applied, enqueued) = self.with_store(|s| {
                let mut journal = engram_store::SqliteRestoreJournal::new(
                    s.conn(),
                    w.repo_id,
                    target_id,
                    pre.id,
                    requester,
                )
                .with_label(label)
                .with_sync(sync == Decision::Enqueue);
                if let Some(undone) = undoes {
                    journal = journal.undoing(undone);
                }
                let applied = engram_git::apply(
                    &worktree,
                    &plan,
                    &mut journal,
                    &mut engram_git::NoFaults,
                    force,
                );
                // A failed restore is finished (and enqueued) too, so the count is read
                // whatever the outcome.
                let enqueued = journal.enqueued();
                // Over the cap, the restore's gap. Counted only for an applied restore, so
                // the count stays a lower bound ("at least N"), and never allowed to turn
                // that applied restore into an error: it is logged instead (review SYNC-5).
                if sync == Decision::Gap
                    && applied.is_ok()
                    && let Err(e) =
                        engram_store::outbox::record_gap(s.conn(), w.repo_id, Micros::now())
                {
                    tracing::warn!(error = %e, "could not count a restore the full sync outbox left out");
                }
                Ok((applied, enqueued))
            })?;
            self.sync_gate.note_enqueued(u64::from(enqueued));
            let applied = applied.map_err(|e| refused(e.to_string()))?;

            let result = RestoreResult {
                restore_id: applied.id.to_string(),
                target_snapshot: target_id.to_string(),
                pre_restore_snapshot: pre.id.to_string(),
                ops_applied: u32::try_from(applied.ops_applied).unwrap_or(u32::MAX),
                bytes_written: applied.bytes_written,
                omissions,
            };

            // Tell any agent that is mid-session. Deliberately not done for restores the
            // agent itself requested: that caller received this same result synchronously,
            // and telling it again would train agents to ignore the field.
            if requester != RestoreRequester::Mcp {
                let paths: Vec<String> = plan.ops.iter().map(|o| o.path.to_string()).collect();
                self.record_restore_notice(w, notice_kind, &result, &paths);
            }

            Ok(result)
        })();
        w.resume();
        // The restore changed files without the watcher looking, so the incremental view is no
        // longer trustworthy until a rescan reconciles it.
        w.mark_needs_rescan();
        result
    }

    // -----------------------------------------------------------------------
    // agent notices
    // -----------------------------------------------------------------------

    /// Record that the working tree moved under an agent's feet.
    ///
    /// Never fails the restore. The restore already succeeded and the user has been told;
    /// failing afterwards because a notice could not be written would turn a completed
    /// operation into an apparent error.
    fn record_restore_notice(
        &self,
        w: &Arc<Watched>,
        kind: NoticeKind,
        result: &RestoreResult,
        paths: &[String],
    ) {
        // Named paths, capped. An agent needs to know *which* files to stop trusting, and a
        // list of four thousand of them is not something a model will read.
        const NAMED: usize = 50;
        let shown: Vec<&String> = paths.iter().take(NAMED).collect();
        let verb = match kind {
            NoticeKind::Undo => "reversed a restore in",
            NoticeKind::Redo => "re-applied a restore in",
            _ => "restored files in",
        };
        let mut message = format!(
            "The user {verb} this repository since your last call. {} file(s) on disk were \
             rewritten and no longer match anything you did earlier. Re-read any file you are \
             about to edit; do not re-apply edits from memory.",
            result.ops_applied
        );
        if !shown.is_empty() {
            message.push_str(" Affected: ");
            message.push_str(
                &shown
                    .iter()
                    .map(|p| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            if paths.len() > shown.len() {
                message.push_str(&format!(" and {} more", paths.len() - shown.len()));
            }
            message.push('.');
        }

        let payload = serde_json::json!({
            "restore_id": result.restore_id,
            "target_snapshot": result.target_snapshot,
            "pre_restore_snapshot": result.pre_restore_snapshot,
            "ops_applied": result.ops_applied,
            "paths": shown,
            "paths_total": paths.len(),
        })
        .to_string();

        let recorded = self.with_store(|s| {
            engram_store::notices::record(
                s.conn(),
                w.repo_id,
                kind,
                Some(&result.restore_id),
                &message,
                &payload,
            )
            .map_err(internal)
        });
        if let Err(e) = recorded {
            tracing::warn!(
                error = %e.message,
                "could not record an agent notice; agents may act on stale state"
            );
        }
    }

    fn notice_list(&self, path: Option<&str>, consume: bool) -> RpcResult<engram_rpc::NoticeList> {
        let w = self.resolve(path)?;
        let notices = self.with_store(|s| {
            if consume {
                engram_store::notices::pending(s.conn(), w.repo_id).map_err(internal)
            } else {
                // Reporting must not consume: `engram status` and the web UI look at this,
                // and a glance at the UI must not spend an agent's delivery.
                engram_store::notices::peek(s.conn(), w.repo_id).map_err(internal)
            }
        })?;

        Ok(engram_rpc::NoticeList {
            max_deliveries: engram_store::MAX_DELIVERIES,
            notices: notices
                .into_iter()
                .map(|n| engram_rpc::NoticeInfo {
                    id: n.id.to_string(),
                    kind: n.kind.to_string(),
                    at: n.at.0,
                    subject_id: n.subject_id,
                    detail: serde_json::from_str(&n.payload_json)
                        .unwrap_or(serde_json::Value::Null),
                    message: n.message,
                    delivered: n.delivery_count,
                })
                .collect(),
        })
    }

    fn notice_ack(&self, ids: &[String]) -> RpcResult<()> {
        self.with_store(|s| engram_store::notices::acknowledge(s.conn(), ids).map_err(internal))?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // retention
    // -----------------------------------------------------------------------

    fn pin(&self, path: Option<&str>, id: &str, pinned: bool) -> RpcResult<SnapshotInfo> {
        let w = self.resolve(path)?;
        let sid: SnapshotId = id
            .parse()
            .map_err(|_| invalid(format!("malformed snapshot id {id}")))?;

        let changed = self.with_store(|s| {
            engram_store::retention::set_pinned(s.conn(), w.repo_id, sid, pinned).map_err(internal)
        })?;
        if !changed && pinned {
            return Err(not_found(format!("no snapshot {id} in this repository")));
        }

        self.snapshot_info(&w, sid)
    }

    fn snapshot_info(&self, w: &Arc<Watched>, id: SnapshotId) -> RpcResult<SnapshotInfo> {
        self.with_store(|s| {
            s.conn()
                .query_row(
                    "SELECT id, commit_sha, tree_sha, kind, fidelity, created_at, file_count,
                            omission_count
                       FROM snapshot WHERE id = ?1 AND repo_id = ?2",
                    rusqlite::params![id, w.repo_id],
                    |r| {
                        Ok(SnapshotInfo {
                            id: r.get(0)?,
                            commit: r.get(1)?,
                            tree: r.get(2)?,
                            kind: r.get(3)?,
                            fidelity: r.get(4)?,
                            created_at: r.get(5)?,
                            files: r.get(6)?,
                            omissions: r.get(7)?,
                            intent_id: None,
                            intent_title: None,
                        })
                    },
                )
                .map_err(|_| not_found(format!("no snapshot {id} in this repository")))
        })
    }

    /// Apply retention: drop the refs the policy released, then their index rows.
    ///
    /// Ordering matters. The ref goes first, because a ref whose row is gone is invisible
    /// and harmless, while a row whose ref is gone points at objects that may already have
    /// been collected — and a restore would fail having already told the user it could
    /// proceed. A ref that will not delete leaves its row alone and is reported.
    pub fn gc(
        &self,
        path: Option<&str>,
        dry_run: bool,
        keep_days: Option<u32>,
        thin_days: Option<u32>,
        max_snapshots: Option<u32>,
    ) -> RpcResult<engram_rpc::GcResult> {
        let w = self.resolve(path)?;
        let default = engram_store::RetentionPolicy::default();
        let policy = engram_store::RetentionPolicy {
            hot_days: keep_days.unwrap_or(default.hot_days),
            thin_days: thin_days.unwrap_or(default.thin_days).max(
                // A thin horizon inside the hot one is incoherent; the bands would overlap
                // and `thin` would never be reachable.
                keep_days.unwrap_or(default.hot_days),
            ),
            max_snapshots: max_snapshots.unwrap_or(default.max_snapshots),
        };

        let survey = self.with_store(|s| {
            engram_store::retention::survey(s.conn(), w.repo_id, Micros::now(), policy)
                .map_err(internal)
        })?;

        let mut result = engram_rpc::GcResult {
            dry_run,
            examined: survey.total,
            dropped: 0,
            failures: Vec::new(),
            kept: survey
                .kept
                .iter()
                .map(|(k, n)| engram_rpc::GcKept {
                    reason: k.as_str().to_owned(),
                    count: *n,
                })
                .collect(),
            candidates: survey
                .candidates
                .iter()
                .take(200)
                .map(|c| c.id.to_string())
                .collect(),
            note: String::new(),
        };

        if dry_run {
            result.note = format!(
                "Nothing was deleted. {} snapshot(s) would be dropped; run without --dry-run to \
                 apply.",
                survey.candidates.len()
            );
            return Ok(result);
        }

        let worktree = w.open_worktree()?;
        for candidate in &survey.candidates {
            match engram_git::refs::delete_ref(&worktree, &candidate.ref_name) {
                Ok(()) => {
                    let dropped = self.with_store(|s| {
                        engram_store::retention::drop_snapshot(s.conn(), candidate.id)
                            .map_err(internal)
                    });
                    match dropped {
                        Ok(()) => result.dropped += 1,
                        Err(e) => result
                            .failures
                            .push(format!("{}: index row: {}", candidate.id, e.message)),
                    }
                }
                Err(e) => {
                    // Leave the row. A snapshot whose ref survives is still restorable, and
                    // that is the direction to be wrong in.
                    result
                        .failures
                        .push(format!("{}: {}", candidate.ref_name, e));
                }
            }
        }

        let _ = self.journal(
            Some(w.repo_id),
            "gc",
            "daemon",
            None,
            &serde_json::json!({
                "examined": result.examined,
                "dropped": result.dropped,
                "failures": result.failures.len(),
            })
            .to_string(),
        );

        // Deliberately not run for the user: firing `git gc` inside someone's repository
        // unasked is how a tool eventually eats an object somebody cared about.
        result.note = format!(
            "Dropped {} snapshot ref(s). Their objects are now unreachable but still on disk; \
             run `git gc` yourself if you want the space back.",
            result.dropped
        );
        Ok(result)
    }

    // -----------------------------------------------------------------------
    // session adapters
    // -----------------------------------------------------------------------

    /// Read agent session logs and ingest what they describe.
    ///
    /// Additive only: adapters create intents and adopt bursts nothing stronger has
    /// claimed. Safe to run repeatedly, which is what makes the background timer in
    /// `repo.rs` acceptable.
    pub fn adapter_sync(&self, path: Option<&str>) -> RpcResult<engram_rpc::AdapterResult> {
        let w = self.resolve(path)?;
        // Computed once for the whole sync: every intent and adopted burst of this pass
        // follows the same decision.
        let decision = self.sync_gate.decide(&w);
        let adapters = self.with_store(|s| {
            Ok(crate::adapters::sync(
                s.conn(),
                w.repo_id,
                &w.root,
                decision,
            ))
        })?;
        // After the store lock is released, from the counts the commits reported.
        let enqueued: u64 = adapters.iter().map(|a| u64::from(a.enqueued)).sum();
        self.sync_gate.note_enqueued(enqueued);
        Ok(engram_rpc::AdapterResult { adapters })
    }

    fn omissions_for(&self, snapshot: &SnapshotId) -> RpcResult<Vec<String>> {
        self.with_store(|s| {
            let mut stmt = s
                .conn()
                .prepare("SELECT path FROM snapshot_omission WHERE snapshot_id = ?1 ORDER BY path")
                .map_err(internal)?;
            let rows = stmt
                .query_map(rusqlite::params![snapshot], |r| r.get::<_, String>(0))
                .map_err(internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(internal)?;
            Ok(rows)
        })
    }

    // -----------------------------------------------------------------------
    // policy and doctor
    // -----------------------------------------------------------------------

    fn policy_explain(&self, path: Option<&str>, target: &str) -> RpcResult<PolicyResult> {
        let w = self.resolve(path)?;
        let rel = RelPath::new(target).map_err(|e| invalid(e.to_string()))?;
        let abs = w.root.join(rel.as_str());
        let md = std::fs::symlink_metadata(&abs)
            .map_err(|e| not_found(format!("{}: {e}", abs.display())))?;
        let why = w.policy().evaluate(&rel, &md);
        Ok(PolicyResult {
            target: target.to_owned(),
            captured: why.is_captured(),
            reason: why.explain(),
        })
    }

    /// One failing check per recorded repository that could not be re-attached (R-FX-1.3),
    /// limited to `path` when one is given. The path is compared as given as well as
    /// canonicalised, because the usual reason is that the directory no longer exists.
    fn reattach_error_checks(&self, path: Option<&str>) -> RpcResult<Vec<DoctorCheck>> {
        let wanted: Vec<PathBuf> = match path {
            None => Vec::new(),
            Some(p) => std::iter::once(PathBuf::from(p))
                .chain(canonical(p).ok())
                .collect(),
        };
        Ok(self
            .recorded_not_watched(&[])?
            .into_iter()
            .filter(|(_, root, _)| wanted.is_empty() || wanted.iter().any(|w| w.starts_with(root)))
            .map(|(_, root, error)| DoctorCheck {
                name: "re-attach".into(),
                ok: false,
                detail: format!(
                    "{root}: could not re-attach after a restart, so edits there are not being \
                     captured: {}. Run `engram init` there once it is a git worktree again, or \
                     `engram detach --repo {root}` to stop tracking it.",
                    error.unwrap_or_default()
                ),
            })
            .collect())
    }

    fn doctor(&self, path: Option<&str>) -> RpcResult<DoctorResult> {
        let reattach_errors = self.reattach_error_checks(path)?;
        let mut checks = Vec::new();
        let w = match self.resolve(path) {
            Ok(w) => w,
            // Nothing watched that matches, but something recorded failed to come back: that is
            // the answer, and a "not attached" error would hide it.
            Err(e)
                if !reattach_errors.is_empty()
                    && (e.kind == ErrorKind::NotFound
                        || path.is_some_and(|p| canonical(p).is_err())) =>
            {
                return Ok(DoctorResult {
                    checks: reattach_errors,
                });
            }
            Err(e) => return Err(e),
        };
        let worktree = w.open_worktree()?;

        checks.push(DoctorCheck {
            name: "ref backend".into(),
            ok: worktree.ref_backend() == engram_core::RefBackend::Files,
            detail: format!("{}", worktree.ref_backend()),
        });

        let filters = worktree.declares_content_filters();
        checks.push(DoctorCheck {
            name: "content filters".into(),
            ok: !filters,
            detail: if filters {
                "this repository declares .gitattributes filters; snapshot blobs may differ from \
                 what `git add` would store, so snapshot-vs-HEAD diffs can look noisy"
                    .into()
            } else {
                "none declared".into()
            },
        });

        // `git push --mirror` would publish refs/engram/*, including prompt text and captured
        // untracked files. We cannot prevent it, so we warn.
        let mirror = worktree
            .gix()
            .config_snapshot()
            .boolean("remote.origin.mirror")
            .unwrap_or(false);
        checks.push(DoctorCheck {
            name: "remote mirror".into(),
            ok: !mirror,
            detail: if mirror {
                "remote.origin.mirror is set: `git push` would publish refs/engram/*, including \
                 prompt text and captured untracked files"
                    .into()
            } else {
                "no mirror refspec on origin".into()
            },
        });

        let unresolved = self.with_store(|s| {
            engram_store::find_interrupted(s.conn(), w.repo_id).map_err(internal)
        })?;
        checks.push(DoctorCheck {
            name: "unresolved restores".into(),
            ok: unresolved.is_empty(),
            detail: if unresolved.is_empty() {
                "none".into()
            } else {
                format!(
                    "{} restore(s) stopped part-way and left the working tree in an unknown \
                     state. Run `engram undo` or re-run the restore.",
                    unresolved.len()
                )
            },
        });

        checks.push(DoctorCheck {
            name: "watcher".into(),
            ok: w.is_running(),
            detail: if w.is_running() {
                "running".into()
            } else {
                "not running; edits are not being captured".into()
            },
        });

        checks.extend(reattach_errors);
        Ok(DoctorResult { checks })
    }

    // -----------------------------------------------------------------------
    // the three views
    //
    // Every method here does the same two things and nothing else: validate the request's
    // inputs, then delegate to `views::*`. The validation lives here rather than in `http.rs`
    // or in the CLI so that a caller making the same mistake over HTTP and from a terminal gets
    // the same sentence back — one message, one place. No analysis is inline.
    // -----------------------------------------------------------------------

    /// `arch.map` — the import graph as a map, with community grouping.
    pub fn arch_map(
        &self,
        path: Option<&str>,
        scope: Option<&str>,
        limit: Option<u32>,
    ) -> RpcResult<engram_rpc::ArchMapResult> {
        let w = self.resolve(path)?;
        let scope = match scope {
            None => crate::views::architecture::MapScope::Files,
            Some("files") => crate::views::architecture::MapScope::Files,
            Some("communities") => crate::views::architecture::MapScope::Communities,
            Some(other) => {
                return Err(invalid(format!(
                    "unknown scope {other}: expected one of files, communities"
                )));
            }
        };
        let limit = view_limit(limit, engram_store::MAP_MAX_EDGES, engram_store::MAP_MAX_EDGES)?;
        crate::views::architecture::map(self, &w, scope, limit)
    }

    /// `arch.coupling` — co-change pairs the import graph cannot explain.
    pub fn arch_coupling(
        &self,
        path: Option<&str>,
        limit: Option<u32>,
    ) -> RpcResult<engram_rpc::CouplingResult> {
        let w = self.resolve(path)?;
        let limit = view_limit(limit, COUPLING_DEFAULT_LIMIT, COUPLING_MAX_LIMIT)?;
        crate::views::architecture::coupling(self, &w, limit)
    }

    /// `arch.deps` — declared dependencies, read from the snapshot tree's manifests.
    pub fn arch_deps(
        &self,
        path: Option<&str>,
        kind: Option<&str>,
        manifest: Option<&str>,
    ) -> RpcResult<engram_rpc::DepsResult> {
        let w = self.resolve(path)?;
        let kind = match kind {
            None => None,
            Some(token) => Some(parse_dep_kind(token)?),
        };
        if let Some(manifest) = manifest {
            bounded(manifest, MAX_PATH_ARG, "manifest")?;
        }
        crate::views::architecture::deps(
            self,
            &w,
            &crate::views::architecture::DepsParams {
                kind,
                manifest: manifest.map(str::to_owned),
            },
        )
    }

    /// `arch.symbols` — top-level declarations per scanned file.
    pub fn arch_symbols(
        &self,
        path: Option<&str>,
        kind: Option<&str>,
        file: Option<&str>,
        symbol: Option<&str>,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> RpcResult<engram_rpc::SymbolsResult> {
        let w = self.resolve(path)?;
        let kind = match kind {
            None => None,
            Some(token) => Some(engram_graph::symbols::Kind::parse(token).ok_or_else(|| {
                invalid(format!(
                    "unknown symbol kind {token}: expected one of {}",
                    symbol_kind_tokens()
                ))
            })?),
        };
        if let Some(file) = file {
            bounded(file, MAX_PATH_ARG, "file")?;
        }
        if let Some(symbol) = symbol {
            bounded(symbol, MAX_SYMBOL_ARG, "symbol")?;
        }
        let cursor = match cursor {
            None => None,
            Some(cursor) => {
                bounded(cursor, MAX_CURSOR_ARG, "cursor")?;
                Some(
                    crate::views::architecture::parse_symbol_cursor(cursor)
                        .ok_or_else(|| invalid(MALFORMED_CURSOR))?,
                )
            }
        };
        let limit = view_limit(limit, SYMBOLS_DEFAULT_LIMIT, SYMBOLS_MAX_LIMIT)?;
        crate::views::architecture::symbols(
            self,
            &w,
            &crate::views::architecture::SymbolParams {
                kind,
                file: file.map(str::to_owned),
                symbol: symbol.map(str::to_owned),
                limit,
                cursor,
            },
        )
    }

    /// `health.report` — one of the four dimensions.
    pub fn health_report(
        &self,
        path: Option<&str>,
        dimension: Option<&str>,
        window_days: Option<u32>,
        lens: Option<&str>,
        limit: Option<u32>,
    ) -> RpcResult<engram_rpc::HealthResult> {
        use crate::views::health::{HealthDimension, HealthParams};

        let w = self.resolve(path)?;
        let dimension = match dimension {
            None => HealthDimension::Hotspots,
            Some(token) => HealthDimension::parse(token).ok_or_else(|| {
                invalid(format!(
                    "unknown dimension {token}: expected one of hotspots, ownership, dead_code, \
                     trend"
                ))
            })?,
        };

        let lens = parse_lens(dimension, lens)?;
        check_window(dimension, window_days)?;
        check_limit(dimension, limit)?;

        let window_days = match window_days {
            None | Some(0) => DEFAULT_WINDOW_DAYS,
            Some(days) if days > MAX_WINDOW_DAYS => {
                return Err(invalid(format!(
                    "window of {days} days is more than the maximum of {MAX_WINDOW_DAYS}"
                )));
            }
            Some(days) => days,
        };
        let limit = view_limit(limit, HEALTH_DEFAULT_LIMIT, HEALTH_MAX_LIMIT)?;

        crate::views::health::report(
            self,
            &w,
            &HealthParams {
                dimension,
                window_days,
                lens,
                limit,
            },
        )
    }

    /// `graph.level` — one level of the knowledge graph.
    pub fn graph_level(
        &self,
        path: Option<&str>,
        level: Option<&str>,
        focus: Option<&str>,
        depth: Option<u32>,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> RpcResult<engram_rpc::GraphResult> {
        use crate::views::graph::{self as graph_view, GraphParams};

        let w = self.resolve(path)?;
        let level = match level {
            None => None,
            Some(token) => Some(engram_graph::Level::parse(token).ok_or_else(|| {
                invalid(format!(
                    "unknown level {token}: expected one of repo, module, file, symbol"
                ))
            })?),
        };
        let focus = match focus {
            None => None,
            Some(id) => {
                bounded(id, MAX_FOCUS_ARG, "focus")?;
                // A malformed id names the grammar; an id that parses but matches nothing is a
                // `NotFound` from the view, which is a different answer.
                Some(engram_graph::NodeId::parse(id).map_err(|e| {
                    invalid(format!("malformed node id {id}: {}", e.message()))
                })?)
            }
        };
        let resolved = GraphParams {
            level,
            focus: focus.clone(),
            ..GraphParams::default()
        }
        .resolved_level();
        let depth = graph_depth(resolved, focus.as_ref(), depth)?;
        let cursor = match cursor {
            None => None,
            Some(cursor) => {
                bounded(cursor, MAX_CURSOR_ARG, "cursor")?;
                // The cursor is the last emitted node id, so it has to be one.
                engram_graph::NodeId::parse(cursor).map_err(|_| invalid(MALFORMED_CURSOR))?;
                Some(cursor.to_owned())
            }
        };
        let limit = view_limit(limit, graph_view::DEFAULT_LIMIT, graph_view::MAX_LIMIT)?;

        graph_view::level(
            self,
            &w,
            &GraphParams {
                level,
                focus,
                depth,
                limit,
                cursor,
            },
        )
    }

    // -----------------------------------------------------------------------
    // journal
    // -----------------------------------------------------------------------

    pub fn journal(
        &self,
        repo: Option<RepoId>,
        op: &str,
        actor: &str,
        subject: Option<&str>,
        payload: &str,
    ) -> RpcResult<()> {
        self.with_store(|s| insert_journal(s.conn(), repo, op, actor, subject, payload))
    }

    /// Record a settled burst and its snapshot. Called from a repo thread.
    pub fn record_burst(
        &self,
        w: &Arc<Watched>,
        burst: &engram_watch::ClosedBurst,
        snapshot: &engram_git::Snapshot,
        before: Option<SnapshotId>,
    ) -> RpcResult<()> {
        let intent = w.open_intent();
        let attribution = if intent.is_some() {
            Attribution::Declared
        } else {
            Attribution::Unattributed
        };

        let decision = self.sync_gate.decide(w);
        let enqueued = self.with_store(|s| {
            // Burst, its file changes, its journal row and its outbox reference: one
            // transaction, so they commit together (AC-11) and capture pays one commit where
            // it used to pay one per statement.
            let tx = s.conn().unchecked_transaction().map_err(internal)?;
            let c: &rusqlite::Connection = &tx;
            c.execute(
                "INSERT INTO burst(id, repo_id, intent_id, attribution, attribution_confidence,
                                   before_snapshot_id, snapshot_id, opened_at, closed_at,
                                   close_reason, file_change_count, event_count)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                rusqlite::params![
                    burst.id,
                    w.repo_id,
                    intent,
                    attribution,
                    i64::from(attribution.default_confidence()),
                    before,
                    snapshot.id,
                    burst.opened_at,
                    burst.closed_at,
                    burst.reason,
                    u32::try_from(burst.paths.len()).unwrap_or(u32::MAX),
                    burst.event_count,
                ],
            )
            .map_err(internal)?;

            for (path, origin) in &burst.paths {
                let exists = w.root.join(path).symlink_metadata().is_ok();
                c.execute(
                    "INSERT OR REPLACE INTO file_change(burst_id, path, repo_id, at, change_kind,
                                                        origin, tracked)
                     VALUES (?1,?2,?3,?4,?5,?6,1)",
                    rusqlite::params![
                        burst.id,
                        path,
                        w.repo_id,
                        burst.closed_at,
                        if exists {
                            engram_core::ChangeKind::Modify
                        } else {
                            engram_core::ChangeKind::Delete
                        },
                        origin,
                    ],
                )
                .map_err(internal)?;
            }
            insert_journal(
                c,
                Some(w.repo_id),
                "burst_close",
                "daemon",
                Some(&burst.id.to_string()),
                &serde_json::json!({
                    "files": burst.paths.len(),
                    "reason": burst.reason.as_str(),
                    "snapshot": snapshot.id.to_string(),
                })
                .to_string(),
            )?;
            let n = sync_gate::write(
                c,
                decision,
                w.repo_id,
                engram_core::OutboxKind::Burst,
                &burst.id.to_string(),
                burst.closed_at,
            )
            .map_err(internal)?;
            tx.commit().map_err(internal)?;
            Ok(n)
        })?;
        self.sync_gate.note_enqueued(u64::from(enqueued));
        Ok(())
    }
}

/// The merge rule of [`Engine::merge_imports`], on edges already read: one copy, shared with
/// the sync thread's restore blast summary, which reads the same edges on its own connection.
///
/// An importer with confidence ≥ 85 is `high`; a co-change `low` is promoted to `medium` by an
/// import; an import-only file is `high` or `medium` by confidence. Dependencies sort first.
/// No edges leaves `out` exactly as it was.
pub(crate) fn merge_import_edges(
    edges: Vec<engram_store::ImportEdge>,
    out: &mut Vec<engram_rpc::Coupled>,
    limit: u32,
) {
    if edges.is_empty() {
        return;
    }

    // Grouped by importing file: one file may reference several paths in the change set,
    // and naming them all is what makes the warning actionable.
    let mut by_file: std::collections::BTreeMap<
        String,
        (Vec<String>, String, u8, Vec<String>),
    > = std::collections::BTreeMap::new();
    for e in edges {
        let slot = by_file.entry(e.from).or_insert_with(|| {
            (Vec::new(), e.how.clone(), e.confidence, Vec::new())
        });
        slot.0.push(e.to);
        if e.confidence > slot.2 {
            slot.1 = e.how;
            slot.2 = e.confidence;
        }
        slot.3.extend(e.symbols);
    }

    for (path, (mut targets, how, confidence, mut symbols)) in by_file {
        targets.sort();
        targets.dedup();
        symbols.sort();
        symbols.dedup();
        match out.iter_mut().find(|c| c.path == path) {
            Some(existing) => {
                existing.imports = targets;
                existing.import_how = Some(how);
                existing.symbols = symbols;
                // An import is evidence the co-change numbers cannot supply, so a file
                // that was only weakly correlated is promoted once it turns out to
                // actually reference the change set.
                if confidence >= 85 {
                    existing.risk = "high".to_owned();
                } else if existing.risk == "low" {
                    existing.risk = "medium".to_owned();
                }
            }
            None => out.push(engram_rpc::Coupled {
                path,
                // No shared bursts: this file has never been edited alongside the change
                // set, and is here purely because it references it. Reporting zero
                // support is the honest answer rather than a fabricated count.
                support: 0,
                own_bursts: 0,
                confidence,
                risk: if confidence >= 85 { "high" } else { "medium" }.to_owned(),
                imports: targets,
                import_how: Some(how),
                symbols,
                changed_symbols: Vec::new(),
            }),
        }
    }

    // Dependencies first, then by risk, so the causal evidence leads.
    out.sort_by(|a, b| {
        b.is_dependency()
            .cmp(&a.is_dependency())
            .then(risk_rank(&b.risk).cmp(&risk_rank(&a.risk)))
            .then(b.confidence.cmp(&a.confidence))
            .then(a.path.cmp(&b.path))
    });
    out.truncate(limit as usize);
}

/// One journal row, on the caller's connection (so a caller's open transaction covers it).
fn insert_journal(
    conn: &rusqlite::Connection,
    repo: Option<RepoId>,
    op: &str,
    actor: &str,
    subject: Option<&str>,
    payload: &str,
) -> RpcResult<()> {
    conn.execute(
        "INSERT INTO journal(repo_id, at, op, actor, subject_id, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![repo, Micros::now(), op, actor, subject, payload],
    )
    .map_err(internal)?;
    Ok(())
}

/// The gate as the index says it was when the daemon last stopped: client mode from
/// `sync_config`, and the pending outbox count. A read failure starts in local mode, which
/// writes nothing, and says so.
fn load_sync_gate(store: &Store) -> SyncGate {
    let c = store.conn();
    let client = match engram_store::sync_config::read(c) {
        Ok(cfg) => cfg.mode == engram_core::SyncMode::Client,
        Err(e) => {
            tracing::warn!(error = %e, "could not read the sync mode; starting in local mode");
            false
        }
    };
    let pending = engram_store::outbox::pending_count(c).unwrap_or(0);
    SyncGate::new(client, pending)
}

/// Store coupling to wire coupling.
///
/// The risk tier is computed before the path is moved out, which is the only subtlety: it is
/// derived from the other fields rather than stored, so it has to be read first.
pub(crate) fn coupled_from(c: engram_store::Coupling) -> engram_rpc::Coupled {
    let risk = c.risk().as_str().to_owned();
    engram_rpc::Coupled {
        path: c.path,
        support: c.support,
        own_bursts: c.own_bursts,
        confidence: c.confidence,
        risk,
        imports: Vec::new(),
        import_how: None,
        symbols: Vec::new(),
        changed_symbols: Vec::new(),
    }
}

/// Severity of a risk label, ascending. Mirrors `engram_store::Risk::rank` across the wire,
/// where the tier is a string.
const fn risk_rank(risk: &str) -> u8 {
    match risk.as_bytes() {
        b"high" => 2,
        b"medium" => 1,
        _ => 0,
    }
}

fn path_filter(paths: &[String]) -> RpcResult<engram_git::PathFilter> {
    if paths.is_empty() {
        return Ok(engram_git::PathFilter::All);
    }
    let mut set = std::collections::BTreeSet::new();
    for p in paths {
        set.insert(RelPath::new(p.clone()).map_err(|e| invalid(e.to_string()))?);
    }
    Ok(engram_git::PathFilter::Only(set))
}

/// The refusal for a restore scoped to an intent that recorded no file changes (G5).
fn empty_intent_restore(id: &str, target: &SnapshotId) -> RpcError {
    refused(format!(
        "intent {id} recorded no file changes, so a restore scoped to it has no paths and \
         nothing was changed. To make the whole working tree match a snapshot, run \
         `engram restore {target}`; it deletes files created after that snapshot."
    ))
}

fn parse_cursor(c: &str) -> RpcResult<engram_store::queries::TimelineCursor> {
    let (at, id) = c
        .split_once(':')
        .ok_or_else(|| invalid("malformed cursor"))?;
    Ok(engram_store::queries::TimelineCursor {
        started_at: Micros(at.parse().map_err(|_| invalid("malformed cursor"))?),
        id: id.parse().map_err(|_| invalid("malformed cursor"))?,
    })
}

fn summary_from(i: &engram_store::queries::IntentSummary) -> IntentSummary {
    IntentSummary {
        id: i.id.to_string(),
        title: i.title.clone(),
        source: i.source.to_string(),
        agent: i.agent.clone(),
        status: i.status.to_string(),
        confidence: i.confidence,
        started_at: i.started_at.0,
        ended_at: i.ended_at.map(|m| m.0),
        files: i.file_count,
        bursts: i.burst_count,
        before_snapshot: i.before_snapshot_id.map(|s| s.to_string()),
        latest_snapshot: None,
        kind: None,
        in_run: None,
        run_candidates: Vec::new(),
    }
}

fn snapshot_info(snap: &engram_git::Snapshot, intent: Option<IntentId>) -> SnapshotInfo {
    SnapshotInfo {
        id: snap.id.to_string(),
        commit: snap.commit.to_string(),
        tree: snap.tree.to_string(),
        kind: snap.kind.to_string(),
        fidelity: snap.fidelity.to_string(),
        created_at: Micros::now().0,
        files: snap.file_count,
        omissions: u32::try_from(snap.omissions.len()).unwrap_or(u32::MAX),
        intent_id: intent.map(|i| i.to_string()),
        intent_title: None,
    }
}

fn source_actor(source: IntentSource) -> &'static str {
    match source {
        IntentSource::Mcp => "mcp",
        IntentSource::Hook => "hook",
        IntentSource::Adapter => "adapter",
        IntentSource::Editor => "extension",
        _ => "cli",
    }
}

/// `text` cut to at most `max` bytes, on a character boundary.
fn truncate_on_char(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn canonical(path: &str) -> RpcResult<PathBuf> {
    PathBuf::from(path)
        .canonicalize()
        .map_err(|e| invalid(format!("{path}: {e}")))
}

fn tracked_paths(worktree: &Worktree) -> std::collections::HashSet<String> {
    // Read from the git index via a subprocess. gitoxide can read the index, but shelling out
    // here keeps the dependency surface smaller for something called once per attach, and it
    // is guaranteed to agree with whatever git the user actually has.
    let out = std::process::Command::new("git")
        .current_dir(worktree.root())
        .args(["ls-files", "-z"])
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => std::collections::HashSet::new(),
    }
}

#[cfg(test)]
mod view_validation_tests {
    //! §12's validation, for the parts of it that are a decision about the request rather than
    //! a question for the store. These live here because §12 puts validation in the Engine
    //! method so the CLI and the HTTP caller get one sentence for one mistake; they are
    //! testable here because the decisions are free functions over their inputs.

    use super::{
        COUPLING_MAX_LIMIT, HEALTH_DEFAULT_LIMIT, HEALTH_MAX_LIMIT, check_limit, check_window,
        graph_depth, parse_lens, view_limit,
    };
    use crate::views::health::HealthDimension;
    use engram_rpc::ErrorKind;

    #[test]
    fn a_window_on_dead_code_is_refused_naming_the_dimensions_that_walk_history() {
        // M4: dead_code walks no history, so a window there was accepted and ignored.
        let e = check_window(HealthDimension::DeadCode, Some(7)).expect_err("no walk to bound");
        assert_eq!(e.kind, ErrorKind::InvalidArgument);
        assert!(
            e.message.contains("hotspots, ownership and trend"),
            "{}",
            e.message
        );
        assert!(check_window(HealthDimension::DeadCode, None).is_ok());
        for d in [
            HealthDimension::Hotspots,
            HealthDimension::Ownership,
            HealthDimension::Trend,
        ] {
            assert!(check_window(d, Some(7)).is_ok(), "{d:?} walks history");
        }
    }

    #[test]
    fn a_limit_on_trend_is_refused() {
        let e = check_limit(HealthDimension::Trend, Some(5)).expect_err("12 buckets, always");
        assert_eq!(e.kind, ErrorKind::InvalidArgument);
        assert!(e.message.contains("12 weekly buckets"), "{}", e.message);
        assert!(check_limit(HealthDimension::Trend, None).is_ok());
        for d in [
            HealthDimension::Hotspots,
            HealthDimension::Ownership,
            HealthDimension::DeadCode,
        ] {
            assert!(check_limit(d, Some(5)).is_ok(), "{d:?} has rows to limit");
        }
    }

    #[test]
    fn depth_is_refused_where_it_cannot_change_the_answer() {
        use engram_graph::{Level, NodeId};
        let file = NodeId::File("src/a.rs".to_owned());
        let sym = NodeId::Symbol {
            file: "src/a.rs".to_owned(),
            name: "f".to_owned(),
        };
        let module = NodeId::Module("src".to_owned());
        // Accepted, and defaulted when omitted, exactly where a walk has a start node.
        assert_eq!(
            graph_depth(Level::File, Some(&file), Some(2)).unwrap(),
            Some(2)
        );
        assert_eq!(
            graph_depth(Level::File, Some(&sym), Some(3)).unwrap(),
            Some(3)
        );
        assert_eq!(
            graph_depth(Level::File, Some(&file), None).unwrap(),
            Some(crate::views::graph::DEFAULT_DEPTH)
        );
        // Omitted elsewhere: nothing applied, and the response says so with `None`.
        assert_eq!(graph_depth(Level::Module, None, None).unwrap(), None);
        // Refused elsewhere.
        for (level, focus) in [
            (Level::Repo, None),
            (Level::Module, None),
            (Level::Module, Some(&module)),
            (Level::File, None),
            (Level::File, Some(&module)),
            (Level::Symbol, Some(&file)),
        ] {
            let e = graph_depth(level, focus, Some(2)).expect_err("depth changes nothing here");
            assert_eq!(e.kind, ErrorKind::InvalidArgument);
            assert!(
                e.message
                    .contains("only at the file level with a file: or sym: focus"),
                "{}",
                e.message
            );
        }
        // The maximum still holds where depth applies.
        assert!(graph_depth(Level::File, Some(&file), Some(99)).is_err());
    }

    #[test]
    fn a_lens_belongs_to_the_one_dimension_that_publishes_a_composite() {
        assert_eq!(
            parse_lens(HealthDimension::Hotspots, Some("churn")).unwrap(),
            Some(engram_graph::Dimension::Churn)
        );
        // Omitting it is not a default: no lens means no leading column was chosen.
        assert_eq!(parse_lens(HealthDimension::Hotspots, None).unwrap(), None);

        for dimension in [
            HealthDimension::Ownership,
            HealthDimension::DeadCode,
            HealthDimension::Trend,
        ] {
            let e = parse_lens(dimension, Some("churn"))
                .expect_err("a lens on a dimension with no composite is a mistake, not a no-op");
            assert_eq!(e.kind, ErrorKind::InvalidArgument);
            assert!(
                e.message.contains("hotspots dimension only"),
                "the message must name the one dimension that accepts it: {}",
                e.message
            );
        }
    }

    #[test]
    fn an_unknown_lens_names_the_tokens_it_could_have_been() {
        let e = parse_lens(HealthDimension::Hotspots, Some("complexity"))
            .expect_err("a dimension this product does not cover is not a lens");
        assert_eq!(e.kind, ErrorKind::InvalidArgument);
        for token in engram_graph::Dimension::ALL.iter().map(|d| d.token()) {
            assert!(
                e.message.contains(token),
                "the message must list {token}: {}",
                e.message
            );
        }
    }

    #[test]
    fn a_limit_above_the_maximum_is_refused_and_never_quietly_clamped() {
        // A client that asked for 10 000 and received 500 without being told has no way to know
        // its answer is a page, which is why this errors rather than clamping.
        let e = view_limit(Some(10_000), HEALTH_DEFAULT_LIMIT, HEALTH_MAX_LIMIT)
            .expect_err("above the maximum");
        assert_eq!(e.kind, ErrorKind::InvalidArgument);
        assert!(e.message.contains("500"), "{}", e.message);

        assert_eq!(
            view_limit(None, HEALTH_DEFAULT_LIMIT, HEALTH_MAX_LIMIT).unwrap(),
            HEALTH_DEFAULT_LIMIT
        );
        // Zero is a limit nobody can have meant, so it reads as absent rather than as "no rows".
        assert_eq!(
            view_limit(Some(0), HEALTH_DEFAULT_LIMIT, HEALTH_MAX_LIMIT).unwrap(),
            HEALTH_DEFAULT_LIMIT
        );
        assert_eq!(
            view_limit(Some(COUPLING_MAX_LIMIT), 500, COUPLING_MAX_LIMIT).unwrap(),
            COUPLING_MAX_LIMIT,
            "the maximum itself is allowed"
        );
    }
}

#[cfg(test)]
mod attach_tests {
    use super::Engine;
    use engram_store::Store;

    fn git_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let out = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["init", "--quiet", "--initial-branch=main"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir.path())
            .output()
            .expect("run git init");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::write(dir.path().join("a.rs"), "fn main() {}\n").unwrap();
        dir
    }

    #[test]
    fn two_concurrent_attaches_of_one_root_start_one_watch_thread() {
        // Both used to pass the `lookup` check before either inserted, and each started its own
        // watcher. The re-attach thread racing an `engram init` at start made it likely.
        let repo = git_repo();
        let root = repo.path().canonicalize().unwrap().display().to_string();
        let engine = Engine::new(Store::open_in_memory().unwrap());

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let engine = engine.clone();
                let barrier = barrier.clone();
                let root = root.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    engine.attach(&root).map(|info| info.repo_id)
                })
            })
            .collect();
        let ids: Vec<String> = handles
            .into_iter()
            .map(|h| h.join().unwrap().expect("attach"))
            .collect();

        assert_eq!(ids[0], ids[1], "one repository row");
        assert_eq!(engine.threads.lock().unwrap().len(), 1, "one watch thread");
        assert_eq!(engine.repos.lock().unwrap().len(), 1);
        let attaches: i64 = engine
            .with_store(|s| {
                Ok(s.conn()
                    .query_row(
                        "SELECT COUNT(*) FROM journal WHERE op = 'repo_attach'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap())
            })
            .unwrap();
        assert_eq!(
            attaches, 1,
            "the second attach found the first and did nothing"
        );
        engine.shutdown_watchers();
    }

    #[test]
    fn a_long_reason_is_cut_on_a_character_boundary() {
        let text = "é".repeat(400); // 800 bytes, two per character
        let cut = super::truncate_on_char(&text, super::MAX_WATCH_ERROR);
        assert!(cut.len() <= super::MAX_WATCH_ERROR);
        assert_eq!(cut.len(), 512);
        assert_eq!(super::truncate_on_char("short", 512), "short");
        assert_eq!(super::truncate_on_char("aé", 2), "a");
    }
}

/// The sync outbox at each write site (design §4.1): AC-11 fault injection (an outbox insert
/// that fails takes the event row down with it), the plain case (both commit), the touch
/// case (a later change folds into the pending row), and the gate inputs of §13.1.
#[cfg(test)]
mod sync_outbox_tests {
    use super::*;

    fn git_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let out = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["init", "--quiet", "--initial-branch=main"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir.path())
            .output()
            .expect("run git init");
        assert!(out.status.success());
        std::fs::write(dir.path().join("a.rs"), "fn main() {}\n").unwrap();
        dir
    }

    struct Fx {
        _dir: tempfile::TempDir,
        engine: Arc<Engine>,
        w: Arc<Watched>,
        root: String,
    }

    /// A registered repository with no watch thread: every write below is driven by hand, so
    /// nothing races the assertions.
    fn fx(client: bool, opted_in: bool) -> Fx {
        let dir = git_repo();
        let root_path = dir.path().canonicalize().unwrap();
        let root = root_path.display().to_string();
        let engine = Engine::new(Store::open_in_memory().unwrap());
        engine.sync_gate.set_client(client);
        let worktree = Worktree::discover(&root).unwrap();
        let git_dir = worktree.git_dir().to_path_buf();
        let repo_id = engine
            .upsert_repo_row(&root_path, &git_dir, &worktree)
            .unwrap();
        let policy = Policy::new(
            PolicyConfig::default(),
            &root_path,
            &git_dir,
            tracked_paths(&worktree),
        );
        let w = Arc::new(Watched::new(repo_id, root_path.clone(), git_dir, policy));
        if opted_in {
            engine
                .with_store(|s| {
                    engram_store::sync_config::enable_repo(
                        s.conn(),
                        repo_id,
                        None,
                        "repo",
                        Micros(0),
                    )
                    .map_err(internal)
                })
                .unwrap();
        }
        w.set_sync_enabled(opted_in);
        engine.repos.lock().unwrap().insert(root_path, w.clone());
        Fx {
            _dir: dir,
            engine,
            w,
            root,
        }
    }

    fn sql(engine: &Engine, stmt: &str) {
        engine
            .with_store(|s| {
                s.conn().execute_batch(stmt).unwrap();
                Ok(())
            })
            .unwrap();
    }

    fn count(engine: &Engine, query: &str) -> i64 {
        engine
            .with_store(|s| Ok(s.conn().query_row(query, [], |r| r.get(0)).unwrap()))
            .unwrap()
    }

    /// `(kind, subject, touch)` of every outbox row, oldest first.
    fn outbox(engine: &Engine) -> Vec<(String, String, i64)> {
        engine
            .with_store(|s| {
                let mut stmt = s
                    .conn()
                    .prepare("SELECT kind, subject_id, touch FROM sync_outbox ORDER BY seq")
                    .unwrap();
                Ok(stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap())
            })
            .unwrap()
    }

    fn outbox_of(engine: &Engine, kind: &str) -> Vec<(String, i64)> {
        outbox(engine)
            .into_iter()
            .filter(|(k, _, _)| k == kind)
            .map(|(_, s, t)| (s, t))
            .collect()
    }

    /// A trigger that fails every outbox insert of one kind, so the other writes of the same
    /// call (the pre-intent snapshot of `intent_begin`, say) still go through.
    fn fail_outbox(engine: &Engine, kind: &str) {
        sql(
            engine,
            &format!(
                "CREATE TEMP TRIGGER fail_outbox BEFORE INSERT ON sync_outbox
                 WHEN NEW.kind = '{kind}' BEGIN SELECT RAISE(ABORT, 'injected'); END;"
            ),
        );
    }

    fn heal(engine: &Engine) {
        sql(engine, "DROP TRIGGER temp.fail_outbox;");
    }

    fn pending(engine: &Engine, kind: engram_core::OutboxKind, subject: &str, repo: RepoId) {
        engine
            .with_store(|s| {
                engram_store::outbox::enqueue(
                    s.conn(),
                    &engram_store::outbox::Enqueue {
                        repo,
                        kind,
                        subject,
                        now: Micros(1),
                    },
                )
                .map_err(internal)
            })
            .unwrap();
    }

    fn begin(f: &Fx) -> RpcResult<IntentDetail> {
        f.engine
            .intent_begin(Some(&f.root), "fix the parser", Some("body"), None, None)
    }

    #[test]
    fn intent_begin_commits_the_intent_and_its_reference_together() {
        let f = fx(true, true);
        fail_outbox(&f.engine, "intent");
        let err = begin(&f).unwrap_err();
        assert!(err.message.contains("injected"), "{}", err.message);
        assert_eq!(count(&f.engine, "SELECT COUNT(*) FROM intent"), 0);
        assert!(outbox_of(&f.engine, "intent").is_empty());

        heal(&f.engine);
        let intent = begin(&f).unwrap();
        assert_eq!(count(&f.engine, "SELECT COUNT(*) FROM intent"), 1);
        assert_eq!(outbox_of(&f.engine, "intent"), vec![(intent.summary.id, 0)]);
        assert_eq!(
            f.engine.sync_gate.outbox_len(),
            u64::try_from(count(
                &f.engine,
                "SELECT COUNT(*) FROM sync_outbox WHERE state='pending'"
            ))
            .unwrap(),
            "the counter follows the commits"
        );
    }

    #[test]
    fn intent_end_closes_and_re_enqueues_atomically_and_only_once() {
        let f = fx(true, true);
        let id = begin(&f).unwrap().summary.id;

        // Fault: the end rolls back with its reference.
        fail_outbox(&f.engine, "intent");
        assert!(f.engine.intent_end(&id, "success").is_err());
        assert_eq!(
            count(
                &f.engine,
                "SELECT COUNT(*) FROM intent WHERE status = 'open'"
            ),
            1,
            "the UPDATE rolled back"
        );
        assert_eq!(outbox_of(&f.engine, "intent"), vec![(id.clone(), 0)]);
        heal(&f.engine);

        // Touch: the pending row from begin absorbs the end.
        f.engine.intent_end(&id, "success").unwrap();
        assert_eq!(outbox_of(&f.engine, "intent"), vec![(id.clone(), 1)]);

        // A second end changes nothing and writes nothing (review LOW-6).
        let err = f.engine.intent_end(&id, "failure").unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
        assert_eq!(outbox_of(&f.engine, "intent"), vec![(id, 1)]);
    }

    #[test]
    fn intent_end_on_a_fresh_outbox_inserts_a_new_row() {
        let f = fx(true, true);
        let id = begin(&f).unwrap().summary.id;
        sql(&f.engine, "DELETE FROM sync_outbox;");
        f.engine.sync_gate.set_outbox_len(0);
        f.engine.intent_end(&id, "success").unwrap();
        assert_eq!(outbox_of(&f.engine, "intent"), vec![(id, 0)]);
        assert_eq!(f.engine.sync_gate.outbox_len(), 1);
    }

    #[test]
    fn intent_end_of_a_detached_opted_in_repository_uses_the_sql_fallback() {
        let f = fx(true, true);
        let id = begin(&f).unwrap().summary.id;
        sql(&f.engine, "DELETE FROM sync_outbox;");
        f.engine.repos.lock().unwrap().clear();
        f.engine.intent_end(&id, "success").unwrap();
        assert_eq!(outbox_of(&f.engine, "intent"), vec![(id, 0)]);
    }

    #[test]
    fn a_repository_that_is_not_opted_in_enqueues_nothing() {
        let f = fx(true, false);
        let id = begin(&f).unwrap().summary.id;
        f.engine.intent_end(&id, "success").unwrap();
        // Detached too: the SQL fallback finds no opt-in either.
        let id2 = begin(&f).unwrap().summary.id;
        f.engine.repos.lock().unwrap().clear();
        f.engine.intent_end(&id2, "success").unwrap();
        assert!(outbox(&f.engine).is_empty(), "{:?}", outbox(&f.engine));
        assert_eq!(f.engine.sync_gate.outbox_len(), 0);
    }

    #[test]
    fn local_mode_writes_no_outbox_row_anywhere() {
        let f = fx(false, true);
        let id = begin(&f).unwrap().summary.id;
        f.engine.intent_end(&id, "success").unwrap();
        let snap = f
            .engine
            .capture(&f.w, SnapshotKind::Checkpoint, None, Some("label"), None)
            .unwrap();
        f.engine
            .record_burst(&f.w, &closed_burst(), &snap, None)
            .unwrap();
        assert!(outbox(&f.engine).is_empty());
        assert_eq!(
            count(
                &f.engine,
                "SELECT COUNT(*) FROM sync_repo WHERE gap_count > 0"
            ),
            0
        );
    }

    fn closed_burst() -> engram_watch::ClosedBurst {
        engram_watch::ClosedBurst {
            id: engram_core::BurstId::new(),
            opened_at: Micros(10),
            closed_at: Micros(20),
            reason: engram_core::BurstCloseReason::Quiet,
            paths: [("a.rs".to_owned(), engram_core::Origin::FsWrite)]
                .into_iter()
                .collect(),
            event_count: 3,
            continues: None,
        }
    }

    #[test]
    fn record_burst_writes_burst_files_journal_and_reference_in_one_transaction() {
        let f = fx(true, true);
        let snap = f
            .engine
            .capture(&f.w, SnapshotKind::Burst, None, None, None)
            .unwrap();
        let burst = closed_burst();
        let bid = burst.id.to_string();

        fail_outbox(&f.engine, "burst");
        assert!(f.engine.record_burst(&f.w, &burst, &snap, None).is_err());
        assert_eq!(count(&f.engine, "SELECT COUNT(*) FROM burst"), 0);
        assert_eq!(count(&f.engine, "SELECT COUNT(*) FROM file_change"), 0);
        assert_eq!(
            count(
                &f.engine,
                "SELECT COUNT(*) FROM journal WHERE op = 'burst_close'"
            ),
            0
        );
        assert!(outbox_of(&f.engine, "burst").is_empty());
        heal(&f.engine);

        f.engine.record_burst(&f.w, &burst, &snap, None).unwrap();
        assert_eq!(count(&f.engine, "SELECT COUNT(*) FROM burst"), 1);
        assert_eq!(count(&f.engine, "SELECT COUNT(*) FROM file_change"), 1);
        assert_eq!(
            count(
                &f.engine,
                "SELECT COUNT(*) FROM journal WHERE op = 'burst_close'"
            ),
            1
        );
        assert_eq!(outbox_of(&f.engine, "burst"), vec![(bid, 0)]);

        // Touch: a pending row for the subject already exists.
        let again = closed_burst();
        pending(
            &f.engine,
            engram_core::OutboxKind::Burst,
            &again.id.to_string(),
            f.w.repo_id,
        );
        f.engine.record_burst(&f.w, &again, &snap, None).unwrap();
        assert!(outbox_of(&f.engine, "burst").contains(&(again.id.to_string(), 1)));
    }

    #[test]
    fn record_snapshot_commits_the_row_its_omissions_and_its_reference_together() {
        let f = fx(true, true);
        fail_outbox(&f.engine, "snapshot");
        assert!(
            f.engine
                .capture(&f.w, SnapshotKind::Checkpoint, None, Some("cp"), None)
                .is_err()
        );
        assert_eq!(count(&f.engine, "SELECT COUNT(*) FROM snapshot"), 0);
        assert!(outbox(&f.engine).is_empty());
        heal(&f.engine);

        let snap = f
            .engine
            .capture(
                &f.w,
                SnapshotKind::Checkpoint,
                None,
                Some("before the refactor"),
                None,
            )
            .unwrap();
        assert_eq!(
            outbox_of(&f.engine, "snapshot"),
            vec![(snap.id.to_string(), 0)]
        );
        let note: Option<String> = f
            .engine
            .with_store(|s| {
                Ok(s.conn()
                    .query_row(
                        "SELECT note FROM snapshot WHERE id = ?1",
                        rusqlite::params![snap.id],
                        |r| r.get(0),
                    )
                    .unwrap())
            })
            .unwrap();
        assert_eq!(
            note.as_deref(),
            Some("before the refactor"),
            "checkpoint label kept"
        );

        // Touch, and `Skip` writes nothing.
        let worktree = f.w.open_worktree().unwrap();
        let fresh = |kind| {
            Snapshotter::new(&worktree, f.w.policy())
                .capture_full(
                    kind,
                    &CaptureContext::default(),
                    &mut *f.w.cache.lock().unwrap(),
                )
                .unwrap()
        };
        let touched = fresh(SnapshotKind::Manual);
        pending(
            &f.engine,
            engram_core::OutboxKind::Snapshot,
            &touched.id.to_string(),
            f.w.repo_id,
        );
        f.engine
            .record_snapshot(f.w.repo_id, &touched, None, None, Decision::Enqueue)
            .unwrap();
        assert!(outbox_of(&f.engine, "snapshot").contains(&(touched.id.to_string(), 1)));
        let skipped = fresh(SnapshotKind::Boundary);
        f.engine
            .record_snapshot(f.w.repo_id, &skipped, None, None, Decision::Skip)
            .unwrap();
        assert!(
            !outbox_of(&f.engine, "snapshot")
                .iter()
                .any(|(s, _)| *s == skipped.id.to_string())
        );
    }

    #[test]
    fn over_the_cap_an_event_is_counted_as_a_gap_not_queued() {
        let f = fx(true, true);
        f.engine.sync_gate.set_outbox_len(sync_gate::OUTBOX_CAP);
        begin(&f).unwrap();
        assert!(outbox(&f.engine).is_empty());
        // The pre-intent snapshot and the intent.
        assert_eq!(
            count(&f.engine, "SELECT gap_count FROM sync_repo"),
            2,
            "both events are recorded as missing"
        );
    }

    #[test]
    fn attaching_an_opted_in_repository_enqueues_its_boundary_snapshot() {
        let dir = git_repo();
        let root_path = dir.path().canonicalize().unwrap();
        let root = root_path.display().to_string();
        let engine = Engine::new(Store::open_in_memory().unwrap());
        engine.sync_gate.set_client(true);
        // Recorded and opted in by an earlier run.
        let worktree = Worktree::discover(&root).unwrap();
        let repo = engine
            .upsert_repo_row(&root_path, worktree.git_dir(), &worktree)
            .unwrap();
        engine
            .with_store(|s| {
                engram_store::sync_config::enable_repo(s.conn(), repo, None, "r", Micros(0))
                    .map_err(internal)
            })
            .unwrap();
        engine.attach(&root).unwrap();
        let rows = outbox(&engine);
        engine.shutdown_watchers();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, "snapshot");
        assert_eq!(engine.sync_gate.outbox_len(), 1);
    }
}

/// The two refactors the sync thread needs (design §5.5, §6.5 step 3) change no answer.
#[cfg(test)]
mod sync_read_tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn the_hotspots_summary_on_a_scratch_reader_is_the_local_view() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "--quiet", "--initial-branch=main"]);
        for (i, body) in ["fn a() {}\n", "fn b() {}\n", "fn c() {}\n"]
            .iter()
            .enumerate()
        {
            std::fs::write(root.join(format!("f{i}.rs")), body).unwrap();
            git(&root, &["add", "-A"]);
            git(
                &root,
                &["commit", "--quiet", "-m", &format!("fix: change {i}")],
            );
        }
        std::fs::write(root.join("f0.rs"), "fn a() { 1; }\n").unwrap();
        git(&root, &["commit", "--quiet", "-am", "fix: again"]);

        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("engram.db");
        let engine = Engine::new(Store::open_writer(&db).unwrap());
        let worktree = Worktree::discover(root.to_str().unwrap()).unwrap();
        let git_dir = worktree.git_dir().to_path_buf();
        let repo = engine.upsert_repo_row(&root, &git_dir, &worktree).unwrap();
        let policy = Policy::new(
            PolicyConfig::default(),
            &root,
            &git_dir,
            tracked_paths(&worktree),
        );
        let w = Arc::new(Watched::new(repo, root.clone(), git_dir, policy));
        engine
            .capture(&w, SnapshotKind::Boundary, None, None, None)
            .unwrap();

        let params = crate::views::health::HealthParams {
            dimension: crate::views::health::HealthDimension::Hotspots,
            window_days: DEFAULT_WINDOW_DAYS,
            lens: None,
            limit: crate::views::health::SUMMARY_ROWS,
        };
        let local = crate::views::health::report(&engine, &w, &params).unwrap();
        let reader = Store::open_scratch_reader(&db).unwrap();
        let summary = crate::views::health::hotspots_summary(reader.conn(), &w).unwrap();

        fn without_timing(mut v: serde_json::Value) -> serde_json::Value {
            match &mut v {
                serde_json::Value::Object(m) => {
                    m.remove("build_ms");
                    for x in m.values_mut() {
                        *x = without_timing(x.take());
                    }
                }
                serde_json::Value::Array(a) => {
                    for x in a.iter_mut() {
                        *x = without_timing(x.take());
                    }
                }
                _ => {}
            }
            v
        }
        let local = without_timing(serde_json::to_value(&local).unwrap());
        let summary = without_timing(serde_json::to_value(&summary).unwrap());
        assert!(
            local.to_string().contains("f0.rs"),
            "the fixture must produce rows: {local}"
        );
        assert_eq!(local, summary);
    }

    fn coupled(path: &str, risk: &str) -> engram_rpc::Coupled {
        engram_rpc::Coupled {
            path: path.into(),
            support: 3,
            own_bursts: 4,
            confidence: 40,
            risk: risk.into(),
            imports: Vec::new(),
            import_how: None,
            symbols: Vec::new(),
            changed_symbols: Vec::new(),
        }
    }

    fn edge(from: &str, to: &str, confidence: u8) -> engram_store::ImportEdge {
        engram_store::ImportEdge {
            from: from.into(),
            to: to.into(),
            lang: "rust".into(),
            how: "use".into(),
            confidence,
            symbols: vec!["S".into()],
        }
    }

    #[test]
    fn the_import_merge_rule_is_the_one_merge_imports_applied() {
        // No edges: nothing changes, not even the order.
        let mut out = vec![coupled("z.rs", "low"), coupled("a.rs", "high")];
        merge_import_edges(Vec::new(), &mut out, 50);
        assert_eq!(
            out.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
            ["z.rs", "a.rs"]
        );

        let mut out = vec![coupled("weak.rs", "low"), coupled("strong.rs", "low")];
        merge_import_edges(
            vec![
                edge("weak.rs", "lib.rs", 60),
                edge("strong.rs", "lib.rs", 90),
                edge("new_hi.rs", "lib.rs", 85),
                edge("new_mid.rs", "lib.rs", 50),
                edge("new_hi.rs", "api.rs", 70),
            ],
            &mut out,
            50,
        );
        let by = |p: &str| out.iter().find(|c| c.path == p).unwrap().clone();
        assert_eq!(by("weak.rs").risk, "medium", "a weak co-change is promoted");
        assert_eq!(by("strong.rs").risk, "high");
        assert_eq!(by("new_hi.rs").risk, "high");
        assert_eq!(
            by("new_hi.rs").support,
            0,
            "import-only files claim no co-change"
        );
        assert_eq!(by("new_hi.rs").imports, ["api.rs", "lib.rs"]);
        assert_eq!(by("new_mid.rs").risk, "medium");
        assert_eq!(
            out[0].risk, "high",
            "dependencies first, then by risk: {out:?}"
        );

        merge_import_edges(vec![edge("x.rs", "lib.rs", 90)], &mut out, 2);
        assert_eq!(out.len(), 2, "the limit applies after the merge");
    }
}
