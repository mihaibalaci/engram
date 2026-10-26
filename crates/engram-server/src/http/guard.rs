//! The per-route guard, built from a [`RouteSpec`] (design §7.3, §7.5, §8.5–§8.7).
//!
//! In order:
//!
//! 1. **Host** (browser surfaces): must equal the `public_url` authority, against DNS
//!    rebinding (threat model T24). Machine routes skip it, so a laptop on the server host
//!    can use `http://127.0.0.1:8480` while browsers use `http://localhost:8480`.
//! 2. **Authentication.** Session routes read only the session cookie; device routes read
//!    only `Authorization: Bearer engd_…` (a device token never opens the UI, and a cookie
//!    never pushes).
//! 3. **Status and role.** A disabled user's session is deleted and answered 401; a pending
//!    user reaches only `SessionAllowPending` routes. Device routes with a role need an
//!    active member or admin: disabled, pending or viewer is 403 (the laptop keeps its token
//!    and probes hourly), while a revoked or idle-expired token is 401 (log in again).
//! 4. **CSRF** on every spec with `csrf`: the derived token and the `Origin`.
//!
//! A known device that is refused writes one `device_token_rejected` audit row per device
//! per hour (`audit_rejection_seen` decides), so a laptop retrying a dead token cannot fill
//! the audit log.

use axum::Json;
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::routes::{Auth, RouteSpec, Surface};
use super::{ApiError, AppState, origin_of, pages};
use crate::auth::device::{DeviceRow, lookup_token, valid_token_format};
use crate::auth::session::{self, Session};
use crate::auth::{Role, UserStatus, csrf};
use crate::clock::secs;
use crate::db::audit::{self, Origin, action};
use crate::db::provision::{parse_role, parse_status};

/// The signed-in browser user, for handlers behind a session guard.
#[derive(Debug, Clone)]
pub struct SessionCtx {
    pub user_id: i64,
    pub role: Role,
    pub status: UserStatus,
    pub id_hash: Vec<u8>,
    /// The CSRF token for this session (derived, never stored).
    pub csrf: String,
}

/// The authenticated device, for handlers behind a device guard.
#[derive(Debug, Clone)]
pub struct DeviceCtx {
    pub device_id: i64,
    pub user_id: i64,
    pub name: String,
    pub identity: String,
}

fn host_ok(st: &AppState, headers: &HeaderMap) -> bool {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| h.eq_ignore_ascii_case(st.cfg.public_url.authority()))
}

fn json_status(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

pub async fn guard(
    State((st, spec)): State<(AppState, &'static RouteSpec)>,
    req: Request,
    next: Next,
) -> Response {
    if spec.surface != Surface::Machine && !host_ok(&st, req.headers()) {
        return json_status(StatusCode::BAD_REQUEST, "bad_host");
    }
    if spec.auth == Auth::Public {
        return next.run(req).await;
    }
    // The body is not `Sync`; only the parts are borrowed across the lookups.
    let (mut parts, body) = req.into_parts();
    match spec.auth {
        Auth::Device => match device(&st, spec, &parts).await {
            Ok(ctx) => {
                parts.extensions.insert(ctx);
            }
            Err(r) => return r,
        },
        _ => match session(&st, spec, &parts).await {
            Ok(ctx) => {
                parts.extensions.insert(ctx);
            }
            Err(r) => return r,
        },
    }
    next.run(Request::from_parts(parts, body)).await
}

fn to_login(parts: &Parts) -> Response {
    let pq = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    pages::found(&format!("/login?return_to={}", pages::percent_encode(pq)))
}

// The error is the response a refused request gets, built once per refusal.
#[allow(clippy::result_large_err)]
async fn session(st: &AppState, spec: &RouteSpec, req: &Parts) -> Result<SessionCtx, Response> {
    let page = spec.surface == Surface::Page;
    let unauthenticated = || {
        if page {
            to_login(req)
        } else {
            ApiError::Unauthorized.into_response()
        }
    };
    let Some(raw) = session::raw_id(&req.headers, st.https()) else {
        return Err(unauthenticated());
    };
    let conn = st
        .conn("session lookup")
        .await
        .map_err(IntoResponse::into_response)?;
    let now = st.now();
    let found: Option<Session> = session::lookup(&conn, raw, now, &st.cfg.limits)
        .await
        .map_err(|e| st.db_fail("session lookup", e.into()).into_response())?;
    let Some(s) = found else {
        return Err(unauthenticated());
    };
    match s.status {
        UserStatus::Disabled => {
            if let Err(e) = session::delete(&conn, &s.id_hash).await {
                return Err(st.db_fail("session delete", e.into()).into_response());
            }
            return Err(unauthenticated());
        }
        UserStatus::Pending if spec.auth != Auth::SessionAllowPending => {
            return Err(if page {
                pages::found("/pending")
            } else {
                ApiError::Forbidden.into_response()
            });
        }
        _ => {}
    }
    if let Some(min) = spec.min_role
        && !s.role.at_least(min)
    {
        tracing::debug!(user_id = s.user_id, role = %s.role, path = spec.path, "role too low");
        return Err(ApiError::Forbidden.into_response());
    }
    if spec.csrf
        && let Err(e) = csrf::check(&req.headers, raw, st.cfg.public_url.origin())
    {
        tracing::warn!(
            user_id = s.user_id,
            path = spec.path,
            check = e.as_str(),
            "CSRF check failed"
        );
        return Err(json_status(StatusCode::FORBIDDEN, e.as_str()));
    }
    Ok(SessionCtx {
        user_id: s.user_id,
        role: s.role,
        status: s.status,
        id_hash: s.id_hash,
        csrf: csrf::token(raw),
    })
}

/// `Authorization: Bearer <token>`.
#[must_use]
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
}

#[allow(clippy::result_large_err)]
async fn device(st: &AppState, spec: &RouteSpec, req: &Parts) -> Result<DeviceCtx, Response> {
    let Some(token) = bearer(&req.headers).filter(|t| valid_token_format(t)) else {
        return Err(ApiError::Unauthorized.into_response());
    };
    let conn = st
        .conn("device lookup")
        .await
        .map_err(IntoResponse::into_response)?;
    let row: Option<DeviceRow> = lookup_token(&conn, token)
        .await
        .map_err(|e| st.db_fail("device lookup", e.into()).into_response())?;
    let Some(d) = row else {
        return Err(ApiError::Unauthorized.into_response());
    };
    let now = st.now();
    let origin = origin_of(&req.extensions, &req.headers);
    let idle_limit = secs(st.cfg.limits.device_token_idle_days.saturating_mul(86_400));
    if d.revoked || now - d.last_active > idle_limit {
        let reason = if d.revoked { "revoked" } else { "idle_expired" };
        reject(st, &d, 401, reason, now, &origin).await;
        return Err(ApiError::Unauthorized.into_response());
    }
    if let Some(min) = spec.min_role {
        let status = parse_status(&d.status);
        let role = parse_role(&d.role);
        let refused = match status {
            UserStatus::Disabled => Some("user_disabled"),
            UserStatus::Pending => Some("user_pending"),
            UserStatus::Active if !role.at_least(min) => Some("role_too_low"),
            UserStatus::Active => None,
        };
        if let Some(reason) = refused {
            reject(st, &d, 403, reason, now, &origin).await;
            return Err(ApiError::Forbidden.into_response());
        }
    }
    Ok(DeviceCtx {
        device_id: d.device_id,
        user_id: d.user_id,
        name: d.name,
        identity: d.identity,
    })
}

/// One `device_token_rejected` row per device per hour. A failure to audit is logged; the
/// request is refused either way.
async fn reject(
    st: &AppState,
    d: &DeviceRow,
    status: u16,
    reason: &str,
    now: i64,
    origin: &Origin,
) {
    tracing::info!(
        device_id = d.device_id,
        user_id = d.user_id,
        status,
        reason,
        "device token refused"
    );
    let hour = now / secs(3_600);
    let result: Result<(), tokio_postgres::Error> = async {
        let mut conn = match st.db.get().await {
            Ok(c) => c,
            Err(e) => {
                st.db_errors.record("rejection audit", &e.into());
                return Ok(());
            }
        };
        let tx = conn.transaction().await?;
        let fresh = tx
            .execute(
                "INSERT INTO audit_rejection_seen (device_id, hour) VALUES ($1, $2) ON CONFLICT DO NOTHING",
                &[&d.device_id, &hour],
            )
            .await?;
        if fresh == 1 {
            audit::write(
                &tx,
                &audit::Entry {
                    at: now,
                    actor: Some(d.user_id),
                    action: action::DEVICE_TOKEN_REJECTED,
                    target_type: Some("device"),
                    target_id: Some(d.device_id.to_string()),
                    origin,
                    detail: json!({ "status": status, "reason": reason }),
                },
            )
            .await?;
        }
        tx.commit().await
    }
    .await;
    if let Err(e) = result {
        st.db_errors.record("rejection audit", &e.into());
    }
}
