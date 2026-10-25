//! Session adapters: reading what agents already wrote down.
//!
//! # Why this exists
//!
//! Engram's MCP path is the guaranteed one, but it only works with agents that speak it.
//! Everything else — Claude Code without the MCP server configured, Cursor's agent, a
//! colleague's aider session — produced bursts with `attribution = 'none'` and no title,
//! which is IDE local history with extra steps. `docs/DESIGN-PHASE1.md` §7 named these
//! two adapters and the `adapter_cursor` table was in the schema from migration 0001,
//! but nothing was ever implemented. This is that.
//!
//! # The honesty constraint
//!
//! An adapter reads a private, undocumented file format belonging to someone else's
//! product. It will break. Three rules follow, and they are not negotiable:
//!
//! 1. **A parse failure is data, not an error.** Unreadable lines are counted into
//!    `adapter_cursor.parse_failures` and skipped. An adapter must never be able to take
//!    the daemon down or abort a sync.
//! 2. **Attribution from an adapter is `adapter_window`, confidence 50, for ever.** It is
//!    a time-overlap argument, not a declaration, and `engram_core::attribute` already
//!    refuses to let weak evidence stack. A burst that an agent *declared* is never
//!    overwritten by a guess.
//! 3. **Adapters only ever add.** No adapter deletes or reassigns anything a stronger
//!    signal established.
//!
//! # Discovery is by content, not by filename
//!
//! Claude Code encodes the project path into a directory name by replacing separators
//! with dashes, which is lossy and has changed across versions. Rather than reproduce
//! that encoding and silently miss sessions when it changes, the adapter reads the `cwd`
//! recorded inside each session and matches on that. Slower, and correct.
//!
//! # Status
//!
//! The parsing is covered by fixtures derived from published format documentation. It has
//! **not** been validated against a live installation of either product on this machine —
//! neither `~/.claude` nor Cursor's storage exists here. `unavailable` in the report is
//! how that shows up to a user rather than looking like "no sessions found".

pub mod claude_code;
pub mod cursor;

use std::path::{Path, PathBuf};

use engram_core::{Attribution, Micros, OutboxKind, RepoId};
use engram_rpc::AdapterStatus;
use rusqlite::{Connection, OptionalExtension, params};

use crate::sync_gate::{self, Decision};

/// Longest span a single session is allowed to claim when its end is still unknown.
///
/// An open session would otherwise keep adopting every later burst for ever, including
/// work done the next morning by a human. Four hours is generous for one agent task and
/// short enough that a forgotten terminal does not rewrite tomorrow's history.
pub const MAX_OPEN_SESSION: i64 = 4 * 3_600 * 1_000_000;

/// One unit of work an adapter found in a session log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIntent {
    /// `claude_code` | `cursor`.
    pub adapter: &'static str,
    /// The agent name as it should appear in the timeline.
    pub agent: &'static str,
    /// Natural key from the source. The `intent_source_ref_uq` index makes re-ingest of
    /// an append-only log idempotent on this.
    pub source_ref: String,
    pub session_id: Option<String>,
    pub title: String,
    pub body: Option<String>,
    pub model: Option<String>,
    pub started_at: Micros,
    /// `None` while the session is still open.
    pub ended_at: Option<Micros>,
}

/// Where a source was last read up to.
#[derive(Debug, Clone, Default)]
pub struct Resume {
    pub byte_offset: u64,
    /// Checksum of the first bytes. Detects truncation and rotation, which inode identity
    /// does not: an editor that rewrites a file in place keeps the inode and invalidates
    /// every offset.
    pub head_checksum: String,
    pub last_event_at: Option<Micros>,
    pub parse_failures: u32,
}

/// The result of reading one source.
#[derive(Debug, Clone, Default)]
pub struct Batch {
    pub sessions: Vec<SessionIntent>,
    pub next: Resume,
    pub parse_failures: u32,
}

#[derive(Debug)]
pub enum AdapterError {
    /// The product is not installed, or its storage is not where we look.
    NotPresent(String),
    /// Present but unreadable: permissions, a lock, a corrupt database.
    Unreadable(String),
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPresent(s) => write!(f, "not present: {s}"),
            Self::Unreadable(s) => write!(f, "unreadable: {s}"),
        }
    }
}

/// One agent's on-disk session history.
pub trait SessionAdapter {
    fn name(&self) -> &'static str;

    /// Files or databases that may hold sessions for this repository.
    ///
    /// Returning an empty list means "this agent left nothing here", which is different
    /// from [`AdapterError::NotPresent`] meaning "this agent is not installed".
    fn sources(&self, repo_root: &Path) -> Result<Vec<PathBuf>, AdapterError>;

    /// Sessions in one source that start after `resume`.
    fn read(
        &self,
        source: &Path,
        repo_root: &Path,
        resume: &Resume,
    ) -> Result<Batch, AdapterError>;
}

/// Every adapter, in a fixed order.
#[must_use]
pub fn all() -> Vec<Box<dyn SessionAdapter>> {
    vec![
        Box::new(claude_code::ClaudeCode::new()),
        Box::new(cursor::Cursor::new()),
    ]
}

/// Read every adapter's sources for one repo and ingest what they describe.
///
/// Never returns an error: an adapter that cannot run reports `unavailable` and the
/// others still run. A sync that fails wholesale because one vendor changed a path is a
/// sync nobody will leave enabled.
///
/// `outbox` is the caller's sync-gate decision for this repository, computed once before the
/// pass: every intent this pass writes and every burst it newly adopts gets an outbox
/// reference inside the same `ingest` transaction when it says so (design §4.1).
pub fn sync(
    conn: &Connection,
    repo: RepoId,
    repo_root: &Path,
    outbox: Decision,
) -> Vec<AdapterStatus> {
    let mut out = Vec::new();

    for adapter in all() {
        let name = adapter.name();
        let mut status = AdapterStatus {
            name: name.to_owned(),
            sources: 0,
            intents_created: 0,
            intents_updated: 0,
            bursts_attributed: 0,
            parse_failures: 0,
            unavailable: None,
            enqueued: 0,
        };

        let sources = match adapter.sources(repo_root) {
            Ok(s) => s,
            Err(e) => {
                status.unavailable = Some(e.to_string());
                out.push(status);
                continue;
            }
        };
        status.sources = u32::try_from(sources.len()).unwrap_or(u32::MAX);

        for source in &sources {
            let resume = load_resume(conn, name, source).unwrap_or_default();
            let batch = match adapter.read(source, repo_root, &resume) {
                Ok(b) => b,
                Err(e) => {
                    // One unreadable file must not stop the rest. Recorded so a user can
                    // see it in `engram adapters` rather than wondering why a session is
                    // missing.
                    tracing::debug!(adapter = name, source = %source.display(), %e, "skipping source");
                    status.parse_failures += 1;
                    continue;
                }
            };
            status.parse_failures += batch.parse_failures;

            for session in &batch.sessions {
                match ingest(conn, repo, session, outbox) {
                    Ok(Ingested {
                        created,
                        attributed,
                        enqueued,
                    }) => {
                        if created {
                            status.intents_created += 1;
                        } else {
                            status.intents_updated += 1;
                        }
                        status.bursts_attributed += attributed;
                        status.enqueued += enqueued;
                    }
                    Err(e) => {
                        tracing::warn!(adapter = name, %e, "could not ingest session");
                        status.parse_failures += 1;
                    }
                }
            }

            if let Err(e) = save_resume(conn, name, source, repo, &batch.next) {
                // Losing a cursor costs a re-read, and re-reads are idempotent because of
                // `source_ref`. Worth a log, not worth failing.
                tracing::warn!(adapter = name, %e, "could not save adapter cursor");
            }
        }

        out.push(status);
    }

    out
}

struct Ingested {
    created: bool,
    attributed: u32,
    /// New outbox rows (a touch of an existing pending row is not counted).
    enqueued: u32,
}

/// Write one session as an intent, and adopt the unattributed bursts it overlaps.
fn ingest(
    conn: &Connection,
    repo: RepoId,
    s: &SessionIntent,
    outbox: Decision,
) -> rusqlite::Result<Ingested> {
    let tx = conn.unchecked_transaction()?;

    let existing: Option<engram_core::IntentId> = tx
        .query_row(
            "SELECT id FROM intent
              WHERE source = 'adapter' AND adapter = ?1 AND source_ref = ?2",
            params![s.adapter, s.source_ref],
            |r| r.get(0),
        )
        .optional()?;

    let now = Micros::now();
    let (id, created) = match existing {
        Some(id) => {
            // Re-read of an append-only log. Only the end can have moved, and the title
            // can have been truncated on a partial first read.
            tx.execute(
                "UPDATE intent
                    SET ended_at = COALESCE(?2, ended_at),
                        status = CASE WHEN ?2 IS NULL THEN status ELSE 'closed' END,
                        title = ?3,
                        updated_at = ?4
                  WHERE id = ?1",
                params![id, s.ended_at, s.title, now],
            )?;
            (id, false)
        }
        None => {
            let id = engram_core::IntentId::new();
            // The nearest snapshot at or before the session started. Adapter intents have
            // no pre-image of their own — nobody told us they were beginning — so
            // `restore --before` would be unusable without this. It is an approximation
            // and the confidence of 50 on the row is what says so.
            let before: Option<String> = tx
                .query_row(
                    "SELECT id FROM snapshot
                      WHERE repo_id = ?1 AND created_at <= ?2
                      ORDER BY created_at DESC LIMIT 1",
                    params![repo, s.started_at],
                    |r| r.get(0),
                )
                .optional()?;

            tx.execute(
                "INSERT INTO intent(id, repo_id, title, body, source, adapter, source_ref,
                                    agent, model, session_id, status, confidence,
                                    before_snapshot_id, started_at, ended_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'adapter', ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                         ?14, ?15)",
                params![
                    id,
                    repo,
                    s.title,
                    s.body,
                    s.adapter,
                    s.source_ref,
                    s.agent,
                    s.model,
                    s.session_id,
                    if s.ended_at.is_some() {
                        "closed"
                    } else {
                        "open"
                    },
                    i64::from(Attribution::AdapterWindow.default_confidence()),
                    before,
                    s.started_at,
                    s.ended_at,
                    now,
                ],
            )?;
            (id, true)
        }
    };

    // Adopt bursts inside the window that nothing stronger has claimed. `attribution =
    // 'none'` is the guard that matters: a burst the agent declared over MCP must never
    // be downgraded to a time-overlap guess.
    let until = s
        .ended_at
        .unwrap_or(Micros(s.started_at.0 + MAX_OPEN_SESSION));
    // `RETURNING id` names exactly the bursts this statement adopted, so only they are
    // re-sent with their new attribution; bursts adopted by an earlier pass are not.
    let adopted: Vec<String> = tx
        .prepare(
            "UPDATE burst
                SET intent_id = ?1, attribution = 'adapter_window', attribution_confidence = ?2
              WHERE repo_id = ?3
                AND intent_id IS NULL
                AND attribution = 'none'
                AND opened_at >= ?4
                AND opened_at <= ?5
            RETURNING id",
        )?
        .query_map(
            params![
                id,
                i64::from(Attribution::AdapterWindow.default_confidence()),
                repo,
                s.started_at,
                until,
            ],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;

    let mut enqueued =
        sync_gate::write(&tx, outbox, repo, OutboxKind::Intent, &id.to_string(), now)
            .map_err(store_error)?;
    for burst in &adopted {
        enqueued += sync_gate::write(&tx, outbox, repo, OutboxKind::Burst, burst, now)
            .map_err(store_error)?;
    }

    tx.commit()?;
    Ok(Ingested {
        created,
        attributed: u32::try_from(adopted.len()).unwrap_or(u32::MAX),
        enqueued,
    })
}

/// `sync_gate::write` returns a store error; `ingest` speaks rusqlite. The only store error
/// it can produce is an SQLite one, and anything else is reported as a failed statement so
/// the transaction still rolls back.
fn store_error(e: engram_store::Error) -> rusqlite::Error {
    match e {
        engram_store::Error::Sqlite(e) => e,
        other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
    }
}

fn load_resume(conn: &Connection, adapter: &str, source: &Path) -> rusqlite::Result<Resume> {
    conn.query_row(
        "SELECT byte_offset, head_checksum, last_event_at, parse_failures
           FROM adapter_cursor WHERE adapter = ?1 AND source_path = ?2",
        params![adapter, source.to_string_lossy()],
        |r| {
            Ok(Resume {
                byte_offset: u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
                head_checksum: r.get(1)?,
                last_event_at: r.get(2)?,
                parse_failures: u32::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
            })
        },
    )
}

fn save_resume(
    conn: &Connection,
    adapter: &str,
    source: &Path,
    repo: RepoId,
    r: &Resume,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO adapter_cursor(adapter, source_path, repo_id, byte_offset, head_checksum,
                                    last_event_at, last_read_at, parse_failures)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(adapter, source_path) DO UPDATE SET
             repo_id = excluded.repo_id,
             byte_offset = excluded.byte_offset,
             head_checksum = excluded.head_checksum,
             last_event_at = excluded.last_event_at,
             last_read_at = excluded.last_read_at,
             parse_failures = excluded.parse_failures",
        params![
            adapter,
            source.to_string_lossy(),
            repo,
            i64::try_from(r.byte_offset).unwrap_or(i64::MAX),
            r.head_checksum,
            r.last_event_at,
            Micros::now(),
            i64::from(r.parse_failures),
        ],
    )?;
    Ok(())
}

/// Bytes covered by the head checksum, at most.
const HEAD_WINDOW: usize = 4_096;

/// Checksum of a file's leading bytes, as `adapter_cursor.head_checksum`.
///
/// Its only job is to notice that the bytes a byte offset was measured against are no longer
/// there — truncation, or a rewrite in place, neither of which changes the inode.
///
/// The prefix length is stored alongside the hash, and that detail is load-bearing. Hashing
/// "the first `min(len, 4096)` bytes" and comparing two such values fails for any file
/// shorter than the window: appending a line changes the region covered, so every append
/// looked like a rotation and forced a full re-read of the whole transcript. Recording the
/// length lets [`head_matches`] re-hash *the same* prefix later, so an append compares equal
/// and a rewrite does not.
#[must_use]
pub fn head_checksum(bytes: &[u8]) -> String {
    let n = bytes.len().min(HEAD_WINDOW);
    format!("{:016x}:{n}", fnv1a(&bytes[..n]))
}

/// Does `bytes` still begin with the content `stored` was computed over?
///
/// A malformed or empty stored value returns false, which means "re-read from the start" —
/// the safe direction, since re-reading is idempotent and skipping is not.
#[must_use]
pub fn head_matches(bytes: &[u8], stored: &str) -> bool {
    let Some((hash, len)) = stored.split_once(':') else {
        return false;
    };
    let Ok(len) = len.parse::<usize>() else {
        return false;
    };
    if bytes.len() < len {
        // The file shrank: whatever the offset pointed at is gone.
        return false;
    }
    format!("{:016x}", fnv1a(&bytes[..len])) == hash
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Whether `path` is inside `root`, for matching a session's recorded directory against
/// the repository being synced.
///
/// Compares canonicalised paths when possible: `/tmp` is a symlink to `/private/tmp` on
/// macOS, and a textual comparison would miss every session there.
#[must_use]
pub fn is_within(path: &Path, root: &Path) -> bool {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let (path, root) = (real(path), real(root));
    path == root || path.starts_with(&root)
}

/// Parse an RFC 3339 / ISO 8601 timestamp into microseconds.
///
/// Hand-written rather than pulling in a date-time crate, because the input is a machine
/// -generated fixed shape: `2026-03-08T12:00:00.615Z` or with a `±HH:MM` offset. Returns
/// `None` on anything it does not recognise, and the caller counts that as a parse
/// failure rather than guessing a time.
#[must_use]
pub fn parse_rfc3339(s: &str) -> Option<Micros> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let num = |from: usize, to: usize| s.get(from..to)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);

    let mut micros = 0i64;
    let mut rest = &s[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits: String = frac.chars().take_while(char::is_ascii_digit).collect();
        rest = &rest[digits.len() + 1..];
        // Right-pad to six digits so ".615" is 615000 µs rather than 615.
        let mut padded = digits.clone();
        padded.truncate(6);
        while padded.len() < 6 {
            padded.push('0');
        }
        micros = padded.parse().ok()?;
    }

    let offset_secs = match rest.as_bytes().first() {
        None | Some(b'Z' | b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            let oh = rest.get(1..3)?.parse::<i64>().ok()?;
            let om = rest
                .get(4..6)
                .and_then(|m| m.parse::<i64>().ok())
                .or_else(|| rest.get(3..5).and_then(|m| m.parse::<i64>().ok()))
                .unwrap_or(0);
            let total = oh * 3_600 + om * 60;
            if *sign == b'-' { total } else { -total }
        }
        _ => return None,
    };

    let days = days_from_civil(y, mo, d)?;
    let secs = days * 86_400 + h * 3_600 + mi * 60 + sec + offset_secs;
    Some(Micros(secs.saturating_mul(1_000_000).saturating_add(micros)))
}

/// Days since 1970-01-01 for a proleptic Gregorian date. Howard Hinnant's algorithm.
fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// `ingest` and the sync outbox (design §4.1, AC-11): the intent, the adopted bursts and
/// their outbox references commit together or not at all.
#[cfg(test)]
mod outbox_tests {
    use super::*;
    use engram_core::BurstId;
    use engram_store::Store;

    fn fx() -> (Store, RepoId, BurstId) {
        let store = Store::open_in_memory().unwrap();
        let repo = RepoId::new();
        let c = store.conn();
        c.execute(
            "INSERT INTO repo(id, root_path, git_dir, common_dir, policy_json, policy_hash,
                              created_at, updated_at)
             VALUES (?1, '/w', '/w/.git', '/w/.git', '{}', 'p', 0, 0)",
            [repo],
        )
        .unwrap();
        engram_store::sync_config::enable_repo(c, repo, None, "w", Micros(0)).unwrap();
        let burst = BurstId::new();
        c.execute(
            "INSERT INTO burst(id, repo_id, opened_at) VALUES (?1, ?2, 150)",
            params![burst, repo],
        )
        .unwrap();
        (store, repo, burst)
    }

    fn session() -> SessionIntent {
        SessionIntent {
            adapter: "claude_code",
            agent: "claude-code",
            source_ref: "session-1".into(),
            session_id: Some("s".into()),
            title: "refactor".into(),
            body: Some("prompt".into()),
            model: None,
            started_at: Micros(100),
            ended_at: Some(Micros(200)),
        }
    }

    fn outbox(c: &Connection) -> Vec<(String, i64)> {
        let mut stmt = c
            .prepare("SELECT kind, touch FROM sync_outbox ORDER BY seq")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    fn count(c: &Connection, q: &str) -> i64 {
        c.query_row(q, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_failed_reference_rolls_back_the_intent_and_the_adoption() {
        let (store, repo, _) = fx();
        let c = store.conn();
        c.execute_batch(
            "CREATE TEMP TRIGGER fail_outbox BEFORE INSERT ON sync_outbox
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
        assert!(ingest(c, repo, &session(), Decision::Enqueue).is_err());
        assert_eq!(count(c, "SELECT COUNT(*) FROM intent"), 0);
        assert_eq!(
            count(c, "SELECT COUNT(*) FROM burst WHERE attribution = 'none'"),
            1,
            "the adoption rolled back"
        );
        assert!(outbox(c).is_empty());
    }

    #[test]
    fn the_intent_and_each_newly_adopted_burst_are_enqueued() {
        let (store, repo, _) = fx();
        let c = store.conn();
        let got = ingest(c, repo, &session(), Decision::Enqueue).unwrap();
        assert_eq!((got.created, got.attributed, got.enqueued), (true, 1, 2));
        assert_eq!(
            outbox(c),
            vec![("intent".to_owned(), 0), ("burst".to_owned(), 0)]
        );
    }

    #[test]
    fn a_re_read_touches_the_intent_and_does_not_re_send_adopted_bursts() {
        let (store, repo, _) = fx();
        let c = store.conn();
        ingest(c, repo, &session(), Decision::Enqueue).unwrap();
        let again = ingest(c, repo, &session(), Decision::Enqueue).unwrap();
        assert_eq!(
            (again.created, again.attributed, again.enqueued),
            (false, 0, 0)
        );
        assert_eq!(
            outbox(c),
            vec![("intent".to_owned(), 1), ("burst".to_owned(), 0)],
            "one touch on the intent, the burst untouched"
        );
    }

    #[test]
    fn skip_writes_no_reference() {
        let (store, repo, _) = fx();
        let c = store.conn();
        let got = ingest(c, repo, &session(), Decision::Skip).unwrap();
        assert_eq!((got.created, got.attributed, got.enqueued), (true, 1, 0));
        assert!(outbox(c).is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_timestamp_shapes_agents_actually_write() {
        // Claude Code writes millisecond precision with a Z.
        let a = parse_rfc3339("2026-03-08T12:00:00.615Z").unwrap();
        assert_eq!(a.0 % 1_000_000, 615_000, "milliseconds must not become micros");

        let b = parse_rfc3339("2026-03-08T12:00:00Z").unwrap();
        assert_eq!(b.0, a.0 - 615_000);

        // An offset must be applied, not ignored: a session log from a machine in +02:00
        // would otherwise land two hours late and overlap the wrong bursts.
        let utc = parse_rfc3339("2026-03-08T12:00:00Z").unwrap();
        let plus2 = parse_rfc3339("2026-03-08T14:00:00+02:00").unwrap();
        assert_eq!(utc, plus2);
        let minus5 = parse_rfc3339("2026-03-08T07:00:00-05:00").unwrap();
        assert_eq!(utc, minus5);
    }

    #[test]
    fn timestamps_are_in_the_same_unit_as_everything_else() {
        // A unit mix-up here would silently misattribute every burst.
        let t = parse_rfc3339("2026-03-08T12:00:00Z").unwrap();
        assert!(t.0 > 1_700_000_000_000_000, "too small: not microseconds");
        assert!(t.0 < 3_000_000_000_000_000, "too large");
    }

    #[test]
    fn a_garbled_timestamp_is_rejected_rather_than_guessed() {
        for bad in [
            "",
            "not a date",
            "2026-03-08",
            "2026-13-08T12:00:00Z",
            "2026-03-32T12:00:00Z",
            "2026-03-08X12:00:00Z",
        ] {
            assert!(parse_rfc3339(bad).is_none(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn epoch_and_leap_day_are_right() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z").unwrap().0, 0);
        // 2024 is a leap year; 2100 is not. Getting this wrong shifts a whole day.
        let feb29 = parse_rfc3339("2024-02-29T00:00:00Z").unwrap();
        let mar01 = parse_rfc3339("2024-03-01T00:00:00Z").unwrap();
        assert_eq!(mar01.0 - feb29.0, 86_400 * 1_000_000);
    }

    #[test]
    fn an_append_still_matches_the_stored_head() {
        // The bug this pins down: hashing "the first min(len, 4096) bytes" and comparing
        // two such values makes every append to a small file look like a rotation, so a
        // live transcript was re-read in full on every single sync.
        let base = b"line one\nline two\n";
        let stored = head_checksum(base);

        let mut appended = base.to_vec();
        appended.extend_from_slice(b"line three\n");
        assert!(
            head_matches(&appended, &stored),
            "an append must compare equal, or resumption never works"
        );

        // And once past the window, appends are still cheap to verify.
        let big = vec![b'x'; 5_000];
        let stored_big = head_checksum(&big);
        let mut grown = big.clone();
        grown.extend_from_slice(b"new data");
        assert!(head_matches(&grown, &stored_big));
    }

    #[test]
    fn a_rewrite_or_truncation_does_not_match() {
        let stored = head_checksum(b"line one\nline two\n");
        assert!(
            !head_matches(b"line ONE\nline two\n", &stored),
            "a rewrite in place keeps the inode; only the checksum catches it"
        );
        assert!(
            !head_matches(b"line\n", &stored),
            "truncation must invalidate the offset it was measured against"
        );
    }

    #[test]
    fn a_missing_or_malformed_stored_checksum_forces_a_full_reread() {
        // Re-reading is idempotent; skipping is not. Ambiguity resolves towards re-reading.
        for stored in ["", "garbage", "abc:", ":12", "abc:notanumber"] {
            assert!(!head_matches(b"anything at all", stored), "{stored:?}");
        }
    }

    #[test]
    fn containment_survives_a_symlinked_temp_directory() {
        // /tmp is a symlink to /private/tmp on macOS. A textual comparison would miss
        // every session recorded under a temp directory, which is also every test.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let nested = root.join("src");
        std::fs::create_dir_all(&nested).unwrap();

        assert!(is_within(&root, &root));
        assert!(is_within(&nested, &root));
        assert!(!is_within(Path::new("/"), &root));
        assert!(!is_within(&root, &nested));
    }
}
