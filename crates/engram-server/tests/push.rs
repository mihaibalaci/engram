//! Push ingest through HTTP (design §7.7, §13.3): AC-17 idempotency (a snapshot-identical
//! re-push, newer and older intent versions, a second device of the same user), AC-30
//! impersonation (another user's keys are refused and nothing of theirs changes), the
//! repository-name rule, burst adoption, review LOW-5 (a burst of an intent the server does
//! not have is a timeline row until the intent arrives), disable/enable and demote/promote
//! keep one device, disabled repositories, gaps, device bookkeeping, server-side redaction,
//! and a database error that stores nothing.

mod common;

use common::{TestServer, acks, batch, burst, intent, push, repo, ulid};
use engram_server::auth::{Role, UserStatus};
use engram_wire::{Attribution, EventData, Gap};

async fn snapshot(s: &TestServer) -> Vec<(String, String, i64, i64, String, i64, String)> {
    s.sql()
        .await
        .query(
            "SELECT kind, id, user_id, version, body::text, received_at, COALESCE(timeline_kind, '-') FROM events ORDER BY kind, id",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5), r.get(6)))
        .collect()
}

async fn member(s: &TestServer, name: &str) -> (i64, String) {
    let uid = s.user(name, Role::Member, UserStatus::Active).await;
    let (_, token) = s.device(uid, &format!("{name}-laptop")).await;
    (uid, token)
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn ac17_ac30_idempotency_versions_and_impersonation() {
    let s = TestServer::start("").await;
    let (a, token_a) = member(&s, "alice").await;
    let (_, token_a2) = s.device(a, "alice-desktop").await;
    let (_, token_c) = member(&s, "carol").await;
    let now = s.now();
    let r = repo("root-commit-1", "alpha");
    let x = ulid();
    let b = batch(
        vec![r.clone()],
        vec![
            intent(&r, &x, "first", now - 10_000_000, now - 10_000_000),
            burst(
                &r,
                &ulid(),
                Some(&x),
                Attribution::Declared,
                now - 5_000_000,
            ),
            burst(
                &r,
                &ulid(),
                None,
                Attribution::Unattributed,
                now - 4_000_000,
            ),
        ],
    );
    let first = acks(&push(&s, &token_a, &b).await);
    assert!(first.iter().all(|a| a.2 == "accepted"), "{first:?}");
    let snap = snapshot(&s).await;
    assert_eq!(snap.len(), 3);
    assert!(
        snap.iter().all(|r| r.2 == a),
        "every row is the device's user"
    );

    // The same batch again, later: all duplicate, nothing changed (not even received_at).
    s.clock.advance_secs(30);
    let again = acks(&push(&s, &token_a, &b).await);
    assert!(again.iter().all(|a| a.2 == "duplicate"), "{again:?}");
    assert_eq!(snapshot(&s).await, snap);
    // A second device of the same user: duplicate too.
    let second = acks(&push(&s, &token_a2, &b).await);
    assert!(second.iter().all(|a| a.2 == "duplicate"), "{second:?}");
    assert_eq!(snapshot(&s).await, snap);

    // Intent versions: newer replaces, older never does.
    let t2 = now + 1_000_000;
    let t1 = now;
    let newer = batch(
        vec![r.clone()],
        vec![intent(&r, &x, "second", now - 10_000_000, t2)],
    );
    assert_eq!(acks(&push(&s, &token_a, &newer).await)[0].2, "accepted");
    let older = batch(
        vec![r.clone()],
        vec![intent(&r, &x, "stale", now - 10_000_000, t1)],
    );
    assert_eq!(acks(&push(&s, &token_a, &older).await)[0].2, "duplicate");
    let (title, version): (String, i64) = {
        let row = s
            .sql()
            .await
            .query_one(
                "SELECT body->>'title', version FROM events WHERE kind = 'intent' AND id = $1",
                &[&x],
            )
            .await
            .unwrap();
        (row.get(0), row.get(1))
    };
    assert_eq!((title.as_str(), version), ("second", t2));

    // AC-30: carol pushes alice's keys. Every event is refused, nothing of alice's changes.
    let snap = snapshot(&s).await;
    let mut hostile = b.clone();
    if let EventData::Intent(i) = &mut hostile.events[0].data {
        i.title = Some("hijacked".into());
        i.updated_at = now + 50_000_000;
    }
    let refused = acks(&push(&s, &token_c, &hostile).await);
    assert!(
        refused
            .iter()
            .all(|a| a.2 == "rejected" && a.3.as_deref() == Some("owned_by_other_user")),
        "{refused:?}"
    );
    assert_eq!(snapshot(&s).await, snap);
    // Carol's own new events land under carol, never under alice.
    let mine = batch(
        vec![r.clone()],
        vec![intent(&r, &ulid(), "carol's", now, now)],
    );
    assert_eq!(acks(&push(&s, &token_c, &mine).await)[0].2, "accepted");
    assert_eq!(
        s.count(&format!("SELECT count(*) FROM events WHERE user_id = {a}"))
            .await,
        3
    );
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn only_the_first_push_names_a_repository() {
    let s = TestServer::start("").await;
    let (_, ta) = member(&s, "a").await;
    let (b_uid, tb) = member(&s, "b").await;
    let now = s.now();
    let ra = repo("same-root", "alpha");
    assert_eq!(
        acks(
            &push(
                &s,
                &ta,
                &batch(vec![ra.clone()], vec![intent(&ra, &ulid(), "x", now, now)])
            )
            .await
        )[0]
        .2,
        "accepted"
    );
    let rb = repo("same-root", "renamed");
    let e = ulid();
    assert_eq!(
        acks(
            &push(
                &s,
                &tb,
                &batch(vec![rb.clone()], vec![intent(&rb, &e, "y", now, now)])
            )
            .await
        )[0]
        .2,
        "accepted"
    );
    let c = s.sql().await;
    let repos = c
        .query("SELECT display_name FROM repos", &[])
        .await
        .unwrap();
    assert_eq!(repos.len(), 1, "one repository by key");
    assert_eq!(repos[0].get::<_, String>(0), "alpha");
    let clone: String = c
        .query_one(
            "SELECT rc.display_name FROM repo_clones rc JOIN devices d ON d.id = rc.device_id WHERE d.user_id = $1",
            &[&b_uid],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(clone, "renamed");
    let shown: String = c
        .query_one("SELECT repo_display FROM events WHERE id = $1", &[&e])
        .await
        .unwrap()
        .get(0);
    assert_eq!(shown, "renamed");
}

async fn burst_row(s: &TestServer, id: &str) -> (Option<String>, Option<String>, String) {
    let row = s
        .sql()
        .await
        .query_one("SELECT intent_id, timeline_kind, body->>'attribution' FROM events WHERE kind = 'burst' AND id = $1", &[&id])
        .await
        .unwrap();
    (row.get(0), row.get(1), row.get(2))
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn burst_adoption_and_low5_bursts_of_unknown_intents() {
    let s = TestServer::start("").await;
    let (_, t) = member(&s, "a").await;
    let (_, tc) = member(&s, "c").await;
    let now = s.now();
    let r = repo("root", "repo");

    // Adoption: an unattributed burst is a timeline row; pushed again attributed to a known
    // intent, it leaves the timeline and sits under the intent.
    let i = ulid();
    let bx = ulid();
    let b1 = batch(
        vec![r.clone()],
        vec![
            intent(&r, &i, "i", now, now),
            burst(&r, &bx, None, Attribution::Unattributed, now),
        ],
    );
    let _ = acks(&push(&s, &t, &b1).await);
    assert_eq!(
        burst_row(&s, &bx).await,
        (None, Some("burst".into()), "none".into())
    );
    let adopted = batch(
        vec![r.clone()],
        vec![burst(&r, &bx, Some(&i), Attribution::AdapterWindow, now)],
    );
    assert_eq!(acks(&push(&s, &t, &adopted).await)[0].2, "accepted");
    assert_eq!(
        burst_row(&s, &bx).await,
        (Some(i.clone()), None, "adapter_window".into())
    );
    // Adopted once: pushing the unattributed version again changes nothing.
    assert_eq!(acks(&push(&s, &t, &b1).await)[1].2, "duplicate");
    assert_eq!(burst_row(&s, &bx).await.2, "adapter_window");

    // LOW-5: a burst of an intent the server does not have yet stays visible…
    let unknown = ulid();
    let by = ulid();
    let _ = acks(
        &push(
            &s,
            &t,
            &batch(
                vec![r.clone()],
                vec![burst(&r, &by, Some(&unknown), Attribution::Declared, now)],
            ),
        )
        .await,
    );
    assert_eq!(
        burst_row(&s, &by).await,
        (
            Some(unknown.clone()),
            Some("burst".into()),
            "declared".into()
        )
    );
    // …until the intent arrives, which moves it under the intent.
    let _ = acks(
        &push(
            &s,
            &t,
            &batch(
                vec![r.clone()],
                vec![intent(&r, &unknown, "late", now, now)],
            ),
        )
        .await,
    );
    assert_eq!(burst_row(&s, &by).await.1, None);

    // Another user's burst naming this user's intent is not hidden under it.
    let bz = ulid();
    let _ = acks(
        &push(
            &s,
            &tc,
            &batch(
                vec![r.clone()],
                vec![burst(&r, &bz, Some(&i), Attribution::Declared, now)],
            ),
        )
        .await,
    );
    assert_eq!(burst_row(&s, &bz).await.1.as_deref(), Some("burst"));

    // In one batch the burst may come first; the intent later in the batch adopts it.
    let j = ulid();
    let bw = ulid();
    let _ = acks(
        &push(
            &s,
            &t,
            &batch(
                vec![r.clone()],
                vec![
                    burst(&r, &bw, Some(&j), Attribution::Declared, now),
                    intent(&r, &j, "j", now, now),
                ],
            ),
        )
        .await,
    );
    assert_eq!(burst_row(&s, &bw).await.1, None);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn disable_enable_and_demote_promote_keep_one_device() {
    let s = TestServer::start("").await;
    let (uid, t) = member(&s, "a").await;
    let now = s.now();
    let r = repo("root", "repo");
    let m = s.machine();
    let one = || batch(vec![r.clone()], vec![intent(&r, &ulid(), "x", now, now)]);
    assert_eq!(push(&s, &t, &one()).await.status, 200);
    for (off, on) in [
        (
            "UPDATE users SET status = 'disabled' WHERE id = $1",
            "UPDATE users SET status = 'active' WHERE id = $1",
        ),
        (
            "UPDATE users SET role = 'viewer' WHERE id = $1",
            "UPDATE users SET role = 'member' WHERE id = $1",
        ),
    ] {
        s.sql().await.execute(off, &[&uid]).await.unwrap();
        assert_eq!(push(&s, &t, &one()).await.status, 403, "{off}");
        assert_eq!(
            m.get("/api/v1/sync/status", Some(&t)).await.status,
            403,
            "{off}"
        );
        s.sql().await.execute(on, &[&uid]).await.unwrap();
        assert_eq!(push(&s, &t, &one()).await.status, 200, "{on}");
        assert_eq!(m.get("/api/v1/sync/status", Some(&t)).await.status, 200);
    }
    assert_eq!(
        s.count(&format!(
            "SELECT count(*) FROM devices WHERE user_id = {uid}"
        ))
        .await,
        1
    );
    // A pending user's device is refused like a disabled one.
    s.sql()
        .await
        .execute("UPDATE users SET status = 'pending' WHERE id = $1", &[&uid])
        .await
        .unwrap();
    assert_eq!(push(&s, &t, &one()).await.status, 403);
    // A revoked device is 401 (log in again), not 403.
    s.sql()
        .await
        .execute("UPDATE users SET status = 'active' WHERE id = $1", &[&uid])
        .await
        .unwrap();
    s.sql()
        .await
        .execute("UPDATE devices SET revoked_at = 1", &[])
        .await
        .unwrap();
    assert_eq!(push(&s, &t, &one()).await.status, 401);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn disabled_repos_gaps_bookkeeping_and_redaction() {
    let s = TestServer::start("").await;
    let (_, t) = member(&s, "a").await;
    let now = s.now();
    let r = repo("root", "repo");
    let mut b = batch(vec![r.clone()], vec![intent(&r, &ulid(), "x", now, now)]);
    let secret = format!("ghp_{}", "Z".repeat(36));
    if let EventData::Intent(i) = &mut b.events[0].data {
        i.title = Some(format!("use {secret} to deploy"));
        i.body = Some(format!("password postgresql://u:hunter2@db/x and {secret}"));
    }
    b.gaps = vec![Gap {
        repo_id: r.repo_id.clone(),
        count: 7,
        since: now - 60_000_000,
    }];
    assert_eq!(acks(&push(&s, &t, &b).await)[0].2, "accepted");
    let c = s.sql().await;
    let body: String = c
        .query_one("SELECT body::text FROM events", &[])
        .await
        .unwrap()
        .get(0);
    assert!(
        !body.contains(&secret) && !body.contains("hunter2"),
        "{body}"
    );
    assert!(body.contains("[REDACTED:github-pat]"), "{body}");
    let gap = c
        .query_one("SELECT count, since FROM sync_gaps", &[])
        .await
        .unwrap();
    assert_eq!(
        (gap.get::<_, i64>(0), gap.get::<_, i64>(1)),
        (7, now - 60_000_000)
    );
    let dev = c
        .query_one(
            "SELECT last_used_at, last_ip, client_version FROM devices",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(dev.get::<_, Option<i64>>(0), Some(now));
    assert_eq!(
        dev.get::<_, Option<String>>(1).as_deref(),
        Some("127.0.0.1")
    );
    assert_eq!(dev.get::<_, Option<String>>(2).as_deref(), Some("0.1.0"));

    c.execute("UPDATE repos SET status = 'disabled'", &[])
        .await
        .unwrap();
    let a = acks(
        &push(
            &s,
            &t,
            &batch(vec![r.clone()], vec![intent(&r, &ulid(), "y", now, now)]),
        )
        .await,
    );
    assert_eq!(
        (a[0].2.as_str(), a[0].3.as_deref()),
        ("rejected", Some("repo_disabled"))
    );
    assert_eq!(s.count("SELECT count(*) FROM events").await, 1);
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn a_database_error_is_503_and_stores_nothing() {
    let s = TestServer::start("").await;
    let (_, t) = member(&s, "a").await;
    let now = s.now();
    let r = repo("root", "repo");
    let mut b = batch(vec![r.clone()], vec![intent(&r, &ulid(), "x", now, now)]);
    b.gaps = vec![Gap {
        repo_id: r.repo_id.clone(),
        count: 1,
        since: now,
    }];
    // Break the last statement of the transaction.
    s.sql()
        .await
        .execute("ALTER TABLE sync_gaps RENAME TO sync_gaps_moved", &[])
        .await
        .unwrap();
    let resp = push(&s, &t, &b).await;
    assert_eq!(resp.status, 503);
    assert_eq!(resp.header("retry-after").as_deref(), Some("5"));
    assert_eq!(s.count("SELECT count(*) FROM events").await, 0);
    assert_eq!(s.count("SELECT count(*) FROM repos").await, 0);
    s.sql()
        .await
        .execute("ALTER TABLE sync_gaps_moved RENAME TO sync_gaps", &[])
        .await
        .unwrap();
    assert_eq!(push(&s, &t, &b).await.status, 200);
}
