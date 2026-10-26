//! Console reads and writes (design §9.3, §9.4, R-CON, R-AUD, R-ROLE-5).
//!
//! Every function takes an [`Admin`], which exists only for an admin session, and every
//! mutation runs in one transaction that also writes its audit row, so a change and its
//! record commit together or not at all. A mutation that changes nothing (disabling a
//! disabled user, adding a member twice) commits nothing and writes no audit row.
//!
//! **Last admin.** Approve, role change, disable and enable first take
//! `SELECT id FROM users WHERE role = 'admin' AND status = 'active' FOR UPDATE`, apply the
//! change, and roll back with [`AdminError::LastAdmin`] when no active admin would remain.
//! Two concurrent demotions of the last two admins serialize on those row locks: the
//! second waits, re-reads the set after the first commits, and is refused.

use deadpool_postgres::Object;
use serde_json::{Value, json};

use super::audit::{self, Origin, action};
use super::read::{Admin, LIST_CAP, USER_LABEL_SQL, capped, devices_of};
use crate::auth::Role;

#[derive(Debug)]
pub enum AdminError {
    NotFound,
    /// The change would leave no active admin.
    LastAdmin,
    /// 409 with this error word (`not_pending`, `name_taken`, …).
    Conflict(&'static str),
    Db(tokio_postgres::Error),
}

impl From<tokio_postgres::Error> for AdminError {
    fn from(e: tokio_postgres::Error) -> Self {
        Self::Db(e)
    }
}

pub type Result<T> = std::result::Result<T, AdminError>;

/// Who did it, when, from where.
pub struct Act<'a> {
    pub admin: &'a Admin,
    pub now: i64,
    pub origin: &'a Origin,
}

impl Act<'_> {
    fn entry(
        &self,
        action: &'static str,
        target_type: &'static str,
        target_id: String,
        detail: Value,
    ) -> audit::Entry<'_> {
        audit::Entry {
            at: self.now,
            actor: Some(self.admin.user_id()),
            action,
            target_type: Some(target_type),
            target_id: Some(target_id),
            origin: self.origin,
            detail,
        }
    }
}

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

fn user_select() -> String {
    format!(
        "SELECT u.id, u.provider, u.login, u.email, u.display_name, u.role, u.status, u.created_at,
                u.last_login_at, {USER_LABEL_SQL},
                COALESCE((SELECT array_agg(t.name ORDER BY t.name) FROM team_members m JOIN teams t ON t.id = m.team_id
                           WHERE m.user_id = u.id), '{{}}'::text[]),
                (SELECT count(*) FROM devices d WHERE d.user_id = u.id AND d.revoked_at IS NULL),
                (SELECT max(d.last_used_at) FROM devices d WHERE d.user_id = u.id)
           FROM users u"
    )
}

fn user_json(r: &tokio_postgres::Row) -> Value {
    json!({
        "id": r.get::<_, i64>(0),
        "provider": r.get::<_, String>(1),
        "login": r.get::<_, Option<String>>(2),
        "email": r.get::<_, Option<String>>(3),
        "display_name": r.get::<_, Option<String>>(4),
        "role": r.get::<_, String>(5),
        "status": r.get::<_, String>(6),
        "created_at": r.get::<_, i64>(7),
        "last_login_at": r.get::<_, Option<i64>>(8),
        "label": r.get::<_, String>(9),
        "teams": r.get::<_, Vec<String>>(10),
        "device_count": r.get::<_, i64>(11),
        "last_push_at": r.get::<_, Option<i64>>(12),
    })
}

/// Every user, oldest first, at most [`LIST_CAP`]; the bool says more exist.
pub async fn users(c: &Object, _: &Admin) -> Result<(Vec<Value>, bool)> {
    let rows = c
        .query(
            &format!("{} ORDER BY u.id LIMIT $1", user_select()),
            &[&(LIST_CAP + 1)],
        )
        .await?;
    let (rows, cut) = capped(rows, LIST_CAP);
    Ok((rows.iter().map(user_json).collect(), cut))
}

/// One user, with their devices (revoked ones too, at most [`LIST_CAP`];
/// `devices_truncated` says more exist) and their teams.
pub async fn user_detail(c: &Object, _: &Admin, id: i64) -> Result<Value> {
    let Some(row) = c
        .query_opt(&format!("{} WHERE u.id = $1", user_select()), &[&id])
        .await?
    else {
        return Err(AdminError::NotFound);
    };
    let (devices, devices_cut) = devices_of(c, id).await?;
    let teams = c
        .query(
            "SELECT t.id, t.name FROM team_members m JOIN teams t ON t.id = m.team_id WHERE m.user_id = $1
              ORDER BY t.name LIMIT $2",
            &[&id, &LIST_CAP],
        )
        .await?;
    let mut v = user_json(&row);
    v["devices"] = Value::Array(devices);
    v["devices_truncated"] = Value::Bool(devices_cut);
    v["team_ids"] = teams
        .iter()
        .map(|t| json!({"id": t.get::<_, i64>(0), "name": t.get::<_, String>(1)}))
        .collect();
    Ok(v)
}

/// A console change to one user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserChange {
    Approve,
    Role(Role),
    Disable,
    Enable,
}

/// Apply `change` to user `id` under the last-admin rule. `Ok(false)`: nothing to change.
pub async fn change_user(
    c: &mut Object,
    act: &Act<'_>,
    id: i64,
    change: UserChange,
) -> Result<bool> {
    let tx = c.transaction().await?;
    // The lock that serializes every change to the set of active admins.
    tx.query(
        "SELECT id FROM users WHERE role = 'admin' AND status = 'active' ORDER BY id FOR UPDATE",
        &[],
    )
    .await?;
    let Some(row) = tx
        .query_opt(
            "SELECT role, status FROM users WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?
    else {
        return Err(AdminError::NotFound);
    };
    let role: String = row.get(0);
    let status: String = row.get(1);
    let (new_role, new_status, act_name, detail) = match change {
        UserChange::Approve => {
            if status != "pending" {
                return Err(AdminError::Conflict("not_pending"));
            }
            (
                role.clone(),
                "active".to_owned(),
                action::USER_APPROVED,
                json!({"role": role}),
            )
        }
        UserChange::Role(r) => (
            r.as_str().to_owned(),
            status.clone(),
            action::USER_ROLE_CHANGED,
            json!({"from": role, "to": r.as_str()}),
        ),
        UserChange::Disable => (
            role.clone(),
            "disabled".to_owned(),
            action::USER_DISABLED,
            json!({"from": status}),
        ),
        UserChange::Enable => {
            if status == "pending" {
                return Err(AdminError::Conflict("not_disabled"));
            }
            (
                role.clone(),
                "active".to_owned(),
                action::USER_ENABLED,
                json!({}),
            )
        }
    };
    if new_role == role && new_status == status {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.execute(
        "UPDATE users SET role = $2, status = $3 WHERE id = $1",
        &[&id, &new_role, &new_status],
    )
    .await?;
    if change == UserChange::Disable {
        // Sessions die now, not at their next use; the devices keep their rows and get 403.
        tx.execute("DELETE FROM sessions WHERE user_id = $1", &[&id])
            .await?;
    }
    let admins: i64 = tx
        .query_one(
            "SELECT count(*) FROM users WHERE role = 'admin' AND status = 'active'",
            &[],
        )
        .await?
        .get(0);
    if admins == 0 {
        tx.rollback().await?;
        tracing::info!(
            target_user = id,
            ?change,
            "refused: would leave no active admin"
        );
        return Err(AdminError::LastAdmin);
    }
    audit::write(&tx, &act.entry(act_name, "user", id.to_string(), detail)).await?;
    tx.commit().await?;
    Ok(true)
}

/// Revoke any device. `Ok(false)`: it was already revoked.
pub async fn revoke_device(c: &mut Object, act: &Act<'_>, id: i64) -> Result<bool> {
    let tx = c.transaction().await?;
    let Some(row) = tx
        .query_opt(
            "SELECT user_id, revoked_at IS NOT NULL FROM devices WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?
    else {
        return Err(AdminError::NotFound);
    };
    if row.get::<_, bool>(1) {
        tx.rollback().await?;
        return Ok(false);
    }
    let owner: i64 = row.get(0);
    tx.execute(
        "UPDATE devices SET revoked_at = $2, revoked_by = $3 WHERE id = $1",
        &[&id, &act.now, &act.admin.user_id()],
    )
    .await?;
    audit::write(
        &tx,
        &act.entry(
            action::DEVICE_REVOKED,
            "device",
            id.to_string(),
            json!({"by": "admin", "user_id": owner}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Teams
// ---------------------------------------------------------------------------

/// A team name: trimmed, 1–64 characters, no control characters.
#[must_use]
pub fn clean_team_name(raw: &str) -> Option<String> {
    let n = raw.trim();
    (!n.is_empty() && n.chars().count() <= 64 && !n.chars().any(char::is_control))
        .then(|| n.to_owned())
}

/// Teams by name with their members, at most [`LIST_CAP`] of each; the bool says a team or
/// a member list was cut (a cut team also has `members_truncated`).
pub async fn teams(c: &Object, _: &Admin) -> Result<(Vec<Value>, bool)> {
    let rows = c
        .query(
            &format!(
                "SELECT t.id, t.name, t.created_at,
                        COALESCE((SELECT json_agg(json_build_object('id', x.id, 'label', x.label) ORDER BY x.label, x.id)
                                    FROM (SELECT u.id, {USER_LABEL_SQL} AS label
                                            FROM team_members m JOIN users u ON u.id = m.user_id
                                           WHERE m.team_id = t.id
                                           ORDER BY 2, 1 LIMIT $2) x), '[]'::json),
                        (SELECT count(*) FROM team_members m WHERE m.team_id = t.id) > $2
                   FROM teams t
                  ORDER BY t.name, t.id
                  LIMIT $1"
            ),
            &[&(LIST_CAP + 1), &LIST_CAP],
        )
        .await?;
    let (rows, cut) = capped(rows, LIST_CAP);
    let mut any_members_cut = false;
    let teams = rows
        .iter()
        .map(|r| {
            let members_cut: bool = r.get(4);
            any_members_cut |= members_cut;
            json!({
                "id": r.get::<_, i64>(0),
                "name": r.get::<_, String>(1),
                "created_at": r.get::<_, i64>(2),
                "members": r.get::<_, Value>(3),
                "members_truncated": members_cut,
            })
        })
        .collect();
    Ok((teams, cut || any_members_cut))
}

fn name_taken(e: &tokio_postgres::Error) -> bool {
    super::is_unique_violation(e, "teams_name_key")
}

/// Create a team; returns its id.
pub async fn create_team(c: &mut Object, act: &Act<'_>, name: &str) -> Result<i64> {
    let tx = c.transaction().await?;
    let id: i64 = match tx
        .query_one(
            "INSERT INTO teams (name, created_at) VALUES ($1, $2) RETURNING id",
            &[&name, &act.now],
        )
        .await
    {
        Ok(r) => r.get(0),
        Err(e) if name_taken(&e) => return Err(AdminError::Conflict("name_taken")),
        Err(e) => return Err(e.into()),
    };
    audit::write(
        &tx,
        &act.entry(
            action::TEAM_CREATED,
            "team",
            id.to_string(),
            json!({"name": name}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn rename_team(c: &mut Object, act: &Act<'_>, id: i64, name: &str) -> Result<bool> {
    let tx = c.transaction().await?;
    let Some(row) = tx
        .query_opt("SELECT name FROM teams WHERE id = $1 FOR UPDATE", &[&id])
        .await?
    else {
        return Err(AdminError::NotFound);
    };
    let old: String = row.get(0);
    if old == name {
        tx.rollback().await?;
        return Ok(false);
    }
    match tx
        .execute("UPDATE teams SET name = $2 WHERE id = $1", &[&id, &name])
        .await
    {
        Ok(_) => {}
        Err(e) if name_taken(&e) => return Err(AdminError::Conflict("name_taken")),
        Err(e) => return Err(e.into()),
    }
    audit::write(
        &tx,
        &act.entry(
            action::TEAM_RENAMED,
            "team",
            id.to_string(),
            json!({"from": old, "to": name}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Delete a team; its memberships go with it (ON DELETE CASCADE).
pub async fn delete_team(c: &mut Object, act: &Act<'_>, id: i64) -> Result<()> {
    let tx = c.transaction().await?;
    let Some(row) = tx
        .query_opt(
            "SELECT name, (SELECT count(*) FROM team_members WHERE team_id = $1) FROM teams WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?
    else {
        return Err(AdminError::NotFound);
    };
    tx.execute("DELETE FROM teams WHERE id = $1", &[&id])
        .await?;
    audit::write(
        &tx,
        &act.entry(
            action::TEAM_DELETED,
            "team",
            id.to_string(),
            json!({"name": row.get::<_, String>(0), "members": row.get::<_, i64>(1)}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn team_name(tx: &deadpool_postgres::Transaction<'_>, id: i64) -> Result<String> {
    tx.query_opt("SELECT name FROM teams WHERE id = $1 FOR UPDATE", &[&id])
        .await?
        .map(|r| r.get(0))
        .ok_or(AdminError::NotFound)
}

/// Add `user` to team `id`. `Ok(false)`: already a member.
pub async fn add_member(c: &mut Object, act: &Act<'_>, id: i64, user: i64) -> Result<bool> {
    let tx = c.transaction().await?;
    let name = team_name(&tx, id).await?;
    if tx
        .query_opt("SELECT 1 FROM users WHERE id = $1", &[&user])
        .await?
        .is_none()
    {
        return Err(AdminError::NotFound);
    }
    let n = tx
        .execute(
            "INSERT INTO team_members (team_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            &[&id, &user],
        )
        .await?;
    if n == 0 {
        tx.rollback().await?;
        return Ok(false);
    }
    audit::write(
        &tx,
        &act.entry(
            action::TEAM_MEMBER_ADDED,
            "team",
            id.to_string(),
            json!({"team": name, "user_id": user}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Remove `user` from team `id`. `Ok(false)`: not a member.
pub async fn remove_member(c: &mut Object, act: &Act<'_>, id: i64, user: i64) -> Result<bool> {
    let tx = c.transaction().await?;
    let name = team_name(&tx, id).await?;
    let n = tx
        .execute(
            "DELETE FROM team_members WHERE team_id = $1 AND user_id = $2",
            &[&id, &user],
        )
        .await?;
    if n == 0 {
        tx.rollback().await?;
        return Ok(false);
    }
    audit::write(
        &tx,
        &act.entry(
            action::TEAM_MEMBER_REMOVED,
            "team",
            id.to_string(),
            json!({"team": name, "user_id": user}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Repositories
// ---------------------------------------------------------------------------

/// Characters of `repo_key` the console shows.
pub const SHORT_KEY: usize = 12;

/// Repositories by name, at most [`LIST_CAP`]; the bool says more exist.
pub async fn repos(c: &Object, _: &Admin) -> Result<(Vec<Value>, bool)> {
    let rows = c
        .query(
            "SELECT r.id, r.display_name, r.repo_key, r.status, r.first_push_at, r.last_push_at,
                    (SELECT count(DISTINCT d.user_id) FROM repo_clones rc JOIN devices d ON d.id = rc.device_id
                      WHERE rc.repo_id = r.id)
               FROM repos r ORDER BY r.display_name, r.id LIMIT $1",
            &[&(LIST_CAP + 1)],
        )
        .await?;
    let (rows, cut) = capped(rows, LIST_CAP);
    let repos = rows
        .iter()
        .map(|r| {
            let key: String = r.get(2);
            json!({
                "id": r.get::<_, i64>(0),
                "name": r.get::<_, String>(1),
                "short_key": key.chars().take(SHORT_KEY).collect::<String>(),
                "status": r.get::<_, String>(3),
                "first_push_at": r.get::<_, i64>(4),
                "last_push_at": r.get::<_, i64>(5),
                "pushers": r.get::<_, i64>(6),
            })
        })
        .collect();
    Ok((repos, cut))
}

/// Enable or disable a repository. A disabled one's pushes are acked `repo_disabled`.
pub async fn set_repo(c: &mut Object, act: &Act<'_>, id: i64, enabled: bool) -> Result<bool> {
    let status = if enabled { "enabled" } else { "disabled" };
    let tx = c.transaction().await?;
    let Some(row) = tx
        .query_opt(
            "SELECT status, display_name FROM repos WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?
    else {
        return Err(AdminError::NotFound);
    };
    if row.get::<_, &str>(0) == status {
        tx.rollback().await?;
        return Ok(false);
    }
    let name: String = row.get(1);
    tx.execute(
        "UPDATE repos SET status = $2 WHERE id = $1",
        &[&id, &status],
    )
    .await?;
    audit::write(
        &tx,
        &act.entry(
            if enabled {
                action::REPO_ENABLED
            } else {
                action::REPO_DISABLED
            },
            "repo",
            id.to_string(),
            json!({"name": name}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Audit log
// ---------------------------------------------------------------------------

/// Audit-log filters, validated at the boundary. The cursor is `(at, id)` of the last row.
#[derive(Debug, Clone, Default)]
pub struct AuditQuery {
    pub actor: Option<i64>,
    pub action: Option<&'static str>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub cursor: Option<(i64, i64)>,
    pub limit: i64,
}

/// `<at>:<id>`, both non-negative decimals.
#[must_use]
pub fn parse_audit_cursor(s: &str) -> Option<(i64, i64)> {
    let (a, b) = s.split_once(':')?;
    let digits = |x: &str| !x.is_empty() && x.len() <= 20 && x.bytes().all(|c| c.is_ascii_digit());
    if !digits(a) || !digits(b) {
        return None;
    }
    Some((a.parse().ok()?, b.parse().ok()?))
}

pub async fn audit_log(c: &Object, _: &Admin, q: &AuditQuery) -> Result<super::read::Page> {
    let limit = q.limit.clamp(1, super::read::MAX_LIMIT);
    let take = limit + 1;
    let (c_at, c_id) = match q.cursor {
        Some((a, i)) => (Some(a), Some(i)),
        None => (None, None),
    };
    let rows = c
        .query(
            &format!(
                "SELECT a.id, a.at, a.actor_user_id, {USER_LABEL_SQL}, a.action, a.target_type, a.target_id,
                        a.ip, a.user_agent, a.detail
                   FROM audit_log a LEFT JOIN users u ON u.id = a.actor_user_id
                  WHERE ($1::bigint IS NULL OR a.actor_user_id = $1)
                    AND ($2::text IS NULL OR a.action = $2)
                    AND ($3::bigint IS NULL OR a.at >= $3)
                    AND ($4::bigint IS NULL OR a.at <= $4)
                    AND ($5::bigint IS NULL OR (a.at, a.id) < ($5, $6::bigint))
                  ORDER BY a.at DESC, a.id DESC
                  LIMIT $7"
            ),
            &[&q.actor, &q.action, &q.from, &q.to, &c_at, &c_id, &take],
        )
        .await?;
    let n = usize::try_from(limit).unwrap_or(usize::MAX);
    let more = rows.len() > n;
    let mut last = None;
    let out: Vec<Value> = rows
        .iter()
        .take(n)
        .map(|r| {
            let id: i64 = r.get(0);
            let at: i64 = r.get(1);
            last = Some(format!("{at}:{id}"));
            let actor: Option<i64> = r.get(2);
            json!({
                "id": id,
                "at": at,
                "actor": actor.map(|a| json!({"id": a, "label": r.get::<_, Option<String>>(3)})),
                "action": r.get::<_, String>(4),
                "target_type": r.get::<_, Option<String>>(5),
                "target_id": r.get::<_, Option<String>>(6),
                "ip": r.get::<_, Option<String>>(7),
                "user_agent": r.get::<_, Option<String>>(8),
                "detail": r.get::<_, Value>(9),
            })
        })
        .collect();
    Ok(super::read::Page {
        rows: out,
        next_cursor: if more { last } else { None },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn team_names_and_audit_cursors() {
        assert_eq!(clean_team_name("  core  ").as_deref(), Some("core"));
        assert_eq!(clean_team_name(""), None);
        assert_eq!(clean_team_name("   "), None);
        assert_eq!(clean_team_name(&"x".repeat(65)), None);
        assert_eq!(clean_team_name("a\nb"), None);
        assert_eq!(parse_audit_cursor("17:42"), Some((17, 42)));
        for bad in ["", "17", "17:", ":4", "-1:2", "1:x", "1:2:3"] {
            assert_eq!(parse_audit_cursor(bad), None, "{bad}");
        }
    }
}
