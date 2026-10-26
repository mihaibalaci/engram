//! The authorization matrix (design §13.3 AC-28, AC-37): every row of
//! `engram_server::http::routes::MATRIX` (one per `ROUTES` entry, which the unit inventory
//! test enforces) is executed against a real server for each of the eleven principals:
//! admin, member, viewer, pending, disabled, no session, device token, revoked device,
//! expired device, an admin session with a bad CSRF token, and an admin session from a
//! foreign Origin.
//!
//! `Expect::Status(n)` must be exactly `n`. `Expect::Handler` means the request got past the
//! guard and the handler answered on its own terms (200, 204, 302, 400, 404, 409, 429 …):
//! never 401 or 403, and never a 5xx, so a handler that fails or panics fails its cell.
//! No route answers 501. Every session and every working device token is fresh per request,
//! so one row's logout, revoke or lockout never changes the principal of the next.

mod common;

use common::{TestServer, batch, intent, push, repo, ulid};
use engram_server::auth::{Role, UserStatus, csrf, sha256};
use engram_server::http::routes::{Expect, MATRIX, PRINCIPALS, Principal, ROUTES};
use serde_json::{Value, json};

struct Fixture {
    s: TestServer,
    admin: i64,
    member: i64,
    viewer: i64,
    pending: i64,
    disabled: i64,
    target_user: i64,
    target_device: i64,
    team: i64,
    repo: i64,
    intent: String,
    revoked_token: String,
    expired_token: String,
}

async fn fixture() -> Fixture {
    let s = TestServer::start("").await;
    let admin = s.user("admin", Role::Admin, UserStatus::Active).await;
    let member = s.user("member", Role::Member, UserStatus::Active).await;
    let viewer = s.user("viewer", Role::Viewer, UserStatus::Active).await;
    let pending = s.user("pending", Role::Member, UserStatus::Pending).await;
    let disabled = s.user("disabled", Role::Member, UserStatus::Disabled).await;
    let target_user = s.user("target", Role::Member, UserStatus::Active).await;
    let (target_device, target_token) = s.device(target_user, "target-laptop").await;
    let r = repo("root-matrix", "matrix");
    let it = ulid();
    let b = batch(
        vec![r.clone()],
        vec![intent(&r, &it, "t", s.now() - 5, s.now() - 5)],
    );
    assert_eq!(push(&s, &target_token, &b).await.status, 200);
    let repo_id = s.count("SELECT id FROM repos").await;
    let team = s.team("matrix-team", &[target_user]).await;
    let (revoked, revoked_token) = s.device(member, "revoked").await;
    let (expired, expired_token) = s.device(member, "expired").await;
    let c = s.sql().await;
    c.execute(
        "UPDATE devices SET revoked_at = $2 WHERE id = $1",
        &[&revoked, &s.now()],
    )
    .await
    .unwrap();
    c.execute(
        "UPDATE devices SET created_at = $2 WHERE id = $1",
        &[&expired, &(s.now() - 91 * 86_400 * 1_000_000)],
    )
    .await
    .unwrap();
    Fixture {
        s,
        admin,
        member,
        viewer,
        pending,
        disabled,
        target_user,
        target_device,
        team,
        repo: repo_id,
        intent: it,
        revoked_token,
        expired_token,
    }
}

impl Fixture {
    /// The concrete path for a route pattern.
    fn path(&self, pattern: &str) -> String {
        let mut p = pattern.replace("{file}", "app.js");
        p = p.replace("{user_code}", "BCDF-GHJK");
        p = p.replace("{uid}", &self.target_user.to_string());
        let id = if p.starts_with("/auth/oidc/") {
            "mock".to_owned()
        } else if p.starts_with("/api/v1/ui/intents/") {
            self.intent.clone()
        } else if p.starts_with("/api/v1/console/users/") {
            self.target_user.to_string()
        } else if p.contains("/devices/") {
            self.target_device.to_string()
        } else if p.starts_with("/api/v1/console/teams/") {
            self.team.to_string()
        } else if p.starts_with("/api/v1/console/repos/") {
            self.repo.to_string()
        } else {
            "1".to_owned()
        };
        p.replace("{id}", &id)
    }

    /// A body the handler accepts or refuses on its own terms.
    fn body(&self, method: &str, path: &str, n: usize) -> Option<Value> {
        if method != "POST" {
            return None;
        }
        Some(match path {
            "/api/v1/device/authorize" => json!({"device_name": "m", "client_version": "0.1.0"}),
            "/api/v1/device/token" => json!({"device_code": "x"}),
            "/api/v1/sync/push" => json!({}),
            "/api/v1/ui/device/decision" => {
                json!({"user_code": "BCDF-GHJK", "decision": "approve"})
            }
            p if p.ends_with("/role") => json!({"role": "member"}),
            "/api/v1/console/teams" => json!({"name": format!("created-{n}")}),
            p if p.ends_with("/rename") => json!({"name": format!("renamed-{n}")}),
            p if p.ends_with("/members") => json!({"user_id": self.target_user}),
            _ => return None,
        })
    }

    async fn session_for(&self, p: Principal) -> Option<String> {
        let uid = match p {
            Principal::Admin | Principal::BadCsrf | Principal::ForeignOrigin => self.admin,
            Principal::Member => self.member,
            Principal::Viewer => self.viewer,
            Principal::Pending => self.pending,
            Principal::Disabled => self.disabled,
            _ => return None,
        };
        Some(self.s.session(uid).await)
    }

    async fn bearer_for(&self, p: Principal) -> Option<String> {
        match p {
            Principal::Device => Some(self.s.device(self.member, "fresh").await.1),
            Principal::RevokedDevice => Some(self.revoked_token.clone()),
            Principal::ExpiredDevice => Some(self.expired_token.clone()),
            _ => None,
        }
    }
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn ac28_every_route_for_every_principal() {
    let f = fixture().await;
    let http = common::client(f.s.port);
    assert_eq!(MATRIX.len(), ROUTES.len());
    let mut failures = Vec::new();
    let mut checked = 0;
    for (n, row) in MATRIX.iter().enumerate() {
        let path = f.path(row.path);
        for (i, p) in PRINCIPALS.iter().enumerate() {
            let method = row.method.as_str();
            let url = f.s.url(&path);
            let mut req = if method == "POST" {
                http.post(&url)
            } else {
                http.get(&url)
            };
            let origin = if *p == Principal::ForeignOrigin {
                "http://evil.example".to_owned()
            } else {
                f.s.public.clone()
            };
            if method == "POST" {
                req = req.header("origin", origin);
            }
            if let Some(raw) = f.session_for(*p).await {
                req = req.header("cookie", format!("engram_session={raw}"));
                let token = if *p == Principal::BadCsrf {
                    "0".repeat(64)
                } else {
                    csrf::token(&raw)
                };
                req = req.header("x-engram-csrf", token);
            }
            if let Some(t) = f.bearer_for(*p).await {
                req = req.bearer_auth(t);
            }
            if let Some(b) = f.body(method, row.path, n * 100 + i) {
                req = req
                    .header("content-type", "application/json")
                    .body(b.to_string());
            }
            let resp = req.send().await.expect("request");
            let got = resp.status().as_u16();
            checked += 1;
            assert_ne!(got, 501, "{method} {} answered 501", row.path);
            let ok = match row.expect[i] {
                Expect::Status(want) => got == want,
                Expect::Handler => got != 401 && got != 403 && got < 500,
            };
            if !ok {
                failures.push(format!(
                    "{method} {} as {p:?}: got {got}, want {:?}",
                    row.path, row.expect[i]
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(checked, ROUTES.len() * PRINCIPALS.len());
    println!(
        "authorization matrix: {} routes x {} principals = {checked} requests, all as expected",
        ROUTES.len(),
        PRINCIPALS.len()
    );

    // A disabled user's session is deleted when presented to a session route (design §8.5).
    let c = f.s.sql().await;
    c.execute("DELETE FROM sessions WHERE user_id = $1", &[&f.disabled])
        .await
        .unwrap();
    let raw = f.s.session(f.disabled).await;
    let r = http
        .get(f.s.url("/api/v1/ui/timeline"))
        .header("cookie", format!("engram_session={raw}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(
        f.s.count(&format!(
            "SELECT count(*) FROM sessions WHERE user_id = {}",
            f.disabled
        ))
        .await,
        0
    );
    // A session hash is never accepted as a bearer, and a token never as a cookie.
    let token = f.s.device(f.member, "cross").await.1;
    let r = http
        .get(f.s.url("/api/v1/ui/me"))
        .header("cookie", format!("engram_session={token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let raw = f.s.session(f.member).await;
    let r = http
        .get(f.s.url("/api/v1/sync/status"))
        .bearer_auth(hex(&sha256(raw.as_bytes())))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

fn hex(b: &[u8]) -> String {
    engram_server::auth::hex(b)
}
