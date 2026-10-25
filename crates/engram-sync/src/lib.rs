//! The laptop's sync transport. Linked only by `engramd`; the CLI reaches it over RPC.
//!
//! - [`url`]: the server-URL policy (`https` anywhere, `http` only to loopback) and the
//!   origin check used on verification URLs.
//! - [`Client`]: one `ureq` agent with rustls/ring. Connect timeout 5 s, global 20 s, no
//!   redirects (a redirect must never carry the bearer token elsewhere), no proxy, webpki
//!   roots, or **only** the certificates of a configured CA bundle. There is no switch to
//!   turn certificate verification off.
//! - [`push`]: `POST /api/v1/sync/push` and the classification of every answer into an
//!   [`push::Outcome`] the sync thread acts on, plus the status probe and revoke-self.
//! - [`device`]: the device-login calls, with everything the server returns validated and
//!   sanitised before it is used, stored, printed or opened (the server is untrusted here).
//! - [`backoff`]: retry delays.
//!
//! Every public function calls the thread guard `engramd` registers with
//! [`set_thread_guard`] first, so none of this can run on a burst-settling thread.

#![forbid(unsafe_code)]

pub mod backoff;
pub mod device;
mod guard;
pub mod push;
pub mod url;

use std::fmt;
use std::path::Path;
use std::time::Duration;

pub use guard::set_thread_guard;
pub use url::{ServerUrl, UrlError, parse_server_url};

/// Connect timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Whole-request timeout. A push in flight at shutdown finishes or times out within this.
pub const GLOBAL_TIMEOUT: Duration = Duration::from_secs(20);
/// Largest response body read. Acks for 200 events are a few KiB.
pub const MAX_RESPONSE_BYTES: u64 = 256 * 1024;

/// A device token. Never printed: `Debug` and `Display` show `engd_…(redacted)`.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// `engd_` followed by 64 lowercase hex characters (design §8.1).
    pub fn parse(s: &str) -> Result<Self, String> {
        crate::guard::check();
        let s = s.trim();
        let ok = s.len() == 69
            && s.starts_with("engd_")
            && s[5..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if ok {
            Ok(Self(s.to_owned()))
        } else {
            Err("the device token is malformed".to_owned())
        }
    }

    /// The raw token, for the `Authorization` header and the token file only.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("engd_…(redacted)")
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("engd_…(redacted)")
    }
}

/// A transport-level failure: the request never produced an HTTP status. Text is short,
/// safe to log and show, and never contains a token or a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError(pub String);

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TransportError {}

fn transport(e: &ureq::Error) -> TransportError {
    let text = match e {
        ureq::Error::Timeout(_) => "the server did not answer in time".to_owned(),
        ureq::Error::HostNotFound => "the server's host name could not be resolved".to_owned(),
        ureq::Error::ConnectionFailed => "could not connect to the server".to_owned(),
        ureq::Error::Io(io) => match io.kind() {
            std::io::ErrorKind::ConnectionRefused => "the server refused the connection".to_owned(),
            std::io::ErrorKind::TimedOut => "the server did not answer in time".to_owned(),
            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof => {
                "the connection to the server was dropped".to_owned()
            }
            _ => format!("network error: {}", device::sanitize(&io.to_string())),
        },
        ureq::Error::Rustls(_) => {
            "TLS failed: the server's certificate is not trusted, or the handshake failed"
                .to_owned()
        }
        other => format!("network error: {}", device::sanitize(&other.to_string())),
    };
    TransportError(text)
}

/// A response: status, the `Retry-After` header in seconds if present and numeric, and
/// the body (bounded by [`MAX_RESPONSE_BYTES`]; unread past that).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub retry_after: Option<u64>,
    pub body: String,
}

/// An HTTPS client bound to one server.
pub struct Client {
    agent: ureq::Agent,
    server: ServerUrl,
    user_agent: String,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// `ca_bundle`: a PEM file whose certificates become the **only** trusted roots.
    pub fn new(
        server: &ServerUrl,
        ca_bundle: Option<&Path>,
        client_version: &str,
    ) -> Result<Self, TransportError> {
        crate::guard::check();
        let roots = match ca_bundle {
            None => ureq::tls::RootCerts::WebPki,
            Some(path) => {
                use rustls_pki_types::CertificateDer;
                use rustls_pki_types::pem::PemObject;
                let certs: Vec<ureq::tls::Certificate<'static>> =
                    CertificateDer::pem_file_iter(path)
                        .map_err(|e| {
                            TransportError(format!(
                                "cannot read the CA bundle {}: {}",
                                path.display(),
                                device::sanitize(&e.to_string())
                            ))
                        })?
                        .map(|c| {
                            c.map(|der| ureq::tls::Certificate::from_der(der.as_ref()).to_owned())
                        })
                        .collect::<Result<_, _>>()
                        .map_err(|e| {
                            TransportError(format!(
                                "the CA bundle {} is not valid PEM: {}",
                                path.display(),
                                device::sanitize(&e.to_string())
                            ))
                        })?;
                if certs.is_empty() {
                    return Err(TransportError(format!(
                        "the CA bundle {} holds no certificate",
                        path.display()
                    )));
                }
                ureq::tls::RootCerts::new_with_certs(&certs)
            }
        };
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .root_certs(roots)
            .build();
        let user_agent = format!("engramd/{client_version}");
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(GLOBAL_TIMEOUT))
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(false)
            .user_agent(user_agent.as_str())
            .tls_config(tls)
            .build()
            .into();
        Ok(Self {
            agent,
            server: server.clone(),
            user_agent,
        })
    }

    #[must_use]
    pub const fn server(&self) -> &ServerUrl {
        &self.server
    }

    #[must_use]
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    fn reply(resp: ureq::http::Response<ureq::Body>) -> Reply {
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        let mut body = resp.into_body();
        let body = body
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_string()
            .unwrap_or_default();
        Reply {
            status,
            retry_after,
            body,
        }
    }

    /// `POST {server}{path}` with a JSON body. `token` adds `Authorization: Bearer`.
    pub fn post_json(
        &self,
        path: &str,
        token: Option<&Token>,
        body: &[u8],
        timeout: Option<Duration>,
    ) -> Result<Reply, TransportError> {
        crate::guard::check();
        let mut req = self
            .agent
            .post(self.server.join(path))
            .header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {}", t.expose()));
        }
        let req = match timeout {
            Some(t) => req.config().timeout_global(Some(t)).build(),
            None => req.config().build(),
        };
        req.send(body).map(Self::reply).map_err(|e| transport(&e))
    }

    /// `GET {server}{path}` with the bearer token.
    pub fn get(&self, path: &str, token: &Token) -> Result<Reply, TransportError> {
        crate::guard::check();
        self.agent
            .get(self.server.join(path))
            .header("authorization", format!("Bearer {}", token.expose()))
            .call()
            .map(Self::reply)
            .map_err(|e| transport(&e))
    }
}

#[cfg(test)]
mod tests;
