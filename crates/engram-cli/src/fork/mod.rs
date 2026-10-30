//! The Claude Code conversation fork (design section 8).
//!
//! `engram rewind --conversation` makes a NEW transcript file holding the conversation up to just
//! before a chosen prompt, with a new session id, in the directory Claude Code keeps the original.
//! The original is only ever opened read-only. Best effort, and validated against synthetic
//! fixtures only: nothing here has been run against a real Claude Code.
//!
//! The module runs in the CLI process: it is not an RPC, so neither the web UI nor an agent over
//! MCP can reach it, and it starts no other program. Nothing typed on the command line becomes
//! part of a path, a written byte or a comparison other than equality with file data.
//!
//! - [`index`]: one bounded pass over the transcript.
//! - [`chain`]: which records are kept, and when a fork is refused.
//! - [`splice`]: the byte-exact rewrite of the top-level `sessionId`.
//! - [`paths`]: the projects root, the candidate and destination checks, the new session id.
//! - [`write`]: the create-exclusive, link-to-publish write and the self-check.
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::Serialize;

pub mod chain;
pub mod index;
pub mod paths;
pub mod splice;
pub mod write;

use chain::Counts;
use index::MAX_LINE;
use paths::Probe;

/// What the fork cannot do, printed under every fork surface next to the label.
pub const FORK_LIMITS: &str = "The fork keeps the conversation text up to this prompt. It cannot reconstruct the model's context beyond that, tool state, permission grants, --mcp-config/--settings/--add-dir choices, subagent transcripts, or Claude Code's own file backups (so Claude's /rewind code restore inside the fork may report nothing to restore). It is a new file holding the earlier part of the conversation, not an equivalent of /rewind. It is a second copy of a transcript that may contain secrets; Engram's secret scan is not applied to transcripts. A session that is still being written is forked as of the bytes read now.";

/// Files above this size print a progress line while they are read.
const BIG_FILE: u64 = 50 * 1024 * 1024;

/// Why a fork was not made. The text says what was and was not changed.
#[derive(Debug)]
pub struct Refusal(pub String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A refusal before anything was written.
fn nothing(cause: impl std::fmt::Display) -> Refusal {
    Refusal(printable(&format!("{cause}. Nothing was changed.")))
}

/// A failure while writing: the original is untouched and the text says what was left.
fn failed(cause: impl std::fmt::Display) -> Refusal {
    Refusal(printable(&format!(
        "{cause}. The original transcript was not modified."
    )))
}

/// What a fork request is made from. Everything comes from the daemon's records or the
/// environment; nothing from the command line is joined into a path.
pub struct Request<'a> {
    /// `$CLAUDE_CONFIG_DIR/projects` or `$HOME/.claude/projects`.
    pub root: &'a Path,
    /// The daemon's transcript paths for this repository: untrusted data, re-validated here.
    pub candidates: &'a [String],
    /// The `uuid` of the chosen prompt's transcript record (the intent's `source_ref`).
    pub source_ref: &'a str,
    /// The Claude Code session id of the prompt.
    pub session: &'a str,
    pub repo_root: &'a Path,
}

/// What the fork would do. Printed before anything is written; holds no transcript text.
#[derive(Debug, Clone, Serialize)]
pub struct ForkPlan {
    pub original: String,
    pub fork: String,
    pub old_session: String,
    pub new_session: String,
    /// Octal, for example `0600`.
    pub mode: String,
    pub lines: usize,
    pub counts: Counts,
    pub compaction_boundary: bool,
    /// `cd <dir> && claude --resume <id>`, or the id form alone when the recorded directory is
    /// not safe to print.
    pub resume_by_id: String,
    pub resume_by_path: String,
    /// The same label every fork surface prints.
    pub label: &'static str,
    /// The same limits line every fork surface prints.
    pub limits: &'static str,
    #[serde(skip)]
    internal: Internal,
}

#[derive(Debug, Clone, Default)]
struct Internal {
    root: PathBuf,
    source: PathBuf,
    dev: u64,
    ino: u64,
    planned_len: u64,
    spans: Vec<(u64, u64)>,
    cut_start: u64,
    cut_uuid: String,
    mode: u32,
}

/// What was done.
#[derive(Debug, Clone, Serialize)]
pub struct ForkResult {
    #[serde(flatten)]
    pub plan: ForkPlan,
    pub bytes: u64,
    /// The original grew while the fork was written (a live session appends to it).
    pub original_changed: bool,
}

/// Whether `c` could move the cursor, start a new line or reorder the text around it when printed:
/// a control character, a line or paragraph separator, or a zero-width or bidirectional format
/// character.
pub(crate) fn is_unprintable(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
        )
}

/// `text` with those characters replaced, for printing a value that came from a file. Every
/// message that can carry a transcript id or a path goes through this once, at its source.
pub(crate) fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if is_unprintable(c) { '?' } else { c })
        .collect()
}

fn big_file_notice(len: u64) {
    use std::io::Write;
    if len > BIG_FILE {
        let _ = writeln!(
            std::io::stderr(),
            "reading the transcript ({} MB)…",
            len / (1024 * 1024)
        );
    }
}

struct Hit {
    path: PathBuf,
    start: u64,
    dev: u64,
    ino: u64,
    len: u64,
}

/// The one transcript line that is this prompt, across the repository's candidate files.
fn locate(req: &Request<'_>, root: &Path, probe: &Probe) -> Result<Hit, Refusal> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut skipped = 0usize;
    for c in req.candidates {
        match paths::check_candidate(root, c, probe) {
            Ok(p) if !files.contains(&p) => files.push(p),
            Ok(_) => {}
            Err(_) => skipped += 1,
        }
    }
    if files.is_empty() {
        let extra = if skipped > 0 {
            format!(" ({skipped} recorded path(s) were not safe to use)")
        } else {
            String::new()
        };
        return Err(nothing(format!(
            "no Claude Code transcript for this repository under {}{extra}",
            printable(&root.display().to_string())
        )));
    }
    let mut hits: Vec<Hit> = Vec::new();
    for path in files {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let Ok(meta) = file.metadata() else { continue };
        big_file_notice(meta.len());
        let found = index::records_naming(&file, meta.len(), MAX_LINE, req.source_ref, req.session)
            .map_err(|e| {
                nothing(format!(
                    "reading {}: {e}",
                    printable(&path.display().to_string())
                ))
            })?;
        for start in found {
            hits.push(Hit {
                path: path.clone(),
                start,
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
            });
        }
    }
    match hits.len() {
        0 => Err(nothing(
            "no transcript record maps to this prompt (its record is not in any transcript Engram can read for this repository)",
        )),
        1 => Ok(hits.remove(0)),
        n => {
            let mut distinct: Vec<String> = hits
                .iter()
                .map(|h| printable(&h.path.display().to_string()))
                .collect();
            distinct.dedup();
            if distinct.len() > 1 {
                Err(nothing(format!(
                    "this prompt's record is in {} files under {} with the same session id: {}. Engram cannot tell which one is the original and will not guess. Remove or move the stale copy and run again",
                    distinct.len(),
                    printable(&root.display().to_string()),
                    distinct.join(", ")
                )))
            } else {
                Err(nothing(format!(
                    "this prompt's record appears {n} times in {}. Engram cannot tell which one is meant and will not guess",
                    distinct[0]
                )))
            }
        }
    }
}

/// Build the plan for a fork before the prompt `req.source_ref`.
pub fn plan(req: &Request<'_>) -> Result<ForkPlan, Refusal> {
    plan_with(req, &Probe::real(), &mut paths::new_session_id)
}

/// [`plan`] with the owner and device probe and the id source supplied (tests).
pub fn plan_with(
    req: &Request<'_>,
    probe: &Probe,
    new_id: &mut dyn FnMut() -> std::io::Result<String>,
) -> Result<ForkPlan, Refusal> {
    if req.source_ref.is_empty() {
        return Err(nothing("this prompt has no transcript record id"));
    }
    if !paths::is_uuid_shape(req.session) {
        return Err(nothing(
            "the session id is not a uuid, so Engram will not use it to find or name a transcript",
        ));
    }
    if !req.root.exists() {
        return Err(nothing(format!(
            "no Claude Code transcript for this repository under {}",
            printable(&req.root.display().to_string())
        )));
    }
    let root = paths::open_root(req.root, probe)
        .map_err(|e| nothing(format!("refusing to write: {e}")))?;
    let hit = locate(req, &root, probe)?;

    // Index the one file that holds the prompt.
    let file =
        File::open(&hit.path).map_err(|e| nothing(format!("opening the transcript: {e}")))?;
    let idx = index::index(&file, hit.len, MAX_LINE)
        .map_err(|e| nothing(format!("reading the transcript: {e}")))?;
    let cut = idx
        .entries
        .iter()
        .position(|e| e.start == hit.start)
        .filter(|&i| idx.entries[i].rec().is_some())
        .ok_or_else(|| nothing("no transcript record maps to this prompt"))?;
    let cut_rec = idx.entries[cut].rec().expect("checked above");
    chain::check_cut(cut_rec).map_err(nothing)?;
    let cwd = cut_rec.cwd.clone().unwrap_or_default();
    if cwd.is_empty() || !paths::is_within(Path::new(&cwd), req.repo_root) {
        return Err(nothing(
            "the prompt's recorded working directory is not inside this repository",
        ));
    }
    let sel = chain::select(&idx, cut).map_err(nothing)?;
    if sel.old_session != req.session || !paths::is_uuid_shape(&sel.old_session) {
        return Err(nothing(
            "the transcript record belongs to another session than the one chosen",
        ));
    }

    // A new id, and a destination that is safe and free.
    let mut last = None;
    let mut chosen = None;
    for _ in 0..4 {
        let id = new_id().map_err(|e| nothing(format!("no random id available: {e}")))?;
        if id == sel.old_session {
            continue;
        }
        match paths::check_destination(&root, &hit.path, &id, probe) {
            Ok(dest) => {
                chosen = Some((id, dest));
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    let Some((new_session, dest)) = chosen else {
        let why = last.map_or_else(|| "no free session id".to_owned(), |e| e.to_string());
        return Err(nothing(format!("refusing to write: {why}")));
    };

    let src_meta = file
        .metadata()
        .map_err(|e| nothing(format!("reading the transcript: {e}")))?;
    let mode = write::target_mode(src_meta.mode() & 0o7777);
    let spans: Vec<(u64, u64)> = sel
        .keep
        .iter()
        .map(|&i| (idx.entries[i].start, idx.entries[i].len))
        .collect();
    let cut_uuid = cut_rec.uuid.clone().unwrap_or_default();

    let original = printable(&hit.path.display().to_string());
    let fork = printable(&dest.final_path.display().to_string());
    let by_path = format!("claude --resume {}", crate::render::shell_arg(&fork));
    let by_id = if Path::new(&cwd).is_absolute() && !cwd.chars().any(is_unprintable) {
        format!(
            "cd {} && claude --resume {new_session}",
            crate::render::shell_arg(&cwd)
        )
    } else {
        format!("claude --resume {new_session}")
    };
    Ok(ForkPlan {
        original,
        fork,
        old_session: sel.old_session.clone(),
        new_session,
        mode: format!("{mode:04o}"),
        lines: spans.len(),
        counts: sel.counts,
        compaction_boundary: sel.compaction_boundary,
        resume_by_id: by_id,
        resume_by_path: by_path,
        label: crate::rewind::FORK_LABEL,
        limits: FORK_LIMITS,
        internal: Internal {
            root: req.root.to_path_buf(),
            source: hit.path,
            dev: hit.dev,
            ino: hit.ino,
            planned_len: idx.through,
            spans,
            cut_start: hit.start,
            cut_uuid,
            mode,
        },
    })
}

/// Write the fork the plan describes. Re-validates everything first: the transcript must be the
/// same file and its first `planned_len` bytes must give the same kept lines.
pub fn execute(plan: &ForkPlan) -> Result<ForkResult, Refusal> {
    execute_with(plan, &Probe::real())
}

pub fn execute_with(plan: &ForkPlan, probe: &Probe) -> Result<ForkResult, Refusal> {
    let i = &plan.internal;
    let root =
        paths::open_root(&i.root, probe).map_err(|e| nothing(format!("refusing to write: {e}")))?;
    let dest = paths::check_destination(&root, &i.source, &plan.new_session, probe)
        .map_err(|e| nothing(format!("refusing to write: {e}")))?;
    let changed = || nothing("the transcript changed since the plan was shown; run again");
    let file = File::open(&i.source).map_err(|_| changed())?;
    let meta = file.metadata().map_err(|_| changed())?;
    if meta.dev() != i.dev || meta.ino() != i.ino || meta.len() < i.planned_len {
        return Err(changed());
    }
    let idx = index::index(&file, i.planned_len, MAX_LINE).map_err(|_| changed())?;
    let cut = idx
        .entries
        .iter()
        .position(|e| e.start == i.cut_start)
        .ok_or_else(changed)?;
    let sel = chain::select(&idx, cut).map_err(|_| changed())?;
    let spans: Vec<(u64, u64)> = sel
        .keep
        .iter()
        .map(|&k| (idx.entries[k].start, idx.entries[k].len))
        .collect();
    if spans != i.spans || sel.old_session != plan.old_session {
        return Err(changed());
    }
    let written = write::write_fork(
        &file,
        &spans,
        &plan.old_session,
        &plan.new_session,
        &i.cut_uuid,
        i.mode,
        &dest,
    )
    .map_err(|e| match e {
        write::WriteError::SelfCheck(_) => Refusal(printable(&format!("{e}."))),
        other => failed(format!("{other}. No fork file was left")),
    })?;
    Ok(ForkResult {
        plan: plan.clone(),
        bytes: written.bytes,
        original_changed: written.original_changed,
    })
}

fn block_header(out: &mut Vec<String>) {
    out.push(format!(
        "Conversation (Claude Code). {}",
        crate::rewind::FORK_LABEL
    ));
}

fn counts_line(c: &Counts) -> Vec<String> {
    let mut kept = vec![format!("{} chain", c.chain)];
    if c.file_history > 0 {
        kept.push(format!("{} file-history", c.file_history));
    }
    if c.summary > 0 {
        kept.push(format!("{} summary", c.summary));
    }
    let mut dropped = Vec::new();
    for (n, what) in [
        (c.after_cut, "after the cut"),
        (c.other_branch, "other branch"),
        (c.metadata, "metadata"),
        (c.unreferenced, "unreferenced"),
        (c.bad, "unreadable"),
    ] {
        if n > 0 {
            dropped.push(format!("{n} {what}"));
        }
    }
    for (kind, n) in &c.unknown {
        dropped.push(format!("{n} of unknown type {:?}", printable(kind)));
    }
    let mut lines = vec![format!(
        "keeps        {} records: {}",
        c.kept(),
        kept.join(", ")
    )];
    if dropped.is_empty() {
        lines.push("drops        nothing else".to_owned());
    } else {
        lines.push(format!(
            "drops        {}: {}",
            c.dropped(),
            dropped.join(", ")
        ));
    }
    lines
}

fn body(p: &ForkPlan, fork_word: &str, out: &mut Vec<String>) {
    out.push(format!(
        "  original     {}   (opened read-only, never modified)",
        p.original
    ));
    out.push(format!(
        "  {fork_word:<12} {}   (new file, mode {})",
        p.fork, p.mode
    ));
    out.push(format!("  new session  {}", p.new_session));
    for l in counts_line(&p.counts) {
        out.push(format!("  {l}"));
    }
    if p.compaction_boundary {
        out.push(
            "  note         a compaction boundary is in the chain; history before it is not part of the fork's chain".to_owned(),
        );
    }
    out.push(format!("  resume       {}", p.resume_by_id));
    out.push(format!("               {}", p.resume_by_path));
    out.push(format!("  limits       {FORK_LIMITS}"));
}

/// The block printed before anything is written.
pub fn describe_plan(p: &ForkPlan) -> Vec<String> {
    let mut out = Vec::new();
    block_header(&mut out);
    body(p, "fork would be", &mut out);
    out
}

/// The block printed after the fork was written.
pub fn describe_result(r: &ForkResult) -> Vec<String> {
    let mut out = Vec::new();
    block_header(&mut out);
    body(&r.plan, "fork", &mut out);
    if r.original_changed {
        out.push(
            "  note         the original grew while the fork was written (a live session appends to it); the fork is of the bytes read when it was planned".to_owned(),
        );
    }
    out
}

#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tests;
