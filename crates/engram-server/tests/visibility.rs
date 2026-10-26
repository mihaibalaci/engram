//! Visibility (design §9.1, AC-29, R-ROLE-3, R-ROLE-4): users A and B in team T1, C in T2,
//! D in no team, and an admin. Each pushes an intent with a burst, a checkpoint, a restore
//! and a view summary in the same repository (repositories are not a boundary). Every
//! team-UI view is checked for every user, through HTTP against a real Postgres.

mod common;

use std::collections::BTreeSet;

use common::{
    Browser, TestServer, batch, burst, checkpoint, intent, push, repo, restore, ulid, view_summary,
};
use engram_server::auth::{Role, UserStatus};
use engram_wire::{Attribution, Gap, RestoreOp};
use serde_json::Value;

struct World {
    s: TestServer,
    ids: Vec<i64>,
    intents: Vec<String>,
    browsers: Vec<Browser>,
    tokens: Vec<String>,
}

const NAMES: [&str; 5] = ["alice", "bob", "carol", "dave", "root"];
const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const D: usize = 3;
const ADMIN: usize = 4;

async fn world() -> World {
    let s = TestServer::start("").await;
    let mut ids = Vec::new();
    for (i, n) in NAMES.iter().enumerate() {
        let role = if i == ADMIN {
            Role::Admin
        } else {
            Role::Member
        };
        ids.push(s.user(n, role, UserStatus::Active).await);
    }
    s.team("T1", &[ids[A], ids[B]]).await;
    s.team("T2", &[ids[C]]).await;
    let repo_d = repo("rootcommit-shared", "shared");
    let base = s.now() - 3_600 * 1_000_000;
    let mut intents = Vec::new();
    let mut tokens = Vec::new();
    for (i, n) in NAMES.iter().enumerate().take(4) {
        let (_, token) = s.device(ids[i], &format!("{n}-laptop")).await;
        // Each user's clone has its own client repo id; the key is shared.
        let mut r = repo_d.clone();
        r.repo_id = ulid();
        let at = base + i64::try_from(i).unwrap() * 60_000_000;
        let it = ulid();
        let events = vec![
            intent(&r, &it, &format!("{n}'s task"), at, at),
            burst(&r, &ulid(), Some(&it), Attribution::Declared, at + 1),
            checkpoint(&r, &ulid(), Some(&it), at + 2),
            restore(&r, &ulid(), RestoreOp::Restore, Some(&it), at + 3),
            view_summary(&r, &ulid(), at + 4, 10 + u32::try_from(i).unwrap()),
        ];
        let mut b = batch(vec![r.clone()], events);
        if i == A {
            b.gaps.push(Gap {
                repo_id: r.repo_id.clone(),
                count: 3,
                since: at - 1,
            });
        }
        let acks = common::acks(&push(&s, &token, &b).await);
        assert!(acks.iter().all(|a| a.2 == "accepted"), "{acks:?}");
        intents.push(it);
        tokens.push(token);
    }
    let mut browsers = Vec::new();
    for id in &ids {
        browsers.push(s.signed_in(*id).await);
    }
    World {
        s,
        ids,
        intents,
        browsers,
        tokens,
    }
}

async fn get(b: &mut Browser, path: &str) -> (u16, Value) {
    let r = b.get(path).await;
    let v = serde_json::from_str(&r.body).unwrap_or(Value::Null);
    (r.status, v)
}

/// The user ids on a timeline page.
fn users_of(page: &Value) -> BTreeSet<i64> {
    page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["user"]["id"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn ac29_each_view_for_each_user() {
    let mut w = world().await;
    let id = |i: usize| w.ids[i];
    let expect: [(usize, Vec<usize>); 5] = [
        (A, vec![A, B]),
        (B, vec![A, B]),
        (C, vec![C]),
        (D, vec![D]),
        (ADMIN, vec![A, B, C, D]),
    ];
    let ids = w.ids.clone();
    for (who, sees) in &expect {
        let want: BTreeSet<i64> = sees.iter().map(|i| ids[*i]).collect();
        let b = &mut w.browsers[*who];

        // Timeline.
        let (st, page) = get(b, "/api/v1/ui/timeline").await;
        assert_eq!(st, 200, "{page}");
        assert_eq!(users_of(&page), want, "timeline of {}", NAMES[*who]);
        // Intent, checkpoint and restore per visible user; the attributed burst and the view
        // summary are not timeline rows; A's gap marker is visible to A's viewers.
        let kinds: Vec<(&str, i64)> = page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["kind"].as_str().unwrap(),
                    r["user"]["id"].as_i64().unwrap(),
                )
            })
            .collect();
        let gaps = kinds.iter().filter(|k| k.0 == "gap").count();
        assert_eq!(
            gaps,
            usize::from(sees.contains(&A)),
            "gap rows for {}",
            NAMES[*who]
        );
        assert_eq!(kinds.len(), sees.len() * 3 + gaps, "{kinds:?}");
        assert!(
            !kinds
                .iter()
                .any(|k| k.0 == "burst" || k.0 == "view_summary")
        );

        // Intent detail: visible ones 200, the others 404 (not 403).
        for (j, it) in w.intents.iter().enumerate() {
            let (st, body) = get(b, &format!("/api/v1/ui/intents/{it}")).await;
            if sees.contains(&j) {
                assert_eq!(st, 200, "{} reads {}'s intent", NAMES[*who], NAMES[j]);
                assert_eq!(body["intent"]["user"]["id"], ids[j]);
                assert_eq!(body["bursts"].as_array().unwrap().len(), 1);
                assert_eq!(body["snapshots"].as_array().unwrap().len(), 1);
                assert_eq!(body["restores"].as_array().unwrap().len(), 1);
                assert!(body["restores"][0]["data"]["blast_computed_at"].is_i64());
            } else {
                assert_eq!(st, 404, "{} reads {}'s intent", NAMES[*who], NAMES[j]);
                assert_eq!(body["error"], "not_found");
            }
        }

        // Risky files: one shared repository; the latest summary among the visible pushers.
        let (st, risky) = get(b, "/api/v1/ui/risky-files").await;
        assert_eq!(st, 200);
        let repos = risky["repos"].as_array().unwrap();
        assert_eq!(repos.len(), 1, "{risky}");
        let latest = *sees.iter().max().unwrap();
        assert_eq!(
            repos[0]["user"]["id"], ids[latest],
            "risky files of {}",
            NAMES[*who]
        );
        assert!(
            repos[0]["data"]["rows"][0]["fix_commits"].is_null(),
            "null stays null"
        );

        // Filters: the visible users only; the repository (each sees some event in it).
        let (st, f) = get(b, "/api/v1/ui/filters").await;
        assert_eq!(st, 200);
        let fu: BTreeSet<i64> = f["users"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["id"].as_i64().unwrap())
            .collect();
        let mut want_users = want.clone();
        want_users.insert(ids[*who]);
        if *who == ADMIN {
            want_users = ids.iter().copied().collect();
        }
        assert_eq!(fu, want_users, "filter users of {}", NAMES[*who]);
        assert_eq!(f["repos"].as_array().unwrap().len(), 1);

        // Per-user activity through the user filter: a same-team user's events, and an
        // empty page (not an error) for someone invisible.
        for j in [A, B, C, D] {
            let (st, page) = get(b, &format!("/api/v1/ui/timeline?user={}", ids[j])).await;
            assert_eq!(st, 200);
            if sees.contains(&j) {
                assert_eq!(users_of(&page), BTreeSet::from([ids[j]]));
            } else {
                assert!(
                    page["rows"].as_array().unwrap().is_empty(),
                    "{} filtered to {}",
                    NAMES[*who],
                    NAMES[j]
                );
                assert!(page["next_cursor"].is_null());
            }
        }

        // My devices: only one's own.
        let (st, devs) = get(b, "/api/v1/ui/my/devices").await;
        assert_eq!(st, 200);
        let names: Vec<&str> = devs["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        if *who == ADMIN {
            assert!(names.is_empty());
        } else {
            assert_eq!(names, [format!("{}-laptop", NAMES[*who])]);
        }
    }

    // A user in no team who later joins T1 sees T1 at once (the rule is evaluated per query).
    w.s.team("T3", &[id(D), id(A)]).await;
    let (_, page) = get(&mut w.browsers[D], "/api/v1/ui/timeline").await;
    assert_eq!(users_of(&page), BTreeSet::from([id(A), id(D)]));
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn intent_detail_never_shows_another_users_rows_under_the_intent() {
    let mut w = world().await;
    // C pushes a burst, a snapshot and a restore naming A's intent id.
    let a_intent = w.intents[A].clone();
    let mut r = repo("rootcommit-shared", "shared");
    r.repo_id = ulid();
    let at = w.s.now() - 1_000_000;
    let b = batch(
        vec![r.clone()],
        vec![
            burst(&r, &ulid(), Some(&a_intent), Attribution::Declared, at),
            checkpoint(&r, &ulid(), Some(&a_intent), at),
            restore(&r, &ulid(), RestoreOp::Undo, Some(&a_intent), at),
        ],
    );
    let token = w.tokens[C].clone();
    let acks = common::acks(&push(&w.s, &token, &b).await);
    assert!(acks.iter().all(|a| a.2 == "accepted"));
    // The admin sees everything, and still only A's rows under A's intent.
    let (st, body) = get(
        &mut w.browsers[ADMIN],
        &format!("/api/v1/ui/intents/{a_intent}"),
    )
    .await;
    assert_eq!(st, 200);
    for k in ["bursts", "snapshots", "restores"] {
        assert_eq!(body[k].as_array().unwrap().len(), 1, "{k}: {body}");
    }
    // The intent's rollup counts A's burst only.
    let (_, page) = get(
        &mut w.browsers[ADMIN],
        &format!("/api/v1/ui/timeline?user={}", w.ids[A]),
    )
    .await;
    let row = page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "intent")
        .unwrap()
        .clone();
    assert_eq!(row["rollup"]["bursts"], 1);
    assert_eq!(row["rollup"]["files"], 1);
    assert_eq!(row["data"]["title"], "alice's task");
    assert!(
        row["data"].get("body").is_none(),
        "the timeline carries no prompt body"
    );
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn timeline_pages_by_keyset_and_filters_combine() {
    let mut w = world().await;
    let b = &mut w.browsers[ADMIN];
    // Walk everything two rows at a time: no duplicate, no gap, newest first.
    let (_, all) = get(b, "/api/v1/ui/timeline?limit=200").await;
    let all_rows = all["rows"].as_array().unwrap().clone();
    assert!(all["next_cursor"].is_null());
    assert_eq!(all_rows.len(), 4 * 3 + 1);
    let mut walked = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let url = match &cursor {
            Some(c) => format!("/api/v1/ui/timeline?limit=2&cursor={c}"),
            None => "/api/v1/ui/timeline?limit=2".to_owned(),
        };
        let (st, page) = get(b, &url).await;
        assert_eq!(st, 200, "{page}");
        walked.extend(page["rows"].as_array().unwrap().iter().cloned());
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_owned()),
            None => break,
        }
    }
    let key = |r: &Value| format!("{}:{}", r["kind"], r["id"]);
    assert_eq!(
        walked.iter().map(key).collect::<Vec<_>>(),
        all_rows.iter().map(key).collect::<Vec<_>>()
    );
    let times: Vec<i64> = walked
        .iter()
        .map(|r| r["occurred_at"].as_i64().unwrap())
        .collect();
    assert!(times.windows(2).all(|w| w[0] >= w[1]), "{times:?}");

    // from/to bound the rows; user and repo combine.
    let t_b = walked
        .iter()
        .find(|r| r["kind"] == "intent" && r["user"]["id"] == w.ids[B])
        .unwrap()["occurred_at"]
        .as_i64()
        .unwrap();
    let (_, page) = get(b, &format!("/api/v1/ui/timeline?from={t_b}&to={}", t_b + 3)).await;
    assert_eq!(users_of(&page), BTreeSet::from([w.ids[B]]));
    assert_eq!(page["rows"].as_array().unwrap().len(), 3);
    let repo_id = walked[0]["repo"]["id"].as_i64().unwrap();
    let (_, page) = get(
        b,
        &format!("/api/v1/ui/timeline?user={}&repo={repo_id}", w.ids[C]),
    )
    .await;
    assert_eq!(users_of(&page), BTreeSet::from([w.ids[C]]));
    let (_, page) = get(b, &format!("/api/v1/ui/timeline?repo={}", repo_id + 1000)).await;
    assert!(page["rows"].as_array().unwrap().is_empty());

    // The gap marker row.
    let gap = walked.iter().find(|r| r["kind"] == "gap").unwrap();
    assert_eq!(gap["gap"]["count"], 3);
    assert_eq!(gap["device"]["name"], "alice-laptop");
    assert_eq!(gap["repo"]["name"], "shared");

    // Bad parameters are 400 with the field named.
    for (q, field) in [
        ("limit=0", "limit"),
        ("limit=201", "limit"),
        ("cursor=garbage", "cursor"),
        ("user=-4", "user"),
        ("from=5", "from"),
        ("nope=1", "query"),
    ] {
        let (st, body) = get(b, &format!("/api/v1/ui/timeline?{q}")).await;
        assert_eq!((st, body["field"].as_str()), (400, Some(field)), "{q}");
    }
    let (st, _) = get(b, "/api/v1/ui/intents/not-a-ulid").await;
    assert_eq!(st, 400);
    let (st, _) = get(b, &format!("/api/v1/ui/intents/{}", ulid())).await;
    assert_eq!(st, 404);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn own_device_revoke_is_audited_and_scoped_to_the_owner() {
    let mut w = world().await;
    let (_, devs) = get(&mut w.browsers[A], "/api/v1/ui/my/devices").await;
    let a_dev = devs["devices"][0]["id"].as_i64().unwrap();
    // B cannot revoke A's device: 404, nothing changes.
    let csrf_b = w.browsers[B].csrf().await;
    let r = w.browsers[B]
        .post(
            &format!("/api/v1/ui/my/devices/{a_dev}/revoke"),
            Some(&csrf_b),
            None,
        )
        .await;
    assert_eq!(r.status, 404);
    assert_eq!(w.s.audit_count("device_revoked").await, 0);
    // A can, once; the second time changes nothing and writes nothing.
    let csrf_a = w.browsers[A].csrf().await;
    let path = format!("/api/v1/ui/my/devices/{a_dev}/revoke");
    let r = w.browsers[A].post(&path, Some(&csrf_a), None).await;
    assert_eq!((r.status, r.json()["changed"].as_bool()), (200, Some(true)));
    let r = w.browsers[A].post(&path, Some(&csrf_a), None).await;
    assert_eq!(
        (r.status, r.json()["changed"].as_bool()),
        (200, Some(false))
    );
    assert_eq!(w.s.audit_count("device_revoked").await, 1);
    let row = w
        .s
        .sql()
        .await
        .query_one(
            "SELECT actor_user_id, target_id, detail->>'by' FROM audit_log WHERE action = 'device_revoked'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, Option<i64>>(0), Some(w.ids[A]));
    assert_eq!(row.get::<_, Option<String>>(1), Some(a_dev.to_string()));
    assert_eq!(row.get::<_, Option<String>>(2).as_deref(), Some("owner"));
    // The revoked token no longer pushes.
    let token = w.tokens[A].clone();
    let st =
        w.s.machine()
            .get("/api/v1/sync/status", Some(&token))
            .await
            .status;
    assert_eq!(st, 401);
    // The list shows it revoked.
    let (_, devs) = get(&mut w.browsers[A], "/api/v1/ui/my/devices").await;
    assert!(devs["devices"][0]["revoked_at"].is_i64());
    assert!(devs["devices"][0].get("token_hash").is_none());
}
