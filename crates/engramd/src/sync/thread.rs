//! The `engram-sync` thread (design §5.3, §5.6).
//!
//! One per daemon, started in client mode. Each cycle:
//!
//! 1. no token, or a token the server rejected (401): wait for a login. A device whose user the
//!    server refused (403) pushes nothing and probes `GET /api/v1/sync/status` hourly; the
//!    first probe after a start runs at the first cycle (review LOW-8);
//! 2. hotspots summaries for opted-in, attached repositories that are due (§5.5);
//! 3. the oldest pending rows of enabled repositories, on the thread's own read-only scratch
//!    connection;
//! 4. per repository: its `sync_repo` row and the committed `engram.toml` `[sync]` table;
//! 5. the payload, built from the source rows by `build`;
//! 6. `engram_wire::validate_batch`, the same check the server runs;
//! 7. push, and apply the answer in one writer transaction (`acks::apply_acks`).
//!
//! The thread takes the writer lock only through the functions in `acks`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use engram_core::{Micros, RepoId, ServerRepoState, SyncErrorClass, SyncMode, TokenState};
use engram_store::Store;
use engram_store::outbox::PendingRow;
use engram_store::sync_config::{self, SyncConfig};
use engram_sync::push::{Outcome, Probe};
use engram_sync::{Client, Token};
use engram_wire::{ViewSummaryData, validate_batch};

use super::acks::{self, AckInput, Status};
use super::build::{self, Built, CLIENT_VERSION, RepoCtx, Sent, Settled};
use super::timing::Timing;
use super::{Signal, toml_gate};
use crate::engine::Engine;

/// Rows read per cycle.
pub(super) const BATCH_ROWS: u32 = 200;

/// Waiting for a login: woken by the RPC handler, so the timeout only bounds a missed wake.
const AWAIT_LOGIN: Duration = Duration::from_secs(3_600);

pub(super) const MSG_401: &str =
    "device rejected: this device's token is no longer valid; run `engram login`";
pub(super) const MSG_403: &str = "device rejected: the server refused this device's user \
     (disabled, pending or viewer); ask an admin, or run engram login";

pub(super) fn run(
    engine: Arc<Engine>,
    signal: Arc<Signal>,
    state_dir: PathBuf,
    db: PathBuf,
    timing: Timing,
) {
    let mut s = Run {
        engine,
        timing,
        state_dir,
        db,
        reader: None,
        client: None,
        token: None,
        attempt: 0,
        not_before: None,
        refused_probe_at: Instant::now(),
        disabled_probe_at: HashMap::new(),
        toml: toml_gate::Cache::default(),
    };
    loop {
        if signal.stopped() {
            break;
        }
        let sleep = s.cycle(&signal);
        let (stop, reload) = signal.wait(sleep);
        if stop {
            break;
        }
        if reload {
            s.client = None;
            s.token = None;
            s.attempt = 0;
            s.not_before = None;
            s.refused_probe_at = Instant::now();
        }
    }
    tracing::info!("sync thread stopped");
}

struct Run {
    engine: Arc<Engine>,
    timing: Timing,
    state_dir: PathBuf,
    db: PathBuf,
    reader: Option<Store>,
    /// `(server_url, ca_bundle)` it was built for, and the client.
    client: Option<((String, Option<String>), Client)>,
    token: Option<Token>,
    /// Consecutive transient failures, for the backoff.
    attempt: u32,
    /// Do not push before this (backoff, or the misconfigured retry).
    not_before: Option<Instant>,
    /// Next status probe while the server refuses this device's user. In memory only: after a
    /// start the first probe runs at the first cycle.
    refused_probe_at: Instant,
    /// Next one-event probe per repository the server disabled.
    disabled_probe_at: HashMap<RepoId, Instant>,
    toml: toml_gate::Cache,
}

impl Run {
    fn reader(&mut self) -> Option<&rusqlite::Connection> {
        if self.reader.is_none() {
            match Store::open_scratch_reader(&self.db) {
                Ok(r) => self.reader = Some(r),
                Err(e) => {
                    tracing::warn!(error = %e, "sync: cannot open the index for reading");
                    return None;
                }
            }
        }
        self.reader.as_ref().map(Store::conn)
    }

    fn status(&self, status: &Status) {
        if let Err(e) = acks::write_status(&self.engine, status) {
            tracing::warn!(error = %e.message, "sync: could not record status");
        }
    }

    /// One cycle; returns how long to sleep.
    fn cycle(&mut self, signal: &Signal) -> Duration {
        let idle = self.timing.idle_poll;
        let Some(reader) = self.reader() else {
            return idle;
        };
        let cfg = match sync_config::read(reader) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "sync: could not read the sync settings");
                return idle;
            }
        };
        if cfg.mode != SyncMode::Client {
            return AWAIT_LOGIN;
        }
        if cfg.token_state == TokenState::Rejected {
            return AWAIT_LOGIN;
        }
        if self.token.is_none() {
            match std::fs::read_to_string(self.state_dir.join(super::rpc::TOKEN_FILE))
                .map_err(|e| e.to_string())
                .and_then(|t| Token::parse(&t))
            {
                Ok(t) => self.token = Some(t),
                Err(e) => {
                    tracing::warn!(error = %e, "sync: no usable device token; sync stopped until `engram login`");
                    self.status(&Status::TokenRejected(
                        "device rejected: the device token is missing or unreadable; run `engram login`"
                            .to_owned(),
                    ));
                    return AWAIT_LOGIN;
                }
            }
        }
        if let Err(msg) = self.ensure_client(&cfg) {
            self.status(&Status::Error(SyncErrorClass::Misconfigured, msg));
            return self.timing.misconfigured_retry;
        }

        // 1. A device whose user the server refused: probe, push nothing.
        if cfg.last_error_class == Some(SyncErrorClass::DeviceRejected) {
            let now = Instant::now();
            if now < self.refused_probe_at {
                return self.refused_probe_at - now;
            }
            let (client, token) = self.parts();
            match engram_sync::push::probe(client, token) {
                Probe::Ok(_) => {
                    tracing::info!("sync: the server accepts this device again; resuming");
                    self.status(&Status::ClearError);
                }
                Probe::DeviceRejected => {
                    self.status(&Status::TokenRejected(MSG_401.to_owned()));
                    return AWAIT_LOGIN;
                }
                Probe::Wait(why) => {
                    tracing::debug!(why, "sync: still refused");
                    self.refused_probe_at = now + self.timing.refused_probe;
                    return self.timing.refused_probe;
                }
            }
        }

        if let Some(at) = self.not_before {
            let now = Instant::now();
            if now < at {
                return at - now;
            }
            self.not_before = None;
        }

        // 2. View summaries that are due.
        self.view_summaries();
        if signal.stopped() {
            return idle;
        }

        // Repositories the server disabled: one event, now and then.
        if let Some(sleep) = self.probe_disabled(signal) {
            return sleep;
        }

        // 3–7.
        self.push_cycle(signal)
    }

    /// Checked before every push: a stop signal, or a logout that has turned the gate off
    /// but not yet signalled the thread, ends the cycle before anything more is sent
    /// (design §5.6, review SYNC-4). Rows not pushed stay pending.
    fn must_stop(&self, signal: &Signal) -> bool {
        signal.stopped() || !self.engine.sync_gate.is_client()
    }

    fn parts(&self) -> (&Client, &Token) {
        let client = &self.client.as_ref().expect("ensure_client ran").1;
        let token = self.token.as_ref().expect("token loaded");
        (client, token)
    }

    fn ensure_client(&mut self, cfg: &SyncConfig) -> Result<(), String> {
        let url = cfg
            .server_url
            .clone()
            .ok_or_else(|| "client mode without a server URL; run `engram login`".to_owned())?;
        let key = (url.clone(), cfg.ca_bundle.clone());
        if self.client.as_ref().is_some_and(|(k, _)| *k == key) {
            return Ok(());
        }
        let server = engram_sync::parse_server_url(&url).map_err(|e| e.to_string())?;
        let client = Client::new(
            &server,
            cfg.ca_bundle.as_deref().map(std::path::Path::new),
            CLIENT_VERSION,
        )
        .map_err(|e| e.to_string())?;
        self.client = Some((key, client));
        Ok(())
    }

    /// Hotspots summaries for opted-in, attached repositories whose `next_view_at` has come.
    fn view_summaries(&mut self) {
        let interval =
            Micros(i64::try_from(self.timing.view_interval.as_micros()).unwrap_or(i64::MAX));
        let watched = self.engine.watched_list();
        for w in watched {
            if !w.sync_enabled()
                || self
                    .engine
                    .shutdown
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                continue;
            }
            let Some(reader) = self.reader() else { return };
            let due = match sync_config::repo(reader, w.repo_id) {
                Ok(Some(r)) => r.enabled && r.next_view_at.is_none_or(|t| t <= Micros::now()),
                _ => false,
            };
            if !due {
                continue;
            }
            let now = Micros::now();
            let next = Micros(now.0.saturating_add(interval.0));
            match crate::views::health::hotspots_summary(reader, &w) {
                Ok(result) => {
                    let data = summary_data(&result, now);
                    match acks::insert_view_summary(&self.engine, w.repo_id, &data, next) {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            tracing::debug!("sync: the repository was opted out meanwhile; summary dropped");
                        }
                        Err(e) => {
                            tracing::warn!(error = %e.message, "sync: could not store a view summary");
                        }
                    }
                }
                Err(e) => {
                    tracing::debug!(error = %e.message, "sync: no view summary this time");
                    self.status(&Status::NextViewAt(w.repo_id, next));
                }
            }
        }
    }

    /// Repositories with `server_state = 'disabled'`: every `disabled_probe`, send the oldest
    /// pending event alone. An accepted or duplicate ack turns the repository back on.
    fn probe_disabled(&mut self, signal: &Signal) -> Option<Duration> {
        let reader = self.reader()?;
        let repos = sync_config::repos(reader).ok()?;
        let now = Instant::now();
        for r in repos
            .into_iter()
            .filter(|r| r.enabled && r.server_state == ServerRepoState::Disabled)
        {
            let due = *self
                .disabled_probe_at
                .entry(r.repo)
                .or_insert(now + self.timing.disabled_probe);
            if now < due {
                continue;
            }
            self.disabled_probe_at
                .insert(r.repo, now + self.timing.disabled_probe);
            let Some(reader) = self.reader() else { break };
            let Ok(Some(row)) = engram_store::outbox::oldest_pending_of(reader, r.repo) else {
                continue;
            };
            let mut ctx = match self.repo_ctx(std::slice::from_ref(&row)) {
                Some(c) => c,
                None => continue,
            };
            if let Some(c) = ctx.get_mut(&r.repo) {
                // Built as if enabled; the answer decides whether it is.
                c.sync.server_state = ServerRepoState::Ok;
            }
            let Some(reader) = self.reader() else { break };
            let built = build::build(reader, std::slice::from_ref(&row), &ctx, Micros::now());
            let Some(sent) = built.sent.first() else {
                self.apply(&AckInput {
                    settled: &built.settled,
                    ..AckInput::default()
                });
                continue;
            };
            let batch = built.batch(std::slice::from_ref(sent), false, &new_batch_id());
            if self.must_stop(signal) {
                return Some(self.timing.idle_poll);
            }
            let (client, token) = self.parts();
            if let Outcome::Acked(resp) = engram_sync::push::push(client, token, &batch) {
                let back = resp.acks.iter().any(|a| {
                    a.id == sent.event.id
                        && matches!(
                            a.status,
                            engram_wire::AckStatus::Accepted | engram_wire::AckStatus::Duplicate
                        )
                });
                if back {
                    tracing::info!(repo = %r.repo, "sync: the server re-enabled a repository");
                    self.status(&Status::ServerState(r.repo, ServerRepoState::Ok));
                    self.disabled_probe_at.remove(&r.repo);
                }
                self.apply(&AckInput {
                    sent: std::slice::from_ref(sent),
                    acks: &resp.acks,
                    settled: &built.settled,
                    pushed: back,
                    ..AckInput::default()
                });
            }
        }
        None
    }

    fn apply(&self, input: &AckInput<'_>) -> bool {
        match acks::apply_acks(&self.engine, input) {
            Ok(_) => true,
            Err(e) => {
                // Rows stay pending and go out again; the server answers `duplicate`.
                tracing::warn!(error = %e.message, "sync: could not apply acknowledgements");
                false
            }
        }
    }

    /// `sync_repo`, the root commit and the committed config for each repository of `rows`.
    /// A repository the committed config forbids is opted out here, and left out.
    fn repo_ctx(&mut self, rows: &[PendingRow]) -> Option<HashMap<RepoId, RepoCtx>> {
        let repos: HashSet<RepoId> = rows.iter().map(|r| r.repo).collect();
        let mut out = HashMap::new();
        for repo in repos {
            let reader = self.reader()?;
            let Ok(Some(sync)) = sync_config::repo(reader, repo) else {
                continue;
            };
            let root: Option<(String, Option<String>)> = reader
                .query_row(
                    "SELECT root_path, root_commit_sha FROM repo WHERE id = ?1",
                    [repo],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            let Some((root_path, root_commit)) = root else {
                continue;
            };
            let toml = self.toml.get(std::path::Path::new(&root_path));
            if !toml.allow {
                tracing::warn!(repo = %repo, "sync: engram.toml forbids sync for this repository");
                if let Err(e) = acks::opt_out(&self.engine, repo) {
                    tracing::warn!(error = %e.message, "sync: could not opt the repository out");
                }
                continue;
            }
            out.insert(
                repo,
                RepoCtx {
                    sync,
                    root_commit,
                    toml,
                },
            );
        }
        Some(out)
    }

    fn push_cycle(&mut self, signal: &Signal) -> Duration {
        let idle = self.timing.idle_poll;
        let Some(reader) = self.reader() else {
            return idle;
        };
        let rows = match engram_store::outbox::pending_batch(reader, BATCH_ROWS) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "sync: could not read the outbox");
                self.reader = None;
                return idle;
            }
        };
        if rows.is_empty() {
            return idle;
        }
        let Some(ctx) = self.repo_ctx(&rows) else {
            return idle;
        };
        let Some(reader) = self.reader() else {
            return idle;
        };
        let mut built = build::build(reader, &rows, &ctx, Micros::now());
        self.drop_invalid(&mut built);
        let full = rows.len() as u32 == BATCH_ROWS || built.deferred > 0;
        if built.sent.is_empty() {
            self.apply(&AckInput {
                settled: &built.settled,
                ..AckInput::default()
            });
            return if built.settled.is_empty() {
                idle
            } else {
                self.timing.catch_up
            };
        }
        match self.deliver(&built, signal) {
            Delivered::All => {
                self.attempt = 0;
                if full { self.timing.catch_up } else { idle }
            }
            Delivered::Stop(sleep) => sleep,
        }
    }

    /// Run the shared validator on what was built; anything it refuses is a client bug, logged
    /// at `error` and dead-lettered `client_invalid` so it can never block the outbox.
    fn drop_invalid(&self, built: &mut Built) {
        let now = Micros::now().0;
        let whole = built.batch(&built.sent, true, &new_batch_id());
        if validate_batch(&whole, now).is_ok() {
            return;
        }
        let mut keep = Vec::with_capacity(built.sent.len());
        for s in std::mem::take(&mut built.sent) {
            let one = built.batch(std::slice::from_ref(&s), false, &new_batch_id());
            match validate_batch(&one, now) {
                Ok(()) => keep.push(s),
                Err(e) => {
                    tracing::error!(error = %e, kind = %s.row.kind, "sync: built an invalid event; dead-lettered");
                    built.settled.push(Settled {
                        row: s.row,
                        action: build::Local::Dead("client_invalid"),
                    });
                }
            }
        }
        built.sent = keep;
        let rest = built.batch(&built.sent, true, &new_batch_id());
        if let Err(e) = validate_batch(&rest, now) {
            tracing::error!(error = %e, "sync: built an invalid batch; gaps dropped from it");
            built.gaps.clear();
        }
    }

    /// Push `built`, splitting on a size or unnamed-event refusal, and apply every answer.
    fn deliver(&mut self, built: &Built, signal: &Signal) -> Delivered {
        let mut queue: Vec<Vec<Sent>> = vec![built.sent.clone()];
        let mut settled_pending: &[Settled] = &built.settled;
        let mut gaps_pending = !built.gaps.is_empty();
        while let Some(mut part) = queue.pop() {
            if part.is_empty() {
                continue;
            }
            if self.must_stop(signal) {
                return Delivered::Stop(self.timing.idle_poll);
            }
            let batch = built.batch(&part, gaps_pending, &new_batch_id());
            let outcome = {
                let (client, token) = self.parts();
                engram_sync::push::push(client, token, &batch)
            };
            match outcome {
                Outcome::Acked(resp) => {
                    let gaps: &[(RepoId, u32, Micros)] =
                        if gaps_pending { &built.gaps } else { &[] };
                    let ok = self.apply(&AckInput {
                        sent: &part,
                        acks: &resp.acks,
                        settled: settled_pending,
                        gaps,
                        pushed: true,
                        ..AckInput::default()
                    });
                    if ok {
                        settled_pending = &[];
                        gaps_pending = false;
                    }
                }
                Outcome::EventRejected {
                    event: Some(e),
                    reason,
                } => {
                    let Some(pos) = part
                        .iter()
                        .position(|s| s.event.kind() == e.kind && s.event.id == e.id)
                    else {
                        continue;
                    };
                    let dead = part.remove(pos);
                    tracing::info!(kind = %e.kind, reason, "sync: the server refused one event; dead-lettered");
                    if self.apply(&AckInput {
                        settled: settled_pending,
                        dead: Some((&dead, reason.as_str())),
                        ..AckInput::default()
                    }) {
                        settled_pending = &[];
                    }
                    // The rest go again at once.
                    queue.push(part);
                }
                Outcome::EventRejected { event: None, .. } | Outcome::TooLarge => {
                    if part.len() == 1 {
                        let dead = part.remove(0);
                        if self.apply(&AckInput {
                            settled: settled_pending,
                            dead: Some((&dead, "too_large")),
                            ..AckInput::default()
                        }) {
                            settled_pending = &[];
                        }
                        continue;
                    }
                    let second = part.split_off(part.len() / 2);
                    // Oldest first: the first half is pushed next.
                    queue.push(second);
                    queue.push(part);
                }
                other => {
                    self.apply(&AckInput {
                        settled: settled_pending,
                        ..AckInput::default()
                    });
                    return Delivered::Stop(self.failed(other));
                }
            }
        }
        Delivered::All
    }

    /// Record a failed push and say how long to wait.
    fn failed(&mut self, outcome: Outcome) -> Duration {
        match outcome {
            Outcome::Transient {
                retry_after,
                message,
            } => {
                let backoff = engram_sync::backoff::delay(
                    self.attempt,
                    self.timing.backoff_cap,
                    engram_sync::backoff::jitter(),
                );
                self.attempt = self.attempt.saturating_add(1);
                let wait = retry_after.map_or(backoff, |r| r.max(backoff));
                tracing::debug!(message, ?wait, "sync: push failed; will retry");
                self.status(&Status::Error(SyncErrorClass::Transient, message));
                self.not_before = Some(Instant::now() + wait);
                wait
            }
            Outcome::DeviceRejected => {
                tracing::warn!("sync: the server rejected this device's token; run `engram login`");
                self.status(&Status::TokenRejected(MSG_401.to_owned()));
                AWAIT_LOGIN
            }
            Outcome::UserRefused => {
                tracing::warn!("sync: the server refused this device's user; pausing");
                self.status(&Status::Error(
                    SyncErrorClass::DeviceRejected,
                    MSG_403.to_owned(),
                ));
                self.refused_probe_at = Instant::now() + self.timing.refused_probe;
                self.timing.refused_probe
            }
            Outcome::Misconfigured { message } => {
                tracing::warn!(message, "sync: the server refused the request");
                self.status(&Status::Error(SyncErrorClass::Misconfigured, message));
                self.not_before = Some(Instant::now() + self.timing.misconfigured_retry);
                self.timing.misconfigured_retry
            }
            Outcome::Acked(_) | Outcome::EventRejected { .. } | Outcome::TooLarge => {
                self.timing.idle_poll
            }
        }
    }
}

enum Delivered {
    All,
    Stop(Duration),
}

fn new_batch_id() -> String {
    engram_core::BurstId::new().to_string()
}

/// Map the local hotspots answer to the wire summary. Authors, ownership and absence text are
/// left behind (design §6.6).
pub(super) fn summary_data(r: &engram_rpc::HealthResult, now: Micros) -> ViewSummaryData {
    let rows = r.hotspots.as_deref().unwrap_or_default();
    ViewSummaryData {
        computed_at: now.0,
        window_days: r
            .history
            .as_ref()
            .map_or(crate::engine::DEFAULT_WINDOW_DAYS, |h| h.window_days),
        history_measured: r.history_unmeasured_reason.is_none(),
        rows: rows
            .iter()
            .take(crate::views::health::SUMMARY_ROWS as usize)
            .map(|h| engram_wire::HotspotRow {
                path: h.path.clone(),
                churn_commits: h.churn_commits,
                dependents: h.dependents,
                cochange_fanout: h.cochange_fanout,
                engram_bursts: h.engram_bursts,
                fix_commits: h.fix_commits,
                rank: h.rank.filter(|v| v.is_finite()),
                score: h.score.as_ref().map(|s| s.value.min(100)),
            })
            .collect(),
        rows_truncated: false,
    }
}
