//! AC-31b: `bootstrap_admins` creates the first admin only (design §8.4, threat model T34b).
//! With `bootstrap_admins = ["github-login:alice", "github-id:42"]`: the first login as
//! `github-id:42` becomes admin and `bootstrap_used` holds that spec; a later new identity
//! with login `alice` is `pending`; two concurrent first logins matching two specs give
//! exactly one admin; a used spec never matches again; the start-up warning appears once an
//! admin exists and names the spec forms only.

mod common;

use common::{Browser, TestServer};
use engram_server::db::provision::bootstrap_warning;
use engram_server::testing::mock_github::{GhUser, MockGithub};

const CLIENT: &str = "Iv1.bootstrap";
const SECRET: &str = "bootstrap-secret";

async fn setup(specs: &str) -> (TestServer, MockGithub) {
    let gh = MockGithub::start(CLIENT, SECRET).await;
    let cfg = format!(
        "[github]\nclient_id = \"{CLIENT}\"\nclient_secret = \"{SECRET}\"\noauth_base = \"{0}\"\napi_base = \"{0}\"\n\
         [provisioning]\nbootstrap_admins = [{specs}]\n",
        gh.base
    );
    (TestServer::start(&cfg).await, gh)
}

/// Run a login up to the callback URL (the identity is fixed at the mock's authorize step).
async fn callback_for(b: &mut Browser, gh: &MockGithub, u: GhUser) -> String {
    gh.set_next_user(u);
    let start = b.get("/auth/github/start").await;
    let at_gh = b.get(&start.location().unwrap()).await;
    at_gh.location().unwrap()
}

async fn login_as(s: &TestServer, gh: &MockGithub, u: GhUser) -> String {
    let mut b = s.browser();
    let cb = callback_for(&mut b, gh, u).await;
    b.get(&cb).await.location().unwrap()
}

async fn role_status(s: &TestServer, subject: &str) -> (String, String) {
    let r = s
        .sql()
        .await
        .query_one(
            "SELECT role, status FROM users WHERE subject = $1",
            &[&subject],
        )
        .await
        .unwrap();
    (r.get(0), r.get(1))
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn the_first_matching_login_becomes_admin_and_the_next_is_pending() {
    let (s, gh) = setup("\"github-login:alice\", \"github-id:42\"").await;
    let c = s.st.db.get().await.unwrap();
    assert_eq!(
        bootstrap_warning(&c, &s.st.cfg.provisioning).await.unwrap(),
        None,
        "no admin yet"
    );

    assert_eq!(login_as(&s, &gh, GhUser::new(42, "bob")).await, "/");
    assert_eq!(
        role_status(&s, "42").await,
        ("admin".into(), "active".into())
    );
    let used: Vec<String> = s
        .sql()
        .await
        .query("SELECT spec FROM bootstrap_used", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(used, ["github-id:42"]);
    assert_eq!(s.audit_count("bootstrap_admin").await, 1);
    let detail: serde_json::Value = s
        .sql()
        .await
        .query_one(
            "SELECT detail FROM audit_log WHERE action = 'login_success'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(detail["bootstrap_admin"], true);

    // A new identity whose login matches the other spec: an admin exists, so pending.
    assert_eq!(
        login_as(&s, &gh, GhUser::new(77, "alice")).await,
        "/pending"
    );
    assert_eq!(
        role_status(&s, "77").await,
        ("member".into(), "pending".into())
    );
    assert_eq!(s.audit_count("bootstrap_admin").await, 1);

    // The admin logging in again stays admin, and nothing new is bootstrapped.
    assert_eq!(login_as(&s, &gh, GhUser::new(42, "bob")).await, "/");
    assert_eq!(s.count("SELECT count(*) FROM bootstrap_used").await, 1);

    let w = bootstrap_warning(&c, &s.st.cfg.provisioning)
        .await
        .unwrap()
        .expect("warning");
    assert_eq!(
        w,
        "bootstrap_admins is ignored once an admin exists; remove it from server.toml (github-login:…, github-id:…)"
    );
    assert!(!w.contains("alice") && !w.contains("42"));
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn two_concurrent_first_logins_make_exactly_one_admin() {
    for _ in 0..3 {
        let (s, gh) = setup("\"github-login:alice\", \"github-id:42\"").await;
        let mut a = s.browser();
        let mut b = s.browser();
        let cb_a = callback_for(&mut a, &gh, GhUser::new(42, "bob")).await;
        let cb_b = callback_for(&mut b, &gh, GhUser::new(99, "alice")).await;
        let (ra, rb) = tokio::join!(a.get(&cb_a), b.get(&cb_b));
        let mut ends = [ra.location().unwrap(), rb.location().unwrap()];
        ends.sort();
        assert_eq!(ends, ["/".to_owned(), "/pending".to_owned()]);
        assert_eq!(
            s.count("SELECT count(*) FROM users WHERE role = 'admin'")
                .await,
            1
        );
        assert_eq!(s.count("SELECT count(*) FROM bootstrap_used").await, 1);
        assert_eq!(s.audit_count("bootstrap_admin").await, 1);
    }
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_used_spec_never_matches_again_and_a_disabled_admin_still_counts() {
    let (s, gh) = setup("\"github-login:alice\", \"github-id:5\"").await;
    assert_eq!(login_as(&s, &gh, GhUser::new(1, "alice")).await, "/");
    // A disabled admin is still an admin for the rule: id 5 does not bootstrap.
    s.sql()
        .await
        .execute(
            "UPDATE users SET status = 'disabled' WHERE subject = '1'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(login_as(&s, &gh, GhUser::new(5, "eve")).await, "/pending");
    // Every admin removed by hand: the used spec still does not match a new "alice".
    s.sql()
        .await
        .execute("UPDATE users SET role = 'member', status = 'active'", &[])
        .await
        .unwrap();
    assert_eq!(login_as(&s, &gh, GhUser::new(2, "alice")).await, "/pending");
    assert_eq!(
        role_status(&s, "2").await,
        ("member".into(), "pending".into())
    );
    // But the unused spec can still make the first admin of a database with none.
    s.sql()
        .await
        .execute("DELETE FROM sessions", &[])
        .await
        .unwrap();
    s.sql()
        .await
        .execute(
            "UPDATE users SET status = 'pending' WHERE subject = '5'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(login_as(&s, &gh, GhUser::new(5, "eve")).await, "/");
    assert_eq!(
        role_status(&s, "5").await,
        ("admin".into(), "active".into())
    );
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_disabled_account_cannot_sign_in() {
    let (s, gh) = setup("").await;
    assert_eq!(login_as(&s, &gh, GhUser::new(3, "carol")).await, "/pending");
    s.sql()
        .await
        .execute("UPDATE users SET status = 'disabled'", &[])
        .await
        .unwrap();
    s.sql()
        .await
        .execute("DELETE FROM sessions", &[])
        .await
        .unwrap();
    assert_eq!(
        login_as(&s, &gh, GhUser::new(3, "carol")).await,
        "/login?error=user_disabled"
    );
    assert_eq!(s.count("SELECT count(*) FROM sessions").await, 0);
    let row = s
        .sql()
        .await
        .query_one("SELECT actor_user_id, target_type, target_id FROM audit_log WHERE action = 'login_failure'", &[])
        .await
        .unwrap();
    assert_eq!(
        row.get::<_, Option<i64>>(0),
        None,
        "failed logins have no actor"
    );
    assert_eq!(
        row.get::<_, Option<String>>(1).as_deref(),
        Some("user"),
        "the disabled account is the target"
    );
    assert!(row.get::<_, Option<String>>(2).is_some());
}
