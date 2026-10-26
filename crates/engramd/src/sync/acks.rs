//! Every write the sync thread makes, each one short writer transaction (design §5.6, R-SYNC-7.8).
//!
//! The thread holds the writer lock only in [`apply_acks`], [`write_status`],
//! [`insert_view_summary`] and [`opt_out`] (and `clear_dead`, from the RPC thread). The source
//! test in `tests/sync_boundary.rs` checks that nothing else under `sync/` calls `with_store`.

use std::sync::Arc;

use engram_core::{Micros, OutboxKind, RepoId, ServerRepoState, SyncErrorClass, TokenState};
use engram_store::{outbox, sync_config};
use engram_wire::{Ack, AckStatus, ViewSummaryData};

use super::build::{Local, Sent, Settled};
use crate::engine::{Engine, RpcResult, internal};

/// What one writer transaction applies after a push (or instead of one).
#[derive(Debug, Default)]
pub(super) struct AckInput<'a> {
    /// The events of the batch the acks answer.
    pub sent: &'a [Sent],
    pub acks: &'a [Ack],
    /// Rows the builder settled without sending.
    pub settled: &'a [Settled],
    /// One event refused for good by a 400 (`EventRejected`).
    pub dead: Option<(&'a Sent, &'a str)>,
    /// Gap counts the batch reported, subtracted on success.
    pub gaps: &'a [(RepoId, u32, Micros)],
    /// Stamp `last_push_at` and clear the error.
    pub pushed: bool,
}

/// What the transaction did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct AckOutcome {
    /// Pending rows deleted or dead-lettered (subtracted from `outbox_len`).
    pub removed: u64,
    /// Repositories an admin disabled on the server (`repo_disabled` acks).
    pub disabled: Vec<RepoId>,
    /// Rows acknowledged as accepted or duplicate.
    pub delivered: u64,
}

/// Apply acknowledgements and local outcomes in one transaction.
///
/// Every change is conditional on the `(seq, touch)` pair read when the batch was built: a row
/// that a newer change was folded into while the push was in flight matches nothing, stays
/// pending, and goes out again built from its source row as it is now.
pub(super) fn apply_acks(engine: &Arc<Engine>, input: &AckInput<'_>) -> RpcResult<AckOutcome> {
    let now = Micros::now();
    let result = engine.with_store(|s| {
        let tx = s.conn().unchecked_transaction().map_err(internal)?;
        let c: &rusqlite::Connection = &tx;
        let mut out = AckOutcome::default();
        let mut summaries: Vec<String> = Vec::new();
        let mut removed = |row: &engram_store::outbox::PendingRow, did: bool| -> u64 {
            if did && row.kind == OutboxKind::ViewSummary {
                summaries.push(row.subject.clone());
            }
            u64::from(did)
        };

        for s in input.settled {
            let did = match s.action {
                Local::Delete => outbox::ack_delete(c, s.row.seq, s.row.touch),
                Local::Dead(reason) => outbox::ack_dead(c, s.row.seq, s.row.touch, reason, now),
            }
            .map_err(internal)?;
            out.removed += removed(&s.row, did);
        }
        if let Some((sent, reason)) = input.dead {
            let did =
                outbox::ack_dead(c, sent.row.seq, sent.row.touch, reason, now).map_err(internal)?;
            out.removed += removed(&sent.row, did);
        }
        let mut disabled = Vec::new();
        let mut delivered = 0;
        for ack in input.acks {
            // An ack for something this batch did not carry is ignored, never acted on.
            let Some(sent) = input
                .sent
                .iter()
                .find(|s| s.event.kind() == ack.kind && s.event.id == ack.id)
            else {
                continue;
            };
            let did = match ack.status {
                AckStatus::Accepted | AckStatus::Duplicate => {
                    delivered += 1;
                    outbox::ack_delete(c, sent.row.seq, sent.row.touch).map_err(internal)?
                }
                AckStatus::Rejected if ack.is_repo_disabled() => {
                    // The row is kept; the repository stops until a probe finds it enabled.
                    if !disabled.contains(&sent.row.repo) {
                        sync_config::set_server_state(
                            c,
                            sent.row.repo,
                            ServerRepoState::Disabled,
                            now,
                        )
                        .map_err(internal)?;
                        disabled.push(sent.row.repo);
                    }
                    false
                }
                AckStatus::Rejected => outbox::ack_dead(
                    c,
                    sent.row.seq,
                    sent.row.touch,
                    ack.reason.as_deref().unwrap_or("rejected"),
                    now,
                )
                .map_err(internal)?,
            };
            out.removed += removed(&sent.row, did);
        }
        if input.pushed {
            for (repo, sent, _) in input.gaps {
                sync_config::subtract_gap(c, *repo, *sent).map_err(internal)?;
            }
            sync_config::record_push_ok(c, now).map_err(internal)?;
        }
        // A summary that was delivered or dead-lettered is never needed again (review LOW-4).
        for id in summaries {
            c.execute("DELETE FROM sync_view_summary WHERE id = ?1", [&id])
                .map_err(internal)?;
        }
        tx.commit().map_err(internal)?;
        out.disabled = disabled;
        out.delivered = delivered;
        Ok(out)
    })?;
    engine.sync_gate.note_acked(result.removed);
    for repo in &result.disabled {
        engine.set_repo_sync_enabled(*repo, false);
    }
    Ok(result)
}

/// A status change the thread records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Status {
    Error(SyncErrorClass, String),
    ClearError,
    /// 401, or the token file is gone.
    TokenRejected(String),
    ServerState(RepoId, ServerRepoState),
    NextViewAt(RepoId, Micros),
}

/// Record a status change, in one transaction that first checks the machine is still a
/// client: a push or probe answered after `engram logout` committed changes nothing
/// (review SYNC-4). A repository's in-memory gate follows its row as it is after the write,
/// so a probe that finds a repository enabled on the server cannot turn on one the user
/// opted out of meanwhile.
pub(super) fn write_status(engine: &Arc<Engine>, status: &Status) -> RpcResult<()> {
    let now = Micros::now();
    let gate = engine.with_store(|s| {
        let tx = s.conn().unchecked_transaction().map_err(internal)?;
        let c: &rusqlite::Connection = &tx;
        if !sync_config::is_client(c).map_err(internal)? {
            return Ok(None);
        }
        let mut gate = None;
        match status {
            Status::Error(class, msg) => sync_config::record_error(c, *class, msg, now),
            Status::ClearError => sync_config::clear_error(c, now),
            Status::TokenRejected(msg) => {
                sync_config::set_token_state(c, TokenState::Rejected, now).and_then(|()| {
                    sync_config::record_error(c, SyncErrorClass::DeviceRejected, msg, now)
                })
            }
            Status::ServerState(repo, state) => sync_config::set_server_state(c, *repo, *state, now)
                .and_then(|()| {
                    gate = Some((*repo, sync_config::is_enabled(c, *repo)?));
                    Ok(())
                }),
            Status::NextViewAt(repo, at) => sync_config::set_next_view_at(c, *repo, *at),
        }
        .map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(gate)
    })?;
    if let Some((repo, enabled)) = gate {
        engine.set_repo_sync_enabled(repo, enabled);
    }
    Ok(())
}

/// Store a new hotspots summary with its outbox row, replacing any older unsent one for the
/// same repository (only the newest matters), and schedule the next.
///
/// The summary is computed outside the writer lock and can take a while, so the transaction
/// checks again that the machine is a client and the repository is opted in and not refused
/// by the server. A summary computed across a logout or `sync disable` is dropped, and
/// `None` is returned (review SYNC-4).
pub(super) fn insert_view_summary(
    engine: &Arc<Engine>,
    repo: RepoId,
    data: &ViewSummaryData,
    next_at: Micros,
) -> RpcResult<Option<String>> {
    let id = engram_core::IntentId::new().to_string();
    let payload = serde_json::to_string(data).map_err(internal)?;
    let now = Micros::now();
    let written = engine.with_store(|s| {
        let tx = s.conn().unchecked_transaction().map_err(internal)?;
        if !(sync_config::is_client(&tx).map_err(internal)?
            && sync_config::is_enabled(&tx, repo).map_err(internal)?)
        {
            return Ok(None);
        }
        let removed = tx
            .execute(
                "DELETE FROM sync_outbox
                  WHERE repo_id = ?1 AND kind = 'view_summary' AND state = 'pending'",
                [repo],
            )
            .map_err(internal)?;
        tx.execute(
            "DELETE FROM sync_view_summary
              WHERE repo_id = ?1
                AND id NOT IN (SELECT subject_id FROM sync_outbox WHERE kind = 'view_summary')",
            [repo],
        )
        .map_err(internal)?;
        tx.execute(
            "INSERT INTO sync_view_summary(id, repo_id, computed_at, payload_json)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![id, repo, data.computed_at, payload],
        )
        .map_err(internal)?;
        let inserted = outbox::enqueue(
            &tx,
            &outbox::Enqueue {
                repo,
                kind: OutboxKind::ViewSummary,
                subject: &id,
                now,
            },
        )
        .map_err(internal)?;
        sync_config::set_next_view_at(&tx, repo, next_at).map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(Some((removed as u64, u64::from(inserted))))
    })?;
    let Some((removed, inserted)) = written else {
        return Ok(None);
    };
    engine.sync_gate.note_acked(removed);
    engine.sync_gate.note_enqueued(inserted);
    Ok(Some(id))
}

/// The committed `engram.toml` forbids sync for this repository: delete its pending rows and
/// the summaries only they referenced, mark it `forbidden` and turn its gate off, in one
/// transaction.
pub(super) fn opt_out(engine: &Arc<Engine>, repo: RepoId) -> RpcResult<u64> {
    let now = Micros::now();
    let removed = engine.with_store(|s| {
        let tx = s.conn().unchecked_transaction().map_err(internal)?;
        let n = outbox::delete_pending_for_repo(&tx, repo).map_err(internal)?;
        // A summary is kept while a dead letter still names it, as `clear_dead` expects
        // (review SYNC-6, LOW-4).
        tx.execute(
            "DELETE FROM sync_view_summary
              WHERE repo_id = ?1
                AND id NOT IN (SELECT subject_id FROM sync_outbox WHERE kind = 'view_summary')",
            [repo],
        )
        .map_err(internal)?;
        sync_config::set_server_state(&tx, repo, ServerRepoState::Forbidden, now)
            .map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(n)
    })?;
    engine.set_repo_sync_enabled(repo, false);
    engine.sync_gate.note_acked(removed);
    Ok(removed)
}

/// Ack helpers that belong with the wire type but read best here.
trait AckExt {
    fn is_repo_disabled(&self) -> bool;
}

impl AckExt for Ack {
    fn is_repo_disabled(&self) -> bool {
        self.reason.as_deref() == Some("repo_disabled")
    }
}

#[cfg(test)]
mod tests;
