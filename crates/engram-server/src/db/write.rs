//! Push ingest (design §7.7 step 5, R-AUTH-6, R-SRV-5).
//!
//! One transaction per batch: a database error anywhere rolls back everything and the client
//! gets a 503, so a batch is stored whole or not at all. The batch has already passed
//! `engram_wire::parse_batch` and the server-side redaction; nothing here trusts a field the
//! token did not establish. In particular there is no user in the payload: every row is
//! written with the device's user, and an existing key owned by someone else is refused
//! (`owned_by_other_user`), so one user can never create or change another user's event.
//!
//! Idempotency is on (`kind`, `id`): a re-push is `duplicate` and changes nothing. Two kinds
//! of row may change after insert, both only for their own user:
//!
//! - an intent, when the incoming `updated_at` (its `version`) is greater: older never
//!   overwrites newer, also between concurrent pushes (the comparison is in the `UPDATE`);
//! - a burst stored with attribution `none` that arrives again attributed (adoption): it
//!   leaves the timeline and appears under its intent.
//!
//! Review LOW-5: a burst whose `intent_id` names an intent this user has not pushed (yet) is
//! a timeline row of its own (`timeline_kind = 'burst'`), so nothing pushed is invisible;
//! inserting that intent later moves the user's bursts of it under the intent.

use std::collections::HashMap;

use deadpool_postgres::{Object, Transaction};
use engram_wire::{Ack, AckStatus, Attribution, Batch, Event, EventData, SnapshotKind};
use serde_json::Value;

/// The pushing device, from the bearer token.
#[derive(Debug, Clone)]
pub struct Pusher {
    pub user_id: i64,
    pub device_id: i64,
    pub ip: String,
}

struct RepoRow {
    id: i64,
    disabled: bool,
    display: String,
}

fn ack(e: &Event, status: AckStatus, reason: Option<&str>) -> Ack {
    Ack {
        kind: e.kind(),
        id: e.id.clone(),
        status,
        reason: reason.map(str::to_owned),
    }
}

/// The related intent of a row, for detail joins (always used with `user_id`).
fn related_intent(d: &EventData) -> Option<&str> {
    match d {
        EventData::Burst(b) => b.intent_id.as_deref(),
        EventData::Snapshot(s) => s.intent_id.as_deref(),
        EventData::Restore(r) => r.intent_id.as_deref(),
        EventData::Intent(_) | EventData::ViewSummary(_) => None,
    }
}

fn data_value(e: &Event) -> Value {
    let mut v = serde_json::to_value(e).unwrap_or(Value::Null);
    v.get_mut("data").map_or(Value::Null, Value::take)
}

async fn intent_exists(
    tx: &Transaction<'_>,
    intent_id: &str,
    user_id: i64,
) -> Result<bool, tokio_postgres::Error> {
    Ok(tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM events WHERE kind = 'intent' AND id = $1 AND user_id = $2)",
            &[&intent_id, &user_id],
        )
        .await?
        .get(0))
}

/// Store one batch for `who`. Returns one ack per event, in batch order.
pub async fn ingest(
    client: &mut Object,
    who: &Pusher,
    batch: &Batch,
    now: i64,
) -> Result<Vec<Ack>, tokio_postgres::Error> {
    let tx = client.transaction().await?;

    // Repositories, in key order so concurrent pushes lock them in one order.
    let mut descriptors: Vec<_> = batch.repos.iter().collect();
    descriptors.sort_by(|a, b| a.repo_key.cmp(&b.repo_key));
    let mut repos: HashMap<&str, RepoRow> = HashMap::with_capacity(descriptors.len());
    for r in descriptors {
        // Only the first push sets display_name; later pushes touch last_push_at only.
        let row = tx
            .query_one(
                "INSERT INTO repos (repo_key, display_name, first_push_at, last_push_at)
                 VALUES ($1, $2, $3, $3)
                 ON CONFLICT (repo_key) DO UPDATE SET last_push_at = EXCLUDED.last_push_at
                 RETURNING id, status",
                &[&r.repo_key, &r.display_name, &now],
            )
            .await?;
        let id: i64 = row.get(0);
        let status: &str = row.get(1);
        tx.execute(
            "INSERT INTO repo_clones (device_id, client_repo_id, repo_id, display_name)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (device_id, client_repo_id)
             DO UPDATE SET repo_id = EXCLUDED.repo_id, display_name = EXCLUDED.display_name",
            &[&who.device_id, &r.repo_id, &id, &r.display_name],
        )
        .await?;
        repos.insert(
            r.repo_id.as_str(),
            RepoRow {
                id,
                disabled: status == "disabled",
                display: r.display_name.clone(),
            },
        );
    }

    let mut acks = Vec::with_capacity(batch.events.len());
    for e in &batch.events {
        // parse_batch guarantees every event's repo is described.
        let Some(repo) = repos.get(e.repo_id.as_str()) else {
            acks.push(ack(e, AckStatus::Rejected, Some("bad_reference")));
            continue;
        };
        if repo.disabled {
            acks.push(ack(e, AckStatus::Rejected, Some("repo_disabled")));
            continue;
        }
        acks.push(store_event(&tx, who, repo, e, now).await?);
    }

    for g in &batch.gaps {
        if let Some(repo) = repos.get(g.repo_id.as_str()) {
            tx.execute(
                "INSERT INTO sync_gaps (device_id, repo_id, count, since, reported_at) VALUES ($1, $2, $3, $4, $5)",
                &[&who.device_id, &repo.id, &i64::from(g.count), &g.since, &now],
            )
            .await?;
        }
    }

    tx.execute(
        "UPDATE devices SET last_used_at = $2, last_ip = $3, client_version = $4 WHERE id = $1",
        &[&who.device_id, &now, &who.ip, &batch.client_version],
    )
    .await?;
    tx.commit().await?;
    Ok(acks)
}

async fn store_event(
    tx: &Transaction<'_>,
    who: &Pusher,
    repo: &RepoRow,
    e: &Event,
    now: i64,
) -> Result<Ack, tokio_postgres::Error> {
    let kind = e.kind().as_str();
    let body = data_value(e);
    let intent_id = related_intent(&e.data);
    let version: i64 = match &e.data {
        EventData::Intent(i) => i.updated_at,
        _ => 0,
    };
    let timeline_kind: Option<&str> = match &e.data {
        EventData::Intent(_) => Some("intent"),
        EventData::Restore(_) => Some("restore"),
        EventData::Snapshot(s) => matches!(
            s.snapshot_kind,
            SnapshotKind::Checkpoint | SnapshotKind::Manual
        )
        .then_some("checkpoint"),
        EventData::Burst(_) => match intent_id {
            None => Some("burst"),
            Some(x) if !intent_exists(tx, x, who.user_id).await? => Some("burst"),
            Some(_) => None,
        },
        EventData::ViewSummary(_) => None,
    };

    let inserted = tx
        .execute(
            "INSERT INTO events (kind, id, user_id, device_id, repo_id, repo_display, intent_id, timeline_kind,
                                 occurred_at, received_at, version, body)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (kind, id) DO NOTHING",
            &[
                &kind,
                &e.id,
                &who.user_id,
                &who.device_id,
                &repo.id,
                &repo.display,
                &intent_id,
                &timeline_kind,
                &e.occurred_at,
                &now,
                &version,
                &body,
            ],
        )
        .await?;
    if inserted == 1 {
        if let EventData::Intent(_) = e.data {
            // LOW-5: this user's bursts of this intent were timeline rows while the intent was
            // unknown; they now belong under it.
            tx.execute(
                "UPDATE events SET timeline_kind = NULL
                  WHERE kind = 'burst' AND intent_id = $1 AND user_id = $2 AND timeline_kind = 'burst'",
                &[&e.id, &who.user_id],
            )
            .await?;
        }
        return Ok(ack(e, AckStatus::Accepted, None));
    }

    let existing = tx
        .query_one(
            "SELECT user_id, version, body->>'attribution' FROM events WHERE kind = $1 AND id = $2",
            &[&kind, &e.id],
        )
        .await?;
    let owner: i64 = existing.get(0);
    if owner != who.user_id {
        tracing::warn!(
            pusher_user_id = who.user_id,
            owner_user_id = owner,
            device_id = who.device_id,
            kind,
            id = %e.id,
            "push refused: the event key belongs to another user"
        );
        return Ok(ack(e, AckStatus::Rejected, Some("owned_by_other_user")));
    }
    match &e.data {
        EventData::Intent(_) => {
            let stored: i64 = existing.get(1);
            // The version precondition is inside the UPDATE as well: a concurrent push of a
            // newer version may commit between the SELECT and here, and the row lock makes
            // this statement re-check its WHERE against that newer row.
            if version > stored {
                let changed = tx.execute(
                    "UPDATE events SET body = $3, version = $4, occurred_at = $5, repo_display = $6
                      WHERE kind = 'intent' AND id = $1 AND user_id = $2 AND version < $4",
                    &[
                        &e.id,
                        &who.user_id,
                        &body,
                        &version,
                        &e.occurred_at,
                        &repo.display,
                    ],
                )
                .await?;
                if changed == 1 {
                    return Ok(ack(e, AckStatus::Accepted, None));
                }
            }
        }
        EventData::Burst(b) => {
            let stored_attr: Option<&str> = existing.get(2);
            if stored_attr == Some(Attribution::Unattributed.as_str())
                && b.attribution != Attribution::Unattributed
            {
                let changed = tx
                    .execute(
                        "UPDATE events SET body = $3, intent_id = $4,
                                timeline_kind = CASE
                                  WHEN $4::text IS NULL THEN 'burst'
                                  WHEN EXISTS (SELECT 1 FROM events i
                                                WHERE i.kind = 'intent' AND i.id = $4 AND i.user_id = $2) THEN NULL
                                  ELSE 'burst' END
                          WHERE kind = 'burst' AND id = $1 AND user_id = $2 AND body->>'attribution' = 'none'",
                        &[&e.id, &who.user_id, &body, &intent_id],
                    )
                    .await?;
                if changed == 1 {
                    return Ok(ack(e, AckStatus::Accepted, None));
                }
            }
        }
        _ => {}
    }
    Ok(ack(e, AckStatus::Duplicate, None))
}
