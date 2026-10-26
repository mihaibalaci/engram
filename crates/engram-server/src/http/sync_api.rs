//! `POST /api/v1/sync/push` (design §7.7, R-AUTH-6, R-SRV-5, R-SRV-6).
//!
//! The guard has authenticated the device and checked that its user is an active member or
//! admin. Then: the per-device limit (60/min), `engram_wire::parse_batch` (one
//! implementation of the boundary rules, shared with the client, so both classify a fault
//! as batch or event scope identically), server-side redaction of every text field, and one
//! ingest transaction. A refused batch stores nothing; a database error is a 503 with
//! `Retry-After: 5` and stores nothing either.
//!
//! Logged per push: device id, counts and, on a refusal, the reason and scope. Never a
//! payload value.

use std::borrow::Cow;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use engram_core::secrets::redact;
use engram_wire::{Batch, EventData, PushResponse, parse_batch};

use super::guard::DeviceCtx;
use super::pages::Meta;
use super::{AppState, too_many};
use crate::db::write::{Pusher, ingest};

fn r(s: &mut String) {
    if let Cow::Owned(x) = redact(s) {
        *s = x;
    }
}

fn r_opt(s: &mut Option<String>) {
    if let Some(v) = s {
        r(v);
    }
}

/// Redact every free-text field of `b` in place (R-SRV-6). Paths are text too: a secret can
/// be a file name.
pub fn redact_batch(b: &mut Batch) {
    r(&mut b.client_version);
    for repo in &mut b.repos {
        r(&mut repo.display_name);
    }
    for e in &mut b.events {
        match &mut e.data {
            EventData::Intent(i) => {
                r_opt(&mut i.title);
                r_opt(&mut i.body);
                r_opt(&mut i.agent);
                r_opt(&mut i.model);
            }
            EventData::Burst(x) => {
                for f in &mut x.files {
                    r(&mut f.path);
                }
            }
            EventData::Snapshot(s) => r_opt(&mut s.label),
            EventData::Restore(x) => {
                for p in &mut x.paths {
                    r(p);
                }
                for b in &mut x.blast_radius {
                    r(&mut b.path);
                }
            }
            EventData::ViewSummary(v) => {
                for row in &mut v.rows {
                    r(&mut row.path);
                }
            }
        }
    }
}

pub async fn push(
    State(st): State<AppState>,
    meta: Meta,
    Extension(d): Extension<DeviceCtx>,
    body: Bytes,
) -> Response {
    let now = st.now();
    if let Err(retry) = st.limits.push.check(&d.device_id.to_string(), now) {
        return too_many(retry);
    }
    let mut batch = match parse_batch(&body, now) {
        Ok(b) => b,
        Err(e) => {
            tracing::debug!(device_id = d.device_id, reason = %e.reason, scope = %e.scope, "push refused");
            return (StatusCode::BAD_REQUEST, Json(e.body())).into_response();
        }
    };
    redact_batch(&mut batch);
    let who = Pusher {
        user_id: d.user_id,
        device_id: d.device_id,
        ip: meta.0.ip.unwrap_or_default(),
    };
    let mut c = match st.conn("push").await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    match ingest(&mut c, &who, &batch, now).await {
        Ok(acks) => {
            tracing::info!(
                device_id = d.device_id,
                events = acks.len(),
                gaps = batch.gaps.len(),
                "push stored"
            );
            Json(PushResponse {
                acks,
                retry_after_secs: None,
            })
            .into_response()
        }
        Err(e) => st.db_fail("push", e.into()).into_response(),
    }
}
