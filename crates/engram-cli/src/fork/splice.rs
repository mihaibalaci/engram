//! Rewriting the top-level `sessionId` of one transcript line, byte for byte otherwise (design 8.7).
//!
//! A line that already parsed as a JSON object is scanned for string and escape state and object
//! depth. Keys at depth 1 are read; on `sessionId` the byte span of its string value is recorded.
//! Everything else (key order, whitespace, escapes, unicode, a CRLF ending, the nested
//! `"sessionId"` of a tool result or of text) is copied as it is, because no parse-and-print round
//! trip happens. `serde_json` here does not keep key order, which is why a `Value` is not used.
use std::borrow::Cow;

#[derive(Debug, PartialEq, Eq)]
pub enum SpliceError {
    /// The top-level `sessionId` is not the session the fork is made from.
    Mismatch,
    /// Two top-level `sessionId` keys.
    Duplicate,
    /// The line is not shaped like an object with a string `sessionId`.
    Malformed,
}

/// The end (exclusive) of the string that starts with the quote at `at`.
fn string_end(line: &[u8], at: usize) -> Option<usize> {
    let mut i = at + 1;
    while i < line.len() {
        match line[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// The decoded text of the JSON string token `token` (quotes included).
fn decode(token: &[u8]) -> Option<String> {
    if !token.contains(&b'\\') {
        return std::str::from_utf8(&token[1..token.len() - 1])
            .ok()
            .map(str::to_owned);
    }
    serde_json::from_slice::<String>(token).ok()
}

fn skip_space(line: &[u8], mut i: usize) -> usize {
    while i < line.len() && line[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// `line` with its top-level `sessionId` value replaced by `new`, if it has one and it equals
/// `old`. A line without a top-level `sessionId` is returned unchanged and no key is added.
pub fn replace_top_level_session_id<'a>(
    line: &'a [u8],
    old: &str,
    new: &str,
) -> Result<Cow<'a, [u8]>, SpliceError> {
    let mut depth = 0usize;
    let mut key_position = false;
    let mut found: Option<(usize, usize)> = None;
    let mut i = skip_space(line, 0);
    if line.get(i) != Some(&b'{') {
        return Err(SpliceError::Malformed);
    }
    while i < line.len() {
        match line[i] {
            b'"' => {
                let end = string_end(line, i).ok_or(SpliceError::Malformed)?;
                if depth == 1 && key_position {
                    key_position = false;
                    let is_session = decode(&line[i..end]).is_some_and(|k| k == "sessionId");
                    let colon = skip_space(line, end);
                    if line.get(colon) != Some(&b':') {
                        return Err(SpliceError::Malformed);
                    }
                    if is_session {
                        let v = skip_space(line, colon + 1);
                        if line.get(v) != Some(&b'"') {
                            return Err(SpliceError::Malformed);
                        }
                        let vend = string_end(line, v).ok_or(SpliceError::Malformed)?;
                        if decode(&line[v..vend]).as_deref() != Some(old) {
                            return Err(SpliceError::Mismatch);
                        }
                        if found.replace((v, vend)).is_some() {
                            return Err(SpliceError::Duplicate);
                        }
                        i = vend;
                        continue;
                    }
                    i = end;
                    continue;
                }
                i = end;
                continue;
            }
            b'{' => {
                depth += 1;
                if depth == 1 {
                    key_position = true;
                }
            }
            b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b',' if depth == 1 => key_position = true,
            _ => {}
        }
        i += 1;
    }
    let Some((start, end)) = found else {
        return Ok(Cow::Borrowed(line));
    };
    let mut out = Vec::with_capacity(line.len() + new.len());
    out.extend_from_slice(&line[..start]);
    out.push(b'"');
    out.extend_from_slice(new.as_bytes());
    out.push(b'"');
    out.extend_from_slice(&line[end..]);
    Ok(Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "11111111-2222-3333-4444-555555555555";
    const NEW: &str = "99999999-8888-4777-9666-555555555555";

    fn splice(line: &str) -> Result<String, SpliceError> {
        replace_top_level_session_id(line.as_bytes(), OLD, NEW)
            .map(|c| String::from_utf8(c.into_owned()).unwrap())
    }

    #[test]
    fn the_value_is_replaced_and_nothing_else_moves() {
        let line = format!(r#"{{"b":1,"sessionId":"{OLD}","a":[1, 2]}}"#);
        assert_eq!(
            splice(&line).unwrap(),
            format!(r#"{{"b":1,"sessionId":"{NEW}","a":[1, 2]}}"#)
        );
    }

    #[test]
    fn key_order_whitespace_and_a_crlf_ending_survive() {
        let line = format!("{{  \"z\" : 0 ,\n \"sessionId\"  :  \"{OLD}\"  , \"a\":\"x\" }}\r\n");
        let out = splice(&line).unwrap();
        assert_eq!(out, line.replace(OLD, NEW));
        assert!(out.ends_with("}\r\n"));
    }

    #[test]
    fn the_first_and_the_last_key_work() {
        let first = format!(r#"{{"sessionId":"{OLD}","x":1}}"#);
        assert!(splice(&first).unwrap().contains(NEW));
        let last = format!(r#"{{"x":1,"sessionId":"{OLD}"}}"#);
        assert!(splice(&last).unwrap().contains(NEW));
        let only = format!(r#"{{"sessionId":"{OLD}"}}"#);
        assert_eq!(
            splice(&only).unwrap(),
            format!(r#"{{"sessionId":"{NEW}"}}"#)
        );
    }

    #[test]
    fn nested_session_ids_are_never_touched() {
        let line = format!(
            r#"{{"message":{{"content":"see \"sessionId\":\"{OLD}\" here","sessionId":"{OLD}"}},"toolUseResult":{{"sessionId":"{OLD}"}},"sessionId":"{OLD}"}}"#
        );
        let out = splice(&line).unwrap();
        assert_eq!(
            out.matches(OLD).count(),
            3,
            "only the top-level one changed: {out}"
        );
        assert_eq!(out.matches(NEW).count(), 1);
        assert!(out.ends_with(&format!(r#""sessionId":"{NEW}"}}"#)));
    }

    #[test]
    fn a_session_id_inside_text_only_is_not_a_key() {
        let line = format!(r#"{{"message":"\"sessionId\": \"{OLD}\"","x":1}}"#);
        assert_eq!(splice(&line).unwrap(), line);
    }

    #[test]
    fn escaped_quotes_and_unicode_are_copied() {
        let line = format!(
            "{{\"t\":\"q\\\"uote \\\\ \\u00e9 é 日本\",\"sessionId\":\"{OLD}\",\"u\":\"\\\\\"}}"
        );
        let out = splice(&line).unwrap();
        assert_eq!(out, line.replace(OLD, NEW));
    }

    #[test]
    fn a_line_without_a_top_level_session_id_is_copied_unchanged() {
        let line = r#"{"type":"file-history-snapshot","messageId":"FIXTURE-m1"}"#;
        assert_eq!(splice(line).unwrap(), line);
    }

    #[test]
    fn a_different_session_id_is_refused() {
        let line = r#"{"sessionId":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"}"#;
        assert_eq!(splice(line), Err(SpliceError::Mismatch));
    }

    #[test]
    fn a_second_top_level_session_id_is_refused() {
        let line = format!(r#"{{"sessionId":"{OLD}","x":1,"sessionId":"{OLD}"}}"#);
        assert_eq!(splice(&line), Err(SpliceError::Duplicate));
    }

    #[test]
    fn a_null_or_numeric_session_id_is_refused() {
        assert_eq!(splice(r#"{"sessionId":null}"#), Err(SpliceError::Malformed));
        assert_eq!(splice(r#"{"sessionId":5}"#), Err(SpliceError::Malformed));
    }

    #[test]
    fn a_key_written_with_an_escape_is_still_the_key() {
        let line = format!(r#"{{"session\u0049d":"{OLD}"}}"#);
        // Only the value moves; the key keeps the spelling it had.
        assert_eq!(
            splice(&line).unwrap(),
            format!(r#"{{"session\u0049d":"{NEW}"}}"#)
        );
    }

    #[test]
    fn a_value_written_with_an_escape_is_compared_decoded() {
        let line = r#"{"sessionId":"\u0031\u0031111111-2222-3333-4444-555555555555"}"#;
        assert_eq!(splice(line).unwrap(), format!(r#"{{"sessionId":"{NEW}"}}"#));
    }

    #[test]
    fn a_line_that_is_not_an_object_is_malformed() {
        assert_eq!(splice("[1]"), Err(SpliceError::Malformed));
        assert_eq!(splice(""), Err(SpliceError::Malformed));
        assert_eq!(splice(r#"{"a":"unterminated"#), Err(SpliceError::Malformed));
    }

    #[test]
    fn splicing_back_reproduces_the_original_bytes() {
        let line = format!("{{ \"a\" : {{\"sessionId\":\"x\"}}, \"sessionId\" :\"{OLD}\"\t}}\r\n");
        let there = replace_top_level_session_id(line.as_bytes(), OLD, NEW).unwrap();
        let back = replace_top_level_session_id(&there, NEW, OLD).unwrap();
        assert_eq!(back.as_ref(), line.as_bytes());
    }

    #[test]
    fn a_three_megabyte_line_is_handled_in_one_pass() {
        let line = format!(
            r#"{{"message":{{"content":"{}"}},"sessionId":"{OLD}"}}"#,
            "x".repeat(3 * 1024 * 1024)
        );
        let out = splice(&line).unwrap();
        assert_eq!(out.len(), line.len());
        assert!(out.ends_with(&format!(r#""sessionId":"{NEW}"}}"#)));
    }
}
