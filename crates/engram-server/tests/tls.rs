//! AC-36: the server serves HTTPS with a generated certificate; a non-loopback bind without
//! TLS refuses to start; a group-readable config refuses to start. Plus the security
//! headers on every response and the HTTP pipeline's own refusals.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use common::{Options, TestServer};

fn write_private(path: &std::path::Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn https_with_a_generated_certificate_and_hsts() {
    let dir = tempfile::tempdir().unwrap();
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    std::fs::write(&cert, ck.cert.pem()).unwrap();
    write_private(&key, &ck.signing_key.serialize_pem());

    let s = TestServer::start_with(Options {
        tls: Some((cert.clone(), key.clone())),
        ..Options::default()
    })
    .await;
    let root = reqwest::Certificate::from_pem(ck.cert.pem().as_bytes()).unwrap();
    let https = reqwest::Client::builder()
        .add_root_certificate(root)
        .resolve("localhost", s.addr())
        .build()
        .unwrap();
    let r = https.get(s.url("/healthz")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["strict-transport-security"], "max-age=31536000");
    assert_eq!(r.text().await.unwrap(), r#"{"ok":true}"#);

    // The login page is a browser route; HTTP/2 is offered by ALPN and works too.
    let h2 = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(ck.cert.pem().as_bytes()).unwrap())
        .resolve("localhost", s.addr())
        .build()
        .unwrap();
    let r = h2.get(s.url("/login")).send().await.unwrap();
    assert_eq!(r.status(), 200);

    // Plain HTTP to the TLS port gets nothing useful.
    let plain = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{}/healthz", s.port))
        .send()
        .await;
    assert!(plain.is_err() || plain.unwrap().status() != 200);

    // An untrusted certificate is refused by a normal client.
    let strict = reqwest::Client::builder()
        .resolve("localhost", s.addr())
        .build()
        .unwrap();
    assert!(strict.get(s.url("/healthz")).send().await.is_err());
}

#[test]
fn a_tls_key_readable_by_others_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    std::fs::write(&cert, ck.cert.pem()).unwrap();
    std::fs::write(&key, ck.signing_key.serialize_pem()).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let e = engram_server::http::tls::acceptor(&engram_server::config::Tls {
        cert,
        key: key.clone(),
    })
    .err()
    .expect("refused");
    assert_eq!(e, format!("{} is mode 0644; run chmod 600", key.display()));
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_engram-server"))
}

/// The binary refuses before touching anything (no database is needed: the refusal comes first).
#[test]
fn the_binary_refuses_a_non_loopback_listen_without_tls_and_a_group_readable_config() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("server.toml");
    write_private(
        &cfg,
        "listen = \"0.0.0.0:18480\"\npublic_url = \"http://localhost:18480\"\n[database]\nhost = \"127.0.0.1\"\nport = 1\n",
    );
    let out = bin()
        .args(["serve", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).trim(),
        "engram-server: refusing to listen on 0.0.0.0:18480 without TLS"
    );

    write_private(&cfg, "public_url = \"http://localhost:18480\"\n");
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o640)).unwrap();
    for cmd in ["serve", "check-config", "migrate"] {
        let out = bin().args([cmd, "--config"]).arg(&cfg).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{cmd}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr).trim(),
            format!(
                "engram-server: {} is mode 0640; run chmod 600",
                cfg.display()
            ),
            "{cmd}"
        );
    }
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
    let out = bin()
        .args(["check-config", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("ok (listen 127.0.0.1:8480"));

    let out = bin()
        .args(["serve", "--listen", "0.0.0.0:1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let out = bin().arg("install").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[tokio::test]
#[ignore = "needs ENGRAM_TEST_DATABASE_URL (a real Postgres)"]
async fn every_response_carries_the_security_headers_and_the_pipeline_refusals() {
    let s = TestServer::start("").await;
    let mut b = s.browser();
    for path in ["/login", "/healthz", "/nope", "/api/v1/ui/me"] {
        let r = b.get(path).await;
        assert_eq!(
            r.header("content-security-policy").as_deref(),
            Some(engram_server::http::middleware::CSP),
            "{path}"
        );
        assert_eq!(
            r.header("x-content-type-options").as_deref(),
            Some("nosniff"),
            "{path}"
        );
        assert_eq!(
            r.header("referrer-policy").as_deref(),
            Some("no-referrer"),
            "{path}"
        );
        assert_eq!(
            r.header("x-frame-options").as_deref(),
            Some("DENY"),
            "{path}"
        );
        assert!(r.header("x-request-id").is_some(), "{path}");
        assert!(
            r.header("strict-transport-security").is_none(),
            "no HSTS without TLS"
        );
    }
    assert_eq!(
        b.get("/api/v1/ui/me")
            .await
            .header("cache-control")
            .as_deref(),
        Some("no-store")
    );
    assert_eq!(b.get("/nope").await.status, 404);

    // Host check on browser routes (DNS rebinding); machine routes skip it.
    let raw = common::client(s.port);
    let r = raw
        .get(format!("http://127.0.0.1:{}/login", s.port))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = raw
        .get(s.url("/login"))
        .header("host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = raw
        .get(format!("http://127.0.0.1:{}/healthz", s.port))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Body cap and content type.
    let m = s.machine();
    let big = vec![b'x'; 1024 * 1024 + 1];
    let r = m
        .post_bytes("/api/v1/device/authorize", None, big, "application/json")
        .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["error"], "body_too_large");
    let r = m
        .post_bytes(
            "/api/v1/device/authorize",
            None,
            b"device_name=x".to_vec(),
            "application/x-www-form-urlencoded",
        )
        .await;
    assert_eq!(r.status, 415);
}
