-- ---------------------------------------------------------------------------
-- 0006 — attachments that survive a restart (part 1 of 2).
--
-- Before this, a restarted daemon forgot every repository it had been watching
-- until someone ran `engram init` there again, because `repo.watch_state` was
-- written 'active' on attach and never anything else. The daemon now
-- re-attaches every 'active' row at start, and `engram detach` writes
-- 'detached', so the column has to tell the truth about the past as well.
--
-- `watch_error` holds why a recorded repository could not be re-attached
-- (its directory is gone, or is no longer a supported git worktree). The row
-- is kept with watch_state = 'error'; `engram init` there clears both.
--
-- The UPDATE stops the upgrade resurrecting what users detached before the
-- fix: a repo whose most recent attach/detach journal entry is a detach is
-- marked 'detached'. A repo with no such entry (retention removed them) stays
-- 'active' and is re-attached, which is the conservative direction: an extra
-- boundary snapshot, never a lost watch.
--
-- Part 2, the sync tables, is appended to this file by the sync work; the
-- file is applied only to scratch databases before that lands.
-- ---------------------------------------------------------------------------

ALTER TABLE repo ADD COLUMN watch_error TEXT;

UPDATE repo SET watch_state = 'detached'
 WHERE (SELECT j.op FROM journal j
         WHERE j.repo_id = repo.id AND j.op IN ('repo_attach','repo_detach')
         ORDER BY j.seq DESC LIMIT 1) = 'repo_detach';
