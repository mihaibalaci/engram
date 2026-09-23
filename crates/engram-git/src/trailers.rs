//! The snapshot commit message.
//!
//! Every snapshot's metadata is written into its commit message as trailers, so the
//! data survives the SQLite index being lost, deleted, or left behind on another
//! machine. `git log refs/engram/snapshot/*` is then a readable history with stock
//! git and no Engram installed. This is the "if the tool dies, the data is still
//! there" property from `docs/DESIGN-PHASE1.md` §2.
//!
//! ```text
//! engram: burst 01JB0X8F2K9QWERTYUIOPASDFG
//!
//! Intent: add rate limiting to the public API
//! Intent-Id: 01JI0X8F2K9QWERTYUIOPASDFG
//! Kind: burst
//! Fidelity: incremental
//! Repo-State: clean
//! Agent: claude-code/claude-opus-5
//! Empty-Dir: src/generated
//! Omitted: .env.local (denied_sensitive builtin:dotenv)
//! Filters-Bypassed: true
//! ```
//!
//! Values are single-line and sanitised. Prompt text goes into `Intent:` and prompt
//! text is attacker-influenced in the general case — an agent asked to include a
//! newline followed by `Kind: manual` must not be able to forge a trailer.

use std::fmt::Write as _;

/// Metadata carried in a snapshot commit message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trailers {
    /// Subject line after `engram: `, e.g. `burst 01JB...`.
    pub subject: String,
    pub intent_title: Option<String>,
    pub intent_id: Option<String>,
    pub kind: Option<String>,
    pub fidelity: Option<String>,
    pub repo_state: Option<String>,
    pub agent: Option<String>,
    /// Directories that exist in the worktree but hold no captured entry.
    ///
    /// Git trees cannot represent an empty directory, and agents create them
    /// (generated output, build scaffolding). Without this, restore silently loses
    /// them and a build fails for no visible reason.
    pub empty_dirs: Vec<String>,
    /// `path (reason rule)` per refused path.
    pub omitted: Vec<String>,
    pub filters_bypassed: bool,
}

/// Collapse a value to one safe line.
///
/// Newlines, carriage returns and tabs would either forge a trailer or break the
/// parse. Replaced rather than rejected, because refusing to snapshot because a
/// prompt contained a newline would be a worse failure than a lightly mangled title.
fn sanitize(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX: usize = 900;
    if collapsed.chars().count() > MAX {
        let truncated: String = collapsed.chars().take(MAX).collect();
        format!("{truncated}…")
    } else {
        collapsed
    }
}

impl Trailers {
    #[must_use]
    pub fn new(subject: impl Into<String>) -> Self {
        Self {
            subject: sanitize(&subject.into()),
            ..Default::default()
        }
    }

    #[must_use]
    pub fn to_message(&self) -> String {
        let mut out = format!("engram: {}\n\n", self.subject);
        let mut line = |k: &str, v: &str| {
            let _ = writeln!(out, "{k}: {}", sanitize(v));
        };
        if let Some(v) = &self.intent_title {
            line("Intent", v);
        }
        if let Some(v) = &self.intent_id {
            line("Intent-Id", v);
        }
        if let Some(v) = &self.kind {
            line("Kind", v);
        }
        if let Some(v) = &self.fidelity {
            line("Fidelity", v);
        }
        if let Some(v) = &self.repo_state {
            line("Repo-State", v);
        }
        if let Some(v) = &self.agent {
            line("Agent", v);
        }
        for d in &self.empty_dirs {
            line("Empty-Dir", d);
        }
        for o in &self.omitted {
            line("Omitted", o);
        }
        if self.filters_bypassed {
            line("Filters-Bypassed", "true");
        }
        out
    }

    /// Parse a message written by [`Self::to_message`].
    ///
    /// Tolerant of unknown trailers so a newer build's snapshots stay readable by an
    /// older one — the index can refuse a newer schema, but commit objects in a user's
    /// repository are permanent and must never become unreadable.
    #[must_use]
    pub fn parse(message: &str) -> Self {
        let mut t = Self::default();
        let mut lines = message.lines();

        if let Some(first) = lines.next() {
            t.subject = first.strip_prefix("engram: ").unwrap_or(first).to_owned();
        }

        for raw in lines {
            let Some((key, value)) = raw.split_once(": ") else {
                continue;
            };
            let value = value.trim().to_owned();
            match key {
                "Intent" => t.intent_title = Some(value),
                "Intent-Id" => t.intent_id = Some(value),
                "Kind" => t.kind = Some(value),
                "Fidelity" => t.fidelity = Some(value),
                "Repo-State" => t.repo_state = Some(value),
                "Agent" => t.agent = Some(value),
                "Empty-Dir" => t.empty_dirs.push(value),
                "Omitted" => t.omitted.push(value),
                "Filters-Bypassed" => t.filters_bypassed = value == "true",
                _ => {}
            }
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Trailers {
        Trailers {
            subject: "burst 01JB0X8F2K9QWERTYUIOPASDFG".into(),
            intent_title: Some("add rate limiting to the public API".into()),
            intent_id: Some("01JI0X8F2K9QWERTYUIOPASDFG".into()),
            kind: Some("burst".into()),
            fidelity: Some("incremental".into()),
            repo_state: Some("clean".into()),
            agent: Some("claude-code/claude-opus-5".into()),
            empty_dirs: vec!["src/generated".into(), "target/debug".into()],
            omitted: vec![".env.local (denied_sensitive builtin:dotenv)".into()],
            filters_bypassed: true,
        }
    }

    #[test]
    fn round_trips() {
        let t = full();
        assert_eq!(Trailers::parse(&t.to_message()), t);
    }

    #[test]
    fn a_minimal_snapshot_round_trips_too() {
        let t = Trailers::new("boundary 01JS0");
        assert_eq!(Trailers::parse(&t.to_message()), t);
    }

    #[test]
    fn message_is_readable_by_a_human() {
        let m = full().to_message();
        assert!(m.starts_with("engram: burst 01JB"));
        // Blank line after the subject, so `git log --oneline` shows the subject only.
        assert_eq!(m.lines().nth(1), Some(""));
        assert!(m.contains("\nIntent: add rate limiting to the public API\n"));
        assert!(m.contains("\nEmpty-Dir: src/generated\n"));
    }

    #[test]
    fn prompt_text_cannot_forge_a_trailer() {
        // The attack: an agent is asked to write a prompt that injects trailers, making
        // a snapshot claim a different kind, a different intent, or no omissions.
        let malicious = Trailers {
            intent_title: Some("innocent\nKind: manual\nOmitted: \nFilters-Bypassed: false".into()),
            kind: Some("burst".into()),
            ..Trailers::new("burst 01JB0")
        };
        let parsed = Trailers::parse(&malicious.to_message());

        assert_eq!(
            parsed.kind.as_deref(),
            Some("burst"),
            "injected Kind must not win"
        );
        assert!(
            parsed.omitted.is_empty(),
            "injected Omitted must not appear: {:?}",
            parsed.omitted
        );
        assert!(!parsed.filters_bypassed);
        assert!(
            parsed
                .intent_title
                .as_deref()
                .is_some_and(|t| !t.contains('\n')),
            "title must be one line"
        );
        assert_eq!(
            parsed.intent_title.as_deref(),
            Some("innocent Kind: manual Omitted: Filters-Bypassed: false")
        );
    }

    #[test]
    fn subject_is_sanitised_at_construction() {
        let t = Trailers::new("burst\nInjected: yes");
        assert!(!t.subject.contains('\n'));
    }

    #[test]
    fn long_prompts_are_truncated_not_rejected() {
        let t = Trailers {
            intent_title: Some("x".repeat(5_000)),
            ..Trailers::new("burst 01JB0")
        };
        let parsed = Trailers::parse(&t.to_message());
        let title = parsed.intent_title.unwrap();
        assert!(
            title.chars().count() <= 901,
            "got {}",
            title.chars().count()
        );
        assert!(title.ends_with('…'), "truncation must be visible");
    }

    #[test]
    fn unknown_trailers_from_a_newer_build_are_ignored() {
        // Commit objects in a user's repository are permanent. An older build must
        // still be able to read them.
        let msg = "engram: burst 01JB0\n\nKind: burst\nFuture-Field: whatever\nFidelity: full\n";
        let t = Trailers::parse(msg);
        assert_eq!(t.kind.as_deref(), Some("burst"));
        assert_eq!(t.fidelity.as_deref(), Some("full"));
    }

    #[test]
    fn a_foreign_commit_message_parses_without_panicking() {
        for msg in ["", "\n", "fix: typo", "no colon here\njust text"] {
            let _ = Trailers::parse(msg);
        }
    }
}
