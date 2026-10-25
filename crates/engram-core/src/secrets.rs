//! Content-based secret detection.
//!
//! The last line of defence before a credential reaches the object database. Path rules
//! catch `.env` and `*.pem`; this catches the agent that wrote an AWS key into
//! `src/config.rs`, which no path rule can anticipate.
//!
//! Three deliberate limits, because this runs in the snapshot hot path:
//!
//! - **Only on first sight.** A path is scanned when it is newly seen, not on every
//!   burst. Steady-state capture pays nothing.
//! - **Only small files.** Above [`MAX_SCAN_BYTES`] we do not scan, and we do not
//!   pretend to have scanned.
//! - **Literal prefix matching, no regex engine.** The patterns below are all
//!   fixed-prefix or fixed-shape, so a scan is a substring search over a bounded
//!   buffer. Adding a regex crate to the hot path for this would be the wrong trade.
//!
//! This is a heuristic and is documented as one. It will miss novel credential formats.
//! It exists to make the common accident survivable, not to be a DLP product.
//!
//! The module lives in `engram-core` (it moved here from `engram-watch`, which re-exports
//! it unchanged) because a second user arrived: the sync thread runs [`redact`] over every
//! text field before it leaves the laptop, and the server runs it again before storing
//! anything. `PATTERNS` and [`scan`] are byte-identical to what capture used before the
//! move, so capture refuses exactly what it refused before. The redaction-only patterns in
//! [`REDACT_ONLY`] are deliberately *not* in `PATTERNS`: adding them there would change
//! which files capture refuses, a local-mode behaviour change nobody asked for.

/// Files larger than this are not scanned. 256 KiB covers source and config; anything
/// larger is data, and scanning it would cost more than the protection is worth.
pub const MAX_SCAN_BYTES: usize = 256 * 1024;

/// A credential shape worth refusing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretPattern {
    /// Stable identifier, recorded as the omission rule so a user can see what fired.
    pub id: &'static str,
    pub needle: &'static str,
    pub description: &'static str,
}

/// Patterns with a high signal-to-noise ratio.
///
/// Every entry here is a token *prefix* that vendors chose specifically to be
/// greppable, or a structural marker. Entropy heuristics are deliberately excluded:
/// they fire on minified JavaScript, lockfile hashes and base64 test fixtures, and a
/// scanner that cries wolf gets switched off.
pub const PATTERNS: &[SecretPattern] = &[
    SecretPattern {
        id: "private-key-pem",
        needle: "-----BEGIN ",
        description: "PEM private key block",
    },
    SecretPattern {
        id: "aws-access-key-id",
        needle: "AKIA",
        description: "AWS access key id",
    },
    SecretPattern {
        id: "aws-session-token",
        needle: "ASIA",
        description: "AWS temporary access key id",
    },
    SecretPattern {
        id: "github-pat",
        needle: "ghp_",
        description: "GitHub personal access token",
    },
    SecretPattern {
        id: "github-pat-fine-grained",
        needle: "github_pat_",
        description: "GitHub fine-grained token",
    },
    SecretPattern {
        id: "github-oauth",
        needle: "gho_",
        description: "GitHub OAuth token",
    },
    SecretPattern {
        id: "slack-bot-token",
        needle: "xoxb-",
        description: "Slack bot token",
    },
    SecretPattern {
        id: "slack-user-token",
        needle: "xoxp-",
        description: "Slack user token",
    },
    SecretPattern {
        id: "openai-key",
        needle: "sk-proj-",
        description: "OpenAI project key",
    },
    SecretPattern {
        id: "anthropic-key",
        needle: "sk-ant-",
        description: "Anthropic API key",
    },
    SecretPattern {
        id: "google-api-key",
        needle: "AIza",
        description: "Google API key",
    },
    SecretPattern {
        id: "stripe-secret-key",
        needle: "sk_live_",
        description: "Stripe live secret key",
    },
    SecretPattern {
        id: "npm-token",
        needle: "npm_",
        description: "npm access token",
    },
    SecretPattern {
        id: "postgres-url-with-password",
        needle: "postgres://",
        description: "database URL that may embed a password",
    },
];

/// Outcome of scanning one file's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanResult {
    Clean,
    /// Too large to scan. Distinct from `Clean`: we must not imply we checked.
    NotScanned,
    /// Looks binary. Credentials in binaries are not the accident we are guarding
    /// against, and scanning them produces noise.
    SkippedBinary,
    Hit {
        pattern: &'static str,
        description: &'static str,
    },
}

impl ScanResult {
    #[must_use]
    pub const fn is_hit(&self) -> bool {
        matches!(self, Self::Hit { .. })
    }
}

/// Scan file contents for credential shapes.
pub fn scan(bytes: &[u8]) -> ScanResult {
    if bytes.len() > MAX_SCAN_BYTES {
        return ScanResult::NotScanned;
    }
    if looks_binary(bytes) {
        return ScanResult::SkippedBinary;
    }

    for p in PATTERNS {
        if contains(bytes, p.needle.as_bytes()) {
            // A URL scheme alone is not a credential; only flag it when it carries
            // something that looks like embedded credentials. Otherwise every project
            // that documents its connection string gets refused.
            if p.id == "postgres-url-with-password" && !has_url_credentials(bytes) {
                continue;
            }
            return ScanResult::Hit {
                pattern: p.id,
                description: p.description,
            };
        }
    }
    ScanResult::Clean
}

/// A NUL byte in the first 8 KiB, which is the same test git uses.
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8 * 1024).any(|b| *b == 0)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Whether a `scheme://` URL in the buffer carries a `user:password@` component.
fn has_url_credentials(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    text.split("://").skip(1).any(|rest| {
        let authority = rest
            .split(['/', '?', '\n', '\r', ' ', '"', '\''])
            .next()
            .unwrap_or("");
        match authority.split_once('@') {
            // A colon in the userinfo means a password is present. `user@host` alone is
            // not a secret.
            Some((userinfo, _host)) => userinfo.contains(':') && !userinfo.ends_with(':'),
            None => false,
        }
    })
}

// ---------------------------------------------------------------------------
// Redaction of free text (prompts, labels, paths) before it is synced.
// ---------------------------------------------------------------------------

/// Patterns used only by [`redact`], never by [`scan`].
///
/// `engd_` is the prefix of an Engram device token: a user who pastes theirs into a prompt
/// must not ship it to the server that issued it. `postgresql://` is the long spelling of
/// the scheme `PATTERNS` already knows as `postgres://`. Neither is in `PATTERNS`, because
/// that list decides which files capture refuses, and that must not change.
pub const REDACT_ONLY: &[SecretPattern] = &[
    SecretPattern {
        id: "engram-device-token",
        needle: "engd_",
        description: "Engram device token",
    },
    SecretPattern {
        id: "postgresql-url-with-password",
        needle: "postgresql://",
        description: "database URL that may embed a password",
    },
];

/// One region of a text that [`redact`] replaces, in byte offsets (always on char
/// boundaries: every needle and every token terminator is ASCII).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    /// The id of the pattern that opened the span (the first one, after merging).
    pub pattern: &'static str,
}

/// Whether `c` ends a token. Everything else (letters, digits, `-_./+=:@%~!$&*?#|\`) is
/// part of it, which over-redacts text glued to a secret: by design, since the cost of
/// shipping half a token is higher than the cost of hiding a word.
fn ends_token(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(
            c,
            '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';'
        )
}

fn token_end(text: &str, from: usize) -> usize {
    text[from..]
        .char_indices()
        .find(|&(_, c)| ends_token(c))
        .map_or(text.len(), |(i, _)| from + i)
}

/// End of a PEM block opened at `start`: the end of the next line that contains
/// `-----END `, or the end of the text when there is none (a truncated key is still a key).
fn pem_end(text: &str, start: usize) -> usize {
    let after = start + "-----BEGIN ".len();
    match text[after..].find("-----END ") {
        Some(i) => {
            let at = after + i;
            text[at..].find('\n').map_or(text.len(), |n| at + n)
        }
        None => text.len(),
    }
}

/// Every region of `text` that looks like a credential, sorted and with overlaps merged.
///
/// A span runs from the pattern's needle to the end of the token it starts (see
/// [`ends_token`]); a PEM block runs to the end of its `-----END ` line; a database URL
/// counts only when its authority carries `user:password@`, with the same predicate
/// [`scan`] uses.
pub fn find_spans(text: &str) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    for p in PATTERNS.iter().chain(REDACT_ONLY) {
        for (start, _) in text.match_indices(p.needle) {
            let end = match p.id {
                "private-key-pem" => pem_end(text, start),
                "postgres-url-with-password" | "postgresql-url-with-password" => {
                    let end = token_end(text, start);
                    if !has_url_credentials(&text.as_bytes()[start..end]) {
                        continue;
                    }
                    end
                }
                _ => token_end(text, start),
            };
            spans.push(Span {
                start,
                end,
                pattern: p.id,
            });
        }
    }
    spans.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end)));
    let mut merged: Vec<Span> = Vec::with_capacity(spans.len());
    for s in spans {
        match merged.last_mut() {
            Some(last) if s.start < last.end => last.end = last.end.max(s.end),
            _ => merged.push(s),
        }
    }
    merged
}

/// `text` with every [`find_spans`] region replaced by `[REDACTED:<pattern id>]`.
///
/// Borrowed when nothing matched, which is the common case. Idempotent: no pattern id
/// contains a needle, so a second pass finds nothing new.
pub fn redact(text: &str) -> std::borrow::Cow<'_, str> {
    let spans = find_spans(text);
    if spans.is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for s in spans {
        out.push_str(&text[at..s.start]);
        out.push_str("[REDACTED:");
        out.push_str(s.pattern);
        out.push(']');
        at = s.end;
    }
    out.push_str(&text[at..]);
    std::borrow::Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit_id(bytes: &[u8]) -> Option<&'static str> {
        match scan(bytes) {
            ScanResult::Hit { pattern, .. } => Some(pattern),
            _ => None,
        }
    }

    #[test]
    fn catches_the_accidents_that_actually_happen() {
        assert_eq!(
            hit_id(b"AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\n"),
            Some("aws-access-key-id")
        );
        assert_eq!(
            hit_id(b"-----BEGIN RSA PRIVATE KEY-----\nMIIEow...\n"),
            Some("private-key-pem")
        );
        assert_eq!(
            hit_id(b"token = \"ghp_16C7e42F292c6912E7710c838347Ae178B4a\"\n"),
            Some("github-pat")
        );
        assert_eq!(
            hit_id(b"SLACK=xoxb-123456789012-abcdefghijkl\n"),
            Some("slack-bot-token")
        );
        assert_eq!(hit_id(b"key: sk-ant-api03-abcdef\n"), Some("anthropic-key"));
        assert_eq!(
            hit_id(b"STRIPE=sk_live_abcdef123456\n"),
            Some("stripe-secret-key")
        );
    }

    #[test]
    fn a_credentialed_database_url_is_a_hit() {
        assert_eq!(
            hit_id(b"DATABASE_URL=postgres://admin:s3cret@db.internal:5432/app\n"),
            Some("postgres-url-with-password")
        );
    }

    #[test]
    fn a_documented_connection_string_is_not() {
        // The false positive that would make people switch the scanner off.
        for benign in [
            &b"DATABASE_URL=postgres://localhost:5432/app_development\n"[..],
            &b"# see postgres://host/db for the format\n"[..],
            &b"url = \"postgres://app@db/app\"\n"[..],
        ] {
            assert_eq!(
                scan(benign),
                ScanResult::Clean,
                "false positive on {benign:?}"
            );
        }
    }

    #[test]
    fn ordinary_source_is_clean() {
        for src in [
            &b"fn main() { println!(\"hello\"); }\n"[..],
            &b"pub struct Key { pub id: u64 }\n"[..],
            &b"const AKI: &str = \"not a key\";\n"[..], // AKIA needs all four chars
            &b"let sk = compute();\n"[..],
            &b"import { npm } from './npm';\n"[..], // npm_ needs the underscore
            &b""[..],
        ] {
            assert_eq!(scan(src), ScanResult::Clean, "false positive on {src:?}");
        }
    }

    #[test]
    fn oversized_files_report_not_scanned_rather_than_clean() {
        // The distinction matters: "clean" is a claim we checked. Conflating the two is
        // how a tool ends up asserting a file was safe when it was never examined.
        let big = vec![b'a'; MAX_SCAN_BYTES + 1];
        assert_eq!(scan(&big), ScanResult::NotScanned);
        assert!(!scan(&big).is_hit());

        let at_limit = vec![b'a'; MAX_SCAN_BYTES];
        assert_eq!(scan(&at_limit), ScanResult::Clean);
    }

    #[test]
    fn binaries_are_skipped() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x00, 0x1a];
        png.extend_from_slice(b"AKIAIOSFODNN7EXAMPLE");
        assert_eq!(scan(&png), ScanResult::SkippedBinary);
    }

    #[test]
    fn a_key_at_the_very_end_of_a_file_is_still_found() {
        // Guards an off-by-one in the window search.
        let mut s = b"padding\n".repeat(100);
        s.extend_from_slice(b"ghp_");
        assert_eq!(hit_id(&s), Some("github-pat"));
    }

    #[test]
    fn pattern_ids_are_unique_and_stable() {
        // Ids are recorded in snapshot_omission.rule and surface to users, so they are
        // part of the interface.
        let ids: std::collections::BTreeSet<_> = PATTERNS.iter().map(|p| p.id).collect();
        assert_eq!(ids.len(), PATTERNS.len(), "duplicate pattern id");
        assert!(
            PATTERNS.iter().all(|p| !p.needle.is_empty()),
            "an empty needle would match everything"
        );
    }

    // --- redaction -------------------------------------------------------------------

    /// One sample token per pattern, each long enough to be a whole token.
    fn sample(id: &str) -> &'static str {
        match id {
            "private-key-pem" => {
                "-----BEGIN RSA PRIVATE KEY-----\nMIIEow\n-----END RSA PRIVATE KEY-----"
            }
            "aws-access-key-id" => "AKIAIOSFODNN7EXAMPLE",
            "aws-session-token" => "ASIAIOSFODNN7EXAMPLE",
            "github-pat" => "ghp_16C7e42F292c6912E7710c838347Ae178B4a",
            "github-pat-fine-grained" => "github_pat_11ABCDEFG0123456789_abcdef",
            "github-oauth" => "gho_16C7e42F292c6912E7710c838347Ae178B4a",
            "slack-bot-token" => "xoxb-123456789012-abcdefghijkl",
            "slack-user-token" => "xoxp-123456789012-abcdefghijkl",
            "openai-key" => "sk-proj-abcdef0123456789",
            "anthropic-key" => "sk-ant-api03-abcdef",
            "google-api-key" => "AIzaSyA-abcdefghijklmnop",
            "stripe-secret-key" => "sk_live_abcdef123456",
            "npm-token" => "npm_abcdefABCDEF0123456789",
            "postgres-url-with-password" => "postgres://u:p@h/db",
            "engram-device-token" => {
                "engd_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            }
            "postgresql-url-with-password" => "postgresql://admin:s3cret@db.internal:5432/app",
            other => panic!("no sample for {other}"),
        }
    }

    #[test]
    fn every_pattern_is_redacted_as_a_whole_token() {
        for p in PATTERNS.iter().chain(REDACT_ONLY) {
            let token = sample(p.id);
            // Newlines around the token, because a PEM span runs to the end of its END line.
            let text = format!("before\n{token}\nafter");
            let out = redact(&text);
            assert_eq!(
                out,
                format!("before\n[REDACTED:{}]\nafter", p.id),
                "pattern {}",
                p.id
            );
            assert!(!out.contains(token), "pattern {} left the token", p.id);
        }
    }

    #[test]
    fn the_span_starts_at_the_needle_and_stops_at_a_delimiter() {
        assert_eq!(
            redact("export AWS_KEY=AKIAIOSFODNN7EXAMPLE; next"),
            "export AWS_KEY=[REDACTED:aws-access-key-id]; next"
        );
        assert_eq!(
            redact("token=\"ghp_abc/def+ghi=\""),
            "token=\"[REDACTED:github-pat]\""
        );
        assert_eq!(
            find_spans("(ghp_abc)"),
            vec![Span {
                start: 1,
                end: 8,
                pattern: "github-pat"
            }]
        );
    }

    #[test]
    fn a_pem_block_runs_to_its_end_line_or_to_the_end_of_the_field() {
        let with_end =
            "key:\n-----BEGIN PRIVATE KEY-----\nAAAA\nBBBB\n-----END PRIVATE KEY-----\nthanks";
        assert_eq!(redact(with_end), "key:\n[REDACTED:private-key-pem]\nthanks");
        let without_end = "key:\n-----BEGIN PRIVATE KEY-----\nAAAA\nBBBB";
        assert_eq!(redact(without_end), "key:\n[REDACTED:private-key-pem]");
    }

    #[test]
    fn database_urls_are_redacted_only_with_a_password() {
        assert_eq!(
            redact("use postgres://u:p@h/db now"),
            "use [REDACTED:postgres-url-with-password] now"
        );
        assert_eq!(
            redact("use postgresql://u:p@h/db now"),
            "use [REDACTED:postgresql-url-with-password] now"
        );
        for benign in [
            "see postgres://localhost:5432/app_development",
            "see postgres://app@db/app",
            "see postgresql://host/db",
        ] {
            assert_eq!(redact(benign), benign);
        }
    }

    #[test]
    fn overlapping_spans_merge_into_one() {
        // The PEM body contains an AWS-shaped needle; one replacement, not two.
        let text = "-----BEGIN KEY-----\nAKIAIOSFODNN7EXAMPLE\n-----END KEY-----";
        let spans = find_spans(text);
        assert_eq!(spans.len(), 1, "{spans:?}");
        assert_eq!(spans[0].pattern, "private-key-pem");
        assert_eq!(redact(text), "[REDACTED:private-key-pem]");
        // A needle inside another token (`sk-ant-` inside a longer `sk-...`) merges too.
        assert_eq!(
            redact("x sk-ant-api03-AKIAxyz y"),
            "x [REDACTED:anthropic-key] y"
        );
    }

    #[test]
    fn attached_text_is_over_redacted_as_documented() {
        // `npm_install` is not a token, but `npm_` is the npm prefix: the whole word goes.
        // Accepted and documented (design §6.8, R-SYNC-5.4).
        assert_eq!(
            redact("ran scripts/npm_install.sh twice"),
            "ran scripts/[REDACTED:npm-token] twice"
        );
    }

    #[test]
    fn redaction_is_idempotent_and_borrows_clean_text() {
        let clean = "refactor the parser; no secrets here";
        assert!(matches!(redact(clean), std::borrow::Cow::Borrowed(_)));
        let mut all = String::new();
        for p in PATTERNS.iter().chain(REDACT_ONLY) {
            all.push_str(sample(p.id));
            all.push('\n');
        }
        all.push_str("ghp_x]AKIAy [AIzaz] npm_install é ünïcode");
        let once = redact(&all).into_owned();
        assert_eq!(redact(&once), once);
        for p in PATTERNS.iter().chain(REDACT_ONLY) {
            assert!(!once.contains(sample(p.id)), "{} survived: {once}", p.id);
        }
    }

    #[test]
    fn redact_only_patterns_do_not_change_what_capture_refuses() {
        assert_eq!(
            scan(sample("engram-device-token").as_bytes()),
            ScanResult::Clean
        );
        assert_eq!(scan(b"postgresql://localhost/db"), ScanResult::Clean);
        let ids: std::collections::BTreeSet<_> =
            PATTERNS.iter().chain(REDACT_ONLY).map(|p| p.id).collect();
        assert_eq!(ids.len(), PATTERNS.len() + REDACT_ONLY.len());
    }
}
