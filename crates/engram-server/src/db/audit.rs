//! The audit log (design §9.4, R-AUD).
//!
//! Every audited action writes its row through [`write`] on the same client or transaction
//! as the change it records, so an action and its record commit together or not at all.
//! The table is append-only: triggers refuse `UPDATE`, `DELETE` and `TRUNCATE` (migration
//! 0001). `detail` never holds a secret or prompt text; callers pass ids, provider names,
//! reason classes and role names only.

use deadpool_postgres::GenericClient;
use serde_json::Value;

/// Action names, as stored in `audit_log.action`.
pub mod action {
    pub const SERVER_START: &str = "server_start";
    pub const LOGIN_SUCCESS: &str = "login_success";
    pub const LOGIN_FAILURE: &str = "login_failure";
    pub const LOGOUT: &str = "logout";
    pub const BOOTSTRAP_ADMIN: &str = "bootstrap_admin";
    pub const DEVICE_APPROVED: &str = "device_approved";
    pub const DEVICE_DENIED: &str = "device_denied";
    pub const DEVICE_REVOKED: &str = "device_revoked";
    pub const DEVICE_CODE_LOCKOUT: &str = "device_code_lockout";
    pub const DEVICE_TOKEN_REJECTED: &str = "device_token_rejected";
    pub const USER_APPROVED: &str = "user_approved";
    pub const USER_ROLE_CHANGED: &str = "user_role_changed";
    pub const USER_DISABLED: &str = "user_disabled";
    pub const USER_ENABLED: &str = "user_enabled";
    pub const TEAM_CREATED: &str = "team_created";
    pub const TEAM_RENAMED: &str = "team_renamed";
    pub const TEAM_DELETED: &str = "team_deleted";
    pub const TEAM_MEMBER_ADDED: &str = "team_member_added";
    pub const TEAM_MEMBER_REMOVED: &str = "team_member_removed";
    pub const REPO_DISABLED: &str = "repo_disabled";
    pub const REPO_ENABLED: &str = "repo_enabled";

    /// Every action, for the console's action filter (design §9.4).
    pub const ALL: &[&str] = &[
        SERVER_START,
        LOGIN_SUCCESS,
        LOGIN_FAILURE,
        LOGOUT,
        BOOTSTRAP_ADMIN,
        DEVICE_APPROVED,
        DEVICE_DENIED,
        DEVICE_REVOKED,
        DEVICE_CODE_LOCKOUT,
        DEVICE_TOKEN_REJECTED,
        USER_APPROVED,
        USER_ROLE_CHANGED,
        USER_DISABLED,
        USER_ENABLED,
        TEAM_CREATED,
        TEAM_RENAMED,
        TEAM_DELETED,
        TEAM_MEMBER_ADDED,
        TEAM_MEMBER_REMOVED,
        REPO_DISABLED,
        REPO_ENABLED,
    ];
}

/// `user_agent` is cut to this many characters.
pub const USER_AGENT_CHARS: usize = 256;

/// Who did it and from where.
#[derive(Debug, Clone, Default)]
pub struct Origin {
    pub ip: Option<String>,
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Entry<'a> {
    pub at: i64,
    pub actor: Option<i64>,
    pub action: &'a str,
    pub target_type: Option<&'a str>,
    pub target_id: Option<String>,
    pub origin: &'a Origin,
    pub detail: Value,
}

pub async fn write<C: GenericClient + Sync>(
    c: &C,
    e: &Entry<'_>,
) -> Result<(), tokio_postgres::Error> {
    let ua = e
        .origin
        .user_agent
        .as_deref()
        .map(|s| s.chars().take(USER_AGENT_CHARS).collect::<String>());
    c.execute(
        "INSERT INTO audit_log (at, actor_user_id, action, target_type, target_id, ip, user_agent, detail)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        &[&e.at, &e.actor, &e.action, &e.target_type, &e.target_id, &e.origin.ip, &ua, &e.detail],
    )
    .await?;
    Ok(())
}
