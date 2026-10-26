//! A std-only stand-in for `engram-server`, for daemon integration tests.
//!
//! It implements the four device routes the laptop calls (`device/authorize`, `device/token`,
//! `sync/push`, `sync/status`, plus `device/revoke-self`) on 127.0.0.1 over plain HTTP (which
//! the client allows only to loopback), answers from a script the test sets, and keeps every
//! push body so a test can inspect exactly what left the laptop. Every push body is also run
//! through `engram_wire::parse_batch`, the server's own validator, so a field outside the wire
//! format fails the push loudly instead of passing unnoticed.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The token the stub issues and expects.
pub const TOKEN: &str = "engd_00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
pub const IDENTITY: &str = "github:stub-user";

/// How `sync/push` answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Push {
    /// `accepted`, or `duplicate` for an event already accepted.
    AckAll,
    /// This status code and an empty JSON body.
    Status(u16),
    /// Close the connection without answering.
    Down,
    /// Read the request and never answer.
    Hang,
    /// A 400 with `scope = "batch"` and this reason.
    BatchError(String),
    /// `rejected` with this reason for these event ids; everything else as `AckAll`.
    Reject(Vec<String>, String),
    /// `body_too_large` for any batch containing this event id; everything else as `AckAll`.
    TooLargeFor(String),
    /// `rejected`/`repo_disabled` for every event of this repository id.
    RepoDisabled(String),
}

#[derive(Debug)]
pub struct State {
    pub push: Push,
    /// `GET /api/v1/sync/status` answers this.
    pub status: u16,
    /// `device/authorize` returns this `verification_uri` instead of the stub's own.
    pub verification_uri: Option<String>,
    /// Every push body, parsed, in arrival order (including ones answered with an error).
    pub pushes: Vec<serde_json::Value>,
    pub raw: Vec<String>,
    /// `(kind, id)` already accepted.
    pub accepted: HashSet<(String, String)>,
    /// Events acknowledged `duplicate`.
    pub duplicates: Vec<(String, String)>,
    pub probes: u32,
    pub revoked: u32,
    /// Every request received, on any route.
    pub requests: u32,
    /// Drop the connection, after recording the batch as accepted, on the next N pushes.
    pub drop_after_accept: u32,
    /// Hold the answer to the next push that carries an event of this kind, until `release`.
    pub hold_kind: Option<String>,
    pub held: u32,
    released: bool,
    /// Bodies `parse_batch` refused, with why.
    pub invalid: Vec<String>,
}

pub struct Stub {
    pub port: u16,
    shared: Arc<(Mutex<State>, Condvar)>,
    stop: Arc<AtomicBool>,
}

impl Stub {
    pub fn start() -> Self {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind stub");
        let port = l.local_addr().unwrap().port();
        l.set_nonblocking(true).unwrap();
        let shared = Arc::new((
            Mutex::new(State {
                push: Push::AckAll,
                status: 200,
                verification_uri: None,
                pushes: Vec::new(),
                raw: Vec::new(),
                accepted: HashSet::new(),
                duplicates: Vec::new(),
                probes: 0,
                revoked: 0,
                requests: 0,
                drop_after_accept: 0,
                hold_kind: None,
                held: 0,
                released: false,
                invalid: Vec::new(),
            }),
            Condvar::new(),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        {
            let shared = shared.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match l.accept() {
                        Ok((s, _)) => {
                            let shared = shared.clone();
                            std::thread::spawn(move || serve(&shared, s, port));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            });
        }
        Self { port, shared, stop }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let mut g = self.shared.0.lock().unwrap();
        let out = f(&mut g);
        self.shared.1.notify_all();
        out
    }

    pub fn set_push(&self, p: Push) {
        self.with(|s| s.push = p);
    }

    pub fn release(&self) {
        self.with(|s| s.released = true);
    }

    /// Every event of every push so far, as `(kind, id, event json)`.
    pub fn events(&self) -> Vec<(String, String, serde_json::Value)> {
        self.with(|s| {
            s.pushes
                .iter()
                .flat_map(|b| b["events"].as_array().cloned().unwrap_or_default())
                .map(|e| {
                    (
                        e["kind"].as_str().unwrap_or("").to_owned(),
                        e["id"].as_str().unwrap_or("").to_owned(),
                        e,
                    )
                })
                .collect()
        })
    }

    pub fn push_count(&self) -> usize {
        self.with(|s| s.pushes.len())
    }

    /// Poll until `ready` holds, up to `secs`.
    pub fn wait(&self, secs: u64, ready: impl Fn(&State) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if self.with(|s| ready(s)) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.release();
    }
}

fn respond(s: &mut TcpStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Status",
    };
    let _ = write!(
        s,
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = s.flush();
}

fn serve(shared: &Arc<(Mutex<State>, Condvar)>, mut s: TcpStream, port: u16) {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(s.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    shared.0.lock().unwrap().requests += 1;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();
    let mut len = 0usize;
    let mut auth = String::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
            break;
        }
        let lower = h.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
        if lower.starts_with("authorization:") {
            auth = h["authorization:".len()..].trim().to_owned();
        }
    }
    let mut body = vec![0; len];
    let _ = reader.read_exact(&mut body);
    let body = String::from_utf8_lossy(&body).into_owned();
    let authed = auth == format!("Bearer {TOKEN}");

    match (method.as_str(), path.as_str()) {
        ("POST", "/api/v1/device/authorize") => {
            let uri = shared.0.lock().unwrap().verification_uri.clone();
            let base = format!("http://127.0.0.1:{port}/device");
            let uri = uri.unwrap_or(base);
            respond(
                &mut s,
                200,
                &serde_json::json!({
                    "device_code": "stub-device-code",
                    "user_code": "BCDF-GHJK",
                    "verification_uri": uri,
                    "verification_uri_complete": format!("{uri}?code=BCDF-GHJK"),
                    "expires_in": 600,
                    "interval": 1,
                })
                .to_string(),
            );
        }
        ("POST", "/api/v1/device/token") => respond(
            &mut s,
            200,
            &serde_json::json!({
                "access_token": TOKEN, "device_id": "7", "identity": IDENTITY,
            })
            .to_string(),
        ),
        ("POST", "/api/v1/device/revoke-self") => {
            shared.0.lock().unwrap().revoked += 1;
            respond(&mut s, 200, "{}");
        }
        ("GET", "/api/v1/sync/status") => {
            let status = {
                let mut g = shared.0.lock().unwrap();
                g.probes += 1;
                g.status
            };
            if status == 200 && authed {
                respond(
                    &mut s,
                    200,
                    &serde_json::json!({"device_id":"7","device_name":"d","identity":IDENTITY})
                        .to_string(),
                );
            } else {
                respond(&mut s, if status == 200 { 401 } else { status }, "{}");
            }
        }
        ("POST", "/api/v1/sync/push") => push(shared, &mut s, &body, authed),
        _ => respond(&mut s, 404, "{}"),
    }
}

fn push(shared: &Arc<(Mutex<State>, Condvar)>, s: &mut TcpStream, body: &str, authed: bool) {
    let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    let mut g = shared.0.lock().unwrap();
    g.raw.push(body.to_owned());
    g.pushes.push(parsed.clone());
    if let Err(e) = engram_wire::parse_batch(body.as_bytes(), now) {
        g.invalid.push(e.to_string());
    }
    if !authed {
        drop(g);
        respond(s, 401, "{}");
        return;
    }
    let carries = |kind: &str| {
        parsed["events"]
            .as_array()
            .is_some_and(|a| a.iter().any(|e| e["kind"] == kind))
    };
    if g.hold_kind.as_deref().is_some_and(carries) {
        g.hold_kind = None;
        g.held += 1;
        g.released = false;
        while !g.released {
            g = shared.1.wait(g).unwrap();
        }
    }
    let events: Vec<(String, String, String)> = parsed["events"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap_or("").to_owned(),
                e["id"].as_str().unwrap_or("").to_owned(),
                e["repo_id"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    if g.drop_after_accept > 0 {
        g.drop_after_accept -= 1;
        for (k, i, _) in &events {
            g.accepted.insert((k.clone(), i.clone()));
        }
        // No answer at all: the laptop never learns these were stored.
        return;
    }
    let mode = g.push.clone();
    let reply = match mode {
        Push::Down => return,
        Push::Hang => {
            drop(g);
            std::thread::sleep(Duration::from_secs(60));
            return;
        }
        Push::Status(code) => {
            drop(g);
            respond(s, code, "{}");
            return;
        }
        Push::BatchError(reason) => {
            drop(g);
            respond(
                s,
                400,
                &serde_json::json!({"error":"invalid_batch","reason":reason,"scope":"batch"})
                    .to_string(),
            );
            return;
        }
        Push::TooLargeFor(id) if events.iter().any(|(_, i, _)| *i == id) => {
            drop(g);
            respond(
                s,
                400,
                &serde_json::json!({"error":"invalid_batch","reason":"body_too_large","scope":"batch"})
                    .to_string(),
            );
            return;
        }
        other => other,
    };
    let mut acks = Vec::new();
    for (k, i, repo) in &events {
        let (status, reason) = match &reply {
            Push::Reject(ids, reason) if ids.contains(i) => ("rejected", Some(reason.clone())),
            Push::RepoDisabled(r) if r == repo => ("rejected", Some("repo_disabled".to_owned())),
            _ => {
                if g.accepted.insert((k.clone(), i.clone())) {
                    ("accepted", None)
                } else {
                    g.duplicates.push((k.clone(), i.clone()));
                    ("duplicate", None)
                }
            }
        };
        let mut a = serde_json::json!({"kind": k, "id": i, "status": status});
        if let Some(r) = reason {
            a["reason"] = r.into();
        }
        acks.push(a);
    }
    drop(g);
    respond(s, 200, &serde_json::json!({ "acks": acks }).to_string());
}
