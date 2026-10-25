//! Loopback HTTP server for the web UI.
//!
//! # Threat model, because this API can rewrite your files
//!
//! `POST /api/restore` overwrites and deletes files in a working tree, and `GET /api/intent/:id`
//! returns prompt text. That makes this the most dangerous surface in the product, and it gets
//! three independent defences rather than one:
//!
//! 1. **Bound to 127.0.0.1.** Never a wildcard address. Remote access is an SSH tunnel, which
//!    keeps authentication where it belongs — with sshd — instead of reinventing it here.
//! 2. **A bearer token**, 256 bits from the system CSPRNG, generated per daemon start and written
//!    `0600` into the state directory. Loopback is not an authorisation boundary: every process on
//!    the machine can reach it, and so can any web page you happen to be visiting.
//! 3. **Origin and Host validation.** A page on the internet cannot read the token, but without an
//!    origin check it could still *send* requests to `127.0.0.1` and, with a DNS rebinding attack,
//!    make the browser treat its own domain as ours. Requests carrying a foreign `Origin` are
//!    refused outright, and `Host` must be a loopback name.
//!
//! # Why a hand-written server
//!
//! Everything below this layer is synchronous threads, so adding `axum` would mean adding Tokio to
//! a process that has no other use for it. The surface is eight routes serving one page and some
//! JSON to a single user on loopback. That is a case for 200 lines of `std`, not a framework — and
//! it keeps the dependency count of the one network-facing component at zero.
//!
//! The tradeoff is explicit: this parses only what it needs and is not a general-purpose server.
//! It must never be exposed beyond loopback, which defence 1 enforces.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use engram_rpc::Call;

use crate::engine::Engine;

/// The single-page app, embedded so a release is two binaries and nothing else.
const UI_HTML: &str = include_str!("../ui/index.html");

/// The hand-written sibling assets, embedded for the same reason the page is.
///
/// An **exact-match compile-time list**, not a path join: there is no filesystem access here, so
/// `/ui/../../etc/passwd` is simply not an entry and falls through to the existing 404. Each entry
/// carries its own content type, because `nosniff` means a stylesheet served as JSON does not
/// load.
const ASSETS: &[(&str, &str, &str)] = &[
    (
        "/ui/app.css",
        "text/css; charset=utf-8",
        include_str!("../ui/app.css"),
    ),
    (
        "/ui/common.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/common.js"),
    ),
    (
        "/ui/view-architecture.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/view-architecture.js"),
    ),
    (
        "/ui/view-health.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/view-health.js"),
    ),
    (
        "/ui/view-graph.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/view-graph.js"),
    ),
];

/// Where the token lives, relative to the state directory.
pub const TOKEN_NAME: &str = "ui.token";

/// Generate a token and write it `0600`.
pub fn issue_token(state_dir: &std::path::Path) -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();

    let path = state_dir.join(TOKEN_NAME);
    std::fs::write(&path, &token)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(token)
}

/// Start the UI server on a loopback port.
///
/// Returns the bound address. Port 0 asks the OS for a free one, which avoids collisions with
/// whatever else a developer is running.
pub fn start(engine: Arc<Engine>, token: String, port: u16) -> std::io::Result<SocketAddr> {
    // Loopback, always. There is no configuration option for a wildcard address, because the
    // correct way to reach this from another machine is an SSH tunnel.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    let addr = listener.local_addr()?;

    std::thread::Builder::new()
        .name("engram-http".into())
        .spawn(move || {
            for stream in listener.incoming() {
                if engine.shutdown.load(Ordering::SeqCst) {
                    return;
                }
                match stream {
                    Ok(stream) => {
                        let engine = engine.clone();
                        let token = token.clone();
                        // One thread per request, and `Connection: close` on every response. A
                        // single-user UI makes a handful of requests per interaction.
                        let _ = std::thread::Builder::new()
                            .name("engram-http-conn".into())
                            .spawn(move || {
                                if let Err(e) = handle(&engine, &token, stream) {
                                    tracing::debug!(%e, "ui request failed");
                                }
                            });
                    }
                    Err(e) => tracing::debug!(%e, "ui accept failed"),
                }
            }
        })?;

    Ok(addr)
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: String,
}

fn handle(engine: &Arc<Engine>, token: &str, stream: TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
    let mut writer = stream.try_clone()?;
    let request = match read_request(&stream) {
        Ok(r) => r,
        Err(_) => return respond(&mut writer, 400, "text/plain", b"bad request"),
    };

    // Defence 3, before anything else touches the engine.
    if let Err(reason) = check_origin(&request) {
        tracing::warn!(reason, path = %request.path, "refused a UI request");
        return respond(&mut writer, 403, "text/plain", reason.as_bytes());
    }

    // The page itself is served unauthenticated only when the token is supplied in the query, so
    // one click on the printed URL works. Everything else demands the header.
    if request.path == "/" || request.path == "/index.html" {
        if request.query.get("token").map(String::as_str) != Some(token) {
            return respond(
                &mut writer,
                401,
                "text/plain",
                b"missing or wrong token. Run `engram ui` to get the URL.",
            );
        }
        return respond(
            &mut writer,
            200,
            "text/html; charset=utf-8",
            UI_HTML.as_bytes(),
        );
    }

    // The sibling assets, gated exactly as the page above is and for the same reason: a
    // `<script src>` cannot send an `Authorization` header, so the token travels in the query the
    // page already holds. This sits here rather than in `route()`, which has neither the writer
    // nor the token in scope and whose answers are all served as `application/json`.
    if let Some((status, content_type, body)) = asset_reply(&request, token) {
        return respond(&mut writer, status, content_type, body);
    }

    if !authorised(&request, token) {
        return respond(
            &mut writer,
            401,
            "application/json",
            br#"{"error":"unauthorised"}"#,
        );
    }

    let (status, body) = route(engine, &request);
    respond(&mut writer, status, "application/json", body.as_bytes())
}

/// The answer for a `/ui/<asset>` request, or `None` when this is not one.
///
/// A function rather than an inline block in [`handle`] for one reason: `handle` needs a socket,
/// so a branch inside it could only be tested by standing up a server, while this can be driven
/// directly. Its position in `handle` is unchanged — below `check_origin`, above `authorised` —
/// which is what gives an asset the same gating as the page.
///
/// `None` means "not an asset": an unknown `/ui/...` path, or any method other than `GET`, falls
/// through to the existing route table and its `no such endpoint` 404. Because the match is exact
/// and against a compile-time list, there is no filesystem access here and therefore no traversal
/// to defend against — `/ui/../../etc/passwd` is simply not an entry.
fn asset_reply(request: &Request, token: &str) -> Option<(u16, &'static str, &'static [u8])> {
    if request.method != "GET" {
        return None;
    }
    let &(_, content_type, body) = ASSETS.iter().find(|(p, _, _)| *p == request.path)?;
    if !request
        .query
        .get("token")
        .is_some_and(|t| constant_time_eq(t.as_bytes(), token.as_bytes()))
    {
        return Some((
            401,
            "text/plain",
            b"missing or wrong token. Run `engram ui` to get the URL.".as_slice(),
        ));
    }
    Some((200, content_type, body.as_bytes()))
}

/// Bearer token in the `Authorization` header, compared without early exit.
fn authorised(request: &Request, token: &str) -> bool {
    let Some(header) = request.headers.get("authorization") else {
        return false;
    };
    let Some(supplied) = header.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(supplied.trim().as_bytes(), token.as_bytes())
}

/// Length-independent, content-independent comparison.
///
/// The token is unguessable and this is loopback, so a timing oracle is a remote prospect; it costs
/// four lines to not have to reason about it.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Reject anything that did not originate from this page.
fn check_origin(request: &Request) -> Result<(), String> {
    // A same-origin fetch from our own page sends no Origin for GET, and our own origin for POST.
    if let Some(origin) = request.headers.get("origin")
        && !is_loopback_origin(origin)
    {
        return Err(format!("refusing a cross-origin request from {origin}"));
    }
    // DNS rebinding: the browser resolves attacker.example to 127.0.0.1 and sends Host:
    // attacker.example. Requiring a loopback Host defeats it.
    match request.headers.get("host") {
        Some(host) if is_loopback_host(host) => Ok(()),
        Some(host) => Err(format!(
            "refusing a request for host {host}: this server only answers to localhost"
        )),
        None => Err("missing Host header".into()),
    }
}

fn is_loopback_origin(origin: &str) -> bool {
    let without_scheme = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .unwrap_or(origin);
    is_loopback_host(without_scheme)
}

fn is_loopback_host(host: &str) -> bool {
    // An IPv6 host is bracketed — `[::1]:7878` — so splitting on the first colon yields "[".
    // Getting this wrong fails closed (the request is refused), but it would refuse legitimate
    // IPv6 traffic, so it is worth parsing properly.
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host.split(':').next().unwrap_or(host)
    };
    matches!(name, "localhost" | "127.0.0.1" | "::1")
}

fn route(engine: &Arc<Engine>, request: &Request) -> (u16, String) {
    let call = match call_of(request) {
        Ok(call) => call,
        Err(response) => return response,
    };

    // Belt and braces: the route table above never builds a destructive call, and this
    // makes that a checked property rather than a reading of the code.
    if call.is_destructive() {
        return (
            403,
            error_json(
                "this operation deletes recorded history and is not available over the web UI; \
                 run it from a terminal",
            ),
        );
    }

    let mutating = call.is_mutating();
    match engine.dispatch(call) {
        Ok(response) => {
            if mutating {
                tracing::info!(path = %request.path, "ui mutating call");
            }
            match serde_json::to_string(&response) {
                Ok(json) => (200, json),
                Err(e) => (500, error_json(&e.to_string())),
            }
        }
        Err(e) => {
            let status = match e.kind {
                engram_rpc::ErrorKind::NotFound => 404,
                engram_rpc::ErrorKind::InvalidArgument => 400,
                engram_rpc::ErrorKind::Refused => 409,
                engram_rpc::ErrorKind::Internal => 500,
            };
            (status, error_json(&e.message))
        }
    }
}

/// The route table: `(method, path)` to a [`Call`], and nothing else.
///
/// No validation, no analysis, no branching beyond pulling query parameters out as strings. An
/// unknown `scope`, `level` or `dimension` is passed through as it arrived and rejected in the
/// Engine method, which is what keeps the error message identical for an HTTP caller and a
/// terminal — and keeps this function testable without a daemon.
fn call_of(request: &Request) -> Result<Call, (u16, String)> {
    let num = |key: &str| request.query.get(key).and_then(|v| v.parse::<u32>().ok());
    let repo = request.query.get("repo").cloned();
    let q = |key: &str| request.query.get(key).cloned();

    let call = match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/status") => Call::RepoStatus { path: repo },
        ("GET", "/api/doctor") => Call::DoctorRun { path: repo },
        ("GET", "/api/intents") => Call::IntentList {
            path: repo,
            limit: num("limit"),
            cursor: request.query.get("cursor").cloned(),
        },
        ("GET", "/api/snapshots") => Call::SnapshotList {
            path: repo,
            limit: num("limit"),
        },
        ("GET", path) if path.starts_with("/api/intent/") => Call::IntentGet {
            id: path.trim_start_matches("/api/intent/").to_owned(),
        },
        ("GET", path) if path.starts_with("/api/diff/") => Call::SnapshotDiff {
            path: repo,
            id: path.trim_start_matches("/api/diff/").to_owned(),
            vs: request.query.get("vs").cloned(),
            path_filter: request.query.get("path").cloned(),
            stat: request.query.get("stat").is_some_and(|v| v == "1"),
        },
        // Reporting, so it must not consume a delivery: the page polls, and an agent's
        // three chances to hear about a restore are not the dashboard's to spend.
        ("GET", "/api/notices") => Call::NoticeList {
            path: repo,
            consume: false,
        },
        ("POST", "/api/notices/ack") => match string_list(&request.body, "ids") {
            Ok(ids) => Call::NoticeAck { ids },
            Err(e) => return Err((400, error_json(&e))),
        },

        // The three views. Six `GET`s, each a one-line mapping. There is no `lines` parameter:
        // line-level churn is not implemented, so there is nothing to gate and no budget hole
        // to defend.
        ("GET", "/api/arch/map") => Call::ArchMap {
            path: repo,
            scope: q("scope"),
            limit: num("limit"),
        },
        ("GET", "/api/arch/coupling") => Call::ArchCoupling {
            path: repo,
            limit: num("limit"),
        },
        ("GET", "/api/arch/deps") => Call::ArchDeps {
            path: repo,
            kind: q("kind"),
            manifest: q("manifest"),
        },
        ("GET", "/api/arch/symbols") => Call::ArchSymbols {
            path: repo,
            kind: q("kind"),
            file: q("file"),
            symbol: q("symbol"),
            limit: num("limit"),
            cursor: q("cursor"),
        },
        ("GET", "/api/health") => Call::HealthReport {
            path: repo,
            dimension: q("dimension"),
            window_days: num("window"),
            lens: q("lens"),
            limit: num("limit"),
        },
        ("GET", "/api/graph") => Call::GraphLevel {
            path: repo,
            level: q("level"),
            focus: q("focus"),
            depth: num("depth"),
            limit: num("limit"),
            cursor: q("cursor"),
        },
        // The one blast-radius computation in the product, reached from the Code Health view's
        // blast tab. `paths` arrives as a unit-separator-joined list because a path may contain
        // a comma, a space or a newline, and the symbols cursor already sets that precedent.
        ("GET", "/api/blast-radius") => Call::BlastRadius {
            path: repo,
            id: q("id"),
            paths: q("paths")
                .map(|v| {
                    v.split('\u{1f}')
                        .filter(|p| !p.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            limit: num("limit"),
        },
        ("GET", "/api/adapters") => Call::AdapterSync { path: repo },
        // Preview only from the browser. A sweep deletes history irreversibly, and a click
        // in a web page is not the deliberate act that should be able to do that — the CLI
        // is. Mirrors the rule that a restore must carry a confirmation.
        ("GET", "/api/gc") => Call::GcRun {
            path: repo,
            dry_run: true,
            keep_days: num("keep_days"),
            thin_days: num("thin_days"),
            max_snapshots: num("max"),
        },
        ("POST", "/api/redo") => Call::RestoreRedo { path: repo },
        ("POST", "/api/pin") => match pin_args(&request.body) {
            Ok((id, pinned)) => Call::SnapshotPin {
                path: repo,
                id,
                pinned,
            },
            Err(e) => return Err((400, error_json(&e))),
        },
        ("POST", "/api/plan") => match restore_args(&request.body) {
            Ok((id, before, paths, _)) => Call::RestorePlan {
                path: repo,
                id,
                before,
                paths,
            },
            Err(e) => return Err((400, error_json(&e))),
        },
        ("POST", "/api/restore") => match restore_args(&request.body) {
            // The UI always shows a plan first, so a restore arriving without `confirm` is either a
            // bug or something driving the API directly. Either way it does not run.
            Ok((_, _, _, false)) => {
                return Err((
                    400,
                    error_json("a restore must be confirmed; the UI shows the plan first"),
                ));
            }
            // Never read a requester from the body: a web-UI restore is the user's, and is
            // recorded as `cli` so a mid-session agent is told about it.
            Ok((id, before, paths, true)) => Call::RestoreApply {
                path: repo,
                id,
                before,
                paths,
                force: false,
                requested_by: None,
            },
            Err(e) => return Err((400, error_json(&e))),
        },
        ("POST", "/api/undo") => Call::RestoreUndo { path: repo },
        _ => return Err((404, error_json("no such endpoint"))),
    };
    Ok(call)
}

fn restore_args(body: &str) -> Result<(String, bool, Vec<String>, bool), String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("malformed body: {e}"))?;
    let id = v
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or("missing id")?
        .to_owned();
    Ok((
        id,
        v.get("before")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        v.get("paths")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        v.get("confirm")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    ))
}

fn pin_args(body: &str) -> Result<(String, bool), String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("malformed body: {e}"))?;
    let id = v
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or("missing id")?
        .to_owned();
    // Defaults to pinning, which is the safe direction: the failure mode of an ambiguous
    // request is keeping a snapshot, not releasing one.
    Ok((
        id,
        v.get("pinned")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
    ))
}

fn string_list(body: &str, key: &str) -> Result<Vec<String>, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("malformed body: {e}"))?;
    Ok(v.get(key)
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default())
}

fn error_json(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Largest request body accepted. The UI sends small JSON; anything larger is not from us.
const MAX_BODY: usize = 64 * 1024;

fn read_request(stream: &TcpStream) -> std::io::Result<Request> {
    let mut reader = BufReader::new(stream);

    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();

    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        let read = reader.read_line(&mut header)?;
        if read == 0 || header.trim_end().is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            // Lower-cased: HTTP header names are case-insensitive and browsers vary.
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
        if headers.len() > 64 {
            return Err(std::io::Error::other("too many headers"));
        }
    }

    let length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(MAX_BODY);
    let mut body = vec![0u8; length];
    if length > 0 {
        reader.read_exact(&mut body)?;
    }

    let (path, query) = split_target(&target);
    Ok(Request {
        method,
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn split_target(target: &str) -> (String, HashMap<String, String>) {
    let (path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let mut query = HashMap::new();
    for pair in raw_query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode(k), percent_decode(v));
    }
    (percent_decode(path), query)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn respond(
    writer: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Internal Server Error",
    };
    // A restrictive CSP because the page is fully self-contained: no external scripts, styles,
    // fonts or images, so nothing legitimate is blocked and an injection has nowhere to reach.
    //
    // `'self'` is added to `script-src` and `style-src` and nowhere else, so the five same-origin
    // assets above load. `'unsafe-inline'` stays because `index.html` still carries the bootstrap
    // script and the timeline's critical styles. Everything else — images, fonts, frames, objects
    // — is still `none` by inheritance from `default-src`.
    let headers = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'self' 'unsafe-inline'; \
         script-src 'self' 'unsafe-inline'; connect-src 'self'\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(headers.as_bytes())?;
    writer.write_all(body)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, target: &str, headers: &[(&str, &str)]) -> Request {
        let (path, query) = split_target(target);
        Request {
            method: method.into(),
            path,
            query,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), (*v).to_owned()))
                .collect(),
            body: String::new(),
        }
    }

    #[test]
    fn a_loopback_host_is_accepted() {
        for host in [
            "localhost:7878",
            "127.0.0.1:7878",
            "localhost",
            "[::1]:7878",
            "[::1]",
        ] {
            let r = request("GET", "/api/status", &[("Host", host)]);
            assert!(check_origin(&r).is_ok(), "{host} should be accepted");
        }
    }

    #[test]
    fn a_non_loopback_address_is_refused_even_though_it_is_an_ip() {
        // 127.0.0.1 is loopback; 127.0.0.1.evil.example and 0.0.0.0 are not. A substring or prefix
        // check would let both through.
        for host in [
            "127.0.0.1.evil.example",
            "0.0.0.0:7878",
            "192.168.1.5:7878",
            "localhost.evil.example",
            "[::2]:7878",
            // Unbracketed IPv6 is malformed in a Host header per RFC 7230. Refusing is both correct
            // and the fail-closed direction.
            "::1",
        ] {
            let r = request("GET", "/api/status", &[("Host", host)]);
            assert!(check_origin(&r).is_err(), "{host} must be refused");
        }
    }

    #[test]
    fn dns_rebinding_is_refused() {
        // The browser resolved attacker.example to 127.0.0.1 and sent its own name as Host. Without
        // this check the page's origin becomes ours and the token is readable from it.
        let r = request("GET", "/api/status", &[("Host", "attacker.example")]);
        let err = check_origin(&r).unwrap_err();
        assert!(err.contains("only answers to localhost"), "{err}");
    }

    #[test]
    fn a_cross_origin_request_is_refused() {
        let r = request(
            "POST",
            "/api/restore",
            &[
                ("Host", "127.0.0.1:7878"),
                ("Origin", "https://evil.example"),
            ],
        );
        assert!(check_origin(&r).unwrap_err().contains("cross-origin"));
    }

    #[test]
    fn a_missing_host_is_refused() {
        assert!(check_origin(&request("GET", "/api/status", &[])).is_err());
    }

    #[test]
    fn the_token_must_match_exactly() {
        let token = "a".repeat(64);
        let with = |value: &str| {
            let mut r = request("GET", "/api/status", &[("Host", "localhost")]);
            r.headers.insert("authorization".into(), value.to_owned());
            r
        };
        assert!(authorised(&with(&format!("Bearer {token}")), &token));
        assert!(!authorised(
            &with(&format!("Bearer {}", "b".repeat(64))),
            &token
        ));
        assert!(!authorised(&with("Bearer "), &token));
        assert!(!authorised(&with(&token), &token), "must be a Bearer token");
        assert!(
            !authorised(&with(&format!("Bearer {token}extra")), &token),
            "a prefix match must not pass"
        );
        assert!(!authorised(&request("GET", "/api/status", &[]), &token));
    }

    #[test]
    fn constant_time_eq_is_correct() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn a_restore_without_confirmation_does_not_run() {
        // Defence in depth: the UI always shows a plan first, so an unconfirmed restore is either a
        // bug or something driving the API directly.
        let (_, _, _, confirm) = restore_args(r#"{"id":"01J"}"#).unwrap();
        assert!(!confirm);
        let (_, _, _, confirm) = restore_args(r#"{"id":"01J","confirm":true}"#).unwrap();
        assert!(confirm);
    }

    #[test]
    fn the_web_ui_restore_is_never_recorded_as_an_agent() {
        // G6. Only the MCP bridge may say a restore was the agent's own. A web-UI restore is the
        // user's, so a body that claims `mcp` must not suppress the agent's notice.
        let mut r = request("POST", "/api/restore", &[("Host", "localhost")]);
        r.body = r#"{"id":"01J","confirm":true,"requested_by":"mcp"}"#.into();
        match call_of(&r) {
            Ok(Call::RestoreApply { requested_by, .. }) => assert_eq!(requested_by, None),
            other => panic!("POST /api/restore must map to RestoreApply: {other:?}"),
        }
    }

    #[test]
    fn restore_args_rejects_a_missing_id() {
        assert!(restore_args(r#"{"before":true}"#).is_err());
        assert!(restore_args("not json").is_err());
    }

    #[test]
    fn query_strings_are_parsed_and_decoded() {
        let (path, query) = split_target("/api/intents?limit=20&repo=%2Fw%2Fmy+repo");
        assert_eq!(path, "/api/intents");
        assert_eq!(query.get("limit").unwrap(), "20");
        assert_eq!(query.get("repo").unwrap(), "/w/my repo");
    }

    /// The page and its five siblings, as `(name, text)`, for the whole-UI assertions below.
    fn ui_files() -> Vec<(&'static str, &'static str)> {
        let mut files = vec![("index.html", UI_HTML)];
        files.extend(ASSETS.iter().map(|&(path, _, body)| (path, body)));
        files
    }

    /// Only the three view assets. The no-polling rule is about these.
    fn view_assets() -> Vec<(&'static str, &'static str)> {
        ASSETS
            .iter()
            .filter(|(p, _, _)| p.starts_with("/ui/view-"))
            .map(|&(path, _, body)| (path, body))
            .collect()
    }

    #[test]
    fn the_embedded_page_is_self_contained() {
        // The CSP forbids every external source, so an external reference would simply be blocked
        // and the page would break in a confusing way. The five sibling assets are same-origin
        // and served from `ASSETS`, so the rule now runs over all six files rather than one.
        //
        // The SVG namespace URI is exempt, and only that one. `createElementNS` requires it
        // verbatim, it is an identifier rather than an address, and nothing fetches it — but it
        // is spelled like a URL, so a blanket substring check trips over it. Stripping exactly
        // this string keeps the check strict about everything else rather than loosening the
        // pattern and letting a real CDN reference through.
        const SVG_NS: &str = "http://www.w3.org/2000/svg";

        for (name, text) in ui_files() {
            let stripped = text.replace(SVG_NS, "");
            for external in ["http://", "https://", "//cdn"] {
                assert!(
                    !stripped.contains(external),
                    "{name} references something external ({external}), which the CSP will block"
                );
            }
        }
        assert!(
            UI_HTML.matches(SVG_NS).count() <= 1,
            "only the one createElementNS call should need the SVG namespace"
        );
        assert!(UI_HTML.contains("<!doctype html>") || UI_HTML.contains("<!DOCTYPE html>"));

        // Every `/ui/...` the page loads is an entry in `ASSETS`. The loader builds its URLs from
        // a bare file name plus the token, so the names are what this checks.
        for name in [
            "app.css",
            "common.js",
            "view-architecture.js",
            "view-health.js",
            "view-graph.js",
        ] {
            assert!(UI_HTML.contains(name), "index.html must load {name}");
            assert!(
                ASSETS.iter().any(|(p, _, _)| *p == format!("/ui/{name}")),
                "/ui/{name} must be in the allow-list"
            );
        }
    }

    #[test]
    fn every_asset_is_served_with_its_own_content_type_when_the_query_token_matches() {
        let token = "a".repeat(64);
        for &(path, content_type, body) in ASSETS {
            let r = request(
                "GET",
                &format!("{path}?token={token}"),
                &[("Host", "127.0.0.1:7878")],
            );
            let (status, served_type, served) = asset_reply(&r, &token).expect("an asset");
            assert_eq!(status, 200, "{path}");
            assert_eq!(served_type, content_type, "{path}");
            assert_eq!(served, body.as_bytes(), "{path}");
            // `nosniff` is on every response, so a stylesheet served as JSON would not load. The
            // content type has to be the asset's own.
            if path.ends_with(".css") {
                assert!(served_type.starts_with("text/css"), "{path}");
            } else {
                assert!(served_type.starts_with("text/javascript"), "{path}");
            }
        }
    }

    #[test]
    fn an_asset_without_the_right_query_token_is_refused() {
        let token = "a".repeat(64);
        for &(path, _, _) in ASSETS {
            for target in [
                path.to_owned(),
                format!("{path}?token="),
                format!("{path}?token={}", "b".repeat(64)),
                format!("{path}?token={token}extra"),
            ] {
                let r = request("GET", &target, &[("Host", "127.0.0.1:7878")]);
                let (status, _, _) = asset_reply(&r, &token).expect("still an asset path");
                assert_eq!(status, 401, "{target} must not be served");
            }
        }
    }

    #[test]
    fn an_asset_request_is_refused_outright_on_a_foreign_origin_or_host() {
        // `asset_reply` sits below `check_origin` in `handle`, so these never reach it.
        let token = "a".repeat(64);
        let path = ASSETS[0].0;
        let foreign = request(
            "GET",
            &format!("{path}?token={token}"),
            &[
                ("Host", "127.0.0.1:7878"),
                ("Origin", "https://evil.example"),
            ],
        );
        assert!(check_origin(&foreign).unwrap_err().contains("cross-origin"));
        let rebound = request(
            "GET",
            &format!("{path}?token={token}"),
            &[("Host", "attacker.example")],
        );
        assert!(
            check_origin(&rebound)
                .unwrap_err()
                .contains("only answers to localhost")
        );
    }

    #[test]
    fn only_get_reaches_an_asset_and_an_unknown_ui_path_is_a_404() {
        let token = "a".repeat(64);
        let path = ASSETS[0].0;
        for method in ["POST", "PUT", "DELETE", "HEAD"] {
            let r = request(
                method,
                &format!("{path}?token={token}"),
                &[("Host", "127.0.0.1:7878")],
            );
            assert!(
                asset_reply(&r, &token).is_none(),
                "{method} must fall through to the route table"
            );
            let (status, body) = call_of(&r).expect_err("and the route table must refuse it");
            assert_eq!(status, 404);
            assert!(body.contains("no such endpoint"), "{body}");
        }

        // Exact match against a compile-time list: there is no path join, so there is no
        // traversal to defend. Both of these are simply not entries.
        for target in [
            "/ui/nope.js",
            "/ui/../../etc/passwd",
            "/ui/",
            "/ui/app.css/",
            "/UI/app.css",
        ] {
            let r = request(
                "GET",
                &format!("{target}?token={token}"),
                &[("Host", "127.0.0.1:7878")],
            );
            assert!(
                asset_reply(&r, &token).is_none(),
                "{target} is not an asset"
            );
            let (status, body) = call_of(&r).expect_err("and is not a route either");
            assert_eq!(status, 404, "{target}");
            assert!(body.contains("no such endpoint"), "{target}: {body}");
        }
    }

    #[test]
    fn the_csp_widens_to_self_and_no_further() {
        // The header is built in `respond`, so the assertion is over this file's own text — the
        // alternative is a socket, and the thing being checked is one string literal.
        let source = include_str!("http.rs");
        let csp = source
            .split_once("Content-Security-Policy: ")
            .expect("the CSP must still be set")
            .1
            .split_once("\\r\\n")
            .expect("and still be one header")
            .0;
        assert!(csp.contains("default-src 'none'"), "{csp}");
        assert!(csp.contains("script-src 'self' 'unsafe-inline'"), "{csp}");
        assert!(csp.contains("style-src 'self' 'unsafe-inline'"), "{csp}");
        assert!(csp.contains("connect-src 'self'"), "{csp}");
        // Nothing else gains a source. Images, fonts, frames and objects stay `none` by
        // inheritance, and `'unsafe-eval'` never appears.
        for forbidden in [
            "img-src",
            "font-src",
            "frame-src",
            "object-src",
            "unsafe-eval",
            "*",
        ] {
            assert!(
                !csp.contains(forbidden),
                "the CSP must not mention {forbidden}: {csp}"
            );
        }
    }

    #[test]
    fn the_bootstrap_contract_holds_between_the_page_and_the_assets() {
        // The seven helpers stay inline in the page, because the page calls `refresh()` at top
        // level: if they moved to an asset, that call would run before the asset loaded and the
        // timeline would be broken on load.
        for helper in [
            "async function api(",
            "const el = (",
            "const svgEl = (",
            "function banner(",
            "const ago = (",
            "const short = (",
            "function blastSvg(",
        ] {
            assert!(
                UI_HTML.contains(helper),
                "index.html must still declare {helper}"
            );
        }
        assert!(
            UI_HTML.contains("\nrefresh();"),
            "index.html must still call refresh() at top level"
        );

        let common = ASSETS
            .iter()
            .find(|(p, _, _)| *p == "/ui/common.js")
            .expect("common.js")
            .2;
        for helper in [
            "function api(",
            "const el =",
            "const svgEl =",
            "function banner(",
            "const ago =",
            "const short =",
            "function blastSvg(",
        ] {
            assert!(
                !common.contains(helper),
                "common.js must not redeclare {helper}: a duplicate const across two classic \
                 scripts is a load-time error"
            );
        }

        // View scripts reach the page's helpers as bare names through the global lexical scope. A
        // top-level `const` is global-lexical and is *not* a property of `window`, so
        // `window.el` is undefined while `el` works. One rule: bare names only.
        for (name, text) in ui_files() {
            if name == "index.html" {
                continue;
            }
            for through_window in [
                "window.api",
                "window.el",
                "window.svgEl",
                "window.banner",
                "window.ago",
                "window.short",
                "window.blastSvg",
            ] {
                assert!(
                    !text.contains(through_window),
                    "{name} reaches a page helper through {through_window}, which is undefined"
                );
            }
        }
        // The one deliberate exception, and it is an assignment rather than a declaration for
        // exactly that reason.
        assert!(UI_HTML.contains("window.EngramViews = {}"));
        for name in ["architecture", "health", "graph"] {
            assert!(
                ui_files()
                    .iter()
                    .any(|(_, t)| t.contains(&format!("window.EngramViews.{name} ="))),
                "no view registers as {name}"
            );
        }
    }

    #[test]
    fn no_ui_asset_uses_an_html_sink_or_eval() {
        // Everything the daemon returns — paths, symbol names, commit subjects — is appended as a
        // text node. There is no path from repository content to parsed markup, and this is the
        // assertion that keeps it that way.
        for (name, text) in ui_files() {
            for sink in [
                "innerHTML",
                "outerHTML",
                "insertAdjacentHTML",
                "document.write",
                "eval(",
                "new Function",
            ] {
                assert!(!text.contains(sink), "{name} uses {sink}");
            }
        }
    }

    #[test]
    fn the_three_view_assets_do_not_poll() {
        // These views read a snapshot tree, walk git history and parse manifests inside the
        // request. They fetch when a tab is activated and when Refresh is pressed, and that is
        // all. `index.html`'s five-second timeline interval is the one permitted occurrence.
        for (name, text) in view_assets() {
            assert!(!text.contains("setInterval"), "{name} polls");
            assert!(
                !text.contains("setTimeout"),
                "{name} has a timer; if a debounce is ever needed here it must be a single-shot \
                 with a cleared handle, and this assertion updated to say so"
            );
        }
        assert_eq!(
            UI_HTML.matches("setInterval").count(),
            1,
            "index.html's timeline interval is the only one in the UI"
        );
    }

    #[test]
    fn the_view_assets_drop_stale_responses_and_never_default_a_dimension_field() {
        // M6: a late response for another dimension rendered through `|| []` / `!d` as "that is
        // a measurement". Behaviour is checked in a real browser; this pins the shape.
        let asset = |name: &str| {
            ASSETS
                .iter()
                .find(|(p, _, _)| *p == name)
                .unwrap_or_else(|| panic!("{name}"))
                .2
        };
        let health = asset("/ui/view-health.js");
        let arch = asset("/ui/view-architecture.js");
        for (name, text, counter) in [
            ("view-health.js", health, "healthSeq"),
            ("view-health.js", health, "blastSeq"),
            ("view-architecture.js", arch, "archSeq"),
            ("view-architecture.js", arch, "overlaySeq[dimension]"),
        ] {
            assert!(
                text.contains(&format!("seq !== {counter}")),
                "{name} must compare {counter} after its await"
            );
        }
        assert!(
            health.contains("h.dimension !== tab"),
            "the health view checks the answer is for the tab that asked"
        );
        assert!(arch.contains("h.dimension !== dimension"));
        for text in [health, arch] {
            for defaulted in [
                "h.hotspots ||",
                "h.ownership ||",
                "h.dead_code ||",
                "h.trend ||",
            ] {
                assert!(
                    !text.contains(defaulted),
                    "a missing dimension field must be an error, not an empty measurement: \
                     {defaulted}"
                );
            }
        }
    }

    #[test]
    fn the_architecture_view_says_it_is_not_a_call_graph_and_nothing_labels_itself_one() {
        let arch = ASSETS
            .iter()
            .find(|(p, _, _)| *p == "/ui/view-architecture.js")
            .expect("view-architecture.js")
            .2;
        assert!(
            arch.contains(
                "Not a call graph. Engram never sees call sites, and an import is not a call."
            ),
            "the disclaimer must be on screen verbatim"
        );

        // The negative half: every occurrence of the phrase across the five assets is inside a
        // sentence that denies it, never a heading, a tab label, a button or a column name.
        for (name, text) in ASSETS.iter().map(|&(p, _, b)| (p, b)) {
            for (offset, _) in text.match_indices("call graph") {
                // The words immediately before the phrase have to deny it. A heading, a tab
                // label, a button or a column name cannot pass this: only a sentence that says
                // the thing does not exist can.
                let before = &text[offset.saturating_sub(16)..offset];
                assert!(
                    before.ends_with("not a ")
                        || before.ends_with("Not a ")
                        || before.ends_with("be a "),
                    "{name} mentions a call graph outside a disclaimer, after: {before:?}"
                );
            }
        }
    }

    #[test]
    fn nothing_in_the_ui_calls_a_file_dead_or_offers_to_delete_one() {
        // The dimension is a list of candidates requiring human judgement. The identifiers
        // `dead_code`, `--dead-code`, `dead-code candidate` and the CSS class are exempt by name,
        // because a JSON key, a wire token and a class are not prose.
        const ALLOWED: [&str; 6] = [
            "dead_code",
            "--dead-code",
            "dead-code candidate",
            "dead-code candidates",
            "Dead-code candidates",
            "dead_candidate_tier",
        ];
        for (name, text) in ui_files() {
            for forbidden in ["unused", "safe to delete"] {
                assert!(!text.contains(forbidden), "{name} says {forbidden}");
            }
            for (offset, _) in text.match_indices("dead") {
                let tail = &text[offset..];
                let exempt = ALLOWED.iter().any(|a| tail.starts_with(a));
                let nearby =
                    &text[offset.saturating_sub(120)..usize::min(text.len(), offset + 160)];
                assert!(
                    exempt || nearby.contains("candidate"),
                    "{name} uses \"dead\" without \"candidate\" nearby: {nearby}"
                );
            }
        }
    }

    #[test]
    fn the_health_views_blast_tab_reuses_the_one_blast_radius_computation() {
        let health = ASSETS
            .iter()
            .find(|(p, _, _)| *p == "/ui/view-health.js")
            .expect("view-health.js")
            .2;
        assert!(
            health.contains("/api/blast-radius"),
            "the blast tab must issue the existing call"
        );
        assert!(
            health.contains("blastSvg("),
            "and render through the existing drawing code"
        );
        // Not a second implementation: nothing here reads the co-change or import endpoints to
        // rebuild that answer by hand.
        for second in ["/api/arch/coupling", "/api/arch/map"] {
            assert!(
                !health.contains(second),
                "view-health.js reads {second}; the blast radius has exactly one implementation"
            );
        }
        assert!(
            matches!(
                call_of(&request(
                    "GET",
                    "/api/blast-radius?paths=src%2Fa.rs%1Fsrc%2Fb.rs&limit=5",
                    &[("Host", "localhost")],
                )),
                Ok(Call::BlastRadius { .. })
            ),
            "and the route must map to it"
        );
    }

    #[test]
    fn the_blast_route_splits_paths_on_the_unit_separator_and_is_read_only() {
        // A path may contain a comma, a space or a newline — the hostile fixture has all three —
        // so the separator is one that cannot appear in a path.
        let call = call_of(&request(
            "GET",
            "/api/blast-radius?paths=a%20b.rs%1Fc%2Cd.rs%1F%1F&limit=3",
            &[("Host", "localhost")],
        ))
        .unwrap();
        match &call {
            Call::BlastRadius { paths, limit, .. } => {
                assert_eq!(paths, &["a b.rs".to_owned(), "c,d.rs".to_owned()]);
                assert_eq!(*limit, Some(3));
            }
            other => panic!("wrong call: {}", other.method()),
        }
        assert!(!call.is_mutating());
        assert!(!call.is_destructive());
    }

    #[test]
    fn every_string_drawn_on_the_canvas_passes_through_the_label_sanitiser() {
        // Paths and symbol names are repository content, which is to say attacker-controlled.
        // `fillText` cannot execute anything, but a bidi override inside a path visually reorders
        // the label, so `src/safe.rs<U+202E>gpj.exe` can be made to read as a different file than
        // it is — a lie told by the one view whose job is saying which file to worry about.
        let graph = ASSETS
            .iter()
            .find(|(p, _, _)| *p == "/ui/view-graph.js")
            .expect("view-graph.js")
            .2;
        let sites: Vec<usize> = graph.match_indices("fillText(").map(|(i, _)| i).collect();
        assert!(!sites.is_empty(), "the canvas must draw some text");
        for offset in sites {
            let before = &graph[offset.saturating_sub(700)..offset];
            assert!(
                before.contains("sanitiseLabel("),
                "a fillText call draws a string that did not come from sanitiseLabel"
            );
        }
        // And the sanitiser itself strips what it claims to: the control range, the bidi
        // overrides and the isolates, and it truncates from the left so a path's distinguishing
        // tail survives.
        let common = ASSETS
            .iter()
            .find(|(p, _, _)| *p == "/ui/common.js")
            .expect("common.js")
            .2;
        for required in [
            "const MAX_LABEL_CHARS = 64",
            "c < 0x20",
            "0x202a",
            "0x202e",
            "0x2066",
            "0x2069",
        ] {
            assert!(
                common.contains(required),
                "sanitiseLabel must handle {required}"
            );
        }
    }

    #[test]
    fn the_ui_never_presents_a_symbol_to_symbol_edge() {
        // There is no call graph in this product, so there is no edge kind beyond the two the
        // daemon emits. An asset inventing a third would be inventing a claim.
        for (name, text) in ui_files() {
            for invented in ["\"calls\"", "'calls'", "call_edges", "callers_of"] {
                assert!(!text.contains(invented), "{name} invents {invented}");
            }
        }
    }

    /// The six view endpoints, with the query a real caller sends.
    const VIEW_ROUTES: [(&str, &str); 6] = [
        ("/api/arch/map", "scope=communities&limit=10"),
        ("/api/arch/coupling", "limit=20"),
        ("/api/arch/deps", "kind=runtime&manifest=Cargo.toml"),
        (
            "/api/arch/symbols",
            "kind=function&file=src&symbol=main&limit=5&cursor=src%2Fa.rs",
        ),
        (
            "/api/health",
            "dimension=hotspots&window=30&lens=churn&limit=7",
        ),
        (
            "/api/graph",
            "level=file&focus=mod%3Asrc&depth=2&limit=100&cursor=file%3Asrc%2Fa.rs",
        ),
    ];

    fn view_request(method: &str, path: &str, query: &str) -> Request {
        request(
            method,
            &format!("{path}?repo=%2Fw&{query}"),
            &[("Host", "127.0.0.1:7878")],
        )
    }

    #[test]
    fn each_view_path_maps_to_its_call_with_every_parameter_carried() {
        let calls: Vec<Call> = VIEW_ROUTES
            .iter()
            .map(|(path, query)| {
                call_of(&view_request("GET", path, query)).expect("a GET must map to a call")
            })
            .collect();

        let methods: Vec<&str> = calls.iter().map(Call::method).collect();
        assert_eq!(
            methods,
            vec![
                "arch.map",
                "arch.coupling",
                "arch.deps",
                "arch.symbols",
                "health.report",
                "graph.level"
            ]
        );

        // The parameters arrive as the caller sent them, untouched and unvalidated.
        match &calls[0] {
            Call::ArchMap { path, scope, limit } => {
                assert_eq!(path.as_deref(), Some("/w"));
                assert_eq!(scope.as_deref(), Some("communities"));
                assert_eq!(*limit, Some(10));
            }
            other => panic!("wrong call: {}", other.method()),
        }
        match &calls[3] {
            Call::ArchSymbols {
                kind,
                file,
                symbol,
                limit,
                cursor,
                ..
            } => {
                assert_eq!(kind.as_deref(), Some("function"));
                assert_eq!(file.as_deref(), Some("src"));
                assert_eq!(symbol.as_deref(), Some("main"));
                assert_eq!(*limit, Some(5));
                assert_eq!(cursor.as_deref(), Some("src/a.rs"));
            }
            other => panic!("wrong call: {}", other.method()),
        }
        match &calls[4] {
            Call::HealthReport {
                dimension,
                window_days,
                lens,
                limit,
                ..
            } => {
                assert_eq!(dimension.as_deref(), Some("hotspots"));
                assert_eq!(*window_days, Some(30), "`window` is the query key");
                assert_eq!(lens.as_deref(), Some("churn"));
                assert_eq!(*limit, Some(7));
            }
            other => panic!("wrong call: {}", other.method()),
        }
        match &calls[5] {
            Call::GraphLevel {
                level,
                focus,
                depth,
                limit,
                cursor,
                ..
            } => {
                assert_eq!(level.as_deref(), Some("file"));
                assert_eq!(focus.as_deref(), Some("mod:src"));
                assert_eq!(*depth, Some(2));
                assert_eq!(*limit, Some(100));
                assert_eq!(cursor.as_deref(), Some("file:src/a.rs"));
            }
            other => panic!("wrong call: {}", other.method()),
        }
    }

    #[test]
    fn every_view_route_is_a_read_only_get() {
        for (path, query) in VIEW_ROUTES {
            let call = call_of(&view_request("GET", path, query)).unwrap();
            assert!(!call.is_mutating(), "{path} must not mutate a worktree");
            assert!(!call.is_destructive(), "{path} must not destroy history");

            // The table matches on `("GET", path)`, so anything else falls through to "no such
            // endpoint" rather than reaching the engine.
            for method in ["POST", "PUT", "DELETE"] {
                let (status, body) =
                    call_of(&view_request(method, path, query)).expect_err("only GET is routed");
                assert_eq!(status, 404, "{method} {path}");
                assert!(body.contains("no such endpoint"), "{body}");
            }
        }
    }

    #[test]
    fn every_view_route_sits_behind_the_token_and_the_origin_checks() {
        let token = "a".repeat(64);
        for (path, query) in VIEW_ROUTES {
            // No Authorization header at all, and a wrong one: both 401.
            let bare = view_request("GET", path, query);
            assert!(!authorised(&bare, &token), "{path} with no token");
            let mut wrong = view_request("GET", path, query);
            wrong
                .headers
                .insert("authorization".into(), format!("Bearer {}", "b".repeat(64)));
            assert!(!authorised(&wrong, &token), "{path} with a wrong token");
            let mut right = view_request("GET", path, query);
            right
                .headers
                .insert("authorization".into(), format!("Bearer {token}"));
            assert!(authorised(&right, &token), "{path} with the right token");

            // A page on the internet cannot read the token, but without these it could still
            // send the request — or make the browser treat its own name as ours.
            let foreign = request(
                "GET",
                &format!("{path}?{query}"),
                &[
                    ("Host", "127.0.0.1:7878"),
                    ("Origin", "https://evil.example"),
                ],
            );
            assert!(
                check_origin(&foreign).unwrap_err().contains("cross-origin"),
                "{path} must refuse a foreign Origin"
            );
            let rebound = request(
                "GET",
                &format!("{path}?{query}"),
                &[("Host", "attacker.example")],
            );
            assert!(
                check_origin(&rebound)
                    .unwrap_err()
                    .contains("only answers to localhost"),
                "{path} must refuse a foreign Host"
            );
        }
    }

    #[test]
    fn the_route_table_performs_no_analysis() {
        // `call_of` is a mapping. Analysis there would be untestable without a server and
        // invisible to the CLI, which is why it lives in the Engine method and the crates
        // below it.
        let source = include_str!("http.rs");
        let table = source
            .split_once("fn call_of(request: &Request)")
            .expect("the route table must still be its own function")
            .1
            .split_once("\nfn ")
            .expect("and still be followed by another function")
            .0;
        for forbidden in [
            "engram_graph::",
            "engram_store::",
            "engram_git::",
            "views::",
            "engine.",
        ] {
            assert!(
                !table.contains(forbidden),
                "the route table references {forbidden}; it maps a request to a Call and \
                 nothing else"
            );
        }
    }

    #[test]
    fn a_missing_view_parameter_is_passed_through_as_absent_and_not_defaulted_here() {
        // Defaults belong to the Engine method, so the CLI and an HTTP caller get the same one.
        let call = call_of(&request("GET", "/api/health", &[("Host", "localhost")])).unwrap();
        match call {
            Call::HealthReport {
                path,
                dimension,
                window_days,
                lens,
                limit,
            } => {
                assert!(path.is_none());
                assert!(dimension.is_none());
                assert!(window_days.is_none());
                assert!(lens.is_none());
                assert!(limit.is_none());
            }
            other => panic!("wrong call: {}", other.method()),
        }
    }

    #[test]
    fn there_is_no_lines_parameter_on_any_view_route() {
        // Line-level churn is not implemented, so there is no parameter to gate and no budget
        // hole to defend. A `?lines=` on the query is simply not read.
        let call = call_of(&view_request("GET", "/api/health", "lines=1")).unwrap();
        let json = serde_json::to_string(&call).unwrap();
        assert!(!json.contains("lines"), "{json}");
    }
}
