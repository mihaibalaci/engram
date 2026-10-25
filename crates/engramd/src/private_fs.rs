//! Owner-only state: the directory is `0700` and every file in it `0600`, whatever the umask.
//!
//! # Why permissions are set explicitly instead of trusting the umask
//!
//! The state directory holds the index (every prompt an agent was given, every path it touched),
//! the RPC socket (which can restore files) and the UI token. Before this module all of it was
//! created with whatever the umask allowed, so a `022` umask left the index world-readable and a
//! `000` one left the socket world-connectable. The mode passed to `mkdir`/`open` is masked by the
//! umask, so each create is followed by a `chmod`, which is not.
//!
//! # Why the umask itself is left alone
//!
//! A daemon-wide `umask(077)` would be one line, and wrong: restore writes worktree files and
//! gitoxide writes objects under the inherited umask, so a restored `0644` file would come back
//! `0600`. That is a behaviour change in a path the safety contract covers, to fix a problem that
//! only exists inside one directory.
//!
//! `engram-cli` has its own copy of [`ensure_state_dir`] and [`write_private`], because it creates
//! the directory and `engramd.log` before any daemon exists. Both copies are tested over the same
//! five fixture directories, so a drift between them fails a test (design §2.2).

use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// What [`ensure_state_dir`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateDir {
    /// It did not exist and was created `0700`.
    Created,
    /// It existed, owned by us, already `0700`.
    Kept,
    /// It existed, owned by us, with these looser permission bits; it is `0700` now.
    Tightened { from: u32 },
}

/// Make `path` an owner-only directory, or refuse to use it.
///
/// Refuses, creating nothing, when the path is not a directory (a symlink included: the check is
/// on the link, so a link cannot redirect the state somewhere it was not checked), when another
/// user owns it, or when it is sticky and world-writable like `/tmp`, where tightening would take
/// a shared directory away from everybody else. The error names the path and the reason.
pub fn ensure_state_dir(path: &Path) -> Result<StateDir, String> {
    ensure_state_dir_as(path, nix::unistd::geteuid().as_raw())
}

/// [`ensure_state_dir`] for a given effective uid, so the ownership refusal is testable without
/// a second account.
fn ensure_state_dir_as(path: &Path, euid: u32) -> Result<StateDir, String> {
    let shown = path.display();
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|e| format!("{shown}: cannot create the state directory: {e}"))?;
            std::fs::set_permissions(path, Permissions::from_mode(0o700))
                .map_err(|e| format!("{shown}: cannot set the state directory to 0700: {e}"))?;
            Ok(StateDir::Created)
        }
        Err(e) => Err(format!("{shown}: cannot inspect the state directory: {e}")),
        Ok(md) => {
            if !md.file_type().is_dir() {
                return Err(format!(
                    "{shown}: refusing to use this as the state directory: it is not a directory"
                ));
            }
            if md.uid() != euid {
                return Err(format!(
                    "{shown}: refusing to use this as the state directory: it is owned by uid {}, \
                     not by this user (uid {euid})",
                    md.uid()
                ));
            }
            let mode = md.mode();
            if mode & 0o1002 == 0o1002 {
                return Err(format!(
                    "{shown}: refusing to use this as the state directory: it is sticky and \
                     world-writable (mode {:04o}), a shared directory like /tmp. Point \
                     ENGRAM_STATE_DIR at a directory of its own.",
                    mode & 0o7777
                ));
            }
            let bits = mode & 0o777;
            if bits == 0o700 {
                return Ok(StateDir::Kept);
            }
            std::fs::set_permissions(path, Permissions::from_mode(0o700))
                .map_err(|e| format!("{shown}: cannot set the state directory to 0700: {e}"))?;
            Ok(StateDir::Tightened { from: bits })
        }
    }
}

/// Write `bytes` to `path` as an owner-only file, replacing what was there.
///
/// The `chmod` after the write is what covers a file that already existed with looser bits: the
/// mode given to `open` applies only when the file is created.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.flush()?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))
}

/// Create `path` empty and `0600` if it does not exist; never truncate it if it does.
///
/// For `engram.db`: SQLite opens an existing file as it is and creates `-wal` and `-shm` with the
/// database file's permissions, so a database that starts life `0600` keeps its sidecars `0600`
/// too. `create_new` rather than a truncating write, because two daemons racing to start both
/// get here before either holds the lock, and the loser must not empty the winner's index.
pub fn create_private_if_missing(path: &Path) -> std::io::Result<()> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => std::fs::set_permissions(path, Permissions::from_mode(0o600)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// The files an earlier build may have left group- or world-readable.
pub const PRIVATE_FILES: &[&str] = &[
    "engram.db",
    "engram.db-wal",
    "engram.db-shm",
    "daemon.lock",
    "engramd.log",
];

/// `chmod 0600` every file in [`PRIVATE_FILES`] that exists with looser bits, at every start.
///
/// For upgrades: an install from before this module has a `0644` index, and the daemon starting
/// is the only moment that is sure to come. Only regular files are touched. Returns the names it
/// tightened, for the log.
pub fn tighten_existing(state_dir: &Path) -> Vec<&'static str> {
    let mut tightened = Vec::new();
    for name in PRIVATE_FILES {
        let path = state_dir.join(name);
        let Ok(md) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !md.file_type().is_file() || md.mode() & 0o777 == 0o600 {
            continue;
        }
        match std::fs::set_permissions(&path, Permissions::from_mode(0o600)) {
            Ok(()) => tightened.push(*name),
            Err(e) => tracing::warn!(path = %path.display(), %e, "could not set 0600"),
        }
    }
    tightened
}

#[cfg(test)]
mod tests {
    //! The five fixture cases of design §2.2. `engram-cli`'s `private_fs` runs the same five, so
    //! a change to one copy's rules that is not made to the other fails there.

    use super::*;

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    fn euid() -> u32 {
        nix::unistd::geteuid().as_raw()
    }

    #[test]
    fn a_missing_directory_is_created_owner_only() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("a/b/state");
        assert_eq!(ensure_state_dir(&dir).unwrap(), StateDir::Created);
        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn an_owned_0700_directory_is_kept_as_it_is() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("state");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        assert_eq!(ensure_state_dir(&dir).unwrap(), StateDir::Kept);
        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn an_owned_0755_directory_is_tightened_and_says_from_what() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("state");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            ensure_state_dir(&dir).unwrap(),
            StateDir::Tightened { from: 0o755 }
        );
        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn a_sticky_world_writable_directory_is_refused_and_left_alone() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("shared");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, Permissions::from_mode(0o1777)).unwrap();
        let err = ensure_state_dir(&dir).unwrap_err();
        assert!(err.contains("sticky and world-writable"), "{err}");
        assert!(err.contains(&dir.display().to_string()), "{err}");
        assert_eq!(mode(&dir), 0o1777, "a shared directory must not be changed");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn a_regular_file_is_refused() {
        let base = tempfile::tempdir().unwrap();
        let file = base.path().join("state");
        std::fs::write(&file, b"x").unwrap();
        let err = ensure_state_dir(&file).unwrap_err();
        assert!(err.contains("not a directory"), "{err}");
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
    }

    #[test]
    fn a_directory_owned_by_someone_else_is_refused() {
        // Asserted against a uid that is not ours, which is the same comparison the real check
        // makes against a directory another account owns.
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("state");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        let err = ensure_state_dir_as(&dir, euid().wrapping_add(1)).unwrap_err();
        assert!(err.contains("owned by uid"), "{err}");
        assert_eq!(mode(&dir), 0o755, "a refused directory must not be changed");
    }

    #[test]
    fn write_private_tightens_a_file_that_already_existed() {
        let base = tempfile::tempdir().unwrap();
        let file = base.path().join("ui.token");
        std::fs::write(&file, b"old").unwrap();
        std::fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        write_private(&file, b"new").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(mode(&file), 0o600);
    }

    #[test]
    fn create_private_if_missing_never_truncates() {
        let base = tempfile::tempdir().unwrap();
        let file = base.path().join("engram.db");
        create_private_if_missing(&file).unwrap();
        assert_eq!(mode(&file), 0o600);
        std::fs::write(&file, b"index").unwrap();
        create_private_if_missing(&file).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"index");
    }

    #[test]
    fn tighten_existing_fixes_loose_files_and_skips_missing_ones() {
        let base = tempfile::tempdir().unwrap();
        for name in ["engram.db", "daemon.lock"] {
            let p = base.path().join(name);
            std::fs::write(&p, b"").unwrap();
            std::fs::set_permissions(&p, Permissions::from_mode(0o644)).unwrap();
        }
        let done = tighten_existing(base.path());
        assert_eq!(done, vec!["engram.db", "daemon.lock"]);
        assert_eq!(mode(&base.path().join("engram.db")), 0o600);
        assert_eq!(mode(&base.path().join("daemon.lock")), 0o600);
        assert!(tighten_existing(base.path()).is_empty(), "already 0600");
    }
}
