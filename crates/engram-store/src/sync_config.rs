//! The machine's sync settings (`sync_config`, a singleton) and per-clone opt-in
//! (`sync_repo`).
//!
//! No `sync_config` row means local mode, which is how every install that predates
//! migration 0006 stays local with no action. Nothing here is read on the capture path:
//! the daemon loads what it needs into atomics at start and when an RPC changes it.

use engram_core::{
    Micros, PromptSetting, RepoId, ServerRepoState, SyncErrorClass, SyncMode, TokenState,
};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::Result;

/// The singleton row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncConfig {
    pub mode: SyncMode,
    pub server_url: Option<String>,
    pub ca_bundle: Option<String>,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub identity: Option<String>,
    pub token_state: TokenState,
    pub last_push_at: Option<Micros>,
    pub last_error: Option<String>,
    pub last_error_class: Option<SyncErrorClass>,
    pub last_error_at: Option<Micros>,
    pub updated_at: Micros,
}

impl SyncConfig {
    /// What an absent row means.
    #[must_use]
    pub const fn local() -> Self {
        Self {
            mode: SyncMode::Local,
            server_url: None,
            ca_bundle: None,
            device_id: None,
            device_name: None,
            identity: None,
            token_state: TokenState::None,
            last_push_at: None,
            last_error: None,
            last_error_class: None,
            last_error_at: None,
            updated_at: Micros::ZERO,
        }
    }
}

/// The row, or [`SyncConfig::local`] when there is none.
pub fn read(conn: &Connection) -> Result<SyncConfig> {
    let row = conn
        .query_row(
            "SELECT mode, server_url, ca_bundle, device_id, device_name, identity, token_state,
                    last_push_at, last_error, last_error_class, last_error_at, updated_at
               FROM sync_config WHERE id = 1",
            [],
            |r| {
                Ok(SyncConfig {
                    mode: r.get(0)?,
                    server_url: r.get(1)?,
                    ca_bundle: r.get(2)?,
                    device_id: r.get(3)?,
                    device_name: r.get(4)?,
                    identity: r.get(5)?,
                    token_state: r.get(6)?,
                    last_push_at: r.get(7)?,
                    last_error: r.get(8)?,
                    last_error_class: r.get(9)?,
                    last_error_at: r.get(10)?,
                    updated_at: r.get(11)?,
                })
            },
        )
        .optional()?;
    Ok(row.unwrap_or_else(SyncConfig::local))
}

/// What a successful device login records.
#[derive(Debug, Clone, Copy)]
pub struct ClientLogin<'a> {
    pub server_url: &'a str,
    pub ca_bundle: Option<&'a str>,
    pub device_id: &'a str,
    pub device_name: &'a str,
    pub identity: &'a str,
    pub now: Micros,
}

/// Switch to client mode with a fresh, accepted token.
pub fn set_client(conn: &Connection, l: &ClientLogin<'_>) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_config(id, mode, server_url, ca_bundle, device_id, device_name, identity,
                                 token_state, last_error, last_error_class, last_error_at, updated_at)
         VALUES (1, 'client', ?1, ?2, ?3, ?4, ?5, 'ok', NULL, NULL, NULL, ?6)
         ON CONFLICT(id) DO UPDATE SET
             mode = 'client', server_url = ?1, ca_bundle = ?2, device_id = ?3, device_name = ?4,
             identity = ?5, token_state = 'ok', last_error = NULL, last_error_class = NULL,
             last_error_at = NULL, updated_at = ?6",
        params![l.server_url, l.ca_bundle, l.device_id, l.device_name, l.identity, l.now],
    )?;
    Ok(())
}

/// Back to local mode. The server URL and identity are kept for display ("was signed in
/// as …"); the token state is `none` because the token file is deleted with this.
pub fn set_local(conn: &Connection, now: Micros) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_config(id, mode, token_state, updated_at) VALUES (1, 'local', 'none', ?1)
         ON CONFLICT(id) DO UPDATE SET mode = 'local', token_state = 'none',
             last_error = NULL, last_error_class = NULL, last_error_at = NULL, updated_at = ?1",
        [now],
    )?;
    Ok(())
}

/// Whether the machine is in client mode, read inside the caller's transaction.
pub fn is_client(conn: &Connection) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sync_config WHERE id = 1 AND mode = 'client'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

// The four writers below record what the sync thread learned from a push. Each applies only
// in client mode: a push or probe that was in flight when `engram logout` committed must not
// leave a token state, a push time or an error on the local-mode row (review SYNC-4).

/// The token state, in client mode only.
pub fn set_token_state(conn: &Connection, state: TokenState, now: Micros) -> Result<()> {
    conn.execute(
        "UPDATE sync_config SET token_state = ?1, updated_at = ?2 WHERE id = 1 AND mode = 'client'",
        params![state, now],
    )?;
    Ok(())
}

/// A push (or probe) succeeded: clear the error and stamp `last_push_at`. Client mode only.
pub fn record_push_ok(conn: &Connection, now: Micros) -> Result<()> {
    conn.execute(
        "UPDATE sync_config SET last_push_at = ?1, last_error = NULL, last_error_class = NULL,
                last_error_at = NULL, updated_at = ?1 WHERE id = 1 AND mode = 'client'",
        [now],
    )?;
    Ok(())
}

/// Clear the error without claiming a push happened (a 200 from the status probe). Client
/// mode only.
pub fn clear_error(conn: &Connection, now: Micros) -> Result<()> {
    conn.execute(
        "UPDATE sync_config SET last_error = NULL, last_error_class = NULL, last_error_at = NULL,
                updated_at = ?1 WHERE id = 1 AND mode = 'client'",
        [now],
    )?;
    Ok(())
}

/// Record a failed push. `message` must already be sanitised; it is shown by
/// `sync status` and `doctor` and must never hold a token or a response body. Client mode
/// only.
pub fn record_error(
    conn: &Connection,
    class: SyncErrorClass,
    message: &str,
    now: Micros,
) -> Result<()> {
    conn.execute(
        "UPDATE sync_config SET last_error = ?1, last_error_class = ?2, last_error_at = ?3,
                updated_at = ?3 WHERE id = 1 AND mode = 'client'",
        params![message, class, now],
    )?;
    Ok(())
}

/// One `sync_repo` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRepo {
    pub repo: RepoId,
    pub enabled: bool,
    pub prompts: PromptSetting,
    pub display_name: String,
    pub enabled_at: Micros,
    pub server_state: ServerRepoState,
    pub gap_count: u32,
    pub gap_since: Option<Micros>,
    pub next_view_at: Option<Micros>,
    pub updated_at: Micros,
}

const REPO_COLUMNS: &str = "repo_id, enabled, prompts, display_name, enabled_at, server_state,
                            gap_count, gap_since, next_view_at, updated_at";

fn sync_repo(r: &rusqlite::Row<'_>) -> rusqlite::Result<SyncRepo> {
    let gap: i64 = r.get(6)?;
    Ok(SyncRepo {
        repo: r.get(0)?,
        enabled: r.get::<_, i64>(1)? == 1,
        prompts: r.get(2)?,
        display_name: r.get(3)?,
        enabled_at: r.get(4)?,
        server_state: r.get(5)?,
        gap_count: u32::try_from(gap.max(0)).unwrap_or(u32::MAX),
        gap_since: r.get(7)?,
        next_view_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

pub fn repo(conn: &Connection, repo: RepoId) -> Result<Option<SyncRepo>> {
    Ok(conn
        .query_row(
            &format!("SELECT {REPO_COLUMNS} FROM sync_repo WHERE repo_id = ?1"),
            [repo],
            sync_repo,
        )
        .optional()?)
}

pub fn repos(conn: &Connection) -> Result<Vec<SyncRepo>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REPO_COLUMNS} FROM sync_repo ORDER BY display_name, repo_id"
    ))?;
    let rows = stmt
        .query_map([], sync_repo)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Whether events of this repository should be enqueued, read from SQL. The engine reads
/// the same thing from memory (`Watched.sync_enabled`); this is for callers that have no
/// attached `Watched`, which never run on a watch thread.
pub fn is_enabled(conn: &Connection, repo: RepoId) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sync_repo WHERE repo_id = ?1 AND enabled = 1 AND server_state = 'ok'",
            [repo],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Opt a repository in (or back in). `enabled_at = now`, so nothing older is ever pushed
/// (no backfill), and the first hotspots summary is due at once. `prompts = None` keeps
/// the existing setting (or `include` for a new row), so re-enabling never silently
/// widens what is sent.
pub fn enable_repo(
    conn: &Connection,
    repo: RepoId,
    prompts: Option<PromptSetting>,
    display_name: &str,
    now: Micros,
) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_repo(repo_id, enabled, prompts, display_name, enabled_at, server_state,
                               next_view_at, updated_at)
         VALUES (?1, 1, COALESCE(?2, 'include'), ?3, ?4, 'ok', ?4, ?4)
         ON CONFLICT(repo_id) DO UPDATE SET
             enabled = 1, prompts = COALESCE(?2, prompts), display_name = ?3, enabled_at = ?4,
             server_state = 'ok', next_view_at = ?4, updated_at = ?4",
        params![repo, prompts, display_name, now],
    )?;
    Ok(())
}

/// Opt a repository out. Returns whether a row existed.
pub fn disable_repo(conn: &Connection, repo: RepoId, now: Micros) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE sync_repo SET enabled = 0, updated_at = ?2 WHERE repo_id = ?1",
        params![repo, now],
    )? == 1)
}

/// Every repository opted out (logout). Rows are kept so a later login re-enables nothing.
pub fn disable_all(conn: &Connection, now: Micros) -> Result<()> {
    conn.execute("UPDATE sync_repo SET enabled = 0, updated_at = ?1", [now])?;
    Ok(())
}

/// Returns whether a row existed.
pub fn set_prompts(
    conn: &Connection,
    repo: RepoId,
    prompts: PromptSetting,
    now: Micros,
) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE sync_repo SET prompts = ?2, updated_at = ?3 WHERE repo_id = ?1",
        params![repo, prompts, now],
    )? == 1)
}

pub fn set_server_state(
    conn: &Connection,
    repo: RepoId,
    state: ServerRepoState,
    now: Micros,
) -> Result<()> {
    conn.execute(
        "UPDATE sync_repo SET server_state = ?2, updated_at = ?3 WHERE repo_id = ?1",
        params![repo, state, now],
    )?;
    Ok(())
}

/// Subtract the gap count a batch reported, never reset: increments made by the watch
/// thread while the push was in flight survive.
pub fn subtract_gap(conn: &Connection, repo: RepoId, sent: u32) -> Result<()> {
    conn.execute(
        "UPDATE sync_repo
            SET gap_count = MAX(gap_count - ?2, 0),
                gap_since = CASE WHEN gap_count - ?2 <= 0 THEN NULL ELSE gap_since END
          WHERE repo_id = ?1",
        params![repo, sent],
    )?;
    Ok(())
}

pub fn set_next_view_at(conn: &Connection, repo: RepoId, at: Micros) -> Result<()> {
    conn.execute(
        "UPDATE sync_repo SET next_view_at = ?2 WHERE repo_id = ?1",
        params![repo, at],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    fn repo_row(conn: &Connection) -> RepoId {
        let id = RepoId::new();
        conn.execute(
            "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                              created_at, updated_at)
             VALUES (?1, '/w/' || ?1, '/w/.git', '/w/.git', '{}', 'p', 0, 0)",
            [id],
        )
        .unwrap();
        id
    }

    #[test]
    fn no_row_reads_as_local() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(read(s.conn()).unwrap(), SyncConfig::local());
    }

    #[test]
    fn login_then_logout_round_trips_the_mode() {
        let s = Store::open_in_memory().unwrap();
        let c = s.conn();
        set_client(
            c,
            &ClientLogin {
                server_url: "https://engram.example",
                ca_bundle: None,
                device_id: "7",
                device_name: "laptop",
                identity: "github:octocat",
                now: Micros(5),
            },
        )
        .unwrap();
        let cfg = read(c).unwrap();
        assert_eq!(cfg.mode, SyncMode::Client);
        assert_eq!(cfg.token_state, TokenState::Ok);
        record_error(c, SyncErrorClass::Transient, "timed out", Micros(6)).unwrap();
        assert_eq!(
            read(c).unwrap().last_error_class,
            Some(SyncErrorClass::Transient)
        );
        record_push_ok(c, Micros(7)).unwrap();
        let cfg = read(c).unwrap();
        assert_eq!((cfg.last_push_at, cfg.last_error), (Some(Micros(7)), None));
        assert!(is_client(c).unwrap());
        set_local(c, Micros(8)).unwrap();
        let cfg = read(c).unwrap();
        assert_eq!(
            (cfg.mode, cfg.token_state),
            (SyncMode::Local, TokenState::None)
        );
        assert!(!is_client(c).unwrap());
        // A push answered after the logout leaves nothing on the local-mode row.
        set_token_state(c, TokenState::Rejected, Micros(9)).unwrap();
        record_error(c, SyncErrorClass::DeviceRejected, "401", Micros(9)).unwrap();
        record_push_ok(c, Micros(9)).unwrap();
        clear_error(c, Micros(9)).unwrap();
        assert_eq!(read(c).unwrap(), cfg);
    }

    #[test]
    fn re_enabling_keeps_an_excluded_prompt_setting() {
        let s = Store::open_in_memory().unwrap();
        let c = s.conn();
        let r = repo_row(c);
        enable_repo(c, r, None, "w", Micros(1)).unwrap();
        assert_eq!(repo(c, r).unwrap().unwrap().prompts, PromptSetting::Include);
        assert!(set_prompts(c, r, PromptSetting::Exclude, Micros(2)).unwrap());
        assert!(disable_repo(c, r, Micros(3)).unwrap());
        assert!(!is_enabled(c, r).unwrap());
        enable_repo(c, r, None, "w", Micros(4)).unwrap();
        let row = repo(c, r).unwrap().unwrap();
        assert_eq!(row.prompts, PromptSetting::Exclude);
        assert_eq!(
            (row.enabled_at, row.next_view_at),
            (Micros(4), Some(Micros(4)))
        );
        assert!(is_enabled(c, r).unwrap());
        set_server_state(c, r, ServerRepoState::Disabled, Micros(5)).unwrap();
        assert!(!is_enabled(c, r).unwrap());
    }

    #[test]
    fn gap_subtraction_keeps_increments_made_in_flight() {
        let s = Store::open_in_memory().unwrap();
        let c = s.conn();
        let r = repo_row(c);
        enable_repo(c, r, None, "w", Micros(1)).unwrap();
        for _ in 0..3 {
            crate::outbox::record_gap(c, r, Micros(2)).unwrap();
        }
        // The batch sampled 3; one more arrived meanwhile.
        crate::outbox::record_gap(c, r, Micros(3)).unwrap();
        subtract_gap(c, r, 3).unwrap();
        let row = repo(c, r).unwrap().unwrap();
        assert_eq!((row.gap_count, row.gap_since), (1, Some(Micros(2))));
        subtract_gap(c, r, 1).unwrap();
        let row = repo(c, r).unwrap().unwrap();
        assert_eq!((row.gap_count, row.gap_since), (0, None));
    }
}
