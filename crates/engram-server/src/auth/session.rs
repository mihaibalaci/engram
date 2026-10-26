//! Browser sessions (design §8.5, R-AUTH-8, threat model T22, T28).
//!
//! A session exists only after a successful login callback, with a fresh 256-bit id each
//! time, so there is nothing to fix before login (fixation) and every login rotates. The
//! cookie holds the id; the table holds its SHA-256. Cookie: `__Host-engram_session` with
//! `Secure` when `public_url` is https, `engram_session` on `http://localhost`; always
//! `HttpOnly`, `SameSite=Lax`, `Path=/`, no `Domain`.
//!
//! A session is valid while `expires_at` (absolute, 12 h) is ahead and `last_seen_at` is
//! within the idle limit (2 h). `last_seen_at` is written at most once a minute, so a busy
//! page does not turn every request into a write.

use axum::http::HeaderMap;
use axum::http::header::COOKIE;
use deadpool_postgres::GenericClient;

use super::{Role, UserStatus, hex, is_hex64, random_hex32, sha256};
use crate::clock::secs;
use crate::config::Limits;
use crate::db::provision::{parse_role, parse_status};

pub const COOKIE_HTTP: &str = "engram_session";
pub const COOKIE_HTTPS: &str = "__Host-engram_session";
/// The login-flow cookie, scoped to `/auth` (design §8.2).
pub const LOGIN_COOKIE: &str = "engram_login";
/// `last_seen_at` is rewritten at most this often.
pub const TOUCH_EVERY_SECS: i64 = 60;

#[must_use]
pub const fn cookie_name(https: bool) -> &'static str {
    if https { COOKIE_HTTPS } else { COOKIE_HTTP }
}

#[must_use]
pub fn set_cookie(https: bool, raw_id: &str) -> String {
    let secure = if https { "; Secure" } else { "" };
    format!(
        "{}={raw_id}; Path=/; HttpOnly; SameSite=Lax{secure}",
        cookie_name(https)
    )
}

#[must_use]
pub fn clear_cookie(https: bool) -> String {
    let secure = if https { "; Secure" } else { "" };
    format!(
        "{}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure}",
        cookie_name(https)
    )
}

#[must_use]
pub fn login_cookie(https: bool, state: &str) -> String {
    let secure = if https { "; Secure" } else { "" };
    format!("{LOGIN_COOKIE}={state}; Path=/auth; HttpOnly; SameSite=Lax; Max-Age=600{secure}")
}

#[must_use]
pub fn clear_login_cookie(https: bool) -> String {
    let secure = if https { "; Secure" } else { "" };
    format!("{LOGIN_COOKIE}=; Path=/auth; HttpOnly; SameSite=Lax; Max-Age=0{secure}")
}

/// The value of cookie `name`, from any `Cookie` header.
#[must_use]
pub fn read_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// The raw session id from the request, if it is well-formed.
#[must_use]
pub fn raw_id(headers: &HeaderMap, https: bool) -> Option<&str> {
    read_cookie(headers, cookie_name(https)).filter(|v| is_hex64(v))
}

/// A live session and its user.
#[derive(Debug, Clone)]
pub struct Session {
    pub id_hash: Vec<u8>,
    pub user_id: i64,
    pub role: Role,
    pub status: UserStatus,
}

/// Insert a new session for `user_id` and return its raw id (for the cookie only).
pub async fn create<C: GenericClient + Sync>(
    c: &C,
    user_id: i64,
    now: i64,
    limits: &Limits,
    ip: Option<&str>,
    user_agent: Option<&str>,
) -> Result<String, tokio_postgres::Error> {
    let raw = random_hex32();
    let ua: Option<String> = user_agent.map(|s| s.chars().take(256).collect());
    c.execute(
        "INSERT INTO sessions (id_hash, user_id, created_at, last_seen_at, expires_at, ip, user_agent)
         VALUES ($1, $2, $3, $3, $4, $5, $6)",
        &[&sha256(raw.as_bytes()), &user_id, &now, &(now + secs(limits.session_absolute_secs)), &ip, &ua],
    )
    .await?;
    Ok(raw)
}

/// The session for `raw`, if it is live, with `last_seen_at` refreshed when due.
pub async fn lookup<C: GenericClient + Sync>(
    c: &C,
    raw: &str,
    now: i64,
    limits: &Limits,
) -> Result<Option<Session>, tokio_postgres::Error> {
    let id_hash = sha256(raw.as_bytes());
    let Some(row) = c
        .query_opt(
            "SELECT s.user_id, s.last_seen_at, u.role, u.status
               FROM sessions s JOIN users u ON u.id = s.user_id
              WHERE s.id_hash = $1 AND s.expires_at > $2 AND s.last_seen_at > $3",
            &[&id_hash, &now, &(now - secs(limits.session_idle_secs))],
        )
        .await?
    else {
        return Ok(None);
    };
    let last_seen: i64 = row.get(1);
    if now - last_seen >= secs(TOUCH_EVERY_SECS) {
        c.execute(
            "UPDATE sessions SET last_seen_at = $2 WHERE id_hash = $1",
            &[&id_hash, &now],
        )
        .await?;
    }
    Ok(Some(Session {
        id_hash,
        user_id: row.get(0),
        role: parse_role(row.get::<_, &str>(2)),
        status: parse_status(row.get::<_, &str>(3)),
    }))
}

pub async fn delete<C: GenericClient + Sync>(
    c: &C,
    id_hash: &[u8],
) -> Result<(), tokio_postgres::Error> {
    c.execute("DELETE FROM sessions WHERE id_hash = $1", &[&id_hash])
        .await?;
    Ok(())
}

/// Short, non-reversible form of a session for log fields and limiter keys.
#[must_use]
pub fn key(id_hash: &[u8]) -> String {
    hex(&id_hash[..id_hash.len().min(8)])
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn cookie_flags_per_mode() {
        let v = "a".repeat(64);
        assert_eq!(
            set_cookie(false, &v),
            format!("engram_session={v}; Path=/; HttpOnly; SameSite=Lax")
        );
        assert_eq!(
            set_cookie(true, &v),
            format!("__Host-engram_session={v}; Path=/; HttpOnly; SameSite=Lax; Secure")
        );
        assert!(clear_cookie(true).contains("Max-Age=0"));
        assert_eq!(
            login_cookie(false, "s"),
            "engram_login=s; Path=/auth; HttpOnly; SameSite=Lax; Max-Age=600"
        );
        assert!(!set_cookie(true, &v).contains("Domain"));
    }

    #[test]
    fn cookies_are_read_from_any_header_and_must_be_well_formed() {
        let mut h = HeaderMap::new();
        h.append(COOKIE, HeaderValue::from_static("a=1; engram_login=xyz"));
        h.append(
            COOKIE,
            HeaderValue::from_str(&format!("engram_session={}", "b".repeat(64))).unwrap(),
        );
        assert_eq!(read_cookie(&h, "engram_login"), Some("xyz"));
        assert_eq!(raw_id(&h, false), Some("b".repeat(64).as_str()));
        assert_eq!(raw_id(&h, true), None);
        let mut h = HeaderMap::new();
        h.append(COOKIE, HeaderValue::from_static("engram_session=short"));
        assert_eq!(raw_id(&h, false), None);
    }
}
