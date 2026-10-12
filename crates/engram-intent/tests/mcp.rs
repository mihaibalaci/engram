//! The MCP server as a client sees it: JSON in, JSON out.
//!
//! The approval gate gets the most attention, and deliberately from an adversarial angle. The
//! threat is not a buggy client, it is an agent that would rather not be asked — so the tests
//! try to skip the prompt, forge a token, reuse one, and change the plan underneath an
//! approval that was already granted.

use std::cell::RefCell;
use std::rc::Rc;

use engram_intent::mcp::protocol::{codes, meta_keys};
use engram_intent::mcp::server::{
    Backend, BackendError, Notice, RestorePreview, RestoreRequest,
};
use engram_intent::mcp::{PROTOCOL_VERSION, Server};
use serde_json::{Value, json};

/// Records what the backend was asked to do, so tests can assert on side effects rather than
/// only on responses. "Did it apply the restore" is the question that matters.
#[derive(Debug, Default)]
struct Calls {
    applied: Vec<RestoreRequest>,
    planned: Vec<RestoreRequest>,
    /// Ids the agent acknowledged. The whole point of the notice mechanism is that this can
    /// become non-empty, so it is a side effect worth recording.
    acknowledged: Vec<String>,
}

#[derive(Clone)]
struct Fake {
    calls: Rc<RefCell<Calls>>,
    preview: Rc<RefCell<RestorePreview>>,
    /// Undelivered notices, as the daemon would hold them.
    notices: Rc<RefCell<Vec<Notice>>>,
}

impl Fake {
    fn new() -> Self {
        Self {
            calls: Rc::new(RefCell::new(Calls::default())),
            preview: Rc::new(RefCell::new(RestorePreview {
                target_snapshot: "01JSNAP".into(),
                op_count: 3,
                paths: vec!["src/a.rs".into(), "src/b.rs".into(), "src/c.rs".into()],
                summary: "3 write".into(),
                filtered_out: 0,
                omissions: vec![],
                coupled: vec![],
            })),
            notices: Rc::new(RefCell::new(Vec::new())),
        }
    }
    fn applied_count(&self) -> usize {
        self.calls.borrow().applied.len()
    }

    /// Queue a notice, as a restore performed outside this agent's session would.
    fn pending_notice(&self, id: &str, message: &str) {
        self.notices.borrow_mut().push(Notice {
            id: id.into(),
            kind: "restore".into(),
            message: message.into(),
            detail: json!({ "paths": ["src/a.rs"] }),
        });
    }
}

impl Backend for Fake {
    fn intent_begin(
        &mut self,
        title: &str,
        body: Option<&str>,
        _repo: Option<&str>,
    ) -> Result<Value, BackendError> {
        Ok(json!({
            "intent_id": "01JINTENT",
            "title": title,
            "body_stored": body.is_some(),
            "before_snapshot_id": "01JBEFORE"
        }))
    }
    fn intent_end(&mut self, intent_id: &str, outcome: &str) -> Result<Value, BackendError> {
        Ok(json!({ "intent_id": intent_id, "outcome": outcome }))
    }
    fn checkpoint(
        &mut self,
        intent_id: Option<&str>,
        _l: Option<&str>,
        _r: Option<&str>,
    ) -> Result<Value, BackendError> {
        Ok(json!({ "snapshot_id": "01JSNAP", "intent_id": intent_id }))
    }
    fn list_intents(
        &mut self,
        limit: Option<u32>,
        _c: Option<&str>,
        _r: Option<&str>,
    ) -> Result<Value, BackendError> {
        Ok(json!({ "intents": [], "limit": limit }))
    }
    fn diff(&mut self, id: &str, _p: Option<&str>, _s: bool) -> Result<Value, BackendError> {
        Ok(json!({ "id": id, "files": ["src/a.rs"] }))
    }
    fn plan_restore(&mut self, req: &RestoreRequest) -> Result<RestorePreview, BackendError> {
        self.calls.borrow_mut().planned.push(req.clone());
        Ok(self.preview.borrow().clone())
    }
    fn apply_restore(&mut self, req: &RestoreRequest) -> Result<Value, BackendError> {
        self.calls.borrow_mut().applied.push(req.clone());
        Ok(json!({ "ops_applied": self.preview.borrow().op_count }))
    }
    /// Taking drains, exactly as the daemon's counted delivery does.
    fn take_notices(&mut self, _repo: Option<&str>) -> Vec<Notice> {
        std::mem::take(&mut *self.notices.borrow_mut())
    }
    fn acknowledge_notices(&mut self, ids: &[String]) -> Result<(), BackendError> {
        self.calls
            .borrow_mut()
            .acknowledged
            .extend_from_slice(ids);
        self.notices.borrow_mut().retain(|n| !ids.contains(&n.id));
        Ok(())
    }
}

fn meta(elicitation: bool) -> Value {
    let mut caps = json!({});
    if elicitation {
        caps["elicitation"] = json!({});
    }
    json!({
        meta_keys::PROTOCOL_VERSION: PROTOCOL_VERSION,
        meta_keys::CLIENT_CAPABILITIES: caps,
        meta_keys::CLIENT_INFO: { "name": "test-agent", "version": "1.0" }
    })
}

fn call(tool: &str, args: Value, elicitation: bool) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": args, "_meta": meta(elicitation) }
    })
}

/// A retry carrying the approval answer.
fn retry(tool: &str, args: Value, state: &str, confirm: bool) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": args,
            "requestState": state,
            "inputResponses": {
                "confirm_restore": {
                    "action": "accept",
                    "content": { "confirm": confirm }
                }
            },
            "_meta": meta(true)
        }
    })
}

fn server() -> (Server<Fake>, Fake) {
    let fake = Fake::new();
    (Server::new(fake.clone()), fake)
}

// ---------------------------------------------------------------------------
// protocol conformance
// ---------------------------------------------------------------------------

#[test]
fn discover_works_without_a_declared_version() {
    // A client probing to learn what we speak cannot be expected to already know.
    let (mut s, _) = server();
    let r = s
        .handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover" }))
        .unwrap();

    assert_eq!(r["result"]["supportedVersions"][0], PROTOCOL_VERSION);
    assert_eq!(r["result"]["serverInfo"]["name"], "engram");
    assert_eq!(r["result"]["resultType"], "complete");
    assert!(r["result"]["capabilities"]["tools"].is_object());
}

#[test]
fn an_unsupported_version_is_rejected_with_the_versions_we_do_support() {
    let (mut s, _) = server();
    let r = s
        .handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list",
            "params": { "_meta": { meta_keys::PROTOCOL_VERSION: "2025-06-18" } }
        }))
        .unwrap();

    assert_eq!(r["error"]["code"], codes::UNSUPPORTED_PROTOCOL_VERSION);
    assert_eq!(r["error"]["data"]["supportedVersions"][0], PROTOCOL_VERSION);
}

#[test]
fn a_request_with_no_version_is_rejected() {
    // There is no handshake, so an absent version is not "the current one by default".
    let (mut s, _) = server();
    let r = s
        .handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .unwrap();
    assert_eq!(r["error"]["code"], codes::UNSUPPORTED_PROTOCOL_VERSION);
}

#[test]
fn initialize_gets_an_actionable_refusal() {
    // A legacy client has no fall-forward mechanism, so this message may be the only
    // diagnostic its user ever sees.
    let (mut s, _) = server();
    let r = s
        .handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }))
        .unwrap();

    let msg = r["error"]["message"].as_str().unwrap();
    assert!(msg.contains(PROTOCOL_VERSION), "{msg}");
    assert!(msg.contains("Upgrade"), "must say what to do: {msg}");
    assert_eq!(r["error"]["data"]["supportedVersions"][0], PROTOCOL_VERSION);
}

#[test]
fn tools_list_carries_the_required_cache_fields() {
    let (mut s, _) = server();
    let r = s
        .handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list",
            "params": { "_meta": meta(true) }
        }))
        .unwrap();

    assert!(
        r["result"]["ttlMs"].is_number(),
        "CacheableResult requires ttlMs"
    );
    assert_eq!(
        r["result"]["cacheScope"], "private",
        "a tool list naming local repositories must not be cached by a shared intermediary"
    );
    assert!(r["result"]["tools"].as_array().unwrap().len() >= 7);
}

#[test]
fn an_unknown_method_is_a_method_not_found() {
    let (mut s, _) = server();
    let r = s
        .handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "resources/read",
            "params": { "_meta": meta(true) }
        }))
        .unwrap();
    assert_eq!(r["error"]["code"], codes::METHOD_NOT_FOUND);
}

#[test]
fn missing_arguments_are_reported_by_name() {
    let (mut s, _) = server();
    let r = s
        .handle(&call("engram_intent_begin", json!({}), true))
        .unwrap();
    assert_eq!(r["error"]["code"], codes::INVALID_PARAMS);
    assert!(r["error"]["message"].as_str().unwrap().contains("title"));
}

// ---------------------------------------------------------------------------
// the read-only tools
// ---------------------------------------------------------------------------

#[test]
fn intent_begin_returns_a_handle_and_a_restore_point() {
    let (mut s, _) = server();
    let r = s
        .handle(&call(
            "engram_intent_begin",
            json!({ "title": "add rate limiting", "body": "token bucket, 100/min" }),
            true,
        ))
        .unwrap();

    let sc = &r["result"]["structuredContent"];
    assert_eq!(sc["intent_id"], "01JINTENT");
    assert_eq!(
        sc["before_snapshot_id"], "01JBEFORE",
        "declaring an intent must establish the point to restore back to"
    );
    assert_eq!(r["result"]["isError"], false);
    // Text content too, since not every client renders structured output.
    assert!(
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("01JINTENT")
    );
}

#[test]
fn the_plan_tool_never_applies_anything() {
    let (mut s, fake) = server();
    let r = s
        .handle(&call(
            "engram_restore_plan",
            json!({ "id": "01JSNAP" }),
            true,
        ))
        .unwrap();

    assert_eq!(
        r["result"]["resultType"], "complete",
        "no approval needed to look"
    );
    assert_eq!(r["result"]["structuredContent"]["applied"], false);
    assert_eq!(r["result"]["structuredContent"]["op_count"], 3);
    assert_eq!(fake.applied_count(), 0, "previewing must not restore");
}

// ---------------------------------------------------------------------------
// the approval gate
// ---------------------------------------------------------------------------

#[test]
fn restore_asks_a_human_before_doing_anything() {
    let (mut s, fake) = server();
    let r = s
        .handle(&call("engram_restore", json!({ "id": "01JSNAP" }), true))
        .unwrap();

    assert_eq!(r["result"]["resultType"], "input_required");
    let elicit = &r["result"]["inputRequests"]["confirm_restore"];
    assert_eq!(elicit["method"], "elicitation/create");
    assert!(r["result"]["requestState"].as_str().unwrap().len() == 64);
    assert_eq!(
        fake.applied_count(),
        0,
        "nothing may be applied before a human answers"
    );

    // The human is told what actually matters about the operation.
    let message = elicit["params"]["message"].as_str().unwrap();
    assert!(message.contains("3 file"), "{message}");
    assert!(message.contains("01JSNAP"), "{message}");
    assert!(message.contains("undoable"), "{message}");
    assert!(
        message.contains("branch") && message.contains("not touched"),
        "the user needs to know git state is safe: {message}"
    );
}

#[test]
fn an_approved_restore_proceeds() {
    let (mut s, fake) = server();
    let args = json!({ "id": "01JSNAP" });

    let first = s
        .handle(&call("engram_restore", args.clone(), true))
        .unwrap();
    let state = first["result"]["requestState"].as_str().unwrap().to_owned();

    let second = s
        .handle(&retry("engram_restore", args, &state, true))
        .unwrap();

    assert_eq!(second["result"]["resultType"], "complete");
    assert_eq!(second["result"]["structuredContent"]["applied"], true);
    assert_eq!(second["result"]["structuredContent"]["ops_applied"], 3);
    assert_eq!(fake.applied_count(), 1);
}

#[test]
fn a_declined_restore_does_not_proceed() {
    let (mut s, fake) = server();
    let args = json!({ "id": "01JSNAP" });
    let first = s
        .handle(&call("engram_restore", args.clone(), true))
        .unwrap();
    let state = first["result"]["requestState"].as_str().unwrap().to_owned();

    let second = s
        .handle(&retry("engram_restore", args, &state, false))
        .unwrap();

    assert_eq!(second["result"]["structuredContent"]["applied"], false);
    assert!(
        second["result"]["structuredContent"]["reason"]
            .as_str()
            .unwrap()
            .contains("declined")
    );
    assert_eq!(fake.applied_count(), 0);
}

#[test]
fn an_agent_cannot_skip_the_prompt_by_inventing_a_token() {
    let (mut s, fake) = server();
    for forged in [
        "0000000000000000000000000000000000000000000000000000000000000000",
        "approved",
        "",
        "true",
    ] {
        let r = s
            .handle(&retry(
                "engram_restore",
                json!({ "id": "01JSNAP" }),
                forged,
                true,
            ))
            .unwrap();
        assert_eq!(
            r["error"]["code"],
            codes::RESTORE_REFUSED,
            "token {forged:?} was honoured"
        );
    }
    assert_eq!(fake.applied_count(), 0);
}

#[test]
fn an_approval_cannot_be_replayed() {
    let (mut s, fake) = server();
    let args = json!({ "id": "01JSNAP" });
    let first = s
        .handle(&call("engram_restore", args.clone(), true))
        .unwrap();
    let state = first["result"]["requestState"].as_str().unwrap().to_owned();

    s.handle(&retry("engram_restore", args.clone(), &state, true))
        .unwrap();
    assert_eq!(fake.applied_count(), 1);

    let replay = s
        .handle(&retry("engram_restore", args, &state, true))
        .unwrap();
    assert_eq!(replay["error"]["code"], codes::RESTORE_REFUSED);
    assert_eq!(
        fake.applied_count(),
        1,
        "one approval must authorise exactly one restore"
    );
}

#[test]
fn an_approval_for_one_restore_does_not_authorise_a_different_one() {
    // The escalation to prevent: get a human to approve a one-file restore, then redeem that
    // approval against a plan that rewrites the whole worktree.
    let (mut s, fake) = server();

    let first = s
        .handle(&call(
            "engram_restore",
            json!({ "id": "01JSNAP", "paths": ["src/a.rs"] }),
            true,
        ))
        .unwrap();
    let state = first["result"]["requestState"].as_str().unwrap().to_owned();

    // The plan the backend would now produce is far bigger than the one approved.
    *fake.preview.borrow_mut() = RestorePreview {
        target_snapshot: "01JSNAP".into(),
        op_count: 400,
        paths: (0..400).map(|i| format!("src/f{i}.rs")).collect(),
        summary: "400 write".into(),
        filtered_out: 0,
        omissions: vec![],
        coupled: vec![],
    };

    let second = s
        .handle(&retry(
            "engram_restore",
            json!({ "id": "01JSNAP" }),
            &state,
            true,
        ))
        .unwrap();

    assert_eq!(
        second["result"]["resultType"], "input_required",
        "a changed plan must be re-approved, not applied"
    );
    assert_eq!(fake.applied_count(), 0);
    let message = second["result"]["inputRequests"]["confirm_restore"]["params"]["message"]
        .as_str()
        .unwrap();
    assert!(
        message.contains("moved on"),
        "the user should be told why they are being asked again: {message}"
    );
    assert!(message.contains("400 file"), "{message}");
}

#[test]
fn a_cancelled_or_malformed_answer_never_reads_as_approval() {
    let (mut s, fake) = server();
    let args = json!({ "id": "01JSNAP" });

    for responses in [
        json!({ "confirm_restore": { "action": "cancel" } }),
        json!({ "confirm_restore": { "action": "decline", "content": { "confirm": true } } }),
        json!({ "confirm_restore": { "action": "accept" } }),
        json!({ "confirm_restore": { "action": "accept", "content": {} } }),
        json!({ "confirm_restore": { "action": "accept", "content": { "confirm": "yes" } } }),
        json!({ "wrong_key": { "action": "accept", "content": { "confirm": true } } }),
        json!({}),
    ] {
        let first = s
            .handle(&call("engram_restore", args.clone(), true))
            .unwrap();
        let state = first["result"]["requestState"].as_str().unwrap().to_owned();

        let r = s
            .handle(&json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": {
                    "name": "engram_restore",
                    "arguments": args.clone(),
                    "requestState": state,
                    "inputResponses": responses,
                    "_meta": meta(true)
                }
            }))
            .unwrap();

        assert_eq!(
            r["result"]["structuredContent"]["applied"], false,
            "ambiguous answer {responses} was treated as approval"
        );
    }
    assert_eq!(fake.applied_count(), 0);
}

#[test]
fn a_client_without_elicitation_is_refused_rather_than_obeyed() {
    // The specification forbids sending an inputRequests entry for a capability the client did
    // not declare. There is then no way to ask, so the only safe answer is no.
    let (mut s, fake) = server();
    let r = s
        .handle(&call("engram_restore", json!({ "id": "01JSNAP" }), false))
        .unwrap();

    assert_eq!(
        r["error"]["code"],
        codes::MISSING_REQUIRED_CLIENT_CAPABILITY
    );
    assert_eq!(r["error"]["data"]["requiredCapability"], "elicitation");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("engram restore"),
        "must point the user at the manual route"
    );
    assert_eq!(fake.applied_count(), 0);
}

#[test]
fn a_no_op_restore_does_not_prompt() {
    // Asking a human to confirm a change that would change nothing trains them to click
    // through confirmations, which is how the gate stops working.
    let (mut s, fake) = server();
    *fake.preview.borrow_mut() = RestorePreview {
        target_snapshot: "01JSNAP".into(),
        op_count: 0,
        paths: vec![],
        summary: String::new(),
        filtered_out: 0,
        omissions: vec![],
        coupled: vec![],
    };

    let r = s
        .handle(&call("engram_restore", json!({ "id": "01JSNAP" }), true))
        .unwrap();

    assert_eq!(r["result"]["resultType"], "complete");
    assert_eq!(r["result"]["structuredContent"]["applied"], false);
    assert_eq!(fake.applied_count(), 0);
}

#[test]
fn omissions_are_surfaced_to_the_human_before_they_approve() {
    // Letting someone believe a restore was complete when a file was never captured is the
    // failure the design calls worse than refusing to capture it.
    let (mut s, fake) = server();
    *fake.preview.borrow_mut() = RestorePreview {
        target_snapshot: "01JSNAP".into(),
        op_count: 2,
        paths: vec!["src/a.rs".into(), "src/b.rs".into()],
        summary: "2 write".into(),
        filtered_out: 5,
        omissions: vec![".env.local".into()],
        coupled: vec![],
    };

    let r = s
        .handle(&call("engram_restore", json!({ "id": "01JSNAP" }), true))
        .unwrap();
    let message = r["result"]["inputRequests"]["confirm_restore"]["params"]["message"]
        .as_str()
        .unwrap();

    assert!(message.contains(".env.local"), "{message}");
    assert!(message.contains("cannot be restored"), "{message}");
    assert!(
        message.contains("5 other change"),
        "a partial restore must say what it leaves alone: {message}"
    );
}

#[test]
fn restore_arguments_reach_the_backend_intact() {
    let (mut s, fake) = server();
    let args = json!({
        "id": "01JINTENT",
        "before": true,
        "paths": ["src/auth.rs", "src/db.rs"],
        "repo": "/w/api"
    });
    let first = s
        .handle(&call("engram_restore", args.clone(), true))
        .unwrap();
    let state = first["result"]["requestState"].as_str().unwrap().to_owned();
    s.handle(&retry("engram_restore", args, &state, true))
        .unwrap();

    let applied = &fake.calls.borrow().applied[0];
    assert_eq!(applied.id, "01JINTENT");
    assert!(applied.before, "--before must not be silently dropped");
    assert_eq!(applied.paths, vec!["src/auth.rs", "src/db.rs"]);
    assert_eq!(applied.repo.as_deref(), Some("/w/api"));
}

#[test]
fn a_backend_refusal_surfaces_as_an_error_not_a_success() {
    struct Refusing;
    impl Backend for Refusing {
        fn intent_begin(
            &mut self,
            _t: &str,
            _b: Option<&str>,
            _r: Option<&str>,
        ) -> Result<Value, BackendError> {
            Err(BackendError::Refused("a rebase is in progress".into()))
        }
        fn intent_end(&mut self, _i: &str, _o: &str) -> Result<Value, BackendError> {
            unreachable!()
        }
        fn checkpoint(
            &mut self,
            _i: Option<&str>,
            _l: Option<&str>,
            _r: Option<&str>,
        ) -> Result<Value, BackendError> {
            unreachable!()
        }
        fn list_intents(
            &mut self,
            _l: Option<u32>,
            _c: Option<&str>,
            _r: Option<&str>,
        ) -> Result<Value, BackendError> {
            unreachable!()
        }
        fn diff(&mut self, _i: &str, _p: Option<&str>, _s: bool) -> Result<Value, BackendError> {
            unreachable!()
        }
        fn plan_restore(&mut self, _r: &RestoreRequest) -> Result<RestorePreview, BackendError> {
            unreachable!()
        }
        fn apply_restore(&mut self, _r: &RestoreRequest) -> Result<Value, BackendError> {
            unreachable!()
        }
    }

    let mut s = Server::new(Refusing);
    let r = s
        .handle(&call("engram_intent_begin", json!({ "title": "x" }), true))
        .unwrap();
    assert_eq!(r["error"]["code"], codes::RESTORE_REFUSED);
    assert!(r["error"]["message"].as_str().unwrap().contains("rebase"));
}

// ---------------------------------------------------------------------------
// Notices: closing the loop between a restore and the agent that caused it.
//
// The failure these guard against is concrete. A human runs `engram restore` to undo an
// agent's work; the agent is still mid-session and its context still asserts those edits
// exist. Without a channel back, it reads from memory, re-applies the change, and Engram
// ends up fighting the agent whose damage it was undoing. MCP 2026-07-28 has no
// server-initiated messages, so the agent's *next* tool call is the only way through.
// ---------------------------------------------------------------------------

#[test]
fn a_restore_the_agent_did_not_make_is_reported_on_its_next_call() {
    let (mut s, fake) = server();
    fake.pending_notice("01JNOTICE", "The user restored files in this repository.");

    // Any tool will do; agents call these constantly, which is the point.
    let r = s
        .handle(&call("engram_list_intents", json!({}), true))
        .unwrap();

    let sc = &r["result"]["structuredContent"];
    assert_eq!(
        sc["engram_notices"][0]["id"], "01JNOTICE",
        "the structured form must carry the notice for clients that parse"
    );
    assert_eq!(sc["engram_notices"][0]["kind"], "restore");
    // The result the agent asked for is still there; a notice augments, never replaces.
    assert!(sc.get("intents").is_some());
    assert_eq!(r["result"]["isError"], false);
}

#[test]
fn the_notice_comes_before_the_answer_in_the_text_block() {
    // Models read `content` top-down. A warning that its picture of the filesystem is stale
    // is worth more than the result it was waiting for, so it goes first — this is the whole
    // mechanism, not a presentation detail.
    let (mut s, fake) = server();
    fake.pending_notice("01JNOTICE", "The user restored files in this repository.");

    let r = s
        .handle(&call("engram_diff", json!({ "id": "01JSNAP" }), true))
        .unwrap();
    let text = r["result"]["content"][0]["text"].as_str().unwrap();

    let notice_at = text.find("The user restored files").expect("notice in text");
    let answer_at = text.find("01JSNAP").expect("the answer in text");
    assert!(
        notice_at < answer_at,
        "the notice must precede the result:\n{text}"
    );
    assert!(
        text.contains("engram_ack_notices"),
        "the agent has to be told how to stop the repetition:\n{text}"
    );
}

#[test]
fn a_notice_names_the_files_the_agent_must_stop_trusting() {
    let (mut s, fake) = server();
    fake.pending_notice("01JNOTICE", "reverted");

    let r = s
        .handle(&call("engram_checkpoint", json!({}), true))
        .unwrap();
    let detail = &r["result"]["structuredContent"]["engram_notices"][0]["detail"];
    assert_eq!(
        detail["paths"][0], "src/a.rs",
        "\"something changed\" is not actionable; the agent needs to know which files"
    );
}

#[test]
fn acknowledging_stops_the_repetition() {
    let (mut s, fake) = server();
    fake.pending_notice("01JNOTICE", "reverted");

    let first = s
        .handle(&call("engram_list_intents", json!({}), true))
        .unwrap();
    assert!(first["result"]["structuredContent"]["engram_notices"].is_array());

    let ack = s
        .handle(&call(
            "engram_ack_notices",
            json!({ "ids": ["01JNOTICE"] }),
            true,
        ))
        .unwrap();
    assert_eq!(ack["result"]["structuredContent"]["acknowledged"], 1);
    assert_eq!(fake.calls.borrow().acknowledged, vec!["01JNOTICE"]);

    let after = s
        .handle(&call("engram_list_intents", json!({}), true))
        .unwrap();
    assert!(
        after["result"]["structuredContent"]
            .get("engram_notices")
            .is_none(),
        "an acknowledged notice must not keep riding along"
    );
}

#[test]
fn acknowledging_does_not_hand_back_the_notices_it_retired() {
    // Attaching notices to the acknowledgement response would be a loop: the agent acks,
    // gets the same notice back, and can never reach a clean state.
    let (mut s, fake) = server();
    fake.pending_notice("01JNOTICE", "reverted");

    let r = s
        .handle(&call(
            "engram_ack_notices",
            json!({ "ids": ["01JNOTICE"] }),
            true,
        ))
        .unwrap();
    assert!(
        r["result"]["structuredContent"]
            .get("engram_notices")
            .is_none()
    );
}

#[test]
fn a_clean_repository_adds_nothing_to_a_result() {
    // The common case by far. A field that is always present teaches agents to skip it, so
    // it must be absent when there is nothing to say.
    let (mut s, _) = server();
    let r = s
        .handle(&call("engram_list_intents", json!({}), true))
        .unwrap();
    assert!(
        r["result"]["structuredContent"]
            .get("engram_notices")
            .is_none()
    );
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("[engram]"), "no banner when nothing happened");
}

#[test]
fn several_notices_are_all_delivered_together() {
    let (mut s, fake) = server();
    fake.pending_notice("01JA", "first restore");
    fake.pending_notice("01JB", "then an undo");

    let r = s
        .handle(&call("engram_list_intents", json!({}), true))
        .unwrap();
    let notices = r["result"]["structuredContent"]["engram_notices"]
        .as_array()
        .unwrap();
    assert_eq!(notices.len(), 2);
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.find("first restore").unwrap() < text.find("then an undo").unwrap(),
        "order has to be chronological or the agent reconstructs the wrong story"
    );
}

#[test]
fn a_notice_does_not_make_a_failed_call_look_successful() {
    // A notice is news about the filesystem, not a result. Attaching one to an error would
    // give the agent a payload to parse on a call that did not happen.
    let (mut s, fake) = server();
    fake.pending_notice("01JNOTICE", "reverted");

    let r = s
        .handle(&call("engram_intent_end", json!({ "outcome": "success" }), true))
        .unwrap();
    assert_eq!(r["error"]["code"], codes::INVALID_PARAMS);
    assert!(r.get("result").is_none());
}

// ---------------------------------------------------------------------------
// Blast radius on the approval prompt.
//
// A path-scoped restore leaves everything outside the scope alone, which is what makes it
// safe — and also means a tightly coupled file outside the scope ends up disagreeing with what
// was just reverted. A human deciding whether to approve needs that before they answer, not
// after.
// ---------------------------------------------------------------------------

#[test]
fn coupled_files_left_behind_are_named_on_the_approval_prompt() {
    let (mut s, fake) = server();
    *fake.preview.borrow_mut() = RestorePreview {
        target_snapshot: "01JSNAP".into(),
        op_count: 2,
        paths: vec!["src/auth.rs".into(), "src/session.rs".into()],
        summary: "2 write".into(),
        filtered_out: 0,
        omissions: vec![],
        coupled: vec![
            ("src/token.rs".into(), "high".into()),
            ("src/middleware.rs".into(), "medium".into()),
        ],
    };

    let r = s
        .handle(&call("engram_restore", json!({ "id": "01JSNAP" }), true))
        .unwrap();
    let message = r["result"]["inputRequests"]["confirm_restore"]["params"]["message"]
        .as_str()
        .unwrap();

    assert!(
        message.contains("src/token.rs") && message.contains("src/middleware.rs"),
        "a user cannot give informed consent to a partial restore without knowing what is \
         being left behind:\n{message}"
    );
    assert!(
        message.contains("left as they are"),
        "the wording has to say these files are *not* being restored:\n{message}"
    );
}

#[test]
fn the_preview_labels_coupling_as_co_change_rather_than_dependency() {
    // Engram parses no code. An agent that reads this as an import graph will draw conclusions
    // the data cannot support, so the basis is stated in the payload itself.
    let (mut s, fake) = server();
    *fake.preview.borrow_mut() = RestorePreview {
        target_snapshot: "01JSNAP".into(),
        op_count: 1,
        paths: vec!["src/a.rs".into()],
        summary: "1 write".into(),
        filtered_out: 0,
        omissions: vec![],
        coupled: vec![("src/b.rs".into(), "high".into())],
    };

    let r = s
        .handle(&call(
            "engram_restore_plan",
            json!({ "id": "01JSNAP" }),
            true,
        ))
        .unwrap();
    let left = &r["result"]["structuredContent"]["coupled_left_behind"][0];
    assert_eq!(left["path"], "src/b.rs");
    assert_eq!(left["risk"], "high");
    assert_eq!(
        left["basis"], "co-change",
        "the field has to carry its own epistemic status, or it reads as a call graph"
    );
}

#[test]
fn a_restore_with_nothing_coupled_does_not_mention_coupling() {
    // The common case. A prompt that always carries the same clause is a prompt people stop
    // reading, and this one sits in front of a data-affecting operation.
    let (mut s, _) = server();
    let r = s
        .handle(&call("engram_restore", json!({ "id": "01JSNAP" }), true))
        .unwrap();
    let message = r["result"]["inputRequests"]["confirm_restore"]["params"]["message"]
        .as_str()
        .unwrap();
    assert!(!message.contains("usually change with"), "{message}");
}
