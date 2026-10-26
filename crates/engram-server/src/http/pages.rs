//! Browser pages and the login flows (design §8.2–§8.5, §9.2 `/login`, `/pending`, `/device`).
//!
//! Login, for both providers:
//!
//! - **Start** (`/auth/<provider>/start`): rate limit per IP, a fresh 256-bit `state`, PKCE
//!   (and a nonce for OIDC); the flow row stores the state's hash, the provider, the
//!   verifier, the nonce and a sanitized `return_to`, for 10 minutes; the raw state goes into
//!   the `engram_login` cookie (`Path=/auth`), and the browser is sent to the provider.
//! - **Callback**: the cookie and the query `state` must match (constant time); the flow row
//!   is deleted with `… AND provider = $2 … RETURNING` (single use, bound to this provider's
//!   callback path, which defeats mix-up); the provider module exchanges the code and
//!   establishes the identity; one transaction then provisions the account, creates the
//!   session and writes `login_success`.
//! - **Failure**, at any step: no session, one `login_failure` row (provider and reason
//!   class), a `warn` with the class, and a redirect to `/login?error=<class>`, whose text is
//!   fixed per class. Nothing from the request is echoed into the page.
//!
//! The pages are server-rendered with no inline script (the CSP forbids it). `/pending` and
//! `/device` load their scripts from the asset allow-list.

use std::collections::HashMap;
use std::convert::Infallible;

use axum::Json;
use axum::extract::{Extension, FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use serde_json::{Value, json};

use super::guard::SessionCtx;
use super::{ApiError, AppState, origin_of, too_many};
use crate::auth::session::{self, LOGIN_COOKIE, read_cookie};
use crate::auth::{LoginError, UserStatus, ct_eq, random_hex32, safe_return_to, sha256};
use crate::clock::secs;
use crate::db::audit::{self, Origin, action};
use crate::db::provision::{self, Identity};

/// Login flows live this long.
pub const FLOW_TTL_SECS: i64 = 600;

/// The caller's address and user agent, for limits and audit rows.
pub struct Meta(pub Origin);

impl<S: Send + Sync> FromRequestParts<S> for Meta {
    type Rejection = Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Self(origin_of(&parts.extensions, &parts.headers)))
    }
}

impl Meta {
    fn ip(&self) -> &str {
        self.0.ip.as_deref().unwrap_or("unknown")
    }
}

/// 302 to `location` (a same-origin path or a provider URL built by this server).
#[must_use]
pub fn found(location: &str) -> Response {
    let mut r = StatusCode::FOUND.into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        r.headers_mut().insert(header::LOCATION, v);
    }
    r
}

/// Percent-encode everything but unreserved characters and `/`.
#[must_use]
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[must_use]
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

pub async fn healthz() -> Json<Value> {
    Json(json!({"ok": true}))
}

/// The fixed text for each `?error=` class; anything unknown gets the generic line.
#[must_use]
pub fn error_text(class: &str) -> &'static str {
    match class {
        "state_mismatch" | "flow_expired" => {
            "The sign-in link expired or was already used. Please try again."
        }
        "provider_unavailable" => {
            "The sign-in provider could not be reached. Please try again later."
        }
        "org_not_allowed" => {
            "Your GitHub account is not an active member of an allowed organization."
        }
        "user_disabled" => "This account is disabled. Ask an administrator.",
        "rate_limited" => "Too many sign-in attempts. Wait a minute and try again.",
        "signed_out" => "You are signed out.",
        _ => "Sign-in failed. Please try again.",
    }
}

fn page(title: &str, body: &str, script: Option<&str>) -> Html<String> {
    let script = script.map_or_else(String::new, |s| {
        format!("<script src=\"/ui/{s}\" defer></script>")
    });
    Html(format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{} · Engram</title>{script}</head><body><main>{body}</main></body></html>\n",
        html_escape(title)
    ))
}

pub async fn login_page(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Html<String> {
    let rt = safe_return_to(q.get("return_to").map(String::as_str));
    let rt_q = if rt == "/" {
        String::new()
    } else {
        format!("?return_to={}", percent_encode(&rt))
    };
    let mut body = String::from("<h1>Sign in to Engram</h1>");
    if let Some(class) = q.get("error") {
        body.push_str(&format!(
            "<p role=\"alert\">{}</p>",
            html_escape(error_text(class))
        ));
    }
    let mut items = String::new();
    if st.github.is_some() {
        items.push_str(&format!(
            "<li><a href=\"/auth/github/start{rt_q}\">Sign in with GitHub</a></li>"
        ));
    }
    for p in &st.oidc {
        items.push_str(&format!(
            "<li><a href=\"/auth/oidc/{}/start{rt_q}\">Sign in with {}</a></li>",
            html_escape(&p.cfg.id),
            html_escape(&p.cfg.display_name)
        ));
    }
    if items.is_empty() {
        body.push_str("<p>No sign-in provider is configured.</p>");
    } else {
        body.push_str(&format!("<ul>{items}</ul>"));
    }
    page("Sign in", &body, None)
}

pub async fn pending_page() -> Html<String> {
    page(
        "Waiting for approval",
        "<h1>Waiting for approval</h1><p>Your account is waiting for an administrator's approval.</p>\
         <p><button type=\"button\" id=\"signout\">Sign out</button></p>",
        Some("pending.js"),
    )
}

/// Assets, from a compile-time allow-list; anything else is 404.
pub const ASSETS: &[(&str, &str, &str)] = &[
    (
        "pending.js",
        "text/javascript; charset=utf-8",
        include_str!("../../ui/pending.js"),
    ),
    (
        "device.js",
        "text/javascript; charset=utf-8",
        include_str!("../../ui/device.js"),
    ),
];

pub const DEVICE_HTML: &str = include_str!("../../ui/device.html");

pub async fn asset(Path(file): Path<String>) -> Response {
    match ASSETS.iter().find(|(name, _, _)| *name == file) {
        Some((_, ct, body)) => ([(header::CONTENT_TYPE, *ct)], *body).into_response(),
        None => ApiError::NotFound.into_response(),
    }
}

pub async fn device_page() -> Html<&'static str> {
    Html(DEVICE_HTML)
}

pub async fn me(
    State(st): State<AppState>,
    Extension(s): Extension<SessionCtx>,
) -> Result<Json<Value>, ApiError> {
    let c = st.conn("me").await?;
    let row = c
        .query_one(
            "SELECT provider, login, display_name, email FROM users WHERE id = $1",
            &[&s.user_id],
        )
        .await
        .map_err(|e| st.db_fail("me", e.into()))?;
    let teams: Vec<String> = c
        .query(
            "SELECT t.name FROM teams t JOIN team_members m ON m.team_id = t.id WHERE m.user_id = $1 ORDER BY t.name",
            &[&s.user_id],
        )
        .await
        .map_err(|e| st.db_fail("me", e.into()))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    Ok(Json(json!({
        "user": {
            "id": s.user_id,
            "provider": row.get::<_, String>(0),
            "login": row.get::<_, Option<String>>(1),
            "display_name": row.get::<_, Option<String>>(2),
            "email": row.get::<_, Option<String>>(3),
        },
        "role": s.role.as_str(),
        "status": s.status.as_str(),
        "teams": teams,
        "csrf": s.csrf,
    })))
}

// ---------------------------------------------------------------------------
// Login start
// ---------------------------------------------------------------------------

enum Provider<'a> {
    Github,
    Oidc(&'a str),
}

impl Provider<'_> {
    fn key(&self) -> String {
        match self {
            Self::Github => "github".to_owned(),
            Self::Oidc(id) => format!("oidc:{id}"),
        }
    }

    fn callback_path(&self) -> String {
        match self {
            Self::Github => "/auth/github/callback".to_owned(),
            Self::Oidc(id) => format!("/auth/oidc/{id}/callback"),
        }
    }
}

fn github_orgs(st: &AppState) -> Vec<String> {
    let mut orgs: Vec<String> = st
        .github
        .as_ref()
        .map(|g| g.cfg.allowed_orgs.clone())
        .unwrap_or_default();
    for o in &st.cfg.provisioning.auto_approve_github_orgs {
        if !orgs.iter().any(|x| x.eq_ignore_ascii_case(o)) {
            orgs.push(o.clone());
        }
    }
    orgs
}

async fn begin(
    st: &AppState,
    meta: &Meta,
    provider: Provider<'_>,
    q: &HashMap<String, String>,
) -> Response {
    let now = st.now();
    if let Err(retry) = st.limits.login.check(meta.ip(), now) {
        return too_many(retry);
    }
    let redirect_uri = st.cfg.public_url.join(&provider.callback_path());
    let state = random_hex32();
    let started = match &provider {
        Provider::Github => match &st.github {
            None => return ApiError::NotFound.into_response(),
            Some(g) => g
                .start(&redirect_uri, &state, !github_orgs(st).is_empty())
                .map(|s| (s.url, s.pkce_verifier, None)),
        },
        Provider::Oidc(id) => match st.oidc_provider(id) {
            None => return ApiError::NotFound.into_response(),
            Some(p) => p
                .start(&st.http, &redirect_uri, &state, now)
                .await
                .map(|s| (s.url, s.pkce_verifier, Some(s.nonce))),
        },
    };
    let (url, verifier, nonce) = match started {
        Ok(x) => x,
        Err(e) => {
            tracing::warn!(provider = %provider.key(), reason = e.class(), "login could not start");
            return found(&format!("/login?error={}", e.class()));
        }
    };
    let return_to = safe_return_to(q.get("return_to").map(String::as_str));
    let c = match st.conn("login start").await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = c
        .execute(
            "INSERT INTO login_flows (state_hash, provider, nonce, pkce_verifier, return_to, created_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                &sha256(state.as_bytes()),
                &provider.key(),
                &nonce,
                &verifier,
                &return_to,
                &now,
                &(now + secs(FLOW_TTL_SECS)),
            ],
        )
        .await
    {
        return st.db_fail("login start", e.into()).into_response();
    }
    let mut r = found(&url);
    if let Ok(v) = HeaderValue::from_str(&session::login_cookie(st.https(), &state)) {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
    r
}

pub async fn github_start(
    State(st): State<AppState>,
    meta: Meta,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    begin(&st, &meta, Provider::Github, &q).await
}

pub async fn oidc_start(
    State(st): State<AppState>,
    meta: Meta,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    begin(&st, &meta, Provider::Oidc(&id), &q).await
}

// ---------------------------------------------------------------------------
// Login callback
// ---------------------------------------------------------------------------

struct Flow {
    nonce: Option<String>,
    verifier: String,
    return_to: String,
}

enum Failed {
    Login(LoginError),
    Api(ApiError),
}

impl From<LoginError> for Failed {
    fn from(e: LoginError) -> Self {
        Self::Login(e)
    }
}

async fn identity(
    st: &AppState,
    headers: &HeaderMap,
    provider: &Provider<'_>,
    q: &HashMap<String, String>,
    now: i64,
) -> Result<(Identity, String), Failed> {
    let cookie = read_cookie(headers, LOGIN_COOKIE).filter(|c| !c.is_empty());
    let state = q.get("state");
    let (Some(cookie), Some(state)) = (cookie, state) else {
        return Err(LoginError::StateMismatch.into());
    };
    if !ct_eq(cookie.as_bytes(), state.as_bytes()) {
        return Err(LoginError::StateMismatch.into());
    }
    let c = st.conn("login callback").await.map_err(Failed::Api)?;
    let row = c
        .query_opt(
            "DELETE FROM login_flows WHERE state_hash = $1 AND provider = $2 AND expires_at > $3
             RETURNING nonce, pkce_verifier, return_to",
            &[&sha256(state.as_bytes()), &provider.key(), &now],
        )
        .await
        .map_err(|e| Failed::Api(st.db_fail("login callback", e.into())))?;
    drop(c);
    let Some(row) = row else {
        return Err(LoginError::FlowExpired.into());
    };
    let flow = Flow {
        nonce: row.get(0),
        verifier: row.get(1),
        return_to: row.get(2),
    };
    if q.contains_key("error") {
        return Err(LoginError::ProviderError.into());
    }
    let Some(code) = q.get("code").filter(|c| !c.is_empty()) else {
        return Err(LoginError::CodeExchange.into());
    };
    let redirect_uri = st.cfg.public_url.join(&provider.callback_path());
    let ident = match provider {
        Provider::Github => {
            let g = st.github.as_ref().ok_or(Failed::Api(ApiError::NotFound))?;
            g.finish(
                &st.http,
                &redirect_uri,
                code,
                &flow.verifier,
                &github_orgs(st),
            )
            .await?
        }
        Provider::Oidc(id) => {
            let p = st
                .oidc_provider(id)
                .ok_or(Failed::Api(ApiError::NotFound))?;
            let nonce = flow.nonce.as_deref().ok_or(LoginError::FlowExpired)?;
            p.finish(
                &st.http,
                &redirect_uri,
                code,
                &flow.verifier,
                nonce,
                q.get("iss").map(String::as_str),
                now,
            )
            .await?
        }
    };
    Ok((ident, flow.return_to))
}

async fn fail(
    st: &AppState,
    meta: &Meta,
    provider: &Provider<'_>,
    e: LoginError,
    user: Option<i64>,
) -> Response {
    let detail = match e {
        LoginError::TokenInvalid(check) => {
            json!({"provider": provider.key(), "reason": e.class(), "check": check})
        }
        _ => json!({"provider": provider.key(), "reason": e.class()}),
    };
    tracing::warn!(provider = %provider.key(), reason = e.class(), ip = meta.ip(), "login failed");
    if let Ok(c) = st.conn("login failure audit").await {
        let entry = audit::Entry {
            at: st.now(),
            // Failed logins have no actor (design §9.4); a disabled account is the target.
            actor: None,
            action: action::LOGIN_FAILURE,
            target_type: user.map(|_| "user"),
            target_id: user.map(|u| u.to_string()),
            origin: &meta.0,
            detail,
        };
        if let Err(err) = audit::write(&c, &entry).await {
            st.db_errors.record("login failure audit", &err.into());
        }
    }
    let mut r = found(&format!("/login?error={}", e.class()));
    if let Ok(v) = HeaderValue::from_str(&session::clear_login_cookie(st.https())) {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
    r
}

async fn complete(
    st: &AppState,
    meta: &Meta,
    headers: &HeaderMap,
    provider: Provider<'_>,
    q: &HashMap<String, String>,
) -> Response {
    // An unconfigured provider is 404 before anything is counted, logged or audited, so
    // every provider key that reaches a log line or an audit row is a configured id and
    // never text from the request path.
    let configured = match provider {
        Provider::Github => st.github.is_some(),
        Provider::Oidc(id) => st.oidc_provider(id).is_some(),
    };
    if !configured {
        return ApiError::NotFound.into_response();
    }
    let now = st.now();
    if let Err(retry) = st.limits.login.check(meta.ip(), now) {
        return too_many(retry);
    }
    let (ident, return_to) = match identity(st, headers, &provider, q, now).await {
        Ok(x) => x,
        Err(Failed::Login(e)) => return fail(st, meta, &provider, e, None).await,
        Err(Failed::Api(e)) => return e.into_response(),
    };
    match establish(st, meta, &provider, &ident, now).await {
        Ok(Ok((raw, status))) => {
            let to = if status == UserStatus::Pending {
                "/pending".to_owned()
            } else {
                return_to
            };
            let mut r = found(&to);
            for c in [
                session::set_cookie(st.https(), &raw),
                session::clear_login_cookie(st.https()),
            ] {
                if let Ok(v) = HeaderValue::from_str(&c) {
                    r.headers_mut().append(header::SET_COOKIE, v);
                }
            }
            r
        }
        Ok(Err(user_id)) => {
            fail(st, meta, &provider, LoginError::UserDisabled, Some(user_id)).await
        }
        Err(e) => e.into_response(),
    }
}

/// Provision, create the session and write `login_success`, in one transaction.
/// `Ok(Err(user_id))`: the account is disabled and nothing was created.
async fn establish(
    st: &AppState,
    meta: &Meta,
    provider: &Provider<'_>,
    ident: &Identity,
    now: i64,
) -> Result<Result<(String, UserStatus), i64>, ApiError> {
    let mut c = st.conn("login").await?;
    let db = |e: tokio_postgres::Error| st.db_fail("login", e.into());
    let tx = c.transaction().await.map_err(db)?;
    let account = provision::provision(&tx, ident, &st.cfg.provisioning, now, &meta.0)
        .await
        .map_err(db)?;
    if account.status == UserStatus::Disabled {
        // The profile refresh is kept; no session exists.
        tx.commit().await.map_err(db)?;
        return Ok(Err(account.id));
    }
    let raw = session::create(
        &tx,
        account.id,
        now,
        &st.cfg.limits,
        meta.0.ip.as_deref(),
        meta.0.user_agent.as_deref(),
    )
    .await
    .map_err(db)?;
    audit::write(
        &tx,
        &audit::Entry {
            at: now,
            actor: Some(account.id),
            action: action::LOGIN_SUCCESS,
            target_type: Some("user"),
            target_id: Some(account.id.to_string()),
            origin: &meta.0,
            detail: json!({
                "provider": provider.key(),
                "status": account.status.as_str(),
                "role": account.role.as_str(),
                "bootstrap_admin": account.bootstrapped,
                "auto_approved": account.auto_approved,
            }),
        },
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    tracing::info!(provider = %provider.key(), user_id = account.id, status = account.status.as_str(), "login");
    Ok(Ok((raw, account.status)))
}

pub async fn github_callback(
    State(st): State<AppState>,
    meta: Meta,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    complete(&st, &meta, &headers, Provider::Github, &q).await
}

pub async fn oidc_callback(
    State(st): State<AppState>,
    meta: Meta,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    complete(&st, &meta, &headers, Provider::Oidc(&id), &q).await
}

/// `POST /auth/logout`: delete the session, clear the cookie, audit `logout`.
pub async fn logout(
    State(st): State<AppState>,
    meta: Meta,
    Extension(s): Extension<SessionCtx>,
) -> Response {
    let r: Result<(), ApiError> = async {
        let mut c = st.conn("logout").await?;
        let db = |e: tokio_postgres::Error| st.db_fail("logout", e.into());
        let tx = c.transaction().await.map_err(db)?;
        session::delete(&tx, &s.id_hash).await.map_err(db)?;
        audit::write(
            &tx,
            &audit::Entry {
                at: st.now(),
                actor: Some(s.user_id),
                action: action::LOGOUT,
                target_type: Some("user"),
                target_id: Some(s.user_id.to_string()),
                origin: &meta.0,
                detail: json!({}),
            },
        )
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)
    }
    .await;
    if let Err(e) = r {
        return e.into_response();
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    if let Ok(v) = HeaderValue::from_str(&session::clear_cookie(st.https())) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_and_encoding() {
        assert_eq!(
            html_escape("<a href=\"x\">&'"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
        );
        assert_eq!(
            percent_encode("/device?code=BCDF-GHJK"),
            "/device%3Fcode%3DBCDF-GHJK"
        );
    }

    #[test]
    fn every_error_class_has_fixed_text_and_unknown_ones_are_generic() {
        for e in [
            LoginError::StateMismatch,
            LoginError::FlowExpired,
            LoginError::ProviderUnavailable,
            LoginError::OrgNotAllowed,
            LoginError::UserDisabled,
        ] {
            assert_ne!(
                error_text(e.class()),
                error_text("<script>"),
                "{}",
                e.class()
            );
        }
        assert_eq!(
            error_text("<script>alert(1)</script>"),
            "Sign-in failed. Please try again."
        );
    }

    /// No HTML sink in any served script (same rule as the local UI, design §9.2).
    #[test]
    fn assets_use_no_html_sinks() {
        let mut sources: Vec<(&str, &str)> = ASSETS.iter().map(|(n, _, b)| (*n, *b)).collect();
        sources.push(("device.html", DEVICE_HTML));
        for (name, src) in sources {
            for sink in [
                "innerHTML",
                "outerHTML",
                "insertAdjacentHTML",
                "document.write",
                "eval(",
                "new Function",
            ] {
                assert!(!src.contains(sink), "{name} uses {sink}");
            }
        }
        assert!(!DEVICE_HTML.contains("<script>"), "no inline script");
        assert!(!DEVICE_HTML.contains("style="), "no inline style");
    }
}
