//! Opening a worktree, and the facts about it that snapshot and restore need.

use std::path::{Path, PathBuf};

use engram_core::{RefBackend, RepoState};
use gix::ObjectId;

use crate::error::{Error, Result};

/// A git working tree Engram can snapshot.
pub struct Worktree {
    repo: gix::Repository,
    root: PathBuf,
}

impl std::fmt::Debug for Worktree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worktree")
            .field("root", &self.root)
            .field("git_dir", &self.repo.git_dir())
            .finish_non_exhaustive()
    }
}

impl Worktree {
    /// Open the worktree containing `path`.
    pub fn discover(path: impl AsRef<Path>) -> Result<Self> {
        let repo = gix::discover(path.as_ref()).map_err(|e| Error::Discover(Box::new(e)))?;
        Self::from_repo(repo)
    }

    /// Open exactly `path`, which must be a worktree root or git dir.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let repo = gix::open(path.as_ref()).map_err(|e| Error::Open(Box::new(e)))?;
        Self::from_repo(repo)
    }

    fn from_repo(repo: gix::Repository) -> Result<Self> {
        let root = repo
            .workdir()
            .ok_or_else(|| Error::BareRepository(repo.git_dir().to_path_buf()))?
            // Canonicalise once: every path this crate handles is compared against it,
            // and on macOS /tmp is a symlink to /private/tmp, so an uncanonicalised
            // root makes every strip_prefix fail in a way that only shows up in tests.
            .canonicalize()
            .map_err(|e| Error::io(repo.git_dir().to_path_buf(), e))?;
        Ok(Self { repo, root })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn git_dir(&self) -> &Path {
        self.repo.git_dir()
    }

    /// Where refs and objects live. Differs from [`Self::git_dir`] for linked
    /// worktrees, which share one object database — so snapshots taken in one are
    /// visible from its siblings, which is correct.
    #[must_use]
    pub fn common_dir(&self) -> &Path {
        self.repo.common_dir()
    }

    #[must_use]
    pub fn gix(&self) -> &gix::Repository {
        &self.repo
    }

    #[must_use]
    pub fn object_hash(&self) -> gix::hash::Kind {
        self.repo.object_hash()
    }

    /// Ref storage backend.
    ///
    /// gitoxide cannot write reftable. Detecting it here means a clear message at
    /// attach time instead of a failure halfway through a user's first snapshot.
    #[must_use]
    pub fn ref_backend(&self) -> RefBackend {
        let reftable_marker = self.common_dir().join("reftable");
        if reftable_marker.is_dir() {
            return RefBackend::Reftable;
        }
        match self
            .repo
            .config_snapshot()
            .string("extensions.refStorage")
            .as_deref()
        {
            Some(v) if v.eq_ignore_ascii_case(b"reftable".as_slice()) => RefBackend::Reftable,
            _ => RefBackend::Files,
        }
    }

    /// Fail early if this repository cannot be written safely.
    pub fn check_supported(&self) -> Result<()> {
        if self.ref_backend() == RefBackend::Reftable {
            return Err(Error::ReftableUnsupported(self.root.clone()));
        }
        Ok(())
    }

    /// Commit HEAD points at, or `None` in a repository with no commits yet.
    ///
    /// An unborn HEAD is normal — `git init` then an agent writing files before the
    /// first commit is a common way to start, and snapshots must work there.
    #[must_use]
    pub fn head_commit(&self) -> Option<ObjectId> {
        self.repo.head_id().ok().map(|id| id.detach())
    }

    /// Symbolic ref HEAD points at, or `None` when detached.
    #[must_use]
    pub fn head_ref_name(&self) -> Option<String> {
        self.repo
            .head_name()
            .ok()
            .flatten()
            .map(|n| n.as_bstr().to_string())
    }

    /// In-progress git operation, detected from the marker files git itself uses.
    ///
    /// Anything other than [`RepoState::Clean`] makes the worktree unsafe to rewrite:
    /// git will later consume this state, and moving files underneath it produces a
    /// mess no amount of undo cleans up.
    #[must_use]
    pub fn state(&self) -> RepoState {
        let g = self.git_dir();
        // Order matters: a rebase can be in progress while MERGE_HEAD exists, and the
        // rebase is the more specific and more dangerous condition.
        if g.join("rebase-merge").is_dir() || g.join("rebase-apply").join("rebasing").is_file() {
            RepoState::Rebase
        } else if g.join("rebase-apply").is_dir() {
            RepoState::Am
        } else if g.join("CHERRY_PICK_HEAD").is_file() {
            RepoState::CherryPick
        } else if g.join("REVERT_HEAD").is_file() {
            RepoState::Revert
        } else if g.join("MERGE_HEAD").is_file() {
            RepoState::Merge
        } else if g.join("BISECT_LOG").is_file() {
            RepoState::Bisect
        } else {
            RepoState::Clean
        }
    }

    /// Whether `.gitattributes` anywhere in the worktree declares content filters.
    ///
    /// Engram captures raw worktree bytes and bypasses clean/smudge and eol
    /// conversion, which makes snapshot and restore byte-exact inverses. The cost is
    /// that on a filtered repository a snapshot blob may differ from what `git add`
    /// would store, so `git diff <snapshot> HEAD` can show spurious changes. We record
    /// the fact rather than silently diverging.
    ///
    /// Deliberately a cheap textual check: a correct answer needs per-path attribute
    /// resolution, and this only drives an advisory flag.
    #[must_use]
    pub fn declares_content_filters(&self) -> bool {
        let candidates = [
            self.root.join(".gitattributes"),
            self.common_dir().join("info").join("attributes"),
        ];
        candidates
            .iter()
            .any(|p| std::fs::read_to_string(p).is_ok_and(|s| declares_filters_in(&s)))
    }

    /// Absolute path for a repo-relative path, refusing anything that escapes.
    pub fn resolve(&self, rel: &crate::entry::RelPath) -> Result<PathBuf> {
        let abs = rel.to_absolute(&self.root);
        if !abs.starts_with(&self.root) {
            return Err(Error::PathEscapesWorktree(abs));
        }
        Ok(abs)
    }
}

/// Whether a `.gitattributes` body declares any attribute that converts content
/// between the worktree and the object database.
///
/// Needs real tokenising rather than substring matching: the most common way to ask for
/// eol normalisation is a bare `text` attribute with no `=`, as in `*.txt text`. The
/// negated forms (`-text`, and `binary`, which expands to `-diff -merge -text`) declare
/// that no conversion happens, so they cannot cause divergence and are not flagged.
fn declares_filters_in(body: &str) -> bool {
    const CONVERTING: [&str; 4] = ["text", "eol", "filter", "working-tree-encoding"];

    body.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .any(|line| {
            // First token is the path pattern; the rest are attributes.
            line.split_whitespace().skip(1).any(|attr| {
                if attr.starts_with('-') || attr.starts_with('!') {
                    return false;
                }
                let name = attr.split('=').next().unwrap_or(attr);
                CONVERTING.contains(&name)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestRepo;

    #[test]
    fn recognises_the_attribute_forms_that_convert_content() {
        for body in [
            "*.txt text",
            "* text=auto",
            "*.sh text eol=lf",
            "*.bin filter=lfs diff=lfs merge=lfs -text",
            "*.rs working-tree-encoding=UTF-16",
            "  *.md   text  ",
        ] {
            assert!(declares_filters_in(body), "should flag: {body:?}");
        }
    }

    #[test]
    fn ignores_attributes_that_cannot_cause_divergence() {
        for body in [
            "",
            "# *.txt text",
            "#*.bin filter=lfs",
            "*.bin -text",
            "*.png binary",
            "*.rs diff=rust",
            "*.lock merge=ours",
            "*.generated linguist-generated",
        ] {
            assert!(!declares_filters_in(body), "should not flag: {body:?}");
        }
    }

    #[test]
    fn a_pattern_named_like_an_attribute_is_not_an_attribute() {
        // The first token is the path pattern, never an attribute.
        assert!(!declares_filters_in("text"));
        assert!(!declares_filters_in("filter=notanattribute"));
    }

    #[test]
    fn opens_a_worktree_and_reports_its_layout() {
        let t = TestRepo::new();
        let w = t.worktree();
        assert_eq!(w.root(), t.path());
        assert!(w.git_dir().ends_with(".git"));
        assert_eq!(w.common_dir(), w.git_dir());
    }

    #[test]
    fn a_fresh_repo_is_clean_with_an_unborn_head() {
        let t = TestRepo::new();
        let w = t.worktree();
        assert_eq!(w.state(), RepoState::Clean);
        assert_eq!(w.head_commit(), None, "no commits yet");
        assert_eq!(w.ref_backend(), RefBackend::Files);
        w.check_supported().unwrap();
    }

    #[test]
    fn head_commit_and_ref_are_reported_after_a_commit() {
        let t = TestRepo::new();
        t.write("a.txt", b"hello");
        let head = t.commit_all("first");
        let w = t.worktree();
        assert_eq!(w.head_commit(), Some(head));
        assert_eq!(w.head_ref_name().as_deref(), Some("refs/heads/main"));
    }

    #[test]
    fn detects_an_interrupted_merge() {
        let t = TestRepo::new();
        t.write("a.txt", b"x");
        let head = t.commit_all("first");
        // Plant the marker git itself uses, rather than orchestrating a real conflict.
        std::fs::write(t.path().join(".git/MERGE_HEAD"), format!("{head}\n")).unwrap();

        let w = t.worktree();
        assert_eq!(w.state(), RepoState::Merge);
        assert!(
            !w.state().is_restorable(),
            "a restore must refuse to rewrite a worktree mid-merge"
        );
    }

    #[test]
    fn detects_reftable_from_config() {
        let t = TestRepo::new();
        std::fs::write(
            t.path().join(".git/config"),
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\trefStorage = reftable\n",
        )
        .unwrap();
        let w = t.worktree();
        assert_eq!(w.ref_backend(), RefBackend::Reftable);
        let err = w.check_supported().unwrap_err().to_string();
        assert!(err.contains("reftable"), "{err}");
        assert!(
            err.contains("ENGRAM_REF_FALLBACK"),
            "the message must say what to do: {err}"
        );
    }

    #[test]
    fn detects_declared_content_filters() {
        let t = TestRepo::new();
        assert!(!t.worktree().declares_content_filters());

        t.write(
            ".gitattributes",
            b"# a comment about filter=lfs\n*.txt text\n",
        );
        assert!(
            t.worktree().declares_content_filters(),
            "a text= attribute means eol conversion, so our blobs may differ from git's"
        );
    }

    #[test]
    fn comments_alone_do_not_count_as_filters() {
        let t = TestRepo::new();
        t.write(".gitattributes", b"# *.bin filter=lfs\n");
        assert!(!t.worktree().declares_content_filters());
    }
}
