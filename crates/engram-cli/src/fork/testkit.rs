//! Synthetic transcripts for the fork's unit tests. Everything here is invented: every uuid and
//! every piece of text starts with `FIXTURE`, and the session ids are fixed strings. Nothing is
//! read from a real `~/.claude`.
use std::path::Path;

pub const SESSION: &str = "11111111-2222-3333-4444-555555555555";

/// A transcript under construction: lines of JSON joined by newlines.
#[derive(Default, Clone)]
pub struct Fx {
    pub lines: Vec<String>,
    pub cwd: String,
}

fn q(s: &str) -> String {
    assert!(
        s.starts_with("FIXTURE"),
        "fixture strings start with FIXTURE: {s}"
    );
    serde_json::to_string(s).unwrap()
}

impl Fx {
    pub fn new(cwd: &str) -> Self {
        Self {
            lines: Vec::new(),
            cwd: cwd.to_owned(),
        }
    }

    pub fn raw(&mut self, line: impl Into<String>) -> &mut Self {
        self.lines.push(line.into());
        self
    }

    fn parent_json(parent: Option<&str>) -> String {
        parent.map_or_else(|| "null".to_owned(), q)
    }

    /// A human prompt.
    pub fn user(&mut self, uuid: &str, parent: Option<&str>, text: &str) -> &mut Self {
        let line = format!(
            r#"{{"parentUuid":{},"isSidechain":false,"type":"user","message":{{"role":"user","content":{}}},"uuid":{},"timestamp":"2024-01-01T00:00:00Z","cwd":{},"sessionId":"{SESSION}","version":"2.1.63"}}"#,
            Self::parent_json(parent),
            q(text),
            q(uuid),
            serde_json::to_string(&self.cwd).unwrap()
        );
        self.raw(line)
    }

    /// An assistant record with a text block and the given tool calls.
    pub fn assistant(&mut self, uuid: &str, parent: &str, text: &str, tools: &[&str]) -> &mut Self {
        let mut blocks = vec![format!(r#"{{"type":"text","text":{}}}"#, q(text))];
        for t in tools {
            blocks.push(format!(
                r#"{{"type":"tool_use","id":"{t}","name":"FixtureTool","input":{{"k":"FIXTURE v"}}}}"#
            ));
        }
        let line = format!(
            r#"{{"parentUuid":{},"isSidechain":false,"type":"assistant","message":{{"role":"assistant","content":[{}]}},"uuid":{},"timestamp":"2024-01-01T00:00:01Z","cwd":{},"sessionId":"{SESSION}"}}"#,
            q(parent),
            blocks.join(","),
            q(uuid),
            serde_json::to_string(&self.cwd).unwrap()
        );
        self.raw(line)
    }

    /// The tool-result record answering `tool` (a tool use id), a child of `parent`.
    pub fn result(&mut self, uuid: &str, parent: &str, tool: &str) -> &mut Self {
        let line = format!(
            r#"{{"parentUuid":{},"isSidechain":false,"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{tool}","content":"FIXTURE out"}}]}},"uuid":{},"sourceToolAssistantUUID":{},"timestamp":"2024-01-01T00:00:02Z","cwd":{},"sessionId":"{SESSION}"}}"#,
            q(parent),
            q(uuid),
            q(parent),
            serde_json::to_string(&self.cwd).unwrap()
        );
        self.raw(line)
    }

    pub fn snapshot(&mut self, message_id: &str) -> &mut Self {
        let line = format!(
            r#"{{"type":"file-history-snapshot","messageId":{},"snapshot":{{"messageId":{},"trackedFileBackups":{{}}}},"isSnapshotUpdate":false}}"#,
            q(message_id),
            q(message_id)
        );
        self.raw(line)
    }

    pub fn summary(&mut self, leaves: &[&str]) -> &mut Self {
        let leaves: Vec<String> = leaves.iter().map(|l| q(l)).collect();
        let line = format!(
            r#"{{"type":"summary","summary":"FIXTURE summary","leafUuids":[{}]}}"#,
            leaves.join(",")
        );
        self.raw(line)
    }

    pub fn title(&mut self) -> &mut Self {
        self.raw(format!(
            r#"{{"type":"ai-title","sessionId":"{SESSION}","aiTitle":"FIXTURE title"}}"#
        ))
    }

    pub fn text(&self) -> String {
        let mut s = self.lines.join("\n");
        s.push('\n');
        s
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.text().into_bytes()
    }

    pub fn write(&self, path: &Path) {
        std::fs::write(path, self.text()).unwrap();
    }
}

/// u1 > a1 > u2 > a2 > u3 > a3, one session, no tools.
pub fn simple(cwd: &str) -> Fx {
    let mut f = Fx::new(cwd);
    f.snapshot("FIXTURE-u1");
    f.user("FIXTURE-u1", None, "FIXTURE first")
        .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE reply one", &[])
        .snapshot("FIXTURE-u2");
    f.user("FIXTURE-u2", Some("FIXTURE-a1"), "FIXTURE second")
        .assistant("FIXTURE-a2", "FIXTURE-u2", "FIXTURE reply two", &[])
        .snapshot("FIXTURE-u3");
    f.user("FIXTURE-u3", Some("FIXTURE-a2"), "FIXTURE third")
        .assistant("FIXTURE-a3", "FIXTURE-u3", "FIXTURE reply three", &[]);
    f
}
