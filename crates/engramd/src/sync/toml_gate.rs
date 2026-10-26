//! The committed `engram.toml` `[sync]` table: a deliberately tiny, fail-closed reader
//! (design §5.4, R-SYNC-4.3). There is no TOML crate on the laptop.
//!
//! A repository's committed config can only **restrict** sync. Recognised inside `[sync]`:
//! `allow = false`, `allow = true`, `prompts = "exclude"`, `prompts = "include"`, blank lines
//! and `#` comments. `allow = false` forbids sync; `prompts = "exclude"` forces prompts out;
//! the two widening forms are accepted and ignored. Any other line inside `[sync]` is treated
//! as `allow = false` with a warning naming the line: when the file cannot be understood, the
//! most restrictive reading wins. Nothing here can turn sync on.
//!
//! The table can be spelled several ways in TOML, and every spelling must reach the same
//! reading. A header is reduced to its key path with comments, whitespace and quotes removed,
//! so `[sync]`, `[ sync ] # policy`, `["sync"]`, `['sync']` and `[[sync]]` all open the table.
//! A header that names a sub-table (`[sync.x]`), a header that cannot be reduced to a key
//! path, and any key at the top level whose first part is `sync` (`sync.allow = …`, an inline
//! table `sync = { … }`, `"sync".prompts = …`) are not understood, so they close sync. A
//! leading byte-order mark is ignored. In another table, a dotted `sync.` key is closed too,
//! although TOML reads it as that table's own key: the reading only ever errs towards closed.
//!
//! The file is repository content, so it is read only when it is a regular file (never
//! through a symlink) of at most [`MAX_BYTES`]; anything else closes sync.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Longest `engram.toml` read. A longer file is not understood, so sync is not allowed.
pub const MAX_BYTES: u64 = 64 * 1024;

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

/// One part of a TOML key: its text, or `None` when it is a quoted string with an escape,
/// which could spell `sync` any number of ways and so might be it.
type KeyPart = Option<String>;

/// Read a dotted TOML key (`a`, `"a".b`, `'a' . "b"`) from the start of `s`. Returns its parts
/// and the rest of `s` after it, or `None` when `s` does not start with a key.
fn key_path(s: &str) -> Option<(Vec<KeyPart>, &str)> {
    let mut parts = Vec::new();
    let mut rest = s.trim_start();
    loop {
        let (part, after) = if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"')?;
            let inner = &r[..end];
            ((!inner.contains('\\')).then(|| inner.to_owned()), &r[end + 1..])
        } else if let Some(r) = rest.strip_prefix('\'') {
            let end = r.find('\'')?;
            (Some(r[..end].to_owned()), &r[end + 1..])
        } else {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                .unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            (Some(rest[..end].to_owned()), &rest[end..])
        };
        parts.push(part);
        let after = after.trim_start();
        match after.strip_prefix('.') {
            Some(r) => rest = r.trim_start(),
            None => return Some((parts, after)),
        }
    }
}

/// Whether a key part is, or might be, `sync`.
fn may_be_sync(part: &KeyPart) -> bool {
    part.as_deref().is_none_or(|p| p == "sync")
}

/// What a `[…]` or `[[…]]` line opens.
#[derive(Debug, PartialEq, Eq)]
enum Header {
    Sync,
    Other,
    NotUnderstood,
}

fn header(line: &str) -> Header {
    let (inner, close) = match line.strip_prefix("[[") {
        Some(r) => (r, "]]"),
        None => (&line[1..], "]"),
    };
    let Some((path, rest)) = key_path(inner) else {
        return Header::NotUnderstood;
    };
    let Some(rest) = rest.strip_prefix(close) else {
        return Header::NotUnderstood;
    };
    let rest = rest.trim_start();
    if !(rest.is_empty() || rest.starts_with('#')) {
        return Header::NotUnderstood;
    }
    match path.as_slice() {
        [first] if first.as_deref() == Some("sync") => Header::Sync,
        [first, ..] if may_be_sync(first) => Header::NotUnderstood,
        _ => Header::Other,
    }
}

/// Parse the file's text. Returns the reading and a warning per line that forced it closed.
#[must_use]
pub fn parse(text: &str) -> (SyncToml, Vec<String>) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = SyncToml::OPEN;
    let mut warnings = Vec::new();
    let mut in_sync = false;
    // Before the first header, keys belong to the top-level table, where `sync.x = …` and
    // `sync = { … }` are the `[sync]` table to a TOML reader.
    let mut at_root = true;
    let mut not_understood = |n: usize, line: &str, what: &str| {
        warnings.push(format!(
            "engram.toml line {}: `{}` is not understood{what}; sync treated as not allowed",
            n + 1,
            line
        ));
    };
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            at_root = false;
            in_sync = false;
            match header(line) {
                Header::Sync => in_sync = true,
                Header::Other => {}
                Header::NotUnderstood => not_understood(n, line, ""),
            }
            continue;
        }
        if !in_sync {
            if let Some((path, rest)) = key_path(line)
                && rest.starts_with('=')
                && path.first().is_some_and(may_be_sync)
                && (at_root || path.len() > 1)
            {
                not_understood(n, line, "");
            }
            continue;
        }
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        match compact.as_str() {
            "allow=false" => out.allow = false,
            "prompts=\"exclude\"" => out.force_exclude = true,
            // Widening forms: accepted, and change nothing.
            "allow=true" | "prompts=\"include\"" => {}
            _ => not_understood(n, line, " in [sync]"),
        }
    }
    // Once forbidden by an unknown line, a later `allow = true` cannot reopen it.
    if !warnings.is_empty() {
        out = SyncToml::FORBIDDEN;
    }
    (out, warnings)
}

/// The file's text: `Ok(None)` when absent, `Err` (with the reason) when it is not a regular
/// file, is longer than [`MAX_BYTES`], is not UTF-8 or cannot be read.
///
/// `symlink_metadata` refuses a committed symlink (to `/dev/zero`, or to a file outside the
/// worktree) without following it, and the open handle is checked again, so a file swapped
/// in between the two is still read only if it is a regular file, and never past the bound.
fn read_text(path: &Path) -> Result<Option<String>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => {}
        Ok(_) => return Err("it is not a regular file".to_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("it is not a regular file".to_owned());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(format!("it is longer than {} KiB", MAX_BYTES / 1024));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| "it is not UTF-8 text".to_owned())
}

/// Read `<root>/engram.toml`. Absent means open; unreadable means forbidden.
#[must_use]
pub fn read(root: &Path) -> SyncToml {
    let path = root.join("engram.toml");
    match read_text(&path) {
        Ok(Some(text)) => {
            let (reading, warnings) = parse(&text);
            for w in warnings {
                tracing::warn!(root = %root.display(), "{w}");
            }
            reading
        }
        Ok(None) => SyncToml::OPEN,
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
        let mtime = std::fs::symlink_metadata(root.join("engram.toml"))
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
            // Top-level forms of the same table (review SYNC-1).
            "sync = { allow = false }\n",
            "'sync' . allow = true\n",
            "\"s\\u0079nc\" = { prompts = \"exclude\" }\n",
            // Headers that name a sub-table, or cannot be reduced to a key.
            "[sync.extra]\nx = 1\n",
            "[\"s\\u0079nc\"]\nallow = false\n",
            "[sync] trailing\nallow = true\n",
            "[sync\n",
            "[build]\nsync.allow = true\n",
        ] {
            let (r, w) = parse(text);
            assert_eq!(r, SyncToml::FORBIDDEN, "{text:?}");
            assert_eq!(w.len(), 1, "{text:?}: {w:?}");
            assert!(w[0].contains("line"), "{w:?}");
        }
        // Lines after the table are outside it again, and another table's own `sync` key is
        // that table's.
        assert_eq!(
            parse("[sync]\nallow = true\n[build]\nflags = 3\nsync = true\n").0,
            SyncToml::OPEN
        );
        assert_eq!(
            parse("[tool.\"x\"]\nmembers = [\n  \"sync\",\n]\n").0,
            SyncToml::OPEN
        );
    }

    #[test]
    fn every_spelling_of_the_sync_header_opens_the_table() {
        // Review SYNC-1: each of these is the `[sync]` table to a TOML reader, so the
        // restriction under it must hold.
        for text in [
            "[sync] # team policy\nallow = false\n",
            "[ sync ]\nallow = false\n",
            "[\"sync\"]\nallow = false\n",
            "['sync']#c\nallow = false\n",
            "[[sync]]\nallow = false\n",
            "\u{feff}[sync]\nallow = false\n",
            "\u{feff}sync.allow = false\n",
        ] {
            let (r, _) = parse(text);
            assert!(!r.allow, "{text:?}");
        }
        let (r, w) = parse("[\"sync\"]\nprompts = \"exclude\"\n");
        assert!(r.allow && r.force_exclude && w.is_empty(), "{r:?} {w:?}");
        let (r, w) = parse("\u{feff}[sync] # c\nprompts = \"exclude\"\n");
        assert!(r.allow && r.force_exclude && w.is_empty(), "{r:?} {w:?}");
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
    fn a_symlink_a_device_or_an_oversized_file_is_forbidden_without_reading_it_all() {
        // Review SYNC-2: `engram.toml -> /dev/zero` must not be read forever.
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("engram.toml");
        std::os::unix::fs::symlink("/dev/zero", &link).unwrap();
        let t = std::time::Instant::now();
        assert_eq!(read(dir.path()), SyncToml::FORBIDDEN);
        assert_eq!(Cache::default().get(dir.path()), SyncToml::FORBIDDEN);
        assert!(t.elapsed() < std::time::Duration::from_secs(2));

        // A symlink to a harmless, open file is refused too: it is not the committed text.
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("t.toml"), "").unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(other.path().join("t.toml"), &link).unwrap();
        assert_eq!(read(dir.path()), SyncToml::FORBIDDEN);

        // At the bound it is read; one byte over, it is not understood.
        std::fs::remove_file(&link).unwrap();
        let mut text = "[sync]\nallow = true\n".to_owned();
        text.push_str(&"#".repeat(MAX_BYTES as usize - text.len()));
        std::fs::write(&link, &text).unwrap();
        assert_eq!(read(dir.path()), SyncToml::OPEN);
        text.push('#');
        std::fs::write(&link, &text).unwrap();
        assert_eq!(read(dir.path()), SyncToml::FORBIDDEN);
        std::fs::write(&link, [0xff, 0xfe, b'\n']).unwrap();
        assert_eq!(read(dir.path()), SyncToml::FORBIDDEN, "not UTF-8");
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
