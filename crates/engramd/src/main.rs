//! The Engram daemon.
//!
//! **Status: scaffold.** Opens and migrates the index, reports where things live, and
//! exits. The supervisor, RPC server and repo actors are steps 2-5 of
//! `docs/DESIGN-PHASE1.md` §17.
//!
//! Invariants this binary will be responsible for (§2, §11):
//! - Exactly one writer connection to the index, machine-wide, guarded by `flock` on
//!   a sibling lockfile — not by probing the socket, which cannot distinguish a live
//!   daemon from a stale socket file.
//! - One actor per worktree, owning its burst machine and worktree cache outright, so
//!   a panic in one repo cannot corrupt another.
//! - Background work at low priority with bounded pools. A dev tool that spins laptop
//!   fans gets uninstalled regardless of how good its graphs are.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use engram_store::Store;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ENGRAM_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let paths = match Paths::resolve() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("engramd: {e}");
            return ExitCode::FAILURE;
        }
    };

    if !engram_rpc::socket_path_fits(&paths.socket.display().to_string()) {
        eprintln!(
            "engramd: socket path is {} bytes, over the {} byte sockaddr_un limit: {}",
            paths.socket.display().to_string().len(),
            engram_rpc::MAX_SOCKET_PATH_LEN,
            paths.socket.display()
        );
        return ExitCode::FAILURE;
    }

    let store = match Store::open_writer(&paths.db) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("engramd: cannot open index: {e}");
            return ExitCode::FAILURE;
        }
    };

    let version = engram_store::applied_version(store.conn()).unwrap_or(0);
    tracing::info!(
        db = %paths.db.display(),
        socket = %paths.socket.display(),
        schema = version,
        "index ready"
    );

    println!("engramd {} (scaffold)", env!("CARGO_PKG_VERSION"));
    println!("  index   {}", paths.db.display());
    println!("  socket  {}", paths.socket.display());
    println!("  schema  v{version}");
    println!("  methods {}", engram_rpc::METHODS.len());
    println!();
    println!("Not yet serving. See docs/DESIGN-PHASE1.md §17 for the build order.");

    ExitCode::SUCCESS
}

struct Paths {
    db: PathBuf,
    socket: PathBuf,
}

impl Paths {
    fn resolve() -> Result<Self, String> {
        // Empty qualifier and organisation on purpose. The reverse-DNS form the
        // `directories` crate would otherwise build on macOS
        // ("dev.engram.engram") costs 11 bytes of a 104-byte sockaddr_un budget for
        // no benefit, and users with long account names are the ones who would pay.
        let dirs = directories::ProjectDirs::from("", "", "engram")
            .ok_or("cannot determine a state directory for this platform")?;
        // `data_local_dir` is ~/Library/Application Support/engram on macOS and
        // $XDG_DATA_HOME/engram on Linux. The socket lives beside the index so the
        // path stays short.
        let root = dirs.data_local_dir().to_path_buf();
        Ok(Self {
            db: root.join("engram.db"),
            socket: root.join(engram_rpc::SOCKET_NAME),
        })
    }
}
