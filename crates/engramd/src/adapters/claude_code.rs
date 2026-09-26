//! Claude Code session transcripts.
//!
//! # The format
//!
//! Sessions live at `~/.claude/projects/<encoded-cwd>/<session-id>.jsonl`, one JSON object
//! per line, append-only. Records carry a `type` (`user`, `assistant`, `system`,
//! `progress`, `file-history-snapshot`, `queue-operation`, `pr-link`, …) alongside
//! `uuid`, `parentUuid`, `sessionId`, `cwd`, `gitBranch`, `version` and an RFC 3339
//! `timestamp`. Documented externally at
//! [korjwl1/toki](https://github.com/korjwl1/toki/blob/main/docs/claude-code-jsonl-format.md)
//! and [kvsankar/agent-history](https://github.com/kvsankar/agent-history/blob/master/docs/claude-format.md);
//! Anthropic does not specify it.
//!
//! # What counts as an intent
//!
//! A `type: "user"` record whose `message.content` is a **string**. That is a real human
//! prompt; tool results are also `type: "user"` but carry an array of content blocks, and
//! ingesting those would turn one task into forty intents named "tool_result".
//!
//! An intent's window runs from its own timestamp to the timestamp of the next user
//! prompt in the same session. The last prompt in a file stays open, which is correct —
//! the session may still be running — and closes on a later sync once a successor
//! appears.
//!
//! # Resumability
//!
//! Byte offsets, guarded by a checksum of the first 4 KiB. Claude Code appends, so a
//! matching checksum means the offset is still meaningful; a mismatch means the file was
//! rotated or rewritten and the adapter re-reads from the start. Re-reading is safe
//! because `source_ref` is the record `uuid` and ingest is an upsert on it.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{
    AdapterError, Batch, Resume, SessionAdapter, SessionIntent, head_checksum, head_matches,
    is_within,
};

pub const ADAPTER: &str = "claude_code";
pub const AGENT: &str = "claude-code";

/// Cap on a single line. A transcript line carrying a whole pasted file can be megabytes;
/// the fields we want are all small, and a title is truncated anyway.
const MAX_LINE: usize = 1 << 20;

/// Longest prompt text kept as the intent body.
const MAX_BODY: usize = 10_000;

pub struct ClaudeCode {
    root: Option<PathBuf>,
}

impl ClaudeCode {
    #[must_use]
    pub fn new() -> Self {
        Self {
            root: projects_dir(),
        }
    }

    /// Point the adapter at a specific `projects` directory. Tests only.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn rooted_at(root: PathBuf) -> Self {
        Self { root: Some(root) }
    }
}

impl Default for ClaudeCode {
    fn default() -> Self {
        Self::new()
    }
}

/// `$CLAUDE_CONFIG_DIR/projects`, else `~/.claude/projects`.
fn projects_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join("projects"));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude").join("projects"))
}

impl SessionAdapter for ClaudeCode {
    fn name(&self) -> &'static str {
        ADAPTER
    }

    fn sources(&self, repo_root: &Path) -> Result<Vec<PathBuf>, AdapterError> {
        let Some(root) = &self.root else {
            return Err(AdapterError::NotPresent(
                "no HOME, so ~/.claude cannot be located".into(),
            ));
        };
        if !root.is_dir() {
            return Err(AdapterError::NotPresent(format!(
                "{} does not exist; Claude Code has not run on this machine",
                root.display()
            )));
        }

        // Every project directory is scanned, and the decision about whether a session
        // belongs to this repo is made from the `cwd` inside it. Reproducing Claude
        // Code's path-to-directory-name encoding would be faster and would silently miss
        // sessions the day that encoding changes.
        let mut out = Vec::new();
        let entries = std::fs::read_dir(root)
            .map_err(|e| AdapterError::Unreadable(format!("{}: {e}", root.display())))?;
        for project in entries.flatten() {
            if !project.path().is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(project.path()) else {
                continue;
            };
            for f in files.flatten() {
                let p = f.path();
                if p.extension().is_some_and(|e| e == "jsonl") && file_mentions_root(&p, repo_root) {
                    out.push(p);
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn read(
        &self,
        source: &Path,
        repo_root: &Path,
        resume: &Resume,
    ) -> Result<Batch, AdapterError> {
        let bytes = std::fs::read(source)
            .map_err(|e| AdapterError::Unreadable(format!("{}: {e}", source.display())))?;
        // A head that no longer matches means the offset was measured against bytes that are
        // gone. Starting over is correct and cheap: ingest is idempotent on the record uuid.
        let start = if head_matches(&bytes, &resume.head_checksum) {
            usize::try_from(resume.byte_offset)
                .unwrap_or(0)
                .min(bytes.len())
        } else {
            0
        };
        let checksum = head_checksum(&bytes);

        let mut batch = Batch::default();
        let mut consumed = start;
        let mut last_event = resume.last_event_at;

        for line in bytes[start..].split_inclusive(|b| *b == b'\n') {
            // A trailing partial line means the agent is mid-write. Stop before it so the
            // next sync sees it whole rather than counting it as a parse failure.
            if !line.ends_with(b"\n") {
                break;
            }
            consumed += line.len();

            let trimmed = line.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() > MAX_LINE {
                batch.parse_failures += 1;
                continue;
            }
            let Ok(v) = serde_json::from_slice::<Value>(trimmed) else {
                batch.parse_failures += 1;
                continue;
            };

            match prompt_from(&v, repo_root) {
                Record::Prompt(s) => {
                    last_event = Some(s.started_at);
                    // The previous prompt's window ends where this one begins.
                    if let Some(prev) = batch.sessions.last_mut() {
                        prev.ended_at = Some(s.started_at);
                    }
                    batch.sessions.push(s);
                }
                Record::Skip => {}
                Record::Malformed => batch.parse_failures += 1,
            }
        }

        batch.next = Resume {
            byte_offset: u64::try_from(consumed).unwrap_or(0),
            head_checksum: checksum,
            last_event_at: last_event,
            parse_failures: resume.parse_failures + batch.parse_failures,
        };
        Ok(batch)
    }
}

/// What one transcript line turned out to be.
enum Record {
    /// A human prompt: a unit of work.
    Prompt(SessionIntent),
    /// A record type we deliberately skip. Not an error.
    Skip,
    /// A record that looks like a prompt but is missing what we need.
    Malformed,
}

/// Turn one transcript record into a session intent, if that is what it is.
fn prompt_from(v: &Value, repo_root: &Path) -> Record {
    if v.get("type").and_then(Value::as_str) != Some("user") {
        return Record::Skip;
    }
    // Synthetic records the CLI injects for its own bookkeeping, not human input.
    if v.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return Record::Skip;
    }

    // Tool results are also `type: "user"` but carry content blocks. Treating them as
    // prompts would turn one task into dozens of intents named after tool calls.
    let Some(text) = v
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
    else {
        return Record::Skip;
    };
    let text = text.trim();
    if text.is_empty() {
        return Record::Skip;
    }
    // Slash commands and CLI control chatter are not units of work.
    if text.starts_with("<command-name>") || text.starts_with("<local-command") {
        return Record::Skip;
    }

    // Sessions for other repositories share the same directory tree, so this filter is
    // load-bearing rather than an optimisation.
    if let Some(cwd) = v.get("cwd").and_then(Value::as_str) {
        if !is_within(Path::new(cwd), repo_root) {
            return Record::Skip;
        }
    } else {
        // Without a cwd there is no way to know whose repository this was. Attributing it
        // to whichever repo happened to be syncing would be a fabrication.
        return Record::Skip;
    }

    let Some(uuid) = v.get("uuid").and_then(Value::as_str) else {
        return Record::Malformed;
    };
    let Some(started_at) = v
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(super::parse_rfc3339)
    else {
        return Record::Malformed;
    };

    Record::Prompt(SessionIntent {
        adapter: ADAPTER,
        agent: AGENT,
        source_ref: uuid.to_owned(),
        session_id: v
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        title: title_of(text),
        body: Some(truncate(text, MAX_BODY)),
        model: v
            .get("message")
            .and_then(|m| m.get("model"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        started_at,
        ended_at: None,
    })
}

/// First non-empty line, bounded. The schema allows 500 characters for a title.
fn title_of(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or(text);
    truncate(line.trim(), 500)
}

/// Truncate on a character boundary, since prompts are arbitrary user text.
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let cut = (0..=max).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
    s[..cut].to_owned()
}

/// Cheap pre-filter: does this transcript mention the repository at all?
///
/// Reads the file once looking for a `cwd` under `repo_root`. Avoids parsing every line
/// of every project's history on each sync, while still deciding by content rather than
/// by an encoded directory name.
fn file_mentions_root(path: &Path, repo_root: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    // The first record carries `cwd`, so a bounded read is enough.
    let head = &bytes[..bytes.len().min(64 << 10)];
    let Ok(text) = std::str::from_utf8(head) else {
        return false;
    };
    for line in text.lines() {
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && let Some(cwd) = v.get("cwd").and_then(Value::as_str)
        {
            return is_within(Path::new(cwd), repo_root);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// A transcript directory holding one session file.
    struct Fixture {
        _dir: tempfile::TempDir,
        projects: PathBuf,
        repo: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects");
        let repo = dir.path().join("work").join("api");
        std::fs::create_dir_all(projects.join("-work-api")).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        Fixture {
            _dir: dir,
            projects,
            repo,
        }
    }

    impl Fixture {
        fn session_path(&self) -> PathBuf {
            self.projects.join("-work-api").join("sess-1.jsonl")
        }

        fn write_lines(&self, lines: &[String]) {
            let mut f = std::fs::File::create(self.session_path()).unwrap();
            for l in lines {
                writeln!(f, "{l}").unwrap();
            }
        }

        fn append_lines(&self, lines: &[String]) {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(self.session_path())
                .unwrap();
            for l in lines {
                writeln!(f, "{l}").unwrap();
            }
        }

        fn adapter(&self) -> ClaudeCode {
            ClaudeCode::rooted_at(self.projects.clone())
        }

        fn read(&self, resume: &Resume) -> Batch {
            self.adapter()
                .read(&self.session_path(), &self.repo, resume)
                .unwrap()
        }
    }

    /// A `type: "user"` prompt record, as documented.
    fn user(uuid: &str, cwd: &str, ts: &str, text: &str) -> String {
        serde_json::json!({
            "type": "user",
            "uuid": uuid,
            "parentUuid": null,
            "sessionId": "11111111-2222-3333-4444-555555555555",
            "cwd": cwd,
            "gitBranch": "main",
            "version": "2.1.63",
            "timestamp": ts,
            "message": { "role": "user", "content": text }
        })
        .to_string()
    }

    #[test]
    fn a_human_prompt_becomes_an_intent() {
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        f.write_lines(&[user(
            "u-1",
            &cwd,
            "2026-03-08T12:00:00.500Z",
            "add rate limiting to the public API\nuse a token bucket",
        )]);

        let batch = f.read(&Resume::default());
        assert_eq!(batch.sessions.len(), 1);
        let s = &batch.sessions[0];
        assert_eq!(s.adapter, "claude_code");
        assert_eq!(s.agent, "claude-code");
        assert_eq!(s.source_ref, "u-1");
        assert_eq!(
            s.title, "add rate limiting to the public API",
            "the title is the first line, not the whole prompt"
        );
        assert_eq!(s.body.as_deref(), Some("add rate limiting to the public API\nuse a token bucket"));
        assert!(s.ended_at.is_none(), "the last prompt in a file is still open");
        assert_eq!(batch.parse_failures, 0);
    }

    #[test]
    fn tool_results_are_not_mistaken_for_prompts() {
        // Tool results share `type: "user"` but carry content blocks. Ingesting them would
        // turn one task into dozens of intents named after tool calls, which is the
        // difference between a usable timeline and noise.
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        let tool_result = serde_json::json!({
            "type": "user",
            "uuid": "u-2",
            "cwd": cwd,
            "timestamp": "2026-03-08T12:00:01Z",
            "message": {
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "ok" }]
            }
        })
        .to_string();

        f.write_lines(&[
            user("u-1", &cwd, "2026-03-08T12:00:00Z", "do the thing"),
            tool_result,
        ]);

        let batch = f.read(&Resume::default());
        assert_eq!(batch.sessions.len(), 1);
        assert_eq!(batch.sessions[0].source_ref, "u-1");
        assert_eq!(
            batch.parse_failures, 0,
            "a record we deliberately skip is not a parse failure"
        );
    }

    #[test]
    fn other_record_types_are_skipped_without_being_counted_as_failures() {
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        let others: Vec<String> = ["assistant", "system", "progress", "queue-operation", "pr-link"]
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": t, "uuid": format!("x-{t}"), "cwd": cwd,
                    "timestamp": "2026-03-08T12:00:00Z"
                })
                .to_string()
            })
            .collect();
        f.write_lines(&others);

        let batch = f.read(&Resume::default());
        assert!(batch.sessions.is_empty());
        assert_eq!(batch.parse_failures, 0);
    }

    #[test]
    fn a_later_prompt_closes_the_one_before_it() {
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        f.write_lines(&[
            user("u-1", &cwd, "2026-03-08T12:00:00Z", "first task"),
            user("u-2", &cwd, "2026-03-08T12:30:00Z", "second task"),
        ]);

        let batch = f.read(&Resume::default());
        assert_eq!(batch.sessions.len(), 2);
        assert_eq!(
            batch.sessions[0].ended_at,
            Some(batch.sessions[1].started_at),
            "an intent's window has to end where the next prompt begins, or both claim \
             the same bursts"
        );
        assert!(batch.sessions[1].ended_at.is_none());
    }

    #[test]
    fn sessions_for_other_repositories_are_ignored() {
        // Every project shares one directory tree, so this filter is load-bearing: without
        // it, syncing one repo would import another repo's history.
        let f = fixture();
        f.write_lines(&[user(
            "u-1",
            "/somewhere/else",
            "2026-03-08T12:00:00Z",
            "not our work",
        )]);
        assert!(f.read(&Resume::default()).sessions.is_empty());
    }

    #[test]
    fn a_record_without_a_cwd_is_never_adopted() {
        // Attributing a session to whichever repository happened to be syncing would be a
        // fabrication, and confidence 50 does not make a fabrication acceptable.
        let f = fixture();
        let no_cwd = serde_json::json!({
            "type": "user", "uuid": "u-1", "timestamp": "2026-03-08T12:00:00Z",
            "message": { "role": "user", "content": "whose is this?" }
        })
        .to_string();
        f.write_lines(&[no_cwd]);
        assert!(f.read(&Resume::default()).sessions.is_empty());
    }

    #[test]
    fn a_reread_resumes_from_the_offset_and_yields_only_new_prompts() {
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        f.write_lines(&[user("u-1", &cwd, "2026-03-08T12:00:00Z", "first")]);

        let first = f.read(&Resume::default());
        assert_eq!(first.sessions.len(), 1);

        f.append_lines(&[user("u-2", &cwd, "2026-03-08T12:30:00Z", "second")]);
        let second = f.read(&first.next);
        assert_eq!(
            second.sessions.len(),
            1,
            "an append must not re-yield history already ingested"
        );
        assert_eq!(second.sessions[0].source_ref, "u-2");
    }

    #[test]
    fn a_rewritten_file_is_re_read_from_the_start() {
        // The offset was measured against bytes that are gone. Trusting it would skip
        // real sessions; re-reading is safe because ingest keys on the record uuid.
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        f.write_lines(&[user("u-1", &cwd, "2026-03-08T12:00:00Z", "first")]);
        let first = f.read(&Resume::default());

        f.write_lines(&[
            user("v-1", &cwd, "2026-03-09T09:00:00Z", "rotated one"),
            user("v-2", &cwd, "2026-03-09T09:05:00Z", "rotated two"),
        ]);
        let second = f.read(&first.next);
        assert_eq!(second.sessions.len(), 2, "rotation must force a full re-read");
    }

    #[test]
    fn a_half_written_trailing_line_is_left_for_the_next_sync() {
        // The agent is appending as we read. Counting the partial line as a failure would
        // inflate the failure count on every single sync of a live session.
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        f.write_lines(&[user("u-1", &cwd, "2026-03-08T12:00:00Z", "complete")]);
        {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(f.session_path())
                .unwrap();
            write!(file, "{{\"type\":\"user\",\"uuid\":\"u-2\",\"cw").unwrap();
        }

        let batch = f.read(&Resume::default());
        assert_eq!(batch.sessions.len(), 1);
        assert_eq!(batch.parse_failures, 0, "a partial line is not a bad line");

        // And once it completes, it is picked up.
        f.append_lines(&[String::new()]);
        let complete = user("u-2", &cwd, "2026-03-08T12:30:00Z", "the rest arrived");
        f.append_lines(&[complete]);
        let again = f.read(&Resume::default());
        assert!(again.sessions.iter().any(|s| s.source_ref == "u-2"));
    }

    #[test]
    fn garbage_lines_are_counted_and_do_not_stop_the_scan() {
        // The rule the whole module rests on: a format change degrades loudly and never
        // takes the daemon down.
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        f.write_lines(&[
            "{not json at all".to_owned(),
            user("u-1", &cwd, "2026-03-08T12:00:00Z", "still works"),
            "}}}".to_owned(),
        ]);

        let batch = f.read(&Resume::default());
        assert_eq!(batch.sessions.len(), 1, "a bad line must not abort the file");
        assert_eq!(batch.parse_failures, 2);
        assert_eq!(
            batch.next.parse_failures, 2,
            "failures accumulate in the cursor so a broken format is visible over time"
        );
    }

    #[test]
    fn a_prompt_with_an_unparseable_timestamp_is_a_failure_not_a_guess() {
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        f.write_lines(&[user("u-1", &cwd, "whenever", "no usable time")]);
        let batch = f.read(&Resume::default());
        assert!(batch.sessions.is_empty());
        assert_eq!(
            batch.parse_failures, 1,
            "inventing a time would misattribute every burst in the window"
        );
    }

    #[test]
    fn discovery_finds_only_transcripts_that_mention_this_repository() {
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        f.write_lines(&[user("u-1", &cwd, "2026-03-08T12:00:00Z", "ours")]);

        // A second project, belonging to a different repository.
        let other = f.projects.join("-work-other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join("sess-2.jsonl"),
            format!(
                "{}\n",
                user("o-1", "/work/other", "2026-03-08T12:00:00Z", "theirs")
            ),
        )
        .unwrap();

        let found = f.adapter().sources(&f.repo).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0], f.session_path());
    }

    #[test]
    fn a_missing_installation_is_reported_as_absent_not_as_an_error() {
        // "Claude Code is not installed" and "Claude Code is broken" need different
        // messages: the first is normal, the second is a bug report.
        let dir = tempfile::tempdir().unwrap();
        let adapter = ClaudeCode::rooted_at(dir.path().join("nope"));
        match adapter.sources(dir.path()) {
            Err(AdapterError::NotPresent(msg)) => {
                assert!(msg.contains("has not run"), "{msg}");
            }
            other => panic!("expected NotPresent, got {other:?}"),
        }
    }

    #[test]
    fn a_long_prompt_is_truncated_on_a_character_boundary() {
        // Prompts are arbitrary user text. Slicing mid-codepoint would panic.
        let f = fixture();
        let cwd = f.repo.to_string_lossy().to_string();
        let long = "é".repeat(MAX_BODY);
        f.write_lines(&[user("u-1", &cwd, "2026-03-08T12:00:00Z", &long)]);
        let batch = f.read(&Resume::default());
        let body = batch.sessions[0].body.as_ref().unwrap();
        assert!(body.len() <= MAX_BODY);
        assert!(body.chars().all(|c| c == 'é'));
    }
}
