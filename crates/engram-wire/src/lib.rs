//! Engram sync wire protocol, version 1.
//!
//! The contract between a laptop running `engramd` in `client` mode and `engram-server`.
//! Three things live here so the two ends cannot drift apart:
//!
//! - **The types** ([`types`]). Every request struct is `deny_unknown_fields`, and no
//!   struct has a field that could hold file content, a diff, a git object id, an absolute
//!   path, a token or a log line. The client serializes nothing but these types, so "only
//!   metadata leaves the laptop" is a property of the type definitions, not of a filter
//!   that might be forgotten. Free text that a person or an agent wrote (intent title and
//!   body, checkpoint labels) is the exception the types cannot rule out; it passes through
//!   `engram_core::secrets::redact` on both ends, and a repository can withhold it.
//! - **The limits** ([`limits`]): per-field caps, and the per-event and per-batch byte
//!   budgets that keep one oversized event from ever blocking an outbox.
//! - **The validator** ([`validate`]): [`validate::parse_batch`] and
//!   [`validate::validate_batch`] are the one implementation of the boundary rules. The
//!   client runs `validate_batch` before sending and the server runs `parse_batch` after
//!   receiving, so both agree on whether a fault is in one event (the client dead-letters
//!   that event) or in the batch as a whole (a version skew: the client keeps everything).
//!
//! Responses are deliberately lenient (unknown fields are ignored, never obeyed): the
//! client acts on per-event acknowledgements and a retry hint, and on nothing else.
//!
//! Dependencies: `engram-core`, `serde`, `serde_json`, `ulid`. The repository key's
//! SHA-256 is implemented here ([`sha256`]) rather than pulling a hashing crate into a
//! crate both binaries link.

#![forbid(unsafe_code)]

pub mod limits;
mod sha256;
pub mod types;
pub mod validate;

pub use limits::{
    Limit, MAX_BATCH_BYTES, MAX_EVENT_BYTES, TRUNCATION_MARKER, event_size, truncate_to,
};
pub use types::*;
pub use validate::{Reason, WireError, parse_batch, validate_batch};
