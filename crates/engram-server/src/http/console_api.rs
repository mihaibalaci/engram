//! The management console API (design §7.5 `console/*` rows, §9.3, R-CON).
//!
//! Every route is admin-only in its `RouteSpec`, and every handler turns the guard's
//! [`Viewer`] into an [`Admin`] again before touching [`crate::db::admin`] (defence in depth,
//! R-ROLE-4): a route table mistake would still be a 403 here. Every mutation is a POST with
//! CSRF (checked by the guard) and writes its audit row in the same transaction as the change.
//!
//! Answers: 200 `{"ok": true, "changed": bool}` for a mutation (`changed: false` when the
//! target was already in that state, with no audit row), 404 for an unknown target, 409
//! `{"error": "last_admin"}` when no active admin would remain, 409 `not_pending`,
//! `not_disabled` or `name_taken` for the other conflicts, 400 `{"error": "invalid", "field"}`
//! for a bad parameter or body.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::pages::Meta;
use super::ui_api::{Pairs, limit, pairs, positive_id, time_param, timeline_query};
use super::{ApiError, AppState};
use crate::auth::Role;
use crate::db::admin::{self, Act, AdminError, AuditQuery, UserChange};
use crate::db::audit::action;
use crate::db::read::{self, Admin, DEFAULT_LIMIT, Viewer};

fn admin_of(v: &Viewer) -> Result<Admin, ApiError> {
    Admin::from_viewer(v).ok_or(ApiError::Forbidden)
}

fn fail(st: &AppState, what: &str, e: AdminError) -> ApiError {
    match e {
        AdminError::NotFound => ApiError::NotFound,
        AdminError::LastAdmin => ApiError::Conflict("last_admin"),
        AdminError::Conflict(word) => ApiError::Conflict(word),
        AdminError::Db(e) => st.db_fail(what, e.into()),
    }
}

fn id_param(raw: &str) -> Result<i64, ApiError> {
    positive_id(raw).ok_or(ApiError::Invalid("id"))
}

/// A JSON body of type `T`; unknown fields and wrong types are 400.
fn body<T: DeserializeOwned>(b: &Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(b).map_err(|_| ApiError::Invalid("body"))
}

/// Routes that take no parameters accept an empty body or `{}` only.
fn no_body(b: &Bytes) -> Result<(), ApiError> {
    if b.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    match serde_json::from_slice::<Value>(b) {
        Ok(Value::Object(m)) if m.is_empty() => Ok(()),
        _ => Err(ApiError::Invalid("body")),
    }
}

fn changed(c: bool) -> Json<Value> {
    Json(json!({"ok": true, "changed": c}))
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// `GET /api/v1/console/activity`: the timeline with no visibility restriction.
pub async fn activity(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
    q: Pairs,
) -> Result<Json<read::Page>, ApiError> {
    let a = admin_of(&v)?;
    let tq = timeline_query(&q, st.now())?;
    let c = st.conn("activity").await?;
    read::activity(&c, &a, &tq)
        .await
        .map(Json)
        .map_err(|e| st.db_fail("activity", e.into()))
}

pub async fn users(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(&v)?;
    let c = st.conn("users").await?;
    let (users, truncated) = admin::users(&c, &a)
        .await
        .map_err(|e| fail(&st, "users", e))?;
    Ok(Json(json!({ "users": users, "truncated": truncated })))
}

pub async fn user(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(&v)?;
    let id = id_param(&id)?;
    let c = st.conn("user detail").await?;
    admin::user_detail(&c, &a, id)
        .await
        .map(Json)
        .map_err(|e| fail(&st, "user detail", e))
}

pub async fn teams(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(&v)?;
    let c = st.conn("teams").await?;
    let (teams, truncated) = admin::teams(&c, &a)
        .await
        .map_err(|e| fail(&st, "teams", e))?;
    Ok(Json(json!({ "teams": teams, "truncated": truncated })))
}

pub async fn repos(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(&v)?;
    let c = st.conn("repos").await?;
    let (repos, truncated) = admin::repos(&c, &a)
        .await
        .map_err(|e| fail(&st, "repos", e))?;
    Ok(Json(json!({ "repos": repos, "truncated": truncated })))
}

/// `GET /api/v1/console/audit?actor=&action=&from=&to=&cursor=&limit=`.
pub async fn audit(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
    q: Pairs,
) -> Result<Json<read::Page>, ApiError> {
    let a = admin_of(&v)?;
    let mut aq = AuditQuery {
        limit: DEFAULT_LIMIT,
        ..AuditQuery::default()
    };
    let now = st.now();
    for (k, val) in pairs(&q, &["actor", "action", "from", "to", "cursor", "limit"])? {
        if val.is_empty() {
            continue;
        }
        match k {
            "actor" => aq.actor = Some(positive_id(val).ok_or(ApiError::Invalid("actor"))?),
            "action" => {
                aq.action = Some(
                    action::ALL
                        .iter()
                        .copied()
                        .find(|x| *x == val)
                        .ok_or(ApiError::Invalid("action"))?,
                );
            }
            "from" => aq.from = Some(time_param(val, now).ok_or(ApiError::Invalid("from"))?),
            "to" => aq.to = Some(time_param(val, now).ok_or(ApiError::Invalid("to"))?),
            "cursor" => {
                aq.cursor =
                    Some(admin::parse_audit_cursor(val).ok_or(ApiError::Invalid("cursor"))?);
            }
            _ => aq.limit = limit(val)?,
        }
    }
    if let (Some(f), Some(t)) = (aq.from, aq.to)
        && f > t
    {
        return Err(ApiError::Invalid("from"));
    }
    let c = st.conn("audit").await?;
    admin::audit_log(&c, &a, &aq)
        .await
        .map(Json)
        .map_err(|e| fail(&st, "audit", e))
}

// ---------------------------------------------------------------------------
// Mutations
// ---------------------------------------------------------------------------

async fn change_user(
    st: &AppState,
    meta: &Meta,
    v: &Viewer,
    id: &str,
    change: UserChange,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(v)?;
    let id = id_param(id)?;
    let mut c = st.conn("change user").await?;
    let act = Act {
        admin: &a,
        now: st.now(),
        origin: &meta.0,
    };
    admin::change_user(&mut c, &act, id, change)
        .await
        .map(changed)
        .map_err(|e| fail(st, "change user", e))
}

pub async fn approve(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    no_body(&b)?;
    change_user(&st, &meta, &v, &id, UserChange::Approve).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleBody {
    role: String,
}

pub async fn role(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    let r: RoleBody = body(&b)?;
    let role: Role = r.role.parse().map_err(|_| ApiError::Invalid("role"))?;
    change_user(&st, &meta, &v, &id, UserChange::Role(role)).await
}

pub async fn disable(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    no_body(&b)?;
    change_user(&st, &meta, &v, &id, UserChange::Disable).await
}

pub async fn enable(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    no_body(&b)?;
    change_user(&st, &meta, &v, &id, UserChange::Enable).await
}

pub async fn revoke_device(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(&v)?;
    no_body(&b)?;
    let id = id_param(&id)?;
    let mut c = st.conn("revoke device").await?;
    let act = Act {
        admin: &a,
        now: st.now(),
        origin: &meta.0,
    };
    admin::revoke_device(&mut c, &act, id)
        .await
        .map(changed)
        .map_err(|e| fail(&st, "revoke device", e))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameBody {
    name: String,
}

fn team_name(b: &Bytes) -> Result<String, ApiError> {
    let n: NameBody = body(b)?;
    admin::clean_team_name(&n.name).ok_or(ApiError::Invalid("name"))
}

pub async fn create_team(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(&v)?;
    let name = team_name(&b)?;
    let mut c = st.conn("create team").await?;
    let act = Act {
        admin: &a,
        now: st.now(),
        origin: &meta.0,
    };
    admin::create_team(&mut c, &act, &name)
        .await
        .map(|id| Json(json!({"ok": true, "changed": true, "id": id})))
        .map_err(|e| fail(&st, "create team", e))
}

pub async fn rename_team(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(&v)?;
    let id = id_param(&id)?;
    let name = team_name(&b)?;
    let mut c = st.conn("rename team").await?;
    let act = Act {
        admin: &a,
        now: st.now(),
        origin: &meta.0,
    };
    admin::rename_team(&mut c, &act, id, &name)
        .await
        .map(changed)
        .map_err(|e| fail(&st, "rename team", e))
}

pub async fn delete_team(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(&v)?;
    no_body(&b)?;
    let id = id_param(&id)?;
    let mut c = st.conn("delete team").await?;
    let act = Act {
        admin: &a,
        now: st.now(),
        origin: &meta.0,
    };
    admin::delete_team(&mut c, &act, id)
        .await
        .map(|()| changed(true))
        .map_err(|e| fail(&st, "delete team", e))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberBody {
    user_id: i64,
}

pub async fn add_member(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(&v)?;
    let id = id_param(&id)?;
    let m: MemberBody = body(&b)?;
    if m.user_id <= 0 {
        return Err(ApiError::Invalid("user_id"));
    }
    let mut c = st.conn("add member").await?;
    let act = Act {
        admin: &a,
        now: st.now(),
        origin: &meta.0,
    };
    admin::add_member(&mut c, &act, id, m.user_id)
        .await
        .map(changed)
        .map_err(|e| fail(&st, "add member", e))
}

pub async fn remove_member(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path((id, uid)): Path<(String, String)>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(&v)?;
    no_body(&b)?;
    let id = id_param(&id)?;
    let uid = positive_id(&uid).ok_or(ApiError::Invalid("uid"))?;
    let mut c = st.conn("remove member").await?;
    let act = Act {
        admin: &a,
        now: st.now(),
        origin: &meta.0,
    };
    admin::remove_member(&mut c, &act, id, uid)
        .await
        .map(changed)
        .map_err(|e| fail(&st, "remove member", e))
}

async fn set_repo(
    st: &AppState,
    meta: &Meta,
    v: &Viewer,
    id: &str,
    b: &Bytes,
    enabled: bool,
) -> Result<Json<Value>, ApiError> {
    let a = admin_of(v)?;
    no_body(b)?;
    let id = id_param(id)?;
    let mut c = st.conn("set repo").await?;
    let act = Act {
        admin: &a,
        now: st.now(),
        origin: &meta.0,
    };
    admin::set_repo(&mut c, &act, id, enabled)
        .await
        .map(changed)
        .map_err(|e| fail(st, "set repo", e))
}

pub async fn disable_repo(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    set_repo(&st, &meta, &v, &id, &b, false).await
}

pub async fn enable_repo(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
    b: Bytes,
) -> Result<Json<Value>, ApiError> {
    set_repo(&st, &meta, &v, &id, &b, true).await
}
