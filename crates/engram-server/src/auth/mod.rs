//! Authentication: browser login (OIDC, GitHub), sessions, CSRF, device login.
//!
//! Every secret this module mints is 256 bits from the OS (`getrandom`), shown to its holder
//! once and stored only as SHA-256 (design §8.1). Plain SHA-256 is right for these: the
//! inputs are random 256-bit values, so there is nothing to brute-force offline, and a hash
//! lookup on a unique index is what makes "compare" constant-time for free.

pub mod csrf;
pub mod device;
pub mod github;
pub mod oidc;
pub mod session;

use std::fmt;
use std::str::FromStr;

use ring::digest;

/// Roles, highest first. `admin` > `member` > `viewer` (design §9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    Viewer,
    Member,
    Admin,
}

impl Role {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Member => "member",
            Self::Admin => "admin",
        }
    }

    /// Whether this role satisfies `min`.
    #[must_use]
    pub fn at_least(self, min: Self) -> bool {
        self >= min
    }
}

impl FromStr for Role {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "viewer" => Ok(Self::Viewer),
            "member" => Ok(Self::Member),
            "admin" => Ok(Self::Admin),
            other => Err(format!("unknown role {other:?}")),
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UserStatus {
    Pending,
    Active,
    Disabled,
}

impl UserStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Disabled => "disabled",
        }
    }
}

impl FromStr for UserStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "pending" => Ok(Self::Pending),
            "active" => Ok(Self::Active),
            "disabled" => Ok(Self::Disabled),
            other => Err(format!("unknown status {other:?}")),
        }
    }
}

impl fmt::Display for UserStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a browser login failed. [`LoginError::class`] is what the login page, the log line
/// and the `login_failure` audit row carry: a fixed word, never a value from the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginError {
    /// No login cookie, or the callback's `state` does not match it.
    StateMismatch,
    /// No live flow row for this state and provider (expired, used, or another provider's).
    FlowExpired,
    /// RFC 9207 `iss` on the callback is not this provider's issuer.
    IssuerMismatch,
    /// Discovery, JWKS or the user API could not be reached.
    ProviderUnavailable,
    /// The IdP refused the code exchange (bad code, wrong PKCE verifier, client auth).
    CodeExchange,
    /// The ID token failed a check; the detail is a fixed class for the log.
    TokenInvalid(&'static str),
    /// GitHub: not an active member of any `allowed_orgs` org.
    OrgNotAllowed,
    UserDisabled,
    /// The IdP sent the browser back with `error=…` (the user declined, for example).
    ProviderError,
}

impl LoginError {
    #[must_use]
    pub const fn class(self) -> &'static str {
        match self {
            Self::StateMismatch => "state_mismatch",
            Self::FlowExpired => "flow_expired",
            Self::IssuerMismatch => "issuer_mismatch",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::CodeExchange => "code_exchange",
            Self::TokenInvalid(_) => "token_invalid",
            Self::OrgNotAllowed => "org_not_allowed",
            Self::UserDisabled => "user_disabled",
            Self::ProviderError => "provider_error",
        }
    }
}

/// `n` random bytes from the OS.
///
/// # Panics
/// If the OS random source fails, which leaves nothing safe to do.
#[must_use]
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("the OS random source failed");
    b
}

/// 256 random bits as 64 lowercase hex characters.
#[must_use]
pub fn random_hex32() -> String {
    hex(&random_bytes(32))
}

/// 32 random bytes as 43 characters of unpadded base64url: PKCE verifiers and nonces.
#[must_use]
pub fn random_b64url32() -> String {
    b64url(&random_bytes(32))
}

#[must_use]
pub fn sha256(data: &[u8]) -> Vec<u8> {
    digest::digest(&digest::SHA256, data).as_ref().to_vec()
}

#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(HEX[usize::from(b >> 4)]));
        s.push(char::from(HEX[usize::from(b & 0xf)]));
    }
    s
}

/// Unpadded base64url.
#[must_use]
pub fn b64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = match chunk.len() {
            3 => (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]),
            2 => (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8),
            _ => u32::from(chunk[0]) << 16,
        };
        let take = chunk.len() + 1;
        for i in 0..take {
            out.push(char::from(A[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    out
}

/// Constant-time equality of two byte strings. The length is not secret (every compared value
/// has a fixed, public length), so a length mismatch returns early.
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `^[0-9a-f]{64}$`.
#[must_use]
pub fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `return_to` (design §7.10): starts with `/`, not `//`, no `\`, no control characters,
/// at most 512 bytes; anything else becomes `/`.
#[must_use]
pub fn safe_return_to(raw: Option<&str>) -> String {
    match raw {
        Some(r)
            if r.starts_with('/')
                && !r.starts_with("//")
                && !r.contains('\\')
                && r.len() <= 512
                && !r.chars().any(char::is_control) =>
        {
            r.to_owned()
        }
        _ => "/".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_are_ordered() {
        assert!(Role::Admin.at_least(Role::Member));
        assert!(Role::Member.at_least(Role::Member));
        assert!(!Role::Viewer.at_least(Role::Member));
        for r in [Role::Viewer, Role::Member, Role::Admin] {
            assert_eq!(r.as_str().parse::<Role>(), Ok(r));
        }
    }

    #[test]
    fn encodings() {
        assert_eq!(hex(&[0, 0xab, 0xff]), "00abff");
        assert_eq!(b64url(b""), "");
        assert_eq!(b64url(b"f"), "Zg");
        assert_eq!(b64url(b"fo"), "Zm8");
        assert_eq!(b64url(b"foo"), "Zm9v");
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
        assert_eq!(random_hex32().len(), 64);
        assert!(is_hex64(&random_hex32()));
        assert_eq!(random_b64url32().len(), 43);
        assert!(!is_hex64(&"A".repeat(64)));
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    #[test]
    fn return_to_is_same_origin_only() {
        assert_eq!(
            safe_return_to(Some("/device?code=BCDF-GHJK")),
            "/device?code=BCDF-GHJK"
        );
        for bad in [
            "//evil.example",
            "https://evil.example",
            "/\\evil",
            "evil",
            "/a\nb",
        ] {
            assert_eq!(safe_return_to(Some(bad)), "/", "{bad:?}");
        }
        assert_eq!(safe_return_to(Some(&format!("/{}", "a".repeat(600)))), "/");
        assert_eq!(safe_return_to(None), "/");
    }
}
