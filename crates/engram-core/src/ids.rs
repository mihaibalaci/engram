//! Typed ULID identifiers.
//!
//! ULIDs rather than UUIDs for one concrete reason: they sort lexicographically in
//! creation order. That makes `refs/engram/snapshot/<ulid>` chronological when git
//! lists it, makes `ORDER BY id` a valid substitute for `ORDER BY created_at`, and
//! makes the sink push in decision #2 idempotent by upsert. See
//! `docs/DESIGN-PHASE1.md` §4.
//!
//! # Monotonicity is not free
//!
//! A plain `Ulid::new()` randomises the 80 low bits, so ids minted inside the same
//! millisecond sort *randomly* among themselves. That is not a theoretical concern
//! here: closing a burst writes a snapshot and several rows in one go, and a fast
//! agent run mints ids well inside one millisecond tick.
//!
//! So all ids come from a single process-wide monotonic [`ulid::Generator`], which
//! increments the random component instead of re-rolling it when the millisecond has
//! not advanced. The daemon is the only process that mints ids (clients request
//! operations, they do not invent identities), so one generator is sufficient and the
//! mutex is never contended in practice.

use std::fmt;
use std::str::FromStr;
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use ulid::{Generator, Ulid};

use crate::error::{Error, Result};

static GENERATOR: LazyLock<Mutex<Generator>> = LazyLock::new(|| Mutex::new(Generator::new()));

/// Mint a monotonically increasing ULID.
///
/// Falls back to a random ULID if the generator cannot maintain monotonicity — which
/// happens when the wall clock steps backwards. Losing strict ordering for one id is
/// strictly better than failing to record a snapshot, so this degrades rather than
/// erring. The authoritative ordering is always the row's `created_at`.
fn next_ulid() -> Ulid {
    match GENERATOR.lock() {
        Ok(mut g) => g.generate().unwrap_or_else(|_| Ulid::new()),
        // Poisoned only if a thread panicked mid-generate. Ids must keep flowing.
        Err(poisoned) => poisoned
            .into_inner()
            .generate()
            .unwrap_or_else(|_| Ulid::new()),
    }
}

macro_rules! typed_id {
    ($(#[$doc:meta])* $name:ident, $label:literal) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Ulid);

        impl $name {
            pub const LABEL: &'static str = $label;

            /// Mint a new id. Monotonic with respect to every other id minted in this
            /// process, including ids of other types.
            #[must_use]
            pub fn new() -> Self {
                Self(next_ulid())
            }

            #[must_use]
            pub const fn from_ulid(u: Ulid) -> Self {
                Self(u)
            }

            #[must_use]
            pub const fn as_ulid(&self) -> Ulid {
                self.0
            }

            /// Creation time in milliseconds since the Unix epoch, recovered from the
            /// id's own timestamp prefix. Useful for sanity checks; the authoritative
            /// value is always the row's `created_at`.
            #[must_use]
            pub fn timestamp_ms(&self) -> u64 {
                self.0.timestamp_ms()
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(s: &str) -> Result<Self> {
                Ulid::from_string(s).map(Self).map_err(|_| Error::MalformedId {
                    kind: $label,
                    value: s.to_owned(),
                })
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, ser: S) -> std::result::Result<S::Ok, S::Error> {
                ser.serialize_str(&self.0.to_string())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
                let s = String::deserialize(de)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }

        #[cfg(feature = "sql")]
        impl rusqlite::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                Ok(rusqlite::types::ToSqlOutput::from(self.0.to_string()))
            }
        }

        #[cfg(feature = "sql")]
        impl rusqlite::types::FromSql for $name {
            fn column_result(
                v: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                let s = v.as_str()?;
                s.parse()
                    .map_err(|e| rusqlite::types::FromSqlError::Other(Box::new(e)))
            }
        }
    };
}

typed_id!(
    /// A logical unit of work a human recognises: "add rate limiting".
    IntentId,
    "intent"
);
typed_id!(
    /// One settled group of filesystem writes.
    BurstId,
    "burst"
);
typed_id!(
    /// A captured working tree. Backed by a real commit under `refs/engram/snapshot/`.
    SnapshotId,
    "snapshot"
);
typed_id!(
    /// One working-tree rewrite, including its pre-image and planned operations.
    RestoreId,
    "restore"
);
typed_id!(
    /// A watched git working tree. Note: one per worktree, not per repository.
    RepoId,
    "repo"
);
typed_id!(
    /// Something an agent needs to be told about on its next tool call.
    NoticeId,
    "notice"
);

impl SnapshotId {
    /// The ref that keeps this snapshot's objects reachable.
    ///
    /// One ref per snapshot, so retention is a ref delete rather than a history
    /// rewrite. `docs/DESIGN-PHASE1.md` §4 records why the oplog-chain alternative
    /// was rejected.
    #[must_use]
    pub fn ref_name(&self) -> String {
        format!("refs/engram/snapshot/{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_string() {
        let id = IntentId::new();
        assert_eq!(id, id.to_string().parse::<IntentId>().unwrap());
    }

    #[test]
    fn rejects_garbage() {
        assert!("not-a-ulid".parse::<SnapshotId>().is_err());
        assert!("".parse::<SnapshotId>().is_err());
    }

    #[test]
    fn sorts_in_creation_order_even_within_one_millisecond() {
        // Regression guard. A plain Ulid::new() fails this: it re-rolls 80 random bits
        // per id, so a tight loop inside one millisecond tick produces ids in random
        // order. Closing a burst mints several ids that fast, and a snapshot ref
        // listing that is not chronological is a wrong timeline.
        let as_minted: Vec<SnapshotId> = (0..512).map(|_| SnapshotId::new()).collect();

        let mut sorted = as_minted.clone();
        sorted.sort();
        assert_eq!(sorted, as_minted, "ids must sort in mint order");

        // The ref layout relies on the *textual* form ordering too, since that is what
        // git sorts when listing refs/engram/snapshot/*.
        let text: Vec<String> = as_minted.iter().map(ToString::to_string).collect();
        let mut sorted_text = text.clone();
        sorted_text.sort();
        assert_eq!(
            sorted_text, text,
            "lexicographic order must match mint order, or ref listing stops being chronological"
        );

        let unique: std::collections::BTreeSet<_> = text.iter().collect();
        assert_eq!(unique.len(), 512, "ids must be unique");
    }

    #[test]
    fn monotonic_across_id_types() {
        // One shared generator, so a snapshot minted after a burst sorts after it.
        // Cross-type ordering matters when reconstructing a timeline from mixed rows.
        let b = BurstId::new();
        let s = SnapshotId::new();
        assert!(
            s.as_ulid() > b.as_ulid(),
            "later id must sort after earlier one across types"
        );
    }

    #[test]
    fn ref_name_is_namespaced() {
        let id = SnapshotId::new();
        let name = id.ref_name();
        assert!(name.starts_with("refs/engram/snapshot/"));
        assert!(
            !name.starts_with("refs/heads/") && !name.starts_with("refs/tags/"),
            "snapshots must never land in a namespace git tooling treats as the user's"
        );
    }

    #[test]
    fn ids_are_not_interchangeable() {
        // Compile-time property, asserted here as documentation: this must not build.
        // let _: SnapshotId = IntentId::new();
        let s = SnapshotId::new().to_string();
        assert!(
            s.parse::<IntentId>().is_ok(),
            "same wire format, distinct types"
        );
    }
}
