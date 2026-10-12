//! The stdio transport.
//!
//! One JSON message per line on stdin, one response per line on stdout. Everything else in
//! this module exists to keep stdout clean: a client parses it as JSON-RPC, so a stray
//! `println!` anywhere in the process corrupts the stream and the failure looks like a
//! protocol bug rather than a logging mistake. Diagnostics go to stderr, without exception.

use std::io::{BufRead, Write};

use serde_json::Value;

use super::server::{Backend, Server};

/// Run the read-dispatch-write loop until stdin closes.
pub fn serve<B: Backend>(
    server: &mut Server<B>,
    input: impl BufRead,
    mut output: impl Write,
) -> std::io::Result<()> {
    for line in input.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => server.handle(&value),
            Err(e) => {
                // A parse error has no id to correlate against, so per JSON-RPC it is reported
                // with a null id rather than dropped.
                Some(super::protocol::error_response(
                    &Value::Null,
                    super::protocol::codes::PARSE_ERROR,
                    format!("invalid JSON: {e}"),
                    None,
                ))
            }
        };

        if let Some(response) = response {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            // Flushed per message: a client blocks waiting for its response, so buffering here
            // would look like a hung server.
            output.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::server::{BackendError, RestorePreview, RestoreRequest};
    use serde_json::json;

    struct Stub;

    impl Backend for Stub {
        fn intent_begin(
            &mut self,
            title: &str,
            _body: Option<&str>,
            _repo: Option<&str>,
        ) -> Result<Value, BackendError> {
            Ok(json!({ "intent_id": "01JI", "title": title }))
        }
        fn intent_end(&mut self, _id: &str, _outcome: &str) -> Result<Value, BackendError> {
            Ok(json!({ "closed": true }))
        }
        fn checkpoint(
            &mut self,
            _i: Option<&str>,
            _l: Option<&str>,
            _r: Option<&str>,
        ) -> Result<Value, BackendError> {
            Ok(json!({ "snapshot_id": "01JS" }))
        }
        fn list_intents(
            &mut self,
            _l: Option<u32>,
            _c: Option<&str>,
            _r: Option<&str>,
        ) -> Result<Value, BackendError> {
            Ok(json!({ "intents": [] }))
        }
        fn diff(&mut self, _id: &str, _p: Option<&str>, _s: bool) -> Result<Value, BackendError> {
            Ok(json!({ "files": [] }))
        }
        fn plan_restore(&mut self, _r: &RestoreRequest) -> Result<RestorePreview, BackendError> {
            Ok(RestorePreview {
                target_snapshot: "01JS".into(),
                op_count: 1,
                paths: vec!["a.rs".into()],
                coupled: vec![],
                summary: "1 write".into(),
                filtered_out: 0,
                omissions: vec![],
            })
        }
        fn apply_restore(&mut self, _r: &RestoreRequest) -> Result<Value, BackendError> {
            Ok(json!({ "ops_applied": 1 }))
        }
    }

    fn run(input: &str) -> Vec<Value> {
        let mut server = Server::new(Stub);
        let mut out = Vec::new();
        serve(&mut server, input.as_bytes(), &mut out).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).expect("each line must be valid JSON"))
            .collect()
    }

    #[test]
    fn one_response_per_request_line() {
        let responses = run(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server/discover\"}\n\
             {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"server/discover\"}\n",
        );
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[1]["id"], 2);
    }

    #[test]
    fn notifications_produce_no_output() {
        // A response to a notification would desynchronise a client's id matching.
        let responses = run("{\"jsonrpc\":\"2.0\",\"method\":\"some/notification\"}\n");
        assert!(responses.is_empty());
    }

    #[test]
    fn a_malformed_line_gets_a_parse_error_and_the_stream_continues() {
        let responses = run("not json at all\n\
             {\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"server/discover\"}\n");
        assert_eq!(responses.len(), 2);
        assert_eq!(
            responses[0]["error"]["code"],
            super::super::protocol::codes::PARSE_ERROR
        );
        assert_eq!(responses[0]["id"], Value::Null);
        assert_eq!(
            responses[1]["id"], 5,
            "one bad message must not kill the session"
        );
    }

    #[test]
    fn blank_lines_are_ignored() {
        let responses =
            run("\n\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server/discover\"}\n\n");
        assert_eq!(responses.len(), 1);
    }

    #[test]
    fn every_output_line_is_exactly_one_json_value() {
        // The property a stray println! breaks. Asserted by parsing each line individually,
        // which is what a client does.
        let responses = run(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\",\"params\":{\"_meta\":{\"io.modelcontextprotocol/protocolVersion\":\"2026-07-28\"}}}\n",
        );
        assert_eq!(responses.len(), 1);
        assert!(responses[0]["result"]["tools"].is_array());
    }
}
