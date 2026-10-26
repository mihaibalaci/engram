//! AC-35: run logins (OIDC and GitHub, and a failed one), the device flow and a push with
//! known secret values, capture **all** tracing output at `trace` (through the server's own
//! filter, `serve::env_filter`, the one `ENGRAM_SERVER_LOG` goes through, including the
//! `log` records of dependencies), and assert that none of the secrets appears in the logs
//! or in any audit row: client secrets, the database password, the session id, the CSRF
//! token, the login `state`, the PKCE verifier, the authorization codes, the GitHub access
//! token, the device code, the device token and a secret pasted into a prompt.
//!
//! One test per binary: the subscriber is process-global.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};

use common::{Browser, Options, TestServer, batch, intent, push, repo, ulid};
use engram_server::clock::TestClock;
use engram_server::testing::mock_github::{GhUser, MockGithub};
use engram_server::testing::mock_idp::MockIdp;
use engram_wire::EventData;
use serde_json::json;

const GH_SECRET: &str = "gh-secret-LEAKCHECK-4c1d";
const OIDC_SECRET: &str = "oidc-secret-LEAKCHECK-8e2f";

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

struct W(Arc<Mutex<Vec<u8>>>);

impl Write for W {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn query_param(url: &str, name: &str) -> String {
    let q = url.split_once('?').map_or("", |(_, q)| q);
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
        .unwrap_or_default()
}

/// Walk a login hop by hop, recording state, PKCE verifier and code.
async fn login(s: &TestServer, b: &mut Browser, start: &str, secrets: &mut Vec<String>) -> String {
    let r = b.get(start).await;
    secrets.push(
        b.cookies
            .get("engram_login")
            .cloned()
            .expect("login cookie"),
    );
    let v: String = s
        .sql()
        .await
        .query_one("SELECT pkce_verifier FROM login_flows", &[])
        .await
        .unwrap()
        .get(0);
    secrets.push(v);
    let at = b.get(&r.location().unwrap()).await;
    let cb = at.location().unwrap();
    secrets.push(query_param(&cb, "code"));
    let done = b.get(&cb).await;
    if let Some(sid) = b.session_cookie() {
        secrets.push(sid);
    }
    done.location().unwrap()
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn no_secret_reaches_the_logs_or_the_audit_rows() {
    let cap = Capture::default();
    let sink = cap.0.clone();
    tracing_subscriber::fmt()
        .with_env_filter(engram_server::serve::env_filter("trace"))
        .with_writer(move || W(sink.clone()))
        .with_ansi(false)
        .try_init()
        .expect("the only subscriber in this binary");

    let clock = Arc::new(TestClock::starting_now());
    let gh = MockGithub::start("Iv1.leak", GH_SECRET).await;
    let idp = MockIdp::start("engram-leak", OIDC_SECRET, clock.clone()).await;
    let s = TestServer::start_with(Options {
        extra: format!(
            "[github]\nclient_id = \"Iv1.leak\"\nclient_secret = \"{GH_SECRET}\"\noauth_base = \"{0}\"\napi_base = \"{0}\"\n\
             [[oidc]]\nid = \"mock\"\ndiscovery_url = \"{1}\"\nclient_id = \"engram-leak\"\nclient_secret = \"{OIDC_SECRET}\"\n\
             [provisioning]\nbootstrap_admins = [\"github-id:5\"]\nauto_approve_email_domains = [\"example.test\"]\n",
            gh.base,
            idp.discovery_url()
        ),
        clock: Some(clock),
        ..Options::default()
    })
    .await;

    let mut secrets: Vec<String> = vec![GH_SECRET.into(), OIDC_SECRET.into()];
    if let Some(p) = s.db.password() {
        secrets.push(p);
    }

    // GitHub login (the admin), an OIDC login, and a refused one.
    gh.set_next_user(GhUser::new(5, "admin"));
    let mut admin = s.browser();
    assert_eq!(
        login(&s, &mut admin, "/auth/github/start", &mut secrets).await,
        "/"
    );
    let mut o = s.browser();
    assert_eq!(
        login(
            &s,
            &mut o,
            "/auth/oidc/mock/start?return_to=/device",
            &mut secrets
        )
        .await,
        "/device"
    );
    let mut bad = s.browser();
    let r = bad.get("/auth/oidc/mock/start").await;
    secrets.push(bad.cookies.get("engram_login").cloned().unwrap());
    let cb = bad.get(&r.location().unwrap()).await.location().unwrap();
    secrets.push(query_param(&cb, "code"));
    let tampered = cb.replace(&query_param(&cb, "state"), &"f".repeat(64));
    assert_eq!(
        bad.get(&tampered).await.location().unwrap(),
        "/login?error=state_mismatch"
    );
    secrets.extend(gh.issued_tokens());

    // Device flow.
    let m = s.machine();
    let a = m
        .post(
            "/api/v1/device/authorize",
            None,
            &json!({"device_name": "leakbox", "client_version": "0.1.0"}).to_string(),
        )
        .await
        .json();
    let device_code = a["device_code"].as_str().unwrap().to_owned();
    let user_code = a["user_code"].as_str().unwrap().to_owned();
    secrets.push(device_code.clone());
    let csrf = admin.csrf().await;
    secrets.push(csrf.clone());
    assert_eq!(
        admin
            .get(&format!("/api/v1/ui/device/{user_code}"))
            .await
            .status,
        200
    );
    let r = admin
        .post(
            "/api/v1/ui/device/decision",
            Some(&csrf),
            Some(json!({"user_code": user_code, "decision": "approve"})),
        )
        .await;
    assert_eq!(r.status, 200);
    let t = m
        .post(
            "/api/v1/device/token",
            None,
            &json!({"device_code": device_code}).to_string(),
        )
        .await
        .json();
    let token = t["access_token"].as_str().unwrap().to_owned();
    secrets.push(token.clone());

    // A push whose prompt carries a secret, and one that is refused.
    let prompt_secret = format!("ghp_{}", "Q".repeat(36));
    secrets.push(prompt_secret.clone());
    let now = s.now();
    let rp = repo("leak-root", "leak");
    let mut b = batch(
        vec![rp.clone()],
        vec![intent(&rp, &ulid(), "deploy", now, now)],
    );
    if let EventData::Intent(i) = &mut b.events[0].data {
        i.body = Some(format!("token is {prompt_secret}"));
    }
    assert_eq!(push(&s, &token, &b).await.status, 200);
    let mut bad_batch = serde_json::to_value(&b).unwrap();
    bad_batch["events"][0]["data"]["title"] = json!(format!("{prompt_secret}\u{0}"));
    assert_eq!(
        m.post("/api/v1/sync/push", Some(&token), &bad_batch.to_string())
            .await
            .status,
        400
    );
    assert_eq!(
        m.post(
            "/api/v1/sync/push",
            Some(&format!("engd_{}", "0".repeat(64))),
            "{}"
        )
        .await
        .status,
        401
    );
    // Logout.
    let o_csrf = o.csrf().await;
    secrets.push(o_csrf.clone());
    assert_eq!(
        o.post("/auth/logout", Some(&o_csrf), None).await.status,
        204
    );

    let logs = String::from_utf8(cap.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("login"),
        "the capture works: {} bytes",
        logs.len()
    );
    assert!(
        logs.contains("engram_server::access"),
        "access log captured"
    );
    assert!(
        logs.lines().count() > 50,
        "trace-level output from the dependencies too"
    );
    let audit: String = s
        .sql()
        .await
        .query_one(
            "SELECT string_agg(row_to_json(a)::text, '\n') FROM audit_log a",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    secrets.retain(|x| x.len() >= 8);
    assert!(secrets.len() >= 15, "{} secrets checked", secrets.len());
    for secret in &secrets {
        assert!(
            !logs.contains(secret.as_str()),
            "a secret is in the logs: {}…",
            &secret[..6]
        );
        assert!(
            !audit.contains(secret.as_str()),
            "a secret is in the audit log: {}…",
            &secret[..6]
        );
    }
    // Query strings never reach the access log.
    assert!(!logs.contains("code="), "a query string was logged");
    assert!(!logs.contains(&user_code), "the user code was logged");
}
