//! AC-26: GitHub login against the mock GitHub. Success keyed on the numeric id; a renamed
//! login maps to the same user (and a new account holding an old login does not); the org
//! restriction is honoured; the GitHub access token is never stored.

mod common;

use common::{Browser, Resp, TestServer};
use engram_server::testing::mock_github::{GhUser, MockGithub};

const CLIENT: &str = "Iv1.testclient";
const SECRET: &str = "gh-client-secret-91b2";

async fn setup(extra_github: &str, extra: &str) -> (TestServer, MockGithub) {
    let gh = MockGithub::start(CLIENT, SECRET).await;
    let cfg = format!(
        "[github]\nclient_id = \"{CLIENT}\"\nclient_secret = \"{SECRET}\"\noauth_base = \"{0}\"\napi_base = \"{0}\"\n{extra_github}\n{extra}",
        gh.base
    );
    (TestServer::start(&cfg).await, gh)
}

async fn login(b: &mut Browser) -> (Resp, String) {
    let start = b.get("/auth/github/start").await;
    assert_eq!(start.status, 302, "{}", start.body);
    let authorize = start.location().unwrap();
    let at_gh = b.get(&authorize).await;
    assert_eq!(at_gh.status, 302, "{}", at_gh.body);
    (b.get(&at_gh.location().unwrap()).await, authorize)
}

async fn users(s: &TestServer) -> Vec<(i64, String, String, String)> {
    s.sql()
        .await
        .query(
            "SELECT id, issuer, subject, login FROM users ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect()
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn the_numeric_id_is_the_key_and_a_rename_keeps_the_account() {
    let (s, gh) = setup(
        "",
        "[provisioning]\nbootstrap_admins = [\"github-id:42\"]\n",
    )
    .await;
    gh.set_next_user(GhUser::new(42, "octo"));
    let mut b = s.browser();
    let (r, authorize) = login(&mut b).await;
    assert_eq!(r.location().unwrap(), "/", "{}", r.body);
    assert!(
        authorize.contains("scope=read%3Auser+user%3Aemail"),
        "{authorize}"
    );
    assert!(
        !authorize.contains("read%3Aorg"),
        "no org scope without an org rule: {authorize}"
    );
    assert!(
        authorize.contains("code_challenge_method=S256"),
        "{authorize}"
    );
    let u = users(&s).await;
    assert_eq!(u.len(), 1);
    assert_eq!(
        (u[0].1.as_str(), u[0].2.as_str(), u[0].3.as_str()),
        (gh.base.as_str(), "42", "octo")
    );
    let (role, status, email): (String, String, String) = {
        let row = s
            .sql()
            .await
            .query_one("SELECT role, status, email FROM users", &[])
            .await
            .unwrap();
        (row.get(0), row.get(1), row.get(2))
    };
    assert_eq!(
        (role.as_str(), status.as_str(), email.as_str()),
        ("admin", "active", "octo@users.example")
    );

    // Renamed on GitHub: same account, login refreshed.
    gh.set_next_user(GhUser::new(42, "octo-renamed"));
    let mut b = s.browser();
    let _ = login(&mut b).await;
    let u2 = users(&s).await;
    assert_eq!(u2.len(), 1);
    assert_eq!((u2[0].0, u2[0].3.as_str()), (u[0].0, "octo-renamed"));

    // Someone else registers the old login: a different account, pending.
    gh.set_next_user(GhUser::new(43, "octo"));
    let mut b = s.browser();
    let (r, _) = login(&mut b).await;
    assert_eq!(r.location().unwrap(), "/pending");
    let u3 = users(&s).await;
    assert_eq!(u3.len(), 2);
    assert_eq!(u3[1].2, "43");
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn the_org_restriction_is_checked_at_every_login() {
    let (s, gh) = setup("allowed_orgs = [\"acme\"]", "").await;
    // Not a member.
    gh.set_next_user(GhUser::new(7, "outsider"));
    let mut b = s.browser();
    let (r, authorize) = login(&mut b).await;
    assert!(authorize.contains("read%3Aorg"), "{authorize}");
    assert_eq!(r.location().unwrap(), "/login?error=org_not_allowed");
    assert_eq!(s.count("SELECT count(*) FROM sessions").await, 0);
    assert_eq!(
        s.count("SELECT count(*) FROM users").await,
        0,
        "no account for a refused login"
    );
    // An invitation that is still pending does not count.
    let mut u = GhUser::new(8, "invited");
    u.orgs = vec![("acme".into(), "pending".into())];
    gh.set_next_user(u);
    let mut b = s.browser();
    assert_eq!(
        login(&mut b).await.0.location().unwrap(),
        "/login?error=org_not_allowed"
    );
    // An active member of another org neither.
    let mut u = GhUser::new(9, "elsewhere");
    u.orgs = vec![("other".into(), "active".into())];
    gh.set_next_user(u);
    let mut b = s.browser();
    assert_eq!(
        login(&mut b).await.0.location().unwrap(),
        "/login?error=org_not_allowed"
    );
    // An active member gets in (pending: no auto-approve rule).
    let mut u = GhUser::new(10, "member");
    u.orgs = vec![("acme".into(), "active".into())];
    gh.set_next_user(u);
    let mut b = s.browser();
    assert_eq!(login(&mut b).await.0.location().unwrap(), "/pending");
    let reasons: Vec<String> = s
        .sql()
        .await
        .query(
            "SELECT detail->>'reason' FROM audit_log WHERE action = 'login_failure'",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(reasons, ["org_not_allowed"; 3]);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn an_active_org_membership_can_auto_approve() {
    let (s, gh) = setup(
        "",
        "[provisioning]\nauto_approve_github_orgs = [\"acme\"]\nauto_approve_role = \"viewer\"\n",
    )
    .await;
    let mut u = GhUser::new(11, "acmer");
    u.orgs = vec![("acme".into(), "active".into())];
    gh.set_next_user(u);
    let mut b = s.browser();
    let (r, authorize) = login(&mut b).await;
    assert!(authorize.contains("read%3Aorg"));
    assert_eq!(r.location().unwrap(), "/");
    let row = s
        .sql()
        .await
        .query_one("SELECT role, status FROM users", &[])
        .await
        .unwrap();
    assert_eq!(
        (row.get::<_, String>(0), row.get::<_, String>(1)),
        ("viewer".into(), "active".into())
    );
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn the_github_access_token_is_never_stored() {
    let (s, gh) = setup("", "").await;
    for (id, login_name) in [(20, "a"), (21, "b")] {
        gh.set_next_user(GhUser::new(id, login_name));
        let mut b = s.browser();
        let _ = login(&mut b).await;
    }
    let tokens = gh.issued_tokens();
    assert_eq!(tokens.len(), 2);
    let c = s.sql().await;
    let dump: Vec<String> = c
        .query(
            "SELECT row_to_json(t)::text FROM (SELECT * FROM users) t
             UNION ALL SELECT row_to_json(t)::text FROM (SELECT * FROM audit_log) t
             UNION ALL SELECT row_to_json(t)::text FROM (SELECT encode(id_hash, 'hex') AS h, ip, user_agent FROM sessions) t
             UNION ALL SELECT row_to_json(t)::text FROM (SELECT provider, return_to FROM login_flows) t",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    for t in &tokens {
        assert!(
            dump.iter().all(|row| !row.contains(t.as_str())),
            "token stored: {t}"
        );
    }
    assert!(dump.iter().all(|row| !row.contains(SECRET)));
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_refused_code_exchange_is_a_login_failure() {
    let (s, _gh) = setup("", "").await;
    let mut b = s.browser();
    let start = b.get("/auth/github/start").await;
    let at_gh = b.get(&start.location().unwrap()).await;
    let cb = at_gh.location().unwrap();
    let (head, tail) = cb.split_once("code=").unwrap();
    let (_, rest) = tail.split_once('&').unwrap();
    let r = b.get(&format!("{head}code=not-a-code&{rest}")).await;
    assert_eq!(r.location().unwrap(), "/login?error=code_exchange");
    assert_eq!(s.count("SELECT count(*) FROM sessions").await, 0);
    assert_eq!(s.audit_count("login_failure").await, 1);
}
