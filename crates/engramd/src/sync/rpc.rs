//! RPC handlers for login, logout and `engram sync …` (design §3, §5.4, §5.7, §5.7a).
//!
//! All run on an RPC connection thread, never on a capture path; each starts with
//! [`assert_off_watch_thread`] (review LOW-1). The device-login HTTP calls happen here, through
//! `engram_sync::device`, which validates everything the server returns before this module
//! sees it.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use engram_core::{
    Micros, OutboxKind, PromptSetting, RepoId, ServerRepoState, SyncErrorClass, SyncMode,
    TokenState,
};
use engram_rpc::{
    DeadLetterInfo, DoctorCheck, SyncCleared, SyncLoginInfo, SyncPollInfo, SyncRepoInfo,
    SyncStatusInfo,
};
use engram_store::{outbox, sync_config};
use engram_sync::device::{self, Poll};
use engram_sync::{Client, ServerUrl, Token};

use super::{assert_off_watch_thread, toml_gate};
use crate::engine::{Engine, RpcResult, internal, invalid, not_found, refused};

/// The device token, 0600 in the state directory.
pub const TOKEN_FILE: &str = "device.token";

/// Dead letters newer than this make `doctor` degraded; older ones are information.
const RECENT: Duration = Duration::from_secs(7 * 24 * 3_600);
/// `doctor` warns when the oldest pending row is older than this.
const STALE: Duration = Duration::from_secs(24 * 3_600);
/// Longest root-commit walk on an RPC thread.
const ROOT_WALK_MAX: u32 = 1_000_000;

/// A device login between `SyncLoginStart` and its end.
pub struct PendingLogin {
    server: ServerUrl,
    ca_bundle: Option<String>,
    device_name: String,
    device_code: String,
    expires_at: Instant,
}

impl std::fmt::Debug for PendingLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingLogin")
            .field("server", &self.server)
            .field("device_name", &self.device_name)
            .finish_non_exhaustive()
    }
}

fn client(server: &ServerUrl, ca_bundle: Option<&str>) -> RpcResult<Client> {
    Client::new(
        server,
        ca_bundle.map(Path::new),
        super::build::CLIENT_VERSION,
    )
    .map_err(|e| refused(e.0))
}

/// A device name: given, or this machine's host name; 1–64 characters, no control
/// character, secrets redacted.
fn device_name(given: Option<&str>) -> RpcResult<String> {
    let raw = match given {
        Some(n) => n.to_owned(),
        None => nix::unistd::gethostname()
            .ok()
            .and_then(|h| h.into_string().ok())
            .unwrap_or_else(|| "engram device".to_owned()),
    };
    let name: String = engram_core::secrets::redact(raw.trim())
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    if name.is_empty() {
        return Err(invalid("the device name must have 1 to 64 characters"));
    }
    Ok(name)
}

/// `SyncLoginStart`.
pub fn login_start(
    engine: &Arc<Engine>,
    server_url: &str,
    given_name: Option<&str>,
    ca_bundle: Option<&str>,
) -> RpcResult<SyncLoginInfo> {
    assert_off_watch_thread()?;
    let server = engram_sync::parse_server_url(server_url).map_err(|e| invalid(e.0))?;
    if let Some(ca) = ca_bundle
        && !Path::new(ca).is_absolute()
    {
        return Err(invalid("--ca-bundle must be an absolute path"));
    }
    let name = device_name(given_name)?;
    // Before anything is sent to the new server.
    refuse_other_server(engine, &server)?;
    let c = client(&server, ca_bundle)?;
    let auth = device::authorize(&c, &name, super::build::CLIENT_VERSION).map_err(refused)?;
    let info = SyncLoginInfo {
        server_url: server.as_str().to_owned(),
        user_code: auth.user_code.clone(),
        verification_uri: auth.verification_uri.clone(),
        verification_uri_complete: auth.verification_uri_complete.clone(),
        expires_in_secs: auth.expires_in.as_secs(),
        interval_secs: auth.interval.as_secs(),
    };
    *engine
        .sync
        .login
        .lock()
        .map_err(|_| internal("login lock"))? = Some(PendingLogin {
        server,
        ca_bundle: ca_bundle.map(str::to_owned),
        device_name: name,
        device_code: auth.device_code,
        expires_at: Instant::now() + auth.expires_in,
    });
    Ok(info)
}

/// While signed in, a login is accepted only to the same server (design §3, review SYNC-3).
///
/// Signing in again to the same server, for example after a 401, keeps the outbox and the
/// opt-ins: that is the recovery path. A different server would otherwise inherit both, so
/// events queued for one server, prompt text included, would be sent to another, and the old
/// device would stay registered. Switching servers therefore goes through `engram logout`,
/// which revokes the old device, says how many queued events it drops, and disables every
/// opt-in. URLs are compared in their normalised form, so case and a trailing slash do not
/// make a different server.
fn refuse_other_server(engine: &Arc<Engine>, server: &ServerUrl) -> RpcResult<()> {
    let cfg = engine.with_store(|s| sync_config::read(s.conn()).map_err(internal))?;
    if cfg.mode != SyncMode::Client {
        return Ok(());
    }
    let same = cfg
        .server_url
        .as_deref()
        .and_then(|u| engram_sync::parse_server_url(u).ok())
        .is_some_and(|current| current.same_server(server));
    if same {
        return Ok(());
    }
    Err(refused(format!(
        "already signed in to {} as {}; run `engram logout` first",
        cfg.server_url.as_deref().unwrap_or("another server"),
        cfg.identity.as_deref().unwrap_or("an unknown identity")
    )))
}

fn poll_state(state: &str) -> SyncPollInfo {
    SyncPollInfo {
        state: state.to_owned(),
        server_url: None,
        identity: None,
        device_id: None,
        message: None,
    }
}

/// `SyncLoginPoll`: one poll of the login in progress.
pub fn login_poll(engine: &Arc<Engine>) -> RpcResult<SyncPollInfo> {
    assert_off_watch_thread()?;
    let (server, ca, code, expired) = {
        let g = engine
            .sync
            .login
            .lock()
            .map_err(|_| internal("login lock"))?;
        let p = g
            .as_ref()
            .ok_or_else(|| refused("no login is in progress; run `engram login <server-url>`"))?;
        (
            p.server.clone(),
            p.ca_bundle.clone(),
            p.device_code.clone(),
            Instant::now() >= p.expires_at,
        )
    };
    let clear = || {
        if let Ok(mut g) = engine.sync.login.lock() {
            *g = None;
        }
    };
    if expired {
        clear();
        return Ok(poll_state("expired"));
    }
    let c = client(&server, ca.as_deref())?;
    match device::poll(&c, &code) {
        Ok(Poll::Pending) => Ok(poll_state("pending")),
        Ok(Poll::SlowDown) => Ok(poll_state("slow_down")),
        Ok(Poll::Denied) => {
            clear();
            Ok(poll_state("denied"))
        }
        Ok(Poll::Expired) => {
            clear();
            Ok(poll_state("expired"))
        }
        Ok(Poll::Approved {
            token,
            device_id,
            identity,
        }) => {
            // The lock was released while polling. Only the login this poll was for may be
            // completed: if another `engram login` replaced it meanwhile, this approval (a
            // token from `server`) is discarded rather than stored under the newer login's
            // server URL (review SYNC-7).
            let pending = {
                let mut g = engine
                    .sync
                    .login
                    .lock()
                    .map_err(|_| internal("login lock"))?;
                match g.as_ref() {
                    None => return Err(refused("the login was cancelled")),
                    Some(p) if p.device_code != code || p.server.as_str() != server.as_str() => {
                        return Err(refused(
                            "another `engram login` started while this one was waiting; this \
                             approval was discarded",
                        ));
                    }
                    Some(_) => g.take().ok_or_else(|| internal("login lock"))?,
                }
            };
            login_complete(engine, &pending, &token, &device_id, &identity)?;
            Ok(SyncPollInfo {
                state: "approved".to_owned(),
                server_url: Some(pending.server.as_str().to_owned()),
                identity: Some(identity),
                device_id: Some(device_id),
                message: None,
            })
        }
        Err(message) => Ok(SyncPollInfo {
            message: Some(message),
            ..poll_state("retry")
        }),
    }
}

/// An approved login: the token file, then client mode, then the thread.
fn login_complete(
    engine: &Arc<Engine>,
    p: &PendingLogin,
    token: &Token,
    device_id: &str,
    identity: &str,
) -> RpcResult<()> {
    assert_off_watch_thread()?;
    // Checked again: another login may have completed while this one waited for approval.
    refuse_other_server(engine, &p.server)?;
    let (state_dir, _) = engine
        .sync
        .paths()
        .ok_or_else(|| internal("the daemon has no state directory configured"))?;
    crate::private_fs::write_private(&state_dir.join(TOKEN_FILE), token.expose().as_bytes())
        .map_err(|e| {
            internal(format!(
                "could not write the device token: {e}; the device stays registered on the \
                 server and can be revoked from My devices"
            ))
        })?;
    let pending = engine.with_store(|s| {
        sync_config::set_client(
            s.conn(),
            &sync_config::ClientLogin {
                server_url: p.server.as_str(),
                ca_bundle: p.ca_bundle.as_deref(),
                device_id,
                device_name: &p.device_name,
                identity,
                now: Micros::now(),
            },
        )
        .map_err(internal)?;
        outbox::pending_count(s.conn()).map_err(internal)
    })?;
    engine.sync_gate.set_outbox_len(pending);
    engine.sync_gate.set_client(true);
    super::start(engine)?;
    tracing::info!(identity, server = %p.server, "signed in; sync is on for opted-in repositories");
    Ok(())
}

/// `SyncLogout`: back to local mode. Returns how many queued events were dropped, so a user
/// switching servers knows what never reached the old one.
pub fn logout(engine: &Arc<Engine>) -> RpcResult<SyncCleared> {
    assert_off_watch_thread()?;
    let cfg = engine.with_store(|s| sync_config::read(s.conn()).map_err(internal))?;
    let token_path = engine.sync.paths().map(|(dir, _)| dir.join(TOKEN_FILE));
    // Best effort, 5 s: the server learns this device is gone. Logout proceeds whatever it says.
    if let (Some(url), Some(path)) = (cfg.server_url.as_deref(), token_path.as_ref())
        && let Ok(text) = std::fs::read_to_string(path)
        && let Ok(token) = Token::parse(&text)
        && let Ok(server) = engram_sync::parse_server_url(url)
        && let Ok(c) = client(&server, cfg.ca_bundle.as_deref())
        && let Err(e) = engram_sync::push::revoke_self(&c, &token)
    {
        tracing::info!(
            error = e,
            "could not tell the server this device signed out"
        );
    }
    // Gate first, so nothing new is queued behind the delete.
    engine.sync_gate.set_client(false);
    for w in engine.watched_list() {
        w.set_sync_enabled(false);
    }
    let now = Micros::now();
    let dropped = engine.with_store(|s| {
        let tx = s.conn().unchecked_transaction().map_err(internal)?;
        let dropped = outbox::pending_count(&tx).map_err(internal)?;
        outbox::delete_all(&tx).map_err(internal)?;
        tx.execute("DELETE FROM sync_view_summary", [])
            .map_err(internal)?;
        sync_config::set_local(&tx, now).map_err(internal)?;
        // Opt-in rows are kept, all disabled, so a later login re-enables nothing silently.
        sync_config::disable_all(&tx, now).map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(dropped)
    })?;
    if let Some(path) = token_path {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(internal(format!(
                    "could not delete {}: {e}",
                    path.display()
                )));
            }
        }
    }
    engine.sync_gate.set_outbox_len(0);
    if let Ok(mut g) = engine.sync.login.lock() {
        *g = None;
    }
    super::stop(engine, Duration::from_secs(3))?;
    Ok(SyncCleared { removed: dropped })
}

/// The repository a sync command names: attached (resolved like every other command), or
/// recorded but not attached, by its root path.
fn repo_for(
    engine: &Arc<Engine>,
    path: Option<&str>,
) -> RpcResult<(RepoId, Option<Arc<crate::repo::Watched>>, String)> {
    match engine.resolve(path) {
        Ok(w) => Ok((w.repo_id, Some(w.clone()), w.root.display().to_string())),
        Err(e) => {
            let Some(p) = path else { return Err(e) };
            let root =
                std::fs::canonicalize(p).map_or_else(|_| p.to_owned(), |c| c.display().to_string());
            let found: Option<RepoId> = engine.with_store(|s| {
                use rusqlite::OptionalExtension;
                s.conn()
                    .query_row("SELECT id FROM repo WHERE root_path = ?1", [&root], |r| {
                        r.get(0)
                    })
                    .optional()
                    .map_err(internal)
            })?;
            found.map(|id| (id, None, root)).ok_or(e)
        }
    }
}

fn parse_prompts(s: &str) -> RpcResult<PromptSetting> {
    s.parse()
        .map_err(|_| invalid("prompts must be `include` or `exclude`"))
}

/// `SyncEnable`.
pub fn enable(
    engine: &Arc<Engine>,
    path: Option<&str>,
    prompts: Option<&str>,
    display_name: Option<&str>,
) -> RpcResult<SyncRepoInfo> {
    assert_off_watch_thread()?;
    let mode = engine.with_store(|s| sync_config::read(s.conn()).map_err(internal))?;
    if mode.mode != SyncMode::Client {
        return Err(refused(
            "this machine is in local mode; run `engram login <server-url>` first",
        ));
    }
    let w = engine.resolve(path)?;
    let toml = toml_gate::read(&w.root);
    if !toml.allow {
        return Err(refused(
            "this repository's committed engram.toml forbids sync ([sync] allow = false, or a \
             [sync] line engram does not understand)",
        ));
    }
    let worktree = w.open_worktree()?;
    let root = engram_git::root_commit(&worktree, ROOT_WALK_MAX)
        .map_err(internal)?
        .ok_or_else(|| {
            refused(
                "this repository has no commits yet; commit once, then run `engram sync enable`",
            )
        })?;
    let prompts = prompts.map(parse_prompts).transpose()?;
    let name = match display_name {
        Some(n) => n.trim().to_owned(),
        None => w.root.file_name().map_or_else(
            || "repository".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        ),
    };
    if name.is_empty() || name.chars().count() > 128 || name.chars().any(char::is_control) {
        return Err(invalid(
            "the display name must have 1 to 128 printable characters",
        ));
    }
    let now = Micros::now();
    engine.with_store(|s| {
        let tx = s.conn().unchecked_transaction().map_err(internal)?;
        tx.execute(
            "UPDATE repo SET root_commit_sha = ?2 WHERE id = ?1",
            rusqlite::params![w.repo_id, root.to_string()],
        )
        .map_err(internal)?;
        sync_config::enable_repo(&tx, w.repo_id, prompts, &name, now).map_err(internal)?;
        tx.commit().map_err(internal)
    })?;
    w.set_sync_enabled(true);
    super::start_if_client(engine)?;
    engine.sync.wake(false)?;
    repo_info(engine, w.repo_id, Some(&w.root.display().to_string()))
}

/// `SyncDisable`: opt out, and drop everything queued for the repository.
pub fn disable(engine: &Arc<Engine>, path: Option<&str>) -> RpcResult<SyncRepoInfo> {
    assert_off_watch_thread()?;
    let (repo, w, root) = repo_for(engine, path)?;
    let now = Micros::now();
    let pending = engine.with_store(|s| {
        let tx = s.conn().unchecked_transaction().map_err(internal)?;
        if !sync_config::disable_repo(&tx, repo, now).map_err(internal)? {
            return Err(not_found("this repository is not opted in to sync"));
        }
        let (pending, _dead) = outbox::delete_for_repo(&tx, repo).map_err(internal)?;
        tx.execute("DELETE FROM sync_view_summary WHERE repo_id = ?1", [repo])
            .map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(pending)
    })?;
    if let Some(w) = w {
        w.set_sync_enabled(false);
    }
    engine.sync_gate.note_acked(pending);
    repo_info(engine, repo, Some(&root))
}

/// `SyncPrompts`.
pub fn set_prompts(
    engine: &Arc<Engine>,
    path: Option<&str>,
    prompts: &str,
) -> RpcResult<SyncRepoInfo> {
    assert_off_watch_thread()?;
    let setting = parse_prompts(prompts)?;
    let (repo, _, root) = repo_for(engine, path)?;
    let found = engine.with_store(|s| {
        sync_config::set_prompts(s.conn(), repo, setting, Micros::now()).map_err(internal)
    })?;
    if !found {
        return Err(not_found(
            "this repository is not opted in to sync; run `engram sync enable` there",
        ));
    }
    repo_info(engine, repo, Some(&root))
}

fn repo_row_info(r: &sync_config::SyncRepo, root: Option<String>, pending: u64) -> SyncRepoInfo {
    let forced = root
        .as_deref()
        .is_some_and(|p| toml_gate::read(Path::new(p)).force_exclude);
    SyncRepoInfo {
        repo_id: r.repo.to_string(),
        root,
        display_name: r.display_name.clone(),
        enabled: r.enabled,
        prompts: r.prompts.as_str().to_owned(),
        prompts_forced_out: forced,
        server_state: r.server_state.as_str().to_owned(),
        pending,
        gap_count: r.gap_count,
    }
}

fn repo_info(engine: &Arc<Engine>, repo: RepoId, root: Option<&str>) -> RpcResult<SyncRepoInfo> {
    let (row, pending) = engine.with_store(|s| {
        let row = sync_config::repo(s.conn(), repo)
            .map_err(internal)?
            .ok_or_else(|| not_found("this repository is not opted in to sync"))?;
        let pending = outbox::pending_of(s.conn(), repo).map_err(internal)?;
        Ok((row, pending))
    })?;
    Ok(repo_row_info(&row, root.map(str::to_owned), pending))
}

fn micros_of(d: Duration) -> i64 {
    i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

/// `SyncStatus`.
pub fn status(engine: &Arc<Engine>) -> RpcResult<SyncStatusInfo> {
    assert_off_watch_thread()?;
    let now = Micros::now();
    let (cfg, repos, counts) = engine.with_store(|s| {
        let c = s.conn();
        let cfg = sync_config::read(c).map_err(internal)?;
        let mut repos = Vec::new();
        for r in sync_config::repos(c).map_err(internal)? {
            let root: Option<String> = c
                .query_row("SELECT root_path FROM repo WHERE id = ?1", [r.repo], |x| {
                    x.get(0)
                })
                .ok();
            let pending = outbox::pending_of(c, r.repo).map_err(internal)?;
            repos.push((r, root, pending));
        }
        let counts = outbox::counts(c, Micros(now.0 - micros_of(RECENT))).map_err(internal)?;
        Ok((cfg, repos, counts))
    })?;
    Ok(SyncStatusInfo {
        mode: cfg.mode.as_str().to_owned(),
        server_url: cfg.server_url,
        identity: cfg.identity,
        device_name: cfg.device_name,
        device_id: cfg.device_id,
        token_state: cfg.token_state.as_str().to_owned(),
        sync_thread: if engine.sync.is_running() {
            "running"
        } else {
            "stopped"
        }
        .to_owned(),
        repos: repos
            .into_iter()
            .map(|(r, root, pending)| repo_row_info(&r, root, pending))
            .collect(),
        pending: counts.pending,
        oldest_pending_age_secs: counts
            .oldest_pending
            .map(|t| u64::try_from((now.0 - t.0).max(0) / 1_000_000).unwrap_or(0)),
        dead_letters: counts.dead,
        dead_letters_recent: counts.dead_recent,
        last_push_at: cfg.last_push_at.map(|t| t.0),
        last_error: cfg.last_error,
        last_error_class: cfg.last_error_class.map(|c| c.as_str().to_owned()),
    })
}

/// `SyncDeadLetters`: newest first, at most 500.
pub fn dead_letters(engine: &Arc<Engine>) -> RpcResult<Vec<DeadLetterInfo>> {
    assert_off_watch_thread()?;
    engine.with_store(|s| {
        let c = s.conn();
        let rows = outbox::dead_letters(c, 500).map_err(internal)?;
        let mut names: std::collections::HashMap<RepoId, String> = Default::default();
        let mut out = Vec::with_capacity(rows.len());
        for d in rows {
            let name = names
                .entry(d.repo)
                .or_insert_with(|| {
                    sync_config::repo(c, d.repo)
                        .ok()
                        .flatten()
                        .map_or_else(|| d.repo.to_string(), |r| r.display_name)
                })
                .clone();
            out.push(DeadLetterInfo {
                kind: d.kind.as_str().to_owned(),
                subject_id: d.subject,
                repo: name,
                reason: d.reason,
                dead_at: d.dead_at.map(|t| t.0),
            });
        }
        Ok(out)
    })
}

/// `SyncClearDead`: one `DELETE … WHERE state = 'dead'`.
pub fn clear_dead(engine: &Arc<Engine>) -> RpcResult<SyncCleared> {
    assert_off_watch_thread()?;
    let removed = engine.with_store(|s| {
        let tx = s.conn().unchecked_transaction().map_err(internal)?;
        let n = outbox::clear_dead(&tx).map_err(internal)?;
        // Summaries that only a dead letter referenced are never needed again.
        tx.execute(
            "DELETE FROM sync_view_summary
              WHERE id NOT IN (SELECT subject_id FROM sync_outbox WHERE kind = ?1)",
            [OutboxKind::ViewSummary],
        )
        .map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(n)
    })?;
    Ok(SyncCleared { removed })
}

/// The `doctor` checks of design §5.7a. Empty in local mode, so local `doctor` output is
/// exactly what it was.
pub fn doctor_checks(engine: &Arc<Engine>) -> RpcResult<Vec<DoctorCheck>> {
    assert_off_watch_thread()?;
    let s = status(engine)?;
    if s.mode != SyncMode::Client.as_str() {
        return Ok(Vec::new());
    }
    let mut checks = Vec::new();
    let rejected = s.token_state == TokenState::Rejected.as_str()
        || s.last_error_class.as_deref() == Some(SyncErrorClass::DeviceRejected.as_str());
    checks.push(DoctorCheck {
        name: "sync device".into(),
        ok: !rejected,
        detail: if rejected {
            s.last_error
                .clone()
                .unwrap_or_else(|| super::thread::MSG_401.to_owned())
        } else {
            format!(
                "signed in as {} on {}",
                s.identity.as_deref().unwrap_or("?"),
                s.server_url.as_deref().unwrap_or("?")
            )
        },
    });
    let misconfigured =
        s.last_error_class.as_deref() == Some(SyncErrorClass::Misconfigured.as_str());
    checks.push(DoctorCheck {
        name: "sync server".into(),
        ok: !misconfigured,
        detail: if misconfigured {
            s.last_error.clone().unwrap_or_default()
        } else if let Some(e) = &s.last_error {
            format!("last attempt: {e}")
        } else {
            "reachable at the last push".into()
        },
    });
    let stale = s
        .oldest_pending_age_secs
        .is_some_and(|a| a > STALE.as_secs());
    checks.push(DoctorCheck {
        name: "sync backlog".into(),
        ok: !stale,
        detail: match s.oldest_pending_age_secs {
            Some(age) if stale => format!(
                "{} event(s) waiting; the oldest is {} h old",
                s.pending,
                age / 3_600
            ),
            Some(_) => format!("{} event(s) waiting", s.pending),
            None => "nothing waiting".into(),
        },
    });
    checks.push(DoctorCheck {
        name: "sync dead letters".into(),
        ok: s.dead_letters_recent == 0,
        detail: if s.dead_letters_recent > 0 {
            format!(
                "{} event(s) refused in the last 7 days; see `engram sync dead-letters`",
                s.dead_letters_recent
            )
        } else if s.dead_letters > 0 {
            format!(
                "{} dead letters, none in the last 7 days; see `engram sync dead-letters`",
                s.dead_letters
            )
        } else {
            "none".into()
        },
    });
    for r in &s.repos {
        if !r.enabled {
            continue;
        }
        let refused = r.server_state != ServerRepoState::Ok.as_str();
        let gaps = r.gap_count > 0;
        if refused || gaps {
            checks.push(DoctorCheck {
                name: format!("sync {}", r.display_name),
                ok: false,
                detail: match (r.server_state.as_str(), gaps) {
                    ("disabled", _) => {
                        "an admin disabled this repository on the server; nothing is sent".into()
                    }
                    ("forbidden", _) => {
                        "the committed engram.toml forbids sync here; nothing is sent".into()
                    }
                    _ => format!(
                        "at least {} event(s) were not queued because the outbox was full",
                        r.gap_count
                    ),
                },
            });
        }
    }
    Ok(checks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use engram_store::Store;

    fn engine_with_repo() -> (Arc<Engine>, RepoId) {
        let engine = Engine::new(Store::open_in_memory().unwrap());
        let repo = RepoId::new();
        engine
            .with_store(|s| {
                s.conn()
                    .execute(
                        "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json,
                                          policy_hash, created_at, updated_at)
                         VALUES (?1, '/nonexistent/w', '/w/.git', '/w/.git', '{}', 'p', 0, 0)",
                        [repo],
                    )
                    .unwrap();
                sync_config::enable_repo(s.conn(), repo, None, "w", Micros(0)).unwrap();
                sync_config::set_client(
                    s.conn(),
                    &sync_config::ClientLogin {
                        server_url: "http://127.0.0.1:9",
                        ca_bundle: None,
                        device_id: "1",
                        device_name: "d",
                        identity: "github:octocat",
                        now: Micros(0),
                    },
                )
                .unwrap();
                Ok(())
            })
            .unwrap();
        engine.sync_gate.set_client(true);
        (engine, repo)
    }

    fn enqueue(engine: &Engine, repo: RepoId, n: usize) {
        for _ in 0..n {
            let added = engine
                .with_store(|s| {
                    outbox::enqueue(
                        s.conn(),
                        &outbox::Enqueue {
                            repo,
                            kind: OutboxKind::Intent,
                            subject: &engram_core::IntentId::new().to_string(),
                            now: Micros::now(),
                        },
                    )
                    .map_err(internal)
                })
                .unwrap();
            engine.sync_gate.note_enqueued(u64::from(added));
        }
    }

    fn pending(engine: &Engine) -> u64 {
        engine
            .with_store(|s| outbox::pending_count(s.conn()).map_err(internal))
            .unwrap()
    }

    #[test]
    fn disable_deletes_the_rows_and_keeps_the_counter_true() {
        let (engine, repo) = engine_with_repo();
        enqueue(&engine, repo, 5);
        let info = disable(&engine, Some("/nonexistent/w")).unwrap();
        assert!(!info.enabled);
        assert_eq!(pending(&engine), 0);
        assert_eq!(engine.sync_gate.outbox_len(), pending(&engine));
    }

    #[test]
    fn logout_goes_local_and_empties_the_outbox() {
        let (engine, repo) = engine_with_repo();
        enqueue(&engine, repo, 3);
        assert_eq!(logout(&engine).unwrap().removed, 3, "logout reports what it drops");
        assert_eq!(pending(&engine), 0);
        assert_eq!(engine.sync_gate.outbox_len(), 0);
        assert!(!engine.sync_gate.is_client());
        let s = status(&engine).unwrap();
        assert_eq!((s.mode.as_str(), s.token_state.as_str()), ("local", "none"));
        assert!(!s.repos[0].enabled, "opt-ins are kept, all disabled");
        assert_eq!(s.sync_thread, "stopped");
        assert!(
            doctor_checks(&engine).unwrap().is_empty(),
            "local doctor is unchanged"
        );
    }

    #[test]
    fn status_and_doctor_report_a_rejected_device_and_recent_dead_letters() {
        let (engine, repo) = engine_with_repo();
        enqueue(&engine, repo, 2);
        engine
            .with_store(|s| {
                let row = outbox::pending_batch(s.conn(), 1).unwrap().remove(0);
                outbox::ack_dead(s.conn(), row.seq, row.touch, "bad_path", Micros::now()).unwrap();
                sync_config::set_token_state(s.conn(), TokenState::Rejected, Micros::now())
                    .unwrap();
                Ok(())
            })
            .unwrap();
        let s = status(&engine).unwrap();
        assert_eq!(
            (s.pending, s.dead_letters, s.dead_letters_recent),
            (1, 1, 1)
        );
        let checks = doctor_checks(&engine).unwrap();
        let device = checks.iter().find(|c| c.name == "sync device").unwrap();
        assert!(!device.ok);
        assert!(
            device.detail.contains("device rejected"),
            "{}",
            device.detail
        );
        assert!(
            !checks
                .iter()
                .find(|c| c.name == "sync dead letters")
                .unwrap()
                .ok
        );
        let letters = dead_letters(&engine).unwrap();
        assert_eq!(letters.len(), 1);
        assert_eq!(letters[0].repo, "w");
        assert_eq!(clear_dead(&engine).unwrap().removed, 1);
        assert!(dead_letters(&engine).unwrap().is_empty());
    }

    #[test]
    fn prompts_can_be_set_only_on_an_opted_in_repository() {
        let (engine, _) = engine_with_repo();
        let info = set_prompts(&engine, Some("/nonexistent/w"), "exclude").unwrap();
        assert_eq!(info.prompts, "exclude");
        assert!(set_prompts(&engine, Some("/nonexistent/w"), "everything").is_err());
    }

    #[test]
    fn enable_refuses_local_mode_and_login_refuses_a_plain_http_server() {
        let engine = Engine::new(Store::open_in_memory().unwrap());
        let e = enable(&engine, None, None, None).unwrap_err();
        assert!(e.message.contains("local mode"), "{}", e.message);
        let e = login_start(&engine, "http://engram.example", None, None).unwrap_err();
        assert!(
            e.message.contains("http:// is allowed only"),
            "{}",
            e.message
        );
        let e = login_poll(&engine).unwrap_err();
        assert!(
            e.message.contains("no login is in progress"),
            "{}",
            e.message
        );
    }

    /// A one-request HTTP server that approves a device-token poll. `during` runs after the
    /// request arrived and before the answer is sent, i.e. while `login_poll` waits.
    fn approving_server(during: impl FnOnce() + Send + 'static) -> ServerUrl {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len = text
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            during();
            let body = format!(
                r#"{{"access_token":"engd_{}","device_id":"7","identity":"github:octocat"}}"#,
                "a".repeat(64)
            );
            write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        engram_sync::parse_server_url(&url).unwrap()
    }

    fn pending_login(server: ServerUrl, code: &str) -> PendingLogin {
        PendingLogin {
            server,
            ca_bundle: None,
            device_name: "d".into(),
            device_code: code.into(),
            expires_at: Instant::now() + Duration::from_secs(600),
        }
    }

    #[test]
    fn an_approval_for_a_login_replaced_while_polling_is_discarded() {
        // Review SYNC-7: server A approves, but a second `engram login` to server B started
        // while the poll was waiting. A's token must not be stored under B's URL.
        let engine = Engine::new(Store::open_in_memory().unwrap());
        let other = engram_sync::parse_server_url("https://b.example").unwrap();
        let e2 = engine.clone();
        let a = approving_server(move || {
            *e2.sync.login.lock().unwrap() = Some(pending_login(other, "code-b"));
        });
        *engine.sync.login.lock().unwrap() = Some(pending_login(a, "code-a"));
        let err = login_poll(&engine).unwrap_err();
        assert!(err.message.contains("discarded"), "{}", err.message);
        let kept = engine.sync.login.lock().unwrap();
        assert_eq!(
            kept.as_ref().map(|p| p.device_code.as_str()),
            Some("code-b"),
            "the newer login is left to finish"
        );
        drop(kept);
        assert_eq!(status(&engine).unwrap().mode, "local");

        // The login the poll was for is completed (here it stops at the missing state
        // directory of an in-memory test engine, past the check).
        let a = approving_server(|| {});
        *engine.sync.login.lock().unwrap() = Some(pending_login(a, "code-a"));
        let err = login_poll(&engine).unwrap_err();
        assert!(err.message.contains("no state directory"), "{}", err.message);
    }

    #[test]
    fn while_signed_in_only_the_same_server_is_accepted() {
        // Review SYNC-3. Signed in to http://127.0.0.1:9 as github:octocat.
        let (engine, repo) = engine_with_repo();
        enqueue(&engine, repo, 2);
        let e = login_start(&engine, "http://127.0.0.1:10", None, None).unwrap_err();
        assert_eq!(
            e.message,
            "already signed in to http://127.0.0.1:9 as github:octocat; run `engram logout` first"
        );
        assert!(
            refuse_other_server(
                &engine,
                &engram_sync::parse_server_url("HTTP://127.0.0.1:9/").unwrap()
            )
            .is_ok(),
            "the same server, spelled differently"
        );
        assert_eq!(pending(&engine), 2);
        let s = status(&engine).unwrap();
        assert_eq!(s.server_url.as_deref(), Some("http://127.0.0.1:9"));
        assert!(s.repos[0].enabled);
    }

    #[test]
    fn a_device_name_is_bounded_redacted_and_never_empty() {
        assert_eq!(device_name(Some("  my laptop ")).unwrap(), "my laptop");
        assert_eq!(device_name(Some(&"x".repeat(100))).unwrap().len(), 64);
        assert!(
            device_name(Some("ghp_secret"))
                .unwrap()
                .contains("[REDACTED")
        );
        assert!(device_name(Some("\u{1b}\u{7}")).is_err());
        assert!(!device_name(None).unwrap().is_empty());
    }
}
