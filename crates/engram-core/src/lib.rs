//! Engram domain types.
//!
//! Two jobs. First, distinct identifier types, so a `SnapshotId` cannot be passed
//! where an `IntentId` is expected — in a tool whose central operation is "restore
//! this thing", mixing those up at a call site is a data-loss bug, and the type
//! system is cheaper than a code review.
//!
//! Second, the enums that mirror the `CHECK` constraints in
//! `schema/0001_init.sql`. Those constraints are the real contract; these enums are
//! a projection of it. `engram-store`'s conformance test drives every variant of
//! every enum through the live schema, so a variant added here without a matching
//! migration fails the build rather than failing at 2am on a user's laptop.
//!
//! See `docs/DESIGN-PHASE1.md` §3 for the data model this describes.

pub mod enums;
pub mod error;
pub mod ids;
pub mod secrets;
pub mod time;

pub use enums::{
    Attribution, BurstCloseReason, ChangeKind, EntryKind, Fidelity, IntentOutcome, IntentSource,
    IntentStatus, JournalActor, JournalOp, NoticeKind, ObjectHash, OmissionReason, Origin,
    OutboxKind, OutboxState, PromptSetting, RefBackend, RepoState, RestoreOp, RestoreOpKind,
    RestoreRequester, RestoreScope, RestoreState, RetentionClass, RunState, ServerRepoState,
    SnapshotKind, SyncErrorClass, SyncMode, TokenState, WatchState,
};
pub use error::{Error, Result};
pub use ids::{BurstId, IntentId, NoticeId, RepoId, RestoreId, SnapshotId};
pub use time::Micros;
