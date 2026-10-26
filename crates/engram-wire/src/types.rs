//! The wire v1 types (design §6), field by field.
//!
//! Every request type is `#[serde(deny_unknown_fields)]`. Events are shaped
//! `{"kind", "id", "repo_id", "occurred_at", "data"}` and `data` is parsed in a second step
//! into the struct for `kind`, because serde's `deny_unknown_fields` does not combine with
//! `flatten` or internally tagged enums. Ids are carried as strings and checked by the
//! validator, so a malformed id is a value fault of one event (`bad_ulid`) rather than an
//! unparseable batch.
//!
//! What is deliberately absent is the point of this module: no blob, commit or tree id, no
//! absolute path, no omission path, no journal payload, no free-text restore error, no
//! author, no token, no user or device field (the server derives both from the bearer
//! token). Adding a field here is adding something that leaves every laptop.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub use engram_core::OutboxKind as EventKind;
pub use engram_core::{
    Attribution, BurstCloseReason, ChangeKind, Fidelity, IntentOutcome, IntentSource, IntentStatus,
    Origin, RestoreOp, RestoreRequester, RestoreScope, RestoreState, SnapshotKind,
};

/// The only version this build speaks.
pub const WIRE_VERSION: u8 = 1;

/// Enums that exist only on the wire, with the same spelling rules and the same
/// "has no variant" error text as `engram_core`'s, so the validator classifies an unknown
/// value of either kind as `bad_enum`.
macro_rules! wire_enum {
    ($(#[$m:meta])* $name:ident as $label:literal { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($variant),+ }
        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl FromStr for $name {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, String> {
                match s {
                    $($text => Ok(Self::$variant),)+
                    other => Err(format!(
                        "{} has no variant {:?} (valid: {})",
                        $label,
                        other,
                        [$($text),+].join(", ")
                    )),
                }
            }
        }
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

wire_enum! {
    /// Which session adapter produced an intent. Local rows hold free text; anything this
    /// build does not know is sent as `other`.
    AdapterName as "adapter" {
        ClaudeCode => "claude_code",
        Cursor => "cursor",
        Aider => "aider",
        Cline => "cline",
        Other => "other",
    }
}

impl AdapterName {
    /// Map a local `intent.adapter` value.
    #[must_use]
    pub fn from_local(name: &str) -> Self {
        name.parse().unwrap_or(Self::Other)
    }
}

wire_enum! {
    /// Why a file is in a restore's blast radius.
    BlastBasis as "blast_radius.basis" {
        CoChange => "co_change",
        Import => "import",
        Both => "both",
    }
}

wire_enum! {
    BlastRisk as "blast_radius.risk" {
        High => "high",
        Medium => "medium",
        Low => "low",
    }
}

wire_enum! {
    /// Per-event answer to a push.
    AckStatus as "ack.status" {
        Accepted => "accepted",
        Duplicate => "duplicate",
        Rejected => "rejected",
    }
}

wire_enum! {
    /// Whether a 400 is about one event or about the batch as a whole.
    Scope as "error.scope" {
        Batch => "batch",
        Event => "event",
    }
}

// ---------------------------------------------------------------------------
// Push request
// ---------------------------------------------------------------------------

/// `POST /api/v1/sync/push` body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Batch {
    pub wire_version: u8,
    /// The `engramd` version, ≤ 32 chars.
    pub client_version: String,
    /// ULID, for logs only.
    pub batch_id: String,
    /// Every `repo_id` an event or gap references, once.
    pub repos: Vec<RepoDescriptor>,
    pub events: Vec<Event>,
    #[serde(default)]
    pub gaps: Vec<Gap>,
}

/// One repository as the server sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoDescriptor {
    /// The local `repo.id` ULID; opaque to the server and mapped per device.
    pub repo_id: String,
    /// [`repo_key`] of the root commit: the cross-user identity of one repository.
    pub repo_key: String,
    /// Redacted, ≤ 128 chars. Default the worktree's directory name; never a path.
    pub display_name: String,
}

/// `base64url_nopad(SHA-256("engram-repo-key-v1\0" ‖ root_commit_sha))`, 43 characters.
///
/// Sent instead of the root commit id itself, so no git object id is ever in a payload.
/// It is not a secret: anyone with the repository can compute it.
#[must_use]
pub fn repo_key(root_commit_sha: &str) -> String {
    let mut input = Vec::with_capacity(19 + root_commit_sha.len());
    input.extend_from_slice(b"engram-repo-key-v1\0");
    input.extend_from_slice(root_commit_sha.as_bytes());
    crate::sha256::base64url_nopad(&crate::sha256::digest(&input))
}

/// "At least `count` events of this repository were not queued since `since`" (the outbox
/// was full).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gap {
    pub repo_id: String,
    pub count: u32,
    pub since: i64,
}

/// One synced event. `kind` is implied by `data`.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// The local row's ULID; with `kind`, the server's idempotency key.
    pub id: String,
    pub repo_id: String,
    /// µs since the epoch; which field it mirrors depends on the kind (design §6.3–6.6).
    pub occurred_at: i64,
    pub data: EventData,
}

impl Event {
    #[must_use]
    pub const fn kind(&self) -> EventKind {
        self.data.kind()
    }

    #[must_use]
    pub fn reference(&self) -> EventRef {
        EventRef {
            kind: self.kind(),
            id: self.id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventData {
    Intent(IntentData),
    Burst(BurstData),
    Snapshot(SnapshotData),
    Restore(RestoreData),
    ViewSummary(ViewSummaryData),
}

impl EventData {
    #[must_use]
    pub const fn kind(&self) -> EventKind {
        match self {
            Self::Intent(_) => EventKind::Intent,
            Self::Burst(_) => EventKind::Burst,
            Self::Snapshot(_) => EventKind::Snapshot,
            Self::Restore(_) => EventKind::Restore,
            Self::ViewSummary(_) => EventKind::ViewSummary,
        }
    }

    /// Parse `data` for a known `kind`. Unknown fields are refused here too.
    pub fn from_value(kind: EventKind, v: serde_json::Value) -> serde_json::Result<Self> {
        Ok(match kind {
            EventKind::Intent => Self::Intent(serde_json::from_value(v)?),
            EventKind::Burst => Self::Burst(serde_json::from_value(v)?),
            EventKind::Snapshot => Self::Snapshot(serde_json::from_value(v)?),
            EventKind::Restore => Self::Restore(serde_json::from_value(v)?),
            EventKind::ViewSummary => Self::ViewSummary(serde_json::from_value(v)?),
        })
    }
}

#[derive(Serialize)]
struct EventOut<'a> {
    kind: EventKind,
    id: &'a str,
    repo_id: &'a str,
    occurred_at: i64,
    data: DataOut<'a>,
}

struct DataOut<'a>(&'a EventData);

impl Serialize for DataOut<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            EventData::Intent(d) => d.serialize(s),
            EventData::Burst(d) => d.serialize(s),
            EventData::Snapshot(d) => d.serialize(s),
            EventData::Restore(d) => d.serialize(s),
            EventData::ViewSummary(d) => d.serialize(s),
        }
    }
}

impl Serialize for Event {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        EventOut {
            kind: self.kind(),
            id: &self.id,
            repo_id: &self.repo_id,
            occurred_at: self.occurred_at,
            data: DataOut(&self.data),
        }
        .serialize(s)
    }
}

/// The envelope with `data` still unparsed: the first of the two steps.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawEvent {
    pub kind: EventKind,
    pub id: String,
    pub repo_id: String,
    pub occurred_at: i64,
    pub data: serde_json::Value,
}

impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = RawEvent::deserialize(d)?;
        let data = EventData::from_value(raw.kind, raw.data).map_err(serde::de::Error::custom)?;
        Ok(Self {
            id: raw.id,
            repo_id: raw.repo_id,
            occurred_at: raw.occurred_at,
            data,
        })
    }
}

/// An intent (`occurred_at` = `started_at`). Mutable; `updated_at` is its version, and the
/// server never replaces a stored version with an older one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentData {
    /// Redacted, ≤ 512 chars; `null` when prompts are withheld.
    pub title: Option<String>,
    /// Redacted, ≤ 16 KiB; `null` when withheld or absent.
    pub body: Option<String>,
    pub body_truncated: bool,
    /// Title and body were withheld by the repository's prompt setting.
    pub prompt_withheld: bool,
    pub source: IntentSource,
    pub status: IntentStatus,
    pub outcome: Option<IntentOutcome>,
    /// 0–100.
    pub confidence: u8,
    pub adapter: Option<AdapterName>,
    /// Redacted, ≤ 128 chars.
    pub agent: Option<String>,
    pub model: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub updated_at: i64,
    pub before_snapshot_id: Option<String>,
}

/// A settled burst (`occurred_at` = `closed_at`, else `opened_at`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BurstData {
    pub intent_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub before_snapshot_id: Option<String>,
    pub attribution: Attribution,
    pub attribution_confidence: u8,
    pub close_reason: Option<BurstCloseReason>,
    pub opened_at: i64,
    pub closed_at: Option<i64>,
    pub file_change_count: u32,
    pub event_count: u32,
    /// ≤ 1 000, repository-relative paths (redacted). Never blob ids, modes or sizes.
    pub files: Vec<FileEntry>,
    pub files_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub path: String,
    pub change_kind: ChangeKind,
    pub origin: Origin,
    pub tracked: bool,
}

/// A snapshot (`occurred_at` = `created_at`). Never a commit, tree or ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotData {
    pub snapshot_kind: SnapshotKind,
    pub fidelity: Fidelity,
    pub file_count: u32,
    pub omission_count: u32,
    pub capture_ms: Option<u32>,
    pub created_at: i64,
    pub intent_id: Option<String>,
    /// The checkpoint label, redacted, ≤ 512 chars; `null` when prompts are withheld.
    pub label: Option<String>,
    pub label_withheld: bool,
}

/// A finished restore, undo or redo (`occurred_at` = `started_at`). Pushed once, at its
/// terminal state. Never the free-text error, blob ids or modes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreData {
    pub op: RestoreOp,
    pub scope: RestoreScope,
    pub requested_by: RestoreRequester,
    /// `applied`, `failed` or `rolled_back`.
    pub state: RestoreState,
    pub target_snapshot_id: Option<String>,
    pub pre_restore_snapshot_id: Option<String>,
    pub undoes_restore_id: Option<String>,
    pub intent_id: Option<String>,
    pub ops_total: u32,
    pub ops_applied: u32,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    /// ≤ 1 000, redacted.
    pub paths: Vec<String>,
    pub paths_truncated: bool,
    /// ≤ 50 files likely affected, computed at push time on the laptop.
    pub blast_radius: Vec<BlastEntry>,
    pub blast_truncated: bool,
    pub blast_computed_at: Option<i64>,
    /// The summary could not be computed; `blast_radius` is then empty.
    pub blast_unavailable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlastEntry {
    pub path: String,
    pub basis: BlastBasis,
    pub risk: BlastRisk,
}

/// A hotspots summary (`occurred_at` = `computed_at`). Never authors or ownership.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewSummaryData {
    pub computed_at: i64,
    pub window_days: u32,
    /// False when the local view could not measure history.
    pub history_measured: bool,
    /// ≤ 50.
    pub rows: Vec<HotspotRow>,
    pub rows_truncated: bool,
}

/// One hotspots row. Every number is nullable and a null stays null (unknown is not 0).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HotspotRow {
    pub path: String,
    pub churn_commits: Option<u32>,
    pub dependents: Option<u32>,
    pub cochange_fanout: Option<u32>,
    pub engram_bursts: Option<u32>,
    pub fix_commits: Option<u32>,
    /// The local view's sort key (churn × dependents × co-change fan-out).
    pub rank: Option<f64>,
    /// The composite's value, 0–100.
    pub score: Option<u8>,
}

// ---------------------------------------------------------------------------
// Push response and errors. Lenient on purpose: unknown fields are ignored, not obeyed.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushResponse {
    pub acks: Vec<Ack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    pub kind: EventKind,
    pub id: String,
    pub status: AckStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Names one event of a batch.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EventRef {
    pub kind: EventKind,
    pub id: String,
}

/// A 400 body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// `invalid_batch`.
    pub error: String,
    pub reason: String,
    pub scope: Scope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<EventRef>,
}

// ---------------------------------------------------------------------------
// Device login (RFC 8628 shaped) and the status probe.
// ---------------------------------------------------------------------------

/// `POST /api/v1/device/authorize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceAuthorizeRequest {
    pub device_name: String,
    pub client_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceAuthorizeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    pub interval: u64,
}

/// `POST /api/v1/device/token`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceTokenRequest {
    pub device_code: String,
}

/// The approved answer to a token poll. Returned once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTokenResponse {
    /// `engd_` + 64 lowercase hex.
    pub access_token: String,
    /// The server's device id, as a decimal string.
    pub device_id: String,
    /// e.g. `github:octocat`.
    pub identity: String,
}

/// Any other answer to a token poll: `authorization_pending`, `slow_down`,
/// `access_denied`, `expired_token`, `invalid_grant`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthError {
    pub error: String,
}

/// `GET /api/v1/sync/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStatusResponse {
    pub device_id: String,
    pub device_name: String,
    pub identity: String,
}
