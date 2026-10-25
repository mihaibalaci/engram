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
-- Part 2, the sync tables, follows the re-attach statements below. Both
-- parts ship as one migration; the file was applied only to scratch
-- databases between the two.
-- ---------------------------------------------------------------------------

ALTER TABLE repo ADD COLUMN watch_error TEXT;

UPDATE repo SET watch_state = 'detached'
 WHERE (SELECT j.op FROM journal j
         WHERE j.repo_id = repo.id AND j.op IN ('repo_attach','repo_detach')
         ORDER BY j.seq DESC LIMIT 1) = 'repo_detach';

-- ---------------------------------------------------------------------------
-- 0006 part 2 — the optional sync of metadata to a central server.
--
-- Nothing below changes capture. In local mode (no sync_config row, or
-- mode = 'local') every table stays empty: the daemon writes an outbox row
-- only when an in-memory gate says the machine is a client AND the repository
-- is opted in, and that gate is two atomic loads, not a query.
--
-- The outbox holds constant-size references (kind + subject id), never a
-- payload. The sync thread builds the metadata-only payload at push time from
-- the source row as it is then, so a prompt-exclusion change applies to
-- everything not yet sent, and a row is never a second copy of the prompt.
-- ---------------------------------------------------------------------------

-- What a restore row records, so a pushed restore says what it was without
-- re-deriving it. Filled by persist_plan; rows recorded before 0006 stay NULL.
ALTER TABLE restore ADD COLUMN op TEXT
    CHECK (op IS NULL OR op IN ('restore','undo','redo'));
ALTER TABLE restore ADD COLUMN scope TEXT
    CHECK (scope IS NULL OR scope IN ('before_intent','intent','snapshot','paths'));
-- Not a foreign key: intents may be garbage-collected before the restore is.
ALTER TABLE restore ADD COLUMN intent_id TEXT;

-- Machine sync settings. No row means local mode.
CREATE TABLE sync_config (
    id            INTEGER PRIMARY KEY CHECK (id = 1),
    mode          TEXT NOT NULL CHECK (mode IN ('local','client')),
    server_url    TEXT,
    ca_bundle     TEXT,                  -- absolute path, optional
    device_id     TEXT,                  -- server-assigned, display only
    device_name   TEXT,
    identity      TEXT,                  -- e.g. 'github:octocat', display only
    token_state   TEXT NOT NULL DEFAULT 'none' CHECK (token_state IN ('none','ok','rejected')),
    last_push_at  INTEGER,
    last_error    TEXT,                  -- short sanitised message, never a token or body
    last_error_class TEXT CHECK (last_error_class IS NULL
                     OR last_error_class IN ('transient','misconfigured','device_rejected')),
    last_error_at INTEGER,
    updated_at    INTEGER NOT NULL
) STRICT;

-- Per-clone opt-in. Rows survive logout with enabled = 0, so a later login
-- never silently re-enables anything.
CREATE TABLE sync_repo (
    repo_id       TEXT PRIMARY KEY REFERENCES repo(id) ON DELETE CASCADE,
    enabled       INTEGER NOT NULL CHECK (enabled IN (0,1)),
    prompts       TEXT NOT NULL DEFAULT 'include' CHECK (prompts IN ('include','exclude')),
    display_name  TEXT NOT NULL,
    enabled_at    INTEGER NOT NULL,      -- events older than this are never pushed
    server_state  TEXT NOT NULL DEFAULT 'ok' CHECK (server_state IN ('ok','disabled','forbidden')),
    gap_count     INTEGER NOT NULL DEFAULT 0,
    gap_since     INTEGER,
    next_view_at  INTEGER,               -- next hotspots summary due
    updated_at    INTEGER NOT NULL
) STRICT;

-- The outbox: small references, payload built at push time.
CREATE TABLE sync_outbox (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id      TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    kind         TEXT NOT NULL CHECK (kind IN ('intent','burst','snapshot','restore','view_summary')),
    subject_id   TEXT NOT NULL,          -- ULID of the local row
    enqueued_at  INTEGER NOT NULL,
    state        TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','dead')),
    touch        INTEGER NOT NULL DEFAULT 0,   -- bumped when a later change folds into this row
    attempts     INTEGER NOT NULL DEFAULT 0,
    dead_reason  TEXT,                         -- sanitised reason code, <= 128 printable ASCII
    dead_at      INTEGER
) STRICT;
-- At most one pending row per subject: a later change bumps `touch` on it, and
-- the payload is built late, so the newest version is what goes out.
CREATE UNIQUE INDEX sync_outbox_pending_uq ON sync_outbox(kind, subject_id) WHERE state = 'pending';
CREATE INDEX sync_outbox_state_seq_ix ON sync_outbox(state, seq);

-- Hotspots summaries computed by the sync thread; an outbox row references one.
CREATE TABLE sync_view_summary (
    id           TEXT PRIMARY KEY,       -- ULID
    repo_id      TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    computed_at  INTEGER NOT NULL,
    payload_json TEXT NOT NULL           -- engram_wire::ViewSummaryData, unredacted (redacted at push)
) STRICT;
