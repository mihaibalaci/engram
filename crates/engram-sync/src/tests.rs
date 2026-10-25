//! Transport tests against real listeners on 127.0.0.1: TLS with a test CA (AC-21), no
//! redirect following, the push classification table, and the thread guard.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use engram_wire::{
    AckStatus, Batch, ErrorBody, Event, EventData, EventKind, EventRef, IntentData, IntentSource,
    IntentStatus, PushResponse, RepoDescriptor, Scope, WIRE_VERSION,
};

use super::*;
use crate::push::{Outcome, Probe, classify, classify_probe};

fn token() -> Token {
    Token::parse(&format!("engd_{}", "ab".repeat(32))).unwrap()
}

/// Read one HTTP request (headers and a Content-Length body) and return its head.
fn read_request(stream: &mut impl Read) -> String {
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    let mut len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
        head.push_str(&line);
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0; len];
    let _ = reader.read_exact(&mut body);
    head
}

fn respond(stream: &mut impl Write, status: &str, extra: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.flush();
}

/// A plain-HTTP listener that answers every request with `status`/`extra`/`body` and
/// reports each request head on the channel.
fn http_listener(
    status: &'static str,
    extra: &'static str,
    body: &'static str,
) -> (u16, std::sync::mpsc::Receiver<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { break };
            let head = read_request(&mut s);
            let _ = tx.send(head);
            respond(&mut s, status, extra, body);
        }
    });
    (port, rx)
}

struct Tls {
    port: u16,
    ca_pem: String,
}

/// A TLS listener whose certificate (for 127.0.0.1 and localhost) is signed by a fresh test
/// CA, answering `200 {"device_id":"1","device_name":"d","identity":"i"}`.
fn tls_listener() -> Tls {
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["127.0.0.1".to_owned(), "localhost".to_owned()])
        .unwrap()
        .signed_by(&leaf_key, &ca)
        .unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )
        .unwrap();
    let config = Arc::new(config);
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(s) = s else { break };
            let config = config.clone();
            std::thread::spawn(move || {
                let conn = rustls::ServerConnection::new(config).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, s);
                let _ = read_request(&mut tls);
                respond(
                    &mut tls,
                    "200 OK",
                    "",
                    r#"{"device_id":"1","device_name":"d","identity":"github:octocat"}"#,
                );
                tls.conn.send_close_notify();
                let _ = tls.flush();
            });
        }
    });
    Tls {
        port,
        ca_pem: ca.pem(),
    }
}

fn client(url: &str, ca: Option<&Path>) -> Client {
    Client::new(&parse_server_url(url).unwrap(), ca, "0.1.0").unwrap()
}

#[test]
fn a_server_signed_by_the_configured_ca_is_trusted() {
    let tls = tls_listener();
    let dir = std::env::temp_dir().join(format!("engram-sync-ca-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bundle = dir.join("ca.pem");
    std::fs::write(&bundle, &tls.ca_pem).unwrap();
    let c = client(&format!("https://127.0.0.1:{}", tls.port), Some(&bundle));
    match push::probe(&c, &token()) {
        Probe::Ok(s) => assert_eq!(s.identity, "github:octocat"),
        other => panic!("expected the probe to succeed, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_certificate_from_an_unknown_ca_is_refused() {
    let tls = tls_listener();
    // The webpki roots do not include the test CA.
    let c = client(&format!("https://127.0.0.1:{}", tls.port), None);
    let err = c.get("/api/v1/sync/status", &token()).unwrap_err();
    assert!(
        err.0.contains("TLS") || err.0.contains("certificate"),
        "{err}"
    );
    // Nor does a bundle holding some other CA.
    let other = tls_listener();
    let dir = std::env::temp_dir().join(format!("engram-sync-ca2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bundle = dir.join("other.pem");
    std::fs::write(&bundle, &other.ca_pem).unwrap();
    let c = client(&format!("https://127.0.0.1:{}", tls.port), Some(&bundle));
    assert!(c.get("/api/v1/sync/status", &token()).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unreadable_or_empty_bundle_is_an_error_not_a_fallback() {
    let server = parse_server_url("https://127.0.0.1:1").unwrap();
    assert!(Client::new(&server, Some(Path::new("/nonexistent/ca.pem")), "0").is_err());
    let dir = std::env::temp_dir().join(format!("engram-sync-ca3-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let empty = dir.join("empty.pem");
    std::fs::write(&empty, "").unwrap();
    let e = Client::new(&server, Some(&empty), "0").unwrap_err();
    assert!(e.0.contains("no certificate"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_redirect_is_never_followed_and_the_token_goes_nowhere_else() {
    let (target, target_rx) = http_listener("200 OK", "", "{}");
    let location: &'static str = Box::leak(
        format!("location: http://127.0.0.1:{target}/api/v1/sync/push\r\n").into_boxed_str(),
    );
    let (port, rx) = http_listener("302 Found", location, "");
    let c = client(&format!("http://127.0.0.1:{port}"), None);
    let out = push::push(&c, &token(), &batch(1));
    assert!(
        matches!(&out, Outcome::Misconfigured { message } if message.contains("HTTP 302")),
        "{out:?}"
    );
    let head = rx.recv().unwrap();
    assert!(head.starts_with("POST /api/v1/sync/push "), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer engd_")
    );
    assert!(
        target_rx
            .recv_timeout(std::time::Duration::from_millis(300))
            .is_err(),
        "the redirect target was contacted"
    );
}

#[test]
fn a_refused_connection_is_transient() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let c = client(&format!("http://127.0.0.1:{port}"), None);
    assert!(matches!(
        push::push(&c, &token(), &batch(1)),
        Outcome::Transient { .. }
    ));
}

#[test]
fn requests_carry_the_user_agent_and_json_body() {
    let (port, rx) = http_listener("200 OK", "", r#"{"acks":[]}"#);
    let c = client(&format!("http://localhost:{port}"), None);
    assert!(matches!(
        push::push(&c, &token(), &batch(1)),
        Outcome::Acked(_)
    ));
    let head = rx.recv().unwrap().to_ascii_lowercase();
    assert!(head.contains("user-agent: engramd/0.1.0"), "{head}");
    assert!(head.contains("content-type: application/json"), "{head}");
    // No proxy: the request line is origin-form, not absolute-form.
    assert!(
        head.starts_with("post /api/v1/sync/push http/1.1"),
        "{head}"
    );
}

// --- classification ---------------------------------------------------------------

fn event(i: usize) -> Event {
    Event {
        id: format!("01J00000000000000000000{i:03}"),
        repo_id: "01J0000000000000000000REPO".into(),
        occurred_at: 1_790_000_000_000_000,
        data: EventData::Intent(IntentData {
            title: None,
            body: None,
            body_truncated: false,
            prompt_withheld: true,
            source: IntentSource::Mcp,
            status: IntentStatus::Open,
            outcome: None,
            confidence: 100,
            adapter: None,
            agent: None,
            model: None,
            started_at: 1_790_000_000_000_000,
            ended_at: None,
            updated_at: 1_790_000_000_000_000,
            before_snapshot_id: None,
        }),
    }
}

fn batch(n: usize) -> Batch {
    Batch {
        wire_version: WIRE_VERSION,
        client_version: "0.1.0".into(),
        batch_id: "01J00000000000000000000000".into(),
        repos: vec![RepoDescriptor {
            repo_id: "01J0000000000000000000REPO".into(),
            repo_key: "a".repeat(43),
            display_name: "r".into(),
        }],
        events: (0..n).map(event).collect(),
        gaps: vec![],
    }
}

fn reply(status: u16, body: &str) -> Reply {
    Reply {
        status,
        retry_after: None,
        body: body.to_owned(),
    }
}

fn error_body(reason: &str, scope: Scope, event: Option<EventRef>) -> String {
    serde_json::to_string(&ErrorBody {
        error: "invalid_batch".into(),
        reason: reason.into(),
        scope,
        event,
    })
    .unwrap()
}

fn named(i: usize) -> EventRef {
    EventRef {
        kind: EventKind::Intent,
        id: event(i).id,
    }
}

#[test]
fn every_row_of_the_classification_table() {
    let b3 = batch(3);
    let b1 = batch(1);

    let acks = serde_json::to_string(&PushResponse {
        acks: vec![engram_wire::Ack {
            kind: EventKind::Intent,
            id: event(0).id,
            status: AckStatus::Rejected,
            reason: Some("bad\u{1b}[2J".into()),
        }],
        retry_after_secs: None,
    })
    .unwrap();
    let Outcome::Acked(r) = classify(&reply(200, &acks), &b3) else {
        panic!("acked expected");
    };
    assert_eq!(
        r.acks[0].reason.as_deref(),
        Some("bad?[2J"),
        "reasons are sanitised"
    );

    assert_eq!(classify(&reply(401, ""), &b3), Outcome::DeviceRejected);
    assert_eq!(classify(&reply(403, ""), &b3), Outcome::UserRefused);
    for s in [429, 500, 502, 503] {
        assert!(
            matches!(classify(&reply(s, ""), &b3), Outcome::Transient { .. }),
            "{s}"
        );
    }
    let mut r = reply(503, "");
    r.retry_after = Some(86_400);
    assert_eq!(
        classify(&r, &b3),
        Outcome::Transient {
            retry_after: Some(push::MAX_RETRY_AFTER),
            message: "the server answered HTTP 503; retrying later".into()
        },
        "Retry-After is capped at an hour"
    );

    // Event scope naming an event of this batch: dead-letter that one.
    assert_eq!(
        classify(
            &reply(400, &error_body("bad_time", Scope::Event, Some(named(1)))),
            &b3
        ),
        Outcome::EventRejected {
            event: Some(named(1)),
            reason: "bad_time".into()
        }
    );
    // Event scope naming nothing usable: split (several) or that event (one).
    let foreign = EventRef {
        kind: EventKind::Burst,
        id: event(1).id,
    };
    assert_eq!(
        classify(
            &reply(400, &error_body("bad_enum", Scope::Event, Some(foreign))),
            &b3
        ),
        Outcome::EventRejected {
            event: None,
            reason: "bad_enum".into()
        }
    );
    assert_eq!(
        classify(
            &reply(400, &error_body("bad_enum", Scope::Event, None)),
            &b1
        ),
        Outcome::EventRejected {
            event: Some(named(0)),
            reason: "bad_enum".into()
        }
    );
    // Over the size cap: split several, dead-letter one.
    assert_eq!(
        classify(
            &reply(400, &error_body("body_too_large", Scope::Batch, None)),
            &b3
        ),
        Outcome::TooLarge
    );
    assert_eq!(
        classify(
            &reply(400, &error_body("body_too_large", Scope::Batch, None)),
            &b1
        ),
        Outcome::EventRejected {
            event: Some(named(0)),
            reason: "too_large".into()
        }
    );
    assert_eq!(
        classify(
            &reply(400, &error_body("too_large", Scope::Event, Some(named(2)))),
            &b3
        ),
        Outcome::EventRejected {
            event: Some(named(2)),
            reason: "too_large".into()
        }
    );
    // Batch scope: keep everything, say what to upgrade.
    let Outcome::Misconfigured { message } = classify(
        &reply(400, &error_body("unsupported_version", Scope::Batch, None)),
        &b3,
    ) else {
        panic!("misconfigured expected");
    };
    assert_eq!(
        message,
        "server rejected the batch format (unsupported_version); upgrade engram or the server"
    );
    assert!(matches!(
        classify(&reply(400, "<html>"), &b3),
        Outcome::Misconfigured { .. }
    ));
    for s in [404, 405, 415, 302] {
        assert_eq!(
            classify(&reply(s, ""), &b3),
            Outcome::Misconfigured {
                message: format!("server answered HTTP {s}; check the server URL")
            }
        );
    }
}

#[test]
fn the_probe_resumes_on_200_and_rejects_on_401() {
    assert!(matches!(
        classify_probe(&reply(
            200,
            r#"{"device_id":"1","device_name":"d","identity":"i","x":1}"#
        )),
        Probe::Ok(_)
    ));
    assert_eq!(classify_probe(&reply(401, "")), Probe::DeviceRejected);
    assert!(matches!(classify_probe(&reply(403, "")), Probe::Wait(_)));
    assert!(matches!(classify_probe(&reply(503, "")), Probe::Wait(_)));
}

#[test]
fn tokens_are_validated_and_never_printed() {
    let t = token();
    assert_eq!(format!("{t:?}"), "engd_…(redacted)");
    assert_eq!(format!("{t}"), "engd_…(redacted)");
    for bad in ["engd_", "ghp_abc", &format!("engd_{}", "G".repeat(64))] {
        assert!(Token::parse(bad).is_err(), "{bad}");
    }
}

// --- the thread guard ---------------------------------------------------------------

thread_local! {
    static CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

static REGISTERED: AtomicUsize = AtomicUsize::new(0);

fn counting_guard() {
    CALLS.with(|c| c.set(c.get() + 1));
}

fn calls() -> usize {
    CALLS.with(std::cell::Cell::get)
}

#[test]
fn every_public_function_runs_the_guard_first() {
    if REGISTERED.fetch_add(1, Ordering::SeqCst) == 0 {
        set_thread_guard(counting_guard);
    }
    // Counts are per thread, so concurrent tests do not disturb this one.
    let mut expect = calls();
    let mut check = |what: &str, extra: usize| {
        expect += extra;
        assert!(calls() >= expect, "{what} did not run the guard");
        expect = calls();
    };
    let server = parse_server_url("http://127.0.0.1:9").unwrap();
    check("parse_server_url", 1);
    let _ = Token::parse("x");
    check("Token::parse", 1);
    let _ = backoff::delay(1, std::time::Duration::from_secs(1), 0.5);
    check("backoff::delay", 1);
    let _ = backoff::jitter();
    check("backoff::jitter", 1);
    let _ = device::sanitize("x");
    check("device::sanitize", 1);
    let _ = device::valid_user_code("x");
    check("device::valid_user_code", 1);
    let _ = device::check_verification_uri(&server, "http://127.0.0.1:9/device");
    check("device::check_verification_uri", 1);
    let _ = device::classify_poll(400, "{}");
    check("device::classify_poll", 1);
    let c = Client::new(&server, None, "0").unwrap();
    check("Client::new", 1);
    let _ = c.get("/x", &token());
    check("Client::get", 1);
    let _ = c.post_json("/x", None, b"{}", None);
    check("Client::post_json", 1);
    let _ = device::authorize(&c, "d", "0");
    check("device::authorize", 1);
    let _ = device::poll(&c, "code");
    check("device::poll", 1);
    let _ = push::push(&c, &token(), &batch(1));
    check("push::push", 1);
    let _ = push::classify(&reply(200, "{}"), &batch(1));
    check("push::classify", 1);
    let _ = push::probe(&c, &token());
    check("push::probe", 1);
    let _ = push::classify_probe(&reply(200, "{}"));
    check("push::classify_probe", 1);
    let _ = push::revoke_self(&c, &token());
    check("push::revoke_self", 1);
    let _ = device::validate_authorization(
        &server,
        engram_wire::DeviceAuthorizeResponse {
            device_code: "c".into(),
            user_code: "BCDF-GHJK".into(),
            verification_uri: "http://127.0.0.1:9/device".into(),
            verification_uri_complete: None,
            expires_in: 600,
            interval: 5,
        },
    );
    check("device::validate_authorization", 1);
}
