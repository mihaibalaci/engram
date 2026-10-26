//! AC-33: login, device authorize and push answer 429 with `Retry-After` over their limits
//! (20/min per IP, 10/min per IP, 60/min per device), and recover when the window refills
//! (injected clock). The device-code lookup limiter is in `device_flow.rs`.

mod common;

use common::{TestServer, batch, intent, push, repo, ulid};
use engram_server::auth::{Role, UserStatus};
use serde_json::json;

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn login_is_limited_per_ip() {
    // GitHub configured against an address nothing listens on: start needs no network.
    let s = TestServer::start(
        "[github]\nclient_id = \"c\"\nclient_secret = \"s\"\noauth_base = \"http://127.0.0.1:9\"\napi_base = \"http://127.0.0.1:9\"\n",
    )
    .await;
    let mut b = s.browser();
    for i in 0..20 {
        assert_eq!(b.get("/auth/github/start").await.status, 302, "start {i}");
    }
    let r = b.get("/auth/github/start").await;
    assert_eq!(r.status, 429);
    assert_eq!(
        r.header("retry-after").as_deref(),
        Some("3"),
        "20/min: one token every 3 s"
    );
    // The callback shares the budget.
    assert_eq!(
        b.get("/auth/github/callback?code=x&state=y").await.status,
        429
    );
    s.clock.advance_secs(3);
    assert_eq!(b.get("/auth/github/start").await.status, 302);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn device_authorize_is_limited_per_ip() {
    let s = TestServer::start("").await;
    let m = s.machine();
    let body = json!({"device_name": "box", "client_version": "0.1.0"}).to_string();
    for i in 0..10 {
        assert_eq!(
            m.post("/api/v1/device/authorize", None, &body).await.status,
            200,
            "authorize {i}"
        );
    }
    let r = m.post("/api/v1/device/authorize", None, &body).await;
    assert_eq!(r.status, 429);
    assert_eq!(r.header("retry-after").as_deref(), Some("6"));
    s.clock.advance_secs(6);
    assert_eq!(
        m.post("/api/v1/device/authorize", None, &body).await.status,
        200
    );
    assert_eq!(s.count("SELECT count(*) FROM device_codes").await, 11);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn push_is_limited_per_device() {
    let s = TestServer::start("").await;
    let uid = s.user("a", Role::Member, UserStatus::Active).await;
    let (_, t1) = s.device(uid, "one").await;
    let (_, t2) = s.device(uid, "two").await;
    let now = s.now();
    let r = repo("root", "repo");
    for i in 0..60 {
        let b = batch(vec![r.clone()], vec![intent(&r, &ulid(), "x", now, now)]);
        assert_eq!(push(&s, &t1, &b).await.status, 200, "push {i}");
    }
    let b = batch(vec![r.clone()], vec![intent(&r, &ulid(), "x", now, now)]);
    let resp = push(&s, &t1, &b).await;
    assert_eq!(resp.status, 429);
    assert_eq!(resp.header("retry-after").as_deref(), Some("1"));
    assert_eq!(
        push(&s, &t2, &b).await.status,
        200,
        "another device has its own budget"
    );
    s.clock.advance_secs(1);
    let b = batch(vec![r.clone()], vec![intent(&r, &ulid(), "x", now, now)]);
    assert_eq!(push(&s, &t1, &b).await.status, 200);
}
