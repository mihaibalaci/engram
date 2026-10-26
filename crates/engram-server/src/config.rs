//! `server.toml` (design §7.4, R-SRV-2).
//!
//! Loading is the first thing `serve`, `migrate` and `check-config` do, and every failure is
//! fatal with a message that names the key. The rules, in the order they are applied:
//!
//! 1. The file is opened and its *open handle's* metadata checked (no window between check
//!    and read): no group or other permission bits, owned by the effective uid. A config that
//!    holds client secrets must not be readable by anyone but the service user, and one
//!    owned by someone else could have been written by them.
//! 2. Unknown keys are refused at every level (`deny_unknown_fields`): a misspelt
//!    `allowed_org` must not silently mean "no org restriction".
//! 3. Values: `public_url` is http(s) with a host and no path, query or credentials;
//!    discovery and GitHub base URLs are `https`, or `http` only on a loopback host (tests);
//!    OIDC ids are `[a-z0-9-]{1,32}` and unique; bootstrap specs are in a known form; a
//!    non-loopback `listen` needs `[tls]`; `database.host` is a Unix socket directory or a
//!    loopback address (the pool does not encrypt). A parse error shows its line and column,
//!    never the source line, which could hold a secret.
//! 4. Secrets come inline or from an environment variable (inline wins when both are set)
//!    and are wrapped in [`Secret`], so `{:?}` of a `Config` prints `(redacted)` for each.
//!
//! The TLS key file passes the same mode and owner check as the config.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use reqwest::Url;
use serde::Deserialize;

use crate::auth::Role;
use crate::secret::Secret;

pub const DEFAULT_PATH: &str = "/etc/engram/server.toml";
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8480";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

fn err<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

// ---------------------------------------------------------------------------
// The validated configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub public_url: PublicUrl,
    pub database: Database,
    pub tls: Option<Tls>,
    pub github: Option<Github>,
    pub oidc: Vec<Oidc>,
    pub provisioning: Provisioning,
    pub limits: Limits,
}

impl Config {
    /// Provider ids for logs and the `server_start` audit row (no secrets).
    #[must_use]
    pub fn provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        if self.github.is_some() {
            ids.push("github".to_owned());
        }
        ids.extend(self.oidc.iter().map(|o| format!("oidc:{}", o.id)));
        ids
    }

    #[must_use]
    pub fn oidc(&self, id: &str) -> Option<&Oidc> {
        self.oidc.iter().find(|o| o.id == id)
    }
}

/// `public_url`, parsed once. Browsers use it; the Host and Origin checks, cookie flavour and
/// every redirect URI derive from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicUrl {
    url: Url,
    origin: String,
    authority: String,
}

impl PublicUrl {
    fn parse(raw: &str) -> Result<Self, ConfigError> {
        let bad = |why: &str| err(format!("public_url {raw:?}: {why}"));
        let Ok(url) = Url::parse(raw) else {
            return bad("not a URL");
        };
        if !matches!(url.scheme(), "http" | "https") {
            return bad("must be http or https");
        }
        let Some(host) = url.host_str() else {
            return bad("has no host");
        };
        if !url.username().is_empty() || url.password().is_some() {
            return bad("must not contain credentials");
        }
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return bad("must have no path beyond /, no query and no fragment");
        }
        let authority = match url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_owned(),
        };
        let origin = format!("{}://{authority}", url.scheme());
        Ok(Self {
            url,
            origin,
            authority: authority.to_ascii_lowercase(),
        })
    }

    #[must_use]
    pub fn is_https(&self) -> bool {
        self.url.scheme() == "https"
    }

    /// `scheme://host[:port]`, what a browser sends as `Origin`.
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// `host[:port]`, lower case, what a browser sends as `Host`.
    #[must_use]
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// `origin` + `path` (path starts with `/`).
    #[must_use]
    pub fn join(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

#[derive(Debug, Clone)]
pub struct Database {
    /// A directory (Unix socket, peer auth) or a host name.
    pub host: String,
    pub port: u16,
    pub user: String,
    pub dbname: String,
    pub password: Option<Secret<String>>,
    pub pool_size: usize,
}

#[derive(Debug, Clone)]
pub struct Tls {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Github {
    pub client_id: String,
    pub client_secret: Secret<String>,
    pub allowed_orgs: Vec<String>,
    pub oauth_base: Url,
    pub api_base: Url,
}

impl Github {
    /// The `issuer` column for GitHub identities: the OAuth base, without a trailing slash.
    #[must_use]
    pub fn issuer(&self) -> String {
        self.oauth_base.as_str().trim_end_matches('/').to_owned()
    }
}

#[derive(Debug, Clone)]
pub struct Oidc {
    pub id: String,
    pub display_name: String,
    pub discovery_url: Url,
    /// `discovery_url` without `/.well-known/openid-configuration`.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Secret<String>,
    pub scopes: Vec<String>,
}

/// One `bootstrap_admins` entry (design §8.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapSpec {
    GithubId(String),
    GithubLogin(String),
    OidcSub { id: String, sub: String },
    OidcEmail { id: String, email: String },
}

impl BootstrapSpec {
    fn parse(raw: &str) -> Result<Self, ConfigError> {
        let bad = || {
            err(format!(
                "provisioning.bootstrap_admins: {raw:?} is not github-id:<n>, github-login:<l>, oidc:<id>:sub:<s> or oidc:<id>:email:<e>"
            ))
        };
        if let Some(n) = raw.strip_prefix("github-id:") {
            if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                return bad();
            }
            return Ok(Self::GithubId(n.to_owned()));
        }
        if let Some(l) = raw.strip_prefix("github-login:") {
            if l.is_empty() {
                return bad();
            }
            return Ok(Self::GithubLogin(l.to_owned()));
        }
        if let Some(rest) = raw.strip_prefix("oidc:") {
            let Some((id, rest)) = rest.split_once(':') else {
                return bad();
            };
            if !valid_oidc_id(id) {
                return bad();
            }
            if let Some(sub) = rest.strip_prefix("sub:") {
                if sub.is_empty() {
                    return bad();
                }
                return Ok(Self::OidcSub {
                    id: id.to_owned(),
                    sub: sub.to_owned(),
                });
            }
            if let Some(email) = rest.strip_prefix("email:") {
                if !email.contains('@') {
                    return bad();
                }
                return Ok(Self::OidcEmail {
                    id: id.to_owned(),
                    email: email.to_owned(),
                });
            }
        }
        bad()
    }

    /// The spec as written, the key of `bootstrap_used`.
    #[must_use]
    pub fn as_spec(&self) -> String {
        match self {
            Self::GithubId(n) => format!("github-id:{n}"),
            Self::GithubLogin(l) => format!("github-login:{l}"),
            Self::OidcSub { id, sub } => format!("oidc:{id}:sub:{sub}"),
            Self::OidcEmail { id, email } => format!("oidc:{id}:email:{email}"),
        }
    }

    /// The form without the value, for the start-up warning (values are never logged).
    #[must_use]
    pub fn form(&self) -> String {
        match self {
            Self::GithubId(_) => "github-id:…".to_owned(),
            Self::GithubLogin(_) => "github-login:…".to_owned(),
            Self::OidcSub { id, .. } => format!("oidc:{id}:sub:…"),
            Self::OidcEmail { id, .. } => format!("oidc:{id}:email:…"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Provisioning {
    pub bootstrap_admins: Vec<BootstrapSpec>,
    /// Lower case.
    pub auto_approve_email_domains: Vec<String>,
    pub auto_approve_github_orgs: Vec<String>,
    pub auto_approve_role: Role,
}

/// `[limits]`; defaults are design §7.9 and OQ-10.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    pub session_idle_secs: i64,
    pub session_absolute_secs: i64,
    pub device_token_idle_days: i64,
    pub device_code_ttl_secs: i64,
    pub login_per_minute: u32,
    pub device_authorize_per_minute: u32,
    pub push_per_minute: u32,
    pub device_lookup_per_minute_session: u32,
    pub device_lookup_per_minute_ip: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            session_idle_secs: 2 * 3_600,
            session_absolute_secs: 12 * 3_600,
            device_token_idle_days: 90,
            device_code_ttl_secs: 600,
            login_per_minute: 20,
            device_authorize_per_minute: 10,
            push_per_minute: 60,
            device_lookup_per_minute_session: 10,
            device_lookup_per_minute_ip: 30,
        }
    }
}

// ---------------------------------------------------------------------------
// The file as written
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    listen: Option<String>,
    public_url: String,
    #[serde(default)]
    database: RawDatabase,
    tls: Option<RawTls>,
    github: Option<RawGithub>,
    #[serde(default)]
    oidc: Vec<RawOidc>,
    #[serde(default)]
    provisioning: RawProvisioning,
    #[serde(default)]
    limits: Limits,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawDatabase {
    host: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    dbname: Option<String>,
    password: Option<Secret<String>>,
    pool_size: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTls {
    cert: PathBuf,
    key: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGithub {
    client_id: String,
    client_secret: Option<Secret<String>>,
    #[serde(default)]
    allowed_orgs: Vec<String>,
    oauth_base: Option<String>,
    api_base: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOidc {
    id: String,
    display_name: Option<String>,
    discovery_url: String,
    client_id: String,
    client_secret: Option<Secret<String>>,
    scopes: Option<Vec<String>>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawProvisioning {
    #[serde(default)]
    bootstrap_admins: Vec<String>,
    #[serde(default)]
    auto_approve_email_domains: Vec<String>,
    #[serde(default)]
    auto_approve_github_orgs: Vec<String>,
    auto_approve_role: Option<String>,
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// Load and check `path` with secrets from the process environment.
pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text = read_private(path)?;
    let cfg = parse(&text, &|k| std::env::var(k).ok())?;
    if let Some(tls) = &cfg.tls {
        read_private_bytes(&tls.key)?;
    }
    Ok(cfg)
}

/// Parse and validate `text`. `env` supplies secrets not written inline. No file checks.
pub fn parse(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config, ConfigError> {
    let raw: RawConfig = toml::from_str(text).map_err(|e| toml_error(text, &e))?;
    let public_url = PublicUrl::parse(&raw.public_url)?;
    let listen_text = raw.listen.as_deref().unwrap_or(DEFAULT_LISTEN);
    let listen: SocketAddr = listen_text.parse().map_err(|_| {
        ConfigError(format!(
            "listen {listen_text:?}: not an address like 127.0.0.1:8480"
        ))
    })?;
    if !listen.ip().is_loopback() && raw.tls.is_none() {
        return err(format!("refusing to listen on {listen} without TLS"));
    }

    let secret = |inline: Option<Secret<String>>,
                  var: &str,
                  key: &str|
     -> Result<Secret<String>, ConfigError> {
        match inline {
            Some(s) if !s.expose().is_empty() => Ok(s),
            _ => match env(var) {
                Some(v) if !v.is_empty() => Ok(Secret::new(v)),
                _ => err(format!(
                    "{key} is missing: set it in server.toml or in {var}"
                )),
            },
        }
    };

    let d = raw.database;
    let password = match d.password {
        Some(p) if !p.expose().is_empty() => Some(p),
        _ => env("ENGRAM_SERVER_DB_PASSWORD")
            .filter(|v| !v.is_empty())
            .map(Secret::new),
    };
    let database = Database {
        host: d.host.unwrap_or_else(|| "/var/run/postgresql".to_owned()),
        port: d.port.unwrap_or(5432),
        user: d.user.unwrap_or_else(|| "engram".to_owned()),
        dbname: d.dbname.unwrap_or_else(|| "engram".to_owned()),
        password,
        pool_size: d.pool_size.unwrap_or(16),
    };
    if database.pool_size == 0 || database.pool_size > 256 {
        return err("database.pool_size must be 1..=256");
    }
    // The pool speaks to Postgres without TLS, so only a local server is accepted: a Unix
    // socket directory or a loopback address (R-SEC-2: Postgres bound to localhost).
    if !database.host.starts_with('/') && !is_loopback_host(&database.host) {
        return err(format!(
            "database.host {:?}: must be a Unix socket directory or a loopback address (the connection is not encrypted)",
            database.host
        ));
    }

    let github = match raw.github {
        None => None,
        Some(g) => {
            if g.client_id.is_empty() {
                return err("github.client_id is empty");
            }
            let oauth_base = outbound_url(
                g.oauth_base.as_deref().unwrap_or("https://github.com"),
                "github.oauth_base",
            )?;
            let api_base = outbound_url(
                g.api_base.as_deref().unwrap_or("https://api.github.com"),
                "github.api_base",
            )?;
            for o in &g.allowed_orgs {
                if !valid_github_name(o) {
                    return err(format!(
                        "github.allowed_orgs: {o:?} is not a GitHub organization name"
                    ));
                }
            }
            Some(Github {
                client_id: g.client_id,
                client_secret: secret(
                    g.client_secret,
                    "ENGRAM_SERVER_GITHUB_CLIENT_SECRET",
                    "github.client_secret",
                )?,
                allowed_orgs: g.allowed_orgs,
                oauth_base,
                api_base,
            })
        }
    };

    let mut oidc: Vec<Oidc> = Vec::with_capacity(raw.oidc.len());
    for o in raw.oidc {
        if !valid_oidc_id(&o.id) {
            return err(format!(
                "oidc.id {:?}: must be 1-32 characters of a-z, 0-9 and -",
                o.id
            ));
        }
        if oidc.iter().any(|x| x.id == o.id) {
            return err(format!("oidc.id {:?} is used twice", o.id));
        }
        let key = format!("oidc[{}].discovery_url", o.id);
        let discovery_url = outbound_url(&o.discovery_url, &key)?;
        let Some(issuer) = discovery_url
            .as_str()
            .strip_suffix("/.well-known/openid-configuration")
        else {
            return err(format!(
                "{key} must end in /.well-known/openid-configuration"
            ));
        };
        if discovery_url.query().is_some() || discovery_url.fragment().is_some() {
            return err(format!("{key} must have no query or fragment"));
        }
        if o.client_id.is_empty() {
            return err(format!("oidc[{}].client_id is empty", o.id));
        }
        let var = format!(
            "ENGRAM_SERVER_OIDC_{}_CLIENT_SECRET",
            o.id.to_ascii_uppercase().replace('-', "_")
        );
        let scopes = o
            .scopes
            .unwrap_or_else(|| vec!["openid".into(), "email".into(), "profile".into()]);
        if !scopes.iter().any(|s| s == "openid") {
            return err(format!("oidc[{}].scopes must include openid", o.id));
        }
        oidc.push(Oidc {
            display_name: o.display_name.unwrap_or_else(|| o.id.clone()),
            issuer: issuer.to_owned(),
            client_secret: secret(
                o.client_secret,
                &var,
                &format!("oidc[{}].client_secret", o.id),
            )?,
            id: o.id,
            discovery_url,
            client_id: o.client_id,
            scopes,
        });
    }

    let p = raw.provisioning;
    let bootstrap_admins = p
        .bootstrap_admins
        .iter()
        .map(|s| BootstrapSpec::parse(s))
        .collect::<Result<Vec<_>, _>>()?;
    for spec in &bootstrap_admins {
        if let BootstrapSpec::OidcSub { id, .. } | BootstrapSpec::OidcEmail { id, .. } = spec
            && !oidc.iter().any(|o| &o.id == id)
        {
            return err(format!(
                "provisioning.bootstrap_admins: no [[oidc]] provider has id {id:?}"
            ));
        }
    }
    let auto_approve_role = match p.auto_approve_role.as_deref().unwrap_or("member") {
        "member" => Role::Member,
        "viewer" => Role::Viewer,
        other => {
            return err(format!(
                "provisioning.auto_approve_role {other:?}: must be member or viewer"
            ));
        }
    };
    for o in &p.auto_approve_github_orgs {
        if !valid_github_name(o) {
            return err(format!(
                "provisioning.auto_approve_github_orgs: {o:?} is not a GitHub organization name"
            ));
        }
    }
    let provisioning = Provisioning {
        bootstrap_admins,
        auto_approve_email_domains: p
            .auto_approve_email_domains
            .iter()
            .map(|d| d.to_ascii_lowercase())
            .collect(),
        auto_approve_github_orgs: p.auto_approve_github_orgs,
        auto_approve_role,
    };

    let l = &raw.limits;
    let positive = [
        ("limits.session_idle_secs", l.session_idle_secs),
        ("limits.session_absolute_secs", l.session_absolute_secs),
        ("limits.device_token_idle_days", l.device_token_idle_days),
        ("limits.device_code_ttl_secs", l.device_code_ttl_secs),
    ];
    for (k, v) in positive {
        if v <= 0 {
            return err(format!("{k} must be positive"));
        }
    }
    let per_minute = [
        ("limits.login_per_minute", l.login_per_minute),
        (
            "limits.device_authorize_per_minute",
            l.device_authorize_per_minute,
        ),
        ("limits.push_per_minute", l.push_per_minute),
        (
            "limits.device_lookup_per_minute_session",
            l.device_lookup_per_minute_session,
        ),
        (
            "limits.device_lookup_per_minute_ip",
            l.device_lookup_per_minute_ip,
        ),
    ];
    for (k, v) in per_minute {
        if v == 0 {
            return err(format!("{k} must be at least 1"));
        }
    }

    Ok(Config {
        listen,
        public_url,
        database,
        tls: raw.tls.map(|t| Tls {
            cert: t.cert,
            key: t.key,
        }),
        github,
        oidc,
        provisioning,
        limits: raw.limits,
    })
}

/// `https`, or `http` on a loopback host only (the mocks in tests).
fn outbound_url(raw: &str, key: &str) -> Result<Url, ConfigError> {
    let Ok(url) = Url::parse(raw) else {
        return err(format!("{key} {raw:?}: not a URL"));
    };
    if !url.username().is_empty() || url.password().is_some() {
        return err(format!("{key} must not contain credentials"));
    }
    match url.scheme() {
        "https" if url.host_str().is_some() => Ok(url),
        "http" if url.host_str().is_some_and(is_loopback_host) => Ok(url),
        "http" => err(format!(
            "{key} {raw:?}: http is allowed only on a loopback host; use https"
        )),
        _ => err(format!("{key} {raw:?}: must be https")),
    }
}

fn is_loopback_host(h: &str) -> bool {
    matches!(h, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// A `toml` error without the source excerpt it normally quotes: the offending line may
/// hold a secret (an unquoted `client_secret`, say). Only the position is shown, plus the
/// message when it names keys only (unknown, missing or duplicate key); a type or syntax
/// message can quote the value, so it is replaced by a generic hint.
fn toml_error(text: &str, e: &toml::de::Error) -> ConfigError {
    let at = e.span().map_or_else(String::new, |span| {
        let before = &text.as_bytes()[..span.start.min(text.len())];
        let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
        let column = before.iter().rev().take_while(|&&b| b != b'\n').count() + 1;
        format!(" at line {line}, column {column}")
    });
    let msg = e.message();
    let names_keys_only = ["unknown field", "missing field", "duplicate key"]
        .iter()
        .any(|p| msg.starts_with(p));
    let what = if names_keys_only {
        msg.lines().next().unwrap_or(msg)
    } else {
        "invalid value or syntax (the text is not shown; check quoting and types)"
    };
    ConfigError(format!("server.toml{at}: {what}"))
}

fn valid_oidc_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_github_name(n: &str) -> bool {
    (1..=39).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

// ---------------------------------------------------------------------------
// Owner-only files
// ---------------------------------------------------------------------------

/// Read a file that must be mode 0600 (no group/other bits) and owned by the effective uid.
pub fn read_private(path: &Path) -> Result<String, ConfigError> {
    let bytes = read_private_bytes(path)?;
    String::from_utf8(bytes).map_err(|_| ConfigError(format!("{} is not UTF-8", path.display())))
}

pub fn read_private_bytes(path: &Path) -> Result<Vec<u8>, ConfigError> {
    let mut f = File::open(path).map_err(|e| ConfigError(format!("{}: {e}", path.display())))?;
    let meta = f
        .metadata()
        .map_err(|e| ConfigError(format!("{}: {e}", path.display())))?;
    let euid = nix::unistd::geteuid().as_raw();
    if let Some(problem) = private_file_problem(path, meta.mode(), meta.uid(), euid, &user_name) {
        return Err(ConfigError(problem));
    }
    let mut out = Vec::new();
    f.read_to_end(&mut out)
        .map_err(|e| ConfigError(format!("{}: {e}", path.display())))?;
    Ok(out)
}

fn user_name(uid: u32) -> String {
    nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .ok()
        .flatten()
        .map_or_else(|| format!("uid {uid}"), |u| u.name)
}

/// The decision of [`read_private`], separated so the wrong-owner case is testable without root.
#[must_use]
pub fn private_file_problem(
    path: &Path,
    mode: u32,
    owner: u32,
    euid: u32,
    name_of: &dyn Fn(u32) -> String,
) -> Option<String> {
    let perm = mode & 0o7777;
    if perm & 0o077 != 0 {
        return Some(format!(
            "{} is mode {perm:04o}; run chmod 600",
            path.display()
        ));
    }
    if owner != euid {
        return Some(format!(
            "{} is owned by uid {owner}, not {} (uid {euid})",
            path.display(),
            name_of(euid)
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const MIN: &str = r#"public_url = "http://localhost:8480""#;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn parse_err(text: &str) -> String {
        parse(text, &no_env).unwrap_err().0
    }

    #[test]
    fn the_minimal_file_gets_the_documented_defaults() {
        let c = parse(MIN, &no_env).unwrap();
        assert_eq!(c.listen.to_string(), DEFAULT_LISTEN);
        assert_eq!(c.public_url.origin(), "http://localhost:8480");
        assert_eq!(c.public_url.authority(), "localhost:8480");
        assert!(!c.public_url.is_https());
        assert_eq!(c.database.host, "/var/run/postgresql");
        assert_eq!(
            (c.database.user.as_str(), c.database.dbname.as_str()),
            ("engram", "engram")
        );
        assert!(c.database.password.is_none());
        assert_eq!(c.limits, Limits::default());
        assert!(c.provider_ids().is_empty());
    }

    #[test]
    fn a_group_readable_file_is_refused_with_the_chmod_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.toml");
        std::fs::write(&path, MIN).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = load(&path).unwrap_err().0;
        assert_eq!(e, format!("{} is mode 0644; run chmod 600", path.display()));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load(&path).is_ok());
    }

    #[test]
    fn a_file_owned_by_someone_else_is_refused() {
        let p = Path::new("/etc/engram/server.toml");
        let name = |uid: u32| {
            if uid == 998 {
                "engram".to_owned()
            } else {
                format!("uid {uid}")
            }
        };
        assert_eq!(
            private_file_problem(p, 0o100_600, 0, 998, &name).unwrap(),
            "/etc/engram/server.toml is owned by uid 0, not engram (uid 998)"
        );
        assert_eq!(private_file_problem(p, 0o100_600, 998, 998, &name), None);
        assert!(
            private_file_problem(p, 0o100_640, 998, 998, &name)
                .unwrap()
                .contains("mode 0640")
        );
    }

    #[test]
    fn unknown_keys_are_refused_at_every_level() {
        assert!(parse_err(&format!("{MIN}\nlisten_addr = \"x\"")).contains("unknown field"));
        assert!(
            parse_err(&format!(
                "{MIN}\n[github]\nclient_id = \"a\"\nclient_secret = \"b\"\nallowed_org = []"
            ))
            .contains("unknown field")
        );
        assert!(parse_err(&format!("{MIN}\n[limits]\npush_per_min = 1")).contains("unknown field"));
    }

    #[test]
    fn public_url_rules() {
        for bad in [
            "ftp://localhost",
            "http://localhost:8480/engram",
            "http://localhost:8480/?x=1",
            "http://u:p@localhost:8480",
            "localhost:8480",
        ] {
            let e = parse_err(&format!("public_url = {bad:?}"));
            assert!(e.starts_with("public_url"), "{bad}: {e}");
        }
        let c = parse(r#"public_url = "https://Engram.Example.com/""#, &no_env).unwrap();
        assert!(c.public_url.is_https());
        assert_eq!(c.public_url.authority(), "engram.example.com");
        assert_eq!(
            c.public_url.join("/auth/github/callback"),
            "https://engram.example.com/auth/github/callback"
        );
    }

    #[test]
    fn http_discovery_is_refused_off_loopback() {
        let oidc = |url: &str| {
            format!(
                "{MIN}\n[[oidc]]\nid = \"okta\"\ndiscovery_url = \"{url}\"\nclient_id = \"c\"\nclient_secret = \"s\""
            )
        };
        let e = parse_err(&oidc("http://idp.example/.well-known/openid-configuration"));
        assert!(e.contains("http is allowed only on a loopback host"), "{e}");
        let e = parse_err(&oidc("https://idp.example/oauth2"));
        assert!(
            e.contains("must end in /.well-known/openid-configuration"),
            "{e}"
        );
        let c = parse(
            &oidc("http://127.0.0.1:9000/realms/x/.well-known/openid-configuration"),
            &no_env,
        )
        .unwrap();
        assert_eq!(c.oidc[0].issuer, "http://127.0.0.1:9000/realms/x");
        let e = parse_err(&format!(
            "{MIN}\n[github]\nclient_id = \"a\"\nclient_secret = \"b\"\napi_base = \"http://api.example\""
        ));
        assert!(e.contains("github.api_base"), "{e}");
    }

    #[test]
    fn oidc_ids_are_well_formed_and_unique() {
        let one = |id: &str| {
            format!(
                "[[oidc]]\nid = \"{id}\"\ndiscovery_url = \"https://i.example/.well-known/openid-configuration\"\nclient_id = \"c\"\nclient_secret = \"s\"\n"
            )
        };
        assert!(parse_err(&format!("{MIN}\n{}", one("Okta"))).contains("must be 1-32 characters"));
        assert!(
            parse_err(&format!("{MIN}\n{}{}", one("okta"), one("okta"))).contains("used twice")
        );
        assert!(
            parse(
                &format!("{MIN}\n{}{}", one("okta"), one("entra-id")),
                &no_env
            )
            .is_ok()
        );
    }

    #[test]
    fn a_missing_secret_names_the_key_and_the_env_var() {
        let e = parse_err(&format!("{MIN}\n[github]\nclient_id = \"a\""));
        assert_eq!(
            e,
            "github.client_secret is missing: set it in server.toml or in ENGRAM_SERVER_GITHUB_CLIENT_SECRET"
        );
        let text = format!(
            "{MIN}\n[[oidc]]\nid = \"my-idp\"\ndiscovery_url = \"https://i.example/.well-known/openid-configuration\"\nclient_id = \"c\""
        );
        let e = parse_err(&text);
        assert!(e.contains("ENGRAM_SERVER_OIDC_MY_IDP_CLIENT_SECRET"), "{e}");
        let env = |k: &str| {
            (k == "ENGRAM_SERVER_OIDC_MY_IDP_CLIENT_SECRET").then(|| "from-env".to_owned())
        };
        let c = parse(&text, &env).unwrap();
        assert_eq!(c.oidc[0].client_secret.expose(), "from-env");
        let env = |k: &str| (k == "ENGRAM_SERVER_DB_PASSWORD").then(|| "pw".to_owned());
        assert_eq!(
            parse(MIN, &env)
                .unwrap()
                .database
                .password
                .unwrap()
                .expose(),
            "pw"
        );
    }

    #[test]
    fn secrets_print_redacted_in_the_config_debug_output() {
        let text = format!(
            "{MIN}\n[database]\npassword = \"db-pass-123\"\n[github]\nclient_id = \"a\"\nclient_secret = \"gh-secret-456\""
        );
        let c = parse(&text, &no_env).unwrap();
        let dump = format!("{c:?}");
        assert!(
            !dump.contains("db-pass-123") && !dump.contains("gh-secret-456"),
            "{dump}"
        );
        assert!(dump.contains("(redacted)"));
    }

    #[test]
    fn a_non_loopback_listen_needs_tls() {
        let e = parse_err(&format!("listen = \"0.0.0.0:8480\"\n{MIN}"));
        assert_eq!(e, "refusing to listen on 0.0.0.0:8480 without TLS");
        let ok =
            format!("listen = \"0.0.0.0:8480\"\n{MIN}\n[tls]\ncert = \"/c.pem\"\nkey = \"/k.pem\"");
        assert!(parse(&ok, &no_env).is_ok());
    }

    #[test]
    fn the_database_must_be_local() {
        for ok in ["/var/run/postgresql", "localhost", "127.0.0.1", "::1"] {
            let text = format!("{MIN}\n[database]\nhost = \"{ok}\"");
            assert!(parse(&text, &no_env).is_ok(), "{ok}");
        }
        let e = parse_err(&format!("{MIN}\n[database]\nhost = \"db.example\""));
        assert_eq!(
            e,
            "database.host \"db.example\": must be a Unix socket directory or a loopback address (the connection is not encrypted)"
        );
        assert!(
            parse_err(&format!("{MIN}\n[database]\nhost = \"10.0.0.5\"")).contains("database.host")
        );
    }

    #[test]
    fn a_parse_error_names_the_position_but_never_quotes_the_line() {
        let text = format!("{MIN}\n[github]\nclient_id = \"a\"\nclient_secret = gh-secret-9f1x\n");
        let e = parse_err(&text);
        assert!(!e.contains("gh-secret-9f1x"), "{e}");
        assert!(e.starts_with("server.toml at line 4, column "), "{e}");
        let text = format!("{MIN}\n[database]\nport = \"db-pass-77\"\n");
        let e = parse_err(&text);
        assert!(!e.contains("db-pass-77"), "{e}");
        assert!(e.contains("line 3"), "{e}");
        // Messages that name keys only are kept.
        let e = parse_err(&format!("{MIN}\nlisten_addr = \"x\""));
        assert!(e.contains("unknown field `listen_addr`"), "{e}");
    }

    #[test]
    fn bootstrap_specs_are_parsed_and_their_form_hides_the_value() {
        let text = format!(
            "{MIN}\n[provisioning]\nbootstrap_admins = [\"github-id:583231\", \"github-login:alice\"]"
        );
        let c = parse(&text, &no_env).unwrap();
        assert_eq!(
            c.provisioning.bootstrap_admins[0],
            BootstrapSpec::GithubId("583231".into())
        );
        assert_eq!(c.provisioning.bootstrap_admins[1].form(), "github-login:…");
        assert_eq!(
            c.provisioning.bootstrap_admins[0].as_spec(),
            "github-id:583231"
        );
        for bad in ["github-id:abc", "admin", "oidc:nope:sub:x"] {
            let e = parse_err(&format!(
                "{MIN}\n[provisioning]\nbootstrap_admins = [\"{bad}\"]"
            ));
            assert!(e.starts_with("provisioning.bootstrap_admins"), "{bad}: {e}");
        }
        let e = parse_err(&format!(
            "{MIN}\n[provisioning]\nauto_approve_role = \"admin\""
        ));
        assert!(e.contains("must be member or viewer"), "{e}");
    }
}
