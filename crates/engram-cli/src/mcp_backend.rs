//! The MCP server's backend: a client of the daemon.
//!
//! **Status: not yet connected.** The daemon's RPC server is step 6, so every method here
//! returns a clear refusal rather than a fabricated success.
//!
//! The important thing about this file is what it does *not* do. It would be easy to have the
//! MCP process open `engram.db` and the worktree directly — every piece needed is a library
//! call away. That would give a second writer to a database whose entire concurrency design
//! is "exactly one writer, owned by the daemon". The protocol layer is therefore wired to a
//! stub that fails honestly, and stays that way until there is a socket to talk to.

use engram_intent::mcp::server::{Backend, BackendError, RestorePreview, RestoreRequest};
use serde_json::Value;

pub struct DaemonBackend {
    _private: (),
}

impl DaemonBackend {
    #[must_use]
    pub const fn new() -> Self {
        Self { _private: () }
    }

    fn unavailable(operation: &str) -> BackendError {
        BackendError::Internal(format!(
            "engram daemon is not reachable, so `{operation}` cannot run. \
             The daemon RPC server is not implemented yet (docs/DESIGN-PHASE1.md §17, step 6)."
        ))
    }
}

impl Default for DaemonBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for DaemonBackend {
    fn intent_begin(
        &mut self,
        _title: &str,
        _body: Option<&str>,
        _repo: Option<&str>,
    ) -> Result<Value, BackendError> {
        Err(Self::unavailable("engram_intent_begin"))
    }

    fn intent_end(&mut self, _intent_id: &str, _outcome: &str) -> Result<Value, BackendError> {
        Err(Self::unavailable("engram_intent_end"))
    }

    fn checkpoint(
        &mut self,
        _intent_id: Option<&str>,
        _label: Option<&str>,
        _repo: Option<&str>,
    ) -> Result<Value, BackendError> {
        Err(Self::unavailable("engram_checkpoint"))
    }

    fn list_intents(
        &mut self,
        _limit: Option<u32>,
        _cursor: Option<&str>,
        _repo: Option<&str>,
    ) -> Result<Value, BackendError> {
        Err(Self::unavailable("engram_list_intents"))
    }

    fn diff(&mut self, _id: &str, _path: Option<&str>, _stat: bool) -> Result<Value, BackendError> {
        Err(Self::unavailable("engram_diff"))
    }

    fn plan_restore(&mut self, _req: &RestoreRequest) -> Result<RestorePreview, BackendError> {
        Err(Self::unavailable("engram_restore_plan"))
    }

    fn apply_restore(&mut self, _req: &RestoreRequest) -> Result<Value, BackendError> {
        // Unreachable while `plan_restore` fails, since the gate plans before it applies. Kept
        // failing rather than `unimplemented!()`: a panic here would kill the server process
        // mid-session, and this is the method where that matters most.
        Err(Self::unavailable("engram_restore"))
    }
}
