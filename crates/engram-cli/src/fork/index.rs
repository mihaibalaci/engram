//! The indexing pass over a transcript (design 8.4).
//!
//! One pass over the bytes `[0, limit)` of a Claude Code transcript, a line at a time, keeping
//! for every line its byte range and the few short fields the fork needs. Memory is the largest
//! line plus the index, never the file:
//!
//! - a line is read into one reusable buffer; a line longer than the cap is indexed as
//!   [`Item::Oversize`] without being parsed;
//! - a line is parsed with `serde_json` into a struct that names only the fields below, so every
//!   other key is skipped by serde's ignore path, which builds no value;
//! - `message.content` is the one field whose shape varies (a string for a human prompt, an array
//!   of blocks otherwise). It is read by a hand-written visitor, not `#[serde(untagged)]`, because
//!   untagged buffers the whole value: a text block is recorded as "text" and dropped, and a block
//!   array keeps only the tool ids.
//!
//! A string with escapes is decoded into serde_json's scratch buffer, which is at most the size
//! of that one line; the line itself is already in memory, so the bound is the line, not the file.
//!
//! This file depends on nothing outside `std`, `serde` and `serde_json`, so an integration test
//! can include it and measure it with a counting allocator (`tests/fork_alloc.rs`).
//! A trailing partial line (a session still being written) is not indexed.
use std::fmt;
use std::io::{self, BufRead, BufReader, Read};
use std::marker::PhantomData;

use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// A line longer than this is indexed without being parsed (design 8.4).
pub const MAX_LINE: u64 = 256 * 1024 * 1024;
/// Longest identifier-like string accepted in a named field.
const SHORT_MAX: usize = 1024;

/// A short string: an id, a type name, a path. Longer ones make the line unparseable, so a
/// hostile 100 MB "uuid" can never be kept.
struct Short(String);

impl<'de> Deserialize<'de> for Short {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Short;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a short string")
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Short, E> {
                if s.len() > SHORT_MAX {
                    Err(E::custom("string too long for an identifier"))
                } else {
                    Ok(Short(s.to_owned()))
                }
            }
        }
        d.deserialize_str(V)
    }
}

/// Reads a value that is an object into `T` and anything else (a string, a number, an array)
/// into nothing, so a field that is not the shape we expect never makes a line unparseable.
struct Tolerant<T>(Option<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Tolerant<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for V<T> {
            type Value = Tolerant<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any value")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(|t| Tolerant(Some(t)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Tolerant(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(Tolerant(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Tolerant(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(Tolerant(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(Tolerant(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(Tolerant(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Tolerant(None))
            }
        }
        d.deserialize_any(V(PhantomData))
    }
}

/// One block of a `message.content` array: only its kind and the ids that pair tool calls.
#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: Option<Short>,
    id: Option<Short>,
    tool_use_id: Option<Short>,
}

/// The shape of `message.content`. The text of a prompt is never kept.
enum Content {
    Text,
    Blocks {
        uses: Vec<String>,
        results: Vec<String>,
    },
    Other,
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Content;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("message content")
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Content, E> {
                Ok(Content::Text)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Content, A::Error> {
                let mut uses = Vec::new();
                let mut results = Vec::new();
                while let Some(block) = seq.next_element::<Tolerant<Block>>()? {
                    let Some(b) = block.0 else { continue };
                    match b.kind.as_ref().map(|k| k.0.as_str()) {
                        Some("tool_use") => uses.extend(b.id.map(|s| s.0)),
                        Some("tool_result") => results.extend(b.tool_use_id.map(|s| s.0)),
                        _ => {}
                    }
                }
                Ok(Content::Blocks { uses, results })
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Content, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Content::Other)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Content, E> {
                Ok(Content::Other)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Content, E> {
                Ok(Content::Other)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Content, E> {
                Ok(Content::Other)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Content, E> {
                Ok(Content::Other)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Content, E> {
                Ok(Content::Other)
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Deserialize)]
struct MessageInfo {
    content: Option<Content>,
}

#[derive(Deserialize)]
struct SnapshotInfo {
    #[serde(rename = "messageId")]
    message_id: Option<Short>,
}

/// The fields of a line the fork reads. Every other key is skipped.
#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<Short>,
    uuid: Option<Short>,
    #[serde(rename = "parentUuid")]
    parent: Option<Short>,
    #[serde(rename = "sessionId")]
    session: Option<Short>,
    #[serde(rename = "isSidechain")]
    sidechain: Option<bool>,
    #[serde(rename = "isMeta")]
    meta: Option<bool>,
    #[serde(rename = "messageId")]
    message_id: Option<Short>,
    snapshot: Option<Tolerant<SnapshotInfo>>,
    #[serde(rename = "leafUuids")]
    leaf_uuids: Option<Vec<Short>>,
    #[serde(rename = "sourceToolAssistantUUID")]
    source_tool_assistant: Option<Short>,
    #[serde(rename = "logicalParentUuid")]
    logical_parent: Option<Short>,
    cwd: Option<Short>,
    message: Option<Tolerant<MessageInfo>>,
}

/// What one parsed line says. Text of a prompt or a tool input is not in here.
#[derive(Debug, Clone, Default)]
pub struct Rec {
    pub kind: String,
    pub uuid: Option<String>,
    pub parent: Option<String>,
    pub session: Option<String>,
    pub sidechain: bool,
    pub meta: bool,
    pub message_id: Option<String>,
    pub snapshot_message_id: Option<String>,
    pub leaf_uuids: Vec<String>,
    pub source_tool_assistant: Option<String>,
    pub logical_parent: Option<String>,
    pub cwd: Option<String>,
    /// `message.content` is a JSON string: a human prompt, not a tool result.
    pub text_content: bool,
    pub tool_uses: Vec<String>,
    pub tool_results: Vec<String>,
}

/// One line of the file.
#[derive(Debug, Clone)]
pub enum Item {
    Rec(Box<Rec>),
    /// Does not parse as a JSON object (or nests deeper than serde_json allows). Has no uuid, so
    /// it can never be on a chain.
    Bad,
    /// Longer than the cap; not parsed.
    Oversize,
    /// An empty line.
    Blank,
}

#[derive(Debug, Clone)]
pub struct Entry {
    /// Byte offset of the first byte of the line.
    pub start: u64,
    /// Length of the line including its newline.
    pub len: u64,
    pub item: Item,
}

impl Entry {
    pub fn rec(&self) -> Option<&Rec> {
        match &self.item {
            Item::Rec(r) => Some(r),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Index {
    pub entries: Vec<Entry>,
    /// Bytes through the last newline: the part of the file that was indexed.
    pub through: u64,
    /// The file continues with a line that has no newline yet (a session still being written).
    pub partial_tail: bool,
}

/// Parse one line (without regard to its position).
pub fn parse_line(bytes: &[u8]) -> Item {
    let trimmed = bytes.trim_ascii();
    if trimmed.is_empty() {
        return Item::Blank;
    }
    // A derived struct also accepts a JSON array positionally; a record is an object.
    if trimmed[0] != b'{' {
        return Item::Bad;
    }
    let Ok(line) = serde_json::from_slice::<Line>(trimmed) else {
        return Item::Bad;
    };
    let mut rec = Rec {
        kind: line.kind.map(|s| s.0).unwrap_or_default(),
        uuid: line.uuid.map(|s| s.0),
        parent: line.parent.map(|s| s.0),
        session: line.session.map(|s| s.0),
        sidechain: line.sidechain.unwrap_or(false),
        meta: line.meta.unwrap_or(false),
        message_id: line.message_id.map(|s| s.0),
        snapshot_message_id: line
            .snapshot
            .and_then(|t| t.0)
            .and_then(|s| s.message_id)
            .map(|s| s.0),
        leaf_uuids: line
            .leaf_uuids
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.0)
            .collect(),
        source_tool_assistant: line.source_tool_assistant.map(|s| s.0),
        logical_parent: line.logical_parent.map(|s| s.0),
        cwd: line.cwd.map(|s| s.0),
        ..Rec::default()
    };
    match line.message.and_then(|t| t.0).and_then(|m| m.content) {
        Some(Content::Text) => rec.text_content = true,
        Some(Content::Blocks { uses, results }) => {
            rec.tool_uses = uses;
            rec.tool_results = results;
        }
        Some(Content::Other) | None => {}
    }
    Item::Rec(Box::new(rec))
}

/// What the line reader found next.
enum Got<'a> {
    Line { start: u64, bytes: &'a [u8] },
    Oversize { start: u64, len: u64 },
    Partial,
    End,
}

/// Lines of a reader, one at a time, with a cap on the bytes kept for any one of them.
struct Lines<R: BufRead> {
    reader: R,
    buf: Vec<u8>,
    max: u64,
    pos: u64,
}

impl<R: BufRead> Lines<R> {
    fn new(reader: R, max: u64) -> Self {
        Self {
            reader,
            buf: Vec::new(),
            max,
            pos: 0,
        }
    }

    fn next_line(&mut self) -> io::Result<Got<'_>> {
        self.buf.clear();
        let start = self.pos;
        let mut total = 0u64;
        let mut over = false;
        loop {
            let avail = self.reader.fill_buf()?;
            if avail.is_empty() {
                return Ok(if total == 0 { Got::End } else { Got::Partial });
            }
            let newline = avail.iter().position(|b| *b == b'\n');
            let take = newline.map_or(avail.len(), |i| i + 1);
            if !over {
                if total + take as u64 > self.max {
                    over = true;
                    self.buf = Vec::new();
                } else {
                    self.buf.extend_from_slice(&avail[..take]);
                }
            }
            total += take as u64;
            self.reader.consume(take);
            self.pos += take as u64;
            if newline.is_some() {
                return Ok(if over {
                    Got::Oversize { start, len: total }
                } else {
                    Got::Line {
                        start,
                        bytes: &self.buf,
                    }
                });
            }
        }
    }
}

fn reader_over<R: Read>(r: R, limit: u64) -> BufReader<io::Take<R>> {
    BufReader::with_capacity(1 << 20, r.take(limit))
}

/// Index the bytes `[0, limit)` of `r`. `max_line` is the cap above which a line is not parsed.
pub fn index<R: Read>(r: R, limit: u64, max_line: u64) -> io::Result<Index> {
    let mut lines = Lines::new(reader_over(r, limit), max_line);
    let mut out = Index::default();
    loop {
        match lines.next_line()? {
            Got::End => break,
            Got::Partial => {
                out.partial_tail = true;
                break;
            }
            Got::Oversize { start, len } => {
                out.through = start + len;
                out.entries.push(Entry {
                    start,
                    len,
                    item: Item::Oversize,
                });
            }
            Got::Line { start, bytes } => {
                out.through = start + bytes.len() as u64;
                out.entries.push(Entry {
                    start,
                    len: bytes.len() as u64,
                    item: parse_line(bytes),
                });
            }
        }
    }
    Ok(out)
}

/// The start offsets of the records in `[0, limit)` whose own `uuid` is `uuid` and whose `sessionId`
/// is `session`. A line is parsed only when it contains the uuid text, and only its offset is
/// kept, so a file that never mentions the uuid costs one pass of substring search, and memory is
/// bounded by the largest line however many lines mention it.
pub fn records_naming<R: Read>(
    r: R,
    limit: u64,
    max_line: u64,
    uuid: &str,
    session: &str,
) -> io::Result<Vec<u64>> {
    let mut lines = Lines::new(reader_over(r, limit), max_line);
    let mut hits = Vec::new();
    loop {
        match lines.next_line()? {
            Got::End | Got::Partial => break,
            Got::Oversize { .. } => {}
            Got::Line { start, bytes } => {
                if contains(bytes, uuid.as_bytes())
                    && let Item::Rec(rec) = parse_line(bytes)
                    && rec.uuid.as_deref() == Some(uuid)
                    && rec.session.as_deref() == Some(session)
                {
                    hits.push(start);
                }
            }
        }
    }
    Ok(hits)
}
fn contains(hay: &[u8], needle: &[u8]) -> bool {
    let Some((first, rest)) = needle.split_first() else {
        return true;
    };
    let mut from = 0;
    while let Some(i) = hay[from..].iter().position(|b| b == first) {
        let at = from + i;
        if hay.len() - at >= needle.len() && &hay[at + 1..at + needle.len()] == rest {
            return true;
        }
        from = at + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(text: &str) -> Index {
        index(text.as_bytes(), text.len() as u64, MAX_LINE).unwrap()
    }

    fn rec(e: &Entry) -> &Rec {
        e.rec().unwrap_or_else(|| panic!("not a record: {e:?}"))
    }

    #[test]
    fn a_prompt_and_a_tool_turn_are_read_without_their_text() {
        let text = concat!(
            r#"{"type":"user","uuid":"FIXTURE-u1","parentUuid":null,"sessionId":"S","cwd":"/r","message":{"role":"user","content":"FIXTURE hello"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"FIXTURE-a1","parentUuid":"FIXTURE-u1","sessionId":"S","message":{"content":[{"type":"text","text":"FIXTURE x"},{"type":"tool_use","id":"toolu_1","name":"X","input":{"a":[1,2]}}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"FIXTURE-u2","parentUuid":"FIXTURE-a1","sourceToolAssistantUUID":"FIXTURE-a1","sessionId":"S","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"FIXTURE out"}]}}"#,
            "\n"
        );
        let i = idx(text);
        assert_eq!(i.entries.len(), 3);
        assert_eq!(i.through, text.len() as u64);
        let (u1, a1, u2) = (rec(&i.entries[0]), rec(&i.entries[1]), rec(&i.entries[2]));
        assert!(u1.text_content && u1.parent.is_none());
        assert_eq!(u1.cwd.as_deref(), Some("/r"));
        assert!(!a1.text_content);
        assert_eq!(a1.tool_uses, ["toolu_1"]);
        assert_eq!(u2.tool_results, ["toolu_1"]);
        assert_eq!(u2.source_tool_assistant.as_deref(), Some("FIXTURE-a1"));
        assert_eq!(i.entries[1].start, i.entries[0].len);
    }

    #[test]
    fn a_partial_last_line_is_not_indexed() {
        let text = "{\"type\":\"user\",\"uuid\":\"FIXTURE-1\"}\n{\"type\":\"user\",\"uui";
        let i = idx(text);
        assert_eq!(i.entries.len(), 1);
        assert!(i.partial_tail);
        assert_eq!(
            i.through,
            "{\"type\":\"user\",\"uuid\":\"FIXTURE-1\"}\n".len() as u64
        );
    }

    #[test]
    fn a_line_over_the_cap_is_indexed_without_being_parsed() {
        let text = format!(
            "{{\"type\":\"user\",\"uuid\":\"FIXTURE-1\"}}\n{{\"type\":\"user\",\"uuid\":\"FIXTURE-2\",\"x\":\"{}\"}}\n{{\"type\":\"user\",\"uuid\":\"FIXTURE-3\"}}\n",
            "y".repeat(500)
        );
        let i = index(text.as_bytes(), text.len() as u64, 200).unwrap();
        assert_eq!(i.entries.len(), 3);
        assert!(matches!(i.entries[1].item, Item::Oversize));
        assert_eq!(rec(&i.entries[2]).uuid.as_deref(), Some("FIXTURE-3"));
        assert_eq!(
            i.entries[2].start,
            i.entries[0].len + i.entries[1].len,
            "offsets stay exact across a skipped line"
        );
    }

    #[test]
    fn a_bad_line_is_counted_and_has_no_uuid() {
        let text = "not json\n{\"type\":\"user\",\"uuid\":\"FIXTURE-1\"}\n\n[1,2]\n{\"uuid\":5}\n";
        let i = idx(text);
        assert_eq!(i.entries.len(), 5);
        assert!(matches!(i.entries[0].item, Item::Bad));
        assert!(i.entries[1].rec().is_some());
        assert!(matches!(i.entries[2].item, Item::Blank));
        assert!(matches!(i.entries[3].item, Item::Bad));
        assert!(matches!(i.entries[4].item, Item::Bad), "a numeric uuid");
    }

    #[test]
    fn deep_nesting_in_skipped_fields_is_indexed_without_recursion() {
        // serde_json skips an unwanted value iteratively, so nesting depth costs no stack and is
        // not an error. 100 000 levels would overflow a recursive reader.
        for depth in [50, 200, 100_000] {
            let deep = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
            let text = format!(
                "{{\"type\":\"user\",\"uuid\":\"FIXTURE-1\",\"x\":{deep},\"message\":{{\"content\":[{deep}]}}}}\n"
            );
            let i = idx(&text);
            assert!(i.entries[0].rec().is_some(), "depth {depth}");
        }
    }

    #[test]
    fn invalid_utf8_in_a_skipped_field_is_copied_not_interpreted() {
        let mut bytes = b"{\"type\":\"user\",\"uuid\":\"FIXTURE-1\",\"x\":\"".to_vec();
        bytes.extend_from_slice(&[0xff, 0xfe]);
        bytes.extend_from_slice(b"\"}\n");
        let i = index(bytes.as_slice(), bytes.len() as u64, MAX_LINE).unwrap();
        assert!(i.entries[0].rec().is_some());
        // In a field Engram reads it is a bad line.
        let mut named = b"{\"type\":\"user\",\"uuid\":\"".to_vec();
        named.extend_from_slice(&[0xff, 0xfe]);
        named.extend_from_slice(b"\"}\n");
        let i = index(named.as_slice(), named.len() as u64, MAX_LINE).unwrap();
        assert!(matches!(i.entries[0].item, Item::Bad));
    }

    #[test]
    fn a_long_identifier_makes_the_line_bad() {
        let text = format!("{{\"type\":\"user\",\"uuid\":\"{}\"}}\n", "u".repeat(5_000));
        assert!(matches!(idx(&text).entries[0].item, Item::Bad));
    }

    #[test]
    fn a_duplicate_named_key_makes_the_line_bad() {
        let text =
            "{\"type\":\"user\",\"uuid\":\"FIXTURE-1\",\"sessionId\":\"A\",\"sessionId\":\"B\"}\n";
        assert!(matches!(idx(text).entries[0].item, Item::Bad));
    }

    #[test]
    fn the_limit_stops_the_pass_at_the_given_length() {
        let a = "{\"type\":\"user\",\"uuid\":\"FIXTURE-1\"}\n";
        let text = format!("{a}{a}");
        let i = index(text.as_bytes(), a.len() as u64, MAX_LINE).unwrap();
        assert_eq!(i.entries.len(), 1);
        assert!(!i.partial_tail);
    }

    #[test]
    fn content_shapes_are_told_apart() {
        let lines = [
            r#"{"type":"user","uuid":"FIXTURE-1","message":{"content":"FIXTURE t"}}"#,
            r#"{"type":"user","uuid":"FIXTURE-2","message":{"content":[]}}"#,
            r#"{"type":"user","uuid":"FIXTURE-3","message":"FIXTURE plain"}"#,
            r#"{"type":"user","uuid":"FIXTURE-4","message":{"content":null}}"#,
            r#"{"type":"user","uuid":"FIXTURE-5","message":{"content":{"a":1}}}"#,
        ];
        let i = idx(&(lines.join("\n") + "\n"));
        let t: Vec<bool> = i.entries.iter().map(|e| rec(e).text_content).collect();
        assert_eq!(t, [true, false, false, false, false]);
    }

    #[test]
    fn file_history_snapshots_and_summaries_expose_their_references() {
        let text = concat!(
            r#"{"type":"file-history-snapshot","messageId":"FIXTURE-m1","snapshot":{"messageId":"FIXTURE-m2","trackedFileBackups":{}}}"#,
            "\n",
            r#"{"type":"summary","summary":"FIXTURE s","leafUuids":["FIXTURE-1","FIXTURE-2"]}"#,
            "\n"
        );
        let i = idx(text);
        let s = rec(&i.entries[0]);
        assert_eq!(s.message_id.as_deref(), Some("FIXTURE-m1"));
        assert_eq!(s.snapshot_message_id.as_deref(), Some("FIXTURE-m2"));
        assert_eq!(rec(&i.entries[1]).leaf_uuids, ["FIXTURE-1", "FIXTURE-2"]);
    }

    #[test]
    fn the_substring_search_finds_only_records_with_that_uuid_and_session() {
        let text = concat!(
            "{\"uuid\":\"FIXTURE-1\",\"sessionId\":\"S\"}\n",
            "{\"uuid\":\"FIXTURE-22\",\"sessionId\":\"S\"}\n",
            "{\"x\":\"FIXTURE-2\",\"sessionId\":\"S\"}\n",
            "{\"uuid\":\"FIXTURE-2\",\"sessionId\":\"T\"}\n",
            "{\"uuid\":\"FIXTURE-2\",\"sessionId\":\"S\"}\n",
        );
        let hits = records_naming(
            text.as_bytes(),
            text.len() as u64,
            MAX_LINE,
            "FIXTURE-2",
            "S",
        )
        .unwrap();
        assert_eq!(
            hits,
            [text
                .rfind("{\"uuid\":\"FIXTURE-2\",\"sessionId\":\"S\"")
                .unwrap() as u64]
        );
        assert!(!contains(b"abc", b"abd"));
        assert!(contains(b"aab", b"ab"));
        assert!(contains(b"abc", b""));
    }
}
