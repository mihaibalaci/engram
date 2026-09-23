//! JSON-RPC envelope and the 2026-07-28 metadata conventions.
//!
//! Revision 2026-07-28 removed sessions and the `initialize` handshake, so there is no
//! connection state to model: every request independently declares its protocol version,
//! client identity and capabilities in `_meta`, and the server accepts or rejects it on its
//! own terms. That is why this module is small — the protocol got simpler, not harder.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The only revision this server speaks.
pub const PROTOCOL_VERSION: &str = "2026-07-28";

pub const SERVER_NAME: &str = "engram";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// `_meta` keys defined by the specification.
pub mod meta_keys {
    pub const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
    pub const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
    pub const CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
    pub const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
    pub const LOG_LEVEL: &str = "io.modelcontextprotocol/logLevel";
}

/// JSON-RPC and MCP error codes.
///
/// The revision partitioned the server-error range: `-32000..=-32019` stays
/// implementation-defined, `-32020..=-32099` is reserved for the specification. The three
/// MCP codes below were renumbered into that reserved block, so using the older values
/// would now collide with somebody else's implementation-defined code.
pub mod codes {
    pub const PARSE_ERROR: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;

    pub const HEADER_MISMATCH: i32 = -32020;
    pub const MISSING_REQUIRED_CLIENT_CAPABILITY: i32 = -32021;
    pub const UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;

    /// Implementation-defined: an agent asked to rewrite the working tree and the operation
    /// was refused. Inside `-32000..=-32019`, which is the range left to implementations.
    pub const RESTORE_REFUSED: i32 = -32010;
}

/// Every result carries this. Clients reading an older server that omits it must treat the
/// result as `complete`, which is why the field is required rather than optional here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultType {
    Complete,
    InputRequired,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Request {
    #[allow(dead_code)]
    pub jsonrpc: Option<String>,
    /// Absent for notifications, which get no response.
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl Request {
    #[must_use]
    pub fn is_notification(&self) -> bool {
        self.id.is_none()
    }

    fn meta(&self) -> &Value {
        self.params.get("_meta").unwrap_or(&Value::Null)
    }

    /// Protocol version this request declares.
    #[must_use]
    pub fn protocol_version(&self) -> Option<&str> {
        self.meta()
            .get(meta_keys::PROTOCOL_VERSION)
            .and_then(Value::as_str)
    }

    /// Client identity, for logs and the journal's `actor_detail`.
    #[must_use]
    pub fn client_info(&self) -> Option<ClientInfo> {
        self.meta()
            .get(meta_keys::CLIENT_INFO)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// Whether the client declared support for a capability.
    ///
    /// Load-bearing for the restore gate: the specification forbids sending an
    /// `inputRequests` entry the client has not declared support for, so a client without
    /// elicitation cannot be asked to confirm anything and the restore must be refused
    /// outright rather than silently performed.
    #[must_use]
    pub fn client_supports(&self, capability: &str) -> bool {
        self.meta()
            .get(meta_keys::CLIENT_CAPABILITIES)
            .and_then(|c| c.get(capability))
            .is_some_and(|v| !v.is_null())
    }

    #[must_use]
    pub fn param(&self, name: &str) -> Option<&Value> {
        self.params.get(name)
    }

    /// Tool arguments, for `tools/call`.
    #[must_use]
    pub fn arguments(&self) -> &Value {
        self.params.get("arguments").unwrap_or(&Value::Null)
    }

    #[must_use]
    pub fn tool_name(&self) -> Option<&str> {
        self.params.get("name").and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientInfo {
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
}

/// Server identity, echoed in every result's `_meta`.
#[must_use]
pub fn server_info() -> Value {
    json!({ "name": SERVER_NAME, "version": SERVER_VERSION })
}

/// A successful response, with `resultType` and server identity attached.
#[must_use]
pub fn ok_response(id: &Value, mut result: Value, result_type: ResultType) -> Value {
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "resultType".into(),
            serde_json::to_value(result_type).expect("enum serializes"),
        );
        let meta = obj.entry("_meta").or_insert_with(|| json!({}));
        if let Some(m) = meta.as_object_mut() {
            m.insert(meta_keys::SERVER_INFO.into(), server_info());
        }
    }
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

#[must_use]
pub fn error_response(
    id: &Value,
    code: i32,
    message: impl Into<String>,
    data: Option<Value>,
) -> Value {
    let mut err = json!({ "code": code, "message": message.into() });
    if let Some(data) = data
        && let Some(o) = err.as_object_mut()
    {
        o.insert("data".into(), data);
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": err })
}

/// `UnsupportedProtocolVersionError`, naming what we do speak.
///
/// The client is expected to retry with a mutually supported version, so the list is not
/// decoration — omitting it leaves the client with nothing to act on.
#[must_use]
pub fn unsupported_version(id: &Value, requested: Option<&str>) -> Value {
    error_response(
        id,
        codes::UNSUPPORTED_PROTOCOL_VERSION,
        match requested {
            Some(v) => format!("unsupported protocol version {v}"),
            None => "request did not declare a protocol version".to_owned(),
        },
        Some(json!({ "supportedVersions": [PROTOCOL_VERSION] })),
    )
}

/// Freshness hints required on every list result by the `CacheableResult` interface.
///
/// `private` because a tool list is per-installation: it names this machine's repositories
/// and must not be cached by any shared intermediary.
#[must_use]
pub fn cache_fields(ttl_ms: u64) -> (String, Value) {
    (
        "cacheScope".to_owned(),
        json!({ "ttlMs": ttl_ms, "scope": "private" }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(params: Value) -> Request {
        serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params
        }))
        .unwrap()
    }

    #[test]
    fn reads_protocol_version_from_meta() {
        let r = req(json!({ "_meta": { meta_keys::PROTOCOL_VERSION: "2026-07-28" }}));
        assert_eq!(r.protocol_version(), Some("2026-07-28"));

        // No handshake means a request with no version is simply un-versioned, and must be
        // rejected rather than assumed to be current.
        assert_eq!(req(json!({})).protocol_version(), None);
    }

    #[test]
    fn detects_declared_capabilities() {
        let r = req(json!({
            "_meta": { meta_keys::CLIENT_CAPABILITIES: { "elicitation": {} } }
        }));
        assert!(r.client_supports("elicitation"));
        assert!(!r.client_supports("sampling"));
        assert!(!req(json!({})).client_supports("elicitation"));
    }

    #[test]
    fn a_null_capability_does_not_count_as_declared() {
        let r = req(json!({
            "_meta": { meta_keys::CLIENT_CAPABILITIES: { "elicitation": null } }
        }));
        assert!(
            !r.client_supports("elicitation"),
            "declaring a capability as null must not enable it: the restore gate depends on \
             this being an affirmative signal"
        );
    }

    #[test]
    fn responses_carry_result_type_and_server_identity() {
        let r = ok_response(&json!(7), json!({ "content": [] }), ResultType::Complete);
        assert_eq!(r["result"]["resultType"], "complete");
        assert_eq!(
            r["result"]["_meta"][meta_keys::SERVER_INFO]["name"],
            "engram"
        );
        assert_eq!(r["id"], 7);
        assert_eq!(r["jsonrpc"], "2.0");
    }

    #[test]
    fn input_required_results_are_labelled_as_such() {
        let r = ok_response(
            &json!(1),
            json!({ "requestState": "abc" }),
            ResultType::InputRequired,
        );
        assert_eq!(r["result"]["resultType"], "input_required");
    }

    #[test]
    fn the_version_error_tells_the_client_what_to_retry_with() {
        let e = unsupported_version(&json!(1), Some("2024-11-05"));
        assert_eq!(e["error"]["code"], codes::UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(e["error"]["data"]["supportedVersions"][0], PROTOCOL_VERSION);
        assert!(
            e["error"]["message"]
                .as_str()
                .unwrap()
                .contains("2024-11-05")
        );
    }

    #[test]
    fn mcp_error_codes_sit_in_the_reserved_specification_range() {
        for code in [
            codes::HEADER_MISMATCH,
            codes::MISSING_REQUIRED_CLIENT_CAPABILITY,
            codes::UNSUPPORTED_PROTOCOL_VERSION,
        ] {
            assert!(
                (-32099..=-32020).contains(&code),
                "{code} is outside the range reserved for the specification"
            );
        }
        // And ours stays in the implementation-defined block.
        assert!((-32019..=-32000).contains(&codes::RESTORE_REFUSED));
    }

    #[test]
    fn notifications_are_distinguishable_from_calls() {
        let n: Request =
            serde_json::from_value(json!({ "jsonrpc": "2.0", "method": "x" })).unwrap();
        assert!(n.is_notification());
        assert!(!req(json!({})).is_notification());
    }
}
