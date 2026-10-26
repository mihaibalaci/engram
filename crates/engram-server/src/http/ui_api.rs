//! The team-UI API (design §7.5 `ui/*` rows, §9.1, §9.2, R-UI, R-CON-6).
//!
//! Every handler here sits behind a session guard (viewer or above, active) and reads
//! through [`crate::db::read`] with the [`Viewer`] the guard made, so the visibility rule is
//! in the SQL, not here. Parameters are validated at this boundary (design §7.10): `limit`
//! 1–200, `cursor` `<µs>:<kind>:<ULID>`, `user`/`repo`/ids positive integers, `from`/`to`
//! inside the timestamp window with `from ≤ to`; anything else, including an unknown or
//! repeated parameter, is 400 `{"error": "invalid", "field": …}`. A row the caller may not
//! see is 404, never 403, so existence does not leak.

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Extension, Path, Query, State};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::guard::SessionCtx;
use super::pages::Meta;
use super::{ApiError, AppState};
use crate::db::audit::{self, action};
use crate::db::read::{self, Cursor, DEFAULT_LIMIT, MAX_LIMIT, TimelineQuery, Viewer};

/// The query string as pairs; a malformed one is 400.
pub type Pairs = Result<Query<Vec<(String, String)>>, QueryRejection>;

/// A positive `i64` (ids, user and repo filters).
pub fn positive_id(raw: &str) -> Option<i64> {
    if raw.is_empty() || raw.len() > 19 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i64>().ok().filter(|n| *n > 0)
}

/// A µs timestamp inside the wire window (2020-01-01 to now + 24 h).
pub fn time_param(raw: &str, now: i64) -> Option<i64> {
    if raw.is_empty() || raw.len() > 20 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let t: i64 = raw.parse().ok()?;
    (engram_wire::validate::MIN_TIME..=now.saturating_add(engram_wire::validate::MAX_FUTURE))
        .contains(&t)
        .then_some(t)
}

/// Parse a query whose keys must all be in `allowed`, each at most once.
pub fn pairs<'a>(
    q: &'a Pairs,
    allowed: &[&'static str],
) -> Result<Vec<(&'static str, &'a str)>, ApiError> {
    let Ok(Query(list)) = q else {
        return Err(ApiError::Invalid("query"));
    };
    let mut out: Vec<(&'static str, &str)> = Vec::with_capacity(list.len());
    for (k, v) in list {
        let Some(key) = allowed.iter().find(|a| **a == k.as_str()) else {
            return Err(ApiError::Invalid("query"));
        };
        if out.iter().any(|(seen, _)| seen == key) {
            return Err(ApiError::Invalid(key));
        }
        out.push((key, v.as_str()));
    }
    Ok(out)
}

/// `limit` and `cursor` and the timeline filters.
pub fn timeline_query(q: &Pairs, now: i64) -> Result<TimelineQuery, ApiError> {
    let mut t = TimelineQuery {
        limit: DEFAULT_LIMIT,
        ..TimelineQuery::default()
    };
    for (k, v) in pairs(q, &["user", "repo", "from", "to", "cursor", "limit"])? {
        // An empty value means "no filter", which is what an untouched form field sends.
        if v.is_empty() {
            continue;
        }
        match k {
            "user" => t.user = Some(positive_id(v).ok_or(ApiError::Invalid("user"))?),
            "repo" => t.repo = Some(positive_id(v).ok_or(ApiError::Invalid("repo"))?),
            "from" => t.from = Some(time_param(v, now).ok_or(ApiError::Invalid("from"))?),
            "to" => t.to = Some(time_param(v, now).ok_or(ApiError::Invalid("to"))?),
            "cursor" => t.cursor = Some(Cursor::parse(v).ok_or(ApiError::Invalid("cursor"))?),
            _ => t.limit = limit(v)?,
        }
    }
    if let (Some(f), Some(to)) = (t.from, t.to)
        && f > to
    {
        return Err(ApiError::Invalid("from"));
    }
    Ok(t)
}

/// `limit`: 1–200.
pub fn limit(v: &str) -> Result<i64, ApiError> {
    v.parse::<i64>()
        .ok()
        .filter(|n| (1..=MAX_LIMIT).contains(n))
        .ok_or(ApiError::Invalid("limit"))
}

/// `GET /api/v1/ui/me`: who is signed in, their teams and the CSRF token. Pending users may
/// call it (the pending page signs out with its `csrf`).
pub async fn me(
    State(st): State<AppState>,
    Extension(s): Extension<SessionCtx>,
) -> Result<Json<Value>, ApiError> {
    let c = st.conn("me").await?;
    let row = c
        .query_one(
            "SELECT provider, login, display_name, email FROM users WHERE id = $1",
            &[&s.user_id],
        )
        .await
        .map_err(|e| st.db_fail("me", e.into()))?;
    let teams: Vec<String> = c
        .query(
            "SELECT t.name FROM teams t JOIN team_members m ON m.team_id = t.id WHERE m.user_id = $1 ORDER BY t.name",
            &[&s.user_id],
        )
        .await
        .map_err(|e| st.db_fail("me", e.into()))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    Ok(Json(json!({
        "user": {
            "id": s.user_id,
            "provider": row.get::<_, String>(0),
            "login": row.get::<_, Option<String>>(1),
            "display_name": row.get::<_, Option<String>>(2),
            "email": row.get::<_, Option<String>>(3),
        },
        "role": s.role.as_str(),
        "status": s.status.as_str(),
        "teams": teams,
        "csrf": s.csrf,
    })))
}

/// `GET /api/v1/ui/timeline`: the visible timeline, newest first, filtered and paged.
pub async fn timeline(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
    q: Pairs,
) -> Result<Json<read::Page>, ApiError> {
    let tq = timeline_query(&q, st.now())?;
    let c = st.conn("timeline").await?;
    read::timeline(&c, &v, &tq)
        .await
        .map(Json)
        .map_err(|e| st.db_fail("timeline", e.into()))
}

/// `GET /api/v1/ui/intents/{id}`: one visible intent with its bursts, snapshots and
/// restores; 404 when it does not exist or is not visible.
pub async fn intent(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !engram_wire::validate::is_ulid(&id) {
        return Err(ApiError::Invalid("id"));
    }
    let c = st.conn("intent detail").await?;
    read::intent_detail(&c, &v, &id)
        .await
        .map_err(|e| st.db_fail("intent detail", e.into()))?
        .map(Json)
        .ok_or(ApiError::NotFound)
}

/// `GET /api/v1/ui/risky-files[?cursor=<repo id>]`: per visible repository, its latest
/// visible view summary, one bounded page at a time (`next_cursor` when more remain).
pub async fn risky_files(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
    q: Pairs,
) -> Result<Json<Value>, ApiError> {
    let mut after = None;
    for (_, val) in pairs(&q, &["cursor"])? {
        if !val.is_empty() {
            after = Some(positive_id(val).ok_or(ApiError::Invalid("cursor"))?);
        }
    }
    let c = st.conn("risky files").await?;
    let page = read::risky_files(&c, &v, after)
        .await
        .map_err(|e| st.db_fail("risky files", e.into()))?;
    Ok(Json(
        json!({ "repos": page.rows, "next_cursor": page.next_cursor }),
    ))
}

/// `GET /api/v1/ui/filters`: the users and repositories the dropdowns may offer.
pub async fn filters(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
) -> Result<Json<Value>, ApiError> {
    let c = st.conn("filters").await?;
    read::filters(&c, &v)
        .await
        .map(Json)
        .map_err(|e| st.db_fail("filters", e.into()))
}

/// `GET /api/v1/ui/my/devices`.
pub async fn my_devices(
    State(st): State<AppState>,
    Extension(v): Extension<Viewer>,
) -> Result<Json<Value>, ApiError> {
    let c = st.conn("my devices").await?;
    let (devices, truncated) = read::my_devices(&c, &v)
        .await
        .map_err(|e| st.db_fail("my devices", e.into()))?;
    Ok(Json(json!({ "devices": devices, "truncated": truncated })))
}

/// `POST /api/v1/ui/my/devices/{id}/revoke`: revoke one of the caller's own devices.
/// Another user's device and an unknown id are the same 404; an already revoked device of
/// the caller is 200 with `changed: false` and no audit row (nothing changed).
pub async fn revoke_my_device(
    State(st): State<AppState>,
    meta: Meta,
    Extension(v): Extension<Viewer>,
    Path(id): Path<String>,
) -> Response {
    let Some(device_id) = positive_id(&id) else {
        return ApiError::Invalid("id").into_response();
    };
    let now = st.now();
    let r: Result<Option<bool>, ApiError> = async {
        let mut c = st.conn("revoke my device").await?;
        let db = |e: tokio_postgres::Error| st.db_fail("revoke my device", e.into());
        let tx = c.transaction().await.map_err(db)?;
        let Some(row) = tx
            .query_opt(
                "SELECT revoked_at IS NOT NULL FROM devices WHERE id = $1 AND user_id = $2 FOR UPDATE",
                &[&device_id, &v.user_id()],
            )
            .await
            .map_err(db)?
        else {
            return Ok(None);
        };
        if row.get::<_, bool>(0) {
            return Ok(Some(false));
        }
        tx.execute(
            "UPDATE devices SET revoked_at = $2, revoked_by = $3 WHERE id = $1",
            &[&device_id, &now, &v.user_id()],
        )
        .await
        .map_err(db)?;
        audit::write(
            &tx,
            &audit::Entry {
                at: now,
                actor: Some(v.user_id()),
                action: action::DEVICE_REVOKED,
                target_type: Some("device"),
                target_id: Some(device_id.to_string()),
                origin: &meta.0,
                detail: json!({"by": "owner", "user_id": v.user_id()}),
            },
        )
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(Some(true))
    }
    .await;
    match r {
        Ok(Some(changed)) => Json(json!({"ok": true, "changed": changed})).into_response(),
        Ok(None) => ApiError::NotFound.into_response(),
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::Uri;

    use super::*;

    fn q(s: &str) -> Pairs {
        let uri: Uri = format!("/x?{s}").parse().unwrap();
        Query::try_from_uri(&uri)
    }

    const NOW: i64 = 1_800_000_000_000_000;

    #[test]
    fn timeline_parameters_are_validated() {
        let t = timeline_query(&q(""), NOW).unwrap();
        assert_eq!((t.limit, t.user, t.cursor), (50, None, None));
        let t = timeline_query(
            &q("user=3&repo=4&from=1700000000000000&to=1700000000000001&limit=200&cursor=1700000000000000:intent:01HZY3K8Q9W5V6X7Y8Z9A0B1C2"),
            NOW,
        )
        .unwrap();
        assert_eq!((t.user, t.repo, t.limit), (Some(3), Some(4), 200));
        assert!(t.cursor.is_some());
        let t = timeline_query(&q("user=&repo="), NOW).unwrap();
        assert_eq!((t.user, t.repo), (None, None), "empty form fields");
        for (bad, field) in [
            ("user=0", "user"),
            ("user=-1", "user"),
            ("user=abc", "user"),
            ("user=99999999999999999999", "user"),
            ("repo=1.5", "repo"),
            ("limit=0", "limit"),
            ("limit=201", "limit"),
            ("from=1", "from"),
            ("to=9999999999999999", "to"),
            ("from=1700000000000001&to=1700000000000000", "from"),
            ("cursor=1:intent:nope", "cursor"),
            ("bogus=1", "query"),
            ("user=1&user=2", "user"),
        ] {
            assert_eq!(
                timeline_query(&q(bad), NOW).unwrap_err(),
                ApiError::Invalid(field),
                "{bad}"
            );
        }
    }

    #[test]
    fn ids_are_positive_decimal() {
        assert_eq!(positive_id("42"), Some(42));
        for bad in ["", "0", "-3", "+3", "4x", " 4", "9223372036854775808"] {
            assert_eq!(positive_id(bad), None, "{bad:?}");
        }
    }
}
