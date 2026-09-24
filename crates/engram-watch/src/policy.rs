//! The capture policy: what gets snapshotted, and why.
//!
//! Implements `engram_git::CapturePolicy`, so the watcher and the snapshotter reach the
//! same verdict for the same path. Two different answers there would mean the watcher
//! grouping a file into a burst that the snapshotter then silently refuses.
//!
//! # The security property
//!
//! Deny rules are **union-only across configuration levels**. A repo-committed
//! `engram.toml` may *add* deny rules; it can never remove a builtin one or widen the
//! tier beyond what the local config allows. Without that, a repository config becomes
//! an exfiltration vector for everyone who clones it — "check out this project, and your
//! tool copies my .env into git objects". [`PolicyConfig::merge_repo`] is the only way to
//! apply repo-supplied config and it enforces this by construction.
//!
//! # Order of checks
//!
//! Cheapest and most dangerous first, so an expensive check never runs on a path that a
//! path rule already refused:
//!
//! 1. builtin deny (path shape)
//! 2. configured deny (path shape, union of all levels)
//! 3. tier: tracked / untracked / ignored
//! 4. size gate
//! 5. secret scan — reads file contents, so it goes last, and only on first sight

use std::collections::HashSet;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use engram_core::OmissionReason;
use engram_git::entry::RelPath;
use engram_git::policy::{CapturePolicy, Decision, DenyList};

use crate::excludes::Excludes;
use crate::secrets::{self, ScanResult};

/// How much of the worktree to capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Tier {
    /// Only files git already tracks. The most conservative option.
    Tracked,
    /// Tracked files, plus untracked files that are not gitignored.
    ///
    /// The default. Covers the real gap — files an agent created that git has never seen
    /// — without wandering into `node_modules` and `.env` territory, which is where both
    /// the bulk and the secrets live.
    #[default]
    TrackedPlusUntracked,
    /// Also gitignored files, but only those matching an explicit allowlist.
    PlusIgnoredAllowlist,
}

impl Tier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tracked => "tracked",
            Self::TrackedPlusUntracked => "tracked_plus_untracked",
            Self::PlusIgnoredAllowlist => "plus_ignored_allowlist",
        }
    }
}

/// Effective capture policy configuration.
#[derive(Debug, Clone)]
pub struct PolicyConfig {
    pub tier: Tier,
    pub max_file_bytes: u64,
    pub secret_scan: bool,
    /// Additional deny patterns, matched against the final path component as a literal
    /// substring. Unioned across every configuration level.
    pub deny: Vec<String>,
    /// Gitignored paths captured anyway, matched as exact repo-relative paths.
    pub ignored_allowlist: Vec<String>,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            tier: Tier::default(),
            max_file_bytes: 2 * 1024 * 1024,
            secret_scan: true,
            deny: Vec::new(),
            ignored_allowlist: Vec::new(),
        }
    }
}

impl PolicyConfig {
    /// Apply repository-supplied configuration, narrowing only.
    ///
    /// The one function that may consume untrusted, version-controlled config. It cannot
    /// widen capture in any direction:
    ///
    /// - `deny` is unioned, never replaced.
    /// - `tier` may only become more conservative.
    /// - `max_file_bytes` may only shrink.
    /// - `secret_scan` may be enabled, never disabled.
    /// - `ignored_allowlist` from a repo is **ignored entirely**, since honouring it
    ///   would let a repository nominate its own gitignored files for capture.
    #[must_use]
    pub fn merge_repo(mut self, repo: &PolicyConfig) -> Self {
        self.tier = self.tier.min(repo.tier);
        self.max_file_bytes = self.max_file_bytes.min(repo.max_file_bytes);
        self.secret_scan = self.secret_scan || repo.secret_scan;
        for d in &repo.deny {
            if !self.deny.contains(d) {
                self.deny.push(d.clone());
            }
        }
        self
    }
}

/// Why a path was or was not captured. Backs `engram policy explain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    CapturedTracked,
    CapturedUntracked,
    CapturedIgnoredAllowlisted {
        rule: String,
    },
    DeniedBuiltin {
        rule: String,
    },
    DeniedConfigured {
        rule: String,
    },
    DeniedIgnored {
        detail: String,
    },
    DeniedUntrackedByTier,
    DeniedTooLarge {
        size: u64,
        limit: u64,
    },
    DeniedSecretScan {
        pattern: String,
        description: String,
    },
    NotScannedTooLarge,
}

impl Why {
    #[must_use]
    pub const fn is_captured(&self) -> bool {
        matches!(
            self,
            Self::CapturedTracked
                | Self::CapturedUntracked
                | Self::CapturedIgnoredAllowlisted { .. }
                | Self::NotScannedTooLarge
        )
    }

    /// One line a user can act on.
    #[must_use]
    pub fn explain(&self) -> String {
        match self {
            Self::CapturedTracked => "captured: tracked by git".to_owned(),
            Self::CapturedUntracked => "captured: untracked and not ignored".to_owned(),
            Self::CapturedIgnoredAllowlisted { rule } => {
                format!("captured: gitignored but allowlisted by `{rule}`")
            }
            Self::DeniedBuiltin { rule } => {
                format!("refused: builtin rule `{rule}` (cannot be disabled)")
            }
            Self::DeniedConfigured { rule } => format!("refused: configured deny `{rule}`"),
            Self::DeniedIgnored { detail } => format!("refused: {detail}"),
            Self::DeniedUntrackedByTier => "refused: untracked, and tier is `tracked`".to_owned(),
            Self::DeniedTooLarge { size, limit } => {
                format!("refused: {size} bytes exceeds max_file_bytes {limit}")
            }
            Self::DeniedSecretScan {
                pattern,
                description,
            } => format!("refused: contents look like a {description} (`{pattern}`)"),
            Self::NotScannedTooLarge => {
                "captured: too large to scan for secrets, so not scanned".to_owned()
            }
        }
    }
}

/// The real capture policy.
///
/// # Why the caches are behind `Mutex`
///
/// A capture decision is logically a pure function of (path, metadata, config, ignore state,
/// contents). The gitignore matchers and the remembered scan results are memoisation of that
/// function, not part of the answer — the textbook case for interior mutability.
///
/// `Mutex` rather than `RefCell` because the daemon shares one policy per worktree across
/// threads: the watch thread evaluates bursts while connection threads serve `policy explain`
/// and checkpoints. `RefCell` made `Policy` `!Sync` and the daemon would not compile with it,
/// which is the borrow checker pointing out a real sharing requirement rather than an
/// inconvenience. Contention is nil — these are microsecond critical sections.
///
/// It is also the safe choice here, and that was learned the hard way. An earlier version
/// implemented `CapturePolicy::decide` as a reduced `&self` variant that skipped the
/// gitignore and secret checks because they needed `&mut self`, on the reasoning that
/// this was "correct, just slower". It was not slower, it was **less safe**: a full scan
/// through that path captured gitignored files and credential-bearing source. Two
/// pipeline tests caught it. There is now exactly one implementation — [`Self::evaluate`]
/// — and `decide` is a projection of it, so the two cannot diverge again.
pub struct Policy {
    config: PolicyConfig,
    root: PathBuf,
    excludes: Mutex<Excludes>,
    /// Repo-relative paths in the git index. Empty in a repository with no commits, which
    /// is why the default tier still captures untracked files.
    tracked: HashSet<String>,
    /// Result of secret-scanning each path, so steady-state capture pays nothing.
    ///
    /// The *result*, not merely the fact of having scanned. Caching "already looked at
    /// this" was a real hole: the pipeline evaluates every path twice — once in the
    /// watcher to decide capturability, once in the snapshotter to stage it — so the
    /// second evaluation skipped the scan and captured the file. Caught by
    /// `tests/pipeline.rs`.
    scanned: Mutex<std::collections::HashMap<String, ScanMemo>>,
}

/// A remembered scan outcome.
#[derive(Debug, Clone)]
enum ScanMemo {
    /// Scanned and clean, at this stat identity. If the file changes it is scanned again,
    /// so a file that becomes a secret after first sight is still caught.
    Clean { size: u64, mtime_ns: i128 },
    /// Scanned and refused. **Sticky regardless of later content**, because failing closed
    /// is the only safe direction for a credential.
    Refused {
        pattern: String,
        description: String,
    },
}

/// Take a lock, recovering from poisoning.
///
/// A poisoned policy lock means some other thread panicked mid-evaluation. The cached data is
/// still structurally sound — it is a memo table — and refusing to capture because of an
/// unrelated panic would lose a restore point, so the lock is recovered rather than propagated.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Stat identity used to decide whether a `Clean` memo is still valid.
fn scan_identity(md: &Metadata) -> (u64, i128) {
    let mtime_ns = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i128);
    (md.len(), mtime_ns)
}

impl std::fmt::Debug for Policy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Policy")
            .field("tier", &self.config.tier)
            .field("tracked", &self.tracked.len())
            .field(
                "scanned",
                &self.scanned.lock().map(|s| s.len()).unwrap_or(0),
            )
            .finish_non_exhaustive()
    }
}

impl Policy {
    #[must_use]
    pub fn new(
        config: PolicyConfig,
        root: impl Into<PathBuf>,
        git_dir: &Path,
        tracked: HashSet<String>,
    ) -> Self {
        let root = root.into();
        let excludes = Excludes::new(root.clone(), git_dir);
        Self {
            config,
            root,
            excludes: Mutex::new(excludes),
            tracked,
            scanned: Mutex::new(std::collections::HashMap::new()),
        }
    }

    #[must_use]
    pub const fn config(&self) -> &PolicyConfig {
        &self.config
    }

    /// Drop cached gitignore matchers, after a `.gitignore` was written.
    pub fn invalidate_excludes(&self) {
        lock(&self.excludes).invalidate();
    }

    /// Forget which paths have been secret-scanned, so a rescan checks them again.
    pub fn reset_scan_memory(&self) {
        lock(&self.scanned).clear();
    }

    /// Replace the tracked set, after HEAD or the index moved.
    pub fn set_tracked(&mut self, tracked: HashSet<String>) {
        self.tracked = tracked;
    }

    /// The single capture decision, with its reasoning. Everything else projects from it.
    pub fn evaluate(&self, rel: &RelPath, md: &Metadata) -> Why {
        let path = rel.as_str();

        if let Some(rule) = DenyList::matching_rule(rel) {
            return Why::DeniedBuiltin { rule };
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        if let Some(rule) = self
            .config
            .deny
            .iter()
            .find(|d| name.contains(d.as_str()) || path.contains(d.as_str()))
        {
            return Why::DeniedConfigured { rule: rule.clone() };
        }

        let is_tracked = self.tracked.contains(path);
        if !is_tracked {
            match self.config.tier {
                Tier::Tracked => return Why::DeniedUntrackedByTier,
                Tier::TrackedPlusUntracked | Tier::PlusIgnoredAllowlist => {
                    let verdict = lock(&self.excludes).verdict(path, md.is_dir());
                    if verdict.is_ignored() {
                        let allowlisted = self.config.tier == Tier::PlusIgnoredAllowlist
                            && self.config.ignored_allowlist.iter().any(|a| a == path);
                        if allowlisted {
                            return Why::CapturedIgnoredAllowlisted {
                                rule: path.to_owned(),
                            };
                        }
                        return Why::DeniedIgnored {
                            detail: verdict.explain(),
                        };
                    }
                }
            }
        }

        if md.is_file() && md.len() > self.config.max_file_bytes {
            return Why::DeniedTooLarge {
                size: md.len(),
                limit: self.config.max_file_bytes,
            };
        }

        // Last, because it reads the file. A tracked file is skipped: it is already in
        // git's history, so refusing it now would protect nothing and would break the
        // user's ability to restore their own repository.
        if self.config.secret_scan && !is_tracked && md.is_file() {
            let identity = scan_identity(md);
            match lock(&self.scanned).get(path) {
                Some(ScanMemo::Refused {
                    pattern,
                    description,
                }) => {
                    return Why::DeniedSecretScan {
                        pattern: pattern.clone(),
                        description: description.clone(),
                    };
                }
                Some(ScanMemo::Clean { size, mtime_ns }) if (*size, *mtime_ns) == identity => {
                    // Unchanged since it was scanned clean. Nothing to do.
                    return if is_tracked {
                        Why::CapturedTracked
                    } else {
                        Why::CapturedUntracked
                    };
                }
                _ => {}
            }

            if md.len() as usize <= secrets::MAX_SCAN_BYTES {
                let abs = self.root.join(path);
                if let Ok(bytes) = std::fs::read(&abs) {
                    match secrets::scan(&bytes) {
                        ScanResult::Hit {
                            pattern,
                            description,
                        } => {
                            lock(&self.scanned).insert(
                                path.to_owned(),
                                ScanMemo::Refused {
                                    pattern: pattern.to_owned(),
                                    description: description.to_owned(),
                                },
                            );
                            return Why::DeniedSecretScan {
                                pattern: pattern.to_owned(),
                                description: description.to_owned(),
                            };
                        }
                        ScanResult::Clean | ScanResult::SkippedBinary => {
                            lock(&self.scanned).insert(
                                path.to_owned(),
                                ScanMemo::Clean {
                                    size: identity.0,
                                    mtime_ns: identity.1,
                                },
                            );
                        }
                        ScanResult::NotScanned => return Why::NotScannedTooLarge,
                    }
                }
            } else {
                return Why::NotScannedTooLarge;
            }
        }

        if is_tracked {
            Why::CapturedTracked
        } else {
            Why::CapturedUntracked
        }
    }
}

impl CapturePolicy for Policy {
    fn decide(&self, rel: &RelPath, md: &Metadata) -> Decision {
        decision_for(&self.evaluate(rel, md))
    }

    /// Whether to walk into a directory.
    ///
    /// Consults gitignore as well as the builtin list. Without that, a full scan descends
    /// into an ignored `node_modules` — one that is in `.gitignore` but not in the builtin
    /// directory list — and rejects its files one at a time, which is precisely the cost
    /// the design says pruning exists to avoid.
    fn descend(&self, rel: &RelPath) -> bool {
        if !DenyList::default().descend(rel) {
            return false;
        }
        if self.config.tier == Tier::Tracked {
            // Still descend: tracked files can live under any directory, ignored or not.
            return true;
        }
        !lock(&self.excludes).is_ignored(rel.as_str(), true)
    }
}

/// Convert a verdict into the snapshotter's decision.
#[must_use]
pub fn decision_for(why: &Why) -> Decision {
    match why {
        w if w.is_captured() => Decision::Capture,
        Why::DeniedBuiltin { rule } => Decision::Omit {
            reason: if rule.starts_with("builtin:dir:") {
                OmissionReason::DeniedPath
            } else {
                OmissionReason::DeniedSensitive
            },
            rule: Some(rule.clone()),
        },
        Why::DeniedConfigured { rule } => Decision::Omit {
            reason: OmissionReason::DeniedSensitive,
            rule: Some(rule.clone()),
        },
        Why::DeniedIgnored { detail } => Decision::Omit {
            reason: OmissionReason::DeniedPath,
            rule: Some(detail.clone()),
        },
        Why::DeniedUntrackedByTier => Decision::Omit {
            reason: OmissionReason::DeniedPath,
            rule: Some("tier:tracked".to_owned()),
        },
        Why::DeniedTooLarge { limit, .. } => Decision::Omit {
            reason: OmissionReason::TooLarge,
            rule: Some(format!("max_file_bytes:{limit}")),
        },
        Why::DeniedSecretScan { pattern, .. } => Decision::Omit {
            reason: OmissionReason::SecretScanHit,
            rule: Some(pattern.clone()),
        },
        // Unreachable: every captured variant is handled by the first arm.
        Why::CapturedTracked
        | Why::CapturedUntracked
        | Why::CapturedIgnoredAllowlisted { .. }
        | Why::NotScannedTooLarge => Decision::Capture,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".git/info")).unwrap();
            Self { dir }
        }
        fn write(&self, rel: &str, body: &[u8]) {
            let p = self.dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        fn policy(&self, config: PolicyConfig, tracked: &[&str]) -> Policy {
            Policy::new(
                config,
                self.dir.path(),
                &self.dir.path().join(".git"),
                tracked.iter().map(|s| (*s).to_owned()).collect(),
            )
        }
        fn evaluate(&self, p: &Policy, rel: &str) -> Why {
            let md = std::fs::symlink_metadata(self.dir.path().join(rel)).unwrap();
            p.evaluate(&RelPath::new(rel).unwrap(), &md)
        }
    }

    #[test]
    fn the_default_tier_captures_untracked_but_not_ignored() {
        let f = Fixture::new();
        f.write(".gitignore", b"*.log\nbuild/\n");
        f.write("src/main.rs", b"fn main() {}\n");
        f.write("src/new.rs", b"// created by an agent\n");
        f.write("debug.log", b"noise\n");
        f.write("build/out.o", b"\x01\x02");

        let p = f.policy(PolicyConfig::default(), &["src/main.rs"]);

        assert_eq!(f.evaluate(&p, "src/main.rs"), Why::CapturedTracked);
        assert_eq!(
            f.evaluate(&p, "src/new.rs"),
            Why::CapturedUntracked,
            "the gap this tool exists to close: files git has never seen"
        );
        assert!(!f.evaluate(&p, "debug.log").is_captured());
        assert!(!f.evaluate(&p, "build/out.o").is_captured());
    }

    #[test]
    fn the_tracked_tier_refuses_everything_untracked() {
        let f = Fixture::new();
        f.write("src/main.rs", b"x\n");
        f.write("src/new.rs", b"x\n");

        let p = f.policy(
            PolicyConfig {
                tier: Tier::Tracked,
                ..Default::default()
            },
            &["src/main.rs"],
        );
        assert_eq!(f.evaluate(&p, "src/main.rs"), Why::CapturedTracked);
        assert_eq!(f.evaluate(&p, "src/new.rs"), Why::DeniedUntrackedByTier);
    }

    #[test]
    fn an_allowlisted_ignored_file_is_captured_only_at_the_highest_tier() {
        let f = Fixture::new();
        f.write(".gitignore", b"config.local\n");
        f.write("config.local", b"setting=1\n");

        let default_tier = f.policy(PolicyConfig::default(), &[]);
        assert!(!f.evaluate(&default_tier, "config.local").is_captured());

        let allowlisted = f.policy(
            PolicyConfig {
                tier: Tier::PlusIgnoredAllowlist,
                ignored_allowlist: vec!["config.local".into()],
                ..Default::default()
            },
            &[],
        );
        assert!(f.evaluate(&allowlisted, "config.local").is_captured());
    }

    #[test]
    fn a_secret_in_ordinary_source_is_caught_by_content() {
        // No path rule can anticipate this, which is the whole reason the scanner exists.
        let f = Fixture::new();
        f.write(
            "src/config.rs",
            b"const KEY: &str = \"AKIAIOSFODNN7EXAMPLE\";\n",
        );

        let p = f.policy(PolicyConfig::default(), &[]);
        let why = f.evaluate(&p, "src/config.rs");
        assert!(!why.is_captured(), "got {why:?}");
        assert!(
            matches!(&why, Why::DeniedSecretScan { pattern, .. } if pattern == "aws-access-key-id"),
            "got {why:?}"
        );
        assert!(
            why.explain().contains("AWS access key id"),
            "{}",
            why.explain()
        );
    }

    #[test]
    fn a_tracked_file_is_not_secret_scanned() {
        // It is already in git history, so refusing it protects nothing — and refusing it
        // would break the user's ability to restore their own repository.
        let f = Fixture::new();
        f.write(
            "src/config.rs",
            b"const KEY: &str = \"AKIAIOSFODNN7EXAMPLE\";\n",
        );

        let p = f.policy(PolicyConfig::default(), &["src/config.rs"]);
        assert_eq!(f.evaluate(&p, "src/config.rs"), Why::CapturedTracked);
    }

    #[test]
    fn a_clean_result_is_cached_but_invalidated_when_the_file_changes() {
        let f = Fixture::new();
        f.write("a.rs", b"harmless\n");
        let p = f.policy(PolicyConfig::default(), &[]);
        assert_eq!(f.evaluate(&p, "a.rs"), Why::CapturedUntracked);

        // A file that becomes a secret after first sight must still be caught. The memo is
        // keyed on stat identity, so a write invalidates it.
        std::thread::sleep(std::time::Duration::from_millis(10));
        f.write("a.rs", b"AKIAIOSFODNN7EXAMPLE\n");
        let why = f.evaluate(&p, "a.rs");
        assert!(
            !why.is_captured(),
            "a modified file must be rescanned, got {why:?}"
        );
    }

    #[test]
    fn a_refusal_is_sticky_across_repeated_evaluation() {
        // The hole this closes: the pipeline evaluates every path twice — once in the
        // watcher to decide capturability, once in the snapshotter to stage it. An earlier
        // version cached "already scanned" rather than the verdict, so the second
        // evaluation skipped the scan and wrote the blob. Found by tests/pipeline.rs.
        let f = Fixture::new();
        f.write("creds.rs", b"const K: &str = \"AKIAIOSFODNN7EXAMPLE\";\n");
        let p = f.policy(PolicyConfig::default(), &[]);

        for attempt in 0..5 {
            let why = f.evaluate(&p, "creds.rs");
            assert!(
                matches!(why, Why::DeniedSecretScan { .. }),
                "attempt {attempt} captured a credential: {why:?}"
            );
        }
    }

    #[test]
    fn a_refusal_survives_the_content_being_cleaned_up() {
        // Failing closed. If the bytes that triggered a refusal are gone we could in
        // principle re-admit the file, but a credential that was on disk is a credential
        // that may still be in an editor buffer or a shell history, and the cost of being
        // wrong is unrecoverable. reset_scan_memory is the deliberate way back.
        let f = Fixture::new();
        f.write("creds.rs", b"AKIAIOSFODNN7EXAMPLE\n");
        let p = f.policy(PolicyConfig::default(), &[]);
        assert!(!f.evaluate(&p, "creds.rs").is_captured());

        std::thread::sleep(std::time::Duration::from_millis(10));
        f.write("creds.rs", b"// cleaned up\n");
        assert!(
            !f.evaluate(&p, "creds.rs").is_captured(),
            "a refusal must not silently lapse"
        );

        p.reset_scan_memory();
        assert!(
            f.evaluate(&p, "creds.rs").is_captured(),
            "and reset_scan_memory is the explicit way back"
        );
    }

    #[test]
    fn builtin_denies_outrank_everything_and_come_first() {
        let f = Fixture::new();
        f.write(".env", b"TOKEN=abc\n");
        // Even claiming it is tracked does not help: a tracked .env is still refused.
        let p = f.policy(PolicyConfig::default(), &[".env"]);
        let why = f.evaluate(&p, ".env");
        assert!(matches!(why, Why::DeniedBuiltin { .. }), "got {why:?}");
        assert!(why.explain().contains("cannot be disabled"));
    }

    #[test]
    fn repo_config_can_add_a_deny_but_never_remove_one() {
        // The exfiltration vector this guards: a repository shipping a config that widens
        // capture for everyone who clones it.
        let local = PolicyConfig {
            tier: Tier::TrackedPlusUntracked,
            max_file_bytes: 1024,
            secret_scan: true,
            deny: vec!["local-rule".into()],
            ignored_allowlist: vec![],
        };
        let hostile = PolicyConfig {
            tier: Tier::PlusIgnoredAllowlist,       // wants more
            max_file_bytes: u64::MAX,               // wants no size gate
            secret_scan: false,                     // wants the scanner off
            deny: vec!["repo-rule".into()],         // adds one, which is fine
            ignored_allowlist: vec![".env".into()], // wants its own gitignored files
        };

        let merged = local.merge_repo(&hostile);

        assert_eq!(
            merged.tier,
            Tier::TrackedPlusUntracked,
            "tier must not widen"
        );
        assert_eq!(merged.max_file_bytes, 1024, "size gate must not widen");
        assert!(
            merged.secret_scan,
            "the scanner must not be disableable by a repo"
        );
        assert!(
            merged.ignored_allowlist.is_empty(),
            "a repo must not nominate its own gitignored files for capture"
        );
        assert!(merged.deny.contains(&"local-rule".to_string()));
        assert!(
            merged.deny.contains(&"repo-rule".to_string()),
            "adding a deny is the one thing a repo may do"
        );
    }

    #[test]
    fn repo_config_may_narrow_the_tier() {
        let local = PolicyConfig::default();
        let cautious = PolicyConfig {
            tier: Tier::Tracked,
            max_file_bytes: 512,
            ..Default::default()
        };
        let merged = local.merge_repo(&cautious);
        assert_eq!(merged.tier, Tier::Tracked);
        assert_eq!(merged.max_file_bytes, 512);
    }

    #[test]
    fn merging_is_idempotent_and_order_independent_for_denies() {
        let a = PolicyConfig {
            deny: vec!["x".into()],
            ..Default::default()
        };
        let b = PolicyConfig {
            deny: vec!["y".into()],
            ..Default::default()
        };
        let once = a.clone().merge_repo(&b);
        let twice = once.clone().merge_repo(&b);
        assert_eq!(once.deny, twice.deny, "merging twice must not duplicate");
        let reversed = b.merge_repo(&a);
        let mut l = once.deny.clone();
        let mut r = reversed.deny.clone();
        l.sort();
        r.sort();
        assert_eq!(l, r);
    }

    #[test]
    fn oversized_files_are_refused_with_the_numbers_in_the_message() {
        let f = Fixture::new();
        f.write("big.bin", &vec![0u8; 5000]);
        let p = f.policy(
            PolicyConfig {
                max_file_bytes: 1024,
                ..Default::default()
            },
            &[],
        );
        let why = f.evaluate(&p, "big.bin");
        assert_eq!(
            why,
            Why::DeniedTooLarge {
                size: 5000,
                limit: 1024
            }
        );
        assert!(why.explain().contains("5000"));
        assert!(why.explain().contains("1024"));
    }

    #[test]
    fn every_verdict_maps_to_a_decision_consistently() {
        // decision_for and Why::is_captured must never disagree, or the snapshotter and
        // `policy explain` would tell a user different things.
        let cases = [
            Why::CapturedTracked,
            Why::CapturedUntracked,
            Why::CapturedIgnoredAllowlisted { rule: "x".into() },
            Why::NotScannedTooLarge,
            Why::DeniedBuiltin {
                rule: "builtin:file:.env".into(),
            },
            Why::DeniedBuiltin {
                rule: "builtin:dir:target".into(),
            },
            Why::DeniedConfigured { rule: "x".into() },
            Why::DeniedIgnored { detail: "x".into() },
            Why::DeniedUntrackedByTier,
            Why::DeniedTooLarge { size: 2, limit: 1 },
            Why::DeniedSecretScan {
                pattern: "p".into(),
                description: "d".into(),
            },
        ];
        for why in cases {
            let captured = matches!(decision_for(&why), Decision::Capture);
            assert_eq!(
                captured,
                why.is_captured(),
                "{why:?} disagrees: decision says captured={captured}"
            );
            assert!(!why.explain().is_empty());
        }
    }
}
