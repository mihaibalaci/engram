//! A scripted stand-in for `engramd`, for testing what a client does when the daemon is slow,
//! silent, gone or older than the client.
//!
//! It listens on `<state>/daemon.sock` like the real daemon, speaks `engram-rpc` (newline-
//! delimited JSON, built on [`engram_rpc::Connection`]), and answers each call from a script the
//! test supplies: a reply, an error, silence, or a closed socket, optionally after a delay.
//! Every call it receives is recorded, so a test can assert what the client sent and in what
//! order. Point a client at it with `ENGRAM_STATE_DIR=<state>`.

#![allow(dead_code)]

use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engram_rpc::{
    Connection, ContestedPath, ErrorKind, Outcome, Reply, RepoInfo, Response, RpcError, RunEnded,
    RunStarted,
};

/// What the stub does with one call.
pub enum Step {
    /// Answer with this response.
    Reply(Box<Response>),
    /// Answer with this error.
    Err(ErrorKind, String),
    /// Read the call and never answer; the connection stays open.
    Silence,
    /// Drop the connection without answering, as a daemon does for a call it cannot parse.
    Close,
    /// Wait, then do the step.
    After(Duration, Box<Step>),
}

impl Step {
    pub fn reply(response: Response) -> Self {
        Self::Reply(Box::new(response))
    }
}

/// One call the stub received.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    /// The whole envelope as JSON (`{"id":…,"method":…,"params":…}`).
    pub json: serde_json::Value,
    pub at: Instant,
}

type Script = dyn Fn(&str, &serde_json::Value) -> Step + Send + Sync;

pub struct StubDaemon {
    state: tempfile::TempDir,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
}

impl StubDaemon {
    /// Start listening. `script` is called with the method name and the whole envelope for each
    /// call, on the connection's thread.
    pub fn start(
        script: impl Fn(&str, &serde_json::Value) -> Step + Send + Sync + 'static,
    ) -> Self {
        let state = tempfile::tempdir().expect("stub state dir");
        let socket = state.path().join(engram_rpc::SOCKET_NAME);
        let listener = UnixListener::bind(&socket).expect("bind stub socket");
        listener.set_nonblocking(true).expect("nonblocking");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let script: Arc<Script> = Arc::new(script);

        let (seen2, stop2) = (seen.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        let (script, seen, stop) = (script.clone(), seen2.clone(), stop2.clone());
                        std::thread::spawn(move || serve(stream, &script, &seen, &stop));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { state, seen, stop }
    }

    /// The directory to use as `ENGRAM_STATE_DIR`.
    pub fn state(&self) -> &Path {
        self.state.path()
    }

    /// Every call received so far, oldest first.
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// The method names received so far, oldest first.
    pub fn methods(&self) -> Vec<String> {
        self.seen().into_iter().map(|s| s.method).collect()
    }

    /// The envelopes of every call to `method`.
    pub fn calls_to(&self, method: &str) -> Vec<serde_json::Value> {
        self.seen()
            .into_iter()
            .filter(|s| s.method == method)
            .map(|s| s.json)
            .collect()
    }

    /// Wait until a call to `method` has arrived.
    pub fn wait_for(&self, method: &str, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if self.methods().iter().any(|m| m == method) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for StubDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn serve(
    stream: std::os::unix::net::UnixStream,
    script: &Arc<Script>,
    seen: &Arc<Mutex<Vec<Seen>>>,
    stop: &Arc<AtomicBool>,
) {
    let Ok(mut conn) = Connection::from_stream(stream) else {
        return;
    };
    loop {
        let Ok(envelope) = conn.recv::<serde_json::Value>() else {
            return;
        };
        let method = envelope
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?")
            .to_owned();
        let id = envelope
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        seen.lock().unwrap().push(Seen {
            method: method.clone(),
            json: envelope.clone(),
            at: Instant::now(),
        });
        let mut step = script(&method, &envelope);
        loop {
            match step {
                Step::After(delay, next) => {
                    let end = Instant::now() + delay;
                    while Instant::now() < end && !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    step = *next;
                }
                Step::Reply(response) => {
                    let reply = Reply {
                        id,
                        outcome: Outcome::ok(*response),
                    };
                    if conn.send(&reply).is_err() {
                        return;
                    }
                    break;
                }
                Step::Err(kind, message) => {
                    let reply = Reply {
                        id,
                        outcome: Outcome::Err(RpcError { kind, message }),
                    };
                    if conn.send(&reply).is_err() {
                        return;
                    }
                    break;
                }
                Step::Silence => {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    return;
                }
                Step::Close => return,
            }
        }
    }
}

// ---- canned replies ---------------------------------------------------------------------

/// A watched repository, as `RepoStatus` reports one.
pub fn repo_info(root: &str) -> RepoInfo {
    RepoInfo {
        repo_id: "01STUBREPO0000000000000000".into(),
        root: root.into(),
        watching: true,
        head_ref: Some("refs/heads/main".into()),
        head: None,
        repo_state: "clean".into(),
        snapshots: 1,
        intents: 0,
        needs_full_scan: false,
        state: engram_rpc::repo_state::WATCHING.into(),
        error: None,
    }
}

pub const RUN_ID: &str = "01STUBRUN00000000000000000";

pub fn run_started(root: &str) -> Response {
    Response::RunStarted(RunStarted {
        run_id: RUN_ID.into(),
        repo_root: root.into(),
        before_snapshot: "01STUBSNAPSTART00000000000".into(),
        started_at: 1_700_000_000_000_000,
        attached_now: false,
        snapshot_ms: 1,
    })
}

pub fn run_ended(state: &str) -> Response {
    Response::RunEnded(RunEnded {
        run_id: RUN_ID.into(),
        state: state.into(),
        end_snapshot: Some("01STUBSNAPEND000000000000".into()),
        end_error: None,
        changed_paths: 0,
        auto_paths: 0,
        contested_paths: 0,
        contested_sample: Vec::<ContestedPath>::new(),
        overlap_pending: Vec::new(),
        head_moved: false,
        snapshot_ms: 1,
        diff_ms: 1,
        diff_error: None,
    })
}

/// The script most stub tests start from: a watched repository, a run that starts at once, a
/// heartbeat that is acknowledged, and `on_end` for the end of the run.
pub fn standard(
    root: String,
    begin_delay: Duration,
    on_end: impl Fn() -> Step + Send + Sync + 'static,
) -> impl Fn(&str, &serde_json::Value) -> Step + Send + Sync + 'static {
    move |method, _| match method {
        "repo_status" => Step::reply(Response::Status(vec![repo_info(&root)])),
        "run_begin" => Step::After(begin_delay, Box::new(Step::reply(run_started(&root)))),
        "run_heartbeat" => Step::reply(Response::Done),
        "run_end" => on_end(),
        _ => Step::Close,
    }
}
