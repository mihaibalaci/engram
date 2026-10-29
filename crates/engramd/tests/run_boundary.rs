//! Source tripwires for `engram run`: what the new code may and may not be reachable from.
//!
//! Same method as `sync_boundary.rs`: read the source, strip comments, match by hand, and run
//! every matcher over a fixture of banned and allowed forms first, so a matcher that stops
//! matching is itself caught.
//!
//! What is pinned:
//! - the burst-settling thread (`repo.rs`, the adapters, `capture`, `record_burst`,
//!   `record_snapshot`, `adapter_sync`) never names the run code (design C-2);
//! - nothing under `sync/` and no sync row reader reads the `run` table, so argv-derived data
//!   cannot reach a sync payload by a query (design 3.4, layer 2);
//! - the web UI server and the MCP backend name no run or session call, so neither can reach one;
//! - the run code never touches the incremental capture chain;
//! - the restore dialog renders `contested` and `notes` with `el(` and text nodes only;
//! - the conversation fork, when it exists, never starts a process.
use std::path::{Path, PathBuf};

fn src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// Production code only: everything from the first `#[cfg(test)]` test module on is dropped, and
/// `//` comments are stripped from each line. A `#[cfg(test)]` on a single item inside
/// production code does not cut the file.
fn code(text: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let end = (0..lines.len())
        .find(|&i| {
            lines[i].trim() == "#[cfg(test)]"
                && lines[i + 1..]
                    .iter()
                    .map(|l| l.trim())
                    .find(|l| !l.is_empty() && !l.starts_with("#["))
                    .is_some_and(|l| {
                        l.starts_with("mod ") || l.starts_with("pub(in crate::engine) mod ")
                    })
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

/// Whether `needle` occurs in `line` with no identifier character just before it.
fn has_word_start(line: &str, needle: &str) -> bool {
    line.match_indices(needle)
        .any(|(i, _)| !word_char(line[..i].chars().next_back()))
}

/// Whether `needle` occurs as a whole identifier or path segment.
fn has_word(line: &str, needle: &str) -> bool {
    line.match_indices(needle).any(|(i, _)| {
        !word_char(line[..i].chars().next_back())
            && !word_char(line[i + needle.len()..].chars().next())
    })
}

/// The run code, as the burst path would have to name it to reach it.
fn names_run_code(line: &str) -> Option<&'static str> {
    for (needle, what) in [
        ("capture_boundary", "capture_boundary"),
        ("RunScope", "RunScope"),
        ("run_scope", "run_scope"),
        ("run_begin", "run_begin"),
        ("run_end", "run_end"),
        ("reconcile_stale_runs", "reconcile_stale_runs"),
        ("reconcile_quietly", "reconcile_quietly"),
        ("enrich_intents", "enrich_intents"),
    ] {
        if has_word(line, needle) {
            return Some(what);
        }
    }
    if has_word_start(line, "runs::")
        || line.contains("engine::runs")
        || line.contains("engram_store::runs")
    {
        return Some("the runs module");
    }
    // The run table by SQL.
    if reads_run_table(line).is_some() {
        return Some("the run table");
    }
    None
}

/// A SQL reference to the `run` table: `FROM run`, `JOIN run`, `INTO run`, `UPDATE run`, or an
/// alias-free `run.<column>` inside a string.
fn reads_run_table(line: &str) -> Option<&'static str> {
    let lower = line.to_ascii_lowercase();
    for kw in ["from", "join", "into", "update"] {
        let pat = format!("{kw} run");
        for (i, _) in lower.match_indices(&pat) {
            let before = lower[..i].chars().next_back();
            let after = lower[i + pat.len()..].chars().next();
            if !word_char(before) && !word_char(after) {
                return Some("a SQL reference to the run table");
            }
        }
    }
    if line.contains('"') {
        for (i, _) in lower.match_indices("run.") {
            let before = lower[..i].chars().next_back();
            let after = lower[i + 4..].chars().next();
            if !word_char(before) && after.is_some_and(|c| c.is_ascii_lowercase()) {
                return Some("a run.<column> reference");
            }
        }
    }
    None
}

/// A call or type of the run and session RPC surface.
fn names_run_call(line: &str) -> Option<&'static str> {
    for needle in [
        "Call::Run",
        "Call::Session",
        "Response::Run",
        "Response::Session",
        "RunBegin",
        "RunHeartbeat",
        "RunEnd",
        "RunArgs",
        "RunInfo",
        "RunStarted",
        "RunEnded",
        "RunExit",
        "SessionList",
        "SessionPrompts",
        "SessionView",
        "SessionSummary",
        "RedactedArgs",
    ] {
        if has_word_start(line, needle) {
            return Some("a run or session call");
        }
    }
    None
}

/// The chain state the burst path owns. The run code must not touch any of it.
fn touches_the_chain(line: &str) -> Option<&'static str> {
    for needle in [
        "take_dirty",
        "restore_dirty",
        "set_last_tree",
        "clear_needs_rescan",
        "mark_needs_rescan",
        "reset_scan_memory",
        "mark_dirty",
    ] {
        if has_word(line, needle) {
            return Some("the incremental chain");
        }
    }
    if line.contains(".capture(") || line.contains("Engine::capture(") {
        return Some("Engine::capture");
    }
    None
}

#[test]
fn the_matchers_catch_the_banned_forms_and_pass_the_allowed_ones() {
    for allowed in [
        "let decision = self.sync_gate.decide(w);",
        "fn capture(&self, w: &Arc<Watched>) -> RpcResult<Snapshot> {",
        "let runs = vec![];",
        "// run_scope is not called here",
        "let rerun = 1;",
        "engram_store::outbox::enqueue(conn, &e)",
        "\"SELECT * FROM runner\"",
        "let r = tracing::info!(\"a run of tests\");",
        "match call { Call::DoctorRun { .. } => {} Call::GcRun { .. } => {} }",
        "Call::IntentBegin { path, title, body, agent, source }",
    ] {
        let line = strip_comment(allowed);
        assert_eq!(names_run_code(line), None, "{allowed}");
        assert_eq!(names_run_call(line), None, "{allowed}");
        assert_eq!(touches_the_chain(line), None, "{allowed}");
    }
    for bad in [
        "self.capture_boundary(w, kind, id, note)",
        "let s = engine.run_scope(&w, id)?;",
        "use crate::engine::runs::RunBeginArgs;",
        "engram_store::runs::overlapping(conn, repo, a, b, None, now, stale)",
        "\"SELECT intent_id FROM run WHERE repo_id = ?1\"",
        "\"SELECT a FROM x JOIN run ON run.intent_id = x.id\"",
        "\"INSERT INTO run(intent_id) VALUES (?1)\"",
        "\"UPDATE run SET state = 'x'\"",
        "\"SELECT run.state FROM t\"",
        "self.reconcile_quietly(None);",
        "engine.reconcile_stale_runs(None)",
    ] {
        assert!(names_run_code(bad).is_some(), "{bad} was not caught");
    }
    for bad in [
        "Call::RunBegin { .. } => run_begin(),",
        "Call::SessionList { path, limit } => x,",
        "Response::RunEnded(r) => r,",
        "let a = RedactedArgs::new(v);",
        "use engram_rpc::{RunInfo, RunStarted};",
    ] {
        assert!(names_run_call(bad).is_some(), "{bad} was not caught");
    }
    for bad in [
        "let p = w.take_dirty();",
        "w.set_last_tree(snapshot.tree);",
        "w.clear_needs_rescan();",
        "w.policy().reset_scan_memory();",
        "let s = self.capture(&w, kind, None, None, None)?;",
        "Engine::capture(&engine, &w)",
    ] {
        assert!(touches_the_chain(bad).is_some(), "{bad} was not caught");
    }
}

/// The body of `fn <name>` in `text`, from its opening brace to the matching close.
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

/// Every `.rs` file under `dir`, recursively.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in
            std::fs::read_dir(&d).unwrap_or_else(|e| panic!("read_dir {}: {e}", d.display()))
        {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn assert_none(
    name: &str,
    lines: &[(usize, String)],
    matcher: fn(&str) -> Option<&'static str>,
    why: &str,
) {
    for (n, line) in lines {
        if let Some(what) = matcher(line) {
            panic!("{name}:{n} names {what} {why}: {}", line.trim());
        }
    }
}

#[test]
fn the_burst_path_never_names_the_run_code() {
    let root = src();
    let mut adapter_files = 0;
    for path in rust_files(&root.join("adapters")) {
        assert_none(
            &path.display().to_string(),
            &code(&read(&path)),
            names_run_code,
            "on the burst-settling thread",
        );
        adapter_files += 1;
    }
    assert!(
        adapter_files >= 3,
        "adapters/ should hold mod.rs and the adapters"
    );
    assert_none(
        "repo.rs",
        &code(&read(&root.join("repo.rs"))),
        names_run_code,
        "on the burst-settling thread",
    );
    let engine = read(&root.join("engine.rs"));
    for f in ["capture", "record_burst", "record_snapshot", "adapter_sync"] {
        let body = body_of(&engine, f);
        assert!(body.len() > 3, "fn {f} body not found");
        assert_none(
            &format!("engine.rs fn {f}"),
            &body,
            names_run_code,
            "in a function the watch thread runs",
        );
    }
}

#[test]
fn engine_declares_the_runs_module_in_one_line() {
    let engine = read(&src().join("engine.rs"));
    assert_eq!(
        engine.lines().filter(|l| l.trim() == "mod runs;").count(),
        1,
        "engine.rs declares `mod runs;` exactly once"
    );
}

#[test]
fn sync_code_and_the_sync_row_readers_never_read_the_run_table() {
    let mut checked = 0;
    for path in rust_files(&src().join("sync")) {
        let name = path.display().to_string();
        assert_none(
            &name,
            &code(&read(&path)),
            reads_run_table,
            "(argv-derived data must not reach a sync payload)",
        );
        checked += 1;
    }
    assert!(
        checked >= 5,
        "expected the sync tree, found {checked} files"
    );
    let rows = src()
        .join("../../engram-store/src/sync_rows.rs")
        .canonicalize()
        .expect("sync_rows.rs");
    assert_none(
        "sync_rows.rs",
        &code(&read(&rows)),
        reads_run_table,
        "(the intent reader selects 15 columns of `intent` and nothing else)",
    );
    let outbox = rows.with_file_name("outbox.rs");
    assert_none("outbox.rs", &code(&read(&outbox)), reads_run_table, "");
}

#[test]
fn the_web_server_and_the_mcp_backend_name_no_run_or_session_call() {
    let http = src().join("http.rs");
    assert_none(
        "http.rs",
        &code(&read(&http)),
        names_run_call,
        "(no route may reach it)",
    );
    let mcp = src().join("../../engram-cli/src/mcp_backend.rs");
    assert_none(
        "mcp_backend.rs",
        &code(&read(&mcp)),
        names_run_call,
        "(no MCP tool may reach it)",
    );
}

#[test]
fn the_run_code_never_touches_the_incremental_chain() {
    let dir = src().join("engine").join("runs");
    let files = rust_files(&dir);
    assert!(
        files.iter().any(|f| f.ends_with("lifecycle.rs"))
            && files.iter().any(|f| f.ends_with("scope.rs")),
        "the run code moved; update this test: {files:?}"
    );
    for path in files {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        // Tests build their own engines and may call anything.
        if name.ends_with("_tests.rs") {
            continue;
        }
        assert_none(
            &path.display().to_string(),
            &code(&read(&path)),
            touches_the_chain,
            "(a boundary scan is a side snapshot)",
        );
    }
}

#[test]
fn the_restore_dialog_shows_contested_paths_and_notes_without_parsing_html() {
    let html = read(&src().join("../ui/index.html"));
    assert!(
        html.contains("plan.contested"),
        "the dialog must show contested paths"
    );
    assert!(
        html.contains("plan.notes"),
        "the dialog must show the plan's notes"
    );
    for banned in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
    ] {
        assert!(!html.contains(banned), "index.html uses {banned}");
    }
    // Every line that reads the new fields builds its output with el( or banner( (which is el).
    for (n, line) in html.lines().enumerate() {
        if line.contains("plan.contested") || line.contains("plan.notes") {
            let context = html
                .lines()
                .skip(n.saturating_sub(1))
                .take(4)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                context.contains("el(")
                    || context.contains("banner(")
                    || line.contains("for (const"),
                "line {} reads the new fields without el(: {line}",
                n + 1
            );
        }
    }
    // The matchers must be able to fail: this is what a regression would look like.
    assert!("div.innerHTML = plan.notes;".contains("innerHTML"));
}

/// A process start: the conversation fork must have none (design 8.1; Engram never runs `claude`).
fn starts_a_process(line: &str) -> Option<&'static str> {
    if has_word(line, "Command") {
        return Some("std::process::Command");
    }
    if line.contains(".spawn(") || line.contains(".output(") || line.contains(".status(") {
        return Some("a process spawn");
    }
    if line.contains("std::process::") || line.contains("process::Command") {
        return Some("std::process");
    }
    None
}

#[test]
fn the_conversation_fork_never_starts_a_process() {
    for allowed in [
        "println!(\"claude --resume {id}\");",
        "let a = \"claude\";",
        "let status = Status::Ok;",
    ] {
        assert_eq!(starts_a_process(strip_comment(allowed)), None, "{allowed}");
    }
    for bad in [
        "std::process::Command::new(\"claude\")",
        "use std::process::Command;",
        "cmd.spawn()?;",
        "let out = cmd.output()?;",
    ] {
        assert!(starts_a_process(bad).is_some(), "{bad} was not caught");
    }
    // Vacuous until the fork exists (a later round adds it); then it is the proof that Engram
    // never runs `claude`.
    let dir = src().join("../../engram-cli/src/fork");
    if !dir.exists() {
        return;
    }
    for path in rust_files(&dir) {
        assert_none(
            &path.display().to_string(),
            &code(&read(&path)),
            starts_a_process,
            "",
        );
    }
}
