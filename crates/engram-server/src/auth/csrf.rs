//! CSRF and request origin (design §8.6, R-SEC-3, threat model T20).
//!
//! Every state-changing browser route is a POST that needs both:
//!
//! - `X-Engram-CSRF` equal to `hex(SHA-256("engram-csrf-v1\0" ‖ session_id))`, compared in
//!   constant time. The token is derived, never stored; the SPA reads it from
//!   `/api/v1/ui/me`. A cross-site page can make the browser send the cookie but cannot read
//!   the token.
//! - `Origin` equal to the `public_url` origin. A missing `Origin` is refused: browsers send
//!   it on every same-origin `fetch` POST.

use axum::http::HeaderMap;

use super::{ct_eq, hex, sha256};

pub const HEADER: &str = "x-engram-csrf";

#[must_use]
pub fn token(session_raw: &str) -> String {
    let mut input = Vec::with_capacity(15 + session_raw.len());
    input.extend_from_slice(b"engram-csrf-v1\0");
    input.extend_from_slice(session_raw.as_bytes());
    hex(&sha256(&input))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsrfError {
    MissingToken,
    BadToken,
    MissingOrigin,
    ForeignOrigin,
}

impl CsrfError {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingToken => "csrf_missing",
            Self::BadToken => "csrf_mismatch",
            Self::MissingOrigin => "origin_missing",
            Self::ForeignOrigin => "origin_mismatch",
        }
    }
}

pub fn check(headers: &HeaderMap, session_raw: &str, public_origin: &str) -> Result<(), CsrfError> {
    let origin = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .ok_or(CsrfError::MissingOrigin)?;
    if !origin.eq_ignore_ascii_case(public_origin) {
        return Err(CsrfError::ForeignOrigin);
    }
    let sent = headers
        .get(HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or(CsrfError::MissingToken)?;
    if ct_eq(sent.as_bytes(), token(session_raw).as_bytes()) {
        Ok(())
    } else {
        Err(CsrfError::BadToken)
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    const ORIGIN: &str = "http://localhost:8480";

    fn headers(origin: Option<&str>, csrf: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(o) = origin {
            h.insert(
                axum::http::header::ORIGIN,
                HeaderValue::from_str(o).unwrap(),
            );
        }
        if let Some(c) = csrf {
            h.insert(HEADER, HeaderValue::from_str(c).unwrap());
        }
        h
    }

    #[test]
    fn the_token_is_derived_from_the_session_and_fixed_length() {
        let s = "a".repeat(64);
        assert_eq!(token(&s), token(&s));
        assert_ne!(token(&s), token(&"b".repeat(64)));
        assert_eq!(token(&s).len(), 64);
        assert!(!token(&s).contains(&s));
    }

    #[test]
    fn token_and_origin_are_both_required() {
        let s = "a".repeat(64);
        let t = token(&s);
        assert_eq!(check(&headers(Some(ORIGIN), Some(&t)), &s, ORIGIN), Ok(()));
        assert_eq!(
            check(&headers(None, Some(&t)), &s, ORIGIN),
            Err(CsrfError::MissingOrigin)
        );
        assert_eq!(
            check(&headers(Some("https://evil.example"), Some(&t)), &s, ORIGIN),
            Err(CsrfError::ForeignOrigin)
        );
        assert_eq!(
            check(&headers(Some(ORIGIN), None), &s, ORIGIN),
            Err(CsrfError::MissingToken)
        );
        assert_eq!(
            check(
                &headers(Some(ORIGIN), Some(&token(&"b".repeat(64)))),
                &s,
                ORIGIN
            ),
            Err(CsrfError::BadToken)
        );
    }
}
