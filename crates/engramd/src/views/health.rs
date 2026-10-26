//! The Code Health view: hotspots, ownership, dead-code candidates, trend.
//!
//! # One response, one dimension
//!
//! The four dimensions have four different shapes, so the response carries four `Option` fields
//! and exactly one of them is `Some`. What makes that safe rather than loose is that everything
//! which belongs to *one* dimension is optional too: the composite's weights and maxima are
//! `Some` only on hotspots, and the history window is `Some` only where a walk happened. A
//! `dead_code` response with `commits_examined: 0` would be the absence of a walk dressed up as
//! a measurement of history, in the one view whose whole discipline is that a zero means
//! something.
//!
//! # The blast radius is not here
//!
//! Joining co-change output with import-graph output is the blast radius, and it already exists
//! as `Call::BlastRadius`. The health view's blast tab reuses that call. A grep in
//! `views::mod`'s tests fails the build if any function here does both.

use std::collections::{BTreeMap, BTreeSet};

use engram_git::{HistoryBounds, Walked};
use engram_graph::entrypoints::{ContentFlags, TierFacts, TreeFacts};
use engram_graph::health::{Dimension, Dimensions, Inputs, Maxima, Weights};
use engram_rpc::{DeadCode, HealthResult, HistoryMeta, HotspotRow, Note, Trend, TrendBucket};

use super::derive::{self, Budget, WorktreeBlobs};
use super::ledger::{Absence, Derivation, publishable};
use super::{Base, ReadIndex, notes, wire};
use crate::engine::{Engine, RpcResult, internal};
use crate::repo::Watched;

/// Which dimension a health request is asking for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthDimension {
    Hotspots,
    Ownership,
    DeadCode,
    Trend,
}

impl HealthDimension {
    /// The four tokens, matching the four tabs.
    pub const ALL: [Self; 4] = [Self::Hotspots, Self::Ownership, Self::DeadCode, Self::Trend];

    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Hotspots => "hotspots",
            Self::Ownership => "ownership",
            Self::DeadCode => "dead_code",
            Self::Trend => "trend",
        }
    }

    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.token() == token)
    }
}

/// What a health request was asked for.
#[derive(Debug, Clone)]
pub struct HealthParams {
    pub dimension: HealthDimension,
    pub window_days: u32,
    /// Which dimension the renderers lead with. Changes no ordering and no filtering.
    pub lens: Option<Dimension>,
    pub limit: u32,
}

/// Weekly buckets in the trend, and the bucket size. Both are reported on the response.
pub const TREND_BUCKETS: u32 = 12;
pub const TREND_BUCKET_DAYS: u32 = 7;

/// One author's share of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
    /// ASCII-case-folded email: the grouping key, and raw git metadata.
    pub email: String,
    /// The name the most recent commit used.
    pub name: String,
    pub commits: u32,
    pub share_pct: u8,
}

/// One file's ownership distribution.
///
/// A distribution with counts, never a verdict: there is no `owner` field, because the data does
/// not support one. "Only one person has touched this" is a client-side predicate over
/// `authors.len() == 1`, which is a filter on the distribution rather than a claim about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ownership {
    pub path: String,
    pub authors: Vec<Author>,
    pub attributable_commits: u32,
    pub commits_excluded_as_bulk: u32,
    /// The smallest number of authors whose combined share reaches half the attributable
    /// commits. `None` when nothing is attributable.
    pub bus_factor: Option<u32>,
    pub attributable: bool,
    pub reason_unattributable: Option<String>,
}

/// One author's tally for one file, before it becomes a share.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthorTally {
    pub commits: u32,
    /// The name the most recent commit used, which is what a reader recognises.
    pub name: String,
    pub last_seen: i64,
}

/// One file's history, from the request's own bounded walk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathHistory {
    pub commits: u32,
    pub fix_commits: u32,
    /// Case-folded email to tally.
    pub authors: BTreeMap<String, AuthorTally>,
    pub commits_excluded_as_bulk: u32,
    pub first_seen: i64,
    pub last_seen: i64,
}

/// What the walk managed to do, and under what bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryFacts {
    pub window_days: u32,
    pub commits_examined: u32,
    pub cap_hit: bool,
    pub stopped_early: bool,
    pub oldest_seen: Option<i64>,
    /// `Some` means no history number may be published at all.
    pub unmeasured_reason: Option<String>,
}

impl HistoryFacts {
    /// Whether history numbers are measurements at all.
    #[must_use]
    pub const fn usable(&self) -> bool {
        self.unmeasured_reason.is_none()
    }

    #[must_use]
    pub fn meta(&self, engram_observed_since: Option<i64>) -> HistoryMeta {
        HistoryMeta {
            window_days: self.window_days,
            // Stated rather than assumed: author and committer date diverge after a rebase, so
            // which one bounds the window is observable from the outside.
            window_follows: "git author date".to_owned(),
            commits_examined: self.commits_examined,
            cap_hit: self.cap_hit,
            engram_observed_since,
        }
    }
}

/// Walk this request's own history window.
///
/// Every response is computed in the request that asked for it, so the window on the response is
/// always the window of the data returned — there is no stored digest that could be labelled
/// with someone else's window.
fn walk_history(w: &Watched, window_days: u32) -> (Walked, HistoryFacts) {
    let bounds = HistoryBounds {
        window_days,
        ..HistoryBounds::default()
    };
    let walked = match w.open_worktree().and_then(|worktree| {
        engram_git::walk(&worktree, bounds).map_err(|e| internal(e.to_string()))
    }) {
        Ok(walked) => walked,
        Err(e) => Walked {
            unmeasured_reason: Some(e.message),
            ..Walked::default()
        },
    };
    let facts = HistoryFacts {
        window_days,
        commits_examined: walked.commits_examined,
        cap_hit: walked.cap_hit,
        stopped_early: walked.stopped_early,
        oldest_seen: walked.oldest_seen,
        unmeasured_reason: walked.unmeasured_reason.clone(),
    };
    (walked, facts)
}

/// Per-path history from a walk. Pure.
///
/// Bulk commits — more than 100 files at once — are counted per path and excluded from
/// everything else. A reformat that touched a thousand files says nothing about who owns one of
/// them, and attributing it to the committer would be the single most misleading number this
/// view could publish.
#[must_use]
pub fn path_histories(walked: &Walked) -> BTreeMap<String, PathHistory> {
    let mut out: BTreeMap<String, PathHistory> = BTreeMap::new();
    for commit in &walked.commits {
        let is_fix = engram_graph::looks_like_a_fix(&commit.subject);
        let identity = commit.identity();
        for path in &commit.paths {
            let entry = out.entry(path.clone()).or_default();
            if commit.is_bulk {
                entry.commits_excluded_as_bulk += 1;
                continue;
            }
            entry.commits += 1;
            if is_fix {
                entry.fix_commits += 1;
            }
            if entry.first_seen == 0 || commit.authored_at < entry.first_seen {
                entry.first_seen = commit.authored_at;
            }
            if commit.authored_at > entry.last_seen {
                entry.last_seen = commit.authored_at;
            }
            let tally = entry.authors.entry(identity.clone()).or_default();
            tally.commits += 1;
            if commit.authored_at >= tally.last_seen {
                tally.last_seen = commit.authored_at;
                tally.name = commit.author_name.clone();
            }
        }
    }
    out
}

/// One file's ownership, from its history. Pure.
#[must_use]
pub fn ownership_of(path: &str, history: &PathHistory) -> Ownership {
    let attributable: u32 = history.authors.values().map(|t| t.commits).sum();
    let mut authors: Vec<Author> = history
        .authors
        .iter()
        .map(|(email, tally)| Author {
            email: email.clone(),
            name: tally.name.clone(),
            commits: tally.commits,
            share_pct: share_pct(tally.commits, attributable),
        })
        .collect();
    // Commits descending, then email, so the order is a fact rather than a map's iteration.
    authors.sort_by(|a, b| {
        b.commits
            .cmp(&a.commits)
            .then_with(|| a.email.cmp(&b.email))
    });

    let (bus_factor, reason) = if attributable == 0 {
        (
            None,
            Some(
                "every commit touching this file was a bulk change of more than 100 files"
                    .to_owned(),
            ),
        )
    } else {
        (Some(bus_factor(&authors, attributable)), None)
    };

    Ownership {
        path: path.to_owned(),
        authors,
        attributable_commits: attributable,
        commits_excluded_as_bulk: history.commits_excluded_as_bulk,
        bus_factor,
        attributable: attributable > 0,
        reason_unattributable: reason,
    }
}

fn share_pct(commits: u32, total: u32) -> u8 {
    if total == 0 {
        return 0;
    }
    u8::try_from(u64::from(commits) * 100 / u64::from(total)).unwrap_or(100)
}

/// The smallest number of authors whose combined share reaches half the attributable commits.
///
/// Printed next to the number by both renderers, because "bus factor" has several definitions in
/// the wild and an unlabelled one is a guess.
fn bus_factor(authors: &[Author], attributable: u32) -> u32 {
    let half = u64::from(attributable).div_ceil(2);
    let mut running = 0u64;
    let mut count = 0u32;
    for author in authors {
        running += u64::from(author.commits);
        count += 1;
        if running >= half {
            break;
        }
    }
    count
}

/// `GET /api/health`.
pub fn report(engine: &Engine, w: &Watched, params: &HealthParams) -> RpcResult<HealthResult> {
    let started = std::time::Instant::now();
    let base = super::base(engine, w)?;
    match params.dimension {
        HealthDimension::Hotspots => hotspots(engine, w, &base, params, started),
        HealthDimension::Ownership => ownership(w, &base, params, started),
        HealthDimension::Trend => trend(w, &base, params, started),
        HealthDimension::DeadCode => dead_code(engine, w, &base, params, started),
    }
}

/// The fan-out dimension's options, with every value stated.
///
/// `exclude_import_edges: false` — the **unfiltered** signal — because this dimension measures
/// how widely a file co-changes, not how much novel coupling it has. A partner that is also an
/// import is still a partner; the edge explains why they move together rather than making the
/// movement stop counting. Filtering is the Coupling tab's job and its only consumer.
fn fanout_options(window_days: u32) -> engram_store::cochange::PairOptions {
    let defaults = engram_store::cochange::PairOptions::default();
    engram_store::cochange::PairOptions {
        // Whole-repository rather than a displayed page, so the ceiling is the larger one.
        limit: engram_store::FANOUT_MAX_PAIRS,
        since: Some(super::architecture::window_start(window_days)),
        window_days,
        exclude_import_edges: false,
        ..defaults
    }
}

/// The hotspots answer `engram health --hotspots` gives with its defaults (window
/// [`crate::engine::DEFAULT_WINDOW_DAYS`], no lens, 50 rows), with every SQL read on `reader`.
///
/// The sync thread calls this on its read-only scratch connection, so the summary it pushes
/// never takes the writer lock and is the same computation as the local view. The history walk
/// reads git objects through `w`, as the local view does.
pub fn hotspots_summary(reader: &rusqlite::Connection, w: &Watched) -> RpcResult<HealthResult> {
    let started = std::time::Instant::now();
    let params = HealthParams {
        dimension: HealthDimension::Hotspots,
        window_days: crate::engine::DEFAULT_WINDOW_DAYS,
        lens: None,
        limit: SUMMARY_ROWS,
    };
    let base = super::base(reader, w)?;
    hotspots(reader, w, &base, &params, started)
}

/// Rows in a synced hotspots summary.
pub const SUMMARY_ROWS: u32 = 50;

fn hotspots(
    idx: &impl ReadIndex,
    w: &Watched,
    base: &Base,
    params: &HealthParams,
    started: std::time::Instant,
) -> RpcResult<HealthResult> {
    let (walked, facts) = walk_history(w, params.window_days);
    let histories = path_histories(&walked);

    let (dependents, fanout, observed_since) = idx.read(|c| {
        let dependents = engram_store::imports::dependents(c, w.repo_id).map_err(internal)?;
        let fanout =
            engram_store::churn::cochange_fanout(c, w.repo_id, fanout_options(params.window_days))
                .map_err(internal)?;
        let observed_since = engram_store::churn::observed_since(c, w.repo_id).map_err(internal)?;
        Ok((dependents, fanout, observed_since))
    })?;

    let inputs = hotspot_inputs(
        base,
        &histories,
        &dependents,
        &fanout,
        &facts,
        observed_since,
    );
    let page = hotspot_page(&inputs, params.limit);

    // Asked for exactly the rows being returned. A ranked top-N list would answer `None` for a
    // path outside it, and a path missing from a ranking is not an unmeasured path.
    let page_paths: BTreeSet<String> = page.iter().map(|(p, _)| p.clone()).collect();
    let bursts = idx.read(|c| {
        engram_store::churn::burst_churn_for(
            c,
            w.repo_id,
            super::architecture::window_start(params.window_days),
            &page_paths,
        )
        .map_err(internal)
    })?;

    Ok(hotspots_from(&HotspotAssembly {
        base,
        page,
        bursts,
        observed_since,
        fanout_truncated: fanout.truncated,
        histories: &histories,
        history: &facts,
        lens: params.lens,
        limit: params.limit,
        build_ms: elapsed_ms(started),
    }))
}

/// Per-file measured inputs. Pure.
///
/// Every `None` here is "not measured" and is never a zero:
///
/// - churn and fix history are `None` for every file when the walk could not run, and `Some(0)`
///   for a file the walk did not see — we looked, and it did not change.
/// - dependents is `Some(0)` for a scanned file nothing imports, and `None` for one that was
///   never scanned.
/// - the fan-out dimension is `None` for **every** file when the pair ceiling was reached: the
///   counts would be a lower bound for an unknown subset, and a wrong number is worse than a
///   missing one. It is also `None` for every file while `observed_since` is `None`: Engram
///   has observed no burst here, so co-change was never measured and a 0 would be invented.
/// - ownership concentration is `None` when no attributable commit survives bulk exclusion.
#[must_use]
pub fn hotspot_inputs(
    base: &Base,
    histories: &BTreeMap<String, PathHistory>,
    dependents: &BTreeMap<String, u32>,
    fanout: &engram_store::Fanout,
    facts: &HistoryFacts,
    observed_since: Option<i64>,
) -> BTreeMap<String, Inputs> {
    let mut out = BTreeMap::new();
    for path in &base.tree.paths {
        let scanned = base.scanned.contains_key(path);
        let history = histories.get(path);
        if !scanned && history.is_none() {
            // Nothing to say about this file at all: not scanned, and no commit touched it in
            // the window. A row of five absences is noise, not honesty.
            continue;
        }
        let inputs = Inputs {
            churn_commits: match (facts.usable(), history) {
                (false, _) => None,
                (true, Some(h)) => Some(h.commits),
                (true, None) => Some(0),
            },
            dependents: match (scanned, dependents.get(path)) {
                (false, _) => None,
                (true, Some(n)) => Some(*n),
                (true, None) => Some(0),
            },
            cochange_fanout: if fanout.truncated || observed_since.is_none() {
                None
            } else {
                match fanout.per_path.get(path) {
                    Some(n) => Some(*n),
                    None => Some(0),
                }
            },
            fix_commits: match (facts.usable(), history) {
                (false, _) => None,
                (true, Some(h)) => Some(h.fix_commits),
                (true, None) => Some(0),
            },
            top_author_share: history.and_then(|h| {
                let total: u32 = h.authors.values().map(|t| t.commits).sum();
                let top = h.authors.values().map(|t| t.commits).max();
                match (facts.usable(), top, total) {
                    (true, Some(top), total) if total > 0 => Some(share_pct(top, total)),
                    _ => None,
                }
            }),
        };
        out.insert(path.clone(), inputs);
    }
    out
}

/// The page, ordered by rank. Pure.
///
/// `hotspot_rank` is the **only** sort key. The composite is a displayed column, and a test
/// asserts the two orders differ on a fixture built to disagree, so they cannot be quietly
/// conflated later.
#[must_use]
pub fn hotspot_page(inputs: &BTreeMap<String, Inputs>, limit: u32) -> Vec<(String, Inputs)> {
    let mut rows: Vec<(String, Inputs)> = inputs
        .iter()
        .map(|(path, inputs)| (path.clone(), *inputs))
        .collect();
    rows.sort_by(|a, b| {
        engram_graph::health::hotspot_order(
            (engram_graph::hotspot_rank(&a.1), a.0.as_str()),
            (engram_graph::hotspot_rank(&b.1), b.0.as_str()),
        )
    });
    rows.truncate(limit as usize);
    rows
}

/// Everything the hotspots response is assembled from.
pub struct HotspotAssembly<'a> {
    pub base: &'a Base,
    pub page: Vec<(String, Inputs)>,
    /// Burst counts for exactly the page's paths.
    pub bursts: BTreeMap<String, u32>,
    pub observed_since: Option<i64>,
    pub fanout_truncated: bool,
    pub histories: &'a BTreeMap<String, PathHistory>,
    pub history: &'a HistoryFacts,
    pub lens: Option<Dimension>,
    pub limit: u32,
    pub build_ms: u32,
}

/// Build the hotspots response. Pure.
#[must_use]
pub fn hotspots_from(a: &HotspotAssembly<'_>) -> HealthResult {
    let maxima = Maxima::over(a.page.iter().map(|(_, i)| i));
    let weights = Weights::default();
    // Hotspots read no file content: the walk and the SQL are the whole derivation, so there is
    // no partial read for a number to be built on.
    let derivation = Derivation {
        build_ms: a.build_ms,
        ..Derivation::nothing()
    };

    let rows: Vec<HotspotRow> = a
        .page
        .iter()
        .map(|(path, inputs)| {
            let computed = engram_graph::score(inputs, &maxima, &weights);
            // A composite over nothing would read as "this file is fine", so the layer that
            // builds rows is the one that refuses to publish it.
            let publishable_score = if computed.weight_available_bp == 0 {
                None
            } else {
                Some(computed)
            };
            let (score, why) = match publishable(
                publishable_score,
                &derivation,
                Absence::NoData("no dimension of this file is measured, so there is no composite"),
            ) {
                Ok(s) => (Some(wire::score(&s)), None),
                Err(why) => (None, Some(why)),
            };
            HotspotRow {
                path: path.clone(),
                churn_commits: inputs.churn_commits,
                dependents: inputs.dependents,
                cochange_fanout: inputs.cochange_fanout,
                // `Some(0)` is a measurement — a watched repository always has an answer for a
                // path — and `None` only when Engram has observed nothing at all here.
                engram_bursts: match (a.observed_since, a.bursts.get(path)) {
                    (None, _) => None,
                    (Some(_), Some(n)) => Some(*n),
                    (Some(_), None) => Some(0),
                },
                fix_commits: inputs.fix_commits,
                top_author_share: inputs.top_author_share,
                commits_excluded_as_bulk: match (a.history.usable(), a.histories.get(path)) {
                    (false, _) => None,
                    (true, Some(h)) => Some(h.commits_excluded_as_bulk),
                    (true, None) => Some(0),
                },
                rank: engram_graph::hotspot_rank(inputs),
                score,
                absence: wire::absence(why.as_ref()),
            }
        })
        .collect();

    let mut response_notes = vec![
        notes::churn(),
        notes::fix_history(),
        notes::co_change(),
        notes::import_edges(),
        notes::ownership(),
        notes::composite_score(),
    ];
    push_history_notes(&mut response_notes, a.history);
    if a.fanout_truncated {
        response_notes.push(notes::fanout_truncated());
    }
    for dimension in maxima.uniform() {
        response_notes.push(notes::uniform_dimension(dimension.name()));
    }
    if a.base.coverage.import_graph_incomplete() {
        response_notes.push(notes::import_graph_incomplete(
            a.base.coverage.scan_stale_files + a.base.coverage.scan_unscanned_files,
            a.base.coverage.scan_in_progress,
        ));
    }

    HealthResult {
        dimension: HealthDimension::Hotspots.token().to_owned(),
        hotspots: Some(rows),
        ownership: None,
        dead_code: None,
        trend: None,
        weights: Some(wire::weights(&weights)),
        maxima: Some(wire::maxima(&maxima)),
        lens: a.lens.map(wire::dimension),
        dimensions: wire::dimensions(&Dimensions::all()),
        history_unmeasured_reason: a.history.unmeasured_reason.clone(),
        history: a.history.usable().then(|| a.history.meta(a.observed_since)),
        limit_applied: Some(a.limit),
        derivation: wire::derivation(&derivation),
        notes: response_notes,
        coverage: a.base.coverage.clone(),
    }
}

fn ownership(
    w: &Watched,
    base: &Base,
    params: &HealthParams,
    started: std::time::Instant,
) -> RpcResult<HealthResult> {
    let (walked, facts) = walk_history(w, params.window_days);
    let histories = path_histories(&walked);
    Ok(ownership_from(
        base,
        &histories,
        &facts,
        params.limit,
        elapsed_ms(started),
    ))
}

/// Build the ownership response. Pure.
#[must_use]
pub fn ownership_from(
    base: &Base,
    histories: &BTreeMap<String, PathHistory>,
    facts: &HistoryFacts,
    limit: u32,
    build_ms: u32,
) -> HealthResult {
    let mut rows: Vec<engram_rpc::OwnershipRow> = histories
        .iter()
        // A file whose every commit was a bulk change keeps its row, with no attributable owner
        // and the reason, rather than being dropped or attributed to the bulk committer.
        .map(|(path, history)| wire::ownership(&ownership_of(path, history)))
        .collect();
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    rows.truncate(limit as usize);

    let derivation = Derivation {
        build_ms,
        ..Derivation::nothing()
    };
    let mut response_notes = vec![notes::ownership()];
    push_history_notes(&mut response_notes, facts);

    // No walk happened, so there is no table: an empty one would say "nothing was attributable,
    // and that is a measurement" (design E-12). The reason travels as
    // `history_unmeasured_reason`.
    HealthResult {
        dimension: HealthDimension::Ownership.token().to_owned(),
        hotspots: None,
        ownership: facts.usable().then_some(rows),
        dead_code: None,
        trend: None,
        // No composite in this dimension, so no weights and no denominators. Non-optional
        // fields here would serialise five weights and five zero maxima that mean nothing.
        weights: None,
        maxima: None,
        lens: None,
        dimensions: wire::dimensions(&Dimensions::all()),
        history_unmeasured_reason: facts.unmeasured_reason.clone(),
        history: facts.usable().then(|| facts.meta(None)),
        limit_applied: Some(limit),
        derivation: wire::derivation(&derivation),
        notes: response_notes,
        coverage: base.coverage.clone(),
    }
}

fn trend(
    w: &Watched,
    base: &Base,
    params: &HealthParams,
    started: std::time::Instant,
) -> RpcResult<HealthResult> {
    let (walked, facts) = walk_history(w, params.window_days);
    let now = engram_core::Micros::now().0 / 1_000_000;
    Ok(trend_from(
        base,
        &trend_of(&walked, now),
        &facts,
        elapsed_ms(started),
    ))
}

/// Twelve weekly buckets from a walk. Pure.
///
/// Only dimensions that can be back-dated appear. Dependents and co-change describe the present
/// state of the repository and cannot be reconstructed for a week in the past, so they are
/// absent from the trend rather than estimated from today's value.
#[must_use]
pub fn trend_of(walked: &Walked, now_seconds: i64) -> Trend {
    let bucket_seconds = i64::from(TREND_BUCKET_DAYS) * 86_400;
    let span = bucket_seconds * i64::from(TREND_BUCKETS);
    let start = now_seconds - span;

    let mut buckets: Vec<TrendBucket> = (0..i64::from(TREND_BUCKETS))
        .map(|i| TrendBucket {
            starts_at: start + i * bucket_seconds,
            ends_at: start + (i + 1) * bucket_seconds,
            commits: 0,
            fix_commits: 0,
            files_touched: 0,
            bulk_commits_excluded: 0,
        })
        .collect();

    let mut touched: Vec<BTreeSet<&str>> = vec![BTreeSet::new(); buckets.len()];
    for commit in &walked.commits {
        if commit.authored_at < start || commit.authored_at >= now_seconds {
            continue;
        }
        let Ok(index) = usize::try_from((commit.authored_at - start) / bucket_seconds) else {
            continue;
        };
        let Some(bucket) = buckets.get_mut(index) else {
            continue;
        };
        if commit.is_bulk {
            bucket.bulk_commits_excluded += 1;
            continue;
        }
        bucket.commits += 1;
        if engram_graph::looks_like_a_fix(&commit.subject) {
            bucket.fix_commits += 1;
        }
        if let Some(set) = touched.get_mut(index) {
            for path in &commit.paths {
                set.insert(path.as_str());
            }
        }
    }
    for (bucket, set) in buckets.iter_mut().zip(&touched) {
        bucket.files_touched = u32::try_from(set.len()).unwrap_or(u32::MAX);
    }

    Trend {
        buckets,
        bucket_days: TREND_BUCKET_DAYS,
        bucket_count: TREND_BUCKETS,
        commits_examined: walked.commits_examined,
        commits_cap: HistoryBounds::default().max_commits,
    }
}

/// Build the trend response. Pure.
#[must_use]
pub fn trend_from(base: &Base, trend: &Trend, facts: &HistoryFacts, build_ms: u32) -> HealthResult {
    let derivation = Derivation {
        build_ms,
        ..Derivation::nothing()
    };
    let mut response_notes = vec![notes::trend(), notes::fix_history()];
    push_history_notes(&mut response_notes, facts);

    // No walk happened, so there are no weeks: twelve zero-commit buckets would be an invented
    // measurement (design E-12). The reason travels as `history_unmeasured_reason`.
    HealthResult {
        dimension: HealthDimension::Trend.token().to_owned(),
        hotspots: None,
        ownership: None,
        dead_code: None,
        trend: facts.usable().then(|| trend.clone()),
        weights: None,
        maxima: None,
        lens: None,
        dimensions: wire::dimensions(&Dimensions::all()),
        history_unmeasured_reason: facts.unmeasured_reason.clone(),
        history: facts.usable().then(|| facts.meta(None)),
        // Trend refuses `limit`: it always returns twelve weekly buckets.
        limit_applied: None,
        derivation: wire::derivation(&derivation),
        notes: response_notes,
        coverage: base.coverage.clone(),
    }
}

/// Scanned share of each language in the tree, as a percentage. Pure.
#[must_use]
pub fn language_coverage(base: &Base) -> BTreeMap<String, u8> {
    let mut total: BTreeMap<String, u32> = BTreeMap::new();
    let mut scanned: BTreeMap<String, u32> = BTreeMap::new();
    for path in &base.tree.paths {
        let Some(lang) = engram_graph::Lang::of(path) else {
            continue;
        };
        *total.entry(lang.as_str().to_owned()).or_default() += 1;
        if base.scanned.contains_key(path) {
            *scanned.entry(lang.as_str().to_owned()).or_default() += 1;
        }
    }
    total
        .into_iter()
        .map(|(lang, files)| {
            let done = match scanned.get(&lang) {
                Some(n) => *n,
                None => 0,
            };
            (lang, share_pct(done, files))
        })
        .collect()
}

fn dead_code(
    engine: &Engine,
    w: &Watched,
    base: &Base,
    params: &HealthParams,
    started: std::time::Instant,
) -> RpcResult<HealthResult> {
    let dependents = engine
        .with_store(|s| engram_store::imports::dependents(s.conn(), w.repo_id).map_err(internal))?;

    let worktree = w.open_worktree()?;
    let blobs = WorktreeBlobs(&worktree);

    // Manifest blobs only, bounded by the manifest count — eleven on this workspace, none on a
    // generated corpus. Entry-point exclusion is a tree-wide question, so it needs all of them.
    let oids: BTreeMap<&str, gix::ObjectId> = base
        .tree
        .entries
        .iter()
        .map(|(p, oid)| (p.as_str(), *oid))
        .collect();
    // A manifest that cannot be read or parsed is kept and named: an entry point it declares was
    // not excluded, so its target must not reach a confident tier (see `dead_code_from`).
    let wanted = engram_graph::manifests::manifest_paths(&base.tree.paths);
    let (manifests, unreadable) = derive::read_manifests(&blobs, &wanted, &oids);
    let facts = engram_graph::tree_facts(&manifests, &base.tree.paths);

    // Step 1 and 2: SQL and path rules produce the candidate list, provisionally tiered, and the
    // page is taken. Nothing has been read yet.
    let page = dead_code_page(base, &dependents, &facts, params.limit);

    // Step 3: only the page's scanned-language candidates have their blobs read.
    let needed: Vec<(String, gix::ObjectId)> = page
        .iter()
        .filter(|p| engram_graph::Lang::of(p.as_str()).is_some())
        .filter_map(|p| oids.get(p.as_str()).map(|oid| (p.clone(), *oid)))
        .collect();
    let (flags, mut ledger) =
        derive::derive_flags(&needed, Budget::dead_code(params.limit), &blobs);
    ledger.build_ms = elapsed_ms(started);

    // Steps 4 and 5: tier with real flags.
    Ok(dead_code_from(&DeadCodeInputs {
        base,
        dependents: &dependents,
        facts: &facts,
        unreadable_manifests: &unreadable,
        flags: &flags,
        ledger: &ledger,
        limit: params.limit,
    }))
}

/// The candidate page, blob-free. Pure.
///
/// Candidacy is "no inbound import edge, and not an entry point". Both are decidable without
/// reading a file: the first is SQL, the second is path shape plus manifest declarations. That
/// is what keeps a 20 000-file repository to `limit` blob reads instead of 20 000.
#[must_use]
pub fn dead_code_page(
    base: &Base,
    dependents: &BTreeMap<String, u32>,
    facts: &TreeFacts,
    limit: u32,
) -> Vec<String> {
    // No flags yet, so no content-dependent exclusion can fire here. The ones that can are
    // path- and manifest-derived, which is all that is needed to choose a page.
    let empty = ContentFlags::default();
    let mut rows: Vec<(u8, &String)> = base
        .tree
        .paths
        .iter()
        .filter(|path| !dependents.contains_key(path.as_str()))
        .filter(|path| engram_graph::exclusion_for(path, facts, &empty).is_none())
        .map(|path| {
            // Provisional: a scanned language could still be `a` or `b` once its content is
            // read, and an unscanned one is `c` whatever it contains.
            let provisional = if engram_graph::Lang::of(path).is_some() {
                1u8
            } else {
                2u8
            };
            (provisional, path)
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    rows.truncate(limit as usize);
    rows.into_iter().map(|(_, path)| path.clone()).collect()
}

/// Everything the dead-code response is assembled from.
pub struct DeadCodeInputs<'a> {
    pub base: &'a Base,
    pub dependents: &'a BTreeMap<String, u32>,
    pub facts: &'a TreeFacts,
    /// Manifests whose blob could not be read. Parse failures are in `facts.failures`.
    pub unreadable_manifests: &'a [engram_rpc::ManifestFailure],
    pub flags: &'a ContentFlags,
    pub ledger: &'a Derivation,
    pub limit: u32,
}

/// Build the dead-code response. Pure.
///
/// Request-wide tier-`a` suppression lives here: while the import graph is incomplete, candidacy
/// is a claim about *other* files' edges, so no file can be said to be unreferenced until those
/// scans have happened. Every scanned-language candidate becomes `Unclassified` with the reason,
/// while tier `c` — "Engram has no scanner for this file" — is unaffected, because that is
/// ignorance about the file itself.
#[must_use]
pub fn dead_code_from(i: &DeadCodeInputs<'_>) -> HealthResult {
    let coverage_pct = language_coverage(i.base);
    let complete = !i.base.coverage.import_graph_incomplete();
    let page = dead_code_page(i.base, i.dependents, i.facts, i.limit);

    // Every manifest this answer could not use, read and parse failures alike, as `arch/deps`
    // reports them. While any is present no candidate reaches tier a: a declaration can resolve
    // anywhere in the tree (`tree_facts` accepts `..`), so the lost exclusion cannot be pinned to
    // the failed manifest's own directory.
    let mut manifest_failures: Vec<engram_rpc::ManifestFailure> = i
        .facts
        .failures
        .iter()
        .map(wire::manifest_failure)
        .collect();
    manifest_failures.extend(i.unreadable_manifests.iter().cloned());
    let manifests_complete = manifest_failures.is_empty();

    // Every file nothing imports that is **not** a candidate, with the rule that says so. The
    // page cannot supply this list: the exclusions were filtered out of it before it was
    // chosen, which is the whole point of choosing it that way.
    let mut excluded = Vec::new();
    for path in i
        .base
        .tree
        .paths
        .iter()
        .filter(|path| !i.dependents.contains_key(path.as_str()))
    {
        if u32::try_from(excluded.len()).unwrap_or(u32::MAX) >= i.limit {
            break;
        }
        if let Some(rule) = engram_graph::exclusion_for(path, i.facts, i.flags) {
            excluded.push(wire::excluded_file(path, &rule));
        }
    }

    let mut candidates = Vec::new();
    let mut tier_counts: BTreeMap<String, u32> = BTreeMap::new();
    for path in &page {
        // A content-dependent exclusion — a generated-file banner — can only fire now that the
        // file has been read, so a path on the page can still turn out not to be a candidate.
        if engram_graph::exclusion_for(path, i.facts, i.flags).is_some() {
            continue;
        }
        let lang = engram_graph::Lang::of(path);
        let facts = TierFacts {
            scanned: i.base.scanned.get(path).map(|row| row.lang.as_str()),
            has_scanner: lang.is_some(),
            language_coverage_pct: match lang.and_then(|l| coverage_pct.get(l.as_str())) {
                Some(pct) => *pct,
                None => 0,
            },
            flags: i.flags,
            framework_dir: engram_graph::entrypoints::in_framework_dir(path),
            import_graph_complete: complete,
            manifests_complete,
        };
        if let Some(candidate) = engram_graph::tier_for(path, &facts) {
            *tier_counts
                .entry(candidate.tier.count_key().to_owned())
                .or_default() += 1;
            candidates.push(wire::candidate(&candidate));
        }
    }

    let mut response_notes = vec![notes::dead_code_candidates(), notes::import_coverage()];
    if !i.ledger.complete {
        response_notes.push(notes::derivation_budget(
            i.ledger.files_read,
            i.ledger.files_needed,
            i.ledger.budget_files,
        ));
    }
    if !complete {
        response_notes.push(notes::import_graph_incomplete(
            i.base.coverage.scan_stale_files + i.base.coverage.scan_unscanned_files,
            i.base.coverage.scan_in_progress,
        ));
    }
    if coverage_pct
        .values()
        .any(|pct| *pct < engram_graph::TIER_A_COVERAGE_MIN)
    {
        response_notes.push(notes::language_under_covered());
    }
    if !manifests_complete {
        response_notes.push(notes::manifests_failed(
            u32::try_from(manifest_failures.len()).unwrap_or(u32::MAX),
        ));
    }

    HealthResult {
        dimension: HealthDimension::DeadCode.token().to_owned(),
        hotspots: None,
        ownership: None,
        dead_code: Some(DeadCode {
            candidates,
            excluded,
            tier_counts,
            entry_paths_dropped: i.facts.entry_paths_dropped,
            manifests_failed: u32::try_from(manifest_failures.len()).unwrap_or(u32::MAX),
            manifest_failures,
            lower_bound: !i.ledger.complete,
        }),
        trend: None,
        weights: None,
        maxima: None,
        lens: None,
        dimensions: wire::dimensions(&Dimensions::all()),
        // This dimension walks no history, so there is no reason for it to be unmeasured and no
        // window to report. Zero commits examined here would be the absence of a walk published
        // as a measurement of history.
        history_unmeasured_reason: None,
        history: None,
        limit_applied: Some(i.limit),
        derivation: wire::derivation(i.ledger),
        notes: response_notes,
        coverage: i.base.coverage.clone(),
    }
}

/// The statements a walk's own bounds require.
fn push_history_notes(into: &mut Vec<Note>, facts: &HistoryFacts) {
    if let Some(reason) = &facts.unmeasured_reason {
        into.push(notes::history_unmeasured(reason));
        return;
    }
    if facts.cap_hit {
        into.push(notes::history_capped(facts.commits_examined));
    }
    if facts.stopped_early {
        into.push(notes::history_stopped_early(facts.oldest_seen));
    }
}

fn elapsed_ms(started: std::time::Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::tests_support::{base_with, scan_row};
    use engram_git::CommitTouch;

    fn commit(
        email: &str,
        name: &str,
        at: i64,
        subject: &str,
        paths: &[&str],
        is_bulk: bool,
    ) -> CommitTouch {
        CommitTouch {
            commit: gix::ObjectId::empty_blob(gix::hash::Kind::Sha1),
            author_email: email.to_owned(),
            author_name: name.to_owned(),
            authored_at: at,
            subject: subject.to_owned(),
            paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            is_bulk,
        }
    }

    fn walked(commits: Vec<CommitTouch>) -> Walked {
        let examined = u32::try_from(commits.len()).unwrap_or(u32::MAX);
        Walked {
            oldest_seen: commits.iter().map(|c| c.authored_at).min(),
            commits,
            commits_examined: examined,
            cap_hit: false,
            stopped_early: false,
            unmeasured_reason: None,
        }
    }

    fn facts_for(walked: &Walked, window_days: u32) -> HistoryFacts {
        HistoryFacts {
            window_days,
            commits_examined: walked.commits_examined,
            cap_hit: walked.cap_hit,
            stopped_early: walked.stopped_early,
            oldest_seen: walked.oldest_seen,
            unmeasured_reason: walked.unmeasured_reason.clone(),
        }
    }

    fn no_fanout() -> engram_store::Fanout {
        engram_store::Fanout::default()
    }

    #[test]
    fn the_four_dimension_tokens_round_trip() {
        for d in HealthDimension::ALL {
            assert_eq!(HealthDimension::parse(d.token()), Some(d));
        }
        assert_eq!(HealthDimension::parse("blast"), None);
    }

    #[test]
    fn two_windows_produce_two_answers_and_neither_carries_the_others_numbers() {
        // Every response is computed in the request that asked for it, so the window on the
        // response is always the window of the data returned. There is no stored digest that
        // could be served under someone else's label.
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let narrow = walked(vec![commit("a@x", "A", 100, "work", &["src/a.rs"], false)]);
        let wide = walked(vec![
            commit("a@x", "A", 100, "work", &["src/a.rs"], false),
            commit("b@x", "B", 50, "more work", &["src/a.rs"], false),
        ]);

        let thirty = ownership_from(
            &base,
            &path_histories(&narrow),
            &facts_for(&narrow, 30),
            10,
            0,
        );
        let ninety = ownership_from(&base, &path_histories(&wide), &facts_for(&wide, 90), 10, 0);

        let thirty_history = thirty.history.unwrap();
        let ninety_history = ninety.history.unwrap();
        assert_eq!(thirty_history.window_days, 30);
        assert_eq!(ninety_history.window_days, 90);
        assert_eq!(thirty_history.commits_examined, 1);
        assert_eq!(ninety_history.commits_examined, 2);
        assert_eq!(thirty_history.window_follows, "git author date");
        assert_eq!(
            thirty.ownership.unwrap()[0].attributable_commits,
            1,
            "the narrow window's row counts only its own commits"
        );
    }

    #[test]
    fn a_row_with_nothing_measured_carries_no_composite_while_score_itself_still_returns_one() {
        let base = base_with(&["src/a.rs"], &[], 0, false);
        let unmeasured = Inputs::default();
        let computed = engram_graph::score(&unmeasured, &Maxima::default(), &Weights::default());
        assert_eq!(
            computed.weight_available_bp, 0,
            "the scoring function stays total"
        );

        let mut page = BTreeMap::new();
        page.insert("src/a.rs".to_owned(), unmeasured);
        let got = hotspots_from(&HotspotAssembly {
            base: &base,
            page: hotspot_page(&page, 10),
            bursts: BTreeMap::new(),
            observed_since: None,
            fanout_truncated: false,
            histories: &BTreeMap::new(),
            history: &facts_for(&walked(vec![]), 90),
            lens: None,
            limit: 10,
            build_ms: 0,
        });
        let row = &got.hotspots.as_ref().unwrap()[0];
        assert!(
            row.score.is_none(),
            "a composite over nothing would read as 'this file is fine'"
        );
        assert!(
            row.absence.as_ref().is_some_and(|r| !r.is_empty()),
            "and the absence carries its reason"
        );
    }

    #[test]
    fn weights_and_maxima_are_present_only_where_a_composite_is() {
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let empty = walked(vec![]);
        let facts = facts_for(&empty, 90);

        let mut page = BTreeMap::new();
        page.insert("src/a.rs".to_owned(), Inputs::default());
        let hot = hotspots_from(&HotspotAssembly {
            base: &base,
            page: hotspot_page(&page, 10),
            bursts: BTreeMap::new(),
            observed_since: None,
            fanout_truncated: false,
            histories: &BTreeMap::new(),
            history: &facts,
            lens: None,
            limit: 10,
            build_ms: 0,
        });
        assert!(hot.weights.is_some() && hot.maxima.is_some());
        assert!(hot.history.is_some());

        let own = ownership_from(&base, &BTreeMap::new(), &facts, 10, 0);
        let tr = trend_from(&base, &trend_of(&empty, 1_000_000), &facts, 0);
        for other in [&own, &tr] {
            assert!(
                other.weights.is_none(),
                "{}: no composite, no weights",
                other.dimension
            );
            assert!(
                other.maxima.is_none(),
                "{}: no composite, no maxima",
                other.dimension
            );
        }
        assert!(own.history.is_some(), "ownership walks history");
        assert!(tr.history.is_some(), "so does the trend");
    }

    #[test]
    fn a_dead_code_response_has_no_history_window_at_all() {
        // Zero commits examined here would be the absence of a walk published as a measurement
        // of history, which is the one thing this view does not do.
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);
        let got = dead_code_from(&DeadCodeInputs {
            base: &base,
            dependents: &BTreeMap::new(),
            facts: &facts,
            unreadable_manifests: &[],
            flags: &ContentFlags::default(),
            ledger: &Derivation::nothing(),
            limit: 500,
        });
        assert!(got.history.is_none());
        assert!(got.history_unmeasured_reason.is_none());
        assert!(got.weights.is_none() && got.maxima.is_none());
        assert_eq!(got.dimension, "dead_code");
    }

    #[test]
    fn a_lens_changes_the_leading_column_and_never_the_order() {
        let base = base_with(
            &["src/a.rs", "src/b.rs"],
            &[("src/a.rs", scan_row()), ("src/b.rs", scan_row())],
            0,
            false,
        );
        let mut inputs = BTreeMap::new();
        inputs.insert(
            "src/a.rs".to_owned(),
            Inputs {
                churn_commits: Some(1),
                dependents: Some(9),
                cochange_fanout: Some(1),
                fix_commits: Some(0),
                top_author_share: Some(50),
            },
        );
        inputs.insert(
            "src/b.rs".to_owned(),
            Inputs {
                churn_commits: Some(20),
                dependents: Some(0),
                cochange_fanout: Some(0),
                fix_commits: Some(3),
                top_author_share: Some(90),
            },
        );
        let empty = walked(vec![]);
        let facts = facts_for(&empty, 90);
        let assemble = |lens: Option<Dimension>| {
            hotspots_from(&HotspotAssembly {
                base: &base,
                page: hotspot_page(&inputs, 10),
                bursts: BTreeMap::new(),
                observed_since: None,
                fanout_truncated: false,
                histories: &BTreeMap::new(),
                history: &facts,
                lens,
                limit: 10,
                build_ms: 0,
            })
        };

        let plain = assemble(None);
        let lensed = assemble(Some(Dimension::Churn));
        assert!(plain.lens.is_none(), "omitting it is not a default");
        assert_eq!(lensed.lens.as_deref(), Some("churn"));
        let order = |r: &HealthResult| {
            r.hotspots
                .as_ref()
                .unwrap()
                .iter()
                .map(|row| row.path.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            order(&plain),
            order(&lensed),
            "the lens selects a column, and rank stays the only sort key"
        );
    }

    #[test]
    fn rank_is_the_only_sort_key_and_disagrees_with_the_composite() {
        // Built to disagree: the high-churn leaf scores well on the weighted mean while the hub
        // ranks higher on churn x dependents x fan-out. If the two were ever conflated, this
        // ordering would flip.
        let mut inputs = BTreeMap::new();
        inputs.insert(
            "leaf.rs".to_owned(),
            Inputs {
                churn_commits: Some(20),
                dependents: Some(1),
                cochange_fanout: Some(1),
                fix_commits: Some(10),
                top_author_share: Some(100),
            },
        );
        inputs.insert(
            "hub.rs".to_owned(),
            Inputs {
                churn_commits: Some(1),
                dependents: Some(10),
                cochange_fanout: Some(9),
                fix_commits: Some(0),
                top_author_share: Some(0),
            },
        );
        let page = hotspot_page(&inputs, 10);
        assert_eq!(page[0].0, "hub.rs", "rank puts the hub first");

        let maxima = Maxima::over(page.iter().map(|(_, i)| i));
        let weights = Weights::default();
        let by_score = {
            let mut rows: Vec<(String, u8)> = page
                .iter()
                .map(|(p, i)| (p.clone(), engram_graph::score(i, &maxima, &weights).value))
                .collect();
            rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            rows.into_iter().map(|(p, _)| p).collect::<Vec<_>>()
        };
        assert_ne!(
            by_score,
            page.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
            "the two numbers order the table differently, which is why only one of them does"
        );
    }

    #[test]
    fn an_unranked_row_sorts_after_every_ranked_one() {
        let mut inputs = BTreeMap::new();
        inputs.insert(
            "measured.rs".to_owned(),
            Inputs {
                churn_commits: Some(1),
                ..Inputs::default()
            },
        );
        inputs.insert("nothing.rs".to_owned(), Inputs::default());
        let page = hotspot_page(&inputs, 10);
        assert_eq!(page[0].0, "measured.rs");
        assert_eq!(page[1].0, "nothing.rs");
        assert!(engram_graph::hotspot_rank(&page[1].1).is_none());
    }

    #[test]
    fn a_burst_count_of_zero_is_a_measurement_and_an_unwatched_repository_is_not() {
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let mut page_inputs = BTreeMap::new();
        page_inputs.insert(
            "src/a.rs".to_owned(),
            Inputs {
                churn_commits: Some(1),
                ..Inputs::default()
            },
        );
        let empty = walked(vec![]);
        let facts = facts_for(&empty, 90);
        let assemble = |observed_since: Option<i64>, bursts: BTreeMap<String, u32>| {
            hotspots_from(&HotspotAssembly {
                base: &base,
                page: hotspot_page(&page_inputs, 10),
                bursts,
                observed_since,
                fanout_truncated: false,
                histories: &BTreeMap::new(),
                history: &facts,
                lens: None,
                limit: 10,
                build_ms: 0,
            })
        };

        let mut seeded = BTreeMap::new();
        seeded.insert("src/a.rs".to_owned(), 0u32);
        let watched = assemble(Some(42), seeded);
        assert_eq!(
            watched.hotspots.as_ref().unwrap()[0].engram_bursts,
            Some(0),
            "a watched repository always has an answer for a path"
        );
        assert_eq!(
            watched.history.as_ref().unwrap().engram_observed_since,
            Some(42)
        );

        let never = assemble(None, BTreeMap::new());
        assert_eq!(
            never.hotspots.as_ref().unwrap()[0].engram_bursts,
            None,
            "nothing observed at all is the one reason this is unmeasured"
        );
        assert!(
            never
                .history
                .as_ref()
                .unwrap()
                .engram_observed_since
                .is_none()
        );
    }

    #[test]
    fn a_truncated_fanout_makes_the_dimension_absent_for_every_row() {
        let base = base_with(
            &["src/a.rs", "src/b.rs"],
            &[("src/a.rs", scan_row()), ("src/b.rs", scan_row())],
            0,
            false,
        );
        let empty = walked(vec![]);
        let facts = facts_for(&empty, 90);
        let mut truncated = engram_store::Fanout {
            truncated: true,
            ..Default::default()
        };
        truncated.per_path.insert("src/a.rs".to_owned(), 7);

        let inputs = hotspot_inputs(
            &base,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &truncated,
            &facts,
            Some(1),
        );
        assert!(
            inputs.values().all(|i| i.cochange_fanout.is_none()),
            "a count that is short for an unknown subset is published for nobody"
        );

        let got = hotspots_from(&HotspotAssembly {
            base: &base,
            page: hotspot_page(&inputs, 10),
            bursts: BTreeMap::new(),
            observed_since: None,
            fanout_truncated: true,
            histories: &BTreeMap::new(),
            history: &facts,
            lens: None,
            limit: 10,
            build_ms: 0,
        });
        assert!(
            got.notes
                .iter()
                .any(|n| n.blind_spot.contains("lower bound")),
            "and the response says why"
        );
    }

    #[test]
    fn an_unscanned_file_has_no_dependent_count_and_a_scanned_one_measures_zero() {
        let base = base_with(
            &["src/a.rs", "Thing.java"],
            &[("src/a.rs", scan_row())],
            0,
            false,
        );
        let empty = walked(vec![]);
        let facts = facts_for(&empty, 90);
        let inputs = hotspot_inputs(
            &base,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &no_fanout(),
            &facts,
            Some(1),
        );
        assert_eq!(inputs["src/a.rs"].dependents, Some(0));
        assert!(
            !inputs.contains_key("Thing.java"),
            "a file with nothing measured at all gets no row rather than five absences"
        );
    }

    #[test]
    fn an_unusable_history_makes_the_history_dimensions_absent_rather_than_zero() {
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let facts = HistoryFacts {
            window_days: 90,
            commits_examined: 0,
            cap_hit: false,
            stopped_early: false,
            oldest_seen: None,
            unmeasured_reason: Some("no commits on HEAD".to_owned()),
        };
        let inputs = hotspot_inputs(
            &base,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &no_fanout(),
            &facts,
            Some(1),
        );
        let row = &inputs["src/a.rs"];
        assert!(row.churn_commits.is_none() && row.fix_commits.is_none());
        assert_eq!(
            row.dependents,
            Some(0),
            "the import graph is unaffected by git being unreadable"
        );

        let got = hotspots_from(&HotspotAssembly {
            base: &base,
            page: hotspot_page(&inputs, 10),
            bursts: BTreeMap::new(),
            observed_since: None,
            fanout_truncated: false,
            histories: &BTreeMap::new(),
            history: &facts,
            lens: None,
            limit: 10,
            build_ms: 0,
        });
        assert_eq!(
            got.history_unmeasured_reason.as_deref(),
            Some("no commits on HEAD")
        );
        assert!(
            got.notes
                .iter()
                .any(|n| n.blind_spot.contains("no commits on HEAD"))
        );
    }

    fn no_commits_on_head() -> HistoryFacts {
        HistoryFacts {
            window_days: 90,
            commits_examined: 0,
            cap_hit: false,
            stopped_early: false,
            oldest_seen: None,
            unmeasured_reason: Some("no commits on HEAD".to_owned()),
        }
    }

    #[test]
    fn an_unmeasured_history_publishes_no_trend_and_no_ownership_rows() {
        // M1 / design E-12: twelve zero-commit weeks and an empty ownership table under a
        // complete ledger read as measurements of a history nobody walked.
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let facts = no_commits_on_head();
        let trend = trend_from(&base, &trend_of(&Walked::default(), 1_000_000), &facts, 0);
        assert!(trend.trend.is_none(), "no walk, no weeks");
        assert!(trend.history.is_none(), "no walk, no window");
        assert_eq!(
            trend.history_unmeasured_reason.as_deref(),
            Some("no commits on HEAD")
        );

        let ownership = ownership_from(&base, &BTreeMap::new(), &facts, 10, 0);
        assert!(ownership.ownership.is_none(), "no walk, no table");
        assert!(ownership.history.is_none());
        assert_eq!(
            ownership.history_unmeasured_reason.as_deref(),
            Some("no commits on HEAD")
        );

        // And with a usable history the same calls still publish their measurement.
        let usable = facts_for(&walked(vec![]), 90);
        assert!(
            trend_from(&base, &trend_of(&Walked::default(), 1_000_000), &usable, 0)
                .trend
                .is_some()
        );
        assert!(
            ownership_from(&base, &BTreeMap::new(), &usable, 10, 0)
                .ownership
                .is_some()
        );
    }

    #[test]
    fn an_unmeasured_history_leaves_bulk_exclusions_unmeasured() {
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let assemble = |facts: &HistoryFacts| {
            let inputs = hotspot_inputs(
                &base,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &no_fanout(),
                facts,
                Some(1),
            );
            hotspots_from(&HotspotAssembly {
                base: &base,
                page: hotspot_page(&inputs, 10),
                bursts: BTreeMap::new(),
                observed_since: Some(1),
                fanout_truncated: false,
                histories: &BTreeMap::new(),
                history: facts,
                lens: None,
                limit: 10,
                build_ms: 0,
            })
        };
        let unmeasured = assemble(&no_commits_on_head());
        let row = &unmeasured.hotspots.as_ref().unwrap()[0];
        assert_eq!(row.commits_excluded_as_bulk, None, "never measured");
        assert!(unmeasured.history.is_none());

        let measured = assemble(&facts_for(&walked(vec![]), 90));
        let row = &measured.hotspots.as_ref().unwrap()[0];
        assert_eq!(
            row.commits_excluded_as_bulk,
            Some(0),
            "walked, and no bulk commit touched it"
        );
        assert!(measured.history.is_some());
    }

    #[test]
    fn a_file_touched_only_by_a_bulk_commit_has_no_attributable_owner() {
        let w = walked(vec![commit(
            "bot@x",
            "Bot",
            100,
            "reformat everything",
            &["src/a.rs"],
            true,
        )]);
        let histories = path_histories(&w);
        let got = ownership_of("src/a.rs", &histories["src/a.rs"]);
        assert!(!got.attributable);
        assert_eq!(got.attributable_commits, 0);
        assert_eq!(got.commits_excluded_as_bulk, 1);
        assert!(got.bus_factor.is_none(), "nothing to count");
        assert!(
            got.reason_unattributable
                .as_ref()
                .is_some_and(|r| r.contains("bulk")),
            "the row stays, with the reason"
        );
        assert!(
            got.authors.is_empty(),
            "a bulk commit is never attributed to its committer"
        );
    }

    #[test]
    fn ownership_is_a_distribution_with_a_defined_bus_factor() {
        let w = walked(vec![
            commit("a@x", "A", 300, "one", &["src/a.rs"], false),
            commit("A@X", "A Renamed", 400, "two", &["src/a.rs"], false),
            commit("b@x", "B", 200, "three", &["src/a.rs"], false),
        ]);
        let got = ownership_of("src/a.rs", &path_histories(&w)["src/a.rs"]);
        assert_eq!(
            got.authors.len(),
            2,
            "the email is case-folded for grouping, so A@X and a@x are one identity"
        );
        assert_eq!(got.authors[0].commits, 2);
        assert_eq!(
            got.authors[0].name, "A Renamed",
            "the display name is what the most recent commit used"
        );
        assert_eq!(got.authors[0].share_pct, 66);
        assert_eq!(got.attributable_commits, 3);
        assert_eq!(
            got.bus_factor,
            Some(1),
            "two of three commits is already half"
        );
    }

    #[test]
    fn the_trend_buckets_twelve_weeks_and_states_its_bounds() {
        let now = 100 * 86_400;
        let week = 7 * 86_400;
        let w = walked(vec![
            commit("a@x", "A", now - week, "fix a crash", &["src/a.rs"], false),
            commit("a@x", "A", now - week, "feature", &["src/b.rs"], false),
            commit("bot@x", "Bot", now - week, "reformat", &["src/c.rs"], true),
            // Older than the trend's span, so it is outside every bucket.
            commit("a@x", "A", now - 40 * week, "ancient", &["src/d.rs"], false),
        ]);
        let got = trend_of(&w, now);
        assert_eq!(got.bucket_count, 12);
        assert_eq!(got.bucket_days, 7);
        assert_eq!(got.buckets.len(), 12);
        assert_eq!(got.commits_cap, HistoryBounds::default().max_commits);
        assert_eq!(got.commits_examined, 4);

        let last = got.buckets.last().unwrap();
        assert_eq!(last.commits, 2, "the two non-bulk commits in the last week");
        assert_eq!(last.fix_commits, 1);
        assert_eq!(last.bulk_commits_excluded, 1);
        assert_eq!(
            last.files_touched, 2,
            "the bulk commit's file is not counted"
        );
        assert_eq!(
            got.buckets.iter().map(|b| b.commits).sum::<u32>(),
            2,
            "the out-of-span commit is in no bucket"
        );
        for pair in got.buckets.windows(2) {
            assert_eq!(pair[0].ends_at, pair[1].starts_at, "buckets abut exactly");
        }
    }

    #[test]
    fn a_capped_walk_publishes_exact_counts_and_says_they_are_lower_bounds() {
        // The one case where an incomplete input is still published: the cap truncates the
        // window uniformly for every row, which `cap_hit` states exactly, so withdrawing the
        // whole dimension would destroy it to say something already said.
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let facts = HistoryFacts {
            window_days: 90,
            commits_examined: 2_000,
            cap_hit: true,
            stopped_early: false,
            oldest_seen: Some(5),
            unmeasured_reason: None,
        };
        let mut histories = BTreeMap::new();
        histories.insert(
            "src/a.rs".to_owned(),
            PathHistory {
                commits: 7,
                ..PathHistory::default()
            },
        );
        let inputs = hotspot_inputs(
            &base,
            &histories,
            &BTreeMap::new(),
            &no_fanout(),
            &facts,
            Some(1),
        );
        assert_eq!(
            inputs["src/a.rs"].churn_commits,
            Some(7),
            "an exact count over the commits examined"
        );

        let got = hotspots_from(&HotspotAssembly {
            base: &base,
            page: hotspot_page(&inputs, 10),
            bursts: BTreeMap::new(),
            observed_since: None,
            fanout_truncated: false,
            histories: &histories,
            history: &facts,
            lens: None,
            limit: 10,
            build_ms: 0,
        });
        assert!(got.history.as_ref().unwrap().cap_hit);
        assert!(
            got.notes
                .iter()
                .any(|n| n.blind_spot.contains("lower bound")),
            "and the response says the window was truncated"
        );
    }

    #[test]
    fn a_uniform_dimension_is_measured_and_says_it_cannot_rank() {
        // The common shape for a freshly imported repository: one bulk commit, so every file
        // has `churn_commits: Some(0)` and the maximum is zero.
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let mut inputs = BTreeMap::new();
        inputs.insert(
            "src/a.rs".to_owned(),
            Inputs {
                churn_commits: Some(0),
                dependents: Some(0),
                cochange_fanout: Some(0),
                fix_commits: Some(0),
                top_author_share: Some(0),
            },
        );
        let empty = walked(vec![]);
        let got = hotspots_from(&HotspotAssembly {
            base: &base,
            page: hotspot_page(&inputs, 10),
            bursts: BTreeMap::new(),
            observed_since: None,
            fanout_truncated: false,
            histories: &BTreeMap::new(),
            history: &facts_for(&empty, 90),
            lens: None,
            limit: 10,
            build_ms: 0,
        });
        let row = &got.hotspots.as_ref().unwrap()[0];
        let score = row
            .score
            .as_ref()
            .expect("measured, so there is a composite");
        assert_eq!(score.weight_available_bp, engram_graph::WEIGHT_TOTAL_BP);
        assert!(
            score.unmeasured.is_empty(),
            "uniform is measured, not missing"
        );
        assert!(
            got.notes
                .iter()
                .any(|n| n.blind_spot.contains("no ranking information")),
            "and the view says a uniform dimension cannot rank anything"
        );
    }

    #[test]
    fn an_unmeasured_dimension_is_never_called_uniform() {
        // M2: `Maxima::over` folded `None` into 0, so a dimension nobody measured had a maximum
        // of 0 and the response said it was "measured for every file … and identical".
        let base = base_with(
            &["src/a.rs", "src/b.rs"],
            &[("src/a.rs", scan_row()), ("src/b.rs", scan_row())],
            0,
            false,
        );
        let facts = HistoryFacts {
            window_days: 90,
            commits_examined: 0,
            cap_hit: false,
            stopped_early: false,
            oldest_seen: None,
            unmeasured_reason: Some("no commits on HEAD".to_owned()),
        };
        let truncated = engram_store::Fanout {
            truncated: true,
            ..Default::default()
        };
        let mut deps = BTreeMap::new();
        deps.insert("src/b.rs".to_owned(), 1);
        let inputs = hotspot_inputs(&base, &BTreeMap::new(), &deps, &truncated, &facts, Some(1));
        let got = hotspots_from(&HotspotAssembly {
            base: &base,
            page: hotspot_page(&inputs, 10),
            bursts: BTreeMap::new(),
            observed_since: Some(1),
            fanout_truncated: true,
            histories: &BTreeMap::new(),
            history: &facts,
            lens: None,
            limit: 10,
            build_ms: 0,
        });
        let uniform: Vec<&str> = got
            .notes
            .iter()
            .filter(|n| n.blind_spot.contains("no ranking information"))
            .map(|n| n.subject.as_str())
            .collect();
        assert!(
            uniform.is_empty(),
            "nothing measured here is uniform; these were never measured: {uniform:?}"
        );
        let m = got.maxima.expect("hotspots publish their maxima");
        assert_eq!(m.churn_commits, None);
        assert_eq!(m.fix_commits, None);
        assert_eq!(m.top_author_share, None);
        assert_eq!(m.cochange_fanout, None);
        assert_eq!(m.dependents, Some(1), "the one dimension that was measured");
        let row = &got.hotspots.as_ref().unwrap()[0];
        let parts = &row.score.as_ref().expect("dependents is measured").parts;
        assert!(
            parts
                .iter()
                .filter(|p| p.dimension != "dependents")
                .all(|p| p.max.is_none()),
            "an unmeasured dimension has no denominator: {parts:?}"
        );
    }

    #[test]
    fn co_change_fan_out_is_unmeasured_before_engram_has_observed_a_burst() {
        let base = base_with(&["src/a.rs"], &[("src/a.rs", scan_row())], 0, false);
        let empty = walked(vec![]);
        let facts = facts_for(&empty, 90);
        let before = hotspot_inputs(
            &base,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &no_fanout(),
            &facts,
            None,
        );
        assert_eq!(
            before["src/a.rs"].cochange_fanout, None,
            "no burst observed, so co-change was never measured"
        );
        let after = hotspot_inputs(
            &base,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &no_fanout(),
            &facts,
            Some(1),
        );
        assert_eq!(after["src/a.rs"].cochange_fanout, Some(0));
    }

    fn java_and_rust_tree() -> Base {
        base_with(
            &["src/orphan.rs", "src/main.rs", "Thing.java"],
            &[("src/orphan.rs", scan_row()), ("src/main.rs", scan_row())],
            0,
            false,
        )
    }

    #[test]
    fn an_unreadable_manifest_is_named_on_the_dead_code_response() {
        // M3: the dead-code read loop dropped a failed manifest read silently.
        struct Reader;
        impl derive::BlobReader for Reader {
            fn size(&self, _path: &str, _oid: gix::ObjectId) -> Result<u64, String> {
                Ok(32)
            }
            fn read(&self, path: &str, _oid: gix::ObjectId) -> Result<Vec<u8>, String> {
                if path == "Cargo.toml" {
                    Err("object not found".to_owned())
                } else {
                    Ok(b"{}".to_vec())
                }
            }
        }
        let base = base_with(
            &["Cargo.toml", "src/orphan.rs"],
            &[("src/orphan.rs", scan_row())],
            0,
            false,
        );
        let oids: BTreeMap<&str, gix::ObjectId> = base
            .tree
            .entries
            .iter()
            .map(|(p, oid)| (p.as_str(), *oid))
            .collect();
        let wanted = engram_graph::manifests::manifest_paths(&base.tree.paths);
        let (texts, unreadable) = derive::read_manifests(&Reader, &wanted, &oids);
        assert!(texts.is_empty());
        assert_eq!(unreadable.len(), 1);
        let facts = engram_graph::tree_facts(&texts, &base.tree.paths);
        let mut flags = ContentFlags::default();
        flags.note_file("src/orphan.rs", "pub fn lonely() {}\n");
        let got = dead_code_from(&DeadCodeInputs {
            base: &base,
            dependents: &BTreeMap::new(),
            facts: &facts,
            unreadable_manifests: &unreadable,
            flags: &flags,
            ledger: &Derivation::nothing(),
            limit: 500,
        });
        let dead = got.dead_code.unwrap();
        assert_eq!(dead.manifests_failed, 1);
        assert_eq!(dead.manifest_failures[0].manifest, "Cargo.toml");
        assert!(
            dead.manifest_failures[0]
                .reason
                .contains("object not found"),
            "{:?}",
            dead.manifest_failures
        );
        assert!(got.notes.iter().any(|n| n.subject == "entry points"));
    }

    #[test]
    fn a_failed_manifest_keeps_every_candidate_out_of_tier_a() {
        let base = java_and_rust_tree();
        // A truncated package.json: a parse failure lands in `facts.failures`.
        let facts = engram_graph::tree_facts(
            &[(
                "package.json".to_owned(),
                "{\"bin\": {\"t\": \"tool.js\"".to_owned(),
            )],
            &base.tree.paths,
        );
        assert!(!facts.failures.is_empty(), "the fixture must fail to parse");
        let mut flags = ContentFlags::default();
        flags.note_file("src/orphan.rs", "pub fn lonely() {}\n");
        let got = dead_code_from(&DeadCodeInputs {
            base: &base,
            dependents: &BTreeMap::new(),
            facts: &facts,
            unreadable_manifests: &[],
            flags: &flags,
            ledger: &Derivation::nothing(),
            limit: 500,
        });
        let dead = got.dead_code.unwrap();
        assert!(dead.manifests_failed >= 1);
        let orphan = dead
            .candidates
            .iter()
            .find(|c| c.path == "src/orphan.rs")
            .expect("still a candidate");
        assert_eq!(orphan.tier.as_deref(), Some("b"), "{orphan:?}");
        assert!(orphan.reason.contains("manifest"), "{}", orphan.reason);
        assert!(!dead.tier_counts.contains_key("a"));
    }

    #[test]
    fn dead_code_excludes_entry_points_and_names_the_rule() {
        let base = java_and_rust_tree();
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);
        let mut flags = ContentFlags::default();
        flags.note_file("src/orphan.rs", "pub fn lonely() {}\n");

        let got = dead_code_from(&DeadCodeInputs {
            base: &base,
            dependents: &BTreeMap::new(),
            facts: &facts,
            unreadable_manifests: &[],
            flags: &flags,
            ledger: &Derivation::nothing(),
            limit: 500,
        });
        let dead = got.dead_code.unwrap();
        assert!(
            dead.excluded
                .iter()
                .any(|e| e.path == "src/main.rs" && !e.reason.is_empty()),
            "an entry point is excluded with the rule that fired: {:?}",
            dead.excluded
        );
        let orphan = dead
            .candidates
            .iter()
            .find(|c| c.path == "src/orphan.rs")
            .expect("the unreferenced module is a candidate");
        assert_eq!(orphan.tier.as_deref(), Some("a"));
        let java = dead
            .candidates
            .iter()
            .find(|c| c.path == "Thing.java")
            .expect("a file with no scanner is still listed");
        assert_eq!(java.tier.as_deref(), Some("c"));
        assert!(
            java.reason.contains("scanner") || java.reason.contains("scanned"),
            "{}",
            java.reason
        );
        assert!(
            got.notes
                .iter()
                .any(|n| n.subject == "dead-code candidates"),
            "and the list is always qualified as candidates"
        );
    }

    #[test]
    fn no_candidate_reaches_tier_a_while_the_import_graph_is_incomplete() {
        // Candidacy is a claim about *other* files' inbound edges, so it cannot be asserted
        // about any file until those scans have happened.
        let paths = ["src/orphan.rs", "Thing.java"];
        let scanned = [("src/orphan.rs", scan_row())];
        let mut flags = ContentFlags::default();
        flags.note_file("src/orphan.rs", "pub fn lonely() {}\n");

        let complete = base_with(&paths, &scanned, 0, false);
        let running = base_with(&paths, &scanned, 0, true);
        let stale = base_with(&paths, &scanned, 3, false);

        let answer = |base: &Base| {
            let facts = engram_graph::tree_facts(&[], &base.tree.paths);
            dead_code_from(&DeadCodeInputs {
                base,
                dependents: &BTreeMap::new(),
                facts: &facts,
                unreadable_manifests: &[],
                flags: &flags,
                ledger: &Derivation::nothing(),
                limit: 500,
            })
            .dead_code
            .unwrap()
        };

        let whole = answer(&complete);
        assert_eq!(
            whole
                .candidates
                .iter()
                .find(|c| c.path == "src/orphan.rs")
                .unwrap()
                .tier
                .as_deref(),
            Some("a"),
            "a complete graph does produce tier a"
        );

        for partial in [answer(&running), answer(&stale)] {
            let orphan = partial
                .candidates
                .iter()
                .find(|c| c.path == "src/orphan.rs")
                .unwrap();
            assert!(orphan.tier.is_none(), "no tier may be claimed yet");
            assert!(
                orphan.reason.contains("re-derived") || orphan.reason.contains("derived"),
                "{}",
                orphan.reason
            );
            assert_eq!(
                partial.tier_counts.get("unclassified").copied(),
                Some(1),
                "and it is counted as unclassified"
            );
            assert_eq!(
                partial
                    .candidates
                    .iter()
                    .find(|c| c.path == "Thing.java")
                    .unwrap()
                    .tier
                    .as_deref(),
                Some("c"),
                "ignorance about the file itself is unaffected"
            );
            assert_eq!(
                partial.excluded.len(),
                whole.excluded.len(),
                "and the exclusions do not move"
            );
        }
    }

    #[test]
    fn the_incomplete_graph_note_counts_stale_and_never_scanned_files_together() {
        let base = base_with(
            &["src/orphan.rs", "src/never.rs"],
            &[("src/orphan.rs", scan_row())],
            3,
            false,
        );
        assert_eq!(base.coverage.scan_stale_files, 3);
        assert_eq!(base.coverage.scan_unscanned_files, 1);
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);
        let got = dead_code_from(&DeadCodeInputs {
            base: &base,
            dependents: &BTreeMap::new(),
            facts: &facts,
            unreadable_manifests: &[],
            flags: &ContentFlags::default(),
            ledger: &Derivation::nothing(),
            limit: 500,
        });
        let note = got
            .notes
            .iter()
            .find(|n| n.subject == "import edges" && n.derived_from.contains("older scanner"))
            .expect("an incomplete graph says how much is left");
        assert!(note.derived_from.contains('4'), "{}", note.derived_from);
    }

    #[test]
    fn a_budget_stopped_dead_code_page_says_its_tier_counts_are_lower_bounds() {
        let paths: Vec<String> = (0..3).map(|i| format!("src/f{i}.rs")).collect();
        let listed: Vec<&str> = paths.iter().map(String::as_str).collect();
        let scanned: Vec<(&str, engram_store::ScanRow)> =
            listed.iter().map(|p| (*p, scan_row())).collect();
        let base = base_with(&listed, &scanned, 0, false);
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);
        let mut flags = ContentFlags::default();
        flags.note_file("src/f0.rs", "pub fn lonely() {}\n");
        let mut stopped = Derivation {
            files_needed: 3,
            files_read: 1,
            files_over_budget: 2,
            budget_files: 1,
            budget_exhausted: true,
            ..Derivation::default()
        };
        stopped.settle();
        let at = |ledger: &Derivation| {
            dead_code_from(&DeadCodeInputs {
                base: &base,
                dependents: &BTreeMap::new(),
                facts: &facts,
                unreadable_manifests: &[],
                flags: &flags,
                ledger,
                limit: 500,
            })
            .dead_code
            .unwrap()
        };
        let partial = at(&stopped);
        assert!(partial.lower_bound);
        assert_eq!(
            partial.tier_counts.get("a").copied(),
            Some(1),
            "published, not dropped"
        );
        assert!(!at(&Derivation::nothing()).lower_bound);
    }

    #[test]
    fn a_budget_stopped_dead_code_page_classifies_nothing_it_did_not_read() {
        // Five candidates, a two-file budget: two are classified, three carry `tier: null`
        // under `unclassified`, and the budget is named. A tier claimed for a file this request
        // never read is the failure this rules out.
        let paths: Vec<String> = (0..5).map(|i| format!("src/f{i}.rs")).collect();
        let listed: Vec<&str> = paths.iter().map(String::as_str).collect();
        let scanned: Vec<(&str, engram_store::ScanRow)> =
            listed.iter().map(|p| (*p, scan_row())).collect();
        let base = base_with(&listed, &scanned, 0, false);
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);

        // The real derivation loop, under a two-file budget.
        struct Reader;
        impl derive::BlobReader for Reader {
            fn size(&self, _path: &str, _oid: gix::ObjectId) -> Result<u64, String> {
                Ok(32)
            }
            fn read(&self, _path: &str, _oid: gix::ObjectId) -> Result<Vec<u8>, String> {
                Ok(b"pub fn lonely() {}\n".to_vec())
            }
        }
        let needed: Vec<(String, gix::ObjectId)> = paths
            .iter()
            .map(|p| (p.clone(), gix::ObjectId::empty_blob(gix::hash::Kind::Sha1)))
            .collect();
        let (flags, ledger) = derive::derive_flags(&needed, Budget::dead_code(2), &Reader);
        assert_eq!(ledger.files_read, 2);
        assert_eq!(ledger.files_over_budget, 3);
        assert!(!ledger.complete);

        let got = dead_code_from(&DeadCodeInputs {
            base: &base,
            dependents: &BTreeMap::new(),
            facts: &facts,
            unreadable_manifests: &[],
            flags: &flags,
            ledger: &ledger,
            limit: 500,
        });
        assert_eq!(got.derivation.files_read, 2);
        assert_eq!(got.derivation.files_over_budget, 3);
        assert!(!got.derivation.complete);

        let dead = got.dead_code.unwrap();
        assert_eq!(dead.tier_counts.get("unclassified").copied(), Some(3));
        assert_eq!(
            dead.candidates.iter().filter(|c| c.tier.is_none()).count(),
            3
        );
        assert!(
            dead.candidates
                .iter()
                .filter(|c| c.tier.is_none())
                .all(|c| !c.reason.is_empty()),
            "every unclassified row says why"
        );
        assert!(
            got.notes
                .iter()
                .any(|n| n.subject == "derivation budget" && n.derived_from.contains("2 of 5")),
            "and the budget is named"
        );
    }

    #[test]
    fn empty_but_complete_and_empty_but_incomplete_are_two_different_statements() {
        // The same zero-row answer, twice, with two different reasons — and the reasons are on
        // the response as data, so the CLI and the UI cannot render them the same way.
        let base = base_with(&["src/main.rs"], &[("src/main.rs", scan_row())], 0, false);
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);
        let mut flags = ContentFlags::default();
        flags.note_file("src/main.rs", "fn main() {}\n");

        let answer = |ledger: &Derivation| {
            dead_code_from(&DeadCodeInputs {
                base: &base,
                dependents: &BTreeMap::new(),
                facts: &facts,
                unreadable_manifests: &[],
                flags: &flags,
                ledger,
                limit: 500,
            })
        };
        let mut incomplete = Derivation {
            files_needed: 1,
            files_over_budget: 1,
            budget_files: 0,
            budget_exhausted: true,
            ..Derivation::default()
        };
        incomplete.settle();

        let looked = answer(&Derivation::nothing());
        let gave_up = answer(&incomplete);
        assert!(looked.dead_code.as_ref().unwrap().candidates.is_empty());
        assert!(gave_up.dead_code.as_ref().unwrap().candidates.is_empty());
        assert!(looked.derivation.complete);
        assert!(!gave_up.derivation.complete);
        let subjects = |r: &HealthResult| {
            r.notes
                .iter()
                .map(|n| n.subject.clone())
                .collect::<Vec<_>>()
        };
        assert_ne!(
            subjects(&looked),
            subjects(&gave_up),
            "an emptiness we measured must not read like one we ran out of budget for"
        );
    }

    #[test]
    fn language_coverage_is_a_share_per_language() {
        let base = base_with(&["a.rs", "b.rs", "c.py"], &[("a.rs", scan_row())], 0, false);
        let got = language_coverage(&base);
        assert_eq!(got.get("rust").copied(), Some(50));
        assert_eq!(got.get("python").copied(), Some(0));
    }

    #[test]
    fn an_under_covered_language_says_so_rather_than_implying_a_finding() {
        let base = base_with(&["a.rs", "b.rs"], &[("a.rs", scan_row())], 0, false);
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);
        let got = dead_code_from(&DeadCodeInputs {
            base: &base,
            dependents: &BTreeMap::new(),
            facts: &facts,
            unreadable_manifests: &[],
            flags: &ContentFlags::default(),
            ledger: &Derivation::nothing(),
            limit: 500,
        });
        assert!(
            got.notes.iter().any(|n| n.subject == "import coverage"),
            "coverage travels with every dead-code answer"
        );
        assert!(
            got.notes
                .iter()
                .any(|n| n.blind_spot.contains("ignorance") || n.blind_spot.contains("most of")),
            "{:?}",
            got.notes
        );
    }

    #[test]
    fn a_file_with_an_inbound_edge_is_not_a_candidate() {
        let base = base_with(
            &["src/a.rs", "src/b.rs"],
            &[("src/a.rs", scan_row()), ("src/b.rs", scan_row())],
            0,
            false,
        );
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);
        let mut dependents = BTreeMap::new();
        dependents.insert("src/b.rs".to_owned(), 1);
        let page = dead_code_page(&base, &dependents, &facts, 500);
        assert_eq!(page, vec!["src/a.rs".to_owned()]);
    }

    #[test]
    fn the_candidate_page_is_bounded_and_ordered_before_anything_is_read() {
        let paths: Vec<String> = (0..10).map(|i| format!("src/f{i}.rs")).collect();
        let listed: Vec<&str> = paths.iter().map(String::as_str).collect();
        let base = base_with(&listed, &[], 0, false);
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);
        let page = dead_code_page(&base, &BTreeMap::new(), &facts, 3);
        assert_eq!(page.len(), 3, "bounded by the page the caller asked for");
        assert_eq!(page, vec!["src/f0.rs", "src/f1.rs", "src/f2.rs"]);
    }

    #[test]
    fn a_generated_file_becomes_an_exclusion_once_it_has_been_read() {
        let base = base_with(&["src/gen.rs"], &[("src/gen.rs", scan_row())], 0, false);
        let facts = engram_graph::tree_facts(&[], &base.tree.paths);

        let unread = dead_code_from(&DeadCodeInputs {
            base: &base,
            dependents: &BTreeMap::new(),
            facts: &facts,
            unreadable_manifests: &[],
            flags: &ContentFlags::default(),
            ledger: &Derivation::nothing(),
            limit: 500,
        });
        assert_eq!(
            unread.dead_code.as_ref().unwrap().candidates.len(),
            1,
            "before the read it is a candidate"
        );

        let mut flags = ContentFlags::default();
        flags.note_file("src/gen.rs", "// @generated by a tool\npub fn f() {}\n");
        let read = dead_code_from(&DeadCodeInputs {
            base: &base,
            dependents: &BTreeMap::new(),
            facts: &facts,
            unreadable_manifests: &[],
            flags: &flags,
            ledger: &Derivation::nothing(),
            limit: 500,
        });
        let dead = read.dead_code.unwrap();
        assert!(dead.candidates.is_empty());
        assert_eq!(dead.excluded.len(), 1);
        assert!(!dead.excluded[0].rule.is_empty());
    }
}
