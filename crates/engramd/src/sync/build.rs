//! Push-time payload building (design §5.3 steps 4–6), on the sync thread's read-only
//! connection.
//!
//! Every read here is on the scratch reader, so building a payload never takes the writer
//! lock, and nothing here holds an `Engine` or a `Watched`. The only types serialized are
//! `engram_wire`'s, which have no field for file content, a diff, an object id or an absolute
//! path. On top of that structural guarantee, every free-text field passes through
//! `engram_core::secrets::redact` before it is measured or cut, and a path that is not a clean
//! relative path is dropped rather than sent.
//!
//! Local outcomes (a source row that is gone, an event older than the opt-in) are decided
//! here but **written** by `acks::apply_acks`, in the same writer transaction as the server's
//! acknowledgements, with the same `(seq, touch)` condition.

use std::collections::{BTreeSet, HashMap};

use engram_core::secrets::redact;
use engram_core::{Micros, OutboxKind, PromptSetting, RepoId, RestoreOp, RestoreScope};
use engram_store::outbox::PendingRow;
use engram_store::sync_config::SyncRepo;
use engram_store::sync_rows;
use engram_wire::limits::{BODY_BYTES, LABEL_CHARS, NAME_CHARS, TITLE_CHARS};
use engram_wire::validate::is_valid_path;
use engram_wire::{
    AdapterName, Batch, BurstData, Event, EventData, FileEntry, Gap, IntentData, Limit,
    MAX_BATCH_BYTES, MAX_EVENT_BYTES, RepoDescriptor, RestoreData, SnapshotData, ViewSummaryData,
    WIRE_VERSION, event_size, repo_key, truncate_to,
};
use rusqlite::Connection;

use super::toml_gate::SyncToml;

/// What the builder knows about one repository of the batch.
#[derive(Debug, Clone)]
pub(super) struct RepoCtx {
    pub sync: SyncRepo,
    pub root_commit: Option<String>,
    pub toml: SyncToml,
}

impl RepoCtx {
    fn exclude_prompts(&self) -> bool {
        self.sync.prompts == PromptSetting::Exclude || self.toml.force_exclude
    }
}

/// A row settled without sending it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Local {
    /// Older than the opt-in: never sent (no backfill).
    Delete,
    /// Dead-lettered with this reason.
    Dead(&'static str),
}

/// An outbox row and what to do with it locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Settled {
    pub row: PendingRow,
    pub action: Local,
}

/// An outbox row sent as `event`.
#[derive(Debug, Clone)]
pub(super) struct Sent {
    pub row: PendingRow,
    pub event: Event,
}

/// The result of one build.
#[derive(Debug, Default)]
pub(super) struct Built {
    /// In `seq` order, each within `MAX_EVENT_BYTES`, together within `MAX_BATCH_BYTES`.
    pub sent: Vec<Sent>,
    pub settled: Vec<Settled>,
    pub descriptors: HashMap<RepoId, RepoDescriptor>,
    /// `(repo, gap_count sampled now)`: what the batch reports and the ack subtracts.
    pub gaps: Vec<(RepoId, u32, Micros)>,
    /// Rows that did not fit this batch; they keep their state and lead the next one.
    pub deferred: usize,
}

impl Built {
    /// The batch for `sent[range]`, with the descriptors it references and, when `with_gaps`,
    /// the gap markers.
    pub fn batch(&self, events: &[Sent], with_gaps: bool, batch_id: &str) -> Batch {
        let mut repos: BTreeSet<RepoId> = events.iter().map(|s| s.row.repo).collect();
        let gaps: Vec<Gap> = if with_gaps {
            self.gaps
                .iter()
                .map(|(repo, count, since)| {
                    repos.insert(*repo);
                    Gap {
                        repo_id: repo.to_string(),
                        count: *count,
                        since: since.0,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        Batch {
            wire_version: WIRE_VERSION,
            client_version: CLIENT_VERSION.to_owned(),
            batch_id: batch_id.to_owned(),
            repos: repos
                .iter()
                .filter_map(|r| self.descriptors.get(r).cloned())
                .collect(),
            events: events.iter().map(|s| s.event.clone()).collect(),
            gaps,
        }
    }
}

pub(super) const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Redact, then cut to `limit`: the order matters, so a cut can never leave half a secret.
fn text(s: &str, limit: Limit) -> (String, bool) {
    let redacted = redact(s);
    let (cut, truncated) = truncate_to(&redacted, limit);
    (cut.into_owned(), truncated)
}

fn opt_text(s: Option<&str>, limit: Limit) -> Option<String> {
    s.map(|s| text(s, limit).0)
}

/// A path that is still a clean relative path after redaction, or nothing.
fn path(p: &str) -> Option<String> {
    let r = redact(p);
    is_valid_path(&r).then(|| r.into_owned())
}

fn descriptor(repo: RepoId, ctx: &RepoCtx) -> Option<RepoDescriptor> {
    let root = ctx.root_commit.as_deref()?;
    let (mut name, _) = text(&ctx.sync.display_name, Limit::Chars(NAME_CHARS));
    name.retain(|c| c != '\0');
    if name.trim().is_empty() {
        name = "repository".to_owned();
    }
    Some(RepoDescriptor {
        repo_id: repo.to_string(),
        repo_key: repo_key(root),
        display_name: name,
    })
}

/// Build the event for one row, or say why it is settled locally.
fn event_for(
    reader: &Connection,
    row: &PendingRow,
    ctx: &RepoCtx,
    now: Micros,
) -> Result<Event, Local> {
    let gone = Local::Dead("source_gone");
    let invalid = Local::Dead("client_invalid");
    let exclude = ctx.exclude_prompts();
    let read_failed = |e: engram_store::Error| {
        tracing::warn!(kind = %row.kind, error = %e, "sync: could not read an outbox row's source");
        Local::Dead("client_invalid")
    };
    let (occurred_at, data) = match row.kind {
        OutboxKind::Intent => {
            let id = row.subject.parse().map_err(|_| invalid.clone())?;
            let i = sync_rows::intent(reader, id)
                .map_err(read_failed)?
                .ok_or(gone)?;
            let (title, body, body_truncated) = if exclude {
                (None, None, false)
            } else {
                let (title, _) = text(&i.title, Limit::Chars(TITLE_CHARS));
                let (body, cut) = match i.body.as_deref() {
                    Some(b) => {
                        let (b, cut) = text(b, Limit::Bytes(BODY_BYTES));
                        (Some(b), cut)
                    }
                    None => (None, false),
                };
                (Some(title), body, cut)
            };
            (
                i.started_at,
                EventData::Intent(IntentData {
                    title,
                    body,
                    body_truncated,
                    prompt_withheld: exclude,
                    source: i.source,
                    status: i.status,
                    outcome: i.outcome,
                    confidence: i.confidence,
                    adapter: i.adapter.as_deref().map(AdapterName::from_local),
                    agent: opt_text(i.agent.as_deref(), Limit::Chars(NAME_CHARS)),
                    model: opt_text(i.model.as_deref(), Limit::Chars(NAME_CHARS)),
                    started_at: i.started_at.0,
                    ended_at: i.ended_at.map(|t| t.0),
                    updated_at: i.updated_at.0,
                    before_snapshot_id: i.before_snapshot.map(|s| s.to_string()),
                }),
            )
        }
        OutboxKind::Burst => {
            let id = row.subject.parse().map_err(|_| invalid.clone())?;
            let b = sync_rows::burst(reader, id)
                .map_err(read_failed)?
                .ok_or(gone)?;
            let mut files_truncated = b.files_truncated;
            let files: Vec<FileEntry> = b
                .files
                .iter()
                .filter_map(|f| {
                    let p = path(&f.path);
                    files_truncated |= p.is_none();
                    Some(FileEntry {
                        path: p?,
                        change_kind: f.change_kind,
                        origin: f.origin,
                        tracked: f.tracked,
                    })
                })
                .collect();
            (
                b.closed_at.unwrap_or(b.opened_at),
                EventData::Burst(BurstData {
                    intent_id: b.intent.map(|i| i.to_string()),
                    snapshot_id: b.snapshot.map(|s| s.to_string()),
                    before_snapshot_id: b.before_snapshot.map(|s| s.to_string()),
                    attribution: b.attribution,
                    attribution_confidence: b.attribution_confidence,
                    close_reason: b.close_reason,
                    opened_at: b.opened_at.0,
                    closed_at: b.closed_at.map(|t| t.0),
                    file_change_count: b.file_change_count,
                    event_count: b.event_count,
                    files,
                    files_truncated,
                }),
            )
        }
        OutboxKind::Snapshot => {
            let id = row.subject.parse().map_err(|_| invalid.clone())?;
            let s = sync_rows::snapshot(reader, id)
                .map_err(read_failed)?
                .ok_or(gone)?;
            let label_withheld = exclude && s.note.is_some();
            let label = if exclude {
                None
            } else {
                opt_text(s.note.as_deref(), Limit::Chars(LABEL_CHARS))
            };
            (
                s.created_at,
                EventData::Snapshot(SnapshotData {
                    snapshot_kind: s.kind,
                    fidelity: s.fidelity,
                    file_count: s.file_count,
                    omission_count: s.omission_count,
                    capture_ms: s.capture_ms,
                    created_at: s.created_at.0,
                    intent_id: s.intent.map(|i| i.to_string()),
                    label,
                    label_withheld,
                }),
            )
        }
        OutboxKind::Restore => {
            let id = row.subject.parse().map_err(|_| invalid.clone())?;
            let r = sync_rows::restore(reader, id)
                .map_err(read_failed)?
                .ok_or(gone)?;
            let mut paths_truncated = r.paths_truncated;
            let paths: Vec<String> = r
                .paths
                .iter()
                .filter_map(|p| {
                    let p = path(p);
                    paths_truncated |= p.is_none();
                    p
                })
                .collect();
            let (blast_radius, blast_unavailable) =
                match super::blast::blast_summary(reader, r.repo, &r.paths) {
                    Ok(rows) => (
                        rows.into_iter()
                            .filter_map(|mut b| {
                                b.path = path(&b.path)?;
                                Some(b)
                            })
                            .collect(),
                        false,
                    ),
                    Err(e) => {
                        tracing::debug!(error = %e, "sync: blast summary unavailable");
                        (Vec::new(), true)
                    }
                };
            (
                r.started_at,
                EventData::Restore(RestoreData {
                    // Rows from before migration 0006 have no label; such a row predates
                    // any opt-in and is never pushed, but if one is met it is a plain
                    // snapshot restore.
                    op: r.op.unwrap_or(RestoreOp::Restore),
                    scope: r.scope.unwrap_or(RestoreScope::Snapshot),
                    requested_by: r.requested_by,
                    state: r.state,
                    target_snapshot_id: Some(r.target_snapshot.to_string()),
                    pre_restore_snapshot_id: Some(r.pre_restore_snapshot.to_string()),
                    undoes_restore_id: r.undoes.map(|u| u.to_string()),
                    intent_id: r.intent.map(|i| i.to_string()),
                    ops_total: r.ops_total,
                    ops_applied: r.ops_applied,
                    started_at: r.started_at.0,
                    finished_at: r.finished_at.map(|t| t.0),
                    paths,
                    paths_truncated,
                    blast_radius,
                    blast_truncated: false,
                    blast_computed_at: (!blast_unavailable).then_some(now.0),
                    blast_unavailable,
                }),
            )
        }
        OutboxKind::ViewSummary => {
            let v = sync_rows::view_summary(reader, &row.subject)
                .map_err(read_failed)?
                .ok_or(gone)?;
            let mut data: ViewSummaryData =
                serde_json::from_str(&v.payload_json).map_err(|_| invalid.clone())?;
            let before = data.rows.len();
            data.rows.retain_mut(|r| match path(&r.path) {
                Some(p) => {
                    r.path = p;
                    true
                }
                None => false,
            });
            data.rows_truncated |= data.rows.len() != before;
            (v.computed_at, EventData::ViewSummary(data))
        }
    };
    if occurred_at < ctx.sync.enabled_at {
        return Err(Local::Delete);
    }
    let mut event = Event {
        id: row.subject.clone(),
        repo_id: row.repo.to_string(),
        occurred_at: occurred_at.0,
        data,
    };
    fit_event(&mut event)?;
    Ok(event)
}

/// Halve the largest list field until the event fits `MAX_EVENT_BYTES`, setting that list's
/// flag. Terminates: with every list empty the largest possible event is under 128 KiB.
fn fit_event(e: &mut Event) -> Result<(), Local> {
    while event_size(e) > MAX_EVENT_BYTES {
        match &mut e.data {
            EventData::Burst(b) if !b.files.is_empty() => {
                b.files.truncate(b.files.len() / 2);
                b.files_truncated = true;
            }
            EventData::Restore(r) if !r.paths.is_empty() || !r.blast_radius.is_empty() => {
                let paths = serde_json::to_vec(&r.paths).map_or(0, |b| b.len());
                let blast = serde_json::to_vec(&r.blast_radius).map_or(0, |b| b.len());
                if paths >= blast {
                    r.paths.truncate(r.paths.len() / 2);
                    r.paths_truncated = true;
                } else {
                    r.blast_radius.truncate(r.blast_radius.len() / 2);
                    r.blast_truncated = true;
                }
            }
            EventData::ViewSummary(v) if !v.rows.is_empty() => {
                v.rows.truncate(v.rows.len() / 2);
                v.rows_truncated = true;
            }
            _ => return Err(Local::Dead("too_large")),
        }
    }
    Ok(())
}

/// Build one batch from pending rows read in `seq` order. `repos` holds every repository the
/// caller allows this cycle; rows of any other repository are left pending.
pub(super) fn build(
    reader: &Connection,
    rows: &[PendingRow],
    repos: &HashMap<RepoId, RepoCtx>,
    now: Micros,
) -> Built {
    let mut out = Built::default();
    for (repo, ctx) in repos {
        if let Some(d) = descriptor(*repo, ctx) {
            out.descriptors.insert(*repo, d);
        }
    }
    // An upper bound on the serialized batch: the envelope, then each descriptor, gap and
    // event plus a separator. The exact size is checked by `validate_batch` afterwards.
    let envelope = serde_json::to_vec(&Batch {
        wire_version: WIRE_VERSION,
        client_version: CLIENT_VERSION.to_owned(),
        batch_id: "00000000000000000000000000".to_owned(),
        repos: Vec::new(),
        events: Vec::new(),
        gaps: Vec::new(),
    })
    .map_or(256, |v| v.len());
    let mut budget_used = envelope;
    let mut in_batch: BTreeSet<RepoId> = BTreeSet::new();

    for (i, row) in rows.iter().enumerate() {
        let Some(ctx) = repos.get(&row.repo) else {
            continue;
        };
        let Some(desc) = out.descriptors.get(&row.repo) else {
            // No root commit recorded: the repository was never opted in through
            // `sync enable`, which fills it. Nothing can be sent for it.
            out.settled.push(Settled {
                row: row.clone(),
                action: Local::Dead("client_invalid"),
            });
            continue;
        };
        let event = match event_for(reader, row, ctx, now) {
            Ok(e) => e,
            Err(action) => {
                out.settled.push(Settled {
                    row: row.clone(),
                    action,
                });
                continue;
            }
        };
        let mut extra = event_size(&event) + 1;
        let new_repo = !in_batch.contains(&row.repo);
        if new_repo {
            extra += serde_json::to_vec(desc).map_or(0, |v| v.len()) + 1;
            if ctx.sync.gap_count > 0 {
                extra += 96;
            }
        }
        if !out.sent.is_empty() && budget_used + extra > MAX_BATCH_BYTES {
            out.deferred = rows.len() - i;
            break;
        }
        budget_used += extra;
        if new_repo {
            in_batch.insert(row.repo);
            if ctx.sync.gap_count > 0 {
                out.gaps.push((
                    row.repo,
                    ctx.sync.gap_count,
                    ctx.sync.gap_since.unwrap_or(now),
                ));
            }
        }
        out.sent.push(Sent {
            row: row.clone(),
            event,
        });
    }
    out
}

#[cfg(test)]
mod tests;
