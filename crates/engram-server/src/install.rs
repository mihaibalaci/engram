//! `engram-server install`: set up the central server on a Linux host, as root (design §10.3).
//!
//! The run is planned first as a list of [`Step`]s, after read-only checks (Linux, root,
//! `systemctl`, Postgres present and bound to localhost only). `--dry-run` prints the plan,
//! including each `server.toml` key that would change as `key: old → new` with secret values
//! shown as `(redacted)`, and changes nothing. A normal run executes the steps in order, each
//! checked again just before it runs and skipped when already done, so a re-run with the same
//! flags changes nothing but the migration check and the health poll.
//!
//! Commands run with an argv, never through a shell. SQL goes to `psql` on stdin with the role
//! and database names as `psql` variables (`:"role"`, `:'role'`), and the names are held to
//! `[a-z_][a-z0-9_]*` first. The GitHub client secret is read only from stdin
//! (`--github-client-secret-stdin`) or `ENGRAM_SERVER_GITHUB_CLIENT_SECRET`, never from argv,
//! and is never printed.
//!
//! `server.toml` is rewritten atomically and is owned by the service user before it gets its
//! name: a new temporary file in the same directory (`O_CREAT|O_EXCL`, mode 0600), written,
//! `fchown`ed and `fchmod`ed through the open descriptor, `fsync`ed, renamed over the old file,
//! and the directory `fsync`ed. `serve`'s owner check (§7.4) therefore never sees a root-owned
//! file. The rewrite re-serializes the parsed TOML, so comments and key order in a hand-edited
//! file are lost; the installer says so when it rewrites, and does not rewrite when no key
//! changes.

use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::{self, DEFAULT_LISTEN, DEFAULT_PATH};

/// The unit, embedded so the file in the repository is the file the host gets.
pub const UNIT_TEMPLATE: &str = include_str!("../../../packaging/systemd/engram-server.service");
pub const UNIT_PATH: &str = "/etc/systemd/system/engram-server.service";
pub const UNIT_NAME: &str = "engram-server.service";
const DEFAULT_PUBLIC_URL: &str = "http://localhost:8480";
const SECRET_ENV: &str = "ENGRAM_SERVER_GITHUB_CLIENT_SECRET";
const HEALTH_WAIT: Duration = Duration::from_secs(20);

pub const USAGE: &str = "usage: engram-server install [--config PATH] [--prefix DIR]
    [--service-user NAME] [--db-name NAME] [--db-user NAME] [--install-postgres]
    [--listen ADDR] [--public-url URL]
    [--github-client-id ID] [--github-client-secret-stdin] [--github-allowed-org ORG]...
    [--bootstrap-admin SPEC]... [--yes] [--dry-run]

Linux only, as root. The GitHub client secret is read from stdin with
--github-client-secret-stdin, or from ENGRAM_SERVER_GITHUB_CLIENT_SECRET; never from argv.";

/// The flags of `engram-server install`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub config: PathBuf,
    pub prefix: PathBuf,
    pub service_user: String,
    /// `None`: keep what `server.toml` says (`engram` in a new file). Likewise below.
    pub db_name: Option<String>,
    pub db_user: Option<String>,
    pub install_postgres: bool,
    pub listen: Option<String>,
    pub public_url: Option<String>,
    pub github_client_id: Option<String>,
    pub github_client_secret_stdin: bool,
    pub github_allowed_orgs: Vec<String>,
    pub bootstrap_admins: Vec<String>,
    pub yes: bool,
    pub dry_run: bool,
}

/// Parse the arguments after `install`, strictly: every flag known, every value present.
pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        config: PathBuf::from(DEFAULT_PATH),
        prefix: PathBuf::from("/usr/local/bin"),
        service_user: "engram".to_owned(),
        db_name: None,
        db_user: None,
        install_postgres: false,
        listen: None,
        public_url: None,
        github_client_id: None,
        github_client_secret_stdin: false,
        github_allowed_orgs: Vec::new(),
        bootstrap_admins: Vec::new(),
        yes: false,
        dry_run: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .filter(|v| !v.is_empty() && !v.starts_with("--"))
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag.as_str() {
            "--config" => o.config = PathBuf::from(value()?),
            "--prefix" => o.prefix = PathBuf::from(value()?),
            "--service-user" => o.service_user = value()?,
            "--db-name" => o.db_name = Some(value()?),
            "--db-user" => o.db_user = Some(value()?),
            "--install-postgres" => o.install_postgres = true,
            "--listen" => o.listen = Some(value()?),
            "--public-url" => o.public_url = Some(value()?),
            "--github-client-id" => o.github_client_id = Some(value()?),
            "--github-client-secret-stdin" => o.github_client_secret_stdin = true,
            "--github-allowed-org" => o.github_allowed_orgs.push(value()?),
            "--bootstrap-admin" => o.bootstrap_admins.push(value()?),
            "--yes" => o.yes = true,
            "--dry-run" => o.dry_run = true,
            f if f.starts_with("--github-client-secret") => {
                return Err("the GitHub client secret is never taken from argv: use \
                     --github-client-secret-stdin or ENGRAM_SERVER_GITHUB_CLIENT_SECRET"
                    .to_owned());
            }
            other => return Err(format!("unknown install flag {other:?}")),
        }
    }
    for (what, p) in [("--config", &o.config), ("--prefix", &o.prefix)] {
        if !p.is_absolute() {
            return Err(format!("{what} must be an absolute path"));
        }
    }
    for (what, name) in [
        ("--service-user", Some(&o.service_user)),
        ("--db-name", o.db_name.as_ref()),
        ("--db-user", o.db_user.as_ref()),
    ] {
        if let Some(n) = name
            && !valid_name(n)
        {
            return Err(format!(
                "{what} {n:?}: use 1-63 characters of a-z, 0-9 and _, starting with a letter or _"
            ));
        }
    }
    Ok(o)
}

/// A Postgres role, database or system user name the installer will pass on.
fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=63).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0] == b'_')
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

// ---------------------------------------------------------------------------
// Postgres `listen_addresses`
// ---------------------------------------------------------------------------

/// Whether Postgres listens on loopback only (R-INST-4): the value split on `,`, each entry
/// trimmed of ASCII whitespace, empty entries dropped; no entry left (Unix socket only) or
/// every entry `localhost`, `127.0.0.1` or `::1`.
#[must_use]
pub fn listen_addresses_local_only(value: &str) -> bool {
    value
        .split(',')
        .map(|e| e.trim_matches(|c: char| c.is_ascii_whitespace()))
        .filter(|e| !e.is_empty())
        .all(|e| matches!(e, "localhost" | "127.0.0.1" | "::1"))
}

// ---------------------------------------------------------------------------
// server.toml edits
// ---------------------------------------------------------------------------

/// One key of `server.toml` that a run changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChange {
    pub key: String,
    pub old: Option<String>,
    pub new: String,
    pub secret: bool,
}

impl KeyChange {
    /// `key: old → new`, secret values as `(redacted)` and an absent value as `(unset)`.
    #[must_use]
    pub fn render(&self) -> String {
        let show = |v: Option<&String>| match v {
            None => "(unset)".to_owned(),
            Some(_) if self.secret => "(redacted)".to_owned(),
            Some(v) => v.clone(),
        };
        format!(
            "{}: {} → {}",
            self.key,
            show(self.old.as_ref()),
            show(Some(&self.new))
        )
    }
}

/// `existing` (the current file, if any) with the flags applied: the new text and what
/// changed. The text is validated with [`config::parse`] before it is returned, so the
/// installer never writes a file `serve` would refuse.
pub fn edit_config(
    existing: Option<&str>,
    opts: &Options,
    github_secret: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(String, Vec<KeyChange>), String> {
    let mut table: toml::Table = match existing {
        Some(text) => {
            // Parsed for the edit only; the full validation below gives the real messages.
            toml::from_str(text).map_err(|_| {
                config::parse(text, env)
                    .err()
                    .map_or_else(|| "server.toml is not valid TOML".to_owned(), |e| e.0)
            })?
        }
        None => toml::Table::new(),
    };
    let new_file = existing.is_none();
    let mut changes = Vec::new();
    let s = |v: &str| toml::Value::String(v.to_owned());
    let list = |v: &[String]| toml::Value::Array(v.iter().map(|x| s(x)).collect());

    let mut set = |path: &[&str], value: toml::Value, secret: bool| -> Result<(), String> {
        let key = path.join(".");
        let mut t = &mut table;
        for part in &path[..path.len() - 1] {
            t = t
                .entry((*part).to_owned())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .ok_or_else(|| format!("server.toml: {part} is not a table"))?;
        }
        let last = path[path.len() - 1];
        let old = t.get(last).cloned();
        if old.as_ref() != Some(&value) {
            changes.push(KeyChange {
                key,
                old: old.map(|v| v.to_string()),
                new: value.to_string(),
                secret,
            });
            t.insert(last.to_owned(), value);
        }
        Ok(())
    };

    let or_default = |v: &Option<String>, d: &str| -> Option<String> {
        v.clone().or_else(|| new_file.then(|| d.to_owned()))
    };
    if let Some(v) = or_default(&opts.listen, DEFAULT_LISTEN) {
        set(&["listen"], s(&v), false)?;
    }
    if let Some(v) = or_default(&opts.public_url, DEFAULT_PUBLIC_URL) {
        set(&["public_url"], s(&v), false)?;
    }
    if let Some(v) = or_default(&opts.db_user, "engram") {
        set(&["database", "user"], s(&v), false)?;
    }
    if let Some(v) = or_default(&opts.db_name, "engram") {
        set(&["database", "dbname"], s(&v), false)?;
    }
    if let Some(id) = &opts.github_client_id {
        set(&["github", "client_id"], s(id), false)?;
    }
    if let Some(secret) = github_secret {
        set(&["github", "client_secret"], s(secret), true)?;
    }
    if !opts.github_allowed_orgs.is_empty() {
        set(
            &["github", "allowed_orgs"],
            list(&opts.github_allowed_orgs),
            false,
        )?;
    }
    if !opts.bootstrap_admins.is_empty() {
        set(
            &["provisioning", "bootstrap_admins"],
            list(&opts.bootstrap_admins),
            false,
        )?;
    }

    let mut text = toml::to_string(&table).map_err(|e| format!("cannot write server.toml: {e}"))?;
    text.push_str(OIDC_EXAMPLE);
    config::parse(&text, env).map_err(|e| e.0)?;
    Ok((text, changes))
}

/// Appended, commented out, to every `server.toml` the installer writes (the rewrite drops
/// comments, so it is written again each time): adding company SSO later is uncommenting and
/// filling in this block, then a restart. It names every `[[oidc]]` key.
pub const OIDC_EXAMPLE: &str = r#"
# Company SSO (OpenID Connect: Okta, Entra ID, Google Workspace, Keycloak, ...).
# To add a provider: uncomment the [[oidc]] block below, fill it in, and run
# `systemctl restart engram-server`. Register <public_url>/auth/oidc/<id>/callback as the
# redirect URI at the provider. The login page then shows one button per provider, next to
# GitHub's. Repeat the block, with another id, for a second provider.
#
# [[oidc]]
# id = "company"                  # 1-32 of a-z, 0-9, -; part of the callback URL
# display_name = "Company SSO"    # the button says "Sign in with <display_name>" (default: id)
# discovery_url = "https://sso.example.com/.well-known/openid-configuration"
# client_id = "..."
# client_secret = "..."           # or ENGRAM_SERVER_OIDC_COMPANY_CLIENT_SECRET (id upper-cased, - as _)
# scopes = ["openid", "email", "profile"]   # the default; must include openid
#
# Optional, in the [provisioning] table: auto_approve_email_domains = ["example.com"]
# activates accounts whose verified OIDC email is in one of those domains; bootstrap_admins
# also accepts "oidc:<id>:sub:<sub>" and "oidc:<id>:email:<email>".
"#;

/// The GitHub client secret for this run: stdin when asked, else the environment. `None`
/// when neither was given (an existing secret in the file is kept).
fn github_secret(opts: &Options) -> Result<Option<String>, String> {
    if opts.github_client_secret_stdin {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| format!("cannot read the GitHub client secret from stdin: {e}"))?;
        let secret = line.trim_end_matches(['\r', '\n']).to_owned();
        if secret.is_empty() {
            return Err("--github-client-secret-stdin: stdin gave an empty secret".to_owned());
        }
        return Ok(Some(secret));
    }
    // The variable is read only together with --github-client-id: on its own it would add a
    // [github] table with no client id to a file that has none.
    if opts.github_client_id.is_none() {
        return Ok(None);
    }
    Ok(std::env::var(SECRET_ENV).ok().filter(|v| !v.is_empty()))
}

/// Replace `path` with `text`, owned by `uid:gid` with mode 0600 before it gets its name.
pub fn write_config_atomic(path: &Path, text: &str, uid: u32, gid: u32) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "config has no directory")
    })?;
    let name = path.file_name().map_or_else(
        || "server.toml".into(),
        |n| n.to_string_lossy().into_owned(),
    );
    let tmp = dir.join(format!(".{name}.install.{}", std::process::id()));
    let result = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        std::os::unix::fs::fchown(&f, Some(uid), Some(gid))?;
        f.set_permissions(Permissions::from_mode(0o600))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

// ---------------------------------------------------------------------------
// The unit
// ---------------------------------------------------------------------------

/// `engram-server.service` for this install.
pub fn render_unit(bin: &Path, config: &Path, user: &str) -> Result<String, String> {
    if !valid_name(user) {
        return Err(format!("service user {user:?} is not a valid name"));
    }
    let dir = config
        .parent()
        .ok_or_else(|| "the config path has no directory".to_owned())?;
    Ok(UNIT_TEMPLATE
        .replace("{{BIN}}", &unit_path(bin, "binary directory")?)
        .replace("{{CONFIG_DIR}}", &unit_path(dir, "config directory")?)
        .replace("{{CONFIG}}", &unit_path(config, "config path")?)
        .replace("{{USER}}", user))
}

/// An absolute path as a unit value: `%` doubled, systemd syntax refused (the same rule as the
/// laptop units, `engram-cli`'s `install::units`).
fn unit_path(path: &Path, what: &str) -> Result<String, String> {
    let text = path
        .to_str()
        .ok_or_else(|| format!("the {what} is not valid UTF-8"))?;
    if !path.is_absolute() {
        return Err(format!("the {what} must be an absolute path, not {text}"));
    }
    if let Some(c) = text
        .chars()
        .find(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '\\' | '$' | ';'))
    {
        return Err(format!(
            "the {what} {text:?} contains {c:?}, which a systemd unit would read as syntax"
        ));
    }
    let trimmed = text.trim_end_matches('/');
    Ok(if trimmed.is_empty() { "/" } else { trimmed }.replace('%', "%%"))
}

// ---------------------------------------------------------------------------
// Steps
// ---------------------------------------------------------------------------

/// One change the installer makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    AptInstallPostgres,
    CheckListenAddresses,
    CreateUser {
        name: String,
    },
    CreateRole {
        role: String,
    },
    CreateDatabase {
        db: String,
        owner: String,
    },
    CopyBinary {
        from: PathBuf,
        to: PathBuf,
    },
    ConfigDir {
        dir: PathBuf,
        group: String,
    },
    WriteConfig {
        path: PathBuf,
        text: String,
        changes: Vec<KeyChange>,
        rewrite: bool,
    },
    FixConfigOwner {
        path: PathBuf,
    },
    Migrate,
    WriteUnit {
        text: String,
    },
    DaemonReload,
    /// `enable --now` when the service is not active, `restart` when it is and something it
    /// reads changed, plain `enable` when only that is missing.
    StartOrRestart,
    Healthz,
}

impl Step {
    #[must_use]
    pub fn describe(&self, o: &Options) -> String {
        match self {
            Self::AptInstallPostgres => "install Postgres: apt-get install -y postgresql".into(),
            Self::CheckListenAddresses => {
                "check that Postgres listens on localhost only (SHOW listen_addresses)".into()
            }
            Self::CreateUser { name } => format!(
                "create system user {name}: useradd --system --home-dir /var/lib/engram-server \
                 --shell /usr/sbin/nologin {name}"
            ),
            Self::CreateRole { role } => {
                format!("create Postgres role {role} (LOGIN, no superuser, no createdb)")
            }
            Self::CreateDatabase { db, owner } => {
                format!("create database {db} owned by {owner}: createdb -O {owner} {db}")
            }
            Self::CopyBinary { from, to } => {
                format!("copy {} -> {} (0755 root)", from.display(), to.display())
            }
            Self::ConfigDir { dir, group } => {
                format!("directory {} (0750 root:{group})", dir.display())
            }
            Self::WriteConfig {
                path,
                changes,
                rewrite,
                ..
            } => {
                let mut s = format!(
                    "{} {} (0600 {u}:{u})",
                    if *rewrite { "rewrite" } else { "write" },
                    path.display(),
                    u = o.service_user
                );
                if *rewrite {
                    s.push_str(
                        "; comments and key order in the file are not kept (the commented \
                         [[oidc]] example is written again)",
                    );
                }
                for c in changes {
                    s.push_str("\n      ");
                    s.push_str(&c.render());
                }
                s
            }
            Self::FixConfigOwner { path } => format!(
                "set {} to 0600 {u}:{u} (content unchanged)",
                path.display(),
                u = o.service_user
            ),
            Self::Migrate => format!(
                "migrate: runuser -u {} -- {} migrate --config {}",
                o.service_user,
                o.prefix.join("engram-server").display(),
                o.config.display()
            ),
            Self::WriteUnit { text } => {
                let mut s = format!("write {UNIT_PATH} (0644)");
                for line in text.lines() {
                    s.push_str("\n      | ");
                    s.push_str(line);
                }
                s
            }
            Self::DaemonReload => "run: systemctl daemon-reload".into(),
            Self::StartOrRestart => format!(
                "run: systemctl enable --now {UNIT_NAME} (or restart it if it is running and its \
                 binary, unit or config changed)"
            ),
            Self::Healthz => format!(
                "wait up to {} s for GET /healthz to answer 200",
                HEALTH_WAIT.as_secs()
            ),
        }
    }
}

/// `engram-server install …`: the exit code of the run.
#[must_use]
pub fn main(args: &[String]) -> std::process::ExitCode {
    if args == ["--help"] {
        println!("{USAGE}");
        return std::process::ExitCode::SUCCESS;
    }
    let opts = match parse_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("engram-server install: {e}\n\n{USAGE}");
            return std::process::ExitCode::from(2);
        }
    };
    match run(&opts) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("engram-server install: {e}");
            std::process::ExitCode::from(1)
        }
    }
}

/// The service user's uid and gid, if the account exists.
fn user_ids(name: &str) -> Option<(u32, u32)> {
    nix::unistd::User::from_name(name)
        .ok()
        .flatten()
        .map(|u| (u.uid.as_raw(), u.gid.as_raw()))
}

fn on_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| {
            std::fs::metadata(d.join(name)).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        })
    })
}

fn quiet_ok(argv: &[&str]) -> bool {
    Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Run a command, its output shown; an error names the command.
fn run_cmd(argv: &[&str]) -> Result<(), String> {
    // From `/`: `runuser -u postgres` would otherwise warn that it cannot enter root's home.
    let status = Command::new(argv[0])
        .current_dir("/")
        .args(&argv[1..])
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("could not run {}: {e}", argv.join(" ")))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{}` failed ({status})", argv.join(" ")))
    }
}

/// `psql` as the `postgres` superuser over the Unix socket, SQL on stdin, names as variables.
fn psql(sql: &str, vars: &[(&str, &str)]) -> Result<String, String> {
    let mut cmd = Command::new("runuser");
    cmd.current_dir("/").args([
        "-u",
        "postgres",
        "--",
        "psql",
        "-X",
        "-q",
        "-tA",
        "-v",
        "ON_ERROR_STOP=1",
    ]);
    for (k, v) in vars {
        cmd.arg("-v").arg(format!("{k}={v}"));
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run psql as postgres: {e}"))?;
    child
        .stdin
        .take()
        .expect("piped")
        .write_all(sql.as_bytes())
        .map_err(|e| format!("psql: {e}"))?;
    let out = child.wait_with_output().map_err(|e| format!("psql: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "psql failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn role_exists(role: &str) -> Result<bool, String> {
    Ok(psql(
        "SELECT 1 FROM pg_roles WHERE rolname = :'role';\n",
        &[("role", role)],
    )? == "1")
}

fn database_exists(db: &str) -> Result<bool, String> {
    Ok(psql(
        "SELECT 1 FROM pg_database WHERE datname = :'db';\n",
        &[("db", db)],
    )? == "1")
}

fn check_listen_addresses() -> Result<(), String> {
    let value = psql("SHOW listen_addresses;\n", &[]).map_err(|e| {
        format!("Postgres is not answering ({e}); start it with `systemctl start postgresql`")
    })?;
    if listen_addresses_local_only(&value) {
        return Ok(());
    }
    let file = psql("SHOW config_file;\n", &[]).unwrap_or_else(|_| "postgresql.conf".into());
    Err(format!(
        "Postgres listen_addresses is {value:?}; it must be localhost only. Set \
         listen_addresses = 'localhost' in {file} and restart Postgres, then run the installer again"
    ))
}

fn read_root_file(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The whole install.
pub fn run(o: &Options) -> Result<(), String> {
    // 1. Linux, root, systemd.
    if !cfg!(target_os = "linux") {
        return Err("the server installer runs on Linux only".into());
    }
    if !nix::unistd::geteuid().is_root() {
        return Err("run the server installer as root".into());
    }
    if !on_path("systemctl") {
        return Err("systemctl not found: the server installer needs systemd".into());
    }
    let pg_installed = on_path("psql") && on_path("pg_ctlcluster");
    if !pg_installed && !o.install_postgres {
        return Err(
            "Postgres is not installed: re-run with --install-postgres (apt-get install -y \
             postgresql), or install it yourself"
                .into(),
        );
    }
    let secret = github_secret(o)?;

    // 2. The plan.
    let mut steps = Vec::new();
    if !pg_installed {
        steps.push(Step::AptInstallPostgres);
        steps.push(Step::CheckListenAddresses);
    } else {
        // Read-only, so it runs before a dry run prints anything: a refused Postgres is the
        // answer, not a step.
        check_listen_addresses()?;
    }
    let user_exists = user_ids(&o.service_user).is_some();
    if !user_exists {
        steps.push(Step::CreateUser {
            name: o.service_user.clone(),
        });
    }

    let existing = read_root_file(&o.config)?;
    let env = |k: &str| std::env::var(k).ok();
    let (text, changes) = edit_config(existing.as_deref(), o, secret.as_deref(), &env)?;
    let cfg = config::parse(&text, &env).map_err(|e| e.0)?;
    let role = cfg.database.user.clone();
    let db = cfg.database.dbname.clone();
    if role != o.service_user {
        println!(
            "note: database.user {role:?} differs from the service user {:?}; peer \
             authentication over the Unix socket needs a pg_ident.conf mapping for that",
            o.service_user
        );
    }
    if !pg_installed || !role_exists(&role)? {
        steps.push(Step::CreateRole { role: role.clone() });
    }
    if !pg_installed || !database_exists(&db)? {
        steps.push(Step::CreateDatabase {
            db: db.clone(),
            owner: role.clone(),
        });
    }

    let from = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| format!("cannot locate this binary: {e}"))?;
    let to = o.prefix.join("engram-server");
    let binary_changed = std::fs::canonicalize(&to).ok().as_ref() != Some(&from)
        && std::fs::read(&to).ok() != std::fs::read(&from).ok();
    if binary_changed {
        steps.push(Step::CopyBinary {
            from,
            to: to.clone(),
        });
    }

    let dir = o
        .config
        .parent()
        .ok_or("the config path has no directory")?
        .to_path_buf();
    let dir_ok = std::fs::metadata(&dir).is_ok_and(|m| {
        m.is_dir()
            && m.mode() & 0o7777 == 0o750
            && m.uid() == 0
            && user_ids(&o.service_user).is_some_and(|(_, gid)| m.gid() == gid)
    });
    if !dir_ok {
        steps.push(Step::ConfigDir {
            dir: dir.clone(),
            group: o.service_user.clone(),
        });
    }
    let config_changed = !changes.is_empty();
    if config_changed {
        steps.push(Step::WriteConfig {
            path: o.config.clone(),
            text: text.clone(),
            changes,
            rewrite: existing.is_some(),
        });
    } else {
        let owner_ok = std::fs::metadata(&o.config).is_ok_and(|m| {
            m.mode() & 0o7777 == 0o600
                && user_ids(&o.service_user)
                    .is_some_and(|(uid, gid)| m.uid() == uid && m.gid() == gid)
        });
        if !owner_ok {
            steps.push(Step::FixConfigOwner {
                path: o.config.clone(),
            });
        }
    }
    steps.push(Step::Migrate);
    let unit = render_unit(&o.prefix, &o.config, &o.service_user)?;
    let unit_changed = read_root_file(Path::new(UNIT_PATH))?.as_deref() != Some(unit.as_str());
    if unit_changed {
        steps.push(Step::WriteUnit { text: unit.clone() });
        steps.push(Step::DaemonReload);
    }
    let active = quiet_ok(&["systemctl", "is-active", "--quiet", UNIT_NAME]);
    let enabled = quiet_ok(&["systemctl", "is-enabled", "--quiet", UNIT_NAME]);
    let restart = active && (config_changed || unit_changed || binary_changed);
    if !active || !enabled || restart {
        steps.push(Step::StartOrRestart);
    }
    steps.push(Step::Healthz);

    // 3. Show it; ask unless --yes; run it.
    println!(
        "engram-server install{}: {} step(s)",
        if o.dry_run {
            " (dry run: nothing is changed)"
        } else {
            ""
        },
        steps.len()
    );
    for (i, s) in steps.iter().enumerate() {
        println!("{:>2}. {}", i + 1, s.describe(o));
    }
    if o.dry_run {
        return Ok(());
    }
    if !o.yes && !confirm("Apply these steps?")? {
        println!("Nothing changed.");
        return Ok(());
    }

    let n = steps.len();
    for (i, s) in steps.iter().enumerate() {
        println!(
            "[{}/{n}] {}",
            i + 1,
            s.describe(o).lines().next().unwrap_or("")
        );
        match s {
            Step::AptInstallPostgres => {
                run_cmd(&["apt-get", "install", "-y", "postgresql"])?;
            }
            Step::CheckListenAddresses => check_listen_addresses()?,
            Step::CreateUser { name } => {
                if user_ids(name).is_none() {
                    run_cmd(&[
                        "useradd",
                        "--system",
                        "--home-dir",
                        "/var/lib/engram-server",
                        "--shell",
                        "/usr/sbin/nologin",
                        name,
                    ])?;
                }
            }
            Step::CreateRole { role } => {
                if !role_exists(role)? {
                    psql("CREATE ROLE :\"role\" LOGIN;\n", &[("role", role)])?;
                }
            }
            Step::CreateDatabase { db, owner } => {
                if !database_exists(db)? {
                    run_cmd(&[
                        "runuser", "-u", "postgres", "--", "createdb", "-O", owner, db,
                    ])?;
                }
            }
            Step::CopyBinary { from, to } => copy_binary(from, to)?,
            Step::ConfigDir { dir, group } => {
                let (_, gid) = user_ids(group).ok_or_else(|| format!("no user {group}"))?;
                if !dir.is_dir() {
                    DirBuilder::new()
                        .recursive(true)
                        .mode(0o750)
                        .create(dir)
                        .map_err(|e| format!("{}: {e}", dir.display()))?;
                }
                std::os::unix::fs::chown(dir, Some(0), Some(gid))
                    .and_then(|()| std::fs::set_permissions(dir, Permissions::from_mode(0o750)))
                    .map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            Step::WriteConfig { path, text, .. } => {
                let (uid, gid) = user_ids(&o.service_user)
                    .ok_or_else(|| format!("no user {}", o.service_user))?;
                write_config_atomic(path, text, uid, gid)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
            }
            Step::FixConfigOwner { path } => {
                let (uid, gid) = user_ids(&o.service_user)
                    .ok_or_else(|| format!("no user {}", o.service_user))?;
                let f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
                std::os::unix::fs::fchown(&f, Some(uid), Some(gid))
                    .and_then(|()| f.set_permissions(Permissions::from_mode(0o600)))
                    .map_err(|e| format!("{}: {e}", path.display()))?;
            }
            Step::Migrate => {
                let bin = o.prefix.join("engram-server");
                let bin = bin.to_str().ok_or("the prefix is not valid UTF-8")?;
                let config = o
                    .config
                    .to_str()
                    .ok_or("the config path is not valid UTF-8")?;
                run_cmd(&[
                    "runuser",
                    "-u",
                    &o.service_user,
                    "--",
                    bin,
                    "migrate",
                    "--config",
                    config,
                ])?;
            }
            Step::WriteUnit { text } => {
                write_root_file(Path::new(UNIT_PATH), text, 0o644)?;
            }
            Step::DaemonReload => run_cmd(&["systemctl", "daemon-reload"])?,
            Step::StartOrRestart => {
                if restart {
                    run_cmd(&["systemctl", "restart", UNIT_NAME])?;
                }
                if !enabled || !active {
                    run_cmd(&["systemctl", "enable", "--now", UNIT_NAME])?;
                }
            }
            Step::Healthz => wait_healthy(&cfg)?,
        }
    }

    // 4. Where things are.
    println!();
    println!("engram-server is running ({UNIT_NAME}).");
    println!("  UI:            {}/", cfg.public_url.origin());
    println!("  Callback URLs to register with the identity providers:");
    println!(
        "    GitHub:      {}",
        cfg.public_url.join("/auth/github/callback")
    );
    for p in &cfg.oidc {
        println!(
            "    OIDC {}: {}",
            p.id,
            cfg.public_url
                .join(&format!("/auth/oidc/{}/callback", p.id))
        );
    }
    println!(
        "  Secrets:       {} (0600 {u}:{u}) holds the provider client secrets; there is no \
         database password (peer authentication over {}).",
        o.config.display(),
        cfg.database.host,
        u = o.service_user
    );
    if cfg.provider_ids().is_empty() {
        println!(
            "  No sign-in provider is configured yet: re-run with --github-client-id ID \
             --github-client-secret-stdin --bootstrap-admin github-id:<n>."
        );
    }
    Ok(())
}

fn confirm(question: &str) -> Result<bool, String> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "{question} — not a terminal, so nothing was changed. Re-run with --yes to confirm."
        ));
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush().ok();
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| e.to_string())?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// A root-owned file, written through a temporary file and a rename.
fn write_root_file(path: &Path, text: &str, mode: u32) -> Result<(), String> {
    let dir = path.parent().ok_or("no directory")?;
    let tmp = dir.join(format!(
        ".{}.install.{}",
        path.file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
        std::process::id()
    ));
    let r = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.set_permissions(Permissions::from_mode(mode))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        File::open(dir)?.sync_all()
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r.map_err(|e| format!("{}: {e}", path.display()))
}

fn copy_binary(from: &Path, to: &Path) -> Result<(), String> {
    let bytes = std::fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?;
    if let Some(dir) = to.parent()
        && !dir.is_dir()
    {
        DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = to.with_extension("install-tmp");
    let r = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&tmp)?;
        f.set_permissions(Permissions::from_mode(0o755))?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, to)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r.map_err(|e| format!("{}: {e}", to.display()))
}

/// Poll `GET /healthz` with a plain `TcpStream` until it answers 200 or 20 s pass. With TLS
/// on, a TCP connect is all this checks (the installer carries no TLS client).
fn wait_healthy(cfg: &config::Config) -> Result<(), String> {
    let addr = health_addr(cfg.listen);
    let deadline = Instant::now() + HEALTH_WAIT;
    while Instant::now() < deadline {
        if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
            if cfg.tls.is_some() {
                println!("      {addr} accepts connections (TLS on: /healthz not fetched)");
                return Ok(());
            }
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let req = format!(
                "GET /healthz HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                cfg.public_url.authority()
            );
            let mut head = [0u8; 12];
            if s.write_all(req.as_bytes()).is_ok()
                && s.read_exact(&mut head).is_ok()
                && &head == b"HTTP/1.1 200"
            {
                println!("      GET http://{addr}/healthz: 200");
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!(
        "engram-server did not answer GET /healthz on {addr} within {} s; see `journalctl -u {UNIT_NAME}`",
        HEALTH_WAIT.as_secs()
    ))
}

/// Where to reach `listen` from this host: loopback for an unspecified address.
fn health_addr(listen: SocketAddr) -> SocketAddr {
    let mut a = listen;
    if a.ip().is_unspecified() {
        a.set_ip(if a.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn listen_addresses_must_be_loopback_only() {
        for ok in [
            "localhost",
            "localhost, 127.0.0.1",
            "",
            " ",
            "::1,localhost",
        ] {
            assert!(listen_addresses_local_only(ok), "{ok:?} is local only");
        }
        for bad in [
            "*",
            "localhost,*",
            "10.0.0.5",
            "0.0.0.0",
            "::",
            "localhost, 10.0.0.5",
        ] {
            assert!(!listen_addresses_local_only(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn argv_is_strict_and_the_secret_never_comes_from_it() {
        let o = parse_args(&args(&[
            "--install-postgres",
            "--github-client-id",
            "Iv1.abc",
            "--github-client-secret-stdin",
            "--bootstrap-admin",
            "github-id:42",
            "--github-allowed-org",
            "acme",
            "--dry-run",
        ]))
        .unwrap();
        assert!(o.install_postgres && o.github_client_secret_stdin && o.dry_run && !o.yes);
        assert_eq!(o.config, PathBuf::from("/etc/engram/server.toml"));
        assert_eq!(o.prefix, PathBuf::from("/usr/local/bin"));
        assert_eq!(o.service_user, "engram");
        assert_eq!(o.bootstrap_admins, ["github-id:42"]);
        for bad in [
            &["--github-client-secret", "s3cret"][..],
            &["--github-client-secret=s3cret"],
            &["--listen"],
            &["--listen", "--yes"],
            &["--db-name", "Engram"],
            &["--db-name", "x;drop"],
            &["--service-user", "-r"],
            &["--config", "relative.toml"],
            &["--force"],
        ] {
            let e = parse_args(&args(bad)).unwrap_err();
            assert!(!e.contains("s3cret"), "{e}");
        }
    }

    fn opts() -> Options {
        parse_args(&[]).unwrap()
    }

    #[test]
    fn a_new_config_gets_the_defaults_and_each_key_is_listed() {
        let (text, changes) = edit_config(None, &opts(), None, &no_env).unwrap();
        let shown: Vec<String> = changes.iter().map(KeyChange::render).collect();
        assert_eq!(
            shown,
            [
                "listen: (unset) → \"127.0.0.1:8480\"",
                "public_url: (unset) → \"http://localhost:8480\"",
                "database.user: (unset) → \"engram\"",
                "database.dbname: (unset) → \"engram\"",
            ]
        );
        let cfg = config::parse(&text, &no_env).unwrap();
        assert_eq!(cfg.listen.to_string(), "127.0.0.1:8480");
        // A re-run without flags changes no key, so the file is not rewritten.
        let (again, changes) = edit_config(Some(&text), &opts(), None, &no_env).unwrap();
        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(again, text);
    }

    #[test]
    fn a_rerun_with_github_flags_changes_only_those_keys_and_redacts_the_secret() {
        let (text, _) = edit_config(None, &opts(), None, &no_env).unwrap();
        let mut o = opts();
        o.github_client_id = Some("Iv1.abc".into());
        o.bootstrap_admins = vec!["github-id:42".into()];
        let (new, changes) =
            edit_config(Some(&text), &o, Some("gh-secret-value"), &no_env).unwrap();
        let shown: Vec<String> = changes.iter().map(KeyChange::render).collect();
        assert_eq!(
            shown,
            [
                "github.client_id: (unset) → \"Iv1.abc\"",
                "github.client_secret: (unset) → (redacted)",
                "provisioning.bootstrap_admins: (unset) → [\"github-id:42\"]",
            ]
        );
        assert!(!shown.join("\n").contains("gh-secret-value"));
        let cfg = config::parse(&new, &no_env).unwrap();
        assert_eq!(cfg.provider_ids(), ["github"]);
        assert_eq!(
            cfg.github.unwrap().client_secret.expose(),
            "gh-secret-value"
        );

        // A new secret over an old one: both sides redacted.
        let (_, changes) = edit_config(Some(&new), &o, Some("rotated"), &no_env).unwrap();
        assert_eq!(
            changes.iter().map(KeyChange::render).collect::<Vec<_>>(),
            ["github.client_secret: (redacted) → (redacted)"]
        );
        // The same secret again changes nothing.
        let (_, changes) = edit_config(Some(&new), &o, Some("gh-secret-value"), &no_env).unwrap();
        assert!(changes.is_empty());
    }

    #[test]
    fn every_written_config_carries_the_commented_oidc_example() {
        let (text, _) = edit_config(None, &opts(), None, &no_env).unwrap();
        assert!(text.ends_with(OIDC_EXAMPLE), "{text}");
        // Commented out: the file configures no OIDC provider.
        assert!(config::parse(&text, &no_env).unwrap().oidc.is_empty());
        // A rewrite (GitHub added) keeps exactly one copy, after the [github] table.
        let mut o = opts();
        o.github_client_id = Some("Iv1.abc".into());
        let (new, _) = edit_config(Some(&text), &o, Some("s"), &no_env).unwrap();
        assert_eq!(new.matches("# [[oidc]]").count(), 1, "{new}");
        assert!(new.ends_with(OIDC_EXAMPLE));

        // Uncommented, the block names every [[oidc]] key and is accepted next to GitHub.
        let block: String = OIDC_EXAMPLE
            .lines()
            .skip_while(|l| *l != "# [[oidc]]")
            .take_while(|l| *l != "#")
            .map(|l| format!("{}\n", l.strip_prefix("# ").unwrap()))
            .collect();
        for key in [
            "id",
            "display_name",
            "discovery_url",
            "client_id",
            "client_secret",
            "scopes",
        ] {
            assert!(
                block.lines().any(|l| l.starts_with(&format!("{key} = "))),
                "{key} missing from\n{block}"
            );
        }
        let cfg = config::parse(&format!("{new}{block}"), &no_env).unwrap();
        assert_eq!(cfg.provider_ids(), ["github", "oidc:company"]);
        assert_eq!(cfg.oidc[0].display_name, "Company SSO");
    }

    #[test]
    fn a_config_serve_would_refuse_is_never_produced() {
        let mut o = opts();
        o.github_client_id = Some("Iv1.abc".into());
        // No secret anywhere: the validation names the key and the variable.
        let e = edit_config(None, &o, None, &no_env).unwrap_err();
        assert!(e.contains("github.client_secret is missing"), "{e}");
        let mut o = opts();
        o.listen = Some("0.0.0.0:8480".into());
        let e = edit_config(None, &o, None, &no_env).unwrap_err();
        assert!(e.contains("without TLS"), "{e}");
        let mut o = opts();
        o.bootstrap_admins = vec!["root".into()];
        assert!(edit_config(None, &o, None, &no_env).is_err());
    }

    #[test]
    fn the_unit_has_the_hardening_keys_and_runs_as_the_service_user() {
        let u = render_unit(
            Path::new("/usr/local/bin"),
            Path::new("/etc/engram/server.toml"),
            "engram",
        )
        .unwrap();
        assert!(!u.contains("{{"), "{u}");
        let lines: Vec<&str> = u.lines().collect();
        for key in [
            "User=engram",
            "Group=engram",
            "ExecStart=/usr/local/bin/engram-server serve --config /etc/engram/server.toml",
            "Restart=on-failure",
            "UMask=0077",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "PrivateTmp=yes",
            "PrivateDevices=yes",
            "ProtectKernelTunables=yes",
            "ProtectKernelModules=yes",
            "ProtectControlGroups=yes",
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6",
            "RestrictNamespaces=yes",
            "LockPersonality=yes",
            "MemoryDenyWriteExecute=yes",
            "CapabilityBoundingSet=",
            "ReadOnlyPaths=/etc/engram",
            "KillSignal=SIGTERM",
            "After=network.target postgresql.service",
            "WantedBy=multi-user.target",
        ] {
            assert!(lines.contains(&key), "{key} missing from\n{u}");
        }
        assert!(
            render_unit(
                Path::new("/opt/a b"),
                Path::new("/etc/engram/server.toml"),
                "engram"
            )
            .is_err()
        );
        assert!(
            render_unit(
                Path::new("/opt"),
                Path::new("/etc/engram/server.toml"),
                "Root"
            )
            .is_err()
        );
    }

    #[test]
    fn the_atomic_rewrite_leaves_an_owner_only_file_and_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.toml");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        let gid = nix::unistd::getegid().as_raw();
        write_config_atomic(&path, "new", uid, gid).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn health_is_polled_on_loopback_for_an_unspecified_listen_address() {
        assert_eq!(
            health_addr("0.0.0.0:8480".parse().unwrap()).to_string(),
            "127.0.0.1:8480"
        );
        assert_eq!(
            health_addr("127.0.0.1:8480".parse().unwrap()).to_string(),
            "127.0.0.1:8480"
        );
    }

    /// Design §10.3 step 7 and §13.6, as root on the host: the rewritten config is owned by the
    /// service user (`nobody` here) and mode 0600 before it has its name, and
    /// `engram-server check-config` run as that user accepts it. `ENGRAM_SERVER_BIN` names the
    /// engram-server binary to run (the test binary is not it).
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root on Linux; run on the host"]
    fn config_rewrite_keeps_service_owner() {
        assert!(
            nix::unistd::geteuid().is_root(),
            "this test must run as root"
        );
        let bin = std::env::var("ENGRAM_SERVER_BIN")
            .expect("set ENGRAM_SERVER_BIN to the engram-server binary");
        let nobody = nix::unistd::User::from_name("nobody").unwrap().unwrap();
        let (uid, gid) = (nobody.uid.as_raw(), nobody.gid.as_raw());
        let dir = tempfile::tempdir().unwrap();
        // nobody must be able to reach the file, as the service user reaches /etc/engram.
        std::fs::set_permissions(dir.path(), Permissions::from_mode(0o755)).unwrap();
        let path = dir.path().join("server.toml");
        let (text, _) = edit_config(None, &opts(), None, &no_env).unwrap();
        write_config_atomic(&path, &text, uid, gid).unwrap();
        let mut o = opts();
        o.public_url = Some("http://127.0.0.1:8480".into());
        let (text, changes) = edit_config(Some(&text), &o, None, &no_env).unwrap();
        assert_eq!(changes.len(), 1);
        write_config_atomic(&path, &text, uid, gid).unwrap();
        let md = std::fs::metadata(&path).unwrap();
        assert_eq!((md.uid(), md.gid(), md.mode() & 0o7777), (uid, gid, 0o600));
        let out = Command::new("setpriv")
            .args([
                "--reuid",
                &uid.to_string(),
                "--regid",
                &gid.to_string(),
                "--clear-groups",
                &bin,
                "check-config",
                "--config",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "check-config as nobody: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
