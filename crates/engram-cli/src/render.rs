//! Terminal output.
//!
//! Phase 1 ships no UI, so this *is* the product and its output quality is a feature rather than
//! polish. Two principles:
//!
//! - **Lead with what the user came for.** `engram list` is scanned for a prompt, not read, so
//!   the title goes where the eye lands and ids are short enough to retype.
//! - **Never imply completeness that does not exist.** A snapshot with omissions, an intent with
//!   no restore point, a partial restore: each says so, because letting someone believe a
//!   restore was complete when it was not is the failure mode the design calls worse than
//!   refusing to capture in the first place.

use engram_rpc::{
    AdapterResult, ArchMapResult, BlastResult, Coupled, CouplingResult, DepsResult, Derivation,
    DiffResult, Dimensions, DoctorResult, GcResult, GraphResult, HealthResult, IntentDetail,
    IntentPage, Note, NoticeList, PlanResult, PolicyResult, RepoInfo, RestoreResult, SnapshotInfo,
    SymbolsResult, ViewCoverage,
};

/// Short form of a ULID: enough to identify, short enough to retype.
///
/// ULIDs sort in creation order, so the *last* characters are the ones that differ between
/// recent ids. Truncating from the front would give every id in a session the same prefix.
#[must_use]
pub fn short(id: &str) -> String {
    if id.len() <= 8 {
        return id.to_owned();
    }
    id[id.len() - 8..].to_owned()
}

/// Relative time, in the form a person would say it.
#[must_use]
pub fn ago(micros: i64) -> String {
    let now = engram_core::Micros::now().0;
    let secs = (now - micros).max(0) / 1_000_000;
    match secs {
        s if s < 10 => "just now".into(),
        s if s < 60 => format!("{s}s ago"),
        s if s < 3_600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3_600),
        s => format!("{}d ago", s / 86_400),
    }
}

/// `YYYY-MM-DD HH:MM:SS UTC` for a microsecond timestamp.
///
/// This crate forbids `unsafe` and has no time crate, so there is no local time zone to ask for:
/// every time `engram rewind` shows is relative plus this. The civil date comes from days since
/// the epoch (Howard Hinnant's algorithm), integer arithmetic only, so no input can panic: the
/// extremes of `i64` give a far-off year, not an overflow.
#[must_use]
pub fn utc(micros: i64) -> String {
    let secs = micros.div_euclid(1_000_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// Relative time from a unix timestamp in **seconds**.
///
/// Two units arrive on one response and neither is inferable from the field name: Engram's own
/// timestamps are microseconds ([`ago`]), while git author time — `TrendBucket::starts_at` — is
/// seconds, as `engram_git::CommitTouch::authored_at` records it. Handing a seconds value to
/// `ago` dates it to 1970 and prints the same "20749d ago" on every row, which is how this was
/// found rather than reasoned about.
#[must_use]
pub fn ago_secs(secs: i64) -> String {
    // Clamped before the multiply, not after: `ago` subtracts from the current time, and a
    // commit date of `i64::MIN` — git metadata is whatever the committer's clock said — would
    // overflow that subtraction rather than read oddly.
    ago(secs.clamp(0, i64::MAX / 1_000_000) * 1_000_000)
}

pub fn intents(page: &IntentPage) {
    if page.intents.is_empty() {
        println!("No intents recorded yet.");
        println!();
        println!("Engram records an intent when an agent declares one over MCP, and groups your");
        println!("edits into bursts either way. Start an agent session, or run");
        println!("`engram checkpoint -m \"...\"` to record one by hand.");
        return;
    }

    for i in &page.intents {
        let status = match i.status.as_str() {
            "open" => " [open]",
            "abandoned" => " [abandoned]",
            // A run whose supervisor stopped reporting; `engram show` reconciles it.
            "abandoned?" => " [abandoned?]",
            _ => "",
        };
        println!("{}  {}{}", short(&i.id), i.title, status);

        let mut facts = vec![format!("{} file(s)", i.files), ago(i.started_at)];
        if let Some(agent) = &i.agent {
            // Confidence below 80 is a guess, and is rendered as one. Overclaiming attribution
            // is how a tool like this loses credibility on day one.
            facts.push(if i.confidence >= 80 {
                agent.clone()
            } else {
                format!("likely {agent}")
            });
        }
        if i.before_snapshot.is_none() {
            facts.push("no restore point".into());
        }
        if i.kind.as_deref() == Some("run") {
            facts.push("run".into());
        }
        // Linked, never merged: a prompt inside one run says so; inside two or more it says it
        // cannot tell which (design 6.2).
        if let Some(run) = &i.in_run {
            facts.push(format!("in run {run}"));
        } else if !i.run_candidates.is_empty() {
            facts.push(format!(
                "ambiguous: in runs {}",
                i.run_candidates.join(", ")
            ));
        }
        println!("          {}", facts.join("  ·  "));
    }

    if page.next_cursor.is_some() {
        println!();
        println!("More available: engram list --limit 100");
    }
    println!();
    println!("Restore before one of these:  engram restore --before <id>");
}

pub fn intent_detail(d: &IntentDetail) {
    let i = &d.summary;
    println!("{}", i.title);
    println!();
    println!("  id          {}", i.id);
    println!(
        "  source      {}{}",
        i.source,
        match i.agent.as_deref() {
            Some(a) if i.confidence >= 80 => format!(" ({a})"),
            Some(a) => format!(" (likely {a})"),
            None => String::new(),
        }
    );
    println!("  status      {}", i.status);
    println!("  started     {}", ago(i.started_at));
    match &i.before_snapshot {
        Some(s) => println!(
            "  restore to  {}   (engram restore --before {})",
            short(s),
            short(&i.id)
        ),
        None => println!("  restore to  unavailable — no snapshot was taken before this intent"),
    }
    if let Some(body) = &d.body {
        println!();
        for line in body.lines().take(20) {
            println!("  | {line}");
        }
    }
    if let Some(run) = &d.run {
        run_block(&i.id, i.before_snapshot.as_deref(), run);
    }
    if !d.paths.is_empty() {
        println!();
        println!("  {} file(s):", d.paths.len());
        let contested: std::collections::BTreeSet<&str> = d
            .run
            .as_ref()
            .map(|r| r.contested.iter().map(|c| c.path.as_str()).collect())
            .unwrap_or_default();
        for p in d.paths.iter().take(50) {
            // The one signal distinguishing a human edit from an agent's, shown because a
            // developer looking at a mixed session wants to know which files were theirs.
            let by = if p.origin == "editor_save" {
                " (your edit)"
            } else if contested.contains(p.path.as_str()) {
                " (contested)"
            } else {
                ""
            };
            println!("    {:<8} {}{}", p.change, p.path, by);
        }
        if d.paths.len() > 50 {
            println!("    ... and {} more", d.paths.len() - 50);
        }
    }
}

pub fn snapshots(list: &[SnapshotInfo]) {
    if list.is_empty() {
        println!("No snapshots yet.");
        return;
    }
    for s in list {
        let mut notes = Vec::new();
        if s.fidelity != "full" {
            notes.push(s.fidelity.clone());
        }
        if s.omissions > 0 {
            // Never silent. A restore from this snapshot cannot give those paths back.
            notes.push(format!("{} omitted", s.omissions));
        }
        let note = if notes.is_empty() {
            String::new()
        } else {
            format!("  [{}]", notes.join(", "))
        };
        println!(
            "{}  {:<11} {:>5} file(s)  {}{}",
            short(&s.id),
            s.kind,
            s.files,
            ago(s.created_at),
            note
        );
        if let Some(t) = &s.intent_title {
            println!("          {t}");
        }
    }
}

pub fn status(repos: &[RepoInfo]) {
    if repos.is_empty() {
        println!("No repositories attached.");
        println!();
        println!("Run `engram init` inside a git repository to start watching it.");
        return;
    }
    for r in repos {
        println!("{}", r.root);
        // Recorded as attached but not being served by a watcher yet, or at all. These rows come
        // from the index rather than a live worktree, so there is no head or state to print.
        match r.state.as_str() {
            engram_rpc::repo_state::REATTACHING => {
                println!("  watching    not yet — re-attaching after the daemon started");
                println!(
                    "  recorded    {} intent(s), {} snapshot(s)",
                    r.intents, r.snapshots
                );
                continue;
            }
            engram_rpc::repo_state::ERROR => {
                println!("  watching    NO — could not re-attach after the daemon started");
                println!(
                    "  reason      {}",
                    r.error.as_deref().unwrap_or("not recorded")
                );
                println!(
                    "  recorded    {} intent(s), {} snapshot(s), kept",
                    r.intents, r.snapshots
                );
                println!(
                    "  next        `engram init` there once it is a git worktree again, or \
                     `engram detach --repo {}`",
                    r.root
                );
                continue;
            }
            _ => {}
        }
        println!(
            "  watching    {}",
            if r.watching {
                "yes"
            } else {
                "NO — edits are not being captured"
            }
        );
        println!(
            "  head        {}{}",
            r.head_ref.as_deref().unwrap_or("(detached)"),
            r.head
                .as_deref()
                .map(|h| format!(" @ {}", &h[..7.min(h.len())]))
                .unwrap_or_default()
        );
        if r.repo_state != "clean" {
            println!(
                "  state       {} in progress — restore will refuse without --force",
                r.repo_state
            );
        }
        println!(
            "  recorded    {} intent(s), {} snapshot(s)",
            r.intents, r.snapshots
        );
        if r.needs_full_scan {
            println!("  note        a rescan is pending; recent snapshots may be incomplete");
        }
    }
}

pub fn diff(d: &DiffResult) {
    if d.files.is_empty() {
        println!("No differences.");
        return;
    }
    println!("{} → {}", short(&d.from), short(&d.to));
    println!();
    for f in &d.files {
        // Counts alongside the name, so `--stat` is readable on its own and the full diff
        // below still has a summary at the top.
        let counts = if f.added == 0 && f.removed == 0 {
            String::new()
        } else {
            format!("  +{} -{}", f.added, f.removed)
        };
        let why = f
            .suppressed
            .as_deref()
            .filter(|s| *s != "summary only")
            .map(|s| format!("  ({s})"))
            .unwrap_or_default();
        println!("  {:<8} {}{counts}{why}", f.change, f.path);
    }
    println!();
    println!(
        "{} file(s) changed, {} insertion(s), {} deletion(s)",
        d.files.len(),
        d.added,
        d.removed
    );

    if let Some(text) = &d.unified {
        println!();
        print!("{text}");
        if d.truncated {
            println!();
            println!(
                "Output was truncated: some files were too large or the total budget was \
                 reached. Narrow it with --path."
            );
        }
    }
}

/// Warn about files a scoped restore will leave behind that usually move with it.
///
/// Phrased as history, never as dependency. Engram parses no code: it knows these files were
/// *written together*, which is suggestive and not the same as knowing one imports the other.
/// Claiming otherwise would be the kind of overreach that makes every other number in the
/// output suspect.
fn warn_coupled(coupled: &[Coupled]) {
    let notable: Vec<&Coupled> = coupled
        .iter()
        .filter(|c| c.risk == "high" || c.risk == "medium")
        .collect();
    if notable.is_empty() {
        return;
    }
    println!();
    println!(
        "{} file(s) outside this restore are connected to the ones inside it, so reverting",
        notable.len()
    );
    println!("only part of the set may leave them inconsistent:");
    for c in notable.iter().take(10) {
        // The basis is stated per file, because the two are different claims. An import is
        // something the code says; co-change is something the history suggests.
        let basis = if !c.changed_symbols.is_empty() {
            // The sharpest claim available: this file uses a symbol the restore changes.
            let first = c.changed_symbols.first().map_or("", String::as_str);
            let more = if c.changed_symbols.len() > 1 {
                format!(" +{}", c.changed_symbols.len() - 1)
            } else {
                String::new()
            };
            // A `path:symbol` hit names the symbol. A bare path means the importer's own names
            // could not be determined — a glob, or a `mod` declaration — so the honest
            // phrasing is about the file, not an invented symbol name.
            match first.split_once(':') {
                Some((_, symbol)) => format!("uses {symbol}{more}, which this changes"),
                None => format!("includes {}{more}, which this changes", short_path(first)),
            }
        } else if c.is_dependency() {
            let what = c.imports.first().map_or("", String::as_str);
            let more = if c.imports.len() > 1 {
                format!(" +{}", c.imports.len() - 1)
            } else {
                String::new()
            };
            format!("imports {}{more}", short_path(what))
        } else {
            format!("changed together {} of {} times", c.support, c.own_bursts)
        };
        println!("  {:<6} {:<42} {basis}", c.risk, c.path);
    }
    if notable.len() > 10 {
        println!("  ... and {} more", notable.len() - 10);
    }

    let imports = notable.iter().filter(|c| c.is_dependency()).count();
    let narrowed = notable
        .iter()
        .filter(|c| !c.changed_symbols.is_empty())
        .count();
    println!();
    if narrowed > 0 {
        println!(
            "{narrowed} of those use a symbol this restore changes. Files that import the same \
             file"
        );
        println!("but only use symbols it leaves alone have already been left out.");
    } else if imports > 0 {
        println!(
            "{imports} of those import a file being reverted — that is what the code says, not a \
             guess."
        );
    }
    if imports < notable.len() {
        println!("The rest is edit history, not static analysis: those files were written");
        println!("together, which does not prove one depends on the other.");
    }
    println!("Add any of them with --paths if they should go back too.");
}

/// The last two path segments, which is usually enough to recognise a file.
#[must_use]
pub fn short_path(p: &str) -> &str {
    // Find the second-to-last separator and slice from just after it.
    let Some(last) = p.rfind('/') else { return p };
    match p[..last].rfind('/') {
        Some(prev) => &p[prev + 1..],
        None => p,
    }
}

pub fn blast(b: &BlastResult) {
    println!(
        "Change set: {} file(s){}",
        b.scope.len(),
        if b.scope.len() <= 6 {
            format!(" — {}", b.scope.join(", "))
        } else {
            String::new()
        }
    );
    println!();

    if b.neighbours.is_empty() {
        println!("Nothing in this repository imports these files.");
        if b.bursts_considered == 0 {
            // Three different facts, and collapsing them would be a lie in two of the cases:
            // nothing depends on it, nothing has moved with it, and we have no basis to say.
            println!();
            println!("There is also no usable edit history yet — co-change needs bursts of a");
            if b.bursts_ignored_as_bulk > 0 {
                println!(
                    "workable size, and all {} recorded burst(s) touched too many files at",
                    b.bursts_ignored_as_bulk
                );
                println!("once to imply coupling. A formatter or codegen run looks like that.");
            } else {
                println!("workable size and none have been recorded for these paths.");
            }
        } else {
            println!(
                "Nothing has moved with them either, across {} edit burst(s).",
                b.bursts_considered
            );
        }
        return;
    }

    let (deps, history): (Vec<&Coupled>, Vec<&Coupled>) =
        b.neighbours.iter().partition(|n| n.is_dependency());

    if !deps.is_empty() {
        println!("Files that import it:");
        println!();
        for n in &deps {
            let how = n.import_how.as_deref().unwrap_or("resolved");
            let also = if n.support > 0 {
                format!("  also co-changes {}%", n.confidence)
            } else {
                String::new()
            };
            println!("  {:<6} {:<44} {how}{also}", n.risk, n.path);
        }
        println!();
    }

    if !history.is_empty() {
        println!("Files that historically change alongside it:");
        println!();
        for n in &history {
            println!(
                "  {:<6} {:<44} {}%  ({} of {} bursts)",
                n.risk, n.path, n.confidence, n.support, n.own_bursts
            );
        }
        println!();
    }

    println!(
        "From {} edit burst(s); {} ignored as bulk edits.",
        b.bursts_considered, b.bursts_ignored_as_bulk
    );
    println!();
    if !deps.is_empty() {
        println!("Import edges come from the source: a file listed above references one of");
        println!("these. Resolution never guesses — an import that does not land on a file in");
        println!("this tree is dropped rather than approximated.");
    }
    if !history.is_empty() {
        println!("Co-change is correlation from your own edit history. A high percentage means");
        println!("that file rarely changes without these — not that it imports them.");
    }
}

pub fn gc(g: &GcResult) {
    if g.dry_run {
        println!("Retention preview — nothing has been deleted.");
    }
    println!(
        "{} snapshot(s) examined, {} {}.",
        g.examined,
        if g.dry_run {
            g.candidates.len() as u32
        } else {
            g.dropped
        },
        if g.dry_run {
            "would be dropped"
        } else {
            "dropped"
        }
    );

    if !g.kept.is_empty() {
        println!();
        println!("Kept:");
        // Why a snapshot survived is the part a user actually questions, so it is spelled
        // out rather than left to be inferred from the difference between two numbers.
        for k in &g.kept {
            println!("  {:>6}  {}", k.count, k.reason);
        }
    }

    if !g.candidates.is_empty() && g.dry_run {
        println!();
        for id in g.candidates.iter().take(20) {
            println!("  {}", short(id));
        }
        if g.candidates.len() > 20 {
            println!("  ... and {} more", g.candidates.len() - 20);
        }
    }

    if !g.failures.is_empty() {
        println!();
        println!(
            "{} ref(s) could not be deleted and were left alone:",
            g.failures.len()
        );
        for f in g.failures.iter().take(10) {
            println!("  {f}");
        }
    }

    println!();
    println!("{}", g.note);
}

pub fn adapters(a: &AdapterResult) {
    for s in &a.adapters {
        println!("{}", s.name);
        if let Some(why) = &s.unavailable {
            // "Not installed" is the normal case for most people and must not read as an
            // error they need to fix.
            println!("  unavailable  {why}");
            continue;
        }
        println!("  sources      {}", s.sources);
        println!(
            "  intents      {} new, {} updated",
            s.intents_created, s.intents_updated
        );
        if s.bursts_attributed > 0 {
            println!(
                "  attributed   {} burst(s) by time overlap (likely, not declared)",
                s.bursts_attributed
            );
        }
        if s.parse_failures > 0 {
            println!(
                "  unreadable   {} record(s); the session format may have changed",
                s.parse_failures
            );
        }
        println!();
    }
    if a.adapters.iter().all(|s| s.unavailable.is_some()) {
        println!("No agent session logs were found. Engram still records everything it");
        println!("watches; sessions declared over MCP are unaffected by this.");
    }
}

pub fn notices(n: &NoticeList) {
    if n.notices.is_empty() {
        println!("No pending notices: no agent is owed news of a restore.");
        return;
    }
    println!(
        "{} notice(s) waiting to be delivered to an agent:",
        n.notices.len()
    );
    println!();
    for notice in &n.notices {
        println!("  {}  {}", short(&notice.id), ago(notice.at));
        println!("    {}", notice.message);
        println!(
            "    delivered {} of {} time(s)",
            notice.delivered, n.max_deliveries
        );
        println!();
    }
    println!("A notice stops repeating once an agent acknowledges it, or after the");
    println!("last delivery. Nothing here affects your files.");
}

pub fn plan(p: &PlanResult) {
    plan_for(p, None);
}

/// [`plan`] for a restore of `id`; `before` says whether it is `--before`. The id lets the
/// contested-paths block print the exact command that would include one of them anyway.
pub fn plan_for(p: &PlanResult, restore: Option<(&str, bool)>) {
    if p.ops == 0 {
        println!("Nothing to restore: the working tree already matches that snapshot.");
        contested_block(p, restore);
        return;
    }
    println!(
        "Restoring to snapshot {} would change {} file(s):",
        short(&p.target_snapshot),
        p.ops
    );
    println!("  {}", p.summary);
    println!();
    for path in p.paths.iter().take(40) {
        println!("  {path}");
    }
    if p.paths.len() > 40 {
        println!("  ... and {} more", p.paths.len() - 40);
    }
    if p.filtered_out > 0 {
        println!();
        println!(
            "{} other change(s) are outside your path filter and will be left alone.",
            p.filtered_out
        );
    }
    contested_block(p, restore);
    warn_omissions(&p.omissions);
    warn_coupled(&p.coupled);
    println!();
    println!("Your branch, HEAD and staged changes are not touched. This is undoable.");
}

/// Paths a run restore leaves out, and the notes about its scope (design 5.6).
fn contested_block(p: &PlanResult, restore: Option<(&str, bool)>) {
    if !p.contested.is_empty() {
        println!();
        println!(
            "{} path(s) changed during this run are contested and will NOT be restored:",
            p.contested.len()
        );
        let width = p
            .contested
            .iter()
            .take(50)
            .map(|c| c.path.len())
            .max()
            .unwrap_or(0);
        for c in p.contested.iter().take(50) {
            println!("  {:<width$}  {}", c.path, c.reason);
        }
        if p.contested.len() > 50 {
            println!("  ... and {} more", p.contested.len() - 50);
        }
        if let Some((id, before)) = restore {
            let flag = if before { " --before" } else { "" };
            println!(
                "To include one anyway:  engram restore{flag} {id} --paths {}",
                shell_arg(&p.contested[0].path)
            );
        }
        println!("Attribution is by time window. Engram cannot tell which process wrote a file.");
    }
    for note in &p.notes {
        println!();
        println!("Note: {note}");
    }
}

pub fn restored(r: &RestoreResult) {
    println!(
        "Restored {} file(s) to snapshot {}.",
        r.ops_applied,
        short(&r.target_snapshot)
    );
    warn_omissions(&r.omissions);
    println!();
    println!("Your working tree now differs from HEAD — `git status` will show the restored");
    println!("content as uncommitted changes. Engram moves files; git is yours to drive.");
    println!();
    println!("Undo this:  engram undo");
}

fn warn_omissions(omissions: &[String]) {
    if omissions.is_empty() {
        return;
    }
    println!();
    println!(
        "WARNING: {} path(s) were never captured and cannot be restored:",
        omissions.len()
    );
    for p in omissions.iter().take(10) {
        println!("  {p}");
    }
    if omissions.len() > 10 {
        println!("  ... and {} more", omissions.len() - 10);
    }
    println!("Run `engram policy explain <path>` to see which rule refused each one.");
}

pub fn policy(p: &PolicyResult) {
    println!("{}", p.target);
    println!("  {}", p.reason);
}

pub fn doctor(d: &DoctorResult) {
    for c in &d.checks {
        println!(
            "{} {:<22} {}",
            if c.ok { "ok  " } else { "warn" },
            c.name,
            c.detail
        );
    }
    println!();
    if d.all_ok() {
        println!("No problems found.");
    } else {
        println!("Some checks need attention. Nothing above stops Engram working.");
    }
}

// ---------------------------------------------------------------------------
// The three views: Architecture, Code Health and the Knowledge Graph
//
// Nine renderers, and every one of them ends the same way: the response's own `notes` and its
// `coverage` block. The honesty statements are data on the wire rather than prose in here, so
// the terminal and the web UI say the same sentence and cannot drift apart.
//
// Two rules hold throughout, and both are about zeros:
//
// - **An absent number is never printed as a zero.** `None` on the wire means "not measured",
//   so it renders as `—` with a legend saying so, or as the response's own absence sentence.
//   One `unwrap_or(0)` in this section would turn an absence into a measurement, which is the
//   single failure mode these three views exist to avoid.
// - **An empty answer reads differently depending on the ledger.** Zero rows with
//   `derivation.complete` is a measurement: we read everything and there is nothing. Zero rows
//   without it is work that ran out of budget. Printing one line for both would publish the
//   second as the first.
// ---------------------------------------------------------------------------

/// What `—` means in any table below.
const NOT_MEASURED: &str = "— is not measured in this answer, never zero; each absence has its \
                            reason above.";

/// An optional count, in a table cell.
fn cell(value: Option<u32>) -> String {
    match value {
        Some(n) => n.to_string(),
        None => "—".to_owned(),
    }
}

/// The same, for the percentages and the composite, which are `u8` on the wire.
fn cell_u8(value: Option<u8>) -> String {
    match value {
        Some(n) => n.to_string(),
        None => "—".to_owned(),
    }
}

/// The hotspot sort key, which is a product of measured factors and absent when none were.
fn cell_rank(value: Option<f64>) -> String {
    match value {
        Some(n) => format!("{n:.1}"),
        None => "—".to_owned(),
    }
}

/// Quote a value for a copyable command line, only where a shell would need it.
///
/// Paths, symbol names and cursors are user content, and some are not even printable: the
/// symbols cursor is `path\u{1f}name`. A `#` in a node id starts a shell comment, so an
/// unquoted continuation line would silently lose its own argument.
#[must_use]
pub fn shell_arg(value: &str) -> String {
    let needs_quoting = value.is_empty()
        || value.chars().any(|c| {
            c.is_whitespace() || !c.is_ascii_graphic() || "'\"\\$`*?[]{}()<>|&;#!~".contains(c)
        });
    if needs_quoting {
        format!("'{}'", value.replace('\'', "'\\''"))
    } else {
        value.to_owned()
    }
}

/// The response's honesty statements. The last thing before the coverage block, as in `blast`.
fn notes(notes: &[Note]) {
    if notes.is_empty() {
        return;
    }
    println!();
    for n in notes {
        println!("{}", n.subject);
        println!("  from        {}", n.derived_from);
        println!("  cannot see  {}", n.blind_spot);
    }
}

/// How much of the repository the answer above is based on.
fn coverage(c: &ViewCoverage) {
    println!();
    println!(
        "Coverage: {} of {} file(s) scanned for imports, from snapshot {} taken {}.",
        c.files_scanned,
        c.files_in_tree,
        short(&c.snapshot_id),
        ago(c.captured_at)
    );
    if !c.unscanned_extensions.is_empty() {
        let list: Vec<String> = c
            .unscanned_extensions
            .iter()
            .take(8)
            .map(|e| format!("{} ({} of {} file(s))", e.ext, e.files - e.scanned, e.files))
            .collect();
        println!("  no import scanner for: {}", list.join(", "));
    }
    // The three scan fields are one condition, read together and never individually: any of
    // them means the edge set is still being built, and an empty edge set then says nothing
    // about dependencies.
    if c.import_graph_incomplete() {
        let mut why = Vec::new();
        if c.scan_in_progress {
            why.push("a full import scan is running".to_owned());
        }
        if c.scan_stale_files > 0 {
            why.push(format!(
                "{} file(s) were scanned by an older scanner version",
                c.scan_stale_files
            ));
        }
        if c.scan_unscanned_files > 0 {
            why.push(format!(
                "{} scanned-language file(s) have no scan row at all",
                c.scan_unscanned_files
            ));
        }
        println!("  the import graph is incomplete: {}.", why.join("; "));
        println!("  An empty edge set above means \"not derived yet\", not \"no dependencies\".");
    }
}

/// What this request managed to read, and whether that was everything it needed.
fn derivation(d: &Derivation) {
    println!();
    if d.complete {
        println!(
            "Derivation: {} of {} file(s) this answer needed were read. Complete.",
            d.files_read, d.files_needed
        );
        return;
    }
    println!(
        "Derivation: {} of {} file(s) this answer needed were read. INCOMPLETE, so every count \
         above is a lower bound.",
        d.files_read, d.files_needed
    );
    if d.files_over_budget > 0 {
        println!(
            "  {} file(s) were not read: the budget of {} file(s) and {} ms stopped first.",
            d.files_over_budget, d.budget_files, d.budget_ms
        );
    }
    if d.files_unreadable > 0 {
        println!("  {} file(s) could not be read:", d.files_unreadable);
        for p in d.unreadable_paths.iter().take(10) {
            println!("    {p}");
        }
        if d.unreadable_paths.len() < d.files_unreadable as usize {
            println!(
                "    ... and {} more, unnamed",
                d.files_unreadable as usize - d.unreadable_paths.len()
            );
        }
    }
    println!("  Narrow the request — with --file, --symbol or --focus — to finish it.");
}

/// The one line a zero-row answer gets, which is not the same line in both cases.
fn emptiness(complete: bool, what: &str) -> String {
    if complete {
        format!("No {what}. This answer read everything it needed, so that is a measurement.")
    } else {
        format!(
            "No {what} — but this answer is incomplete, so that is not a finding. See the \
             derivation line below."
        )
    }
}

/// Print it. A function of its own only so the sentences above can be asserted against.
fn measured_emptiness(complete: bool, what: &str) {
    println!("{}", emptiness(complete, what));
}

/// What health covers, and what Engram does not implement at all.
///
/// Both lists, always. A view that printed only the covered dimensions would let a composite of
/// five read as a judgement of the whole.
fn dimensions(d: &Dimensions) {
    println!();
    let covered: Vec<&str> = d.covered.iter().map(|x| x.name.as_str()).collect();
    println!("Dimensions measured: {}", covered.join(", "));
    println!("Not covered by Engram at all, and never counted as zero:");
    for nc in &d.not_covered {
        println!("  {:<22}  {}", nc.name, nc.reason);
    }
}

/// The git window behind a health dimension, or the reason there is none.
fn history_meta(h: &HealthResult) {
    println!();
    if let Some(reason) = &h.history_unmeasured_reason {
        println!("History: not measured — {reason}");
        return;
    }
    let Some(m) = &h.history else {
        println!("History: this dimension walks no history, so there is no window to report.");
        return;
    };
    println!(
        "History: {} commit(s) examined over {} day(s), bounded by {}.",
        m.commits_examined, m.window_days, m.window_follows
    );
    if m.cap_hit {
        println!(
            "  The walk stopped at its commit cap, so every count above is exact over those \
             commits and a lower bound on the window."
        );
    }
    match m.engram_observed_since {
        Some(since) => println!(
            "  Engram first observed a burst in this repository {}.",
            ago(since)
        ),
        None => println!(
            "  Engram has observed no burst here, so any Engram burst count is unmeasured \
             rather than zero."
        ),
    }
}

/// `-- more:` — the next page, as a line that can be copied.
fn continuation(invocation: &str, next_cursor: Option<&str>) {
    if let Some(token) = next_cursor {
        println!();
        println!("-- more: {invocation} --cursor {}", shell_arg(token));
    }
}

pub fn architecture_map(m: &ArchMapResult) {
    println!(
        "Import graph — {} file(s) and {} edge(s) in this answer, in {} community(ies).",
        m.nodes.len(),
        m.edges.len(),
        m.communities.len()
    );
    if m.nodes.is_empty() && !m.communities.is_empty() {
        println!("  (no per-file rows: --scope communities aggregates them away)");
    }
    println!(
        "  edge limit       {} {}",
        m.limit_applied,
        if m.edges_truncated {
            "— REACHED, so this is a partial set; raise it with --limit"
        } else {
            "— not reached"
        }
    );
    println!(
        "  stale edges      {} dropped: an endpoint is no longer in the snapshot tree",
        m.edges_dropped_stale
    );
    println!(
        "  grouping         {}, {} iteration(s) — {}",
        m.detection.algorithm,
        m.detection.iterations,
        if m.detection.converged {
            "converged"
        } else {
            "stopped at the iteration cap, so the grouping is approximate"
        }
    );

    if !m.communities.is_empty() {
        println!();
        println!("Communities:");
        println!("    id  files  internal  external  label");
        for c in m.communities.iter().take(40) {
            println!(
                "  {:>4}  {:>5}  {:>8}  {:>8}  {}",
                c.id, c.size, c.internal_edges, c.external_edges, c.label
            );
        }
        if m.communities.len() > 40 {
            println!("  ... and {} more", m.communities.len() - 40);
        }
    }

    if !m.community_edges.is_empty() {
        println!();
        println!("Imports between communities, with the file edges each one stands for:");
        for e in m.community_edges.iter().take(30) {
            println!("  {} — {}   {} edge(s)", e.a, e.b, e.weight);
        }
        if m.community_edges.len() > 30 {
            println!("  ... and {} more", m.community_edges.len() - 30);
        }
    }

    if m.nodes.is_empty() && m.edges.is_empty() && m.communities.is_empty() {
        println!();
        if m.coverage.import_graph_incomplete() {
            println!("No import edges yet, and the graph is still being derived — so this is not");
            println!("a finding about the code. See the coverage block below.");
        } else {
            println!("No import edges: the scanned files were read and none of them imports");
            println!("another file in this tree.");
        }
    }

    if !m.nodes.is_empty() {
        println!();
        println!("Files — dependents and deps are repository-wide; in and out are this answer:");
        println!("  depts  deps   in  out  comm  path");
        for n in m.nodes.iter().take(40) {
            println!(
                "  {:>5}  {:>4}  {:>3}  {:>3}  {:>4}  {}",
                cell(n.dependents),
                cell(n.dependencies),
                n.in_degree,
                n.out_degree,
                cell(n.community),
                n.path
            );
        }
        if m.nodes.len() > 40 {
            println!("  ... and {} more", m.nodes.len() - 40);
        }
        println!("  {NOT_MEASURED}");
    }

    if !m.edges.is_empty() {
        println!();
        println!("Import edges — \"A's own import statement names B\". Not a call:");
        for e in m.edges.iter().take(30) {
            let names = if e.symbols_known {
                let mut s = e
                    .symbols
                    .iter()
                    .take(4)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                if e.symbols.len() > 4 {
                    s.push_str(&format!(" +{}", e.symbols.len() - 4));
                }
                s
            } else {
                "names unknown — a glob, namespace or package import".to_owned()
            };
            println!(
                "  {} -> {}   {} {} {}%  {names}",
                e.from, e.to, e.lang, e.how, e.confidence
            );
        }
        if m.edges.len() > 30 {
            println!("  ... and {} more", m.edges.len() - 30);
        }
    }

    notes(&m.notes);
    coverage(&m.coverage);
}

pub fn architecture_coupling(c: &CouplingResult) {
    println!("Files that change together with no import edge between them.");
    println!("  window           {} day(s)", c.window_days);
    println!(
        "  bursts           {} considered, {} ignored as bulk edits, {} outside the window",
        c.bursts_considered, c.bursts_ignored_as_bulk, c.bursts_outside_window
    );
    println!(
        "  pairs            {} before the import-edge filter, {} after it{}",
        c.pairs_before_import_filter,
        c.pairs.len(),
        if c.truncated {
            format!(", truncated at the limit of {}", c.limit_applied)
        } else {
            String::new()
        }
    );

    if c.pairs.is_empty() {
        println!();
        // Three different facts, and collapsing them would be a lie in two of the cases.
        if c.bursts_considered == 0 {
            if c.bursts_ignored_as_bulk > 0 {
                println!(
                    "No usable edit history: all {} recorded burst(s) touched too many files at",
                    c.bursts_ignored_as_bulk
                );
                println!("once to imply coupling. A formatter or a codegen run looks like that.");
            } else {
                println!("No usable edit history yet: no edit burst has been recorded in this");
                println!("window, so there is no basis to say anything either way.");
            }
        } else {
            println!(
                "Nothing moved together across {} burst(s) that the import graph does not",
                c.bursts_considered
            );
            println!("already explain.");
        }
    } else {
        println!();
        println!("  risk    conf   a→b   b→a  together  pair");
        for p in c.pairs.iter().take(40) {
            println!(
                "  {:<6}  {:>3}%  {:>3}%  {:>3}%  {:>3} of {}/{}  {}  +  {}",
                p.risk,
                p.confidence,
                p.confidence_a_to_b,
                p.confidence_b_to_a,
                p.support,
                p.a_bursts,
                p.b_bursts,
                p.a,
                p.b
            );
        }
        if c.pairs.len() > 40 {
            println!("  ... and {} more", c.pairs.len() - 40);
        }
    }

    notes(&c.notes);
    coverage(&c.coverage);
}

pub fn architecture_deps(d: &DepsResult) {
    println!("Declared dependencies — what the manifests say, verbatim.");
    println!(
        "  manifests        {} read, {} unparsable",
        d.manifests_read, d.manifests_failed
    );
    for f in d.failures.iter().take(10) {
        let where_ = match f.line {
            Some(line) => format!("line {line}"),
            None => "no line reported".to_owned(),
        };
        println!("    {} ({where_}) — {}", f.manifest, f.reason);
    }
    if !d.references_not_followed.is_empty() {
        println!(
            "  not followed     {} — a manifest pointing at another file; recorded, never read",
            d.references_not_followed.join(", ")
        );
    }

    if d.dependencies.is_empty() {
        println!();
        if d.manifests_read == 0 {
            println!("No manifest was read, so there is nothing to list. That is ignorance about");
            println!("this tree's dependencies, not an empty dependency set.");
        } else {
            println!(
                "The {} manifest(s) read declare no dependencies.",
                d.manifests_read
            );
        }
    } else {
        println!();
        println!("  kind       version         name");
        for row in d.dependencies.iter().take(80) {
            let version = match &row.version {
                Some(v) => v.clone(),
                None => "not stated".to_owned(),
            };
            println!(
                "  {:<9}  {:<14}  {:<34}  {}",
                row.kind, version, row.name, row.manifest
            );
            if row.version.is_none() || row.note.is_some() {
                let note = match &row.note {
                    Some(n) => format!(" · {n}"),
                    None => String::new(),
                };
                println!("             version from {}{note}", row.version_source);
            }
        }
        if d.dependencies.len() > 80 {
            println!("  ... and {} more", d.dependencies.len() - 80);
        }
    }

    notes(&d.notes);
    coverage(&d.coverage);
}

pub fn architecture_symbols(s: &SymbolsResult, invocation: &str) {
    println!("Declarations, and the files whose import statements name each one.");
    println!("{}", symbols_count_line(s.symbols.len(), s.lower_bound));
    println!("  limit            {}", s.limit_applied);
    if s.importer_lookup_truncated {
        println!(
            "  importers        looked up from the first {} import edges into this page \
             (limit reached); later files may have more",
            s.importer_lookup_limit
        );
    }

    if s.symbols.is_empty() {
        println!();
        measured_emptiness(s.derivation.complete, "declarations");
    } else {
        println!();
        for row in s.symbols.iter().take(60) {
            println!(
                "  {:<10} {:>5}  {}   ({})",
                row.kind, row.line, row.name, row.file
            );
            // Empty and "could not tell" are two different answers, and the flag is the only
            // thing that separates them.
            if row.imported_by.is_empty() {
                if row.importers_truncated {
                    println!(
                        "                    named by: {}",
                        importer_cut_line(s.importer_lookup_limit, false)
                    );
                } else if row.importers_unknown {
                    println!(
                        "                    named by: could not tell — an importer of this file \
                         uses a glob or namespace import"
                    );
                } else {
                    println!("                    named by: no import statement in this tree");
                }
            } else {
                let mut who = row
                    .imported_by
                    .iter()
                    .take(4)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                if row.imported_by.len() > 4 {
                    who.push_str(&format!(" +{}", row.imported_by.len() - 4));
                }
                println!("                    named by: {who}");
                if row.importers_truncated {
                    println!(
                        "                    {}",
                        importer_cut_line(s.importer_lookup_limit, true)
                    );
                } else if row.importers_unknown {
                    println!(
                        "                    and at least one importer's own names could not be \
                         told, so this list is a lower bound"
                    );
                }
            }
        }
        if s.symbols.len() > 60 {
            println!("  ... and {} more on this page", s.symbols.len() - 60);
        }
    }

    derivation(&s.derivation);
    notes(&s.notes);
    coverage(&s.coverage);
    continuation(invocation, s.next_cursor.as_deref());
}

/// What a count built from an incomplete read says beside itself (G7).
const LOWER_BOUND: &str = "a lower bound: this answer did not read every file it needed";

/// The declaration count on a symbol page, labelled when the read was budget-stopped.
fn symbols_count_line(n: usize, lower_bound: bool) -> String {
    if lower_bound {
        format!("  declarations     at least {n} on this page — {LOWER_BOUND}")
    } else {
        format!("  declarations     {n} on this page")
    }
}

/// The repository-wide totals of one graph level, labelled when they count a partial read.
fn graph_totals_line(t: &engram_rpc::GraphTotals) -> String {
    if t.lower_bound {
        format!(
            "  repository       at least {} node(s), {} edge(s) at this level — {LOWER_BOUND}",
            t.nodes_at_level, t.edges_at_level
        )
    } else {
        format!(
            "  repository       {} node(s), {} edge(s) at this level",
            t.nodes_at_level, t.edges_at_level
        )
    }
}

/// The dead-code tier counts, labelled when the page was budget-stopped. Iterated rather than
/// spelled out, so a tier this build does not produce is not invented here with a zero beside
/// it. Only tiers `a` and `b` depend on reading a file, so only they are lower bounds; `c` is
/// decided without a read and `unclassified` counts the candidates not read.
fn tier_counts_line(counts: &std::collections::BTreeMap<String, u32>, lower_bound: bool) -> String {
    if counts.is_empty() {
        return "  counted by tier  none".to_owned();
    }
    let cells: Vec<String> = counts
        .iter()
        .map(|(tier, n)| {
            if lower_bound && (tier == "a" || tier == "b") {
                format!("{tier}: at least {n}")
            } else {
                format!("{tier}: {n}")
            }
        })
        .collect();
    if lower_bound {
        format!("  counted by tier  {} — {LOWER_BOUND}", cells.join(" · "))
    } else {
        format!("  counted by tier  {}", cells.join(" · "))
    }
}

/// The header over the dead-code entry-point exclusions. On a budget-stopped page only the files
/// that were read could be matched against a generated-file banner, so the list is a lower bound.
fn excluded_header_line(n: usize, lower_bound: bool) -> String {
    if lower_bound {
        format!("Excluded as entry points (at least {n} — {LOWER_BOUND}):")
    } else {
        format!("Excluded as entry points ({n}):")
    }
}

/// What a symbol row says when the importer lookup stopped at its limit before finishing its
/// file (H1). `listed` is whether some importers were found anyway.
fn importer_cut_line(limit: u32, listed: bool) -> String {
    if listed {
        format!(
            "and the importer lookup stopped at its limit of {limit} edges before finishing \
             this file, so this list is a lower bound"
        )
    } else {
        format!(
            "could not tell — the importer lookup stopped at its limit of {limit} edges \
             before finishing this file"
        )
    }
}

pub fn health_hotspots(h: &HealthResult) {
    let Some(rows) = h.hotspots.as_deref() else {
        println!("The daemon answered the hotspots dimension with no hotspots field. That is a");
        println!("bug in engram rather than an empty result; please report it.");
        notes(&h.notes);
        coverage(&h.coverage);
        return;
    };

    println!("Hotspots — ranked by churn × dependents × co-change fan-out, over the factors that");
    println!("were measured for each file.");
    if let Some(limit) = h.limit_applied {
        println!("  limit            {limit}");
    }
    if let Some(w) = &h.weights {
        println!(
            "  weights          churn {}% · dependents {}% · co-change fan-out {}% · fix history \
             {}% · ownership {}%",
            w.churn_bp / 100,
            w.dependents_bp / 100,
            w.cochange_fanout_bp / 100,
            w.fix_history_bp / 100,
            w.ownership_bp / 100
        );
    }
    if let Some(m) = &h.maxima {
        println!(
            "  normalised by    {} commit(s) · {} dependents · {} fan-out · {} fix(es) · {}% top \
             author",
            cell(m.churn_commits),
            cell(m.dependents),
            cell(m.cochange_fanout),
            cell(m.fix_commits),
            cell_u8(m.top_author_share)
        );
    }

    let lens = h.lens.as_deref();
    let lens_name = lens
        .and_then(|token| h.dimensions.covered.iter().find(|d| d.token == token))
        .map(|d| d.name.as_str());
    if let Some(name) = lens_name {
        println!();
        println!("Leading with {name}, raw and normalised to 0-100, because --lens asked for it.");
        println!("The ordering is still rank: a lens changes which values come first, never the");
        println!("order of the rows.");
    }

    if rows.is_empty() {
        println!();
        measured_emptiness(h.derivation.complete, "hotspots");
    } else {
        println!();
        let lens_heading = match lens_name {
            Some(name) => format!("{:>18}  ", format!("{name} raw/norm")),
            None => String::new(),
        };
        println!(
            "    #     rank  {lens_heading}score  churn  depts  fanout  bursts  fixes  top%  path"
        );
        for (i, row) in rows.iter().enumerate() {
            let lens_cell = match lens {
                None => String::new(),
                Some(token) => {
                    let part = row
                        .score
                        .as_ref()
                        .and_then(|s| s.parts.iter().find(|p| p.dimension == token));
                    let (raw, norm) = match part {
                        Some(p) => (cell(p.raw), cell_u8(p.normalised)),
                        None => ("—".to_owned(), "—".to_owned()),
                    };
                    format!("{:>18}  ", format!("{raw}/{norm}"))
                }
            };
            println!(
                "  {:>3}  {:>7}  {lens_cell}{:>5}  {:>5}  {:>5}  {:>6}  {:>6}  {:>5}  {:>4}  {}",
                i + 1,
                cell_rank(row.rank),
                cell_u8(row.score.as_ref().map(|s| s.value)),
                cell(row.churn_commits),
                cell(row.dependents),
                cell(row.cochange_fanout),
                cell(row.engram_bursts),
                cell(row.fix_commits),
                cell_u8(row.top_author_share),
                row.path
            );
            if let Some(absence) = &row.absence {
                println!("       {absence}");
            }
            if let Some(score) = &row.score
                && score.weight_available_bp < score.weight_total_bp
            {
                println!(
                    "       score over {}% of the weights; unmeasured here: {}",
                    score.weight_available_bp / 100,
                    score.unmeasured.join(", ")
                );
            }
            if let Some(n) = row.commits_excluded_as_bulk
                && n > 0
            {
                println!("       {n} commit(s) excluded as bulk edits");
            }
        }
        println!("  {NOT_MEASURED}");
    }

    history_meta(h);
    dimensions(&h.dimensions);
    derivation(&h.derivation);
    notes(&h.notes);
    coverage(&h.coverage);
}

/// What a history dimension says when git history was not walked (M1): absent with its reason,
/// which is neither an empty measurement nor a bug.
fn history_not_measured(dimension: &str, reason: &str) -> String {
    match dimension {
        "trend" => format!(
            "Trend: not measured — {reason}. There is no history to bucket, so no weeks are shown."
        ),
        "ownership" => format!("Ownership: not measured — {reason}."),
        other => format!("{other}: not measured — {reason}."),
    }
}

/// The tail every unmeasured history dimension prints, after its one sentence.
fn history_unmeasured_tail(h: &HealthResult) {
    history_meta(h);
    dimensions(&h.dimensions);
    notes(&h.notes);
    coverage(&h.coverage);
}

pub fn health_ownership(h: &HealthResult) {
    if h.ownership.is_none()
        && let Some(reason) = &h.history_unmeasured_reason
    {
        println!("{}", history_not_measured("ownership", reason));
        history_unmeasured_tail(h);
        return;
    }
    let Some(rows) = h.ownership.as_deref() else {
        println!("The daemon answered the ownership dimension with no ownership field. That is a");
        println!("bug in engram rather than an empty result; please report it.");
        notes(&h.notes);
        coverage(&h.coverage);
        return;
    };

    println!("Ownership — the author distribution of each file's commits. A distribution, not a");
    println!("judgement about who understands the code.");
    if let Some(limit) = h.limit_applied {
        println!("  limit            {limit}");
    }

    if rows.is_empty() {
        println!();
        measured_emptiness(h.derivation.complete, "files with attributable commits");
    } else {
        println!();
        for row in rows.iter().take(40) {
            println!("  {}", row.path);
            if row.attributable {
                let bus = match row.bus_factor {
                    Some(n) => {
                        format!("{n} (the fewest authors reaching 50% of the attributable commits)")
                    }
                    None => "not measured".to_owned(),
                };
                println!(
                    "      {} attributable commit(s), {} excluded as bulk edits, bus factor {bus}",
                    row.attributable_commits, row.commits_excluded_as_bulk
                );
                for a in row.authors.iter().take(5) {
                    println!(
                        "      {:>3}%  {:>4} commit(s)  {} <{}>",
                        a.share_pct, a.commits, a.name, a.email
                    );
                }
                if row.authors.len() > 5 {
                    println!("      ... and {} more author(s)", row.authors.len() - 5);
                }
            } else {
                let why = match &row.reason_unattributable {
                    Some(reason) => reason.clone(),
                    None => "the response did not say why".to_owned(),
                };
                println!("      no attributable commit — {why}");
            }
        }
        if rows.len() > 40 {
            println!("  ... and {} more file(s)", rows.len() - 40);
        }
    }

    history_meta(h);
    dimensions(&h.dimensions);
    derivation(&h.derivation);
    notes(&h.notes);
    coverage(&h.coverage);
}

pub fn health_dead_code(h: &HealthResult) {
    let Some(dc) = h.dead_code.as_ref() else {
        println!("The daemon answered the dead_code dimension with no dead_code field. That is a");
        println!("bug in engram rather than an empty result; please report it.");
        notes(&h.notes);
        coverage(&h.coverage);
        return;
    };

    println!("Dead-code candidates — files with no inbound import edge, once known entry points");
    println!("are excluded. Every row is a candidate for a person to judge, never a conclusion.");
    if let Some(limit) = h.limit_applied {
        println!("  limit            {limit}");
    }
    println!("{}", tier_counts_line(&dc.tier_counts, dc.lower_bound));
    if dc.entry_paths_dropped > 0 {
        println!(
            "  entry points     {} declared entry path(s) did not resolve to a file in this tree",
            dc.entry_paths_dropped
        );
    }
    if dc.manifests_failed > 0 {
        println!(
            "  manifests        {} could not be read or parsed, so no candidate is tier a:",
            dc.manifests_failed
        );
        for f in dc.manifest_failures.iter().take(10) {
            let where_ = match f.line {
                Some(line) => format!("line {line}"),
                None => "no line reported".to_owned(),
            };
            println!("    {} ({where_}) — {}", f.manifest, f.reason);
        }
    }

    if dc.candidates.is_empty() {
        println!();
        measured_emptiness(h.derivation.complete, "dead-code candidates");
    } else {
        println!();
        for cand in dc.candidates.iter().take(60) {
            match &cand.tier {
                Some(tier) => println!("  tier {tier}   {}", cand.path),
                // `null` is not a tier and must not be shown as one.
                None => println!("  not classified in this answer   {}", cand.path),
            }
            println!("           {}", cand.reason);
        }
        if dc.candidates.len() > 60 {
            println!("  ... and {} more candidate(s)", dc.candidates.len() - 60);
        }
    }

    if !dc.excluded.is_empty() {
        println!();
        println!(
            "{}",
            excluded_header_line(dc.excluded.len(), dc.lower_bound)
        );
        for e in dc.excluded.iter().take(30) {
            println!("  {}  [{}]", e.path, e.rule);
            println!("           {}", e.reason);
        }
        if dc.excluded.len() > 30 {
            println!("  ... and {} more", dc.excluded.len() - 30);
        }
    }

    history_meta(h);
    dimensions(&h.dimensions);
    derivation(&h.derivation);
    notes(&h.notes);
    coverage(&h.coverage);
}

pub fn health_trend(h: &HealthResult) {
    if h.trend.is_none()
        && let Some(reason) = &h.history_unmeasured_reason
    {
        println!("{}", history_not_measured("trend", reason));
        history_unmeasured_tail(h);
        return;
    }
    let Some(t) = h.trend.as_ref() else {
        println!("The daemon answered the trend dimension with no trend field. That is a bug in");
        println!("engram rather than an empty result; please report it.");
        notes(&h.notes);
        coverage(&h.coverage);
        return;
    };

    println!(
        "Trend — {} bucket(s) of {} day(s), oldest first.",
        t.bucket_count, t.bucket_days
    );
    println!(
        "  commits          {} examined, against a cap of {}",
        t.commits_examined, t.commits_cap
    );

    if t.buckets.is_empty() {
        println!();
        measured_emptiness(h.derivation.complete, "buckets of history");
    } else {
        println!();
        println!("     starting  commits  fixes  files  bulk excluded");
        for b in &t.buckets {
            println!(
                "  {:>11}  {:>7}  {:>5}  {:>5}  {:>14}",
                ago_secs(b.starts_at),
                b.commits,
                b.fix_commits,
                b.files_touched,
                b.bulk_commits_excluded
            );
        }
    }

    history_meta(h);
    dimensions(&h.dimensions);
    derivation(&h.derivation);
    notes(&h.notes);
    coverage(&h.coverage);
}

/// What the graph says when its edge load reached the cap (H2), or `None` when it did not.
fn graph_cap_line(level: &str, truncated: bool, limit: u32) -> Option<String> {
    if !truncated {
        return None;
    }
    Some(if level == "symbol" {
        format!(
            "  import edges     importers looked up from the first {limit} edges into these \
             files (limit reached); later files may have more"
        )
    } else {
        format!(
            "  import edges     drawn from the first {limit} (limit reached); totals count all \
             of them"
        )
    })
}

/// What the graph says about edges it dropped because an endpoint left the tree, or `None`
/// when it dropped none.
fn graph_stale_line(dropped: u32) -> Option<String> {
    (dropped > 0).then(|| {
        format!("  stale edges      {dropped} dropped: an endpoint is no longer in the tree")
    })
}

pub fn graph_level(g: &GraphResult, invocation: &str) {
    println!("Knowledge graph — the {} level.", g.level);
    if let Some(focus) = &g.focus {
        match g.depth {
            Some(depth) => println!("  focus            {focus}, {depth} hop(s) out"),
            None => println!("  focus            {focus}"),
        }
    }
    println!(
        "  this page        {} node(s), {} edge(s)",
        g.totals.nodes_returned, g.totals.edges_returned
    );
    println!("{}", graph_totals_line(&g.totals));
    println!("  limit            {}", g.limit_applied);
    if let Some(line) = graph_cap_line(&g.level, g.edges_truncated, g.edge_limit_applied) {
        println!("{line}");
    }
    if let Some(line) = graph_stale_line(g.edges_dropped_stale) {
        println!("{line}");
    }

    if g.nodes.is_empty() {
        println!();
        match &g.derivation {
            Some(d) => measured_emptiness(d.complete, "nodes"),
            None => println!("No nodes at this level."),
        }
    } else {
        println!();
        println!("  degree  files  descendants  id");
        for n in g.nodes.iter().take(50) {
            println!(
                "  {:>6}  {:>5}  {:>11}  {}   ({})",
                n.degree, n.files_total, n.descendants_total, n.id, n.label
            );
        }
        if g.nodes.len() > 50 {
            println!("  ... and {} more on this page", g.nodes.len() - 50);
        }
        println!("  files and descendants are repository-wide, not page counts.");
    }

    if !g.edges.is_empty() {
        println!();
        println!("Edges — `contains` is structure; `imports` is an import statement naming the");
        println!("other end. Engram never sees a call site, so there are no call edges here:");
        for e in g.edges.iter().take(50) {
            let detail = match (&e.how, e.confidence) {
                (Some(how), Some(confidence)) => format!("  {how} {confidence}%"),
                (Some(how), None) => format!("  {how}"),
                (None, Some(confidence)) => format!("  {confidence}%"),
                (None, None) => String::new(),
            };
            let names = if e.kind == "imports" && !e.symbols_known {
                "  names unknown — a glob, namespace or package import".to_owned()
            } else if !e.symbols.is_empty() {
                format!(
                    "  names {}",
                    e.symbols
                        .iter()
                        .take(4)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else {
                String::new()
            };
            println!(
                "  {:<9} {} -> {}  x{}{detail}{names}",
                e.kind, e.from, e.to, e.weight
            );
        }
        if g.edges.len() > 50 {
            println!("  ... and {} more", g.edges.len() - 50);
        }
    }

    match &g.derivation {
        Some(d) => derivation(d),
        None => {
            println!();
            println!("This level reads no file content, so there is no derivation ledger: nothing");
            println!("was derived, which is the honest statement rather than a ledger of zeros.");
        }
    }
    notes(&g.notes);
    coverage(&g.coverage);
    continuation(invocation, g.next_cursor.as_deref());
}

// ---------------------------------------------------------------------------
// Sync to a central server
// ---------------------------------------------------------------------------

/// `engram sync status`.
pub fn sync_status(s: &engram_rpc::SyncStatusInfo) {
    if s.mode == "local" {
        println!("mode         local (nothing leaves this machine)");
        if let Some(url) = &s.server_url {
            println!("last server  {url} (signed out)");
        }
        println!();
        println!("Run `engram login <server-url>` to sync metadata of opted-in repositories.");
        return;
    }
    println!("mode         client");
    println!(
        "server       {}",
        s.server_url.as_deref().unwrap_or("(none recorded)")
    );
    println!(
        "signed in as {}{}",
        s.identity.as_deref().unwrap_or("?"),
        s.device_name
            .as_deref()
            .map(|d| format!(" (device {d})"))
            .unwrap_or_default()
    );
    let device = match (s.token_state.as_str(), s.last_error_class.as_deref()) {
        ("rejected", _) | (_, Some("device_rejected")) => "device rejected",
        ("ok", _) => "ok",
        (other, _) => other,
    };
    println!("device       {device}");
    println!("sync thread  {}", s.sync_thread);
    println!(
        "queued       {} event(s){}",
        s.pending,
        s.oldest_pending_age_secs
            .map(|a| {
                let age = i64::try_from(a).unwrap_or(0).saturating_mul(1_000_000);
                format!(", oldest {}", ago(engram_core::Micros::now().0 - age))
            })
            .unwrap_or_default()
    );
    if s.dead_letters > 0 {
        println!(
            "dead letters {} ({} in the last 7 days); see `engram sync dead-letters`",
            s.dead_letters, s.dead_letters_recent
        );
    }
    println!(
        "last push    {}",
        s.last_push_at.map_or_else(|| "never".to_owned(), ago)
    );
    if let Some(e) = &s.last_error {
        println!("last error   {e}");
    }
    println!();
    if s.repos.is_empty() {
        println!("No repository is opted in. Run `engram sync enable` in one.");
        return;
    }
    for r in &s.repos {
        sync_repo_line(r);
    }
}

fn sync_repo_line(r: &engram_rpc::SyncRepoInfo) {
    let state = match (r.enabled, r.server_state.as_str()) {
        (false, _) => "off".to_owned(),
        (true, "ok") => "on".to_owned(),
        (true, "disabled") => "on, but disabled by a server admin".to_owned(),
        (true, "forbidden") => "on, but forbidden by the committed engram.toml".to_owned(),
        (true, other) => other.to_owned(),
    };
    let prompts = if r.prompts_forced_out {
        "excluded (forced by engram.toml)".to_owned()
    } else if r.prompts == "exclude" {
        "excluded".to_owned()
    } else {
        "included, secrets redacted".to_owned()
    };
    println!("{}", r.display_name);
    if let Some(root) = &r.root {
        println!("  path       {root}");
    }
    println!("  sync       {state}");
    println!("  prompts    {prompts}");
    println!("  queued     {}", r.pending);
    if r.gap_count > 0 {
        println!(
            "  missing    at least {} event(s) were not queued (outbox full)",
            r.gap_count
        );
    }
}

/// `engram sync enable|disable|prompts`.
pub fn sync_repo(verb: &str, r: &engram_rpc::SyncRepoInfo) {
    println!("{verb} {}.", r.display_name);
    println!();
    sync_repo_line(r);
    if verb == "Sync enabled for" {
        println!();
        if r.prompts == "exclude" || r.prompts_forced_out {
            println!("Intent titles, prompt bodies and checkpoint labels are NOT sent.");
        } else {
            println!("Prompt text is sent as written, with secret-shaped tokens redacted. If an");
            println!("agent pastes code into a prompt, that text is sent too. To keep prompts on");
            println!("this machine: `engram sync prompts exclude`.");
        }
        println!("File contents, diffs and snapshot objects never leave this machine.");
    }
}

/// `engram sync dead-letters`.
pub fn dead_letters(rows: &[engram_rpc::DeadLetterInfo]) {
    if rows.is_empty() {
        println!("No dead letters.");
        return;
    }
    for d in rows {
        println!(
            "{:<12} {}  {:<20} {:<16} {}",
            d.kind,
            short(&d.subject_id),
            d.repo,
            d.reason.as_deref().unwrap_or("-"),
            d.dead_at.map_or_else(|| "-".to_owned(), ago)
        );
    }
    println!();
    println!("These events were refused for good and will not be retried.");
    println!("`engram sync dead-letters --clear` removes them from the outbox.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_ids_keep_the_characters_that_differ() {
        // ULIDs sort in creation order, so consecutive ids share a long prefix and differ at the
        // end. Truncating from the front would render them all identical.
        let a = "01M37H357AT4XQET7J0V9HTF96";
        let b = "01M37H357AT4XQET7J0V9HTF97";
        assert_ne!(short(a), short(b));
        assert_eq!(short(a).len(), 8);
        assert_eq!(short("tiny"), "tiny");
    }

    #[test]
    fn an_absent_number_never_renders_as_a_zero() {
        // The whole discipline of these three views in one assertion: `Some(0)` is a
        // measurement and `None` is not, so they cannot print the same glyph.
        assert_eq!(cell(Some(0)), "0");
        assert_eq!(cell(None), "—");
        assert_eq!(cell_u8(Some(0)), "0");
        assert_eq!(cell_u8(None), "—");
        assert_eq!(cell_rank(Some(0.0)), "0.0");
        assert_eq!(cell_rank(None), "—");
        assert!(NOT_MEASURED.contains("never zero"));
    }

    #[test]
    fn a_dimension_absent_for_unmeasured_history_is_neither_a_bug_nor_a_measurement() {
        for dimension in ["trend", "ownership"] {
            let said = history_not_measured(dimension, "no commits on HEAD");
            assert!(said.contains("not measured"), "{said}");
            assert!(
                said.contains("no commits on HEAD"),
                "the reason is named: {said}"
            );
            assert!(!said.contains("measurement"), "{said}");
            assert!(!said.contains("bug"), "{said}");
        }
        assert!(history_not_measured("trend", "x").contains("no weeks are shown"));
    }

    #[test]
    fn an_incomplete_count_says_it_is_a_lower_bound_on_its_own_line() {
        // G7: the lower-bound statement used to come after the counts, in the derivation block.
        // It now sits on the same line as each count built from an incomplete read.
        assert_eq!(
            symbols_count_line(3, false),
            "  declarations     3 on this page"
        );
        let partial = symbols_count_line(3, true);
        assert!(
            partial.contains("at least 3") && partial.contains("lower bound"),
            "{partial}"
        );

        let mut t = engram_rpc::GraphTotals {
            nodes_at_level: 7,
            edges_at_level: 9,
            nodes_returned: 7,
            edges_returned: 9,
            lower_bound: false,
        };
        assert!(!graph_totals_line(&t).contains("lower bound"));
        t.lower_bound = true;
        let line = graph_totals_line(&t);
        assert!(line.contains("at least 7 node(s), 9 edge(s)"), "{line}");
        assert!(line.contains("lower bound"), "{line}");

        let mut counts = std::collections::BTreeMap::new();
        counts.insert("a".to_owned(), 2);
        counts.insert("c".to_owned(), 1);
        counts.insert("unclassified".to_owned(), 3);
        assert_eq!(
            tier_counts_line(&counts, false),
            "  counted by tier  a: 2 · c: 1 · unclassified: 3"
        );
        let line = tier_counts_line(&counts, true);
        assert!(line.contains("a: at least 2"), "{line}");
        assert!(
            line.contains("c: 1 "),
            "c is decided without a read: {line}"
        );
        assert!(
            line.contains("unclassified: 3 "),
            "unclassified is exact: {line}"
        );
        assert!(line.contains("lower bound"), "{line}");

        // The entry-point exclusions are matched only against the files that were read, so on a
        // budget-stopped page their count is a lower bound too.
        assert_eq!(
            excluded_header_line(4, false),
            "Excluded as entry points (4):"
        );
        assert_eq!(
            excluded_header_line(4, true),
            format!("Excluded as entry points (at least 4 — {LOWER_BOUND}):")
        );
    }

    #[test]
    fn a_capped_or_stale_edge_load_is_stated_on_its_own_line() {
        // H2: the cap and the stale-edge drop are stated, never silent.
        assert_eq!(graph_cap_line("file", false, 20_000), None);
        assert_eq!(
            graph_cap_line("file", true, 20_000).as_deref(),
            Some(
                "  import edges     drawn from the first 20000 (limit reached); totals count \
                 all of them"
            )
        );
        assert_eq!(
            graph_cap_line("module", true, 20_000),
            graph_cap_line("file", true, 20_000),
            "every level that loads the global edge set says the same thing"
        );
        assert_eq!(
            graph_cap_line("symbol", true, 5_000).as_deref(),
            Some(
                "  import edges     importers looked up from the first 5000 edges into these \
                 files (limit reached); later files may have more"
            )
        );
        assert_eq!(graph_stale_line(0), None);
        assert_eq!(
            graph_stale_line(3).as_deref(),
            Some("  stale edges      3 dropped: an endpoint is no longer in the tree")
        );
    }

    #[test]
    fn a_cut_importer_lookup_never_reads_as_nobody_names_it() {
        let none = importer_cut_line(5_000, false);
        let some = importer_cut_line(5_000, true);
        assert!(
            none.contains("could not tell") && none.contains("5000"),
            "{none}"
        );
        assert!(
            some.contains("lower bound") && some.contains("5000"),
            "{some}"
        );
        assert!(!none.contains("no import statement"), "{none}");
    }

    #[test]
    fn an_emptiness_we_measured_does_not_read_like_one_we_ran_out_of_budget_for() {
        // The server half of this is
        // `views::health::empty_but_complete_and_empty_but_incomplete_are_two_different_statements`.
        // This is the renderer's half of the same obligation: zero rows twice, two sentences.
        let looked = emptiness(true, "dead-code candidates");
        let gave_up = emptiness(false, "dead-code candidates");
        assert_ne!(looked, gave_up);
        assert!(looked.contains("measurement"), "{looked}");
        assert!(!looked.contains("incomplete"), "{looked}");
        assert!(gave_up.contains("incomplete"), "{gave_up}");
        assert!(!gave_up.contains("measurement"), "{gave_up}");
    }

    #[test]
    fn a_continuation_line_quotes_what_a_shell_would_eat() {
        // `#` opens a comment, so an unquoted `sym:` id would lose its own name; the symbols
        // cursor carries a literal 0x1f, which is not even printable.
        assert_eq!(shell_arg("src/a.rs"), "src/a.rs");
        assert_eq!(shell_arg("sym:src/a.rs#work"), "'sym:src/a.rs#work'");
        assert_eq!(shell_arg("src/a.rs\u{1f}work"), "'src/a.rs\u{1f}work'");
        assert_eq!(shell_arg("a b"), "'a b'");
        assert_eq!(shell_arg("it's"), "'it'\\''s'");
        assert_eq!(shell_arg(""), "''");
    }

    #[test]
    fn git_seconds_and_engram_microseconds_are_not_the_same_clock() {
        // A trend bucket's `starts_at` is git author time in seconds. Handing it to `ago`
        // dates every bucket to 1970 and prints the same "20749d ago" on all twelve, which is
        // exactly what the first version of the trend renderer did.
        let now_secs = engram_core::Micros::now().0 / 1_000_000;
        assert_eq!(ago_secs(now_secs), "just now");
        assert_eq!(ago_secs(now_secs - 7 * 86_400), "7d ago");
        assert_ne!(ago_secs(now_secs), ago(now_secs));
        // And it cannot panic on a hostile value.
        let _ = ago_secs(i64::MAX);
        let _ = ago_secs(i64::MIN);
    }

    #[test]
    fn relative_time_reads_naturally() {
        let now = engram_core::Micros::now().0;
        assert_eq!(ago(now), "just now");
        assert_eq!(ago(now - 30_000_000), "30s ago");
        assert_eq!(ago(now - 600_000_000), "10m ago");
        assert_eq!(ago(now - 7_200_000_000), "2h ago");
        assert_eq!(ago(now - 172_800_000_000), "2d ago");
        // A clock that moved backwards must not print a negative age.
        assert_eq!(ago(now + 60_000_000), "just now");
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn short_path_keeps_enough_to_recognise_a_file() {
        assert_eq!(short_path("crates/engramd/src/engine.rs"), "src/engine.rs");
        assert_eq!(short_path("src/engine.rs"), "src/engine.rs");
        assert_eq!(short_path("engine.rs"), "engine.rs");
        assert_eq!(short_path(""), "");
        assert_eq!(short_path("/"), "/");
        assert_eq!(short_path("a/b/c/d.rs"), "c/d.rs");
    }

    #[test]
    fn short_path_is_safe_on_multi_byte_paths() {
        // Slicing a path by byte index panics on a character boundary if done carelessly, and
        // paths are arbitrary user text.
        assert_eq!(short_path("日本/語/file.rs"), "語/file.rs");
        assert_eq!(short_path("héllo/wörld.rs"), "héllo/wörld.rs");
    }
}

// ---- `engram run` ------------------------------------------------------------------------------

/// What the supervisor knows about a run when it prints the end block.
pub struct RunFacts<'a> {
    pub run_id: &'a str,
    /// Already redacted.
    pub label: &'a str,
    pub agent: &'a str,
    pub start_snapshot: &'a str,
    pub exit: engram_rpc::RunExit,
    pub duration: std::time::Duration,
    pub quiet: bool,
    pub json: bool,
}

/// The conventional short name of a signal number.
fn signal_name(signal: i32) -> String {
    match signal {
        1 => "HUP".into(),
        2 => "INT".into(),
        3 => "QUIT".into(),
        6 => "ABRT".into(),
        9 => "KILL".into(),
        11 => "SEGV".into(),
        13 => "PIPE".into(),
        14 => "ALRM".into(),
        15 => "TERM".into(),
        n => n.to_string(),
    }
}

fn run_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let whole = d.as_secs();
        format!("{}m {:02}s", whole / 60, whole % 60)
    }
}

/// How the command ended, in a few words.
fn run_outcome(exit: engram_rpc::RunExit) -> String {
    match exit {
        engram_rpc::RunExit::Exited { code } => format!("finished (exit {code})"),
        engram_rpc::RunExit::Signaled { signal } => {
            format!("killed by signal {signal} (SIG{})", signal_name(signal))
        }
        engram_rpc::RunExit::NotStarted => "did not start".into(),
    }
}

/// The block `engram run` prints on stderr after the command ends (design 4.11), or the same
/// facts as one JSON object under `--json`. Never contains an argument: the label is the
/// redacted one and the command is not named at all.
#[must_use]
pub fn run_end(f: &RunFacts<'_>, e: &engram_rpc::RunEnded) -> String {
    if f.json {
        return run_end_json(f, e);
    }
    let mut out = format!(
        "engram run: {} in {}\n",
        run_outcome(f.exit),
        run_duration(f.duration)
    );
    out.push_str(&format!(
        "  run       {}   label \"{}\"   agent {}\n",
        f.run_id, f.label, f.agent
    ));
    out.push_str(&format!(
        "  snapshots start {}  end {}\n",
        f.start_snapshot,
        e.end_snapshot.as_deref().unwrap_or("none")
    ));
    if e.end_snapshot.is_some() {
        if let Some(err) = &e.diff_error {
            out.push_str(&format!(
                "  changed   could not be summarised ({err}); `engram show {}` retries\n",
                f.run_id
            ));
        } else if e.overlap_pending.is_empty() {
            out.push_str(&format!(
                "  changed   {} path(s) between the two snapshots; {} would be restored \
                 automatically, {} contested\n",
                e.changed_paths, e.auto_paths, e.contested_paths
            ));
        } else {
            out.push_str(&format!(
                "  changed   {} path(s) between the two snapshots; contested paths unknown \
                 until run {} finishes\n",
                e.changed_paths,
                e.overlap_pending.join(", ")
            ));
        }
        for c in &e.contested_sample {
            out.push_str(&format!("  contested {} ({})\n", c.path, c.reason));
        }
        let shown = e.contested_sample.len() as u32;
        if e.contested_paths > shown {
            out.push_str(&format!(
                "            and {} more (see `engram show {}`)\n",
                e.contested_paths - shown,
                f.run_id
            ));
        }
    }
    if e.head_moved {
        out.push_str(
            "  note      HEAD moved during this run: files git rewrote are in the changed set.\n",
        );
    }
    if e.end_snapshot.is_some() && e.changed_paths > 0 {
        out.push_str(&format!(
            "  undo      engram restore --before {} --dry-run\n",
            f.run_id
        ));
    }
    if matches!(
        f.agent.to_lowercase().as_str(),
        "claude" | "claude-code" | "claude_code"
    ) {
        out.push_str(
            "  prompts   prompts the agent's session adapter has not ingested yet are not linked \
             to this run; `engram adapters` pulls them in now.\n",
        );
    }
    out.push_str(
        "  limits    attribution is by time window: Engram cannot tell which process wrote a \
         file, so\n            your own edits during the run are included; ignored files and \
         files the secret scan\n            refused are not captured; contested paths are \
         never restored automatically.",
    );
    out
}

fn run_end_json(f: &RunFacts<'_>, e: &engram_rpc::RunEnded) -> String {
    let (code, signal) = match f.exit {
        engram_rpc::RunExit::Exited { code } => (Some(code), None),
        engram_rpc::RunExit::Signaled { signal } => (None, Some(signal)),
        engram_rpc::RunExit::NotStarted => (None, None),
    };
    serde_json::json!({
        "run": {
            "id": f.run_id,
            "label": f.label,
            "agent": f.agent,
            "exit_code": code,
            "exit_signal": signal,
            "duration_ms": u64::try_from(f.duration.as_millis()).unwrap_or(u64::MAX),
            "start_snapshot": f.start_snapshot,
            "result": e,
        }
    })
    .to_string()
}

/// What to say when the run closed without an end snapshot (design 4.10 F9, F10).
#[must_use]
pub fn run_end_failure(end_error: &str) -> String {
    format!(
        "engram run: the run is closed, but the 'after' snapshot failed: {end_error}. \
         `restore --before` is unavailable for this run (it needs both snapshots); use `engram \
         snapshots` and `engram restore <snapshot> --paths …`."
    )
}

/// The run part of `engram show <run>` (design 5.7).
fn run_block(id: &str, start: Option<&str>, run: &engram_rpc::RunInfo) {
    println!();
    let how = match (run.exit_code, run.exit_signal) {
        (Some(code), _) => format!("{} (exit {code})", run.state),
        (_, Some(sig)) => format!("{} (signal {sig}, SIG{})", run.state, signal_name(sig)),
        _ => run.state.clone(),
    };
    println!("  run         {how}");
    println!(
        "  command     {} ({} word(s) including the command name; arguments are not stored{})",
        run.argv0,
        run.argc,
        if run.args_recorded {
            " unless recorded: `engram show <id> --args`"
        } else {
            ""
        }
    );
    println!(
        "  started in  {}",
        match run.cwd_rel.as_deref() {
            Some("") => "the repository root".to_owned(),
            Some(sub) => sub.to_owned(),
            None => "a directory outside the repository".to_owned(),
        }
    );
    println!(
        "  start       {}",
        start.map_or_else(
            || "no 'before' snapshot".to_owned(),
            |s| format!("snapshot {s}")
        )
    );
    println!(
        "  end         {}",
        match (&run.end_snapshot, run.end_exact) {
            (Some(s), true) => format!("snapshot {s}"),
            (Some(s), false) => format!(
                "snapshot {s} (approximate: the run's supervisor stopped reporting, so this is \
                 the nearest earlier snapshot)"
            ),
            (None, _) => "no 'after' snapshot, so `restore --before` is unavailable".to_owned(),
        }
    );
    if let Some(changed) = run.changed_paths {
        println!(
            "  changed     {changed} path(s); {} restorable automatically, {} contested, {} edited \
             in an editor",
            run.auto_paths, run.contested_total, run.editor_excluded_total
        );
    }
    if !run.overlap_pending.is_empty() {
        println!(
            "  pending     contested paths are unknown until run {} finishes",
            run.overlap_pending.join(", ")
        );
    }
    for c in run.contested.iter().take(50) {
        println!("  contested   {}  {}", c.path, c.reason);
    }
    if run.contested_total as usize > run.contested.len() {
        println!(
            "              ... and {} more",
            run.contested_total as usize - run.contested.len()
        );
    }
    for note in &run.notes {
        println!("  note        {note}");
    }
    if run.head_moved {
        println!(
            "  note        HEAD moved during this run: files git rewrote are in the changed set."
        );
    }
    if !run.linked_prompts.is_empty() {
        println!(
            "  prompts     {} linked by time window and agent family: {}",
            run.linked_prompts.len(),
            run.linked_prompts
                .iter()
                .map(|p| short(p))
                .collect::<Vec<_>>()
                .join(", ")
        );
        if run.state == "running" {
            println!("              (provisional: the run has not finished)");
        }
    }
    println!(
        "  snapshots   {} burst snapshot(s) taken between the two",
        run.snapshots_in_window
    );
    println!("  undo        engram restore --before {id} --dry-run");
    println!(
        "  limits      attribution is by time window; Engram cannot tell which process wrote a file."
    );
}

/// `engram show <run> --args`: the arguments stored with `--record-args`.
pub fn run_args(args: &[String]) {
    if args.is_empty() {
        println!("No arguments were recorded for this run.");
        println!("They are stored only when the run was started with `engram run --record-args`.");
        return;
    }
    println!(
        "{} recorded argument(s), after the secret scanner and the flag mask:",
        args.len()
    );
    for a in args {
        println!("  {a}");
    }
    println!();
    println!("Stored on this machine only; never synced. The scanner knows token prefixes, so a");
    println!(
        "secret in a positional argument or after a short flag such as -p is stored as typed."
    );
}
