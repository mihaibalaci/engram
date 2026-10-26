//! The sync gate: the only sync-related code the burst-settling thread may run.
//!
//! Every place that writes a syncable row (intent, burst, snapshot, finished restore) asks
//! [`SyncGate::decide`] before its transaction starts. That is two atomic loads (is this
//! machine a client, is this repository opted in) and one compare against the outbox cap,
//! all from memory, never a query. In local mode `client` is false and the answer is always
//! [`Decision::Skip`], so the outbox stays empty and capture does exactly what it did before
//! sync existed.
//!
//! When the answer is [`Decision::Enqueue`] the writer calls [`write`] inside its own open
//! transaction: one constant-size upsert of a reference row. [`Decision::Gap`] (outbox full)
//! bumps a counter instead, also constant-size, so an event over the cap is recorded as
//! missing, never dropped silently. Neither builds a payload, serializes, redacts, signals
//! another thread or touches the network; the sync thread finds new rows by polling.
//!
//! This module deliberately has no thread assertion and depends on nothing in
//! `crate::sync`: the source test in `tests/sync_boundary.rs` allows exactly `sync_gate`
//! and `engram_store::outbox::{enqueue, record_gap}` on the capture path.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use engram_core::{Micros, OutboxKind, RepoId};

use crate::repo::Watched;

/// Pending outbox rows above which new events are counted as a gap instead of queued.
/// Roughly months of one developer's activity; it exists so a laptop that never reaches its
/// server cannot grow the index without bound.
pub const OUTBOX_CAP: u64 = 200_000;

/// What a writer does about the outbox for one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Local mode, or the repository is not opted in: write nothing.
    Skip,
    /// Write (or fold into) the event's reference row.
    Enqueue,
    /// Opted in but the outbox is at its cap: count the event as missing.
    Gap,
}

/// In-memory gate state. Field `Engine.sync_gate`.
#[derive(Debug, Default)]
pub struct SyncGate {
    /// This machine is in `client` mode (`sync_config.mode`).
    client: AtomicBool,
    /// Pending outbox rows, loaded at start from `COUNT(*) … WHERE state = 'pending'` and
    /// kept current after each commit that adds or removes pending rows. Can be briefly
    /// stale, which moves the cap by a few rows and never loses an event.
    outbox_len: AtomicU64,
}

impl SyncGate {
    #[must_use]
    pub const fn new(client: bool, outbox_len: u64) -> Self {
        Self {
            client: AtomicBool::new(client),
            outbox_len: AtomicU64::new(outbox_len),
        }
    }

    pub fn set_client(&self, client: bool) {
        self.client.store(client, Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_client(&self) -> bool {
        self.client.load(Ordering::Relaxed)
    }

    /// Client mode and this repository opted in. Two atomic loads.
    #[must_use]
    pub fn should_enqueue(&self, w: &Watched) -> bool {
        self.client.load(Ordering::Relaxed) && w.sync_enabled()
    }

    #[must_use]
    pub fn has_room(&self) -> bool {
        self.outbox_len.load(Ordering::Relaxed) < OUTBOX_CAP
    }

    /// The decision for an event of `w`, computed before the event's transaction.
    #[must_use]
    pub fn decide(&self, w: &Watched) -> Decision {
        self.decide_for(self.should_enqueue(w))
    }

    /// The decision when whether the repository is opted in was established another way
    /// (the SQL fallback of `intent_end`, for a repository that is not attached).
    #[must_use]
    pub fn decide_for(&self, opted_in: bool) -> Decision {
        if !opted_in || !self.client.load(Ordering::Relaxed) {
            Decision::Skip
        } else if self.has_room() {
            Decision::Enqueue
        } else {
            Decision::Gap
        }
    }

    /// After commit: `n` new pending rows exist.
    pub fn note_enqueued(&self, n: u64) {
        if n > 0 {
            self.outbox_len.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// After commit: `n` pending rows were deleted or dead-lettered.
    pub fn note_acked(&self, n: u64) {
        if n > 0 {
            let _ = self
                .outbox_len
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(n))
                });
        }
    }

    /// Set the count outright (logout stores 0: every row was deleted).
    pub fn set_outbox_len(&self, n: u64) {
        self.outbox_len.store(n, Ordering::Relaxed);
    }

    #[cfg(test)]
    #[must_use]
    pub fn outbox_len(&self) -> u64 {
        self.outbox_len.load(Ordering::Relaxed)
    }
}

/// Apply a decision inside the caller's open transaction. Returns 1 when a new pending row
/// was inserted (the caller adds it to `outbox_len` after commit), else 0.
///
/// One constant-size statement or none. Errors propagate so the caller's transaction rolls
/// back with the event: an event row never commits without its reference.
pub fn write(
    conn: &rusqlite::Connection,
    decision: Decision,
    repo: RepoId,
    kind: OutboxKind,
    subject: &str,
    now: Micros,
) -> engram_store::Result<u32> {
    match decision {
        Decision::Skip => Ok(0),
        Decision::Enqueue => engram_store::outbox::enqueue(
            conn,
            &engram_store::outbox::Enqueue {
                repo,
                kind,
                subject,
                now,
            },
        )
        .map(u32::from),
        Decision::Gap => engram_store::outbox::record_gap(conn, repo, now).map(|()| 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watched(enabled: bool) -> Watched {
        let w = Watched::new(
            RepoId::new(),
            "/w".into(),
            "/w/.git".into(),
            engram_watch::policy::Policy::new(
                engram_watch::policy::PolicyConfig::default(),
                std::path::Path::new("/w"),
                std::path::Path::new("/w/.git"),
                std::collections::HashSet::new(),
            ),
        );
        w.set_sync_enabled(enabled);
        w
    }

    #[test]
    fn local_mode_skips_whatever_the_repository_says() {
        let gate = SyncGate::new(false, 0);
        assert_eq!(gate.decide(&watched(true)), Decision::Skip);
        assert_eq!(gate.decide(&watched(false)), Decision::Skip);
        assert_eq!(gate.decide_for(true), Decision::Skip);
    }

    #[test]
    fn client_mode_enqueues_only_opted_in_repositories_until_the_cap() {
        let gate = SyncGate::new(true, OUTBOX_CAP - 1);
        assert_eq!(gate.decide(&watched(false)), Decision::Skip);
        assert_eq!(gate.decide(&watched(true)), Decision::Enqueue);
        gate.note_enqueued(1);
        assert_eq!(gate.decide(&watched(true)), Decision::Gap);
        gate.note_acked(5);
        assert_eq!(gate.outbox_len(), OUTBOX_CAP - 5);
        assert_eq!(gate.decide(&watched(true)), Decision::Enqueue);
        gate.note_acked(u64::MAX);
        assert_eq!(gate.outbox_len(), 0, "the counter saturates at zero");
    }
}
