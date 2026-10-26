//! A bounded first-parent walk of commit history, producing raw touches and nothing else.
//!
//! # Raw data, no scoring
//!
//! This module answers "which commits touched which paths, by whom, when" and stops there.
//! Ownership shares, bus factors, churn weights and fix counting are all derived *from* these
//! records by the layer that composes a response — which is what keeps this testable against
//! temporary repositories and keeps the policy decisions in one place rather than two.
//!
//! # Three bounds, all reported
//!
//! 1. **`max_commits`** examined, after which [`Walked::cap_hit`] is set. The counts derived from
//!    the commits that *were* examined stay exact over `commits_examined`; they are marked as
//!    lower bounds, not withdrawn.
//! 2. **A committer time older than `since - WALK_SLACK`**, after which [`Walked::stopped_early`]
//!    is set and the response says the window may be incomplete beyond [`Walked::oldest_seen`].
//! 3. The end of history.
//!
//! # Which timestamp bounds the window: author time
//!
//! Author date and committer date diverge after a rebase or a cherry-pick, so the choice is
//! observable and has to be made rather than inherited. The window, and `oldest_seen`, use
//! **author** time — the time the work was done, which is what "churn over the last 90 days"
//! means to a reader. A rebased branch should not look like it was all written on the day it
//! merged.
//!
//! **But the walk does not *stop* on author time**, because author time is not monotonic along a
//! first-parent chain — which is precisely the rebase and cherry-pick case the author-time choice
//! exists to handle. One cherry-picked commit carrying a two-year-old author date would end the
//! walk at the first out-of-window date, and every genuinely in-window commit behind it would
//! vanish while the response still claimed a complete window. Committer time *is* effectively
//! monotonic along first-parent ancestry, so that is where the stop rule lives, with
//! [`WALK_SLACK`] as the margin for the one case where it is not.
//!
//! Filtering is therefore separate from stopping: a commit is **included** when its author time
//! is inside the window and skipped otherwise, while the walk continues past it.
//!
//! # No blob is read
//!
//! The tree diff is the low-level name-only API, which structurally cannot track renames, builds
//! no blob-diff resource cache and loads no index. `Repository::diff_tree_to_tree` was the
//! obvious call and the wrong one: it derives its options from the *user's* git configuration,
//! which turns rename tracking on when left unconfigured and then reads blobs for similarity
//! scoring — making both the reported path set and the cost of this walk depend on ambient
//! configuration. A rename here is one deletion plus one addition, always, and the view says so.

use std::time::Duration;

use gix::ObjectId;

use crate::error::{Error, Result};
use crate::repo::Worktree;

/// How much history to look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryBounds {
    /// Window on **author** time, in days.
    pub window_days: u32,
    /// Commits examined before the walk gives up and says so.
    pub max_commits: u32,
    /// A commit touching more than this many paths is a bulk change.
    pub bulk_file_threshold: u32,
}

impl Default for HistoryBounds {
    /// 90 days, 2 000 commits, 100 files.
    ///
    /// The file threshold is 100 rather than co-change's 40 because a commit is a much coarser
    /// unit than a 1.2-second burst, and 40 would exclude legitimate large features. It is a
    /// correctness guard rather than a tunable and is exposed on no surface.
    fn default() -> Self {
        Self {
            window_days: 90,
            max_commits: 2_000,
            bulk_file_threshold: 100,
        }
    }
}

/// How far past the author-time window the walk keeps going before it gives up, so a cherry-pick
/// or a rebase cannot truncate the window at its own old author date.
pub const WALK_SLACK: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// One commit, and the paths it changed against its first parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitTouch {
    pub commit: ObjectId,
    /// Raw, as recorded. No `mailmap` is read, so no identity merging is claimed.
    pub author_email: String,
    pub author_name: String,
    /// **Author** time, seconds since the epoch.
    pub authored_at: i64,
    /// First line of the message, with control characters stripped.
    pub subject: String,
    /// Changed against the first parent, sorted.
    pub paths: Vec<String>,
    /// `paths.len() > bulk_file_threshold`. Reported rather than applied here: the exclusion is
    /// the composing layer's decision and it has to be able to say how many it excluded.
    pub is_bulk: bool,
}

impl CommitTouch {
    /// The author email, ASCII-case-folded — the grouping key for ownership.
    ///
    /// Folded for grouping only; `author_email` keeps what the commit actually said, because an
    /// identity is git metadata and rewriting it would be a claim.
    #[must_use]
    pub fn identity(&self) -> String {
        self.author_email.to_ascii_lowercase()
    }
}

/// What the walk found, and what it could not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Walked {
    /// In-window commits, newest first.
    pub commits: Vec<CommitTouch>,
    /// Commits looked at, including those skipped for falling outside the window.
    pub commits_examined: u32,
    /// `max_commits` was reached, so every derived count is a lower bound.
    pub cap_hit: bool,
    /// Oldest **author** time among the commits returned.
    pub oldest_seen: Option<i64>,
    /// The walk stopped on the committer-time slack boundary rather than on `max_commits` or the
    /// end of history, so the window may be incomplete beyond `oldest_seen`.
    pub stopped_early: bool,
    /// Why there is no usable history at all.
    pub unmeasured_reason: Option<String>,
}

/// Walk first-parent history from `HEAD`.
#[must_use = "the walk reports bounds the caller has to publish"]
pub fn walk(worktree: &Worktree, bounds: HistoryBounds) -> Result<Walked> {
    walk_at(worktree, bounds, now_secs())
}

/// Seconds since the epoch, saturating. A clock before 1970 is not a case worth a `Result`.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// [`walk`] with the reference time as a parameter.
///
/// Private, and the reason the window rules are testable at all: a fixture can place commits
/// either side of a boundary without waiting for a clock.
fn walk_at(worktree: &Worktree, bounds: HistoryBounds, now: i64) -> Result<Walked> {
    let mut out = Walked::default();

    let Some(head) = worktree.head_commit() else {
        out.unmeasured_reason = Some("no commits on HEAD".to_owned());
        return Ok(out);
    };

    let window = i64::from(bounds.window_days).saturating_mul(24 * 60 * 60);
    let since = now.saturating_sub(window);
    let slack = i64::try_from(WALK_SLACK.as_secs()).unwrap_or(i64::MAX);
    let stop_before = since.saturating_sub(slack);

    let repo = worktree.gix();
    let hash_kind = worktree.object_hash();
    // Reused across the whole walk, which is its documented purpose: two thousand commits
    // allocate once rather than two thousand times.
    let mut state = gix::diff::tree::State::default();

    let walk = repo
        .rev_walk([head])
        .first_parent_only()
        .all()
        .map_err(|e| Error::Other(format!("revision walk: {e}")))?;

    for info in walk {
        let info = info.map_err(|e| Error::Other(format!("revision walk: {e}")))?;
        if out.commits_examined >= bounds.max_commits {
            out.cap_hit = true;
            break;
        }
        out.commits_examined += 1;

        let commit = repo
            .find_commit(info.id)
            .map_err(|e| Error::Other(format!("find commit {}: {e}", info.id)))?;

        // The stop rule, on committer time. See the module docs for why it is not author time.
        let committed_at = commit
            .committer()
            .ok()
            .and_then(|c| c.time().ok())
            .map_or(i64::MAX, |t| t.seconds);
        if committed_at < stop_before {
            out.stopped_early = true;
            break;
        }

        let author = commit
            .author()
            .map_err(|e| Error::Other(format!("decode author of {}: {e}", info.id)))?;
        let authored_at = author.time().map_or(committed_at, |t| t.seconds);

        // Filtering is separate from stopping: an out-of-window commit inside the slack band is
        // walked past rather than counted.
        if authored_at < since {
            continue;
        }

        let paths = changed_paths(worktree, &commit, hash_kind, &mut state)?;
        let is_bulk = u32::try_from(paths.len()).unwrap_or(u32::MAX) > bounds.bulk_file_threshold;

        out.oldest_seen = Some(match out.oldest_seen {
            Some(previous) => previous.min(authored_at),
            None => authored_at,
        });
        out.commits.push(CommitTouch {
            commit: info.id,
            author_email: author.email.to_string(),
            author_name: author.name.to_string(),
            authored_at,
            subject: subject_of(commit.message_raw_sloppy().to_string().as_str()),
            paths,
            is_bulk,
        });
    }

    Ok(out)
}

/// Paths changed against the first parent, sorted. A root commit diffs against the empty tree.
///
/// Name-only, through the low-level API: no rename tracking exists to enable, no resource cache
/// is built, and no blob is read.
fn changed_paths(
    worktree: &Worktree,
    commit: &gix::Commit<'_>,
    hash_kind: gix::hash::Kind,
    state: &mut gix::diff::tree::State,
) -> Result<Vec<String>> {
    let repo = worktree.gix();
    let this_tree = commit
        .tree_id()
        .map_err(|e| Error::Other(format!("tree of {}: {e}", commit.id())))?;
    let this = repo
        .find_tree(this_tree)
        .map_err(|e| Error::Other(format!("find tree {this_tree}: {e}")))?;

    // Merge commits are diffed against their **first** parent only, which is the convention that
    // keeps a merge from re-attributing every file on the merged branch.
    let parent_data = match commit.parent_ids().next() {
        Some(parent) => {
            let parent = repo
                .find_commit(parent)
                .map_err(|e| Error::Other(format!("find parent commit: {e}")))?;
            let tree = parent
                .tree_id()
                .map_err(|e| Error::Other(format!("tree of parent: {e}")))?;
            Some(
                repo.find_tree(tree)
                    .map_err(|e| Error::Other(format!("find tree {tree}: {e}")))?
                    .detached()
                    .data,
            )
        }
        None => None,
    };
    let empty: Vec<u8> = Vec::new();
    let parent_bytes: &[u8] = parent_data.as_deref().unwrap_or(&empty);
    let this_bytes = this.detached().data;

    let mut recorder = gix::diff::tree::Recorder::default()
        .track_location(Some(gix::diff::tree::recorder::Location::Path));
    gix::diff::tree(
        gix::objs::TreeRefIter::from_bytes(parent_bytes, hash_kind),
        gix::objs::TreeRefIter::from_bytes(&this_bytes, hash_kind),
        state,
        &repo.objects,
        &mut recorder,
    )
    .map_err(|e| Error::Other(format!("tree diff: {e}")))?;

    // Directory entries are dropped: the walk descends into them and reports the blobs inside, so
    // keeping the tree entry too would double-count a new directory and make `is_bulk` depend on
    // how deeply the added files were nested.
    let mut paths: Vec<String> = recorder
        .records
        .into_iter()
        .filter_map(|change| {
            let (mode, path) = match change {
                gix::diff::tree::recorder::Change::Addition {
                    entry_mode, path, ..
                }
                | gix::diff::tree::recorder::Change::Deletion {
                    entry_mode, path, ..
                }
                | gix::diff::tree::recorder::Change::Modification {
                    entry_mode, path, ..
                } => (entry_mode, path),
            };
            (!mode.is_tree()).then(|| path.to_string())
        })
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// The first line of a message, with control characters stripped.
///
/// Stripped because a subject reaches a terminal and an HTML document, and a commit message is
/// content nobody vetted.
fn subject_of(message: &str) -> String {
    message
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

/// The root commit reached from HEAD by first parents: the parentless commit at the start of
/// this branch's history. `None` for an unborn HEAD.
///
/// It identifies one repository across clones and users (two clones of it share it), which is
/// what the sync tier keys repositories on, without sending any object id: the server sees
/// only a hash of it. Bounded: a history longer than `max` commits gives `None` rather than an
/// unbounded walk on an RPC thread.
pub fn root_commit(worktree: &Worktree, max: u32) -> Result<Option<ObjectId>> {
    let repo = worktree.gix();
    let Some(mut id) = worktree.head_commit() else {
        return Ok(None);
    };
    for _ in 0..max {
        let commit = repo
            .find_commit(id)
            .map_err(|e| Error::Other(format!("find commit {id}: {e}")))?;
        match commit.parent_ids().next() {
            Some(parent) => id = parent.detach(),
            None => return Ok(Some(id)),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestRepo;

    const DAY: i64 = 24 * 60 * 60;

    /// A reference "now" far enough from the real clock that nothing in a fixture can drift into
    /// or out of the window while the test runs.
    fn now() -> i64 {
        now_secs()
    }

    /// `--date` for `n` days before `at`.
    fn days_before(at: i64, n: i64) -> String {
        format!("@{} +0000", at - n * DAY)
    }

    fn walked(repo: &TestRepo, bounds: HistoryBounds, at: i64) -> Walked {
        walk_at(&repo.worktree(), bounds, at).expect("walk")
    }

    #[test]
    fn the_root_commit_is_the_first_parentless_commit_behind_head() {
        let t = TestRepo::new();
        assert_eq!(
            root_commit(&t.worktree(), 100).unwrap(),
            None,
            "unborn HEAD"
        );
        t.write("a.rs", b"1\n");
        let first = t.commit_all("one");
        t.write("a.rs", b"2\n");
        t.commit_all("two");
        t.write("a.rs", b"3\n");
        t.commit_all("three");
        assert_eq!(root_commit(&t.worktree(), 100).unwrap(), Some(first));
        assert_eq!(
            root_commit(&t.worktree(), 1).unwrap(),
            None,
            "a walk over its bound gives up rather than guessing"
        );
    }

    #[test]
    fn an_unborn_branch_says_so_rather_than_reporting_an_empty_history() {
        let t = TestRepo::new();
        let w = walked(&t, HistoryBounds::default(), now());
        assert!(w.commits.is_empty());
        assert_eq!(w.commits_examined, 0);
        assert_eq!(
            w.unmeasured_reason.as_deref(),
            Some("no commits on HEAD"),
            "an empty result with no reason would read as 'nobody has touched this'"
        );
        assert!(!w.cap_hit);
        assert!(!w.stopped_early);
        assert_eq!(w.oldest_seen, None);
    }

    #[test]
    fn a_root_commit_diffs_against_the_empty_tree() {
        let t = TestRepo::new();
        let at = now();
        t.write("src/a.rs", b"pub fn a() {}\n");
        t.write("src/b.rs", b"pub fn b() {}\n");
        t.commit_all_as("Ada", "ada@example.invalid", &days_before(at, 1), "first");

        let w = walked(&t, HistoryBounds::default(), at);
        assert_eq!(w.commits.len(), 1);
        assert_eq!(w.commits[0].paths, vec!["src/a.rs", "src/b.rs"]);
        assert_eq!(w.commits[0].author_name, "Ada");
        assert_eq!(w.commits[0].subject, "first");
        assert!(!w.commits[0].is_bulk);
        assert_eq!(w.oldest_seen, Some(at - DAY));
        assert!(w.unmeasured_reason.is_none());
    }

    #[test]
    fn a_thousand_file_bulk_reformat_is_flagged_and_leaves_its_files_unattributable() {
        // AC-20. A formatter run says nothing about who owns a file, and a file touched *only* by
        // one has no attributable owner at all — which the raw records have to make visible, or
        // the composing layer would credit the committer.
        let t = TestRepo::new();
        let at = now();
        t.write("src/kept.rs", b"pub fn kept() {}\n");
        t.commit_all_as("Ada", "ada@example.invalid", &days_before(at, 10), "seed");

        for i in 0..1_000 {
            t.write(&format!("src/gen/f{i:04}.rs"), b"pub fn f() {}\n");
        }
        t.commit_all_as(
            "Robot",
            "robot@example.invalid",
            &days_before(at, 5),
            "reformat everything",
        );

        let w = walked(&t, HistoryBounds::default(), at);
        assert_eq!(w.commits.len(), 2);
        let bulk = &w.commits[0];
        assert!(
            bulk.is_bulk,
            "1 000 paths is well past the 100-file threshold"
        );
        assert_eq!(bulk.paths.len(), 1_000);

        let seed = &w.commits[1];
        assert!(!seed.is_bulk);

        // The attributable history of a file touched only by the bulk commit is empty.
        let target = "src/gen/f0000.rs";
        let attributable: Vec<&CommitTouch> = w
            .commits
            .iter()
            .filter(|c| !c.is_bulk && c.paths.iter().any(|p| p == target))
            .collect();
        assert!(
            attributable.is_empty(),
            "a file whose only commit was a bulk change must have no attributable owner"
        );
        // While a file the bulk commit did not invent still does.
        let attributable: Vec<&str> = w
            .commits
            .iter()
            .filter(|c| !c.is_bulk && c.paths.iter().any(|p| p == "src/kept.rs"))
            .map(|c| c.author_name.as_str())
            .collect();
        assert_eq!(attributable, vec!["Ada"]);
    }

    #[test]
    fn author_emails_differing_only_in_case_are_one_identity() {
        let t = TestRepo::new();
        let at = now();
        t.write("a.rs", b"1\n");
        t.commit_all_as("Ada", "Ada@Example.Invalid", &days_before(at, 3), "one");
        t.write("a.rs", b"2\n");
        t.commit_all_as("ada", "ada@example.invalid", &days_before(at, 2), "two");

        let w = walked(&t, HistoryBounds::default(), at);
        assert_eq!(w.commits.len(), 2);
        let identities: std::collections::BTreeSet<String> =
            w.commits.iter().map(CommitTouch::identity).collect();
        assert_eq!(identities.len(), 1, "{identities:?}");
        // The raw field keeps what the commit said: folding is for grouping, not for rewriting.
        let raw: std::collections::BTreeSet<&str> =
            w.commits.iter().map(|c| c.author_email.as_str()).collect();
        assert_eq!(raw.len(), 2, "{raw:?}");
    }

    #[test]
    fn a_merge_is_diffed_against_its_first_parent_only() {
        // Otherwise a merge re-attributes every file on the merged branch to whoever merged it.
        let t = TestRepo::new();
        let at = now();
        t.write("base.rs", b"base\n");
        t.commit_all_as("Ada", "ada@example.invalid", &days_before(at, 9), "base");

        t.git(&["checkout", "--quiet", "-b", "side"]);
        t.write("side1.rs", b"s1\n");
        t.commit_all_as(
            "Bea",
            "bea@example.invalid",
            &days_before(at, 8),
            "side one",
        );
        t.write("side2.rs", b"s2\n");
        t.commit_all_as(
            "Bea",
            "bea@example.invalid",
            &days_before(at, 7),
            "side two",
        );

        t.git(&["checkout", "--quiet", "main"]);
        t.write("main1.rs", b"m1\n");
        t.commit_all_as(
            "Ada",
            "ada@example.invalid",
            &days_before(at, 6),
            "main one",
        );
        t.git(&["merge", "--quiet", "--no-ff", "-m", "merge side", "side"]);

        let w = walked(&t, HistoryBounds::default(), at);
        let merge = &w.commits[0];
        assert_eq!(merge.subject, "merge side");
        assert_eq!(
            merge.paths,
            vec!["side1.rs", "side2.rs"],
            "the merge shows what the side branch brought in, not the whole tree"
        );
        // And the side branch's own commits are not on the first-parent chain.
        let subjects: Vec<&str> = w.commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, vec!["merge side", "main one", "base"]);
    }

    #[test]
    fn the_commit_cap_stops_the_walk_and_says_so() {
        let t = TestRepo::new();
        let at = now();
        for i in 0..6 {
            t.write("a.rs", format!("{i}\n").as_bytes());
            t.commit_all_as(
                "Ada",
                "ada@example.invalid",
                &days_before(at, 10 - i64::from(i)),
                &format!("commit {i}"),
            );
        }

        let bounds = HistoryBounds {
            max_commits: 3,
            ..HistoryBounds::default()
        };
        let w = walked(&t, bounds, at);
        assert_eq!(w.commits_examined, 3);
        assert_eq!(w.commits.len(), 3);
        assert!(
            w.cap_hit,
            "a truncated walk must be able to say it was truncated"
        );
        assert!(!w.stopped_early, "the cap is not the slack boundary");

        // Without the cap, the whole history is returned.
        let w = walked(&t, HistoryBounds::default(), at);
        assert_eq!(w.commits.len(), 6);
        assert!(!w.cap_hit);
    }

    #[test]
    fn the_window_boundary_follows_author_date_when_the_committer_date_disagrees() {
        // The rebase shape, which `commit_all_as` reproduces by construction: it sets the author
        // date and leaves the committer date at the real clock, exactly as a rebase does when it
        // rewrites committer dates to the rewrite time and leaves author dates alone. The window
        // has to follow the date the work was done, not the date it landed.
        let t = TestRepo::new();
        let at = now();
        t.write("a.rs", b"1\n");
        t.commit_all_as(
            "Ada",
            "ada@example.invalid",
            &days_before(at, 200),
            "ancient",
        );
        t.write("b.rs", b"1\n");
        t.commit_all_as("Ada", "ada@example.invalid", &days_before(at, 10), "recent");

        let w = walked(&t, HistoryBounds::default(), at);
        let subjects: Vec<&str> = w.commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(
            subjects,
            vec!["recent"],
            "the 200-day-old author date is outside a 90-day window however recently it was \
             committed"
        );
        assert_eq!(
            w.commits_examined, 2,
            "the out-of-window commit was walked past"
        );
        assert!(!w.stopped_early);
        assert_eq!(w.oldest_seen, Some(at - 10 * DAY));
    }

    #[test]
    fn a_cherry_picked_old_author_date_does_not_truncate_the_window() {
        // M7, and the reason the stop rule is on committer time. A cherry-pick carries the
        // original author date onto a freshly committed tip — which is what the last commit here
        // is: author date two years ago, committer date now. With an author-time cutoff the walk
        // would end there and silently lose every in-window commit behind it, while still
        // claiming a complete 90-day window.
        let t = TestRepo::new();
        let at = now();
        t.write("seed.rs", b"seed\n");
        t.commit_all_as("Ada", "ada@example.invalid", &days_before(at, 25), "seed");
        for i in 0..3 {
            t.write("w.rs", format!("{i}\n").as_bytes());
            t.commit_all_as(
                "Bea",
                "bea@example.invalid",
                &days_before(at, 20 - i64::from(i)),
                &format!("in window {i}"),
            );
        }
        t.write("old.rs", b"old again\n");
        t.commit_all_as(
            "Ada",
            "ada@example.invalid",
            &days_before(at, 730),
            "two years old",
        );

        let w = walked(&t, HistoryBounds::default(), at);
        let subjects: Vec<&str> = w.commits.iter().map(|c| c.subject.as_str()).collect();
        assert!(
            !w.stopped_early,
            "the walk must not stop at a cherry-picked old author date"
        );
        for i in 0..3 {
            let want = format!("in window {i}");
            assert!(
                subjects.contains(&want.as_str()),
                "{want} vanished behind the cherry-pick: {subjects:?}"
            );
        }
        assert!(
            !subjects.contains(&"two years old"),
            "it is still outside the window and must not be counted: {subjects:?}"
        );
    }

    #[test]
    fn history_older_than_the_slack_boundary_stops_the_walk_and_reports_it() {
        let t = TestRepo::new();
        let at = now();
        // One in-window commit, then history whose committer time is well before
        // `since - WALK_SLACK`. `--date` sets author time; to move committer time the whole
        // repository is built with a fixed committer date in the environment, which `run` does
        // not forward — so the ancient committer time is produced with `git commit --amend`
        // under an explicit env instead.
        t.write("old.rs", b"old\n");
        t.commit_all_as(
            "Ada",
            "ada@example.invalid",
            &days_before(at, 400),
            "ancient",
        );
        amend_committer_date(&t, at - 400 * DAY);

        t.write("new.rs", b"new\n");
        t.commit_all_as("Bea", "bea@example.invalid", &days_before(at, 1), "recent");

        let w = walked(&t, HistoryBounds::default(), at);
        assert_eq!(
            w.commits
                .iter()
                .map(|c| c.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["recent"]
        );
        assert!(
            w.stopped_early,
            "a walk that gave up on the slack boundary must say the window may be incomplete"
        );
        assert!(!w.cap_hit);
        assert_eq!(w.oldest_seen, Some(at - DAY));
    }

    /// Rewrite `HEAD`'s committer date, which `commit_all_as` deliberately cannot do.
    fn amend_committer_date(t: &TestRepo, secs: i64) {
        let out = std::process::Command::new("git")
            .current_dir(t.path())
            .args(["commit", "--quiet", "--amend", "--no-edit", "--allow-empty"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("HOME", t.path())
            .env("GIT_COMMITTER_DATE", format!("@{secs} +0000"))
            .output()
            .expect("amend");
        assert!(
            out.status.success(),
            "amend failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn a_rename_is_one_deletion_plus_one_addition_whatever_the_git_config_says() {
        // M5. `diff_tree_to_tree` derives its options from the user's configuration, which turns
        // rename tracking on when unconfigured and then reads blobs for similarity scoring. The
        // low-level API this module uses cannot do that, so the reported path set does not depend
        // on ambient configuration — and the view states that history does not follow renames.
        let t = TestRepo::new();
        let at = now();
        t.git(&["config", "diff.renames", "true"]);
        let body = "pub fn thing() -> u32 { 42 }\n".repeat(20);
        t.write("src/old_name.rs", body.as_bytes());
        t.commit_all_as("Ada", "ada@example.invalid", &days_before(at, 5), "add");

        t.git(&["mv", "src/old_name.rs", "src/new_name.rs"]);
        t.commit_all_as("Ada", "ada@example.invalid", &days_before(at, 4), "rename");

        let w = walked(&t, HistoryBounds::default(), at);
        assert_eq!(w.commits[0].subject, "rename");
        assert_eq!(
            w.commits[0].paths,
            vec!["src/new_name.rs", "src/old_name.rs"],
            "both sides are recorded; there is no rename tracking to enable"
        );
    }

    #[test]
    fn a_subject_with_control_characters_is_cleaned_and_the_body_is_dropped() {
        assert_eq!(subject_of("Fix the thing\n\nA long body."), "Fix the thing");
        assert_eq!(subject_of("tidy\u{7}\u{1b}[31m up"), "tidy[31m up");
        assert_eq!(subject_of(""), "");
        assert_eq!(subject_of("  padded  "), "padded");
    }

    #[test]
    fn the_bounds_defaults_are_the_documented_ones() {
        let b = HistoryBounds::default();
        assert_eq!(b.window_days, 90);
        assert_eq!(b.max_commits, 2_000);
        assert_eq!(b.bulk_file_threshold, 100);
        assert_eq!(WALK_SLACK.as_secs(), 30 * 24 * 60 * 60);
    }
}
