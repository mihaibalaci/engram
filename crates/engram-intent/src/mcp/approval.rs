//! The human-approval gate for agent-initiated restore.
//!
//! An agent quietly reverting a developer's work because it decided its own earlier edit was
//! better is the worst thing this tool could do. Revision 2026-07-28 gives a spec-native way
//! to put a human in the loop — Multi Round-Trip Requests — so no approval mechanism has to
//! be invented.
//!
//! # The flow
//!
//! 1. Agent calls `engram_restore`. The server computes the plan but applies nothing.
//! 2. Server replies `resultType: "input_required"` with an `elicitation/create` request
//!    describing what would change, plus an opaque `requestState`.
//! 3. The client shows it to the human and retries the call with `inputResponses` and the
//!    echoed `requestState`.
//! 4. Server verifies the token, checks the human accepted, and only then applies.
//!
//! # Why the token is an opaque in-process handle rather than a signed blob
//!
//! The specification requires `requestState` to be integrity-protected *when it influences
//! authorization*, and it permits omitting that protection "only when tampering can cause
//! nothing worse than request failure". A 256-bit random handle into a table this process
//! owns satisfies the exception exactly: the token carries no claims, so there is nothing to
//! forge — a tampered or invented token simply fails to resolve. HMAC would add a key to
//! manage and protect a payload that does not exist.
//!
//! This is sound here because stdio gives one server process per client. The spec's
//! statelessness requirement exists so requests can be load-balanced across server
//! instances, which a local subprocess never is.
//!
//! # What the token is bound to, and why each binding matters
//!
//! - **Single use.** Consumed on redemption, so an approval cannot authorise a second
//!   restore.
//! - **A TTL.** An approval is a live human interaction, not a standing permission.
//! - **A digest of the plan.** This is the one that is easy to miss. The worktree can change
//!   between the two round trips, so the plan the human saw may no longer be the plan that
//!   would be applied. Re-deriving the digest and comparing turns that into a re-prompt
//!   instead of silently applying something nobody approved.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long an approval stays redeemable.
///
/// Two minutes: long enough for a human to read a plan and decide, short enough that an
/// approval cannot be left lying around to be redeemed against a changed worktree.
pub const APPROVAL_TTL: Duration = Duration::from_secs(120);

/// Identifies exactly what was approved.
///
/// Derived from the plan rather than from the request arguments. Two calls with identical
/// arguments can produce different plans if the worktree moved underneath them, and it is
/// the plan the human was shown.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PlanDigest(String);

impl PlanDigest {
    /// Build from the facts a human would have been shown.
    #[must_use]
    pub fn new(
        target_snapshot: &str,
        op_count: usize,
        paths_touched: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Self {
        // Paths are sorted so the digest does not depend on iteration order, and joined with
        // a separator that cannot occur in a repo-relative path.
        let mut paths: Vec<String> = paths_touched
            .into_iter()
            .map(|p| p.as_ref().to_owned())
            .collect();
        paths.sort();
        let material = format!(
            "{target_snapshot}\u{1}{op_count}\u{1}{}",
            paths.join("\u{0}")
        );
        Self(hash_hex(material.as_bytes()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// FNV-1a. Not a security primitive and not used as one.
///
/// The digest never crosses a trust boundary: it is compared against a value this process
/// computed and stored, so it only needs to detect *change*, not resist forgery. An attacker
/// who could choose a colliding plan would already need write access to the worktree, which
/// is strictly more power than redeeming an approval gives them.
fn hash_hex(bytes: &[u8]) -> String {
    let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    for b in bytes {
        h ^= u128::from(*b);
        h = h.wrapping_mul(PRIME);
    }
    format!("{h:032x}")
}

/// What an approval, once granted, permits.
#[derive(Debug, Clone)]
pub struct Pending {
    pub plan: PlanDigest,
    /// Human-readable summary the client was asked to display. Kept so a re-prompt can show
    /// the same thing.
    pub summary: String,
    issued: Instant,
}

/// Outcome of redeeming a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redemption {
    /// Valid, unexpired, unused, and the plan still matches. Restore may proceed.
    Approved,
    /// No such token, or it was already used. Includes a forged or tampered token, which is
    /// indistinguishable from a random one and needs no separate case.
    Unknown,
    Expired,
    /// The worktree changed since the human looked. Must re-prompt, never apply.
    PlanChanged,
    /// The human said no.
    Declined,
}

impl Redemption {
    #[must_use]
    pub const fn is_approved(&self) -> bool {
        matches!(self, Self::Approved)
    }
}

/// Outstanding approvals for one server process.
#[derive(Debug, Default)]
pub struct Approvals {
    pending: HashMap<String, Pending>,
}

impl Approvals {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint a token for a plan awaiting approval.
    pub fn issue(&mut self, plan: PlanDigest, summary: impl Into<String>) -> String {
        self.expire_old();
        let token = random_token();
        self.pending.insert(
            token.clone(),
            Pending {
                plan,
                summary: summary.into(),
                issued: Instant::now(),
            },
        );
        token
    }

    /// Redeem a token against the plan that would actually be applied.
    ///
    /// Consumes the token on every outcome except `PlanChanged`, where a re-prompt is the
    /// correct response and reusing the slot would force the client to start over.
    pub fn redeem(&mut self, token: &str, current: &PlanDigest, accepted: bool) -> Redemption {
        // Deliberately no sweep before the lookup. Sweeping first would turn every expired
        // token into `Unknown`, and the two need different handling: an expired approval means
        // a human took too long and should be asked again, while an unknown one is a forgery
        // or a replay and gets a hard refusal. Accumulation is handled by `issue`.
        let Some(entry) = self.pending.get(token).cloned() else {
            return Redemption::Unknown;
        };

        if entry.issued.elapsed() > APPROVAL_TTL {
            self.pending.remove(token);
            return Redemption::Expired;
        }
        if &entry.plan != current {
            // Deliberately left in place: the client should be asked again about the new
            // plan, and discarding the slot would make that a fresh round trip for nothing.
            return Redemption::PlanChanged;
        }
        // Single use, whatever the answer. An approval authorises one restore.
        self.pending.remove(token);
        if accepted {
            Redemption::Approved
        } else {
            Redemption::Declined
        }
    }

    #[must_use]
    pub fn summary_for(&self, token: &str) -> Option<&str> {
        self.pending.get(token).map(|p| p.summary.as_str())
    }

    #[must_use]
    pub fn outstanding(&self) -> usize {
        self.pending.len()
    }

    fn expire_old(&mut self) {
        self.pending
            .retain(|_, p| p.issued.elapsed() <= APPROVAL_TTL);
    }
}

/// 256 bits from the OS.
///
/// Unguessable is the entire security property, so this must come from the system CSPRNG and
/// never from a counter or a timestamp.
fn random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("system entropy");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(n: usize) -> PlanDigest {
        PlanDigest::new("01JSNAP", n, ["src/a.rs", "src/b.rs"])
    }

    #[test]
    fn an_approved_token_authorises_exactly_one_restore() {
        let mut a = Approvals::new();
        let d = digest(2);
        let token = a.issue(d.clone(), "2 files");

        assert_eq!(a.redeem(&token, &d, true), Redemption::Approved);
        assert_eq!(
            a.redeem(&token, &d, true),
            Redemption::Unknown,
            "a redeemed approval must not authorise a second restore"
        );
        assert_eq!(a.outstanding(), 0);
    }

    #[test]
    fn a_declined_approval_is_also_consumed() {
        let mut a = Approvals::new();
        let d = digest(2);
        let token = a.issue(d.clone(), "2 files");
        assert_eq!(a.redeem(&token, &d, false), Redemption::Declined);
        assert_eq!(
            a.redeem(&token, &d, true),
            Redemption::Unknown,
            "an agent must not be able to retry a refusal into an acceptance"
        );
    }

    #[test]
    fn an_unknown_or_forged_token_is_refused() {
        let mut a = Approvals::new();
        let d = digest(1);
        a.issue(d.clone(), "1 file");

        for forged in [
            "",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "not-a-token",
            "../../etc/passwd",
        ] {
            assert_eq!(
                a.redeem(forged, &d, true),
                Redemption::Unknown,
                "{forged:?} must not be honoured"
            );
        }
    }

    #[test]
    fn a_changed_plan_is_never_silently_applied() {
        // The TOCTOU case, and the reason the token is bound to the plan rather than to the
        // request arguments. Between the prompt and the retry, an agent wrote more files, so
        // the plan is now larger than the one the human read and approved.
        let mut a = Approvals::new();
        let approved = digest(2);
        let token = a.issue(approved, "2 files");

        let now_bigger = PlanDigest::new("01JSNAP", 40, ["src/a.rs", "src/b.rs"]);
        assert_eq!(
            a.redeem(&token, &now_bigger, true),
            Redemption::PlanChanged,
            "the human approved a different change"
        );
        assert_eq!(
            a.outstanding(),
            1,
            "the slot stays so the client can be asked again about the new plan"
        );
    }

    #[test]
    fn a_different_target_snapshot_changes_the_digest() {
        let a = PlanDigest::new("01JSNAP_A", 2, ["x"]);
        let b = PlanDigest::new("01JSNAP_B", 2, ["x"]);
        assert_ne!(
            a, b,
            "approving a restore to one snapshot must not authorise another"
        );
    }

    #[test]
    fn a_different_path_set_changes_the_digest() {
        let a = PlanDigest::new("s", 2, ["src/auth.rs", "src/db.rs"]);
        let b = PlanDigest::new("s", 2, ["src/auth.rs", "src/router.rs"]);
        assert_ne!(
            a, b,
            "approving a restore of two files must not authorise two different files"
        );
    }

    #[test]
    fn the_digest_does_not_depend_on_path_order() {
        let a = PlanDigest::new("s", 2, ["b", "a"]);
        let b = PlanDigest::new("s", 2, ["a", "b"]);
        assert_eq!(a, b, "iteration order must not cause a spurious re-prompt");
    }

    #[test]
    fn tokens_are_unguessable_and_unique() {
        let mut a = Approvals::new();
        let d = digest(1);
        let tokens: std::collections::BTreeSet<String> =
            (0..256).map(|_| a.issue(d.clone(), "x")).collect();
        assert_eq!(tokens.len(), 256, "token collision");
        for t in &tokens {
            assert_eq!(t.len(), 64, "expected 256 bits of hex");
            assert!(t.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn expiry_is_enforced_and_sweeps_old_entries() {
        // TTL is a constant, so this drives the clock by constructing an aged entry directly
        // rather than sleeping for two minutes.
        let mut a = Approvals::new();
        let d = digest(1);
        let token = random_token();
        a.pending.insert(
            token.clone(),
            Pending {
                plan: d.clone(),
                summary: "stale".into(),
                issued: Instant::now() - APPROVAL_TTL - Duration::from_secs(1),
            },
        );

        assert_eq!(a.redeem(&token, &d, true), Redemption::Expired);
        assert_eq!(a.outstanding(), 0, "expired entries must not accumulate");
    }

    #[test]
    fn issuing_sweeps_expired_entries() {
        let mut a = Approvals::new();
        let d = digest(1);
        a.pending.insert(
            random_token(),
            Pending {
                plan: d.clone(),
                summary: "stale".into(),
                issued: Instant::now() - APPROVAL_TTL - Duration::from_secs(1),
            },
        );
        a.issue(d, "fresh");
        assert_eq!(a.outstanding(), 1, "the stale entry should have been swept");
    }
}

#[cfg(test)]
mod expiry_tests {
    use super::*;

    fn aged(a: &mut Approvals, plan: PlanDigest, age: Duration) -> String {
        let token = random_token();
        a.pending.insert(
            token.clone(),
            Pending {
                plan,
                summary: "aged".into(),
                issued: Instant::now() - age,
            },
        );
        token
    }

    #[test]
    fn an_expired_token_is_distinguishable_from_an_unknown_one() {
        // Not a cosmetic distinction. An expired approval means a human took too long and
        // should be asked again; an unknown one is a forgery or a replay and must be refused
        // outright. Collapsing them turned a re-promptable case into a hard error.
        let mut a = Approvals::new();
        let d = PlanDigest::new("s", 1, ["a"]);
        let expired = aged(&mut a, d.clone(), APPROVAL_TTL + Duration::from_secs(1));

        assert_eq!(a.redeem(&expired, &d, true), Redemption::Expired);
        assert_eq!(
            a.redeem("0".repeat(64).as_str(), &d, true),
            Redemption::Unknown
        );
    }

    #[test]
    fn a_token_just_inside_the_ttl_still_works() {
        let mut a = Approvals::new();
        let d = PlanDigest::new("s", 1, ["a"]);
        let fresh = aged(&mut a, d.clone(), APPROVAL_TTL - Duration::from_secs(5));
        assert_eq!(a.redeem(&fresh, &d, true), Redemption::Approved);
    }
}
