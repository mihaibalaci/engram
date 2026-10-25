//! The MCP server's backend: a client of the daemon.
//!
//! The reason this is a client rather than direct library calls is worth stating, because the
//! shortcut is tempting. Every operation here is one function call away in `engram-git` and
//! `engram-store`, and calling them directly would be less code. It would also give a second
//! writer to a database whose entire concurrency design is "exactly one writer, owned by the
//! daemon". Several agents run several MCP processes; two of them writing the index would
//! corrupt the only record of where the restore points are.

use engram_intent::mcp::server::{Backend, BackendError, RestorePreview, RestoreRequest};
use engram_rpc::{Call, ErrorKind, Response};
use serde_json::{Value, json};

use crate::client::{Client, ClientError};

pub struct DaemonBackend {
    client: Option<Client>,
}

impl DaemonBackend {
    #[must_use]
    pub const fn new() -> Self {
        Self { client: None }
    }

    /// Connect lazily, so starting the MCP server does not start the daemon.
    ///
    /// An agent host launches MCP servers eagerly at startup, often several, and most sessions
    /// never call a tool. Spawning a daemon per launch would make Engram a background process
    /// that appears for no reason.
    fn client(&mut self) -> Result<&mut Client, BackendError> {
        if self.client.is_none() {
            self.client = Some(Client::connect().map_err(to_backend_error)?);
        }
        Ok(self.client.as_mut().expect("just connected"))
    }

    fn call(&mut self, call: Call) -> Result<Response, BackendError> {
        // A dropped connection means the daemon restarted. One reconnect, then give up: retrying
        // forever would turn a dead daemon into a hung agent.
        match self.client()?.call(call.clone()) {
            Ok(r) => Ok(r),
            Err(ClientError::Transport(_)) => {
                self.client = None;
                self.client()?.call(call).map_err(to_backend_error)
            }
            Err(e) => Err(to_backend_error(e)),
        }
    }

    /// Repository path from the agent, or the process working directory.
    fn repo(explicit: Option<&str>) -> Option<String> {
        explicit.map(str::to_owned).or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.display().to_string())
        })
    }
}

impl Default for DaemonBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn to_backend_error(e: ClientError) -> BackendError {
    match &e {
        ClientError::Rpc(r) => match r.kind {
            ErrorKind::NotFound => BackendError::NotFound(r.message.clone()),
            ErrorKind::Refused => BackendError::Refused(r.message.clone()),
            ErrorKind::InvalidArgument => BackendError::NotFound(r.message.clone()),
            ErrorKind::Internal => BackendError::Internal(r.message.clone()),
        },
        _ => BackendError::Internal(e.to_string()),
    }
}

impl Backend for DaemonBackend {
    fn intent_begin(
        &mut self,
        title: &str,
        body: Option<&str>,
        repo: Option<&str>,
    ) -> Result<Value, BackendError> {
        // Attach on demand. An agent declaring an intent in a repository Engram has never seen
        // should get a restore point, not an error telling it to run `engram init` first.
        if let Some(path) = Self::repo(repo) {
            let _ = self.call(Call::RepoAttach { path });
        }
        let r = self.call(Call::IntentBegin {
            path: Self::repo(repo),
            title: title.to_owned(),
            body: body.map(str::to_owned),
            agent: std::env::var("ENGRAM_AGENT").ok(),
            source: Some("mcp".into()),
        })?;
        match r {
            Response::Intent(d) => Ok(json!({
                "intent_id": d.summary.id,
                "title": d.summary.title,
                "before_snapshot_id": d.summary.before_snapshot,
                "note": "A snapshot was taken before this intent. `engram restore --before` targets it."
            })),
            other => Err(unexpected(&other)),
        }
    }

    fn intent_end(&mut self, intent_id: &str, outcome: &str) -> Result<Value, BackendError> {
        self.call(Call::IntentEnd {
            intent_id: intent_id.to_owned(),
            outcome: outcome.to_owned(),
        })?;
        Ok(json!({ "intent_id": intent_id, "closed": true }))
    }

    fn checkpoint(
        &mut self,
        intent_id: Option<&str>,
        label: Option<&str>,
        repo: Option<&str>,
    ) -> Result<Value, BackendError> {
        let r = self.call(Call::SnapshotCheckpoint {
            path: Self::repo(repo),
            intent_id: intent_id.map(str::to_owned),
            label: label.map(str::to_owned),
        })?;
        match r {
            Response::Snapshot(s) => Ok(json!({
                "snapshot_id": s.id,
                "files": s.files,
                "omissions": s.omissions,
            })),
            other => Err(unexpected(&other)),
        }
    }

    fn list_intents(
        &mut self,
        limit: Option<u32>,
        cursor: Option<&str>,
        repo: Option<&str>,
    ) -> Result<Value, BackendError> {
        let r = self.call(Call::IntentList {
            path: Self::repo(repo),
            limit,
            cursor: cursor.map(str::to_owned),
        })?;
        match r {
            Response::Intents(page) => Ok(json!({
                "intents": page.intents.iter().map(|i| json!({
                    "intent_id": i.id,
                    "title": i.title,
                    "status": i.status,
                    "files": i.files,
                    "agent": i.agent,
                    // Surfaced so an agent reporting to a user does not present a guess as fact.
                    "confidence": i.confidence,
                    "before_snapshot_id": i.before_snapshot,
                })).collect::<Vec<_>>(),
                "next_cursor": page.next_cursor,
            })),
            other => Err(unexpected(&other)),
        }
    }

    fn diff(&mut self, id: &str, path: Option<&str>, stat: bool) -> Result<Value, BackendError> {
        let r = self.call(Call::SnapshotDiff {
            path: Self::repo(None),
            id: id.to_owned(),
            vs: None,
            path_filter: path.map(str::to_owned),
            stat,
        })?;
        match r {
            Response::Diff(d) => Ok(json!({
                "from": d.from,
                "to": d.to,
                "added": d.added,
                "removed": d.removed,
                // The content, which this tool previously withheld entirely. An agent asked
                // to judge whether a change was right cannot do it from a list of filenames.
                "unified": d.unified,
                "truncated": d.truncated,
                "files": d.files.iter().map(|f| json!({
                    "path": f.path,
                    "change": f.change,
                    "added": f.added,
                    "removed": f.removed,
                    "suppressed": f.suppressed,
                }))
                    .collect::<Vec<_>>(),
            })),
            other => Err(unexpected(&other)),
        }
    }

    fn plan_restore(&mut self, req: &RestoreRequest) -> Result<RestorePreview, BackendError> {
        let r = self.call(Call::RestorePlan {
            path: Self::repo(req.repo.as_deref()),
            id: req.id.clone(),
            before: req.before,
            paths: req.paths.clone(),
        })?;
        match r {
            Response::Plan(p) => Ok(RestorePreview {
                target_snapshot: p.target_snapshot,
                op_count: p.ops as usize,
                paths: p.paths,
                summary: p.summary,
                filtered_out: p.filtered_out as usize,
                omissions: p.omissions,
                // Only the ones worth acting on reach the approval prompt. A weak correlation
                // on a confirmation dialog is noise that teaches people to stop reading it.
                coupled: p
                    .coupled
                    .into_iter()
                    .filter(|c| c.risk == "high" || c.risk == "medium")
                    // The basis travels with the path. An agent that cannot tell an import
                    // from a correlation will treat both as fact, and only one of them is.
                    .map(|c| {
                        let basis = if c.is_dependency() { "imports" } else { "co-change" };
                        (c.path, format!("{}:{basis}", c.risk))
                    })
                    .collect(),
            }),
            other => Err(unexpected(&other)),
        }
    }

    fn apply_restore(&mut self, req: &RestoreRequest) -> Result<Value, BackendError> {
        let r = self.call(Call::RestoreApply {
            path: Self::repo(req.repo.as_deref()),
            id: req.id.clone(),
            before: req.before,
            paths: req.paths.clone(),
            force: false,
            // The agent asked; it gets this result now, so it must not also get a notice.
            requested_by: Some(engram_core::RestoreRequester::Mcp),
        })?;
        match r {
            Response::Restored(res) => Ok(json!({
                "restore_id": res.restore_id,
                "ops_applied": res.ops_applied,
                "omissions": res.omissions,
                "undo_with": "engram undo",
                "note": "HEAD, the current branch and the index were not touched."
            })),
            other => Err(unexpected(&other)),
        }
    }

    /// Collect what happened to the working tree since the agent's last call.
    ///
    /// Swallows errors and returns nothing. A failure here means the agent is not warned,
    /// which is bad; turning the tool call it actually made into an error because the
    /// warning channel is broken is worse.
    fn take_notices(&mut self, repo: Option<&str>) -> Vec<engram_intent::mcp::server::Notice> {
        let call = Call::NoticeList {
            path: Self::repo(repo),
            consume: true,
        };
        match self.call(call) {
            Ok(Response::Notices(list)) => list
                .notices
                .into_iter()
                .map(|n| engram_intent::mcp::server::Notice {
                    id: n.id,
                    kind: n.kind,
                    message: n.message,
                    detail: n.detail,
                })
                .collect(),
            Ok(_) => Vec::new(),
            Err(_) => Vec::new(),
        }
    }

    fn acknowledge_notices(&mut self, ids: &[String]) -> Result<(), BackendError> {
        self.call(Call::NoticeAck { ids: ids.to_vec() })?;
        Ok(())
    }
}

fn unexpected(r: &Response) -> BackendError {
    BackendError::Internal(format!("daemon returned an unexpected reply: {r:?}"))
}
