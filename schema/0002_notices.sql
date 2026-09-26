-- ---------------------------------------------------------------------------
-- 0002 — agent notices.
--
-- Why this table exists.
--
-- A restore rewrites the working tree. If an agent is mid-session when that
-- happens, its context still asserts edits that are no longer on disk, and it
-- will confidently build on them or re-apply them. Engram's restore then fights
-- the agent whose damage it was undoing.
--
-- MCP revision 2026-07-28 has no server-initiated messages, and `engram mcp`
-- runs as a short-lived stdio child per agent session, so there is nowhere to
-- push to. What is available is the *next* tool call: whatever the agent asks
-- for next, the answer can carry the news. That requires the fact to outlive
-- the process that observed it, which is what this table is for.
--
-- A notice is repo-scoped, not session-scoped, because the case that matters is
-- the restore the agent did *not* make — a human running `engram restore` or
-- clicking the web UI. Restores requested over MCP are not recorded here: that
-- caller already received the full result synchronously in the same response,
-- and telling it again would train agents to ignore the field.
-- ---------------------------------------------------------------------------

CREATE TABLE agent_notice (
    id              TEXT PRIMARY KEY,
    repo_id         TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    at              INTEGER NOT NULL,
    kind            TEXT NOT NULL CHECK (kind IN (
                        'restore',               -- the working tree was rewritten
                        'undo',                  -- a restore was reversed
                        'redo',                  -- a reversed restore was re-applied
                        'gc')),                  -- snapshots were dropped; ids may no longer resolve
    -- The restore / snapshot the notice is about, for correlation in the journal.
    subject_id      TEXT,
    -- What an agent needs to be told, in prose. Stored rather than generated at
    -- delivery time so the wording cannot drift from the facts it described.
    message         TEXT NOT NULL,
    -- Structured form: { "paths": [...], "restore_id": ..., "requested_by": ... }.
    payload_json    TEXT NOT NULL,
    -- Delivery is at-least-once and unacknowledged notices repeat, because an
    -- agent that ignores one field of one tool result must not be left with a
    -- stale view of the filesystem. Repetition is the enforcement; the ack tool
    -- is the courtesy that stops it.
    delivery_count  INTEGER NOT NULL DEFAULT 0,
    last_delivered_at INTEGER,
    acknowledged_at INTEGER
) STRICT;

-- The delivery query: undelivered-enough notices for one repo, oldest first.
CREATE INDEX agent_notice_pending_ix ON agent_notice(repo_id, acknowledged_at, at)
    WHERE acknowledged_at IS NULL;
