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
mod fork;
mod install;
mod mcp_backend;
mod private_fs;
mod render;
mod rewind;
mod supervise;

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
    Show {
        id: String,
        /// For a run started with `--record-args`: print the stored arguments (after the
        /// secret scanner and the flag mask). Local only; never synced.
        #[arg(long)]
        args: bool,
    },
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
    ///
    /// See also: `engram rewind`, which goes back to just before one prompt of a session.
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
    /// Run a command as a supervised child and record it as one intent: `engram run -- <command>`.
    ///
    /// Works for any program (an agent, a script, a build), with or without a session adapter.
    /// Engram takes a snapshot when the command starts and another when it ends, and records the
    /// command's working directory, agent name, label and exit status. `engram restore --before
    /// <run id>` then puts back what the run changed.
    ///
    /// The command's stdin, stdout and stderr are inherited untouched: there is no pty and no
    /// output capture, so interactive programs behave as they do without `engram`. The
    /// environment is passed on unchanged and nothing is added to it. Terminal signals reach the
    /// command; `engram run` forwards SIGINT, SIGQUIT, SIGHUP and SIGTERM sent to it and never
    /// escalates.
    ///
    /// Exit status: the command's own; 128+N when signal N ended it; 125 when `engram run` could
    /// not supervise (the command was NOT run); 126 when it cannot be executed; 127 when it was
    /// not found. A command that itself exits with 125, 126 or 127 is indistinguishable.
    ///
    /// Arguments are never stored or synced: only `argv[0]` (after the secret scanner) and the
    /// number of arguments are recorded. `--record-args` additionally stores the arguments
    /// locally, never synced, after the secret scanner and a mask for the value of flags named
    /// like a key, token, secret, password, auth or credential. The scanner knows token
    /// prefixes only: a secret in a positional argument or after a short flag such as `-p` is
    /// stored as typed.
    ///
    /// Cost: a run scans the repository twice (before and after); a large repository adds
    /// seconds at each end, and the first run in a repository attaches it first.
    ///
    /// Limits: attribution is by time window, so Engram cannot tell which process wrote a file
    /// and your own edits during the run are included. Files changed by another run that
    /// overlapped this one are listed as contested and never restored automatically. A signal
    /// handler replaces an inherited "ignore", so `nohup engram run -- job &` is not shielded
    /// from the hangup; use `engram run -- nohup job`.
    Run {
        /// Agent name to record. Default: the command name in lowercase. `claude` links the
        /// run to Claude Code sessions.
        #[arg(long)]
        agent: Option<String>,
        /// Name of the intent. Default: the command name. This is text you type: the secret
        /// scanner only knows token prefixes, so do not put a secret in it.
        #[arg(long)]
        label: Option<String>,
        /// Also store the command's arguments, in this machine's database only. They pass the
        /// secret scanner and a flag-name mask first, which reduce the exposure and do not
        /// close it.
        #[arg(long)]
        record_args: bool,
        /// Do not print the summary after the command ends. Refusals and failures are still
        /// printed.
        #[arg(long, short)]
        quiet: bool,
        /// The command and its arguments, after `--`.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<std::ffi::OsString>,
    },
    /// Reverse the last restore. Itself snapshotted first, so undo composes.
    ///
    /// See also: `engram rewind`, which goes back to just before one prompt of a session.
    Undo,
    /// Re-apply the restore that the last undo reversed.
    ///
    /// See also: `engram rewind`, which goes back to just before one prompt of a session.
    Redo,
    /// Go back to just before one prompt of an agent session, or just before an `engram run`.
    ///
    /// Without an action flag this lists: no `--session` lists the repository's sessions (agent
    /// sessions and runs), newest first; with `--session` it lists that session's prompts,
    /// newest first, with the files each changed and the snapshot taken before it. On a terminal
    /// it asks you to pick a session, a prompt and an action. With `--json`, or when stdin is
    /// not a terminal, it prints the list and exits 0.
    ///
    /// With `--code` the files come back: it is `engram restore --before <prompt>` over the
    /// files of that prompt and of every later prompt of the same session, so a rewind undoes
    /// the chosen prompt and everything after it. Files you changed that no prompt recorded are
    /// left alone. The plan is shown and you are asked to confirm (always, unless `--yes`). The
    /// state before a prompt is the newest snapshot at or before it, so it is approximate. A
    /// snapshot of the working tree is taken first and `engram undo` reverses the rewind. A run
    /// (`--session <run id>`, no `--to`) is rewound exactly as `engram restore --before <run id>`
    /// does, contested files and all.
    ///
    /// `--conversation` forks the conversation of a Claude Code session: a NEW transcript file
    /// holding the conversation up to just before the chosen prompt, with a new session id, in
    /// the same project directory. The original transcript is only read, never modified. It
    /// prints the exact `claude --resume` commands; Engram never runs `claude`. `--both` forks
    /// first, then restores the files; if the fork is refused no file is restored (exit 1), and
    /// if the files cannot be restored after the fork was made, the unused fork file is named
    /// (exit 3). A prompt is refused, with the reason and nothing written, when no transcript
    /// record maps to it, when it is the first prompt, or when the conversation before it ends
    /// in a tool call that has no result. Cursor sessions and runs have no conversation to fork.
    /// Best effort. Validated against synthetic fixtures only, never against a real Claude Code
    /// install.
    ///
    /// Engram restores files and forks a copy of the transcript; it cannot reconstruct the
    /// model's context, tool state or anything Claude Code keeps outside the transcript.
    ///
    /// `--dry-run` prints the plan and changes no file (it takes one snapshot of the working
    /// tree while planning, as `engram restore --dry-run` does). Prompt and run ids are the full
    /// ids this command prints. Exit status: 0 done, cancelled, or listed; 1 refused or failed,
    /// with nothing changed; 2 usage error; 3 `--both` made the fork but could not restore the files.
    ///
    /// See also: `engram restore --before`, `engram undo`.
    Rewind {
        /// The session to list or rewind: an agent session id, or the id of an `engram run`.
        #[arg(long)]
        session: Option<String>,
        /// The prompt to go back to just before (its full id). Not needed for a run.
        #[arg(long)]
        to: Option<String>,
        /// Restore the files.
        #[arg(long, group = "action")]
        code: bool,
        /// Fork the conversation (Claude Code only): a new transcript file, the original untouched.
        #[arg(long, group = "action")]
        conversation: bool,
        /// Fork the conversation, then restore the files.
        #[arg(long, group = "action")]
        both: bool,
        /// Skip the confirmation.
        #[arg(long, short)]
        yes: bool,
        /// Print the plan and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Most rows listed: sessions default 20, at most 100; prompts default 50, at most 200.
        #[arg(long)]
        limit: Option<u32>,
    },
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
    /// Structure of the code: dependency map, coupling, declared dependencies, symbols.
    Architecture {
        #[command(subcommand)]
        command: ArchitectureCommand,
    },
    /// Triage from git history and Engram's own records, one dimension at a time.
    Health {
        /// Files that change most, weighted by how much depends on them. The default.
        #[arg(long, group = "dimension")]
        hotspots: bool,
        /// Author distribution per file, from git commit metadata.
        #[arg(long, group = "dimension")]
        ownership: bool,
        /// Files nothing in this tree imports, by confidence tier. Candidates, not verdicts.
        #[arg(long = "dead-code", group = "dimension")]
        dead_code: bool,
        /// Commits, fix commits and files touched, per week.
        #[arg(long, group = "dimension")]
        trend: bool,
        /// Lead with one component dimension of the composite: churn, dependents,
        /// cochange_fanout, fix_history or ownership. `--hotspots` only; it changes which
        /// values are shown first, never the ordering.
        #[arg(long)]
        lens: Option<String>,
        /// Days of git history to consider. Default 90.
        #[arg(long)]
        window: Option<u32>,
        /// Rows to return. Default 50, maximum 500; above the maximum is an error, never a
        /// silent clamp.
        #[arg(long)]
        limit: Option<u32>,
        /// `text` (default), `dot` or `mermaid`. The graph formats apply to --hotspots only.
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// The whole graph at a chosen level: repository, modules, files or symbols.
    Graph {
        /// `repo`, `module`, `file` (default) or `symbol`.
        #[arg(long, default_value = "file")]
        level: String,
        /// Scope to one node and its neighbourhood: `file:src/a.rs`, `mod:src`, `sym:src/a.rs#work`.
        /// Required at the symbol level.
        #[arg(long)]
        focus: Option<String>,
        /// Hops out from --focus. Default 1, maximum 4.
        #[arg(long)]
        depth: Option<u32>,
        /// Nodes per page. Default 2000, maximum 5000.
        #[arg(long)]
        limit: Option<u32>,
        /// Continue from a previous page's `next_cursor`.
        #[arg(long)]
        cursor: Option<String>,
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

    /// Install engram on this machine: `local`, `client` (local plus metadata sync to a
    /// central server) or `server` (hands over to `engram-server install`).
    ///
    /// Plans first and prints the plan with --dry-run; a re-run with the same flags changes
    /// nothing. Never touches the index, `refs/engram/*`, backups or `daemon.lock`.
    Install {
        /// `local`, `client` or `server`. `server` must come right after `install`, so the
        /// server installer's flags are passed on untouched.
        #[arg(long, value_parser = ["local", "client", "server"])]
        mode: String,
        /// Where engram and engramd go. Default /usr/local/bin as root, else ~/.local/bin.
        #[arg(long)]
        prefix: Option<std::path::PathBuf>,
        /// The daemon's state directory. Default ENGRAM_STATE_DIR, else the platform default.
        #[arg(long)]
        state_dir: Option<std::path::PathBuf>,
        /// Run engramd under systemd or launchd (the default when one is present).
        #[arg(long, conflicts_with = "no_service")]
        service: bool,
        /// Keep the model where engram starts engramd when needed.
        #[arg(long)]
        no_service: bool,
        /// Client mode: the central server, e.g. https://engram.example.com.
        #[arg(long)]
        server_url: Option<String>,
        /// Client mode: how this machine appears in the server's device list.
        #[arg(long)]
        device_name: Option<String>,
        /// Client mode: a PEM file whose certificates become the only trusted roots.
        #[arg(long)]
        ca_bundle: Option<String>,
        /// Client mode: attach this repository and opt it in to sync. Repeatable; nothing is
        /// opted in unless named.
        #[arg(long)]
        enroll: Vec<std::path::PathBuf>,
        /// Client mode: enrolled repositories do not send prompt text.
        #[arg(long)]
        no_prompts: bool,
        /// Client mode: print the login URL and code instead of opening a browser.
        #[arg(long)]
        no_browser: bool,
        /// Do not ask before applying the plan.
        #[arg(long)]
        yes: bool,
        /// Print the plan and change nothing.
        #[arg(long)]
        dry_run: bool,
    },

    /// Sign this machine in to a central Engram server and switch it to client mode.
    ///
    /// Device login: the server shows a code to approve in the browser, signed in with your
    /// company SSO or GitHub. Nothing is sent until a repository is opted in with
    /// `engram sync enable`, and file contents, diffs and snapshots are never sent.
    Login {
        /// The server, e.g. https://engram.example.com. http:// only to this machine.
        url: String,
        /// How this machine appears in the server's device list. Default: the host name.
        #[arg(long)]
        device_name: Option<String>,
        /// A PEM file whose certificates become the only trusted roots for this server.
        #[arg(long)]
        ca_bundle: Option<String>,
        /// Print the URL and code instead of opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Sign out: back to local mode. Deletes everything queued for the server and the token.
    Logout,
    /// Per-repository sync of metadata to the central server.
    Sync {
        #[command(subcommand)]
        command: SyncCommand,
    },
}

#[derive(Subcommand)]
enum SyncCommand {
    /// Opt this repository in. Only events from now on are sent.
    Enable {
        /// Do not send intent titles, prompt bodies or checkpoint labels.
        #[arg(long)]
        no_prompts: bool,
        /// The name the team UI shows. Default: the directory name.
        #[arg(long)]
        display_name: Option<String>,
    },
    /// Opt this repository out and delete what is queued for it.
    Disable,
    /// Whether prompt text is sent for this repository.
    Prompts {
        #[arg(value_parser = ["include", "exclude"])]
        setting: String,
    },
    /// What is queued, what was sent, and any problem.
    Status,
    /// Events the server refused for good.
    DeadLetters {
        /// Remove them from the outbox.
        #[arg(long)]
        clear: bool,
        /// Do not ask before --clear.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum PolicyCommand {
    /// Why a given path is or is not captured.
    Explain { path: String },
}

#[derive(Subcommand)]
enum ArchitectureCommand {
    /// File dependency graph, grouped into communities.
    Map {
        /// `files` (default) or `communities`.
        #[arg(long, default_value = "files")]
        scope: String,
        /// Maximum import edges to load. Reaching it is reported as `edges_truncated`,
        /// never applied silently.
        #[arg(long)]
        limit: Option<u32>,
        /// `text` (default), `dot`, or `mermaid`.
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// Files that change together and have no import edge between them.
    Coupling {
        /// Pairs to return. Default and maximum 500.
        #[arg(long)]
        limit: Option<u32>,
        /// `text` (default), `dot`, or `mermaid`.
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// Declared third-party dependencies, from the manifests in the tree.
    Deps {
        /// `runtime`, `dev`, `build`, `optional` or `peer`.
        #[arg(long)]
        kind: Option<String>,
        /// Only this manifest.
        #[arg(long)]
        manifest: Option<String>,
        /// `text` (default). `dot` and `mermaid` are refused with a reason: a declared
        /// dependency list is a table, not a graph.
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// Symbols each file defines, and which files import each name.
    Symbols {
        /// One of the symbol kinds: `function`, `struct`, `class`, ...
        #[arg(long)]
        kind: Option<String>,
        /// Only files whose path contains this text.
        #[arg(long)]
        file: Option<String>,
        /// Only this exact symbol name.
        #[arg(long)]
        symbol: Option<String>,
        /// Declarations per page. Default 500, maximum 5000.
        #[arg(long)]
        limit: Option<u32>,
        /// Continue from a previous page's `next_cursor`.
        #[arg(long)]
        cursor: Option<String>,
        /// `text` (default). `dot` and `mermaid` are refused with a reason: Engram has no
        /// call edges to draw.
        #[arg(long, default_value = "text")]
        format: String,
    },
}

/// What `--format` asked for.
///
/// Parsed once, by one function, so that every new command answers an unknown token with the
/// same sentence `blast-radius` has always answered it with (AC-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Text,
    Dot,
    Mermaid,
}

fn parse_format(format: &str) -> Result<Format, ClientError> {
    match format {
        "text" => Ok(Format::Text),
        "dot" => Ok(Format::Dot),
        "mermaid" => Ok(Format::Mermaid),
        other => Err(ClientError::Config(format!(
            "unknown --format {other}; expected text, dot or mermaid"
        ))),
    }
}

/// Where the graph formats do apply, named in every refusal so the answer is actionable.
const GRAPH_FORMATS_APPLY_TO: &str = "Graph formats apply to `architecture map`, \
                                      `architecture coupling`, `health --hotspots`, \
                                      `engram graph`, and `engram blast-radius`.";

/// Refuse `dot`/`mermaid` for an answer that is a table, and say why rather than drawing a
/// degenerate one-node diagram.
fn not_a_graph(format: Format, subject: &str, because: &str) -> ClientError {
    let token = match format {
        Format::Dot => "dot",
        Format::Mermaid => "mermaid",
        Format::Text => "text",
    };
    ClientError::Config(format!(
        "--format {token} is not available for {subject}: {because}\n{GRAPH_FORMATS_APPLY_TO}"
    ))
}

/// Rebuild this invocation's own flags, so a renderer's `-- more:` line can be copied rather
/// than reconstructed from memory.
fn invocation(command: &str, flags: &[(&str, Option<String>)]) -> String {
    let mut out = command.to_owned();
    for (name, value) in flags {
        if let Some(value) = value {
            out.push(' ');
            out.push_str(name);
            out.push(' ');
            out.push_str(&render::shell_arg(value));
        }
    }
    out
}

fn main() -> std::process::ExitCode {
    // `engram install --mode server …` becomes `engram-server install …` before this binary
    // parses anything, so the server installer's flags reach it unchanged (design §10.1).
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let Some(rest) = install::server_delegation(&args) {
        let e = install::exec_server_installer(rest);
        eprintln!("engram: {e}");
        return std::process::ExitCode::FAILURE;
    }

    let cli = Cli::parse();

    // `engram mcp` speaks a different protocol on stdio and must not print anything else, so it
    // is handled before the ordinary client path.
    if matches!(cli.command, Command::Mcp) {
        return run_mcp();
    }

    // `engram run` returns the supervised command's exit status and writes only to stderr, so it
    // cannot go through the generic path below (which prints `{"error": …}` to stdout under
    // `--json` and always exits 1).
    if let Command::Run {
        agent,
        label,
        record_args,
        quiet,
        command,
    } = &cli.command
    {
        return supervise::run(supervise::Options {
            json: cli.json,
            repo: cli.repo.clone(),
            agent: agent.clone(),
            label: label.clone(),
            record_args: *record_args,
            quiet: *quiet,
            command: command.clone(),
        });
    }

    // `engram rewind` has exit codes of its own (2 for usage, 1 for a refusal).
    if let Command::Rewind {
        session,
        to,
        code,
        conversation,
        both,
        yes,
        dry_run,
        limit,
    } = &cli.command
    {
        let action = match (*code, *conversation, *both) {
            (true, _, _) => Some(rewind::Action::Code),
            (_, true, _) => Some(rewind::Action::Conversation),
            (_, _, true) => Some(rewind::Action::Both),
            _ => None,
        };
        return rewind::run(&rewind::Options {
            json: cli.json,
            repo: cli.repo.clone(),
            session: session.clone(),
            to: to.clone(),
            action,
            yes: *yes,
            dry_run: *dry_run,
            limit: *limit,
        });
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

/// `engram stop`: stop a running daemon, and never start one to do it.
///
/// It is also a service unit's `ExecStop`, so on a unit whose daemon already died it must leave
/// nothing behind: no daemon started outside the service manager, no file created.
fn stop(cli: &Cli) -> Result<(), ClientError> {
    let Some(mut c) = Client::connect_existing()? else {
        if cli.json {
            println!("{}", serde_json::json!({ "running": false }));
        } else {
            println!("Daemon is not running.");
        }
        return Ok(());
    };
    let r = c.call(Call::Shutdown)?;
    emit(cli, &r, |_| println!("Daemon stopped."));
    Ok(())
}

/// `engram install --mode local|client`. Runs before any daemon connection: the plan decides
/// whether a daemon is needed at all.
fn install_command(command: &Command) -> Result<(), ClientError> {
    let Command::Install {
        mode,
        prefix,
        state_dir,
        service,
        no_service,
        server_url,
        device_name,
        ca_bundle,
        enroll,
        no_prompts,
        no_browser,
        yes,
        dry_run,
    } = command
    else {
        unreachable!("only called for install");
    };
    let mode = match mode.as_str() {
        "local" => install::Mode::Local,
        "client" => install::Mode::Client,
        _ => {
            return Err(ClientError::Config(
                "--mode server must come right after `engram install` (engram install --mode \
                 server ...), so its flags reach engram-server install"
                    .into(),
            ));
        }
    };
    let opts = install::Options {
        mode,
        prefix: prefix.clone(),
        state_dir: state_dir.clone(),
        service: if *service {
            Some(true)
        } else if *no_service {
            Some(false)
        } else {
            None
        },
        server_url: server_url.clone(),
        device_name: device_name.clone(),
        ca_bundle: ca_bundle.clone(),
        enroll: enroll.clone(),
        no_prompts: *no_prompts,
        no_browser: *no_browser,
    };
    install::run(opts, *yes, *dry_run)
}

fn run(cli: &Cli) -> Result<(), ClientError> {
    if matches!(cli.command, Command::Stop) {
        return stop(cli);
    }
    if matches!(cli.command, Command::Install { .. }) {
        return install_command(&cli.command);
    }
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
        Command::Show { id, args: true } => {
            let r = c.call(Call::RunArgs { id: id.clone() })?;
            emit(cli, &r, |r| {
                if let Response::RunArgs(args) = r {
                    render::run_args(args);
                }
            });
        }
        Command::Show { id, args: false } => {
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
                        render::plan_for(p, Some((id, *before)));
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
                render::plan_for(p, Some((id, *before)));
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
                requested_by: None,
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
        // The three views. Each arm does the same three things and nothing else: parse
        // `--format`, build the `Call` with **every** flag the command took, and hand the
        // response to its renderer. No validation here — the daemon owns it, so the same
        // mistake made over HTTP and from a terminal gets the same sentence back.
        Command::Architecture { command } => match command {
            ArchitectureCommand::Map {
                scope,
                limit,
                format,
            } => {
                let format = parse_format(format)?;
                let r = c.call(Call::ArchMap {
                    path: repo,
                    scope: Some(scope.clone()),
                    limit: *limit,
                })?;
                let Response::ArchMap(m) = &r else {
                    return Err(ClientError::Config("unexpected reply".into()));
                };
                match format {
                    Format::Dot => print!("{}", m.to_dot()),
                    Format::Mermaid => print!("{}", m.to_mermaid()),
                    Format::Text => emit(cli, &r, |r| {
                        if let Response::ArchMap(m) = r {
                            render::architecture_map(m);
                        }
                    }),
                }
            }
            ArchitectureCommand::Coupling { limit, format } => {
                let format = parse_format(format)?;
                let r = c.call(Call::ArchCoupling {
                    path: repo,
                    limit: *limit,
                })?;
                let Response::ArchCoupling(p) = &r else {
                    return Err(ClientError::Config("unexpected reply".into()));
                };
                match format {
                    Format::Dot => print!("{}", p.to_dot()),
                    Format::Mermaid => print!("{}", p.to_mermaid()),
                    Format::Text => emit(cli, &r, |r| {
                        if let Response::ArchCoupling(p) = r {
                            render::architecture_coupling(p);
                        }
                    }),
                }
            }
            ArchitectureCommand::Deps {
                kind,
                manifest,
                format,
            } => {
                let format = parse_format(format)?;
                if format != Format::Text {
                    return Err(not_a_graph(
                        format,
                        "`architecture deps`",
                        "this is a list of what the manifests declare, which is a table rather \
                         than a graph. Engram resolves no dependency tree, so there are no edges \
                         between these names to draw.",
                    ));
                }
                let r = c.call(Call::ArchDeps {
                    path: repo,
                    kind: kind.clone(),
                    manifest: manifest.clone(),
                })?;
                emit(cli, &r, |r| {
                    if let Response::ArchDeps(d) = r {
                        render::architecture_deps(d);
                    }
                });
            }
            ArchitectureCommand::Symbols {
                kind,
                file,
                symbol,
                limit,
                cursor,
                format,
            } => {
                let format = parse_format(format)?;
                if format != Format::Text {
                    return Err(not_a_graph(
                        format,
                        "`architecture symbols`",
                        "this is a definition and import-name index, not a graph. Engram never \
                         sees call sites, so there are no call edges to draw.",
                    ));
                }
                let more = invocation(
                    "engram architecture symbols",
                    &[
                        ("--repo", repo.clone()),
                        ("--kind", kind.clone()),
                        ("--file", file.clone()),
                        ("--symbol", symbol.clone()),
                        ("--limit", limit.map(|n| n.to_string())),
                    ],
                );
                let r = c.call(Call::ArchSymbols {
                    path: repo,
                    kind: kind.clone(),
                    file: file.clone(),
                    symbol: symbol.clone(),
                    limit: *limit,
                    cursor: cursor.clone(),
                })?;
                emit(cli, &r, |r| {
                    if let Response::ArchSymbols(s) = r {
                        render::architecture_symbols(s, &more);
                    }
                });
            }
        },
        Command::Health {
            hotspots,
            ownership,
            dead_code,
            trend,
            lens,
            window,
            limit,
            format,
        } => {
            // Zero dimension flags means `--hotspots`; two is a clap error, because the group
            // they share is not `multiple`. The default is spelled out here rather than left to
            // the daemon's own so the two surfaces cannot drift apart.
            let dimension = match (*hotspots, *ownership, *dead_code, *trend) {
                (_, true, _, _) => "ownership",
                (_, _, true, _) => "dead_code",
                (_, _, _, true) => "trend",
                // `--hotspots`, and equally no dimension flag at all.
                (true | false, ..) => "hotspots",
            };
            let format = parse_format(format)?;
            if format != Format::Text && dimension != "hotspots" {
                return Err(not_a_graph(
                    format,
                    &format!("--{}", dimension.replace('_', "-")),
                    match dimension {
                        "ownership" => {
                            "an author distribution is a table, not a graph. --hotspots draws a \
                             file with its dependents."
                        }
                        "dead_code" => {
                            "a list of candidates is a table, not a graph — and the candidates \
                             are the files with no import edge, so there is nothing to connect \
                             them with."
                        }
                        _ => {
                            "a series of weekly buckets is a table, not a graph. --hotspots draws \
                             a file with its dependents."
                        }
                    },
                ));
            }
            let r = c.call(Call::HealthReport {
                path: repo,
                dimension: Some(dimension.to_owned()),
                window_days: *window,
                lens: lens.clone(),
                limit: *limit,
            })?;
            let Response::Health(h) = &r else {
                return Err(ClientError::Config("unexpected reply".into()));
            };
            match format {
                Format::Dot => print!("{}", h.to_dot()),
                Format::Mermaid => print!("{}", h.to_mermaid()),
                Format::Text => emit(cli, &r, |r| {
                    if let Response::Health(h) = r {
                        match h.dimension.as_str() {
                            "ownership" => render::health_ownership(h),
                            "dead_code" => render::health_dead_code(h),
                            "trend" => render::health_trend(h),
                            _ => render::health_hotspots(h),
                        }
                    }
                }),
            }
        }
        Command::Graph {
            level,
            focus,
            depth,
            limit,
            cursor,
            format,
        } => {
            let format = parse_format(format)?;
            let more = invocation(
                "engram graph",
                &[
                    ("--repo", repo.clone()),
                    ("--level", Some(level.clone())),
                    ("--focus", focus.clone()),
                    ("--depth", depth.map(|n| n.to_string())),
                    ("--limit", limit.map(|n| n.to_string())),
                ],
            );
            let r = c.call(Call::GraphLevel {
                path: repo,
                level: Some(level.clone()),
                focus: focus.clone(),
                depth: *depth,
                limit: *limit,
                cursor: cursor.clone(),
            })?;
            let Response::Graph(g) = &r else {
                return Err(ClientError::Config("unexpected reply".into()));
            };
            match format {
                Format::Dot => print!("{}", g.to_dot()),
                Format::Mermaid => print!("{}", g.to_mermaid()),
                Format::Text => emit(cli, &r, |r| {
                    if let Response::Graph(g) = r {
                        render::graph_level(g, &more);
                    }
                }),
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
        Command::Login {
            url,
            device_name,
            ca_bundle,
            no_browser,
        } => login(
            cli.json,
            &mut c,
            url,
            device_name.clone(),
            ca_bundle.clone(),
            *no_browser,
        )?,
        Command::Logout => {
            let r = c.call(Call::SyncLogout)?;
            emit(cli, &r, |r| {
                println!("Signed out. This machine is in local mode; nothing further leaves it.");
                if let Response::SyncCleared(c) = r {
                    println!(
                        "Deleted {} queued event(s) that had not reached the server.",
                        c.removed
                    );
                }
            });
        }
        Command::Sync { command } => {
            let here = || -> Result<String, ClientError> {
                Ok(match &repo {
                    Some(r) => r.clone(),
                    None => std::env::current_dir()
                        .map_err(|e| ClientError::Config(e.to_string()))?
                        .display()
                        .to_string(),
                })
            };
            match command {
                SyncCommand::Enable {
                    no_prompts,
                    display_name,
                } => {
                    let r = c.call(Call::SyncEnable {
                        path: Some(here()?),
                        prompts: no_prompts.then(|| "exclude".to_owned()),
                        display_name: display_name.clone(),
                    })?;
                    emit(cli, &r, |r| {
                        if let Response::SyncRepo(info) = r {
                            render::sync_repo("Sync enabled for", info);
                        }
                    });
                }
                SyncCommand::Disable => {
                    let r = c.call(Call::SyncDisable {
                        path: Some(here()?),
                    })?;
                    emit(cli, &r, |r| {
                        if let Response::SyncRepo(info) = r {
                            render::sync_repo("Sync disabled for", info);
                        }
                    });
                }
                SyncCommand::Prompts { setting } => {
                    let r = c.call(Call::SyncPrompts {
                        path: Some(here()?),
                        prompts: setting.clone(),
                    })?;
                    emit(cli, &r, |r| {
                        if let Response::SyncRepo(info) = r {
                            render::sync_repo("Prompt setting changed for", info);
                        }
                    });
                }
                SyncCommand::Status => {
                    let r = c.call(Call::SyncStatus)?;
                    emit(cli, &r, |r| {
                        if let Response::SyncStatus(s) = r {
                            render::sync_status(s);
                        }
                    });
                }
                SyncCommand::DeadLetters { clear, yes } => {
                    if *clear {
                        if !*yes && !confirm("Remove every dead letter from the outbox?")? {
                            println!("Nothing was removed.");
                            return Ok(());
                        }
                        let r = c.call(Call::SyncClearDead)?;
                        emit(cli, &r, |r| {
                            if let Response::SyncCleared(c) = r {
                                println!("Removed {} dead letter(s).", c.removed);
                            }
                        });
                    } else {
                        let r = c.call(Call::SyncDeadLetters)?;
                        emit(cli, &r, |r| {
                            if let Response::SyncDeadLetters(rows) = r {
                                render::dead_letters(rows);
                            }
                        });
                    }
                }
            }
        }
        Command::Stop
        | Command::Mcp
        | Command::Install { .. }
        | Command::Run { .. }
        | Command::Rewind { .. } => {
            unreachable!("handled before connecting")
        }
    }
    Ok(())
}

/// `engram login`: start a device login, show the code, open the page, poll to the end.
///
/// Every URL and string printed here was validated by the daemon, which made the HTTP calls;
/// the browser is opened with the URL as one argv element (never through a shell), and only
/// after a second check that needs no network code: an `http://`/`https://` prefix and no byte
/// outside `0x21..=0x7e`.
fn login(
    json: bool,
    c: &mut Client,
    url: &str,
    device_name: Option<String>,
    ca_bundle: Option<String>,
    no_browser: bool,
) -> Result<(), ClientError> {
    let r = c.call(Call::SyncLoginStart {
        server_url: url.to_owned(),
        device_name,
        ca_bundle,
    })?;
    let Response::SyncLogin(info) = &r else {
        return Err(ClientError::Config("unexpected reply to a login".into()));
    };
    let open = info
        .verification_uri_complete
        .clone()
        .unwrap_or_else(|| info.verification_uri.clone());
    if json {
        emit_as(json, &r, |_| {});
    } else {
        println!("To sign this device in to {}, open", info.server_url);
        println!();
        println!("  {}", info.verification_uri);
        println!();
        println!("and enter the code   {}", info.user_code);
        println!();
    }
    if !no_browser && has_display() && safe_to_open(&open) && open_browser(&open) && !json {
        println!("(Opened it in your browser.)");
    }
    if !json {
        println!("Waiting for approval…");
    }
    let started = std::time::Instant::now();
    let deadline = std::time::Duration::from_secs(info.expires_in_secs.min(600));
    let mut interval = std::time::Duration::from_secs(info.interval_secs.max(1));
    loop {
        std::thread::sleep(interval);
        if started.elapsed() > deadline {
            return Err(ClientError::Config(
                "the login code expired before it was approved; run `engram login` again".into(),
            ));
        }
        let r = c.call(Call::SyncLoginPoll)?;
        let Response::SyncPoll(p) = &r else {
            return Err(ClientError::Config(
                "unexpected reply to a login poll".into(),
            ));
        };
        match p.state.as_str() {
            "pending" | "retry" => {}
            "slow_down" => interval += std::time::Duration::from_secs(5),
            "denied" => {
                return Err(ClientError::Config(
                    "the login was denied on the server; nothing was changed".into(),
                ));
            }
            "expired" => {
                return Err(ClientError::Config(
                    "the login code expired before it was approved; run `engram login` again"
                        .into(),
                ));
            }
            "approved" => {
                emit_as(json, &r, |_| {
                    println!();
                    println!(
                        "Signed in as {} on {}. If that is not you, run 'engram logout' now.",
                        p.identity.as_deref().unwrap_or("?"),
                        p.server_url.as_deref().unwrap_or(url)
                    );
                    println!();
                    println!(
                        "Nothing is sent until you opt a repository in: `engram sync enable`."
                    );
                });
                return Ok(());
            }
            other => {
                return Err(ClientError::Config(format!(
                    "unexpected login state {other:?}"
                )));
            }
        }
    }
}

/// The CLI's own check before handing a URL to the OS, independent of the daemon's.
fn safe_to_open(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// Whether a browser could plausibly be shown: on Linux only with a display.
fn has_display() -> bool {
    if cfg!(target_os = "linux") {
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
    } else {
        true
    }
}

/// Print either JSON or the human rendering.
fn emit(cli: &Cli, response: &Response, human: impl FnOnce(&Response)) {
    emit_as(cli.json, response, human);
}

fn emit_as(json: bool, response: &Response, human: impl FnOnce(&Response)) {
    if json {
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
