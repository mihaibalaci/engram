//! Request dispatch.
//!
//! Dispatch is a pure function from one request value to one optional response value, over a
//! [`Backend`] trait. No sockets, no process spawning, no async runtime — which means the
//! protocol and the approval gate are tested by feeding JSON in and asserting on the JSON
//! that comes out.

use serde_json::{Value, json};

use super::approval::{Approvals, PlanDigest, Redemption};
use super::protocol::{
    self, PROTOCOL_VERSION, Request, ResultType, codes, error_response, ok_response,
};
use super::tools;

/// What the server needs from the rest of Engram.
///
/// A trait because the real implementation is a client of the daemon, which owns the single
/// writer connection to the index. An MCP process that opened the database itself would be a
/// second writer and would violate the invariant the whole storage design rests on.
pub trait Backend {
    fn intent_begin(
        &mut self,
        title: &str,
        body: Option<&str>,
        repo: Option<&str>,
    ) -> Result<Value, BackendError>;

    fn intent_end(&mut self, intent_id: &str, outcome: &str) -> Result<Value, BackendError>;

    fn checkpoint(
        &mut self,
        intent_id: Option<&str>,
        label: Option<&str>,
        repo: Option<&str>,
    ) -> Result<Value, BackendError>;

    fn list_intents(
        &mut self,
        limit: Option<u32>,
        cursor: Option<&str>,
        repo: Option<&str>,
    ) -> Result<Value, BackendError>;

    fn diff(&mut self, id: &str, path: Option<&str>, stat: bool) -> Result<Value, BackendError>;

    /// Compute a restore plan without applying it.
    fn plan_restore(&mut self, req: &RestoreRequest) -> Result<RestorePreview, BackendError>;

    /// Apply a restore. Only ever called after an approval has been redeemed.
    fn apply_restore(&mut self, req: &RestoreRequest) -> Result<Value, BackendError>;

    /// Things that happened to the working tree since the agent's last call.
    ///
    /// Called after every tool invocation; see [`Server::call_tool`] for why. Taking them
    /// counts a delivery, so this must not be called speculatively.
    ///
    /// Defaulted to empty because an adapter with no daemon behind it — the stdio tests —
    /// has nothing to report, and forcing every stub to implement it adds noise without
    /// adding coverage.
    fn take_notices(&mut self, _repo: Option<&str>) -> Vec<Notice> {
        Vec::new()
    }

    /// Stop repeating notices the agent has read.
    fn acknowledge_notices(&mut self, _ids: &[String]) -> Result<(), BackendError> {
        Ok(())
    }
}

/// Something the agent needs to know before it touches the filesystem again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub id: String,
    pub kind: String,
    /// Prose the agent is expected to act on.
    pub message: String,
    pub detail: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRequest {
    pub id: String,
    pub before: bool,
    pub paths: Vec<String>,
    pub repo: Option<String>,
}

/// A plan, described well enough for a human to decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePreview {
    /// Snapshot the restore would move the worktree to.
    pub target_snapshot: String,
    pub op_count: usize,
    pub paths: Vec<String>,
    /// One-line summary, e.g. "4 write, 1 delete".
    pub summary: String,
    /// Paths the filter excluded, reported so a user knows what is being left alone.
    pub filtered_out: usize,
    /// Paths the snapshot could not capture, so a user is never told a restore was complete
    /// when it was not.
    pub omissions: Vec<String>,
    /// Files the restore will not touch that historically moved with the ones it will, as
    /// `(path, risk)`. Advisory and correlational; see `engram_store::cochange`.
    pub coupled: Vec<(String, String)>,
}

impl RestorePreview {
    #[must_use]
    pub fn digest(&self) -> PlanDigest {
        PlanDigest::new(&self.target_snapshot, self.op_count, &self.paths)
    }

    /// What the human is asked to confirm.
    #[must_use]
    pub fn human_summary(&self) -> String {
        let mut s = format!(
            "Restore {} file(s) to snapshot {}: {}.",
            self.op_count, self.target_snapshot, self.summary
        );
        if self.filtered_out > 0 {
            s.push_str(&format!(
                " {} other change(s) will be left alone.",
                self.filtered_out
            ));
        }
        if !self.coupled.is_empty() {
            // On the approval prompt because it changes the answer: a user who knows three
            // coupled files are being left behind may well decide to widen the restore or
            // decline it. Hiding it until afterwards would make the confirmation less than
            // informed.
            s.push_str(&format!(
                " {} file(s) outside this set usually change with it and will be left as they \
                 are: {}.",
                self.coupled.len(),
                self.coupled
                    .iter()
                    .map(|(p, _)| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !self.omissions.is_empty() {
            s.push_str(&format!(
                " {} path(s) were never captured and cannot be restored: {}.",
                self.omissions.len(),
                self.omissions.join(", ")
            ));
        }
        s.push_str(" Your branch, HEAD and staged changes are not touched, and this is undoable.");
        s
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    NotFound(String),
    Refused(String),
    Internal(String),
}

impl BackendError {
    fn code(&self) -> i32 {
        match self {
            Self::NotFound(_) => codes::INVALID_PARAMS,
            Self::Refused(_) => codes::RESTORE_REFUSED,
            Self::Internal(_) => codes::INTERNAL_ERROR,
        }
    }
    fn message(&self) -> &str {
        match self {
            Self::NotFound(m) | Self::Refused(m) | Self::Internal(m) => m,
        }
    }
}

pub struct Server<B: Backend> {
    backend: B,
    approvals: Approvals,
}

impl<B: Backend> Server<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            approvals: Approvals::new(),
        }
    }

    #[must_use]
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Handle one raw JSON-RPC message.
    ///
    /// Returns `None` for notifications, which by definition get no response.
    pub fn handle(&mut self, raw: &Value) -> Option<Value> {
        let request: Request = match serde_json::from_value(raw.clone()) {
            Ok(r) => r,
            Err(e) => {
                return Some(error_response(
                    &raw.get("id").cloned().unwrap_or(Value::Null),
                    codes::INVALID_REQUEST,
                    format!("malformed request: {e}"),
                    None,
                ));
            }
        };

        if request.is_notification() {
            return None;
        }
        let id = request.id.clone().unwrap_or(Value::Null);

        // `initialize` gets a special, informative refusal. A legacy client has no
        // fall-forward mechanism, so this error message may be the only diagnostic its user
        // ever sees — the specification recommends naming supported versions here for exactly
        // that reason.
        if request.method == "initialize" {
            return Some(error_response(
                &id,
                codes::UNSUPPORTED_PROTOCOL_VERSION,
                format!(
                    "engram speaks MCP {PROTOCOL_VERSION}, which has no initialize handshake. \
                     Upgrade your MCP client, or use the engram CLI directly."
                ),
                Some(json!({ "supportedVersions": [PROTOCOL_VERSION] })),
            ));
        }

        // `server/discover` is answered before version checking: a client probing to find out
        // what we speak must not be rejected for not already knowing.
        if request.method == "server/discover" {
            return Some(ok_response(&id, discover(), ResultType::Complete));
        }

        match request.protocol_version() {
            Some(PROTOCOL_VERSION) => {}
            other => return Some(protocol::unsupported_version(&id, other)),
        }

        match request.method.as_str() {
            "tools/list" => {
                let mut result = tools::catalogue();
                if let Some(o) = result.as_object_mut() {
                    // Required by CacheableResult on every list method.
                    o.insert("ttlMs".into(), json!(300_000));
                    o.insert("cacheScope".into(), json!("private"));
                }
                Some(ok_response(&id, result, ResultType::Complete))
            }
            "tools/call" => Some(self.call_tool(&id, &request)),
            other => Some(error_response(
                &id,
                codes::METHOD_NOT_FOUND,
                format!("unknown method {other}"),
                None,
            )),
        }
    }

    fn call_tool(&mut self, id: &Value, request: &Request) -> Value {
        let Some(name) = request.tool_name() else {
            return error_response(id, codes::INVALID_PARAMS, "missing tool name", None);
        };
        if tools::find(name).is_none() {
            return error_response(
                id,
                codes::INVALID_PARAMS,
                format!("unknown tool {name}"),
                None,
            );
        }
        let args = request.arguments();

        let outcome = match name {
            "engram_intent_begin" => match str_arg(args, "title") {
                Some(title) => {
                    self.backend
                        .intent_begin(title, str_arg(args, "body"), str_arg(args, "repo"))
                }
                None => return missing(id, "title"),
            },
            "engram_intent_end" => match (str_arg(args, "intent_id"), str_arg(args, "outcome")) {
                (Some(i), Some(o)) => self.backend.intent_end(i, o),
                (None, _) => return missing(id, "intent_id"),
                (_, None) => return missing(id, "outcome"),
            },
            "engram_checkpoint" => self.backend.checkpoint(
                str_arg(args, "intent_id"),
                str_arg(args, "label"),
                str_arg(args, "repo"),
            ),
            "engram_list_intents" => self.backend.list_intents(
                args.get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok()),
                str_arg(args, "cursor"),
                str_arg(args, "repo"),
            ),
            "engram_diff" => match str_arg(args, "id") {
                Some(i) => self.backend.diff(
                    i,
                    str_arg(args, "path"),
                    args.get("stat").and_then(Value::as_bool).unwrap_or(false),
                ),
                None => return missing(id, "id"),
            },
            "engram_restore_plan" => match restore_request(args) {
                Some(req) => self.backend.plan_restore(&req).map(|p| preview_content(&p)),
                None => return missing(id, "id"),
            },
            "engram_ack_notices" => {
                let ids = str_list(args, "ids");
                self.backend
                    .acknowledge_notices(&ids)
                    .map(|()| json!({ "acknowledged": ids.len() }))
            }
            "engram_restore" => return self.gated_restore(id, request),
            _ => unreachable!("tool existence checked above"),
        };

        match outcome {
            Ok(value) => {
                // Every successful tool call is a delivery opportunity. This is the only
                // channel available: revision 2026-07-28 has no server-initiated messages,
                // and `engram mcp` is a short-lived child per session, so a restore the
                // human performed from the CLI or the web UI can only reach the agent by
                // riding along on whatever it asks for next.
                //
                // Skipped for the acknowledgement tool itself, which would otherwise hand
                // back the very notices it was called to retire.
                let notices = if name == "engram_ack_notices" {
                    Vec::new()
                } else {
                    self.backend.take_notices(str_arg(args, "repo"))
                };
                ok_response(id, tool_content_with(value, &notices), ResultType::Complete)
            }
            Err(e) => error_response(id, e.code(), e.message(), None),
        }
    }

    /// `engram_restore`, behind the approval gate.
    fn gated_restore(&mut self, id: &Value, request: &Request) -> Value {
        let args = request.arguments();
        let Some(req) = restore_request(args) else {
            return missing(id, "id");
        };

        // Plan first, always. Nothing is applied on this path until an approval is redeemed,
        // so the worst an unapproved call can do is compute a diff.
        let preview = match self.backend.plan_restore(&req) {
            Ok(p) => p,
            Err(e) => return error_response(id, e.code(), e.message(), None),
        };

        if preview.op_count == 0 {
            // Nothing to change, so nothing to approve. Prompting here would train users to
            // click through confirmations that never mattered.
            return ok_response(
                id,
                tool_content(json!({
                    "applied": false,
                    "reason": "nothing to restore: the working tree already matches that snapshot"
                })),
                ResultType::Complete,
            );
        }

        let current = preview.digest();

        // A retry carries the state we minted plus the human's answer.
        if let Some(state) = request.param("requestState").and_then(Value::as_str) {
            let accepted = elicitation_accepted(request.param("inputResponses"));
            return match self.approvals.redeem(state, &current, accepted) {
                Redemption::Approved => match self.backend.apply_restore(&req) {
                    Ok(mut v) => {
                        if let Some(o) = v.as_object_mut() {
                            o.insert("applied".into(), json!(true));
                        }
                        ok_response(id, tool_content(v), ResultType::Complete)
                    }
                    Err(e) => error_response(id, e.code(), e.message(), None),
                },
                Redemption::Declined => ok_response(
                    id,
                    tool_content(json!({
                        "applied": false,
                        "reason": "the user declined the restore"
                    })),
                    ResultType::Complete,
                ),
                // The worktree moved between the prompt and the retry, so the human approved
                // something other than what would now be applied. Ask again about the new
                // plan rather than applying it.
                Redemption::PlanChanged => self.ask_for_approval(
                    id,
                    request,
                    &preview,
                    Some("The change set has moved on since you were asked."),
                ),
                Redemption::Expired => self.ask_for_approval(
                    id,
                    request,
                    &preview,
                    Some("The previous confirmation expired."),
                ),
                Redemption::Unknown => error_response(
                    id,
                    codes::RESTORE_REFUSED,
                    "restore not approved: the confirmation token is unknown or already used",
                    None,
                ),
            };
        }

        self.ask_for_approval(id, request, &preview, None)
    }

    /// Return an `input_required` result asking a human to confirm.
    fn ask_for_approval(
        &mut self,
        id: &Value,
        request: &Request,
        preview: &RestorePreview,
        prefix: Option<&str>,
    ) -> Value {
        // The specification forbids sending an inputRequests entry for a capability the client
        // has not declared. A client with no elicitation cannot be asked, and performing the
        // restore anyway would be exactly the failure the gate exists to prevent — so it is
        // refused, with the manual route spelled out.
        if !request.client_supports("elicitation") {
            return error_response(
                id,
                codes::MISSING_REQUIRED_CLIENT_CAPABILITY,
                "engram_restore needs human confirmation, and this client did not declare \
                 elicitation support. Ask the user to run `engram restore` from a terminal.",
                Some(json!({ "requiredCapability": "elicitation" })),
            );
        }

        let mut message = preview.human_summary();
        if let Some(p) = prefix {
            message = format!("{p} {message}");
        }
        let token = self.approvals.issue(preview.digest(), message.clone());

        ok_response(
            id,
            json!({
                "inputRequests": {
                    "confirm_restore": {
                        "method": "elicitation/create",
                        "params": {
                            "mode": "form",
                            "message": message,
                            "requestedSchema": {
                                "type": "object",
                                "properties": {
                                    "confirm": {
                                        "type": "boolean",
                                        "title": "Restore these files?",
                                        "description": "Choosing no leaves the working tree exactly as it is."
                                    }
                                },
                                "required": ["confirm"]
                            }
                        }
                    }
                },
                "requestState": token
            }),
            ResultType::InputRequired,
        )
    }
}

/// `server/discover`: what we speak, who we are, what we support.
fn discover() -> Value {
    json!({
        "supportedVersions": [PROTOCOL_VERSION],
        "serverInfo": protocol::server_info(),
        "capabilities": {
            "tools": { "listChanged": false },
            "extensions": {}
        },
        "instructions": "\
    Engram records what you change, grouped by intent, and can put the working tree back. \
    Call engram_intent_begin before you start editing so the session gets a restore point. \
    Restoring requires human approval."
    })
}

/// Did the human accept?
///
/// Anything other than an explicit accept-with-true is treated as a refusal. A malformed,
/// missing or cancelled response must never read as approval.
fn elicitation_accepted(responses: Option<&Value>) -> bool {
    let Some(responses) = responses else {
        return false;
    };
    let Some(answer) = responses.get("confirm_restore") else {
        return false;
    };
    // Elicitation results carry an action ("accept" | "decline" | "cancel") and, on accept,
    // the filled-in content.
    if answer.get("action").and_then(Value::as_str) != Some("accept") {
        return false;
    }
    answer
        .get("content")
        .and_then(|c| c.get("confirm"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn restore_request(args: &Value) -> Option<RestoreRequest> {
    Some(RestoreRequest {
        id: str_arg(args, "id")?.to_owned(),
        before: args.get("before").and_then(Value::as_bool).unwrap_or(false),
        paths: args
            .get("paths")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        repo: str_arg(args, "repo").map(str::to_owned),
    })
}

fn str_arg<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str)
}

fn str_list(args: &Value, name: &str) -> Vec<String> {
    args.get(name)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn missing(id: &Value, name: &str) -> Value {
    error_response(
        id,
        codes::INVALID_PARAMS,
        format!("missing required argument `{name}`"),
        None,
    )
}

/// Wrap a value as tool content: human-readable text plus the structured form.
fn tool_content(value: Value) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": value,
        "isError": false
    })
}

/// Tool content with any outstanding notices attached.
///
/// The notice goes **first in the text block**, before the answer the agent asked for. That
/// ordering is the whole point: models read `content` top-down, and a warning that its
/// picture of the filesystem is stale is worth more than the result it was waiting for.
/// The structured form carries the same facts under `engram_notices` for clients that parse
/// rather than read.
fn tool_content_with(value: Value, notices: &[Notice]) -> Value {
    if notices.is_empty() {
        return tool_content(value);
    }

    let mut structured = value;
    let listed: Vec<Value> = notices
        .iter()
        .map(|n| {
            json!({
                "id": n.id,
                "kind": n.kind,
                "message": n.message,
                "detail": n.detail,
            })
        })
        .collect();
    let ids: Vec<&str> = notices.iter().map(|n| n.id.as_str()).collect();

    if let Some(o) = structured.as_object_mut() {
        o.insert("engram_notices".into(), json!(listed));
    } else {
        // Every backend returns an object today, but a non-object result must not silently
        // drop the notice.
        structured = json!({ "result": structured, "engram_notices": listed });
    }

    let mut banner = String::new();
    for n in notices {
        banner.push_str("[engram] ");
        banner.push_str(&n.message);
        banner.push('\n');
    }
    banner.push_str(&format!(
        "[engram] Call engram_ack_notices with ids {} once you have taken this into account.\n",
        serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into())
    ));

    let body = serde_json::to_string_pretty(&structured)
        .unwrap_or_else(|_| structured.to_string());
    json!({
        "content": [{ "type": "text", "text": format!("{banner}\n{body}") }],
        "structuredContent": structured,
        "isError": false
    })
}

fn preview_content(p: &RestorePreview) -> Value {
    json!({
        "target_snapshot": p.target_snapshot,
        "op_count": p.op_count,
        "summary": p.summary,
        "paths": p.paths,
        "filtered_out": p.filtered_out,
        "omissions": p.omissions,
        // Named `coupled_left_behind` rather than anything suggesting dependency: this is
        // co-change from the user's own edit history, and an agent that reads it as an import
        // graph will draw conclusions the data does not support.
        "coupled_left_behind": p.coupled.iter()
            .map(|(path, risk)| json!({ "path": path, "risk": risk, "basis": "co-change" }))
            .collect::<Vec<_>>(),
        "applied": false,
        "note": "Nothing was changed. Call engram_restore to apply; a human will be asked to confirm."
    })
}
