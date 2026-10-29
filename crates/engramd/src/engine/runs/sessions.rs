//! The daemon side of `engram rewind` (design 7.3): which sessions a repository has, and the
//! prompts of one session with the files each changed.
//!
//! Both calls only read. The one write is the idempotent reconcile of a run whose supervisor
//! vanished (design 4.8), which every reader of a run does first, so a killed run is listed with
//! its approximate end instead of as "still running". Neither call takes a snapshot, writes the
//! worktree or the index, or adds a journal row.
//!
//! Every query is bounded: the 5 000 newest session intents of the repository, at most
//! `LIST_MAX`/`PROMPTS_MAX` rows returned, at most `FILES_MAX` paths per prompt and
//! `PATH_BOUND` paths in one response. When a bound cuts something off, `truncated` says so; a
//! caller that needs the whole set (the code action of `rewind`) refuses instead of guessing.
//!
//! The `files` of a prompt are exactly [`Engine::intent_touched_paths`], the scope
//! `restore --before <prompt>` uses, so the list shows what a restore would touch.
use std::sync::Arc;

use engram_core::{IntentId, Micros, RepoId};
use engram_rpc::{ConversationSupport, PromptRow, SessionSummary, SessionView};
use engram_store::runs::{self, PromptLink, RunRow};

use super::lifecycle::stale_for;
use super::scope::linked_prompt_ids;
use crate::engine::{Engine, RpcResult, internal, invalid, not_found};
use crate::repo::Watched;

/// Default and largest `limit` of [`Engine::session_list`].
const LIST_DEFAULT: u32 = 20;
const LIST_MAX: u32 = 100;
/// Default and largest `limit` of [`Engine::session_prompts`].
const PROMPTS_DEFAULT: u32 = 50;
const PROMPTS_MAX: u32 = 200;
/// Default and largest `files_cap`.
const FILES_DEFAULT: u32 = 200;
const FILES_MAX: u32 = 5_000;
/// Paths in one `session_prompts` response, over all rows.
const PATH_BOUND: usize = 50_000;
/// Session intents considered by the grouping query.
const INTENT_WINDOW: i64 = 5_000;
/// Titles are cut to this many bytes (on a character boundary).
const TITLE_MAX: usize = 500;
/// Transcript paths returned for a Claude Code session.
const SOURCES_MAX: i64 = 1_000;

const CURSOR_REASON: &str = "Cursor keeps its state in a SQLite store Engram does not write";
const RUN_REASON: &str = "a run has no conversation";

/// `requested` within `1..=max`; `None` and 0 mean `default`, as `clamp_limit` does. Above the
/// maximum is an error that names it: silently clamping would hide rows from the caller.
fn bounded(requested: Option<u32>, default: u32, max: u32, what: &str) -> RpcResult<u32> {
    match requested {
        None | Some(0) => Ok(default),
        Some(n) if n > max => Err(invalid(format!("{what} {n} is above the maximum of {max}"))),
        Some(n) => Ok(n),
    }
}

fn support(kind: &str, sources: Vec<String>) -> ConversationSupport {
    match kind {
        "claude_code" => ConversationSupport {
            supported: true,
            reason: None,
            sources,
        },
        "cursor" => ConversationSupport {
            supported: false,
            reason: Some(CURSOR_REASON.to_owned()),
            sources: Vec::new(),
        },
        "run" => ConversationSupport {
            supported: false,
            reason: Some(RUN_REASON.to_owned()),
            sources: Vec::new(),
        },
        other => ConversationSupport {
            supported: false,
            reason: Some(format!(
                "Engram cannot fork the conversation of the {other} adapter"
            )),
            sources: Vec::new(),
        },
    }
}

fn kind_of(adapter: Option<&str>) -> String {
    adapter.unwrap_or("unknown").to_owned()
}

/// The first `max` bytes of `title`, never splitting a character.
fn cut_title(title: &str) -> String {
    if title.len() <= TITLE_MAX {
        return title.to_owned();
    }
    let mut end = TITLE_MAX;
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    title[..end].to_owned()
}

/// A stored prompt, before its files are looked up.
struct Stored {
    id: IntentId,
    title: String,
    started_at: Micros,
    ended_at: Option<Micros>,
    source_ref: Option<String>,
    before: Option<String>,
}

fn stored(r: &rusqlite::Row<'_>) -> rusqlite::Result<Stored> {
    Ok(Stored {
        id: r.get(0)?,
        title: r.get(1)?,
        started_at: r.get(2)?,
        ended_at: r.get(3)?,
        source_ref: r.get(4)?,
        before: r.get(5)?,
    })
}

const STORED_COLUMNS: &str = "id, title, started_at, ended_at, source_ref, before_snapshot_id";

/// The run that contains a Claude Code prompt starting at `at`, or the candidates when two do.
fn link_at(
    conn: &rusqlite::Connection,
    repo: RepoId,
    at: Micros,
) -> engram_store::Result<PromptLink> {
    let candidates = runs::runs_containing(
        conn,
        repo,
        at,
        "claude_code",
        Micros::now(),
        stale_for(Some(repo)),
    )?;
    Ok(runs::link(candidates))
}

/// The summary of one run, as a session of its own.
fn run_summary(
    conn: &rusqlite::Connection,
    row: &RunRow,
    now: Micros,
) -> engram_store::Result<SessionSummary> {
    let stale = stale_for(Some(row.repo));
    let agent: Option<String> = conn
        .prepare_cached("SELECT agent FROM intent WHERE id = ?1")?
        .query_row(rusqlite::params![row.id], |r| r.get(0))?;
    let last_at = row.link_end(now, stale).unwrap_or(now);
    let linked = linked_prompt_ids(conn, row, now, stale)?;
    Ok(SessionSummary {
        id: row.id.to_string(),
        kind: "run".to_owned(),
        agent,
        first_at: row.started_at.0,
        last_at: last_at.0.max(row.started_at.0),
        prompts: u32::try_from(linked.len()).unwrap_or(u32::MAX),
        run: Some(row.id.to_string()),
        conversation: support("run", Vec::new()),
    })
}

/// One group of the grouping query.
struct Group {
    session: String,
    adapter: Option<String>,
    first: i64,
    last: i64,
    count: i64,
    agent: Option<String>,
}

fn groups(
    conn: &rusqlite::Connection,
    repo: RepoId,
    only: Option<&str>,
    limit: u32,
) -> engram_store::Result<Vec<Group>> {
    let mut stmt = conn.prepare_cached(
        "SELECT session_id, adapter, MIN(started_at), MAX(started_at), COUNT(*), MAX(agent)
           FROM (SELECT session_id, adapter, started_at, agent FROM intent
                  WHERE repo_id = ?1 AND session_id IS NOT NULL
                  ORDER BY started_at DESC, id DESC LIMIT ?2)
          WHERE ?3 IS NULL OR session_id = ?3
          GROUP BY session_id, adapter
          ORDER BY MAX(started_at) DESC, session_id DESC
          LIMIT ?4",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![repo, INTENT_WINDOW, only, limit], |r| {
            Ok(Group {
                session: r.get(0)?,
                adapter: r.get(1)?,
                first: r.get(2)?,
                last: r.get(3)?,
                count: r.get(4)?,
                agent: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The run that contains the newest prompt of a Claude Code session, when exactly one does.
fn session_run(
    conn: &rusqlite::Connection,
    repo: RepoId,
    session: &str,
    adapter: &str,
) -> engram_store::Result<Option<String>> {
    if adapter != "claude_code" {
        return Ok(None);
    }
    let newest: Option<Micros> = conn
        .prepare_cached(
            "SELECT started_at FROM intent
              WHERE repo_id = ?1 AND session_id = ?2 AND adapter = ?3
              ORDER BY started_at DESC, id DESC LIMIT 1",
        )?
        .query_row(rusqlite::params![repo, session, adapter], |r| r.get(0))
        .ok();
    let Some(at) = newest else {
        return Ok(None);
    };
    Ok(match link_at(conn, repo, at)? {
        PromptLink::In(run) => Some(run.to_string()),
        PromptLink::Unlinked | PromptLink::Ambiguous(_) => None,
    })
}

fn session_of_group(
    conn: &rusqlite::Connection,
    repo: RepoId,
    g: Group,
) -> engram_store::Result<SessionSummary> {
    let kind = kind_of(g.adapter.as_deref());
    let run = session_run(conn, repo, &g.session, &kind)?;
    Ok(SessionSummary {
        id: g.session,
        agent: g.agent,
        first_at: g.first,
        last_at: g.last,
        prompts: u32::try_from(g.count).unwrap_or(u32::MAX),
        run,
        conversation: support(&kind, Vec::new()),
        kind,
    })
}

/// The transcript files Engram has read for this repository's Claude Code sessions, newest first.
/// The caller finds the one that holds a session by content, never by file name.
fn claude_sources(conn: &rusqlite::Connection, repo: RepoId) -> engram_store::Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT source_path FROM adapter_cursor
          WHERE adapter = 'claude_code' AND repo_id = ?1
          ORDER BY last_event_at DESC, source_path LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![repo, SOURCES_MAX], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

impl Engine {
    /// The repository's sessions, newest activity first: Claude Code and Cursor sessions as the
    /// adapters recorded them, and every run as a session of its own.
    pub(in crate::engine) fn session_list(
        &self,
        path: Option<&str>,
        limit: Option<u32>,
    ) -> RpcResult<Vec<SessionSummary>> {
        let w = self.resolve(path)?;
        let limit = bounded(limit, LIST_DEFAULT, LIST_MAX, "limit")?;
        self.reconcile_quietly(Some(w.repo_id));
        let repo = w.repo_id;
        self.with_store(|s| {
            let c = s.conn();
            let now = Micros::now();
            let mut out = Vec::new();
            for g in groups(c, repo, None, limit).map_err(internal)? {
                out.push(session_of_group(c, repo, g).map_err(internal)?);
            }
            let run_ids: Vec<IntentId> = {
                let mut stmt = c
                    .prepare_cached(
                        "SELECT intent_id FROM run
                          WHERE repo_id = ?1 AND state != 'not_started'
                          ORDER BY started_at DESC, intent_id DESC LIMIT ?2",
                    )
                    .map_err(internal)?;
                stmt.query_map(rusqlite::params![repo, limit], |r| r.get(0))
                    .map_err(internal)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(internal)?
            };
            for id in run_ids {
                if let Some(row) = runs::get(c, id).map_err(internal)? {
                    out.push(run_summary(c, &row, now).map_err(internal)?);
                }
            }
            out.sort_by(|a, b| b.last_at.cmp(&a.last_at).then_with(|| b.id.cmp(&a.id)));
            out.truncate(limit as usize);
            Ok(out)
        })
    }

    /// The prompts of one session, newest first, with their changed files; for a run, its linked
    /// prompts followed by the run itself as the oldest row ("the whole run").
    pub(in crate::engine) fn session_prompts(
        &self,
        path: Option<&str>,
        session: &str,
        limit: Option<u32>,
        files_cap: Option<u32>,
        from: Option<&str>,
    ) -> RpcResult<SessionView> {
        self.session_prompts_bounded(path, session, limit, files_cap, from, PATH_BOUND)
    }

    /// [`Engine::session_prompts`] with the response's path bound injected, for tests.
    pub(in crate::engine) fn session_prompts_bounded(
        &self,
        path: Option<&str>,
        session: &str,
        limit: Option<u32>,
        files_cap: Option<u32>,
        from: Option<&str>,
        path_bound: usize,
    ) -> RpcResult<SessionView> {
        let w = self.resolve(path)?;
        let limit = bounded(limit, PROMPTS_DEFAULT, PROMPTS_MAX, "limit")?;
        let files_cap = bounded(files_cap, FILES_DEFAULT, FILES_MAX, "files_cap")?;
        let from = match from {
            Some(f) => Some(
                f.parse::<IntentId>()
                    .map_err(|_| invalid(format!("malformed prompt id {f}")))?,
            ),
            None => None,
        };
        // Before anything is read: a killed run's end and its linked prompts settle here.
        self.reconcile_quietly(Some(w.repo_id));

        let as_run = match session.parse::<IntentId>() {
            Ok(id) => self.run_row(id)?.filter(|r| r.repo == w.repo_id),
            Err(_) => None,
        };
        match as_run {
            Some(run) => self.run_session_prompts(&w, &run, limit, files_cap, from, path_bound),
            None => self.claude_session_prompts(&w, session, limit, files_cap, from, path_bound),
        }
    }

    fn claude_session_prompts(
        &self,
        w: &Arc<Watched>,
        session: &str,
        limit: u32,
        files_cap: u32,
        from: Option<IntentId>,
        path_bound: usize,
    ) -> RpcResult<SessionView> {
        let repo = w.repo_id;
        let (summary, adapter, rows, more) = self.with_store(|s| {
            let c = s.conn();
            let mut found = groups(c, repo, Some(session), 2).map_err(internal)?;
            if found.is_empty() {
                return Err(not_found(format!(
                    "no such session {session} in this repository"
                )));
            }
            // Two adapters sharing one session id would be two sessions; the newest wins and
            // the rows below are filtered to its adapter.
            let g = found.remove(0);
            let adapter = kind_of(g.adapter.as_deref());
            let mut summary = session_of_group(c, repo, g).map_err(internal)?;
            summary.conversation = support(
                &adapter,
                if adapter == "claude_code" {
                    claude_sources(c, repo).map_err(internal)?
                } else {
                    Vec::new()
                },
            );
            let anchor: Option<(Micros, IntentId)> = match from {
                Some(f) => {
                    let at: Option<Micros> = c
                        .prepare_cached(
                            "SELECT started_at FROM intent
                              WHERE id = ?1 AND repo_id = ?2 AND session_id = ?3 AND adapter = ?4",
                        )
                        .map_err(internal)?
                        .query_row(rusqlite::params![f, repo, session, adapter], |r| r.get(0))
                        .ok();
                    let Some(at) = at else {
                        return Err(not_found(format!("prompt {f} is not in session {session}")));
                    };
                    Some((at, f))
                }
                None => None,
            };
            let mut stmt = c
                .prepare_cached(&format!(
                    "SELECT {STORED_COLUMNS} FROM intent
                      WHERE repo_id = ?1 AND session_id = ?2 AND adapter = ?3
                        AND (?4 IS NULL OR (started_at, id) >= (?4, ?5))
                      ORDER BY started_at DESC, id DESC LIMIT ?6"
                ))
                .map_err(internal)?;
            let (a_at, a_id) = match anchor {
                Some((at, id)) => (Some(at), Some(id)),
                None => (None, None),
            };
            let mut rows = stmt
                .query_map(
                    rusqlite::params![repo, session, adapter, a_at, a_id, i64::from(limit) + 1],
                    stored,
                )
                .map_err(internal)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(internal)?;
            let more = rows.len() > limit as usize;
            rows.truncate(limit as usize);
            Ok((summary, adapter, rows, more))
        })?;

        let mut truncated = more;
        let mut prompts = Vec::new();
        let mut paths = 0usize;
        for row in rows {
            let prompt = self.prompt_row(repo, &adapter, row, files_cap)?;
            if paths + prompt.files.len() > path_bound {
                truncated = true;
                break;
            }
            paths += prompt.files.len();
            prompts.push(prompt);
        }
        Ok(SessionView {
            session: summary,
            prompts,
            truncated,
        })
    }

    /// A run as a session: its linked prompts newest first, then the run as the oldest row. The
    /// run row is always present, whatever `limit` is.
    fn run_session_prompts(
        &self,
        w: &Arc<Watched>,
        run: &RunRow,
        limit: u32,
        files_cap: u32,
        from: Option<IntentId>,
        path_bound: usize,
    ) -> RpcResult<SessionView> {
        let repo = w.repo_id;
        let now = Micros::now();
        let (summary, mut linked, run_stored) = self.with_store(|s| {
            let c = s.conn();
            let summary = run_summary(c, run, now).map_err(internal)?;
            let mut linked =
                linked_prompt_ids(c, run, now, stale_for(Some(repo))).map_err(internal)?;
            linked.reverse();
            let mut stmt = c
                .prepare_cached(&format!(
                    "SELECT {STORED_COLUMNS} FROM intent WHERE id = ?1"
                ))
                .map_err(internal)?;
            let run_stored = stmt
                .query_row(rusqlite::params![run.id], stored)
                .map_err(internal)?;
            Ok((summary, linked, run_stored))
        })?;
        let mut truncated =
            i64::try_from(linked.len()).unwrap_or(i64::MAX) >= super::scope::LINKED_CAP;
        let include_run = from.is_none_or(|f| f == run.id);
        if let Some(f) = from.filter(|f| *f != run.id) {
            let Some(pos) = linked.iter().position(|p| *p == f) else {
                return Err(not_found(format!(
                    "prompt {f} is not in session {}",
                    run.id
                )));
            };
            linked.truncate(pos + 1);
        }
        if linked.len() > limit as usize {
            linked.truncate(limit as usize);
            truncated = true;
        }
        let mut prompts = Vec::new();
        let mut paths = 0usize;
        for id in linked {
            let row = self.with_store(|s| {
                s.conn()
                    .prepare_cached(&format!(
                        "SELECT {STORED_COLUMNS} FROM intent WHERE id = ?1"
                    ))
                    .map_err(internal)?
                    .query_row(rusqlite::params![id], stored)
                    .map_err(internal)
            })?;
            let prompt = self.prompt_row(repo, "claude_code", row, files_cap)?;
            if paths + prompt.files.len() > path_bound {
                truncated = true;
                break;
            }
            paths += prompt.files.len();
            prompts.push(prompt);
        }
        if include_run {
            prompts.push(self.whole_run_row(w, run, run_stored, files_cap));
        }
        Ok(SessionView {
            session: summary,
            prompts,
            truncated,
        })
    }

    /// The row for a whole run. Its files are the run's automatic scope; when that cannot be
    /// computed (still running, snapshots gone) the row says it changed nothing it can list.
    fn whole_run_row(
        &self,
        w: &Arc<Watched>,
        run: &RunRow,
        stored: Stored,
        files_cap: u32,
    ) -> PromptRow {
        let (files, total, excluded) = match self.run_scope(w, run.id) {
            Ok(scope) => (
                scope
                    .auto
                    .iter()
                    .take(files_cap as usize)
                    .cloned()
                    .collect::<Vec<_>>(),
                scope.auto.len(),
                scope.editor_excluded.len(),
            ),
            Err(_) => (Vec::new(), 0, 0),
        };
        PromptRow {
            id: stored.id.to_string(),
            title: cut_title(&stored.title),
            started_at: stored.started_at.0,
            ended_at: run.ended_at.map(|e| e.0),
            source_ref: None,
            before_snapshot: stored.before,
            // The start snapshot of a run is exact: the supervisor took it.
            before_approximate: false,
            files,
            files_total: u32::try_from(total).unwrap_or(u32::MAX),
            editor_excluded: u32::try_from(excluded).unwrap_or(u32::MAX),
            in_run: None,
            run_candidates: Vec::new(),
        }
    }

    /// One adapter prompt with its files and run link.
    fn prompt_row(
        &self,
        repo: RepoId,
        adapter: &str,
        row: Stored,
        files_cap: u32,
    ) -> RpcResult<PromptRow> {
        let touched = self.intent_touched_paths(row.id)?;
        let files_total = u32::try_from(touched.len()).unwrap_or(u32::MAX);
        let files: Vec<String> = touched.into_iter().take(files_cap as usize).collect();
        let (editor_excluded, link) = self.with_store(|s| {
            let c = s.conn();
            let excluded: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM (
                         SELECT fc.path FROM burst b JOIN file_change fc ON fc.burst_id = b.id
                          WHERE b.intent_id = ?1 GROUP BY fc.path
                         HAVING SUM(CASE WHEN fc.origin = 'editor_save' THEN 1 ELSE 0 END) > 0)",
                    rusqlite::params![row.id],
                    |r| r.get(0),
                )
                .map_err(internal)?;
            let link = if adapter == "claude_code" {
                link_at(c, repo, row.started_at).map_err(internal)?
            } else {
                PromptLink::Unlinked
            };
            Ok((excluded, link))
        })?;
        let (in_run, run_candidates) = match link {
            PromptLink::Unlinked => (None, Vec::new()),
            PromptLink::In(run) => (Some(run.to_string()), Vec::new()),
            PromptLink::Ambiguous(all) => (None, all.iter().map(ToString::to_string).collect()),
        };
        Ok(PromptRow {
            id: row.id.to_string(),
            title: cut_title(&row.title),
            started_at: row.started_at.0,
            ended_at: row.ended_at.map(|e| e.0),
            source_ref: row.source_ref,
            before_snapshot: row.before,
            before_approximate: true,
            files,
            files_total,
            editor_excluded: u32::try_from(editor_excluded).unwrap_or(u32::MAX),
            in_run,
            run_candidates,
        })
    }
}
