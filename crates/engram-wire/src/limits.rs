//! Size limits, and the one truncation function both ends rely on.
//!
//! The per-field caps of design §6 allow, in the worst case, a single event of several MiB
//! (a burst of 1 000 paths of 4 096 bytes). The server's HTTP body cap is 1 MiB, so without
//! a per-event budget one valid event could never be delivered and would block the outbox
//! for ever. [`MAX_EVENT_BYTES`] and [`MAX_BATCH_BYTES`] close that: the client trims list
//! fields until an event fits and stops adding events at the batch budget, and
//! `validate_batch` checks both caps on both ends.

use std::borrow::Cow;

use crate::types::Event;

/// One event, serialized as `serde_json::to_vec` writes it ([`event_size`]).
pub const MAX_EVENT_BYTES: usize = 256 * 1024;
/// The serialized batch. 64 KiB under the server's 1 MiB body cap.
pub const MAX_BATCH_BYTES: usize = 960 * 1024;

/// Events per batch the server accepts; the client sends at most [`CLIENT_BATCH_EVENTS`].
pub const MAX_EVENTS: usize = 500;
pub const CLIENT_BATCH_EVENTS: usize = 200;
pub const MAX_REPOS: usize = 500;
pub const MAX_GAPS: usize = 500;

/// Intent title and checkpoint label, in characters.
pub const TITLE_CHARS: usize = 512;
pub const LABEL_CHARS: usize = 512;
/// Intent body, in bytes.
pub const BODY_BYTES: usize = 16 * 1024;
/// Agent and model names, repository display names, in characters.
pub const NAME_CHARS: usize = 128;
pub const CLIENT_VERSION_CHARS: usize = 32;
/// One path, in bytes.
pub const PATH_BYTES: usize = 4_096;
/// Burst `files` and restore `paths`.
pub const LIST_ITEMS: usize = 1_000;
/// Restore `blast_radius` and view-summary `rows`.
pub const SUMMARY_ITEMS: usize = 50;
/// A sanitised reason or identity string: printable ASCII.
pub const REASON_CHARS: usize = 128;

/// Appended to a cut text field, so a reader can tell a cut from what was written.
pub const TRUNCATION_MARKER: &str = "…[truncated]";

/// A text limit, in the unit the limit is stated in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    Chars(usize),
    Bytes(usize),
}

impl Limit {
    #[must_use]
    pub fn fits(self, text: &str) -> bool {
        match self {
            Self::Chars(n) => text.chars().count() <= n,
            Self::Bytes(n) => text.len() <= n,
        }
    }
}

/// `text` cut so that it, plus [`TRUNCATION_MARKER`], fits `limit`; and whether it was cut.
///
/// Cuts at `limit − marker length` (in the limit's unit), moved back to the nearest char
/// boundary, then appends the marker, so the result is never over the limit. Text that
/// already fits is returned unchanged and borrowed.
#[must_use]
pub fn truncate_to(text: &str, limit: Limit) -> (Cow<'_, str>, bool) {
    if limit.fits(text) {
        return (Cow::Borrowed(text), false);
    }
    let end = match limit {
        Limit::Chars(n) => {
            let keep = n.saturating_sub(TRUNCATION_MARKER.chars().count());
            text.char_indices().nth(keep).map_or(text.len(), |(i, _)| i)
        }
        Limit::Bytes(n) => {
            let mut keep = n.saturating_sub(TRUNCATION_MARKER.len()).min(text.len());
            while !text.is_char_boundary(keep) {
                keep -= 1;
            }
            keep
        }
    };
    let mut out = String::with_capacity(end + TRUNCATION_MARKER.len());
    out.push_str(&text[..end]);
    out.push_str(TRUNCATION_MARKER);
    (Cow::Owned(out), true)
}

/// The serialized size of one event, the measure both ends use for [`MAX_EVENT_BYTES`].
#[must_use]
pub fn event_size(event: &Event) -> usize {
    serde_json::to_vec(event).map_or(usize::MAX, |v| v.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_that_fits_is_borrowed_and_unflagged() {
        let (t, cut) = truncate_to("short", Limit::Chars(512));
        assert!(matches!(t, Cow::Borrowed("short")));
        assert!(!cut);
    }

    #[test]
    fn a_char_limit_is_never_exceeded_on_multi_byte_text() {
        let limit = 64;
        for len in limit - 4..=limit + 4 {
            let text: String = "é漢🙂a".chars().cycle().take(len).collect();
            let (t, cut) = truncate_to(&text, Limit::Chars(limit));
            assert!(
                t.chars().count() <= limit,
                "len {len}: {}",
                t.chars().count()
            );
            assert_eq!(cut, len > limit, "len {len}");
            if cut {
                assert!(t.ends_with(TRUNCATION_MARKER));
            }
        }
    }

    #[test]
    fn a_byte_limit_is_never_exceeded_and_cuts_on_a_char_boundary() {
        let limit = 64;
        for len in limit - 4..=limit + 4 {
            // Mostly three-byte characters, so most cut points fall inside one.
            let mut text = String::new();
            while text.len() + 3 <= len {
                text.push('漢');
            }
            while text.len() < len {
                text.push('a');
            }
            let (t, cut) = truncate_to(&text, Limit::Bytes(limit));
            assert!(t.len() <= limit, "len {len}: {}", t.len());
            assert_eq!(cut, len > limit, "len {len}");
        }
    }
}
