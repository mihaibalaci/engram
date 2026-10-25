//! Filesystem watching, edit-burst detection, and the capture policy.
//!
//! The pipeline, and where each piece lives:
//!
//! ```text
//!  notify ──▶ events::translate ──▶ policy::Policy ──▶ burst::BurstMachine ──▶ snapshot
//!             (pure, testable)      (gitignore +       (pure, clock injected)
//!                                    deny + secrets)
//! ```
//!
//! Everything except the `notify` wiring itself is a pure function of its inputs, which
//! is deliberate: a watcher is the hardest part of this system to test, so the logic is
//! pushed out of it until what remains is a thin translation of one library's event type
//! into ours.
//!
//! See `docs/DESIGN-PHASE1.md` §5 for the capture policy and §7 for burst detection.

#![forbid(unsafe_code)]

pub mod burst;
pub mod events;
pub mod excludes;
pub mod policy;
/// The secret patterns moved to `engram-core` (the sync path redacts with them too); this
/// re-export keeps every `engram_watch::secrets` path, and capture's `scan`, unchanged.
pub use engram_core::secrets;

#[cfg(feature = "notify-backend")]
pub mod watcher;

pub use burst::{BurstConfig, BurstMachine, ClosedBurst, Outcome, Signal};
pub use events::{Action, DropReason, RawEvent, RawKind, classify_path, translate};
pub use excludes::{Excludes, Verdict};
pub use policy::{Policy, PolicyConfig, Tier, Why};
pub use secrets::{ScanResult, scan};
