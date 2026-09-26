//! The tool catalogue.
//!
//! Two conventions the revision requires and that are easy to get wrong:
//!
//! - **Deterministic order.** `tools/list` must return tools in a stable order so clients can
//!   cache the response and so an LLM's prompt cache keeps hitting. A `HashMap` iteration
//!   order would silently break both, so the catalogue is a slice.
//! - **Cross-call state is a server-minted handle passed as an ordinary tool argument.** With
//!   sessions gone, `engram_intent_begin` returns an `intent_id` that the agent passes back;
//!   the server cannot infer "the current intent" from the connection because there is no
//!   connection state to infer it from.

use serde_json::{Value, json};

pub struct Tool {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    /// True when invoking this can modify the user's working tree.
    pub mutating: bool,
    pub schema: fn() -> Value,
}

/// Every tool, in a fixed order.
pub const TOOLS: &[Tool] = &[
    Tool {
        name: "engram_intent_begin",
        title: "Declare an intent",
        description: "\
Declare what you are about to do, before you start editing. Returns an intent_id to pass to \
later calls. Also captures a snapshot of the working tree as it is right now, which becomes \
the restore point for `engram restore --before`. Call this at the start of a task.",
        mutating: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "One line describing the goal, e.g. 'add rate limiting to the public API'.",
                        "maxLength": 500
                    },
                    "body": {
                        "type": "string",
                        "description": "Optional fuller description. Note that prompt text is stored locally and is not published by default.",
                        "maxLength": 10000
                    },
                    "repo": {
                        "type": "string",
                        "description": "Absolute path inside the repository. Defaults to the working directory."
                    }
                },
                "required": ["title"],
                "additionalProperties": false
            })
        },
    },
    Tool {
        name: "engram_intent_end",
        title: "Close an intent",
        description: "\
Mark an intent finished and record how it went. Call this when the task is done or abandoned, \
so the timeline shows a boundary rather than an intent that never closed.",
        mutating: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "intent_id": { "type": "string", "description": "From engram_intent_begin." },
                    "outcome": {
                        "type": "string",
                        "enum": ["success", "failure", "partial", "unknown"]
                    }
                },
                "required": ["intent_id", "outcome"],
                "additionalProperties": false
            })
        },
    },
    Tool {
        name: "engram_checkpoint",
        title: "Snapshot now",
        description: "\
Capture the working tree immediately, without waiting for edits to settle. Useful before \
attempting something risky. Does not touch HEAD, your branch, or the index.",
        mutating: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "intent_id": { "type": "string", "description": "Attributes the snapshot to an intent." },
                    "label": { "type": "string", "maxLength": 200 },
                    "repo": { "type": "string" }
                },
                "additionalProperties": false
            })
        },
    },
    Tool {
        name: "engram_list_intents",
        title: "List recent intents",
        description: "\
Recent intents, newest first, with the files each touched. Use this to find a restore point.",
        mutating: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 20 },
                    "cursor": { "type": "string", "description": "From a previous response's next_cursor." },
                    "repo": { "type": "string" }
                },
                "additionalProperties": false
            })
        },
    },
    Tool {
        name: "engram_diff",
        title: "Show what changed",
        description: "What an intent or snapshot changed. Read-only.",
        mutating: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "An intent_id or snapshot_id." },
                    "path": { "type": "string", "description": "Restrict to one path." },
                    "stat": { "type": "boolean", "default": false, "description": "Summary only." }
                },
                "required": ["id"],
                "additionalProperties": false
            })
        },
    },
    Tool {
        name: "engram_ack_notices",
        title: "Acknowledge an Engram notice",
        description: "\
Confirm you have read a notice that arrived with an earlier result. Engram attaches a notice \
when the user restored, undid or redid files behind your back, and repeats it on every \
response until you acknowledge it — so call this once you have re-read the affected files. \
Acknowledging does not change anything on disk.",
        mutating: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "The ids from engram_notices in an earlier result."
                    },
                    "repo": { "type": "string" }
                },
                "required": ["ids"],
                "additionalProperties": false
            })
        },
    },
    Tool {
        name: "engram_restore_plan",
        title: "Preview a restore",
        description: "\
Show exactly what a restore would change, without changing anything. Always safe to call. \
Prefer this before engram_restore so you can tell the user what would happen.",
        mutating: false,
        schema: || restore_schema(),
    },
    Tool {
        name: "engram_restore",
        title: "Restore the working tree (requires human approval)",
        description: "\
Rewrite the working tree to a snapshot. **A human must approve this**: the call returns a \
confirmation request first, and only proceeds once the user accepts. Never touches HEAD, your \
branch, or the index, and is itself undoable. If you only want to see what would change, use \
engram_restore_plan instead.",
        mutating: true,
        schema: || restore_schema(),
    },
];

fn restore_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {
                "type": "string",
                "description": "A snapshot_id, or an intent_id together with before=true."
            },
            "before": {
                "type": "boolean",
                "default": false,
                "description": "Target the state before this intent began, rather than after it."
            },
            "paths": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Restore only these paths. Everything else is left alone."
            },
            "repo": { "type": "string" }
        },
        "required": ["id"],
        "additionalProperties": false
    })
}

#[must_use]
pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == name)
}

/// The `tools/list` payload.
#[must_use]
pub fn catalogue() -> Value {
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "title": t.title,
                "description": t.description,
                "inputSchema": (t.schema)(),
                "annotations": {
                    "readOnlyHint": !t.mutating,
                    "destructiveHint": t.mutating,
                    "idempotentHint": !t.mutating
                }
            })
        })
        .collect();
    json!({ "tools": tools })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        catalogue()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn the_catalogue_order_is_stable() {
        // Required by the revision so clients can cache and so prompt caches keep hitting.
        let first = names();
        for _ in 0..20 {
            assert_eq!(first, names());
        }
    }

    #[test]
    fn exactly_one_tool_can_modify_the_working_tree() {
        let mutating: Vec<&str> = TOOLS
            .iter()
            .filter(|t| t.mutating)
            .map(|t| t.name)
            .collect();
        assert_eq!(
            mutating,
            vec!["engram_restore"],
            "every new mutating tool needs its own approval gate; keep this list at one"
        );
    }

    #[test]
    fn acknowledging_a_notice_is_not_a_working_tree_change() {
        // `mutating` means "can rewrite the user's files", which is what drives the approval
        // gate and the destructive annotation. Acknowledging writes one column in Engram's
        // own index and touches nothing in the repository, so marking it mutating would put
        // a human confirmation in front of an operation with nothing to confirm — and train
        // people to click through the one that matters.
        let tool = find("engram_ack_notices").expect("the tool must be registered");
        assert!(!tool.mutating);
        assert!(
            tool.description.contains("does not change anything on disk"),
            "the description has to say so, because the name does not"
        );
    }

    #[test]
    fn the_read_only_preview_is_separate_from_the_mutating_restore() {
        // Conflating them would either gate the safe operation or, far worse, suggest the
        // unsafe one was gated when it was not.
        assert!(!find("engram_restore_plan").unwrap().mutating);
        assert!(find("engram_restore").unwrap().mutating);
    }

    #[test]
    fn annotations_match_the_mutating_flag() {
        for tool in catalogue()["tools"].as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let read_only = tool["annotations"]["readOnlyHint"].as_bool().unwrap();
            let destructive = tool["annotations"]["destructiveHint"].as_bool().unwrap();
            assert_ne!(
                read_only, destructive,
                "{name} annotations contradict each other"
            );
            assert_eq!(read_only, !find(name).unwrap().mutating);
        }
    }

    #[test]
    fn every_schema_is_a_closed_object() {
        // additionalProperties: false, so a typo in an argument name is an error the agent can
        // see rather than an argument silently ignored.
        for t in TOOLS {
            let s = (t.schema)();
            assert_eq!(s["type"], "object", "{}", t.name);
            assert_eq!(
                s["additionalProperties"], false,
                "{} must reject unknown arguments",
                t.name
            );
        }
    }

    #[test]
    fn tool_names_are_unique_and_prefixed() {
        let names: std::collections::BTreeSet<&str> = TOOLS.iter().map(|t| t.name).collect();
        assert_eq!(names.len(), TOOLS.len(), "duplicate tool name");
        for t in TOOLS {
            assert!(
                t.name.starts_with("engram_"),
                "{} is not namespaced",
                t.name
            );
        }
    }

    #[test]
    fn intent_begin_returns_a_handle_that_later_tools_accept() {
        // Sessions are gone, so cross-call state has to travel as an ordinary argument.
        let begin = (find("engram_intent_begin").unwrap().schema)();
        assert!(begin["properties"]["title"].is_object());

        for consumer in ["engram_intent_end", "engram_checkpoint"] {
            let s = (find(consumer).unwrap().schema)();
            assert!(
                s["properties"]["intent_id"].is_object(),
                "{consumer} must accept the handle that intent_begin minted"
            );
        }
    }

    #[test]
    fn the_restore_description_tells_the_agent_approval_is_required() {
        // The description is the only place an agent learns this before calling, so it
        // decides whether the agent sets the user's expectations correctly.
        let d = find("engram_restore").unwrap().description;
        assert!(d.contains("human must approve"), "{d}");
        assert!(
            d.contains("engram_restore_plan"),
            "must point at the safe alternative"
        );
        assert!(d.contains("undoable"));
    }
}
