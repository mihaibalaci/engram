//! An in-process GitHub for the login tests (design §13.3 AC-26).
//!
//! One base URL serves both `oauth_base` (`/login/oauth/authorize`, `/login/oauth/access_token`)
//! and `api_base` (`/user`, `/user/emails`, `/user/memberships/orgs/{org}`). The token
//! endpoint checks the client credentials, the redirect URI and the PKCE verifier, and
//! answers JSON (the server sends `Accept: application/json`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tokio::task::JoinHandle;

use crate::auth::{b64url, random_hex32, sha256};

#[derive(Debug, Clone)]
pub struct GhUser {
    pub id: u64,
    pub login: String,
    pub name: Option<String>,
    /// (email, primary, verified)
    pub emails: Vec<(String, bool, bool)>,
    /// (org, membership state) — `active` or `pending`; absent orgs answer 404.
    pub orgs: Vec<(String, String)>,
}

impl GhUser {
    #[must_use]
    pub fn new(id: u64, login: &str) -> Self {
        Self {
            id,
            login: login.to_owned(),
            name: Some(format!("{login} name")),
            emails: vec![(format!("{login}@users.example"), true, true)],
            orgs: vec![],
        }
    }
}

struct Grant {
    redirect_uri: String,
    challenge: Option<String>,
    user: GhUser,
}

struct GhState {
    client_id: String,
    client_secret: String,
    next_user: GhUser,
    codes: HashMap<String, Grant>,
    tokens: HashMap<String, GhUser>,
    /// Access tokens issued, so a test can check none of them leaked.
    issued: Vec<String>,
}

type Shared = Arc<Mutex<GhState>>;

pub struct MockGithub {
    pub addr: SocketAddr,
    pub base: String,
    state: Shared,
    _handle: JoinHandle<()>,
}

impl MockGithub {
    pub async fn start(client_id: &str, client_secret: &str) -> Self {
        let state: Shared = Arc::new(Mutex::new(GhState {
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            next_user: GhUser::new(1, "octocat"),
            codes: HashMap::new(),
            tokens: HashMap::new(),
            issued: Vec::new(),
        }));
        let app = Router::new()
            .route("/login/oauth/authorize", get(authorize))
            .route("/login/oauth/access_token", post(access_token))
            .route("/user", get(user))
            .route("/user/emails", get(emails))
            .route("/user/memberships/orgs/{org}", get(membership))
            .with_state(state.clone());
        let (addr, handle) = super::spawn(app, "127.0.0.1:0".parse().expect("addr")).await;
        Self {
            addr,
            base: format!("http://127.0.0.1:{}", addr.port()),
            state,
            _handle: handle,
        }
    }

    pub fn set_next_user(&self, u: GhUser) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next_user = u;
    }

    #[must_use]
    pub fn issued_tokens(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .issued
            .clone()
    }
}

async fn authorize(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let mut g = s.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if q.get("client_id") != Some(&g.client_id) {
        return (StatusCode::BAD_REQUEST, "bad client_id").into_response();
    }
    let Some(redirect_uri) = q.get("redirect_uri").cloned() else {
        return (StatusCode::BAD_REQUEST, "no redirect_uri").into_response();
    };
    let code = random_hex32();
    let challenge = (q.get("code_challenge_method").map(String::as_str) == Some("S256"))
        .then(|| q.get("code_challenge").cloned())
        .flatten();
    let user = g.next_user.clone();
    g.codes.insert(
        code.clone(),
        Grant {
            redirect_uri: redirect_uri.clone(),
            challenge,
            user,
        },
    );
    let to = format!(
        "{redirect_uri}?code={code}&state={}",
        crate::http::pages::percent_encode(q.get("state").map_or("", String::as_str))
    );
    (StatusCode::FOUND, [(header::LOCATION, to)]).into_response()
}

async fn access_token(
    State(s): State<Shared>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let mut g = s.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let err = |e: &str| (StatusCode::OK, Json(json!({"error": e}))).into_response();
    if form.get("client_id") != Some(&g.client_id)
        || form.get("client_secret") != Some(&g.client_secret)
    {
        return err("incorrect_client_credentials");
    }
    let Some(grant) = form.get("code").and_then(|c| g.codes.remove(c)) else {
        return err("bad_verification_code");
    };
    if form.get("redirect_uri") != Some(&grant.redirect_uri) {
        return err("redirect_uri_mismatch");
    }
    let verifier = form.get("code_verifier").map_or("", String::as_str);
    if let Some(ch) = &grant.challenge
        && b64url(&sha256(verifier.as_bytes())) != *ch
    {
        return err("bad_verification_code");
    }
    let token = format!("gho_{}", random_hex32());
    g.tokens.insert(token.clone(), grant.user);
    g.issued.push(token.clone());
    Json(json!({"access_token": token, "token_type": "bearer", "scope": "read:user,user:email"}))
        .into_response()
}

fn caller(s: &Shared, headers: &HeaderMap) -> Option<GhUser> {
    let t = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))?;
    s.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .tokens
        .get(t)
        .cloned()
}

async fn user(State(s): State<Shared>, headers: HeaderMap) -> Response {
    match caller(&s, &headers) {
        Some(u) => Json(json!({"id": u.id, "login": u.login, "name": u.name})).into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn emails(State(s): State<Shared>, headers: HeaderMap) -> Response {
    match caller(&s, &headers) {
        Some(u) => Json(
            u.emails
                .iter()
                .map(|(e, p, v)| json!({"email": e, "primary": p, "verified": v}))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn membership(
    State(s): State<Shared>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Response {
    let Some(u) = caller(&s, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match u.orgs.iter().find(|(o, _)| o.eq_ignore_ascii_case(&org)) {
        Some((o, state)) => {
            Json(json!({"state": state, "role": "member", "organization": {"login": o}}))
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
