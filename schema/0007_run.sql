-- ---------------------------------------------------------------------------
-- 0007 — supervised runs (`engram run -- <command>`).
--
-- A run is one `intent` row (source 'manual', adapter 'run') plus one row here.
-- The metadata a run needs has no home in `intent`: the end snapshot, the
-- child's exit status, the heartbeat that tells a live run from an orphan, the
-- argument count and the working directory. `journal.payload_json` cannot be
-- queried by time window and is documented as append-only and prunable, and
-- adding a 'run' value to `intent.source` would mean rebuilding `intent` and
-- changing the wire enum the central server validates.
--
-- The overlap rule needs "runs of this repository whose scan-to-scan window
-- intersects [a, b]", which is what `run_repo_window_ix` serves.
--
-- Nothing here is synced. No sync reader selects from `run`: the synced form of
-- a run is its `intent` row, which carries a redacted label and agent only.
-- `argv0` is the redacted first argument; the other arguments are never stored
-- unless the user passes --record-args, and then only in `args_json`, locally.
--
-- Additive: one table, one index. No existing row changes, so a v6 database
-- migrates in place and comes out with an empty `run`.
-- ---------------------------------------------------------------------------
CREATE TABLE run (
    intent_id       TEXT PRIMARY KEY REFERENCES intent(id) ON DELETE CASCADE,
    repo_id         TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    -- Child lifetime: start stamped after the start snapshot is committed, end is the
    -- supervisor-reported exit time (NULL while running). Used for display and for
    -- linking adapter prompts to a run.
    started_at      INTEGER NOT NULL,
    ended_at        INTEGER,
    -- Overlap window. window_start is read before the start scan, window_end after the
    -- end scan, so both scans are inside it. NULL window_end = still running (open).
    window_start    INTEGER NOT NULL,
    window_end      INTEGER,
    -- Heartbeat. A running run whose last_seen_at is older than the stale threshold is
    -- treated as abandoned.
    last_seen_at    INTEGER NOT NULL,
    state           TEXT NOT NULL CHECK (state IN (
                        'running',
                        'exited',                -- the child exited with a status code
                        'signaled',              -- the child was killed by a signal
                        'not_started',           -- the supervisor never started the child
                        'abandoned')),           -- the supervisor vanished; end is approximate
    exit_code       INTEGER,
    exit_signal     INTEGER,
    argv0           TEXT NOT NULL,               -- redacted, at most 256 chars
    argc            INTEGER NOT NULL CHECK (argc >= 1),
    cwd_rel         TEXT,                        -- relative to the repo root; '' = root; NULL = outside
    end_snapshot_id TEXT REFERENCES snapshot(id) ON DELETE SET NULL,
    -- 0 when the run was abandoned and its end snapshot is only the nearest earlier one.
    end_exact       INTEGER NOT NULL DEFAULT 1 CHECK (end_exact IN (0,1)),
    changed_paths   INTEGER,                     -- paths differing between start and end snapshot
    agent_family    TEXT,                        -- 'claude_code' when the agent name says so
    args_json       TEXT,                        -- NULL unless --record-args; redacted, local only
    CHECK (window_start <= started_at),
    CHECK (window_end IS NULL OR window_end >= window_start)
) STRICT;

CREATE INDEX run_repo_window_ix ON run(repo_id, window_start);
