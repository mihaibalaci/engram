//! Synthetic Claude Code transcripts, for the tests that link adapter prompts to runs.
//!
//! Everything written here is invented: the text of every prompt starts with `FIXTURE`, the
//! uuids and the session id are fixed strings, and nothing is read from a real
//! `~/.claude`. [`TranscriptBuilder::user`] refuses text that does not start with `FIXTURE`, so
//! real conversation content cannot reach a fixture by accident.

#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};

pub const SESSION: &str = "11111111-2222-3333-4444-555555555555";

/// Every string a fixture carries starts with this.
pub const PREFIX: &str = "FIXTURE";

pub struct TranscriptBuilder {
    path: PathBuf,
    repo: PathBuf,
    session: String,
}

impl TranscriptBuilder {
    /// A transcript at `<config_dir>/projects/-fixture/<session>.jsonl` for work in `repo`.
    pub fn new(config_dir: &Path, repo: &Path, session: &str) -> Self {
        let dir = config_dir.join("projects").join("-fixture");
        std::fs::create_dir_all(&dir).expect("transcript dir");
        let path = dir.join(format!("{session}.jsonl"));
        Self {
            path,
            repo: repo.to_path_buf(),
            session: session.to_owned(),
        }
    }

    /// A transcript at `<config_dir>/projects/<project>/<file_stem>.jsonl` whose records carry
    /// `session` as their session id. The file name and the session id are separate so a test can
    /// make a copy of a transcript under another name.
    pub fn in_project(
        config_dir: &Path,
        project: &str,
        file_stem: &str,
        repo: &Path,
        session: &str,
    ) -> Self {
        let dir = config_dir.join("projects").join(project);
        std::fs::create_dir_all(&dir).expect("transcript dir");
        Self {
            path: dir.join(format!("{file_stem}.jsonl")),
            repo: repo.to_path_buf(),
            session: session.to_owned(),
        }
    }

    fn append(&mut self, line: &str) -> &mut Self {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .expect("open transcript");
        writeln!(file, "{line}").expect("append transcript line");
        self
    }

    /// Append any line as it is (for malformed and hostile fixtures). The caller keeps the
    /// `FIXTURE` rule for anything that looks like conversation text.
    pub fn raw(&mut self, line: &str) -> &mut Self {
        self.append(line)
    }

    /// Append bytes with no newline: a record the agent is still writing.
    pub fn partial(&mut self, bytes: &str) -> &mut Self {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .expect("open transcript");
        file.write_all(bytes.as_bytes()).expect("append");
        self
    }

    fn json_line(&self, v: serde_json::Value) -> String {
        v.to_string()
    }

    /// A human prompt chained to `parent` (`None` for the first prompt of a session).
    pub fn prompt(
        &mut self,
        uuid: &str,
        parent: Option<&str>,
        timestamp: &str,
        text: &str,
    ) -> &mut Self {
        assert!(text.starts_with(PREFIX), "fixture text: {text:?}");
        assert!(uuid.starts_with(PREFIX), "fixture uuid: {uuid:?}");
        let line = self.json_line(serde_json::json!({
            "parentUuid": parent,
            "isSidechain": false,
            "type": "user",
            "uuid": uuid,
            "sessionId": self.session,
            "cwd": self.repo.display().to_string(),
            "gitBranch": "main",
            "version": "2.1.63",
            "timestamp": timestamp,
            "message": { "role": "user", "content": text }
        }));
        self.append(&line)
    }

    /// A prompt-shaped record that belongs to a subagent (`isSidechain: true`).
    pub fn sidechain_prompt(&mut self, uuid: &str, parent: &str, text: &str) -> &mut Self {
        assert!(text.starts_with(PREFIX), "fixture text: {text:?}");
        assert!(uuid.starts_with(PREFIX), "fixture uuid: {uuid:?}");
        let line = self.json_line(serde_json::json!({
            "parentUuid": parent,
            "isSidechain": true,
            "type": "user",
            "uuid": uuid,
            "sessionId": self.session,
            "cwd": self.repo.display().to_string(),
            "timestamp": now_iso(0),
            "message": { "role": "user", "content": text }
        }));
        self.append(&line)
    }

    /// An assistant record under `parent` with a text block and the given tool calls.
    pub fn reply(&mut self, uuid: &str, parent: &str, text: &str, tools: &[&str]) -> &mut Self {
        assert!(text.starts_with(PREFIX), "fixture text: {text:?}");
        let mut blocks = vec![serde_json::json!({ "type": "text", "text": text })];
        for t in tools {
            blocks.push(serde_json::json!({
                "type": "tool_use", "id": t, "name": "FixtureTool", "input": { "k": "FIXTURE v" }
            }));
        }
        let line = self.json_line(serde_json::json!({
            "parentUuid": parent,
            "isSidechain": false,
            "type": "assistant",
            "uuid": uuid,
            "sessionId": self.session,
            "cwd": self.repo.display().to_string(),
            "version": "2.1.63",
            "timestamp": now_iso(0),
            "message": { "role": "assistant", "content": blocks }
        }));
        self.append(&line)
    }

    /// The tool result answering `tool`, a child of `parent`.
    pub fn result(&mut self, uuid: &str, parent: &str, tool: &str) -> &mut Self {
        let line = self.json_line(serde_json::json!({
            "parentUuid": parent,
            "isSidechain": false,
            "type": "user",
            "uuid": uuid,
            "sourceToolAssistantUUID": parent,
            "sessionId": self.session,
            "cwd": self.repo.display().to_string(),
            "timestamp": now_iso(0),
            "message": { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": tool, "content": "FIXTURE tool output" }
            ] }
        }));
        self.append(&line)
    }

    /// A `file-history-snapshot` for `message_id`.
    pub fn snapshot(&mut self, message_id: &str) -> &mut Self {
        let line = self.json_line(serde_json::json!({
            "type": "file-history-snapshot",
            "messageId": message_id,
            "snapshot": { "messageId": message_id, "trackedFileBackups": {} },
            "isSnapshotUpdate": false
        }));
        self.append(&line)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one human prompt. `timestamp` is RFC 3339 (see [`iso`]).
    pub fn user(&mut self, uuid: &str, timestamp: &str, text: &str) -> &mut Self {
        assert!(
            text.starts_with(PREFIX),
            "fixture text must start with {PREFIX}: {text:?}"
        );
        assert!(uuid.starts_with(PREFIX), "fixture uuid: {uuid:?}");
        let line = serde_json::json!({
            "type": "user",
            "uuid": uuid,
            "sessionId": self.session,
            "cwd": self.repo.display().to_string(),
            "gitBranch": "main",
            "version": "2.1.63",
            "timestamp": timestamp,
            "message": { "role": "user", "content": text }
        });
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .expect("open transcript");
        writeln!(file, "{line}").expect("append transcript line");
        self
    }
}

/// `unix_secs` as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn iso(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The wall clock now, `offset_secs` later (or earlier, when negative), as RFC 3339.
pub fn now_iso(offset_secs: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    iso(i64::try_from(now).expect("fits") + offset_secs)
}
