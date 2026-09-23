//! Edit-burst detection.
//!
//! An agent writing 30 files over 8 seconds is one intent, not 30. Grouping those
//! writes correctly is, as the parent design puts it, most of the product's perceived
//! intelligence — so it lives in a pure state machine with an injected clock, and is
//! tested without touching a filesystem.
//!
//! The filesystem adapter (`notify` plus gitignore filtering) is step 3 of
//! `docs/DESIGN-PHASE1.md` §17 and feeds [`Signal`]s into [`BurstMachine`].
//!
//! # What this machine deliberately does not decide
//!
//! It reports *which paths were touched*, not what happened to them. Whether a path
//! was added, modified or deleted is determined by the snapshotter diffing against
//! the previous snapshot's tree, because only the tree knows the prior state. A file
//! created and deleted inside one burst correctly yields no change at all, and no
//! heuristic here has to guess at it.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use engram_core::{BurstCloseReason, BurstId, Micros, Origin};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BurstConfig {
    /// Quiet period before an open burst settles.
    ///
    /// 1200 ms: long enough to span an agent's think-then-write cadence and a
    /// formatter running on save, short enough that a human waiting for a checkpoint
    /// does not notice. The single most behaviour-defining constant in the product.
    pub quiet_micros: u64,
    /// Hard cap on burst duration. A long agent run becomes a sequence of linked
    /// bursts rather than one opaque blob, which keeps restore granularity usable.
    pub max_duration_micros: u64,
}

impl Default for BurstConfig {
    fn default() -> Self {
        Self {
            quiet_micros: 1_200_000,
            max_duration_micros: 120_000_000,
        }
    }
}

/// Input to the machine. Writes come from the filesystem watcher or the editor;
/// the rest are boundary signals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// A qualifying write. Already filtered against gitignore and the capture policy
    /// by the caller — floods must be dropped at the edge, not buffered here.
    Write {
        path: String,
        origin: Origin,
    },
    /// HEAD moved: commit, checkout, rebase. A strong intent boundary.
    HeadChanged,
    /// The git index changed. A git command ran.
    IndexChanged,
    /// An agent or human asked for a checkpoint explicitly.
    Declared,
    /// A restore is about to run; close cleanly so the restore is not captured as a
    /// mysterious unattributed burst.
    PreRestore,
    Shutdown,
    /// Clock advance with no event. The caller drives this from a timer.
    Tick,
}

/// What the caller must do as a result of a signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Idle,
    Opened(BurstId),
    /// Snapshot now. `paths` is the coalesced set; the snapshotter diffs it against
    /// the previous tree to derive actual changes.
    Closed(ClosedBurst),
    /// The hard cap split a long run: close the first, and a continuation is already
    /// open holding the event that triggered the split.
    ClosedAndReopened {
        closed: ClosedBurst,
        opened: BurstId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedBurst {
    pub id: BurstId,
    pub opened_at: Micros,
    pub closed_at: Micros,
    pub reason: BurstCloseReason,
    /// Coalesced path set with the strongest origin observed for each.
    pub paths: BTreeMap<String, Origin>,
    /// Raw events seen, before coalescing. Diagnostic only.
    pub event_count: u32,
    /// Set when this burst continues an earlier one split by the duration cap.
    pub continues: Option<BurstId>,
}

impl ClosedBurst {
    #[must_use]
    pub fn path_count(&self) -> usize {
        self.paths.len()
    }

    /// Whether any path in this burst arrived as an editor save, which is the
    /// available evidence that a human was involved.
    #[must_use]
    pub fn has_human_writes(&self) -> bool {
        self.paths.values().any(Origin::is_likely_human)
    }
}

#[derive(Debug)]
struct Open {
    id: BurstId,
    opened_at: Micros,
    last_event_at: Micros,
    paths: BTreeMap<String, Origin>,
    event_count: u32,
    continues: Option<BurstId>,
}

#[derive(Debug)]
pub struct BurstMachine {
    config: BurstConfig,
    open: Option<Open>,
}

impl BurstMachine {
    #[must_use]
    pub const fn new(config: BurstConfig) -> Self {
        Self { config, open: None }
    }

    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open.is_some()
    }

    #[must_use]
    pub fn open_burst_id(&self) -> Option<BurstId> {
        self.open.as_ref().map(|o| o.id)
    }

    /// Deadline by which the caller should deliver a [`Signal::Tick`], so an idle
    /// burst settles on time. `None` when nothing is open and no timer is needed.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Micros> {
        self.open.as_ref().map(|o| {
            let quiet_at = o
                .last_event_at
                .0
                .saturating_add(i64::try_from(self.config.quiet_micros).unwrap_or(i64::MAX));
            let cap_at = o
                .opened_at
                .0
                .saturating_add(i64::try_from(self.config.max_duration_micros).unwrap_or(i64::MAX));
            Micros(quiet_at.min(cap_at))
        })
    }

    pub fn handle(&mut self, signal: Signal, now: Micros) -> Outcome {
        match signal {
            Signal::Write { path, origin } => self.on_write(path, origin, now),
            Signal::HeadChanged => self.close_if_open(BurstCloseReason::HeadChange, now),
            Signal::IndexChanged => self.close_if_open(BurstCloseReason::IndexChange, now),
            Signal::Declared => self.close_if_open(BurstCloseReason::Declared, now),
            Signal::PreRestore => self.close_if_open(BurstCloseReason::PreRestore, now),
            Signal::Shutdown => self.close_if_open(BurstCloseReason::Shutdown, now),
            Signal::Tick => self.on_tick(now),
        }
    }

    fn on_write(&mut self, path: String, origin: Origin, now: Micros) -> Outcome {
        match self.open.as_mut() {
            None => {
                let id = BurstId::new();
                let mut paths = BTreeMap::new();
                paths.insert(path, origin);
                self.open = Some(Open {
                    id,
                    opened_at: now,
                    last_event_at: now,
                    paths,
                    event_count: 1,
                    continues: None,
                });
                Outcome::Opened(id)
            }
            Some(open) => {
                // Cap check happens before recording, so the triggering event belongs
                // to the continuation rather than to the burst it overflowed.
                if now.since(open.opened_at) >= self.config.max_duration_micros {
                    let previous = open.id;
                    let closed = self.take_closed(BurstCloseReason::MaxDuration, now);
                    let id = BurstId::new();
                    let mut paths = BTreeMap::new();
                    paths.insert(path, origin);
                    self.open = Some(Open {
                        id,
                        opened_at: now,
                        last_event_at: now,
                        paths,
                        event_count: 1,
                        continues: Some(previous),
                    });
                    return Outcome::ClosedAndReopened { closed, opened: id };
                }

                open.event_count = open.event_count.saturating_add(1);
                open.last_event_at = now;
                // An editor save is positive evidence a human touched this path, so it
                // outranks a bare filesystem write if both are seen.
                open.paths
                    .entry(path)
                    .and_modify(|existing| {
                        if origin.is_likely_human() {
                            *existing = origin;
                        }
                    })
                    .or_insert(origin);
                Outcome::Idle
            }
        }
    }

    fn on_tick(&mut self, now: Micros) -> Outcome {
        let Some(open) = self.open.as_ref() else {
            return Outcome::Idle;
        };
        if now.since(open.opened_at) >= self.config.max_duration_micros {
            return Outcome::Closed(self.take_closed(BurstCloseReason::MaxDuration, now));
        }
        if now.since(open.last_event_at) >= self.config.quiet_micros {
            return Outcome::Closed(self.take_closed(BurstCloseReason::Quiet, now));
        }
        Outcome::Idle
    }

    fn close_if_open(&mut self, reason: BurstCloseReason, now: Micros) -> Outcome {
        if self.open.is_none() {
            return Outcome::Idle;
        }
        Outcome::Closed(self.take_closed(reason, now))
    }

    fn take_closed(&mut self, reason: BurstCloseReason, now: Micros) -> ClosedBurst {
        let open = self.open.take().expect("caller checked");
        ClosedBurst {
            id: open.id,
            opened_at: open.opened_at,
            // Guard against a backwards clock step producing closed_at < opened_at,
            // which would render as a negative duration in the UI.
            closed_at: Micros(now.0.max(open.opened_at.0)),
            reason,
            paths: open.paths,
            event_count: open.event_count,
            continues: open.continues,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &str) -> Signal {
        Signal::Write {
            path: path.to_owned(),
            origin: Origin::FsWrite,
        }
    }

    fn save(path: &str) -> Signal {
        Signal::Write {
            path: path.to_owned(),
            origin: Origin::EditorSave,
        }
    }

    fn machine() -> BurstMachine {
        BurstMachine::new(BurstConfig::default())
    }

    #[test]
    fn thirty_writes_over_eight_seconds_are_one_burst() {
        let mut m = machine();
        let mut t = Micros(0);

        assert!(matches!(m.handle(write("src/a.rs"), t), Outcome::Opened(_)));
        for i in 1..30 {
            t = Micros(i * 270_000); // ~8s spread, each gap under the quiet period
            assert_eq!(m.handle(write(&format!("src/f{i}.rs")), t), Outcome::Idle);
        }

        // Still open until it goes quiet.
        t = Micros(t.0 + 1_000_000);
        assert_eq!(m.handle(Signal::Tick, t), Outcome::Idle);

        t = Micros(t.0 + 300_000);
        let Outcome::Closed(b) = m.handle(Signal::Tick, t) else {
            panic!("expected close")
        };
        assert_eq!(b.reason, BurstCloseReason::Quiet);
        assert_eq!(b.path_count(), 30);
        assert_eq!(b.event_count, 30);
        assert!(!m.is_open());
    }

    #[test]
    fn repeated_writes_to_one_path_coalesce() {
        let mut m = machine();
        m.handle(write("src/a.rs"), Micros(0));
        for i in 1..50 {
            m.handle(write("src/a.rs"), Micros(i * 1_000));
        }
        let Outcome::Closed(b) = m.handle(Signal::Tick, Micros(5_000_000)) else {
            panic!()
        };
        assert_eq!(b.path_count(), 1, "one path, however many events");
        assert_eq!(b.event_count, 50, "raw count is kept for diagnostics");
    }

    #[test]
    fn an_editor_save_outranks_a_bare_write_on_the_same_path() {
        let mut m = machine();
        m.handle(write("src/a.rs"), Micros(0));
        m.handle(save("src/a.rs"), Micros(1_000));
        m.handle(write("src/a.rs"), Micros(2_000));

        let Outcome::Closed(b) = m.handle(Signal::Tick, Micros(9_000_000)) else {
            panic!()
        };
        assert_eq!(b.paths["src/a.rs"], Origin::EditorSave);
        assert!(
            b.has_human_writes(),
            "evidence of a human edit must not be erased by a later agent write"
        );
    }

    #[test]
    fn the_duration_cap_splits_into_a_linked_continuation() {
        let cfg = BurstConfig {
            quiet_micros: 1_200_000,
            max_duration_micros: 10_000_000,
        };
        let mut m = BurstMachine::new(cfg);

        let Outcome::Opened(first) = m.handle(write("a"), Micros(0)) else {
            panic!()
        };
        // Steady writes inside the quiet window so only the cap can fire.
        for i in 1..10 {
            m.handle(write(&format!("f{i}")), Micros(i * 1_000_000));
        }

        let Outcome::ClosedAndReopened { closed, opened } =
            m.handle(write("late"), Micros(10_500_000))
        else {
            panic!("cap must split rather than extend")
        };
        assert_eq!(closed.id, first);
        assert_eq!(closed.reason, BurstCloseReason::MaxDuration);
        assert!(
            !closed.paths.contains_key("late"),
            "the triggering write belongs to the continuation"
        );
        assert_eq!(m.open_burst_id(), Some(opened));

        let Outcome::Closed(second) = m.handle(Signal::Tick, Micros(12_000_000)) else {
            panic!()
        };
        assert_eq!(
            second.continues,
            Some(first),
            "the chain must be reconstructable"
        );
        assert!(second.paths.contains_key("late"));
    }

    #[test]
    fn git_operations_are_hard_boundaries() {
        for (signal, expected) in [
            (Signal::HeadChanged, BurstCloseReason::HeadChange),
            (Signal::IndexChanged, BurstCloseReason::IndexChange),
            (Signal::Declared, BurstCloseReason::Declared),
            (Signal::PreRestore, BurstCloseReason::PreRestore),
            (Signal::Shutdown, BurstCloseReason::Shutdown),
        ] {
            let mut m = machine();
            m.handle(write("src/a.rs"), Micros(0));
            let Outcome::Closed(b) = m.handle(signal.clone(), Micros(100)) else {
                panic!("{signal:?} must close an open burst")
            };
            assert_eq!(b.reason, expected);
        }
    }

    #[test]
    fn boundary_signals_on_an_idle_machine_do_nothing() {
        let mut m = machine();
        assert_eq!(m.handle(Signal::HeadChanged, Micros(0)), Outcome::Idle);
        assert_eq!(m.handle(Signal::Tick, Micros(0)), Outcome::Idle);
        assert_eq!(m.handle(Signal::Shutdown, Micros(0)), Outcome::Idle);
        assert!(!m.is_open());
    }

    #[test]
    fn a_backwards_clock_step_cannot_produce_a_negative_duration() {
        let mut m = machine();
        m.handle(write("a"), Micros(5_000_000));
        // NTP steps the clock back mid-burst.
        let Outcome::Closed(b) = m.handle(Signal::Shutdown, Micros(1_000_000)) else {
            panic!()
        };
        assert!(
            b.closed_at >= b.opened_at,
            "closed_at {} < opened_at {}",
            b.closed_at,
            b.opened_at
        );
    }

    #[test]
    fn deadline_is_the_earlier_of_quiet_and_cap() {
        let cfg = BurstConfig {
            quiet_micros: 1_000_000,
            max_duration_micros: 4_000_000,
        };
        let mut m = BurstMachine::new(cfg);
        assert_eq!(m.next_deadline(), None, "no timer needed while idle");

        m.handle(write("a"), Micros(0));
        assert_eq!(
            m.next_deadline(),
            Some(Micros(1_000_000)),
            "quiet is nearer"
        );

        m.handle(write("b"), Micros(3_500_000));
        assert_eq!(
            m.next_deadline(),
            Some(Micros(4_000_000)),
            "cap is nearer once the burst has run long"
        );
    }

    #[test]
    fn closing_leaves_the_machine_ready_for_the_next_burst() {
        let mut m = machine();
        m.handle(write("a"), Micros(0));
        assert!(matches!(
            m.handle(Signal::Tick, Micros(2_000_000)),
            Outcome::Closed(_)
        ));
        // The next write must open a *new* burst, not resurrect the old one.
        let Outcome::Opened(second) = m.handle(write("b"), Micros(3_000_000)) else {
            panic!("machine did not reset")
        };
        let Outcome::Closed(b) = m.handle(Signal::Tick, Micros(9_000_000)) else {
            panic!()
        };
        assert_eq!(b.id, second);
        assert_eq!(b.path_count(), 1, "state must not leak between bursts");
        assert_eq!(b.continues, None);
    }
}
