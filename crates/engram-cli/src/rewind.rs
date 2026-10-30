//! `engram rewind`: go back to just before one prompt of an agent session or one `engram run`.
//!
//! List mode shows sessions, then the prompts of one session, newest first, with the files each
//! changed and the snapshot taken before it. An action mode applies one of three actions to a
//! chosen prompt. The **code** action is `restore --before` over the files of the chosen prompt
//! and every later prompt of the same session, with the planned paths pinned, the plan shown and
//! a confirmation required unless `--yes`. Nothing in the restore is weakened: the daemon still
//! captures the `pre_restore` snapshot, `engram undo` still reverses it, and the MCP approval
//! gate is not involved (`requested_by` stays unset, so it is recorded as `cli`).
//!
//! The **conversation** action forks a Claude Code transcript (`crate::fork`): a new file, the
//! original never modified. `--both` forks first, then restores the files; a fork that fails
//! leaves the files alone (exit 1), a restore that fails after the fork leaves an unused fork
//! file (exit 3).
//!
//! Every time shown is `<relative> (<UTC>)`. The CLI has no time zone database.
use std::collections::BTreeSet;
use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;

use engram_rpc::{
    Call, ErrorKind, PlanResult, PromptRow, Response, RestoreResult, SessionSummary, SessionView,
};

use crate::client::{Client, ClientError};
use crate::render;

/// The limits that hold for every way of using `rewind`. Printed on every plan and every list.
pub const LIMITS: &str = "Engram restores files and forks a copy of the transcript; it cannot \
reconstruct the model's context, tool state or anything Claude Code keeps outside the transcript.";

/// What the conversation fork is, wherever it is offered.
pub const FORK_LABEL: &str = "Best effort. Validated against synthetic fixtures only, never against a real Claude Code install.";

/// Sessions listed: default and largest `--limit`.
const SESSIONS_DEFAULT: u32 = 20;
const SESSIONS_MAX: u32 = 100;
/// Prompts listed: default and largest `--limit`.
const PROMPTS_DEFAULT: u32 = 50;
const PROMPTS_MAX: u32 = 200;
/// What the code action asks the daemon for: the chosen prompt and everything newer.
const CODE_PROMPTS: u32 = 200;
const CODE_FILES: u32 = 5_000;
/// Invalid answers the picker accepts before it gives up.
const PICK_TRIES: usize = 3;
/// Files named on a list row.
const FILES_SHOWN: usize = 2;
/// Characters of a title shown on a list row.
const TITLE_SHOWN: usize = 72;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Code,
    Conversation,
    Both,
}

pub struct Options {
    pub json: bool,
    pub repo: Option<String>,
    pub session: Option<String>,
    pub to: Option<String>,
    pub action: Option<Action>,
    pub yes: bool,
    pub dry_run: bool,
    pub limit: Option<u32>,
}

/// Why a rewind stopped, and with which exit code (design 7.2): 1 refused or failed with nothing
/// changed, 2 usage.
struct Failure {
    code: u8,
    message: String,
}

type Step<T> = Result<T, Failure>;

fn refused(message: impl Into<String>) -> Failure {
    Failure {
        code: 1,
        message: message.into(),
    }
}

fn usage(message: impl Into<String>) -> Failure {
    Failure {
        code: 2,
        message: message.into(),
    }
}

impl From<ClientError> for Failure {
    fn from(e: ClientError) -> Self {
        refused(e.to_string())
    }
}

/// Print to stdout without panicking when the reader has gone away (`engram rewind | head`).
macro_rules! say {
    () => { { let _ = writeln!(std::io::stdout()); } };
    ($($arg:tt)*) => { { let _ = writeln!(std::io::stdout(), $($arg)*); } };
}

/// Entry point. Returns the exit code: 0 success, cancel and list mode; 1 refused or failed with
/// nothing changed; 2 usage error.
pub fn run(o: &Options) -> ExitCode {
    match go(o) {
        Ok(code) => ExitCode::from(code),
        Err(f) => {
            if o.json {
                say!("{}", serde_json::json!({ "error": f.message }));
            } else {
                let _ = writeln!(std::io::stderr(), "engram rewind: {}", f.message);
            }
            ExitCode::from(f.code)
        }
    }
}

fn go(o: &Options) -> Step<u8> {
    check_usage(o)?;
    let interactive = o.action.is_none() && is_interactive(o);
    let mut c = Client::connect()?;
    // So a session that just ended is listed. The daemon does the same every minute, and the
    // call is idempotent; a failure here only means the list may be a minute old.
    let _ = c.call(Call::AdapterSync {
        path: o.repo.clone(),
    });
    match (o.session.as_deref(), o.action) {
        (None, None) => list_sessions(&mut c, o, interactive),
        (Some(session), None) => list_prompts(&mut c, o, session, interactive),
        (Some(session), Some(action)) => act(&mut c, o, session, o.to.as_deref(), action),
        (None, Some(_)) => unreachable!("usage check requires --session with an action"),
    }
}

/// Usage errors, before any daemon contact (exit 2).
fn check_usage(o: &Options) -> Step<()> {
    let max = if o.session.is_some() {
        PROMPTS_MAX
    } else {
        SESSIONS_MAX
    };
    match o.limit {
        Some(0) => {
            return Err(usage(format!(
                "--limit must be at least 1 and at most {max}"
            )));
        }
        Some(n) if n > max => {
            return Err(usage(format!("--limit {n} is above the maximum of {max}")));
        }
        _ => {}
    }
    if o.to.is_some() && o.action.is_none() {
        return Err(usage(
            "--to needs an action: add --code, --conversation or --both",
        ));
    }
    if o.to.is_some() && o.session.is_none() {
        return Err(usage(
            "--to needs --session <id> (list sessions with `engram rewind`)",
        ));
    }
    if o.action.is_some() {
        let Some(session) = o.session.as_deref() else {
            return Err(usage(
                "choose the session with --session <id> (list them with `engram rewind`)",
            ));
        };
        // A run's only choice is the whole run, so `--to` may be left out. A run id is a ULID; a
        // Claude Code session id is a UUID.
        if o.to.is_none() && !looks_like_ulid(session) {
            return Err(usage(format!(
                "choose the prompt with --to <prompt id> (list them with `engram rewind --session {session}`)"
            )));
        }
        if !o.yes && !o.dry_run {
            // Before the daemon is contacted and before anything is planned: a refusal here
            // takes no snapshot either.
            if o.json {
                return Err(refused(
                    "--json shows no prompt, so nothing was changed. Re-run with --yes to confirm, or --dry-run to see the plan",
                ));
            }
            if !std::io::stdin().is_terminal() {
                return Err(refused(
                    "not a terminal, so nothing was changed. Re-run with --yes to confirm, or --dry-run to see the plan",
                ));
            }
        }
    }
    Ok(())
}

fn looks_like_ulid(s: &str) -> bool {
    s.len() == 26 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_interactive(o: &Options) -> bool {
    !o.json && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

// ---- list mode -----------------------------------------------------------------------------

fn list_sessions(c: &mut Client, o: &Options, interactive: bool) -> Step<u8> {
    let limit = o.limit.unwrap_or(SESSIONS_DEFAULT);
    let reply = c.call_new(Call::SessionList {
        path: o.repo.clone(),
        limit: Some(limit),
    })?;
    let Response::Sessions(sessions) = reply else {
        return Err(refused("unexpected reply from the daemon"));
    };
    if o.json {
        say!("{}", serde_json::json!({ "sessions": sessions }));
        return Ok(0);
    }
    if sessions.is_empty() {
        let root = repo_root(c, o);
        say!(
            "nothing to rewind in {root}: no agent sessions or runs are recorded. Run \
             `engram run -- <command>` or `engram adapters`, then see `engram list`."
        );
        return Ok(0);
    }
    print_sessions(&sessions);
    let maybe_more = sessions.len() >= limit as usize;
    if maybe_more {
        if limit < SESSIONS_MAX {
            say!("Showing the newest {limit}. More:  engram rewind --limit {SESSIONS_MAX}");
        } else {
            say!("Showing the newest {limit}; older sessions are not listed.");
        }
    }
    say!();
    if !interactive {
        say!("Prompts of one session:  engram rewind --session <session id>");
    }
    // On a terminal too: this screen says `conversation: yes`, and a `q` here must not leave the
    // limits unread.
    say!("{LIMITS}");
    if !interactive {
        return Ok(0);
    }
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut out = std::io::stdout();
    let chosen = match read_choice(
        &mut input,
        &mut out,
        &format!("Choose a session [1-{}, q to quit]: ", sessions.len()),
        sessions.len(),
        "",
    ) {
        Choice::Index(n) => n,
        Choice::Key(_) | Choice::Cancel => return Ok(cancelled()),
        Choice::NoValid => return Err(refused("no valid choice; nothing changed")),
    };
    drop(input);
    let session = sessions[chosen - 1].id.clone();
    list_prompts(c, o, &session, true)
}

fn list_prompts(c: &mut Client, o: &Options, session: &str, interactive: bool) -> Step<u8> {
    let limit = o.limit.unwrap_or(PROMPTS_DEFAULT);
    let view = fetch(c, o, session, Some(limit), Some(200), None)?;
    if o.json {
        say!(
            "{}",
            serde_json::json!({
                "session": view.session,
                "prompts": view.prompts,
                "truncated": view.truncated,
            })
        );
        return Ok(0);
    }
    print_prompts(&view);
    if view.truncated {
        if limit < PROMPTS_MAX {
            say!(
                "Showing the newest {limit}. More:  engram rewind --session {session} --limit {PROMPTS_MAX}"
            );
        } else {
            say!("Showing the newest {limit}; older prompts are not listed.");
        }
    }
    let list_only = !interactive || view.prompts.is_empty();
    say!();
    let running = view.prompts.iter().any(|p| is_running_run(&view, p));
    if running {
        if list_only {
            say!(
                "This run is still running. Once it ends:  engram rewind --session {session} --code"
            );
        }
    } else if view.session.kind == "run" {
        if list_only {
            say!("Rewind the whole run:  engram rewind --session {session} --code");
        }
    } else {
        if list_only {
            say!("Rewind the files:  engram rewind --session {session} --to <prompt id> --code");
        }
        // Shown on the picker screen as well, under the list it qualifies.
        say!(
            "Sidechain and queued mid-turn prompts cannot be told apart in Engram's records, so the list may show them."
        );
    }
    say!("{LIMITS}");
    if list_only {
        return Ok(0);
    }
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut out = std::io::stdout();
    let chosen = match read_choice(
        &mut input,
        &mut out,
        &format!(
            "Rewind to just before which prompt? [1-{}, q to quit]: ",
            view.prompts.len()
        ),
        view.prompts.len(),
        "",
    ) {
        Choice::Index(n) => n,
        Choice::Key(_) | Choice::Cancel => return Ok(cancelled()),
        Choice::NoValid => return Err(refused("no valid choice; nothing changed")),
    };
    let action = match read_choice(
        &mut input,
        &mut out,
        "[c] restore code  [v] restore conversation  [b] both  [q] cancel: ",
        0,
        "cvb",
    ) {
        Choice::Key('c') => Action::Code,
        Choice::Key('v') => Action::Conversation,
        Choice::Key('b') => Action::Both,
        Choice::Key(_) | Choice::Index(_) | Choice::Cancel => return Ok(cancelled()),
        Choice::NoValid => return Err(refused("no valid choice; nothing changed")),
    };
    drop(input);
    let to = view.prompts[chosen - 1].id.clone();
    let session = view.session.id.clone();
    act(c, o, &session, Some(&to), action)
}

fn cancelled() -> u8 {
    say!("Nothing changed.");
    0
}

fn repo_root(c: &mut Client, o: &Options) -> String {
    if let Ok(Response::Status(repos)) = c.call(Call::RepoStatus {
        path: o.repo.clone(),
    }) && let Some(r) = repos.first()
    {
        return r.root.clone();
    }
    o.repo
        .clone()
        .unwrap_or_else(|| "this repository".to_owned())
}

fn fetch(
    c: &mut Client,
    o: &Options,
    session: &str,
    limit: Option<u32>,
    files_cap: Option<u32>,
    from: Option<&str>,
) -> Step<SessionView> {
    let reply = c.call_new(Call::SessionPrompts {
        path: o.repo.clone(),
        session: session.to_owned(),
        limit,
        files_cap,
        from: from.map(str::to_owned),
    });
    match reply {
        Ok(Response::SessionView(v)) => Ok(v),
        Ok(_) => Err(refused("unexpected reply from the daemon")),
        Err(ClientError::Rpc(e)) if e.kind == ErrorKind::NotFound => Err(refused(e.message)),
        Err(e) => Err(e.into()),
    }
}

// ---- printing ------------------------------------------------------------------------------

/// A title or label with control characters removed, so a prompt cannot move the cursor or
/// rewrite the screen, cut to a row's width.
fn tidy(text: &str, max_chars: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    if flat.chars().count() <= max_chars {
        return flat.to_owned();
    }
    let cut: String = flat.chars().take(max_chars).collect();
    format!("{cut}…")
}

fn when(micros: i64) -> String {
    format!("{} ({})", render::ago(micros), render::utc(micros))
}

fn print_sessions(sessions: &[SessionSummary]) {
    for (i, s) in sessions.iter().enumerate() {
        let mut line = format!("{:>3}  {:<11} {}  ", i + 1, s.kind, when(s.last_at),);
        if s.kind == "run" {
            let n = s.prompts;
            line.push_str(&format!(
                "whole run{}",
                if n == 0 {
                    String::new()
                } else {
                    format!(" + {n} prompt(s)")
                }
            ));
        } else {
            line.push_str(&format!("{} prompt(s)", s.prompts));
            if let Some(run) = &s.run {
                line.push_str(&format!("  (in run {run})"));
            }
        }
        if s.conversation.supported {
            line.push_str("  conversation: yes");
        } else {
            line.push_str("  conversation: no");
        }
        say!("{line}");
        let agent = s.agent.as_deref().map(|a| tidy(a, 40)).unwrap_or_default();
        say!(
            "     session {}{}",
            tidy(&s.id, 80),
            if agent.is_empty() {
                String::new()
            } else {
                format!("  ·  {agent}")
            }
        );
    }
    say!();
}

/// The whole-run row of a run that has not ended. Its changes cannot be listed or rewound yet.
fn is_running_run(view: &SessionView, p: &PromptRow) -> bool {
    view.session.kind == "run" && p.id == view.session.id && p.ended_at.is_none()
}
fn running_run_refusal(run: &str) -> Failure {
    refused(format!(
        "run {run} is still running, so its changes cannot be listed or rewound yet. Wait for it to \
         finish or interrupt it, then run `engram rewind --session {run} --code` again; or restore \
         explicit files now with `engram restore --before {run} --paths <files>`. No files were changed"
    ))
}
fn files_line(p: &PromptRow) -> String {
    if p.files_total == 0 && p.editor_excluded == 0 {
        return "no file changes recorded".to_owned();
    }
    let shown: Vec<String> = p
        .files
        .iter()
        .take(FILES_SHOWN)
        .map(|f| tidy(f, 60))
        .collect();
    let rest = (p.files_total as usize).saturating_sub(shown.len());
    let mut text = if shown.is_empty() {
        "no files left to restore".to_owned()
    } else {
        format!("{} file(s): {}", p.files_total, shown.join(", "))
    };
    if !shown.is_empty() && rest > 0 {
        text.push_str(&format!(", +{rest}"));
    }
    if p.editor_excluded > 0 {
        text.push_str(&format!(
            "  ({} saved in an editor, left out)",
            p.editor_excluded
        ));
    }
    text
}

fn before_line(p: &PromptRow) -> String {
    match &p.before_snapshot {
        Some(s) if p.before_approximate => format!("before {} (approximate)", render::short(s)),
        Some(s) => format!("before {}", render::short(s)),
        None => "no snapshot before it".to_owned(),
    }
}

fn link_line(p: &PromptRow) -> String {
    if let Some(run) = &p.in_run {
        format!("  ·  in run {run}")
    } else if !p.run_candidates.is_empty() {
        format!("  ·  ambiguous: in runs {}", p.run_candidates.join(", "))
    } else {
        String::new()
    }
}

fn print_prompts(view: &SessionView) {
    let s = &view.session;
    say!(
        "Session {} ({}, {} prompt(s), conversation: {})",
        tidy(&s.id, 80),
        s.kind,
        s.prompts,
        if s.conversation.supported {
            "yes"
        } else {
            "no"
        }
    );
    if let Some(reason) = &s.conversation.reason {
        say!("  conversation not available: {reason}");
    }
    say!();
    if view.prompts.is_empty() {
        say!("No prompts are recorded for this session.");
        return;
    }
    let whole_run = s.kind == "run";
    for (i, p) in view.prompts.iter().enumerate() {
        let is_run_row = whole_run && p.id == s.id;
        let title = if is_run_row {
            format!("whole run: {}", tidy(&p.title, TITLE_SHOWN))
        } else {
            tidy(&p.title, TITLE_SHOWN)
        };
        say!("{:>3}  {}  {}", i + 1, when(p.started_at), title);
        let files = if is_running_run(view, p) {
            "still running, cannot be rewound until it ends".to_owned()
        } else {
            files_line(p)
        };
        say!(
            "     id {}  ·  {}  ·  {}{}",
            p.id,
            files,
            before_line(p),
            link_line(p)
        );
    }
    say!();
}

// ---- the action ----------------------------------------------------------------------------

/// Apply `action` to the prompt `to` of `session`.
fn act(c: &mut Client, o: &Options, session: &str, to: Option<&str>, action: Action) -> Step<u8> {
    let view = fetch(c, o, session, Some(CODE_PROMPTS), Some(CODE_FILES), to)?;
    let is_run = view.session.kind == "run";
    // The whole run is chosen by leaving `--to` out, or naming the run.
    let whole_run = is_run && to.is_none_or(|t| t == view.session.id);
    let chosen_id = if whole_run {
        view.session.id.clone()
    } else {
        to.ok_or_else(|| usage("choose the prompt with --to <prompt id>"))?
            .to_owned()
    };
    // A cut list may have lost the chosen prompt itself (it is the oldest row), so say so before
    // looking for it.
    if !whole_run && view.truncated {
        return Err(too_many(&chosen_id));
    }
    // `from` makes the daemon list the chosen prompt and everything newer, newest first, so the
    // chosen one is the last row.
    let Some(chosen) = view.prompts.iter().find(|p| p.id == chosen_id) else {
        return Err(refused(format!(
            "prompt {chosen_id} is not in session {session}; list the prompts with `engram rewind --session {session}`"
        )));
    };

    match action {
        Action::Code => code_only(c, o, &view, chosen, whole_run),
        Action::Conversation | Action::Both => {
            // A session whose conversation can never be forked (Cursor, a run) is refused with
            // its reason before anything else is looked at.
            check_conversation_supported(&view, action)?;
            if action == Action::Conversation {
                conversation_only(c, o, &view, chosen)
            } else {
                both(c, o, &view, chosen)
            }
        }
    }
}

/// What a code restore will do: the plan the daemon made and the paths it is pinned to.
struct CodePrep {
    chosen_id: String,
    plan: PlanResult,
    pinned: Vec<String>,
    later: usize,
    whole_run: bool,
}

/// Plan the code side. `None` means there is nothing to restore because no prompt of the scope
/// recorded a file change, which `allow_empty` (the combined action) accepts and `--code` alone
/// refuses.
fn prepare_code(
    c: &mut Client,
    o: &Options,
    view: &SessionView,
    chosen: &PromptRow,
    whole_run: bool,
    allow_empty: bool,
) -> Step<Option<CodePrep>> {
    if is_running_run(view, chosen) {
        return Err(running_run_refusal(&chosen.id));
    }
    let (paths, later) = if whole_run {
        // Exactly `restore --before <run>`: the daemon computes the run's own scope.
        (Vec::new(), 0)
    } else {
        match scope_paths(view, chosen, &view.session.id)? {
            Scope::Paths(p, later) => (p, later),
            Scope::Empty(why) if allow_empty => {
                let _ = why;
                return Ok(None);
            }
            Scope::Empty(why) => return Err(refused(why)),
        }
    };
    if chosen.before_snapshot.is_none() {
        return Err(refused(format!(
            "{} has no snapshot before it, so there is nothing to go back to; no files were changed",
            chosen.id
        )));
    }
    let reply = c.call(Call::RestorePlan {
        path: o.repo.clone(),
        id: chosen.id.clone(),
        before: true,
        paths: paths.clone(),
    })?;
    let Response::Plan(plan) = reply else {
        return Err(refused("unexpected reply from the daemon"));
    };
    // The planned operations are pinned: a file that was not in the plan cannot be touched by
    // the apply. A run is applied exactly as `restore --before <run>` is.
    let pinned = if whole_run {
        Vec::new()
    } else {
        plan.paths.clone()
    };
    Ok(Some(CodePrep {
        chosen_id: chosen.id.clone(),
        plan,
        pinned,
        later,
        whole_run,
    }))
}

fn apply_code(c: &mut Client, o: &Options, prep: &CodePrep) -> Result<RestoreResult, ClientError> {
    let reply = c.call(Call::RestoreApply {
        path: o.repo.clone(),
        id: prep.chosen_id.clone(),
        before: true,
        paths: prep.pinned.clone(),
        force: false,
        requested_by: None,
    })?;
    match reply {
        Response::Restored(done) => Ok(done),
        _ => Err(ClientError::Config(
            "unexpected reply from the daemon".to_owned(),
        )),
    }
}

/// `--code`: restore the files, leave the conversation alone.
fn code_only(
    c: &mut Client,
    o: &Options,
    view: &SessionView,
    chosen: &PromptRow,
    whole_run: bool,
) -> Step<u8> {
    let prep = prepare_code(c, o, view, chosen, whole_run, false)?.expect("empty is refused");
    if o.dry_run {
        if o.json {
            say!(
                "{}",
                serde_json::json!({ "plan": { "code": prep.plan, "conversation": null } })
            );
        } else {
            print_plan(view, chosen, &prep);
            say!();
            say!(
                "Dry run: nothing was restored. Planning captured one pre-restore snapshot of the working tree, as `engram restore --dry-run` does."
            );
        }
        return Ok(0);
    }
    if prep.plan.ops == 0 {
        if o.json {
            say!(
                "{}",
                serde_json::json!({ "code": null, "conversation": null, "nothing_to_restore": true })
            );
        } else {
            print_plan(view, chosen, &prep);
        }
        return Ok(0);
    }
    if !o.json {
        print_plan(view, chosen, &prep);
    }
    if !o.yes {
        say!();
        // Always asked, whatever the size of the plan: a rewind is a deliberate step back.
        if !crate::confirm(&format!("Rewind: restore {} file(s)?", prep.plan.ops))? {
            say!("Nothing changed.");
            return Ok(0);
        }
    }
    let done = apply_code(c, o, &prep)?;
    if o.json {
        say!(
            "{}",
            serde_json::json!({ "code": done, "conversation": null })
        );
    } else {
        print_restored(&done, "The conversation was not changed.");
    }
    Ok(0)
}

// ---- the conversation ----------------------------------------------------------------------

/// What to do instead when the conversation cannot be forked.
fn remedy(action: Action) -> &'static str {
    if action == Action::Both {
        " Run with --code to restore the files only."
    } else {
        " `engram rewind --code` still restores the files."
    }
}

/// `--conversation` and `--both` need a session whose conversation Engram can fork: a Claude Code
/// session. Cursor (a SQLite store Engram does not write) and a run (no conversation) are refused
/// with their reason, and nothing is changed.
fn check_conversation_supported(view: &SessionView, action: Action) -> Step<()> {
    let support = &view.session.conversation;
    if support.supported {
        return Ok(());
    }
    let reason = support
        .reason
        .as_deref()
        .unwrap_or("this session has no conversation Engram can fork");
    Err(refused(format!(
        "the conversation of this session cannot be rewound: {reason}. Nothing was changed.{}",
        remedy(action)
    )))
}

/// The fork's plan for the chosen prompt. Reads the environment (`CLAUDE_CONFIG_DIR`, else
/// `HOME`) here and nowhere else; the transcript paths come from the daemon, never from the
/// command line.
fn fork_plan(
    c: &mut Client,
    o: &Options,
    view: &SessionView,
    chosen: &PromptRow,
    action: Action,
) -> Step<crate::fork::ForkPlan> {
    let Some(source_ref) = chosen.source_ref.as_deref() else {
        return Err(refused(format!(
            "this prompt has no transcript record id, so the conversation cannot be cut before it. Nothing was changed.{}",
            remedy(action)
        )));
    };
    let Some(root) = crate::fork::paths::projects_root(
        std::env::var_os("CLAUDE_CONFIG_DIR"),
        std::env::var_os("HOME"),
    ) else {
        return Err(refused(format!(
            "neither CLAUDE_CONFIG_DIR nor HOME is set, so the Claude Code transcripts cannot be found. Nothing was changed.{}",
            remedy(action)
        )));
    };
    let repo_root = repo_root_path(c, o)?;
    let request = crate::fork::Request {
        root: &root,
        candidates: &view.session.conversation.sources,
        source_ref,
        session: &view.session.id,
        repo_root: std::path::Path::new(&repo_root),
    };
    crate::fork::plan(&request).map_err(|r| refused(format!("{r}{}", remedy(action))))
}

fn repo_root_path(c: &mut Client, o: &Options) -> Step<String> {
    match c.call(Call::RepoStatus {
        path: o.repo.clone(),
    })? {
        Response::Status(repos) => repos
            .first()
            .map(|r| r.root.clone())
            .ok_or_else(|| refused("this directory is not an attached repository")),
        _ => Err(refused("unexpected reply from the daemon")),
    }
}

fn print_header(view: &SessionView, chosen: &PromptRow) {
    say!(
        "Rewinding to just before: {}  ({})  ·  session {}",
        tidy(&chosen.title, 100),
        when(chosen.started_at),
        tidy(&view.session.id, 80)
    );
}

/// `--conversation`: fork the transcript, leave the files alone.
fn conversation_only(
    c: &mut Client,
    o: &Options,
    view: &SessionView,
    chosen: &PromptRow,
) -> Step<u8> {
    let plan = fork_plan(c, o, view, chosen, Action::Conversation)?;
    if o.dry_run {
        if o.json {
            say!(
                "{}",
                serde_json::json!({ "plan": { "code": null, "conversation": plan } })
            );
        } else {
            print_header(view, chosen);
            say!();
            for l in crate::fork::describe_plan(&plan) {
                say!("{l}");
            }
            say!();
            say!("Dry run: no fork was written and no file was changed.");
            say!();
            say!("{LIMITS}");
        }
        return Ok(0);
    }
    // With `--yes` nobody is asked, and the result below shows the same block, so the plan is
    // not printed twice.
    if !o.json && !o.yes {
        print_header(view, chosen);
        say!();
        for l in crate::fork::describe_plan(&plan) {
            say!("{l}");
        }
        say!();
        say!("{LIMITS}");
    }
    if !o.yes {
        say!();
        if !crate::confirm("Rewind: create the forked conversation?")? {
            say!("Nothing changed.");
            return Ok(0);
        }
    }
    let result = crate::fork::execute(&plan)
        .map_err(|r| refused(format!("{r}{}", remedy(Action::Conversation))))?;
    if o.json {
        say!(
            "{}",
            serde_json::json!({ "code": null, "conversation": result })
        );
    } else {
        say!();
        for l in crate::fork::describe_result(&result) {
            say!("{l}");
        }
        say!();
        say!(
            "The fork exists. The original transcript was not modified and your files were not changed."
        );
        say!("{LIMITS}");
    }
    Ok(0)
}

/// `--both` (design 7.7): plan both, one confirmation, fork first, then the code restore. The
/// fork only adds a file; the restore rewrites the working tree. Doing the harmless step first
/// means the only partial result is an unused file.
fn both(c: &mut Client, o: &Options, view: &SessionView, chosen: &PromptRow) -> Step<u8> {
    // The fork plan writes nothing; the code plan captures one pre-restore snapshot, so the
    // fork is planned first and a refusal there takes no snapshot.
    let fork = fork_plan(c, o, view, chosen, Action::Both)?;
    let code = prepare_code(c, o, view, chosen, false, true).map_err(|f| Failure {
        code: f.code,
        message: format!(
            "{} (nothing was forked; `engram rewind --conversation` forks the conversation only)",
            f.message
        ),
    })?;
    let ops = code.as_ref().map_or(0, |p| p.plan.ops);

    if o.dry_run {
        if o.json {
            say!(
                "{}",
                serde_json::json!({ "plan": { "code": code.as_ref().map(|p| &p.plan), "conversation": fork } })
            );
        } else {
            print_both_plan(view, chosen, code.as_ref(), &fork, true);
            say!();
            say!(
                "Dry run: no fork was written and no file was restored. Planning captured one pre-restore snapshot of the working tree, as `engram restore --dry-run` does."
            );
        }
        return Ok(0);
    }
    if !o.json {
        // With `--yes` the fork block is left for the result, which shows the same text.
        print_both_plan(view, chosen, code.as_ref(), &fork, !o.yes);
    }
    if !o.yes {
        say!();
        let question = if ops > 0 {
            format!("Rewind: fork the conversation and restore {ops} file(s)?")
        } else {
            "Rewind: fork the conversation (no files to restore)?".to_owned()
        };
        if !crate::confirm(&question)? {
            say!("Nothing changed.");
            return Ok(0);
        }
    }

    // The fork first. If it fails nothing was restored and nothing is left behind.
    let result = match crate::fork::execute(&fork) {
        Ok(r) => r,
        Err(r) => {
            return Err(refused(format!(
                "{r} The code restore was not started, so no files were changed. `engram rewind --code` restores the files only."
            )));
        }
    };
    let restored = match code.as_ref().filter(|p| p.plan.ops > 0) {
        None => None,
        Some(prep) => match apply_code(c, o, prep) {
            Ok(done) => Some(done),
            Err(e) => return Ok(partial(o, &result, &e.to_string())),
        },
    };
    if o.json {
        say!(
            "{}",
            serde_json::json!({ "code": restored, "conversation": result })
        );
        return Ok(0);
    }
    say!();
    match &restored {
        Some(done) => print_restored(done, ""),
        None => say!("Files: nothing to restore, so none were changed."),
    }
    say!();
    for l in crate::fork::describe_result(&result) {
        say!("{l}");
    }
    say!();
    say!("{LIMITS}");
    Ok(0)
}

/// The fork exists and the files were not rewound (exit 3). The fork is harmless and can be
/// deleted.
fn partial(o: &Options, result: &crate::fork::ForkResult, reason: &str) -> u8 {
    let message = format!(
        "The conversation fork {} was created and can be ignored or deleted. Your files were NOT rewound: {}. If part of the restore ran, `engram undo` reverses it; `engram doctor` reports a restore that did not finish.",
        result.plan.fork,
        reason.trim_end_matches('.')
    );
    if o.json {
        say!(
            "{}",
            serde_json::json!({ "code": null, "conversation": result, "error": message })
        );
    } else {
        let _ = writeln!(std::io::stderr(), "engram rewind: {message}");
        say!();
        for l in crate::fork::describe_result(result) {
            say!("{l}");
        }
        say!();
        say!("{LIMITS}");
    }
    3
}

fn too_many(chosen_id: &str) -> Failure {
    refused(format!(
        "too many later prompts or files to list. `engram restore --before {chosen_id}` restores \
         just this prompt's files; later prompts are not included. No files were changed"
    ))
}

/// The paths a code rewind covers.
enum Scope {
    /// The paths of the chosen prompt and every later prompt of the session, and how many later
    /// prompts there are.
    Paths(Vec<String>, usize),
    /// No prompt of the scope recorded a file change; the text says so.
    Empty(String),
}

/// The scope of a code rewind: the chosen prompt and every later prompt of the session. Refuses
/// when the daemon could not list them all, because a smaller scope would silently leave later
/// changes in place.
fn scope_paths(view: &SessionView, chosen: &PromptRow, session: &str) -> Step<Scope> {
    if view.truncated {
        return Err(too_many(&chosen.id));
    }
    if let Some(big) = view
        .prompts
        .iter()
        .find(|p| p.files_total as usize > p.files.len())
    {
        return Err(refused(format!(
            "prompt {} changed more than {CODE_FILES} files, too many to list. `engram restore \
             --before {}` restores just this prompt's files without a cap; later prompts of the \
             session are not included. `engram restore <snapshot>` rewrites the whole tree and is \
             the last resort. No files were changed",
            big.id, big.id
        )));
    }
    let mut scope: BTreeSet<&str> = BTreeSet::new();
    for p in &view.prompts {
        scope.extend(p.files.iter().map(String::as_str));
    }
    let later = view.prompts.len().saturating_sub(1);
    if scope.is_empty() {
        let snapshot = chosen
            .before_snapshot
            .as_deref()
            .map(|s| format!(" `engram restore {s}` rewrites the whole tree to that snapshot if that is what you want."))
            .unwrap_or_default();
        return Ok(Scope::Empty(format!(
            "this prompt and the {later} later prompt(s) of session {session} recorded no file \
             changes, so there is nothing to restore.{snapshot} No files were changed"
        )));
    }
    Ok(Scope::Paths(
        scope.into_iter().map(str::to_owned).collect(),
        later,
    ))
}

/// [`scope_paths`] where an empty scope is a refusal (`--code`).
#[cfg(test)]
fn scope_of(view: &SessionView, chosen: &PromptRow, session: &str) -> Step<(Vec<String>, usize)> {
    match scope_paths(view, chosen, session)? {
        Scope::Paths(p, later) => Ok((p, later)),
        Scope::Empty(why) => Err(refused(why)),
    }
}

/// Everything the code side shows: the heading, the scope, the daemon's plan and the undo line.
fn print_plan_body(view: &SessionView, chosen: &PromptRow, prep: &CodePrep) {
    if prep.whole_run {
        say!(
            "Rewinding to just before the run: {}  ({})  ·  run {}",
            tidy(&chosen.title, 100),
            when(chosen.started_at),
            tidy(&view.session.id, 80)
        );
        say!("The run and everything it changed are undone; its own files only.");
    } else {
        print_header(view, chosen);
        let total: BTreeSet<&str> = view
            .prompts
            .iter()
            .flat_map(|p| p.files.iter().map(String::as_str))
            .collect();
        say!(
            "This prompt and {} later prompt(s) of this session are undone: {} file(s) recorded.",
            prep.later,
            total.len()
        );
    }
    say!();
    render::plan_for(&prep.plan, Some((&chosen.id, true)));
    if chosen.before_approximate {
        say!();
        say!(
            "The state before a prompt is the newest snapshot at or before it, so it is approximate."
        );
    }
    say!("`engram undo` reverses this.");
}

fn print_plan(view: &SessionView, chosen: &PromptRow, prep: &CodePrep) {
    print_plan_body(view, chosen, prep);
    say!();
    say!("{LIMITS}");
}

/// The combined plan: the code side (or why there is none), then the fork, then the limits once.
fn print_both_plan(
    view: &SessionView,
    chosen: &PromptRow,
    code: Option<&CodePrep>,
    fork: &crate::fork::ForkPlan,
    show_fork: bool,
) {
    match code {
        Some(prep) => print_plan_body(view, chosen, prep),
        None => {
            print_header(view, chosen);
            say!(
                "Files: no prompt of this scope recorded a file change, so there is nothing to restore; the conversation fork goes ahead."
            );
        }
    }
    if show_fork {
        say!();
        for l in crate::fork::describe_plan(fork) {
            say!("{l}");
        }
    }
    say!();
    say!("{LIMITS}");
}

fn print_restored(done: &RestoreResult, conversation_note: &str) {
    render::restored(done);
    say!(
        "The working tree as it was just before this rewind is snapshot {} (what `engram undo` goes back to).",
        done.pre_restore_snapshot
    );
    if !conversation_note.is_empty() {
        say!("{conversation_note}");
        say!();
        say!("{LIMITS}");
    }
}

// ---- the picker ----------------------------------------------------------------------------

/// What the person at the terminal chose.
#[derive(Debug, PartialEq, Eq)]
pub enum Choice {
    /// A row number, from 1.
    Index(usize),
    /// One of the accepted keys.
    Key(char),
    /// `q`, `n`, an empty line or end of input.
    Cancel,
    /// Three answers in a row that were none of the above.
    NoValid,
}

/// Ask until the answer is a row number in `1..=max`, a letter of `keys`, or a way out.
pub fn read_choice(
    input: &mut impl BufRead,
    out: &mut impl Write,
    prompt: &str,
    max: usize,
    keys: &str,
) -> Choice {
    for attempt in 0..PICK_TRIES {
        let _ = write!(out, "{prompt}");
        let _ = out.flush();
        let mut line = String::new();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => return Choice::Cancel,
            Ok(_) => {}
        }
        let answer = line.trim().to_lowercase();
        if answer.is_empty() || answer == "q" || answer == "n" || answer == "no" {
            return Choice::Cancel;
        }
        if let Ok(n) = answer.parse::<usize>()
            && (1..=max).contains(&n)
        {
            return Choice::Index(n);
        }
        let mut chars = answer.chars();
        if let (Some(c), None) = (chars.next(), chars.next())
            && keys.contains(c)
        {
            return Choice::Key(c);
        }
        if attempt + 1 < PICK_TRIES {
            let _ = writeln!(out, "Not a choice here: {}", tidy(&answer, 40));
        }
    }
    Choice::NoValid
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn ask(input: &str, max: usize, keys: &str) -> (Choice, String) {
        let mut out = Vec::new();
        let choice = read_choice(
            &mut Cursor::new(input.as_bytes()),
            &mut out,
            "? ",
            max,
            keys,
        );
        (choice, String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_number_in_range_is_a_row() {
        assert_eq!(ask("1\n", 3, "").0, Choice::Index(1));
        assert_eq!(ask("  3 \n", 3, "").0, Choice::Index(3));
    }

    #[test]
    fn an_out_of_range_number_asks_again() {
        let (choice, shown) = ask("0\n4\n2\n", 3, "");
        assert_eq!(choice, Choice::Index(2));
        assert_eq!(shown.matches("? ").count(), 3);
        assert!(shown.contains("Not a choice here: 0"));
    }

    #[test]
    fn q_n_empty_and_end_of_input_cancel() {
        for input in ["q\n", "Q\n", "n\n", "no\n", "\n", "   \n", ""] {
            assert_eq!(ask(input, 3, "cvb").0, Choice::Cancel, "{input:?}");
        }
    }

    #[test]
    fn end_of_input_after_a_bad_answer_cancels() {
        assert_eq!(ask("zzz\n", 3, "").0, Choice::Cancel);
    }

    #[test]
    fn three_invalid_answers_give_up() {
        let (choice, shown) = ask("x\n9\n-1\n1\n", 3, "");
        assert_eq!(choice, Choice::NoValid);
        // The fourth line is never read.
        assert_eq!(shown.matches("? ").count(), 3);
    }

    #[test]
    fn action_keys_are_accepted_in_either_case() {
        assert_eq!(ask("c\n", 0, "cvb").0, Choice::Key('c'));
        assert_eq!(ask("B\n", 0, "cvb").0, Choice::Key('b'));
        assert_eq!(ask("x\nv\n", 0, "cvb").0, Choice::Key('v'));
        // A number is not an action.
        assert_eq!(ask("1\n1\n1\n", 0, "cvb").0, Choice::NoValid);
    }

    #[test]
    fn escape_sequences_in_an_answer_are_not_echoed() {
        let (_, shown) = ask("\u{1b}[2J\nq\n", 3, "");
        assert!(!shown.contains('\u{1b}'));
    }

    #[test]
    fn tidy_removes_control_characters_and_cuts() {
        assert_eq!(tidy("a\u{1b}[31mb\nc\td", 100), "a [31mb c d");
        assert_eq!(tidy("abcdef", 3), "abc…");
        assert_eq!(tidy("  spaced  ", 20), "spaced");
        assert_eq!(tidy("ééé", 3), "ééé");
    }

    #[test]
    fn utc_prints_fixed_instants() {
        let at = |secs: i64| render::utc(secs * 1_000_000);
        assert_eq!(at(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(at(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(at(1_735_689_599), "2024-12-31 23:59:59 UTC");
        assert_eq!(at(4_107_542_400), "2100-03-01 00:00:00 UTC");
        assert_eq!(at(1_700_000_000), "2023-11-14 22:13:20 UTC");
    }

    #[test]
    fn utc_never_panics_at_the_ends_of_the_range() {
        let _ = render::utc(i64::MAX);
        let _ = render::utc(i64::MIN);
        assert_eq!(render::utc(-1_000_000), "1969-12-31 23:59:59 UTC");
    }

    #[test]
    fn a_run_id_is_told_from_a_session_uuid() {
        assert!(looks_like_ulid("01M64TNMZVP42AZ6RKRFDZDBMV"));
        assert!(!looks_like_ulid("11111111-2222-3333-4444-555555555555"));
        assert!(!looks_like_ulid("short"));
    }

    fn row(id: &str, files: &[&str], total: u32) -> PromptRow {
        PromptRow {
            id: id.to_owned(),
            title: "FIXTURE".to_owned(),
            started_at: 0,
            ended_at: None,
            source_ref: None,
            before_snapshot: Some("S".to_owned()),
            before_approximate: true,
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            files_total: total,
            editor_excluded: 0,
            in_run: None,
            run_candidates: Vec::new(),
        }
    }

    fn view(prompts: Vec<PromptRow>, truncated: bool) -> SessionView {
        SessionView {
            session: SessionSummary {
                id: "sess".to_owned(),
                kind: "claude_code".to_owned(),
                agent: None,
                first_at: 0,
                last_at: 0,
                prompts: 0,
                run: None,
                conversation: engram_rpc::ConversationSupport {
                    supported: true,
                    reason: None,
                    sources: Vec::new(),
                },
            },
            prompts,
            truncated,
        }
    }

    #[test]
    fn the_scope_is_the_chosen_prompt_and_every_later_one() {
        let v = view(
            vec![
                row("P3", &["c.rs", "a.rs"], 2),
                row("P2", &["a.rs"], 1),
                row("P1", &["b.rs"], 1),
            ],
            false,
        );
        let (paths, later) = scope_of(&v, &v.prompts[2], "sess").ok().unwrap();
        assert_eq!(paths, ["a.rs", "b.rs", "c.rs"]);
        assert_eq!(later, 2);
    }

    #[test]
    fn a_truncated_listing_is_refused_with_the_path_scoped_remedy() {
        let v = view(vec![row("P1", &["a.rs"], 1)], true);
        let f = scope_of(&v, &v.prompts[0], "sess").err().unwrap();
        assert_eq!(f.code, 1);
        assert!(
            f.message.contains("engram restore --before P1"),
            "{}",
            f.message
        );
    }

    #[test]
    fn a_prompt_with_more_files_than_were_listed_is_refused() {
        let v = view(vec![row("P1", &["a.rs"], 6_000)], false);
        let f = scope_of(&v, &v.prompts[0], "sess").err().unwrap();
        assert!(
            f.message.contains("engram restore --before P1"),
            "{}",
            f.message
        );
        assert!(f.message.contains("last resort"));
    }

    #[test]
    fn no_recorded_files_is_refused_naming_the_whole_tree_alternative() {
        let v = view(vec![row("P1", &[], 0)], false);
        let f = scope_of(&v, &v.prompts[0], "sess").err().unwrap();
        assert!(
            f.message.contains("recorded no file changes"),
            "{}",
            f.message
        );
        assert!(f.message.contains("engram restore S"), "{}", f.message);
    }

    #[test]
    fn a_claude_code_session_can_be_forked_and_others_are_refused_with_their_reason() {
        let v = view(vec![row("P1", &["a.rs"], 1)], false);
        assert!(check_conversation_supported(&v, Action::Conversation).is_ok());
        assert!(check_conversation_supported(&v, Action::Both).is_ok());
        let mut cursor = view(vec![row("P1", &["a.rs"], 1)], false);
        cursor.session.conversation = engram_rpc::ConversationSupport {
            supported: false,
            reason: Some("Cursor keeps its state in a SQLite store Engram does not write".into()),
            sources: Vec::new(),
        };
        let f = check_conversation_supported(&cursor, Action::Conversation)
            .err()
            .unwrap();
        assert_eq!(f.code, 1);
        assert!(
            f.message.contains("Cursor keeps its state"),
            "{}",
            f.message
        );
        assert!(f.message.contains("Nothing was changed"), "{}", f.message);
        assert!(f.message.contains("--code"), "{}", f.message);
        let f = check_conversation_supported(&cursor, Action::Both)
            .err()
            .unwrap();
        assert!(f.message.contains("Run with --code"), "{}", f.message);
    }

    #[test]
    fn an_empty_scope_is_a_refusal_for_code_and_a_proceed_for_both() {
        let v = view(vec![row("P1", &[], 0)], false);
        assert!(scope_of(&v, &v.prompts[0], "sess").is_err());
        assert!(matches!(
            scope_paths(&v, &v.prompts[0], "sess"),
            Ok(Scope::Empty(_))
        ));
    }

    #[test]
    fn usage_errors_name_the_fix_and_exit_2() {
        let base = || Options {
            json: false,
            repo: None,
            session: None,
            to: None,
            action: None,
            yes: true,
            dry_run: false,
            limit: None,
        };
        let code = |o: Options| check_usage(&o).err().map(|f| (f.code, f.message));
        let (c, m) = code(Options {
            action: Some(Action::Code),
            ..base()
        })
        .unwrap();
        assert_eq!(c, 2);
        assert!(m.contains("--session"), "{m}");
        let (c, m) = code(Options {
            action: Some(Action::Code),
            session: Some("11111111-2222-3333-4444-555555555555".into()),
            ..base()
        })
        .unwrap();
        assert_eq!(c, 2);
        assert!(m.contains("--to"), "{m}");
        // A run needs no --to.
        assert!(
            code(Options {
                action: Some(Action::Code),
                session: Some("01M64TNMZVP42AZ6RKRFDZDBMV".into()),
                ..base()
            })
            .is_none()
        );
        let (c, m) = code(Options {
            limit: Some(0),
            ..base()
        })
        .unwrap();
        assert_eq!(c, 2);
        assert!(m.contains("100"), "{m}");
        let (c, m) = code(Options {
            limit: Some(201),
            session: Some("s".into()),
            ..base()
        })
        .unwrap();
        assert_eq!(c, 2);
        assert!(m.contains("200"), "{m}");
        let (c, _) = code(Options {
            to: Some("P".into()),
            ..base()
        })
        .unwrap();
        assert_eq!(c, 2);
    }
}
