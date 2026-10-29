//! Wire types and transport for the daemon socket.
//!
//! JSON-RPC-shaped, newline-delimited, over a Unix domain socket. One schema, three
//! consumers: the CLI, the MCP bridge, and eventually the IDE extension. Defining the calls
//! as a single tagged enum means adding a method without handling it is a compile error in
//! the daemon rather than a runtime `method not found`.
//!
//! See `docs/DESIGN-PHASE1.md` §10.

#![forbid(unsafe_code)]

pub mod transport;

use serde::{Deserialize, Serialize};

pub use transport::{Connection, TransportError};

/// Socket filename, under the platform state directory.
///
/// The full path **must stay under 104 bytes**: that is the size of `sun_path` in
/// `sockaddr_un` on macOS, and exceeding it fails at `bind(2)` with a truncation that is
/// tedious to diagnose.
pub const SOCKET_NAME: &str = "daemon.sock";
pub const LOCK_NAME: &str = "daemon.lock";

/// Hard ceiling for `sockaddr_un.sun_path` on macOS, including the NUL.
pub const MAX_SOCKET_PATH_LEN: usize = 104;

/// Whether a socket path will fit in `sockaddr_un`.
///
/// Strictly less than the limit, because `sun_path` must hold a terminating NUL.
#[must_use]
pub fn socket_path_fits(path: &str) -> bool {
    path.len() < MAX_SOCKET_PATH_LEN
}

/// Every call the daemon serves.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Call {
    /// Start watching a repository. Idempotent.
    RepoAttach {
        path: String,
    },
    RepoDetach {
        path: String,
    },
    RepoStatus {
        path: Option<String>,
    },

    IntentBegin {
        path: Option<String>,
        title: String,
        body: Option<String>,
        agent: Option<String>,
        source: Option<String>,
    },
    IntentEnd {
        intent_id: String,
        outcome: String,
    },
    IntentList {
        path: Option<String>,
        limit: Option<u32>,
        cursor: Option<String>,
    },
    IntentGet {
        id: String,
    },

    SnapshotCheckpoint {
        path: Option<String>,
        intent_id: Option<String>,
        label: Option<String>,
    },
    SnapshotList {
        path: Option<String>,
        limit: Option<u32>,
    },
    SnapshotDiff {
        /// Repository to act on. Required when more than one is attached.
        path: Option<String>,
        id: String,
        vs: Option<String>,
        path_filter: Option<String>,
        stat: bool,
    },
    /// Files outside an intent or snapshot that historically move with it.
    BlastRadius {
        path: Option<String>,
        /// An intent id, a snapshot id, or omitted with `paths` given directly.
        id: Option<String>,
        paths: Vec<String>,
        limit: Option<u32>,
    },

    /// Exempt a snapshot from retention, or return it to the policy.
    SnapshotPin {
        path: Option<String>,
        id: String,
        pinned: bool,
    },

    /// Compute a restore plan. Changes nothing.
    RestorePlan {
        /// Repository to act on. Required when more than one is attached.
        path: Option<String>,
        id: String,
        before: bool,
        paths: Vec<String>,
    },
    /// Apply a restore. The only call that rewrites the working tree.
    RestoreApply {
        /// Repository to act on. Required when more than one is attached.
        path: Option<String>,
        id: String,
        before: bool,
        paths: Vec<String>,
        force: bool,
        /// Who asked. `Some(Mcp)` from the MCP bridge, so the daemon records the restore as the
        /// agent's own and does not leave that agent a "the user restored files" notice. `None`
        /// (the CLI, the web UI, and any older client) is recorded as `cli`.
        #[serde(default)]
        requested_by: Option<engram_core::RestoreRequester>,
    },
    /// Reverse the last applied restore.
    RestoreUndo {
        path: Option<String>,
    },
    /// Re-apply the restore that the last undo reversed.
    RestoreRedo {
        path: Option<String>,
    },

    /// Apply retention. `dry_run` reports what would go and changes nothing.
    GcRun {
        path: Option<String>,
        dry_run: bool,
        /// Override the age bands. `None` uses the default policy.
        keep_days: Option<u32>,
        thin_days: Option<u32>,
        max_snapshots: Option<u32>,
    },

    /// Read agent session logs and ingest what they describe.
    AdapterSync {
        path: Option<String>,
    },

    // -------------------------------------------------------------------
    // The three views: Architecture, Code Health, Knowledge Graph.
    //
    // All six are reads. They derive nothing durable, write no table and
    // touch no worktree — see `is_mutating` and `is_destructive`, and the
    // `GET`-only route table in `engramd::http`.
    // -------------------------------------------------------------------
    /// The import graph as a map, with community grouping.
    ArchMap {
        path: Option<String>,
        /// `files` | `communities`.
        scope: Option<String>,
        limit: Option<u32>,
    },
    /// Co-change pairs the import graph cannot explain.
    ArchCoupling {
        path: Option<String>,
        limit: Option<u32>,
    },
    /// Declared dependencies, read from manifest blobs in the snapshot tree.
    ArchDeps {
        path: Option<String>,
        kind: Option<String>,
        manifest: Option<String>,
    },
    /// Top-level declarations per scanned file, with the reverse import lookup.
    ArchSymbols {
        path: Option<String>,
        kind: Option<String>,
        file: Option<String>,
        symbol: Option<String>,
        limit: Option<u32>,
        cursor: Option<String>,
    },
    /// One health dimension: `hotspots` | `ownership` | `dead_code` | `trend`.
    HealthReport {
        path: Option<String>,
        dimension: Option<String>,
        window_days: Option<u32>,
        lens: Option<String>,
        limit: Option<u32>,
    },
    /// One level of the knowledge graph: `repo` | `module` | `file` | `symbol`.
    GraphLevel {
        path: Option<String>,
        level: Option<String>,
        focus: Option<String>,
        depth: Option<u32>,
        limit: Option<u32>,
        cursor: Option<String>,
    },

    /// Notices an agent has not seen yet.
    ///
    /// `consume` distinguishes the two callers: the MCP path takes them (which counts a
    /// delivery), while `engram status` and the web UI only look.
    NoticeList {
        path: Option<String>,
        consume: bool,
    },
    NoticeAck {
        ids: Vec<String>,
    },

    PolicyExplain {
        path: Option<String>,
        target: String,
    },
    DoctorRun {
        path: Option<String>,
    },

    // ---- optional sync to a central server (design §5.7a) ------------------------------
    //
    // None of these touches a worktree or deletes history, so none is mutating or
    // destructive. None is reachable from the local web UI (`engramd/src/http.rs` maps no
    // route to them) and none is an MCP tool.
    /// Start a device login. The daemon checks the URL, calls the server, and validates what
    /// it returns before anything reaches the CLI.
    SyncLoginStart {
        server_url: String,
        device_name: Option<String>,
        /// Absolute path of a PEM bundle whose certificates become the only trusted roots.
        ca_bundle: Option<String>,
    },
    /// Poll the login started by `SyncLoginStart` once.
    SyncLoginPoll,
    /// Back to local mode: revoke this device (best effort), delete every queued row and the
    /// token, stop the sync thread.
    SyncLogout,
    /// Opt a repository in. `prompts` is `include` or `exclude`; absent keeps the current
    /// setting (`include` for a new opt-in).
    SyncEnable {
        path: Option<String>,
        prompts: Option<String>,
        display_name: Option<String>,
    },
    SyncDisable {
        path: Option<String>,
    },
    SyncPrompts {
        path: Option<String>,
        prompts: String,
    },
    SyncStatus,
    SyncDeadLetters,
    /// Delete dead-lettered outbox rows (only those; no event row, history or worktree).
    SyncClearDead,

    // ---- supervised runs and sessions (`engram run`, `engram rewind`) -------------------
    //
    // None of these writes the working tree, so none is mutating or destructive. None has a
    // route in `engramd/src/http.rs` and none is an MCP tool.
    /// Start a supervised run: take the start snapshot and record the run. The arguments of
    /// the command never travel here except as [`RedactedArgs`], and only when the user
    /// passed `--record-args`.
    RunBegin {
        /// A repository, or a path inside one. `None` resolves like every other call.
        path: Option<String>,
        /// The child's working directory.
        cwd: String,
        /// Already redacted by the CLI; the daemon redacts again.
        label: String,
        agent: String,
        /// The command name as typed, redacted.
        argv0: String,
        /// Number of arguments including `argv[0]`.
        argc: u32,
        args: Option<RedactedArgs>,
        pid: u32,
    },
    /// "The supervisor is alive." Sent every 30 s on a connection of its own.
    RunHeartbeat {
        run_id: String,
    },
    /// The child is gone: take the end snapshot and close the run. Idempotent.
    RunEnd {
        run_id: String,
        /// When the supervisor reaped the child (microseconds since the epoch).
        exited_at: i64,
        exit: RunExit,
    },
    /// The recorded arguments of a run (empty unless `--record-args` was used).
    RunArgs {
        id: String,
    },
    /// Sessions (Claude Code, Cursor, runs) of a repository, newest activity first.
    SessionList {
        path: Option<String>,
        limit: Option<u32>,
    },
    /// The prompts of one session, newest first, with their changed files.
    SessionPrompts {
        path: Option<String>,
        session: String,
        limit: Option<u32>,
        /// Most files listed per prompt (default 200, at most 5 000).
        files_cap: Option<u32>,
        /// Return only this prompt and newer ones.
        from: Option<String>,
    },

    /// Shut the daemon down. Used by tests and `engram daemon --stop`.
    Shutdown,
}

impl Call {
    /// Method name, for logs and the journal.
    #[must_use]
    pub fn method(&self) -> &'static str {
        match self {
            Self::RepoAttach { .. } => "repo.attach",
            Self::RepoDetach { .. } => "repo.detach",
            Self::RepoStatus { .. } => "repo.status",
            Self::IntentBegin { .. } => "intent.begin",
            Self::IntentEnd { .. } => "intent.end",
            Self::IntentList { .. } => "intent.list",
            Self::IntentGet { .. } => "intent.get",
            Self::SnapshotCheckpoint { .. } => "snapshot.checkpoint",
            Self::SnapshotList { .. } => "snapshot.list",
            Self::SnapshotDiff { .. } => "snapshot.diff",
            Self::BlastRadius { .. } => "blast.radius",
            Self::SnapshotPin { .. } => "snapshot.pin",
            Self::RestorePlan { .. } => "restore.plan",
            Self::RestoreApply { .. } => "restore.apply",
            Self::RestoreUndo { .. } => "restore.undo",
            Self::RestoreRedo { .. } => "restore.redo",
            Self::GcRun { .. } => "gc.run",
            Self::AdapterSync { .. } => "adapter.sync",
            Self::ArchMap { .. } => "arch.map",
            Self::ArchCoupling { .. } => "arch.coupling",
            Self::ArchDeps { .. } => "arch.deps",
            Self::ArchSymbols { .. } => "arch.symbols",
            Self::HealthReport { .. } => "health.report",
            Self::GraphLevel { .. } => "graph.level",
            Self::NoticeList { .. } => "notice.list",
            Self::NoticeAck { .. } => "notice.ack",
            Self::PolicyExplain { .. } => "policy.explain",
            Self::DoctorRun { .. } => "doctor.run",
            Self::SyncLoginStart { .. } => "sync.login_start",
            Self::SyncLoginPoll => "sync.login_poll",
            Self::SyncLogout => "sync.logout",
            Self::SyncEnable { .. } => "sync.enable",
            Self::SyncDisable { .. } => "sync.disable",
            Self::SyncPrompts { .. } => "sync.prompts",
            Self::SyncStatus => "sync.status",
            Self::SyncDeadLetters => "sync.dead_letters",
            Self::SyncClearDead => "sync.clear_dead",
            Self::RunBegin { .. } => "run.begin",
            Self::RunHeartbeat { .. } => "run.heartbeat",
            Self::RunEnd { .. } => "run.end",
            Self::RunArgs { .. } => "run.args",
            Self::SessionList { .. } => "session.list",
            Self::SessionPrompts { .. } => "session.prompts",
            Self::Shutdown => "shutdown",
        }
    }

    /// Whether this call can modify the user's working tree.
    ///
    /// Used to decide what needs confirmation and what gets journalled as a mutation. Kept as
    /// an exhaustive match rather than a list, so a new mutating call cannot be forgotten.
    #[must_use]
    pub fn is_mutating(&self) -> bool {
        match self {
            Self::RestoreApply { .. } | Self::RestoreUndo { .. } | Self::RestoreRedo { .. } => true,
            Self::RepoAttach { .. }
            | Self::RepoDetach { .. }
            | Self::RepoStatus { .. }
            | Self::IntentBegin { .. }
            | Self::IntentEnd { .. }
            | Self::IntentList { .. }
            | Self::IntentGet { .. }
            | Self::SnapshotCheckpoint { .. }
            | Self::SnapshotList { .. }
            | Self::SnapshotDiff { .. }
            | Self::SnapshotPin { .. }
            | Self::BlastRadius { .. }
            | Self::RestorePlan { .. }
            | Self::GcRun { .. }
            | Self::AdapterSync { .. }
            | Self::ArchMap { .. }
            | Self::ArchCoupling { .. }
            | Self::ArchDeps { .. }
            | Self::ArchSymbols { .. }
            | Self::HealthReport { .. }
            | Self::GraphLevel { .. }
            | Self::NoticeList { .. }
            | Self::NoticeAck { .. }
            | Self::PolicyExplain { .. }
            | Self::DoctorRun { .. }
            | Self::SyncLoginStart { .. }
            | Self::SyncLoginPoll
            | Self::SyncLogout
            | Self::SyncEnable { .. }
            | Self::SyncDisable { .. }
            | Self::SyncPrompts { .. }
            | Self::SyncStatus
            | Self::SyncDeadLetters
            | Self::SyncClearDead
            | Self::RunBegin { .. }
            | Self::RunHeartbeat { .. }
            | Self::RunEnd { .. }
            | Self::RunArgs { .. }
            | Self::SessionList { .. }
            | Self::SessionPrompts { .. }
            | Self::Shutdown => false,
        }
    }

    /// Whether this call destroys recorded history.
    ///
    /// Deliberately separate from [`Self::is_mutating`], which is about the user's *files*.
    /// Garbage collection touches no file in the worktree, so folding it into `is_mutating`
    /// would weaken a flag that drives restore confirmation — but it deletes snapshots
    /// irreversibly, so it cannot be treated as a read either. Two questions, two answers.
    #[must_use]
    pub fn is_destructive(&self) -> bool {
        match self {
            Self::GcRun { dry_run, .. } => !dry_run,
            // The run and session calls are listed so a new call has to be classified here
            // too. A run writes a snapshot and two rows; it removes nothing.
            Self::RunBegin { .. }
            | Self::RunHeartbeat { .. }
            | Self::RunEnd { .. }
            | Self::RunArgs { .. }
            | Self::SessionList { .. }
            | Self::SessionPrompts { .. } => false,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub id: u64,
    #[serde(flatten)]
    pub call: Call,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reply {
    pub id: u64,
    #[serde(flatten)]
    pub outcome: Outcome,
}

/// `Response` is much larger than `RpcError`, so it is boxed. Every reply would otherwise be
/// sized for the biggest variant, and replies cross a socket one at a time.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok(Box<Response>),
    Err(RpcError),
}

impl Outcome {
    #[must_use]
    pub fn ok(response: Response) -> Self {
        Self::Ok(Box::new(response))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcError {
    pub kind: ErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    NotFound,
    /// The operation was refused for a reason the user can act on: a rebase in progress, a
    /// reftable repository, a plan needing confirmation.
    Refused,
    InvalidArgument,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Response {
    Attached(RepoInfo),
    Detached,
    Status(Vec<RepoInfo>),
    Intent(IntentDetail),
    Intents(IntentPage),
    Snapshot(SnapshotInfo),
    Snapshots(Vec<SnapshotInfo>),
    Diff(DiffResult),
    Plan(PlanResult),
    Restored(RestoreResult),
    Policy(PolicyResult),
    Doctor(DoctorResult),
    Gc(GcResult),
    Adapters(AdapterResult),
    Notices(NoticeList),
    Blast(BlastResult),
    ArchMap(ArchMapResult),
    ArchCoupling(CouplingResult),
    ArchDeps(DepsResult),
    ArchSymbols(SymbolsResult),
    /// Boxed for the same reason [`Outcome::Ok`] is: every reply would otherwise be sized for
    /// this one, and `HealthResult` is four differently-shaped dimensions wide. `Box` is
    /// transparent to serde, so the wire shape is unchanged.
    Health(Box<HealthResult>),
    Graph(GraphResult),
    SyncLogin(SyncLoginInfo),
    SyncPoll(SyncPollInfo),
    SyncStatus(SyncStatusInfo),
    SyncRepo(SyncRepoInfo),
    SyncDeadLetters(Vec<DeadLetterInfo>),
    SyncCleared(SyncCleared),
    RunStarted(RunStarted),
    RunEnded(RunEnded),
    RunArgs(Vec<String>),
    Sessions(Vec<SessionSummary>),
    SessionView(SessionView),
    Done,
}

/// A started device login: what to show the user. Everything here was validated by the
/// daemon: the URLs have the configured server's origin, the code its alphabet.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncLoginInfo {
    pub server_url: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in_secs: u64,
    pub interval_secs: u64,
}

/// One poll of a device login.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncPollInfo {
    /// `pending`, `slow_down`, `denied`, `expired`, `retry` (a network error; poll again) or
    /// `approved`.
    pub state: String,
    pub server_url: Option<String>,
    /// Set on `approved`: who the server says this device now belongs to.
    pub identity: Option<String>,
    pub device_id: Option<String>,
    /// Why, for `retry`.
    pub message: Option<String>,
}

/// One repository's sync state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncRepoInfo {
    pub repo_id: String,
    pub root: Option<String>,
    pub display_name: String,
    pub enabled: bool,
    /// `include` | `exclude`.
    pub prompts: String,
    /// Set when the committed `engram.toml` forces prompts out whatever `prompts` says.
    pub prompts_forced_out: bool,
    /// `ok` | `disabled` (by a server admin) | `forbidden` (by the committed `engram.toml`).
    pub server_state: String,
    pub pending: u64,
    pub gap_count: u32,
}

/// `engram sync status`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncStatusInfo {
    /// `local` | `client`.
    pub mode: String,
    pub server_url: Option<String>,
    pub identity: Option<String>,
    pub device_name: Option<String>,
    pub device_id: Option<String>,
    /// `none` | `ok` | `rejected`.
    pub token_state: String,
    /// `running` | `stopped`.
    pub sync_thread: String,
    pub repos: Vec<SyncRepoInfo>,
    pub pending: u64,
    pub oldest_pending_age_secs: Option<u64>,
    pub dead_letters: u64,
    /// Dead letters of the last 7 days.
    pub dead_letters_recent: u64,
    pub last_push_at: Option<i64>,
    pub last_error: Option<String>,
    /// `transient` | `misconfigured` | `device_rejected`.
    pub last_error_class: Option<String>,
}

/// One dead-lettered outbox row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeadLetterInfo {
    pub kind: String,
    pub subject_id: String,
    pub repo: String,
    pub reason: Option<String>,
    pub dead_at: Option<i64>,
}

/// How many outbox rows a call deleted: the dead letters for `SyncClearDead`, the queued
/// (pending) events that never reached the server for `SyncLogout`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncCleared {
    pub removed: u64,
}

/// Files outside a change set that historically moved with it.
///
/// Correlational, and every field name is chosen to keep that visible. These are paths that
/// *changed alongside* the scope, not paths that depend on it — Engram parses no code and
/// makes no claim about imports or calls.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlastResult {
    /// The paths the radius was computed around.
    pub scope: Vec<String>,
    pub neighbours: Vec<Coupled>,
    /// Bursts the answer drew on.
    pub bursts_considered: u32,
    /// Bursts skipped for touching too many files at once. A repository whose history is
    /// mostly bulk edits has no usable signal, and that is different from having no coupling.
    pub bursts_ignored_as_bulk: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Coupled {
    pub path: String,
    /// Bursts in which this path was written alongside the scope.
    pub support: u32,
    /// Bursts in which this path was written at all.
    pub own_bursts: u32,
    /// `support / own_bursts`, as a percentage. Directional: how often this file moves *with*
    /// the scope when it moves at all.
    pub confidence: u8,
    /// `high` | `medium` | `low`.
    pub risk: String,
    /// Paths inside the change set that this file imports, when any.
    ///
    /// The causal half. Non-empty means the coupling is not merely historical: this file
    /// references something being reverted, and that is the only basis on which the word
    /// "imports" is ever used in the output.
    #[serde(default)]
    pub imports: Vec<String>,
    /// How the strongest import was resolved — `relative`, `module_decl`, `rooted`, `package` —
    /// so a precise match and a package-directory one are distinguishable.
    #[serde(default)]
    pub import_how: Option<String>,
    /// Symbol names this file brings in from the change set.
    ///
    /// Empty means **"could not tell"** — a glob or namespace import — not "none".
    #[serde(default)]
    pub symbols: Vec<String>,
    /// The specific `path:symbol` pairs this restore would change that this file uses.
    ///
    /// Populated only when symbol narrowing succeeded. Empty alongside a non-empty `imports`
    /// means the warning is file-level, either because nothing could be determined or because
    /// the restore predates the scan.
    #[serde(default)]
    pub changed_symbols: Vec<String>,
}

impl Coupled {
    /// Whether this file demonstrably references the change set, rather than merely having
    /// moved with it.
    #[must_use]
    pub fn is_dependency(&self) -> bool {
        !self.imports.is_empty()
    }
}

impl BlastResult {
    /// Whether anything here is worth interrupting someone with.
    #[must_use]
    pub fn has_warnings(&self) -> bool {
        self.neighbours
            .iter()
            .any(|n| n.risk == "high" || n.risk == "medium")
    }

    /// Graphviz DOT, for the big picture outside the terminal.
    ///
    /// Emitted as text rather than rendered: the web UI is one self-contained HTML file with no
    /// build step, and a graph library would be megabytes of dependency for a picture most
    /// people want in their own tooling anyway.
    #[must_use]
    pub fn to_dot(&self) -> String {
        let mut s = String::from("digraph blast_radius {\n  rankdir=LR;\n  node [shape=box];\n");
        for p in &self.scope {
            s.push_str(&format!(
                "  {} [label={}, style=filled, fillcolor=\"#cfe8ff\"];\n",
                quote(p),
                quote(p)
            ));
        }
        for n in &self.neighbours {
            let colour = match n.risk.as_str() {
                "high" => "#ffc9c9",
                "medium" => "#ffe9b8",
                _ => "#eeeeee",
            };
            s.push_str(&format!(
                "  {} [label={}, style=filled, fillcolor=\"{colour}\"];\n",
                quote(&n.path),
                quote(&n.path)
            ));
        }
        for p in &self.scope {
            for n in &self.neighbours {
                s.push_str(&format!(
                    "  {} -> {} [label=\"{}%\", dir=none];\n",
                    quote(p),
                    quote(&n.path),
                    n.confidence
                ));
            }
        }
        s.push_str("}\n");
        s
    }

    /// Mermaid `flowchart`, for pasting into a document or a PR.
    #[must_use]
    pub fn to_mermaid(&self) -> String {
        let mut s = String::from("flowchart LR\n");
        let id = |i: usize, prefix: char| format!("{prefix}{i}");
        for (i, p) in self.scope.iter().enumerate() {
            s.push_str(&format!("  {}[\"{}\"]\n", id(i, 's'), escape(p)));
        }
        for (j, n) in self.neighbours.iter().enumerate() {
            s.push_str(&format!("  {}[\"{}\"]\n", id(j, 'n'), escape(&n.path)));
        }
        for i in 0..self.scope.len() {
            for (j, n) in self.neighbours.iter().enumerate() {
                s.push_str(&format!(
                    "  {} --- |{}%| {}\n",
                    id(i, 's'),
                    n.confidence,
                    id(j, 'n')
                ));
            }
        }
        for (j, n) in self.neighbours.iter().enumerate() {
            if n.risk == "high" {
                s.push_str(&format!("  style {} fill:#ffc9c9\n", id(j, 'n')));
            } else if n.risk == "medium" {
                s.push_str(&format!("  style {} fill:#ffe9b8\n", id(j, 'n')));
            }
        }
        s
    }
}

/// A DOT-safe quoted identifier.
///
/// Repository content — a path, a symbol name, an author name — appears in DOT both as the node
/// identifier and as its label, which is safe only if the quoting is complete. A raw newline
/// inside a quoted token ends the statement in some readers and a raw control character makes
/// the output unparseable, so both are handled rather than passed through (AC-38).
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Mermaid label text, entity-escaped.
///
/// `&` is escaped **first**, or `&quot;` would itself become `&amp;quot;`. `>` is escaped because
/// it is what breaks an injected `-->` or `]]>` out of a label and into the diagram as an edge the
/// data does not have. `#` is escaped because it is mermaid's own entity introducer: without it a
/// path containing `#35;` renders as `#`, so the label shows a different string than the file is
/// called (N14, AC-38).
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '[' => out.push_str("&#91;"),
            ']' => out.push_str("&#93;"),
            '{' => out.push_str("&#123;"),
            '}' => out.push_str("&#125;"),
            '|' => out.push_str("&#124;"),
            '#' => out.push_str("&#35;"),
            '\n' | '\r' | '\t' => out.push(' '),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoInfo {
    pub repo_id: String,
    pub root: String,
    pub watching: bool,
    pub head_ref: Option<String>,
    pub head: Option<String>,
    pub repo_state: String,
    pub snapshots: u64,
    pub intents: u64,
    /// Set when the incremental view is not trusted and a rescan is pending.
    pub needs_full_scan: bool,
    /// `watching`, `not_watching`, `reattaching` (recorded as attached, and the daemon is
    /// re-attaching it after a start) or `error` (recorded as attached, and re-attaching it
    /// failed; [`RepoInfo::error`] says why). Defaulted so a reply from an older daemon, which
    /// has neither field, still parses.
    #[serde(default)]
    pub state: String,
    /// Why a recorded repository could not be re-attached, when `state` is `error`.
    #[serde(default)]
    pub error: Option<String>,
}

/// Values of [`RepoInfo::state`].
pub mod repo_state {
    pub const WATCHING: &str = "watching";
    pub const NOT_WATCHING: &str = "not_watching";
    pub const REATTACHING: &str = "reattaching";
    pub const ERROR: &str = "error";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntentPage {
    pub intents: Vec<IntentSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntentSummary {
    pub id: String,
    pub title: String,
    pub source: String,
    pub agent: Option<String>,
    pub status: String,
    pub confidence: u8,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub files: u32,
    pub bursts: u32,
    /// What `restore --before` targets. `None` means the operation cannot be offered.
    pub before_snapshot: Option<String>,
    pub latest_snapshot: Option<String>,
    /// `"run"` for a supervised run. Absent for every other intent, so their JSON is
    /// byte-identical to what older daemons wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// For an adapter prompt: the full id of the one run that contains it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_run: Option<String>,
    /// For an adapter prompt inside two or more runs: all their ids. Linked to none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_candidates: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntentDetail {
    pub summary: IntentSummary,
    pub body: Option<String>,
    pub paths: Vec<PathChange>,
    /// Set for a supervised run only. Boxed so `IntentDetail`, and with it every
    /// [`Response`], stays the size it was; `Box` is transparent to serde.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<Box<RunInfo>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathChange {
    pub path: String,
    pub change: String,
    /// `editor_save` vs `fs_write`: the available human-versus-agent discriminator.
    pub origin: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub id: String,
    pub commit: String,
    pub tree: String,
    pub kind: String,
    pub fidelity: String,
    pub created_at: i64,
    pub files: u32,
    pub omissions: u32,
    pub intent_id: Option<String>,
    pub intent_title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffResult {
    pub from: String,
    pub to: String,
    pub files: Vec<DiffFile>,
    /// Concatenated unified diff. `None` when nothing produced text — every file was
    /// binary, over budget, or a pure mode change — or when the caller asked for a
    /// summary. Distinguishable from an empty string on purpose.
    pub unified: Option<String>,
    pub added: u32,
    pub removed: u32,
    /// True when a size budget stopped text being produced for at least one file, so the
    /// output is not the whole story and the caller can say so.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    /// `add` | `delete` | `modify` | `chmod`.
    pub change: String,
    pub added: u32,
    pub removed: u32,
    /// Why this file has no text, when it has none: `binary`, `too large`, and so on.
    pub suppressed: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanResult {
    pub target_snapshot: String,
    pub pre_image_tree: String,
    pub ops: u32,
    pub summary: String,
    pub paths: Vec<String>,
    pub filtered_out: u32,
    pub omissions: Vec<String>,
    pub needs_confirmation: bool,
    /// Paths a run restore leaves out because another run, an MCP-declared intent or an
    /// Engram restore also touched them during the run. Listed, never silently dropped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contested: Vec<ContestedPath>,
    /// Plain-language caveats about the scope (an approximate end, a moved HEAD, a path
    /// changed again later).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Files this restore will **not** touch that historically moved with the ones it will.
    ///
    /// Only populated for a path-scoped restore, which is the only case where it means
    /// anything: a whole-worktree restore has no outside. These are the paths most likely to
    /// be left disagreeing with what was just reverted.
    pub coupled: Vec<Coupled>,
}

/// The arguments of a supervised command, after the secret scanner and the sensitive-flag
/// mask. A newtype so that `{:?}` on a `Call` (which the daemon logs on failure) prints a
/// count and never the arguments.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct RedactedArgs(Vec<String>);

impl RedactedArgs {
    #[must_use]
    pub fn new(args: Vec<String>) -> Self {
        Self(args)
    }
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }
    #[must_use]
    pub fn into_inner(self) -> Vec<String> {
        self.0
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for RedactedArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RedactedArgs({})", self.0.len())
    }
}

/// How the supervised child ended.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunExit {
    Exited {
        code: i32,
    },
    Signaled {
        signal: i32,
    },
    /// The supervisor never started the child (a signal arrived during setup).
    NotStarted,
}

/// Reply to [`Call::RunBegin`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunStarted {
    pub run_id: String,
    pub repo_root: String,
    pub before_snapshot: String,
    pub started_at: i64,
    /// True when this call attached the repository.
    pub attached_now: bool,
    pub snapshot_ms: u64,
}

/// A path a run restore leaves out, and why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContestedPath {
    pub path: String,
    pub reason: String,
}

/// Reply to [`Call::RunEnd`]: what the run changed, and what is ambiguous about it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunEnded {
    pub run_id: String,
    /// `exited`, `signaled` or `not_started`.
    pub state: String,
    pub end_snapshot: Option<String>,
    /// Why there is no end snapshot, when there is none. The run is closed regardless.
    pub end_error: Option<String>,
    /// Paths that differ between the start and end snapshot.
    pub changed_paths: u32,
    /// Paths a restore of this run would revert on its own.
    pub auto_paths: u32,
    pub contested_paths: u32,
    /// At most 10.
    pub contested_sample: Vec<ContestedPath>,
    /// Overlapping runs that are still running. While any exist the contested set is not
    /// final, and the counts above leave it out.
    pub overlap_pending: Vec<String>,
    pub head_moved: bool,
    pub snapshot_ms: u64,
    pub diff_ms: u64,
    /// Why the change summary is missing, when it is. The run is closed regardless.
    pub diff_error: Option<String>,
}

/// What `show` knows about a run beyond the intent row. Never the arguments.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInfo {
    /// `running`, `exited`, `signaled`, `not_started` or `abandoned`.
    pub state: String,
    pub argv0: String,
    pub argc: u32,
    pub cwd_rel: Option<String>,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub end_snapshot: Option<String>,
    /// False when the end snapshot is only the nearest earlier one.
    pub end_exact: bool,
    pub changed_paths: Option<u32>,
    pub auto_paths: u32,
    /// At most 50.
    pub contested: Vec<ContestedPath>,
    pub contested_total: u32,
    pub editor_excluded_total: u32,
    pub overlap_pending: Vec<String>,
    pub notes: Vec<String>,
    pub head_moved: bool,
    /// Ids of the adapter prompts inside this run.
    pub linked_prompts: Vec<String>,
    /// `burst`-kind snapshots taken between the start and end snapshot.
    pub snapshots_in_window: u32,
    /// True when `--record-args` stored arguments (read with [`Call::RunArgs`]).
    pub args_recorded: bool,
}

/// Whether a session's conversation can be forked.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationSupport {
    pub supported: bool,
    pub reason: Option<String>,
    /// The repository's Cursor store paths, for a Cursor session.
    #[serde(default)]
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    /// `claude_code`, `cursor` or `run`.
    pub kind: String,
    pub agent: Option<String>,
    pub first_at: i64,
    pub last_at: i64,
    pub prompts: u32,
    /// For a run session: the run's id.
    pub run: Option<String>,
    pub conversation: ConversationSupport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptRow {
    pub id: String,
    pub title: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub source_ref: Option<String>,
    pub before_snapshot: Option<String>,
    /// True for adapter prompts: their "before" is the nearest earlier snapshot.
    pub before_approximate: bool,
    pub files: Vec<String>,
    pub files_total: u32,
    pub editor_excluded: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_run: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_candidates: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionView {
    pub session: SessionSummary,
    pub prompts: Vec<PromptRow>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreResult {
    pub restore_id: String,
    pub target_snapshot: String,
    /// Snapshot taken before the rewrite. This is what `engram undo` restores.
    pub pre_restore_snapshot: String,
    pub ops_applied: u32,
    pub bytes_written: u64,
    pub omissions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyResult {
    pub target: String,
    pub captured: bool,
    pub reason: String,
}

/// What a retention sweep did, or would do.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcResult {
    pub dry_run: bool,
    /// Snapshots in the repository before the sweep.
    pub examined: u32,
    pub dropped: u32,
    /// Refs whose deletion failed, with the reason. A ref that will not delete leaves its
    /// snapshot row in place rather than orphaning it.
    pub failures: Vec<String>,
    /// Reasons snapshots survived, with counts, so the answer explains itself.
    pub kept: Vec<GcKept>,
    /// Snapshot ids that went, or would go. Capped for readability.
    pub candidates: Vec<String>,
    /// Deleting refs makes objects unreachable; it does not reclaim disk. Carried so every
    /// caller says the same true thing instead of implying space was freed.
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcKept {
    pub reason: String,
    pub count: u32,
}

/// One session adapter's report from a sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterResult {
    pub adapters: Vec<AdapterStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterStatus {
    pub name: String,
    /// Files or databases found for this repository.
    pub sources: u32,
    pub intents_created: u32,
    pub intents_updated: u32,
    /// Bursts that had no declared intent and were attributed to a session by time
    /// overlap. Always reported separately from declared attribution, because it is a
    /// weaker claim and the UI has to be able to say so.
    pub bursts_attributed: u32,
    /// Adapters are best-effort by design: a format change degrades loudly here rather
    /// than crashing the daemon.
    pub parse_failures: u32,
    /// Set when the adapter could not run at all — not installed, unreadable, locked.
    pub unavailable: Option<String>,
    /// New sync-outbox rows this pass wrote (intents and newly adopted bursts). Internal to
    /// the daemon, which adds it to its outbox counter; never on the wire.
    #[serde(skip)]
    pub enqueued: u32,
}

/// Notices waiting for an agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoticeList {
    pub notices: Vec<NoticeInfo>,
    /// How many times an unacknowledged notice will be delivered before it retires itself.
    ///
    /// Carried on the wire rather than compiled into each client: the CLI and the web UI both
    /// render "delivered 1 of 3", and a copy of the number in three places is a copy that
    /// eventually disagrees with the one that matters.
    pub max_deliveries: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoticeInfo {
    pub id: String,
    pub kind: String,
    pub at: i64,
    pub subject_id: Option<String>,
    pub message: String,
    /// Structured detail: which paths, which restore.
    pub detail: serde_json::Value,
    /// Deliveries already made before this one.
    pub delivered: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorResult {
    pub checks: Vec<DoctorCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

impl DoctorResult {
    #[must_use]
    pub fn all_ok(&self) -> bool {
        self.checks.iter().all(|c| c.ok)
    }
}

// ---------------------------------------------------------------------------
// Architecture, Code Health and Knowledge Graph results
//
// # Why every analysis type here is a mirror
//
// `engram-rpc` depends on `engram-core`, `serde`, `serde_json` and `thiserror`, and on nothing
// else. Embedding `engram_graph::health::Score` or `engram_git::history::Ownership` directly
// would need `engram-graph` here *and* `serde` there — two new `[dependencies]` entries, which
// this task forbids. So every analysis type that is serialised has a serde-derived mirror in
// this module, and `engramd::views::wire` owns the conversion: `engramd` is the only crate that
// depends on both sides. The precedent is `engram_store::Coupling` -> [`Coupled`].
//
// Two consequences worth stating, because they are what the mirrors buy:
//
// - **Field names agree across each pair**, asserted mechanically by a key-set test in
//   `engramd::views::wire`, so a rename on either side fails a test instead of silently
//   changing the wire shape.
// - **Enum-to-token mappings are exhaustive** in `wire.rs`, so a new analysis variant is a
//   compile error there rather than an `"unknown"` string here.
//
// # Why so many `Option`s
//
// `None` means *not measured*. It is never a zero, and no numeric field in this section carries
// `#[serde(default)]`: a defaulted zero is indistinguishable from a measured one, which is the
// single failure mode these views are built to avoid. Where a number is absent, an `absence`
// field beside it carries the rendered reason.
// ---------------------------------------------------------------------------

/// One honesty statement, attached to the number it qualifies.
///
/// Structured rather than prose inside a renderer, so the CLI and the UI say the same thing and
/// a test can assert that a given subject has a statement at all.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Note {
    /// What the statement is about: `co-change`, `dead-code candidates`, `ownership`, ...
    pub subject: String,
    /// What produced the number.
    pub derived_from: String,
    /// What it cannot see.
    pub blind_spot: String,
}

/// One extension's share of the tree, and how much of it was scanned.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtensionCoverage {
    pub ext: String,
    pub files: u32,
    pub scanned: u32,
}

/// How much of the repository an answer is based on.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ViewCoverage {
    pub files_in_tree: u32,
    pub files_scanned: u32,
    /// Extensions with no import scanner, counted. A repository that is mostly one of these
    /// will show most of its files as dead-code candidates, and that is ignorance rather than
    /// a finding.
    pub unscanned_extensions: Vec<ExtensionCoverage>,
    pub snapshot_id: String,
    pub tree: String,
    pub captured_at: i64,
    /// A full import scan is running for this repository right now, so the edge set is
    /// incomplete and an empty one must not be read as "no dependencies".
    pub scan_in_progress: bool,
    /// Files whose edges were derived by an older scanner version.
    pub scan_stale_files: u32,
    /// Scanned-language files in the tree with no scan row at all — work a row-based staleness
    /// count cannot see, which is why it is its own field.
    pub scan_unscanned_files: u32,
}

impl ViewCoverage {
    /// Whether the import graph is still being derived.
    ///
    /// The three scan fields are read **together**, never individually: this composed condition
    /// is what fires the "import edges" note, suppresses tier `a` in the dead-code dimension and
    /// makes an empty edge set render as "not derived yet". A caller branching on any one of them
    /// alone would get a different answer than the product does.
    #[must_use]
    pub const fn import_graph_incomplete(&self) -> bool {
        self.scan_in_progress || self.scan_stale_files > 0 || self.scan_unscanned_files > 0
    }
}

/// What one request actually derived.
///
/// Carried on every response that reads a blob or walks history, so "we looked and there is
/// nothing" and "this request did not get that far" are different answers on the wire.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Derivation {
    /// Files whose content this answer would need to be complete.
    pub files_needed: u32,
    /// Files whose content was read and decoded in this request.
    pub files_read: u32,
    /// Needed, not read, and not unreadable: the budget stopped before them.
    pub files_over_budget: u32,
    /// Read attempts that failed.
    pub files_unreadable: u32,
    /// The first 20 unreadable paths, named.
    pub unreadable_paths: Vec<String>,
    /// The budget in force, by value, so the bound is inspectable rather than implied.
    pub budget_files: u32,
    pub budget_ms: u32,
    pub budget_exhausted: bool,
    /// `files_over_budget == 0 && files_unreadable == 0`. The only field callers should branch on.
    pub complete: bool,
    pub build_ms: u32,
}

/// One dimension, as both a token and a heading.
///
/// Two fields rather than one because `--lens` needs a value with no spaces in it and the view
/// needs a column heading.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DimensionInfo {
    pub token: String,
    pub name: String,
}

/// A dimension Engram does not implement at all, with the reason.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotCovered {
    pub name: String,
    pub reason: String,
}

/// What a health response covers, and what it does not.
///
/// `not_covered` is a non-empty constant list. There is no code path that can emit a number for
/// any of its entries, which is how "no placeholder stands in for an unimplemented dimension"
/// holds structurally rather than by discipline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Dimensions {
    pub covered: Vec<DimensionInfo>,
    pub not_covered: Vec<NotCovered>,
}

/// One dimension's contribution to one file's composite, with everything needed to explain it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScorePart {
    pub dimension: String,
    /// Basis points, so the weights are exact integers on the wire (3000 = 0.30).
    pub weight_bp: u32,
    /// The measurement. `None` is unmeasured, and is the only reason a dimension is listed in
    /// [`Score::unmeasured`].
    pub raw: Option<u32>,
    /// `raw` min-maxed against `max`. `None` when `raw` or `max` is `None`.
    pub normalised: Option<u8>,
    /// The denominator. `None` when no file in this answer measured the dimension.
    pub max: Option<u32>,
}

/// The five-dimension composite.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Score {
    pub value: u8,
    pub parts: Vec<ScorePart>,
    /// Dimensions this file has no measurement for — Engram has them, this file does not.
    pub unmeasured: Vec<String>,
    /// Weight actually used, against `weight_total_bp`, so a partial score is visibly partial.
    pub weight_available_bp: u32,
    pub weight_total_bp: u32,
}

/// The composite's weights, on the wire so the view renders them rather than restating them.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Weights {
    pub churn_bp: u32,
    pub dependents_bp: u32,
    pub cochange_fanout_bp: u32,
    pub fix_history_bp: u32,
    pub ownership_bp: u32,
}

/// The min-max denominators the normalisation used.
///
/// `None` for a dimension no file in this answer measured: it has no maximum, which is not a
/// maximum of 0.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Maxima {
    pub churn_commits: Option<u32>,
    pub dependents: Option<u32>,
    pub cochange_fanout: Option<u32>,
    pub fix_commits: Option<u32>,
    pub top_author_share: Option<u8>,
}

/// One declared dependency, verbatim from a manifest.
///
/// Declared names and declared version strings only: no transitive resolution, no registry
/// lookup, no advisory data.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DependencyRow {
    pub name: String,
    /// `None` when the manifest does not state one. Never invented, and the row is never
    /// omitted for it — `version_source` says why it is absent.
    pub version: Option<String>,
    pub version_source: String,
    pub kind: String,
    pub manifest: String,
    /// What the manifest said that the three fields above cannot carry: `indirect`, a Cargo
    /// `package = "…"` rename, a Python extras list or PEP 508 marker.
    pub note: Option<String>,
}

/// A manifest that could not be parsed. Named, never swallowed, and never fatal to the request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestFailure {
    pub manifest: String,
    pub line: Option<u32>,
    pub reason: String,
}

/// A file that is not a dead-code candidate, and the rule that says so.
///
/// `rule` is a stable token (`rust_main`, `js_package_bin`, …) and `reason` is the sentence the
/// view shows, so adding an exclusion variant does not break a client.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExcludedFile {
    pub path: String,
    pub rule: String,
    pub reason: String,
}

/// One dead-code candidate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeadCodeCandidate {
    pub path: String,
    /// `a` | `b` | `c`, or **`null`** for a candidate this request could not classify because it
    /// did not read the file. `null` is counted under `tier_counts["unclassified"]`, is rendered
    /// as "not classified in this response" with the reason, and is never shown as a tier.
    pub tier: Option<String>,
    pub reason: String,
}

/// One author's share of a file's attributable commits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthorShare {
    /// ASCII-case-folded email: the grouping key, and raw git metadata.
    pub email: String,
    /// The name the most recent commit used.
    pub name: String,
    pub commits: u32,
    pub share_pct: u8,
}

/// One file's ownership distribution. A distribution with counts, never a verdict.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnershipRow {
    pub path: String,
    pub authors: Vec<AuthorShare>,
    pub attributable_commits: u32,
    pub commits_excluded_as_bulk: u32,
    /// The smallest number of authors whose combined share reaches 50% of attributable commits.
    /// The definition travels with the number because "bus factor" has several in the wild.
    pub bus_factor: Option<u32>,
    pub attributable: bool,
    pub reason_unattributable: Option<String>,
}

/// Two files that change together.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CouplingPair {
    pub a: String,
    pub b: String,
    pub support: u32,
    pub a_bursts: u32,
    pub b_bursts: u32,
    pub confidence: u8,
    pub confidence_a_to_b: u8,
    pub confidence_b_to_a: u8,
    pub risk: String,
}

/// Co-change pairs the import graph does not explain.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouplingResult {
    pub pairs: Vec<CouplingPair>,
    pub bursts_considered: u32,
    /// Bursts skipped for touching too many files at once. A repository whose history is mostly
    /// bulk edits has no usable signal, which is different from having no coupling.
    pub bursts_ignored_as_bulk: u32,
    pub bursts_outside_window: u32,
    pub window_days: u32,
    /// Pairs before the import-edge filter, so the filter's effect is a number rather than a
    /// claim.
    pub pairs_before_import_filter: u32,
    pub limit_applied: u32,
    pub truncated: bool,
    pub notes: Vec<Note>,
    pub coverage: ViewCoverage,
}

/// Declared dependencies, per manifest in the snapshot tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepsResult {
    pub dependencies: Vec<DependencyRow>,
    pub manifests_read: u32,
    pub manifests_failed: u32,
    pub failures: Vec<ManifestFailure>,
    /// `-r other.txt` and friends: recorded, never followed.
    pub references_not_followed: Vec<String>,
    pub notes: Vec<Note>,
    pub coverage: ViewCoverage,
}

/// One top-level declaration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolRow {
    pub file: String,
    pub name: String,
    pub kind: String,
    /// One-based.
    pub line: u32,
    /// Files whose import statements name this symbol.
    pub imported_by: Vec<String>,
    /// `true` when an empty `imported_by` means "could not tell" rather than "nobody names it":
    /// at least one importer of `file` has an unknown symbol set (a glob, namespace or package
    /// import), or the importer lookup was cut (`importers_truncated` is `true`, which always
    /// sets this too).
    pub importers_unknown: bool,
    /// `true` when the importer lookup stopped at its limit at or before this file, so
    /// `imported_by` is a lower bound and an empty list means "could not tell".
    pub importers_truncated: bool,
}

/// Declarations for the files on this page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolsResult {
    pub symbols: Vec<SymbolRow>,
    /// Everything about what this request managed to read. Replaces what would otherwise be
    /// `files_parsed`, `read_failures`, `degraded`, `computed_at` and `build_ms` — five partial
    /// views of one fact.
    pub derivation: Derivation,
    pub limit_applied: u32,
    /// `true` when the reverse lookup that fills `imported_by` reached `importer_lookup_limit`
    /// edges. The rows it cut short carry `importers_truncated`.
    pub importer_lookup_truncated: bool,
    pub importer_lookup_limit: u32,
    /// `true` when the file budget stopped this request before every file in scope was read
    /// (`derivation.complete == false`): the rows on this page, and the declaration count they
    /// make, are a lower bound — reading more files can only add to them.
    pub lower_bound: bool,
    pub next_cursor: Option<String>,
    pub notes: Vec<Note>,
    pub coverage: ViewCoverage,
}

/// One file in the architecture map.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MapNode {
    pub path: String,
    /// `None` for a file with no edge in the returned set: it is in no community because
    /// community detection runs over edges.
    pub community: Option<u32>,
    /// Repository-wide inbound edge count. `None` for a file that was never scanned — we never
    /// looked, which is not the same as zero.
    pub dependents: Option<u32>,
    /// Repository-wide outbound edge count, on the same terms.
    pub dependencies: Option<u32>,
    /// Edges **in the returned set**, which is a page property and therefore always measured.
    pub in_degree: u32,
    pub out_degree: u32,
    pub churn_commits: Option<u32>,
    pub dead_candidate_tier: Option<String>,
}

/// One import edge in the architecture map.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MapEdge {
    pub from: String,
    pub to: String,
    pub lang: String,
    /// How the specifier resolved: `relative`, `module_decl`, `rooted`, `package`.
    pub how: String,
    pub confidence: u8,
    pub symbols: Vec<String>,
    /// `false` means the stored symbol set was empty or NULL, which is **"could not tell"** — a
    /// glob or namespace import — and the view renders exactly that, never "no symbols used".
    pub symbols_known: bool,
}

/// One detected community.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommunityInfo {
    pub id: u32,
    pub size: u32,
    /// The shared directory prefix of its members, or the smallest member path.
    pub label: String,
    pub internal_edges: u32,
    pub external_edges: u32,
}

/// An edge between two communities, with the number of file edges it stands for.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AggregateEdge {
    pub a: u32,
    pub b: u32,
    pub weight: u32,
}

/// How the grouping was produced.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Detection {
    pub algorithm: String,
    pub iterations: u32,
    /// `false` means the iteration cap stopped the loop, so the grouping is approximate — which
    /// the view says out loud.
    pub converged: bool,
}

/// The import graph as a map.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchMapResult {
    /// `"files"` or `"communities"`: which of the two answers this is. The communities scope
    /// leaves `nodes` and `edges` empty and answers with `communities` and `community_edges`.
    pub scope: String,
    pub nodes: Vec<MapNode>,
    pub edges: Vec<MapEdge>,
    pub communities: Vec<CommunityInfo>,
    pub community_edges: Vec<AggregateEdge>,
    pub detection: Detection,
    /// The ceiling in force, so a difference between this edge count and the raw table count is
    /// explained by a stated filter rather than left to the reader.
    pub limit_applied: u32,
    pub edges_truncated: bool,
    /// Edges whose endpoint is not in the snapshot tree: dropped defensively, counted, never a
    /// silent extra dependency.
    pub edges_dropped_stale: u32,
    pub notes: Vec<Note>,
    pub coverage: ViewCoverage,
}

/// The git-history metadata behind a health dimension.
///
/// `Option` on [`HealthResult`], because a dimension that walks no history has no window: zero
/// commits examined on a `dead_code` response is the **absence of a walk**, not a measurement of
/// history, and there is no third state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryMeta {
    /// Always the window of the data returned.
    pub window_days: u32,
    /// `git author date`, stated rather than assumed: author and committer date diverge after a
    /// rebase, so which one bounds the window is observable.
    pub window_follows: String,
    pub commits_examined: u32,
    /// The walk stopped at its commit cap, so every history number is an exact count over
    /// `commits_examined` and a lower bound on the window.
    pub cap_hit: bool,
    /// When Engram started observing bursts in this repository. `None` is the one thing that
    /// makes a burst count unmeasured rather than zero.
    pub engram_observed_since: Option<i64>,
}

/// One hotspot row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HotspotRow {
    pub path: String,
    /// The three ranking factors, each separately optional so the row shows what was measured.
    pub churn_commits: Option<u32>,
    pub dependents: Option<u32>,
    pub cochange_fanout: Option<u32>,
    /// The Engram burst count: its own field, over its own window, never added to
    /// `churn_commits`. `Some(0)` is a measurement — a watched repository always has an answer
    /// for a path — and `None` only when the repository has no observed bursts at all.
    pub engram_bursts: Option<u32>,
    pub fix_commits: Option<u32>,
    pub top_author_share: Option<u8>,
    /// Commits touching this file that were excluded as bulk edits. `None` when git history was
    /// not measured; `Some(0)` when it was and no bulk commit touched the file.
    pub commits_excluded_as_bulk: Option<u32>,
    /// The sort key: churn x dependents x co-change fan-out over the measured factors. `None`
    /// when all three are unmeasured, and such a row sorts after every ranked one.
    pub rank: Option<f64>,
    /// The five-dimension composite, as a displayed column. `None` when no dimension was
    /// measured, because a composite over nothing would read as "this file is fine".
    pub score: Option<Score>,
    /// Why a number above is absent, when one is.
    pub absence: Option<String>,
}

/// The dead-code dimension.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeadCode {
    pub candidates: Vec<DeadCodeCandidate>,
    pub excluded: Vec<ExcludedFile>,
    pub tier_counts: std::collections::BTreeMap<String, u32>,
    /// Declared entry points that did not resolve to a path in the tree.
    pub entry_paths_dropped: u32,
    /// Manifests that could not be read or parsed. While this is non-zero an entry point one of
    /// them declares may not have been excluded, so no candidate is tier a.
    pub manifests_failed: u32,
    pub manifest_failures: Vec<ManifestFailure>,
    /// `true` when the file budget stopped this request before every candidate on the page was
    /// read: the tier `a` and `b` counts and the `excluded` list are then lower bounds, and
    /// `unclassified` counts the candidates that were not read.
    pub lower_bound: bool,
}

/// One bucket of history.
///
/// Only dimensions that can be back-dated appear: dependents and co-change are present-state and
/// are absent rather than estimated.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrendBucket {
    /// Author time, inclusive.
    pub starts_at: i64,
    /// Exclusive.
    pub ends_at: i64,
    pub commits: u32,
    pub fix_commits: u32,
    pub files_touched: u32,
    pub bulk_commits_excluded: u32,
}

/// The trend dimension.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Trend {
    pub buckets: Vec<TrendBucket>,
    pub bucket_days: u32,
    pub bucket_count: u32,
    pub commits_examined: u32,
    /// The documented commit bound, so the number is read as a bound rather than a total.
    pub commits_cap: u32,
}

/// One health dimension's answer.
///
/// One struct with one `Some` dimension per response, rather than an enum: serde's
/// externally-tagged enum would put the dimension name in a wrapping key and every client would
/// have to discover which key arrived. With `Option` fields the shape is flat and the absent
/// dimensions are absent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResult {
    /// `hotspots` | `ownership` | `dead_code` | `trend`.
    pub dimension: String,
    pub hotspots: Option<Vec<HotspotRow>>,
    pub ownership: Option<Vec<OwnershipRow>>,
    pub dead_code: Option<DeadCode>,
    pub trend: Option<Trend>,

    /// The composite's weights. `Some` only on `hotspots`: a response with no composite would
    /// otherwise serialise five basis-point weights and five zero maxima — a zero that means
    /// nothing, in the one view whose discipline is that a zero always means something.
    pub weights: Option<Weights>,
    /// The denominators used. `Some` exactly when `weights` is.
    pub maxima: Option<Maxima>,
    /// The dimension the renderers lead with. Echoed, never acted on as a sort or a filter, and
    /// accepted on `hotspots` only.
    pub lens: Option<String>,
    /// What this view covers and what it does not.
    pub dimensions: Dimensions,
    /// Why git history is unusable, when it is. `None` means history was read.
    pub history_unmeasured_reason: Option<String>,
    /// The window of the data returned. `None` where no walk happened: on `dead_code`, which
    /// walks no history, and on every history dimension when `history_unmeasured_reason` is set.
    pub history: Option<HistoryMeta>,
    /// The row limit applied. `None` on `trend`, which always returns 12 weekly buckets and
    /// refuses a `limit`.
    pub limit_applied: Option<u32>,
    pub derivation: Derivation,
    pub notes: Vec<Note>,
    pub coverage: ViewCoverage,
}

/// One node at one graph level.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GraphNode {
    /// Wire id: `repo:`, `mod:<dir>`, `file:<path>` or `sym:<path>#<name>`.
    pub id: String,
    pub label: String,
    pub level: String,
    pub parent: Option<String>,
    pub degree: u32,
    /// Server-authored subtree counts, **repository-wide**, so a cluster label describes the
    /// repository and not the page the client happens to hold.
    pub files_total: u32,
    pub descendants_total: u32,
}

/// One edge at one graph level.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    /// `imports` | `contains`. There is no symbol-to-symbol edge: Engram never sees a call site,
    /// so drawing one would be a call graph.
    pub kind: String,
    pub weight: u32,
    pub lang: Option<String>,
    pub how: Option<String>,
    pub confidence: Option<u8>,
    pub symbols: Vec<String>,
    pub symbols_known: bool,
}

/// Repository-wide totals, **not** page totals.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct GraphTotals {
    pub nodes_at_level: u32,
    pub edges_at_level: u32,
    pub nodes_returned: u32,
    pub edges_returned: u32,
    /// `true` on the symbol level when the file budget stopped the read or the importer lookup
    /// reached its limit: `nodes_at_level` and `edges_at_level` then count what was read, a lower
    /// bound. Always `false` on the repo, module and file levels, whose totals count every edge.
    pub lower_bound: bool,
}

/// One level of the knowledge graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphResult {
    pub level: String,
    pub focus: Option<String>,
    /// The BFS depth applied. `Some` only at the file level with a `file:`/`sym:` focus, the
    /// one place it changes the answer; `None` everywhere else.
    pub depth: Option<u32>,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub totals: GraphTotals,
    pub limit_applied: u32,
    pub next_cursor: Option<String>,
    /// The edge load reached `edge_limit_applied`. At the repo, module and file levels the
    /// drawn edges (and a focused file's neighbourhood) are the first `edge_limit_applied` in
    /// `(from_path, to_path)` order while `totals` count every edge; at the symbol level the cap
    /// is the importer lookup's, and the rows past it may be missing importers.
    pub edges_truncated: bool,
    pub edge_limit_applied: u32,
    /// Edges within the cap dropped because an endpoint is not in the tree.
    pub edges_dropped_stale: u32,
    /// `Some` on the symbol level, which reads blobs; `None` on the repo, module and file
    /// levels, which do not. An absent ledger means nothing was derived, which is itself the
    /// honest statement for those three levels.
    pub derivation: Option<Derivation>,
    pub notes: Vec<Note>,
    pub coverage: ViewCoverage,
}

impl ArchMapResult {
    /// Graphviz DOT.
    ///
    /// Identifiers are hardened-`quote()`d paths, matching [`BlastResult::to_dot`]: one
    /// convention per format rather than one per emitter.
    #[must_use]
    pub fn to_dot(&self) -> String {
        if self.scope == "communities" {
            return self.communities_dot();
        }
        let mut s = String::from("digraph arch_map {\n  rankdir=LR;\n  node [shape=box];\n");
        for n in &self.nodes {
            s.push_str(&format!(
                "  {} [label={}];\n",
                quote(&n.path),
                quote(&n.path)
            ));
        }
        for e in &self.edges {
            s.push_str(&format!(
                "  {} -> {} [label={}];\n",
                quote(&e.from),
                quote(&e.to),
                quote(&e.how)
            ));
        }
        s.push_str("}\n");
        s
    }

    /// Mermaid `flowchart`.
    ///
    /// Identifiers are synthetic `n<index>` tokens over the returned node order, so no
    /// repository content reaches an identifier position.
    #[must_use]
    pub fn to_mermaid(&self) -> String {
        if self.scope == "communities" {
            return self.communities_mermaid();
        }
        let mut s = String::from("flowchart LR\n");
        let index: std::collections::BTreeMap<&str, usize> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.path.as_str(), i))
            .collect();
        for (i, n) in self.nodes.iter().enumerate() {
            s.push_str(&format!("  n{i}[\"{}\"]\n", escape(&n.path)));
        }
        for e in &self.edges {
            if let (Some(a), Some(b)) = (index.get(e.from.as_str()), index.get(e.to.as_str())) {
                s.push_str(&format!("  n{a} --> |{}| n{b}\n", escape(&e.how)));
            }
        }
        s
    }

    /// The communities scope in DOT: one node per community, one undirected edge per aggregate
    /// edge, labelled with the number of file edges it stands for. Identifiers are synthetic
    /// `c<id>`; the label (a directory prefix or a path) goes through `quote()`.
    fn communities_dot(&self) -> String {
        let mut s = String::from("graph arch_communities {\n  node [shape=box];\n");
        for c in &self.communities {
            s.push_str(&format!(
                "  c{} [label={}];\n",
                c.id,
                quote(&format!("{} ({} files)", c.label, c.size))
            ));
        }
        for e in &self.community_edges {
            s.push_str(&format!(
                "  c{} -- c{} [label=\"{}\"];\n",
                e.a, e.b, e.weight
            ));
        }
        s.push_str("}\n");
        s
    }

    /// The communities scope in Mermaid. Identifiers are synthetic `c<id>`; labels are escaped.
    fn communities_mermaid(&self) -> String {
        let mut s = String::from("flowchart LR\n");
        for c in &self.communities {
            s.push_str(&format!(
                "  c{}[\"{} ({} files)\"]\n",
                c.id,
                escape(&c.label),
                c.size
            ));
        }
        for e in &self.community_edges {
            s.push_str(&format!("  c{} --- |{}| c{}\n", e.a, e.weight, e.b));
        }
        s
    }
}

impl CouplingResult {
    /// Graphviz DOT. Undirected edges, because co-change has no direction.
    #[must_use]
    pub fn to_dot(&self) -> String {
        let mut s = String::from("graph coupling {\n  node [shape=box];\n");
        let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for p in &self.pairs {
            for path in [p.a.as_str(), p.b.as_str()] {
                if seen.insert(path) {
                    s.push_str(&format!("  {} [label={}];\n", quote(path), quote(path)));
                }
            }
        }
        for p in &self.pairs {
            s.push_str(&format!(
                "  {} -- {} [label=\"{}%\"];\n",
                quote(&p.a),
                quote(&p.b),
                p.confidence
            ));
        }
        s.push_str("}\n");
        s
    }

    /// Mermaid `flowchart`, with synthetic identifiers.
    #[must_use]
    pub fn to_mermaid(&self) -> String {
        let mut s = String::from("flowchart LR\n");
        let mut order: Vec<&str> = Vec::new();
        for p in &self.pairs {
            for path in [p.a.as_str(), p.b.as_str()] {
                if !order.contains(&path) {
                    order.push(path);
                }
            }
        }
        for (i, path) in order.iter().enumerate() {
            s.push_str(&format!("  n{i}[\"{}\"]\n", escape(path)));
        }
        for p in &self.pairs {
            let a = order.iter().position(|x| *x == p.a.as_str()).unwrap_or(0);
            let b = order.iter().position(|x| *x == p.b.as_str()).unwrap_or(0);
            s.push_str(&format!("  n{a} --- |{}%| n{b}\n", p.confidence));
        }
        s
    }
}

impl HealthResult {
    /// Graphviz DOT over the hotspots dimension.
    ///
    /// Nodes only: hotspots are a ranking, not a graph, and inventing edges between them would
    /// imply a relationship the data does not carry.
    #[must_use]
    pub fn to_dot(&self) -> String {
        let mut s = String::from("digraph hotspots {\n  node [shape=box];\n");
        for row in self.hotspots.iter().flatten() {
            s.push_str(&format!(
                "  {} [label={}];\n",
                quote(&row.path),
                quote(&row.path)
            ));
        }
        s.push_str("}\n");
        s
    }

    /// Mermaid `flowchart` over the hotspots dimension, with synthetic identifiers.
    #[must_use]
    pub fn to_mermaid(&self) -> String {
        let mut s = String::from("flowchart TD\n");
        for (i, row) in self.hotspots.iter().flatten().enumerate() {
            s.push_str(&format!("  n{i}[\"{}\"]\n", escape(&row.path)));
        }
        s
    }
}

impl GraphResult {
    /// Graphviz DOT.
    #[must_use]
    pub fn to_dot(&self) -> String {
        let mut s = String::from("digraph knowledge_graph {\n  rankdir=LR;\n  node [shape=box];\n");
        for n in &self.nodes {
            s.push_str(&format!(
                "  {} [label={}];\n",
                quote(&n.id),
                quote(&n.label)
            ));
        }
        for e in &self.edges {
            s.push_str(&format!(
                "  {} -> {} [label={}];\n",
                quote(&e.from),
                quote(&e.to),
                quote(&e.kind)
            ));
        }
        s.push_str("}\n");
        s
    }

    /// Mermaid `flowchart`, with synthetic identifiers.
    #[must_use]
    pub fn to_mermaid(&self) -> String {
        let mut s = String::from("flowchart LR\n");
        let index: std::collections::BTreeMap<&str, usize> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.as_str(), i))
            .collect();
        for (i, n) in self.nodes.iter().enumerate() {
            s.push_str(&format!("  n{i}[\"{}\"]\n", escape(&n.label)));
        }
        for e in &self.edges {
            if let (Some(a), Some(b)) = (index.get(e.from.as_str()), index.get(e.to.as_str())) {
                s.push_str(&format!("  n{a} --> |{}| n{b}\n", escape(&e.kind)));
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realistic_socket_paths_fit_in_sockaddr_un() {
        let macos =
            "/Users/somebody-with-a-long-name/Library/Application Support/engram/daemon.sock";
        assert!(
            socket_path_fits(macos),
            "len {} exceeds sun_path",
            macos.len()
        );
        assert!(!socket_path_fits(&"x".repeat(MAX_SOCKET_PATH_LEN)));
    }

    #[test]
    fn only_restore_calls_are_mutating() {
        let mutating = [
            Call::RestoreApply {
                path: None,
                id: "x".into(),
                before: false,
                paths: vec![],
                force: false,
                requested_by: None,
            },
            Call::RestoreUndo { path: None },
            Call::RestoreRedo { path: None },
        ];
        for c in &mutating {
            assert!(c.is_mutating(), "{} should be mutating", c.method());
        }

        // Planning is a read. Conflating it with applying would either gate the safe
        // operation or, worse, imply the unsafe one was gated.
        let reads = [
            Call::RestorePlan {
                path: None,
                id: "x".into(),
                before: false,
                paths: vec![],
            },
            Call::IntentList {
                path: None,
                limit: None,
                cursor: None,
            },
            Call::DoctorRun { path: None },
        ];
        for c in &reads {
            assert!(!c.is_mutating(), "{} should be a read", c.method());
        }
    }

    #[test]
    fn garbage_collection_is_destructive_without_being_mutating() {
        // Two different questions. `is_mutating` guards the user's files and drives
        // restore confirmation; folding GC into it would weaken that flag. But GC deletes
        // snapshots irreversibly, so it must not read as a plain query either.
        let sweep = Call::GcRun {
            path: None,
            dry_run: false,
            keep_days: None,
            thin_days: None,
            max_snapshots: None,
        };
        assert!(!sweep.is_mutating(), "GC writes no file in the worktree");
        assert!(sweep.is_destructive(), "GC deletes snapshots for good");

        let preview = Call::GcRun {
            path: None,
            dry_run: true,
            keep_days: None,
            thin_days: None,
            max_snapshots: None,
        };
        assert!(
            !preview.is_destructive(),
            "--dry-run must be safe to run anywhere, or nobody will preview"
        );

        for c in [
            Call::RestoreUndo { path: None },
            Call::DoctorRun { path: None },
            Call::AdapterSync { path: None },
        ] {
            assert!(
                !c.is_destructive(),
                "{} does not destroy history",
                c.method()
            );
        }
    }

    #[test]
    fn calls_round_trip_through_json() {
        let calls = [
            Call::RepoAttach {
                path: "/w/api".into(),
            },
            Call::IntentBegin {
                path: None,
                title: "add rate limiting".into(),
                body: Some("token bucket".into()),
                agent: Some("claude-code".into()),
                source: Some("mcp".into()),
            },
            Call::RestoreApply {
                path: None,
                id: "01JI".into(),
                before: true,
                paths: vec!["src/a.rs".into()],
                force: false,
                requested_by: Some(engram_core::RestoreRequester::Mcp),
            },
            Call::Shutdown,
        ];
        for call in calls {
            let env = Envelope {
                id: 42,
                call: call.clone(),
            };
            let json = serde_json::to_string(&env).unwrap();
            let back: Envelope = serde_json::from_str(&json).unwrap();
            assert_eq!(back.id, 42);
            assert_eq!(back.call.method(), call.method());
        }
    }

    #[test]
    fn sync_calls_and_replies_round_trip_and_touch_nothing() {
        let calls = [
            Call::SyncLoginStart {
                server_url: "http://127.0.0.1:8480".into(),
                device_name: Some("laptop".into()),
                ca_bundle: None,
            },
            Call::SyncLoginPoll,
            Call::SyncLogout,
            Call::SyncEnable {
                path: Some("/w".into()),
                prompts: Some("exclude".into()),
                display_name: None,
            },
            Call::SyncDisable { path: None },
            Call::SyncPrompts {
                path: None,
                prompts: "include".into(),
            },
            Call::SyncStatus,
            Call::SyncDeadLetters,
            Call::SyncClearDead,
        ];
        for call in calls {
            assert!(
                !call.is_mutating(),
                "{} must not count as a worktree change",
                call.method()
            );
            assert!(
                !call.is_destructive(),
                "{} deletes no history",
                call.method()
            );
            let json = serde_json::to_string(&Envelope {
                id: 3,
                call: call.clone(),
            })
            .unwrap();
            let back: Envelope = serde_json::from_str(&json).unwrap();
            assert_eq!(back.call.method(), call.method());
        }
        let status = Response::SyncStatus(SyncStatusInfo {
            mode: "client".into(),
            server_url: Some("http://127.0.0.1:8480".into()),
            identity: Some("github:octocat".into()),
            device_name: Some("laptop".into()),
            device_id: Some("7".into()),
            token_state: "ok".into(),
            sync_thread: "running".into(),
            repos: vec![SyncRepoInfo {
                repo_id: "01J".into(),
                root: Some("/w".into()),
                display_name: "w".into(),
                enabled: true,
                prompts: "include".into(),
                prompts_forced_out: false,
                server_state: "ok".into(),
                pending: 3,
                gap_count: 0,
            }],
            pending: 3,
            oldest_pending_age_secs: Some(9),
            dead_letters: 0,
            dead_letters_recent: 0,
            last_push_at: None,
            last_error: None,
            last_error_class: None,
        });
        let json = serde_json::to_string(&Reply {
            id: 4,
            outcome: Outcome::ok(status.clone()),
        })
        .unwrap();
        let back: Reply = serde_json::from_str(&json).unwrap();
        match back.outcome {
            Outcome::Ok(r) => match *r {
                Response::SyncStatus(s) => assert_eq!(s.repos[0].pending, 3),
                other => panic!("{other:?}"),
            },
            Outcome::Err(e) => panic!("{e:?}"),
        }
    }

    #[test]
    fn a_restore_apply_without_a_requester_deserialises_as_unspecified() {
        // An older CLI sends no `requested_by`; it must still parse, and be recorded as `cli`.
        let json = r#"{"id":7,"method":"restore_apply","params":
            {"path":null,"id":"01JI","before":true,"paths":[],"force":false}}"#;
        let env: Envelope = serde_json::from_str(json).unwrap();
        match env.call {
            Call::RestoreApply { requested_by, .. } => assert_eq!(requested_by, None),
            other => panic!("expected RestoreApply, got {other:?}"),
        }
        let json = r#"{"id":7,"method":"restore_apply","params":
            {"path":null,"id":"01JI","before":true,"paths":[],"force":false,
             "requested_by":"mcp"}}"#;
        let env: Envelope = serde_json::from_str(json).unwrap();
        match env.call {
            Call::RestoreApply { requested_by, .. } => {
                assert_eq!(requested_by, Some(engram_core::RestoreRequester::Mcp));
            }
            other => panic!("expected RestoreApply, got {other:?}"),
        }
    }

    #[test]
    fn replies_round_trip_including_errors() {
        let ok = Reply {
            id: 1,
            outcome: Outcome::ok(Response::Done),
        };
        let json = serde_json::to_string(&ok).unwrap();
        assert!(matches!(
            serde_json::from_str::<Reply>(&json).unwrap().outcome,
            Outcome::Ok(b) if matches!(*b, Response::Done)
        ));

        let err = Reply {
            id: 2,
            outcome: Outcome::Err(RpcError {
                kind: ErrorKind::Refused,
                message: "a rebase is in progress".into(),
            }),
        };
        let json = serde_json::to_string(&err).unwrap();
        let back: Reply = serde_json::from_str(&json).unwrap();
        match back.outcome {
            Outcome::Err(e) => {
                assert_eq!(e.kind, ErrorKind::Refused);
                assert!(e.message.contains("rebase"));
            }
            Outcome::Ok(_) => panic!("expected an error"),
        }
    }

    #[test]
    fn a_repo_info_from_an_older_daemon_still_parses() {
        // A CLI upgraded before its daemon reads a reply with neither `state` nor `error`.
        let old = r#"{"repo_id":"R","root":"/w","watching":true,"head_ref":null,"head":null,
                      "repo_state":"clean","snapshots":1,"intents":0,"needs_full_scan":false}"#;
        let info: RepoInfo = serde_json::from_str(old).unwrap();
        assert!(info.watching);
        assert_eq!(info.state, "");
        assert_eq!(info.error, None);
    }

    #[test]
    fn method_names_are_unique() {
        // They appear in the journal and in logs, so a duplicate would make two different
        // operations indistinguishable after the fact.
        let calls = [
            Call::RepoAttach {
                path: String::new(),
            },
            Call::RepoDetach {
                path: String::new(),
            },
            Call::RepoStatus { path: None },
            Call::IntentBegin {
                path: None,
                title: String::new(),
                body: None,
                agent: None,
                source: None,
            },
            Call::IntentEnd {
                intent_id: String::new(),
                outcome: String::new(),
            },
            Call::IntentList {
                path: None,
                limit: None,
                cursor: None,
            },
            Call::IntentGet { id: String::new() },
            Call::SnapshotCheckpoint {
                path: None,
                intent_id: None,
                label: None,
            },
            Call::SnapshotList {
                path: None,
                limit: None,
            },
            Call::SnapshotDiff {
                path: None,
                id: String::new(),
                vs: None,
                path_filter: None,
                stat: false,
            },
            Call::RestorePlan {
                path: None,
                id: String::new(),
                before: false,
                paths: vec![],
            },
            Call::RestoreApply {
                path: None,
                id: String::new(),
                before: false,
                paths: vec![],
                force: false,
                requested_by: None,
            },
            Call::RestoreUndo { path: None },
            Call::PolicyExplain {
                path: None,
                target: String::new(),
            },
            Call::DoctorRun { path: None },
            Call::Shutdown,
            Call::ArchMap {
                path: None,
                scope: None,
                limit: None,
            },
            Call::ArchCoupling {
                path: None,
                limit: None,
            },
            Call::ArchDeps {
                path: None,
                kind: None,
                manifest: None,
            },
            Call::ArchSymbols {
                path: None,
                kind: None,
                file: None,
                symbol: None,
                limit: None,
                cursor: None,
            },
            Call::HealthReport {
                path: None,
                dimension: None,
                window_days: None,
                lens: None,
                limit: None,
            },
            Call::GraphLevel {
                path: None,
                level: None,
                focus: None,
                depth: None,
                limit: None,
                cursor: None,
            },
            Call::SyncLoginStart {
                server_url: String::new(),
                device_name: None,
                ca_bundle: None,
            },
            Call::SyncLoginPoll,
            Call::SyncLogout,
            Call::SyncEnable {
                path: None,
                prompts: None,
                display_name: None,
            },
            Call::SyncDisable { path: None },
            Call::SyncPrompts {
                path: None,
                prompts: String::new(),
            },
            Call::SyncStatus,
            Call::SyncDeadLetters,
            Call::SyncClearDead,
        ];
        let names: std::collections::BTreeSet<&str> = calls.iter().map(Call::method).collect();
        assert_eq!(names.len(), calls.len(), "duplicate method name");
    }

    /// The six view calls, enumerated.
    ///
    /// Enumerated rather than inferred from the match arms because `is_destructive()` is a
    /// `matches!` the compiler cannot police: it answers `false` for anything new, which is the
    /// right default and also means nothing but this list guards it.
    fn view_calls() -> Vec<Call> {
        vec![
            Call::ArchMap {
                path: Some("/w".into()),
                scope: Some("files".into()),
                limit: Some(100),
            },
            Call::ArchCoupling {
                path: Some("/w".into()),
                limit: Some(50),
            },
            Call::ArchDeps {
                path: Some("/w".into()),
                kind: Some("runtime".into()),
                manifest: Some("Cargo.toml".into()),
            },
            Call::ArchSymbols {
                path: Some("/w".into()),
                kind: Some("function".into()),
                file: Some("src".into()),
                symbol: Some("main".into()),
                limit: Some(10),
                cursor: Some("file:src/a.rs".into()),
            },
            Call::HealthReport {
                path: Some("/w".into()),
                dimension: Some("hotspots".into()),
                window_days: Some(30),
                lens: Some("churn".into()),
                limit: Some(20),
            },
            Call::GraphLevel {
                path: Some("/w".into()),
                level: Some("file".into()),
                focus: Some("mod:src".into()),
                depth: Some(2),
                limit: Some(500),
                cursor: None,
            },
        ]
    }

    #[test]
    fn every_view_call_is_a_read() {
        let expected = [
            "arch.map",
            "arch.coupling",
            "arch.deps",
            "arch.symbols",
            "health.report",
            "graph.level",
        ];
        let calls = view_calls();
        assert_eq!(calls.len(), expected.len());
        for (call, name) in calls.iter().zip(expected) {
            assert_eq!(call.method(), name);
            assert!(!call.is_mutating(), "{name} must not mutate a worktree");
            assert!(
                !call.is_destructive(),
                "{name} must not destroy recorded history"
            );
        }
        let names: std::collections::BTreeSet<&str> = calls.iter().map(Call::method).collect();
        assert_eq!(names.len(), calls.len(), "duplicate method name");
    }

    #[test]
    fn view_calls_round_trip_through_json() {
        for call in view_calls() {
            let env = Envelope {
                id: 7,
                call: call.clone(),
            };
            let json = serde_json::to_string(&env).unwrap();
            let back: Envelope = serde_json::from_str(&json).unwrap();
            assert_eq!(back.call.method(), call.method());
        }
    }

    /// No analysis crate may be named anywhere in this crate's source.
    ///
    /// `engram-rpc` cannot depend on `engram-graph` and `engram-graph` cannot gain `serde`
    /// without a new `[dependencies]` entry, so a result type that embedded an analysis type
    /// could not compile — but the grep is cheap and it fails on the *first* attempt rather than
    /// after someone has edited two manifests.
    #[test]
    fn no_analysis_type_crosses_the_wire() {
        let sources = [
            ("lib.rs", include_str!("lib.rs")),
            ("transport.rs", include_str!("transport.rs")),
        ];
        for (name, text) in sources {
            for forbidden in ["engram_graph::", "engram_git::", "engram_store::"] {
                // This test's own mention of the tokens is the one allowed occurrence, so the
                // check runs over the lines that are not it.
                let offenders: Vec<&str> = text
                    .lines()
                    .filter(|l| l.contains(forbidden))
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .filter(|l| !l.contains("for forbidden in"))
                    .collect();
                assert!(
                    offenders.is_empty(),
                    "{name} names {forbidden}: analysis types do not cross the wire, they are \
                     mirrored in engramd::views::wire. Offending lines: {offenders:?}"
                );
            }
        }
    }

    /// A label built from everything a path or symbol name can legally contain and everything an
    /// attacker would like it to.
    fn hostile() -> String {
        format!(
            "a\"b\\c{nl}d]e}}f|g-->h]]>i<script>j&k'l{ctl}m#n#35;o",
            nl = '\n',
            ctl = '\u{1}'
        )
    }

    fn coverage() -> ViewCoverage {
        ViewCoverage {
            files_in_tree: 1,
            files_scanned: 1,
            unscanned_extensions: vec![],
            snapshot_id: "01J".into(),
            tree: "deadbeef".into(),
            captured_at: 0,
            scan_in_progress: false,
            scan_stale_files: 0,
            scan_unscanned_files: 0,
        }
    }

    fn derivation() -> Derivation {
        Derivation {
            files_needed: 0,
            files_read: 0,
            files_over_budget: 0,
            files_unreadable: 0,
            unreadable_paths: vec![],
            budget_files: 1,
            budget_ms: 1,
            budget_exhausted: false,
            complete: true,
            build_ms: 0,
        }
    }

    fn hostile_emitters() -> Vec<(&'static str, String, String)> {
        let label = hostile();
        let blast = BlastResult {
            scope: vec![label.clone()],
            neighbours: vec![Coupled {
                path: label.clone(),
                support: 2,
                own_bursts: 3,
                confidence: 66,
                risk: "high".into(),
                imports: vec![],
                import_how: None,
                symbols: vec![],
                changed_symbols: vec![],
            }],
            bursts_considered: 3,
            bursts_ignored_as_bulk: 0,
        };
        let map = ArchMapResult {
            scope: "files".into(),
            nodes: vec![MapNode {
                path: label.clone(),
                community: Some(0),
                dependents: Some(0),
                dependencies: Some(1),
                in_degree: 0,
                out_degree: 1,
                churn_commits: None,
                dead_candidate_tier: None,
            }],
            edges: vec![MapEdge {
                from: label.clone(),
                to: label.clone(),
                lang: "rust".into(),
                how: label.clone(),
                confidence: 90,
                symbols: vec![],
                symbols_known: false,
            }],
            communities: vec![],
            community_edges: vec![],
            detection: Detection {
                algorithm: "label_propagation".into(),
                iterations: 1,
                converged: true,
            },
            limit_applied: 1,
            edges_truncated: false,
            edges_dropped_stale: 0,
            notes: vec![],
            coverage: coverage(),
        };
        let coupling = CouplingResult {
            pairs: vec![CouplingPair {
                a: label.clone(),
                b: format!("{label}2"),
                support: 2,
                a_bursts: 3,
                b_bursts: 4,
                confidence: 50,
                confidence_a_to_b: 50,
                confidence_b_to_a: 40,
                risk: "medium".into(),
            }],
            bursts_considered: 4,
            bursts_ignored_as_bulk: 0,
            bursts_outside_window: 0,
            window_days: 90,
            pairs_before_import_filter: 1,
            limit_applied: 500,
            truncated: false,
            notes: vec![],
            coverage: coverage(),
        };
        let health = HealthResult {
            dimension: "hotspots".into(),
            hotspots: Some(vec![HotspotRow {
                path: label.clone(),
                churn_commits: Some(1),
                dependents: Some(0),
                cochange_fanout: None,
                engram_bursts: Some(0),
                fix_commits: Some(0),
                top_author_share: None,
                commits_excluded_as_bulk: Some(0),
                rank: Some(2.0),
                score: None,
                absence: None,
            }]),
            ownership: None,
            dead_code: None,
            trend: None,
            weights: None,
            maxima: None,
            lens: None,
            dimensions: Dimensions {
                covered: vec![],
                not_covered: vec![],
            },
            history_unmeasured_reason: None,
            history: None,
            limit_applied: Some(1),
            derivation: derivation(),
            notes: vec![],
            coverage: coverage(),
        };
        let graph = GraphResult {
            level: "file".into(),
            focus: None,
            depth: Some(1),
            nodes: vec![GraphNode {
                id: format!("file:{label}"),
                label: label.clone(),
                level: "file".into(),
                parent: None,
                degree: 1,
                files_total: 1,
                descendants_total: 0,
            }],
            edges: vec![GraphEdge {
                from: format!("file:{label}"),
                to: format!("file:{label}"),
                kind: label.clone(),
                weight: 1,
                lang: None,
                how: None,
                confidence: None,
                symbols: vec![],
                symbols_known: false,
            }],
            totals: GraphTotals {
                nodes_at_level: 1,
                edges_at_level: 1,
                nodes_returned: 1,
                edges_returned: 1,
                lower_bound: false,
            },
            limit_applied: 1,
            next_cursor: None,
            edges_truncated: false,
            edge_limit_applied: 1,
            edges_dropped_stale: 0,
            derivation: None,
            notes: vec![],
            coverage: coverage(),
        };
        let grouped = communities_map(&label);
        vec![
            ("blast", blast.to_dot(), blast.to_mermaid()),
            ("arch_map", map.to_dot(), map.to_mermaid()),
            ("arch_communities", grouped.to_dot(), grouped.to_mermaid()),
            ("coupling", coupling.to_dot(), coupling.to_mermaid()),
            ("health", health.to_dot(), health.to_mermaid()),
            ("graph", graph.to_dot(), graph.to_mermaid()),
        ]
    }

    /// A communities-scope map: two communities named `label` and `other`, one edge between.
    fn communities_map(label: &str) -> ArchMapResult {
        ArchMapResult {
            scope: "communities".into(),
            nodes: vec![],
            edges: vec![],
            communities: vec![
                CommunityInfo {
                    id: 0,
                    size: 3,
                    label: label.to_owned(),
                    internal_edges: 2,
                    external_edges: 1,
                },
                CommunityInfo {
                    id: 1,
                    size: 2,
                    label: "other".into(),
                    internal_edges: 1,
                    external_edges: 1,
                },
            ],
            community_edges: vec![AggregateEdge {
                a: 0,
                b: 1,
                weight: 4,
            }],
            detection: Detection {
                algorithm: "label_propagation".into(),
                iterations: 1,
                converged: true,
            },
            limit_applied: 1,
            edges_truncated: false,
            edges_dropped_stale: 0,
            notes: vec![],
            coverage: coverage(),
        }
    }

    #[test]
    fn a_communities_map_draws_its_communities_in_dot_and_mermaid() {
        // M5: the communities scope leaves nodes/edges empty, so walking only those drew an
        // empty diagram for a command the README advertises.
        let map = communities_map("crates/engramd");
        let dot = map.to_dot();
        assert!(dot.starts_with("graph arch_communities {"), "{dot}");
        assert!(
            dot.contains("c0 [label=\"crates/engramd (3 files)\"]"),
            "{dot}"
        );
        assert!(dot.contains("c1 [label=\"other (2 files)\"]"), "{dot}");
        assert!(dot.contains("c0 -- c1 [label=\"4\"]"), "{dot}");

        let mermaid = map.to_mermaid();
        assert!(mermaid.starts_with("flowchart LR\n"), "{mermaid}");
        assert!(
            mermaid.contains("c0[\"crates/engramd (3 files)\"]"),
            "{mermaid}"
        );
        assert!(mermaid.contains("c1[\"other (2 files)\"]"), "{mermaid}");
        assert!(mermaid.contains("c0 --- |4| c1"), "{mermaid}");
    }

    #[test]
    fn dot_output_survives_a_hostile_label() {
        for (name, dot, _) in hostile_emitters() {
            assert!(
                dot.ends_with('\n'),
                "{name}: dot output is one statement per line and ends one"
            );
            for (i, line) in dot.lines().enumerate() {
                assert!(
                    !line.chars().any(|c| (c as u32) < 0x20),
                    "{name} line {i} carries a raw control character"
                );
                // Quotes must be balanced once escaped ones are removed, or the identifier has
                // closed early and everything after it is DOT the data authored.
                let unescaped = line.replace("\\\\", "").replace("\\\"", "");
                assert_eq!(
                    unescaped.matches('"').count() % 2,
                    0,
                    "{name} line {i} has unbalanced quotes: {line}"
                );
            }
        }
    }

    #[test]
    fn mermaid_output_survives_a_hostile_label() {
        for (name, _, mermaid) in hostile_emitters() {
            for (i, line) in mermaid.lines().enumerate() {
                assert!(
                    !line.chars().any(|c| (c as u32) < 0x20),
                    "{name} line {i} carries a raw control character"
                );
                let label_content = line
                    .split_once('[')
                    .and_then(|(_, rest)| rest.rsplit_once(']'))
                    .map(|(inner, _)| inner)
                    .unwrap_or("");
                for forbidden in ["-->", "]]>", "<script", "|", "{", "}"] {
                    assert!(
                        !label_content.contains(forbidden),
                        "{name} line {i} label carries {forbidden}: {line}"
                    );
                }
                // `#` is mermaid's entity introducer, so a literal one in a label makes the
                // rendered text differ from the file's real name.
                assert!(
                    !label_content.contains('#') || label_content.contains("&#35;"),
                    "{name} line {i} label carries a raw #: {line}"
                );
            }
            // An edge arrow is the only place `-->` may appear, and only outside a label.
            for line in mermaid.lines().filter(|l| l.contains("-->")) {
                assert!(
                    line.contains("n0 -->") || line.contains("--> |"),
                    "{name}: an arrow appeared outside an edge statement: {line}"
                );
            }
        }
    }

    #[test]
    fn the_mermaid_escaper_does_not_double_escape_its_own_entities() {
        // `&` first, or `&quot;` becomes `&amp;quot;` and the label shows the entity rather
        // than the character.
        assert_eq!(escape("\""), "&quot;");
        assert_eq!(escape("&"), "&amp;");
        assert_eq!(escape("&quot;"), "&amp;quot;");
        assert_eq!(escape("#35;"), "&#35;35;");
    }

    #[test]
    fn mermaid_identifiers_never_carry_repository_content() {
        for (name, _, mermaid) in hostile_emitters() {
            for line in mermaid.lines() {
                let id = line.trim().split(['[', ' ']).next().unwrap_or("");
                // `flowchart` is the header and `style` introduces a directive whose own
                // identifier is checked on the statement that declared the node.
                if id.is_empty() || id == "flowchart" || id == "style" {
                    continue;
                }
                assert!(
                    id.len() <= 4
                        && id
                            .strip_prefix(['n', 's', 'c'])
                            .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit())),
                    "{name}: {id} is not a synthetic identifier"
                );
            }
        }
    }

    #[test]
    fn view_results_carry_no_defaulted_numeric() {
        // A `#[serde(default)]` numeric would deserialise a missing field as zero, which is
        // exactly the measured-or-absent rule this section exists to keep.
        let source = include_str!("lib.rs");
        let views = source
            .split_once("// Architecture, Code Health and Knowledge Graph results")
            .expect("the views section must still be findable")
            .1
            .split_once("#[cfg(test)]")
            .expect("the test module must still follow it")
            .0;
        let offenders: Vec<&str> = views
            .lines()
            .map(str::trim)
            .filter(|l| l.contains("#[serde(default)]"))
            .filter(|l| !l.starts_with("//"))
            .collect();
        assert!(
            offenders.is_empty(),
            "a view result type gained a serde default; an absent number must stay absent: \
             {offenders:?}"
        );
    }

    // ---- supervised runs and sessions ------------------------------------------------

    fn run_calls() -> Vec<Call> {
        vec![
            Call::RunBegin {
                path: Some("/w".into()),
                cwd: "/w/sub".into(),
                label: "tests".into(),
                agent: "aider".into(),
                argv0: "aider".into(),
                argc: 3,
                args: Some(RedactedArgs::new(vec!["--yes".into(), "x".into()])),
                pid: 4242,
            },
            Call::RunHeartbeat {
                run_id: "01JRUN".into(),
            },
            Call::RunEnd {
                run_id: "01JRUN".into(),
                exited_at: 1_700_000_000_000_000,
                exit: RunExit::Exited { code: 7 },
            },
            Call::RunEnd {
                run_id: "01JRUN".into(),
                exited_at: 1,
                exit: RunExit::Signaled { signal: 15 },
            },
            Call::RunEnd {
                run_id: "01JRUN".into(),
                exited_at: 1,
                exit: RunExit::NotStarted,
            },
            Call::RunArgs {
                id: "01JRUN".into(),
            },
            Call::SessionList {
                path: None,
                limit: Some(20),
            },
            Call::SessionPrompts {
                path: None,
                session: "s".into(),
                limit: Some(50),
                files_cap: Some(200),
                from: Some("01JP".into()),
            },
        ]
    }

    #[test]
    fn run_and_session_calls_are_neither_mutating_nor_destructive() {
        for c in run_calls() {
            assert!(!c.is_mutating(), "{} must not be mutating", c.method());
            assert!(
                !c.is_destructive(),
                "{} must not be destructive",
                c.method()
            );
        }
    }

    #[test]
    fn run_and_session_calls_have_their_documented_method_names_and_stay_unique() {
        let names: Vec<&str> = run_calls().iter().map(Call::method).collect();
        for want in [
            "run.begin",
            "run.heartbeat",
            "run.end",
            "run.args",
            "session.list",
            "session.prompts",
        ] {
            assert!(names.contains(&want), "missing {want}: {names:?}");
        }
        let existing = [
            "restore.plan",
            "restore.apply",
            "intent.begin",
            "intent.end",
            "snapshot.checkpoint",
        ];
        for n in &names {
            assert!(
                !existing.contains(n),
                "{n} collides with an existing method"
            );
        }
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            6,
            "run.end appears three times in the sample, the rest once"
        );
    }

    #[test]
    fn every_run_and_session_call_round_trips_through_the_envelope() {
        for (i, c) in run_calls().into_iter().enumerate() {
            let json = serde_json::to_string(&Envelope {
                id: i as u64,
                call: c.clone(),
            })
            .unwrap();
            let back: Envelope = serde_json::from_str(&json).unwrap();
            assert_eq!(back.id, i as u64);
            assert_eq!(back.call.method(), c.method());
            // Same JSON after the round trip.
            assert_eq!(
                serde_json::to_string(&Envelope {
                    id: i as u64,
                    call: back.call
                })
                .unwrap(),
                json
            );
        }
    }

    #[test]
    fn redacted_args_debug_prints_a_count_and_never_the_arguments() {
        let args = RedactedArgs::new(vec!["--password".into(), "hunter2CANARY".into()]);
        assert_eq!(format!("{args:?}"), "RedactedArgs(2)");
        let call = Call::RunBegin {
            path: None,
            cwd: "/w".into(),
            label: "l".into(),
            agent: "a".into(),
            argv0: "tool".into(),
            argc: 3,
            args: Some(args),
            pid: 1,
        };
        let shown = format!("{call:?}");
        assert!(shown.contains("RedactedArgs(2)"), "{shown}");
        assert!(!shown.contains("hunter2CANARY"), "{shown}");
        assert!(!shown.contains("--password"), "{shown}");
    }

    #[test]
    fn redacted_args_serialise_as_a_plain_array() {
        let json = serde_json::to_string(&RedactedArgs::new(vec!["a".into(), "b".into()])).unwrap();
        assert_eq!(json, r#"["a","b"]"#);
        let back: RedactedArgs = serde_json::from_str(&json).unwrap();
        assert_eq!(back.as_slice(), ["a", "b"]);
    }

    fn summary() -> IntentSummary {
        IntentSummary {
            id: "01J".into(),
            title: "t".into(),
            source: "adapter".into(),
            agent: Some("claude-code".into()),
            status: "closed".into(),
            confidence: 80,
            started_at: 10,
            ended_at: Some(20),
            files: 2,
            bursts: 1,
            before_snapshot: Some("01B".into()),
            latest_snapshot: None,
            kind: None,
            in_run: None,
            run_candidates: vec![],
        }
    }

    const TODAYS_SUMMARY: &str = r#"{"id":"01J","title":"t","source":"adapter","agent":"claude-code","status":"closed","confidence":80,"started_at":10,"ended_at":20,"files":2,"bursts":1,"before_snapshot":"01B","latest_snapshot":null}"#;

    #[test]
    fn an_intent_summary_without_the_new_fields_is_byte_identical_to_todays() {
        assert_eq!(serde_json::to_string(&summary()).unwrap(), TODAYS_SUMMARY);
    }

    #[test]
    fn an_intent_detail_without_a_run_is_byte_identical_to_todays() {
        let d = IntentDetail {
            summary: summary(),
            body: None,
            paths: vec![PathChange {
                path: "a.rs".into(),
                change: "modify".into(),
                origin: "fs_write".into(),
            }],
            run: None,
        };
        assert_eq!(
            serde_json::to_string(&d).unwrap(),
            format!(
                r#"{{"summary":{TODAYS_SUMMARY},"body":null,"paths":[{{"path":"a.rs","change":"modify","origin":"fs_write"}}]}}"#
            )
        );
    }

    #[test]
    fn a_plan_result_without_contested_or_notes_is_byte_identical_to_todays() {
        let p = PlanResult {
            target_snapshot: "01T".into(),
            pre_image_tree: "tree".into(),
            ops: 1,
            summary: "1 write".into(),
            paths: vec!["a.rs".into()],
            filtered_out: 0,
            omissions: vec![],
            needs_confirmation: false,
            contested: vec![],
            notes: vec![],
            coupled: vec![],
        };
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"target_snapshot":"01T","pre_image_tree":"tree","ops":1,"summary":"1 write","paths":["a.rs"],"filtered_out":0,"omissions":[],"needs_confirmation":false,"coupled":[]}"#
        );
    }

    #[test]
    fn replies_from_an_older_daemon_without_the_new_fields_still_parse() {
        let s: IntentSummary = serde_json::from_str(TODAYS_SUMMARY).unwrap();
        assert_eq!((s.kind, s.in_run, s.run_candidates), (None, None, vec![]));
        let d: IntentDetail = serde_json::from_str(&format!(
            r#"{{"summary":{TODAYS_SUMMARY},"body":null,"paths":[]}}"#
        ))
        .unwrap();
        assert!(d.run.is_none());
        let p: PlanResult = serde_json::from_str(
            r#"{"target_snapshot":"t","pre_image_tree":"p","ops":0,"summary":"","paths":[],"filtered_out":0,"omissions":[],"needs_confirmation":false,"coupled":[]}"#,
        )
        .unwrap();
        assert!(p.contested.is_empty() && p.notes.is_empty());
    }

    #[test]
    fn the_new_fields_appear_only_when_set_and_survive_a_round_trip() {
        let mut s = summary();
        s.kind = Some("run".into());
        s.in_run = Some("01RUN".into());
        s.run_candidates = vec!["01A".into(), "01B".into()];
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""kind":"run""#), "{json}");
        assert!(json.contains(r#""in_run":"01RUN""#), "{json}");
        assert!(json.contains(r#""run_candidates":["01A","01B"]"#), "{json}");
        let back: IntentSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(back.run_candidates, ["01A", "01B"]);
    }

    #[test]
    fn run_replies_round_trip() {
        let ended = Response::RunEnded(RunEnded {
            run_id: "01R".into(),
            state: "exited".into(),
            end_snapshot: Some("01S".into()),
            end_error: None,
            changed_paths: 3,
            auto_paths: 1,
            contested_paths: 2,
            contested_sample: vec![ContestedPath {
                path: "shared.txt".into(),
                reason: "also changed during run 01X".into(),
            }],
            overlap_pending: vec![],
            head_moved: false,
            snapshot_ms: 12,
            diff_ms: 3,
            diff_error: None,
        });
        let json = serde_json::to_string(&Reply {
            id: 1,
            outcome: Outcome::ok(ended),
        })
        .unwrap();
        let back: Reply = serde_json::from_str(&json).unwrap();
        match back.outcome {
            Outcome::Ok(r) => match *r {
                Response::RunEnded(e) => {
                    assert_eq!(e.contested_sample[0].path, "shared.txt");
                    assert_eq!(e.changed_paths, 3);
                }
                other => panic!("{other:?}"),
            },
            Outcome::Err(e) => panic!("{e:?}"),
        }
        let sessions = Response::Sessions(vec![SessionSummary {
            id: "s".into(),
            kind: "claude_code".into(),
            agent: None,
            first_at: 1,
            last_at: 2,
            prompts: 3,
            run: None,
            conversation: ConversationSupport {
                supported: true,
                reason: None,
                sources: vec![],
            },
        }]);
        let json = serde_json::to_string(&sessions).unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&json).unwrap(),
            Response::Sessions(v) if v[0].prompts == 3
        ));
    }
}
