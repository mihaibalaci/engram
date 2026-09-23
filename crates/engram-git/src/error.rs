//! Errors from the git layer.

use std::path::PathBuf;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("not a git worktree: {0}")]
    NotAWorktree(PathBuf),

    #[error("bare repository has no working tree to snapshot: {0}")]
    BareRepository(PathBuf),

    /// gitoxide cannot write the reftable backend. Detected at attach time rather
    /// than discovered mid-snapshot inside a user's repository.
    #[error(
        "repository {0} uses the reftable ref backend, which this build cannot write. \
         Run with ENGRAM_REF_FALLBACK=git to shell out to `git update-ref`."
    )]
    ReftableUnsupported(PathBuf),

    /// The ref namespace guard tripped. Should be impossible; if it fires, a code
    /// path is trying to write somewhere it must never write.
    #[error("refusing to write ref outside {}: {name}", crate::REF_NAMESPACE)]
    RefOutsideNamespace { name: String },

    #[error("snapshot ref {name} already exists — ULID collision or a concurrent writer")]
    RefAlreadyExists { name: String },

    #[error("path escapes the worktree: {0}")]
    PathEscapesWorktree(PathBuf),

    #[error("path is not valid UTF-8, which git requires for tree entries: {0}")]
    NonUtf8Path(PathBuf),

    #[error("io on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("git open: {0}")]
    Open(#[from] Box<gix::open::Error>),

    #[error("git discover: {0}")]
    Discover(#[from] Box<gix::discover::Error>),

    #[error("write object: {0}")]
    WriteObject(#[from] Box<gix::object::write::Error>),

    #[error("find object: {0}")]
    FindObject(#[from] Box<gix::object::find::existing::Error>),

    #[error("tree editor: {0}")]
    TreeEditor(#[from] Box<gix::objs::tree::editor::Error>),

    #[error("tree editor init: {0}")]
    TreeEditorInit(#[from] Box<gix::repository::edit_tree::Error>),

    #[error("tree write: {0}")]
    TreeWrite(#[from] Box<gix::object::tree::editor::write::Error>),

    #[error("ref edit: {0}")]
    RefEdit(#[from] Box<gix::reference::edit::Error>),

    #[error("{0}")]
    Other(String),
}

impl Error {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
