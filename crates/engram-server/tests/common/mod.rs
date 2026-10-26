//! Harness for the Postgres integration tests (design §13.3).
//!
//! Every test that needs a database is `#[ignore]` and runs with
//! `ENGRAM_TEST_DATABASE_URL=postgres://… cargo test -p engram-server -- --ignored`. Without
//! the variable it **fails** with "set ENGRAM_TEST_DATABASE_URL" rather than passing. Each
//! test gets a fresh database `engram_test_<ulid>`, migrated, and dropped (with `FORCE`)
//! when the [`TestDb`] goes out of scope.
//!
//! [`TestServer`] runs the real start sequence (`serve::startup` + `serve::start`) on an
//! injected [`TestClock`] and a port the OS picks, with `public_url = http://localhost:<port>`.
//! [`Browser`] is a cookie-keeping HTTP client that never follows redirects on its own, so
//! a test sees every hop of a login.

#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use engram_server::auth::{Role, UserStatus, session, sha256};
use engram_server::clock::{Clock, TestClock};
use engram_server::http::AppState;
use engram_server::serve::{self, Running};
use engram_server::{config, db};
use reqwest::header::{HeaderMap, HeaderValue};

pub const VAR: &str = "ENGRAM_TEST_DATABASE_URL";

/// The admin URL, or a failing test.
///
/// # Panics
/// When the variable is not set: these tests must never pass vacuously.
#[must_use]
pub fn admin_config() -> tokio_postgres::Config {
    let url = std::env::var(VAR).unwrap_or_else(|_| {
        panic!(
            "set ENGRAM_TEST_DATABASE_URL to a Postgres URL whose role has CREATEDB, e.g. postgres://engram_test:PASSWORD@127.0.0.1:5432/postgres"
        )
    });
    url.parse()
        .expect("ENGRAM_TEST_DATABASE_URL is not a valid Postgres URL")
}

async fn connect(cfg: &tokio_postgres::Config) -> tokio_postgres::Client {
    let (client, conn) = cfg
        .connect(tokio_postgres::NoTls)
        .await
        .expect("connect to the test Postgres");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

/// A fresh database, dropped on drop (unless it was given, see [`TestDb::existing`]).
pub struct TestDb {
    pub name: String,
    admin: tokio_postgres::Config,
    pub cfg: tokio_postgres::Config,
    owned: bool,
}

impl TestDb {
    /// Create an empty database (not migrated).
    pub async fn create() -> Self {
        let admin = admin_config();
        let name = format!(
            "engram_test_{}",
            ulid::Ulid::new().to_string().to_lowercase()
        );
        let c = connect(&admin).await;
        c.batch_execute(&format!("CREATE DATABASE {name}"))
            .await
            .expect("CREATE DATABASE");
        let mut cfg = admin.clone();
        cfg.dbname(&name);
        Self {
            name,
            admin,
            cfg,
            owned: true,
        }
    }

    /// The database `ENGRAM_TEST_DATABASE_URL` names, as given: not created, not dropped
    /// (the load test; its caller creates and drops it).
    #[must_use]
    pub fn existing() -> Self {
        let cfg = admin_config();
        let name = cfg.get_dbname().unwrap_or("postgres").to_owned();
        Self {
            name,
            admin: cfg.clone(),
            cfg,
            owned: false,
        }
    }

    #[must_use]
    pub fn pool(&self) -> deadpool_postgres::Pool {
        db::pool_from(self.cfg.clone(), 8).expect("pool")
    }

    pub async fn client(&self) -> tokio_postgres::Client {
        connect(&self.cfg).await
    }

    /// The `[database]` table for this database.
    #[must_use]
    pub fn database_toml(&self) -> String {
        let host = match self.cfg.get_hosts().first() {
            Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
            #[cfg(unix)]
            Some(tokio_postgres::config::Host::Unix(p)) => p.display().to_string(),
            None => "127.0.0.1".to_owned(),
        };
        let port = self.cfg.get_ports().first().copied().unwrap_or(5432);
        let user = self.cfg.get_user().unwrap_or("postgres");
        let mut s = format!(
            "[database]\nhost = \"{host}\"\nport = {port}\nuser = \"{user}\"\ndbname = \"{}\"\npool_size = 8\n",
            self.name
        );
        if let Some(p) = self.cfg.get_password() {
            s.push_str(&format!("password = \"{}\"\n", String::from_utf8_lossy(p)));
        }
        s
    }

    /// The database password, for the secret-leak test.
    #[must_use]
    pub fn password(&self) -> Option<String> {
        self.cfg
            .get_password()
            .map(|p| String::from_utf8_lossy(p).into_owned())
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        let admin = self.admin.clone();
        let name = self.name.clone();
        // Drop runs inside the test's runtime; use a separate thread with its own runtime.
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async {
                let c = connect(&admin).await;
                // FORCE cannot end an autovacuum worker (it belongs to the superuser), which may
                // be visiting a fresh database; it finishes quickly, so retry for a few seconds.
                let sql = format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)");
                for attempt in 0..30 {
                    match c.batch_execute(&sql).await {
                        Ok(()) => return,
                        Err(e) if attempt == 29 => {
                            eprintln!("could not drop test database {name}: {e}");
                        }
                        Err(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
                    }
                }
            });
        })
        .join();
    }
}

/// A free loopback port (bound and released; good enough for tests).
#[must_use]
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[derive(Default)]
pub struct Options {
    /// TOML appended after `listen`, `public_url` and `[database]`.
    pub extra: String,
    pub https_public_url: bool,
    pub tls: Option<(std::path::PathBuf, std::path::PathBuf)>,
    /// A clock shared with a mock provider (else a fresh one).
    pub clock: Option<Arc<TestClock>>,
    /// The database to serve (else a fresh `engram_test_<ulid>`).
    pub db: Option<TestDb>,
}

/// A running server on a fresh database.
pub struct TestServer {
    pub db: TestDb,
    pub st: AppState,
    pub clock: Arc<TestClock>,
    pub port: u16,
    /// How this test reaches the server: `http(s)://localhost:<port>` (https only with `[tls]`).
    pub base: String,
    /// `public_url`'s origin, what a browser sends as `Origin`.
    pub public: String,
    running: Option<Running>,
}

impl TestServer {
    pub async fn start(extra: &str) -> Self {
        Self::start_with(Options {
            extra: extra.to_owned(),
            ..Options::default()
        })
        .await
    }

    pub async fn start_with(o: Options) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let db = match o.db {
            Some(d) => d,
            None => TestDb::create().await,
        };
        let port = free_port();
        let scheme = if o.https_public_url || o.tls.is_some() {
            "https"
        } else {
            "http"
        };
        let transport = if o.tls.is_some() { "https" } else { "http" };
        let mut text = format!(
            "listen = \"127.0.0.1:{port}\"\npublic_url = \"{scheme}://localhost:{port}\"\n{}",
            o.extra
        );
        if let Some((cert, key)) = &o.tls {
            text.push_str(&format!(
                "\n[tls]\ncert = \"{}\"\nkey = \"{}\"\n",
                cert.display(),
                key.display()
            ));
        }
        text.push('\n');
        text.push_str(&db.database_toml());
        let cfg = config::parse(&text, &|_| None).expect("test config");
        let clock = o
            .clock
            .clone()
            .unwrap_or_else(|| Arc::new(TestClock::starting_now()));
        let st = AppState::with_clock(cfg, db.pool(), clock.clone()).expect("state");
        serve::startup(&st).await.expect("startup");
        let running = serve::start(st.clone()).await.expect("start");
        Self {
            db,
            st,
            clock,
            port,
            base: format!("{transport}://localhost:{port}"),
            public: format!("{scheme}://localhost:{port}"),
            running: Some(running),
        }
    }

    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }

    #[must_use]
    pub fn now(&self) -> i64 {
        self.clock.now_micros()
    }

    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub async fn stop(&mut self) {
        if let Some(r) = self.running.take() {
            r.stop().await;
        }
    }

    pub async fn sql(&self) -> tokio_postgres::Client {
        self.db.client().await
    }

    pub async fn count(&self, sql: &str) -> i64 {
        self.sql()
            .await
            .query_one(sql, &[])
            .await
            .expect(sql)
            .get(0)
    }

    /// A user created directly in the database.
    pub async fn user(&self, subject: &str, role: Role, status: UserStatus) -> i64 {
        self.sql()
            .await
            .query_one(
                "INSERT INTO users (provider, issuer, subject, login, role, status, created_at)
                 VALUES ('github', 'https://github.com', $1, $1, $2, $3, $4) RETURNING id",
                &[&subject, &role.as_str(), &status.as_str(), &self.now()],
            )
            .await
            .unwrap()
            .get(0)
    }

    /// A session cookie value for `user_id`.
    pub async fn session(&self, user_id: i64) -> String {
        let c = self.sql().await;
        let raw = engram_server::auth::random_hex32();
        c.execute(
            "INSERT INTO sessions (id_hash, user_id, created_at, last_seen_at, expires_at) VALUES ($1, $2, $3, $3, $4)",
            &[&sha256(raw.as_bytes()), &user_id, &self.now(), &(self.now() + 12 * 3_600 * 1_000_000)],
        )
        .await
        .unwrap();
        raw
    }

    /// A device token for `user_id`: (device id, token).
    pub async fn device(&self, user_id: i64, name: &str) -> (i64, String) {
        let token = engram_server::auth::device::new_token();
        let id: i64 = self
            .sql()
            .await
            .query_one(
                "INSERT INTO devices (user_id, name, token_hash, created_at) VALUES ($1, $2, $3, $4) RETURNING id",
                &[&user_id, &name, &sha256(token.as_bytes()), &self.now()],
            )
            .await
            .unwrap()
            .get(0);
        (id, token)
    }

    /// A team with `members`, created directly in the database.
    pub async fn team(&self, name: &str, members: &[i64]) -> i64 {
        let c = self.sql().await;
        let id: i64 = c
            .query_one(
                "INSERT INTO teams (name, created_at) VALUES ($1, $2) RETURNING id",
                &[&name, &self.now()],
            )
            .await
            .unwrap()
            .get(0);
        for m in members {
            c.execute(
                "INSERT INTO team_members (team_id, user_id) VALUES ($1, $2)",
                &[&id, m],
            )
            .await
            .unwrap();
        }
        id
    }

    /// A browser with a fresh session for `user_id`.
    pub async fn signed_in(&self, user_id: i64) -> Browser {
        let mut b = self.browser();
        b.set_session(&self.session(user_id).await);
        b
    }

    /// A browser that sends `Host: localhost:<port>` and `Origin` on POSTs.
    #[must_use]
    pub fn browser(&self) -> Browser {
        Browser::new(self)
    }

    /// A plain client for the device API, on 127.0.0.1.
    #[must_use]
    pub fn machine(&self) -> Machine {
        Machine {
            base: format!("http://127.0.0.1:{}", self.port),
            http: client(self.port),
        }
    }

    pub async fn audit_count(&self, action: &str) -> i64 {
        self.sql()
            .await
            .query_one(
                "SELECT count(*) FROM audit_log WHERE action = $1",
                &[&action],
            )
            .await
            .unwrap()
            .get(0)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // The listener task dies with the runtime; the database is dropped by TestDb.
        if let Some(r) = self.running.take() {
            drop(r);
        }
    }
}

/// reqwest with no redirects and `localhost` pinned to 127.0.0.1.
#[must_use]
pub fn client(port: u16) -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .resolve("localhost", SocketAddr::from(([127, 0, 0, 1], port)))
        .build()
        .unwrap()
}

#[derive(Debug, Clone)]
pub struct Resp {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: String,
}

impl Resp {
    #[must_use]
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.body))
    }

    #[must_use]
    pub fn location(&self) -> Option<String> {
        self.headers
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    }

    #[must_use]
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    }

    #[must_use]
    pub fn set_cookies(&self) -> Vec<String> {
        self.headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_owned))
            .collect()
    }
}

async fn read(r: reqwest::Response) -> Resp {
    let status = r.status().as_u16();
    let headers = r.headers().clone();
    let body = r.text().await.unwrap_or_default();
    Resp {
        status,
        headers,
        body,
    }
}

/// A cookie-keeping browser. Cookies are kept per name (path is ignored).
pub struct Browser {
    pub http: reqwest::Client,
    pub base: String,
    pub origin: String,
    pub cookies: HashMap<String, String>,
}

impl Browser {
    fn new(s: &TestServer) -> Self {
        Self::at(s.port, &s.base, &s.public)
    }

    /// A browser for a server this harness did not start (a child process).
    #[must_use]
    pub fn at(port: u16, base: &str, origin: &str) -> Self {
        Self {
            http: client(port),
            base: base.to_owned(),
            origin: origin.to_owned(),
            cookies: HashMap::new(),
        }
    }

    fn cookie_header(&self) -> Option<HeaderValue> {
        if self.cookies.is_empty() {
            return None;
        }
        let v = self
            .cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        HeaderValue::from_str(&v).ok()
    }

    fn absorb(&mut self, r: &Resp) {
        for c in r.set_cookies() {
            let first = c.split(';').next().unwrap_or("");
            if let Some((k, v)) = first.split_once('=') {
                if v.is_empty() || c.contains("Max-Age=0") {
                    self.cookies.remove(k);
                } else {
                    self.cookies.insert(k.to_owned(), v.to_owned());
                }
            }
        }
    }

    /// The session cookie value, in either mode.
    #[must_use]
    pub fn session_cookie(&self) -> Option<String> {
        self.cookies
            .get(session::COOKIE_HTTP)
            .or_else(|| self.cookies.get(session::COOKIE_HTTPS))
            .cloned()
    }

    pub fn set_session(&mut self, raw: &str) {
        self.cookies
            .insert(session::COOKIE_HTTP.to_owned(), raw.to_owned());
    }

    fn abs(&self, url: &str) -> String {
        if url.starts_with("http") {
            url.to_owned()
        } else {
            format!("{}{url}", self.base)
        }
    }

    pub async fn get(&mut self, url: &str) -> Resp {
        let mut req = self.http.get(self.abs(url));
        // Cookies only go to this server, not to the mocks on other ports.
        if self.abs(url).starts_with(&self.base)
            && let Some(c) = self.cookie_header()
        {
            req = req.header("cookie", c);
        }
        let r = read(req.send().await.expect("GET")).await;
        if self.abs(url).starts_with(&self.base) {
            self.absorb(&r);
        }
        r
    }

    /// POST with `Origin` and, when given, `X-Engram-CSRF`.
    pub async fn post(
        &mut self,
        url: &str,
        csrf: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> Resp {
        let mut req = self
            .http
            .post(self.abs(url))
            .header("origin", self.origin.clone());
        if let Some(c) = self.cookie_header() {
            req = req.header("cookie", c);
        }
        if let Some(t) = csrf {
            req = req.header("x-engram-csrf", t);
        }
        if let Some(b) = body {
            req = req
                .header("content-type", "application/json")
                .body(b.to_string());
        }
        let r = read(req.send().await.expect("POST")).await;
        self.absorb(&r);
        r
    }

    /// Follow redirects from `r` (across the mocks too), returning every response.
    pub async fn follow(&mut self, first: Resp) -> Vec<Resp> {
        let mut hops = vec![first];
        for _ in 0..8 {
            let last = hops.last().unwrap();
            if !(300..400).contains(&last.status) {
                break;
            }
            let Some(loc) = last.location() else { break };
            let next = self.get(&loc).await;
            hops.push(next);
        }
        hops
    }

    /// The CSRF token for the current session, from `/api/v1/ui/me`.
    pub async fn csrf(&mut self) -> String {
        let r = self.get("/api/v1/ui/me").await;
        assert_eq!(r.status, 200, "{}", r.body);
        r.json()["csrf"].as_str().unwrap().to_owned()
    }
}

/// A device-API client.
pub struct Machine {
    pub base: String,
    pub http: reqwest::Client,
}

impl Machine {
    pub async fn post(&self, path: &str, token: Option<&str>, body: &str) -> Resp {
        let mut req = self
            .http
            .post(format!("{}{path}", self.base))
            .header("content-type", "application/json")
            .body(body.to_owned());
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        read(req.send().await.expect("POST")).await
    }

    pub async fn post_bytes(
        &self,
        path: &str,
        token: Option<&str>,
        body: Vec<u8>,
        content_type: &str,
    ) -> Resp {
        let mut req = self
            .http
            .post(format!("{}{path}", self.base))
            .header("content-type", content_type)
            .body(body);
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        read(req.send().await.expect("POST")).await
    }

    pub async fn get(&self, path: &str, token: Option<&str>) -> Resp {
        let mut req = self.http.get(format!("{}{path}", self.base));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        read(req.send().await.expect("GET")).await
    }
}

// ---------------------------------------------------------------------------
// Batches
// ---------------------------------------------------------------------------

use engram_wire::{
    Attribution, Batch, BurstData, Event, EventData, FileEntry, IntentData, IntentSource,
    IntentStatus, RepoDescriptor, WIRE_VERSION,
};

#[must_use]
pub fn ulid() -> String {
    ulid::Ulid::new().to_string()
}

#[must_use]
pub fn repo(root_commit: &str, name: &str) -> RepoDescriptor {
    RepoDescriptor {
        repo_id: ulid(),
        repo_key: engram_wire::repo_key(root_commit),
        display_name: name.to_owned(),
    }
}

#[must_use]
pub fn intent(repo: &RepoDescriptor, id: &str, title: &str, at: i64, updated_at: i64) -> Event {
    Event {
        id: id.to_owned(),
        repo_id: repo.repo_id.clone(),
        occurred_at: at,
        data: EventData::Intent(IntentData {
            title: Some(title.to_owned()),
            body: Some(format!("body of {title}")),
            body_truncated: false,
            prompt_withheld: false,
            source: IntentSource::Mcp,
            status: IntentStatus::Open,
            outcome: None,
            confidence: 100,
            adapter: None,
            agent: Some("claude".into()),
            model: None,
            started_at: at,
            ended_at: None,
            updated_at,
            before_snapshot_id: None,
        }),
    }
}

#[must_use]
pub fn burst(
    repo: &RepoDescriptor,
    id: &str,
    intent_id: Option<&str>,
    attribution: Attribution,
    at: i64,
) -> Event {
    Event {
        id: id.to_owned(),
        repo_id: repo.repo_id.clone(),
        occurred_at: at,
        data: EventData::Burst(BurstData {
            intent_id: intent_id.map(str::to_owned),
            snapshot_id: None,
            before_snapshot_id: None,
            attribution,
            attribution_confidence: 50,
            close_reason: None,
            opened_at: at,
            closed_at: Some(at),
            file_change_count: 1,
            event_count: 1,
            files: vec![FileEntry {
                path: "src/lib.rs".into(),
                change_kind: engram_wire::ChangeKind::Modify,
                origin: engram_wire::Origin::FsWrite,
                tracked: true,
            }],
            files_truncated: false,
        }),
    }
}

/// A checkpoint snapshot (a timeline row), optionally linked to an intent.
#[must_use]
pub fn checkpoint(repo: &RepoDescriptor, id: &str, intent_id: Option<&str>, at: i64) -> Event {
    Event {
        id: id.to_owned(),
        repo_id: repo.repo_id.clone(),
        occurred_at: at,
        data: EventData::Snapshot(engram_wire::SnapshotData {
            snapshot_kind: engram_wire::SnapshotKind::Checkpoint,
            fidelity: engram_wire::Fidelity::Full,
            file_count: 12,
            omission_count: 0,
            capture_ms: Some(3),
            created_at: at,
            intent_id: intent_id.map(str::to_owned),
            label: Some("before refactor".into()),
            label_withheld: false,
        }),
    }
}

/// An applied restore with a blast radius, optionally linked to an intent.
#[must_use]
pub fn restore(
    repo: &RepoDescriptor,
    id: &str,
    op: engram_wire::RestoreOp,
    intent_id: Option<&str>,
    at: i64,
) -> Event {
    Event {
        id: id.to_owned(),
        repo_id: repo.repo_id.clone(),
        occurred_at: at,
        data: EventData::Restore(engram_wire::RestoreData {
            op,
            scope: engram_wire::RestoreScope::Paths,
            requested_by: engram_wire::RestoreRequester::Cli,
            state: engram_wire::RestoreState::Applied,
            target_snapshot_id: None,
            pre_restore_snapshot_id: None,
            undoes_restore_id: None,
            intent_id: intent_id.map(str::to_owned),
            ops_total: 2,
            ops_applied: 2,
            started_at: at,
            finished_at: Some(at),
            paths: vec!["src/lib.rs".into(), "src/main.rs".into()],
            paths_truncated: false,
            blast_radius: vec![engram_wire::BlastEntry {
                path: "src/api.rs".into(),
                basis: engram_wire::BlastBasis::Import,
                risk: engram_wire::BlastRisk::High,
            }],
            blast_truncated: false,
            blast_computed_at: Some(at),
            blast_unavailable: false,
        }),
    }
}

/// A hotspots view summary whose first row has `churn_commits` set to `churn` and an
/// unmeasured `fix_commits`.
#[must_use]
pub fn view_summary(repo: &RepoDescriptor, id: &str, at: i64, churn: u32) -> Event {
    Event {
        id: id.to_owned(),
        repo_id: repo.repo_id.clone(),
        occurred_at: at,
        data: EventData::ViewSummary(engram_wire::ViewSummaryData {
            computed_at: at,
            window_days: 90,
            history_measured: true,
            rows: vec![engram_wire::HotspotRow {
                path: "src/hot.rs".into(),
                churn_commits: Some(churn),
                dependents: Some(4),
                cochange_fanout: Some(2),
                engram_bursts: Some(1),
                fix_commits: None,
                rank: Some(f64::from(churn) * 8.0),
                score: Some(70),
            }],
            rows_truncated: false,
        }),
    }
}

#[must_use]
pub fn batch(repos: Vec<RepoDescriptor>, events: Vec<Event>) -> Batch {
    Batch {
        wire_version: WIRE_VERSION,
        client_version: "0.1.0".into(),
        batch_id: ulid(),
        repos,
        events,
        gaps: vec![],
    }
}

/// Push `b` with `token`.
pub async fn push(s: &TestServer, token: &str, b: &Batch) -> Resp {
    s.machine()
        .post(
            "/api/v1/sync/push",
            Some(token),
            &serde_json::to_string(b).unwrap(),
        )
        .await
}

/// `(kind, id) -> status` of a push answer.
#[must_use]
pub fn acks(r: &Resp) -> Vec<(String, String, String, Option<String>)> {
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["acks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["kind"].as_str().unwrap().to_owned(),
                a["id"].as_str().unwrap().to_owned(),
                a["status"].as_str().unwrap().to_owned(),
                a["reason"].as_str().map(str::to_owned),
            )
        })
        .collect()
}
