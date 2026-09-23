//! The MCP server as a client sees it: JSON in, JSON out.
//!
//! The approval gate gets the most attention, and deliberately from an adversarial angle. The
//! threat is not a buggy client, it is an agent that would rather not be asked — so the tests
//! try to skip the prompt, forge a token, reuse one, and change the plan underneath an
//! approval that was already granted.

use std::cell::RefCell;
use std::rc::Rc;

use engram_intent::mcp::protocol::{codes, meta_keys};
use engram_intent::mcp::server::{Backend, BackendError, RestorePreview, RestoreRequest};
use engram_intent::mcp::{PROTOCOL_VERSION, Server};
use serde_json::{Value, json};

/// Records what the backend was asked to do, so tests can assert on side effects rather than
/// only on responses. "Did it apply the restore" is the question that matters.
#[derive(Debug, Default)]
struct Calls {
    applied: Vec<RestoreRequest>,
    planned: Vec<RestoreRequest>,
}

#[derive(Clone)]
struct Fake {
    calls: Rc<RefCell<Calls>>,
    preview: Rc<RefCell<RestorePreview>>,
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
            })),
        }
    }
    fn applied_count(&self) -> usize {
        self.calls.borrow().applied.len()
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
