//! The `engram` CLI.
//!
//! Phase 1 ships no UI, so this is the product. The acceptance test from
//! `docs/DESIGN-PHASE1.md` §1 is that this sequence takes under ten seconds from a cold start,
//! with nothing else in the working tree disturbed:
//!
//! ```text
//! engram list                      # find the session by its prompt
//! engram diff <id>                 # see what it did
//! engram restore --before <id>     # put it back
//! engram undo                      # and that was reversible
//! ```

#![forbid(unsafe_code)]

mod client;
mod mcp_backend;
mod render;

use clap::{Parser, Subcommand};
use engram_rpc::{Call, Response};

use client::{Client, ClientError};

#[derive(Parser)]
#[command(
    name = "engram",
    about = "Intent-centric time machine for AI-heavy development",
    version
)]
struct Cli {
    /// Machine-readable output. Every command supports it; the IDE extension uses nothing else.
    #[arg(long, global = true)]
    json: bool,

    /// Repository to act on. Defaults to the only attached one.
    #[arg(long, global = true)]
    repo: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start watching this repository.
    Init,
    /// Stop watching a repository.
    Detach,
    /// Show what the daemon is doing.
    Status,
    /// Diagnose setup problems.
    Doctor,

    /// Intents, newest first. The homepage.
    List {
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// One intent in detail.
    Show { id: String },
    /// Snapshots, newest first.
    Snapshots {
        #[arg(long)]
        limit: Option<u32>,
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
        /// Print the plan and touch nothing.
        #[arg(long)]
        dry_run: bool,
        /// Skip confirmation.
        #[arg(long, short)]
        yes: bool,
        /// Proceed even mid-merge or mid-rebase.
        #[arg(long)]
        force: bool,
    },
    /// Reverse the last restore. Itself snapshotted first, so undo composes.
    Undo,
    /// Re-apply the restore that the last undo reversed.
    Redo,
    /// Keep a snapshot regardless of retention.
    Pin { id: String },
    /// Return a snapshot to the retention policy.
    Unpin { id: String },
    /// Drop snapshots the retention policy has released.
    Gc {
        /// Report what would go and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Keep everything newer than this many days. Default 14.
        #[arg(long)]
        keep_days: Option<u32>,
        /// Thin session interiors older than this many days. Default 30.
        #[arg(long)]
        thin_days: Option<u32>,
        /// Ceiling on snapshots kept per repository.
        #[arg(long)]
        max: Option<u32>,
    },
    /// Files outside a change set that historically moved with it.
    BlastRadius {
        /// An intent or snapshot id. Omit when using --paths.
        id: Option<String>,
        /// Compute the radius around these paths instead.
        #[arg(long = "paths")]
        paths: Vec<String>,
        #[arg(long)]
        limit: Option<u32>,
        /// `text` (default), `dot`, or `mermaid`.
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// Read agent session logs and ingest what they describe.
    Adapters,
    /// Restores an agent has not been told about yet.
    Notices,
    /// Snapshot now.
    Checkpoint {
        #[arg(long, short)]
        message: Option<String>,
    },

    /// Why a path is or is not captured.
    Policy {
        #[command(subcommand)]
        command: PolicyCommand,
    },

    /// Open the web UI, or print its URL.
    Ui {
        /// Print the URL instead of opening a browser.
        #[arg(long)]
        print: bool,
    },
    /// Run as an MCP server on stdio. The guaranteed intent path.
    Mcp,
    /// Stop the daemon.
    Stop,
}

#[derive(Subcommand)]
enum PolicyCommand {
    /// Why a given path is or is not captured.
    Explain { path: String },
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();

    // `engram mcp` speaks a different protocol on stdio and must not print anything else, so it
    // is handled before the ordinary client path.
    if matches!(cli.command, Command::Mcp) {
        return run_mcp();
    }

    match run(&cli) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            if cli.json {
                println!("{}", serde_json::json!({ "error": e.to_string() }));
            } else {
                eprintln!("engram: {e}");
            }
            std::process::ExitCode::FAILURE
        }
    }
}

fn run_mcp() -> std::process::ExitCode {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut server = engram_intent::mcp::Server::new(mcp_backend::DaemonBackend::new());
    if let Err(e) = engram_intent::mcp::serve(&mut server, stdin.lock(), stdout.lock()) {
        // stderr, never stdout: the client parses stdout as JSON-RPC.
        eprintln!("engram mcp: {e}");
        return std::process::ExitCode::from(74); // EX_IOERR
    }
    std::process::ExitCode::SUCCESS
}

fn run(cli: &Cli) -> Result<(), ClientError> {
    let mut c = Client::connect()?;
    let repo = cli.repo.clone();

    match &cli.command {
        Command::Init => {
            let cwd = std::env::current_dir()
                .map_err(|e| ClientError::Config(e.to_string()))?
                .display()
                .to_string();
            let r = c.call(Call::RepoAttach {
                path: repo.unwrap_or(cwd),
            })?;
            emit(cli, &r, |r| {
                if let Response::Attached(info) = r {
                    if info.watching {
                        println!("Watching {}", info.root);
                        println!();
                        println!("Edits are grouped into bursts and snapshotted as they settle.");
                        println!("Nothing touches your branch, HEAD or the index.");
                    } else {
                        // Never claim to be watching when we are not: the whole value proposition
                        // is that edits get captured.
                        println!("Attached {} — but the watcher did not start.", info.root);
                        println!("Edits are NOT being captured. Run `engram doctor` for details.");
                    }
                    println!();
                    println!("  engram list       see what has been recorded");
                    println!("  engram status     check the daemon");
                }
            });
        }
        Command::Detach => {
            let cwd = std::env::current_dir()
                .map_err(|e| ClientError::Config(e.to_string()))?
                .display()
                .to_string();
            let r = c.call(Call::RepoDetach {
                path: repo.unwrap_or(cwd),
            })?;
            emit(cli, &r, |_| println!("Stopped watching."));
        }
        Command::Status => {
            let r = c.call(Call::RepoStatus { path: repo })?;
            emit(cli, &r, |r| {
                if let Response::Status(repos) = r {
                    render::status(repos);
                }
            });
        }
        Command::Doctor => {
            let r = c.call(Call::DoctorRun { path: repo })?;
            emit(cli, &r, |r| {
                if let Response::Doctor(d) = r {
                    render::doctor(d);
                }
            });
        }
        Command::List { limit, cursor } => {
            let r = c.call(Call::IntentList {
                path: repo,
                limit: *limit,
                cursor: cursor.clone(),
            })?;
            emit(cli, &r, |r| {
                if let Response::Intents(page) = r {
                    render::intents(page);
                }
            });
        }
        Command::Show { id } => {
            let r = c.call(Call::IntentGet { id: id.clone() })?;
            emit(cli, &r, |r| {
                if let Response::Intent(d) = r {
                    render::intent_detail(d);
                }
            });
        }
        Command::Snapshots { limit } => {
            let r = c.call(Call::SnapshotList {
                path: repo,
                limit: *limit,
            })?;
            emit(cli, &r, |r| {
                if let Response::Snapshots(list) = r {
                    render::snapshots(list);
                }
            });
        }
        Command::Diff { id, vs, path, stat } => {
            let r = c.call(Call::SnapshotDiff {
                path: repo,
                id: id.clone(),
                vs: vs.clone(),
                path_filter: path.clone(),
                stat: *stat,
            })?;
            emit(cli, &r, |r| {
                if let Response::Diff(d) = r {
                    render::diff(d);
                }
            });
        }
        Command::Restore {
            id,
            before,
            paths,
            dry_run,
            yes,
            force,
        } => {
            let plan = c.call(Call::RestorePlan {
                path: repo.clone(),
                id: id.clone(),
                before: *before,
                paths: paths.clone(),
            })?;
            let Response::Plan(p) = &plan else {
                return Err(ClientError::Config("unexpected reply".into()));
            };

            if *dry_run {
                emit(cli, &plan, |r| {
                    if let Response::Plan(p) = r {
                        render::plan(p);
                    }
                });
                return Ok(());
            }
            if p.ops == 0 {
                emit(cli, &plan, |r| {
                    if let Response::Plan(p) = r {
                        render::plan(p);
                    }
                });
                return Ok(());
            }

            // Confirmation is required for large plans even though a restore is reversible: a
            // 4000-file change the user did not expect is indistinguishable from data loss in
            // the moment.
            if !yes && p.needs_confirmation && !cli.json {
                render::plan(p);
                println!();
                if !confirm(&format!("Restore {} file(s)?", p.ops))? {
                    println!("Nothing changed.");
                    return Ok(());
                }
            }

            let r = c.call(Call::RestoreApply {
                path: repo.clone(),
                id: id.clone(),
                before: *before,
                paths: paths.clone(),
                force: *force,
            })?;
            emit(cli, &r, |r| {
                if let Response::Restored(res) = r {
                    render::restored(res);
                }
            });
        }
        Command::Undo => {
            let r = c.call(Call::RestoreUndo { path: repo })?;
            emit(cli, &r, |r| {
                if let Response::Restored(res) = r {
                    render::restored(res);
                }
            });
        }
        Command::Redo => {
            let r = c.call(Call::RestoreRedo { path: repo })?;
            emit(cli, &r, |r| {
                if let Response::Restored(res) = r {
                    render::restored(res);
                }
            });
        }
        Command::Pin { id } | Command::Unpin { id } => {
            let pinned = matches!(&cli.command, Command::Pin { .. });
            let r = c.call(Call::SnapshotPin {
                path: repo,
                id: id.clone(),
                pinned,
            })?;
            emit(cli, &r, |r| {
                if let Response::Snapshot(s) = r {
                    if pinned {
                        println!(
                            "Pinned snapshot {} — retention will not drop it.",
                            render::short(&s.id)
                        );
                    } else {
                        println!(
                            "Unpinned snapshot {} — it is subject to retention again.",
                            render::short(&s.id)
                        );
                    }
                }
            });
        }
        Command::Gc {
            dry_run,
            keep_days,
            thin_days,
            max,
        } => {
            // A sweep deletes snapshots for good, so an interactive run previews first and
            // asks. `--dry-run` skips straight to the report; `--json` implies a script,
            // which is presumed to know what it asked for.
            if !dry_run && !cli.json {
                let preview = c.call(Call::GcRun {
                    path: repo.clone(),
                    dry_run: true,
                    keep_days: *keep_days,
                    thin_days: *thin_days,
                    max_snapshots: *max,
                })?;
                let Response::Gc(g) = &preview else {
                    return Err(ClientError::Config("unexpected reply".into()));
                };
                render::gc(g);
                if g.candidates.is_empty() {
                    return Ok(());
                }
                println!();
                if !confirm(&format!(
                    "Delete {} snapshot(s)? This cannot be undone.",
                    g.candidates.len()
                ))? {
                    println!("Nothing changed.");
                    return Ok(());
                }
            }

            let r = c.call(Call::GcRun {
                path: repo,
                dry_run: *dry_run,
                keep_days: *keep_days,
                thin_days: *thin_days,
                max_snapshots: *max,
            })?;
            emit(cli, &r, |r| {
                if let Response::Gc(g) = r {
                    render::gc(g);
                }
            });
        }
        Command::BlastRadius {
            id,
            paths,
            limit,
            format,
        } => {
            let r = c.call(Call::BlastRadius {
                path: repo,
                id: id.clone(),
                paths: paths.clone(),
                limit: *limit,
            })?;
            let Response::Blast(b) = &r else {
                return Err(ClientError::Config("unexpected reply".into()));
            };
            // The graph formats are the whole point of `--format`, so they bypass `--json`
            // rather than being nested inside it.
            match format.as_str() {
                "dot" => print!("{}", b.to_dot()),
                "mermaid" => print!("{}", b.to_mermaid()),
                "text" => emit(cli, &r, |r| {
                    if let Response::Blast(b) = r {
                        render::blast(b);
                    }
                }),
                other => {
                    return Err(ClientError::Config(format!(
                        "unknown --format {other}; expected text, dot or mermaid"
                    )));
                }
            }
        }
        Command::Adapters => {
            let r = c.call(Call::AdapterSync { path: repo })?;
            emit(cli, &r, |r| {
                if let Response::Adapters(a) = r {
                    render::adapters(a);
                }
            });
        }
        Command::Notices => {
            // Looking, not taking: `engram notices` must not spend one of an agent's three
            // deliveries.
            let r = c.call(Call::NoticeList {
                path: repo,
                consume: false,
            })?;
            emit(cli, &r, |r| {
                if let Response::Notices(n) = r {
                    render::notices(n);
                }
            });
        }
        Command::Checkpoint { message } => {
            let r = c.call(Call::SnapshotCheckpoint {
                path: repo,
                intent_id: None,
                label: message.clone(),
            })?;
            emit(cli, &r, |r| {
                if let Response::Snapshot(s) = r {
                    println!("Snapshot {} — {} file(s).", render::short(&s.id), s.files);
                    if s.omissions > 0 {
                        println!(
                            "{} path(s) were not captured; run `engram policy explain <path>`.",
                            s.omissions
                        );
                    }
                }
            });
        }
        Command::Policy { command } => match command {
            PolicyCommand::Explain { path } => {
                let r = c.call(Call::PolicyExplain {
                    path: repo,
                    target: path.clone(),
                })?;
                emit(cli, &r, |r| {
                    if let Response::Policy(p) = r {
                        render::policy(p);
                    }
                });
            }
        },
        Command::Ui { print } => {
            // Ensure the daemon is up, which is what starts the UI server and mints the token.
            c.call(Call::RepoStatus { path: None })?;
            let url = client::ui_url()?;
            if *print || !open_browser(&url) {
                println!("{url}");
                println!();
                println!("The token in that URL is this daemon's; it changes when the daemon");
                println!("restarts. The server listens on loopback only — to reach it from");
                println!("another machine, forward the port over SSH:");
                println!();
                let port = url
                    .split(':')
                    .nth(2)
                    .and_then(|s| s.split('/').next())
                    .unwrap_or("PORT");
                println!("  ssh -N -L {port}:127.0.0.1:{port} <user>@<host>");
            }
        }
        Command::Stop => {
            let r = c.call(Call::Shutdown)?;
            emit(cli, &r, |_| println!("Daemon stopped."));
        }
        Command::Mcp => unreachable!("handled before connecting"),
    }
    Ok(())
}

/// Print either JSON or the human rendering.
fn emit(cli: &Cli, response: &Response, human: impl FnOnce(&Response)) {
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(response)
                .unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
        );
    } else {
        human(response);
    }
}

/// Open a URL in the platform browser. Returns false if we could not.
fn open_browser(url: &str) -> bool {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Ask for a yes.
///
/// Defaults to no on anything ambiguous, and on a non-interactive stdin: a restore that proceeds
/// because a prompt was piped into it would be the worst possible interpretation of silence.
fn confirm(question: &str) -> Result<bool, ClientError> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return Err(ClientError::Config(format!(
            "{question} — not a terminal, so nothing was changed. Re-run with --yes to confirm."
        )));
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush().ok();
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| ClientError::Config(e.to_string()))?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}
