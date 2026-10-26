use super::*;
use crate::limits::{TRUNCATION_MARKER, truncate_to};
use crate::types::*;

const NOW: i64 = 1_800_000_000_000_000; // 2027-01-15
const T: i64 = 1_790_000_000_000_000;

fn ulid() -> String {
    ulid::Ulid::new().to_string()
}

fn intent(repo: &str) -> Event {
    Event {
        id: ulid(),
        repo_id: repo.to_owned(),
        occurred_at: T,
        data: EventData::Intent(IntentData {
            title: Some("fix the parser".into()),
            body: Some("prompt body".into()),
            body_truncated: false,
            prompt_withheld: false,
            source: IntentSource::Mcp,
            status: IntentStatus::Open,
            outcome: None,
            confidence: 100,
            adapter: None,
            agent: Some("claude-code".into()),
            model: None,
            started_at: T,
            ended_at: None,
            updated_at: T,
            before_snapshot_id: Some(ulid()),
        }),
    }
}

fn every_kind(repo: &str) -> Vec<Event> {
    vec![
        intent(repo),
        Event {
            id: ulid(),
            repo_id: repo.to_owned(),
            occurred_at: T,
            data: EventData::Burst(BurstData {
                intent_id: Some(ulid()),
                snapshot_id: Some(ulid()),
                before_snapshot_id: None,
                attribution: Attribution::Declared,
                attribution_confidence: 100,
                close_reason: Some(BurstCloseReason::Quiet),
                opened_at: T - 5,
                closed_at: Some(T),
                file_change_count: 1,
                event_count: 3,
                files: vec![FileEntry {
                    path: "src/lib.rs".into(),
                    change_kind: ChangeKind::Modify,
                    origin: Origin::FsWrite,
                    tracked: true,
                }],
                files_truncated: false,
            }),
        },
        Event {
            id: ulid(),
            repo_id: repo.to_owned(),
            occurred_at: T,
            data: EventData::Snapshot(SnapshotData {
                snapshot_kind: SnapshotKind::Checkpoint,
                fidelity: Fidelity::Full,
                file_count: 10,
                omission_count: 0,
                capture_ms: Some(12),
                created_at: T,
                intent_id: None,
                label: Some("before the refactor".into()),
                label_withheld: false,
            }),
        },
        Event {
            id: ulid(),
            repo_id: repo.to_owned(),
            occurred_at: T,
            data: EventData::Restore(RestoreData {
                op: RestoreOp::Undo,
                scope: RestoreScope::Intent,
                requested_by: RestoreRequester::Cli,
                state: RestoreState::Applied,
                target_snapshot_id: Some(ulid()),
                pre_restore_snapshot_id: Some(ulid()),
                undoes_restore_id: Some(ulid()),
                intent_id: Some(ulid()),
                ops_total: 2,
                ops_applied: 2,
                started_at: T,
                finished_at: Some(T + 1),
                paths: vec!["a.rs".into(), "b/c.rs".into()],
                paths_truncated: false,
                blast_radius: vec![BlastEntry {
                    path: "d.rs".into(),
                    basis: BlastBasis::Both,
                    risk: BlastRisk::High,
                }],
                blast_truncated: false,
                blast_computed_at: Some(T + 2),
                blast_unavailable: false,
            }),
        },
        Event {
            id: ulid(),
            repo_id: repo.to_owned(),
            occurred_at: T,
            data: EventData::ViewSummary(ViewSummaryData {
                computed_at: T,
                window_days: 90,
                history_measured: true,
                rows: vec![HotspotRow {
                    path: "src/engine.rs".into(),
                    churn_commits: Some(40),
                    dependents: None,
                    cochange_fanout: Some(7),
                    engram_bursts: Some(3),
                    fix_commits: Some(2),
                    rank: Some(12.5),
                    score: Some(75),
                }],
                rows_truncated: false,
            }),
        },
    ]
}

fn batch_with(events: Vec<Event>) -> Batch {
    let repo = events[0].repo_id.clone();
    Batch {
        wire_version: WIRE_VERSION,
        client_version: "0.1.0".into(),
        batch_id: ulid(),
        repos: vec![RepoDescriptor {
            repo_id: repo,
            repo_key: repo_key("0123456789abcdef0123456789abcdef01234567"),
            display_name: "engram".into(),
        }],
        events,
        gaps: vec![],
    }
}

fn batch() -> Batch {
    batch_with(every_kind(&ulid()))
}

fn json(b: &Batch) -> serde_json::Value {
    serde_json::to_value(b).unwrap()
}

fn parse(v: &serde_json::Value) -> Result<Batch, WireError> {
    parse_batch(&serde_json::to_vec(v).unwrap(), NOW)
}

fn assert_batch_scope(r: Result<Batch, WireError>, reason: Reason) {
    let e = r.expect_err("must be refused");
    assert_eq!(
        (e.reason, e.scope, e.event.is_none()),
        (reason, Scope::Batch, true),
        "{e}"
    );
}

fn assert_event_scope(r: Result<Batch, WireError>, reason: Reason, id: &str) {
    let e = r.expect_err("must be refused");
    assert_eq!((e.reason, e.scope), (reason, Scope::Event), "{e}");
    assert_eq!(e.event.unwrap().id, id);
}

#[test]
fn every_kind_round_trips_through_the_server_parser() {
    let b = batch();
    validate_batch(&b, NOW).unwrap();
    let back = parse(&json(&b)).unwrap();
    assert_eq!(back, b);
    // The envelope is adjacently shaped.
    let v = json(&b);
    let e = &v["events"][0];
    assert_eq!(e["kind"], "intent");
    assert!(e["data"].is_object());
    assert_eq!(
        e.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["data", "id", "kind", "occurred_at", "repo_id"]
    );
}

#[test]
fn an_unknown_field_at_any_level_is_a_batch_scope_skew() {
    let mut v = json(&batch());
    v["extra"] = 1.into();
    assert_batch_scope(parse(&v), Reason::UnknownField);

    let mut v = json(&batch());
    v["events"][2]["extra"] = 1.into();
    assert_batch_scope(parse(&v), Reason::UnknownField);

    let mut v = json(&batch());
    v["events"][3]["data"]["error"] = "disk full".into();
    assert_batch_scope(parse(&v), Reason::UnknownField);

    let mut v = json(&batch());
    v["repos"][0]["root_path"] = "/home/me/engram".into();
    assert_batch_scope(parse(&v), Reason::UnknownField);
}

#[test]
fn the_version_is_checked_first() {
    let mut v = json(&batch());
    v["wire_version"] = 2.into();
    v["something_new"] = true.into();
    assert_batch_scope(parse(&v), Reason::UnsupportedVersion);
}

#[test]
fn unparseable_json_and_wrong_types_are_malformed() {
    assert_batch_scope(parse_batch(b"{not json", NOW), Reason::Malformed);
    let mut v = json(&batch());
    v["events"][0]["data"]["confidence"] = "high".into();
    assert_batch_scope(parse(&v), Reason::Malformed);
    let mut v = json(&batch());
    v["events"][0]["kind"] = "telemetry".into();
    assert_batch_scope(parse(&v), Reason::Malformed);
    let mut v = json(&batch());
    v["events"][0]["data"]
        .as_object_mut()
        .unwrap()
        .remove("status");
    assert_batch_scope(parse(&v), Reason::Malformed);
}

#[test]
fn value_faults_inside_one_event_name_that_event() {
    let b = batch();
    let id = |i: usize| b.events[i].id.clone();
    let cases: Vec<(usize, &str, serde_json::Value, Reason)> = vec![
        (
            0,
            "before_snapshot_id",
            "not-a-ulid".into(),
            Reason::BadUlid,
        ),
        (0, "started_at", 1_000.into(), Reason::BadTime),
        (
            0,
            "updated_at",
            (NOW + MAX_FUTURE + 1).into(),
            Reason::BadTime,
        ),
        (0, "status", "maybe".into(), Reason::BadEnum),
        (0, "confidence", 101.into(), Reason::BadEnum),
        (0, "title", "x".repeat(513).into(), Reason::TooLong),
        (0, "body", "x".repeat(16 * 1024 + 1).into(), Reason::TooLong),
        (0, "agent", "nul\0byte".into(), Reason::BadText),
        (2, "label", "é".repeat(513).into(), Reason::TooLong),
        (3, "state", "applying".into(), Reason::BadEnum),
    ];
    for (i, field, value, reason) in cases {
        let mut v = json(&b);
        v["events"][i]["data"][field] = value;
        assert_event_scope(parse(&v), reason, &id(i));
    }
    let mut v = json(&b);
    v["events"][4]["id"] = "short".into();
    assert_event_scope(parse(&v), Reason::BadUlid, "short");
    for bad in ["/etc/passwd", "a/../b", "a\u{7}b", "", "a//b"] {
        let mut v = json(&b);
        v["events"][1]["data"]["files"][0]["path"] = bad.into();
        assert_event_scope(parse(&v), Reason::BadPath, &id(1));
        let mut v = json(&b);
        v["events"][3]["data"]["blast_radius"][0]["path"] = bad.into();
        assert_event_scope(parse(&v), Reason::BadPath, &id(3));
    }
    let mut v = json(&b);
    v["events"][1]["data"]["files"][0]["path"] = "a".repeat(4_097).into();
    assert_event_scope(parse(&v), Reason::BadPath, &id(1));
}

#[test]
fn descriptor_gap_and_reference_faults_are_batch_scope() {
    let b = batch();
    let mut v = json(&b);
    v["repos"][0]["repo_key"] = "short".into();
    assert_batch_scope(parse(&v), Reason::BadRepoKey);
    let mut v = json(&b);
    v["repos"][0]["display_name"] = "x".repeat(129).into();
    assert_batch_scope(parse(&v), Reason::TooLong);
    let mut v = json(&b);
    v["batch_id"] = "nope".into();
    assert_batch_scope(parse(&v), Reason::BadUlid);
    let mut v = json(&b);
    v["events"][0]["repo_id"] = ulid().into();
    assert_batch_scope(parse(&v), Reason::BadReference);
    let mut v = json(&b);
    v["gaps"] = serde_json::json!([{ "repo_id": ulid(), "count": 3, "since": T }]);
    assert_batch_scope(parse(&v), Reason::BadReference);
    let mut v = json(&b);
    v["gaps"] = serde_json::json!([{ "repo_id": b.repos[0].repo_id, "count": 3, "since": 5 }]);
    assert_batch_scope(parse(&v), Reason::BadTime);
    let mut v = json(&b);
    v["events"] = serde_json::json!([]);
    assert_batch_scope(parse(&v), Reason::BadReference);
    let repo = b.repos[0].repo_id.clone();
    let many = batch_with((0..=MAX_EVENTS).map(|_| intent(&repo)).collect());
    assert_batch_scope(parse(&json(&many)), Reason::BadReference);
}

#[test]
fn structure_is_judged_before_values() {
    // One event is bad AND the batch references an undescribed repository: the batch-scope
    // fault wins, so the client keeps the rows instead of dead-lettering the event.
    let b = batch();
    let mut v = json(&b);
    v["events"][0]["data"]["status"] = "maybe".into();
    v["events"][1]["repo_id"] = ulid().into();
    assert_batch_scope(parse(&v), Reason::BadReference);
}

#[test]
fn an_event_over_its_budget_is_named_and_a_batch_over_its_budget_is_body_too_large() {
    let repo = ulid();
    let mut big = intent(&repo);
    // Under every per-field limit but over the event budget: 1 000 paths of 300 bytes.
    let files: Vec<FileEntry> = (0..1_000)
        .map(|i| FileEntry {
            path: format!("{i:04}/{}", "p".repeat(295)),
            change_kind: ChangeKind::Add,
            origin: Origin::FsWrite,
            tracked: false,
        })
        .collect();
    big.data = EventData::Burst(BurstData {
        intent_id: None,
        snapshot_id: None,
        before_snapshot_id: None,
        attribution: Attribution::Unattributed,
        attribution_confidence: 0,
        close_reason: None,
        opened_at: T,
        closed_at: None,
        file_change_count: 1_000,
        event_count: 1_000,
        files,
        files_truncated: false,
    });
    assert!(event_size(&big) > MAX_EVENT_BYTES);
    let id = big.id.clone();
    let b = batch_with(vec![intent(&repo), big]);
    let e = validate_batch(&b, NOW).unwrap_err();
    assert_eq!((e.reason, e.scope), (Reason::TooLarge, Scope::Event));
    assert_eq!(e.event.unwrap().id, id);

    // Intents with a full 16 KiB body: each fits its budget, and enough of them do not fit
    // the batch's.
    let near: Vec<Event> = (0..4)
        .map(|_| {
            let mut e = intent(&repo);
            if let EventData::Intent(d) = &mut e.data {
                d.body = Some("x".repeat(16 * 1024));
            }
            e
        })
        .collect();
    let mut b = batch_with(near);
    while serde_json::to_vec(&b).unwrap().len() <= MAX_BATCH_BYTES {
        let mut e = intent(&repo);
        if let EventData::Intent(d) = &mut e.data {
            d.body = Some("x".repeat(16 * 1024));
        }
        b.events.push(e);
    }
    let e = validate_batch(&b, NOW).unwrap_err();
    assert_eq!((e.reason, e.scope), (Reason::BodyTooLarge, Scope::Batch));
    assert_batch_scope(parse(&json(&b)), Reason::BodyTooLarge);
}

#[test]
fn the_worst_case_list_free_intent_is_under_half_the_event_budget() {
    // Every character the worst case for JSON escaping: a control character other than NUL
    // serializes as a six-byte `\u00XX`.
    let ctl = '\u{1}';
    let mut e = intent(&ulid());
    if let EventData::Intent(d) = &mut e.data {
        d.title = Some(ctl.to_string().repeat(512));
        d.body = Some(ctl.to_string().repeat(16 * 1024));
        d.agent = Some(ctl.to_string().repeat(128));
        d.model = Some(ctl.to_string().repeat(128));
    }
    let size = event_size(&e);
    assert!(size > 96 * 1024, "the body alone escapes to 96 KiB: {size}");
    assert!(size < 128 * 1024, "{size}");
    validate_batch(&batch_with(vec![e]), NOW).unwrap();
}

#[test]
fn truncated_text_always_passes_the_validator() {
    for len in TITLE_CHARS - 4..=TITLE_CHARS + 4 {
        let text: String = "é漢🙂a".chars().cycle().take(len).collect();
        let (title, cut) = truncate_to(&text, Limit::Chars(TITLE_CHARS));
        assert_eq!(cut, len > TITLE_CHARS);
        let body_text: String = "漢".repeat(len * 16);
        let (body, _) = truncate_to(&body_text, Limit::Bytes(BODY_BYTES));
        let mut e = intent(&ulid());
        if let EventData::Intent(d) = &mut e.data {
            d.title = Some(title.into_owned());
            d.body = Some(body.into_owned());
            if cut {
                assert!(d.title.as_deref().unwrap().ends_with(TRUNCATION_MARKER));
            }
        }
        validate_batch(&batch_with(vec![e]), NOW).unwrap_or_else(|e| panic!("len {len}: {e}"));
    }
}

#[test]
fn the_repo_key_is_43_url_safe_characters_and_stable() {
    let a = repo_key("0123456789abcdef0123456789abcdef01234567");
    assert_eq!(a.len(), 43);
    assert!(is_repo_key(&a));
    assert_eq!(a, repo_key("0123456789abcdef0123456789abcdef01234567"));
    assert_ne!(a, repo_key("1123456789abcdef0123456789abcdef01234567"));
    assert!(
        !a.chars().all(|c| c.is_ascii_hexdigit()),
        "not a hex object id"
    );
}

#[test]
fn responses_ignore_unknown_fields_instead_of_obeying_them() {
    let r: PushResponse = serde_json::from_str(
        r#"{"acks":[{"kind":"intent","id":"X","status":"accepted","restore":"now"}],
            "retry_after_secs":5,"run":"rm -rf /"}"#,
    )
    .unwrap();
    assert_eq!(r.acks.len(), 1);
    assert_eq!(r.retry_after_secs, Some(5));
    let body = WireError {
        reason: Reason::TooLarge,
        scope: Scope::Event,
        event: Some(EventRef {
            kind: EventKind::Burst,
            id: "B".into(),
        }),
        detail: String::new(),
    }
    .body();
    let v = serde_json::to_value(&body).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"error":"invalid_batch","reason":"too_large","scope":"event",
                           "event":{"kind":"burst","id":"B"}})
    );
}
