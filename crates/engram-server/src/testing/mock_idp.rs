//! An in-process OpenID provider for the login tests (design §13.3 AC-25) and the browser
//! checks (`examples/mock_idp.rs`).
//!
//! It serves discovery, a JWKS with one or more ES256 keys, `/authorize` that redirects
//! straight back with a code (no login page: the next identity is set by the test, or by
//! `POST /mock/next-user` for the standalone example), and `/token`, which checks the client
//! credentials, the redirect URI and the PKCE verifier and returns an ID token shaped by the
//! current [`TokenMode`]. Discovery advertises `HS256` next to `ES256` on purpose: the
//! server's allow-list, not the provider's document, must be what refuses HMAC.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::auth::{b64url, random_hex32, sha256};
use crate::clock::Clock;

/// The identity the next login gets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MockUser {
    pub sub: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub email_verified: bool,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub preferred_username: Option<String>,
}

impl MockUser {
    #[must_use]
    pub fn new(sub: &str) -> Self {
        Self {
            sub: sub.to_owned(),
            email: Some(format!("{sub}@example.test")),
            email_verified: true,
            name: Some(format!("User {sub}")),
            preferred_username: None,
        }
    }
}

/// How the next ID token is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenMode {
    Valid,
    /// ES256 with one signature byte flipped.
    BadSignature,
    /// `aud` is another client.
    WrongAudience,
    /// `exp` two minutes ago (beyond the 60 s leeway).
    Expired,
    /// `nonce` is not the one sent.
    WrongNonce,
    /// `alg: none`, no signature.
    AlgNone,
    /// `HS256` signed with the client secret.
    Hs256,
    /// Signed with a key the JWKS does not (yet) publish.
    UnpublishedKey,
    /// Two audiences and no `azp`.
    ExtraAudience,
    /// `aud` is this client alone, but `azp` names another client.
    ForeignAzp,
}

struct Key {
    kid: String,
    pair: EcdsaKeyPair,
}

impl Key {
    fn generate(kid: &str) -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .expect("generate an ES256 key");
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .expect("load the key");
        Self {
            kid: kid.to_owned(),
            pair,
        }
    }

    fn jwk(&self) -> Value {
        let p = self.pair.public_key().as_ref();
        json!({
            "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256", "kid": self.kid,
            "x": b64url(&p[1..33]), "y": b64url(&p[33..65]),
        })
    }

    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.pair
            .sign(&SystemRandom::new(), msg)
            .expect("sign")
            .as_ref()
            .to_vec()
    }
}

struct Grant {
    redirect_uri: String,
    nonce: Option<String>,
    challenge: Option<String>,
    user: MockUser,
}

struct IdpState {
    issuer: String,
    client_id: String,
    client_secret: String,
    published: Vec<Key>,
    unpublished: Option<Key>,
    next_user: MockUser,
    mode: TokenMode,
    iss_param: Option<String>,
    codes: HashMap<String, Grant>,
    jwks_fetches: u32,
    token_requests: u32,
    clock: Arc<dyn Clock>,
}

type Shared = Arc<Mutex<IdpState>>;

/// A running mock provider.
pub struct MockIdp {
    pub addr: SocketAddr,
    pub issuer: String,
    state: Shared,
    _handle: JoinHandle<()>,
}

impl MockIdp {
    /// Start on `127.0.0.1:<random>` with path `/realm` as the issuer path.
    pub async fn start(client_id: &str, client_secret: &str, clock: Arc<dyn Clock>) -> Self {
        Self::start_on(
            "127.0.0.1:0".parse().expect("addr"),
            client_id,
            client_secret,
            clock,
        )
        .await
    }

    pub async fn start_on(
        addr: SocketAddr,
        client_id: &str,
        client_secret: &str,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .expect("bind the mock IdP");
        let local = listener.local_addr().expect("mock IdP address");
        let issuer = format!("http://127.0.0.1:{}/realm", local.port());
        let state: Shared = Arc::new(Mutex::new(IdpState {
            issuer: issuer.clone(),
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            published: vec![Key::generate("k1")],
            unpublished: None,
            next_user: MockUser::new("user-1"),
            mode: TokenMode::Valid,
            iss_param: None,
            codes: HashMap::new(),
            jwks_fetches: 0,
            token_requests: 0,
            clock,
        }));
        let app = Router::new()
            .route("/realm/.well-known/openid-configuration", get(discovery))
            .route("/realm/jwks", get(jwks))
            .route("/realm/authorize", get(authorize))
            .route("/realm/token", post(token))
            .route("/mock/next-user", post(next_user_http))
            .with_state(state.clone());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            addr: local,
            issuer,
            state,
            _handle: handle,
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut IdpState) -> T) -> T {
        f(&mut self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    #[must_use]
    pub fn discovery_url(&self) -> String {
        format!("{}/.well-known/openid-configuration", self.issuer)
    }

    pub fn set_next_user(&self, u: MockUser) {
        self.with(|s| s.next_user = u);
    }

    pub fn set_mode(&self, m: TokenMode) {
        self.with(|s| {
            s.mode = m;
            if m == TokenMode::UnpublishedKey && s.unpublished.is_none() {
                s.unpublished = Some(Key::generate("k-unpublished"));
            }
        });
    }

    /// Put an `iss` parameter on the callback redirect (RFC 9207).
    pub fn set_iss_param(&self, iss: Option<&str>) {
        self.with(|s| s.iss_param = iss.map(str::to_owned));
    }

    /// Rotate: a new key is published and used for signing from now on.
    pub fn rotate_key(&self) {
        self.with(|s| {
            let n = s.published.len() + 1;
            s.published.insert(0, Key::generate(&format!("k{n}")));
        });
    }

    #[must_use]
    pub fn jwks_fetches(&self) -> u32 {
        self.with(|s| s.jwks_fetches)
    }

    #[must_use]
    pub fn token_requests(&self) -> u32 {
        self.with(|s| s.token_requests)
    }
}

async fn discovery(State(s): State<Shared>) -> Json<Value> {
    let iss = s
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .issuer
        .clone();
    Json(json!({
        "issuer": iss,
        "authorization_endpoint": format!("{iss}/authorize"),
        "token_endpoint": format!("{iss}/token"),
        "jwks_uri": format!("{iss}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["ES256", "HS256"],
        "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": ["openid", "email", "profile"],
    }))
}

async fn jwks(State(s): State<Shared>) -> Json<Value> {
    let mut g = s.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.jwks_fetches += 1;
    Json(json!({ "keys": g.published.iter().map(Key::jwk).collect::<Vec<_>>() }))
}

async fn authorize(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let mut g = s.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if q.get("client_id") != Some(&g.client_id)
        || q.get("response_type").map(String::as_str) != Some("code")
    {
        return (StatusCode::BAD_REQUEST, "bad authorize request").into_response();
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
            nonce: q.get("nonce").cloned(),
            challenge,
            user,
        },
    );
    let mut to = format!(
        "{redirect_uri}?code={code}&state={}",
        crate::http::pages::percent_encode(q.get("state").map_or("", String::as_str))
    );
    if let Some(iss) = &g.iss_param {
        to.push_str(&format!("&iss={}", crate::http::pages::percent_encode(iss)));
    }
    (StatusCode::FOUND, [(header::LOCATION, to)]).into_response()
}

fn client_auth(headers: &HeaderMap, form: &HashMap<String, String>) -> Option<(String, String)> {
    if let Some(basic) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
    {
        let raw = String::from_utf8(super::b64_decode(basic)?).ok()?;
        let (id, secret) = raw.split_once(':')?;
        return Some((super::form_decode(id), super::form_decode(secret)));
    }
    Some((
        form.get("client_id")?.clone(),
        form.get("client_secret")?.clone(),
    ))
}

fn oauth_error(e: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response()
}

async fn token(
    State(s): State<Shared>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let mut g = s.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.token_requests += 1;
    match client_auth(&headers, &form) {
        Some((id, secret)) if id == g.client_id && secret == g.client_secret => {}
        _ => return oauth_error("invalid_client"),
    }
    if form.get("grant_type").map(String::as_str) != Some("authorization_code") {
        return oauth_error("unsupported_grant_type");
    }
    let Some(grant) = form.get("code").and_then(|c| g.codes.remove(c)) else {
        return oauth_error("invalid_grant");
    };
    if form.get("redirect_uri") != Some(&grant.redirect_uri) {
        return oauth_error("invalid_grant");
    }
    // PKCE S256: the verifier must be present and hash to the challenge.
    let verifier = form.get("code_verifier").map_or("", String::as_str);
    match &grant.challenge {
        Some(ch) if !verifier.is_empty() && b64url(&sha256(verifier.as_bytes())) == *ch => {}
        _ => return oauth_error("invalid_grant"),
    }
    let id_token = make_id_token(&mut g, &grant);
    Json(json!({
        "access_token": random_hex32(),
        "token_type": "Bearer",
        "expires_in": 300,
        "id_token": id_token,
    }))
    .into_response()
}

fn make_id_token(g: &mut IdpState, grant: &Grant) -> String {
    let now = g.clock.now_micros() / 1_000_000;
    let u = &grant.user;
    let mut claims = json!({
        "iss": g.issuer,
        "sub": u.sub,
        "aud": g.client_id,
        "iat": now,
        "exp": now + 300,
        "nonce": grant.nonce,
        "email": u.email,
        "email_verified": u.email_verified,
        "name": u.name,
    });
    if let Some(p) = &u.preferred_username {
        claims["preferred_username"] = json!(p);
    }
    match g.mode {
        TokenMode::WrongAudience => claims["aud"] = json!("another-client"),
        TokenMode::Expired => {
            claims["iat"] = json!(now - 600);
            claims["exp"] = json!(now - 120);
        }
        TokenMode::WrongNonce => claims["nonce"] = json!("not-the-nonce"),
        TokenMode::ExtraAudience => claims["aud"] = json!([g.client_id, "another-client"]),
        TokenMode::ForeignAzp => claims["azp"] = json!("another-client"),
        _ => {}
    }
    let payload = b64url(claims.to_string().as_bytes());
    let es256 = |key: &Key| {
        let header = b64url(
            json!({"alg": "ES256", "typ": "JWT", "kid": key.kid})
                .to_string()
                .as_bytes(),
        );
        let input = format!("{header}.{payload}");
        let sig = key.sign(input.as_bytes());
        (input, sig)
    };
    match g.mode {
        TokenMode::AlgNone => {
            let header = b64url(br#"{"alg":"none","typ":"JWT"}"#);
            format!("{header}.{payload}.")
        }
        TokenMode::Hs256 => {
            let header = b64url(br#"{"alg":"HS256","typ":"JWT"}"#);
            let input = format!("{header}.{payload}");
            let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, g.client_secret.as_bytes());
            let sig = ring::hmac::sign(&key, input.as_bytes());
            format!("{input}.{}", b64url(sig.as_ref()))
        }
        TokenMode::UnpublishedKey => {
            let key = g
                .unpublished
                .get_or_insert_with(|| Key::generate("k-unpublished"));
            let (input, sig) = es256(key);
            format!("{input}.{}", b64url(&sig))
        }
        TokenMode::BadSignature => {
            let (input, mut sig) = es256(&g.published[0]);
            sig[10] ^= 0x55;
            format!("{input}.{}", b64url(&sig))
        }
        _ => {
            let (input, sig) = es256(&g.published[0]);
            format!("{input}.{}", b64url(&sig))
        }
    }
}

async fn next_user_http(State(s): State<Shared>, Json(u): Json<MockUser>) -> StatusCode {
    s.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .next_user = u;
    StatusCode::NO_CONTENT
}
