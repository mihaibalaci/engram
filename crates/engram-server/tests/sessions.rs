//! AC-32: cookie flags per mode, rotation at login, idle and absolute expiry (injected
//! clock), logout invalidates server-side; CSRF: a state-changing request without the token,
//! with a wrong one, without `Origin` or with a foreign `Origin` is refused. Plus: a
//! disabled user's session is deleted at the next request, a pending user reaches only the
//! pending-allowed routes, and a device token never opens a session route.

mod common;

use std::sync::Arc;

use common::{Options, TestServer};
use engram_server::auth::{Role, UserStatus, sha256};
use engram_server::clock::TestClock;
use engram_server::testing::mock_idp::MockIdp;

const CLIENT: &str = "engram-test";
const SECRET: &str = "sessions-secret";

async fn with_idp(https: bool) -> (TestServer, MockIdp) {
    let clock = Arc::new(TestClock::starting_now());
    let idp = MockIdp::start(CLIENT, SECRET, clock.clone()).await;
    let extra = format!(
        "[[oidc]]\nid = \"mock\"\ndiscovery_url = \"{}\"\nclient_id = \"{CLIENT}\"\nclient_secret = \"{SECRET}\"\n\
         [provisioning]\nauto_approve_email_domains = [\"example.test\"]\n",
        idp.discovery_url()
    );
    let s = TestServer::start_with(Options {
        extra,
        https_public_url: https,
        clock: Some(clock),
        ..Options::default()
    })
    .await;
    (s, idp)
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn login_rotates_the_session_and_the_cookie_has_the_http_flags() {
    let (s, _idp) = with_idp(false).await;
    let mut b = s.browser();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let start = b.get("/auth/oidc/mock/start").await;
        let login_cookie = start
            .set_cookies()
            .into_iter()
            .find(|c| c.starts_with("engram_login="))
            .unwrap();
        assert!(
            login_cookie.ends_with("; Path=/auth; HttpOnly; SameSite=Lax; Max-Age=600"),
            "{login_cookie}"
        );
        let hops = b.follow(start).await;
        assert!(
            hops.iter().any(|h| h.location().as_deref() == Some("/")),
            "{:?}",
            hops.iter().map(|h| h.status).collect::<Vec<_>>()
        );
        ids.push(b.session_cookie().unwrap());
    }
    assert_ne!(ids[0], ids[1], "each login issues a fresh id");
    assert_eq!(ids[0].len(), 64);
    // Only hashes are stored.
    let c = s.sql().await;
    let stored: Vec<Vec<u8>> = c
        .query("SELECT id_hash FROM sessions", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(stored.len(), 2);
    for id in &ids {
        assert!(stored.contains(&sha256(id.as_bytes())));
    }
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn https_mode_uses_the_host_prefix_and_secure() {
    let (s, _idp) = with_idp(true).await;
    // The server itself speaks plain HTTP here (no [tls]); public_url says https, which is what
    // decides the cookie flavour (a TLS-terminating setup in front, or the tunnel).
    let mut b = s.browser();
    let start = b.get("/auth/oidc/mock/start").await;
    let lc = start
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("engram_login="))
        .unwrap();
    assert!(lc.ends_with("; Secure"), "{lc}");
    let at_idp = b.get(&start.location().unwrap()).await;
    let cb = at_idp
        .location()
        .unwrap()
        .replace("https://localhost", "http://localhost");
    let r = b.get(&cb).await;
    let sc = r
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("__Host-engram_session="))
        .expect("__Host- cookie");
    assert!(
        sc.ends_with("; Path=/; HttpOnly; SameSite=Lax; Secure"),
        "{sc}"
    );
    assert!(!sc.contains("Domain"));
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn idle_and_absolute_expiry() {
    let s = TestServer::start("").await;
    let uid = s.user("u", Role::Member, UserStatus::Active).await;
    let mut b = s.browser();
    b.set_session(&s.session(uid).await);
    assert_eq!(b.get("/api/v1/ui/me").await.status, 200);
    // Used every 100 minutes, it lives until the absolute limit.
    for _ in 0..7 {
        s.clock.advance_secs(100 * 60);
        assert_eq!(b.get("/api/v1/ui/me").await.status, 200);
    }
    // 700 min used; at 12 h it is gone however recently it was used.
    s.clock.advance_secs(20 * 60 + 1);
    assert_eq!(b.get("/api/v1/ui/me").await.status, 401);

    // Idle: two hours without a request.
    let mut b = s.browser();
    b.set_session(&s.session(uid).await);
    assert_eq!(b.get("/api/v1/ui/me").await.status, 200);
    s.clock.advance_secs(2 * 3_600 + 1);
    assert_eq!(b.get("/api/v1/ui/me").await.status, 401);
    // Pages redirect to the login instead.
    let r = b.get("/device?code=BCDF-GHJK").await;
    assert_eq!(r.status, 302);
    assert_eq!(
        r.location().unwrap(),
        "/login?return_to=/device%3Fcode%3DBCDF-GHJK"
    );
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn last_seen_is_written_at_most_once_a_minute() {
    let s = TestServer::start("").await;
    let uid = s.user("u", Role::Member, UserStatus::Active).await;
    let raw = s.session(uid).await;
    let mut b = s.browser();
    b.set_session(&raw);
    let seen = || async {
        s.sql()
            .await
            .query_one("SELECT last_seen_at FROM sessions", &[])
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    let t0 = seen().await;
    s.clock.advance_secs(30);
    b.get("/api/v1/ui/me").await;
    assert_eq!(seen().await, t0);
    s.clock.advance_secs(31);
    b.get("/api/v1/ui/me").await;
    assert_eq!(seen().await, s.now());
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn logout_needs_csrf_and_origin_and_deletes_the_session_server_side() {
    let s = TestServer::start("").await;
    let uid = s.user("u", Role::Member, UserStatus::Active).await;
    let raw = s.session(uid).await;
    let mut b = s.browser();
    b.set_session(&raw);
    let csrf = b.csrf().await;
    assert_eq!(csrf.len(), 64);

    // No token, wrong token, no Origin, foreign Origin: 403, session intact.
    let r = b.post("/auth/logout", None, None).await;
    assert_eq!(
        (r.status, r.json()["error"].as_str().unwrap()),
        (403, "csrf_missing")
    );
    let r = b.post("/auth/logout", Some(&"0".repeat(64)), None).await;
    assert_eq!(
        (r.status, r.json()["error"].as_str().unwrap()),
        (403, "csrf_mismatch")
    );
    let raw_client = common::client(s.port);
    let r = raw_client
        .post(s.url("/auth/logout"))
        .header("cookie", format!("engram_session={raw}"))
        .header("x-engram-csrf", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["error"],
        "origin_missing"
    );
    let r = raw_client
        .post(s.url("/auth/logout"))
        .header("cookie", format!("engram_session={raw}"))
        .header("x-engram-csrf", &csrf)
        .header("origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(s.count("SELECT count(*) FROM sessions").await, 1);
    assert_eq!(s.audit_count("logout").await, 0);

    // A CSRF token of another session does not work either.
    let other = s.session(uid).await;
    let r = b
        .post(
            "/auth/logout",
            Some(&engram_server::auth::csrf::token(&other)),
            None,
        )
        .await;
    assert_eq!(r.status, 403);

    let r = b.post("/auth/logout", Some(&csrf), None).await;
    assert_eq!(r.status, 204);
    assert!(
        r.set_cookies()
            .iter()
            .any(|c| c.starts_with("engram_session=;") && c.contains("Max-Age=0"))
    );
    assert_eq!(
        s.count(&format!(
            "SELECT count(*) FROM sessions WHERE id_hash = '\\x{}'",
            engram_server::auth::hex(&sha256(raw.as_bytes()))
        ))
        .await,
        0
    );
    assert_eq!(s.audit_count("logout").await, 1);
    // The old cookie is dead even if replayed.
    b.set_session(&raw);
    assert_eq!(b.get("/api/v1/ui/me").await.status, 401);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn status_decides_what_a_session_reaches() {
    let s = TestServer::start("").await;
    let pending = s.user("p", Role::Member, UserStatus::Pending).await;
    let disabled = s.user("d", Role::Admin, UserStatus::Disabled).await;
    let viewer = s.user("v", Role::Viewer, UserStatus::Active).await;

    let mut b = s.browser();
    b.set_session(&s.session(pending).await);
    let me = b.get("/api/v1/ui/me").await;
    assert_eq!(
        (me.status, me.json()["status"].as_str().unwrap()),
        (200, "pending")
    );
    assert_eq!(b.get("/device").await.location().unwrap(), "/pending");
    assert_eq!(b.get("/api/v1/ui/device/BCDFGHJK").await.status, 403);
    let pending_page = b.get("/pending").await;
    assert!(pending_page.body.contains("waiting for an administrator"));
    assert!(
        pending_page
            .body
            .contains("<script src=\"/ui/pending.js\" defer></script>")
    );
    let csrf = b.csrf().await;
    assert_eq!(
        b.post("/auth/logout", Some(&csrf), None).await.status,
        204,
        "a pending user can sign out"
    );

    let mut b = s.browser();
    b.set_session(&s.session(disabled).await);
    assert_eq!(b.get("/api/v1/ui/me").await.status, 401);
    assert_eq!(
        s.count(&format!(
            "SELECT count(*) FROM sessions WHERE user_id = {disabled}"
        ))
        .await,
        0,
        "a disabled user's session is deleted"
    );

    let mut b = s.browser();
    b.set_session(&s.session(viewer).await);
    assert_eq!(b.get("/device").await.status, 200);
    assert_eq!(
        b.get("/api/v1/ui/device/BCDFGHJK").await.status,
        403,
        "viewers cannot approve devices"
    );

    // A device token is not a session, and a session cookie is not a device token.
    let (_, token) = s.device(viewer, "laptop").await;
    let r = common::client(s.port)
        .get(s.url("/api/v1/ui/me"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let member = s.user("m", Role::Member, UserStatus::Active).await;
    let raw = s.session(member).await;
    let r = common::client(s.port)
        .get(format!("http://127.0.0.1:{}/api/v1/sync/status", s.port))
        .header("cookie", format!("engram_session={raw}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn console_and_team_ui_routes_are_guarded() {
    let s = TestServer::start("").await;
    let member = s.user("m", Role::Member, UserStatus::Active).await;
    let admin = s.user("a", Role::Admin, UserStatus::Active).await;
    let mut m = s.browser();
    m.set_session(&s.session(member).await);
    let mut a = s.browser();
    a.set_session(&s.session(admin).await);
    assert_eq!(m.get("/api/v1/console/users").await.status, 403);
    assert_eq!(a.get("/api/v1/console/users").await.status, 200);
    let csrf = a.csrf().await;
    assert_eq!(
        a.post("/api/v1/console/teams", None, None).await.status,
        403,
        "CSRF first"
    );
    // Past the guard: the handler refuses the missing body.
    assert_eq!(
        a.post("/api/v1/console/teams", Some(&csrf), None)
            .await
            .status,
        400
    );
    assert_eq!(s.browser().get("/api/v1/ui/timeline").await.status, 401);
    assert_eq!(
        s.browser().get("/").await.location().unwrap(),
        "/login?return_to=/"
    );
}
