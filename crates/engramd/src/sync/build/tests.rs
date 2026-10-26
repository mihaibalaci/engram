//! The payload builder on fixture rows (design §5.3, §6, §13.1).

use std::collections::HashMap;

use engram_core::{
    BurstId, IntentId, Micros, OutboxKind, PromptSetting, RepoId, RestoreId, SnapshotId,
};
use engram_store::Store;
use engram_store::outbox::{self, PendingRow};
use engram_wire::{
    BlastBasis, BlastEntry, BlastRisk, EventData, HotspotRow, MAX_BATCH_BYTES, MAX_EVENT_BYTES,
    RestoreData, TRUNCATION_MARKER, ViewSummaryData, event_size, validate_batch,
};
use rusqlite::{Connection, params};

use super::*;
use crate::sync::toml_gate::SyncToml;

struct Fx {
    _dir: tempfile::TempDir,
    db: std::path::PathBuf,
    writer: Store,
    repo: RepoId,
}

const T0: i64 = 1_790_000_000_000_000;

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("engram.db");
    let writer = Store::open_writer(&db).unwrap();
    let repo = RepoId::new();
    writer
        .conn()
        .execute(
            "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                              root_commit_sha, created_at, updated_at)
             VALUES (?1, '/home/me/work/engram', '/home/me/work/engram/.git',
                     '/home/me/work/engram/.git', '{}', 'p',
                     '0123456789abcdef0123456789abcdef01234567', 0, 0)",
            [repo],
        )
        .unwrap();
    engram_store::sync_config::enable_repo(writer.conn(), repo, None, "engram", Micros(T0 - 10))
        .unwrap();
    Fx {
        _dir: dir,
        db,
        writer,
        repo,
    }
}

impl Fx {
    fn c(&self) -> &Connection {
        self.writer.conn()
    }

    fn ctx(&self) -> HashMap<RepoId, RepoCtx> {
        let sync = engram_store::sync_config::repo(self.c(), self.repo)
            .unwrap()
            .unwrap();
        HashMap::from([(
            self.repo,
            RepoCtx {
                sync,
                root_commit: Some("0123456789abcdef0123456789abcdef01234567".into()),
                toml: SyncToml::OPEN,
            },
        )])
    }

    fn enqueue(&self, kind: OutboxKind, subject: &str) {
        outbox::enqueue(
            self.c(),
            &outbox::Enqueue {
                repo: self.repo,
                kind,
                subject,
                now: Micros(T0),
            },
        )
        .unwrap();
    }

    fn rows(&self) -> Vec<PendingRow> {
        outbox::pending_batch(self.c(), 500).unwrap()
    }

    fn build(&self) -> Built {
        self.build_with(&self.ctx())
    }

    fn build_with(&self, ctx: &HashMap<RepoId, RepoCtx>) -> Built {
        let reader = Store::open_scratch_reader(&self.db).unwrap();
        build(reader.conn(), &self.rows(), ctx, Micros(T0 + 1_000))
    }

    fn intent(&self, title: &str, body: Option<&str>, started: i64) -> IntentId {
        let id = IntentId::new();
        self.c()
            .execute(
                "INSERT INTO intent(id, repo_id, title, body, source, agent, model, status,
                                    confidence, started_at, updated_at, actor_pid, session_id,
                                    source_ref)
                 VALUES (?1, ?2, ?3, ?4, 'mcp', 'claude-code', 'opus', 'open', 100, ?5, ?5,
                         4242, 'session-secret', 'ref')",
                params![id, self.repo, title, body, started],
            )
            .unwrap();
        self.enqueue(OutboxKind::Intent, &id.to_string());
        id
    }

    fn snapshot(&self, kind: &str, note: Option<&str>) -> SnapshotId {
        let id = SnapshotId::new();
        self.c()
            .execute(
                "INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, head_sha, kind,
                                      fidelity, file_count, note, created_at)
                 VALUES (?1, ?2, 'c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00',
                         'deadbeefdeadbeefdeadbeefdeadbeefdeadbeef', 'refs/engram/snapshot/x',
                         'feedfacefeedfacefeedfacefeedfacefeedface', ?3, 'full', 3, ?4, ?5)",
                params![id, self.repo, kind, note, T0],
            )
            .unwrap();
        id
    }

    fn burst(&self, paths: &[String]) -> BurstId {
        let id = BurstId::new();
        self.c()
            .execute(
                "INSERT INTO burst(id, repo_id, opened_at, closed_at, close_reason,
                                   file_change_count, event_count)
                 VALUES (?1, ?2, ?3, ?3, 'quiet', ?4, 1)",
                params![id, self.repo, T0, paths.len() as i64],
            )
            .unwrap();
        for p in paths {
            self.c()
                .execute(
                    "INSERT INTO file_change(burst_id, path, repo_id, at, change_kind,
                                             old_blob_sha, new_blob_sha, size_delta)
                     VALUES (?1, ?2, ?3, ?4, 'modify', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                             'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 7)",
                    params![id, p, self.repo, T0],
                )
                .unwrap();
        }
        self.enqueue(OutboxKind::Burst, &id.to_string());
        id
    }
}

fn data(b: &Built, i: usize) -> &EventData {
    &b.sent[i].event.data
}

#[test]
fn an_intent_carries_its_metadata_and_nothing_from_the_never_list() {
    let f = fx();
    f.intent("fix the parser", Some("make the tests pass"), T0);
    let b = f.build();
    assert_eq!(b.sent.len(), 1);
    let EventData::Intent(i) = data(&b, 0) else {
        panic!("intent expected")
    };
    assert_eq!(i.title.as_deref(), Some("fix the parser"));
    assert_eq!(i.body.as_deref(), Some("make the tests pass"));
    assert!(!i.prompt_withheld);
    assert_eq!(b.sent[0].event.occurred_at, T0);
    let json =
        serde_json::to_string(&b.batch(&b.sent, true, "01J00000000000000000000000")).unwrap();
    for never in [
        "4242",
        "session-secret",
        "actor_pid",
        "session_id",
        "source_ref",
        "/home/me",
    ] {
        assert!(!json.contains(never), "{never} leaked: {json}");
    }
    assert!(json.contains("\"repo_key\""));
    assert!(
        !json.contains("0123456789abcdef0123456789abcdef01234567"),
        "no root commit id"
    );
}

#[test]
fn excluded_prompts_are_withheld_for_rows_queued_before_the_change() {
    let f = fx();
    f.intent("secret plan", Some("body"), T0);
    let cp = f.snapshot("checkpoint", Some("before the refactor"));
    f.enqueue(OutboxKind::Snapshot, &cp.to_string());
    // The setting changes after both were queued; payloads are built late (AC-14).
    engram_store::sync_config::set_prompts(f.c(), f.repo, PromptSetting::Exclude, Micros(T0))
        .unwrap();
    let b = f.build();
    let EventData::Intent(i) = data(&b, 0) else {
        panic!()
    };
    assert_eq!(
        (i.title.as_deref(), i.body.as_deref(), i.prompt_withheld),
        (None, None, true)
    );
    let EventData::Snapshot(s) = data(&b, 1) else {
        panic!()
    };
    assert_eq!((s.label.as_deref(), s.label_withheld), (None, true));

    // The committed config can force it too.
    engram_store::sync_config::set_prompts(f.c(), f.repo, PromptSetting::Include, Micros(T0))
        .unwrap();
    let mut ctx = f.ctx();
    ctx.get_mut(&f.repo).unwrap().toml = SyncToml {
        allow: true,
        force_exclude: true,
    };
    let b = f.build_with(&ctx);
    let EventData::Intent(i) = data(&b, 0) else {
        panic!()
    };
    assert!(i.prompt_withheld && i.title.is_none());
}

#[test]
fn text_is_redacted_before_it_is_cut() {
    let f = fx();
    let title = format!("deploy with AKIAIOSFODNN7EXAMPLE then {}", "x".repeat(600));
    let body = "token ghp_16C7e42F292c6912E7710c838347Ae178B4a and postgres://u:p@h/db";
    f.intent(&title, Some(body), T0);
    let b = f.build();
    let EventData::Intent(i) = data(&b, 0) else {
        panic!()
    };
    let t = i.title.as_deref().unwrap();
    assert!(
        t.starts_with("deploy with [REDACTED:aws-access-key-id] then "),
        "{t}"
    );
    assert!(t.ends_with(TRUNCATION_MARKER));
    assert!(t.chars().count() <= 512);
    assert_eq!(
        i.body.as_deref(),
        Some("token [REDACTED:github-pat] and [REDACTED:postgres-url-with-password]")
    );
}

#[test]
fn malformed_paths_are_dropped_and_flagged_never_sent() {
    let f = fx();
    f.burst(&[
        "src/ok.rs".into(),
        "/etc/passwd".into(),
        "a/../b.rs".into(),
        "bell\u{7}.rs".into(),
    ]);
    let b = f.build();
    let EventData::Burst(d) = data(&b, 0) else {
        panic!()
    };
    let paths: Vec<_> = d.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["src/ok.rs"]);
    assert!(d.files_truncated);
    let json = serde_json::to_string(&b.sent[0].event).unwrap();
    for never in ["aaaaaaaa", "bbbbbbbb", "old_blob_sha", "size_delta"] {
        assert!(!json.contains(never), "{never}");
    }
}

#[test]
fn rows_older_than_the_opt_in_are_deleted_and_gone_sources_dead_lettered() {
    let f = fx();
    f.intent("before opt-in", None, T0 - 1_000_000);
    f.enqueue(OutboxKind::Intent, &IntentId::new().to_string());
    f.enqueue(OutboxKind::Snapshot, "not-a-ulid");
    let b = f.build();
    assert!(b.sent.is_empty());
    let actions: Vec<_> = b.settled.iter().map(|s| s.action.clone()).collect();
    assert_eq!(
        actions,
        [
            Local::Delete,
            Local::Dead("source_gone"),
            Local::Dead("client_invalid")
        ]
    );
}

#[test]
fn a_restore_has_its_label_paths_and_a_blast_summary() {
    let f = fx();
    let target = f.snapshot("burst", None);
    let pre = f.snapshot("pre_restore", None);
    let id = RestoreId::new();
    f.c()
        .execute(
            "INSERT INTO restore(id, repo_id, target_snapshot_id, pre_restore_snapshot_id,
                                 requested_by, state, ops_total, ops_applied, started_at,
                                 finished_at, error, op, scope)
             VALUES (?1, ?2, ?3, ?4, 'cli', 'applied', 1, 1, ?5, ?5, 'disk full at /home/me',
                     'undo', 'intent')",
            params![id, f.repo, target, pre, T0],
        )
        .unwrap();
    f.c()
        .execute(
            "INSERT INTO restore_op(restore_id, seq, path, op, blob_sha, mode)
             VALUES (?1, 1, 'src/a.rs', 'write', 'cccccccccccccccccccccccccccccccccccccccc', 33188)",
            [id],
        )
        .unwrap();
    f.enqueue(OutboxKind::Restore, &id.to_string());
    let b = f.build();
    let EventData::Restore(r) = data(&b, 0) else {
        panic!()
    };
    assert_eq!((r.op, r.scope), (RestoreOp::Undo, RestoreScope::Intent));
    assert_eq!(r.paths, ["src/a.rs"]);
    assert!(!r.blast_unavailable && r.blast_computed_at.is_some());
    let json = serde_json::to_string(&b.sent[0].event).unwrap();
    for never in ["disk full", "cccccccc", "33188", "c0ffee00"] {
        assert!(!json.contains(never), "{never}: {json}");
    }
}

#[test]
fn a_burst_of_a_thousand_long_paths_is_trimmed_to_the_event_budget() {
    let f = fx();
    let paths: Vec<String> = (0..1_000)
        .map(|i| format!("{i:04}/{}", "p".repeat(1_995)))
        .collect();
    f.burst(&paths);
    let b = f.build();
    let EventData::Burst(d) = data(&b, 0) else {
        panic!()
    };
    assert!(d.files_truncated);
    assert!(!d.files.is_empty());
    assert!(event_size(&b.sent[0].event) <= MAX_EVENT_BYTES);
    validate_batch(
        &b.batch(&b.sent, true, "01J00000000000000000000000"),
        T0 + 1_000,
    )
    .unwrap();
}

#[test]
fn worst_case_restores_and_summaries_fit_with_their_flags_set() {
    let path = |i: usize| format!("{i:04}/{}", "q".repeat(4_000));
    let mut e = Event {
        id: RestoreId::new().to_string(),
        repo_id: RepoId::new().to_string(),
        occurred_at: T0,
        data: EventData::Restore(RestoreData {
            op: RestoreOp::Restore,
            scope: RestoreScope::Paths,
            requested_by: engram_core::RestoreRequester::Cli,
            state: engram_core::RestoreState::Applied,
            target_snapshot_id: None,
            pre_restore_snapshot_id: None,
            undoes_restore_id: None,
            intent_id: None,
            ops_total: 1_000,
            ops_applied: 1_000,
            started_at: T0,
            finished_at: None,
            paths: (0..1_000).map(path).collect(),
            paths_truncated: false,
            blast_radius: (0..50)
                .map(|i| BlastEntry {
                    path: path(i),
                    basis: BlastBasis::Both,
                    risk: BlastRisk::High,
                })
                .collect(),
            blast_truncated: false,
            blast_computed_at: Some(T0),
            blast_unavailable: false,
        }),
    };
    fit_event(&mut e).unwrap();
    assert!(event_size(&e) <= MAX_EVENT_BYTES);
    let EventData::Restore(r) = &e.data else {
        panic!()
    };
    assert!(r.paths_truncated);

    // Fifty rows of 4 096-byte paths of `"`, each of which escapes to two bytes.
    let mut v = Event {
        id: "01J00000000000000000000000".into(),
        repo_id: RepoId::new().to_string(),
        occurred_at: T0,
        data: EventData::ViewSummary(ViewSummaryData {
            computed_at: T0,
            window_days: 90,
            history_measured: true,
            rows: (0..50)
                .map(|_| HotspotRow {
                    path: "\"".repeat(4_096),
                    churn_commits: Some(1),
                    dependents: None,
                    cochange_fanout: None,
                    engram_bursts: None,
                    fix_commits: None,
                    rank: None,
                    score: None,
                })
                .collect(),
            rows_truncated: false,
        }),
    };
    assert!(event_size(&v) > MAX_EVENT_BYTES);
    fit_event(&mut v).unwrap();
    assert!(event_size(&v) <= MAX_EVENT_BYTES);
    let EventData::ViewSummary(d) = &v.data else {
        panic!()
    };
    assert!(d.rows_truncated);
}

#[test]
fn a_batch_stops_at_its_byte_budget_and_leaves_the_rest_pending() {
    let f = fx();
    // About 200 KiB per burst: 100 paths of 2 000 bytes.
    for n in 0..20 {
        let paths: Vec<String> = (0..100)
            .map(|i| format!("{n:02}/{i:03}/{}", "r".repeat(1_990)))
            .collect();
        f.burst(&paths);
    }
    let b = f.build();
    assert!(!b.sent.is_empty() && b.sent.len() < 20, "{}", b.sent.len());
    assert_eq!(b.deferred, 20 - b.sent.len());
    let batch = b.batch(&b.sent, true, "01J00000000000000000000000");
    assert!(serde_json::to_vec(&batch).unwrap().len() <= MAX_BATCH_BYTES);
    validate_batch(&batch, T0 + 1_000).unwrap();
    // The first rows in seq order went first.
    let first: Vec<i64> = b.sent.iter().map(|s| s.row.seq).collect();
    let mut sorted = first.clone();
    sorted.sort_unstable();
    assert_eq!(first, sorted);
}

#[test]
fn gaps_are_sampled_into_the_batch_with_their_repository() {
    let f = fx();
    for _ in 0..3 {
        outbox::record_gap(f.c(), f.repo, Micros(T0 - 5)).unwrap();
    }
    f.intent("t", None, T0);
    let b = f.build();
    assert_eq!(b.gaps, [(f.repo, 3, Micros(T0 - 5))]);
    let batch = b.batch(&b.sent, true, "01J00000000000000000000000");
    assert_eq!(batch.gaps.len(), 1);
    assert_eq!(batch.repos.len(), 1);
    assert!(
        b.batch(&b.sent, false, "01J00000000000000000000000")
            .gaps
            .is_empty()
    );
}
