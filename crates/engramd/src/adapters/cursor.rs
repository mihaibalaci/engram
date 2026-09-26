//! Cursor conversation history.
//!
//! # The format
//!
//! Cursor keeps conversations in SQLite databases under its user-data directory:
//!
//! ```text
//! <user-data>/globalStorage/state.vscdb            conversation content + central index
//! <user-data>/workspaceStorage/<hash>/state.vscdb  per-project chat list
//! <user-data>/workspaceStorage/<hash>/workspace.json  maps the hash to a folder URI
//! ```
//!
//! Both databases hold two key-value tables, `ItemTable` and `cursorDiskKV`, with JSON
//! stored as BLOBs. Two layouts exist and both are still in the field:
//!
//! - **Cursor 3.0 and later**: a central index at `composer.composerHeaders` in the global
//!   database's `ItemTable`, where each entry carries a `workspaceIdentifier` naming the
//!   project path.
//! - **Cursor 2.x**: `composer.composerData` in each *workspace* database's `ItemTable`,
//!   holding an `allComposers` array. Still present for workspaces that have not been
//!   reopened since the 3.0 migration, so it is a fallback and not dead code.
//!
//! Reverse-engineered and documented externally at
//! [Callum-Ward/cursaves](https://github.com/Callum-Ward/cursaves/blob/main/docs/how-cursor-stores-chats.md).
//! Cursor does not specify any of it.
//!
//! # Reading without disturbing a running editor
//!
//! Cursor holds these databases open in WAL mode, which has two consequences. The
//! committed data may live in the `-wal` file rather than the main one, so reading the
//! `.vscdb` alone can return a stale view; and opening the original risks contending with
//! the editor. So the adapter **copies the `.vscdb`, `-wal` and `-shm` triple to a
//! temporary directory and reads the copy read-only**. Slower, and it cannot interfere
//! with someone's editor session.
//!
//! # Granularity, and its limit
//!
//! One intent per conversation, not per message. Message bubbles are stored under
//! `bubbleId:{composerId}:{bubbleId}` keys with no ordering available without also parsing
//! the conversation header map, and a conversation is a unit a human recognises. The cost
//! is that a long Cursor session becomes one wide intent rather than several narrow ones —
//! coarser than the Claude Code adapter, and honest about it.

use std::path::{Path, PathBuf};

use engram_core::Micros;
use rusqlite::OpenFlags;
use serde_json::Value;

use super::{AdapterError, Batch, Resume, SessionAdapter, SessionIntent, is_within};

pub const ADAPTER: &str = "cursor";
pub const AGENT: &str = "cursor";

pub struct Cursor {
    user_dir: Option<PathBuf>,
}

impl Cursor {
    #[must_use]
    pub fn new() -> Self {
        Self {
            user_dir: user_dir(),
        }
    }

    /// Point the adapter at a specific user-data directory. Tests only.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn rooted_at(user_dir: PathBuf) -> Self {
        Self {
            user_dir: Some(user_dir),
        }
    }
}

impl Default for Cursor {
    fn default() -> Self {
        Self::new()
    }
}

fn user_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let candidates = if cfg!(target_os = "macos") {
        vec![home.join("Library/Application Support/Cursor/User")]
    } else {
        vec![
            home.join(".config/Cursor/User"),
            home.join(".config/cursor/User"),
        ]
    };
    candidates.into_iter().find(|p| p.is_dir())
}

impl SessionAdapter for Cursor {
    fn name(&self) -> &'static str {
        ADAPTER
    }

    /// The global database, plus any workspace database whose folder is this repository.
    ///
    /// Both are returned because the 3.0 central index and the 2.x per-workspace list are
    /// each incomplete on their own: the central index only tracks conversations opened
    /// since the migration.
    fn sources(&self, repo_root: &Path) -> Result<Vec<PathBuf>, AdapterError> {
        let Some(dir) = &self.user_dir else {
            return Err(AdapterError::NotPresent(
                "Cursor's user-data directory was not found; Cursor is not installed here"
                    .into(),
            ));
        };

        let mut out = Vec::new();
        let global = dir.join("globalStorage").join("state.vscdb");
        if global.is_file() {
            out.push(global);
        }

        let workspaces = dir.join("workspaceStorage");
        if let Ok(entries) = std::fs::read_dir(&workspaces) {
            for e in entries.flatten() {
                let ws = e.path();
                if !ws.is_dir() {
                    continue;
                }
                if workspace_is(&ws, repo_root) && ws.join("state.vscdb").is_file() {
                    out.push(ws.join("state.vscdb"));
                }
            }
        }

        if out.is_empty() {
            return Err(AdapterError::NotPresent(format!(
                "no Cursor databases under {}",
                dir.display()
            )));
        }
        out.sort();
        Ok(out)
    }

    fn read(
        &self,
        source: &Path,
        repo_root: &Path,
        resume: &Resume,
    ) -> Result<Batch, AdapterError> {
        let copy = Snapshot::take(source)?;
        let conn = copy.open()?;

        let mut batch = Batch::default();
        let mut composers: Vec<Composer> = Vec::new();

        // Cursor 3.0+: the central index, filtered to this repository by the workspace
        // identifier each entry carries.
        match item(&conn, "composer.composerHeaders") {
            Ok(Some(v)) => {
                let (found, failures) = composers_from(&v, Some(repo_root));
                composers.extend(found);
                batch.parse_failures += failures;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::debug!(%e, "composer.composerHeaders unreadable");
                batch.parse_failures += 1;
            }
        }

        // Cursor 2.x, or a workspace not reopened since the migration. Entries here carry
        // no workspace identifier — the database's location *is* the identifier — so this
        // is only consulted for a workspace database we already matched to the repo.
        let is_workspace_db = source
            .parent()
            .and_then(|p| p.parent())
            .is_some_and(|p| p.file_name().is_some_and(|n| n == "workspaceStorage"));
        if is_workspace_db {
            match item(&conn, "composer.composerData") {
                Ok(Some(v)) => {
                    let (found, failures) = composers_from(&v, None);
                    composers.extend(found);
                    batch.parse_failures += failures;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::debug!(%e, "composer.composerData unreadable");
                    batch.parse_failures += 1;
                }
            }
        }

        // Newest activity wins when the same conversation appears in both layouts.
        composers.sort_by(|a, b| a.id.cmp(&b.id).then(a.updated.cmp(&b.updated)));
        composers.dedup_by(|a, b| a.id == b.id);

        let mut newest = resume.last_event_at;
        for c in composers {
            // Unlike a JSONL transcript this is not append-only, so resumption is by
            // activity time: a conversation whose last update predates what we already
            // read has nothing new in it.
            if let Some(since) = resume.last_event_at
                && c.updated <= since
            {
                continue;
            }
            newest = Some(newest.map_or(c.updated, |n| n.max(c.updated)));
            batch.sessions.push(SessionIntent {
                adapter: ADAPTER,
                agent: AGENT,
                source_ref: c.id,
                session_id: None,
                title: c.name,
                body: None,
                model: None,
                started_at: c.created,
                // A conversation's last update is the best available end. It moves on a
                // later sync if the conversation is resumed, and `ingest` treats the row
                // as an upsert for exactly that reason.
                ended_at: Some(c.updated),
            });
        }

        batch.next = Resume {
            byte_offset: 0,
            head_checksum: copy.fingerprint,
            last_event_at: newest,
            parse_failures: resume.parse_failures + batch.parse_failures,
        };
        Ok(batch)
    }
}

/// A temporary copy of a `.vscdb` and its WAL sidecars.
struct Snapshot {
    _dir: tempfile::TempDir,
    db: PathBuf,
    /// Size and mtime of the original, as `adapter_cursor.head_checksum`. Not a content
    /// hash: hashing a multi-megabyte database on every sync would cost more than the
    /// read it guards.
    fingerprint: String,
}

impl Snapshot {
    fn take(source: &Path) -> Result<Self, AdapterError> {
        let dir = tempfile::tempdir()
            .map_err(|e| AdapterError::Unreadable(format!("temp dir: {e}")))?;
        let name = source
            .file_name()
            .map(std::ffi::OsStr::to_os_string)
            .unwrap_or_else(|| "state.vscdb".into());
        let db = dir.path().join(&name);

        std::fs::copy(source, &db)
            .map_err(|e| AdapterError::Unreadable(format!("{}: {e}", source.display())))?;

        // The sidecars are where a running Cursor's most recent commits live. Copying the
        // main file alone returns a stale view; missing sidecars are normal when Cursor is
        // closed and a checkpoint has happened.
        for suffix in ["-wal", "-shm"] {
            let from = PathBuf::from(format!("{}{suffix}", source.display()));
            if from.is_file() {
                let to = PathBuf::from(format!("{}{suffix}", db.display()));
                let _ = std::fs::copy(&from, &to);
            }
        }

        let md = std::fs::metadata(source)
            .map_err(|e| AdapterError::Unreadable(format!("{}: {e}", source.display())))?;
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_micros());
        let fingerprint = format!("{}:{mtime}", md.len());

        Ok(Self {
            _dir: dir,
            db,
            fingerprint,
        })
    }

    fn open(&self) -> Result<rusqlite::Connection, AdapterError> {
        let conn = rusqlite::Connection::open_with_flags(
            &self.db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| AdapterError::Unreadable(format!("{}: {e}", self.db.display())))?;
        // Belt and braces on a database we do not own: read-only flags plus query_only.
        let _ = conn.pragma_update(None, "query_only", "ON");
        Ok(conn)
    }
}

/// One `ItemTable` value, parsed as JSON. Values are BLOBs holding UTF-8 JSON.
fn item(conn: &rusqlite::Connection, key: &str) -> rusqlite::Result<Option<Value>> {
    let raw: Option<Vec<u8>> = conn
        .query_row(
            "SELECT value FROM ItemTable WHERE key = ?1",
            rusqlite::params![key],
            |r| r.get(0),
        )
        .ok();
    Ok(raw.and_then(|b| serde_json::from_slice(&b).ok()))
}

struct Composer {
    id: String,
    name: String,
    created: Micros,
    updated: Micros,
}

/// Pull conversations out of an `allComposers` array.
///
/// `repo_root` is `Some` for the central index, where each entry names its workspace, and
/// `None` for a per-workspace database whose location already established the match.
fn composers_from(v: &Value, repo_root: Option<&Path>) -> (Vec<Composer>, u32) {
    let mut out = Vec::new();
    let mut failures = 0u32;

    let Some(all) = v.get("allComposers").and_then(Value::as_array) else {
        // Post-migration workspace databases legitimately have no `allComposers`; that is
        // the documented shape, not a broken file.
        return (out, 0);
    };

    for entry in all {
        let Some(id) = entry.get("composerId").and_then(Value::as_str) else {
            failures += 1;
            continue;
        };

        if let Some(root) = repo_root {
            let path = entry
                .get("workspaceIdentifier")
                .and_then(|w| w.get("uri"))
                .and_then(|u| {
                    u.get("fsPath")
                        .or_else(|| u.get("path"))
                        .and_then(Value::as_str)
                });
            match path {
                Some(p) if is_within(Path::new(p), root) => {}
                // An ephemeral conversation started from the welcome screen has a
                // timestamp identifier and no URI. It belongs to no project, so claiming
                // it for this one would be a fabrication.
                _ => continue,
            }
        }

        // Milliseconds since the epoch, per the documented format.
        let created = entry
            .get("createdAt")
            .and_then(Value::as_i64)
            .map(Micros::from_millis);
        let updated = entry
            .get("lastUpdatedAt")
            .and_then(Value::as_i64)
            .map(Micros::from_millis);
        let (Some(created), Some(updated)) = (created, updated) else {
            failures += 1;
            continue;
        };

        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Cursor conversation");

        out.push(Composer {
            id: id.to_owned(),
            name: truncate(name, 500),
            created,
            // A conversation whose recorded update predates its creation would make the
            // window negative and adopt nothing. Clamp rather than drop the session.
            updated: Micros(updated.0.max(created.0)),
        });
    }

    (out, failures)
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let cut = (0..=max).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
    s[..cut].to_owned()
}

/// Does this workspace directory describe `repo_root`?
///
/// `workspace.json` holds `{"folder": "file:///path"}`. Percent-decoded because a path
/// with a space arrives as `%20` and would otherwise never match.
fn workspace_is(workspace_dir: &Path, repo_root: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(workspace_dir.join("workspace.json")) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let Some(uri) = v
        .get("folder")
        .or_else(|| v.get("configuration").and_then(|c| c.get("path")))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let path = uri.strip_prefix("file://").unwrap_or(uri);
    is_within(Path::new(&percent_decode(path)), repo_root)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(byte) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    struct Fixture {
        _dir: tempfile::TempDir,
        user: PathBuf,
        repo: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("Cursor/User");
        let repo = dir.path().join("work/api");
        std::fs::create_dir_all(user.join("globalStorage")).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        Fixture {
            _dir: dir,
            user,
            repo,
        }
    }

    impl Fixture {
        fn global_db(&self) -> PathBuf {
            self.user.join("globalStorage/state.vscdb")
        }

        /// Create a `.vscdb` with the two tables Cursor uses and the given ItemTable rows.
        fn write_db(&self, path: &Path, items: &[(&str, Value)]) {
            if let Some(p) = path.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            let conn = Connection::open(path).unwrap();
            conn.execute_batch(
                "CREATE TABLE ItemTable (key TEXT UNIQUE, value BLOB);
                 CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB);",
            )
            .unwrap();
            for (k, v) in items {
                conn.execute(
                    "INSERT INTO ItemTable(key, value) VALUES (?1, ?2)",
                    rusqlite::params![k, v.to_string().as_bytes()],
                )
                .unwrap();
            }
        }

        fn workspace(&self, hash: &str, folder: &Path) -> PathBuf {
            let ws = self.user.join("workspaceStorage").join(hash);
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::write(
                ws.join("workspace.json"),
                serde_json::json!({ "folder": format!("file://{}", folder.display()) })
                    .to_string(),
            )
            .unwrap();
            ws
        }

        fn adapter(&self) -> Cursor {
            Cursor::rooted_at(self.user.clone())
        }
    }

    fn header(id: &str, name: &str, path: &Path, created: i64, updated: i64) -> Value {
        serde_json::json!({
            "composerId": id,
            "name": name,
            "createdAt": created,
            "lastUpdatedAt": updated,
            "unifiedMode": "agent",
            "workspaceIdentifier": {
                "id": "b9d81724966720d40c87d7f4e9983d73",
                "uri": {
                    "fsPath": path.to_string_lossy(),
                    "scheme": "file",
                    "external": format!("file://{}", path.display())
                }
            }
        })
    }

    #[test]
    fn the_three_zero_central_index_yields_conversations_for_this_repo() {
        let f = fixture();
        f.write_db(
            &f.global_db(),
            &[(
                "composer.composerHeaders",
                serde_json::json!({
                    "allComposers": [
                        header("c-1", "Add rate limiting", &f.repo,
                               1_800_000_000_000, 1_800_000_600_000)
                    ]
                }),
            )],
        );

        let batch = f
            .adapter()
            .read(&f.global_db(), &f.repo, &Resume::default())
            .unwrap();

        assert_eq!(batch.sessions.len(), 1);
        let s = &batch.sessions[0];
        assert_eq!(s.adapter, "cursor");
        assert_eq!(s.source_ref, "c-1");
        assert_eq!(s.title, "Add rate limiting");
        assert_eq!(s.started_at, Micros::from_millis(1_800_000_000_000));
        assert_eq!(s.ended_at, Some(Micros::from_millis(1_800_000_600_000)));
        assert_eq!(batch.parse_failures, 0);
    }

    #[test]
    fn conversations_belonging_to_other_projects_are_ignored() {
        // The global database is shared across every project on the machine, so this
        // filter is the difference between a repo's timeline and everyone's.
        let f = fixture();
        let elsewhere = f.repo.parent().unwrap().join("other");
        std::fs::create_dir_all(&elsewhere).unwrap();
        f.write_db(
            &f.global_db(),
            &[(
                "composer.composerHeaders",
                serde_json::json!({
                    "allComposers": [
                        header("mine", "Ours", &f.repo, 1_800_000_000_000, 1_800_000_100_000),
                        header("theirs", "Theirs", &elsewhere, 1_800_000_000_000, 1_800_000_100_000)
                    ]
                }),
            )],
        );

        let batch = f
            .adapter()
            .read(&f.global_db(), &f.repo, &Resume::default())
            .unwrap();
        let ids: Vec<&str> = batch.sessions.iter().map(|s| s.source_ref.as_str()).collect();
        assert_eq!(ids, vec!["mine"]);
    }

    #[test]
    fn an_ephemeral_conversation_with_no_project_is_never_adopted() {
        // Cursor 3.0 allows chats started from the welcome screen; they carry a
        // timestamp identifier and no URI. They belong to no repository.
        let f = fixture();
        f.write_db(
            &f.global_db(),
            &[(
                "composer.composerHeaders",
                serde_json::json!({
                    "allComposers": [{
                        "composerId": "floating",
                        "name": "Scratch",
                        "createdAt": 1_800_000_000_000i64,
                        "lastUpdatedAt": 1_800_000_100_000i64,
                        "workspaceIdentifier": { "id": "1775744516184" }
                    }]
                }),
            )],
        );
        let batch = f
            .adapter()
            .read(&f.global_db(), &f.repo, &Resume::default())
            .unwrap();
        assert!(batch.sessions.is_empty());
    }

    #[test]
    fn the_two_x_per_workspace_layout_is_still_read() {
        // Workspaces not reopened since the 3.0 migration keep the old shape, and their
        // conversations are absent from the central index. Dropping this path would lose
        // all history for anyone who upgraded and did not reopen every project.
        let f = fixture();
        let ws = f.workspace("abc123", &f.repo);
        f.write_db(
            &ws.join("state.vscdb"),
            &[(
                "composer.composerData",
                serde_json::json!({
                    "allComposers": [{
                        "composerId": "old-1",
                        "name": "Legacy chat",
                        "createdAt": 1_737_316_260_000i64,
                        "lastUpdatedAt": 1_737_316_860_000i64,
                        "unifiedMode": "agent"
                    }],
                    "selectedComposerIds": ["old-1"]
                }),
            )],
        );

        let batch = f
            .adapter()
            .read(&ws.join("state.vscdb"), &f.repo, &Resume::default())
            .unwrap();
        assert_eq!(batch.sessions.len(), 1);
        assert_eq!(batch.sessions[0].source_ref, "old-1");
        assert_eq!(batch.sessions[0].title, "Legacy chat");
    }

    #[test]
    fn a_migrated_workspace_database_is_not_a_parse_failure() {
        // After migration the workspace database keeps only selection state and no
        // `allComposers`. That is the documented shape; counting it as a failure would
        // make every healthy installation look broken.
        let f = fixture();
        let ws = f.workspace("abc123", &f.repo);
        f.write_db(
            &ws.join("state.vscdb"),
            &[(
                "composer.composerData",
                serde_json::json!({
                    "selectedComposerIds": ["abc-123"],
                    "hasMigratedComposerData": true
                }),
            )],
        );

        let batch = f
            .adapter()
            .read(&ws.join("state.vscdb"), &f.repo, &Resume::default())
            .unwrap();
        assert!(batch.sessions.is_empty());
        assert_eq!(batch.parse_failures, 0);
    }

    #[test]
    fn a_second_sync_yields_only_conversations_that_moved() {
        // These databases are not append-only, so resumption is by activity time. Without
        // it every sync re-ingests every conversation ever held on the machine.
        let f = fixture();
        f.write_db(
            &f.global_db(),
            &[(
                "composer.composerHeaders",
                serde_json::json!({
                    "allComposers": [
                        header("c-1", "First", &f.repo, 1_800_000_000_000, 1_800_000_100_000)
                    ]
                }),
            )],
        );
        let first = f
            .adapter()
            .read(&f.global_db(), &f.repo, &Resume::default())
            .unwrap();
        assert_eq!(first.sessions.len(), 1);

        let second = f.adapter().read(&f.global_db(), &f.repo, &first.next).unwrap();
        assert!(
            second.sessions.is_empty(),
            "an unchanged conversation must not be re-ingested"
        );

        // Now the conversation is resumed.
        std::fs::remove_file(f.global_db()).unwrap();
        f.write_db(
            &f.global_db(),
            &[(
                "composer.composerHeaders",
                serde_json::json!({
                    "allComposers": [
                        header("c-1", "First", &f.repo, 1_800_000_000_000, 1_800_009_000_000)
                    ]
                }),
            )],
        );
        let third = f.adapter().read(&f.global_db(), &f.repo, &first.next).unwrap();
        assert_eq!(third.sessions.len(), 1, "a resumed conversation must be seen again");
    }

    #[test]
    fn discovery_returns_the_global_db_and_only_matching_workspaces() {
        let f = fixture();
        f.write_db(&f.global_db(), &[]);
        let mine = f.workspace("mine", &f.repo);
        f.write_db(&mine.join("state.vscdb"), &[]);
        let other_folder = f.repo.parent().unwrap().join("other");
        std::fs::create_dir_all(&other_folder).unwrap();
        let theirs = f.workspace("theirs", &other_folder);
        f.write_db(&theirs.join("state.vscdb"), &[]);

        let found = f.adapter().sources(&f.repo).unwrap();
        assert!(found.contains(&f.global_db()));
        assert!(found.contains(&mine.join("state.vscdb")));
        assert!(!found.contains(&theirs.join("state.vscdb")));
    }

    #[test]
    fn a_missing_installation_is_reported_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = Cursor::rooted_at(dir.path().join("nope"));
        assert!(matches!(
            adapter.sources(dir.path()),
            Err(AdapterError::NotPresent(_))
        ));
    }

    #[test]
    fn a_corrupt_database_is_reported_rather_than_panicking() {
        let f = fixture();
        std::fs::write(f.global_db(), b"this is not a database").unwrap();
        let err = f
            .adapter()
            .read(&f.global_db(), &f.repo, &Resume::default())
            .err();
        // Opening succeeds lazily in SQLite; the failure surfaces as no readable items,
        // which must degrade to "nothing found" rather than taking the daemon down.
        match err {
            Some(AdapterError::Unreadable(_)) | None => {}
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn the_original_database_is_never_opened_for_writing() {
        // Cursor may be running. Reading a copy is the whole defence, and an accidental
        // write to a live editor's state database would be unforgivable.
        let f = fixture();
        f.write_db(&f.global_db(), &[]);
        let before = std::fs::metadata(f.global_db()).unwrap();
        let mtime_before = before.modified().unwrap();

        let _ = f.adapter().read(&f.global_db(), &f.repo, &Resume::default());

        let after = std::fs::metadata(f.global_db()).unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after.modified().unwrap(), mtime_before);
        assert!(
            !f.user.join("globalStorage/state.vscdb-wal").exists(),
            "reading must not create a WAL beside someone else's database"
        );
    }

    #[test]
    fn a_workspace_path_with_a_space_still_matches() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("my project");
        std::fs::create_dir_all(&repo).unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("workspace.json"),
            serde_json::json!({
                "folder": format!("file://{}", repo.display().to_string().replace(' ', "%20"))
            })
            .to_string(),
        )
        .unwrap();

        assert!(
            workspace_is(&ws, &repo),
            "a percent-encoded space must not stop a workspace matching"
        );
    }

    #[test]
    fn a_conversation_with_no_usable_timestamps_is_counted_not_guessed() {
        let (found, failures) = composers_from(
            &serde_json::json!({
                "allComposers": [{ "composerId": "c-1", "name": "No times" }]
            }),
            None,
        );
        assert!(found.is_empty());
        assert_eq!(failures, 1);
    }

    #[test]
    fn an_end_before_its_start_is_clamped_rather_than_dropped() {
        let (found, failures) = composers_from(
            &serde_json::json!({
                "allComposers": [{
                    "composerId": "c-1", "name": "Backwards",
                    "createdAt": 1_800_000_600_000i64, "lastUpdatedAt": 1_800_000_000_000i64
                }]
            }),
            None,
        );
        assert_eq!(failures, 0);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].updated, found[0].created,
            "a negative window would adopt nothing; the session itself is still real"
        );
    }
}
