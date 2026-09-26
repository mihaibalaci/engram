//! Intent capture and attribution.
//!
//! The MCP server is implemented in [`mcp`]. [`attribute`] below is the attribution decision
//! rule. The session-transcript adapters live in `engramd::adapters`, because reading Cursor's
//! SQLite state needs a database driver this crate deliberately does not carry.
//!
//! # Two paths, deliberately unequal
//!
//! **MCP is the guaranteed path.** Agents declare intent and the daemon believes
//! them. **Session-file adapters are best-effort**: the formats are undocumented and
//! will break without notice, so an adapter may raise confidence but must never be
//! load-bearing. A broken adapter degrades to `parse_failures` and a `degraded`
//! status in `engram doctor`; snapshots keep happening regardless.
//!
//! # MCP revision 2026-07-28 changes the shape of this
//!
//! - **The protocol is stateless.** No `initialize` handshake, so the server cannot
//!   use session identity to know which intent is open.
//! - **Cross-call state is a server-minted handle passed as an ordinary tool
//!   argument.** `intent_begin` returns an `intent_id` the agent passes back. For
//!   agents that forget, fall back to the most recent open intent for the repo whose
//!   `actor_pid` is in the caller's process ancestry.
//! - **`server/discover` is mandatory.**
//! - **`tools/list` must be deterministically ordered** and carry `ttlMs` /
//!   `cacheScope`.
//! - **Human approval is the Multi Round-Trip Request pattern**: return
//!   `InputRequiredResult` with `inputRequests`; the client retries with
//!   `inputResponses`. This is how agent-initiated restore gets gated without
//!   inventing an approval mechanism.
//!
//! - **There are no server-initiated messages.** So when a restore happens behind an agent's
//!   back, the only way to tell it is to attach the news to whatever it asks for next. That is
//!   what [`mcp::server::Notice`] is for, and why the notice has to be durable rather than held
//!   in the memory of a process that exits between calls.
//!
//! The server lives in [`mcp`].

#![forbid(unsafe_code)]

pub mod mcp;

use engram_core::Attribution;

/// Evidence available when deciding which intent a burst belongs to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Evidence {
    /// An intent handle was passed over MCP for this repo.
    pub mcp_handle: bool,
    /// The writing process was traced to a known agent pid.
    pub writer_is_known_agent: bool,
    /// An agent hook fired around the burst window.
    pub hook_fired: bool,
    /// A session transcript showed activity overlapping the burst.
    pub transcript_overlap: bool,
    /// Some weaker timing correlation exists.
    pub timing_only: bool,
}

/// Pick the strongest available attribution.
///
/// Ordered, not additive: weaker corroboration must never inflate a stronger
/// signal's confidence, because a number derived from stacked guesses reads as
/// certainty to a user. `Attribution::default_confidence` supplies the value, so the
/// table in §7 of the design doc has exactly one implementation.
#[must_use]
pub fn attribute(e: Evidence) -> Attribution {
    if e.mcp_handle {
        Attribution::Declared
    } else if e.writer_is_known_agent {
        Attribution::Process
    } else if e.hook_fired {
        Attribution::Hook
    } else if e.transcript_overlap {
        Attribution::AdapterWindow
    } else if e.timing_only {
        Attribution::Heuristic
    } else {
        Attribution::Unattributed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_evidence_means_no_claim() {
        let a = attribute(Evidence::default());
        assert_eq!(a, Attribution::Unattributed);
        assert_eq!(a.default_confidence(), 0);
        assert!(!a.is_certain());
    }

    #[test]
    fn a_declared_handle_wins_over_everything() {
        let a = attribute(Evidence {
            mcp_handle: true,
            timing_only: true,
            transcript_overlap: true,
            ..Default::default()
        });
        assert_eq!(a, Attribution::Declared);
        assert!(a.is_certain());
    }

    #[test]
    fn weak_evidence_never_stacks_into_certainty() {
        // The failure mode this guards: three shaky signals agreeing, presented as
        // fact. Confidence must stay at the strongest single signal.
        let a = attribute(Evidence {
            hook_fired: true,
            transcript_overlap: true,
            timing_only: true,
            ..Default::default()
        });
        assert_eq!(a, Attribution::Hook);
        assert_eq!(a.default_confidence(), 75);
        assert!(!a.is_certain(), "corroboration is not declaration");
    }

    #[test]
    fn only_a_declared_handle_is_ever_certain() {
        for a in Attribution::ALL {
            if a.is_certain() {
                assert_eq!(*a, Attribution::Declared, "{a} must not claim certainty");
            }
        }
    }

    #[test]
    fn transcript_overlap_alone_stays_a_hedge() {
        // Adapters read undocumented formats. Timing overlap is suggestive, not proof,
        // and the UI renders anything under 80 as "likely".
        let a = attribute(Evidence {
            transcript_overlap: true,
            ..Default::default()
        });
        assert_eq!(a.default_confidence(), 50);
        assert!(a.default_confidence() < 80);
    }
}
