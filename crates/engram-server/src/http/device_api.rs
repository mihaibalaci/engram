//! Device-login routes (design §7.5, §8.7, §7.9) and the two device-token routes that are not
//! push.
//!
//! - `POST /api/v1/device/authorize` (public, 10/min per IP) and `POST /api/v1/device/token`
//!   (public, the code's own interval) speak RFC 8628.
//! - `GET /api/v1/ui/device/{user_code}` and `POST /api/v1/ui/device/decision` are for a
//!   signed-in active member or admin, share the device-code limiter, and answer the same
//!   404 for a code that does not exist and for one that is not pending, so a lookup reveals
//!   only that a live code exists. Each such miss counts towards the 5-miss lockout.
//! - `GET /api/v1/sync/status` and `POST /api/v1/device/revoke-self` are device routes.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use engram_wire::{
    DeviceAuthorizeRequest, DeviceAuthorizeResponse, DeviceTokenRequest, DeviceTokenResponse,
    OAuthError, SyncStatusResponse,
};
use serde::Deserialize;
use serde_json::json;

use super::guard::{DeviceCtx, SessionCtx};
use super::pages::Meta;
use super::{ApiError, AppState, too_many};
use crate::auth::device::{self, Poll, display_user_code, normalize_user_code};
use crate::auth::session;
use crate::db::audit::{self, action};

/// A device name: 1–64 characters, no control characters, redacted.
fn clean_device_name(raw: &str) -> Option<String> {
    let n = raw.trim();
    if n.is_empty() || n.chars().count() > 64 || n.chars().any(char::is_control) {
        return None;
    }
    Some(engram_core::secrets::redact(n).into_owned())
}

fn clean_client_version(raw: &str) -> Option<String> {
    (raw.chars().count() <= 32 && !raw.chars().any(char::is_control)).then(|| raw.to_owned())
}

fn bad_request(error: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(OAuthError {
            error: error.to_owned(),
        }),
    )
        .into_response()
}

pub async fn authorize(State(st): State<AppState>, meta: Meta, body: Bytes) -> Response {
    let now = st.now();
    let ip = meta.0.ip.clone().unwrap_or_default();
    if let Err(retry) = st.limits.device_authorize.check(&ip, now) {
        return too_many(retry);
    }
    let Ok(req) = serde_json::from_slice::<DeviceAuthorizeRequest>(&body) else {
        return bad_request("invalid_request");
    };
    let (Some(name), Some(version)) = (
        clean_device_name(&req.device_name),
        clean_client_version(&req.client_version),
    ) else {
        return bad_request("invalid_request");
    };
    let c = match st.conn("device authorize").await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let ttl = st.cfg.limits.device_code_ttl_secs;
    match device::authorize(&c, &st.codes, &name, &version, &ip, now, ttl).await {
        Ok(Some(issued)) => {
            let shown = display_user_code(&issued.user_code);
            let uri = st.cfg.public_url.join("/device");
            Json(DeviceAuthorizeResponse {
                device_code: issued.device_code,
                verification_uri_complete: Some(format!("{uri}?code={shown}")),
                verification_uri: uri,
                user_code: shown,
                expires_in: u64::try_from(ttl).unwrap_or(600),
                interval: u64::try_from(device::INTERVAL_SECS).unwrap_or(5),
            })
            .into_response()
        }
        Ok(None) => {
            tracing::error!(
                attempts = device::USER_CODE_ATTEMPTS,
                "no free user code; answering 503"
            );
            ApiError::Unavailable.into_response()
        }
        Err(e) => st.db_fail("device authorize", e).into_response(),
    }
}

pub async fn token(State(st): State<AppState>, meta: Meta, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<DeviceTokenRequest>(&body) else {
        return bad_request("invalid_request");
    };
    let mut c = match st.conn("device token").await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let ip = meta.0.ip.clone().unwrap_or_default();
    match device::poll(&mut c, &req.device_code, st.now(), &ip).await {
        Ok(Poll::Approved {
            token,
            device_id,
            identity,
        }) => {
            tracing::info!(device_id, "device approved and claimed");
            Json(DeviceTokenResponse {
                access_token: token,
                device_id: device_id.to_string(),
                identity,
            })
            .into_response()
        }
        Ok(p) => {
            tracing::debug!(answer = p.error(), "device token poll");
            bad_request(p.error())
        }
        Err(e) => st.db_fail("device token", e).into_response(),
    }
}

/// The device-code limiter for one session, and the lockout on the fifth miss.
fn limit(st: &AppState, s: &SessionCtx, ip: &str) -> Result<(), u64> {
    st.limits
        .device_code
        .check(&session::key(&s.id_hash), ip, st.now())
}

async fn missed(st: &AppState, s: &SessionCtx, meta: &Meta) {
    let now = st.now();
    if !st.limits.device_code.miss(&session::key(&s.id_hash), now) {
        return;
    }
    tracing::warn!(
        user_id = s.user_id,
        ip = meta.0.ip.as_deref().unwrap_or("unknown"),
        "device-code lookups locked for a session after 5 unknown codes"
    );
    if let Ok(c) = st.conn("lockout audit").await {
        let entry = audit::Entry {
            at: now,
            actor: Some(s.user_id),
            action: action::DEVICE_CODE_LOCKOUT,
            target_type: Some("user"),
            target_id: Some(s.user_id.to_string()),
            origin: &meta.0,
            detail: json!({"minutes": crate::ratelimit::LOCKOUT_SECS / 60}),
        };
        if let Err(e) = audit::write(&c, &entry).await {
            st.db_errors.record("lockout audit", &e.into());
        }
    }
}

pub async fn describe(
    State(st): State<AppState>,
    meta: Meta,
    Extension(s): Extension<SessionCtx>,
    Path(code): Path<String>,
) -> Response {
    if let Err(retry) = limit(&st, &s, meta.0.ip.as_deref().unwrap_or("unknown")) {
        return too_many(retry);
    }
    let Some(code) = normalize_user_code(&code) else {
        missed(&st, &s, &meta).await;
        return ApiError::NotFound.into_response();
    };
    let c = match st.conn("device describe").await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    match device::describe(&c, &code, st.now()).await {
        Ok(Some(p)) => Json(p).into_response(),
        Ok(None) => {
            drop(c);
            missed(&st, &s, &meta).await;
            ApiError::NotFound.into_response()
        }
        Err(e) => st.db_fail("device describe", e.into()).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRequest {
    user_code: String,
    decision: String,
}

pub async fn decision(
    State(st): State<AppState>,
    meta: Meta,
    Extension(s): Extension<SessionCtx>,
    body: Bytes,
) -> Response {
    if let Err(retry) = limit(&st, &s, meta.0.ip.as_deref().unwrap_or("unknown")) {
        return too_many(retry);
    }
    let Ok(req) = serde_json::from_slice::<DecisionRequest>(&body) else {
        return ApiError::Invalid("body").into_response();
    };
    let approve = match req.decision.as_str() {
        "approve" => true,
        "deny" => false,
        _ => return ApiError::Invalid("decision").into_response(),
    };
    let Some(code) = normalize_user_code(&req.user_code) else {
        missed(&st, &s, &meta).await;
        return ApiError::NotFound.into_response();
    };
    let now = st.now();
    let r: Result<Option<String>, ApiError> = async {
        let mut c = st.conn("device decision").await?;
        let db = |e: tokio_postgres::Error| st.db_fail("device decision", e.into());
        let tx = c.transaction().await.map_err(db)?;
        let Some(name) = device::decide(&tx, &code, approve, s.user_id, now)
            .await
            .map_err(db)?
        else {
            tx.rollback().await.map_err(db)?;
            return Ok(None);
        };
        audit::write(
            &tx,
            &audit::Entry {
                at: now,
                actor: Some(s.user_id),
                action: if approve {
                    action::DEVICE_APPROVED
                } else {
                    action::DEVICE_DENIED
                },
                // The user code is a short-lived secret (design §8.1): not recorded.
                target_type: Some("device_code"),
                target_id: None,
                origin: &meta.0,
                detail: json!({"device_name": name}),
            },
        )
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(Some(name))
    }
    .await;
    match r {
        Ok(Some(_)) => {
            tracing::info!(user_id = s.user_id, approve, "device code decided");
            Json(json!({"ok": true, "decision": req.decision})).into_response()
        }
        Ok(None) => {
            missed(&st, &s, &meta).await;
            ApiError::NotFound.into_response()
        }
        Err(e) => e.into_response(),
    }
}

pub async fn sync_status(Extension(d): Extension<DeviceCtx>) -> Json<SyncStatusResponse> {
    Json(SyncStatusResponse {
        device_id: d.device_id.to_string(),
        device_name: d.name,
        identity: d.identity,
    })
}

/// The laptop's logout: revoke this device, audited as the device's user.
pub async fn revoke_self(
    State(st): State<AppState>,
    meta: Meta,
    Extension(d): Extension<DeviceCtx>,
) -> Response {
    let now = st.now();
    let r: Result<(), ApiError> = async {
        let mut c = st.conn("revoke self").await?;
        let db = |e: tokio_postgres::Error| st.db_fail("revoke self", e.into());
        let tx = c.transaction().await.map_err(db)?;
        let n = tx
            .execute(
                "UPDATE devices SET revoked_at = $2, revoked_by = $3 WHERE id = $1 AND revoked_at IS NULL",
                &[&d.device_id, &now, &d.user_id],
            )
            .await
            .map_err(db)?;
        if n == 1 {
            audit::write(
                &tx,
                &audit::Entry {
                    at: now,
                    actor: Some(d.user_id),
                    action: action::DEVICE_REVOKED,
                    target_type: Some("device"),
                    target_id: Some(d.device_id.to_string()),
                    origin: &meta.0,
                    detail: json!({"by": "self"}),
                },
            )
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)
    }
    .await;
    match r {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_are_bounded_clean_and_redacted() {
        assert_eq!(
            clean_device_name("  mac-mini  ").as_deref(),
            Some("mac-mini")
        );
        assert_eq!(clean_device_name(""), None);
        assert_eq!(clean_device_name(&"x".repeat(65)), None);
        assert_eq!(clean_device_name("a\u{1b}[2J"), None);
        let token = format!("engd_{}", "a".repeat(64));
        let named = clean_device_name(&format!("box {}", &token[..40])).unwrap();
        assert!(!named.contains(&token[..40]), "{named}");
        assert_eq!(clean_client_version("0.1.0").as_deref(), Some("0.1.0"));
        assert_eq!(clean_client_version(&"1".repeat(33)), None);
    }
}
