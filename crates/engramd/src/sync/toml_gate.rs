//! The committed `engram.toml` `[sync]` table: a deliberately tiny, fail-closed reader
//! (design §5.4, R-SYNC-4.3). There is no TOML crate on the laptop.
//!
//! A repository's committed config can only **restrict** sync. Recognised inside `[sync]`:
//! `allow = false`, `allow = true`, `prompts = "exclude"`, `prompts = "include"`, blank lines
//! and `#` comments. `allow = false` forbids sync; `prompts = "exclude"` forces prompts out;
//! the two widening forms are accepted and ignored. Any other line inside `[sync]` (and any
//! top-level dotted `sync.` key, which TOML reads as the same table) is treated as
//! `allow = false` with a warning naming the line: when the file cannot be understood, the
//! most restrictive reading wins. Nothing here can turn sync on.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What the committed config allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncToml {
    pub allow: bool,
    pub force_exclude: bool,
}

impl SyncToml {
    pub const OPEN: Self = Self {
        allow: true,
        force_exclude: false,
    };
    pub const FORBIDDEN: Self = Self {
        allow: false,
        force_exclude: true,
    };
}

/// Parse the file's text. Returns the reading and a warning per line that forced it closed.
#[must_use]
pub fn parse(text: &str) -> (SyncToml, Vec<String>) {
    let mut out = SyncToml::OPEN;
    let mut warnings = Vec::new();
    let mut in_sync = false;
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let name = line
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .to_owned();
            in_sync = name == "sync";
            continue;
        }
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        if !in_sync {
            // `sync.allow = true` at the top level is the `[sync]` table to a TOML reader.
            if compact.starts_with("sync.") || compact.starts_with("\"sync\".") {
                out = SyncToml::FORBIDDEN;
                warnings.push(format!(
                    "engram.toml line {}: `{}` is not understood; sync treated as not allowed",
                    n + 1,
                    line
                ));
            }
            continue;
        }
        match compact.as_str() {
            "allow=false" => out.allow = false,
            "prompts=\"exclude\"" => out.force_exclude = true,
            // Widening forms: accepted, and change nothing.
            "allow=true" | "prompts=\"include\"" => {}
            _ => {
                out = SyncToml::FORBIDDEN;
                warnings.push(format!(
                    "engram.toml line {}: `{}` is not understood in [sync]; sync treated as not \
                     allowed",
                    n + 1,
                    line
                ));
            }
        }
    }
    // Once forbidden by an unknown line, a later `allow = true` cannot reopen it.
    if !warnings.is_empty() {
        out = SyncToml::FORBIDDEN;
    }
    (out, warnings)
}

/// Read `<root>/engram.toml`. Absent means open; unreadable means forbidden.
#[must_use]
pub fn read(root: &Path) -> SyncToml {
    let path = root.join("engram.toml");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let (reading, warnings) = parse(&text);
            for w in warnings {
                tracing::warn!(root = %root.display(), "{w}");
            }
            reading
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SyncToml::OPEN,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "engram.toml is unreadable; sync treated as not allowed"
            );
            SyncToml::FORBIDDEN
        }
    }
}

/// [`read`], cached by the file's modification time, so a cycle costs one `stat`.
#[derive(Debug, Default)]
pub struct Cache {
    entries: std::collections::HashMap<PathBuf, (Option<SystemTime>, SyncToml)>,
}

impl Cache {
    pub fn get(&mut self, root: &Path) -> SyncToml {
        let mtime = std::fs::metadata(root.join("engram.toml"))
            .and_then(|m| m.modified())
            .ok();
        if let Some((seen, reading)) = self.entries.get(root)
            && *seen == mtime
            && mtime.is_some()
        {
            return *reading;
        }
        let reading = read(root);
        self.entries.insert(root.to_path_buf(), (mtime, reading));
        reading
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_in_the_file_can_turn_sync_on_or_widen_prompts() {
        // AC-15: the widening forms are accepted and ignored.
        assert_eq!(
            parse("[sync]\nallow = true\nprompts = \"include\"\n").0,
            SyncToml::OPEN
        );
        assert_eq!(parse("").0, SyncToml::OPEN);
        assert_eq!(parse("[other]\nallow = false\n").0, SyncToml::OPEN);
    }

    #[test]
    fn restrictions_are_honoured() {
        let (r, w) = parse("# team policy\n[sync]\n  allow=false  \n");
        assert!(!r.allow && w.is_empty());
        let (r, _) = parse("[sync]\nprompts = \"exclude\"\n");
        assert!(r.allow && r.force_exclude);
        // A later widening line does not undo an earlier restriction.
        let (r, _) = parse("[sync]\nallow = false\nallow = true\n");
        assert!(!r.allow);
    }

    #[test]
    fn anything_not_understood_closes_it() {
        for text in [
            "[sync]\nallow = \"yes\"\n",
            "[sync]\nenabled = true\n",
            "[sync]\nallow = true # trailing comment\n",
            "[sync]\nprompts = 'include'\n",
            "sync.allow = true\n",
            "\"sync\".prompts = \"include\"\n",
        ] {
            let (r, w) = parse(text);
            assert_eq!(r, SyncToml::FORBIDDEN, "{text:?}");
            assert_eq!(w.len(), 1, "{text:?}: {w:?}");
            assert!(w[0].contains("line"), "{w:?}");
        }
        // Lines after the table are outside it again.
        assert_eq!(
            parse("[sync]\nallow = true\n[build]\nflags = 3\n").0,
            SyncToml::OPEN
        );
    }

    #[test]
    fn an_absent_file_is_open_and_an_unreadable_one_is_forbidden() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()), SyncToml::OPEN);
        // A directory where the file should be cannot be read as text.
        std::fs::create_dir(dir.path().join("engram.toml")).unwrap();
        assert_eq!(read(dir.path()), SyncToml::FORBIDDEN);
    }

    #[test]
    fn the_cache_rereads_after_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = Cache::default();
        std::fs::write(dir.path().join("engram.toml"), "[sync]\nallow = true\n").unwrap();
        assert!(cache.get(dir.path()).allow);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.path().join("engram.toml"), "[sync]\nallow = false\n").unwrap();
        let f = std::fs::File::options()
            .write(true)
            .open(dir.path().join("engram.toml"))
            .unwrap();
        f.set_modified(SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        assert!(!cache.get(dir.path()).allow);
    }
}
