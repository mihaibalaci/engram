//! Device login and device tokens (design §8.1, §8.7, R-AUTH-3..5, threat model T10, T17,
//! T17b, T18, T19).
//!
//! RFC 8628 shaped. The laptop asks for a code pair; the person opens `/device`, signs in
//! through SSO and approves; the laptop's poll then claims the approval **once**, in one
//! transaction whose first statement is
//! `UPDATE device_codes SET status = 'consumed' WHERE … AND status = 'approved' … RETURNING`.
//! Two concurrent polls therefore create at most one device: the row lock makes the second
//! wait, after which it matches nothing and gets `invalid_grant`.
//!
//! Secrets: the device code is 64 hex characters and the device token is `engd_` + 64 hex;
//! both are stored only as SHA-256. The user code is 8 characters of
//! `BCDFGHJKLMNPQRSTVWXZ` (no vowels, so no words; ≈ 34.6 bits), shown `XXXX-XXXX`, valid
//! for 10 minutes, and guessing is bounded by the device-code limiter (`ratelimit`).

use deadpool_postgres::{GenericClient, Object};

use super::{hex, is_hex64, random_bytes, random_hex32, sha256};
use crate::clock::secs;
use crate::db::{DbError, is_unique_violation};

pub const ALPHABET: &[u8; 20] = b"BCDFGHJKLMNPQRSTVWXZ";
pub const USER_CODE_LEN: usize = 8;
pub const INTERVAL_SECS: i32 = 5;
/// Added to the interval on each `slow_down`.
pub const SLOW_DOWN_SECS: i32 = 5;
pub const TOKEN_PREFIX: &str = "engd_";
/// Attempts at a fresh user code before `authorize` answers 503.
pub const USER_CODE_ATTEMPTS: usize = 5;
const USER_CODE_CONSTRAINT: &str = "device_codes_user_code_key";

/// A fresh random user code (rejection sampling, so every letter is equally likely).
#[must_use]
pub fn random_user_code() -> String {
    let mut out = String::with_capacity(USER_CODE_LEN);
    while out.len() < USER_CODE_LEN {
        for b in random_bytes(16) {
            // 240 = 12 × 20: bytes at or above it would bias the first letters.
            if b < 240 && out.len() < USER_CODE_LEN {
                out.push(char::from(ALPHABET[usize::from(b % 20)]));
            }
        }
    }
    out
}

/// Upper-cased, `-` removed, exactly 8 letters of the alphabet.
#[must_use]
pub fn normalize_user_code(raw: &str) -> Option<String> {
    let s: String = raw
        .chars()
        .filter(|c| *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (s.len() == USER_CODE_LEN && s.bytes().all(|b| ALPHABET.contains(&b))).then_some(s)
}

/// `XXXX-XXXX`.
#[must_use]
pub fn display_user_code(code: &str) -> String {
    if code.len() == USER_CODE_LEN {
        format!("{}-{}", &code[..4], &code[4..])
    } else {
        code.to_owned()
    }
}

/// `engd_` + 64 lowercase hex.
#[must_use]
pub fn valid_token_format(t: &str) -> bool {
    t.strip_prefix(TOKEN_PREFIX).is_some_and(is_hex64)
}

#[must_use]
pub fn new_token() -> String {
    format!("{TOKEN_PREFIX}{}", hex(&random_bytes(32)))
}

/// Where user codes come from. Random in every build; a test build can script them to force
/// a collision (design §13.3).
#[derive(Debug, Default)]
pub struct CodeSource {
    #[cfg(any(test, feature = "testing"))]
    scripted: std::sync::Mutex<std::collections::VecDeque<String>>,
    #[cfg(any(test, feature = "testing"))]
    always: std::sync::Mutex<Option<String>>,
}

impl CodeSource {
    pub fn next(&self) -> String {
        #[cfg(any(test, feature = "testing"))]
        {
            if let Some(c) = self
                .scripted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
            {
                return c;
            }
            if let Some(c) = self
                .always
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
            {
                return c;
            }
        }
        random_user_code()
    }

    /// Return these codes first, then random ones.
    #[cfg(any(test, feature = "testing"))]
    pub fn script(&self, codes: &[&str]) {
        let mut q = self
            .scripted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.extend(codes.iter().map(|c| (*c).to_owned()));
    }

    /// Return this code for ever (`None` to stop).
    #[cfg(any(test, feature = "testing"))]
    pub fn always(&self, code: Option<&str>) {
        *self
            .always
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = code.map(str::to_owned);
    }
}

pub struct Issued {
    pub device_code: String,
    pub user_code: String,
}

/// Create a pending code pair. `None` after [`USER_CODE_ATTEMPTS`] user-code collisions.
pub async fn authorize(
    c: &Object,
    source: &CodeSource,
    device_name: &str,
    client_version: &str,
    ip: &str,
    now: i64,
    ttl_secs: i64,
) -> Result<Option<Issued>, DbError> {
    for _ in 0..USER_CODE_ATTEMPTS {
        let device_code = random_hex32();
        let user_code = source.next();
        let r = c
            .execute(
                "INSERT INTO device_codes (device_code_hash, user_code, device_name, client_version, created_ip,
                                           status, interval_secs, created_at, expires_at)
                 VALUES ($1, $2, $3, $4, $5, 'pending', $6, $7, $8)",
                &[
                    &sha256(device_code.as_bytes()),
                    &user_code,
                    &device_name,
                    &client_version,
                    &ip,
                    &INTERVAL_SECS,
                    &now,
                    &(now + secs(ttl_secs)),
                ],
            )
            .await;
        match r {
            Ok(_) => {
                return Ok(Some(Issued {
                    device_code,
                    user_code,
                }));
            }
            Err(e) if is_unique_violation(&e, USER_CODE_CONSTRAINT) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

/// One poll's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Poll {
    Pending,
    SlowDown,
    Denied,
    Expired,
    /// Unknown, already used, or claimed by a concurrent poll.
    Invalid,
    Approved {
        token: String,
        device_id: i64,
        identity: String,
    },
}

impl Poll {
    /// The RFC 8628 error code, for every answer but `Approved`.
    #[must_use]
    pub const fn error(&self) -> &'static str {
        match self {
            Self::Pending => "authorization_pending",
            Self::SlowDown => "slow_down",
            Self::Denied => "access_denied",
            Self::Expired => "expired_token",
            Self::Invalid | Self::Approved { .. } => "invalid_grant",
        }
    }
}

/// `github:<login>` / `oidc:<id>:<email or sub>` of a user row.
pub const IDENTITY_SQL: &str = "u.provider || ':' || COALESCE(u.login, u.email, u.subject)";

pub async fn poll(c: &mut Object, device_code: &str, now: i64, ip: &str) -> Result<Poll, DbError> {
    if !is_hex64(device_code) {
        return Ok(Poll::Invalid);
    }
    let hash = sha256(device_code.as_bytes());
    let Some(row) = c
        .query_opt(
            "SELECT status, interval_secs, last_poll_at, expires_at FROM device_codes WHERE device_code_hash = $1",
            &[&hash],
        )
        .await?
    else {
        return Ok(Poll::Invalid);
    };
    let status: &str = row.get(0);
    let interval: i32 = row.get(1);
    let last_poll: Option<i64> = row.get(2);
    let expires_at: i64 = row.get(3);
    if status == "consumed" {
        return Ok(Poll::Invalid);
    }
    if expires_at <= now {
        return Ok(Poll::Expired);
    }
    match status {
        "pending" => {
            if last_poll.is_some_and(|t| now - t < secs(i64::from(interval))) {
                c.execute(
                    "UPDATE device_codes SET interval_secs = interval_secs + $2, last_poll_at = $3
                      WHERE device_code_hash = $1",
                    &[&hash, &SLOW_DOWN_SECS, &now],
                )
                .await?;
                return Ok(Poll::SlowDown);
            }
            c.execute(
                "UPDATE device_codes SET last_poll_at = $2 WHERE device_code_hash = $1",
                &[&hash, &now],
            )
            .await?;
            Ok(Poll::Pending)
        }
        "denied" => Ok(Poll::Denied),
        "approved" => claim(c, &hash, now, ip).await,
        _ => Ok(Poll::Invalid),
    }
}

/// The single-use claim of an approved code: one device per approval.
async fn claim(c: &mut Object, hash: &[u8], now: i64, ip: &str) -> Result<Poll, DbError> {
    let tx = c.transaction().await?;
    let Some(row) = tx
        .query_opt(
            "UPDATE device_codes SET status = 'consumed'
              WHERE device_code_hash = $1 AND status = 'approved' AND expires_at > $2
             RETURNING approved_by, device_name, client_version",
            &[&hash, &now],
        )
        .await?
    else {
        tx.rollback().await?;
        return Ok(Poll::Invalid);
    };
    let user_id: i64 = row.get(0);
    let name: String = row.get(1);
    let version: String = row.get(2);
    let token = new_token();
    let device_id: i64 = tx
        .query_one(
            "INSERT INTO devices (user_id, name, token_hash, created_at, last_ip, client_version)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
            &[
                &user_id,
                &name,
                &sha256(token.as_bytes()),
                &now,
                &ip,
                &version,
            ],
        )
        .await?
        .get(0);
    let identity: String = tx
        .query_one(
            &format!("SELECT {IDENTITY_SQL} FROM users u WHERE u.id = $1"),
            &[&user_id],
        )
        .await?
        .get(0);
    tx.commit().await?;
    Ok(Poll::Approved {
        token,
        device_id,
        identity,
    })
}

/// A pending code, as the approval page shows it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PendingCode {
    pub user_code: String,
    pub device_name: String,
    pub client_version: String,
    pub requested_ip: Option<String>,
    pub requested_at: i64,
    pub expires_at: i64,
}

/// The pending, unexpired code `user_code` (normalized), if any. Unknown and non-pending
/// look the same to the caller.
pub async fn describe<C: GenericClient + Sync>(
    c: &C,
    user_code: &str,
    now: i64,
) -> Result<Option<PendingCode>, tokio_postgres::Error> {
    let row = c
        .query_opt(
            "SELECT device_name, client_version, created_ip, created_at, expires_at FROM device_codes
              WHERE user_code = $1 AND status = 'pending' AND expires_at > $2",
            &[&user_code, &now],
        )
        .await?;
    Ok(row.map(|r| PendingCode {
        user_code: display_user_code(user_code),
        device_name: r.get(0),
        client_version: r.get(1),
        requested_ip: r.get(2),
        requested_at: r.get(3),
        expires_at: r.get(4),
    }))
}

/// Approve or deny a pending code. False when it is not pending (or unknown, or expired).
pub async fn decide<C: GenericClient + Sync>(
    c: &C,
    user_code: &str,
    approve: bool,
    approver: i64,
    now: i64,
) -> Result<Option<String>, tokio_postgres::Error> {
    let status = if approve { "approved" } else { "denied" };
    let row = c
        .query_opt(
            "UPDATE device_codes SET status = $2, approved_by = $3
              WHERE user_code = $1 AND status = 'pending' AND expires_at > $4
             RETURNING device_name",
            &[&user_code, &status, &approver, &now],
        )
        .await?;
    Ok(row.map(|r| r.get(0)))
}

/// A device token's row and its user, for the device guard.
#[derive(Debug, Clone)]
pub struct DeviceRow {
    pub device_id: i64,
    pub user_id: i64,
    pub name: String,
    pub revoked: bool,
    /// `COALESCE(last_used_at, created_at)`.
    pub last_active: i64,
    pub role: String,
    pub status: String,
    pub identity: String,
}

pub async fn lookup_token<C: GenericClient + Sync>(
    c: &C,
    token: &str,
) -> Result<Option<DeviceRow>, tokio_postgres::Error> {
    let row = c
        .query_opt(
            &format!(
                "SELECT d.id, d.user_id, d.name, d.revoked_at IS NOT NULL, COALESCE(d.last_used_at, d.created_at),
                        u.role, u.status, {IDENTITY_SQL}
                   FROM devices d JOIN users u ON u.id = d.user_id
                  WHERE d.token_hash = $1"
            ),
            &[&sha256(token.as_bytes())],
        )
        .await?;
    Ok(row.map(|r| DeviceRow {
        device_id: r.get(0),
        user_id: r.get(1),
        name: r.get(2),
        revoked: r.get(3),
        last_active: r.get(4),
        role: r.get(5),
        status: r.get(6),
        identity: r.get(7),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_codes_use_only_the_alphabet_and_normalize() {
        for _ in 0..200 {
            let c = random_user_code();
            assert_eq!(c.len(), 8);
            assert!(c.bytes().all(|b| ALPHABET.contains(&b)), "{c}");
        }
        assert_eq!(
            normalize_user_code("bcdf-ghjk").as_deref(),
            Some("BCDFGHJK")
        );
        assert_eq!(normalize_user_code("BCDFGHJK").as_deref(), Some("BCDFGHJK"));
        for bad in ["ABCD-EFGH", "BCDF-GHJ", "BCDF GHJK", ""] {
            assert_eq!(normalize_user_code(bad), None, "{bad}");
        }
        assert_eq!(display_user_code("BCDFGHJK"), "BCDF-GHJK");
    }

    #[test]
    fn tokens_have_the_documented_format() {
        let t = new_token();
        assert!(valid_token_format(&t), "{t}");
        assert_eq!(t.len(), 69);
        assert!(!valid_token_format(&t.to_uppercase()));
        assert!(!valid_token_format(&format!("ghp_{}", &t[5..])));
        assert!(!valid_token_format("engd_"));
    }

    #[test]
    fn scripted_codes_come_first() {
        let s = CodeSource::default();
        s.script(&["BBBBBBBB"]);
        assert_eq!(s.next(), "BBBBBBBB");
        s.always(Some("CCCCCCCC"));
        assert_eq!(s.next(), "CCCCCCCC");
        assert_eq!(s.next(), "CCCCCCCC");
        s.always(None);
        assert_ne!(s.next(), "CCCCCCCC");
    }
}
