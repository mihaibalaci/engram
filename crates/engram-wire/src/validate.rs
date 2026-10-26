//! The boundary validator (design §5.6, §6.1, §7.10): one implementation, run by the
//! client before sending and by the server after receiving.
//!
//! Every fault has a scope. Value faults inside one event (`bad_ulid`, `bad_time`,
//! `bad_enum`, `too_long`, `bad_text`, `bad_path`, and `too_large` for the event as a whole)
//! are `scope = "event"` and name the event: the client dead-letters that event and sends
//! the rest. Everything else is `scope = "batch"`: an unsupported version, unparseable JSON
//! or a wrong type (`malformed`), an unknown field at any level (the two ends disagree about
//! the schema, which is a version skew, not one bad event), descriptor and gap faults,
//! references to repositories the batch does not describe, event counts, and the batch
//! byte budget. The client keeps every row on a batch-scope fault and reports it, so a
//! version skew can never bisect an outbox down to dead letters.
//!
//! Structure is checked before values, so a batch-scope fault is reported as such even when
//! some event is also bad.

use std::collections::HashSet;
use std::fmt;

use engram_core::RestoreState;

use crate::limits::{
    BODY_BYTES, CLIENT_VERSION_CHARS, LABEL_CHARS, LIST_ITEMS, Limit, MAX_BATCH_BYTES,
    MAX_EVENT_BYTES, MAX_EVENTS, MAX_GAPS, MAX_REPOS, NAME_CHARS, PATH_BYTES, SUMMARY_ITEMS,
    TITLE_CHARS, event_size,
};
use crate::types::{
    Batch, ErrorBody, Event, EventData, EventKind, EventRef, RepoDescriptor, Scope, WIRE_VERSION,
};

/// Earliest timestamp accepted: 2020-01-01T00:00:00Z, in µs.
pub const MIN_TIME: i64 = 1_577_836_800_000_000;
/// Latest timestamp accepted, relative to the validator's `now`: 24 h ahead.
pub const MAX_FUTURE: i64 = 24 * 3_600 * 1_000_000;

/// Reason codes, as they appear in a 400 body and in a dead letter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    UnsupportedVersion,
    Malformed,
    UnknownField,
    BodyTooLarge,
    BadRepoKey,
    BadReference,
    BadUlid,
    BadTime,
    BadEnum,
    TooLong,
    BadText,
    BadPath,
    TooLarge,
}

impl Reason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedVersion => "unsupported_version",
            Self::Malformed => "malformed",
            Self::UnknownField => "unknown_field",
            Self::BodyTooLarge => "body_too_large",
            Self::BadRepoKey => "bad_repo_key",
            Self::BadReference => "bad_reference",
            Self::BadUlid => "bad_ulid",
            Self::BadTime => "bad_time",
            Self::BadEnum => "bad_enum",
            Self::TooLong => "too_long",
            Self::BadText => "bad_text",
            Self::BadPath => "bad_path",
            Self::TooLarge => "too_large",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validation failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireError {
    pub reason: Reason,
    pub scope: Scope,
    /// The first offending event, for `scope = event`.
    pub event: Option<EventRef>,
    /// What was wrong, for logs. Never echoes a field's value.
    pub detail: String,
}

impl WireError {
    fn batch(reason: Reason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            scope: Scope::Batch,
            event: None,
            detail: detail.into(),
        }
    }

    fn event(reason: Reason, event: EventRef, detail: impl Into<String>) -> Self {
        Self {
            reason,
            scope: Scope::Event,
            event: Some(event),
            detail: detail.into(),
        }
    }

    /// The 400 body the server answers with.
    #[must_use]
    pub fn body(&self) -> ErrorBody {
        ErrorBody {
            error: "invalid_batch".to_owned(),
            reason: self.reason.as_str().to_owned(),
            scope: self.scope,
            event: self.event.clone(),
        }
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({} scope): {}", self.reason, self.scope, self.detail)?;
        if let Some(e) = &self.event {
            write!(f, " [{} {}]", e.kind, e.id)?;
        }
        Ok(())
    }
}

impl std::error::Error for WireError {}

/// How a serde error is classified. `deny_unknown_fields` says "unknown field"; an enum
/// value outside its set says "has no variant" (see `engram_core::enums` and `wire_enum!`);
/// anything else is unparseable or a wrong type.
fn classify(e: &serde_json::Error) -> Reason {
    let msg = e.to_string();
    if msg.contains("unknown field") {
        Reason::UnknownField
    } else if msg.contains("has no variant") {
        Reason::BadEnum
    } else {
        Reason::Malformed
    }
}

#[derive(serde::Deserialize)]
struct VersionOnly {
    wire_version: serde_json::Value,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBatch {
    wire_version: u8,
    client_version: String,
    batch_id: String,
    repos: Vec<RepoDescriptor>,
    events: Vec<RawEnvelope>,
    #[serde(default)]
    gaps: Vec<crate::types::Gap>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEnvelope {
    kind: String,
    id: String,
    repo_id: String,
    occurred_at: i64,
    data: serde_json::Value,
}

/// Parse and validate a push body (the server side). `now` is µs since the epoch.
///
/// Order: the version first (so an unknown future shape reports `unsupported_version`, not
/// `unknown_field`), then the envelope and every event's `data` for unknown fields and
/// types, then the whole-batch rules, and only then each event's values.
pub fn parse_batch(body: &[u8], now: i64) -> Result<Batch, WireError> {
    if body.len() > MAX_BATCH_BYTES {
        return Err(WireError::batch(
            Reason::BodyTooLarge,
            format!("{} bytes, over {MAX_BATCH_BYTES}", body.len()),
        ));
    }
    let version: VersionOnly = serde_json::from_slice(body)
        .map_err(|e| WireError::batch(Reason::Malformed, format!("not a batch: {e}")))?;
    if version.wire_version != WIRE_VERSION {
        return Err(WireError::batch(
            Reason::UnsupportedVersion,
            "this server speaks wire_version 1",
        ));
    }
    let raw: RawBatch = serde_json::from_slice(body).map_err(|e| {
        let reason = match classify(&e) {
            Reason::UnknownField => Reason::UnknownField,
            _ => Reason::Malformed,
        };
        WireError::batch(reason, e.to_string())
    })?;

    // `data` of every event, before any value is looked at. An unknown field anywhere is a
    // schema mismatch for the batch; an enum value outside its set is one event's fault,
    // reported after the whole-batch rules.
    let mut first_value_fault: Option<WireError> = None;
    let mut events = Vec::with_capacity(raw.events.len());
    for env in raw.events {
        let kind: EventKind = env
            .kind
            .parse()
            .map_err(|_| WireError::batch(Reason::Malformed, "unknown event kind"))?;
        match EventData::from_value(kind, env.data) {
            Ok(data) => events.push(Event {
                id: env.id,
                repo_id: env.repo_id,
                occurred_at: env.occurred_at,
                data,
            }),
            Err(e) => match classify(&e) {
                Reason::BadEnum => {
                    first_value_fault.get_or_insert_with(|| {
                        WireError::event(
                            Reason::BadEnum,
                            EventRef { kind, id: env.id },
                            e.to_string(),
                        )
                    });
                }
                reason => return Err(WireError::batch(reason, e.to_string())),
            },
        }
    }
    let batch = Batch {
        wire_version: raw.wire_version,
        client_version: raw.client_version,
        batch_id: raw.batch_id,
        repos: raw.repos,
        events,
        gaps: raw.gaps,
    };
    check_structure(&batch, Some(body.len()), now)?;
    if let Some(e) = first_value_fault {
        return Err(e);
    }
    check_values(&batch, now)?;
    Ok(batch)
}

/// Validate a typed batch (the client side, before sending). Same rules as [`parse_batch`]
/// minus parsing.
pub fn validate_batch(batch: &Batch, now: i64) -> Result<(), WireError> {
    check_structure(batch, None, now)?;
    check_values(batch, now)
}

fn check_structure(b: &Batch, body_len: Option<usize>, now: i64) -> Result<(), WireError> {
    if b.wire_version != WIRE_VERSION {
        return Err(WireError::batch(Reason::UnsupportedVersion, "wire_version"));
    }
    let size = match body_len {
        Some(n) => n,
        None => serde_json::to_vec(b).map_or(usize::MAX, |v| v.len()),
    };
    if size > MAX_BATCH_BYTES {
        return Err(WireError::batch(
            Reason::BodyTooLarge,
            format!("{size} bytes, over {MAX_BATCH_BYTES}"),
        ));
    }
    if !Limit::Chars(CLIENT_VERSION_CHARS).fits(&b.client_version) || has_control(&b.client_version)
    {
        return Err(WireError::batch(Reason::TooLong, "client_version"));
    }
    if !is_ulid(&b.batch_id) {
        return Err(WireError::batch(Reason::BadUlid, "batch_id"));
    }
    if b.events.is_empty() || b.events.len() > MAX_EVENTS {
        return Err(WireError::batch(
            Reason::BadReference,
            format!("{} events; 1 to {MAX_EVENTS} allowed", b.events.len()),
        ));
    }
    if b.repos.len() > MAX_REPOS || b.gaps.len() > MAX_GAPS {
        return Err(WireError::batch(
            Reason::BadReference,
            "too many repos or gaps",
        ));
    }
    let mut described = HashSet::with_capacity(b.repos.len());
    for r in &b.repos {
        if !is_ulid(&r.repo_id) {
            return Err(WireError::batch(Reason::BadUlid, "repos[].repo_id"));
        }
        if !is_repo_key(&r.repo_key) {
            return Err(WireError::batch(Reason::BadRepoKey, "repos[].repo_key"));
        }
        check_text(&r.display_name, Limit::Chars(NAME_CHARS))
            .map_err(|reason| WireError::batch(reason, "repos[].display_name"))?;
        if r.display_name.is_empty() {
            return Err(WireError::batch(Reason::BadText, "repos[].display_name"));
        }
        if !described.insert(r.repo_id.as_str()) {
            return Err(WireError::batch(
                Reason::BadReference,
                "a repository is described twice",
            ));
        }
    }
    for g in &b.gaps {
        if !described.contains(g.repo_id.as_str()) {
            return Err(WireError::batch(
                Reason::BadReference,
                "gaps[].repo_id not in repos",
            ));
        }
        check_time(g.since, now).map_err(|r| WireError::batch(r, "gaps[].since"))?;
    }
    for e in &b.events {
        if !described.contains(e.repo_id.as_str()) {
            return Err(WireError::batch(
                Reason::BadReference,
                "an event's repo_id is not in repos",
            ));
        }
    }
    Ok(())
}

fn check_values(b: &Batch, now: i64) -> Result<(), WireError> {
    for e in &b.events {
        check_event(e, now)
            .map_err(|(reason, what)| WireError::event(reason, e.reference(), what))?;
    }
    Ok(())
}

type Fault = (Reason, &'static str);

fn ulid_field(v: &str, what: &'static str) -> Result<(), Fault> {
    if is_ulid(v) {
        Ok(())
    } else {
        Err((Reason::BadUlid, what))
    }
}

fn opt_ulid(v: Option<&String>, what: &'static str) -> Result<(), Fault> {
    v.map_or(Ok(()), |v| ulid_field(v, what))
}

fn time(t: i64, now: i64, what: &'static str) -> Result<(), Fault> {
    check_time(t, now).map_err(|r| (r, what))
}

fn opt_time(t: Option<i64>, now: i64, what: &'static str) -> Result<(), Fault> {
    t.map_or(Ok(()), |t| time(t, now, what))
}

fn text(v: &str, limit: Limit, what: &'static str) -> Result<(), Fault> {
    check_text(v, limit).map_err(|r| (r, what))
}

fn opt_text(v: Option<&String>, limit: Limit, what: &'static str) -> Result<(), Fault> {
    v.map_or(Ok(()), |v| text(v, limit, what))
}

fn path(v: &str, what: &'static str) -> Result<(), Fault> {
    if is_valid_path(v) {
        Ok(())
    } else {
        Err((Reason::BadPath, what))
    }
}

fn percent(v: u8, what: &'static str) -> Result<(), Fault> {
    if v <= 100 {
        Ok(())
    } else {
        Err((Reason::BadEnum, what))
    }
}

fn list<T>(v: &[T], max: usize, what: &'static str) -> Result<(), Fault> {
    if v.len() <= max {
        Ok(())
    } else {
        Err((Reason::TooLong, what))
    }
}

fn check_event(e: &Event, now: i64) -> Result<(), Fault> {
    ulid_field(&e.id, "id")?;
    ulid_field(&e.repo_id, "repo_id")?;
    time(e.occurred_at, now, "occurred_at")?;
    match &e.data {
        EventData::Intent(d) => {
            opt_text(d.title.as_ref(), Limit::Chars(TITLE_CHARS), "title")?;
            opt_text(d.body.as_ref(), Limit::Bytes(BODY_BYTES), "body")?;
            percent(d.confidence, "confidence")?;
            opt_text(d.agent.as_ref(), Limit::Chars(NAME_CHARS), "agent")?;
            opt_text(d.model.as_ref(), Limit::Chars(NAME_CHARS), "model")?;
            time(d.started_at, now, "started_at")?;
            opt_time(d.ended_at, now, "ended_at")?;
            time(d.updated_at, now, "updated_at")?;
            opt_ulid(d.before_snapshot_id.as_ref(), "before_snapshot_id")?;
        }
        EventData::Burst(d) => {
            opt_ulid(d.intent_id.as_ref(), "intent_id")?;
            opt_ulid(d.snapshot_id.as_ref(), "snapshot_id")?;
            opt_ulid(d.before_snapshot_id.as_ref(), "before_snapshot_id")?;
            percent(d.attribution_confidence, "attribution_confidence")?;
            time(d.opened_at, now, "opened_at")?;
            opt_time(d.closed_at, now, "closed_at")?;
            list(&d.files, LIST_ITEMS, "files")?;
            for f in &d.files {
                path(&f.path, "files[].path")?;
            }
        }
        EventData::Snapshot(d) => {
            time(d.created_at, now, "created_at")?;
            opt_ulid(d.intent_id.as_ref(), "intent_id")?;
            opt_text(d.label.as_ref(), Limit::Chars(LABEL_CHARS), "label")?;
        }
        EventData::Restore(d) => {
            if !matches!(
                d.state,
                RestoreState::Applied | RestoreState::Failed | RestoreState::RolledBack
            ) {
                return Err((Reason::BadEnum, "state"));
            }
            opt_ulid(d.target_snapshot_id.as_ref(), "target_snapshot_id")?;
            opt_ulid(
                d.pre_restore_snapshot_id.as_ref(),
                "pre_restore_snapshot_id",
            )?;
            opt_ulid(d.undoes_restore_id.as_ref(), "undoes_restore_id")?;
            opt_ulid(d.intent_id.as_ref(), "intent_id")?;
            time(d.started_at, now, "started_at")?;
            opt_time(d.finished_at, now, "finished_at")?;
            opt_time(d.blast_computed_at, now, "blast_computed_at")?;
            list(&d.paths, LIST_ITEMS, "paths")?;
            for p in &d.paths {
                path(p, "paths[]")?;
            }
            list(&d.blast_radius, SUMMARY_ITEMS, "blast_radius")?;
            for b in &d.blast_radius {
                path(&b.path, "blast_radius[].path")?;
            }
        }
        EventData::ViewSummary(d) => {
            time(d.computed_at, now, "computed_at")?;
            list(&d.rows, SUMMARY_ITEMS, "rows")?;
            for r in &d.rows {
                path(&r.path, "rows[].path")?;
                if r.rank.is_some_and(|v| !v.is_finite() || v < 0.0) {
                    return Err((Reason::BadEnum, "rows[].rank"));
                }
                if r.score.is_some_and(|v| v > 100) {
                    return Err((Reason::BadEnum, "rows[].score"));
                }
            }
        }
    }
    if event_size(e) > MAX_EVENT_BYTES {
        return Err((Reason::TooLarge, "event"));
    }
    Ok(())
}

/// 26 Crockford base32 characters that `ulid` accepts.
#[must_use]
pub fn is_ulid(v: &str) -> bool {
    v.len() == 26 && ulid::Ulid::from_string(v).is_ok()
}

/// 43 characters of the base64url alphabet (a 32-byte digest, unpadded).
#[must_use]
pub fn is_repo_key(v: &str) -> bool {
    v.len() == 43
        && v.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn check_time(t: i64, now: i64) -> Result<(), Reason> {
    if (MIN_TIME..=now.saturating_add(MAX_FUTURE)).contains(&t) {
        Ok(())
    } else {
        Err(Reason::BadTime)
    }
}

fn has_control(v: &str) -> bool {
    v.chars().any(char::is_control)
}

/// Free text: no NUL (the one character a database and a terminal both mishandle), and
/// within its limit. Other control characters are allowed in prompts, which quote code.
fn check_text(v: &str, limit: Limit) -> Result<(), Reason> {
    if v.contains('\0') {
        Err(Reason::BadText)
    } else if !limit.fits(v) {
        Err(Reason::TooLong)
    } else {
        Ok(())
    }
}

/// Relative, `/`-separated, no leading `/`, no `.` or `..` segment, no empty segment, no
/// control character, at most 4 096 bytes.
#[must_use]
pub fn is_valid_path(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= PATH_BYTES
        && !v.starts_with('/')
        && !v.chars().any(char::is_control)
        && v.split('/')
            .all(|seg| !seg.is_empty() && seg != ".." && seg != ".")
}

#[cfg(test)]
mod tests;
