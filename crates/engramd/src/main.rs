//! The Engram daemon.
//!
//! Owns the single writer connection to the index, the `refs/engram/*` namespace, and one watch
//! thread per attached worktree. Clients speak newline-delimited JSON over a Unix socket.
//!
//! # Single instance, enforced by `flock` — and continuously re-checked
//!
//! Exactly one daemon per machine, because exactly one process may write the index. The guard is
//! an advisory lock on a sibling lockfile, not a check for the socket's existence: a socket file
//! left behind by a killed process is indistinguishable from a live one by looking, and "is the
//! daemon running" answered wrongly means either two writers or a tool that refuses to start.
//!
//! Acquiring the lock is not sufficient on its own. `flock` binds to an inode, so deleting the
//! lock file leaves the holder locking an unlinked inode while the next daemon locks a fresh file
//! at the same path — two processes, each certain it is the only writer. [`lifecycle::Sentinel`]
//! therefore re-checks ownership of both the lock and the socket on an interval and exits if
//! either has been replaced. See that module for why identity, not existence, is the thing to
//! check.

#![forbid(unsafe_code)]

mod adapters;
mod engine;
mod http;
mod imports;
mod lifecycle;
mod peer;
mod private_fs;
mod repo;
mod server;
mod sync;
mod sync_gate;
mod views;

use std::path::PathBuf;
use std::process::ExitCode;

use engram_store::Store;

/// What the command line asked for.
///
/// `engramd` takes no options: it is spawned by the CLI and configured by `ENGRAM_STATE_DIR` and
/// `ENGRAM_LOG`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Invocation {
    Serve,
    Version,
    Help,
}

const USAGE: &str = "\
engramd — the Engram daemon. Normally started by the `engram` CLI, not by hand.

Usage: engramd [--version | --help]

Options:
  -V, --version  Print version and exit
  -h, --help     Print this message and exit

Environment:
  ENGRAM_STATE_DIR  Directory holding engram.db, the socket and the lock
  ENGRAM_LOG        Tracing filter (default: info)
";

/// Parse argv strictly. **The program name is not included**: the one call site is
/// `parse_args(std::env::args().skip(1))`, the first statement in `main()`, so an empty iterator
/// is the normal invocation.
///
/// Strict because the alternative is what shipped: `main()` never looked at `std::env::args()` at
/// all, so unknown arguments were ignored and the daemon booted against the default state
/// directory — which once meant `engramd --version` opened a live index and applied a migration to
/// it. An argument we do not understand means the caller wanted something we are not doing, and
/// the only safe answer is to do nothing at all.
fn parse_args<I: Iterator<Item = String>>(args: I) -> Result<Invocation, String> {
    let mut found = Invocation::Serve;
    for (n, arg) in args.enumerate() {
        if n > 0 {
            return Err("engramd: expected at most one argument".to_owned());
        }
        found = match arg.as_str() {
            "--version" | "-V" => Invocation::Version,
            "--help" | "-h" => Invocation::Help,
            other => return Err(format!("engramd: unrecognised argument: {other}")),
        };
    }
    Ok(found)
}

fn main() -> ExitCode {
    // First, before the tracing subscriber and before `Paths::resolve()`. The invariant this
    // ordering carries: no database, state directory, socket or lock is created on any path that
    // does not return `Invocation::Serve`. `Paths::resolve()` creates the state directory, so even
    // `--help` would otherwise leave a mark on a machine that has never run Engram.
    match parse_args(std::env::args().skip(1)) {
        // Version and help are the user's requested output, so stdout. Diagnostics go to stderr,
        // which is also where tracing goes, because a parent process may be reading stdout.
        Ok(Invocation::Version) => {
            println!("engramd {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Invocation::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("{message}");
            eprint!("{USAGE}");
            return ExitCode::FAILURE;
        }
        Ok(Invocation::Serve) => {}
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ENGRAM_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        // stderr, never stdout: a parent process may be reading stdout, and the CLI spawns us.
        .with_writer(std::io::stderr)
        .init();

    let paths = match Paths::resolve() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("engramd: {e}");
            return ExitCode::FAILURE;
        }
    };

    let socket_display = paths.socket.display().to_string();
    if !engram_rpc::socket_path_fits(&socket_display) {
        eprintln!(
            "engramd: socket path is {} bytes, over the {} byte sockaddr_un limit: {socket_display}",
            socket_display.len(),
            engram_rpc::MAX_SOCKET_PATH_LEN,
        );
        return ExitCode::FAILURE;
    }

    // An install from before the state directory was owner-only has a 0644 index and log; this is
    // the one moment sure to come after an upgrade. Then the index is created 0600 if it is new,
    // so SQLite gives its -wal and -shm the same bits.
    let tightened = private_fs::tighten_existing(&paths.root);
    if !tightened.is_empty() {
        tracing::info!(files = ?tightened, "set state files to 0600");
    }
    if let Err(e) = private_fs::create_private_if_missing(&paths.db) {
        eprintln!("engramd: cannot create {}: {e}", paths.db.display());
        return ExitCode::FAILURE;
    }

    let store = match Store::open_writer(&paths.db) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("engramd: cannot open index: {e}");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(db = %paths.db.display(), "index ready");

    match server::run(store, &paths.socket, &paths.lock, &paths.root) {
        Ok(()) => ExitCode::SUCCESS,
        Err(server::ServeError::AlreadyRunning) => {
            // Not a failure: the CLI races to spawn us, and losing that race is the normal
            // outcome when several commands start at once.
            tracing::info!("another daemon already holds the lock; exiting");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("engramd: {e}");
            ExitCode::FAILURE
        }
    }
}

struct Paths {
    root: PathBuf,
    db: PathBuf,
    socket: PathBuf,
    lock: PathBuf,
}

impl Paths {
    fn resolve() -> Result<Self, String> {
        // Empty qualifier and organisation on purpose. The reverse-DNS form the `directories`
        // crate would otherwise build on macOS ("dev.engram.engram") costs 11 bytes of a
        // 104-byte sockaddr_un budget for no benefit, and users with long account names are the
        // ones who would pay.
        let root = match std::env::var_os("ENGRAM_STATE_DIR") {
            // Honoured so tests can run a daemon without touching the developer's real state.
            Some(dir) => PathBuf::from(dir),
            None => directories::ProjectDirs::from("", "", "engram")
                .ok_or("cannot determine a state directory for this platform")?
                .data_local_dir()
                .to_path_buf(),
        };
        // Owner-only, whatever the umask, or a refusal that creates nothing (design §2.2).
        match private_fs::ensure_state_dir(&root)? {
            private_fs::StateDir::Tightened { from } => tracing::info!(
                dir = %root.display(),
                "tightened state directory permissions from {from:04o} to 0700"
            ),
            private_fs::StateDir::Created | private_fs::StateDir::Kept => {}
        }
        Ok(Self {
            db: root.join("engram.db"),
            socket: root.join(engram_rpc::SOCKET_NAME),
            lock: root.join(engram_rpc::LOCK_NAME),
            root,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Invocation, USAGE, parse_args};

    fn parse(args: &[&str]) -> Result<Invocation, String> {
        parse_args(args.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn no_arguments_is_the_normal_invocation() {
        // The program name is skipped by the caller, so empty is what serving looks like.
        assert_eq!(parse(&[]), Ok(Invocation::Serve));
    }

    #[test]
    fn version_and_help_are_accepted_in_both_spellings() {
        assert_eq!(parse(&["--version"]), Ok(Invocation::Version));
        assert_eq!(parse(&["-V"]), Ok(Invocation::Version));
        assert_eq!(parse(&["--help"]), Ok(Invocation::Help));
        assert_eq!(parse(&["-h"]), Ok(Invocation::Help));
    }

    #[test]
    fn anything_else_is_refused_rather_than_ignored() {
        // Each of these booted a daemon against the live state directory before this parse
        // existed. `-v` is the one that matters most: it is the typo for `-V`, and the recorded
        // incident is the near-miss of it.
        for arg in ["--versions", "-v", "serve", "--state-dir=/tmp", "-"] {
            let err = parse(&[arg]).expect_err("must not be accepted");
            assert!(
                err.contains(arg),
                "the diagnostic must name the argument, got: {err}"
            );
        }
    }

    #[test]
    fn a_second_argument_is_refused_whatever_it_is() {
        // Including when both halves are individually valid: two requests are not one.
        for pair in [
            ["--version", "--help"],
            ["--help", "--help"],
            ["--version", "extra"],
        ] {
            let err = parse(&pair).expect_err("must not be accepted");
            assert!(err.contains("at most one argument"), "got: {err}");
        }
    }

    #[test]
    fn the_usage_text_names_the_environment_the_daemon_is_configured_by() {
        // There are no options to document, so the usage text's whole job is pointing at the
        // two environment variables and at the CLI that normally starts this process.
        assert!(USAGE.contains("ENGRAM_STATE_DIR"));
        assert!(USAGE.contains("ENGRAM_LOG"));
        assert!(USAGE.contains("engram` CLI"));
    }
}
