//! The capture decision, as a trait.
//!
//! The real policy engine — tiers, gitignore, the builtin deny list, the secret scan,
//! union-only widening across config levels — is step 3's work and belongs with the
//! watcher, which needs the same gitignore state. This crate only needs to *ask*.
//!
//! [`DenyList`] implements enough of it to test the snapshotter's handling of refusals
//! and to make the benchmarks realistic, and it carries the builtin deny patterns so
//! they are written down and tested from the start rather than bolted on later.

use std::fs::Metadata;

use engram_core::OmissionReason;

use crate::entry::RelPath;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Capture,
    Omit {
        reason: OmissionReason,
        rule: Option<String>,
    },
}

impl Decision {
    fn omit(reason: OmissionReason, rule: impl Into<String>) -> Self {
        Self::Omit {
            reason,
            rule: Some(rule.into()),
        }
    }
}

pub trait CapturePolicy {
    /// Whether to capture this entry.
    fn decide(&self, rel: &RelPath, md: &Metadata) -> Decision;

    /// Whether to descend into this directory.
    ///
    /// Pruning here rather than rejecting each file inside is what keeps a full scan
    /// from being dominated by `node_modules`.
    fn descend(&self, rel: &RelPath) -> bool;
}

/// Lets a policy be shared rather than moved into a [`crate::Snapshotter`].
///
/// The daemon holds one policy per worktree — it owns the gitignore matchers and the
/// secret-scan memory, which must survive across captures — so every capture borrowing it
/// is the normal case, not the exception.
impl<P: CapturePolicy + ?Sized> CapturePolicy for &P {
    fn decide(&self, rel: &RelPath, md: &Metadata) -> Decision {
        (**self).decide(rel, md)
    }
    fn descend(&self, rel: &RelPath) -> bool {
        (**self).descend(rel)
    }
}

/// Captures everything. Benchmarks and tests that are not about policy.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureAll;

impl CapturePolicy for CaptureAll {
    fn decide(&self, _rel: &RelPath, _md: &Metadata) -> Decision {
        Decision::Capture
    }
    fn descend(&self, _rel: &RelPath) -> bool {
        true
    }
}

/// Builtin deny patterns for secret-shaped and bulk paths.
///
/// From `docs/DESIGN-PHASE1.md` §5. These are the floor: configuration may *add* deny
/// rules but can never remove one of these, because a repo-committed config that could
/// widen capture would be an exfiltration vector for everyone who clones it.
pub const BUILTIN_DENY_FILES: &[&str] = &[
    ".env",
    ".git-credentials",
    ".netrc",
    ".npmrc",
    ".pypirc",
    "credentials",
];

/// Suffix patterns, matched against the final path component.
pub const BUILTIN_DENY_SUFFIXES: &[&str] = &[
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".jks",
    ".keystore",
    ".tfstate",
    ".tfstate.backup",
];

/// Prefix patterns, matched against the final path component.
pub const BUILTIN_DENY_PREFIXES: &[&str] = &[".env.", "id_rsa", "id_ecdsa", "id_ed25519"];

/// Directories never descended into.
pub const BUILTIN_DENY_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
    ".terraform",
    ".next",
    ".turbo",
    "dist",
    "build",
    ".ssh",
    ".aws",
];

/// Files exempted from the deny list because they exist to be committed.
pub const BUILTIN_ALLOW_FILES: &[&str] = &[".env.example", ".env.sample", ".env.template"];

/// The builtin deny list plus a size gate.
#[derive(Debug, Clone)]
pub struct DenyList {
    pub max_file_bytes: u64,
}

impl Default for DenyList {
    fn default() -> Self {
        Self {
            max_file_bytes: 2 * 1024 * 1024,
        }
    }
}

impl DenyList {
    /// Which builtin rule refuses this path, if any.
    #[must_use]
    pub fn matching_rule(rel: &RelPath) -> Option<String> {
        let name = rel.as_str().rsplit('/').next().unwrap_or(rel.as_str());

        if BUILTIN_ALLOW_FILES.contains(&name) {
            return None;
        }
        if BUILTIN_DENY_FILES.contains(&name) {
            return Some(format!("builtin:file:{name}"));
        }
        if let Some(s) = BUILTIN_DENY_SUFFIXES.iter().find(|s| name.ends_with(**s)) {
            return Some(format!("builtin:suffix:{s}"));
        }
        if let Some(p) = BUILTIN_DENY_PREFIXES.iter().find(|p| name.starts_with(**p)) {
            return Some(format!("builtin:prefix:{p}"));
        }
        if let Some(d) = rel.components().find(|c| BUILTIN_DENY_DIRS.contains(c)) {
            return Some(format!("builtin:dir:{d}"));
        }
        None
    }
}

impl CapturePolicy for DenyList {
    fn decide(&self, rel: &RelPath, md: &Metadata) -> Decision {
        if let Some(rule) = Self::matching_rule(rel) {
            let reason = if rule.starts_with("builtin:dir:") {
                OmissionReason::DeniedPath
            } else {
                OmissionReason::DeniedSensitive
            };
            return Decision::omit(reason, rule);
        }
        // Symlinks are captured as their target string regardless of the target's size.
        if md.is_file() && md.len() > self.max_file_bytes {
            return Decision::omit(
                OmissionReason::TooLarge,
                format!("max_file_bytes:{}", self.max_file_bytes),
            );
        }
        Decision::Capture
    }

    fn descend(&self, rel: &RelPath) -> bool {
        let name = rel.as_str().rsplit('/').next().unwrap_or(rel.as_str());
        !BUILTIN_DENY_DIRS.contains(&name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    #[test]
    fn refuses_secret_shaped_paths() {
        for path in [
            ".env",
            ".env.local",
            ".env.production",
            "config/.env",
            "certs/server.pem",
            "certs/server.key",
            "keystore.jks",
            "infra/terraform.tfstate",
            "infra/terraform.tfstate.backup",
            "home/id_rsa",
            "home/id_ed25519",
            ".npmrc",
            ".netrc",
            "aws/credentials",
        ] {
            assert!(
                DenyList::matching_rule(&rel(path)).is_some(),
                "{path} must be refused"
            );
        }
    }

    #[test]
    fn allows_the_files_that_exist_to_be_committed() {
        for path in [".env.example", ".env.sample", "docs/.env.template"] {
            assert!(
                DenyList::matching_rule(&rel(path)).is_none(),
                "{path} is meant to be in the repo"
            );
        }
    }

    #[test]
    fn allows_ordinary_source() {
        for path in [
            "src/main.rs",
            "README.md",
            "Cargo.toml",
            ".gitignore",
            "src/keyboard.rs",
            "src/monkey.rs",
        ] {
            assert!(
                DenyList::matching_rule(&rel(path)).is_none(),
                "{path} must be captured"
            );
        }
    }

    #[test]
    fn does_not_descend_into_bulk_directories() {
        let p = DenyList::default();
        for dir in ["node_modules", "target", "a/b/node_modules", ".venv"] {
            assert!(!p.descend(&rel(dir)), "{dir} must be pruned, not walked");
        }
        for dir in ["src", "crates/engram-git", "tests"] {
            assert!(p.descend(&rel(dir)));
        }
    }

    #[test]
    fn a_denied_directorys_contents_are_refused_even_if_reached_directly() {
        // The watcher can name a path inside a pruned directory, so `decide` must
        // refuse it independently of `descend`.
        assert!(DenyList::matching_rule(&rel("node_modules/left-pad/index.js")).is_some());
        assert!(DenyList::matching_rule(&rel("target/debug/build.rs")).is_some());
    }

    #[test]
    fn distinguishes_sensitive_from_bulk_in_the_recorded_reason() {
        // Both are refusals, but "we skipped your build output" and "we skipped
        // something that looked like a secret" are different messages to a user.
        let dir_rule = DenyList::matching_rule(&rel("node_modules/x.js")).unwrap();
        assert!(dir_rule.starts_with("builtin:dir:"));
        let secret_rule = DenyList::matching_rule(&rel(".env.local")).unwrap();
        assert!(secret_rule.starts_with("builtin:prefix:"));
    }
}
