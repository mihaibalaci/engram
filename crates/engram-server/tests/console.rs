//! The management console (design §9.3, R-CON, AC-31): users, the last-admin rule
//! (including two concurrent demotions), devices, teams, repositories and the audit-log
//! list, through HTTP against a real Postgres.

mod common;

use common::{Browser, TestServer, acks, batch, intent, push, repo, ulid};
use engram_server::auth::{Role, UserStatus};
use serde_json::{Value, json};

async fn admin_browser(s: &TestServer, login: &str) -> (i64, Browser, String) {
    let id = s.user(login, Role::Admin, UserStatus::Active).await;
    let mut b = s.signed_in(id).await;
    let csrf = b.csrf().await;
    (id, b, csrf)
}

async fn post(b: &mut Browser, csrf: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let r = b.post(path, Some(csrf), body).await;
    let v = serde_json::from_str(&r.body).unwrap_or(Value::Null);
    (r.status, v)
}

async fn active_admins(s: &TestServer) -> i64 {
    s.count("SELECT count(*) FROM users WHERE role = 'admin' AND status = 'active'")
        .await
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn ac31_the_last_admin_cannot_be_demoted_or_disabled() {
    let s = TestServer::start("").await;
    let (root, mut b, csrf) = admin_browser(&s, "root").await;
    let path = |a: &str| format!("/api/v1/console/users/{root}/{a}");
    for (what, body) in [
        ("role", Some(json!({"role": "member"}))),
        ("role", Some(json!({"role": "viewer"}))),
        ("disable", None),
    ] {
        let (st, v) = post(&mut b, &csrf, &path(what), body).await;
        assert_eq!(
            (st, v["error"].as_str()),
            (409, Some("last_admin")),
            "{what}"
        );
    }
    assert_eq!(active_admins(&s).await, 1);
    assert_eq!(s.audit_count("user_role_changed").await, 0);
    assert_eq!(s.audit_count("user_disabled").await, 0);
    // A second admin makes the change possible; a no-op change writes nothing.
    let other = s.user("other", Role::Admin, UserStatus::Active).await;
    let (st, v) = post(&mut b, &csrf, &path("role"), Some(json!({"role": "admin"}))).await;
    assert_eq!((st, v["changed"].as_bool()), (200, Some(false)));
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/users/{other}/role"),
        Some(json!({"role": "member"})),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(active_admins(&s).await, 1);
    // A disabled admin does not count as an active one.
    let third = s.user("third", Role::Admin, UserStatus::Disabled).await;
    let (st, _) = post(&mut b, &csrf, &path("disable"), None).await;
    assert_eq!(st, 409);
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/users/{third}/enable"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = post(
        &mut b,
        &csrf,
        &path("role"),
        Some(json!({"role": "viewer"})),
    )
    .await;
    assert_eq!(st, 200, "root may step down now that third is active");
    assert_eq!(active_admins(&s).await, 1);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn ac31_concurrent_demotions_leave_one_admin() {
    let s = TestServer::start("").await;
    for round in 0..6 {
        let (x, mut bx, cx) = admin_browser(&s, &format!("x{round}")).await;
        let (y, mut by, cy) = admin_browser(&s, &format!("y{round}")).await;
        // Every earlier pair is demoted already, so x and y are the only active admins.
        assert_eq!(active_admins(&s).await, 2, "round {round}");
        let (disable_x, demote_y) = if round % 2 == 0 {
            ("role", "role")
        } else {
            ("disable", "role")
        };
        let body_x = (disable_x == "role").then(|| json!({"role": "member"}));
        let px = format!("/api/v1/console/users/{x}/{disable_x}");
        let py = format!("/api/v1/console/users/{y}/{demote_y}");
        // Hold the admin-row locks from outside, so both requests pass their guards (both
        // callers are active admins) and then queue on `FOR UPDATE`; release once both wait.
        let blocker = s.sql().await;
        blocker
            .batch_execute(
                "BEGIN; SELECT id FROM users WHERE role = 'admin' AND status = 'active' FOR UPDATE",
            )
            .await
            .unwrap();
        let release = async {
            let watch = s.sql().await;
            for _ in 0..200 {
                let waiting: i64 = watch
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                          WHERE datname = current_database() AND wait_event_type = 'Lock'",
                        &[],
                    )
                    .await
                    .unwrap()
                    .get(0);
                if waiting >= 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            blocker.batch_execute("COMMIT").await.unwrap();
        };
        // y demotes (or disables) x while x demotes y.
        let (rx, ry, ()) = tokio::join!(
            post(&mut by, &cy, &px, body_x),
            post(&mut bx, &cx, &py, Some(json!({"role": "viewer"}))),
            release,
        );
        let mut statuses = [rx.0, ry.0];
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 409], "round {round}: {rx:?} {ry:?}");
        let loser = if rx.0 == 409 { &rx.1 } else { &ry.1 };
        assert_eq!(loser["error"], "last_admin");
        assert_eq!(active_admins(&s).await, 1, "round {round}");
        // Make room for the next round: demote the survivor directly.
        s.sql()
            .await
            .execute(
                "UPDATE users SET role = 'member' WHERE role = 'admin' AND status = 'active'",
                &[],
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn users_approve_role_disable_enable_and_device_revoke() {
    let s = TestServer::start("").await;
    let (root, mut b, csrf) = admin_browser(&s, "root").await;
    let pending = s.user("newbie", Role::Member, UserStatus::Pending).await;
    let member = s.user("m", Role::Member, UserStatus::Active).await;
    let (dev, token) = s.device(member, "m-laptop").await;
    let mut m = s.signed_in(member).await;
    let r = repo("root-c", "console-repo");
    let ok_push = |label: &str| {
        batch(
            vec![r.clone()],
            vec![intent(&r, &ulid(), label, s.now() - 10, s.now() - 10)],
        )
    };
    assert_eq!(push(&s, &token, &ok_push("first")).await.status, 200);

    // List and detail.
    let users = b.get("/api/v1/console/users").await.json();
    let list = users["users"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    let m_row = list.iter().find(|u| u["id"] == member).unwrap();
    assert_eq!(m_row["device_count"], 1);
    assert!(m_row["last_push_at"].is_i64());
    assert_eq!(m_row["status"], "active");
    let detail = b
        .get(&format!("/api/v1/console/users/{member}"))
        .await
        .json();
    assert_eq!(detail["devices"][0]["name"], "m-laptop");
    assert!(detail["devices"][0].get("token_hash").is_none());
    assert_eq!(b.get("/api/v1/console/users/999999").await.status, 404);
    assert_eq!(b.get("/api/v1/console/users/abc").await.status, 400);

    // Approve.
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/users/{pending}/approve"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let (st, v) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/users/{pending}/approve"),
        None,
    )
    .await;
    assert_eq!((st, v["error"].as_str()), (409, Some("not_pending")));
    let (st, v) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/users/{pending}/enable"),
        None,
    )
    .await;
    assert_eq!(
        (st, v["changed"].as_bool()),
        (200, Some(false)),
        "active already"
    );

    // Bad role and bad bodies.
    for body in [
        json!({"role": "root"}),
        json!({"role": "member", "x": 1}),
        json!({}),
    ] {
        let (st, _) = post(
            &mut b,
            &csrf,
            &format!("/api/v1/console/users/{member}/role"),
            Some(body.clone()),
        )
        .await;
        assert_eq!(st, 400, "{body}");
    }
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/users/{member}/disable"),
        Some(json!({"why": 1})),
    )
    .await;
    assert_eq!(st, 400);

    // Demote to viewer: push 403, UI still readable; promote back: push 200.
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/users/{member}/role"),
        Some(json!({"role": "viewer"})),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(push(&s, &token, &ok_push("as viewer")).await.status, 403);
    assert_eq!(m.get("/api/v1/ui/timeline").await.status, 200);
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/users/{member}/role"),
        Some(json!({"role": "member"})),
    )
    .await;
    assert_eq!(st, 200);

    // Disable: the session is gone at once and the device gets 403; enable: it pushes again.
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/users/{member}/disable"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        s.count(&format!(
            "SELECT count(*) FROM sessions WHERE user_id = {member}"
        ))
        .await,
        0
    );
    assert_eq!(m.get("/api/v1/ui/timeline").await.status, 401);
    assert_eq!(push(&s, &token, &ok_push("disabled")).await.status, 403);
    assert_eq!(
        s.machine()
            .get("/api/v1/sync/status", Some(&token))
            .await
            .status,
        403
    );
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/users/{member}/enable"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(push(&s, &token, &ok_push("enabled")).await.status, 200);
    assert_eq!(
        s.count(&format!(
            "SELECT count(*) FROM devices WHERE user_id = {member}"
        ))
        .await,
        1
    );

    // Revoke the device: 401 from then on; twice changes nothing.
    let (st, v) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/devices/{dev}/revoke"),
        None,
    )
    .await;
    assert_eq!((st, v["changed"].as_bool()), (200, Some(true)));
    let (st, v) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/devices/{dev}/revoke"),
        None,
    )
    .await;
    assert_eq!((st, v["changed"].as_bool()), (200, Some(false)));
    assert_eq!(push(&s, &token, &ok_push("revoked")).await.status, 401);
    let (st, _) = post(&mut b, &csrf, "/api/v1/console/devices/424242/revoke", None).await;
    assert_eq!(st, 404);
    let revoked_by: Option<i64> = s
        .sql()
        .await
        .query_one("SELECT revoked_by FROM devices WHERE id = $1", &[&dev])
        .await
        .unwrap()
        .get(0);
    assert_eq!(revoked_by, Some(root));
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn repo_disable_makes_pushes_ack_repo_disabled() {
    let s = TestServer::start("").await;
    let (_, mut b, csrf) = admin_browser(&s, "root").await;
    let member = s.user("m", Role::Member, UserStatus::Active).await;
    let (_, token) = s.device(member, "m-laptop").await;
    let r = repo("root-r", "alpha");
    let one = || {
        batch(
            vec![r.clone()],
            vec![intent(&r, &ulid(), "t", s.now() - 10, s.now() - 10)],
        )
    };
    assert_eq!(acks(&push(&s, &token, &one()).await)[0].2, "accepted");
    let repos = b.get("/api/v1/console/repos").await.json();
    let row = &repos["repos"][0];
    assert_eq!(
        (
            row["name"].as_str(),
            row["pushers"].as_i64(),
            row["status"].as_str()
        ),
        (Some("alpha"), Some(1), Some("enabled"))
    );
    assert_eq!(row["short_key"].as_str().unwrap().len(), 12);
    let id = row["id"].as_i64().unwrap();

    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/repos/{id}/disable"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let a = acks(&push(&s, &token, &one()).await);
    assert_eq!(
        (a[0].2.as_str(), a[0].3.as_deref()),
        ("rejected", Some("repo_disabled"))
    );
    let (st, v) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/repos/{id}/disable"),
        None,
    )
    .await;
    assert_eq!((st, v["changed"].as_bool()), (200, Some(false)));
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/repos/{id}/enable"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(acks(&push(&s, &token, &one()).await)[0].2, "accepted");
    let (st, _) = post(&mut b, &csrf, "/api/v1/console/repos/9999/enable", None).await;
    assert_eq!(st, 404);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn teams_change_what_members_see() {
    let s = TestServer::start("").await;
    let (_, mut b, csrf) = admin_browser(&s, "root").await;
    let a = s.user("a", Role::Member, UserStatus::Active).await;
    let c = s.user("c", Role::Member, UserStatus::Active).await;
    let (_, tc) = s.device(c, "c-laptop").await;
    let r = repo("root-t", "beta");
    let b1 = batch(
        vec![r.clone()],
        vec![intent(&r, &ulid(), "c's work", s.now() - 10, s.now() - 10)],
    );
    assert_eq!(push(&s, &tc, &b1).await.status, 200);
    let mut ba = s.signed_in(a).await;
    let rows = |v: Value| v["rows"].as_array().unwrap().len();
    assert_eq!(rows(ba.get("/api/v1/ui/timeline").await.json()), 0);

    let (st, v) = post(
        &mut b,
        &csrf,
        "/api/v1/console/teams",
        Some(json!({"name": "  core  "})),
    )
    .await;
    assert_eq!(st, 200);
    let team = v["id"].as_i64().unwrap();
    let (st, v) = post(
        &mut b,
        &csrf,
        "/api/v1/console/teams",
        Some(json!({"name": "core"})),
    )
    .await;
    assert_eq!((st, v["error"].as_str()), (409, Some("name_taken")));
    for bad in [
        json!({"name": ""}),
        json!({"name": "x".repeat(65)}),
        json!({"name": "a\u{7}b"}),
        json!({"title": "x"}),
    ] {
        let (st, _) = post(&mut b, &csrf, "/api/v1/console/teams", Some(bad.clone())).await;
        assert_eq!(st, 400, "{bad}");
    }
    for u in [a, c] {
        let (st, v) = post(
            &mut b,
            &csrf,
            &format!("/api/v1/console/teams/{team}/members"),
            Some(json!({"user_id": u})),
        )
        .await;
        assert_eq!((st, v["changed"].as_bool()), (200, Some(true)));
    }
    let (st, v) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/teams/{team}/members"),
        Some(json!({"user_id": a})),
    )
    .await;
    assert_eq!((st, v["changed"].as_bool()), (200, Some(false)));
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/teams/{team}/members"),
        Some(json!({"user_id": 999_999})),
    )
    .await;
    assert_eq!(st, 404);
    assert_eq!(
        rows(ba.get("/api/v1/ui/timeline").await.json()),
        1,
        "a sees c through core"
    );

    let teams = b.get("/api/v1/console/teams").await.json();
    assert_eq!(teams["teams"][0]["name"], "core");
    assert_eq!(teams["teams"][0]["members"].as_array().unwrap().len(), 2);
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/teams/{team}/rename"),
        Some(json!({"name": "platform"})),
    )
    .await;
    assert_eq!(st, 200);
    let me = ba.get("/api/v1/ui/me").await.json();
    assert_eq!(me["teams"], json!(["platform"]));

    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/teams/{team}/members/{c}/remove"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(rows(ba.get("/api/v1/ui/timeline").await.json()), 0);
    let (st, v) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/teams/{team}/members/{c}/remove"),
        None,
    )
    .await;
    assert_eq!((st, v["changed"].as_bool()), (200, Some(false)));

    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/teams/{team}/delete"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = post(
        &mut b,
        &csrf,
        &format!("/api/v1/console/teams/{team}/delete"),
        None,
    )
    .await;
    assert_eq!(st, 404);
    assert_eq!(s.count("SELECT count(*) FROM team_members").await, 0);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn activity_is_unrestricted_and_the_audit_list_filters_and_pages() {
    let s = TestServer::start("").await;
    let (root, mut b, csrf) = admin_browser(&s, "root").await;
    let m = s.user("m", Role::Member, UserStatus::Active).await;
    let (_, tm) = s.device(m, "m-laptop").await;
    let r = repo("root-a", "gamma");
    assert_eq!(
        push(
            &s,
            &tm,
            &batch(
                vec![r.clone()],
                vec![intent(&r, &ulid(), "m's", s.now() - 10, s.now() - 10)]
            )
        )
        .await
        .status,
        200
    );
    let act = b.get("/api/v1/console/activity").await.json();
    assert_eq!(
        act["rows"].as_array().unwrap().len(),
        1,
        "root is in no team and still sees m"
    );
    assert_eq!(act["rows"][0]["user"]["id"], m);
    assert_eq!(
        b.get(&format!("/api/v1/console/activity?user={m}&limit=1"))
            .await
            .status,
        200
    );

    // Five team creations, then page through the audit list three at a time.
    for i in 0..5 {
        s.clock.advance_secs(1);
        let (st, _) = post(
            &mut b,
            &csrf,
            "/api/v1/console/teams",
            Some(json!({"name": format!("t{i}")})),
        )
        .await;
        assert_eq!(st, 200);
    }
    let first = b
        .get("/api/v1/console/audit?action=team_created&limit=3")
        .await
        .json();
    assert_eq!(first["rows"].as_array().unwrap().len(), 3);
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let second = b
        .get(&format!(
            "/api/v1/console/audit?action=team_created&limit=3&cursor={cursor}"
        ))
        .await
        .json();
    assert_eq!(second["rows"].as_array().unwrap().len(), 2);
    assert!(second["next_cursor"].is_null());
    let names: Vec<String> = first["rows"]
        .as_array()
        .unwrap()
        .iter()
        .chain(second["rows"].as_array().unwrap())
        .map(|r| r["detail"]["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["t4", "t3", "t2", "t1", "t0"]);
    assert_eq!(first["rows"][0]["actor"]["id"], root);
    assert_eq!(first["rows"][0]["ip"], "127.0.0.1");

    // Actor and time filters.
    let mine = b
        .get(&format!("/api/v1/console/audit?actor={root}&limit=200"))
        .await
        .json();
    assert!(
        mine["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["actor"]["id"] == root)
    );
    let t_mid = first["rows"][1]["at"].as_i64().unwrap();
    let ranged = b
        .get(&format!(
            "/api/v1/console/audit?action=team_created&from={t_mid}&to={t_mid}"
        ))
        .await
        .json();
    assert_eq!(ranged["rows"].as_array().unwrap().len(), 1);
    let starts = b
        .get("/api/v1/console/audit?action=server_start")
        .await
        .json();
    assert_eq!(starts["rows"].as_array().unwrap().len(), 1);
    assert!(starts["rows"][0]["actor"].is_null());
    for q in [
        "action=nope",
        "actor=0",
        "cursor=1",
        "limit=500",
        "from=9&to=1",
        "x=1",
    ] {
        assert_eq!(
            b.get(&format!("/api/v1/console/audit?{q}")).await.status,
            400,
            "{q}"
        );
    }
}
