//! Gitignore evaluation for arbitrary paths.
//!
//! The watcher needs to answer "is this path ignored?" for a path arriving from a
//! filesystem event, with no walk context. That rules out the `ignore` crate's `Walk`,
//! which computes ignore state as it descends, so this builds the equivalent by hand: a
//! matcher per directory, consulted from the deepest upward.
//!
//! The subtlety that makes a naive version wrong: gitignore patterns are **relative to
//! the directory containing the `.gitignore`**, so all of a repository's ignore files
//! cannot be merged into one matcher rooted at the top. `src/build/` in
//! `frontend/.gitignore` means `frontend/src/build/`, not `src/build/`. Each file
//! therefore gets its own matcher rooted where it lives, and deeper files take
//! precedence over shallower ones.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};

/// Why a path is or is not excluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// No rule matched.
    None,
    /// Ignored, by a rule in this file.
    Ignored { source: String, pattern: String },
    /// Explicitly re-included by a `!` rule, which beats any shallower ignore.
    Whitelisted { source: String, pattern: String },
}

impl Verdict {
    #[must_use]
    pub const fn is_ignored(&self) -> bool {
        matches!(self, Self::Ignored { .. })
    }

    /// Human-readable explanation, for `engram policy explain`.
    #[must_use]
    pub fn explain(&self) -> String {
        match self {
            Self::None => "no gitignore rule matched".to_owned(),
            Self::Ignored { source, pattern } => {
                format!("ignored by `{pattern}` in {source}")
            }
            Self::Whitelisted { source, pattern } => {
                format!("re-included by `{pattern}` in {source}")
            }
        }
    }
}

/// Per-directory gitignore matchers for one worktree, built lazily and cached.
pub struct Excludes {
    root: PathBuf,
    /// Keyed by directory relative to the root. `""` is the root itself.
    per_dir: HashMap<String, Option<Gitignore>>,
    /// `.git/info/exclude`, which applies repo-wide and is not committed.
    info_exclude: Option<Gitignore>,
}

impl std::fmt::Debug for Excludes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Excludes")
            .field("root", &self.root)
            .field("cached_dirs", &self.per_dir.len())
            .finish_non_exhaustive()
    }
}

impl Excludes {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, git_dir: &Path) -> Self {
        let root = root.into();
        let info_exclude = build_matcher(&root, &git_dir.join("info").join("exclude"));
        Self {
            root,
            per_dir: HashMap::new(),
            info_exclude,
        }
    }

    /// Discard cached matchers. Called when a `.gitignore` is written, which the
    /// watcher sees as an ordinary file event.
    pub fn invalidate(&mut self) {
        self.per_dir.clear();
    }

    /// Evaluate a repo-relative, `/`-separated path.
    ///
    /// Deepest matcher first: a `.gitignore` nearer the file overrides one further up,
    /// and a `!` rule at any level stops the search so a shallower ignore cannot
    /// override an explicit re-inclusion.
    pub fn verdict(&mut self, rel_path: &str, is_dir: bool) -> Verdict {
        let dirs = ancestor_dirs(rel_path);
        // Built before the loop: `matcher_for` borrows self mutably to populate the cache.
        let abs = self.root.join(rel_path);
        for dir in dirs.iter().rev() {
            let Some(matcher) = self.matcher_for(dir) else {
                continue;
            };
            match matcher.matched(&abs, is_dir) {
                ignore::Match::None => {}
                ignore::Match::Ignore(glob) => {
                    return Verdict::Ignored {
                        source: source_label(dir),
                        pattern: glob.original().to_owned(),
                    };
                }
                ignore::Match::Whitelist(glob) => {
                    return Verdict::Whitelisted {
                        source: source_label(dir),
                        pattern: glob.original().to_owned(),
                    };
                }
            }
        }

        if let Some(info) = &self.info_exclude {
            match info.matched(&abs, is_dir) {
                ignore::Match::Ignore(glob) => {
                    return Verdict::Ignored {
                        source: ".git/info/exclude".to_owned(),
                        pattern: glob.original().to_owned(),
                    };
                }
                ignore::Match::Whitelist(glob) => {
                    return Verdict::Whitelisted {
                        source: ".git/info/exclude".to_owned(),
                        pattern: glob.original().to_owned(),
                    };
                }
                ignore::Match::None => {}
            }
        }

        Verdict::None
    }

    #[must_use]
    pub fn is_ignored(&mut self, rel_path: &str, is_dir: bool) -> bool {
        self.verdict(rel_path, is_dir).is_ignored()
    }

    fn matcher_for(&mut self, dir: &str) -> Option<&Gitignore> {
        if !self.per_dir.contains_key(dir) {
            let dir_path = if dir.is_empty() {
                self.root.clone()
            } else {
                self.root.join(dir)
            };
            let built = build_matcher(&dir_path, &dir_path.join(".gitignore"));
            self.per_dir.insert(dir.to_owned(), built);
        }
        self.per_dir.get(dir).and_then(Option::as_ref)
    }
}

/// `""`, then each ancestor directory of `rel_path`, shallowest first.
fn ancestor_dirs(rel_path: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut acc = String::new();
    let components: Vec<&str> = rel_path.split('/').collect();
    // The final component is the entry itself, not a directory to search.
    for c in &components[..components.len().saturating_sub(1)] {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(c);
        out.push(acc.clone());
    }
    out
}

fn source_label(dir: &str) -> String {
    if dir.is_empty() {
        ".gitignore".to_owned()
    } else {
        format!("{dir}/.gitignore")
    }
}

/// Build a matcher rooted at `root` from the ignore file at `file`, or `None` if the
/// file does not exist or contains nothing usable.
fn build_matcher(root: &Path, file: &Path) -> Option<Gitignore> {
    if !file.is_file() {
        return None;
    }
    let mut b = GitignoreBuilder::new(root);
    // A malformed pattern is reported and skipped rather than failing the build: one bad
    // line in a user's .gitignore must not stop the watcher from running.
    if let Some(err) = b.add(file) {
        tracing::debug!(?file, %err, "ignoring unparsable gitignore entry");
    }
    b.build()
        .ok()
        .filter(|g| g.num_ignores() > 0 || g.num_whitelists() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".git/info")).unwrap();
            Self { dir }
        }
        fn root(&self) -> PathBuf {
            self.dir.path().to_path_buf()
        }
        fn write(&self, rel: &str, body: &str) {
            let p = self.dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        fn excludes(&self) -> Excludes {
            Excludes::new(self.root(), &self.dir.path().join(".git"))
        }
    }

    #[test]
    fn ancestors_are_shallowest_first_and_exclude_the_entry() {
        assert_eq!(ancestor_dirs("a.txt"), vec![""]);
        assert_eq!(ancestor_dirs("src/a.txt"), vec!["", "src"]);
        assert_eq!(ancestor_dirs("a/b/c/d.txt"), vec!["", "a", "a/b", "a/b/c"]);
    }

    #[test]
    fn no_ignore_file_means_nothing_is_ignored() {
        let f = Fixture::new();
        let mut e = f.excludes();
        assert_eq!(e.verdict("src/main.rs", false), Verdict::None);
        assert!(!e.is_ignored("anything/at/all.txt", false));
    }

    #[test]
    fn a_root_gitignore_applies_throughout() {
        let f = Fixture::new();
        f.write(".gitignore", "*.log\ntarget/\n");
        let mut e = f.excludes();

        assert!(e.is_ignored("debug.log", false));
        assert!(e.is_ignored("deep/nested/debug.log", false));
        assert!(e.is_ignored("target", true));
        assert!(!e.is_ignored("src/main.rs", false));
    }

    #[test]
    fn a_nested_gitignore_is_relative_to_its_own_directory() {
        // The case a merged-matcher implementation gets wrong: `build/` in
        // frontend/.gitignore means frontend/build, not the repo root's build.
        let f = Fixture::new();
        f.write("frontend/.gitignore", "build/\n");
        f.write("frontend/build/out.js", "x");
        f.write("build/out.o", "x");
        let mut e = f.excludes();

        assert!(e.is_ignored("frontend/build", true));
        assert!(
            !e.is_ignored("build", true),
            "a nested rule must not leak to the root"
        );
    }

    #[test]
    fn a_deeper_negation_overrides_a_shallower_ignore() {
        let f = Fixture::new();
        f.write(".gitignore", "*.log\n");
        f.write("keep/.gitignore", "!important.log\n");
        let mut e = f.excludes();

        assert!(e.is_ignored("other/debug.log", false));
        let v = e.verdict("keep/important.log", false);
        assert!(
            matches!(v, Verdict::Whitelisted { .. }),
            "a deeper `!` rule must win, got {v:?}"
        );
        assert!(!v.is_ignored());
    }

    #[test]
    fn info_exclude_applies_without_being_committed() {
        let f = Fixture::new();
        f.write(".git/info/exclude", "scratch/\n*.tmp\n");
        let mut e = f.excludes();

        assert!(e.is_ignored("scratch", true));
        assert!(e.is_ignored("notes.tmp", false));
        match e.verdict("notes.tmp", false) {
            Verdict::Ignored { source, .. } => assert_eq!(source, ".git/info/exclude"),
            other => panic!("expected an info/exclude verdict, got {other:?}"),
        }
    }

    #[test]
    fn a_committed_gitignore_takes_precedence_over_info_exclude() {
        let f = Fixture::new();
        f.write(".git/info/exclude", "*.log\n");
        f.write(".gitignore", "!keep.log\n");
        let mut e = f.excludes();
        assert!(!e.is_ignored("keep.log", false));
        assert!(e.is_ignored("other.log", false));
    }

    #[test]
    fn the_verdict_says_which_rule_fired() {
        // `engram policy explain` exists so a user never has to read our source to find
        // out why a file was skipped.
        let f = Fixture::new();
        f.write(".gitignore", "# comment\n*.log\n");
        let mut e = f.excludes();

        let v = e.verdict("debug.log", false);
        assert_eq!(v.explain(), "ignored by `*.log` in .gitignore", "got {v:?}");
    }

    #[test]
    fn an_unparsable_line_does_not_stop_the_watcher() {
        let f = Fixture::new();
        f.write(".gitignore", "*.log\n[[[not a valid glob\n");
        let mut e = f.excludes();
        // The good rule still works; the bad one is skipped with a debug log.
        assert!(e.is_ignored("debug.log", false));
    }

    #[test]
    fn invalidate_picks_up_a_newly_written_gitignore() {
        // The watcher sees .gitignore as an ordinary file event, so the cache has to be
        // droppable or ignore rules would be frozen at daemon start.
        let f = Fixture::new();
        let mut e = f.excludes();
        assert!(!e.is_ignored("debug.log", false));

        f.write(".gitignore", "*.log\n");
        assert!(
            !e.is_ignored("debug.log", false),
            "stale cache is expected until invalidated"
        );

        e.invalidate();
        assert!(e.is_ignored("debug.log", false));
    }
}
