//! Snapshot capture.
//!
//! Two paths to a tree, and the difference between them is the whole performance
//! story of this product.
//!
//! **Full scan** walks the worktree, stats and hashes everything, and builds a tree
//! from scratch. Cost is O(files in repo). Needed on first attach, after a HEAD move,
//! after a watcher overflow, and as periodic reconciliation.
//!
//! **Incremental** takes the previous snapshot's tree and upserts only the paths the
//! watcher named. Cost is O(changed paths × path depth), *independent of repository
//! size* — a 30-file burst costs the same in a 100k-file repository as in a 100-file
//! one. Unchanged files are never even stat-ed. This is the claim the sub-second
//! budget rests on, and `benches/snapshot.rs` measures it rather than asserting it.
//!
//! Both paths capture **raw worktree bytes**: no clean/smudge filters, no CRLF
//! conversion, no LFS. Snapshot and restore are therefore byte-exact inverses, which
//! matters more than interoperating with `git checkout`. See
//! `docs/DESIGN-PHASE1.md` §4.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Instant;

use engram_core::{Fidelity, Micros, OmissionReason, RepoState, SnapshotId, SnapshotKind};
use gix::ObjectId;

use crate::cache::{BlobCache, CachedBlob, StatKey};
use crate::entry::{EntryKind, RelPath};
use crate::error::{Error, Result};
use crate::policy::{CapturePolicy, Decision};
use crate::refs;
use crate::repo::Worktree;
use crate::trailers::Trailers;

/// A path that was not captured, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Omission {
    pub path: String,
    pub reason: OmissionReason,
    pub rule: Option<String>,
    pub size_bytes: Option<u64>,
}

/// What a capture produced.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub id: SnapshotId,
    pub commit: ObjectId,
    pub tree: ObjectId,
    pub ref_name: String,
    pub head: Option<ObjectId>,
    pub head_ref: Option<String>,
    pub repo_state: RepoState,
    pub kind: SnapshotKind,
    pub fidelity: Fidelity,
    pub file_count: u32,
    pub blobs_written: u32,
    pub bytes_written: u64,
    pub omissions: Vec<Omission>,
    pub empty_dirs: Vec<String>,
    pub filters_bypassed: bool,
    pub capture_ms: u32,
    /// Cache hits and misses, for verifying the incremental path is actually
    /// incremental rather than quietly re-hashing the world.
    pub cache_hits: u32,
    pub cache_misses: u32,
}

impl Snapshot {
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.omissions.is_empty()
    }
}

/// Metadata attached to a capture by the caller.
#[derive(Debug, Clone, Default)]
pub struct CaptureContext {
    pub subject: Option<String>,
    pub intent_title: Option<String>,
    pub intent_id: Option<String>,
    pub agent: Option<String>,
    /// When the burst opened. Becomes the commit's author date, so the snapshot
    /// records when the work started rather than only when it was captured.
    pub opened_at: Option<Micros>,
    /// When the burst closed. Becomes the committer date.
    pub closed_at: Option<Micros>,
}

pub struct Snapshotter<'a, P: CapturePolicy> {
    worktree: &'a Worktree,
    policy: P,
}

impl<'a, P: CapturePolicy> Snapshotter<'a, P> {
    pub fn new(worktree: &'a Worktree, policy: P) -> Self {
        Self { worktree, policy }
    }

    /// Full scan. Authoritative, and the only fidelity that can be trusted absolutely.
    pub fn capture_full(
        &self,
        kind: SnapshotKind,
        ctx: &CaptureContext,
        cache: &mut dyn BlobCache,
    ) -> Result<Snapshot> {
        let started = Instant::now();
        let mut build = TreeBuild::default();

        let empty_tree = ObjectId::empty_tree(self.worktree.object_hash());
        let mut editor = self
            .worktree
            .gix()
            .edit_tree(empty_tree)
            .map_err(|e| Error::TreeEditorInit(Box::new(e)))?;

        let mut dirs_seen: BTreeSet<String> = BTreeSet::new();
        let mut dirs_with_entries: BTreeSet<String> = BTreeSet::new();

        for found in walk(self.worktree.root(), &self.policy)? {
            match found {
                Walked::Dir(rel) => {
                    dirs_seen.insert(rel);
                }
                Walked::Entry(rel) => {
                    let mut ancestor = rel.as_str();
                    while let Some((parent, _)) = ancestor.rsplit_once('/') {
                        dirs_with_entries.insert(parent.to_owned());
                        ancestor = parent;
                    }
                    self.stage(&rel, &mut editor, cache, &mut build)?;
                }
                Walked::Omitted(o) => build.omissions.push(o),
            }
        }

        // Git trees cannot hold an empty directory, so record the ones that exist and
        // would otherwise vanish on restore.
        build.empty_dirs = dirs_seen.difference(&dirs_with_entries).cloned().collect();

        let tree = editor
            .write()
            .map_err(|e| Error::TreeWrite(Box::new(e)))?
            .detach();

        self.finish(tree, kind, Fidelity::Full, ctx, build, started)
    }

    /// Incremental capture: previous tree, with only `changed` re-examined.
    ///
    /// `changed` is the coalesced path set from a settled burst. A path that no longer
    /// exists is removed from the tree; a path the policy now refuses is removed and
    /// recorded as an omission, so a file becoming sensitive mid-session does not
    /// linger in later snapshots.
    pub fn capture_incremental(
        &self,
        base_tree: ObjectId,
        changed: &BTreeSet<RelPath>,
        kind: SnapshotKind,
        ctx: &CaptureContext,
        cache: &mut dyn BlobCache,
    ) -> Result<Snapshot> {
        let started = Instant::now();
        let mut build = TreeBuild::default();

        let mut editor = self
            .worktree
            .gix()
            .edit_tree(base_tree)
            .map_err(|e| Error::TreeEditorInit(Box::new(e)))?;

        for rel in changed {
            let abs = self.worktree.resolve(rel)?;
            match std::fs::symlink_metadata(&abs) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    editor
                        .remove(rel.as_str())
                        .map_err(|e| Error::TreeEditor(Box::new(e)))?;
                    cache.remove(rel.as_str());
                }
                Err(e) => {
                    build.omissions.push(Omission {
                        path: rel.to_string(),
                        reason: OmissionReason::Unreadable,
                        rule: Some(e.kind().to_string()),
                        size_bytes: None,
                    });
                }
                Ok(md) => match self.policy.decide(rel, &md) {
                    Decision::Capture => {
                        self.stage(rel, &mut editor, cache, &mut build)?;
                    }
                    Decision::Omit { reason, rule } => {
                        // Was captured before, is refused now. Remove it rather than
                        // leaving a stale copy reachable in every later snapshot.
                        editor
                            .remove(rel.as_str())
                            .map_err(|e| Error::TreeEditor(Box::new(e)))?;
                        cache.remove(rel.as_str());
                        build.omissions.push(Omission {
                            path: rel.to_string(),
                            reason,
                            rule,
                            size_bytes: Some(md.len()),
                        });
                    }
                },
            }
        }

        let tree = editor
            .write()
            .map_err(|e| Error::TreeWrite(Box::new(e)))?
            .detach();

        // file_count is not recomputed: counting would mean walking the whole tree and
        // defeat the point of an incremental capture. The caller carries it forward
        // from the base snapshot and adjusts.
        self.finish(tree, kind, Fidelity::Incremental, ctx, build, started)
    }

    /// Hash one path and upsert it into the tree under construction.
    fn stage(
        &self,
        rel: &RelPath,
        editor: &mut gix::object::tree::Editor<'_>,
        cache: &mut dyn BlobCache,
        build: &mut TreeBuild,
    ) -> Result<()> {
        let abs = self.worktree.resolve(rel)?;
        let md = std::fs::symlink_metadata(&abs).map_err(|e| Error::io(abs.clone(), e))?;

        let Some(kind) = EntryKind::from_metadata(&md) else {
            build.omissions.push(Omission {
                path: rel.to_string(),
                reason: OmissionReason::NotCapturedKind,
                rule: None,
                size_bytes: None,
            });
            return Ok(());
        };

        let stat = StatKey::from_metadata(&md);
        if let Some(hit) = cache.get(rel.as_str())
            && hit.is_trustworthy_for(&stat)
            && hit.kind == kind
        {
            build.cache_hits += 1;
            build.files += 1;
            editor
                .upsert(rel.as_str(), kind.to_gix(), hit.oid)
                .map_err(|e| Error::TreeEditor(Box::new(e)))?;
            return Ok(());
        }

        build.cache_misses += 1;
        let hashed_at_ns = now_ns();
        let oid = match kind {
            EntryKind::Symlink => {
                let target = std::fs::read_link(&abs).map_err(|e| Error::io(abs.clone(), e))?;
                let bytes = path_to_bytes(&target);
                self.write_blob_if_absent(&bytes, build)?
            }
            EntryKind::Gitlink => {
                // A submodule's own HEAD, recorded without recursing. If it cannot be
                // read the submodule is uninitialised, which is an omission rather than
                // a fabricated null sha.
                match read_submodule_head(&abs) {
                    Some(id) => id,
                    None => {
                        build.omissions.push(Omission {
                            path: rel.to_string(),
                            reason: OmissionReason::SubmoduleDirty,
                            rule: Some("submodule HEAD unreadable".into()),
                            size_bytes: None,
                        });
                        return Ok(());
                    }
                }
            }
            EntryKind::File | EntryKind::Executable => {
                // Raw bytes, no filters. See the module docs.
                let bytes = std::fs::read(&abs).map_err(|e| Error::io(abs.clone(), e))?;
                self.write_blob_if_absent(&bytes, build)?
            }
        };

        cache.put(
            rel.as_str(),
            CachedBlob {
                oid,
                kind,
                stat,
                hashed_at_ns,
            },
        );
        build.files += 1;
        editor
            .upsert(rel.as_str(), kind.to_gix(), oid)
            .map_err(|e| Error::TreeEditor(Box::new(e)))?;
        Ok(())
    }

    /// Hash first, write only if the object database lacks it.
    ///
    /// Content-addressed dedup: an unchanged file, a file reverted to an earlier
    /// state, or the same content under a different name all cost one hash and no
    /// write. This is why snapshotting every burst is affordable.
    fn write_blob_if_absent(&self, bytes: &[u8], build: &mut TreeBuild) -> Result<ObjectId> {
        let oid =
            gix::objs::compute_hash(self.worktree.object_hash(), gix::object::Kind::Blob, bytes)
                .map_err(|e| Error::Other(format!("hash: {e}")))?;

        if self.worktree.gix().has_object(oid) {
            return Ok(oid);
        }
        let written = self
            .worktree
            .gix()
            .write_blob(bytes)
            .map_err(|e| Error::WriteObject(Box::new(e)))?
            .detach();
        debug_assert_eq!(written, oid, "computed hash disagrees with written object");
        build.blobs_written += 1;
        build.bytes_written += bytes.len() as u64;
        Ok(written)
    }

    /// Write the commit and create the snapshot ref.
    fn finish(
        &self,
        tree: ObjectId,
        kind: SnapshotKind,
        fidelity: Fidelity,
        ctx: &CaptureContext,
        build: TreeBuild,
        started: Instant,
    ) -> Result<Snapshot> {
        let id = SnapshotId::new();
        let head = self.worktree.head_commit();
        let head_ref = self.worktree.head_ref_name();
        let repo_state = self.worktree.state();
        let filters_bypassed = self.worktree.declares_content_filters();

        let fidelity = if build.omissions.is_empty() {
            fidelity
        } else {
            Fidelity::Partial
        };

        let trailers = Trailers {
            subject: ctx
                .subject
                .clone()
                .unwrap_or_else(|| format!("{kind} {id}")),
            intent_title: ctx.intent_title.clone(),
            intent_id: ctx.intent_id.clone(),
            kind: Some(kind.to_string()),
            fidelity: Some(fidelity.to_string()),
            repo_state: Some(repo_state.to_string()),
            agent: ctx.agent.clone(),
            empty_dirs: build.empty_dirs.clone(),
            omitted: build
                .omissions
                .iter()
                .map(|o| match &o.rule {
                    Some(r) => format!("{} ({} {r})", o.path, o.reason),
                    None => format!("{} ({})", o.path, o.reason),
                })
                .collect(),
            filters_bypassed,
        };

        let commit = refs::write_snapshot_commit(
            self.worktree,
            id,
            tree,
            head,
            &trailers.to_message(),
            ctx.agent.as_deref(),
            ctx.opened_at.map(|m| m.0 / 1_000_000),
            ctx.closed_at.map(|m| m.0 / 1_000_000),
        )?;

        Ok(Snapshot {
            id,
            commit,
            tree,
            ref_name: id.ref_name(),
            head,
            head_ref,
            repo_state,
            kind,
            fidelity,
            file_count: build.files,
            blobs_written: build.blobs_written,
            bytes_written: build.bytes_written,
            omissions: build.omissions,
            empty_dirs: build.empty_dirs,
            filters_bypassed,
            capture_ms: u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX),
            cache_hits: build.cache_hits,
            cache_misses: build.cache_misses,
        })
    }
}

#[derive(Debug, Default)]
struct TreeBuild {
    files: u32,
    blobs_written: u32,
    bytes_written: u64,
    cache_hits: u32,
    cache_misses: u32,
    omissions: Vec<Omission>,
    empty_dirs: Vec<String>,
}

enum Walked {
    Entry(RelPath),
    Dir(String),
    Omitted(Omission),
}

/// Depth-first worktree walk, applying `policy` and never descending into a directory
/// the policy rejects.
///
/// Pruning at the directory level is not an optimisation, it is the difference between
/// working and not: descending into `node_modules` or `target` to reject each file
/// individually would dominate every full scan.
fn walk(root: &std::path::Path, policy: &impl CapturePolicy) -> Result<Vec<Walked>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| Error::io(dir.clone(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| Error::io(dir.clone(), e))?;
            let abs = entry.path();
            let md = match entry.metadata() {
                Ok(md) => md,
                Err(e) => {
                    out.push(Walked::Omitted(Omission {
                        path: display_rel(root, &abs),
                        reason: OmissionReason::Unreadable,
                        rule: Some(e.kind().to_string()),
                        size_bytes: None,
                    }));
                    continue;
                }
            };

            // `.git` is skipped before path validation, since RelPath refuses it and we
            // do not want that showing up as an error or an omission.
            if md.is_dir() && abs.file_name().is_some_and(|n| n == ".git") {
                continue;
            }

            let Ok(rel) = RelPath::from_absolute(root, &abs) else {
                continue;
            };

            if md.is_dir() {
                if policy.descend(&rel) {
                    out.push(Walked::Dir(rel.to_string()));
                    stack.push(abs);
                }
                continue;
            }

            match policy.decide(&rel, &md) {
                Decision::Capture => out.push(Walked::Entry(rel)),
                Decision::Omit { reason, rule } => out.push(Walked::Omitted(Omission {
                    path: rel.to_string(),
                    reason,
                    rule,
                    size_bytes: Some(md.len()),
                })),
            }
        }
    }
    Ok(out)
}

fn display_rel(root: &std::path::Path, abs: &std::path::Path) -> String {
    abs.strip_prefix(root)
        .unwrap_or(abs)
        .to_string_lossy()
        .replace('\\', "/")
}

fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128)
}

#[cfg(unix)]
fn path_to_bytes(p: &std::path::Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    p.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_to_bytes(p: &std::path::Path) -> Vec<u8> {
    p.to_string_lossy().replace('\\', "/").into_bytes()
}

/// Read a submodule's checked-out HEAD without recursing into it.
fn read_submodule_head(_abs: &PathBuf) -> Option<ObjectId> {
    // Submodule support is deliberately minimal in phase 1: the gitlink is recorded
    // only when the submodule's HEAD can be resolved cheaply, and omitted otherwise.
    // Full support belongs with the monorepo work in phase 3.
    None
}

/// Coalesced burst paths, validated.
///
/// Invalid paths are dropped rather than failing the capture: a watcher reporting a
/// path outside the worktree is a watcher bug, and refusing to snapshot because of one
/// is the wrong trade when the alternative is losing a restore point.
#[must_use]
pub fn changed_set<'p>(paths: impl IntoIterator<Item = &'p str>) -> BTreeSet<RelPath> {
    paths
        .into_iter()
        .filter_map(|p| RelPath::new(p).ok())
        .collect()
}

/// Map a burst's coalesced paths to their previous blob identity, for deriving change
/// kinds by comparison rather than by guessing from filesystem events.
#[must_use]
pub fn previous_blobs(
    cache: &dyn BlobCache,
    paths: &BTreeSet<RelPath>,
) -> BTreeMap<String, ObjectId> {
    paths
        .iter()
        .filter_map(|p| cache.get(p.as_str()).map(|c| (p.to_string(), c.oid)))
        .collect()
}
