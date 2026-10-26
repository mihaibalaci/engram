//! URL policy, by a small hand-written parser (no `url` crate on the laptop).
//!
//! The grammar is deliberately narrow: `scheme://host[:port][/path][?query][#fragment]`
//! with scheme `http` or `https`, a host that is a DNS name, an IPv4 address or a bracketed
//! IPv6 address, and no userinfo. Anything else is refused rather than guessed at, because
//! the two callers are a server URL the daemon will send a bearer token to, and a
//! verification URL the daemon will ask the OS to open.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }

    #[must_use]
    pub const fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

/// A parsed absolute URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub scheme: Scheme,
    /// Lower-cased; IPv6 without brackets.
    pub host: String,
    pub port: Option<u16>,
    /// Starts with `/`, or is empty.
    pub path: String,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

impl Parsed {
    #[must_use]
    pub fn effective_port(&self) -> u16 {
        self.port.unwrap_or_else(|| self.scheme.default_port())
    }

    /// Whether the host is one of the loopback names (`localhost`, `127.0.0.1`, `::1`),
    /// which count as one host when origins are compared.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        is_loopback_host(&self.host)
    }

    /// Same scheme, host and port; the loopback names are equivalent.
    #[must_use]
    pub fn same_origin(&self, other: &Self) -> bool {
        let hosts = self.host == other.host || (self.is_loopback() && other.is_loopback());
        self.scheme == other.scheme && hosts && self.effective_port() == other.effective_port()
    }

    /// `scheme://host:port`, for messages. Never includes path or query.
    #[must_use]
    pub fn origin_text(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!(
            "{}://{}:{}",
            self.scheme.as_str(),
            host,
            self.effective_port()
        )
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Why a URL was refused. The text is shown to the user as is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlError(pub String);

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UrlError {}

fn err(msg: impl Into<String>) -> UrlError {
    UrlError(msg.into())
}

/// Parse an absolute `http`/`https` URL. No policy beyond the grammar.
pub fn parse(input: &str) -> Result<Parsed, UrlError> {
    if input.bytes().any(|b| !(0x21..=0x7e).contains(&b)) {
        return Err(err(
            "the URL contains a space, a control character or a non-ASCII character",
        ));
    }
    let (scheme, rest) = input
        .split_once("://")
        .ok_or_else(|| err("the URL needs a scheme, such as https://"))?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "https" => Scheme::Https,
        "http" => Scheme::Http,
        other => {
            return Err(err(format!(
                "the scheme must be https or http, not {other}"
            )));
        }
    };
    let (rest, fragment) = match rest.split_once('#') {
        Some((r, f)) => (r, Some(f.to_owned())),
        None => (rest, None),
    };
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q.to_owned())),
        None => (rest, None),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.contains('@') {
        return Err(err("the URL must not contain a user name or password"));
    }
    if authority.is_empty() {
        return Err(err("the URL has no host"));
    }
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        let (h, tail) = after
            .split_once(']')
            .ok_or_else(|| err("an IPv6 host needs a closing ]"))?;
        if h.is_empty()
            || !h
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return Err(err("the IPv6 host is malformed"));
        }
        let port = match tail {
            "" => None,
            t => Some(
                t.strip_prefix(':')
                    .ok_or_else(|| err("unexpected text after the IPv6 host"))?,
            ),
        };
        (h.to_ascii_lowercase(), port)
    } else {
        let (h, p) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if h.is_empty()
            || !h
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        {
            return Err(err("the host is malformed"));
        }
        (h.to_ascii_lowercase(), p)
    };
    let port = match port {
        None => None,
        Some(p) => {
            let n: u16 = p
                .parse()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| err("the port must be a number from 1 to 65535"))?;
            Some(n)
        }
    };
    Ok(Parsed {
        scheme,
        host,
        port,
        path: path.to_owned(),
        query,
        fragment,
    })
}

/// A server URL the daemon may send its device token to.
#[derive(Clone, PartialEq, Eq)]
pub struct ServerUrl {
    parsed: Parsed,
    normalized: String,
}

impl fmt::Debug for ServerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.normalized)
    }
}

impl fmt::Display for ServerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.normalized)
    }
}

impl ServerUrl {
    /// The normalized form: lower-case scheme and host, no trailing slash.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.normalized
    }

    #[must_use]
    pub const fn parsed(&self) -> &Parsed {
        &self.parsed
    }

    /// Whether two server URLs name the same server: scheme, host (already lower-cased),
    /// port (an explicit default port counts as none) and base path (already without a
    /// trailing slash). The loopback names are not merged here: a device is signed in to the
    /// URL it was given.
    #[must_use]
    pub fn same_server(&self, other: &Self) -> bool {
        let (a, b) = (&self.parsed, &other.parsed);
        a.scheme == b.scheme
            && a.host == b.host
            && a.effective_port() == b.effective_port()
            && a.path == b.path
    }

    /// `{server}{path}` for an API path that starts with `/`.
    #[must_use]
    pub fn join(&self, path: &str) -> String {
        format!("{}{path}", self.normalized)
    }
}

/// The server URL policy (design §5.6): `https` with any host, or `http` only to a loopback
/// host (`127.0.0.1`, `::1`, `localhost`); no userinfo, query or fragment; an optional base
/// path; stored without a trailing slash. Applied at login and at every daemon start.
pub fn parse_server_url(input: &str) -> Result<ServerUrl, UrlError> {
    crate::guard::check();
    let p = parse(input.trim())?;
    if p.query.is_some() || p.fragment.is_some() {
        return Err(err(
            "the server URL must not have a query (?) or fragment (#)",
        ));
    }
    if p.scheme == Scheme::Http && !p.is_loopback() {
        return Err(err(format!(
            "http:// is allowed only to this machine (127.0.0.1, ::1 or localhost); use https:// for {}",
            p.host
        )));
    }
    let path = p.path.trim_end_matches('/').to_owned();
    if path.split('/').any(|s| s == "..") {
        return Err(err("the server URL path must not contain .."));
    }
    let host = if p.host.contains(':') {
        format!("[{}]", p.host)
    } else {
        p.host.clone()
    };
    let port = p.port.map(|n| format!(":{n}")).unwrap_or_default();
    let normalized = format!("{}://{host}{port}{path}", p.scheme.as_str());
    let parsed = Parsed { path, ..p };
    Ok(ServerUrl { parsed, normalized })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_anywhere_and_http_only_to_loopback() {
        for ok in [
            "https://engram.example",
            "https://engram.example:8443/base/",
            "http://127.0.0.1:8480",
            "http://localhost:8480",
            "http://[::1]:8480",
            "HTTPS://Engram.Example",
        ] {
            parse_server_url(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        let e = parse_server_url("http://engram.example").unwrap_err();
        assert!(e.0.contains("http:// is allowed only"), "{e}");
        let e = parse_server_url("http://10.0.0.5:8480").unwrap_err();
        assert!(e.0.contains("http:// is allowed only"), "{e}");
    }

    #[test]
    fn the_stored_form_is_normalized() {
        assert_eq!(
            parse_server_url("HTTPS://Engram.Example:8443/base/")
                .unwrap()
                .as_str(),
            "https://engram.example:8443/base"
        );
        assert_eq!(
            parse_server_url("http://[::1]:8480/").unwrap().as_str(),
            "http://[::1]:8480"
        );
        assert_eq!(
            parse_server_url("https://e.example/x")
                .unwrap()
                .join("/api/v1/sync/push"),
            "https://e.example/x/api/v1/sync/push"
        );
    }

    #[test]
    fn the_same_server_ignores_case_a_trailing_slash_and_a_default_port() {
        let a = parse_server_url("https://engram.example/base").unwrap();
        for same in [
            "HTTPS://Engram.Example/base/",
            "https://engram.example:443/base",
        ] {
            assert!(a.same_server(&parse_server_url(same).unwrap()), "{same}");
        }
        for other in [
            "https://engram.example",
            "https://engram.example/other",
            "https://engram.example:8443/base",
            "https://other.example/base",
            "http://127.0.0.1/base",
        ] {
            assert!(!a.same_server(&parse_server_url(other).unwrap()), "{other}");
        }
    }

    #[test]
    fn userinfo_query_fragment_and_odd_input_are_refused() {
        for bad in [
            "https://user:pass@engram.example",
            "https://user@engram.example",
            "https://engram.example/?x=1",
            "https://engram.example/#top",
            "ftp://engram.example",
            "file:///etc/passwd",
            "engram.example",
            "https://",
            "https://engram example",
            "https://engram.example:0",
            "https://engram.example:99999",
            "https://engram.example/a/../b",
            "https://bad_host.example",
            "https://\u{1b}[2J.example",
        ] {
            assert!(parse_server_url(bad).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn loopback_names_are_one_origin() {
        let a = parse("http://localhost:8480/device").unwrap();
        let b = parse("http://127.0.0.1:8480").unwrap();
        let c = parse("http://[::1]:8480").unwrap();
        assert!(a.same_origin(&b) && b.same_origin(&c));
        assert!(!a.same_origin(&parse("http://localhost:8481").unwrap()));
        assert!(!a.same_origin(&parse("https://localhost:8480").unwrap()));
        let d = parse("https://engram.example/device").unwrap();
        assert!(d.same_origin(&parse("https://engram.example:443").unwrap()));
        assert!(!d.same_origin(&parse("https://evil.example").unwrap()));
    }
}
