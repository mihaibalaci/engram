//! AC-24 end to end through HTTP (design §7.10, §13.3): oversized body, 501 events, a bad
//! ULID, an out-of-range time, an absolute path, a `..` path, a NUL, an unknown field (at
//! batch, event and `data` level) each answer 400 with the right reason and scope, and
//! `SELECT count(*) FROM events` is 0 afterwards. Plus the size caps: a body of 1 MiB + 1
//! byte is `body_too_large`, one 300 KiB event sent raw is `too_large` naming it.

mod common;

use common::{Resp, TestServer, batch, burst, intent, repo, ulid};
use engram_server::auth::{Role, UserStatus};
use engram_wire::Attribution;
use serde_json::{Value, json};

async fn send(s: &TestServer, token: &str, v: &Value) -> Resp {
    s.machine()
        .post("/api/v1/sync/push", Some(token), &v.to_string())
        .await
}

fn expect(r: &Resp, reason: &str, scope: &str) {
    assert_eq!(r.status, 400, "{reason}: {}", r.body);
    let v = r.json();
    assert_eq!(v["error"], "invalid_batch", "{}", r.body);
    assert_eq!(v["reason"], reason, "{}", r.body);
    assert_eq!(v["scope"], scope, "{}", r.body);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn ac24_each_bad_input_is_400_and_stores_nothing() {
    let s = TestServer::start("").await;
    let uid = s.user("a", Role::Member, UserStatus::Active).await;
    let (_, t) = s.device(uid, "laptop").await;
    let now = s.now();
    let r = repo("root", "repo");
    let good = || {
        serde_json::to_value(batch(
            vec![r.clone()],
            vec![
                intent(&r, &ulid(), "t", now, now),
                burst(&r, &ulid(), None, Attribution::Unattributed, now),
            ],
        ))
        .unwrap()
    };

    // 501 events.
    let mut v = good();
    let one = v["events"][0].clone();
    v["events"] = Value::Array(
        (0..501)
            .map(|_| {
                let mut e = one.clone();
                e["id"] = json!(ulid());
                e
            })
            .collect(),
    );
    expect(&send(&s, &t, &v).await, "bad_reference", "batch");

    // A bad ULID, in an event (event scope, named) and in the batch id (batch scope).
    let mut v = good();
    v["events"][0]["id"] = json!("not-a-ulid");
    let resp = send(&s, &t, &v).await;
    expect(&resp, "bad_ulid", "event");
    assert_eq!(
        resp.json()["event"],
        json!({"kind": "intent", "id": "not-a-ulid"})
    );
    let mut v = good();
    v["batch_id"] = json!("x");
    expect(&send(&s, &t, &v).await, "bad_ulid", "batch");

    // Times out of range: before 2020, and more than a day ahead.
    for t_bad in [1_000_000_i64, now + 25 * 3_600_000_000] {
        let mut v = good();
        v["events"][0]["occurred_at"] = json!(t_bad);
        expect(&send(&s, &t, &v).await, "bad_time", "event");
    }

    // Paths: absolute, `..`, a control character.
    for p in ["/etc/passwd", "src/../../secret", "a\u{7}b"] {
        let mut v = good();
        v["events"][1]["data"]["files"][0]["path"] = json!(p);
        expect(&send(&s, &t, &v).await, "bad_path", "event");
    }

    // NUL in free text.
    let mut v = good();
    v["events"][0]["data"]["title"] = json!("a\u{0}b");
    expect(&send(&s, &t, &v).await, "bad_text", "event");

    // Unknown fields at every level are a schema mismatch: batch scope.
    let mut v = good();
    v["user_id"] = json!(1);
    expect(&send(&s, &t, &v).await, "unknown_field", "batch");
    let mut v = good();
    v["events"][0]["user"] = json!("bob");
    expect(&send(&s, &t, &v).await, "unknown_field", "batch");
    let mut v = good();
    v["events"][1]["data"]["diff"] = json!("@@ -1 +1 @@");
    expect(&send(&s, &t, &v).await, "unknown_field", "batch");

    // A reference to an undescribed repository, an unsupported version, garbage.
    let mut v = good();
    v["events"][0]["repo_id"] = json!(ulid());
    expect(&send(&s, &t, &v).await, "bad_reference", "batch");
    let mut v = good();
    v["wire_version"] = json!(2);
    expect(&send(&s, &t, &v).await, "unsupported_version", "batch");
    let r2 = s
        .machine()
        .post("/api/v1/sync/push", Some(&t), "{not json")
        .await;
    expect(&r2, "malformed", "batch");
    let mut v = good();
    v["events"][0]["data"]["status"] = json!("exploded");
    expect(&send(&s, &t, &v).await, "bad_enum", "event");
    let mut v = good();
    v["repos"][0]["repo_key"] = json!("short");
    expect(&send(&s, &t, &v).await, "bad_repo_key", "batch");

    assert_eq!(s.count("SELECT count(*) FROM events").await, 0);
    assert_eq!(
        s.count("SELECT count(*) FROM repos").await,
        0,
        "a refused batch stores no repository either"
    );
    // The good batch is stored.
    assert_eq!(send(&s, &t, &good()).await.status, 200);
    assert_eq!(s.count("SELECT count(*) FROM events").await, 2);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn size_caps() {
    let s = TestServer::start("").await;
    let uid = s.user("a", Role::Member, UserStatus::Active).await;
    let (_, t) = s.device(uid, "laptop").await;
    let now = s.now();
    let r = repo("root", "repo");

    // 1 MiB + 1 byte: refused by the body cap, wire-shaped, batch scope, no event named.
    let body = vec![b' '; 1024 * 1024 + 1];
    let resp = s
        .machine()
        .post_bytes("/api/v1/sync/push", Some(&t), body, "application/json")
        .await;
    expect(&resp, "body_too_large", "batch");
    assert!(resp.json().get("event").is_none());

    // One ~300 KiB event (1 000 paths of 300 bytes), under the batch budget: too_large, named.
    let id = ulid();
    let mut v = serde_json::to_value(batch(
        vec![r.clone()],
        vec![burst(&r, &id, None, Attribution::Unattributed, now)],
    ))
    .unwrap();
    let file = v["events"][0]["data"]["files"][0].clone();
    v["events"][0]["data"]["files"] = Value::Array(
        (0..1000)
            .map(|i| {
                let mut f = file.clone();
                f["path"] = json!(format!("dir/{i:04}-{}", "p".repeat(290)));
                f
            })
            .collect(),
    );
    let raw = v.to_string();
    assert!(
        raw.len() > 300 * 1024 && raw.len() < 960 * 1024,
        "{}",
        raw.len()
    );
    let resp = send(&s, &t, &v).await;
    expect(&resp, "too_large", "event");
    assert_eq!(resp.json()["event"], json!({"kind": "burst", "id": id}));

    // Over the 960 KiB batch budget but under 1 MiB: body_too_large, batch scope.
    let mut v = serde_json::to_value(batch(
        vec![r.clone()],
        vec![intent(&r, &ulid(), "t", now, now)],
    ))
    .unwrap();
    v["client_version"] = json!("0.1.0");
    let pad = " ".repeat(990 * 1024);
    let raw = format!("{}{pad}", v);
    let resp = s
        .machine()
        .post_bytes(
            "/api/v1/sync/push",
            Some(&t),
            raw.into_bytes(),
            "application/json",
        )
        .await;
    expect(&resp, "body_too_large", "batch");
    assert_eq!(s.count("SELECT count(*) FROM events").await, 0);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn push_needs_a_device_token_and_json() {
    let s = TestServer::start("").await;
    let uid = s.user("a", Role::Member, UserStatus::Active).await;
    let (_, t) = s.device(uid, "laptop").await;
    let m = s.machine();
    assert_eq!(m.post("/api/v1/sync/push", None, "{}").await.status, 401);
    assert_eq!(
        m.post("/api/v1/sync/push", Some("ghp_notours"), "{}")
            .await
            .status,
        401
    );
    let r = m
        .post_bytes("/api/v1/sync/push", Some(&t), b"{}".to_vec(), "text/plain")
        .await;
    assert_eq!(r.status, 415);
}
