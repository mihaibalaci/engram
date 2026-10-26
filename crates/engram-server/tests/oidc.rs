//! AC-25: OIDC against the mock IdP (feature `testing`). Success, and each failure of
//! R-AUTH-1.4 and design §13.3, each refused with no session created and one
//! `login_failure` row: bad signature, wrong `aud`, expired, nonce mismatch, state mismatch
//! (and a missing cookie), missing or wrong PKCE verifier, `alg: none`, `HS256` signed with
//! the client secret, and an unknown `kid` (refused while unpublished; accepted after a
//! rotation through one JWKS refetch). Also RFC 9207 `iss`, provider mix-up, single use of
//! a flow, extra audiences without `azp`, and the profile refresh on a second login.

mod common;

use std::sync::Arc;

use common::{Browser, Options, Resp, TestServer};
use engram_server::clock::TestClock;
use engram_server::testing::mock_idp::{MockIdp, MockUser, TokenMode};

const CLIENT: &str = "engram-test";
const SECRET: &str = "oidc-client-secret-7f3a9c";

async fn setup() -> (TestServer, MockIdp) {
    let clock = Arc::new(TestClock::starting_now());
    let idp = MockIdp::start(CLIENT, SECRET, clock.clone()).await;
    let one = |id: &str| {
        format!(
            "[[oidc]]\nid = \"{id}\"\ndisplay_name = \"Mock {id}\"\ndiscovery_url = \"{}\"\nclient_id = \"{CLIENT}\"\nclient_secret = \"{SECRET}\"\n",
            idp.discovery_url()
        )
    };
    let extra = format!(
        "{}{}[provisioning]\nauto_approve_email_domains = [\"example.test\"]\n",
        one("mock"),
        one("other")
    );
    let s = TestServer::start_with(Options {
        extra,
        clock: Some(clock),
        ..Options::default()
    })
    .await;
    (s, idp)
}

/// The first two hops: start → the IdP → the callback URL it sends the browser to.
async fn callback_url(b: &mut Browser, provider: &str) -> String {
    let start = b
        .get(&format!("/auth/oidc/{provider}/start?return_to=/device"))
        .await;
    assert_eq!(start.status, 302, "{}", start.body);
    let at_idp = b.get(&start.location().unwrap()).await;
    assert_eq!(at_idp.status, 302, "{}", at_idp.body);
    at_idp.location().unwrap()
}

/// The callback's answer.
async fn finish(b: &mut Browser, url: &str) -> Resp {
    b.get(url).await
}

async fn login(b: &mut Browser) -> Resp {
    let url = callback_url(b, "mock").await;
    finish(b, &url).await
}

async fn sessions(s: &TestServer) -> i64 {
    s.count("SELECT count(*) FROM sessions").await
}

async fn failures(s: &TestServer) -> Vec<(String, Option<String>)> {
    s.sql()
        .await
        .query(
            "SELECT detail->>'reason', detail->>'check' FROM audit_log WHERE action = 'login_failure' ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
}

/// A refused callback: redirected to the login page with `class`, no session, one more
/// `login_failure` row with that reason (and `check`, for ID-token failures).
async fn assert_refused(s: &TestServer, r: &Resp, class: &str, check: Option<&str>) {
    assert_eq!(r.status, 302, "{}", r.body);
    assert_eq!(r.location().unwrap(), format!("/login?error={class}"));
    assert!(
        r.set_cookies()
            .iter()
            .all(|c| !c.starts_with("engram_session=")),
        "no session cookie on a refusal"
    );
    assert_eq!(sessions(s).await, 0, "{class}: a session was created");
    let f = failures(s).await;
    let last = f
        .last()
        .unwrap_or_else(|| panic!("{class}: no login_failure row"));
    assert_eq!(last.0, class);
    if let Some(c) = check {
        assert_eq!(last.1.as_deref(), Some(c), "{class}");
    }
    assert_eq!(
        s.count("SELECT count(*) FROM audit_log WHERE action = 'login_failure' AND actor_user_id IS NOT NULL").await,
        0,
        "failed logins have no actor"
    );
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_valid_login_creates_one_session_and_the_account() {
    let (s, idp) = setup().await;
    let mut b = s.browser();
    let r = login(&mut b).await;
    assert_eq!(r.status, 302, "{}", r.body);
    assert_eq!(r.location().unwrap(), "/device");
    let cookies = r.set_cookies();
    let session = cookies
        .iter()
        .find(|c| c.starts_with("engram_session="))
        .expect("session cookie");
    assert!(
        session.ends_with("; Path=/; HttpOnly; SameSite=Lax"),
        "{session}"
    );
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with("engram_login=;") && c.contains("Max-Age=0")),
        "{cookies:?}"
    );
    assert_eq!(sessions(&s).await, 1);
    assert_eq!(s.audit_count("login_success").await, 1);
    let row = s
        .sql()
        .await
        .query_one(
            "SELECT provider, issuer, subject, email, email_verified, role, status FROM users",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "oidc:mock");
    assert_eq!(row.get::<_, String>(1), idp.issuer);
    assert_eq!(row.get::<_, String>(2), "user-1");
    assert_eq!(row.get::<_, String>(3), "user-1@example.test");
    assert!(row.get::<_, bool>(4));
    assert_eq!(
        (
            row.get::<_, String>(5).as_str(),
            row.get::<_, String>(6).as_str()
        ),
        ("member", "active")
    );
    // The session works.
    assert_eq!(b.get("/device").await.status, 200);
    let me = b.get("/api/v1/ui/me").await.json();
    assert_eq!(me["user"]["provider"], "oidc:mock");
    assert_eq!(me["status"], "active");
    // No flow row is left.
    assert_eq!(s.count("SELECT count(*) FROM login_flows").await, 0);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn each_bad_id_token_is_refused_with_no_session() {
    let (s, idp) = setup().await;
    for (mode, check) in [
        (TokenMode::BadSignature, "signature"),
        (TokenMode::WrongAudience, "audience"),
        (TokenMode::Expired, "expired"),
        (TokenMode::WrongNonce, "nonce"),
        (TokenMode::AlgNone, "unsigned"),
        (TokenMode::Hs256, "algorithm"),
        (TokenMode::ExtraAudience, "audience"),
        (TokenMode::ForeignAzp, "azp"),
    ] {
        idp.set_mode(mode);
        let mut b = s.browser();
        let r = login(&mut b).await;
        assert_refused(&s, &r, "token_invalid", Some(check)).await;
    }
    assert_eq!(failures(&s).await.len(), 8);
    assert_eq!(
        s.count("SELECT count(*) FROM users").await,
        0,
        "no account for a refused token"
    );
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn state_must_match_the_login_cookie() {
    let (s, _idp) = setup().await;
    // A tampered state.
    let mut b = s.browser();
    let url = callback_url(&mut b, "mock").await;
    let (head, _) = url.split_once("&state=").unwrap();
    let r = finish(&mut b, &format!("{head}&state={}", "0".repeat(64))).await;
    assert_refused(&s, &r, "state_mismatch", None).await;
    // No login cookie at all (login CSRF: someone else's callback URL).
    let mut victim = s.browser();
    let mut attacker = s.browser();
    let url = callback_url(&mut attacker, "mock").await;
    let r = finish(&mut victim, &url).await;
    assert_refused(&s, &r, "state_mismatch", None).await;
    assert_eq!(failures(&s).await.len(), 2);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_missing_or_wrong_pkce_verifier_fails_the_exchange() {
    let (s, idp) = setup().await;
    for verifier in ["wrong-verifier-wrong-verifier-wrong-verifier", ""] {
        let mut b = s.browser();
        let url = callback_url(&mut b, "mock").await;
        s.sql()
            .await
            .execute("UPDATE login_flows SET pkce_verifier = $1", &[&verifier])
            .await
            .unwrap();
        let r = finish(&mut b, &url).await;
        assert_refused(&s, &r, "code_exchange", None).await;
    }
    assert_eq!(
        idp.token_requests(),
        2,
        "the IdP saw and refused both exchanges"
    );
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn an_unknown_kid_is_refetched_once_and_a_rotation_is_picked_up() {
    let (s, idp) = setup().await;
    // Warm the cache.
    let mut b = s.browser();
    assert_eq!(login(&mut b).await.location().unwrap(), "/device");
    let warm = idp.jwks_fetches();

    // Signed with a key the JWKS does not publish: one refetch, then refused.
    idp.set_mode(TokenMode::UnpublishedKey);
    let mut b = s.browser();
    let before = sessions(&s).await;
    let r = login(&mut b).await;
    assert_eq!(r.location().unwrap(), "/login?error=token_invalid");
    assert_eq!(sessions(&s).await, before);
    assert_eq!(idp.jwks_fetches(), warm + 1, "exactly one refetch");
    // Within a minute there is no second refetch.
    let mut b = s.browser();
    let _ = login(&mut b).await;
    assert_eq!(idp.jwks_fetches(), warm + 1);

    // The IdP rotates; a minute later the new kid is fetched once and accepted.
    idp.set_mode(TokenMode::Valid);
    idp.rotate_key();
    s.clock.advance_secs(61);
    let mut b = s.browser();
    let r = login(&mut b).await;
    assert_eq!(r.location().unwrap(), "/device", "{}", r.body);
    assert_eq!(idp.jwks_fetches(), warm + 2);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn rfc_9207_iss_and_provider_mix_up() {
    let (s, idp) = setup().await;
    idp.set_iss_param(Some("https://evil.example"));
    let mut b = s.browser();
    let r = login(&mut b).await;
    assert_refused(&s, &r, "issuer_mismatch", None).await;
    idp.set_iss_param(Some(&idp.issuer.clone()));
    let mut b = s.browser();
    assert_eq!(login(&mut b).await.location().unwrap(), "/device");
    idp.set_iss_param(None);

    // A flow started for provider "other", delivered to "mock"'s callback.
    s.sql()
        .await
        .execute("DELETE FROM sessions", &[])
        .await
        .unwrap();
    let mut b = s.browser();
    let url = callback_url(&mut b, "other").await;
    let wrong = url.replace("/auth/oidc/other/callback", "/auth/oidc/mock/callback");
    let r = finish(&mut b, &wrong).await;
    assert_refused(&s, &r, "flow_expired", None).await;
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_flow_is_single_use_and_expires() {
    let (s, _idp) = setup().await;
    let mut b = s.browser();
    let url = callback_url(&mut b, "mock").await;
    let cookie = b.cookies.get("engram_login").cloned().unwrap();
    assert_eq!(finish(&mut b, &url).await.location().unwrap(), "/device");
    s.sql()
        .await
        .execute("DELETE FROM sessions", &[])
        .await
        .unwrap();
    // Replay with the same cookie: the flow row is gone.
    b.cookies.insert("engram_login".into(), cookie);
    b.cookies.remove("engram_session");
    let r = finish(&mut b, &url).await;
    assert_refused(&s, &r, "flow_expired", None).await;

    // A flow older than 10 minutes.
    let mut b = s.browser();
    let url = callback_url(&mut b, "mock").await;
    s.clock.advance_secs(601);
    let r = finish(&mut b, &url).await;
    assert_refused(&s, &r, "flow_expired", None).await;
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn profile_data_is_refreshed_and_the_key_is_iss_and_sub() {
    let (s, idp) = setup().await;
    let mut b = s.browser();
    let _ = login(&mut b).await;
    let mut u = MockUser::new("user-1");
    u.email = Some("renamed@example.test".into());
    u.name = Some("Renamed".into());
    idp.set_next_user(u);
    let mut b = s.browser();
    let _ = login(&mut b).await;
    let rows = s
        .sql()
        .await
        .query("SELECT email, display_name FROM users", &[])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "same (iss, sub), same account");
    assert_eq!(rows[0].get::<_, String>(0), "renamed@example.test");
    // An unverified email at the auto-approve domain stays pending.
    let mut u = MockUser::new("user-2");
    u.email_verified = false;
    idp.set_next_user(u);
    let mut b = s.browser();
    assert_eq!(login(&mut b).await.location().unwrap(), "/pending");
    let st: String = s
        .sql()
        .await
        .query_one("SELECT status FROM users WHERE subject = 'user-2'", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(st, "pending");
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn the_login_page_lists_providers_and_maps_errors_to_fixed_text() {
    let (s, _idp) = setup().await;
    let mut b = s.browser();
    let page = b
        .get("/login?error=%3Cscript%3Ealert(1)%3C/script%3E&return_to=//evil.example")
        .await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("Sign in with Mock mock"));
    assert!(
        page.body.contains("href=\"/auth/oidc/mock/start\""),
        "unsafe return_to dropped: {}",
        page.body
    );
    assert!(page.body.contains("Sign-in failed. Please try again."));
    assert!(!page.body.contains("<script>alert"));
    // An unknown provider is 404, and an unconfigured GitHub too.
    assert_eq!(b.get("/auth/oidc/nope/start").await.status, 404);
    assert_eq!(b.get("/auth/github/start").await.status, 404);
}

/// Review SEC-1: the provider id in a callback path is request text. An unconfigured one is
/// 404 before the limiter, the state check and any log or audit write, even with a cookie
/// that matches `state`; so is the GitHub callback when `[github]` is not configured.
#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_callback_for_an_unconfigured_provider_is_404_and_writes_nothing() {
    let (s, _idp) = setup().await;
    let id = format!(
        "{}%0Aforged%20log%20line%0A{}",
        "x".repeat(150),
        "y".repeat(150)
    );
    let mut b = s.browser();
    b.cookies.insert("engram_login".to_owned(), "x".to_owned());
    for path in [
        format!("/auth/oidc/{id}/callback?state=x"),
        "/auth/oidc/nope/callback?state=x&code=c".to_owned(),
        "/auth/github/callback?state=x&code=c".to_owned(),
    ] {
        let r = b.get(&path).await;
        assert_eq!(r.status, 404, "{path}: {}", r.body);
    }
    assert_eq!(s.audit_count("login_failure").await, 0);
    // Far more than the 20/min login limit: none of them was counted.
    for _ in 0..25 {
        assert_eq!(b.get("/auth/oidc/nope/callback?state=x").await.status, 404);
    }
    let r = b.get("/auth/oidc/mock/callback?state=x").await;
    assert_eq!(
        r.status, 302,
        "a configured provider still answers: {}",
        r.body
    );
    assert_eq!(s.audit_count("login_failure").await, 1);
}
