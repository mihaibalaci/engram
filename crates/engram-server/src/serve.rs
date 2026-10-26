//! `engram-server serve` (design §7.1).
//!
//! Start sequence: load and check the config (the caller) → tracing (stderr,
//! `ENGRAM_SERVER_LOG`, default `info`) → the ring `CryptoProvider` → the pool and the
//! migrations → a `server_start` audit row with a config summary (listen, public URL, TLS
//! on or off, provider ids, build features; no secrets) → bind → serve until SIGTERM or
//! SIGINT → graceful shutdown with a 20 s drain.
//!
//! [`startup`] and [`start`] are split so the integration tests run the same sequence on an
//! injected clock and a port the OS picks.

use std::net::SocketAddr;
use std::time::Duration;

use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::db::audit::{self, Origin, action};
use crate::db::{migrate, provision};
use crate::http::{AppState, build_router, tls};
use crate::{FEATURES, maintenance};

/// The log filter: `spec` (from `ENGRAM_SERVER_LOG`), with the Postgres driver capped at
/// `info`. tokio-postgres logs bound statement parameters at `debug`, and a login flow's
/// insert binds the PKCE verifier, so no setting may turn that on (design §7.8).
#[must_use]
pub fn env_filter(spec: &str) -> EnvFilter {
    let mut f = EnvFilter::try_new(spec).unwrap_or_else(|_| EnvFilter::new("info"));
    for target in [
        "tokio_postgres=info",
        "postgres_protocol=info",
        "deadpool_postgres=info",
    ] {
        if let Ok(d) = target.parse() {
            f = f.add_directive(d);
        }
    }
    f
}

pub fn init_tracing() {
    let spec = std::env::var("ENGRAM_SERVER_LOG").unwrap_or_else(|_| "info".to_owned());
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(env_filter(&spec))
        .try_init();
}

/// Migrations, the `server_start` row and the start-up warnings.
pub async fn startup(st: &AppState) -> Result<(), String> {
    if cfg!(feature = "testing") {
        tracing::error!("built with the testing feature; not for deployment");
    }
    let mut c = st.db.get().await.map_err(|e| format!("database: {e}"))?;
    let version = migrate::run(&mut c, st.now())
        .await
        .map_err(|e| e.to_string())?;
    tracing::info!(version, "database schema ready");
    let cfg = &st.cfg;
    let entry = audit::Entry {
        at: st.now(),
        actor: None,
        action: action::SERVER_START,
        target_type: None,
        target_id: None,
        origin: &Origin::default(),
        detail: json!({
            "version": env!("CARGO_PKG_VERSION"),
            "features": FEATURES,
            "listen": cfg.listen.to_string(),
            "public_url": cfg.public_url.origin(),
            "tls": cfg.tls.is_some(),
            "providers": cfg.provider_ids(),
        }),
    };
    audit::write(&c, &entry)
        .await
        .map_err(|e| format!("database: {e}"))?;
    if let Some(w) = provision::bootstrap_warning(&c, &cfg.provisioning)
        .await
        .map_err(|e| format!("database: {e}"))?
    {
        tracing::warn!("{w}");
    }
    if cfg.provider_ids().is_empty() {
        tracing::warn!("no sign-in provider is configured; the login page will say so");
    }
    Ok(())
}

/// A server that is accepting connections.
pub struct Running {
    pub addr: SocketAddr,
    shutdown: watch::Sender<bool>,
    handle: JoinHandle<()>,
    maintenance: JoinHandle<()>,
}

impl Running {
    /// Stop accepting, let open requests finish (up to 20 s), stop the maintenance task.
    pub async fn stop(self) {
        let _ = self.shutdown.send(true);
        self.maintenance.abort();
        let mut handle = self.handle;
        if tokio::time::timeout(tls::DRAIN + Duration::from_secs(1), &mut handle)
            .await
            .is_err()
        {
            tracing::warn!("drain timed out");
            handle.abort();
        }
    }
}

/// Bind `cfg.listen` and serve (plain on loopback, TLS when `[tls]` is set).
pub async fn start(st: AppState) -> Result<Running, String> {
    let listen = st.cfg.listen;
    let acceptor = match &st.cfg.tls {
        Some(t) => Some(tls::acceptor(t)?),
        None => None,
    };
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let (tx, rx) = watch::channel(false);
    let app = build_router(st.clone());
    let handle = match acceptor {
        Some(acceptor) => tokio::spawn(tls::serve(listener, acceptor, app, rx)),
        None => tokio::spawn(async move {
            let mut rx = rx;
            let server = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = rx.changed().await;
            });
            if let Err(e) = server.await {
                tracing::error!(error = %e, "server stopped");
            }
        }),
    };
    let maintenance = maintenance::spawn(st.clone());
    tracing::info!(%addr, tls = st.tls(), public_url = st.cfg.public_url.origin(), "listening");
    Ok(Running {
        addr,
        shutdown: tx,
        handle,
        maintenance,
    })
}

async fn shutdown_signal() {
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch SIGTERM");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))
}

/// `serve`: run until SIGTERM or SIGINT.
pub fn run(cfg: Config) -> Result<(), String> {
    init_tracing();
    let _ = rustls::crypto::ring::default_provider().install_default();
    runtime()?.block_on(async {
        let pool = crate::db::pool(&cfg.database).map_err(|e| e.to_string())?;
        let st = AppState::new(cfg, pool)?;
        startup(&st).await?;
        let running = start(st).await?;
        shutdown_signal().await;
        tracing::info!("shutting down");
        running.stop().await;
        Ok(())
    })
}

/// `migrate`: apply pending migrations and report the version.
pub fn migrate_only(cfg: &Config) -> Result<i32, String> {
    init_tracing();
    runtime()?.block_on(async {
        let pool = crate::db::pool(&cfg.database).map_err(|e| e.to_string())?;
        let mut c = pool.get().await.map_err(|e| format!("database: {e}"))?;
        migrate::run(&mut c, engram_core::Micros::now().0)
            .await
            .map_err(|e| e.to_string())
    })
}
