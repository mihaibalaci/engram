//! Global middleware (design §7.3, §7.8, §7.10).
//!
//! - [`access_log`]: one `info` line per request with a request id, method, the **matched**
//!   path (the route template, never the raw path or query string, which carry `code`,
//!   `state` and user codes), status and latency. The id is returned as `X-Request-Id`.
//! - [`security_headers`]: CSP, `nosniff`, `Referrer-Policy: no-referrer`,
//!   `X-Frame-Options: DENY` on every response, `Cache-Control: no-store` on API and auth
//!   responses, HSTS in TLS mode.
//! - [`body_limit`]: reads at most 1 MiB (over → 400 `body_too_large`; on the push route in
//!   the wire's error shape, scope `batch`), and refuses a POST with a body that is not
//!   `application/json` (415).

use std::time::Instant;

use axum::Json;
use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use engram_wire::{ErrorBody, Scope};
use serde_json::json;

use super::AppState;

/// The HTTP body cap.
pub const BODY_LIMIT: usize = 1024 * 1024;

pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";
pub const HSTS: &str = "max-age=31536000";
pub const PUSH_PATH: &str = "/api/v1/sync/push";

pub async fn access_log(req: Request, next: Next) -> Response {
    let start = Instant::now();
    let method = req.method().clone();
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "(unmatched)".to_owned(), |m| m.as_str().to_owned());
    let id = ulid::Ulid::new().to_string();
    let mut resp = next.run(req).await;
    if let Ok(v) = HeaderValue::from_str(&id) {
        resp.headers_mut().insert("x-request-id", v);
    }
    tracing::info!(
        target: "engram_server::access",
        request_id = %id,
        method = %method,
        path = %path,
        status = resp.status().as_u16(),
        latency_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        "request"
    );
    resp
}

pub async fn security_headers(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let no_store = path.starts_with("/api/") || path.starts_with("/auth/");
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if no_store {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if st.tls() {
        h.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static(HSTS),
        );
    }
    resp
}

fn is_json(h: &HeaderMap) -> bool {
    h.get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

fn too_large(push: bool) -> Response {
    if push {
        let body = ErrorBody {
            error: "invalid_batch".to_owned(),
            reason: "body_too_large".to_owned(),
            scope: Scope::Batch,
            event: None,
        };
        return (StatusCode::BAD_REQUEST, Json(body)).into_response();
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "body_too_large"})),
    )
        .into_response()
}

pub async fn body_limit(State(_st): State<AppState>, req: Request, next: Next) -> Response {
    let (parts, body) = req.into_parts();
    let push = parts.uri.path() == PUSH_PATH;
    let Ok(bytes) = axum::body::to_bytes(body, BODY_LIMIT).await else {
        return too_large(push);
    };
    if parts.method == Method::POST && !bytes.is_empty() && !is_json(&parts.headers) {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(json!({"error": "unsupported_media_type"})),
        )
            .into_response();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}
