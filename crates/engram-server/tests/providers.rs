//! Both sign-in providers at once: the login page shows one button per configured provider
//! and none for an unconfigured one, each provider's flow works next to the other's, and the
//! same person signing in through GitHub and through OIDC gets two separate accounts (the
//! identity key is (provider, issuer, subject); accounts are never linked by email).

mod common;

use std::sync::Arc;

use common::{Browser, Options, TestServer};
use engram_server::clock::TestClock;
use engram_server::testing::mock_github::{GhUser, MockGithub};
use engram_server::testing::mock_idp::{MockIdp, MockUser};

const GH_CLIENT: &str = "Iv1.providers";
const GH_SECRET: &str = "gh-providers-secret-3c1d";
const OIDC_CLIENT: &str = "engram-providers";
const OIDC_SECRET: &str = "oidc-providers-secret-8e2f";

fn github_toml(base: &str) -> String {
    format!(
        "[github]\nclient_id = \"{GH_CLIENT}\"\nclient_secret = \"{GH_SECRET}\"\noauth_base = \"{base}\"\napi_base = \"{base}\"\n"
    )
}

fn oidc_toml(discovery_url: &str) -> String {
    format!(
        "[[oidc]]\nid = \"corp\"\ndisplay_name = \"Company SSO\"\ndiscovery_url = \"{discovery_url}\"\nclient_id = \"{OIDC_CLIENT}\"\nclient_secret = \"{OIDC_SECRET}\"\n"
    )
}

/// Nothing listens there: the login page and a 404 need no provider.
const NOWHERE: &str = "http://127.0.0.1:9";

async fn login_page(s: &TestServer) -> String {
    let page = s.browser().get("/login").await;
    assert_eq!(page.status, 200, "{}", page.body);
    page.body
}

async fn sign_in(b: &mut Browser, start: &str) -> String {
    let r = b.get(start).await;
    assert_eq!(r.status, 302, "{start}: {}", r.body);
    let at_provider = b.get(&r.location().unwrap()).await;
    assert_eq!(at_provider.status, 302, "{start}: {}", at_provider.body);
    let done = b.get(&at_provider.location().unwrap()).await;
    assert_eq!(done.status, 302, "{start}: {}", done.body);
    done.location().unwrap()
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn the_login_page_has_one_button_per_configured_provider() {
    let oidc_nowhere = format!("{NOWHERE}/realm/.well-known/openid-configuration");
    let github = "href=\"/auth/github/start\">Sign in with GitHub</a>";
    let corp = "href=\"/auth/oidc/corp/start\">Sign in with Company SSO</a>";

    // Both: two buttons, GitHub first.
    let s = TestServer::start(&format!(
        "{}{}",
        github_toml(NOWHERE),
        oidc_toml(&oidc_nowhere)
    ))
    .await;
    let body = login_page(&s).await;
    let (g, c) = (body.find(github), body.find(corp));
    assert!(g.is_some() && c.is_some(), "{body}");
    assert!(g < c, "{body}");
    assert_eq!(body.matches("Sign in with ").count(), 2, "{body}");
    assert!(!body.contains("No sign-in provider"), "{body}");
    assert_eq!(s.browser().get("/auth/oidc/other/start").await.status, 404);
    drop(s);

    // GitHub only: no OIDC button, and the OIDC routes are 404.
    let s = TestServer::start(&github_toml(NOWHERE)).await;
    let body = login_page(&s).await;
    assert!(body.contains(github), "{body}");
    assert!(!body.contains("/auth/oidc/"), "{body}");
    assert_eq!(body.matches("Sign in with ").count(), 1, "{body}");
    assert_eq!(s.browser().get("/auth/oidc/corp/start").await.status, 404);
    drop(s);

    // OIDC only: no GitHub button, and the GitHub routes are 404.
    let s = TestServer::start(&oidc_toml(&oidc_nowhere)).await;
    let body = login_page(&s).await;
    assert!(body.contains(corp), "{body}");
    assert!(!body.contains("/auth/github/"), "{body}");
    assert_eq!(body.matches("Sign in with ").count(), 1, "{body}");
    assert_eq!(s.browser().get("/auth/github/start").await.status, 404);
    drop(s);

    // Neither.
    let s = TestServer::start("").await;
    let body = login_page(&s).await;
    assert!(
        body.contains("No sign-in provider is configured."),
        "{body}"
    );
    assert!(!body.contains("Sign in with "), "{body}");
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn the_same_person_through_github_and_oidc_gets_two_accounts() {
    let clock = Arc::new(TestClock::starting_now());
    let gh = MockGithub::start(GH_CLIENT, GH_SECRET).await;
    let idp = MockIdp::start(OIDC_CLIENT, OIDC_SECRET, clock.clone()).await;
    let s = TestServer::start_with(Options {
        extra: format!(
            "{}{}[provisioning]\nbootstrap_admins = [\"github-id:7\"]\n",
            github_toml(&gh.base),
            oidc_toml(&idp.discovery_url())
        ),
        clock: Some(clock),
        ..Options::default()
    })
    .await;

    // Alice through GitHub: the bootstrap admin.
    let mut u = GhUser::new(7, "alice");
    u.emails = vec![("alice@example.test".into(), true, true)];
    gh.set_next_user(u);
    let mut b = s.browser();
    assert_eq!(sign_in(&mut b, "/auth/github/start").await, "/");

    // Alice again through company SSO, same verified email: a second, pending account.
    let mut u = MockUser::new("alice-sub");
    u.email = Some("alice@example.test".into());
    idp.set_next_user(u);
    let mut b = s.browser();
    assert_eq!(sign_in(&mut b, "/auth/oidc/corp/start").await, "/pending");

    let rows: Vec<(String, String, String, String)> = s
        .sql()
        .await
        .query(
            "SELECT provider, email, role, status FROM users ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    let row = |p: &str, role: &str, st: &str| {
        (
            p.to_owned(),
            "alice@example.test".to_owned(),
            role.to_owned(),
            st.to_owned(),
        )
    };
    assert_eq!(
        rows,
        [
            row("github", "admin", "active"),
            row("oidc:corp", "member", "pending"),
        ]
    );
    assert_eq!(s.audit_count("login_success").await, 2);
}
