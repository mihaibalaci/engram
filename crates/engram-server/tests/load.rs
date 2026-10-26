//! R-SRV-7.5 load test (design §13.3): 200-event push p95 and timeline p95 over 1 M seeded
//! events. The only test in this file, always run by its exact name:
//!
//!     ENGRAM_TEST_DATABASE_URL=postgres://…/engram_load_<ts> \
//!         <target/debug/deps/load-<hash>> --ignored --exact r_srv_7_5_load --nocapture
//!
//! Unlike the other suites it does not create a database: it uses the one named in
//! `ENGRAM_TEST_DATABASE_URL` as given, migrates it, seeds it and leaves dropping it to the
//! caller. It refuses to run unless that name starts with `engram_load_` or `engram_test_`,
//! which keeps it out of a live `engram` database. `ENGRAM_LOAD_EVENTS` sets the seeded event
//! count (default 1 000 000), so a small run can size the database before the full one.
//!
//! The targets are "under 500 ms" for a push and "under 300 ms" for a timeline page, both
//! p95 on the test host. The filter lists (drawn before every timeline) and the risky-files
//! page are measured too and reported against the timeline's 300 ms. The test reports both against the targets and fails only if the
//! seeding or a request fails: latency measured from another machine (through a tunnel, for
//! example) includes the network and is reported, not judged.

mod common;

use std::time::{Duration, Instant};

use common::{Options, TestDb, TestServer, batch, burst, intent, push, repo, ulid};
use engram_server::auth::{Role, UserStatus};
use engram_wire::Attribution;

const USERS: i64 = 500;
const TEAM_SIZE: i64 = 10;
const REPOS: i64 = 50;
const CHUNK: i64 = 100_000;
const PUSHES: usize = 40;
const TIMELINE_REQUESTS: usize = 25;

fn p95(mut v: Vec<Duration>) -> Duration {
    v.sort_unstable();
    let i = ((v.len() as f64) * 0.95).ceil() as usize;
    v[i.saturating_sub(1).min(v.len() - 1)]
}

fn p50(mut v: Vec<Duration>) -> Duration {
    v.sort_unstable();
    v[v.len() / 2]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

/// Users, teams of ten, one device each, repositories, then `n` events in chunks: per block
/// of 20, 6 intents, 10 bursts (half attributed to the block's first intent, so they are
/// not timeline rows), 2 checkpoints, 1 restore and 1 view summary, one second apart.
async fn seed(s: &TestServer, n: i64) {
    let c = s.sql().await;
    let now = s.now();
    c.batch_execute(&format!(
        "INSERT INTO users (provider, issuer, subject, login, role, status, created_at)
           SELECT 'github', 'https://github.com', 'load-' || i, 'load-' || i, 'member', 'active', {now}
             FROM generate_series(1, {USERS}) i;
         INSERT INTO teams (name, created_at)
           SELECT 'load-team-' || t, {now} FROM generate_series(1, {USERS} / {TEAM_SIZE}) t;
         INSERT INTO team_members (team_id, user_id)
           SELECT t.id, u.id FROM users u JOIN teams t
             ON t.name = 'load-team-' || (1 + (substr(u.subject, 6)::int - 1) / {TEAM_SIZE})
            WHERE u.subject LIKE 'load-%';
         INSERT INTO devices (user_id, name, token_hash, created_at, last_used_at)
           SELECT id, 'load-laptop', sha256(('load-token-' || id)::bytea), {now}, {now}
             FROM users WHERE subject LIKE 'load-%';
         INSERT INTO repos (repo_key, display_name, first_push_at, last_push_at)
           SELECT rpad('load' || r, 43, 'x'), 'load-repo-' || r, {now}, {now}
             FROM generate_series(1, {REPOS}) r;
         CREATE TEMP TABLE load_users AS
           SELECT row_number() OVER (ORDER BY u.id) - 1 AS ix, u.id AS user_id, d.id AS device_id
             FROM users u JOIN devices d ON d.user_id = u.id WHERE u.subject LIKE 'load-%';
         CREATE TEMP TABLE load_repos AS
           SELECT row_number() OVER (ORDER BY id) - 1 AS ix, id AS repo_id, display_name FROM repos;
         -- The clone each device pushes from: the events below put user ix u in repo u % REPOS.
         INSERT INTO repo_clones (device_id, client_repo_id, repo_id, display_name)
           SELECT u.device_id, 'load-clone-' || u.ix, r.repo_id, r.display_name
             FROM load_users u JOIN load_repos r ON r.ix = u.ix % {REPOS};"
    ))
    .await
    .expect("seed users, teams, devices, repos");
    let start = now - n * 1_000_000 - 60_000_000;
    let mut done = 0;
    let t0 = Instant::now();
    while done < n {
        let hi = (done + CHUNK).min(n);
        c.batch_execute(&format!(
            "INSERT INTO events (kind, id, user_id, device_id, repo_id, repo_display, intent_id, timeline_kind,
                                 occurred_at, received_at, version, body)
             SELECT x.kind, lpad(x.g::text, 26, '0'), u.user_id, u.device_id, r.repo_id, r.display_name,
                    x.intent_id, x.timeline_kind, x.at, x.at, CASE WHEN x.kind = 'intent' THEN x.at ELSE 0 END,
                    CASE x.kind
                      WHEN 'intent' THEN jsonb_build_object(
                        'title', 'load intent ' || x.g, 'body', repeat('prompt text ', 25), 'body_truncated', false,
                        'prompt_withheld', false, 'source', 'mcp', 'status', 'closed', 'outcome', 'success',
                        'confidence', 90, 'adapter', 'claude_code', 'agent', 'claude', 'model', null,
                        'started_at', x.at, 'ended_at', x.at, 'updated_at', x.at, 'before_snapshot_id', null)
                      WHEN 'burst' THEN jsonb_build_object(
                        'intent_id', x.intent_id, 'snapshot_id', null, 'before_snapshot_id', null,
                        'attribution', CASE WHEN x.intent_id IS NULL THEN 'none' ELSE 'declared' END,
                        'attribution_confidence', 80, 'close_reason', 'quiet', 'opened_at', x.at, 'closed_at', x.at,
                        'file_change_count', 3, 'event_count', 5, 'files_truncated', false,
                        'files', jsonb_build_array(
                          jsonb_build_object('path', 'src/mod' || (x.g % 97) || '.rs', 'change_kind', 'modify', 'origin', 'fs_write', 'tracked', true),
                          jsonb_build_object('path', 'src/lib.rs', 'change_kind', 'modify', 'origin', 'fs_write', 'tracked', true),
                          jsonb_build_object('path', 'tests/t' || (x.g % 13) || '.rs', 'change_kind', 'add', 'origin', 'fs_write', 'tracked', true)))
                      WHEN 'snapshot' THEN jsonb_build_object(
                        'snapshot_kind', 'checkpoint', 'fidelity', 'full', 'file_count', 120, 'omission_count', 0,
                        'capture_ms', 4, 'created_at', x.at, 'intent_id', x.intent_id, 'label', 'checkpoint ' || x.g,
                        'label_withheld', false)
                      WHEN 'restore' THEN jsonb_build_object(
                        'op', 'restore', 'scope', 'paths', 'requested_by', 'cli', 'state', 'applied',
                        'target_snapshot_id', null, 'pre_restore_snapshot_id', null, 'undoes_restore_id', null,
                        'intent_id', x.intent_id, 'ops_total', 2, 'ops_applied', 2, 'started_at', x.at, 'finished_at', x.at,
                        'paths', jsonb_build_array('src/lib.rs', 'src/main.rs'), 'paths_truncated', false,
                        'blast_radius', jsonb_build_array(jsonb_build_object('path', 'src/api.rs', 'basis', 'import', 'risk', 'high')),
                        'blast_truncated', false, 'blast_computed_at', x.at, 'blast_unavailable', false)
                      ELSE jsonb_build_object(
                        'computed_at', x.at, 'window_days', 90, 'history_measured', true, 'rows_truncated', false,
                        'rows', jsonb_build_array(jsonb_build_object('path', 'src/hot.rs', 'churn_commits', 30,
                          'dependents', 4, 'cochange_fanout', 3, 'engram_bursts', 2, 'fix_commits', null, 'rank', 360.0, 'score', 70)))
                    END
               FROM (
                 SELECT g, {start} + g * 1000000 AS at,
                        CASE WHEN g % 20 < 6 THEN 'intent' WHEN g % 20 < 16 THEN 'burst'
                             WHEN g % 20 < 18 THEN 'snapshot' WHEN g % 20 = 18 THEN 'restore' ELSE 'view_summary' END AS kind,
                        CASE WHEN g % 20 BETWEEN 6 AND 10 OR g % 20 BETWEEN 16 AND 18
                             THEN lpad((g - g % 20)::text, 26, '0') END AS intent_id,
                        CASE WHEN g % 20 < 6 THEN 'intent'
                             WHEN g % 20 BETWEEN 11 AND 15 THEN 'burst'
                             WHEN g % 20 IN (16, 17) THEN 'checkpoint'
                             WHEN g % 20 = 18 THEN 'restore' END AS timeline_kind
                   FROM generate_series({done}::bigint, {hi}::bigint - 1) g) x
               JOIN load_users u ON u.ix = (x.g / 20) % {USERS}
               JOIN load_repos r ON r.ix = (x.g / 20) % {REPOS}"
        ))
        .await
        .expect("seed events");
        done = hi;
        println!(
            "seeded {done} / {n} events ({:.0} s)",
            t0.elapsed().as_secs_f64()
        );
    }
    c.batch_execute("ANALYZE").await.expect("ANALYZE");
    let (db_size, events_size): (i64, i64) = {
        let r = c
            .query_one(
                "SELECT pg_database_size(current_database()), pg_total_relation_size('events')",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1))
    };
    println!(
        "seeded {n} events in {:.0} s; database {:.1} MiB, events with indexes {:.1} MiB ({:.0} bytes/event)",
        t0.elapsed().as_secs_f64(),
        db_size as f64 / 1_048_576.0,
        events_size as f64 / 1_048_576.0,
        events_size as f64 / n.max(1) as f64
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "R-SRV-7.5 load test: run by exact name against an engram_load_<ts> database (design §13.3)"]
async fn r_srv_7_5_load() {
    let db = TestDb::existing();
    assert!(
        db.name.starts_with("engram_load_") || db.name.starts_with("engram_test_"),
        "refusing to seed database {:?}: its name must start with engram_load_ or engram_test_",
        db.name
    );
    let n: i64 = std::env::var("ENGRAM_LOAD_EVENTS")
        .ok()
        .map_or(1_000_000, |v| {
            v.parse().expect("ENGRAM_LOAD_EVENTS is a number")
        });
    println!("database {}, {n} events", db.name);
    let s = TestServer::start_with(Options {
        db: Some(db),
        ..Options::default()
    })
    .await;
    assert_eq!(
        s.count("SELECT (SELECT count(*) FROM events) + (SELECT count(*) FROM users)")
            .await,
        0,
        "the load database must start empty"
    );
    seed(&s, n).await;
    assert_eq!(s.count("SELECT count(*) FROM events").await, n);

    // The network floors, for reading the numbers below: this process to the server, and to
    // the database (a push makes a few statements per event, each one round trip).
    let m = s.machine();
    let mut floor = Vec::new();
    for _ in 0..20 {
        let t = Instant::now();
        assert_eq!(m.get("/healthz", None).await.status, 200);
        floor.push(t.elapsed());
    }
    let sql = s.sql().await;
    let mut db_floor = Vec::new();
    for _ in 0..20 {
        let t = Instant::now();
        sql.query_one("SELECT 1", &[]).await.unwrap();
        db_floor.push(t.elapsed());
    }

    // 200-event pushes from one member's fresh device: 100 intents, 100 bursts each.
    let pusher = s
        .user("load-pusher", Role::Member, UserStatus::Active)
        .await;
    let (_, token) = s.device(pusher, "load-pusher-laptop").await;
    let r = repo("load-push-root", "load-push");
    let mut push_times = Vec::with_capacity(PUSHES);
    for _ in 0..PUSHES {
        let at = s.now() - 5_000_000;
        let mut events = Vec::with_capacity(200);
        for _ in 0..100 {
            let it = ulid();
            events.push(burst(&r, &ulid(), Some(&it), Attribution::Declared, at));
            events.push(intent(&r, &it, "pushed under load", at, at));
        }
        let b = batch(vec![r.clone()], events);
        let t = Instant::now();
        let resp = push(&s, &token, &b).await;
        push_times.push(t.elapsed());
        let a = common::acks(&resp);
        assert_eq!(a.len(), 200);
        assert!(a.iter().all(|x| x.2 == "accepted"), "{:?}", &a[..2]);
    }

    // Timeline pages: a member in a team of ten (the visibility CTE), unfiltered, filtered to a
    // teammate, filtered to a repository, and a deep keyset page; and an admin, unfiltered.
    let member: i64 = s
        .count("SELECT id FROM users WHERE subject = 'load-1'")
        .await;
    let mate: i64 = s
        .count("SELECT id FROM users WHERE subject = 'load-2'")
        .await;
    let repo_id: i64 = s.count("SELECT min(id) FROM repos").await;
    let admin = s.user("load-admin", Role::Admin, UserStatus::Active).await;
    let mut mb = s.signed_in(member).await;
    let mut ab = s.signed_in(admin).await;
    // A cursor half-way down the whole history: the member's next page lies far below it.
    let deep = {
        let mid = s
            .count(&format!(
                "SELECT occurred_at FROM events ORDER BY occurred_at LIMIT 1 OFFSET {}",
                n / 2
            ))
            .await;
        format!("{mid}:intent:{}", "0".repeat(26))
    };
    let variants: Vec<(&str, String, bool)> = vec![
        ("member, first page", "/api/v1/ui/timeline".into(), false),
        (
            "member, user filter",
            format!("/api/v1/ui/timeline?user={mate}"),
            false,
        ),
        (
            "member, repo filter",
            format!("/api/v1/ui/timeline?repo={repo_id}"),
            false,
        ),
        (
            "member, deep cursor",
            format!("/api/v1/ui/timeline?cursor={deep}"),
            false,
        ),
        ("admin, first page", "/api/v1/ui/timeline".into(), true),
        (
            "admin, 200 rows",
            "/api/v1/ui/timeline?limit=200".into(),
            true,
        ),
    ];
    let mut all = Vec::new();
    let mut lines = Vec::new();
    for (label, url, as_admin) in &variants {
        let b = if *as_admin { &mut ab } else { &mut mb };
        let mut times = Vec::with_capacity(TIMELINE_REQUESTS);
        let mut rows = 0;
        for _ in 0..TIMELINE_REQUESTS {
            let t = Instant::now();
            let resp = b.get(url).await;
            times.push(t.elapsed());
            assert_eq!(resp.status, 200, "{label}: {}", resp.body);
            rows = resp.json()["rows"].as_array().unwrap().len();
        }
        assert!(rows > 0, "{label} returned no rows");
        lines.push(format!(
            "  {label:<22} p50 {:7.1} ms  p95 {:7.1} ms  ({rows} rows)",
            ms(p50(times.clone())),
            ms(p95(times.clone()))
        ));
        all.extend(times);
    }

    // The other team-UI reads at this size: the filter lists and risky files.
    let reads: Vec<(&str, &str, bool)> = vec![
        ("member, filters", "/api/v1/ui/filters", false),
        ("admin, filters", "/api/v1/ui/filters", true),
        ("member, risky files", "/api/v1/ui/risky-files", false),
        ("admin, risky files", "/api/v1/ui/risky-files", true),
    ];
    let mut read_lines = Vec::new();
    for (label, url, as_admin) in &reads {
        let b = if *as_admin { &mut ab } else { &mut mb };
        let mut times = Vec::with_capacity(TIMELINE_REQUESTS);
        let mut listed = 0;
        for _ in 0..TIMELINE_REQUESTS {
            let t = Instant::now();
            let resp = b.get(url).await;
            times.push(t.elapsed());
            assert_eq!(resp.status, 200, "{label}: {}", resp.body);
            listed = resp.json()["repos"].as_array().unwrap().len();
        }
        assert!(listed > 0, "{label} listed no repository");
        let p = p95(times.clone());
        read_lines.push(format!(
            "  {label:<22} p50 {:7.1} ms  p95 {:7.1} ms  ({listed} repos; against 300 ms: {})",
            ms(p50(times)),
            ms(p),
            if p < Duration::from_millis(300) {
                "met"
            } else {
                "NOT met"
            }
        ));
    }

    let push_p95 = p95(push_times.clone());
    let tl_p95 = p95(all.clone());
    println!(
        "R-SRV-7.5 over {n} seeded events ({PUSHES} pushes, {} timeline requests):",
        all.len()
    );
    println!(
        "  network floor (GET /healthz) p50 {:.1} ms",
        ms(p50(floor))
    );
    println!(
        "  database round trip (SELECT 1) p50 {:.1} ms",
        ms(p50(db_floor))
    );
    println!(
        "  200-event push         p50 {:7.1} ms  p95 {:7.1} ms  (target < 500 ms: {})",
        ms(p50(push_times)),
        ms(push_p95),
        if push_p95 < Duration::from_millis(500) {
            "met"
        } else {
            "NOT met"
        }
    );
    for l in lines {
        println!("{l}");
    }
    println!(
        "  timeline, all variants p95 {:7.1} ms  (target < 300 ms: {})",
        ms(tl_p95),
        if tl_p95 < Duration::from_millis(300) {
            "met"
        } else {
            "NOT met"
        }
    );
    for l in read_lines {
        println!("{l}");
    }
}
