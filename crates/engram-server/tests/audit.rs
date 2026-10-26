//! Audit log (design §9.4, AC-34 for the actions this phase implements): `UPDATE`, `DELETE`
//! and `TRUNCATE` on `audit_log` fail; each action writes exactly one row with its fields; a
//! mutation and its row commit together (an audit write that fails rolls the change back).

mod common;

use common::{Browser, TestServer};
use engram_server::auth::{Role, UserStatus};
use engram_server::testing::mock_github::{GhUser, MockGithub};
use serde_json::json;

const CLIENT: &str = "Iv1.audit";
const SECRET: &str = "audit-secret";

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn the_audit_log_is_append_only() {
    let s = TestServer::start("").await;
    let c = s.sql().await;
    assert_eq!(
        s.count("SELECT count(*) FROM audit_log").await,
        1,
        "server_start"
    );
    for stmt in [
        "UPDATE audit_log SET action = 'x'",
        "DELETE FROM audit_log",
        "TRUNCATE audit_log",
        "TRUNCATE audit_log CASCADE",
    ] {
        let e = c.batch_execute(stmt).await.expect_err(stmt);
        let msg = e
            .as_db_error()
            .map(|d| d.message().to_owned())
            .unwrap_or_default();
        assert_eq!(msg, "audit_log is append-only", "{stmt}");
    }
    assert_eq!(s.count("SELECT count(*) FROM audit_log").await, 1);
    // PUBLIC has no UPDATE/DELETE/TRUNCATE grant.
    let grants: i64 = c
        .query_one(
            "SELECT count(*) FROM information_schema.role_table_grants
              WHERE table_name = 'audit_log' AND grantee = 'PUBLIC' AND privilege_type IN ('UPDATE','DELETE','TRUNCATE')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(grants, 0);
}

async fn login(b: &mut Browser, gh: &MockGithub, u: GhUser) -> String {
    gh.set_next_user(u);
    let start = b.get("/auth/github/start").await;
    let at_gh = b.get(&start.location().unwrap()).await;
    b.get(&at_gh.location().unwrap()).await.location().unwrap()
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn each_action_so_far_writes_one_row() {
    let gh = MockGithub::start(CLIENT, SECRET).await;
    let s = TestServer::start(&format!(
        "[github]\nclient_id = \"{CLIENT}\"\nclient_secret = \"{SECRET}\"\noauth_base = \"{0}\"\napi_base = \"{0}\"\n\
         [provisioning]\nbootstrap_admins = [\"github-id:1\"]\n",
        gh.base
    ))
    .await;
    let m = s.machine();

    // login_success + bootstrap_admin
    let mut admin = s.browser();
    assert_eq!(login(&mut admin, &gh, GhUser::new(1, "root")).await, "/");
    // login_failure (a tampered state)
    let mut x = s.browser();
    gh.set_next_user(GhUser::new(2, "x"));
    let start = x.get("/auth/github/start").await;
    let cb = x.get(&start.location().unwrap()).await.location().unwrap();
    let (head, _) = cb.split_once("&state=").unwrap();
    assert_eq!(
        x.get(&format!("{head}&state=bad"))
            .await
            .location()
            .unwrap(),
        "/login?error=state_mismatch"
    );
    // device_approved, device_denied
    let auth = |name: &str| json!({"device_name": name, "client_version": "0.1.0"}).to_string();
    let a1 = m
        .post("/api/v1/device/authorize", None, &auth("one"))
        .await
        .json();
    let a2 = m
        .post("/api/v1/device/authorize", None, &auth("two"))
        .await
        .json();
    let csrf = admin.csrf().await;
    for (a, d) in [(&a1, "approve"), (&a2, "deny")] {
        let r = admin
            .post(
                "/api/v1/ui/device/decision",
                Some(&csrf),
                Some(json!({"user_code": a["user_code"], "decision": d})),
            )
            .await;
        assert_eq!(r.status, 200);
    }
    let tok = m
        .post(
            "/api/v1/device/token",
            None,
            &json!({"device_code": a1["device_code"]}).to_string(),
        )
        .await
        .json();
    let token = tok["access_token"].as_str().unwrap().to_owned();
    // device_revoked (self)
    assert_eq!(
        m.post("/api/v1/device/revoke-self", Some(&token), "{}")
            .await
            .status,
        200
    );
    // device_token_rejected (the revoked token, twice: one row)
    assert_eq!(m.get("/api/v1/sync/status", Some(&token)).await.status, 401);
    assert_eq!(m.get("/api/v1/sync/status", Some(&token)).await.status, 401);
    // device_code_lockout
    for code in [
        "BBBB-BBBB",
        "CCCC-CCCC",
        "DDDD-DDDD",
        "FFFF-FFFF",
        "GGGG-GGGG",
    ] {
        assert_eq!(
            admin.get(&format!("/api/v1/ui/device/{code}")).await.status,
            404
        );
    }
    // logout
    assert_eq!(
        admin.post("/auth/logout", Some(&csrf), None).await.status,
        204
    );

    let rows = s
        .sql()
        .await
        .query(
            "SELECT action, count(*) FROM audit_log GROUP BY action ORDER BY action",
            &[],
        )
        .await
        .unwrap();
    let got: Vec<(String, i64)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    let want: Vec<(String, i64)> = [
        "bootstrap_admin",
        "device_approved",
        "device_code_lockout",
        "device_denied",
        "device_revoked",
        "device_token_rejected",
        "login_failure",
        "login_success",
        "logout",
        "server_start",
    ]
    .iter()
    .map(|a| ((*a).to_owned(), 1))
    .collect();
    assert_eq!(got, want);

    // Fields: actor, target, ip, user agent; no secrets or codes in any row.
    let c = s.sql().await;
    let start: (Option<i64>, serde_json::Value) = {
        let r = c
            .query_one(
                "SELECT actor_user_id, detail FROM audit_log WHERE action = 'server_start'",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    assert_eq!(start.0, None);
    assert_eq!(start.1["features"], "testing");
    assert_eq!(start.1["providers"], json!(["github"]));
    assert_eq!(start.1["tls"], false);
    let approved = c
        .query_one(
            "SELECT actor_user_id, ip, target_type FROM audit_log WHERE action = 'device_approved'",
            &[],
        )
        .await
        .unwrap();
    assert!(approved.get::<_, Option<i64>>(0).is_some());
    assert_eq!(
        approved.get::<_, Option<String>>(1).as_deref(),
        Some("127.0.0.1")
    );
    assert_eq!(
        approved.get::<_, Option<String>>(2).as_deref(),
        Some("device_code")
    );
    let dump: String = c
        .query_one(
            "SELECT string_agg(row_to_json(a)::text, '\n') FROM audit_log a",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    for secret in [
        SECRET,
        token.as_str(),
        a1["device_code"].as_str().unwrap(),
        a1["user_code"].as_str().unwrap(),
        a2["user_code"].as_str().unwrap(),
        csrf.as_str(),
    ] {
        assert!(!dump.contains(secret), "audit holds {secret}");
    }
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_failed_audit_write_rolls_the_change_back() {
    let s = TestServer::start("").await;
    let uid = s.user("u", Role::Member, UserStatus::Active).await;
    let mut b = s.browser();
    b.set_session(&s.session(uid).await);
    let csrf = b.csrf().await;
    let auth = s
        .machine()
        .post(
            "/api/v1/device/authorize",
            None,
            &json!({"device_name": "d", "client_version": "0"}).to_string(),
        )
        .await
        .json();

    let c = s.sql().await;
    c.batch_execute("ALTER TABLE audit_log RENAME TO audit_log_moved")
        .await
        .unwrap();
    let r = b.post("/auth/logout", Some(&csrf), None).await;
    assert_eq!(r.status, 503);
    let r = b
        .post(
            "/api/v1/ui/device/decision",
            Some(&csrf),
            Some(json!({"user_code": auth["user_code"], "decision": "approve"})),
        )
        .await;
    assert_eq!(r.status, 503);
    c.batch_execute("ALTER TABLE audit_log_moved RENAME TO audit_log")
        .await
        .unwrap();

    assert_eq!(
        s.count("SELECT count(*) FROM sessions").await,
        1,
        "logout rolled back"
    );
    let status: String = c
        .query_one("SELECT status FROM device_codes", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(status, "pending", "approval rolled back");
    assert_eq!(b.post("/auth/logout", Some(&csrf), None).await.status, 204);
}
