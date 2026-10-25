//! The derivation ledger: measured, absent, or nothing at all.
//!
//! # Why this module exists
//!
//! Three times in this codebase a derived set that was **unavailable** has been published as a
//! derived set that was **empty**. `worktree_cache` is declared in the schema and nothing ever
//! writes it, so the stat cache silently dies at every restart. `file_import_scan` exists at all
//! because "a file with no imports" and "a file never looked at" were otherwise the same value.
//! `symbols_known` exists because an empty symbol set on an edge had to stop meaning "imports no
//! names". Three fixes for one defect is enough evidence to make a rule instead.
//!
//! **The rule.** Every number these views publish is either a measurement, or an explicit absence
//! carrying a reason. There is no third state, and no number is defaulted, zero-filled or
//! silently truncated into existence.
//!
//! # Why it lives in the composition layer
//!
//! The analysis crates cannot enforce it. `engram_graph::health::score` cannot tell whether a
//! `None` churn means "this repository has no git history" or "this request ran out of budget",
//! because it holds the inputs and not the request. Only this layer holds both. So the analysis
//! types keep their `Option<T>` fields — that is what makes the state *representable* — and the
//! ledger is what makes it *reportable*.

/// What one request actually derived.
///
/// Carried on every response that reads a blob or walks history, and mirrored onto the wire by
/// [`crate::views::wire`] like every other internal type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Derivation {
    /// Files whose content this answer would need to be complete.
    pub files_needed: u32,
    /// Files whose content was read and decoded in this request.
    pub files_read: u32,
    /// Needed, not read, and not unreadable: the budget stopped before them.
    pub files_over_budget: u32,
    /// Read attempts that failed.
    pub files_unreadable: u32,
    /// The first [`MAX_NAMED_UNREADABLE`] unreadable paths, named.
    pub unreadable_paths: Vec<String>,
    /// The budget in force, by value, so the bound is inspectable rather than implied.
    pub budget_files: u32,
    pub budget_ms: u32,
    pub budget_exhausted: bool,
    /// `files_over_budget == 0 && files_unreadable == 0`. The only field callers branch on.
    pub complete: bool,
    pub build_ms: u32,
}

/// How many unreadable paths a response names before it stops listing them.
///
/// Enough to debug a pattern, few enough that a repository with a broken object database does
/// not produce a megabyte of error.
pub const MAX_NAMED_UNREADABLE: usize = 20;

impl Derivation {
    /// The ledger of a request that needed no file content at all.
    ///
    /// `complete: true` with every count zero is the honest statement for an answer built purely
    /// from SQL: nothing was needed, so nothing is missing. It is **not** the same as a request
    /// that needed files and read none, which carries `files_needed > 0`.
    #[must_use]
    pub fn nothing() -> Self {
        Self {
            complete: true,
            ..Self::default()
        }
    }

    /// Record a failed read, naming the path while there is room.
    pub fn note_unreadable(&mut self, path: &str) {
        self.files_unreadable += 1;
        if self.unreadable_paths.len() < MAX_NAMED_UNREADABLE {
            self.unreadable_paths.push(path.to_owned());
        }
    }

    /// Settle `complete` from the counts. Called once, at the end of a derivation pass.
    pub const fn settle(&mut self) {
        self.complete = self.files_over_budget == 0 && self.files_unreadable == 0;
    }
}

/// Why a number is absent. Rendered beside the field it replaces, never as a zero.
///
/// **Two variants, not three (a deviation worth stating).** The design sketched a third,
/// `NotCovered`, for a dimension Engram does not implement at all — and there is deliberately no
/// code path that can produce one. A dimension Engram does not measure is named in
/// `Dimensions::not_covered`, a constant list carried on every health response, and no field
/// exists for it to be absent *from*. A `NotCovered` variant here would be a way to emit a
/// per-field placeholder for exactly the thing that must never have one, so the vocabulary keeps
/// the idea and the type does not keep the hole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Absence {
    /// Implemented, but there is no data for this subject — the honest "we looked and there is
    /// nothing to look at": an unscanned language, no git history, no attributable commit.
    NoData(&'static str),
    /// Implemented, and there is data, but this request did not derive it.
    ///
    /// **Kept for a value that is not a count** — a composite, a share, a normalised value, a
    /// maximum used as a denominator. Such a value can be *wrong* rather than small when built
    /// from a partial read, so an incomplete ledger drops it here through [`publishable`]. A
    /// count is different: a count over the files read can only grow as more are read, so a
    /// budget-stopped count is published with `lower_bound: true` beside it and said to be one
    /// ("at least …") on every surface (G7). No current response builds a non-count value from
    /// a partial read, so no response carries this variant today; the gate stays so the first
    /// one that does cannot publish it.
    NotDerived { reason: &'static str },
}

impl Absence {
    /// The sentence a client renders. A client needs the reason, not the variant, which is why
    /// the enum stays internal and only this string crosses the wire.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::NoData(why) | Self::NotDerived { reason: why } => (*why).to_owned(),
        }
    }
}

/// The reason every budget-stopped number carries.
pub const BUDGET_REACHED: &str =
    "this request's derivation budget was reached before every file it needed";

/// The gate every publishable **non-count** value passes through.
///
/// `value` is what the analysis produced, `inputs` is what the request managed to do, and
/// `when_missing` is the reason to render if the analysis had nothing. A value whose inputs were
/// not fully derived is **dropped**, not reported, and the caller is handed the [`Absence`].
///
/// # Counts take the other path (G7)
///
/// A count built from an incomplete read — symbols on a page, graph totals at the symbol level,
/// dead-code tier counts — is a true lower bound, and dropping it would also break paging,
/// whose cursor exists to resume after a budget stop. So counts are published with
/// `lower_bound: true` on the wire and "at least … a lower bound" beside the number in the CLI
/// and the UI, the reading design §4.0 already takes for a capped revwalk. This gate is for
/// the values that can be wrong rather than small.
///
/// The signature is the rule. There is no `Ok(None)` outcome, because a number absent *without* a
/// reason is the one state the rule above forbids in as many words — and three inhabited
/// outcomes would leave one implementer rendering it as a blank and another treating it as
/// unreachable.
pub fn publishable<T>(
    value: Option<T>,
    inputs: &Derivation,
    when_missing: Absence,
) -> Result<T, Absence> {
    if !inputs.complete {
        return Err(Absence::NotDerived {
            reason: BUDGET_REACHED,
        });
    }
    value.ok_or(when_missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn incomplete() -> Derivation {
        let mut d = Derivation {
            files_needed: 10,
            files_read: 4,
            files_over_budget: 6,
            budget_files: 4,
            budget_ms: 1_200,
            budget_exhausted: true,
            ..Derivation::default()
        };
        d.settle();
        d
    }

    #[test]
    fn an_incomplete_derivation_drops_the_value_and_names_the_budget() {
        let got = publishable(
            Some(42u32),
            &incomplete(),
            Absence::NoData("no git history"),
        );
        match got {
            Err(Absence::NotDerived { reason }) => assert_eq!(reason, BUDGET_REACHED),
            other => panic!("a number built on a partial read must not be published: {other:?}"),
        }
    }

    #[test]
    fn a_complete_derivation_passes_the_value_through() {
        assert_eq!(
            publishable(
                Some(42u32),
                &Derivation::nothing(),
                Absence::NoData("nothing to measure")
            ),
            Ok(42)
        );
    }

    #[test]
    fn a_missing_value_with_a_complete_derivation_is_an_absence_with_a_reason() {
        // The outcome revision 3's signature spelled `Ok(None)`: a number absent with nothing
        // to say about why. It is not expressible here.
        let got: Result<u32, Absence> = publishable(
            None,
            &Derivation::nothing(),
            Absence::NoData("this file is in a language Engram has no import scanner for"),
        );
        match got {
            Err(Absence::NoData(reason)) => assert!(reason.contains("import scanner"), "{reason}"),
            other => panic!("expected a reasoned absence, got {other:?}"),
        }
        assert!(
            !Absence::NotDerived {
                reason: BUDGET_REACHED
            }
            .reason()
            .is_empty(),
            "every absence renders as a sentence"
        );
    }

    #[test]
    fn complete_is_derived_from_the_counts_and_not_set_by_hand() {
        let mut d = Derivation {
            files_needed: 3,
            files_read: 3,
            ..Derivation::default()
        };
        d.settle();
        assert!(d.complete);

        d.note_unreadable("src/a.rs");
        d.settle();
        assert!(
            !d.complete,
            "an unreadable file makes the answer incomplete"
        );
        assert_eq!(d.unreadable_paths, vec!["src/a.rs".to_owned()]);
    }

    #[test]
    fn only_the_first_twenty_unreadable_paths_are_named() {
        let mut d = Derivation::default();
        for i in 0..25 {
            d.note_unreadable(&format!("src/f{i}.rs"));
        }
        assert_eq!(d.files_unreadable, 25, "the count is complete");
        assert_eq!(
            d.unreadable_paths.len(),
            MAX_NAMED_UNREADABLE,
            "the list is not"
        );
    }
}
