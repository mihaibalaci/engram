//! Visibility-scoped reads for the team UI and the console (design §9.1, R-ROLE-3, R-ROLE-4).
//!
//! Every read takes a [`Viewer`] or an [`Admin`], and every query that returns pushed data
//! applies the visibility rule in SQL, so no handler can return a row its caller may not
//! see, whatever it forgets to check:
//!
//! ```sql
//! WITH vis AS (
//!   SELECT $1::bigint AS user_id
//!   UNION
//!   SELECT tm2.user_id FROM team_members tm1 JOIN team_members tm2 ON tm1.team_id = tm2.team_id
//!    WHERE tm1.user_id = $1)
//! … WHERE ($2::bool OR e.user_id IN (SELECT user_id FROM vis)) …
//! ```
//!
//! with `$1` the viewer and `$2` "is an admin". A member or viewer sees their own events and
//! those of anyone sharing a team with them; a user in no team sees only their own; an admin
//! sees all. Repositories are not a boundary.
//!
//! [`Viewer`] has private fields and one crate-private constructor, which only the session
//! guard calls (from the session it just checked). [`Admin`] comes only from a `Viewer` whose
//! role is admin. So "a console read for a member" cannot be written by accident: it does not
//! type-check.
//!
//! Lists are keyset-paginated on (`occurred_at`, `kind`, `id`), newest first, with
//! `LIMIT n + 1` to learn whether there is a next page and no `OFFSET` (R-SRV-7.4).
//! Intent rollups (bursts, distinct files) are computed per page row, and always with
//! `user_id = intent.user_id`: another user's burst that names this intent's ULID is never
//! counted or shown under it (design §9.1, threat model T13).

use deadpool_postgres::GenericClient;
use serde::Serialize;
use serde_json::{Value, json};

use crate::auth::Role;

/// The signed-in user a read is for. Built only by the session guard.
#[derive(Debug, Clone)]
pub struct Viewer {
    user_id: i64,
    role: Role,
}

impl Viewer {
    /// For the session guard only: the user and role it has just read from a live session.
    pub(crate) const fn from_checked_session(user_id: i64, role: Role) -> Self {
        Self { user_id, role }
    }

    #[must_use]
    pub const fn user_id(&self) -> i64 {
        self.user_id
    }

    #[must_use]
    pub const fn role(&self) -> Role {
        self.role
    }

    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.role == Role::Admin
    }
}

/// An admin, for console reads and writes. Only from an admin [`Viewer`].
#[derive(Debug, Clone)]
pub struct Admin {
    user_id: i64,
}

impl Admin {
    #[must_use]
    pub fn from_viewer(v: &Viewer) -> Option<Self> {
        v.is_admin().then_some(Self { user_id: v.user_id })
    }

    #[must_use]
    pub const fn user_id(&self) -> i64 {
        self.user_id
    }
}

/// The visibility CTE. `$1` is the viewer's user id.
pub const VIS_CTE: &str = "vis AS (
    SELECT $1::bigint AS user_id
    UNION
    SELECT tm2.user_id FROM team_members tm1 JOIN team_members tm2 ON tm1.team_id = tm2.team_id
     WHERE tm1.user_id = $1)";

/// How a user is named in lists: login, else display name, else email, else provider:subject.
pub const USER_LABEL_SQL: &str =
    "COALESCE(u.login, u.display_name, u.email, u.provider || ':' || u.subject)";

/// Rows per page: default and maximum (design §7.10).
pub const DEFAULT_LIMIT: i64 = 50;
pub const MAX_LIMIT: i64 = 200;

/// The timeline kinds a cursor may name: the event kinds, and `gap` for the gap markers.
pub const CURSOR_KINDS: &[&str] = &[
    "burst",
    "gap",
    "intent",
    "restore",
    "snapshot",
    "view_summary",
];

/// A keyset position: the last row of the previous page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub at: i64,
    pub kind: String,
    pub id: String,
}

impl Cursor {
    /// `<µs>:<kind>:<id>`, each part validated: the id is a ULID for an event, and
    /// `<device>.<repo>.<reported_at>` (decimal) for a gap marker.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let mut parts = s.splitn(3, ':');
        let at: i64 = parts.next()?.parse().ok()?;
        let kind = parts.next()?;
        let id = parts.next()?;
        if at < 0 || !CURSOR_KINDS.contains(&kind) {
            return None;
        }
        let id_ok = if kind == "gap" {
            let nums: Vec<&str> = id.split('.').collect();
            nums.len() == 3
                && nums.iter().all(|n| {
                    !n.is_empty() && n.len() <= 20 && n.bytes().all(|b| b.is_ascii_digit())
                })
        } else {
            engram_wire::validate::is_ulid(id)
        };
        id_ok.then(|| Self {
            at,
            kind: kind.to_owned(),
            id: id.to_owned(),
        })
    }

    #[must_use]
    pub fn render(&self) -> String {
        format!("{}:{}:{}", self.at, self.kind, self.id)
    }
}

/// Timeline filters, already validated at the boundary.
#[derive(Debug, Clone, Default)]
pub struct TimelineQuery {
    pub user: Option<i64>,
    pub repo: Option<i64>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub cursor: Option<Cursor>,
    pub limit: i64,
}

/// One page of a list, and where the next one starts.
#[derive(Debug, Clone, Serialize)]
pub struct Page {
    pub rows: Vec<Value>,
    pub next_cursor: Option<String>,
}

/// The timeline over events with a `timeline_kind` and the gap markers of `sync_gaps`.
///
/// Gap markers sit at their `since`, with kind `gap` and the id `<device>.<repo>.<reported_at>`,
/// so they page with the events under the same keyset. Rollups are joined only to the page's
/// intent rows.
const TIMELINE_SQL: &str = "
WITH {VIS},
page AS (
  (SELECT e.occurred_at, e.kind, e.id, e.user_id, e.device_id, e.repo_id, e.timeline_kind,
          e.body - ARRAY['body','files','paths','blast_radius','rows'] AS summary,
          COALESCE(jsonb_array_length(e.body->'files'), jsonb_array_length(e.body->'paths')) AS listed,
          NULL::bigint AS gap_count
     FROM events e
    WHERE e.timeline_kind IS NOT NULL
      AND ($2::bool OR e.user_id IN (SELECT user_id FROM vis))
      AND ($3::bigint IS NULL OR e.user_id = $3)
      AND ($4::bigint IS NULL OR e.repo_id = $4)
      AND ($5::bigint IS NULL OR e.occurred_at >= $5)
      AND ($6::bigint IS NULL OR e.occurred_at <= $6)
      AND ($7::bigint IS NULL OR (e.occurred_at, e.kind, e.id) < ($7, $8::text, $9::text))
    ORDER BY e.occurred_at DESC, e.kind DESC, e.id DESC
    LIMIT $10)
  UNION ALL
  (SELECT g.since, 'gap', g.device_id || '.' || g.repo_id || '.' || g.reported_at,
          d.user_id, g.device_id, g.repo_id, 'gap', NULL::jsonb, NULL::int, g.count
     FROM sync_gaps g JOIN devices d ON d.id = g.device_id
    WHERE ($2::bool OR d.user_id IN (SELECT user_id FROM vis))
      AND ($3::bigint IS NULL OR d.user_id = $3)
      AND ($4::bigint IS NULL OR g.repo_id = $4)
      AND ($5::bigint IS NULL OR g.since >= $5)
      AND ($6::bigint IS NULL OR g.since <= $6)
      AND ($7::bigint IS NULL OR
           (g.since, 'gap'::text, g.device_id || '.' || g.repo_id || '.' || g.reported_at) < ($7, $8::text, $9::text))
    ORDER BY 1 DESC, 2 DESC, 3 DESC
    LIMIT $10))
SELECT p.occurred_at, p.kind, p.id, p.user_id, {LABEL}, p.repo_id, r.display_name, p.device_id, d.name,
       p.timeline_kind, p.summary, p.listed, p.gap_count, roll.bursts, roll.files
  FROM page p
  JOIN users u ON u.id = p.user_id
  JOIN repos r ON r.id = p.repo_id
  JOIN devices d ON d.id = p.device_id
  LEFT JOIN LATERAL (
    SELECT count(DISTINCT b.id) AS bursts, count(DISTINCT f.value->>'path') AS files
      FROM events b LEFT JOIN LATERAL jsonb_array_elements(b.body->'files') f ON true
     WHERE b.kind = 'burst' AND b.user_id = p.user_id AND b.intent_id = p.id) roll
    ON p.kind = 'intent'
 ORDER BY p.occurred_at DESC, p.kind DESC, p.id DESC
 LIMIT $10";

fn sql(template: &str) -> String {
    template
        .replace("{VIS}", VIS_CTE)
        .replace("{LABEL}", USER_LABEL_SQL)
}

async fn timeline_for<C: GenericClient + Sync>(
    c: &C,
    user_id: i64,
    all: bool,
    q: &TimelineQuery,
) -> Result<Page, tokio_postgres::Error> {
    let limit = q.limit.clamp(1, MAX_LIMIT);
    let take = limit + 1;
    let (c_at, c_kind, c_id) = match &q.cursor {
        Some(k) => (Some(k.at), Some(k.kind.clone()), Some(k.id.clone())),
        None => (None, None, None),
    };
    let rows = c
        .query(
            &sql(TIMELINE_SQL),
            &[
                &user_id, &all, &q.user, &q.repo, &q.from, &q.to, &c_at, &c_kind, &c_id, &take,
            ],
        )
        .await?;
    let mut out: Vec<Value> = Vec::with_capacity(rows.len());
    let mut last: Option<Cursor> = None;
    let more = rows.len() > usize::try_from(limit).unwrap_or(usize::MAX);
    for r in rows
        .iter()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
    {
        let at: i64 = r.get(0);
        let kind: String = r.get(1);
        let id: String = r.get(2);
        let gap_count: Option<i64> = r.get(12);
        let bursts: Option<i64> = r.get(13);
        let files: Option<i64> = r.get(14);
        out.push(json!({
            "occurred_at": at,
            "kind": kind,
            "id": id,
            "timeline_kind": r.get::<_, Option<String>>(9),
            "user": {"id": r.get::<_, i64>(3), "label": r.get::<_, String>(4)},
            "repo": {"id": r.get::<_, i64>(5), "name": r.get::<_, String>(6)},
            "device": {"id": r.get::<_, i64>(7), "name": r.get::<_, String>(8)},
            "data": r.get::<_, Option<Value>>(10),
            "listed": r.get::<_, Option<i32>>(11),
            "gap": gap_count.map(|n| json!({"count": n, "since": at})),
            "rollup": bursts.map(|b| json!({"bursts": b, "files": files.unwrap_or(0)})),
        }));
        last = Some(Cursor { at, kind, id });
    }
    Ok(Page {
        rows: out,
        next_cursor: if more { last.map(|k| k.render()) } else { None },
    })
}

/// The team timeline, as `v` may see it. A `user` filter naming someone `v` cannot see
/// returns an empty page (not an error, so it does not confirm the user exists).
pub async fn timeline<C: GenericClient + Sync>(
    c: &C,
    v: &Viewer,
    q: &TimelineQuery,
) -> Result<Page, tokio_postgres::Error> {
    timeline_for(c, v.user_id, v.is_admin(), q).await
}

/// All activity, unrestricted (console).
pub async fn activity<C: GenericClient + Sync>(
    c: &C,
    a: &Admin,
    q: &TimelineQuery,
) -> Result<Page, tokio_postgres::Error> {
    timeline_for(c, a.user_id, true, q).await
}

/// Related rows shown under one intent, at most this many per kind.
pub const DETAIL_ROWS: i64 = 1_000;

/// And at most about this many bytes of event bodies per kind (`octet_length(body::text)`).
///
/// One event may be 256 KiB (`MAX_EVENT_BYTES`), so 1 000 rows per kind alone would let
/// one member's own intent grow a response to hundreds of MB and the server's memory with
/// it (security review SEC-UI-1). A row is shown while the bytes *before* it are under the
/// budget, so a kind costs at most the budget plus one event, and the first row of a kind
/// is always shown. Real bursts are a few KB, so 1 000 of them fit; what is cut is counted
/// in `not_shown` and the page says so.
pub const DETAIL_BYTES_PER_KIND: i64 = 2 * 1024 * 1024;

/// Hard cap on the rows of the lists that are not paged (users, teams, team members,
/// repositories, devices, filter choices): R-SRV-7.4 wants a `LIMIT` on every list. The
/// tier is sized for hundreds of users, so the cap is far above any real list; a list that
/// reaches it says `truncated: true` and the UI shows that more exist.
pub const LIST_CAP: i64 = 5_000;

/// Repositories per risky-files page, and the body bytes one page may carry (the same
/// "bytes before the row" rule as [`DETAIL_BYTES_PER_KIND`]). Real view summaries are a few
/// KB, so a page is normally the full 200.
pub const RISKY_PAGE: i64 = 200;
pub const RISKY_PAGE_BYTES: i64 = 8 * 1024 * 1024;

/// Keep the first `cap` rows of a `LIMIT cap + 1` query; the bool says a row was cut.
pub fn capped<T>(mut rows: Vec<T>, cap: i64) -> (Vec<T>, bool) {
    let n = usize::try_from(cap).unwrap_or(usize::MAX);
    let cut = rows.len() > n;
    rows.truncate(n);
    (rows, cut)
}

/// One intent and its bursts, snapshots and restores, or `None` when it does not exist or
/// `v` may not see it (the caller answers 404 for both).
///
/// Each kind is bounded by [`DETAIL_ROWS`] and [`DETAIL_BYTES_PER_KIND`], oldest first;
/// `not_shown` counts the rows of each kind beyond the bound and `truncated` says whether
/// any was cut. The sizes are measured in SQL over keys only, and only the bodies that are
/// shown leave the database.
pub async fn intent_detail<C: GenericClient + Sync>(
    c: &C,
    v: &Viewer,
    id: &str,
) -> Result<Option<Value>, tokio_postgres::Error> {
    let Some(row) = c
        .query_opt(
            &sql(
                "WITH {VIS}
                 SELECT e.id, e.occurred_at, e.user_id, {LABEL}, e.repo_id, r.display_name, e.device_id, d.name, e.body
                   FROM events e
                   JOIN users u ON u.id = e.user_id
                   JOIN repos r ON r.id = e.repo_id
                   JOIN devices d ON d.id = e.device_id
                  WHERE e.kind = 'intent' AND e.id = $3
                    AND ($2::bool OR e.user_id IN (SELECT user_id FROM vis))",
            ),
            &[&v.user_id, &v.is_admin(), &id],
        )
        .await?
    else {
        return Ok(None);
    };
    let owner: i64 = row.get(2);
    let body: Value = row.get(8);
    let before = body
        .get("before_snapshot_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // Related rows are the intent owner's only: a ULID reused by someone else is not theirs.
    let related = c
        .query(
            "WITH rel AS (
                SELECT kind, id, occurred_at, octet_length(body::text)::bigint AS bytes
                  FROM events
                 WHERE user_id = $1
                   AND ((intent_id = $2 AND kind IN ('burst','snapshot','restore'))
                        OR (kind = 'snapshot' AND id = $3))),
             ranked AS (
                SELECT kind, id, occurred_at,
                       count(*) OVER (PARTITION BY kind) AS total,
                       row_number() OVER w AS n,
                       COALESCE(sum(bytes) OVER (w ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING), 0)::bigint AS before
                  FROM rel
                WINDOW w AS (PARTITION BY kind ORDER BY occurred_at, id))
             SELECT k.kind, k.id, k.occurred_at, b.body, k.total
               FROM ranked k JOIN events b ON b.kind = k.kind AND b.id = k.id
              WHERE k.n <= $4 AND k.before < $5
              ORDER BY k.occurred_at, k.kind, k.id",
            &[&owner, &id, &before, &DETAIL_ROWS, &DETAIL_BYTES_PER_KIND],
        )
        .await?;
    let mut bursts = Vec::new();
    let mut snapshots = Vec::new();
    let mut restores = Vec::new();
    let mut totals = [0_i64; 3];
    for r in &related {
        let kind: &str = r.get(0);
        let item = json!({
            "id": r.get::<_, String>(1),
            "occurred_at": r.get::<_, i64>(2),
            "data": r.get::<_, Value>(3),
        });
        let total: i64 = r.get(4);
        match kind {
            "burst" => {
                totals[0] = total;
                bursts.push(item);
            }
            "snapshot" => {
                totals[1] = total;
                snapshots.push(item);
            }
            _ => {
                totals[2] = total;
                restores.push(item);
            }
        }
    }
    let left = |total: i64, shown: usize| total - i64::try_from(shown).unwrap_or(i64::MAX);
    let not_shown = [
        left(totals[0], bursts.len()),
        left(totals[1], snapshots.len()),
        left(totals[2], restores.len()),
    ];
    Ok(Some(json!({
        "intent": {
            "id": row.get::<_, String>(0),
            "occurred_at": row.get::<_, i64>(1),
            "user": {"id": owner, "label": row.get::<_, String>(3)},
            "repo": {"id": row.get::<_, i64>(4), "name": row.get::<_, String>(5)},
            "device": {"id": row.get::<_, i64>(6), "name": row.get::<_, String>(7)},
            "data": body,
        },
        "bursts": bursts,
        "snapshots": snapshots,
        "restores": restores,
        "not_shown": {"bursts": not_shown[0], "snapshots": not_shown[1], "restores": not_shown[2]},
        "truncated": not_shown.iter().any(|n| *n > 0),
    })))
}

/// Per visible repository, the latest view summary `v` may see (by its pusher), by
/// repository name, one page of at most [`RISKY_PAGE`] repositories and
/// [`RISKY_PAGE_BYTES`] of bodies. `after` is the last repository id of the previous page;
/// it is looked up among the repositories `v` sees, so naming one `v` does not see gives an
/// empty page and never reveals where its name sorts.
pub async fn risky_files<C: GenericClient + Sync>(
    c: &C,
    v: &Viewer,
    after: Option<i64>,
) -> Result<Page, tokio_postgres::Error> {
    let rows = c
        .query(
            &sql("WITH {VIS},
                 latest AS (
                   SELECT DISTINCT ON (e.repo_id) e.repo_id, e.id, e.user_id, e.occurred_at
                     FROM events e
                    WHERE e.kind = 'view_summary'
                      AND ($2::bool OR e.user_id IN (SELECT user_id FROM vis))
                    ORDER BY e.repo_id, e.occurred_at DESC, e.id DESC),
                 named AS (
                   SELECT l.*, r.display_name FROM latest l JOIN repos r ON r.id = l.repo_id),
                 ranked AS (
                   SELECT nm.*, count(*) OVER () AS total, row_number() OVER w AS n,
                          COALESCE(sum(octet_length(b.body::text)) OVER (w ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING), 0)::bigint AS before
                     FROM named nm JOIN events b ON b.kind = 'view_summary' AND b.id = nm.id
                    WHERE $3::bigint IS NULL
                       OR (nm.display_name, nm.repo_id) > (SELECT display_name, repo_id FROM named WHERE repo_id = $3)
                   WINDOW w AS (ORDER BY nm.display_name, nm.repo_id))
                 SELECT k.repo_id, k.display_name, k.id, k.user_id, {LABEL}, k.occurred_at, b.body, k.total
                   FROM ranked k JOIN users u ON u.id = k.user_id
                   JOIN events b ON b.kind = 'view_summary' AND b.id = k.id
                  WHERE k.n <= $4 AND k.before < $5
                  ORDER BY k.display_name, k.repo_id"),
            &[
                &v.user_id,
                &v.is_admin(),
                &after,
                &RISKY_PAGE,
                &RISKY_PAGE_BYTES,
            ],
        )
        .await?;
    let total = rows.first().map_or(0, |r| r.get::<_, i64>(7));
    let more = total > i64::try_from(rows.len()).unwrap_or(i64::MAX);
    let next = rows.last().map(|r| r.get::<_, i64>(0).to_string());
    Ok(Page {
        rows: rows
            .iter()
            .map(|r| {
                json!({
                    "repo": {"id": r.get::<_, i64>(0), "name": r.get::<_, String>(1)},
                    "id": r.get::<_, String>(2),
                    "user": {"id": r.get::<_, i64>(3), "label": r.get::<_, String>(4)},
                    "computed_at": r.get::<_, i64>(5),
                    "data": r.get::<_, Value>(6),
                })
            })
            .collect(),
        next_cursor: if more { next } else { None },
    })
}

/// The users and repositories `v` can filter by: the visible users (all for an admin) and
/// the repositories a visible user's device has pushed to (all for an admin), each at most
/// [`LIST_CAP`] (`truncated` says one was cut).
///
/// Repositories come from `repo_clones` (one row per device and clone, written by every
/// push) joined to the devices of visible users, not from `events`: no `events` index
/// serves "any event of these users in this repository", and this list is drawn before
/// every timeline (behavior review UI-1).
pub async fn filters<C: GenericClient + Sync>(
    c: &C,
    v: &Viewer,
) -> Result<Value, tokio_postgres::Error> {
    let take = LIST_CAP + 1;
    let users = c
        .query(
            &sql("WITH {VIS}
                 SELECT u.id, {LABEL} FROM users u
                  WHERE $2::bool OR u.id IN (SELECT user_id FROM vis)
                  ORDER BY 2, 1
                  LIMIT $3"),
            &[&v.user_id, &v.is_admin(), &take],
        )
        .await?;
    let repos = c
        .query(
            &sql("WITH {VIS}
                 SELECT r.id, r.display_name FROM repos r
                  WHERE $2::bool OR r.id IN (
                        SELECT rc.repo_id FROM repo_clones rc JOIN devices d ON d.id = rc.device_id
                         WHERE d.user_id IN (SELECT user_id FROM vis))
                  ORDER BY 2, 1
                  LIMIT $3"),
            &[&v.user_id, &v.is_admin(), &take],
        )
        .await?;
    let (users, users_cut) = capped(users, LIST_CAP);
    let (repos, repos_cut) = capped(repos, LIST_CAP);
    Ok(json!({
        "users": users.iter().map(|r| json!({"id": r.get::<_, i64>(0), "label": r.get::<_, String>(1)})).collect::<Vec<_>>(),
        "repos": repos.iter().map(|r| json!({"id": r.get::<_, i64>(0), "name": r.get::<_, String>(1)})).collect::<Vec<_>>(),
        "truncated": users_cut || repos_cut,
    }))
}

/// A device row as the UI shows it. Never the token hash.
pub const DEVICE_COLUMNS: &str =
    "d.id, d.name, d.created_at, d.last_used_at, d.last_ip, d.client_version, d.revoked_at";

#[must_use]
pub fn device_json(r: &tokio_postgres::Row) -> Value {
    json!({
        "id": r.get::<_, i64>(0),
        "name": r.get::<_, String>(1),
        "created_at": r.get::<_, i64>(2),
        "last_used_at": r.get::<_, Option<i64>>(3),
        "last_ip": r.get::<_, Option<String>>(4),
        "client_version": r.get::<_, Option<String>>(5),
        "revoked_at": r.get::<_, Option<i64>>(6),
    })
}

/// One user's devices, newest first, at most [`LIST_CAP`]; the bool says more exist.
pub async fn devices_of<C: GenericClient + Sync>(
    c: &C,
    user_id: i64,
) -> Result<(Vec<Value>, bool), tokio_postgres::Error> {
    let rows = c
        .query(
            &format!(
                "SELECT {DEVICE_COLUMNS} FROM devices d WHERE d.user_id = $1
                  ORDER BY d.created_at DESC, d.id DESC LIMIT $2"
            ),
            &[&user_id, &(LIST_CAP + 1)],
        )
        .await?;
    let (rows, cut) = capped(rows, LIST_CAP);
    Ok((rows.iter().map(device_json).collect(), cut))
}

/// The viewer's own devices, newest first.
pub async fn my_devices<C: GenericClient + Sync>(
    c: &C,
    v: &Viewer,
) -> Result<(Vec<Value>, bool), tokio_postgres::Error> {
    devices_of(c, v.user_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_and_bad_parts_are_refused() {
        let k = Cursor::parse("1700000000000000:intent:01HZY3K8Q9W5V6X7Y8Z9A0B1C2").unwrap();
        assert_eq!(k.kind, "intent");
        assert_eq!(
            k.render(),
            "1700000000000000:intent:01HZY3K8Q9W5V6X7Y8Z9A0B1C2"
        );
        assert!(Cursor::parse("1700000000000000:gap:12.3.1700000000000000").is_some());
        for bad in [
            "",
            "x:intent:01HZY3K8Q9W5V6X7Y8Z9A0B1C2",
            "-1:intent:01HZY3K8Q9W5V6X7Y8Z9A0B1C2",
            "1:events:01HZY3K8Q9W5V6X7Y8Z9A0B1C2",
            "1:intent:not-a-ulid",
            "1:intent:01HZY3K8Q9W5V6X7Y8Z9A0B1C2' OR 1=1",
            "1:gap:1.2",
            "1:gap:1.2.x",
            "1:gap:01HZY3K8Q9W5V6X7Y8Z9A0B1C2",
            "1:burst",
        ] {
            assert_eq!(Cursor::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn capped_keeps_the_cap_and_says_when_it_cut() {
        assert_eq!(capped(vec![1, 2, 3], 3), (vec![1, 2, 3], false));
        assert_eq!(capped(vec![1, 2, 3, 4], 3), (vec![1, 2, 3], true));
        assert_eq!(capped(Vec::<i32>::new(), 3), (vec![], false));
    }

    #[test]
    fn only_an_admin_viewer_makes_an_admin() {
        let m = Viewer::from_checked_session(7, Role::Member);
        assert!(Admin::from_viewer(&m).is_none());
        let v = Viewer::from_checked_session(7, Role::Viewer);
        assert!(Admin::from_viewer(&v).is_none());
        let a = Viewer::from_checked_session(9, Role::Admin);
        assert_eq!(Admin::from_viewer(&a).map(|a| a.user_id()), Some(9));
    }

    /// The session guard is the only caller of the `Viewer` constructor.
    #[test]
    fn only_the_session_guard_builds_a_viewer() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        for d in ["src", "tests", "examples"] {
            walk(&root.join(d), &mut files);
        }
        let mut callers = Vec::new();
        for f in files {
            if f.ends_with("db/read.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&f).unwrap();
            for _ in text.matches("from_checked_session(") {
                callers.push(f.strip_prefix(root).unwrap().display().to_string());
            }
        }
        assert_eq!(callers, ["src/http/guard.rs"]);
    }

    /// Every query over pushed data carries the visibility rule (R-ROLE-4).
    #[test]
    fn every_event_query_applies_the_visibility_rule() {
        let src = include_str!("read.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        for (i, chunk) in body.split("FROM events e").enumerate().skip(1) {
            let window: String = chunk.chars().take(700).collect();
            assert!(
                window.contains("e.user_id IN (SELECT user_id FROM vis)"),
                "events query #{i} has no visibility clause: {window}"
            );
        }
    }
}
