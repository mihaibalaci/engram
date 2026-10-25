//! `POST /api/v1/sync/push`, and what every possible answer means (design §5.6).
//!
//! [`classify`] is a pure function of the status, the `Retry-After` header, the body and
//! the batch that was sent, so the whole table is unit-tested without a server. The client
//! acts on per-event acknowledgements and a retry hint and on nothing else: a response can
//! never make the laptop do anything but keep, delete or dead-letter its own outbox rows.

use std::time::Duration;

use engram_wire::{Batch, ErrorBody, EventRef, PushResponse, Scope, SyncStatusResponse};

use crate::device::sanitize;
use crate::{Client, Reply, Token, TransportError};

/// `Retry-After` is honoured up to this.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(3_600);

/// What the sync thread does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 200 with acks: apply them in one writer transaction.
    Acked(PushResponse),
    /// Network, TLS, timeout, 5xx, 429: keep every row, back off.
    Transient {
        retry_after: Option<Duration>,
        message: String,
    },
    /// 401: the token is unknown, revoked or expired. Stop until `engram login`.
    DeviceRejected,
    /// 403: the device's user is disabled, pending or a viewer. Keep the token, pause,
    /// probe hourly.
    UserRefused,
    /// One event is refused for good (named and in this batch, or the only event). `None`:
    /// the server said "an event" without naming one this batch has, so split and retry.
    EventRejected {
        event: Option<EventRef>,
        reason: String,
    },
    /// The batch (of more than one event) is over the server's size cap: split in halves.
    TooLarge,
    /// The server refused the format, or the URL is wrong. Keep every row; retry every
    /// 15 minutes; `doctor` is degraded.
    Misconfigured { message: String },
}

fn transient(retry_after: Option<u64>, message: impl Into<String>) -> Outcome {
    Outcome::Transient {
        retry_after: retry_after.map(|s| Duration::from_secs(s).min(MAX_RETRY_AFTER)),
        message: message.into(),
    }
}

/// Classify a push answer. `sent` is the batch the answer is for.
#[must_use]
pub fn classify(reply: &Reply, sent: &Batch) -> Outcome {
    crate::guard::check();
    let one_event = sent.events.len() == 1;
    let only = || sent.events.first().map(engram_wire::Event::reference);
    match reply.status {
        200 => match serde_json::from_str::<PushResponse>(&reply.body) {
            Ok(mut r) => {
                // Reasons end up in `sync_outbox.dead_reason` and on a terminal.
                for a in &mut r.acks {
                    a.reason = a.reason.as_deref().map(sanitize);
                    a.id = sanitize(&a.id);
                }
                Outcome::Acked(r)
            }
            Err(_) => Outcome::Misconfigured {
                message:
                    "the server's answer to a push could not be read; upgrade engram or the server"
                        .to_owned(),
            },
        },
        401 => Outcome::DeviceRejected,
        403 => Outcome::UserRefused,
        429 | 500..=599 => transient(
            reply.retry_after,
            format!("the server answered HTTP {}; retrying later", reply.status),
        ),
        400 => {
            let Ok(body) = serde_json::from_str::<ErrorBody>(&reply.body) else {
                return Outcome::Misconfigured {
                    message: "server rejected the batch format (unreadable error); upgrade engram or the server"
                        .to_owned(),
                };
            };
            let reason = sanitize(&body.reason);
            if reason == "body_too_large" || reason == "too_large" {
                // A named event this batch has is that event's fault, whatever the scope.
                if let Some(e) = body.event.filter(|e| contains(sent, e)) {
                    return Outcome::EventRejected {
                        event: Some(e),
                        reason: "too_large".to_owned(),
                    };
                }
                return if one_event {
                    Outcome::EventRejected {
                        event: only(),
                        reason: "too_large".to_owned(),
                    }
                } else {
                    Outcome::TooLarge
                };
            }
            match body.scope {
                Scope::Event => {
                    let named = body.event.filter(|e| contains(sent, e));
                    let event = if named.is_none() && one_event {
                        only()
                    } else {
                        named
                    };
                    Outcome::EventRejected { event, reason }
                }
                Scope::Batch => Outcome::Misconfigured {
                    message: format!(
                        "server rejected the batch format ({reason}); upgrade engram or the server"
                    ),
                },
            }
        }
        status => Outcome::Misconfigured {
            message: format!("server answered HTTP {status}; check the server URL"),
        },
    }
}

fn contains(sent: &Batch, e: &EventRef) -> bool {
    sent.events
        .iter()
        .any(|x| x.kind() == e.kind && x.id == e.id)
}

/// Push one batch.
#[must_use]
pub fn push(client: &Client, token: &Token, batch: &Batch) -> Outcome {
    crate::guard::check();
    let body = match serde_json::to_vec(batch) {
        Ok(b) => b,
        Err(e) => {
            return Outcome::Misconfigured {
                message: format!("could not serialize the batch: {e}"),
            };
        }
    };
    match client.post_json("/api/v1/sync/push", Some(token), &body, None) {
        Ok(reply) => classify(&reply, batch),
        Err(TransportError(message)) => transient(None, message),
    }
}

/// The answer to the hourly `GET /api/v1/sync/status` probe of a refused (403) device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// 200: resume pushing at once.
    Ok(SyncStatusResponse),
    /// 401: switch to the rejected state.
    DeviceRejected,
    /// 403, a transient failure, or anything else: wait another hour.
    Wait(String),
}

#[must_use]
pub fn classify_probe(reply: &Reply) -> Probe {
    crate::guard::check();
    match reply.status {
        200 => match serde_json::from_str::<SyncStatusResponse>(&reply.body) {
            Ok(s) => Probe::Ok(SyncStatusResponse {
                device_id: sanitize(&s.device_id),
                device_name: sanitize(&s.device_name),
                identity: sanitize(&s.identity),
            }),
            Err(_) => Probe::Wait("the status answer could not be read".to_owned()),
        },
        401 => Probe::DeviceRejected,
        status => Probe::Wait(format!("HTTP {status}")),
    }
}

#[must_use]
pub fn probe(client: &Client, token: &Token) -> Probe {
    crate::guard::check();
    match client.get("/api/v1/sync/status", token) {
        Ok(reply) => classify_probe(&reply),
        Err(TransportError(m)) => Probe::Wait(m),
    }
}

/// Best-effort `POST /api/v1/device/revoke-self`, 5 s timeout. Logout proceeds whatever
/// this returns; the error text is for the log.
pub fn revoke_self(client: &Client, token: &Token) -> Result<(), String> {
    crate::guard::check();
    match client.post_json(
        "/api/v1/device/revoke-self",
        Some(token),
        b"{}",
        Some(Duration::from_secs(5)),
    ) {
        Ok(r) if (200..300).contains(&r.status) || r.status == 401 => Ok(()),
        Ok(r) => Err(format!("the server answered HTTP {}", r.status)),
        Err(TransportError(m)) => Err(m),
    }
}
