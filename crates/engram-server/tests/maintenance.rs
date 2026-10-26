//! Pruning (design §7.1): with the injected clock, expired login flows and sessions, a device
//! code 25 h past expiry and a rejection marker 3 h old go in one tick; a device code 23 h past
//! expiry and live rows stay.

mod common;

use common::TestServer;
use engram_server::auth::{Role, UserStatus, sha256};
use engram_server::maintenance;

const H: i64 = 3_600_000_000;

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn one_tick_prunes_exactly_what_has_expired() {
    let s = TestServer::start("").await;
    s.clock.advance_secs(30 * 86_400);
    let now = s.now();
    let uid = s.user("u1", Role::Member, UserStatus::Active).await;
    let c = s.sql().await;
    let flow = |n: &str, exp: i64| (sha256(n.as_bytes()), exp);
    for (h, exp) in [
        flow("flow-dead", now - 1),
        flow("flow-live", now + 600_000_000),
    ] {
        c.execute(
            "INSERT INTO login_flows (state_hash, provider, pkce_verifier, return_to, created_at, expires_at)
             VALUES ($1, 'github', 'v', '/', $2, $3)",
            &[&h, &(now - H), &exp],
        )
        .await
        .unwrap();
    }
    // (name, last_seen_at, expires_at)
    for (n, seen, exp) in [
        ("s-absolute", now - 60_000_000, now - 1),
        ("s-idle", now - 2 * H - 1, now + H),
        ("s-live", now - 60_000_000, now + H),
    ] {
        c.execute(
            "INSERT INTO sessions (id_hash, user_id, created_at, last_seen_at, expires_at) VALUES ($1, $2, $3, $4, $5)",
            &[&sha256(n.as_bytes()), &uid, &(now - 3 * H), &seen, &exp],
        )
        .await
        .unwrap();
    }
    for (n, code, exp) in [
        ("dc-25h", "BBBBBBBB", now - 25 * H),
        ("dc-23h", "CCCCCCCC", now - 23 * H),
        ("dc-live", "DDDDDDDD", now + 600_000_000),
    ] {
        c.execute(
            "INSERT INTO device_codes (device_code_hash, user_code, device_name, client_version, status, interval_secs, created_at, expires_at)
             VALUES ($1, $2, 'laptop', '0.1.0', 'pending', 5, $3, $4)",
            &[&sha256(n.as_bytes()), &code, &(exp - 600_000_000), &exp],
        )
        .await
        .unwrap();
    }
    let hour = now / H;
    for (dev, h) in [(1_i64, hour - 3), (2, hour - 1), (3, hour)] {
        c.execute(
            "INSERT INTO audit_rejection_seen (device_id, hour) VALUES ($1, $2)",
            &[&dev, &h],
        )
        .await
        .unwrap();
    }

    let p = maintenance::tick(&s.st).await.unwrap();
    assert_eq!(
        p,
        maintenance::Pruned {
            login_flows: 1,
            sessions: 2,
            device_codes: 1,
            rejection_markers: 1,
        }
    );
    assert_eq!(s.count("SELECT count(*) FROM login_flows").await, 1);
    let sessions: Vec<Vec<u8>> = c
        .query("SELECT id_hash FROM sessions", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(sessions, vec![sha256(b"s-live")]);
    let codes: Vec<String> = c
        .query("SELECT user_code FROM device_codes ORDER BY user_code", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(codes, ["CCCCCCCC", "DDDDDDDD"]);
    let markers: Vec<i64> = c
        .query("SELECT device_id FROM audit_rejection_seen ORDER BY 1", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(markers, [2, 3]);
    // Nothing audited: pruning changes nothing user-visible.
    assert_eq!(
        s.count("SELECT count(*) FROM audit_log WHERE action <> 'server_start'")
            .await,
        0
    );
    // A second tick finds nothing.
    assert_eq!(
        maintenance::tick(&s.st).await.unwrap(),
        maintenance::Pruned::default()
    );
}
