//! Writing the fork (design 8.9, 8.10, 8.11).
//!
//! The source is only ever read (`FileExt::read_exact_at` on a descriptor opened read-only).
//! The new file is built under a hidden name that does not end in `.jsonl`, so neither Claude
//! Code nor Engram's adapter can see a half-written transcript, then published with `hard_link`,
//! which fails with `EEXIST` instead of replacing anything (a `rename` would replace silently).
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::index::{self, Item, MAX_LINE};
use super::paths::Destination;
use super::splice::replace_top_level_session_id;

/// The fork is never wider than the original and never wider than 0600: a transcript can hold
/// secrets, and the fork is a second copy of it (design 8.9, decision U9).
pub fn target_mode(source_mode: u32) -> u32 {
    source_mode & 0o600
}

#[derive(Debug)]
pub enum WriteError {
    /// The final name already exists; nothing was replaced.
    Exists(PathBuf),
    Io(String),
    /// The fork was written, failed its own check, and was removed (or could not be, and is named).
    SelfCheck(String),
    /// A line could not be rewritten (its `sessionId` is not the session being forked).
    Splice(String),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exists(p) => write!(
                f,
                "{} already exists, and Engram never replaces a file",
                p.display()
            ),
            Self::Io(e) => f.write_str(e),
            Self::SelfCheck(e) => f.write_str(e),
            Self::Splice(e) => f.write_str(e),
        }
    }
}

fn io_err(what: &str, e: &io::Error) -> WriteError {
    WriteError::Io(format!("{what}: {e}"))
}

/// What identifies the file this process created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}

/// Create the new file: temp under a hidden name (`O_CREAT | O_EXCL`, mode 0600, so nothing wider
/// ever exists whatever the umask), `body` writes it, flush, `fsync`, set the final mode with
/// `fchmod` (which ignores the umask), publish by `hard_link`, drop the temp name, `fsync` the
/// directory. Any error before the link removes the temp.
pub fn create_file(
    dest: &Destination,
    mode: u32,
    body: impl FnOnce(&mut dyn Write) -> Result<(), WriteError>,
) -> Result<FileId, WriteError> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&dest.tmp_path)
        .map_err(|e| io_err("creating the temporary fork file", &e))?;
    let result = (|| {
        let meta = file
            .metadata()
            .map_err(|e| io_err("reading the temporary file", &e))?;
        let id = FileId {
            dev: meta.dev(),
            ino: meta.ino(),
        };
        let mut out = BufWriter::with_capacity(1 << 20, &file);
        body(&mut out)?;
        out.flush().map_err(|e| io_err("writing the fork", &e))?;
        drop(out);
        file.sync_all()
            .map_err(|e| io_err("syncing the fork", &e))?;
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|e| io_err("setting the fork's mode", &e))?;
        match fs::hard_link(&dest.tmp_path, &dest.final_path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(WriteError::Exists(dest.final_path.clone()));
            }
            Err(e) => return Err(io_err("publishing the fork (hard link)", &e)),
        }
        Ok(id)
    })();
    // The temp name is dropped whatever happened; after a successful link the inode keeps its
    // other name.
    let _ = fs::remove_file(&dest.tmp_path);
    if result.is_ok()
        && let Ok(dir) = File::open(&dest.dir)
    {
        let _ = dir.sync_all();
    }
    result
}

/// Copy the kept lines of `source` to `out` in file order, byte for byte except the top-level
/// `sessionId`. One line is in memory at a time.
pub fn copy_lines(
    source: &File,
    spans: &[(u64, u64)],
    old: &str,
    new: &str,
    out: &mut dyn Write,
) -> Result<(), WriteError> {
    let mut buf: Vec<u8> = Vec::new();
    for &(start, len) in spans {
        let len = usize::try_from(len).map_err(|_| WriteError::Io("a line is too long".into()))?;
        buf.resize(len, 0);
        source
            .read_exact_at(&mut buf, start)
            .map_err(|e| io_err("reading the transcript", &e))?;
        let line = replace_top_level_session_id(&buf, old, new)
            .map_err(|e| WriteError::Splice(format!("a kept line cannot be rewritten ({e:?})")))?;
        out.write_all(&line)
            .map_err(|e| io_err("writing the fork", &e))?;
    }
    Ok(())
}

/// What the written file must satisfy (design 8.11).
pub struct Check<'a> {
    pub source: &'a File,
    pub spans: &'a [(u64, u64)],
    pub old: &'a str,
    pub new: &'a str,
    pub cut_uuid: &'a str,
    pub mode: u32,
    pub created: FileId,
}

fn fail(reason: impl Into<String>) -> WriteError {
    WriteError::SelfCheck(reason.into())
}

/// Stream the new file and require what the plan promised.
pub fn self_check(path: &Path, c: &Check<'_>) -> Result<(), WriteError> {
    let file = File::open(path).map_err(|e| io_err("reopening the fork", &e))?;
    let meta = file
        .metadata()
        .map_err(|e| io_err("reading the fork", &e))?;
    if (FileId {
        dev: meta.dev(),
        ino: meta.ino(),
    }) != c.created
    {
        return Err(fail("the file is not the one that was created"));
    }
    if meta.mode() & 0o7777 != c.mode {
        return Err(fail(format!(
            "its mode is {:o}, not {:o}",
            meta.mode() & 0o7777,
            c.mode
        )));
    }
    let idx =
        index::index(&file, meta.len(), MAX_LINE).map_err(|e| io_err("reading the fork", &e))?;
    if idx.partial_tail || idx.through != meta.len() {
        return Err(fail("it ends in a partial line"));
    }
    if idx.entries.len() != c.spans.len() {
        return Err(fail(format!(
            "it has {} lines, the plan said {}",
            idx.entries.len(),
            c.spans.len()
        )));
    }
    let mut uuids = std::collections::HashSet::new();
    for e in &idx.entries {
        match &e.item {
            Item::Rec(r) => {
                if let Some(u) = &r.uuid {
                    uuids.insert(u.as_str());
                }
            }
            _ => return Err(fail("a line does not parse")),
        }
    }
    if uuids.contains(c.cut_uuid) {
        return Err(fail("the cut prompt is in the fork"));
    }
    let mut mine = Vec::new();
    let mut theirs = Vec::new();
    for (e, &(start, len)) in idx.entries.iter().zip(c.spans) {
        let r = e.rec().expect("checked above");
        if r.session.as_deref().is_some_and(|s| s != c.new) {
            return Err(fail("a record carries another session id"));
        }
        if r.parent.as_deref().is_some_and(|p| !uuids.contains(p)) {
            return Err(fail("a record's parent is not in the fork"));
        }
        for m in [&r.message_id, &r.snapshot_message_id] {
            if m.as_deref().is_some_and(|m| !uuids.contains(m)) {
                return Err(fail("a snapshot names a message that is not in the fork"));
            }
        }
        mine.resize(
            usize::try_from(e.len).map_err(|_| fail("a line is too long"))?,
            0,
        );
        file.read_exact_at(&mut mine, e.start)
            .map_err(|e| io_err("reading the fork", &e))?;
        theirs.resize(
            usize::try_from(len).map_err(|_| fail("a line is too long"))?,
            0,
        );
        c.source
            .read_exact_at(&mut theirs, start)
            .map_err(|e| io_err("reading the transcript", &e))?;
        let back = replace_top_level_session_id(&mine, c.new, c.old)
            .map_err(|_| fail("a line cannot be turned back into the original"))?;
        if back.as_ref() != theirs.as_slice() {
            return Err(fail(
                "a line differs from the original in more than the session id",
            ));
        }
    }
    Ok(())
}

/// What `write_fork` did.
#[derive(Debug)]
pub struct Written {
    pub bytes: u64,
    /// The original grew or changed while the fork was written (a live session appends to it).
    /// The fork is of the bytes planned; the original was only read.
    pub original_changed: bool,
}

/// Write, publish and check the fork. On a failed check the file this process created is removed
/// (only if the name still refers to that inode).
pub fn write_fork(
    source: &File,
    spans: &[(u64, u64)],
    old: &str,
    new: &str,
    cut_uuid: &str,
    mode: u32,
    dest: &Destination,
) -> Result<Written, WriteError> {
    let before = source
        .metadata()
        .map_err(|e| io_err("reading the transcript", &e))?;
    let created = create_file(dest, mode, |out| copy_lines(source, spans, old, new, out))?;
    let check = Check {
        source,
        spans,
        old,
        new,
        cut_uuid,
        mode,
        created,
    };
    if let Err(e) = self_check(&dest.final_path, &check) {
        let same = fs::symlink_metadata(&dest.final_path)
            .is_ok_and(|m| m.dev() == created.dev && m.ino() == created.ino);
        if same {
            let _ = fs::remove_file(&dest.final_path);
            return Err(fail(format!(
                "the fork failed its own check ({e}) and was removed"
            )));
        }
        return Err(fail(format!(
            "the fork failed its own check ({e}); {} no longer names the file Engram created, so it was left in place",
            dest.final_path.display()
        )));
    }
    let after = source
        .metadata()
        .map_err(|e| io_err("reading the transcript", &e))?;
    let bytes = fs::metadata(&dest.final_path).map(|m| m.len()).unwrap_or(0);
    Ok(Written {
        bytes,
        original_changed: before.len() != after.len()
            || before.mtime() != after.mtime()
            || before.mtime_nsec() != after.mtime_nsec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fork::paths::{Probe, check_destination};
    use crate::fork::testkit::{SESSION, simple};

    const NEW: &str = "99999999-8888-4777-9666-555555555555";

    struct Env {
        _t: tempfile::TempDir,
        root: PathBuf,
        project: PathBuf,
        source: PathBuf,
    }

    fn env(mode: u32) -> Env {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap().join("projects");
        let project = root.join("-fixture");
        fs::create_dir_all(&project).unwrap();
        let source = project.join(format!("{SESSION}.jsonl"));
        simple("/repo").write(&source);
        fs::set_permissions(&source, fs::Permissions::from_mode(mode)).unwrap();
        Env {
            _t: t,
            root,
            project,
            source,
        }
    }

    fn dest(e: &Env) -> Destination {
        check_destination(&e.root, &e.source, NEW, &Probe::real()).unwrap()
    }

    /// The spans of the first two turns, i.e. a cut before u2 keeping u1 and a1 (lines 1 and 2).
    fn spans(e: &Env) -> Vec<(u64, u64)> {
        let f = File::open(&e.source).unwrap();
        let idx = index::index(&f, f.metadata().unwrap().len(), MAX_LINE).unwrap();
        // Lines: 0 snapshot(u1), 1 u1, 2 a1.
        idx.entries[..3].iter().map(|x| (x.start, x.len)).collect()
    }

    #[test]
    fn the_mode_is_the_source_mode_masked_to_0600() {
        for (src, want) in [
            (0o600, 0o600),
            (0o644, 0o600),
            (0o400, 0o400),
            (0o640, 0o600),
            (0o660, 0o600),
            (0o666, 0o600),
            (0o777, 0o600),
            (0o200, 0o200),
        ] {
            assert_eq!(target_mode(src), want, "{src:o}");
        }
    }

    #[test]
    fn a_fork_has_the_masked_mode_for_every_source_mode() {
        for (src, want) in [
            (0o600, 0o600),
            (0o644, 0o600),
            (0o400, 0o400),
            (0o640, 0o600),
            (0o660, 0o600),
            (0o666, 0o600),
            (0o777, 0o600),
        ] {
            let e = env(src);
            let f = File::open(&e.source).unwrap();
            let mode = target_mode(f.metadata().unwrap().mode() & 0o7777);
            let d = dest(&e);
            write_fork(&f, &spans(&e), SESSION, NEW, "FIXTURE-u2", mode, &d).unwrap();
            let got = fs::metadata(&d.final_path).unwrap().mode() & 0o7777;
            assert_eq!(got, want, "source {src:o}");
            assert!(!d.tmp_path.exists());
        }
    }

    #[test]
    fn the_fork_holds_the_kept_lines_with_the_new_session_id_and_the_source_is_untouched() {
        let e = env(0o644);
        let before = fs::read(&e.source).unwrap();
        let mtime = fs::metadata(&e.source).unwrap().modified().unwrap();
        let f = File::open(&e.source).unwrap();
        let d = dest(&e);
        let w = write_fork(&f, &spans(&e), SESSION, NEW, "FIXTURE-u2", 0o600, &d).unwrap();
        assert!(w.bytes > 0 && !w.original_changed);
        let text = fs::read_to_string(&d.final_path).unwrap();
        assert_eq!(text.lines().count(), 3);
        assert!(text.contains(NEW) && !text.contains(SESSION));
        assert!(!text.contains("FIXTURE-u2"));
        assert_eq!(fs::read(&e.source).unwrap(), before);
        assert_eq!(fs::metadata(&e.source).unwrap().modified().unwrap(), mtime);
        let names: Vec<String> = fs::read_dir(&e.project)
            .unwrap()
            .map(|x| x.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "the source and the fork only: {names:?}");
    }

    #[test]
    fn an_existing_final_name_is_never_replaced() {
        let e = env(0o600);
        let f = File::open(&e.source).unwrap();
        let d = dest(&e);
        fs::write(&d.final_path, "precious").unwrap();
        let err = write_fork(&f, &spans(&e), SESSION, NEW, "FIXTURE-u2", 0o600, &d).unwrap_err();
        assert!(matches!(err, WriteError::Exists(_)), "{err}");
        assert_eq!(fs::read_to_string(&d.final_path).unwrap(), "precious");
        assert!(!d.tmp_path.exists(), "the temp is removed");
    }

    #[test]
    fn an_existing_temp_name_is_never_reused() {
        let e = env(0o600);
        let f = File::open(&e.source).unwrap();
        let d = dest(&e);
        fs::write(&d.tmp_path, "someone else").unwrap();
        let err = write_fork(&f, &spans(&e), SESSION, NEW, "FIXTURE-u2", 0o600, &d).unwrap_err();
        assert!(matches!(err, WriteError::Io(_)), "{err}");
        assert_eq!(fs::read_to_string(&d.tmp_path).unwrap(), "someone else");
        assert!(!d.final_path.exists());
    }

    #[test]
    fn a_writer_that_fails_part_way_leaves_no_jsonl_and_no_temp() {
        let e = env(0o600);
        let d = dest(&e);
        let r = create_file(&d, 0o600, |out| {
            out.write_all(b"{\"type\":\"user\"}\n").unwrap();
            Err(WriteError::Io("disk full".into()))
        });
        assert!(r.is_err());
        assert!(!d.final_path.exists());
        assert!(!d.tmp_path.exists());
        let left: Vec<_> = fs::read_dir(&e.project).unwrap().collect();
        assert_eq!(left.len(), 1, "only the source remains");
    }

    #[test]
    fn a_short_write_through_a_failing_sink_leaves_nothing() {
        struct FailAfter(usize);
        impl Write for FailAfter {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("no space left"));
                }
                let n = b.len().min(self.0);
                self.0 -= n;
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let e = env(0o600);
        let f = File::open(&e.source).unwrap();
        let mut sink = FailAfter(40);
        let r = copy_lines(&f, &spans(&e), SESSION, NEW, &mut sink);
        assert!(matches!(r, Err(WriteError::Io(_))));
    }

    #[test]
    fn the_self_check_catches_a_tampered_line() {
        let e = env(0o600);
        let f = File::open(&e.source).unwrap();
        let d = dest(&e);
        let sp = spans(&e);
        let created = create_file(&d, 0o600, |out| copy_lines(&f, &sp, SESSION, NEW, out)).unwrap();
        let c = Check {
            source: &f,
            spans: &sp,
            old: SESSION,
            new: NEW,
            cut_uuid: "FIXTURE-u2",
            mode: 0o600,
            created,
        };
        self_check(&d.final_path, &c).unwrap();
        let good = fs::read_to_string(&d.final_path).unwrap();
        // The text of a record changed: only the session id may differ from the original.
        let bad = good.replace("FIXTURE first", "FIXTURE altered");
        assert_ne!(good, bad);
        let again = |text: &str| {
            let p = e.project.join("tampered.txt");
            fs::write(&p, text).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
            let m = fs::metadata(&p).unwrap();
            let c = Check {
                created: FileId {
                    dev: m.dev(),
                    ino: m.ino(),
                },
                ..Check {
                    source: &f,
                    spans: &sp,
                    old: SESSION,
                    new: NEW,
                    cut_uuid: "FIXTURE-u2",
                    mode: 0o600,
                    created,
                }
            };
            self_check(&p, &c)
        };
        let err = again(&bad).unwrap_err().to_string();
        assert!(err.contains("more than the session id"), "{err}");
        // A kept line that still has the old session id.
        let err = again(&good.replacen(NEW, SESSION, 1))
            .unwrap_err()
            .to_string();
        assert!(err.contains("another session id"), "{err}");
        // A missing line.
        let short: String = good.lines().take(2).map(|l| format!("{l}\n")).collect();
        assert!(again(&short).unwrap_err().to_string().contains("lines"));
        // A parent that is not in the fork.
        let orphan = good.replace(
            "\"parentUuid\":\"FIXTURE-u1\"",
            "\"parentUuid\":\"FIXTURE-nowhere\"",
        );
        assert!(again(&orphan).unwrap_err().to_string().contains("parent"));
    }

    #[test]
    fn a_failed_check_removes_the_file_that_was_created() {
        let e = env(0o600);
        let f = File::open(&e.source).unwrap();
        let d = dest(&e);
        // The cut prompt's uuid is in the lines that are kept: the check must refuse.
        let r = write_fork(&f, &spans(&e), SESSION, NEW, "FIXTURE-u1", 0o600, &d);
        let msg = r.unwrap_err().to_string();
        assert!(
            msg.contains("failed its own check") && msg.contains("was removed"),
            "{msg}"
        );
        assert!(!d.final_path.exists());
        assert!(!d.tmp_path.exists());
    }

    #[test]
    fn a_line_of_another_session_is_refused_while_copying() {
        let e = env(0o600);
        let f = File::open(&e.source).unwrap();
        let d = dest(&e);
        let r = write_fork(
            &f,
            &spans(&e),
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            NEW,
            "FIXTURE-u2",
            0o600,
            &d,
        );
        assert!(matches!(r, Err(WriteError::Splice(_))));
        assert!(!d.final_path.exists() && !d.tmp_path.exists());
    }
}
