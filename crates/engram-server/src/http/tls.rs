//! TLS mode (design §7.2, R-SRV-3).
//!
//! rustls with the ring provider, TLS 1.2 and 1.3, ALPN `h2` and `http/1.1`. Each accepted
//! TCP connection gets its own task, which runs the handshake under a 10 s timeout and then
//! the HTTP/1.1 or HTTP/2 connection ALPN chose with the axum router, so a slow or silent
//! client never blocks accept. Silence is bounded at every phase ([`Timeouts`]): the
//! handshake, the wait for the first request, and the idle time between requests. The key
//! file passes the same owner-only check as the config. On shutdown every connection is
//! told to finish gracefully and the loop waits up to 20 s.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tower_service::Service;

use crate::config::{Tls, read_private_bytes};

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub const DRAIN: Duration = Duration::from_secs(20);

/// How long each phase of a connection may sit silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// TCP accepted → TLS handshake done.
    pub handshake: Duration,
    /// Handshake done → the first request's headers arrive (either protocol).
    pub first_request: Duration,
    /// HTTP/1.1: waiting for the next request's headers, so an idle keep-alive connection
    /// is closed too. HTTP/2 uses keep-alive pings of this interval and timeout instead.
    pub idle: Duration,
}

impl Timeouts {
    pub const DEFAULT: Self = Self {
        handshake: HANDSHAKE_TIMEOUT,
        first_request: HANDSHAKE_TIMEOUT,
        idle: Duration::from_secs(30),
    };
}

/// After a failed `accept` (typically EMFILE: out of descriptors) the loop waits this long
/// before the next one, so a full descriptor table does not turn into a busy loop.
pub const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(250);

/// Load the certificate chain and key and build the acceptor.
pub fn acceptor(tls: &Tls) -> Result<TlsAcceptor, String> {
    let cert_pem = std::fs::read(&tls.cert).map_err(|e| format!("{}: {e}", tls.cert.display()))?;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: {e}", tls.cert.display()))?;
    if certs.is_empty() {
        return Err(format!("{}: no certificate found", tls.cert.display()));
    }
    let key_pem = read_private_bytes(&tls.key).map_err(|e| e.0)?;
    let key = PrivateKeyDer::from_pem_slice(&key_pem)
        .map_err(|e| format!("{}: {e}", tls.key.display()))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| format!("TLS: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS certificate and key: {e}"))?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

/// Serve `app` over TLS on `listener` until `shutdown` turns true, then drain.
pub async fn serve(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    app: Router,
    shutdown: watch::Receiver<bool>,
) {
    serve_with(listener, acceptor, app, shutdown, Timeouts::DEFAULT).await;
}

/// [`serve`] with explicit timeouts (tests use short ones).
pub async fn serve_with(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    app: Router,
    mut shutdown: watch::Receiver<bool>,
    timeouts: Timeouts,
) {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accepted = listener.accept() => {
                let (tcp, peer) = match accepted {
                    Ok(x) => x,
                    Err(e) => {
                        tracing::warn!(error = %e, "accept failed; pausing");
                        tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                        continue;
                    }
                };
                tasks.spawn(connection(tcp, peer, acceptor.clone(), app.clone(), shutdown.clone(), timeouts));
                while tasks.try_join_next().is_some() {}
            }
        }
    }
    let drained =
        tokio::time::timeout(DRAIN, async { while tasks.join_next().await.is_some() {} }).await;
    if drained.is_err() {
        tracing::warn!(
            open = tasks.len(),
            "drain timed out; closing the remaining connections"
        );
        tasks.abort_all();
    }
}

async fn connection(
    tcp: tokio::net::TcpStream,
    peer: SocketAddr,
    acceptor: TlsAcceptor,
    app: Router,
    mut shutdown: watch::Receiver<bool>,
    timeouts: Timeouts,
) {
    let stream = match tokio::time::timeout(timeouts.handshake, acceptor.accept(tcp)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            tracing::debug!(%peer, error = %e, "TLS handshake failed");
            return;
        }
        Err(_) => {
            tracing::debug!(%peer, "TLS handshake timed out");
            return;
        }
    };
    // The protocol is the one ALPN chose, so hyper never waits on its own unbounded
    // "which version is this" read of the first bytes.
    let h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
    let first = Arc::new(tokio::sync::Notify::new());
    let seen = first.clone();
    let svc = hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
        seen.notify_one();
        req.extensions_mut().insert(ConnectInfo(peer));
        let mut app = app.clone();
        async move { app.call(req).await }
    });
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(timeouts.idle);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(timeouts.idle)
        .keep_alive_timeout(timeouts.idle);
    let builder = if h2 {
        builder.http2_only()
    } else {
        builder.http1_only()
    };
    let conn = builder.serve_connection(TokioIo::new(stream), svc);
    tokio::pin!(conn);
    // A client that finishes TLS and then sends nothing is dropped after `first_request`.
    let deadline = tokio::time::sleep(timeouts.first_request);
    tokio::pin!(deadline);
    let mut waiting = true;
    loop {
        tokio::select! {
            _ = conn.as_mut() => return,
            () = first.notified(), if waiting => waiting = false,
            () = &mut deadline, if waiting => {
                tracing::debug!(%peer, "no request after the TLS handshake; closing");
                return;
            }
            _ = shutdown.changed() => {
                conn.as_mut().graceful_shutdown();
                let _ = conn.await;
                return;
            }
        }
    }
}
