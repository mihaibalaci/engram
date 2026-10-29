//! `engram run -- <command>`: run a command as a supervised child and record it as one intent.
//!
//! The supervisor asks the daemon for a start snapshot, spawns the child with **inherited**
//! stdio in its own process group, forwards four signals, reaps the child, tells the daemon how
//! it ended, and exits with the child's code. It never reads stdin, never writes stdout, never
//! allocates a pty, and never changes the child's environment. Its own messages go to stderr.
//!
//! # Three phases
//!
//! A signal must never be swallowed (design 4.4), so the handlers stay installed for the whole
//! process and a [`Phase`] says what a signal means:
//!
//! - **Setup**: before the child exists (a first attach can take seconds). The first signal
//!   prints a notice and, once the daemon answers, stops the child from starting. The second
//!   gives up with the default action.
//! - **Running**: the signal is forwarded to the child (see [`should_forward`]); the supervisor
//!   never escalates.
//! - **Closing**: the child is gone and the daemon is recording the end. The first signal prints
//!   a notice and the wait continues. The second gives up with the default action.
//!
//! # What reaches the daemon, the database and the logs
//!
//! `argv[0]` after the secret scanner, and the number of arguments. The other arguments are used
//! to spawn the child and **nowhere else**, unless `--record-args` asked for them, and then only
//! after the scanner and the sensitive-flag mask ([`mask_args`]). No message in this file
//! formats a `Command` or the argument list: their `Debug` output prints the arguments.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use engram_rpc::{Call, ErrorKind, RedactedArgs, Response, RunEnded, RunExit, RunStarted};
use signal_hook::consts::{SIGCHLD, SIGHUP, SIGINT, SIGQUIT, SIGTERM};

use crate::client::{Client, ClientError};
use crate::render;

/// The signals the supervisor forwards, in the order the main loop checks their flags.
const FORWARDED: [i32; 4] = [SIGINT, SIGQUIT, SIGHUP, SIGTERM];

/// Longest `--agent`, in characters (the daemon's limit).
const AGENT_MAX: usize = 64;
/// Longest `--label`, in characters.
const LABEL_MAX: usize = 200;
/// Most arguments `--record-args` sends.
const ARGS_MAX: usize = 64;
/// Longest single recorded argument, in characters.
const ARG_CHARS: usize = 256;
/// Most bytes of recorded arguments.
const ARGS_BYTES: usize = 4096;

/// How long the supervisor keeps trying to record the end of a run after the child was reaped.
const END_BUDGET_DEFAULT: Duration = Duration::from_secs(60);
/// The longest a single `RunEnd` attempt waits for the daemon (the default is 300 s).
const END_ATTEMPT: Duration = Duration::from_secs(30);
/// How often a running supervisor tells the daemon it is alive, unless
/// `ENGRAM_RUN_HEARTBEAT_SECS` says otherwise.
const HEARTBEAT: Duration = Duration::from_secs(30);

/// Exit status when `engram run` could not supervise and did not run the command.
pub const EXIT_CANNOT_SUPERVISE: u8 = 125;
/// Exit status for a command that exists but cannot be executed.
pub const EXIT_NOT_EXECUTABLE: u8 = 126;
/// Exit status for a command that was not found.
pub const EXIT_NOT_FOUND: u8 = 127;
/// Exit status for a usage error.
pub const EXIT_USAGE: u8 = 2;

/// What the command line asked for.
pub struct Options {
    pub json: bool,
    pub repo: Option<String>,
    pub agent: Option<String>,
    pub label: Option<String>,
    pub record_args: bool,
    pub quiet: bool,
    /// `argv[0]` and the arguments, as typed after `--`.
    pub command: Vec<OsString>,
}

// ---- output ---------------------------------------------------------------------------------

/// One line on stderr. `writeln!(..).ok()` and never `eprintln!`: `eprintln!` panics when stderr
/// is closed, which would kill the supervisor with the child orphaned (design 10.1 S12).
fn say(text: &str) {
    writeln!(std::io::stderr(), "{text}").ok();
}

/// A sentence ending in exactly one full stop.
fn sentence(text: &str) -> String {
    let t = text.trim_end();
    if t.ends_with('.') || t.ends_with('?') || t.ends_with('!') {
        t.to_owned()
    } else {
        format!("{t}.")
    }
}

fn redacted(text: &str) -> String {
    engram_core::secrets::redact(text).into_owned()
}

fn lossy(text: &OsStr) -> String {
    text.to_string_lossy().into_owned()
}

// ---- flags ------------------------------------------------------------------------------------

/// Check `--agent` and `--label` before anything is contacted.
///
/// # Errors
///
/// A sentence for the usage error (exit 2).
pub fn validate_flags(agent: Option<&str>, label: Option<&str>) -> Result<(), String> {
    if let Some(agent) = agent {
        let n = agent.chars().count();
        if agent.trim().is_empty() || n > AGENT_MAX || agent.chars().any(char::is_control) {
            return Err(format!(
                "--agent must be 1 to {AGENT_MAX} characters with no control characters"
            ));
        }
    }
    if let Some(label) = label {
        if label.trim().is_empty() {
            return Err("--label must not be empty".into());
        }
        if label.chars().count() > LABEL_MAX {
            return Err(format!("--label is at most {LABEL_MAX} characters"));
        }
    }
    Ok(())
}

/// The last path component of `argv[0]`, as text.
fn basename(argv0: &OsStr) -> String {
    let text = lossy(argv0);
    text.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("run")
        .to_owned()
}

/// The agent name when `--agent` is not given: the lowercased basename of `argv[0]`. The daemon
/// maps `claude`, `claude-code` and `claude_code` to the Claude Code family from it.
#[must_use]
pub fn default_agent(argv0: &OsStr) -> String {
    basename(argv0).to_lowercase()
}

// ---- resolving argv[0] ------------------------------------------------------------------------

/// What `execvp` would find for `argv[0]`.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolved {
    Found(PathBuf),
    NotFound,
    /// Exists but is not a regular file with an execute bit.
    NotExecutable,
}

/// Resolve `argv0` the way `execvp` will: a name containing `/` is used as it is, anything else
/// is searched for along `path` (the supervisor's own `PATH`, which the child inherits).
///
/// A check, not a lock: if the file disappears before `spawn`, the spawn error decides.
#[must_use]
pub fn resolve(argv0: &OsStr, path: Option<&OsStr>) -> Resolved {
    if argv0.is_empty() {
        return Resolved::NotFound;
    }
    if argv0.as_bytes().contains(&b'/') {
        return check(Path::new(argv0)).map_or_else(|r| r, Resolved::Found);
    }
    let default = OsString::from("/usr/bin:/bin");
    let path = path.unwrap_or(&default);
    let mut denied = false;
    for dir in path.as_bytes().split(|b| *b == b':') {
        // An empty entry means the current directory.
        let dir = if dir.is_empty() {
            Path::new(".")
        } else {
            Path::new(OsStr::from_bytes(dir))
        };
        match check(&dir.join(argv0)) {
            Ok(found) => return Resolved::Found(found),
            Err(Resolved::NotExecutable) => denied = true,
            Err(_) => {}
        }
    }
    if denied {
        Resolved::NotExecutable
    } else {
        Resolved::NotFound
    }
}

fn check(candidate: &Path) -> Result<PathBuf, Resolved> {
    match std::fs::metadata(candidate) {
        Err(_) => Err(Resolved::NotFound),
        Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o111 != 0 => {
            Ok(candidate.to_path_buf())
        }
        Ok(_) => Err(Resolved::NotExecutable),
    }
}

// ---- arguments (only with --record-args) ----------------------------------------------------------

/// Words that make a flag or a variable name sensitive. The scanner is prefix-based and misses
/// `--password hunter2`; this reduces what `--record-args` stores. It does not close the gap.
const SENSITIVE: [&str; 7] = ["key", "token", "secret", "passw", "auth", "cred", "bearer"];

fn sensitive_name(name: &str) -> bool {
    let name = name.trim_start_matches('-').to_lowercase();
    SENSITIVE.iter().any(|w| name.contains(w))
}

/// Looks like a shell variable or option name, so `NAME=value` is an assignment and not a URL.
fn name_like(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Mask the value of a sensitive flag: the argument after `--password`, the value in
/// `--api-key=x` and in `TOKEN=x`.
///
/// `-p x` is **not** masked (a short flag has no name to judge), and neither is a positional
/// secret. Both are said so in `--help` and the docs, and a test pins them.
#[must_use]
pub fn mask_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut mask_next = false;
    for arg in args {
        if mask_next {
            // The value of the flag before it, whatever it looks like: masking a following flag
            // by mistake loses one word; not masking a secret loses the secret.
            out.push("[MASKED]".to_owned());
            mask_next = false;
            continue;
        }
        if let Some((name, _value)) = arg.split_once('=')
            && name_like(name.trim_start_matches('-'))
            && sensitive_name(name)
        {
            out.push(format!("{name}=[MASKED]"));
            continue;
        }
        if arg.starts_with('-') && !arg.contains('=') && sensitive_name(arg) {
            mask_next = true;
        }
        out.push(arg.clone());
    }
    out
}

/// What `--record-args` sends: each argument through the secret scanner, then the flag mask, cut
/// to 256 characters, at most 64 of them and 4 KiB, the excess replaced by one `…(N more)`.
#[must_use]
pub fn recorded_args(rest: &[OsString]) -> Vec<String> {
    let scanned: Vec<String> = rest.iter().map(|a| redacted(&lossy(a))).collect();
    let masked = mask_args(&scanned);
    let mut kept: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    for (i, arg) in masked.iter().enumerate() {
        let arg: String = arg.chars().take(ARG_CHARS).collect();
        if kept.len() >= ARGS_MAX || bytes + arg.len() > ARGS_BYTES {
            kept.push(format!("…({} more)", masked.len() - i));
            break;
        }
        bytes += arg.len();
        kept.push(arg);
    }
    kept
}

// ---- exit codes -----------------------------------------------------------------------------------

/// How the child ended, and the exit status `engram run` returns for it: the child's code, or
/// `128 + n` for a signal `n`.
#[must_use]
pub fn classify(status: ExitStatus) -> (RunExit, u8) {
    if let Some(code) = status.code() {
        let byte = u8::try_from(code & 0xff).unwrap_or(u8::MAX);
        return (RunExit::Exited { code }, byte);
    }
    if let Some(signal) = status.signal() {
        let byte = u8::try_from(128 + signal).unwrap_or(u8::MAX);
        return (RunExit::Signaled { signal }, byte);
    }
    // Neither (a stopped child cannot be reported by a plain wait): say it exited abnormally.
    (RunExit::Exited { code: 255 }, u8::MAX)
}

/// The exit status for a command that could not be started.
#[must_use]
pub fn spawn_failure_code(e: &std::io::Error) -> u8 {
    if e.kind() == std::io::ErrorKind::NotFound {
        EXIT_NOT_FOUND
    } else {
        EXIT_NOT_EXECUTABLE
    }
}

/// `n` as the status a shell would report for a process a signal ended.
fn signal_exit(signal: i32) -> u8 {
    u8::try_from(128 + signal).unwrap_or(u8::MAX)
}

// ---- the foreground rule ----------------------------------------------------------------------------

/// Should a signal that reached the supervisor be passed to the child?
///
/// `SIGTERM` always: it is never generated by a terminal. `SIGINT`, `SIGQUIT` and `SIGHUP` come
/// from the terminal (which delivers them to the whole foreground group, child included) or from
/// an explicit `kill`. When the supervisor's group is the foreground group of its controlling
/// terminal the child already has its own copy, so forwarding would deliver it twice. In every
/// other case, including no controlling terminal and a `tcgetpgrp` that failed (a hung-up
/// terminal), forward.
///
/// Known inexactness: an external `kill -INT <supervisor>` on a foreground job is not forwarded.
#[must_use]
pub fn should_forward(signal: i32, tty_pgrp: Option<i32>, my_pgrp: i32) -> bool {
    signal == SIGTERM || tty_pgrp != Some(my_pgrp)
}

// ---- the signal state machine ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Setup,
    Running,
    Closing,
}

/// What the signal thread does when a signal needs a human to hear about it or the process has
/// to give up. Closures, so tests can count calls instead of printing and dying.
pub struct Hooks {
    /// The first signal in `Setup` or `Closing`.
    pub notice: Box<dyn Fn(Phase, i32) + Send + Sync>,
    /// The second one: do what an unwrapped process would have done.
    pub default_action: Box<dyn Fn(i32) + Send + Sync>,
}

impl Hooks {
    fn real() -> Self {
        Self {
            notice: Box::new(|phase, _| match phase {
                Phase::Setup => say(
                    "engram run: interrupted. Waiting for the daemon to finish its current scan; \
                     the command will not be started. Signal again to give up now.",
                ),
                Phase::Closing => say(
                    "engram run: the command has finished; waiting for the daemon to record the \
                     end of the run. Signal again to give up (the run will show as abandoned).",
                ),
                Phase::Running => {}
            }),
            default_action: Box::new(|signal| {
                // The process dies exactly as an unwrapped one would; the shell sees 128 + n.
                let _ = signal_hook::low_level::emulate_default_handler(signal);
                std::process::exit(i32::from(signal_exit(signal)));
            }),
        }
    }
}

/// Everything the handlers, the signal thread and the main thread share.
pub struct SignalState {
    flags: [Arc<AtomicBool>; 4],
    phase: Mutex<Phase>,
    /// Signals the signal thread consumed outside `Running`. Counted while holding `phase`, so
    /// the hand-over to `Running` sees every one.
    interrupts: AtomicU32,
    /// The first signal counted, for the exit status of an aborted start.
    first: AtomicI32,
}

impl SignalState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            flags: std::array::from_fn(|_| Arc::new(AtomicBool::new(false))),
            phase: Mutex::new(Phase::Setup),
            interrupts: AtomicU32::new(0),
            first: AtomicI32::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Phase> {
        self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn flag(&self, index: usize) -> Arc<AtomicBool> {
        self.flags[index].clone()
    }

    /// Setup to Running, atomically with respect to the signal thread.
    ///
    /// # Errors
    ///
    /// The first signal consumed during setup. The caller must not spawn; the phase is already
    /// `Closing`.
    pub fn begin_running(&self) -> Result<(), i32> {
        let mut phase = self.lock();
        if self.interrupts.load(Ordering::SeqCst) > 0 {
            *phase = Phase::Closing;
            return Err(self.first.load(Ordering::SeqCst));
        }
        *phase = Phase::Running;
        Ok(())
    }

    /// Running to Closing. The flags were aimed at a process that no longer exists, so they are
    /// cleared: a signal arriving after this point is a `Closing` signal.
    pub fn begin_closing(&self) {
        let mut phase = self.lock();
        *phase = Phase::Closing;
        for flag in &self.flags {
            flag.store(false, Ordering::SeqCst);
        }
    }

    /// The first signal consumed outside `Running`, if any.
    #[must_use]
    pub fn interrupted(&self) -> Option<i32> {
        (self.interrupts.load(Ordering::SeqCst) > 0).then(|| self.first.load(Ordering::SeqCst))
    }

    /// The flagged signals, cleared. Called by the main loop in `Running`.
    fn take_flagged(&self) -> Vec<i32> {
        FORWARDED
            .iter()
            .zip(&self.flags)
            .filter(|(_, flag)| flag.swap(false, Ordering::SeqCst))
            .map(|(sig, _)| *sig)
            .collect()
    }

    /// The signal thread's reaction to a byte in the wake pipe.
    ///
    /// A byte says nothing about which signal fired (`SIGCHLD` writes the same one, and a stale
    /// byte can outlive a phase change), so outside `Running` the flags decide: a signal is
    /// counted only when its flag was set.
    pub fn on_wake(&self, tick: &Sender<()>, hooks: &Hooks) {
        let mut phase = self.lock();
        let current = *phase;
        if current == Phase::Running {
            drop(phase);
            // The main thread reads the flags; its channel may be gone at exit.
            let _ = tick.send(());
            return;
        }
        let mut counted = Vec::new();
        for (sig, flag) in FORWARDED.iter().zip(&self.flags) {
            if flag.swap(false, Ordering::SeqCst) {
                let before = self.interrupts.fetch_add(1, Ordering::SeqCst);
                if before == 0 {
                    self.first.store(*sig, Ordering::SeqCst);
                }
                counted.push((*sig, before));
            }
        }
        // The lock is released before anything is printed, so a blocked stderr cannot stall the
        // main thread's phase change.
        *phase = current;
        drop(phase);
        for (sig, before) in counted {
            if before == 0 {
                (hooks.notice)(current, sig);
            } else {
                (hooks.default_action)(sig);
            }
        }
    }
}

impl Default for SignalState {
    fn default() -> Self {
        Self::new()
    }
}

/// The only reader of the wake pipe for the life of the process.
fn spawn_signal_thread(
    state: Arc<SignalState>,
    mut wake: impl Read + Send + 'static,
    tick: Sender<()>,
    hooks: Hooks,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("engram-run-signals".into())
        .spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match wake.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => state.on_wake(&tick, &hooks),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            // Dropping `tick` tells the main loop to poll instead.
        })
        .map(|_| ())
}

/// Install the handlers: for each forwarded signal the flag first, then the wake byte, so a woken
/// reader always finds the flag set. `SIGCHLD` only wakes.
fn install_handlers(state: &SignalState) -> std::io::Result<UnixStream> {
    let (rx, tx) = UnixStream::pair()?;
    // A handler must never block on a full pipe; the flag is already set, so a dropped byte is
    // harmless as long as one byte is pending.
    tx.set_nonblocking(true)?;
    for (index, sig) in FORWARDED.iter().enumerate() {
        signal_hook::flag::register(*sig, state.flag(index))?;
        signal_hook::low_level::pipe::register(*sig, tx.try_clone()?)?;
    }
    signal_hook::low_level::pipe::register(SIGCHLD, tx)?;
    Ok(rx)
}

// ---- the main loop --------------------------------------------------------------------------------------

/// A child the main loop can poll.
pub trait Waitable {
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>>;
}

impl Waitable for std::process::Child {
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        Self::try_wait(self)
    }
}

/// Forward flagged signals and reap the child. One thread does both, so a signal can never reach
/// a pid that was already reaped.
///
/// Both checks run before the first blocking `recv`, so a signal or an exit that happened before
/// the loop started is not lost. After a forward the supervisor does **not** escalate: a child
/// that ignores `SIGTERM` keeps running and the user's second signal is forwarded again.
///
/// # Errors
///
/// Waiting for the child failed.
pub fn wait_loop<C: Waitable>(
    state: &SignalState,
    child: &mut C,
    ticks: &Receiver<()>,
    mut forward: impl FnMut(i32),
) -> std::io::Result<ExitStatus> {
    let mut polling = false;
    loop {
        for signal in state.take_flagged() {
            forward(signal);
        }
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if polling {
            std::thread::sleep(Duration::from_millis(50));
        } else if ticks.recv().is_err() {
            // The signal thread is gone. Poll rather than block forever.
            polling = true;
        }
    }
}

// ---- recording the end ------------------------------------------------------------------------------

/// Time, so the retry loop can be tested without waiting.
pub trait Clock {
    fn elapsed(&self) -> Duration;
    fn sleep(&self, d: Duration);
}

struct Wall(Instant);

impl Clock for Wall {
    fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// Why one `RunEnd` attempt failed.
pub struct AttemptError {
    pub retry: bool,
    pub message: String,
}

/// Try to record the end until it works or the budget (counted from the reap) is spent: one
/// attempt per second, each waiting at most `min(30 s, what is left)`.
///
/// # Errors
///
/// The last failure, once the budget is spent or a failure that retrying cannot fix.
pub fn end_with_retry(
    clock: &dyn Clock,
    budget: Duration,
    attempt: &mut dyn FnMut(Duration) -> Result<RunEnded, AttemptError>,
) -> Result<RunEnded, String> {
    let mut last = String::from("no attempt was made");
    loop {
        let used = clock.elapsed();
        if used >= budget {
            return Err(last);
        }
        match attempt((budget - used).min(END_ATTEMPT)) {
            Ok(ended) => return Ok(ended),
            Err(e) => {
                last = e.message;
                if !e.retry {
                    return Err(last);
                }
            }
        }
        let used = clock.elapsed();
        if used >= budget {
            return Err(last);
        }
        clock.sleep(Duration::from_secs(1).min(budget - used));
    }
}

/// The end budget: `ENGRAM_RUN_END_TIMEOUT_SECS` (a test knob, minimum 1) or 60 s.
#[must_use]
pub fn parse_end_budget(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(END_BUDGET_DEFAULT, |s| Duration::from_secs(s.max(1)))
}

fn attempt_end(
    run_id: &str,
    exited_at: i64,
    exit: RunExit,
    timeout: Duration,
) -> Result<RunEnded, AttemptError> {
    let retryable = |message: String| AttemptError {
        retry: true,
        message,
    };
    // A fresh connection every time: the one `RunBegin` used may be minutes old and the daemon
    // may have been restarted since, which `connect` also handles by starting it.
    let mut client = Client::connect().map_err(|e| retryable(e.to_string()))?;
    client
        .set_read_timeout(timeout)
        .map_err(|e| retryable(e.to_string()))?;
    match client.call(Call::RunEnd {
        run_id: run_id.to_owned(),
        exited_at,
        exit,
    }) {
        Ok(Response::RunEnded(ended)) => Ok(ended),
        Ok(_) => Err(AttemptError {
            retry: false,
            message: "the daemon sent an unexpected reply".into(),
        }),
        // `not_found` is also what a daemon that has not re-attached the repository answers.
        Err(ClientError::Rpc(e)) => Err(AttemptError {
            retry: matches!(e.kind, ErrorKind::NotFound | ErrorKind::Internal),
            message: e.message,
        }),
        Err(e) => Err(retryable(e.to_string())),
    }
}

// ---- heartbeat --------------------------------------------------------------------------------------------

/// The heartbeat period: 30 s, or `ENGRAM_RUN_HEARTBEAT_SECS` (a test knob in the style of
/// `ENGRAM_RUN_END_TIMEOUT_SECS`, minimum 1), so a test that shortens the daemon's stale
/// threshold can still keep a live supervisor's run alive.
#[must_use]
pub fn parse_heartbeat(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(HEARTBEAT, |s| Duration::from_secs(s.max(1)))
}

/// Tell the daemon every 30 s that the supervisor is alive. Dropping the returned sender stops
/// the thread at once. It is never joined: a wedged daemon must not hold the exit.
fn start_heartbeat(run_id: String) -> Option<Sender<()>> {
    let (stop, rx) = mpsc::channel::<()>();
    let period = parse_heartbeat(std::env::var("ENGRAM_RUN_HEARTBEAT_SECS").ok().as_deref());
    std::thread::Builder::new()
        .name("engram-run-heartbeat".into())
        .spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(period) {
                // `connect_existing`: a heartbeat must never start a daemon the user stopped.
                if let Ok(Some(mut client)) = Client::connect_existing() {
                    let _ = client.set_read_timeout(Duration::from_secs(10));
                    let _ = client.call(Call::RunHeartbeat {
                        run_id: run_id.clone(),
                    });
                }
            }
        })
        .ok()
        .map(|_| stop)
}

// ---- the command ------------------------------------------------------------------------------------------

fn now_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
}

/// A panic prints where it happened and nothing else: a panic message can carry formatted
/// values, and nothing derived from the command line may reach a terminal or a log.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let at = info
            .location()
            .map_or_else(|| "?".to_owned(), |l| format!("{}:{}", l.file(), l.line()));
        say(&format!("engram run: internal error at {at}."));
    }));
}

/// `engram run`. Returns the exit status; prints only to stderr.
#[must_use]
pub fn run(opts: Options) -> ExitCode {
    if let Err(e) = validate_flags(opts.agent.as_deref(), opts.label.as_deref()) {
        say(&format!("engram run: {e}"));
        return ExitCode::from(EXIT_USAGE);
    }
    let Some(argv0) = opts.command.first().cloned() else {
        say("engram run: no command given. Usage: engram run [options] -- <command> [args...]");
        return ExitCode::from(EXIT_USAGE);
    };
    let shown = redacted(&lossy(&argv0));

    // Resolve like execvp, before anything is recorded or contacted.
    match resolve(&argv0, std::env::var_os("PATH").as_deref()) {
        Resolved::Found(_) => {}
        Resolved::NotFound => {
            say(&format!("engram run: {shown}: command not found"));
            return ExitCode::from(EXIT_NOT_FOUND);
        }
        Resolved::NotExecutable => {
            say(&format!("engram run: {shown}: permission denied"));
            return ExitCode::from(EXIT_NOT_EXECUTABLE);
        }
    }

    install_panic_hook();
    let state = Arc::new(SignalState::new());
    let (tick_tx, tick_rx) = mpsc::channel::<()>();
    match install_handlers(&state) {
        Ok(wake) => {
            if let Err(e) = spawn_signal_thread(state.clone(), wake, tick_tx, Hooks::real()) {
                say(&format!(
                    "engram run: cannot start the signal thread ({e}). The command was NOT run."
                ));
                return ExitCode::from(EXIT_CANNOT_SUPERVISE);
            }
        }
        Err(e) => {
            say(&format!(
                "engram run: cannot install signal handlers ({e}). The command was NOT run."
            ));
            return ExitCode::from(EXIT_CANNOT_SUPERVISE);
        }
    }

    supervise(&opts, &argv0, &shown, &state, &tick_rx)
}

fn supervise(
    opts: &Options,
    argv0: &OsStr,
    shown: &str,
    state: &SignalState,
    ticks: &Receiver<()>,
) -> ExitCode {
    let label = redacted(&opts.label.clone().unwrap_or_else(|| basename(argv0)));
    let agent = redacted(&opts.agent.clone().unwrap_or_else(|| default_agent(argv0)));
    let cwd = std::env::current_dir().map_or_else(|_| String::from("."), |p| lossy(p.as_os_str()));
    // The daemon resolves the path against its own working directory, not ours: a relative
    // `--repo` must be made absolute here.
    let path = absolute(opts.repo.as_deref().unwrap_or(&cwd));
    let started = Instant::now();

    // ---- Setup: the daemon, the repository, the start snapshot ----
    let mut client = match Client::connect() {
        Ok(c) => c,
        Err(e) => {
            return cannot_supervise(
                state,
                &format!(
                    "cannot reach the engram daemon ({e}). The command was NOT run, because \
                     nothing would be recorded. Try `engram doctor`."
                ),
            );
        }
    };
    let watched = match client.call(Call::RepoStatus {
        path: Some(path.clone()),
    }) {
        Ok(Response::Status(list)) => list.iter().any(|r| r.watching),
        _ => false,
    };
    if !watched {
        say(&format!(
            "engram run: attaching {} to Engram now (a full scan; large repositories take \
             several seconds)…",
            redacted(&path)
        ));
    }

    let args = opts
        .record_args
        .then(|| RedactedArgs::new(recorded_args(&opts.command[1..])));
    let begun = client.call_new(Call::RunBegin {
        path: Some(path),
        cwd,
        label: label.clone(),
        agent: agent.clone(),
        argv0: shown.to_owned(),
        argc: u32::try_from(opts.command.len()).unwrap_or(u32::MAX),
        args,
        pid: std::process::id(),
    });
    let run: RunStarted = match begun {
        Ok(Response::RunStarted(r)) => r,
        Ok(_) => {
            return cannot_supervise(
                state,
                "the daemon sent an unexpected reply to the start of the run. The command was NOT run.",
            );
        }
        Err(e) => {
            return cannot_supervise(
                state,
                &format!("{} The command was NOT run.", sentence(&e.to_string())),
            );
        }
    };
    drop(client);

    // ---- Setup -> Running: a signal consumed so far stops the command from starting ----
    if let Err(signal) = state.begin_running() {
        say("engram run: interrupted before the command started; nothing ran.");
        end_run(&run.run_id, now_micros(), RunExit::NotStarted, None);
        return ExitCode::from(signal_exit(signal));
    }

    let mut command = std::process::Command::new(argv0);
    command
        .args(&opts.command[1..])
        // Stated, not defaulted, so a reviewer sees that nothing is captured or wrapped. The
        // environment is not touched either: no `env_clear`, no `env`, no `env_remove`.
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            state.begin_closing();
            say(&format!("engram run: {shown}: {e}"));
            end_run(&run.run_id, now_micros(), RunExit::NotStarted, None);
            return ExitCode::from(spawn_failure_code(&e));
        }
    };
    let beat = start_heartbeat(run.run_id.clone());

    let tty = File::open("/dev/tty").ok();
    let my_pgrp = nix::unistd::getpgrp().as_raw();
    let child_pid = i32::try_from(child.id())
        .ok()
        .map(nix::unistd::Pid::from_raw);
    let waited = wait_loop(state, &mut child, ticks, |signal| {
        let tty_pgrp = tty
            .as_ref()
            .and_then(|f| nix::unistd::tcgetpgrp(f).ok())
            .map(nix::unistd::Pid::as_raw);
        if should_forward(signal, tty_pgrp, my_pgrp)
            && let (Some(pid), Ok(sig)) = (child_pid, nix::sys::signal::Signal::try_from(signal))
        {
            // ESRCH (the child has just exited) is expected; the next `try_wait` reports it.
            let _ = nix::sys::signal::kill(pid, sig);
        }
    });

    // ---- Running -> Closing ----
    let exited_at = now_micros();
    drop(beat);
    state.begin_closing();
    let (exit, code) = match waited {
        Ok(status) => classify(status),
        Err(e) => {
            say(&format!(
                "engram run: lost track of the command's exit status ({e}); it is recorded as 255."
            ));
            (RunExit::Exited { code: 255 }, u8::MAX)
        }
    };

    let facts = render::RunFacts {
        run_id: &run.run_id,
        label: &label,
        agent: &agent,
        start_snapshot: &run.before_snapshot,
        exit,
        duration: started.elapsed(),
        quiet: opts.quiet,
        json: opts.json,
    };
    end_run(&run.run_id, exited_at, exit, Some(&facts));
    ExitCode::from(code)
}

/// `path` as an absolute path, relative to this process's working directory. Text only; nothing
/// is read from the file system, so a path that does not exist is passed on for the daemon to
/// refuse.
fn absolute(path: &str) -> String {
    std::path::absolute(path).map_or_else(|_| path.to_owned(), |p| lossy(p.as_os_str()))
}

/// A refusal before the command ran: say so, and take the exit status of a signal that arrived
/// meanwhile (a signal that interrupted setup is what the user meant), else 125.
fn cannot_supervise(state: &SignalState, message: &str) -> ExitCode {
    if let Some(signal) = state.interrupted() {
        say("engram run: interrupted before the command started; nothing ran.");
        return ExitCode::from(signal_exit(signal));
    }
    say(&format!("engram run: {message}"));
    ExitCode::from(EXIT_CANNOT_SUPERVISE)
}

/// Record the end of the run and print the summary. Never changes the exit status of the command.
fn end_run(run_id: &str, exited_at: i64, exit: RunExit, summary: Option<&render::RunFacts<'_>>) {
    let budget = parse_end_budget(std::env::var("ENGRAM_RUN_END_TIMEOUT_SECS").ok().as_deref());
    let clock = Wall(Instant::now());
    let result = end_with_retry(&clock, budget, &mut |timeout| {
        attempt_end(run_id, exited_at, exit, timeout)
    });
    match result {
        Ok(ended) => {
            if let Some(facts) = summary {
                // Failures are always said; the block (or its JSON form) is what `--quiet` hides.
                if let Some(e) = &ended.end_error {
                    say(&render::run_end_failure(e));
                }
                if !facts.quiet {
                    say(&render::run_end(facts, &ended));
                }
            }
        }
        Err(reason) => say(&format!(
            "engram run: the command finished but its end could not be recorded: {} The daemon \
             may still complete it (check `engram show {run_id}`); otherwise the run shows as \
             abandoned and its window ends at the last heartbeat. Your command's exit status is \
             unchanged.",
            sentence(&reason)
        )),
    }
}

#[cfg(test)]
mod tests;
