//! Owner-only state directory and files, for what the CLI creates before any daemon exists.
//!
//! A copy of the rules in `engramd::private_fs` (design §2.2): `spawn_daemon` creates the state
//! directory and opens `engramd.log` before there is a daemon to do it, so the CLI needs the same
//! decisions. The two copies are tested over the same five fixture directories, so a change to
//! one that is not made to the other fails a test. See the daemon's module for why the umask is
//! left alone.

use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// What [`ensure_state_dir`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateDir {
    Created,
    Kept,
    Tightened { from: u32 },
}

/// Make `path` an owner-only directory, or refuse to use it, creating nothing.
pub fn ensure_state_dir(path: &Path) -> Result<StateDir, String> {
    ensure_state_dir_as(path, nix::unistd::geteuid().as_raw())
}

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
/// Unused by the binary: the installer writes `service.json` with `install::exec::write_atomic`
/// (temporary file and rename). Kept with [`ensure_state_dir`] so the two copies of these rules
/// stay side by side.
#[allow(dead_code)]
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

/// Open `path` for appending as an owner-only file: created `0600`, or tightened if it exists.
pub fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    let f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(f)
}

#[cfg(test)]
mod tests {
    //! The same five fixture cases as `engramd::private_fs::tests`.

    use super::*;

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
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
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("state");
        std::fs::create_dir(&dir).unwrap();
        let other = nix::unistd::geteuid().as_raw().wrapping_add(1);
        let err = ensure_state_dir_as(&dir, other).unwrap_err();
        assert!(err.contains("owned by uid"), "{err}");
    }

    #[test]
    fn private_files_are_0600_whether_new_or_existing() {
        let base = tempfile::tempdir().unwrap();
        let file = base.path().join("service.json");
        std::fs::write(&file, b"old").unwrap();
        std::fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        write_private(&file, b"new").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(mode(&file), 0o600);

        let log = base.path().join("engramd.log");
        std::fs::write(&log, b"earlier\n").unwrap();
        std::fs::set_permissions(&log, Permissions::from_mode(0o644)).unwrap();
        open_private_append(&log).unwrap();
        assert_eq!(mode(&log), 0o600);
        assert_eq!(
            std::fs::read(&log).unwrap(),
            b"earlier\n",
            "appending keeps the log"
        );
    }
}
