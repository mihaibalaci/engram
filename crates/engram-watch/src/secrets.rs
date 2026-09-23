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
}
