//! `apply_acks` and the other writer transactions (design §5.6, §13.1).

use std::sync::Arc;

use engram_core::{IntentId, Micros, OutboxKind, RepoId, ServerRepoState};
use engram_store::Store;
use engram_store::outbox::{self, PendingRow};
use engram_wire::{Ack, AckStatus, Event, EventData, IntentData, IntentSource, IntentStatus};

use super::*;
use crate::sync::build::{Local, Sent, Settled};

struct Fx {
    engine: Arc<Engine>,
    repo: RepoId,
}

fn fx() -> Fx {
    let engine = Engine::new(Store::open_in_memory().unwrap());
    let repo = RepoId::new();
    engine
        .with_store(|s| {
            s.conn()
                .execute(
                    "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                                      created_at, updated_at)
                     VALUES (?1, '/w', '/w/.git', '/w/.git', '{}', 'p', 0, 0)",
                    [repo],
                )
                .unwrap();
            sync_config::enable_repo(s.conn(), repo, None, "w", Micros(0)).unwrap();
            sync_config::set_client(
                s.conn(),
                &sync_config::ClientLogin {
                    server_url: "http://127.0.0.1:1",
                    ca_bundle: None,
                    device_id: "1",
                    device_name: "d",
                    identity: "i",
                    now: Micros(0),
                },
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    Fx { engine, repo }
}

impl Fx {
    fn enqueue(&self, kind: OutboxKind, subject: &str) {
        let n = self
            .engine
            .with_store(|s| {
                outbox::enqueue(
                    s.conn(),
                    &outbox::Enqueue {
                        repo: self.repo,
                        kind,
                        subject,
                        now: Micros(1),
                    },
                )
                .map_err(internal)
            })
            .unwrap();
        self.engine.sync_gate.note_enqueued(u64::from(n));
    }

    fn rows(&self) -> Vec<PendingRow> {
        self.engine
            .with_store(|s| outbox::pending_batch(s.conn(), 100).map_err(internal))
            .unwrap()
    }

    fn sql<T: rusqlite::types::FromSql>(&self, q: &str) -> T {
        self.engine
            .with_store(|s| Ok(s.conn().query_row(q, [], |r| r.get(0)).unwrap()))
            .unwrap()
    }

    fn pending(&self) -> u64 {
        self.sql::<i64>("SELECT COUNT(*) FROM sync_outbox WHERE state = 'pending'") as u64
    }
}

fn sent(row: PendingRow) -> Sent {
    Sent {
        event: Event {
            id: row.subject.clone(),
            repo_id: row.repo.to_string(),
            occurred_at: 1,
            data: EventData::Intent(IntentData {
                title: None,
                body: None,
                body_truncated: false,
                prompt_withheld: true,
                source: IntentSource::Mcp,
                status: IntentStatus::Open,
                outcome: None,
                confidence: 100,
                adapter: None,
                agent: None,
                model: None,
                started_at: 1,
                ended_at: None,
                updated_at: 1,
                before_snapshot_id: None,
            }),
        },
        row,
    }
}

fn ack(s: &Sent, status: AckStatus, reason: Option<&str>) -> Ack {
    Ack {
        kind: s.event.kind(),
        id: s.event.id.clone(),
        status,
        reason: reason.map(str::to_owned),
    }
}

#[test]
fn accepted_and_duplicate_delete_and_a_rejection_dead_letters() {
    let f = fx();
    for _ in 0..3 {
        f.enqueue(OutboxKind::Intent, &IntentId::new().to_string());
    }
    let s: Vec<Sent> = f.rows().into_iter().map(sent).collect();
    let acks = [
        ack(&s[0], AckStatus::Accepted, None),
        ack(&s[1], AckStatus::Duplicate, None),
        ack(&s[2], AckStatus::Rejected, Some("bad_time")),
    ];
    let out = apply_acks(
        &f.engine,
        &AckInput {
            sent: &s,
            acks: &acks,
            pushed: true,
            ..AckInput::default()
        },
    )
    .unwrap();
    assert_eq!((out.removed, out.delivered), (3, 2));
    assert_eq!(f.pending(), 0);
    assert_eq!(f.engine.sync_gate.outbox_len(), f.pending());
    assert_eq!(
        f.sql::<String>("SELECT dead_reason FROM sync_outbox WHERE state = 'dead'"),
        "bad_time"
    );
    assert!(
        f.sql::<Option<i64>>("SELECT last_push_at FROM sync_config")
            .is_some()
    );
}

#[test]
fn a_row_touched_between_build_and_ack_stays_pending() {
    let f = fx();
    let id = IntentId::new().to_string();
    f.enqueue(OutboxKind::Intent, &id);
    let s: Vec<Sent> = f.rows().into_iter().map(sent).collect();
    // `intent_end` lands while the push is in flight.
    f.enqueue(OutboxKind::Intent, &id);
    let out = apply_acks(
        &f.engine,
        &AckInput {
            sent: &s,
            acks: &[ack(&s[0], AckStatus::Accepted, None)],
            pushed: true,
            ..AckInput::default()
        },
    )
    .unwrap();
    assert_eq!(out.removed, 0);
    assert_eq!(f.pending(), 1, "the newer version goes out next time");
    assert_eq!(f.sql::<i64>("SELECT touch FROM sync_outbox"), 1);
}

#[test]
fn a_gap_incremented_during_the_push_survives_the_ack() {
    let f = fx();
    f.enqueue(OutboxKind::Intent, &IntentId::new().to_string());
    f.engine
        .with_store(|s| {
            for _ in 0..2 {
                outbox::record_gap(s.conn(), f.repo, Micros(5)).unwrap();
            }
            Ok(())
        })
        .unwrap();
    let s: Vec<Sent> = f.rows().into_iter().map(sent).collect();
    let sampled = [(f.repo, 2, Micros(5))];
    f.engine
        .with_store(|s| outbox::record_gap(s.conn(), f.repo, Micros(6)).map_err(internal))
        .unwrap();
    apply_acks(
        &f.engine,
        &AckInput {
            sent: &s,
            acks: &[ack(&s[0], AckStatus::Accepted, None)],
            gaps: &sampled,
            pushed: true,
            ..AckInput::default()
        },
    )
    .unwrap();
    assert_eq!(f.sql::<i64>("SELECT gap_count FROM sync_repo"), 1);
}

#[test]
fn repo_disabled_keeps_the_row_and_turns_the_repository_off() {
    let f = fx();
    f.enqueue(OutboxKind::Intent, &IntentId::new().to_string());
    let s: Vec<Sent> = f.rows().into_iter().map(sent).collect();
    let out = apply_acks(
        &f.engine,
        &AckInput {
            sent: &s,
            acks: &[ack(&s[0], AckStatus::Rejected, Some("repo_disabled"))],
            pushed: true,
            ..AckInput::default()
        },
    )
    .unwrap();
    assert_eq!(out.disabled, [f.repo]);
    assert_eq!(f.pending(), 1);
    assert_eq!(
        f.sql::<String>("SELECT server_state FROM sync_repo"),
        ServerRepoState::Disabled.as_str()
    );
}

#[test]
fn local_outcomes_and_a_named_dead_letter_apply_with_the_touch_condition() {
    let f = fx();
    for _ in 0..3 {
        f.enqueue(OutboxKind::Intent, &IntentId::new().to_string());
    }
    let rows = f.rows();
    let settled = [
        Settled {
            row: rows[0].clone(),
            action: Local::Delete,
        },
        Settled {
            row: rows[1].clone(),
            action: Local::Dead("source_gone"),
        },
    ];
    let dead = sent(rows[2].clone());
    let out = apply_acks(
        &f.engine,
        &AckInput {
            settled: &settled,
            dead: Some((&dead, "too_large")),
            ..AckInput::default()
        },
    )
    .unwrap();
    assert_eq!(out.removed, 3);
    assert_eq!(f.pending(), 0);
    assert_eq!(
        f.sql::<i64>("SELECT COUNT(*) FROM sync_outbox WHERE state = 'dead'"),
        2
    );
    assert!(
        f.sql::<Option<i64>>("SELECT last_push_at FROM sync_config")
            .is_none(),
        "nothing was pushed"
    );
}

#[test]
fn a_delivered_view_summary_is_deleted_and_a_new_one_replaces_an_unsent_one() {
    let f = fx();
    let data = ViewSummaryData {
        computed_at: 10,
        window_days: 90,
        history_measured: true,
        rows: Vec::new(),
        rows_truncated: false,
    };
    let first = insert_view_summary(&f.engine, f.repo, &data, Micros(100))
        .unwrap()
        .unwrap();
    let second = insert_view_summary(&f.engine, f.repo, &data, Micros(200))
        .unwrap()
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(f.sql::<i64>("SELECT COUNT(*) FROM sync_view_summary"), 1);
    assert_eq!(f.pending(), 1);
    assert_eq!(
        f.engine.sync_gate.outbox_len(),
        1,
        "replacement is net zero"
    );
    assert_eq!(f.sql::<i64>("SELECT next_view_at FROM sync_repo"), 200);

    let row = f.rows().remove(0);
    let s = Sent {
        event: Event {
            id: row.subject.clone(),
            repo_id: row.repo.to_string(),
            occurred_at: 10,
            data: EventData::ViewSummary(data),
        },
        row,
    };
    apply_acks(
        &f.engine,
        &AckInput {
            sent: std::slice::from_ref(&s),
            acks: &[ack(&s, AckStatus::Accepted, None)],
            pushed: true,
            ..AckInput::default()
        },
    )
    .unwrap();
    assert_eq!(
        f.sql::<i64>("SELECT COUNT(*) FROM sync_view_summary"),
        0,
        "review LOW-4"
    );
}

#[test]
fn opt_out_deletes_pending_rows_and_keeps_the_counter_true() {
    let f = fx();
    for _ in 0..4 {
        f.enqueue(OutboxKind::Intent, &IntentId::new().to_string());
    }
    assert_eq!(f.engine.sync_gate.outbox_len(), 4);
    insert_view_summary(&f.engine, f.repo, &summary(), Micros(100))
        .unwrap()
        .unwrap();
    assert_eq!(f.engine.sync_gate.outbox_len(), 5);
    assert_eq!(opt_out(&f.engine, f.repo).unwrap(), 5);
    assert_eq!(f.engine.sync_gate.outbox_len(), f.pending());
    assert_eq!(
        f.sql::<String>("SELECT server_state FROM sync_repo"),
        "forbidden"
    );
    assert_eq!(
        f.sql::<i64>("SELECT COUNT(*) FROM sync_view_summary"),
        0,
        "review SYNC-6: the unsent summary goes with its reference"
    );
}

fn summary() -> ViewSummaryData {
    ViewSummaryData {
        computed_at: 10,
        window_days: 90,
        history_measured: true,
        rows: Vec::new(),
        rows_truncated: false,
    }
}

#[test]
fn a_summary_computed_across_a_logout_or_an_opt_out_is_dropped() {
    // Review SYNC-4: the summary is computed outside the writer lock; the insert checks the
    // mode and the opt-in again inside its transaction.
    let f = fx();
    f.engine
        .with_store(|s| sync_config::disable_repo(s.conn(), f.repo, Micros(2)).map_err(internal))
        .unwrap();
    assert_eq!(
        insert_view_summary(&f.engine, f.repo, &summary(), Micros(100)).unwrap(),
        None
    );
    f.engine
        .with_store(|s| {
            sync_config::enable_repo(s.conn(), f.repo, None, "w", Micros(3)).unwrap();
            sync_config::set_local(s.conn(), Micros(4)).map_err(internal)
        })
        .unwrap();
    assert_eq!(
        insert_view_summary(&f.engine, f.repo, &summary(), Micros(100)).unwrap(),
        None
    );
    assert_eq!(f.sql::<i64>("SELECT COUNT(*) FROM sync_view_summary"), 0);
    assert_eq!(f.sql::<i64>("SELECT COUNT(*) FROM sync_outbox"), 0);
    assert_eq!(f.engine.sync_gate.outbox_len(), 0);
}

#[test]
fn status_answered_after_a_logout_changes_nothing() {
    // Review SYNC-4: a push in flight at logout must not leave a rejected token state or an
    // error on the local-mode row.
    let f = fx();
    f.engine
        .with_store(|s| sync_config::set_local(s.conn(), Micros(4)).map_err(internal))
        .unwrap();
    write_status(&f.engine, &Status::TokenRejected("rejected".into())).unwrap();
    write_status(
        &f.engine,
        &Status::Error(SyncErrorClass::Transient, "timed out".into()),
    )
    .unwrap();
    write_status(&f.engine, &Status::NextViewAt(f.repo, Micros(77))).unwrap();
    assert_eq!(f.sql::<String>("SELECT token_state FROM sync_config"), "none");
    assert!(
        f.sql::<Option<String>>("SELECT last_error FROM sync_config")
            .is_none()
    );
    assert_ne!(f.sql::<i64>("SELECT next_view_at FROM sync_repo"), 77);
}


#[test]
fn status_writes_land_where_status_and_doctor_read_them() {
    let f = fx();
    write_status(
        &f.engine,
        &Status::Error(
            SyncErrorClass::Misconfigured,
            "server answered HTTP 404".into(),
        ),
    )
    .unwrap();
    assert_eq!(
        f.sql::<String>("SELECT last_error_class FROM sync_config"),
        "misconfigured"
    );
    write_status(&f.engine, &Status::TokenRejected("rejected".into())).unwrap();
    assert_eq!(
        f.sql::<String>("SELECT token_state FROM sync_config"),
        "rejected"
    );
    write_status(&f.engine, &Status::ClearError).unwrap();
    assert!(
        f.sql::<Option<String>>("SELECT last_error FROM sync_config")
            .is_none()
    );
}
