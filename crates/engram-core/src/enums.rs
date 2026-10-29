//! Enums mirroring the `CHECK` constraints in `schema/0001_init.sql`.
//!
//! The SQL constraints are the contract; these are a projection of it. Keeping the
//! wire strings here rather than scattered through query code means
//! `engram-store`'s conformance test can drive every variant of every enum through
//! the live schema. Add a variant without adding a migration and that test fails,
//! which is where you want to find out.
//!
//! `serde` and `rusqlite` both go through `as_str`/`from_str`, so there is exactly
//! one spelling of each value and no way for the JSON form to drift from the stored
//! form.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{Error, Result};

macro_rules! sql_enum {
    (
        $(#[$emeta:meta])*
        $name:ident as $sqlname:literal {
            $( $(#[$vmeta:meta])* $variant:ident => $text:literal ),+ $(,)?
        }
    ) => {
        $(#[$emeta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $( $(#[$vmeta])* $variant ),+
        }

        impl $name {
            /// Name used in error messages and by the schema conformance test.
            pub const NAME: &'static str = $sqlname;

            /// Every variant, in declaration order. The conformance test iterates this.
            pub const ALL: &'static [Self] = &[ $( Self::$variant ),+ ];

            #[must_use]
            pub const fn as_str(&self) -> &'static str {
                match self { $( Self::$variant => $text ),+ }
            }

            #[must_use]
            pub fn valid_values() -> String {
                Self::ALL.iter().map(|v| v.as_str()).collect::<Vec<_>>().join(", ")
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(s: &str) -> Result<Self> {
                match s {
                    $( $text => Ok(Self::$variant), )+
                    other => Err(Error::UnknownVariant {
                        enum_name: $sqlname,
                        value: other.to_owned(),
                        valid: Self::valid_values(),
                    }),
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, ser: S) -> std::result::Result<S::Ok, S::Error> {
                ser.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
                let s = String::deserialize(de)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }

        #[cfg(feature = "sql")]
        impl rusqlite::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                Ok(rusqlite::types::ToSqlOutput::from(self.as_str()))
            }
        }

        #[cfg(feature = "sql")]
        impl rusqlite::types::FromSql for $name {
            fn column_result(
                v: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                let s = v.as_str()?;
                s.parse().map_err(|e| rusqlite::types::FromSqlError::Other(Box::new(e)))
            }
        }
    };
}

sql_enum! {
    /// `repo.object_hash`
    ObjectHash as "repo.object_hash" {
        Sha1 => "sha1",
        Sha256 => "sha256",
    }
}

sql_enum! {
    /// `repo.ref_backend`. gitoxide cannot write the reftable backend, so this is
    /// detected at attach time and handled by subprocess fallback rather than
    /// discovered at runtime. `docs/DESIGN-PHASE1.md` §12.
    RefBackend as "repo.ref_backend" {
        Files => "files",
        Reftable => "reftable",
    }
}

sql_enum! {
    /// `repo.watch_state`
    WatchState as "repo.watch_state" {
        Active => "active",
        Paused => "paused",
        Error => "error",
        /// Directory gone or no longer a git worktree.
        Detached => "detached",
    }
}

sql_enum! {
    /// `intent.source`. Ordered by how much we trust it.
    IntentSource as "intent.source" {
        /// Agent declared it over MCP. The guaranteed path.
        Mcp => "mcp",
        Hook => "hook",
        /// Scraped from a session transcript. Best-effort, format may break at any time.
        Adapter => "adapter",
        Editor => "editor",
        Pr => "pr",
        Manual => "manual",
        /// Daemon grouped orphan bursts after the fact.
        Inferred => "inferred",
    }
}

sql_enum! {
    /// `intent.status`
    IntentStatus as "intent.status" {
        Open => "open",
        Closed => "closed",
        /// Opened but never closed, and the declaring process is gone.
        Abandoned => "abandoned",
    }
}

sql_enum! {
    /// `intent.outcome`
    IntentOutcome as "intent.outcome" {
        Success => "success",
        Failure => "failure",
        Partial => "partial",
        Unknown => "unknown",
    }
}

sql_enum! {
    /// `snapshot.repo_state`. Anything other than `Clean` makes the working tree
    /// unsafe to rewrite, so restore refuses without `--force`.
    RepoState as "snapshot.repo_state" {
        Clean => "clean",
        Merge => "merge",
        Rebase => "rebase",
        CherryPick => "cherry_pick",
        Revert => "revert",
        Bisect => "bisect",
        Am => "am",
    }
}

impl RepoState {
    /// Whether a restore may rewrite the working tree in this state.
    ///
    /// Mid-operation worktrees hold state git will later consume (`MERGE_HEAD`,
    /// `rebase-merge/`), and rewriting files underneath that produces a mess no
    /// amount of undo cleans up.
    #[must_use]
    pub const fn is_restorable(&self) -> bool {
        matches!(self, Self::Clean)
    }
}

sql_enum! {
    /// `snapshot.kind`
    SnapshotKind as "snapshot.kind" {
        /// An edit burst settled. The common case.
        Burst => "burst",
        /// Explicitly requested, by an agent over MCP or a human on the CLI.
        Checkpoint => "checkpoint",
        /// Taken on `intent_begin`, before any edit. What `restore --before` targets.
        PreIntent => "pre_intent",
        /// Taken immediately before applying a restore. Mandatory; makes every
        /// restore undoable.
        PreRestore => "pre_restore",
        /// Daemon start, HEAD movement, or post-rescan reconciliation.
        Boundary => "boundary",
        Manual => "manual",
    }
}

sql_enum! {
    /// `snapshot.fidelity`. Recorded honestly, because an incremental snapshot is
    /// only as correct as the watcher was complete.
    Fidelity as "snapshot.fidelity" {
        /// Produced by a complete worktree scan. Authoritative.
        Full => "full",
        /// Previous tree plus this burst's path mutations. Cheap, and the reason the
        /// 100 ms budget is achievable.
        Incremental => "incremental",
        /// Capture hit a policy or error limit. See `snapshot_omission`.
        Partial => "partial",
    }
}

sql_enum! {
    /// `snapshot.retention_class`. Decay classes for the GC policy in §8.
    RetentionClass as "snapshot.retention_class" {
        Hot => "hot",
        Thin => "thin",
        Cold => "cold",
        Pinned => "pinned",
    }
}

sql_enum! {
    /// `agent_notice.kind`. What an agent is being told happened behind its back.
    ///
    /// Every variant describes a change to the working tree or to what ids resolve to —
    /// facts that invalidate an agent's cached picture of the filesystem. Nothing that
    /// leaves the tree alone belongs here, because a notice an agent can safely ignore
    /// teaches it to ignore all of them.
    NoticeKind as "agent_notice.kind" {
        /// The working tree was rewritten by someone other than this agent.
        Restore => "restore",
        /// A restore was reversed.
        Undo => "undo",
        /// A reversed restore was re-applied.
        Redo => "redo",
        /// Snapshots were dropped; ids the agent is holding may no longer resolve.
        Gc => "gc",
    }
}

sql_enum! {
    /// `snapshot_omission.reason`. Every refusal is recorded and surfaced; a restore
    /// from a snapshot with omissions says what it cannot give back.
    OmissionReason as "snapshot_omission.reason" {
        /// Matched a secret-shaped deny rule.
        DeniedSensitive => "denied_sensitive",
        DeniedPath => "denied_path",
        TooLarge => "too_large",
        /// fifo, socket, device.
        NotCapturedKind => "not_captured_kind",
        Unreadable => "unreadable",
        SecretScanHit => "secret_scan_hit",
        SubmoduleDirty => "submodule_dirty",
        Error => "error",
    }
}

sql_enum! {
    /// `burst.attribution`. Only `Declared` is presented to a user as certain.
    Attribution as "burst.attribution" {
        /// MCP handle passed by the agent.
        Declared => "declared",
        /// Writer traced to a known agent pid.
        Process => "process",
        Hook => "hook",
        /// Transcript activity overlapped in time. Weak.
        AdapterWindow => "adapter_window",
        Heuristic => "heuristic",
        Unattributed => "none",
    }
}

impl Attribution {
    /// Default confidence for this signal, 0..=100.
    ///
    /// These are the values in the `docs/DESIGN-PHASE1.md` §7 table. Overclaiming
    /// attribution is how a tool like this loses credibility on day one, so the
    /// number is stored alongside the verdict and the UI is expected to render
    /// "likely" below 80.
    #[must_use]
    pub const fn default_confidence(&self) -> u8 {
        match self {
            Self::Declared => 100,
            Self::Process => 80,
            Self::Hook => 75,
            Self::AdapterWindow => 50,
            Self::Heuristic => 25,
            Self::Unattributed => 0,
        }
    }

    /// Whether this attribution may be stated as fact rather than hedged.
    #[must_use]
    pub const fn is_certain(&self) -> bool {
        matches!(self, Self::Declared)
    }
}

sql_enum! {
    /// `burst.close_reason`
    BurstCloseReason as "burst.close_reason" {
        /// Debounce window elapsed with no further qualifying event.
        Quiet => "quiet",
        /// Hard cap hit; continues in a linked follow-on burst.
        MaxDuration => "max_duration",
        /// A git command ran. Strong intent boundary.
        HeadChange => "head_change",
        IndexChange => "index_change",
        Declared => "declared",
        PreRestore => "pre_restore",
        Shutdown => "shutdown",
    }
}

sql_enum! {
    /// `file_change.change_kind`
    ChangeKind as "file_change.change_kind" {
        Add => "add",
        Modify => "modify",
        Delete => "delete",
        Rename => "rename",
        Chmod => "chmod",
    }
}

sql_enum! {
    /// `file_change.origin`. The best human-vs-agent discriminator available without
    /// kernel tracing: an editor save arrives as an editor event, an agent write
    /// arrives as a bare filesystem write. Per-path, so a burst where a human hand
    /// edited one file mid-session records exactly that.
    Origin as "file_change.origin" {
        FsWrite => "fs_write",
        EditorSave => "editor_save",
        Declared => "declared",
        GitOp => "git_op",
        Restore => "restore",
        Scan => "scan",
    }
}

impl Origin {
    /// Whether this write is more likely a human's than an agent's.
    #[must_use]
    pub const fn is_likely_human(&self) -> bool {
        matches!(self, Self::EditorSave)
    }
}

sql_enum! {
    /// `worktree_cache.entry_kind`
    EntryKind as "worktree_cache.entry_kind" {
        File => "file",
        /// Captured as a blob holding the link target, mode 0120000. Never followed.
        Symlink => "symlink",
        /// Submodule. Commit sha recorded, never recursed.
        Gitlink => "gitlink",
    }
}

sql_enum! {
    /// `restore.requested_by`
    RestoreRequester as "restore.requested_by" {
        Cli => "cli",
        Extension => "extension",
        /// Agent-initiated. Gated behind human approval; see §9.
        Mcp => "mcp",
        Hook => "hook",
    }
}

sql_enum! {
    /// `restore.state`. `Planned` and `Applying` are the recovery states: on startup,
    /// either is enough to finish forward or reverse cleanly using the pre-image.
    RestoreState as "restore.state" {
        Planned => "planned",
        Applying => "applying",
        Applied => "applied",
        Failed => "failed",
        RolledBack => "rolled_back",
    }
}

impl RestoreState {
    /// Whether this state means the process died before it could record an outcome.
    ///
    /// Narrower than [`Self::is_unresolved`]: these are the states only a crash produces,
    /// because a live process always writes a terminal state before returning.
    #[must_use]
    pub const fn needs_recovery(&self) -> bool {
        matches!(self, Self::Planned | Self::Applying)
    }

    /// Whether the working tree may still be partially rewritten.
    ///
    /// This, not [`Self::needs_recovery`], is what a startup scan must look for. A `Failed`
    /// restore is not "interrupted" — the process lived long enough to record the failure —
    /// but it stopped at operation 3 of 10 and left the worktree in exactly the same
    /// half-applied state as a crash would. Only `Applied` and `RolledBack` mean the
    /// worktree is somewhere the user asked for.
    #[must_use]
    pub const fn is_unresolved(&self) -> bool {
        matches!(self, Self::Planned | Self::Applying | Self::Failed)
    }
}

sql_enum! {
    /// `restore_op.op`
    RestoreOpKind as "restore_op.op" {
        Write => "write",
        Delete => "delete",
        Chmod => "chmod",
        Mkdir => "mkdir",
        Rmdir => "rmdir",
        Symlink => "symlink",
    }
}

sql_enum! {
    /// `journal.op`. Append-only; this is the audit trail that makes "what did this
    /// tool do to my repository" answerable.
    JournalOp as "journal.op" {
        RepoAttach => "repo_attach",
        RepoDetach => "repo_detach",
        WatchPause => "watch_pause",
        WatchResume => "watch_resume",
        IntentBegin => "intent_begin",
        IntentEnd => "intent_end",
        IntentBind => "intent_bind",
        BurstOpen => "burst_open",
        BurstClose => "burst_close",
        Snapshot => "snapshot",
        RestorePlan => "restore_plan",
        RestoreBegin => "restore_begin",
        RestoreCommit => "restore_commit",
        RestoreFail => "restore_fail",
        RestoreUndo => "restore_undo",
        Rescan => "rescan",
        Gc => "gc",
        PolicyChange => "policy_change",
        Omission => "omission",
        Error => "error",
    }
}

sql_enum! {
    /// `journal.actor`
    JournalActor as "journal.actor" {
        Daemon => "daemon",
        Cli => "cli",
        Extension => "extension",
        Mcp => "mcp",
        Hook => "hook",
        Adapter => "adapter",
    }
}

// ---------------------------------------------------------------------------
// Migration 0006: sync state. All index-only; none of these changes capture.
// ---------------------------------------------------------------------------

sql_enum! {
    /// `sync_config.mode`. No `sync_config` row at all also means `local`, which is how
    /// every install that predates 0006 stays local without being touched.
    SyncMode as "sync_config.mode" {
        Local => "local",
        Client => "client",
    }
}

sql_enum! {
    /// `sync_config.token_state`: whether this machine holds a device token the server
    /// still accepts. `rejected` follows a 401 and waits for `engram login`.
    TokenState as "sync_config.token_state" {
        None => "none",
        Ok => "ok",
        Rejected => "rejected",
    }
}

sql_enum! {
    /// `sync_repo.prompts`: whether intent title/body and checkpoint labels are sent.
    PromptSetting as "sync_repo.prompts" {
        Include => "include",
        Exclude => "exclude",
    }
}

sql_enum! {
    /// `sync_repo.server_state`: what the server (or the committed `engram.toml`) last
    /// said about this repository. Anything but `ok` turns its gate off.
    ServerRepoState as "sync_repo.server_state" {
        Ok => "ok",
        /// An admin disabled the repository on the server (`repo_disabled` ack).
        Disabled => "disabled",
        /// The committed `engram.toml` says `[sync] allow = false`.
        Forbidden => "forbidden",
    }
}

sql_enum! {
    /// `sync_outbox.kind`: which local table `subject_id` refers to.
    OutboxKind as "sync_outbox.kind" {
        Intent => "intent",
        Burst => "burst",
        Snapshot => "snapshot",
        Restore => "restore",
        ViewSummary => "view_summary",
    }
}

sql_enum! {
    /// `sync_outbox.state`. Only `pending` rows are pushed, counted and capped.
    OutboxState as "sync_outbox.state" {
        Pending => "pending",
        /// Rejected for good (by the server, or locally as `source_gone`/`client_invalid`).
        Dead => "dead",
    }
}

sql_enum! {
    /// `restore.op`: what kind of restore a row records, so a pushed restore says so
    /// without re-deriving it from `undoes_restore_id`.
    RestoreOp as "restore.op" {
        Restore => "restore",
        Undo => "undo",
        Redo => "redo",
    }
}

sql_enum! {
    /// `restore.scope`: what the request asked for (design §6.5 mapping).
    RestoreScope as "restore.scope" {
        /// The worktree as it was before an intent started.
        BeforeIntent => "before_intent",
        /// The worktree as the intent left it.
        Intent => "intent",
        /// A whole snapshot.
        Snapshot => "snapshot",
        /// Only some paths, from any target.
        Paths => "paths",
    }
}

sql_enum! {
    /// `run.state`: where a supervised `engram run` stands.
    RunState as "run.state" {
        Running => "running",
        /// The child exited with a status code.
        Exited => "exited",
        /// The child was killed by a signal.
        Signaled => "signaled",
        /// The supervisor never started the child (a signal arrived first).
        NotStarted => "not_started",
        /// The supervisor vanished; the end of the run is only approximate.
        Abandoned => "abandoned",
    }
}
sql_enum! {
    /// `sync_config.last_error_class`: how the last failed push was classified.
    SyncErrorClass as "sync_config.last_error_class" {
        /// Network, timeout, 5xx, 429: retried with backoff.
        Transient => "transient",
        /// The server refused the batch format or the URL is wrong: retried every 15 min.
        Misconfigured => "misconfigured",
        /// 401, or a 403 for this device's user.
        DeviceRejected => "device_rejected",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every variant must survive a string round trip, or stored rows stop reading back.
    macro_rules! assert_round_trips {
        ($($t:ty),+ $(,)?) => {
            $(
                for v in <$t>::ALL {
                    let s = v.as_str();
                    assert_eq!(
                        &s.parse::<$t>().expect("variant must parse back"),
                        v,
                        "{} round trip failed for {s:?}", <$t>::NAME
                    );
                }
                assert!(
                    <$t>::ALL.iter().map(|v| v.as_str()).collect::<std::collections::HashSet<_>>().len()
                        == <$t>::ALL.len(),
                    "{} has duplicate wire strings", <$t>::NAME
                );
            )+
        };
    }

    #[test]
    fn all_variants_round_trip_and_are_unique() {
        assert_round_trips!(
            ObjectHash,
            RefBackend,
            WatchState,
            IntentSource,
            IntentStatus,
            IntentOutcome,
            RepoState,
            SnapshotKind,
            Fidelity,
            RetentionClass,
            NoticeKind,
            OmissionReason,
            Attribution,
            BurstCloseReason,
            ChangeKind,
            Origin,
            EntryKind,
            RestoreRequester,
            RestoreState,
            RestoreOpKind,
            JournalOp,
            JournalActor,
            SyncMode,
            TokenState,
            PromptSetting,
            ServerRepoState,
            OutboxKind,
            OutboxState,
            RestoreOp,
            RestoreScope,
            RunState,
            SyncErrorClass,
        );
    }

    #[test]
    fn unknown_variant_error_lists_the_valid_ones() {
        let err = "nonsense".parse::<SnapshotKind>().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("nonsense"));
        assert!(
            msg.contains("pre_restore"),
            "error must be actionable: {msg}"
        );
    }

    #[test]
    fn serde_uses_the_same_spelling_as_sql() {
        let json = serde_json::to_string(&Attribution::AdapterWindow).unwrap();
        assert_eq!(json, "\"adapter_window\"");
        assert_eq!(
            serde_json::from_str::<Attribution>("\"adapter_window\"").unwrap(),
            Attribution::AdapterWindow
        );
    }

    #[test]
    fn only_declared_attribution_is_certain() {
        for a in Attribution::ALL {
            assert_eq!(
                a.is_certain(),
                a.default_confidence() == 100,
                "{a} disagrees with itself about certainty"
            );
        }
        assert!(Attribution::Declared.is_certain());
        assert!(!Attribution::AdapterWindow.is_certain());
    }

    #[test]
    fn only_clean_worktrees_are_restorable() {
        assert!(RepoState::Clean.is_restorable());
        for s in RepoState::ALL.iter().filter(|s| **s != RepoState::Clean) {
            assert!(!s.is_restorable(), "{s} must not be silently rewritable");
        }
    }

    #[test]
    fn interrupted_restores_are_recoverable() {
        assert!(RestoreState::Planned.needs_recovery());
        assert!(RestoreState::Applying.needs_recovery());
        assert!(!RestoreState::Applied.needs_recovery());
        assert!(!RestoreState::RolledBack.needs_recovery());
        assert!(
            !RestoreState::Failed.needs_recovery(),
            "a failed restore was not interrupted: the process recorded the failure"
        );
    }

    #[test]
    fn only_applied_and_rolled_back_leave_the_worktree_resolved() {
        // What a startup scan must look for. A failed restore stopped part-way and left the
        // worktree half-rewritten, which needs a decision just as much as a crash does.
        for s in [
            RestoreState::Planned,
            RestoreState::Applying,
            RestoreState::Failed,
        ] {
            assert!(
                s.is_unresolved(),
                "{s} leaves the worktree in an unknown state"
            );
        }
        for s in [RestoreState::Applied, RestoreState::RolledBack] {
            assert!(!s.is_unresolved(), "{s} is somewhere the user asked for");
        }
    }
}
