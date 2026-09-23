//! The `engram` CLI.
//!
//! **Status: scaffold** — the command surface is declared, the implementations are
//! not. Phase 1 ships no UI, so this *is* the product, and its output quality is a
//! feature rather than polish. `docs/DESIGN-PHASE1.md` §10.
//!
//! The acceptance test for phase 1 is that steps 1-3 below take under ten seconds
//! from a cold start, with nothing else in the working tree disturbed:
//!
//! ```text
//! engram list                      # find the session by its prompt
//! engram diff <id>                 # see what it did
//! engram restore --before <id>     # put it back
//! ```

#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "engram",
    about = "Intent-centric time machine for AI-heavy development",
    version
)]
struct Cli {
    /// Machine-readable output. Every command supports it; the IDE extension uses
    /// nothing else.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start watching a repository.
    Init,
    /// Show what the daemon is doing.
    Status,
    /// Diagnose setup problems: reftable backend, filter-using repos, push refspecs
    /// that would publish refs/engram/*, degraded adapters.
    Doctor,

    /// Intents, newest first. The homepage.
    List {
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// One intent in detail.
    Show {
        id: String,
    },
    /// What an intent or snapshot changed.
    Diff {
        id: String,
        #[arg(long)]
        vs: Option<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        stat: bool,
    },

    /// Put the working tree back. Never touches HEAD, branches or the index.
    Restore {
        id: String,
        /// Target the state before this intent began, rather than after it.
        #[arg(long)]
        before: bool,
        /// Restore only these paths. The common real case: the refactor was 80% right.
        #[arg(long = "paths")]
        paths: Vec<String>,
        /// Print the plan and touch nothing. Implied above 200 operations.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short)]
        yes: bool,
    },
    /// Reverse the last restore. Itself snapshotted first, so undo composes.
    Undo,
    /// Materialise a snapshot elsewhere, leaving the working tree untouched.
    Extract {
        id: String,
        #[arg(long)]
        into: String,
    },
    /// Snapshot now.
    Checkpoint {
        #[arg(long, short)]
        message: Option<String>,
    },

    /// Keep a snapshot forever, exempt from retention.
    Pin {
        id: String,
    },
    Unpin {
        id: String,
    },

    /// Capture policy.
    Policy {
        #[command(subcommand)]
        command: PolicyCommand,
    },
    /// Apply the retention policy.
    Gc {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        repack: bool,
    },
    /// Delete stored state. `--purge` also removes snapshots referencing a path or
    /// commit, which is how a secret removed from history is removed from Engram too.
    Forget {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        purge: Option<String>,
    },

    /// Run as an MCP server on stdio. The guaranteed intent path.
    Mcp,
    /// Run the daemon in the foreground.
    Daemon,
}

#[derive(Subcommand)]
enum PolicyCommand {
    /// Effective policy and where each rule came from.
    Show,
    /// Why a given path is or is not captured.
    Explain { path: String },
}

mod mcp_backend;

fn main() {
    let cli = Cli::parse();

    // `engram mcp` is real, ahead of the rest of the CLI, because the MCP server is the
    // guaranteed intent path and agents need something to connect to. Its backend is a client
    // of the daemon (step 6): the MCP process must never open the index itself, or it becomes
    // a second writer and breaks the invariant the storage design rests on.
    if matches!(cli.command, Command::Mcp) {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut server = engram_intent::mcp::Server::new(mcp_backend::DaemonBackend::new());
        if let Err(e) = engram_intent::mcp::serve(&mut server, stdin.lock(), stdout.lock()) {
            // stderr, never stdout: a client parses stdout as JSON-RPC, so a diagnostic there
            // would corrupt the stream and present as a protocol bug.
            eprintln!("engram mcp: {e}");
            std::process::exit(74); // EX_IOERR
        }
        return;
    }

    let name = match &cli.command {
        Command::Init => "init",
        Command::Status => "status",
        Command::Doctor => "doctor",
        Command::List { .. } => "list",
        Command::Show { .. } => "show",
        Command::Diff { .. } => "diff",
        Command::Restore { .. } => "restore",
        Command::Undo => "undo",
        Command::Extract { .. } => "extract",
        Command::Checkpoint { .. } => "checkpoint",
        Command::Pin { .. } => "pin",
        Command::Unpin { .. } => "unpin",
        Command::Policy { .. } => "policy",
        Command::Gc { .. } => "gc",
        Command::Forget { .. } => "forget",
        Command::Mcp => "mcp",
        Command::Daemon => "daemon",
    };

    if cli.json {
        println!(r#"{{"error":"unimplemented","command":"{name}","phase":1}}"#);
    } else {
        eprintln!("engram {name}: not implemented yet (scaffold).");
        eprintln!("Build order: docs/DESIGN-PHASE1.md §17.");
    }
    std::process::exit(70); // EX_SOFTWARE
}
