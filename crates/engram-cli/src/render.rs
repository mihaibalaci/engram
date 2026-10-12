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
    AdapterResult, BlastResult, Coupled, DiffResult, DoctorResult, GcResult, IntentDetail,
    IntentPage, NoticeList, PlanResult, PolicyResult, RepoInfo, RestoreResult, SnapshotInfo,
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
    if !d.paths.is_empty() {
        println!();
        println!("  {} file(s):", d.paths.len());
        for p in d.paths.iter().take(50) {
            // The one signal distinguishing a human edit from an agent's, shown because a
            // developer looking at a mixed session wants to know which files were theirs.
            let by = if p.origin == "editor_save" {
                " (your edit)"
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
        "{} file(s) outside this restore usually change along with the ones inside it,",
        notable.len()
    );
    println!("so reverting only part of the set may leave them inconsistent:");
    for c in notable.iter().take(10) {
        println!(
            "  {:<6} {}  (together in {} of its {} edit bursts)",
            c.risk, c.path, c.support, c.own_bursts
        );
    }
    if notable.len() > 10 {
        println!("  ... and {} more", notable.len() - 10);
    }
    println!();
    println!("This is history, not static analysis: these files were written together, which");
    println!("does not prove one depends on the other. Add them with --paths if they should go");
    println!("back too.");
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
        if b.bursts_considered == 0 {
            // The distinction matters: "no coupling" is a finding, "no evidence" is not.
            println!("No usable history yet. Co-change needs edit bursts of a workable size,");
            if b.bursts_ignored_as_bulk > 0 {
                println!(
                    "and all {} recorded burst(s) touched too many files at once to imply",
                    b.bursts_ignored_as_bulk
                );
                println!("any coupling — a formatter or codegen run looks like that.");
            } else {
                println!("and none have been recorded for these paths yet.");
            }
        } else {
            println!(
                "Nothing else moves with these files, across {} edit burst(s).",
                b.bursts_considered
            );
        }
        return;
    }

    println!("Files that historically change alongside it:");
    println!();
    for n in &b.neighbours {
        println!(
            "  {:<6} {:<48} {}%  ({} of {} bursts)",
            n.risk, n.path, n.confidence, n.support, n.own_bursts
        );
    }
    println!();
    println!(
        "From {} edit burst(s); {} ignored as bulk edits.",
        b.bursts_considered, b.bursts_ignored_as_bulk
    );
    println!();
    println!("Correlation from your own edit history, not static analysis. A high percentage");
    println!("means that file rarely changes without these — not that it imports them.");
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
        println!("{} ref(s) could not be deleted and were left alone:", g.failures.len());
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
    if p.ops == 0 {
        println!("Nothing to restore: the working tree already matches that snapshot.");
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
    warn_omissions(&p.omissions);
    warn_coupled(&p.coupled);
    println!();
    println!("Your branch, HEAD and staged changes are not touched. This is undoable.");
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
