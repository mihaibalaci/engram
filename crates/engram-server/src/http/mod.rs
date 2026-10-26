//! The HTTP surface: shared state, the error type every handler answers with, and the router
//! built from [`routes::ROUTES`].
//!
//! Request pipeline, outer to inner (design §7.3): request id + access log, security headers,
//! body limit (1 MiB, and `Content-Type: application/json` on any POST with a body), then per
//! route the guard built from its `RouteSpec` (Host check on browser routes, then
//! authentication, role and CSRF), then the handler.

pub mod assets;
pub mod console_api;
pub mod device_api;
pub mod guard;
pub mod middleware;
pub mod pages;
pub mod routes;
pub mod sync_api;
pub mod tls;
pub mod ui_api;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use deadpool_postgres::{Object, Pool};
use serde_json::json;

use crate::auth::device::CodeSource;
use crate::auth::github::GithubProvider;
use crate::auth::oidc::OidcProvider;
use crate::clock::{Clock, SystemClock};
use crate::config::Config;
use crate::db::audit::Origin;
use crate::db::{DbError, ErrorLog};
use crate::ratelimit::RateLimits;

/// Everything a handler can reach. Cheap to clone.
#[derive(Clone)]
pub struct AppState(Arc<Inner>);

pub struct Inner {
    pub cfg: Config,
    pub db: Pool,
    clock: Arc<dyn Clock>,
    pub limits: RateLimits,
    pub oidc: Vec<OidcProvider>,
    pub github: Option<GithubProvider>,
    /// Outbound HTTPS to IdPs and GitHub: no redirects followed, 10 s timeout.
    pub http: reqwest::Client,
    pub codes: CodeSource,
    pub db_errors: ErrorLog,
}

impl std::ops::Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    /// The production state, on the wall clock.
    pub fn new(cfg: Config, db: Pool) -> Result<Self, String> {
        Self::build(cfg, db, Arc::new(SystemClock))
    }

    /// A state on an injected clock. Test builds only (design §13.0).
    #[cfg(any(test, feature = "testing"))]
    pub fn with_clock(cfg: Config, db: Pool, clock: Arc<dyn Clock>) -> Result<Self, String> {
        Self::build(cfg, db, clock)
    }

    fn build(cfg: Config, db: Pool, clock: Arc<dyn Clock>) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .user_agent(concat!("engram-server/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("outbound HTTP client: {e}"))?;
        Ok(Self(Arc::new(Inner {
            limits: RateLimits::new(&cfg.limits),
            oidc: cfg.oidc.iter().cloned().map(OidcProvider::new).collect(),
            github: cfg.github.clone().map(GithubProvider::new),
            cfg,
            db,
            clock,
            http,
            codes: CodeSource::default(),
            db_errors: ErrorLog::default(),
        })))
    }

    #[must_use]
    pub fn now(&self) -> i64 {
        self.clock.now_micros()
    }

    /// TLS is served (HSTS on, `Secure` cookies follow `public_url`).
    #[must_use]
    pub fn tls(&self) -> bool {
        self.cfg.tls.is_some()
    }

    #[must_use]
    pub fn https(&self) -> bool {
        self.cfg.public_url.is_https()
    }

    /// A pooled connection, or 503.
    pub async fn conn(&self, what: &str) -> Result<Object, ApiError> {
        self.db
            .get()
            .await
            .map_err(|e| self.db_fail(what, e.into()))
    }

    /// Record a runtime database failure and turn it into a 503.
    pub fn db_fail(&self, what: &str, e: DbError) -> ApiError {
        self.db_errors.record(what, &e);
        ApiError::Unavailable
    }

    #[must_use]
    pub fn oidc_provider(&self, id: &str) -> Option<&OidcProvider> {
        self.oidc.iter().find(|p| p.cfg.id == id)
    }
}

/// Every non-2xx a JSON route answers with. Bodies are fixed words, never request values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// 503 + `Retry-After: 5`: the database is unreachable or failed.
    Unavailable,
    Unauthorized,
    Forbidden,
    NotFound,
    /// 400 `{"error": "invalid", "field": …}`.
    Invalid(&'static str),
    /// 429 + `Retry-After`.
    TooMany(u64),
    /// 409 `{"error": <word>}`: the change conflicts with the current state
    /// (`last_admin`, `name_taken`, …).
    Conflict(&'static str),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::RETRY_AFTER, HeaderValue::from_static("5"))],
                Json(json!({"error": "unavailable"})),
            )
                .into_response(),
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "unauthorized"})),
            )
                .into_response(),
            Self::Forbidden => {
                (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden"}))).into_response()
            }
            Self::NotFound => {
                (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response()
            }
            Self::Invalid(field) => (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid", "field": field})),
            )
                .into_response(),
            Self::TooMany(secs) => too_many(secs),
            Self::Conflict(word) => {
                (StatusCode::CONFLICT, Json(json!({ "error": word }))).into_response()
            }
        }
    }
}

#[must_use]
pub fn too_many(retry_after: u64) -> Response {
    let mut r = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({"error": "rate_limited"})),
    )
        .into_response();
    if let Ok(v) = HeaderValue::from_str(&retry_after.max(1).to_string()) {
        r.headers_mut().insert(header::RETRY_AFTER, v);
    }
    r
}

/// The TCP peer, the only client address trusted (no `X-Forwarded-For`, design §7.9).
#[must_use]
pub fn peer_ip(ext: &axum::http::Extensions) -> String {
    ext.get::<ConnectInfo<SocketAddr>>()
        .map_or_else(|| "unknown".to_owned(), |c| c.0.ip().to_string())
}

#[must_use]
pub fn user_agent(h: &HeaderMap) -> Option<String> {
    h.get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(256).collect())
}

/// Where a request came from, for audit rows.
#[must_use]
pub fn origin_of(ext: &axum::http::Extensions, h: &HeaderMap) -> Origin {
    Origin {
        ip: Some(peer_ip(ext)),
        user_agent: user_agent(h),
    }
}

pub use routes::build_router;
