//! The health composite, the hotspot rank, and the two heuristics the history view leans on.
//!
//! # Two numbers, and only one of them orders the table
//!
//! The **hotspot rank** is churn × dependents × co-change fan-out, the three factors shown
//! individually beside it. The **score** is a weighted mean over five normalised dimensions.
//! They answer different questions and they disagree on real repositories, which is why both are
//! published and exactly one of them sorts: [`hotspot_rank`]. Conflating the two later would be
//! easy and silent, so a test asserts the returned order is the rank order and *not* the score
//! order on a fixture built to make them differ.
//!
//! # `None` is not zero, and the type says so
//!
//! Every input is an `Option`. `None` means **not measured** — an unscanned language, a
//! repository with no git history, a dimension whose budget was exhausted — and it is dropped
//! from the numerator *and* the denominator, leaving `weight_available_bp` below
//! `WEIGHT_TOTAL_BP` so a partial score is visibly partial. A measured zero is `Some(0)`, stays
//! in both, and contributes nothing. The two produce different `Score`s, and that is asserted.
//!
//! # `unmeasured` versus `not_covered`
//!
//! Two genuinely different ideas, one name each:
//!
//! - **`unmeasured`** — Engram has this dimension, but not for this file.
//! - **`not_covered`** — Engram does not implement this dimension at all, and never pretends to.
//!   [`Dimensions::not_covered`] is a non-empty constant list and there is no code path here
//!   that can emit a number for any entry on it.

use std::collections::BTreeSet;

/// The five dimensions the composite is built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Dimension {
    Churn,
    Dependents,
    CoChangeFanout,
    FixHistory,
    OwnershipConcentration,
}

impl Dimension {
    /// Every dimension, in the order `Score::parts` reports them.
    pub const ALL: [Self; 5] = [
        Self::Churn,
        Self::Dependents,
        Self::CoChangeFanout,
        Self::FixHistory,
        Self::OwnershipConcentration,
    ];

    /// The wire token, which is also the accepted value of `--lens`.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Churn => "churn",
            Self::Dependents => "dependents",
            Self::CoChangeFanout => "cochange_fanout",
            Self::FixHistory => "fix_history",
            Self::OwnershipConcentration => "ownership",
        }
    }

    /// The display name. Separate from the token because a heading with spaces is not a CLI
    /// value, and one string doing both jobs ends up wrong for both.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Churn => "Churn",
            Self::Dependents => "Dependents",
            Self::CoChangeFanout => "Co-change fan-out",
            Self::FixHistory => "Fix history",
            Self::OwnershipConcentration => "Ownership concentration",
        }
    }

    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.token() == token)
    }
}

/// One file's measured inputs. `None` means **not measured**, never zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Inputs {
    /// Non-bulk git commits touching the file in the window.
    pub churn_commits: Option<u32>,
    /// Inbound `file_import` edges.
    pub dependents: Option<u32>,
    /// Distinct co-change partners, unfiltered by the import graph.
    pub cochange_fanout: Option<u32>,
    /// Non-bulk commits in the window whose subject matches [`looks_like_a_fix`].
    pub fix_commits: Option<u32>,
    /// Top author's share of attributable commits, 0..=100.
    pub top_author_share: Option<u8>,
}

impl Inputs {
    /// The raw value for one dimension, so callers do not re-derive the mapping.
    #[must_use]
    pub const fn raw(&self, d: Dimension) -> Option<u32> {
        match d {
            Dimension::Churn => self.churn_commits,
            Dimension::Dependents => self.dependents,
            Dimension::CoChangeFanout => self.cochange_fanout,
            Dimension::FixHistory => self.fix_commits,
            Dimension::OwnershipConcentration => match self.top_author_share {
                Some(v) => Some(v as u32),
                None => None,
            },
        }
    }
}

/// Per-dimension maxima over the candidate set in one response — the min-max denominator.
///
/// Published, so the normalisation is inspectable rather than implied. `Some(0)` is a legitimate
/// value and is handled explicitly: see [`score`]. `None` is a dimension no row in the set
/// measured: it has no maximum, so it is neither a denominator nor "uniform".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Maxima {
    pub churn_commits: Option<u32>,
    pub dependents: Option<u32>,
    pub cochange_fanout: Option<u32>,
    pub fix_commits: Option<u32>,
    pub top_author_share: Option<u8>,
}

impl Maxima {
    #[must_use]
    pub fn of(&self, d: Dimension) -> Option<u32> {
        match d {
            Dimension::Churn => self.churn_commits,
            Dimension::Dependents => self.dependents,
            Dimension::CoChangeFanout => self.cochange_fanout,
            Dimension::FixHistory => self.fix_commits,
            Dimension::OwnershipConcentration => self.top_author_share.map(u32::from),
        }
    }

    /// The maxima of a set of inputs, which is what a response computes over its candidates.
    ///
    /// A dimension stays `None` until some row measures it: an unmeasured row adds nothing, so
    /// a set where nobody measured a dimension has no maximum for it rather than a maximum of 0.
    #[must_use]
    pub fn over<'a>(rows: impl IntoIterator<Item = &'a Inputs>) -> Self {
        fn fold<T: Ord + Copy>(acc: Option<T>, v: Option<T>) -> Option<T> {
            match (acc, v) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            }
        }
        let mut m = Self::default();
        for r in rows {
            m.churn_commits = fold(m.churn_commits, r.churn_commits);
            m.dependents = fold(m.dependents, r.dependents);
            m.cochange_fanout = fold(m.cochange_fanout, r.cochange_fanout);
            m.fix_commits = fold(m.fix_commits, r.fix_commits);
            m.top_author_share = fold(m.top_author_share, r.top_author_share);
        }
        m
    }

    /// Dimensions whose maximum is `Some(0)` — measured, uniform, and therefore carrying no
    /// ranking information. The caller attaches a `Note` per entry rather than letting a column
    /// of zeroes read as a finding. A dimension nobody measured (`None`) is not uniform.
    #[must_use]
    pub fn uniform(&self) -> Vec<Dimension> {
        Dimension::ALL
            .into_iter()
            .filter(|d| self.of(*d) == Some(0))
            .collect()
    }
}

/// One dimension's contribution to one file's score, with everything needed to explain it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub dimension: Dimension,
    /// Weight in basis points, so the weights are exact integers on the wire (3000 = 0.30).
    pub weight_bp: u32,
    /// The measurement. `None` is unmeasured and is the only reason a dimension is in
    /// [`Score::unmeasured`].
    pub raw: Option<u32>,
    /// `raw` min-maxed against `max`, 0..=100. `None` exactly when `raw` is `None`.
    pub normalised: Option<u8>,
    /// The denominator used, from [`Maxima`]. `None` when no row in the set measured this
    /// dimension, so there was no denominator to use.
    pub max: Option<u32>,
}

/// Weights in basis points, summing to [`WEIGHT_TOTAL_BP`].
///
/// Basis points rather than floats so the weights are exact on the wire and the arithmetic below
/// is integer arithmetic: a score is a number a user may compare between two requests, and a
/// float would make the last digit depend on evaluation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Weights {
    /// Non-bulk commits in the window. The heaviest, because it is the one dimension measured
    /// directly from the user's own history rather than inferred.
    pub churn_bp: u32,
    /// Inbound import edges — how much of the tree is pointed at this file.
    pub dependents_bp: u32,
    /// How widely the file co-changes.
    pub cochange_fanout_bp: u32,
    /// Fix-shaped commit subjects. Weighted below churn because it is a message heuristic.
    pub fix_history_bp: u32,
    /// Top author's share. The lightest: concentration is a risk, not a defect.
    pub ownership_bp: u32,
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            churn_bp: 3_000,
            dependents_bp: 2_500,
            cochange_fanout_bp: 1_500,
            fix_history_bp: 2_000,
            ownership_bp: 1_000,
        }
    }
}

impl Weights {
    #[must_use]
    pub const fn of(&self, d: Dimension) -> u32 {
        match d {
            Dimension::Churn => self.churn_bp,
            Dimension::Dependents => self.dependents_bp,
            Dimension::CoChangeFanout => self.cochange_fanout_bp,
            Dimension::FixHistory => self.fix_history_bp,
            Dimension::OwnershipConcentration => self.ownership_bp,
        }
    }
}

/// Total weight, in basis points. A partial score is visibly partial because
/// [`Score::weight_available_bp`] is reported against this.
pub const WEIGHT_TOTAL_BP: u32 = 10_000;

/// One file's composite, with its derivation attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Score {
    /// 0..=100. **Not** optional: see the note on [`score`] about where the `None` lives.
    pub value: u8,
    /// One per dimension, in [`Dimension::ALL`] order.
    pub parts: Vec<Part>,
    /// Dimensions this file has no measurement for.
    pub unmeasured: Vec<Dimension>,
    /// Sum of the weights actually used, in basis points.
    pub weight_available_bp: u32,
    /// Always [`WEIGHT_TOTAL_BP`].
    pub weight_total_bp: u32,
}

/// Score one file.
///
/// # The zero-maximum rule
///
/// `raw * 100 / max` divides by zero whenever a dimension is measured but uniformly zero, and
/// that is the *common* case rather than a corner: a repository whose history is one import
/// commit has every file at `churn_commits = Some(0)` once bulk commits are excluded, so
/// `maxima.churn_commits` is `0`. The rule, written out:
///
/// ```text
/// (None, _)          => None      unmeasured: out of the numerator and the denominator
/// (Some(_), None)    => None      no row measured it, so there is no denominator to normalise by
/// (Some(_), Some(0)) => Some(0)   measured and uniform: contributes 0 at full weight
/// (Some(v), Some(m)) => min-max
/// ```
///
/// The second arm cannot arise from [`Maxima::over`] over a set containing this row (a measured
/// row makes the maximum `Some`); it is stated so a hand-built `Maxima` cannot divide by a
/// denominator nobody measured.
///
/// So a uniform dimension stays **measured** and contributes zero, which is the honest reading:
/// we looked, every file is the same, and this dimension cannot rank anything.
///
/// # `score` always returns a `Score`; the `None` lives one layer up
///
/// When every dimension is unmeasured this returns `weight_available_bp == 0` with
/// `value: 0`, which on its own would read as "this file is fine". Refusing to publish that is
/// the composing layer's job — it maps a zero available weight to a row with no score at all.
/// Keeping this function total is what makes it testable without a daemon.
#[must_use]
pub fn score(inputs: &Inputs, maxima: &Maxima, weights: &Weights) -> Score {
    let mut parts = Vec::with_capacity(Dimension::ALL.len());
    let mut unmeasured = Vec::new();
    let mut weighted_sum: u64 = 0;
    let mut weight_available_bp: u32 = 0;

    for d in Dimension::ALL {
        let raw = inputs.raw(d);
        let max = maxima.of(d);
        let normalised = match (raw, max) {
            (None, _) | (Some(_), None) => None,
            (Some(_), Some(0)) => Some(0),
            (Some(v), Some(m)) => {
                Some(u8::try_from((u64::from(v) * 100) / u64::from(m)).unwrap_or(100))
            }
        };
        let weight_bp = weights.of(d);
        if let Some(n) = normalised {
            weighted_sum += u64::from(weight_bp) * u64::from(n);
            weight_available_bp += weight_bp;
        } else {
            unmeasured.push(d);
        }
        parts.push(Part {
            dimension: d,
            weight_bp,
            raw,
            normalised,
            max,
        });
    }

    let value = if weight_available_bp == 0 {
        0
    } else {
        u8::try_from(weighted_sum / u64::from(weight_available_bp)).unwrap_or(100)
    };

    Score {
        value,
        parts,
        unmeasured,
        weight_available_bp,
        weight_total_bp: WEIGHT_TOTAL_BP,
    }
}

/// The three factors the hotspot rank multiplies, and only those three.
pub const HOTSPOT_FACTORS: [Dimension; 3] = [
    Dimension::Churn,
    Dimension::Dependents,
    Dimension::CoChangeFanout,
];

/// Churn × dependents × co-change fan-out, as `(factor + 1)` per measured factor.
///
/// `None` when none of the three is measured, which sorts after every ranked row under a
/// separate heading rather than being interleaved at position zero — where it would read as
/// "this file is fine".
///
/// Three decisions worth stating:
///
/// 1. **`value + 1`, not `value`.** A literal product is destroyed by one measured zero: a
///    high-churn hub with `cochange_fanout = Some(0)` would rank below a file with nothing going
///    on. Adding one makes a zero multiplicatively neutral while keeping the product's "all three
///    at once is what matters" character, which is the reason it is a product and not a sum.
/// 2. **An unmeasured factor is skipped, not zeroed and not defaulted to one.** A file measured
///    on two factors is ranked on two factors, and the row carries each factor separately so a
///    reader can see which.
/// 3. The values are finite by construction — a product of at most three terms each `>= 1.0`
///    from a `u32` — so the sort's `partial_cmp` fallback exists only so no input can panic it.
#[must_use]
pub fn hotspot_rank(inputs: &Inputs) -> Option<f64> {
    let factors = [
        inputs.churn_commits,
        inputs.dependents,
        inputs.cochange_fanout,
    ];
    if factors.iter().all(Option::is_none) {
        return None;
    }
    Some(
        factors
            .iter()
            .flatten()
            .map(|v| f64::from(*v) + 1.0)
            .product(),
    )
}

/// Order two rows the way the hotspots table does: rank descending, then path ascending.
///
/// Exposed as a function rather than left to each caller because "the rank is the only sort key"
/// is a rule, and a rule implemented twice is a rule that drifts.
#[must_use]
pub fn hotspot_order(a: (Option<f64>, &str), b: (Option<f64>, &str)) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let rank = match (a.0, b.0) {
        (Some(x), Some(y)) => y.partial_cmp(&x).unwrap_or(Ordering::Equal),
        // An unranked row sorts last, whatever its path.
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    rank.then_with(|| a.1.cmp(b.1))
}

/// A dimension Engram measures, with both of its names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DimensionInfo {
    pub token: &'static str,
    pub name: &'static str,
}

/// A dimension Engram does **not** implement, with the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotCovered {
    pub name: &'static str,
    pub reason: &'static str,
}

/// What this composite covers and what it does not, as data on every response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dimensions {
    pub covered: Vec<DimensionInfo>,
    pub not_covered: Vec<NotCovered>,
}

/// The dimensions Engram has no implementation for, each with its reason.
///
/// Non-empty and constant. Nothing here is a stub waiting to be filled in: there is no code path
/// in this crate that can emit a number for any of these, which is how the refusal is structural
/// rather than a matter of discipline.
pub const NOT_COVERED: [NotCovered; 5] = [
    NotCovered {
        name: "Test coverage",
        reason: "no coverage format is parsed, so there is no coverage number to report",
    },
    NotCovered {
        name: "Security findings",
        reason: "no static analysis and no secret scanning run here",
    },
    NotCovered {
        name: "Performance",
        reason: "no profile data exists, and a guess about hot code would be worse than silence",
    },
    NotCovered {
        name: "Documentation drift",
        reason: "prose-to-code semantics are not modelled, so drift cannot be detected",
    },
    NotCovered {
        name: "Complexity",
        reason: "there is no parser here, so no cyclomatic or cognitive metric is available",
    },
];

impl Dimensions {
    /// The covered and not-covered lists, built from the enum so they cannot drift from it.
    #[must_use]
    pub fn all() -> Self {
        Self {
            covered: Dimension::ALL
                .into_iter()
                .map(|d| DimensionInfo {
                    token: d.token(),
                    name: d.name(),
                })
                .collect(),
            not_covered: NOT_COVERED.to_vec(),
        }
    }

    /// Whether `token` names a covered dimension — the one source `--lens` is validated against.
    #[must_use]
    pub fn covers(&self, token: &str) -> bool {
        self.covered.iter().any(|d| d.token == token)
    }
}

impl Default for Dimensions {
    fn default() -> Self {
        Self::all()
    }
}

/// A commit touching more than this many files is a bulk change.
///
/// 100 rather than co-change's 40 because a commit is a much coarser unit than a 1.2-second
/// burst, and 40 would exclude legitimate large features. It is a correctness guard rather than a
/// tunable, and it is not exposed on any surface.
pub const BULK_FILE_THRESHOLD: u32 = 100;

/// Whether a commit touching `files` paths is a bulk change — a reformat, a codegen run, a
/// vendored-dependency bump — and therefore excluded from ownership, fix counting and scored
/// churn.
///
/// The exclusion is always *reported* per file rather than applied silently: a file whose entire
/// history is one bulk commit has no attributable owner, and that is a fact about the history
/// rather than a gap in the tool.
#[must_use]
pub const fn is_bulk_commit(files: u32) -> bool {
    files > BULK_FILE_THRESHOLD
}

/// Words whose presence in a commit **subject** makes it fix-shaped.
const FIX_WORDS: [&str; 20] = [
    "fix",
    "fixes",
    "fixed",
    "fixing",
    "bug",
    "bugs",
    "bugfix",
    "hotfix",
    "patch",
    "regression",
    "revert",
    "reverts",
    "repair",
    "resolve",
    "resolves",
    "resolved",
    "correct",
    "corrects",
    "corrected",
    "broken",
];

/// Whether a commit subject looks like a fix.
///
/// A **message heuristic**, matched against the first line only — a body mentioning a bug report
/// is not the commit's purpose — ASCII-case-insensitively and on whole-word boundaries. The
/// boundary rule is what makes the obvious false positives negative: `prefix`, `prefixes`,
/// `suffix`, `postfix`, `fixture` and `fixtures` do not match, because `fix` is not word-delimited
/// inside any of them.
///
/// Its stated limits, which the renderers print next to the number:
///
/// - **Non-English messages are missed.** `"behebt einen Fehler"` does not match, and that is a
///   documented miss rather than a defect to be papered over with a word list per language.
/// - A squash merge collapses several fixes into one subject, so the count under-reports.
/// - `revert` counts even though a revert may undo a feature rather than fix a bug.
/// - A commit that fixes something without saying so is invisible.
#[must_use]
pub fn looks_like_a_fix(subject: &str) -> bool {
    // The subject is the first line. Anything after a newline is the body.
    let subject = subject.split('\n').next().unwrap_or("");
    let lower = subject.to_ascii_lowercase();

    // The conventional-commit forms, which are a prefix rather than a word in prose:
    // `fix: ...` and `fix(scope): ...`.
    let head = lower.trim_start();
    if head.starts_with("fix:") || (head.starts_with("fix(") && head.contains("):")) {
        return true;
    }

    let bytes = lower.as_bytes();
    for word in FIX_WORDS {
        let mut from = 0usize;
        while let Some(at) = lower[from..].find(word) {
            let start = from + at;
            let end = start + word.len();
            let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
            let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
            if before_ok && after_ok {
                return true;
            }
            from = start + 1;
        }
    }
    false
}

/// A word byte, which is what a word boundary is the absence of.
const fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The dimensions a set of inputs has no measurement for, across a whole response.
///
/// Used for the response-level "not measured for any file" statement, which is a different claim
/// from one file's [`Score::unmeasured`].
#[must_use]
pub fn unmeasured_everywhere<'a>(rows: impl IntoIterator<Item = &'a Inputs>) -> Vec<Dimension> {
    let mut measured: BTreeSet<Dimension> = BTreeSet::new();
    let mut any = false;
    for r in rows {
        any = true;
        for d in Dimension::ALL {
            if r.raw(d).is_some() {
                measured.insert(d);
            }
        }
    }
    if !any {
        return Vec::new();
    }
    Dimension::ALL
        .into_iter()
        .filter(|d| !measured.contains(d))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(churn: u32, deps: u32, fanout: u32, fixes: u32, share: u8) -> Inputs {
        Inputs {
            churn_commits: Some(churn),
            dependents: Some(deps),
            cochange_fanout: Some(fanout),
            fix_commits: Some(fixes),
            top_author_share: Some(share),
        }
    }

    fn maxima() -> Maxima {
        Maxima {
            churn_commits: Some(100),
            dependents: Some(100),
            cochange_fanout: Some(100),
            fix_commits: Some(100),
            top_author_share: Some(100),
        }
    }

    #[test]
    fn each_dimension_raises_the_score_on_its_own() {
        let w = Weights::default();
        let m = maxima();
        for d in Dimension::ALL {
            let low = full(10, 10, 10, 10, 10);
            let mut mid = low;
            let mut high = low;
            match d {
                Dimension::Churn => {
                    mid.churn_commits = Some(50);
                    high.churn_commits = Some(90);
                }
                Dimension::Dependents => {
                    mid.dependents = Some(50);
                    high.dependents = Some(90);
                }
                Dimension::CoChangeFanout => {
                    mid.cochange_fanout = Some(50);
                    high.cochange_fanout = Some(90);
                }
                Dimension::FixHistory => {
                    mid.fix_commits = Some(50);
                    high.fix_commits = Some(90);
                }
                Dimension::OwnershipConcentration => {
                    mid.top_author_share = Some(50);
                    high.top_author_share = Some(90);
                }
            }
            // Monotone, not merely different: three points on the same dimension, in order.
            let a = score(&low, &m, &w).value;
            let b = score(&mid, &m, &w).value;
            let c = score(&high, &m, &w).value;
            assert!(a < b && b < c, "{d:?} is not monotone: {a} -> {b} -> {c}");
        }
    }

    #[test]
    fn unmeasured_and_a_measured_zero_are_different_answers() {
        let w = Weights::default();
        let m = maxima();

        let measured_zero = Inputs {
            churn_commits: Some(0),
            ..full(50, 50, 50, 50, 50)
        };
        let not_measured = Inputs {
            churn_commits: None,
            ..full(50, 50, 50, 50, 50)
        };

        let a = score(&measured_zero, &m, &w);
        let b = score(&not_measured, &m, &w);

        assert_eq!(a.weight_available_bp, WEIGHT_TOTAL_BP);
        assert_eq!(b.weight_available_bp, WEIGHT_TOTAL_BP - w.churn_bp);
        assert!(a.unmeasured.is_empty());
        assert_eq!(b.unmeasured, vec![Dimension::Churn]);
        assert_ne!(
            a.value, b.value,
            "a measured zero drags the mean down; an unmeasured dimension leaves it alone"
        );
        assert!(b.value > a.value);
        assert_eq!(a.parts.len(), 5);
        assert_eq!(a.parts[0].raw, Some(0));
        assert_eq!(a.parts[0].normalised, Some(0));
        assert_eq!(b.parts[0].raw, None);
        assert_eq!(b.parts[0].normalised, None);
    }

    #[test]
    fn a_uniformly_zero_dimension_stays_measured_instead_of_dividing_by_zero() {
        // The common case, not a corner: a repository whose history is one import commit has
        // every file at churn zero once bulk commits are excluded, so the maximum is zero too.
        let inputs = full(0, 0, 0, 0, 0);
        let uniform = Maxima::over([&inputs]);
        let s = score(&inputs, &uniform, &Weights::default());
        assert_eq!(s.value, 0);
        assert_eq!(s.parts.len(), 5);
        assert!(
            s.unmeasured.is_empty(),
            "we looked and every file is the same, which is a measurement"
        );
        assert_eq!(s.weight_available_bp, WEIGHT_TOTAL_BP);
        assert_eq!(s.weight_total_bp, WEIGHT_TOTAL_BP);
        for p in &s.parts {
            assert_eq!(p.normalised, Some(0), "{:?}", p.dimension);
            assert_eq!(p.max, Some(0));
        }
        // And the caller can see which dimensions carry no ranking information.
        assert_eq!(uniform.uniform(), Dimension::ALL.to_vec());
    }

    #[test]
    fn an_unmeasured_dimension_has_no_maximum_and_is_not_uniform() {
        // M2: folding `None` into 0 made a dimension nobody measured look measured and uniform.
        let a = Inputs {
            dependents: Some(0),
            ..Inputs::default()
        };
        let b = Inputs {
            dependents: Some(0),
            ..Inputs::default()
        };
        let m = Maxima::over([&a, &b]);
        assert_eq!(m.dependents, Some(0));
        assert_eq!(m.churn_commits, None);
        assert_eq!(m.cochange_fanout, None);
        assert_eq!(m.fix_commits, None);
        assert_eq!(m.top_author_share, None);
        assert_eq!(
            m.uniform(),
            vec![Dimension::Dependents],
            "only the measured-and-identical dimension is uniform"
        );
        assert!(
            Maxima::default().uniform().is_empty(),
            "nothing measured, nothing uniform"
        );
    }

    #[test]
    fn a_part_over_an_unmeasured_dimension_has_no_denominator() {
        let row = Inputs {
            churn_commits: Some(3),
            ..Inputs::default()
        };
        let s = score(&row, &Maxima::over([&row]), &Weights::default());
        for p in &s.parts {
            if p.dimension == Dimension::Churn {
                assert_eq!(p.max, Some(3));
                assert_eq!(p.normalised, Some(100));
            } else {
                assert_eq!(p.max, None, "{:?} was never measured", p.dimension);
                assert_eq!(p.normalised, None);
            }
        }
        // A hand-built maxima that leaves a measured dimension without a denominator cannot
        // normalise it, and says so by leaving it out.
        let s = score(&row, &Maxima::default(), &Weights::default());
        assert_eq!(s.parts[0].normalised, None);
        assert!(s.unmeasured.contains(&Dimension::Churn));
    }

    #[test]
    fn an_all_none_row_has_no_weight_available_at_all() {
        let s = score(&Inputs::default(), &maxima(), &Weights::default());
        assert_eq!(s.weight_available_bp, 0);
        assert_eq!(s.unmeasured.len(), 5);
        assert_eq!(
            s.value, 0,
            "total by construction; refusing to publish this zero is the composing layer's job"
        );
    }

    #[test]
    fn the_weights_sum_to_the_total_and_are_reported_in_basis_points() {
        let w = Weights::default();
        let sum: u32 = Dimension::ALL.into_iter().map(|d| w.of(d)).sum();
        assert_eq!(sum, WEIGHT_TOTAL_BP);
        assert_eq!(w.churn_bp, 3_000);
        assert_eq!(w.dependents_bp, 2_500);
        assert_eq!(w.cochange_fanout_bp, 1_500);
        assert_eq!(w.fix_history_bp, 2_000);
        assert_eq!(w.ownership_bp, 1_000);
    }

    #[test]
    fn a_value_above_the_maximum_clamps_rather_than_overflowing() {
        let inputs = full(500, 0, 0, 0, 0);
        let m = Maxima {
            churn_commits: Some(100),
            ..Maxima::over([&inputs])
        };
        let s = score(&inputs, &m, &Weights::default());
        assert_eq!(s.parts[0].normalised, Some(100));
        assert!(s.value <= 100);
    }

    #[test]
    fn not_covered_is_non_empty_and_names_the_four_refusals() {
        let d = Dimensions::all();
        assert_eq!(d.covered.len(), 5);
        assert!(!d.not_covered.is_empty());
        let names: Vec<&str> = d.not_covered.iter().map(|n| n.name).collect();
        for want in [
            "Test coverage",
            "Security findings",
            "Performance",
            "Documentation drift",
            "Complexity",
        ] {
            assert!(names.contains(&want), "{want} missing from {names:?}");
        }
        for n in &d.not_covered {
            assert!(!n.reason.is_empty(), "{} has no reason", n.name);
        }
        // Every covered dimension carries both of its names, and the token is the CLI value.
        for info in &d.covered {
            assert!(
                !info.token.contains(' '),
                "{} is not a CLI value",
                info.token
            );
            assert!(Dimension::parse(info.token).is_some());
        }
        assert!(d.covers("cochange_fanout"));
        assert!(!d.covers("test_coverage"));
        assert_eq!(Dimension::parse("complexity"), None);
    }

    #[test]
    fn the_fix_heuristic_catches_the_commits_it_is_meant_to() {
        for subject in [
            "Fix the restore journal",
            "fix(store): off-by-one",
            "fix: off-by-one",
            "resolves #412",
            "revert the broken migration",
            "Patch the window boundary",
            "a regression in the prune fence",
            "BUGFIX: the memo key",
            "corrected the author date",
            "repair the unborn-branch case",
        ] {
            assert!(looks_like_a_fix(subject), "missed {subject:?}");
        }
    }

    #[test]
    fn the_fix_heuristic_does_not_fire_on_words_that_merely_contain_fix() {
        for subject in [
            "add a prefix to the node ids",
            "prefixes for every wire token",
            "drop the suffix handling",
            "a postfix traversal",
            "new fixture for the tiering matrix",
            "move the fixtures into one module",
            "widen the symbol extractor",
        ] {
            assert!(!looks_like_a_fix(subject), "false positive on {subject:?}");
        }
    }

    #[test]
    fn a_non_english_subject_is_a_documented_miss() {
        // Recorded as a limitation rather than chased with a word list per language. The view
        // prints "message heuristic" next to the number for exactly this reason.
        assert!(!looks_like_a_fix("behebt einen Fehler"));
        assert!(!looks_like_a_fix("corrige le décalage de la fenêtre"));
        // The miss is about vocabulary, not about non-ASCII text: an English word inside an
        // otherwise non-English subject still matches, which is why the limitation is stated as
        // "non-English messages are missed" rather than "non-English messages are rejected".
        assert!(looks_like_a_fix("behebt einen bug in der Fensterlogik"));
    }

    #[test]
    fn only_the_subject_is_matched() {
        assert!(!looks_like_a_fix(
            "Add the graph level\n\nThis also fixes the id grammar."
        ));
        assert!(looks_like_a_fix("Fix the grammar\n\nUnrelated body."));
    }

    #[test]
    fn the_bulk_predicate_is_one_hundred_files_exclusive() {
        assert!(!is_bulk_commit(0));
        assert!(!is_bulk_commit(100));
        assert!(is_bulk_commit(101));
        assert_eq!(BULK_FILE_THRESHOLD, 100);
    }

    // --- hotspot rank ------------------------------------------------------

    #[test]
    fn the_high_churn_hub_ranks_first() {
        // The three-file fixture the rank exists for. The leaf churns hard and nothing depends
        // on it; the hub is depended on and barely moves; the third is both, and that is the row
        // a reader should see at the top.
        let leaf = full(20, 0, 0, 0, 0);
        let quiet_hub = full(1, 10, 2, 0, 0);
        let hot_hub = full(20, 10, 2, 0, 0);

        let mut rows = [
            (hotspot_rank(&quiet_hub), "src/quiet_hub.rs"),
            (hotspot_rank(&leaf), "src/leaf.rs"),
            (hotspot_rank(&hot_hub), "src/hot_hub.rs"),
        ];
        rows.sort_by(|a, b| hotspot_order((a.0, a.1), (b.0, b.1)));
        let order: Vec<&str> = rows.iter().map(|(_, p)| *p).collect();
        assert_eq!(
            order,
            vec!["src/hot_hub.rs", "src/quiet_hub.rs", "src/leaf.rs"]
        );
        assert_eq!(hotspot_rank(&leaf), Some(21.0));
        assert_eq!(hotspot_rank(&quiet_hub), Some(66.0));
        assert_eq!(hotspot_rank(&hot_hub), Some(693.0));
    }

    #[test]
    fn a_measured_zero_factor_does_not_zero_the_product() {
        // The reason the factors are `value + 1`. A literal product would rank this below a file
        // with nothing going on at all, which is the row the table exists to surface.
        let hub = Inputs {
            churn_commits: Some(40),
            dependents: Some(12),
            cochange_fanout: Some(0),
            ..Inputs::default()
        };
        let nothing = full(0, 0, 0, 0, 0);
        assert_eq!(hotspot_rank(&hub), Some(41.0 * 13.0));
        assert_eq!(hotspot_rank(&nothing), Some(1.0));
        assert!(hotspot_rank(&hub) > hotspot_rank(&nothing));
    }

    #[test]
    fn an_unmeasured_factor_is_skipped_rather_than_zeroed_or_defaulted() {
        let two_of_three = Inputs {
            churn_commits: Some(4),
            dependents: Some(4),
            cochange_fanout: None,
            ..Inputs::default()
        };
        assert_eq!(hotspot_rank(&two_of_three), Some(25.0));
    }

    #[test]
    fn an_all_none_row_ranks_none_and_sorts_last() {
        let unknown = Inputs {
            fix_commits: Some(3),
            top_author_share: Some(90),
            ..Inputs::default()
        };
        assert_eq!(
            hotspot_rank(&unknown),
            None,
            "the other two dimensions are not hotspot factors"
        );

        let mut rows = [
            (hotspot_rank(&unknown), "src/aaa_unknown.rs"),
            (hotspot_rank(&full(0, 0, 0, 0, 0)), "src/zzz_quiet.rs"),
        ];
        rows.sort_by(|a, b| hotspot_order((a.0, a.1), (b.0, b.1)));
        assert_eq!(
            rows.first().unwrap().1,
            "src/zzz_quiet.rs",
            "an unranked row must never be interleaved at the top"
        );
        assert_eq!(rows.last().unwrap().1, "src/aaa_unknown.rs");
    }

    #[test]
    fn ties_break_on_path_ascending() {
        let same = full(3, 3, 3, 0, 0);
        let mut rows = [
            (hotspot_rank(&same), "src/z.rs"),
            (hotspot_rank(&same), "src/a.rs"),
        ];
        rows.sort_by(|a, b| hotspot_order((a.0, a.1), (b.0, b.1)));
        assert_eq!(rows[0].1, "src/a.rs");
    }

    #[test]
    fn the_rank_order_is_not_the_score_order() {
        // Built so the two disagree, because they answer different questions and a later change
        // that quietly sorted by the composite would otherwise pass every other test here.
        let w = Weights::default();
        // `wide` wins the composite: it tops churn, fix history and ownership — and the last two
        // are 3 000 bp of weight the rank does not multiply at all. `hub` wins the rank: all
        // three factors at once, which is what a product rewards.
        let wide = Inputs {
            churn_commits: Some(4),
            dependents: Some(0),
            cochange_fanout: Some(0),
            fix_commits: Some(100),
            top_author_share: Some(100),
        };
        let hub = Inputs {
            churn_commits: Some(1),
            dependents: Some(4),
            cochange_fanout: Some(4),
            fix_commits: Some(0),
            top_author_share: Some(0),
        };
        let m = Maxima::over([&wide, &hub]);

        let mut by_rank = [
            (hotspot_rank(&wide), "src/wide.rs"),
            (hotspot_rank(&hub), "src/hub.rs"),
        ];
        by_rank.sort_by(|a, b| hotspot_order((a.0, a.1), (b.0, b.1)));
        assert_eq!(by_rank[0].1, "src/hub.rs");

        let wide_score = score(&wide, &m, &w).value;
        let hub_score = score(&hub, &m, &w).value;
        assert!(
            wide_score > hub_score,
            "fixture does not disagree: {wide_score} vs {hub_score}"
        );
    }

    #[test]
    fn maxima_are_taken_over_the_candidate_set_and_ignore_unmeasured_rows() {
        let a = full(5, 1, 2, 3, 40);
        let b = Inputs {
            churn_commits: Some(9),
            dependents: None,
            ..Inputs::default()
        };
        let m = Maxima::over([&a, &b]);
        assert_eq!(m.churn_commits, Some(9));
        assert_eq!(
            m.dependents,
            Some(1),
            "an unmeasured row must not raise a maximum"
        );
        assert_eq!(m.top_author_share, Some(40));
    }

    #[test]
    fn a_dimension_no_row_measures_is_named_once_for_the_whole_response() {
        let a = Inputs {
            churn_commits: Some(1),
            ..Inputs::default()
        };
        let b = Inputs {
            dependents: Some(2),
            ..Inputs::default()
        };
        assert_eq!(
            unmeasured_everywhere([&a, &b]),
            vec![
                Dimension::CoChangeFanout,
                Dimension::FixHistory,
                Dimension::OwnershipConcentration
            ]
        );
        assert!(unmeasured_everywhere(std::iter::empty()).is_empty());
    }
}
