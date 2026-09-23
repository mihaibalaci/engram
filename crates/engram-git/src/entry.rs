//! Worktree entries: what kind of thing a path is, and the git mode for it.

use std::fs::Metadata;
use std::path::Path;

use gix::objs::tree::EntryKind as GixKind;

use crate::error::{Error, Result};

/// The kinds of worktree entry Engram captures.
///
/// Deliberately narrow. Everything not listed here — fifos, sockets, device nodes — is
/// recorded as an omission rather than captured, because there is no honest blob
/// representation of them and pretending otherwise produces a restore that hangs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Executable,
    /// Captured as a blob holding the link target. Never followed: following symlinks
    /// would let a link out of the worktree pull in arbitrary files, and on restore
    /// would let one write outside the worktree.
    Symlink,
    /// Submodule. The commit sha is recorded; the submodule is never recursed into.
    Gitlink,
}

impl EntryKind {
    /// Git's file mode for this entry.
    #[must_use]
    pub const fn mode(self) -> u32 {
        match self {
            Self::File => 0o100_644,
            Self::Executable => 0o100_755,
            Self::Symlink => 0o120_000,
            Self::Gitlink => 0o160_000,
        }
    }

    #[must_use]
    pub const fn to_gix(self) -> GixKind {
        match self {
            Self::File => GixKind::Blob,
            Self::Executable => GixKind::BlobExecutable,
            Self::Symlink => GixKind::Link,
            Self::Gitlink => GixKind::Commit,
        }
    }

    #[must_use]
    pub const fn from_mode(mode: u32) -> Option<Self> {
        match mode {
            0o100_644 => Some(Self::File),
            0o100_755 => Some(Self::Executable),
            0o120_000 => Some(Self::Symlink),
            0o160_000 => Some(Self::Gitlink),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_executable(self) -> bool {
        matches!(self, Self::Executable)
    }

    /// Classify from `symlink_metadata` — never `metadata`, which follows links.
    ///
    /// Returns `None` for anything git cannot represent, which the caller records as
    /// an omission.
    #[must_use]
    pub fn from_metadata(md: &Metadata) -> Option<Self> {
        let ft = md.file_type();
        if ft.is_symlink() {
            return Some(Self::Symlink);
        }
        if !ft.is_file() {
            // Directories are structure, not entries. Sockets, fifos and devices have
            // no blob representation.
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Git records exactly one bit of permission: owner-execute. Group and
            // other bits are not represented, so do not consult them.
            let owner_exec = md.permissions().mode() & 0o100 != 0;
            Some(if owner_exec {
                Self::Executable
            } else {
                Self::File
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self::File)
        }
    }
}

/// A repo-relative path, validated for use as a git tree path.
///
/// Git tree paths are `/`-separated and must not contain `.`, `..`, or an empty
/// component. Validating once at construction means the tree builder and the restore
/// planner cannot be handed a traversal.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelPath(String);

impl RelPath {
    /// Validate a `/`-separated relative path.
    pub fn new(s: impl Into<String>) -> Result<Self> {
        let s = s.into();
        if s.is_empty() {
            return Err(Error::Other("empty path".into()));
        }
        if s.starts_with('/') {
            return Err(Error::PathEscapesWorktree(s.into()));
        }
        for component in s.split('/') {
            if component.is_empty() || component == "." || component == ".." {
                return Err(Error::PathEscapesWorktree(s.into()));
            }
        }
        // `.git` at the root is the repository itself; anywhere else it is a nested
        // repo or a submodule's own git dir. Never a tree entry.
        if s == ".git" || s.starts_with(".git/") {
            return Err(Error::PathEscapesWorktree(s.into()));
        }
        Ok(Self(s))
    }

    /// Derive a relative path from an absolute path inside `root`.
    pub fn from_absolute(root: &Path, abs: &Path) -> Result<Self> {
        let rel = abs
            .strip_prefix(root)
            .map_err(|_| Error::PathEscapesWorktree(abs.to_path_buf()))?;
        let s = rel
            .to_str()
            .ok_or_else(|| Error::NonUtf8Path(abs.to_path_buf()))?;
        // Normalise separators so Windows paths would produce the same tree bytes.
        Self::new(s.replace('\\', "/"))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// Nesting depth. 1 for a root-level file. The multiplier in the incremental
    /// snapshot's O(changed paths × depth) cost.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.0.split('/').count()
    }

    #[must_use]
    pub fn to_absolute(&self, root: &Path) -> std::path::PathBuf {
        root.join(&self.0)
    }
}

impl std::fmt::Display for RelPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_match_gits_encoding() {
        assert_eq!(EntryKind::File.mode(), 0o100_644);
        assert_eq!(EntryKind::Executable.mode(), 0o100_755);
        assert_eq!(EntryKind::Symlink.mode(), 0o120_000);
        assert_eq!(EntryKind::Gitlink.mode(), 0o160_000);

        for k in [
            EntryKind::File,
            EntryKind::Executable,
            EntryKind::Symlink,
            EntryKind::Gitlink,
        ] {
            assert_eq!(EntryKind::from_mode(k.mode()), Some(k));
            assert_eq!(k.to_gix() as u16, u16::try_from(k.mode()).unwrap());
        }
        assert_eq!(
            EntryKind::from_mode(0o040_000),
            None,
            "trees are not entries"
        );
    }

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        for bad in [
            "",
            "/etc/passwd",
            "../outside",
            "a/../../b",
            "a//b",
            "a/./b",
            ".git",
            ".git/config",
            ".git/hooks/pre-commit",
        ] {
            assert!(
                RelPath::new(bad).is_err(),
                "{bad:?} must be rejected before it reaches a tree builder"
            );
        }
    }

    #[test]
    fn accepts_ordinary_paths() {
        for good in [
            "a",
            "src/main.rs",
            "a/b/c/d.txt",
            ".github/workflows/ci.yml",
        ] {
            assert_eq!(RelPath::new(good).unwrap().as_str(), good);
        }
        // A file merely *named* like git's directory is fine.
        assert!(RelPath::new(".gitignore").is_ok());
        assert!(RelPath::new("src/.gitattributes").is_ok());
    }

    #[test]
    fn depth_counts_components() {
        assert_eq!(RelPath::new("a").unwrap().depth(), 1);
        assert_eq!(RelPath::new("a/b/c.rs").unwrap().depth(), 3);
    }

    #[test]
    fn from_absolute_rejects_paths_outside_the_root() {
        let root = Path::new("/w/repo");
        assert_eq!(
            RelPath::from_absolute(root, Path::new("/w/repo/src/a.rs"))
                .unwrap()
                .as_str(),
            "src/a.rs"
        );
        assert!(RelPath::from_absolute(root, Path::new("/w/other/a.rs")).is_err());
        assert!(RelPath::from_absolute(root, Path::new("/etc/passwd")).is_err());
    }
}
