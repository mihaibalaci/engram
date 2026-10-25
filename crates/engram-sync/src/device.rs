//! Device login on the laptop (design §5.7), modelled on RFC 8628.
//!
//! The server is untrusted input here (threat model T45b). Everything it returns is checked
//! in this module, inside the daemon, before the CLI sees it:
//!
//! - the verification URLs must be `http`/`https` with **the same scheme, host and port as
//!   the configured server** (the loopback names count as one host), no userinfo, no control
//!   or whitespace character, at most 512 bytes. `verification_uri_complete` is optional and
//!   dropped if it fails; a failing `verification_uri` stops the login with nothing stored;
//! - the user code must match the device-code alphabet;
//! - the device code must be 1–128 printable ASCII characters (it is only sent back);
//! - `interval` is clamped to 1–60 s and `expires_in` to 60–1800 s;
//! - `identity`, `device_id` and every reason are reduced by [`sanitize`] to at most 128
//!   characters of `0x20..=0x7e`, which removes terminal escape sequences.

use std::time::Duration;

use engram_wire::{
    DeviceAuthorizeRequest, DeviceAuthorizeResponse, DeviceTokenRequest, DeviceTokenResponse,
    OAuthError,
};

use crate::url::{ServerUrl, parse};
use crate::{Client, Token, TransportError};

/// Longest verification URL accepted.
pub const MAX_URI_BYTES: usize = 512;
/// Longest sanitised string.
pub const MAX_TEXT: usize = 128;
const USER_CODE_ALPHABET: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ";

/// At most 128 characters, each in `0x20..=0x7e`; anything else becomes `?`.
#[must_use]
pub fn sanitize(s: &str) -> String {
    crate::guard::check();
    s.chars()
        .take(MAX_TEXT)
        .map(|c| if (' '..='~').contains(&c) { c } else { '?' })
        .collect()
}

/// `XXXX-XXXX` or `XXXXXXXX` over the alphabet.
#[must_use]
pub fn valid_user_code(code: &str) -> bool {
    crate::guard::check();
    let b = code.as_bytes();
    let letters = |s: &[u8]| s.len() == 4 && s.iter().all(|c| USER_CODE_ALPHABET.contains(c));
    match b.len() {
        9 => b[4] == b'-' && letters(&b[..4]) && letters(&b[5..]),
        8 => letters(&b[..4]) && letters(&b[4..]),
        _ => false,
    }
}

/// Check a verification URL against the configured server. `Err` carries the user-facing
/// text.
pub fn check_verification_uri(server: &ServerUrl, uri: &str) -> Result<(), String> {
    crate::guard::check();
    let refuse = |shown: String| {
        Err(format!(
            "the server returned an unexpected verification URL ({shown}); nothing was opened"
        ))
    };
    if uri.len() > MAX_URI_BYTES {
        return refuse(format!("{} bytes", uri.len()));
    }
    let Ok(parsed) = parse(uri) else {
        let scheme = uri.split_once(':').map_or("?", |(s, _)| s);
        return refuse(format!("{}:…", sanitize(scheme)));
    };
    if !parsed.same_origin(server.parsed()) {
        return refuse(parsed.origin_text());
    }
    Ok(())
}

/// A validated device authorization.
#[derive(Clone, PartialEq, Eq)]
pub struct Authorization {
    /// Sent back on each poll; never shown or logged.
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: Duration,
    pub interval: Duration,
}

impl std::fmt::Debug for Authorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authorization")
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .finish_non_exhaustive()
    }
}

/// Validate the server's answer to `device/authorize`.
pub fn validate_authorization(
    server: &ServerUrl,
    r: DeviceAuthorizeResponse,
) -> Result<Authorization, String> {
    crate::guard::check();
    check_verification_uri(server, &r.verification_uri)?;
    let complete = r
        .verification_uri_complete
        .filter(|u| check_verification_uri(server, u).is_ok());
    if !valid_user_code(&r.user_code) {
        return Err("the server returned a malformed user code".to_owned());
    }
    if r.device_code.is_empty()
        || r.device_code.len() > MAX_TEXT
        || !r.device_code.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return Err("the server returned a malformed device code".to_owned());
    }
    Ok(Authorization {
        device_code: r.device_code,
        user_code: r.user_code,
        verification_uri: r.verification_uri,
        verification_uri_complete: complete,
        expires_in: Duration::from_secs(r.expires_in.clamp(60, 1_800)),
        interval: Duration::from_secs(r.interval.clamp(1, 60)),
    })
}

/// `POST /api/v1/device/authorize`.
pub fn authorize(
    client: &Client,
    device_name: &str,
    client_version: &str,
) -> Result<Authorization, String> {
    crate::guard::check();
    let body = serde_json::to_vec(&DeviceAuthorizeRequest {
        device_name: device_name.to_owned(),
        client_version: client_version.to_owned(),
    })
    .map_err(|e| e.to_string())?;
    let reply = client
        .post_json("/api/v1/device/authorize", None, &body, None)
        .map_err(|TransportError(m)| m)?;
    if reply.status != 200 {
        return Err(format!(
            "the server refused to start a device login (HTTP {})",
            reply.status
        ));
    }
    let r: DeviceAuthorizeResponse = serde_json::from_str(&reply.body)
        .map_err(|_| "the server's device-login answer could not be read".to_owned())?;
    validate_authorization(client.server(), r)
}

/// One poll's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Poll {
    Pending,
    /// Poll more slowly: the caller adds 5 s to its interval.
    SlowDown,
    Denied,
    /// Expired, or no longer valid (already used): log in again.
    Expired,
    Approved {
        token: Token,
        device_id: String,
        identity: String,
    },
}

/// Classify a token-endpoint answer.
pub fn classify_poll(status: u16, body: &str) -> Result<Poll, String> {
    crate::guard::check();
    if status == 200 {
        let r: DeviceTokenResponse = serde_json::from_str(body)
            .map_err(|_| "the server's approval could not be read".to_owned())?;
        let token = Token::parse(&r.access_token)
            .map_err(|_| "the server returned a malformed device token".to_owned())?;
        return Ok(Poll::Approved {
            token,
            device_id: sanitize(&r.device_id),
            identity: sanitize(&r.identity),
        });
    }
    let error = serde_json::from_str::<OAuthError>(body)
        .map(|e| e.error)
        .unwrap_or_default();
    match error.as_str() {
        "authorization_pending" => Ok(Poll::Pending),
        "slow_down" => Ok(Poll::SlowDown),
        "access_denied" => Ok(Poll::Denied),
        "expired_token" | "invalid_grant" => Ok(Poll::Expired),
        _ => Err(format!(
            "the server answered the login poll with HTTP {status} ({})",
            sanitize(&error)
        )),
    }
}

/// `POST /api/v1/device/token`.
pub fn poll(client: &Client, device_code: &str) -> Result<Poll, String> {
    crate::guard::check();
    let body = serde_json::to_vec(&DeviceTokenRequest {
        device_code: device_code.to_owned(),
    })
    .map_err(|e| e.to_string())?;
    let reply = client
        .post_json("/api/v1/device/token", None, &body, None)
        .map_err(|TransportError(m)| m)?;
    classify_poll(reply.status, &reply.body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_server_url;

    fn server(s: &str) -> ServerUrl {
        parse_server_url(s).unwrap()
    }

    fn answer(uri: &str) -> DeviceAuthorizeResponse {
        DeviceAuthorizeResponse {
            device_code: "a".repeat(64),
            user_code: "BCDF-GHJK".into(),
            verification_uri: uri.into(),
            verification_uri_complete: Some(format!("{uri}?code=BCDF-GHJK")),
            expires_in: 600,
            interval: 5,
        }
    }

    #[test]
    fn hostile_verification_uris_are_refused_and_nothing_is_kept() {
        let s = server("https://engram.example");
        for bad in [
            "file:///Applications/Calculator.app",
            "smb://attacker/share",
            "https://evil.example/device",
            "https://user:pass@engram.example/device",
            "http://engram.example/device",
            "https://engram.example:8443/device",
            "https://engram.example/device\u{1b}[2J",
        ] {
            let e = validate_authorization(&s, answer(bad)).unwrap_err();
            assert!(
                e.contains("unexpected verification URL") && e.contains("nothing was opened"),
                "{bad}: {e}"
            );
            assert!(!e.contains('\u{1b}'), "{e:?}");
        }
        let long = format!("https://engram.example/{}", "a".repeat(600));
        assert!(validate_authorization(&s, answer(&long)).is_err());
    }

    #[test]
    fn the_message_names_only_the_origin() {
        let e = validate_authorization(
            &server("https://engram.example"),
            answer("https://evil.example/phish?token=x"),
        )
        .unwrap_err();
        assert!(e.contains("(https://evil.example:443)"), "{e}");
        assert!(!e.contains("phish"), "{e}");
    }

    #[test]
    fn loopback_names_are_equivalent_and_a_bad_complete_uri_is_dropped() {
        let s = server("http://127.0.0.1:8480");
        let mut a = answer("http://localhost:8480/device");
        a.verification_uri_complete = Some("https://evil.example/?code=X".into());
        let ok = validate_authorization(&s, a).unwrap();
        assert_eq!(ok.verification_uri, "http://localhost:8480/device");
        assert_eq!(ok.verification_uri_complete, None);
    }

    #[test]
    fn user_codes_device_codes_and_timers_are_checked() {
        let s = server("https://engram.example");
        for code in ["BCDFGHJK", "BCDF-GHJK"] {
            assert!(valid_user_code(code));
        }
        for code in [
            "bcdf-ghjk",
            "ABCD-EFGH",
            "BCD-FGHJK",
            "BCDF_GHJK",
            "",
            "BCDF-GHJKL",
        ] {
            assert!(!valid_user_code(code), "{code}");
            let mut a = answer("https://engram.example/device");
            a.user_code = code.into();
            assert_eq!(
                validate_authorization(&s, a).unwrap_err(),
                "the server returned a malformed user code"
            );
        }
        let mut a = answer("https://engram.example/device");
        a.device_code = "has space".into();
        assert!(validate_authorization(&s, a).is_err());
        let mut a = answer("https://engram.example/device");
        a.interval = 0;
        a.expires_in = 99_999;
        let ok = validate_authorization(&s, a).unwrap();
        assert_eq!(ok.interval, Duration::from_secs(1));
        assert_eq!(ok.expires_in, Duration::from_secs(1_800));
        let mut a = answer("https://engram.example/device");
        a.interval = 3_600;
        a.expires_in = 1;
        let ok = validate_authorization(&s, a).unwrap();
        assert_eq!((ok.interval.as_secs(), ok.expires_in.as_secs()), (60, 60));
        assert!(
            !format!("{ok:?}").contains(&"a".repeat(64)),
            "the device code is not printed"
        );
    }

    #[test]
    fn server_strings_are_sanitised_before_use() {
        assert_eq!(sanitize("octo\u{1b}[2Jcat"), "octo?[2Jcat");
        assert_eq!(sanitize(&"x".repeat(500)).len(), 128);
        assert_eq!(sanitize("é"), "?");
        let poll = classify_poll(
            200,
            &format!(
                r#"{{"access_token":"engd_{}","device_id":"7\u001b[31m","identity":"github:octo\u001b[2Jcat"}}"#,
                "0".repeat(64)
            ),
        )
        .unwrap();
        let Poll::Approved {
            token,
            device_id,
            identity,
        } = poll
        else {
            panic!("approved expected");
        };
        assert_eq!(identity, "github:octo?[2Jcat");
        assert_eq!(device_id, "7?[31m");
        assert_eq!(format!("{token:?}"), "engd_…(redacted)");
    }

    #[test]
    fn poll_answers_map_to_the_rfc_8628_states() {
        let e = |s: &str| format!(r#"{{"error":"{s}"}}"#);
        assert_eq!(
            classify_poll(400, &e("authorization_pending")),
            Ok(Poll::Pending)
        );
        assert_eq!(classify_poll(400, &e("slow_down")), Ok(Poll::SlowDown));
        assert_eq!(classify_poll(400, &e("access_denied")), Ok(Poll::Denied));
        assert_eq!(classify_poll(400, &e("expired_token")), Ok(Poll::Expired));
        assert_eq!(classify_poll(400, &e("invalid_grant")), Ok(Poll::Expired));
        assert!(classify_poll(500, "").is_err());
        assert!(
            classify_poll(
                200,
                r#"{"access_token":"ghp_x","device_id":"1","identity":"i"}"#
            )
            .is_err()
        );
    }
}
