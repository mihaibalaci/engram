//! Test doubles, compiled only with the `testing` feature (design §13.0, §13.3).
//!
//! - [`mock_idp`]: an OpenID provider (discovery, JWKS, authorize, token) that signs ES256
//!   ID tokens with a ring key, with a switch for each failure the login must refuse.
//! - [`mock_github`]: GitHub's OAuth endpoints and the three user-API calls the login makes.
//!
//! Both run in-process on `127.0.0.1:<random>`. Never in a deployed build: a binary with
//! this feature says so in `--version`, logs an error at start and audits it.

pub mod mock_github;
pub mod mock_idp;

use std::net::SocketAddr;

use axum::Router;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Serve `app` on `addr` (port 0 for any) in a background task.
///
/// # Panics
/// If the address cannot be bound.
pub async fn spawn(app: Router, addr: SocketAddr) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind(addr).await.expect("bind a mock server");
    let local = listener.local_addr().expect("mock server address");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (local, handle)
}

/// Standard base64 decoding (padding optional), for `Authorization: Basic`.
#[must_use]
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    };
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        let take = match chunk.len() {
            4 => 3,
            3 => 2,
            2 => 1,
            _ => return None,
        };
        for i in 0..take {
            out.push(((n >> (16 - 8 * i)) & 0xff) as u8);
        }
    }
    Some(out)
}

/// `application/x-www-form-urlencoded` value decoding.
#[must_use]
pub fn form_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let hex = |c: u8| {
        char::from(c)
            .to_digit(16)
            .and_then(|d| u8::try_from(d).ok())
    };
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                    out.push(h * 16 + l);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoders() {
        assert_eq!(b64_decode("Zm9vOmJhcg==").unwrap(), b"foo:bar");
        assert_eq!(b64_decode("Zm9v").unwrap(), b"foo");
        assert_eq!(
            b64_decode(&crate::auth::b64url(b"\xfb\xff")).unwrap(),
            b"\xfb\xff"
        );
        assert_eq!(form_decode("a%3Ab+c"), "a:b c");
    }
}
