//! AC-19, the source half (design §5.1 proof 2): nothing on the capture path names sync code.
//!
//! The burst-settling thread may run exactly one piece of sync-related code, `sync_gate`: two
//! atomic loads and a constant-size outbox upsert inside the event's own transaction. This test
//! reads the capture path's source and fails if it reaches anything else: a path into
//! `engramd::sync`, the `Engine.sync` field, the `engram_sync` or `engram_wire` crates,
//! serialization to JSON text, or redaction. It covers every file under `src/adapters/`, all
//! of `src/repo.rs`, and the bodies of the engine functions a watch thread runs (review LOW-3).
//!
//! It also checks that under `src/sync/` the writer lock (`with_store`) is taken only by the
//! functions allowed to take it (review LOW-1): `apply_acks`, `write_status`,
//! `insert_view_summary` and `opt_out`, and anything in `rpc.rs`, which runs on RPC threads.
//!
//! The patterns are matched by hand rather than with a regex crate, and run over a fixture of
//! allowed and banned forms first, so a matcher that stops matching is itself caught.

use std::path::{Path, PathBuf};

fn src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// Production code only: everything from the first `#[cfg(test)]` test module on is dropped
/// (the house convention puts test modules last), and `//` comments are stripped from each
/// line. A `#[cfg(test)]` on a single item inside production code does not cut the file.
fn code(text: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let end = (0..lines.len())
        .find(|&i| {
            lines[i].trim() == "#[cfg(test)]"
                && lines[i + 1..]
                    .iter()
                    .map(|l| l.trim())
                    .find(|l| !l.is_empty() && !l.starts_with("#["))
                    .is_some_and(|l| l.starts_with("mod "))
        })
        .unwrap_or(lines.len());
    lines[..end]
        .iter()
        .enumerate()
        .map(|(i, l)| (i + 1, strip_comment(l).to_owned()))
        .collect()
}

/// The line up to a `//` that is not inside a string literal.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_str => i += 1,
            b'"' => in_str = !in_str,
            b'/' if !in_str && bytes.get(i + 1) == Some(&b'/') => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn word_char(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// Every index where `needle` occurs with no identifier character just before it.
fn starts_of(line: &str, needle: &str) -> Vec<usize> {
    line.match_indices(needle)
        .map(|(i, _)| i)
        .filter(|&i| !word_char(line[..i].chars().next_back()))
        .collect()
}

/// The banned patterns. Each returns the name of what it caught.
fn banned(line: &str) -> Option<&'static str> {
    // \b(crate|super|engramd)::sync::
    for root in ["crate", "super", "engramd"] {
        if !starts_of(line, &format!("{root}::sync::")).is_empty() {
            return Some("a path into engramd::sync");
        }
    }
    // \.sync\.
    if line.contains(".sync.") {
        return Some("the Engine.sync field");
    }
    // \bengram_sync::  and  \bengram_wire::
    if !starts_of(line, "engram_sync::").is_empty() {
        return Some("the engram_sync crate");
    }
    if !starts_of(line, "engram_wire::").is_empty() {
        return Some("the engram_wire crate");
    }
    // serde_json::to_
    if line.contains("serde_json::to_") {
        return Some("serialization to JSON text");
    }
    // \bredact\b
    if line.match_indices("redact").any(|(i, _)| {
        !word_char(line[..i].chars().next_back()) && !word_char(line[i + 6..].chars().next())
    }) {
        return Some("redaction");
    }
    None
}

#[test]
fn the_matchers_catch_the_banned_forms_and_pass_the_allowed_ones() {
    for allowed in [
        "use std::sync::Arc;",
        "use std::sync::{Arc, Mutex};",
        "use std::sync::atomic::{AtomicBool, Ordering};",
        "let decision = self.sync_gate.decide(w);",
        "crate::sync_gate::write(&tx, decision, repo, kind, &id, now)",
        "use crate::sync_gate::{self, Decision};",
        "engram_store::outbox::enqueue(conn, &e)",
        "engram_store::outbox::record_gap(conn, repo, now)",
        "crate::adapters::sync(s.conn(), w.repo_id, &w.root, decision)",
        "serde_json::json!({ \"files\": 1 }).to_string()",
        "let redacted_count = 0; // redact() is not called here",
        "let unredacted = x;",
    ] {
        assert_eq!(banned(strip_comment(allowed)), None, "{allowed}");
    }
    for bad in [
        "crate::sync::start(&engine)",
        "super::sync::thread_guard()",
        "engramd::sync::rpc::status(e)",
        "self.sync.wake(false)",
        "engine.sync.is_running()",
        "engram_sync::push::push(c, t, b)",
        "let b: engram_wire::Batch = todo!();",
        "serde_json::to_vec(&event)",
        "serde_json::to_string(&x)",
        "let t = redact(text);",
        "engram_core::secrets::redact(s)",
    ] {
        assert!(banned(bad).is_some(), "{bad} was not caught");
    }
}

fn assert_clean(name: &str, lines: &[(usize, String)]) {
    for (n, line) in lines {
        if let Some(what) = banned(line) {
            panic!(
                "{name}:{n} reaches {what} on the capture path: {}",
                line.trim()
            );
        }
    }
}

/// The body of `fn <name>` in `text`, from its opening brace to the matching close, as
/// production lines. Braces inside string literals are skipped.
fn body_of(text: &str, name: &str) -> Vec<(usize, String)> {
    let lines = code(text);
    let decl = format!("fn {name}(");
    let start = lines
        .iter()
        .position(|(_, l)| l.contains(&decl))
        .unwrap_or_else(|| panic!("no `fn {name}` in engine.rs; update this test"));
    let mut depth = 0i32;
    let mut opened = false;
    let mut out = Vec::new();
    for (n, line) in &lines[start..] {
        out.push((*n, line.clone()));
        let mut in_str = false;
        let mut prev = '\0';
        for c in line.chars() {
            match c {
                '"' if prev != '\\' => in_str = !in_str,
                '{' if !in_str => {
                    depth += 1;
                    opened = true;
                }
                '}' if !in_str => depth -= 1,
                _ => {}
            }
            prev = c;
        }
        if opened && depth <= 0 {
            return out;
        }
    }
    panic!("unbalanced braces in fn {name}");
}

#[test]
fn the_capture_path_never_names_sync_code() {
    let root = src();
    // Every adapter file: ingestion runs on the watch thread's housekeeping tick.
    let mut adapter_files = 0;
    for entry in std::fs::read_dir(root.join("adapters")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            assert_clean(&path.display().to_string(), &code(&read(&path)));
            adapter_files += 1;
        }
    }
    assert!(
        adapter_files >= 3,
        "adapters/ should hold mod.rs and the adapters"
    );
    assert_clean("repo.rs", &code(&read(&root.join("repo.rs"))));

    let engine = read(&root.join("engine.rs"));
    for f in [
        "record_burst",
        "record_snapshot",
        "intent_begin",
        "intent_end",
        "capture",
        "adapter_sync",
        "journal",
    ] {
        let body = body_of(&engine, f);
        assert!(body.len() > 3, "fn {f} body not found");
        assert_clean(&format!("engine.rs fn {f}"), &body);
    }
    // And the gate itself, which those call.
    assert_clean("sync_gate.rs", &code(&read(&root.join("sync_gate.rs"))));
}

#[test]
fn the_sync_module_takes_the_writer_lock_only_where_allowed() {
    let allowed = [
        "apply_acks",
        "write_status",
        "insert_view_summary",
        "opt_out",
    ];
    let dir = src().join("sync");
    let mut checked = 0;
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            // RPC handlers run on connection threads; tests are tests.
            if name == "rpc.rs" || name == "tests.rs" || !name.ends_with(".rs") {
                continue;
            }
            let mut current_fn = String::new();
            for (n, line) in code(&read(&path)) {
                if let Some(i) = line.find("fn ") {
                    let rest = &line[i + 3..];
                    if let Some(end) = rest.find(['(', '<']) {
                        current_fn = rest[..end].trim().to_owned();
                    }
                }
                if line.contains("with_store") {
                    assert!(
                        allowed.contains(&current_fn.as_str()),
                        "{}:{n}: `with_store` in fn {current_fn}; the sync thread may take the \
                         writer lock only in {allowed:?}",
                        path.display()
                    );
                    checked += 1;
                }
            }
        }
    }
    assert!(
        checked >= 4,
        "expected the allowed functions to use with_store"
    );
}
