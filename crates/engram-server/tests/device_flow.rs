//! AC-27 and design §13.3: the device flow (approve, deny, expiry, reuse, `slow_down`; a
//! viewer and a pending user cannot approve), concurrent polls behind a barrier create one
//! device, user-code collisions are retried and exhaust to 503, a device idle for 91 days is
//! refused, the device-code limiter (11 lookups → 429; 5 unknown codes → both routes 429 for
//! 10 minutes and one `device_code_lockout` row; unknown and consumed codes answer the same
//! 404), and revoke-self.

mod common;

use std::sync::Arc;

use common::{Browser, Machine, Resp, TestServer};
use engram_server::auth::{Role, UserStatus, sha256};
use serde_json::json;

async fn authorize(m: &Machine, name: &str) -> (String, String, serde_json::Value) {
    let r = m
        .post(
            "/api/v1/device/authorize",
            None,
            &json!({"device_name": name, "client_version": "0.1.0"}).to_string(),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    (
        v["device_code"].as_str().unwrap().to_owned(),
        v["user_code"].as_str().unwrap().to_owned(),
        v,
    )
}

async fn poll(m: &Machine, device_code: &str) -> Resp {
    m.post(
        "/api/v1/device/token",
        None,
        &json!({"device_code": device_code}).to_string(),
    )
    .await
}

fn error_of(r: &Resp) -> String {
    assert_eq!(r.status, 400, "{}", r.body);
    r.json()["error"].as_str().unwrap().to_owned()
}

async fn signed_in(
    s: &TestServer,
    subject: &str,
    role: Role,
    status: UserStatus,
) -> (i64, Browser) {
    let uid = s.user(subject, role, status).await;
    let mut b = s.browser();
    b.set_session(&s.session(uid).await);
    (uid, b)
}

async fn decide(b: &mut Browser, code: &str, decision: &str) -> Resp {
    let csrf = b.csrf().await;
    b.post(
        "/api/v1/ui/device/decision",
        Some(&csrf),
        Some(json!({"user_code": code, "decision": decision})),
    )
    .await
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn approve_then_claim_once() {
    let s = TestServer::start("").await;
    let m = s.machine();
    let (dc, uc, v) = authorize(&m, "mbp-14").await;
    assert_eq!(v["verification_uri"], format!("{}/device", s.public));
    assert_eq!(
        v["verification_uri_complete"],
        format!("{}/device?code={uc}", s.public)
    );
    assert_eq!(
        (v["expires_in"].as_u64(), v["interval"].as_u64()),
        (Some(600), Some(5))
    );
    assert_eq!(dc.len(), 64);
    assert!(
        engram_server::auth::device::normalize_user_code(&uc).is_some(),
        "{uc}"
    );
    assert_eq!(&uc[4..5], "-");
    // Only the hash of the device code is stored.
    let stored: Vec<u8> = s
        .sql()
        .await
        .query_one("SELECT device_code_hash FROM device_codes", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(stored, sha256(dc.as_bytes()));

    assert_eq!(error_of(&poll(&m, &dc).await), "authorization_pending");

    let (uid, mut b) = signed_in(&s, "maria", Role::Member, UserStatus::Active).await;
    let d = b
        .get(&format!("/api/v1/ui/device/{}", uc.to_lowercase()))
        .await;
    assert_eq!(d.status, 200, "{}", d.body);
    let d = d.json();
    assert_eq!(d["device_name"], "mbp-14");
    assert_eq!(d["client_version"], "0.1.0");
    assert_eq!(d["requested_ip"], "127.0.0.1");
    assert_eq!(d["user_code"], uc);
    let r = decide(&mut b, &uc, "approve").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(s.audit_count("device_approved").await, 1);

    s.clock.advance_secs(6);
    let r = poll(&m, &dc).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let t = r.json();
    let token = t["access_token"].as_str().unwrap().to_owned();
    assert!(
        engram_server::auth::device::valid_token_format(&token),
        "{token}"
    );
    assert_eq!(t["identity"], "github:maria");
    let row = s
        .sql()
        .await
        .query_one("SELECT id, user_id, name, token_hash FROM devices", &[])
        .await
        .unwrap();
    assert_eq!(
        row.get::<_, i64>(0).to_string(),
        t["device_id"].as_str().unwrap()
    );
    assert_eq!(row.get::<_, i64>(1), uid);
    assert_eq!(row.get::<_, String>(2), "mbp-14");
    assert_eq!(row.get::<_, Vec<u8>>(3), sha256(token.as_bytes()));

    // Single use: the next poll, and any decision on it, find nothing.
    s.clock.advance_secs(6);
    assert_eq!(error_of(&poll(&m, &dc).await), "invalid_grant");
    assert_eq!(decide(&mut b, &uc, "approve").await.status, 404);
    // The token works on the device API.
    let st = m.get("/api/v1/sync/status", Some(&token)).await;
    assert_eq!(st.status, 200);
    assert_eq!(
        st.json(),
        json!({"device_id": t["device_id"], "device_name": "mbp-14", "identity": "github:maria"})
    );
    // Unknown and malformed device codes.
    assert_eq!(error_of(&poll(&m, &"a".repeat(64)).await), "invalid_grant");
    assert_eq!(error_of(&poll(&m, "short").await), "invalid_grant");
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn deny_expiry_and_slow_down() {
    let s = TestServer::start("").await;
    let m = s.machine();
    let (_, mut b) = signed_in(&s, "maria", Role::Admin, UserStatus::Active).await;

    let (dc, uc, _) = authorize(&m, "denied-box").await;
    assert_eq!(decide(&mut b, &uc, "deny").await.status, 200);
    assert_eq!(error_of(&poll(&m, &dc).await), "access_denied");
    assert_eq!(s.audit_count("device_denied").await, 1);
    assert_eq!(s.count("SELECT count(*) FROM devices").await, 0);

    // slow_down: polled sooner than the interval, which grows by 5 s each time.
    let (dc, _, _) = authorize(&m, "fast").await;
    assert_eq!(error_of(&poll(&m, &dc).await), "authorization_pending");
    assert_eq!(error_of(&poll(&m, &dc).await), "slow_down");
    s.clock.advance_secs(6);
    assert_eq!(
        error_of(&poll(&m, &dc).await),
        "slow_down",
        "the interval is 10 s now"
    );
    s.clock.advance_secs(16);
    assert_eq!(error_of(&poll(&m, &dc).await), "authorization_pending");
    let interval: i32 = s
        .sql()
        .await
        .query_one(
            "SELECT interval_secs FROM device_codes WHERE device_name = 'fast'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(interval, 15);

    // Expiry after 10 minutes: the poll says so, the approval page no longer finds it.
    let (dc, uc, _) = authorize(&m, "late").await;
    s.clock.advance_secs(601);
    assert_eq!(error_of(&poll(&m, &dc).await), "expired_token");
    assert_eq!(b.get(&format!("/api/v1/ui/device/{uc}")).await.status, 404);
    assert_eq!(decide(&mut b, &uc, "approve").await.status, 404);
    // Bad bodies.
    assert_eq!(
        m.post("/api/v1/device/authorize", None, r#"{"device_name":""}"#)
            .await
            .status,
        400
    );
    let r = m
        .post(
            "/api/v1/device/authorize",
            None,
            &json!({"device_name": "a\u{1b}[2J", "client_version": "1"}).to_string(),
        )
        .await;
    assert_eq!(error_of(&r), "invalid_request");
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn viewers_and_pending_users_cannot_approve() {
    let s = TestServer::start("").await;
    let m = s.machine();
    let (_, uc, _) = authorize(&m, "box").await;
    for (who, role, status) in [
        ("v", Role::Viewer, UserStatus::Active),
        ("p", Role::Member, UserStatus::Pending),
    ] {
        let (_, mut b) = signed_in(&s, who, role, status).await;
        assert_eq!(
            b.get(&format!("/api/v1/ui/device/{uc}")).await.status,
            403,
            "{who}"
        );
        let csrf = b.csrf().await;
        let r = b
            .post(
                "/api/v1/ui/device/decision",
                Some(&csrf),
                Some(json!({"user_code": uc, "decision": "approve"})),
            )
            .await;
        assert_eq!(r.status, 403, "{who}");
    }
    let status: String = s
        .sql()
        .await
        .query_one("SELECT status FROM device_codes", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(status, "pending");
    // A disabled admin's session is gone before any role check.
    let (_, mut b) = signed_in(&s, "d", Role::Admin, UserStatus::Disabled).await;
    assert_eq!(b.get(&format!("/api/v1/ui/device/{uc}")).await.status, 401);
    // CSRF is required on the decision.
    let (_, mut b) = signed_in(&s, "m", Role::Member, UserStatus::Active).await;
    let r = b
        .post(
            "/api/v1/ui/device/decision",
            None,
            Some(json!({"user_code": uc, "decision": "approve"})),
        )
        .await;
    assert_eq!(r.status, 403);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn two_concurrent_polls_create_one_device() {
    let s = TestServer::start("").await;
    for round in 0..5 {
        let m = s.machine();
        let (dc, uc, _) = authorize(&m, &format!("racer-{round}")).await;
        let (_, mut b) =
            signed_in(&s, &format!("u{round}"), Role::Member, UserStatus::Active).await;
        assert_eq!(decide(&mut b, &uc, "approve").await.status, 200);
        let before = s.count("SELECT count(*) FROM devices").await;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let (m, dc, barrier) = (s.machine(), dc.clone(), barrier.clone());
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                poll(&m, &dc).await
            }));
        }
        let mut statuses = Vec::new();
        for t in tasks {
            let r = t.await.unwrap();
            statuses.push(if r.status == 200 {
                "token".to_owned()
            } else {
                error_of(&r)
            });
        }
        statuses.sort();
        assert_eq!(statuses, ["invalid_grant", "token"], "round {round}");
        assert_eq!(s.count("SELECT count(*) FROM devices").await, before + 1);
    }
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_user_code_collision_is_retried_and_exhaustion_is_503() {
    let s = TestServer::start("").await;
    let m = s.machine();
    let now = s.now();
    // An expired code kept for a day still owns its user code.
    s.sql()
        .await
        .execute(
            "INSERT INTO device_codes (device_code_hash, user_code, device_name, client_version, status, interval_secs, created_at, expires_at)
             VALUES ($1, 'BBBBBBBB', 'old', '0', 'pending', 5, $2, $3)",
            &[&sha256(b"old"), &(now - 3_600_000_000), &(now - 1)],
        )
        .await
        .unwrap();
    s.st.codes.script(&["BBBBBBBB"]);
    let (_, uc, _) = authorize(&m, "new").await;
    assert_ne!(uc, "BBBB-BBBB");

    s.st.codes.always(Some("BBBBBBBB"));
    let r = m
        .post(
            "/api/v1/device/authorize",
            None,
            &json!({"device_name": "x", "client_version": "0"}).to_string(),
        )
        .await;
    assert_eq!(r.status, 503);
    assert_eq!(r.header("retry-after").as_deref(), Some("5"));
    s.st.codes.always(None);
    assert_eq!(s.count("SELECT count(*) FROM device_codes").await, 2);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_device_idle_for_91_days_is_refused_once_audited() {
    let s = TestServer::start("").await;
    let uid = s.user("idle", Role::Member, UserStatus::Active).await;
    let (_, token) = s.device(uid, "old-laptop").await;
    let m = s.machine();
    s.clock.advance_secs(89 * 86_400);
    assert_eq!(m.get("/api/v1/sync/status", Some(&token)).await.status, 200);
    s.clock.advance_secs(2 * 86_400);
    assert_eq!(m.get("/api/v1/sync/status", Some(&token)).await.status, 401);
    assert_eq!(m.get("/api/v1/sync/status", Some(&token)).await.status, 401);
    let rows = s
        .sql()
        .await
        .query(
            "SELECT detail FROM audit_log WHERE action = 'device_token_rejected'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "one row per device per hour");
    assert_eq!(
        rows[0].get::<_, serde_json::Value>(0),
        json!({"status": 401, "reason": "idle_expired"})
    );
    s.clock.advance_secs(3_601);
    assert_eq!(m.get("/api/v1/sync/status", Some(&token)).await.status, 401);
    assert_eq!(
        s.audit_count("device_token_rejected").await,
        2,
        "a new hour, a new row"
    );
    // Malformed and unknown tokens: 401, nothing audited (no device to name).
    assert_eq!(
        m.get("/api/v1/sync/status", Some("engd_nothex"))
            .await
            .status,
        401
    );
    assert_eq!(
        m.get(
            "/api/v1/sync/status",
            Some(&engram_server::auth::device::new_token())
        )
        .await
        .status,
        401
    );
    assert_eq!(m.get("/api/v1/sync/status", None).await.status, 401);
    assert_eq!(s.audit_count("device_token_rejected").await, 2);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn the_device_code_limiter_and_lockout() {
    let s = TestServer::start("").await;
    let m = s.machine();
    let (_, uc, _) = authorize(&m, "box").await;
    let (_, mut b) = signed_in(&s, "maria", Role::Member, UserStatus::Active).await;
    for i in 0..10 {
        assert_eq!(
            b.get(&format!("/api/v1/ui/device/{uc}")).await.status,
            200,
            "lookup {i}"
        );
    }
    let r = b.get(&format!("/api/v1/ui/device/{uc}")).await;
    assert_eq!(r.status, 429);
    assert!(r.header("retry-after").is_some());
    s.clock.advance_secs(60);

    // Five unknown codes: locked for ten minutes, on both routes, one audit row.
    let (_, mut c) = signed_in(&s, "guesser", Role::Member, UserStatus::Active).await;
    for code in [
        "BBBB-BBBB",
        "CCCC-CCCC",
        "not-a-code",
        "DDDD-DDDD",
        "FFFF-FFFF",
    ] {
        assert_eq!(
            c.get(&format!("/api/v1/ui/device/{code}")).await.status,
            404
        );
    }
    let r = c.get(&format!("/api/v1/ui/device/{uc}")).await;
    assert_eq!(r.status, 429, "locked even for a real code");
    let retry: u64 = r.header("retry-after").unwrap().parse().unwrap();
    assert!((590..=600).contains(&retry), "{retry}");
    let csrf = c.csrf().await;
    let r = c
        .post(
            "/api/v1/ui/device/decision",
            Some(&csrf),
            Some(json!({"user_code": uc, "decision": "approve"})),
        )
        .await;
    assert_eq!(r.status, 429);
    assert_eq!(s.audit_count("device_code_lockout").await, 1);
    // Another session of the same IP is not locked.
    assert_eq!(b.get(&format!("/api/v1/ui/device/{uc}")).await.status, 200);
    s.clock.advance_secs(601);
    // The first code expired with the lockout window; the session works again on a new one.
    assert_eq!(c.get(&format!("/api/v1/ui/device/{uc}")).await.status, 404);
    let (_, fresh, _) = authorize(&m, "after-lockout").await;
    assert_eq!(
        c.get(&format!("/api/v1/ui/device/{fresh}")).await.status,
        200
    );

    // A consumed code answers the same 404 as an unknown one.
    let (dc, uc2, _) = authorize(&m, "used").await;
    assert_eq!(decide(&mut b, &uc2, "approve").await.status, 200);
    assert_eq!(poll(&m, &dc).await.status, 200);
    let consumed = b.get(&format!("/api/v1/ui/device/{uc2}")).await;
    let unknown = b.get("/api/v1/ui/device/GGGG-GGGG").await;
    assert_eq!(
        (consumed.status, consumed.body.clone()),
        (unknown.status, unknown.body)
    );
    assert_eq!(consumed.status, 404);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn revoke_self_ends_the_device() {
    let s = TestServer::start("").await;
    let uid = s.user("r", Role::Member, UserStatus::Active).await;
    let (id, token) = s.device(uid, "laptop").await;
    let m = s.machine();
    let r = m
        .post("/api/v1/device/revoke-self", Some(&token), "{}")
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(m.get("/api/v1/sync/status", Some(&token)).await.status, 401);
    assert_eq!(
        m.post("/api/v1/device/revoke-self", Some(&token), "{}")
            .await
            .status,
        401
    );
    let row = s
        .sql()
        .await
        .query_one(
            "SELECT revoked_at IS NOT NULL, revoked_by FROM devices WHERE id = $1",
            &[&id],
        )
        .await
        .unwrap();
    assert!(row.get::<_, bool>(0));
    assert_eq!(row.get::<_, Option<i64>>(1), Some(uid));
    assert_eq!(s.audit_count("device_revoked").await, 1);
    // A disabled user's device may still revoke itself (logout), but not push.
    let d = s.user("d", Role::Member, UserStatus::Active).await;
    let (_, t2) = s.device(d, "l2").await;
    s.sql()
        .await
        .execute("UPDATE users SET status = 'disabled' WHERE id = $1", &[&d])
        .await
        .unwrap();
    assert_eq!(m.get("/api/v1/sync/status", Some(&t2)).await.status, 403);
    assert_eq!(
        m.post("/api/v1/device/revoke-self", Some(&t2), "{}")
            .await
            .status,
        200
    );
}
