//! Which records of a transcript the fork keeps (design 8.5).
//!
//! The kept conversation is the ancestors of the cut prompt's parent, found by walking
//! `parentUuid`, not a prefix of the file: a prefix would carry abandoned branches, sidechains and
//! mid-turn side records. Anything the walk cannot follow is a refusal; nothing is repaired or
//! guessed, because a dangling parent can silently lose history in Claude Code.
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;

use super::index::{Index, Item, Rec};
use super::printable;

/// Why a fork cannot be made from this transcript at this prompt.
#[derive(Debug, PartialEq, Eq)]
pub enum Refuse {
    /// The record is not a human prompt (and why).
    NotAPrompt(String),
    FirstPrompt,
    NoSession,
    Broken(String),
    Sidechain,
    MixedSessions,
    Cycle,
    DuplicateUuid(String),
    DanglingToolSource(String),
    Unanswered,
}

impl std::fmt::Display for Refuse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const FORMAT: &str = "the transcript format is not specified by Anthropic and this file does not match what Engram understands";
        match self {
            Self::NotAPrompt(why) => write!(f, "this record is not a human prompt Engram can cut before: {why}"),
            Self::FirstPrompt => f.write_str(
                "this is the first prompt of the session; there is nothing earlier to keep",
            ),
            Self::NoSession => write!(f, "{FORMAT}: the prompt record carries no sessionId"),
            Self::Broken(uuid) => write!(f, "{FORMAT}: the conversation chain is broken at {}", printable(uuid)),
            Self::Sidechain => write!(f, "{FORMAT}: a sidechain record is on the conversation chain"),
            Self::MixedSessions => write!(f, "{FORMAT}: this file mixes sessions"),
            Self::Cycle => write!(f, "{FORMAT}: the conversation chain loops"),
            Self::DuplicateUuid(uuid) => write!(f, "{FORMAT}: the record id {} appears more than once on the chain", printable(uuid)),
            Self::DanglingToolSource(uuid) => write!(f, "{FORMAT}: a tool result points at {}, which is not kept", printable(uuid)),
            Self::Unanswered => f.write_str(
                "the conversation at this point ends in a tool call that has no result (a message sent while the agent was working). Pick another prompt",
            ),
        }
    }
}

/// What was kept and dropped, by reason. Counts only: never text.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub chain: u64,
    pub file_history: u64,
    pub summary: u64,
    pub after_cut: u64,
    pub other_branch: u64,
    pub metadata: u64,
    pub unreferenced: u64,
    pub bad: u64,
    /// Records of a type Engram does not know, by type name (a format identifier).
    pub unknown: BTreeMap<String, u64>,
}

impl Counts {
    pub fn kept(&self) -> u64 {
        self.chain + self.file_history + self.summary
    }

    pub fn dropped(&self) -> u64 {
        self.after_cut
            + self.other_branch
            + self.metadata
            + self.unreferenced
            + self.bad
            + self.unknown.values().sum::<u64>()
    }
}

#[derive(Debug)]
pub struct Selection {
    /// Entry numbers to copy, in file order.
    pub keep: Vec<usize>,
    pub counts: Counts,
    /// A kept record's `logicalParentUuid` points outside the kept set (a compaction boundary).
    pub compaction_boundary: bool,
    pub old_session: String,
}

const METADATA: [&str; 4] = ["ai-title", "queue-operation", "pr-link", "progress"];

/// Whether the record at the cut is a prompt a fork can be made before, with the reason if not.
pub fn check_cut(rec: &Rec) -> Result<(), Refuse> {
    if rec.kind != "user" {
        return Err(Refuse::NotAPrompt(format!("its type is {:?}", rec.kind)));
    }
    if !rec.text_content {
        return Err(Refuse::NotAPrompt(
            "its content is not plain text (a tool result, not a prompt)".into(),
        ));
    }
    if rec.meta {
        return Err(Refuse::NotAPrompt("it is a meta record".into()));
    }
    if rec.sidechain {
        return Err(Refuse::NotAPrompt(
            "it belongs to a subagent (sidechain)".into(),
        ));
    }
    if rec.session.is_none() {
        return Err(Refuse::NoSession);
    }
    if rec.parent.is_none() {
        return Err(Refuse::FirstPrompt);
    }
    Ok(())
}

/// Decide, for every line of `index`, whether it is kept, for a fork that ends just before the
/// record at entry `cut`.
pub fn select(index: &Index, cut: usize) -> Result<Selection, Refuse> {
    let cut_rec = index.entries[cut].rec().expect("the cut entry is a record");
    check_cut(cut_rec)?;
    let old_session = cut_rec.session.clone().expect("checked above");

    let mut by_uuid: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, e) in index.entries.iter().enumerate() {
        if let Some(u) = e.rec().and_then(|r| r.uuid.as_deref()) {
            by_uuid.entry(u).or_default().push(i);
        }
    }

    // The ancestors of the cut prompt's parent.
    let mut chain: HashSet<usize> = HashSet::new();
    let mut chain_uuids: HashSet<&str> = HashSet::new();
    let mut cur = cut_rec.parent.as_deref();
    while let Some(uuid) = cur {
        let at = match by_uuid.get(uuid).map(Vec::as_slice) {
            None | Some([]) => return Err(Refuse::Broken(uuid.to_owned())),
            Some([one]) => *one,
            Some(_) => return Err(Refuse::DuplicateUuid(uuid.to_owned())),
        };
        if !chain.insert(at) {
            return Err(Refuse::Cycle);
        }
        if chain.len() > index.entries.len() {
            return Err(Refuse::Cycle);
        }
        let rec = index.entries[at].rec().expect("indexed by uuid");
        if rec.sidechain {
            return Err(Refuse::Sidechain);
        }
        if rec.session.as_deref().is_some_and(|s| s != old_session) {
            return Err(Refuse::MixedSessions);
        }
        chain_uuids.insert(uuid);
        cur = rec.parent.as_deref();
    }

    let mut counts = Counts::default();
    let mut keep = Vec::new();
    for (i, e) in index.entries.iter().enumerate() {
        let rec = match &e.item {
            Item::Rec(r) => r,
            Item::Bad | Item::Oversize | Item::Blank => {
                counts.bad += 1;
                continue;
            }
        };
        let referenced =
            |id: &Option<String>| id.as_deref().is_none_or(|m| chain_uuids.contains(m));
        if chain.contains(&i) {
            counts.chain += 1;
            keep.push(i);
        } else if rec.kind == "file-history-snapshot" {
            if referenced(&rec.message_id) && referenced(&rec.snapshot_message_id) {
                counts.file_history += 1;
                keep.push(i);
            } else {
                counts.unreferenced += 1;
            }
        } else if rec.kind == "summary" {
            if !rec.leaf_uuids.is_empty()
                && rec
                    .leaf_uuids
                    .iter()
                    .all(|l| chain_uuids.contains(l.as_str()))
            {
                counts.summary += 1;
                keep.push(i);
            } else {
                counts.unreferenced += 1;
            }
        } else if rec.uuid.is_some() {
            if i >= cut {
                counts.after_cut += 1;
            } else {
                counts.other_branch += 1;
            }
        } else if METADATA.contains(&rec.kind.as_str()) {
            counts.metadata += 1;
        } else {
            *counts.unknown.entry(rec.kind.clone()).or_default() += 1;
        }
    }

    // Checks on the kept set: each a refusal, no repair.
    let mut compaction_boundary = false;
    let mut uses: HashSet<&str> = HashSet::new();
    let mut results: HashSet<&str> = HashSet::new();
    for &i in &keep {
        let rec = index.entries[i].rec().expect("kept entries are records");
        if rec.sidechain {
            return Err(Refuse::Sidechain);
        }
        if let Some(src) = rec.source_tool_assistant.as_deref()
            && !chain_uuids.contains(src)
        {
            return Err(Refuse::DanglingToolSource(src.to_owned()));
        }
        if let Some(l) = rec.logical_parent.as_deref()
            && !chain_uuids.contains(l)
        {
            compaction_boundary = true;
        }
        uses.extend(rec.tool_uses.iter().map(String::as_str));
        results.extend(rec.tool_results.iter().map(String::as_str));
    }
    if uses != results {
        return Err(Refuse::Unanswered);
    }
    Ok(Selection {
        keep,
        counts,
        compaction_boundary,
        old_session,
    })
}

#[cfg(test)]
mod tests {
    use super::super::index::{MAX_LINE, index};
    use super::super::testkit::{Fx, SESSION, simple};
    use super::*;

    fn idx(f: &Fx) -> Index {
        let b = f.bytes();
        index(b.as_slice(), b.len() as u64, MAX_LINE).unwrap()
    }

    fn at(i: &Index, uuid: &str) -> usize {
        i.entries
            .iter()
            .position(|e| e.rec().and_then(|r| r.uuid.as_deref()) == Some(uuid))
            .unwrap_or_else(|| panic!("{uuid} not indexed"))
    }

    fn kept_uuids(i: &Index, s: &Selection) -> Vec<String> {
        s.keep
            .iter()
            .filter_map(|&k| i.entries[k].rec().and_then(|r| r.uuid.clone()))
            .collect()
    }

    #[test]
    fn a_cut_at_the_second_prompt_keeps_the_first_turn_and_its_snapshot() {
        let f = simple("/repo");
        let i = idx(&f);
        let s = select(&i, at(&i, "FIXTURE-u2")).unwrap();
        assert_eq!(kept_uuids(&i, &s), ["FIXTURE-u1", "FIXTURE-a1"]);
        // The snapshot for u1 is kept; the ones for u2 and u3 are not.
        assert_eq!(s.counts.file_history, 1);
        assert_eq!(s.counts.chain, 2);
        assert_eq!(s.counts.unreferenced, 2);
        assert_eq!(s.counts.after_cut, 4);
        assert_eq!(s.counts.other_branch, 0);
        assert_eq!(s.old_session, SESSION);
        assert!(!s.compaction_boundary);
        assert_eq!(s.counts.kept() + s.counts.dropped(), i.entries.len() as u64);
    }

    #[test]
    fn the_cut_prompt_is_never_kept() {
        let f = simple("/repo");
        let i = idx(&f);
        for p in ["FIXTURE-u2", "FIXTURE-u3"] {
            let s = select(&i, at(&i, p)).unwrap();
            assert!(!kept_uuids(&i, &s).iter().any(|u| u == p));
        }
    }

    #[test]
    fn the_first_prompt_has_nothing_before_it() {
        let f = simple("/repo");
        let i = idx(&f);
        assert_eq!(
            select(&i, at(&i, "FIXTURE-u1")).unwrap_err(),
            Refuse::FirstPrompt
        );
    }

    #[test]
    fn tool_pairs_inside_the_kept_chain_are_fine() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE t", &["FIXTURE-t1"])
            .result("FIXTURE-r1", "FIXTURE-a1", "FIXTURE-t1")
            .assistant("FIXTURE-a2", "FIXTURE-r1", "FIXTURE done", &[])
            .user("FIXTURE-u2", Some("FIXTURE-a2"), "FIXTURE two");
        let i = idx(&f);
        let s = select(&i, at(&i, "FIXTURE-u2")).unwrap();
        assert_eq!(s.counts.chain, 4);
    }

    #[test]
    fn parallel_tool_calls_answered_in_the_chain_are_fine() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE t", &["FIXTURE-t1", "FIXTURE-t2"])
            .raw(
                r#"{"parentUuid":"FIXTURE-a1","isSidechain":false,"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"FIXTURE-t1"},{"type":"tool_result","tool_use_id":"FIXTURE-t2"}]},"uuid":"FIXTURE-r1","sourceToolAssistantUUID":"FIXTURE-a1","sessionId":"11111111-2222-3333-4444-555555555555"}"#,
            )
            .assistant("FIXTURE-a2", "FIXTURE-r1", "FIXTURE done", &[])
            .user("FIXTURE-u2", Some("FIXTURE-a2"), "FIXTURE two");
        let i = idx(&f);
        assert!(select(&i, at(&i, "FIXTURE-u2")).is_ok());
    }

    #[test]
    fn a_tool_call_without_a_result_is_refused() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE t", &["FIXTURE-t1"])
            .user(
                "FIXTURE-u2",
                Some("FIXTURE-a1"),
                "FIXTURE sent while it worked",
            );
        let i = idx(&f);
        assert_eq!(
            select(&i, at(&i, "FIXTURE-u2")).unwrap_err(),
            Refuse::Unanswered
        );
    }

    #[test]
    fn a_result_on_a_sibling_branch_leaves_the_call_unanswered() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .assistant(
                "FIXTURE-a1",
                "FIXTURE-u1",
                "FIXTURE t",
                &["FIXTURE-t1", "FIXTURE-t2"],
            )
            .result("FIXTURE-r1", "FIXTURE-a1", "FIXTURE-t1")
            .result("FIXTURE-r2", "FIXTURE-a1", "FIXTURE-t2")
            .assistant("FIXTURE-a2", "FIXTURE-r1", "FIXTURE done", &[])
            .user("FIXTURE-u2", Some("FIXTURE-a2"), "FIXTURE two");
        let i = idx(&f);
        assert_eq!(
            select(&i, at(&i, "FIXTURE-u2")).unwrap_err(),
            Refuse::Unanswered
        );
    }

    #[test]
    fn an_abandoned_branch_is_dropped_not_carried() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE x", &[])
            .user("FIXTURE-dead", Some("FIXTURE-a1"), "FIXTURE abandoned")
            .assistant(
                "FIXTURE-dead-a",
                "FIXTURE-dead",
                "FIXTURE abandoned reply",
                &[],
            )
            .user("FIXTURE-u2", Some("FIXTURE-a1"), "FIXTURE took another way");
        let i = idx(&f);
        let s = select(&i, at(&i, "FIXTURE-u2")).unwrap();
        assert_eq!(kept_uuids(&i, &s), ["FIXTURE-u1", "FIXTURE-a1"]);
        assert_eq!(s.counts.other_branch, 2);
        assert_eq!(s.counts.after_cut, 1, "the cut prompt itself");
    }

    #[test]
    fn a_sidechain_cut_or_chain_record_is_refused() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .raw(r#"{"parentUuid":"FIXTURE-u1","isSidechain":true,"type":"assistant","message":{"content":[]},"uuid":"FIXTURE-side","sessionId":"11111111-2222-3333-4444-555555555555"}"#)
            .user("FIXTURE-u2", Some("FIXTURE-side"), "FIXTURE two");
        let i = idx(&f);
        assert_eq!(
            select(&i, at(&i, "FIXTURE-u2")).unwrap_err(),
            Refuse::Sidechain
        );
        let mut g = Fx::new("/repo");
        g.user("FIXTURE-u1", None, "FIXTURE one")
            .raw(r#"{"parentUuid":"FIXTURE-u1","isSidechain":true,"type":"user","message":{"content":"FIXTURE sub"},"uuid":"FIXTURE-sp","cwd":"/repo","sessionId":"11111111-2222-3333-4444-555555555555"}"#);
        let j = idx(&g);
        assert!(matches!(
            select(&j, at(&j, "FIXTURE-sp")).unwrap_err(),
            Refuse::NotAPrompt(_)
        ));
    }

    #[test]
    fn a_dangling_parent_is_refused() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .assistant("FIXTURE-a1", "FIXTURE-gone", "FIXTURE x", &[])
            .user("FIXTURE-u2", Some("FIXTURE-a1"), "FIXTURE two");
        let i = idx(&f);
        assert_eq!(
            select(&i, at(&i, "FIXTURE-u2")).unwrap_err(),
            Refuse::Broken("FIXTURE-gone".into())
        );
    }

    #[test]
    fn a_cycle_is_refused() {
        let mut f = Fx::new("/repo");
        f.assistant("FIXTURE-a1", "FIXTURE-a2", "FIXTURE x", &[])
            .assistant("FIXTURE-a2", "FIXTURE-a1", "FIXTURE y", &[])
            .user("FIXTURE-u2", Some("FIXTURE-a1"), "FIXTURE two");
        let i = idx(&f);
        assert_eq!(select(&i, at(&i, "FIXTURE-u2")).unwrap_err(), Refuse::Cycle);
    }

    #[test]
    fn a_duplicate_uuid_on_the_chain_is_refused() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE x", &[])
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE copy", &[])
            .user("FIXTURE-u2", Some("FIXTURE-a1"), "FIXTURE two");
        let i = idx(&f);
        assert_eq!(
            select(&i, at(&i, "FIXTURE-u2")).unwrap_err(),
            Refuse::DuplicateUuid("FIXTURE-a1".into())
        );
    }

    #[test]
    fn a_chain_record_of_another_session_is_refused() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one");
        f.raw(r#"{"parentUuid":"FIXTURE-u1","isSidechain":false,"type":"assistant","message":{"content":[]},"uuid":"FIXTURE-a1","sessionId":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"}"#);
        f.user("FIXTURE-u2", Some("FIXTURE-a1"), "FIXTURE two");
        let i = idx(&f);
        assert_eq!(
            select(&i, at(&i, "FIXTURE-u2")).unwrap_err(),
            Refuse::MixedSessions
        );
    }

    #[test]
    fn a_tool_result_record_or_a_meta_record_is_not_a_cut_target() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE t", &["FIXTURE-t1"])
            .result("FIXTURE-r1", "FIXTURE-a1", "FIXTURE-t1");
        f.raw(r#"{"parentUuid":"FIXTURE-r1","isSidechain":false,"isMeta":true,"type":"user","message":{"content":"FIXTURE meta"},"uuid":"FIXTURE-m","cwd":"/repo","sessionId":"11111111-2222-3333-4444-555555555555"}"#);
        let i = idx(&f);
        let r = select(&i, at(&i, "FIXTURE-r1")).unwrap_err();
        assert!(
            matches!(r, Refuse::NotAPrompt(ref w) if w.contains("tool result")),
            "{r}"
        );
        let m = select(&i, at(&i, "FIXTURE-m")).unwrap_err();
        assert!(
            matches!(m, Refuse::NotAPrompt(ref w) if w.contains("meta")),
            "{m}"
        );
        let a = select(&i, at(&i, "FIXTURE-a1")).unwrap_err();
        assert!(matches!(a, Refuse::NotAPrompt(_)));
    }

    #[test]
    fn a_prompt_without_a_session_id_is_refused() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one");
        f.raw(r#"{"parentUuid":"FIXTURE-u1","type":"user","message":{"content":"FIXTURE two"},"uuid":"FIXTURE-u2","cwd":"/repo"}"#);
        let i = idx(&f);
        assert_eq!(
            select(&i, at(&i, "FIXTURE-u2")).unwrap_err(),
            Refuse::NoSession
        );
    }

    #[test]
    fn snapshots_and_summaries_follow_what_they_reference() {
        let mut f = Fx::new("/repo");
        f.snapshot("FIXTURE-u1");
        f.user("FIXTURE-u1", None, "FIXTURE one")
            .assistant("FIXTURE-a1", "FIXTURE-u1", "FIXTURE x", &[])
            .summary(&["FIXTURE-a1"])
            .summary(&["FIXTURE-a1", "FIXTURE-later"])
            .summary(&[])
            .raw(r#"{"type":"file-history-snapshot","snapshot":{}}"#)
            .snapshot("FIXTURE-later");
        f.user("FIXTURE-u2", Some("FIXTURE-a1"), "FIXTURE two")
            .assistant("FIXTURE-later", "FIXTURE-u2", "FIXTURE y", &[]);
        let i = idx(&f);
        let s = select(&i, at(&i, "FIXTURE-u2")).unwrap();
        assert_eq!(s.counts.summary, 1);
        // The snapshot of u1 and the one that names nothing are kept; the one of a later record is not.
        assert_eq!(s.counts.file_history, 2);
        assert_eq!(s.counts.unreferenced, 3);
    }

    #[test]
    fn metadata_unknown_and_bad_lines_are_dropped_and_counted() {
        let mut f = simple("/repo");
        f.title();
        f.raw(r#"{"type":"queue-operation","operation":"enqueue","sessionId":"x"}"#);
        f.raw(r#"{"type":"FIXTURE-mystery","x":1}"#);
        f.raw("this is not json");
        let i = idx(&f);
        let s = select(&i, at(&i, "FIXTURE-u2")).unwrap();
        assert_eq!(s.counts.metadata, 2);
        assert_eq!(s.counts.unknown.get("FIXTURE-mystery"), Some(&1));
        assert_eq!(s.counts.bad, 1);
    }

    #[test]
    fn a_compaction_boundary_is_reported_not_refused() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one");
        f.raw(r#"{"parentUuid":null,"logicalParentUuid":"FIXTURE-before-compaction","isSidechain":false,"type":"system","subtype":"compact_boundary","uuid":"FIXTURE-c","sessionId":"11111111-2222-3333-4444-555555555555"}"#);
        f.user("FIXTURE-u2", Some("FIXTURE-c"), "FIXTURE after compaction");
        let i = idx(&f);
        let s = select(&i, at(&i, "FIXTURE-u2")).unwrap();
        assert!(s.compaction_boundary);
        assert_eq!(kept_uuids(&i, &s), ["FIXTURE-c"]);
    }

    #[test]
    fn a_tool_result_pointing_outside_the_kept_set_is_refused() {
        let mut f = Fx::new("/repo");
        f.user("FIXTURE-u1", None, "FIXTURE one");
        f.raw(r#"{"parentUuid":"FIXTURE-u1","isSidechain":false,"type":"user","message":{"content":"FIXTURE x"},"uuid":"FIXTURE-w","sourceToolAssistantUUID":"FIXTURE-nowhere","sessionId":"11111111-2222-3333-4444-555555555555"}"#);
        f.user("FIXTURE-u2", Some("FIXTURE-w"), "FIXTURE two");
        let i = idx(&f);
        assert_eq!(
            select(&i, at(&i, "FIXTURE-u2")).unwrap_err(),
            Refuse::DanglingToolSource("FIXTURE-nowhere".into())
        );
    }

    #[test]
    fn every_refusal_says_what_it_is_and_none_prints_text() {
        for r in [
            Refuse::FirstPrompt,
            Refuse::NoSession,
            Refuse::Broken("FIXTURE-x".into()),
            Refuse::Sidechain,
            Refuse::MixedSessions,
            Refuse::Cycle,
            Refuse::DuplicateUuid("FIXTURE-x".into()),
            Refuse::DanglingToolSource("FIXTURE-x".into()),
            Refuse::Unanswered,
            Refuse::NotAPrompt("because".into()),
        ] {
            let m = r.to_string();
            assert!(m.len() > 20, "{m}");
        }
    }
}
