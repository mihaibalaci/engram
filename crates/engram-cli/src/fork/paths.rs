//! Where a fork may be written, and the checks that decide it (design 8.3, 8.6, 8.8, 8.14).
//!
//! The transcript candidates come from the daemon's database, which a process of the same user
//! could edit, so they are data: each one is re-validated here against the projects root. Nothing
//! typed on the command line is ever joined into a path; the new file's name is
//! `<generated uuid>.jsonl` in the directory of the source file.
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// What the checks ask the operating system about owners and devices. Tests substitute another
/// owner or another device without needing a second user or a second filesystem.
#[derive(Clone, Copy)]
pub struct Probe {
    pub euid: u32,
    pub dev: fn(&fs::Metadata) -> u64,
}

impl Probe {
    pub fn real() -> Self {
        Self {
            euid: nix::unistd::geteuid().as_raw(),
            dev: |m| m.dev(),
        }
    }
}

/// Why a path was not accepted.
#[derive(Debug, PartialEq, Eq)]
pub struct Unsafe(pub String);

impl std::fmt::Display for Unsafe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&super::printable(&self.0))
    }
}

fn unsafe_path(why: impl Into<String>) -> Unsafe {
    Unsafe(why.into())
}

/// `36 characters, hyphens at 8/13/18/23, hex elsewhere`. Shape only, not version: the fixtures'
/// ids are shaped like uuids but are not v4.
pub fn is_uuid_shape(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// 16 random bytes as a lowercase v4 uuid.
pub fn format_v4(mut b: [u8; 16]) -> String {
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// A fresh session id from `/dev/urandom`. Never taken from the user, the intent or the file.
pub fn new_session_id() -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format_v4(bytes))
}

/// `$CLAUDE_CONFIG_DIR/projects` if that variable is set, else `$HOME/.claude/projects`: the
/// variables Claude Code itself honours, read the way the adapter reads them. Only the callers in
/// `rewind.rs` read the environment; this function takes the values.
pub fn projects_root(config_dir: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    if let Some(dir) = config_dir {
        return Some(PathBuf::from(dir).join("projects"));
    }
    home.map(|h| PathBuf::from(h).join(".claude").join("projects"))
}

/// A real directory (not a symlink) owned by the current user.
fn real_dir_owned(path: &Path, what: &str, probe: &Probe) -> Result<fs::Metadata, Unsafe> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        unsafe_path(format!(
            "{what} {} cannot be inspected: {e}",
            path.display()
        ))
    })?;
    if meta.file_type().is_symlink() {
        return Err(unsafe_path(format!(
            "{what} {} is a symbolic link",
            path.display()
        )));
    }
    if !meta.is_dir() {
        return Err(unsafe_path(format!(
            "{what} {} is not a directory",
            path.display()
        )));
    }
    if meta.uid() != probe.euid {
        return Err(unsafe_path(format!(
            "{what} {} belongs to another user",
            path.display()
        )));
    }
    Ok(meta)
}

/// The canonical projects root, after the checks of design 8.3 step 1: a real directory owned by
/// the current user, not a symlink itself (its ancestors may be, as `/tmp` is on macOS), with at
/// least two components.
pub fn open_root(root: &Path, probe: &Probe) -> Result<PathBuf, Unsafe> {
    real_dir_owned(root, "the projects directory", probe)?;
    let canon = fs::canonicalize(root)
        .map_err(|e| unsafe_path(format!("the projects directory cannot be resolved: {e}")))?;
    if canon.components().count() < 3 {
        // "/", "/x": a root this shallow is never a projects directory.
        return Err(unsafe_path(format!(
            "the projects directory resolves to {}, which is too close to the filesystem root",
            canon.display()
        )));
    }
    Ok(canon)
}

/// A candidate transcript from the daemon, kept only if it is a regular `.jsonl` file directly
/// inside one real project directory of the root. Returns the canonical path.
pub fn check_candidate(root: &Path, candidate: &str, probe: &Probe) -> Result<PathBuf, Unsafe> {
    if candidate.contains('\0') {
        return Err(unsafe_path("a path with a NUL byte"));
    }
    let path = Path::new(candidate);
    if !path.is_absolute() {
        return Err(unsafe_path(format!("{candidate} is not an absolute path")));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(unsafe_path(format!("{candidate} contains `..`")));
    }
    if path.extension().is_none_or(|e| e != "jsonl") {
        return Err(unsafe_path(format!("{candidate} is not a .jsonl file")));
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|e| unsafe_path(format!("{candidate} cannot be inspected: {e}")))?;
    if meta.file_type().is_symlink() {
        return Err(unsafe_path(format!("{candidate} is a symbolic link")));
    }
    if !meta.is_file() {
        return Err(unsafe_path(format!("{candidate} is not a regular file")));
    }
    if meta.uid() != probe.euid {
        return Err(unsafe_path(format!("{candidate} belongs to another user")));
    }
    let dir = path
        .parent()
        .ok_or_else(|| unsafe_path(format!("{candidate} has no directory")))?;
    let dir_meta = real_dir_owned(dir, "the project directory", probe)?;
    let canon = fs::canonicalize(path)
        .map_err(|e| unsafe_path(format!("{candidate} cannot be resolved: {e}")))?;
    let canon_dir = canon
        .parent()
        .ok_or_else(|| unsafe_path(format!("{candidate} has no directory")))?;
    if canon_dir == root || canon_dir.parent() != Some(root) {
        return Err(unsafe_path(format!(
            "{candidate} is not directly inside a project directory of {}",
            root.display()
        )));
    }
    if (probe.dev)(&meta) != (probe.dev)(&dir_meta) {
        return Err(unsafe_path(format!(
            "{candidate} is on another device than its directory"
        )));
    }
    Ok(canon)
}

/// Where the fork goes: a new file beside the source, in the project directory Claude Code
/// chose.
#[derive(Debug, Clone)]
pub struct Destination {
    pub dir: PathBuf,
    pub final_path: PathBuf,
    pub tmp_path: PathBuf,
}

fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && name != ".."
        && Path::new(name).file_name().is_some_and(|n| n == name)
}

fn absent(path: &Path) -> Result<(), Unsafe> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(unsafe_path(format!("{} already exists", path.display()))),
        Err(e) => Err(unsafe_path(format!(
            "{} cannot be inspected: {e}",
            path.display()
        ))),
    }
}

/// Everything design 8.8 requires immediately before writing: the root, the source and its
/// directory are real, owned, on one device; the destination is a direct child of that directory
/// and does not exist. Run once when the plan is made and again just before the write.
pub fn check_destination(
    root: &Path,
    source: &Path,
    new_id: &str,
    probe: &Probe,
) -> Result<Destination, Unsafe> {
    let canon_root = open_root(root, probe)?;
    let canon_source = check_candidate(
        &canon_root,
        source
            .to_str()
            .ok_or_else(|| unsafe_path("the transcript path is not valid text"))?,
        probe,
    )?;
    let dir = canon_source
        .parent()
        .ok_or_else(|| unsafe_path("the transcript has no directory"))?
        .to_path_buf();
    if !is_uuid_shape(new_id) {
        return Err(unsafe_path("the new session id is not a uuid"));
    }
    let final_name = format!("{new_id}.jsonl");
    let tmp_name = format!(".engram-fork-{new_id}.tmp");
    if !plain_name(&final_name) || !plain_name(&tmp_name) {
        return Err(unsafe_path("the new file name is not a plain name"));
    }
    let final_path = dir.join(&final_name);
    let tmp_path = dir.join(&tmp_name);
    for p in [&final_path, &tmp_path, &dir.join(new_id)] {
        if p.parent() != Some(dir.as_path()) {
            return Err(unsafe_path(
                "the new file would not be in the project directory",
            ));
        }
        absent(p)?;
    }
    Ok(Destination {
        dir,
        final_path,
        tmp_path,
    })
}

/// Whether `path` is inside `root`: both canonicalised when they exist, compared as written when
/// not (the rule the adapter uses to decide a session belongs to a repository).
pub fn is_within(path: &Path, root: &Path) -> bool {
    match (fs::canonicalize(path), fs::canonicalize(root)) {
        (Ok(p), Ok(r)) => p.starts_with(r),
        // Neither exists: compare the text, but never accept a path that climbs out with `..`.
        _ => {
            !path.components().any(|c| matches!(c, Component::ParentDir)) && path.starts_with(root)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn probe() -> Probe {
        Probe::real()
    }

    /// `<tmp>/projects/proj/<id>.jsonl`, the layout Claude Code uses.
    struct Tree {
        _t: tempfile::TempDir,
        root: PathBuf,
        project: PathBuf,
        source: PathBuf,
    }

    fn tree() -> Tree {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        let root = base.join("claude").join("projects");
        let project = root.join("-fixture");
        fs::create_dir_all(&project).unwrap();
        let source = project.join("11111111-2222-3333-4444-555555555555.jsonl");
        fs::write(&source, "{}\n").unwrap();
        Tree {
            _t: t,
            root,
            project,
            source,
        }
    }

    const ID: &str = "99999999-8888-4777-9666-555555555555";

    #[test]
    fn uuid_shape_accepts_uuids_and_rejects_everything_else() {
        assert!(is_uuid_shape("11111111-2222-3333-4444-555555555555"));
        assert!(is_uuid_shape("AAAAAAAA-bbbb-cccc-dddd-eeeeeeeeeeee"));
        for bad in [
            "",
            "11111111-2222-3333-4444-55555555555",
            "11111111-2222-3333-4444-5555555555555",
            "11111111_2222-3333-4444-555555555555",
            "1111111g-2222-3333-4444-555555555555",
            "../../etc/passwd",
            "11111111-2222-3333-4444-5555555555/5",
            "11111111-2222-3333-4444-55555555555\0",
        ] {
            assert!(!is_uuid_shape(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_version_and_variant_bits_are_set() {
        let id = format_v4([0xff; 16]);
        assert!(is_uuid_shape(&id));
        assert_eq!(&id[14..15], "4");
        assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"), "{id}");
        let zero = format_v4([0; 16]);
        assert_eq!(zero, "00000000-0000-4000-8000-000000000000");
        let a = new_session_id().unwrap();
        let b = new_session_id().unwrap();
        assert_ne!(a, b);
        assert!(is_uuid_shape(&a) && &a[14..15] == "4");
    }

    #[test]
    fn the_root_comes_from_the_config_dir_else_home() {
        let p = projects_root(Some("/c".into()), Some("/h".into()));
        assert_eq!(p, Some(PathBuf::from("/c/projects")));
        let p = projects_root(None, Some("/h".into()));
        assert_eq!(p, Some(PathBuf::from("/h/.claude/projects")));
        assert_eq!(projects_root(None, None), None);
    }

    #[test]
    fn a_source_in_a_project_directory_is_accepted() {
        let t = tree();
        let root = open_root(&t.root, &probe()).unwrap();
        let src = t.source.to_str().unwrap();
        assert_eq!(check_candidate(&root, src, &probe()).unwrap(), t.source);
        let d = check_destination(&t.root, &t.source, ID, &probe()).unwrap();
        assert_eq!(d.dir, t.project);
        assert_eq!(d.final_path, t.project.join(format!("{ID}.jsonl")));
        assert_eq!(d.tmp_path, t.project.join(format!(".engram-fork-{ID}.tmp")));
    }

    #[test]
    fn a_symlinked_projects_directory_is_refused() {
        let t = tree();
        let link = t._t.path().join("link");
        symlink(&t.root, &link).unwrap();
        let e = open_root(&link, &probe()).unwrap_err();
        assert!(e.0.contains("symbolic link"), "{e}");
    }

    #[test]
    fn a_symlinked_ancestor_of_the_root_is_allowed() {
        let t = tree();
        let link = t._t.path().join("ancestor");
        symlink(t.root.parent().unwrap(), &link).unwrap();
        let via = link.join("projects");
        assert_eq!(open_root(&via, &probe()).unwrap(), t.root);
    }

    #[test]
    fn a_symlinked_project_directory_is_refused() {
        let t = tree();
        let elsewhere = t._t.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("a.jsonl"), "{}\n").unwrap();
        symlink(&elsewhere, t.root.join("-linked")).unwrap();
        let via = t.root.join("-linked").join("a.jsonl");
        let e = check_destination(&t.root, &via, ID, &probe()).unwrap_err();
        assert!(e.0.contains("symbolic link"), "{e}");
        assert!(!elsewhere.join(format!("{ID}.jsonl")).exists());
    }

    #[test]
    fn a_symlinked_source_is_refused() {
        let t = tree();
        let real = t._t.path().join("real.jsonl");
        fs::write(&real, "{}\n").unwrap();
        let link = t.project.join("22222222-2222-3333-4444-555555555555.jsonl");
        symlink(&real, &link).unwrap();
        let e = check_destination(&t.root, &link, ID, &probe()).unwrap_err();
        assert!(e.0.contains("symbolic link"), "{e}");
    }

    #[test]
    fn a_source_that_is_not_a_direct_child_of_a_project_is_refused() {
        let t = tree();
        let deep = t.project.join("sub");
        fs::create_dir(&deep).unwrap();
        let nested = deep.join("n.jsonl");
        fs::write(&nested, "{}\n").unwrap();
        let e = check_destination(&t.root, &nested, ID, &probe()).unwrap_err();
        assert!(e.0.contains("not directly inside"), "{e}");
        let loose = t.root.join("loose.jsonl");
        fs::write(&loose, "{}\n").unwrap();
        let e = check_destination(&t.root, &loose, ID, &probe()).unwrap_err();
        assert!(e.0.contains("not directly inside"), "{e}");
        let outside = t._t.path().join("outside.jsonl");
        fs::write(&outside, "{}\n").unwrap();
        let e = check_destination(&t.root, &outside, ID, &probe()).unwrap_err();
        assert!(e.0.contains("not directly inside"), "{e}");
    }

    #[test]
    fn dot_dot_relative_and_nul_candidates_are_refused() {
        let t = tree();
        let root = open_root(&t.root, &probe()).unwrap();
        let dotted = format!("{}/../projects/-fixture/x.jsonl", t.project.display());
        assert!(
            check_candidate(&root, &dotted, &probe())
                .unwrap_err()
                .0
                .contains("..")
        );
        assert!(check_candidate(&root, "x.jsonl", &probe()).is_err());
        assert!(check_candidate(&root, "/a\0b.jsonl", &probe()).is_err());
        let txt = t.project.join("a.txt");
        fs::write(&txt, "x").unwrap();
        assert!(check_candidate(&root, txt.to_str().unwrap(), &probe()).is_err());
    }

    #[test]
    fn another_owner_is_refused_for_the_root_the_directory_and_the_file() {
        let t = tree();
        let other = Probe {
            euid: probe().euid.wrapping_add(1),
            ..probe()
        };
        assert!(
            open_root(&t.root, &other)
                .unwrap_err()
                .0
                .contains("another user")
        );
        let root = open_root(&t.root, &probe()).unwrap();
        let e = check_candidate(&root, t.source.to_str().unwrap(), &other).unwrap_err();
        assert!(e.0.contains("another user"), "{e}");
    }

    #[test]
    fn another_device_is_refused() {
        let t = tree();
        // The file reports one device and its directory another.
        fn weird(m: &fs::Metadata) -> u64 {
            if m.is_dir() { 1 } else { 2 }
        }
        let p = Probe {
            dev: weird,
            ..probe()
        };
        let e = check_destination(&t.root, &t.source, ID, &p).unwrap_err();
        assert!(e.0.contains("another device"), "{e}");
    }

    #[test]
    fn a_destination_that_exists_is_refused_even_as_a_dangling_symlink() {
        let t = tree();
        fs::write(t.project.join(format!("{ID}.jsonl")), "x").unwrap();
        assert!(
            check_destination(&t.root, &t.source, ID, &probe())
                .unwrap_err()
                .0
                .contains("already exists")
        );
        fs::remove_file(t.project.join(format!("{ID}.jsonl"))).unwrap();
        symlink("/nonexistent/target", t.project.join(format!("{ID}.jsonl"))).unwrap();
        assert!(check_destination(&t.root, &t.source, ID, &probe()).is_err());
    }

    #[test]
    fn a_new_id_that_is_not_a_uuid_is_refused_so_no_separator_reaches_a_name() {
        let t = tree();
        for bad in ["../../etc/x", "a/b", "x\0y", ".."] {
            assert!(
                check_destination(&t.root, &t.source, bad, &probe()).is_err(),
                "{bad:?}"
            );
        }
        assert!(plain_name("a.jsonl"));
        for bad in ["", "a/b", "a\\b", "a\0b", ".."] {
            assert!(!plain_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn is_within_follows_symlinks_and_falls_back_to_the_text() {
        let t = tree();
        assert!(is_within(&t.project, &t.root));
        assert!(!is_within(&t.root, &t.project));
        assert!(is_within(Path::new("/nope/a/b"), Path::new("/nope")));
        assert!(!is_within(Path::new("/nope2/a"), Path::new("/nope")));
        let link = t._t.path().join("l");
        symlink(&t.project, &link).unwrap();
        assert!(is_within(&link, &t.root));
    }
}
