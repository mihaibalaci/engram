//! The stat cache: path -> blob identity, keyed on filesystem stat data.
//!
//! This is the mechanism behind the sub-second snapshot budget. On a burst we
//! re-hash only the paths the watcher named; everything else comes from here at zero
//! I/O cost. Because the dedup key is the blob sha, an unchanged file is free
//! *forever* — across branches and commits, not just across consecutive snapshots.
//!
//! Defined as a trait so this crate stays free of SQL. The daemon backs it with the
//! `worktree_cache` table; tests and benchmarks use [`MemoryCache`].

use std::collections::HashMap;
use std::fs::Metadata;

use gix::ObjectId;

use crate::entry::EntryKind;

/// Stat identity of a file, as far as change detection is concerned.
///
/// Includes `ctime`, `ino` and `dev` as well as the obvious `size`/`mtime`: an atomic
/// replace via `rename(2)` — which is how both editors and Engram's own restore write
/// files — can preserve mtime while changing inode, and agents that rewrite a file to
/// the same length in the same second are common enough to matter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatKey {
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
    pub ino: u64,
    pub dev: u64,
    pub mode: u32,
}

impl StatKey {
    #[must_use]
    pub fn from_metadata(md: &Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                size: md.size(),
                mtime_ns: i128::from(md.mtime()) * 1_000_000_000 + i128::from(md.mtime_nsec()),
                ctime_ns: i128::from(md.ctime()) * 1_000_000_000 + i128::from(md.ctime_nsec()),
                ino: md.ino(),
                dev: md.dev(),
                mode: md.mode(),
            }
        }
        #[cfg(not(unix))]
        {
            // Phase 1 targets macOS and Linux. This keeps the type compiling
            // elsewhere while guaranteeing a cache miss, which is the safe direction.
            let _ = md;
            Self {
                size: 0,
                mtime_ns: 0,
                ctime_ns: 0,
                ino: 0,
                dev: 0,
                mode: 0,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedBlob {
    pub oid: ObjectId,
    pub kind: EntryKind,
    pub stat: StatKey,
    /// Timestamp of the scan that produced this entry, in nanoseconds, used for the
    /// racily-clean check.
    pub hashed_at_ns: i128,
}

impl CachedBlob {
    /// Whether this entry can be trusted for a file currently stat-ing as `now`.
    ///
    /// Two conditions, and the second is the one everybody forgets. Git calls it
    /// "racily clean": if a file's mtime is not strictly older than the moment we
    /// hashed it, a write could have landed inside the same timestamp tick and be
    /// invisible. Such an entry must be re-hashed. Skipping this check is the classic
    /// source of "the tool lost my edit", and it is exactly the kind of bug that only
    /// shows up under an agent writing fast.
    #[must_use]
    pub fn is_trustworthy_for(&self, now: &StatKey) -> bool {
        &self.stat == now && self.stat.mtime_ns < self.hashed_at_ns
    }
}

/// Lookup and update of blob identity by path.
pub trait BlobCache {
    fn get(&self, rel_path: &str) -> Option<CachedBlob>;
    fn put(&mut self, rel_path: &str, entry: CachedBlob);
    fn remove(&mut self, rel_path: &str);
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// In-memory cache for tests and benchmarks.
#[derive(Debug, Default)]
pub struct MemoryCache {
    entries: HashMap<String, CachedBlob>,
    pub hits: u64,
    pub misses: u64,
}

impl MemoryCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reset hit/miss counters without discarding entries.
    pub fn reset_stats(&mut self) {
        self.hits = 0;
        self.misses = 0;
    }
}

impl BlobCache for MemoryCache {
    fn get(&self, rel_path: &str) -> Option<CachedBlob> {
        self.entries.get(rel_path).copied()
    }

    fn put(&mut self, rel_path: &str, entry: CachedBlob) {
        self.entries.insert(rel_path.to_owned(), entry);
    }

    fn remove(&mut self, rel_path: &str) {
        self.entries.remove(rel_path);
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(mtime_ns: i128) -> StatKey {
        StatKey {
            size: 10,
            mtime_ns,
            ctime_ns: mtime_ns,
            ino: 1,
            dev: 1,
            mode: 0o100_644,
        }
    }

    fn cached(stat_at: i128, hashed_at_ns: i128) -> CachedBlob {
        CachedBlob {
            oid: gix::hash::Kind::Sha1.null(),
            kind: EntryKind::File,
            stat: stat(stat_at),
            hashed_at_ns,
        }
    }

    #[test]
    fn identical_stat_and_an_older_mtime_is_a_hit() {
        let c = cached(1_000, 2_000);
        assert!(c.is_trustworthy_for(&stat(1_000)));
    }

    #[test]
    fn any_stat_difference_is_a_miss() {
        let c = cached(1_000, 2_000);
        let mut changed = stat(1_000);
        changed.size = 11;
        assert!(!c.is_trustworthy_for(&changed));

        let mut reinoded = stat(1_000);
        reinoded.ino = 2; // atomic replace via rename(2) preserving mtime
        assert!(
            !c.is_trustworthy_for(&reinoded),
            "an inode change must invalidate: this is how editors and our own restore write files"
        );

        let mut chmodded = stat(1_000);
        chmodded.mode = 0o100_755;
        assert!(!c.is_trustworthy_for(&chmodded));
    }

    #[test]
    fn racily_clean_entries_are_distrusted() {
        // Hashed at the same nanosecond the file claims to have been modified: a write
        // could have landed inside that tick and be invisible. Must re-hash.
        let c = cached(2_000, 2_000);
        assert!(
            !c.is_trustworthy_for(&stat(2_000)),
            "equal mtime and hash time must not be trusted"
        );

        // Modified *after* we hashed it. Also not trustworthy.
        let c = cached(3_000, 2_000);
        assert!(!c.is_trustworthy_for(&stat(3_000)));
    }
}
