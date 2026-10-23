//! Line-level diffs between two snapshot trees.
//!
//! `engram diff` used to print filenames and nothing else: `DiffResult.unified` was
//! hard-coded `None` and the added/removed counts were hard-coded `0`. A tool whose
//! central question is "what did the agent change" has to be able to answer it, and
//! every competing checkpointer shows real content.
//!
//! # Why this is not built on the restore planner
//!
//! [`crate::restore::plan`] already diffs two trees, and reusing it was the obvious
//! move — but a `Plan` carries only the **target** blob for each path, because that is
//! all a restore needs to write. A unified diff needs both sides. So this module does
//! its own tree-to-tree walk and keeps both object ids, which also lets it report
//! honest change kinds: the planner's caller was mapping `Delete` to `"add"` because a
//! plan describes transforming the *new* tree back into the *old* one, an inversion
//! that was invisible in the output and had no test.
//!
//! # Limits, and why each one is here
//!
//! Diffing is called from an interactive path and on content nobody has vetted.
//!
//! - **Binary content is detected, not diffed.** A NUL byte in the first
//!   [`BINARY_SNIFF`] bytes means the file is reported as binary. Emitting the line
//!   diff of a PNG is worse than useless: it is megabytes of mojibake in an agent's
//!   context window.
//! - **Per-file and total byte budgets.** A generated lockfile or a vendored bundle can
//!   be tens of megabytes; unbounded output would be a memory and context-window
//!   hazard on the MCP path where the result is pasted into a model prompt.
//! - **Counts are always produced, even when the text is suppressed.** `--stat` has to
//!   work on a repository full of large files, so the cheap answer never depends on the
//!   expensive one.

use gix::ObjectId;

use crate::entry::RelPath;
use crate::error::{Error, Result};
use crate::repo::Worktree;
use crate::restore::PathFilter;

/// Bytes sniffed for NUL when deciding whether content is binary. Git uses 8000.
pub const BINARY_SNIFF: usize = 8_000;

/// How a path differs between the two trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Deleted,
    Modified,
    /// Content identical, mode changed (the executable bit, in practice).
    ModeChanged,
}

impl ChangeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Added => "add",
            Self::Deleted => "delete",
            Self::Modified => "modify",
            Self::ModeChanged => "chmod",
        }
    }
}

/// Why a file has no unified text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Suppressed {
    Binary,
    /// One side exceeded [`Budget::max_file_bytes`].
    TooLarge,
    /// The total output budget was already spent.
    BudgetSpent,
    /// `stat` was requested: counts only, by the caller's choice.
    StatOnly,
}

impl Suppressed {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::TooLarge => "too large",
            Self::BudgetSpent => "output budget reached",
            Self::StatOnly => "summary only",
        }
    }
}

/// One changed path.
#[derive(Debug, Clone)]
pub struct FileDiff {
    pub path: String,
    pub change: ChangeKind,
    pub added: u32,
    pub removed: u32,
    /// `None` when text was suppressed; the reason says which limit fired.
    pub hunks: Option<String>,
    pub suppressed: Option<Suppressed>,
}

/// Everything that differs, plus whether anything was left out.
#[derive(Debug, Clone, Default)]
pub struct TreeDiff {
    pub files: Vec<FileDiff>,
    /// Paths a filter excluded, reported so the numbers are not silently partial.
    pub filtered_out: usize,
    /// True when a budget stopped text being produced for at least one file.
    pub truncated: bool,
}

impl TreeDiff {
    /// The concatenated unified diff, or `None` when no file produced text.
    ///
    /// `None` rather than an empty string so a caller can tell "nothing to show" from
    /// "shown, and it was empty" — the latter happens for a pure chmod.
    #[must_use]
    pub fn unified(&self) -> Option<String> {
        let mut out = String::new();
        for f in &self.files {
            if let Some(h) = &f.hunks {
                out.push_str(h);
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    #[must_use]
    pub fn total_added(&self) -> u32 {
        self.files.iter().map(|f| f.added).sum()
    }

    #[must_use]
    pub fn total_removed(&self) -> u32 {
        self.files.iter().map(|f| f.removed).sum()
    }
}

/// Output limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Largest single side that will be diffed as text.
    pub max_file_bytes: usize,
    /// Ceiling on the concatenated unified output.
    pub max_total_bytes: usize,
    /// Lines of unchanged context around each hunk.
    pub context: usize,
    /// Counts only: never produce hunks.
    pub stat_only: bool,
}

impl Default for Budget {
    /// 1 MiB per file, 512 KiB of output, three lines of context.
    ///
    /// The total is the binding constraint and is sized for the MCP path: a diff pasted
    /// into a model's context has to leave room for the model to think. Three lines of
    /// context is git's default and is what reviewers are used to reading.
    fn default() -> Self {
        Self {
            max_file_bytes: 1 << 20,
            max_total_bytes: 512 << 10,
            context: 3,
            stat_only: false,
        }
    }
}

impl Budget {
    #[must_use]
    pub const fn stat() -> Self {
        Self {
            stat_only: true,
            ..Self::default_const()
        }
    }

    const fn default_const() -> Self {
        Self {
            max_file_bytes: 1 << 20,
            max_total_bytes: 512 << 10,
            context: 3,
            stat_only: false,
        }
    }
}

/// Every file in a tree, as repo-relative path and blob id.
///
/// Walked recursively by hand rather than through `gix`'s traversal helpers, to stay inside the
/// feature set this crate already compiles — the same reason `plan` uses the diff API directly.
///
/// This is the authoritative file list for anything that needs to know what Engram captured: a
/// snapshot tree already has omitted paths excluded, so a caller reading from it cannot
/// accidentally see a secret the capture policy refused. It also means source can be read from
/// the object database instead of the working tree, which removes a whole class of race.
pub fn tree_files(worktree: &Worktree, tree: ObjectId) -> Result<Vec<(String, ObjectId)>> {
    let repo = worktree.gix();
    let mut out = Vec::new();
    let mut stack = vec![(String::new(), tree)];

    while let Some((prefix, oid)) = stack.pop() {
        let found = repo
            .find_tree(oid)
            .map_err(|e| Error::Other(format!("find tree {oid}: {e}")))?;
        for entry in found.iter() {
            let entry = entry.map_err(|e| Error::Other(format!("tree entry: {e}")))?;
            let name = entry.filename().to_string();
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let id = entry.oid().to_owned();
            if entry.mode().is_tree() {
                stack.push((path, id));
            } else {
                out.push((path, id));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Read a blob's bytes.
///
/// Public because the diff path needs the *old* side, which no existing entry point
/// exposed: the restore planner only ever carries the blob it is about to write.
pub fn read_blob(worktree: &Worktree, oid: ObjectId) -> Result<Vec<u8>> {
    let obj = worktree
        .gix()
        .find_object(oid)
        .map_err(|e| Error::FindObject(Box::new(e)))?;
    Ok(obj.data.clone())
}

/// A blob's size in bytes, **without reading it**.
///
/// [`read_blob`] is `find_object` plus a `Vec` clone: there is no prefix read and no cheap way to
/// ask "how big is this" by reading. A view that must refuse an over-size blob therefore needs
/// the size first, or the cap it enforces would be paid for by the read it exists to prevent.
/// The object header carries it, for a packed object as well as a loose one.
pub fn blob_size(worktree: &Worktree, oid: ObjectId) -> Result<u64> {
    let header = worktree
        .gix()
        .find_header(oid)
        .map_err(|e| Error::FindObject(Box::new(e)))?;
    Ok(header.size())
}

/// Diff two trees, producing counts and (within budget) unified text.
pub fn diff_trees(
    worktree: &Worktree,
    from: ObjectId,
    to: ObjectId,
    filter: &PathFilter,
    budget: Budget,
) -> Result<TreeDiff> {
    let repo = worktree.gix();
    let from_tree = repo
        .find_tree(from)
        .map_err(|e| Error::Other(format!("find tree {from}: {e}")))?;
    let to_tree = repo
        .find_tree(to)
        .map_err(|e| Error::Other(format!("find tree {to}: {e}")))?;

    let changes = repo
        .diff_tree_to_tree(Some(&from_tree), Some(&to_tree), None)
        .map_err(|e| Error::Other(format!("tree diff: {e}")))?;

    let mut out = TreeDiff::default();
    let mut spent = 0usize;

    // Collected and sorted before any blob is read: stable output order matters for a
    // diff a human reads twice, and for tests.
    let mut entries: Vec<Entry> = Vec::new();
    for change in &changes {
        let Some(entry) = classify(change) else {
            continue;
        };
        if !filter.matches(&entry.path) {
            out.filtered_out += 1;
            continue;
        }
        if RelPath::new(entry.path.clone()).is_err() {
            // A path we would refuse to write. Cannot occur in trees we produced, but a
            // hand-crafted commit could contain one and it must not be rendered.
            continue;
        }
        entries.push(entry);
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));

    for entry in entries {
        let mut file = FileDiff {
            path: entry.path.clone(),
            change: entry.change,
            added: 0,
            removed: 0,
            hunks: None,
            suppressed: None,
        };

        if entry.change == ChangeKind::ModeChanged {
            // No content difference by definition; a hunk would be empty and misleading.
            out.files.push(file);
            continue;
        }

        let old = match entry.old {
            Some(oid) => read_blob(worktree, oid)?,
            None => Vec::new(),
        };
        let new = match entry.new {
            Some(oid) => read_blob(worktree, oid)?,
            None => Vec::new(),
        };

        if is_binary(&old) || is_binary(&new) {
            file.suppressed = Some(Suppressed::Binary);
            out.files.push(file);
            continue;
        }

        // Counts first and unconditionally, so `--stat` is correct on content whose text
        // we decline to render.
        let (added, removed) = count_changes(&old, &new);
        file.added = added;
        file.removed = removed;

        let reason = if budget.stat_only {
            Some(Suppressed::StatOnly)
        } else if old.len() > budget.max_file_bytes || new.len() > budget.max_file_bytes {
            Some(Suppressed::TooLarge)
        } else if spent >= budget.max_total_bytes {
            Some(Suppressed::BudgetSpent)
        } else {
            None
        };

        if let Some(reason) = reason {
            if reason != Suppressed::StatOnly {
                out.truncated = true;
            }
            file.suppressed = Some(reason);
            out.files.push(file);
            continue;
        }

        let text = unified_for(&entry, &old, &new, budget.context);
        spent += text.len();
        if spent > budget.max_total_bytes {
            out.truncated = true;
        }
        file.hunks = Some(text);
        out.files.push(file);
    }

    Ok(out)
}

struct Entry {
    path: String,
    change: ChangeKind,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
}

/// Map a gix tree change onto a diff entry, or `None` for things that are not files.
fn classify(change: &gix::diff::tree_with_rewrites::Change) -> Option<Entry> {
    use gix::diff::tree_with_rewrites::Change as C;
    let (path, change, old, new) = match change {
        C::Addition {
            location,
            entry_mode,
            id,
            ..
        } => {
            if entry_mode.is_tree() {
                return None;
            }
            (
                location.to_string(),
                ChangeKind::Added,
                None,
                Some(*id),
            )
        }
        C::Deletion {
            location,
            entry_mode,
            id,
            ..
        } => {
            if entry_mode.is_tree() {
                return None;
            }
            (
                location.to_string(),
                ChangeKind::Deleted,
                Some(*id),
                None,
            )
        }
        C::Modification {
            location,
            previous_entry_mode,
            previous_id,
            entry_mode,
            id,
            ..
        } => {
            if entry_mode.is_tree() || previous_entry_mode.is_tree() {
                return None;
            }
            let kind = if previous_id == id {
                ChangeKind::ModeChanged
            } else {
                ChangeKind::Modified
            };
            (
                location.to_string(),
                kind,
                Some(*previous_id),
                Some(*id),
            )
        }
        // Rename detection is off, so this arm is unreachable in practice. Rendered as
        // a modification rather than dropped, because dropping a change is the one
        // failure mode a diff must not have.
        C::Rewrite {
            location,
            source_id,
            id,
            entry_mode,
            ..
        } => {
            if entry_mode.is_tree() {
                return None;
            }
            (
                location.to_string(),
                ChangeKind::Modified,
                Some(*source_id),
                Some(*id),
            )
        }
    };
    Some(Entry {
        path,
        change,
        old,
        new,
    })
}

/// NUL in the first [`BINARY_SNIFF`] bytes, the same heuristic git uses.
#[must_use]
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(BINARY_SNIFF)].contains(&0)
}

fn count_changes(old: &[u8], new: &[u8]) -> (u32, u32) {
    use similar::ChangeTag;
    let old = String::from_utf8_lossy(old);
    let new = String::from_utf8_lossy(new);
    let diff = similar::TextDiff::from_lines(old.as_ref(), new.as_ref());
    let mut added = 0u32;
    let mut removed = 0u32;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

/// `diff --git`-style header plus hunks, so the output is recognisable and pasteable.
fn unified_for(entry: &Entry, old: &[u8], new: &[u8], context: usize) -> String {
    let old_text = String::from_utf8_lossy(old);
    let new_text = String::from_utf8_lossy(new);
    let diff = similar::TextDiff::from_lines(old_text.as_ref(), new_text.as_ref());

    let (old_label, new_label) = match entry.change {
        ChangeKind::Added => ("/dev/null".to_owned(), format!("b/{}", entry.path)),
        ChangeKind::Deleted => (format!("a/{}", entry.path), "/dev/null".to_owned()),
        _ => (format!("a/{}", entry.path), format!("b/{}", entry.path)),
    };

    let body = diff
        .unified_diff()
        .context_radius(context)
        .header(&old_label, &new_label)
        .to_string();

    format!("diff --git a/{} b/{}\n{}", entry.path, entry.path, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_sniffing_matches_gits_rule() {
        assert!(!is_binary(b"plain text\nwith lines\n"));
        assert!(is_binary(b"PNG\x00\x01\x02"));
        // A NUL past the sniff window is not looked for, same as git.
        let mut late = vec![b'a'; BINARY_SNIFF + 10];
        late[BINARY_SNIFF + 5] = 0;
        assert!(!is_binary(&late));
        assert!(!is_binary(b""), "an empty file is not binary");
    }

    #[test]
    fn counts_are_per_line() {
        let (added, removed) = count_changes(b"a\nb\nc\n", b"a\nB\nc\nd\n");
        assert_eq!((added, removed), (2, 1), "b->B is one of each, d is an add");
    }

    #[test]
    fn an_added_file_reads_from_dev_null() {
        // The header convention matters: this output is meant to be recognisable to
        // anyone who reads git diffs, and pasteable into tools that parse them.
        let entry = Entry {
            path: "src/new.rs".into(),
            change: ChangeKind::Added,
            old: None,
            new: None,
        };
        let text = unified_for(&entry, b"", b"fn main() {}\n", 3);
        assert!(text.starts_with("diff --git a/src/new.rs b/src/new.rs\n"));
        assert!(text.contains("--- /dev/null"));
        assert!(text.contains("+++ b/src/new.rs"));
        assert!(text.contains("+fn main() {}"));
    }

    #[test]
    fn a_deleted_file_writes_to_dev_null() {
        let entry = Entry {
            path: "gone.txt".into(),
            change: ChangeKind::Deleted,
            old: None,
            new: None,
        };
        let text = unified_for(&entry, b"bye\n", b"", 3);
        assert!(text.contains("--- a/gone.txt"));
        assert!(text.contains("+++ /dev/null"));
        assert!(text.contains("-bye"));
    }

    #[test]
    fn invalid_utf8_does_not_panic_or_vanish() {
        // Content reaching this path has not been vetted. Lossy decoding is the right
        // trade: a replacement character is readable, a panic takes the daemon down and
        // silently dropping the file would hide a real change.
        let (added, removed) = count_changes(b"ok\n", b"\xff\xfe bad\n");
        assert_eq!((added, removed), (1, 1));
        let entry = Entry {
            path: "weird.bin".into(),
            change: ChangeKind::Modified,
            old: None,
            new: None,
        };
        assert!(!unified_for(&entry, b"ok\n", b"\xff\xfe bad\n", 3).is_empty());
    }

    #[test]
    fn change_kind_strings_are_not_inverted() {
        // The previous implementation reported a delete as "add", because it read a
        // restore plan rather than a diff. Nothing tested it.
        assert_eq!(ChangeKind::Added.as_str(), "add");
        assert_eq!(ChangeKind::Deleted.as_str(), "delete");
        assert_eq!(ChangeKind::Modified.as_str(), "modify");
        assert_eq!(ChangeKind::ModeChanged.as_str(), "chmod");
    }

    #[test]
    fn unified_is_none_when_nothing_produced_text() {
        let d = TreeDiff {
            files: vec![FileDiff {
                path: "x".into(),
                change: ChangeKind::ModeChanged,
                added: 0,
                removed: 0,
                hunks: None,
                suppressed: None,
            }],
            ..Default::default()
        };
        assert!(
            d.unified().is_none(),
            "a pure chmod has no text; an empty string would look like a rendering bug"
        );
    }

    #[test]
    fn stat_budget_keeps_counts_and_drops_text() {
        let b = Budget::stat();
        assert!(b.stat_only);
        assert_eq!(b.max_file_bytes, Budget::default().max_file_bytes);
    }
}
