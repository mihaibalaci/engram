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
            Self::NoticeList { .. } => "notice.list",
            Self::NoticeAck { .. } => "notice.ack",
            Self::PolicyExplain { .. } => "policy.explain",
            Self::DoctorRun { .. } => "doctor.run",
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
            | Self::NoticeList { .. }
            | Self::NoticeAck { .. }
            | Self::PolicyExplain { .. }
            | Self::DoctorRun { .. }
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
        matches!(self, Self::GcRun { dry_run: false, .. })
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
    Done,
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

/// A DOT-safe quoted identifier. Paths can contain quotes and backslashes.
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Mermaid label text. Quotes would close the label early and break the diagram.
fn escape(s: &str) -> String {
    s.replace('"', "&quot;")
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntentDetail {
    pub summary: IntentSummary,
    pub body: Option<String>,
    pub paths: Vec<PathChange>,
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
    /// Files this restore will **not** touch that historically moved with the ones it will.
    ///
    /// Only populated for a path-scoped restore, which is the only case where it means
    /// anything: a whole-worktree restore has no outside. These are the paths most likely to
    /// be left disagreeing with what was just reverted.
    pub coupled: Vec<Coupled>,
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
            },
            Call::RestoreUndo { path: None },
            Call::PolicyExplain {
                path: None,
                target: String::new(),
            },
            Call::DoctorRun { path: None },
            Call::Shutdown,
        ];
        let names: std::collections::BTreeSet<&str> = calls.iter().map(Call::method).collect();
        assert_eq!(names.len(), calls.len(), "duplicate method name");
    }
}
