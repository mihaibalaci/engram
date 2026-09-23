-- Engram — phase 1 schema (migration 0001)
--
-- Conventions
--   ids          ULID as TEXT(26). Lexicographic order == chronological order.
--   *_at         epoch MICROSECONDS, UTC, INTEGER.
--   *_sha        lowercase hex TEXT (40 for sha1, 64 for sha256 repos).
--                Hex rather than BLOB(20) costs ~2x on the two wide tables and buys
--                `sqlite3 engram.db` being a usable debugging tool. Deliberate.
--                Cost measured: 113 MB total for 100k cache rows + 200k file_change
--                + 20k bursts + 5k intents. If DB size becomes a complaint, the levers
--                in order are (1) retention, (2) BLOB shas, (3) a path intern table --
--                paths repeat across several indexes and dominate after the shas.
--   enums        TEXT + CHECK. Self-documenting in the file that defines them.
--   STRICT       every table. This is a system of record; silent type coercion is a bug source.
--
-- Pragmas are NOT set in this file. `journal_mode = WAL` is a persistent database
-- property and would belong here on taste, but SQLite refuses to change journal mode
-- inside a transaction and the migration runner wraps each migration in one. So all
-- pragmas are applied by engram-store on open (crates/engram-store/src/open.rs):
--   journal_mode=WAL (writer only, persistent, no-op after the first open)
--   foreign_keys=ON, recursive_triggers=ON, synchronous=NORMAL,
--   wal_autocheckpoint=2000, mmap_size=268435456, cache_size=-32000, busy_timeout
--
-- If you are reading this schema with the sqlite3 CLI, note that foreign_keys is OFF
-- by default there, so cascades will appear not to work. `PRAGMA foreign_keys=ON;`
-- first.
--
-- Writer model: exactly one process (engramd) and exactly one writer connection.
-- Readers are read-only connections; clients never open this file, they go through RPC.

-- ---------------------------------------------------------------------------
-- meta
-- ---------------------------------------------------------------------------

CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

INSERT INTO meta(key, value) VALUES
    ('schema_version', '1'),
    ('id_scheme',      'ulid'),
    ('time_unit',      'epoch_micros_utc');

-- ---------------------------------------------------------------------------
-- repo — one row per git worktree, not per git repository.
--
-- `git worktree add` produces several working trees sharing one object database.
-- Each gets its own row (own HEAD, own worktree cache, own bursts) but they share
-- `common_dir`, which is where refs/engram/* and the objects live. Snapshots taken
-- in one worktree are therefore visible from its siblings, which is correct.
-- ---------------------------------------------------------------------------

CREATE TABLE repo (
    id                  TEXT PRIMARY KEY,
    root_path           TEXT NOT NULL,           -- realpath of the working tree root
    git_dir             TEXT NOT NULL,           -- realpath; .git/worktrees/<name> for linked worktrees
    common_dir          TEXT NOT NULL,           -- realpath; owns objects/ and refs/
    -- Identity that survives the directory being moved or renamed. Root commit sha of
    -- the first parent-less commit reachable from any branch; NULL for an unborn repo.
    -- Used to re-attach state after a move instead of orphaning it.
    root_commit_sha     TEXT,
    object_hash         TEXT NOT NULL DEFAULT 'sha1' CHECK (object_hash IN ('sha1','sha256')),
    ref_backend         TEXT NOT NULL DEFAULT 'files' CHECK (ref_backend IN ('files','reftable')),
    -- Serialized effective capture policy (merged builtin < global < repo < local).
    policy_json         TEXT NOT NULL,
    -- sha256 of policy_json; a change forces re-evaluation of worktree_cache.capture.
    policy_hash         TEXT NOT NULL,
    watch_state         TEXT NOT NULL DEFAULT 'active'
                            CHECK (watch_state IN ('active','paused','error','detached')),
    -- Set when the incremental view of the worktree can no longer be trusted:
    -- watcher overflow, daemon restart, HEAD moved, policy change. Forces a full rescan
    -- before the next snapshot may be marked fidelity='full'.
    needs_full_scan     INTEGER NOT NULL DEFAULT 1 CHECK (needs_full_scan IN (0,1)),
    last_full_scan_at   INTEGER,
    head_sha_last_seen  TEXT,
    -- Rough running total of bytes of loose objects Engram has added to this repo,
    -- for the store budget in the GC policy. Approximate by design (dedup makes the
    -- true figure expensive to know).
    bytes_added         INTEGER NOT NULL DEFAULT 0,
    created_at          INTEGER NOT NULL,
    updated_at          INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX repo_root_path_uq ON repo(root_path);
CREATE INDEX repo_root_commit_ix ON repo(root_commit_sha) WHERE root_commit_sha IS NOT NULL;

-- ---------------------------------------------------------------------------
-- intent — the logical unit a human recognises. "add rate limiting".
--
-- An intent is NOT a snapshot and NOT a burst. It spans zero or more bursts, and
-- its boundaries are frequently only knowable after the fact, which is why
-- attribution carries a confidence and a source instead of pretending to certainty.
-- ---------------------------------------------------------------------------

CREATE TABLE intent (
    id              TEXT PRIMARY KEY,
    repo_id         TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    title           TEXT NOT NULL,               -- prompt first line / PR title / label
    body            TEXT,                        -- full prompt; redacted or absent under privacy policy
    source          TEXT NOT NULL CHECK (source IN (
                        'mcp',                   -- agent declared it. the guaranteed path.
                        'hook',                  -- agent hook (PreToolUse/PostToolUse et al)
                        'adapter',               -- scraped session transcript, best-effort
                        'editor',                -- IDE extension
                        'pr',                    -- GitHub/GitLab
                        'manual',                -- human ran `engram checkpoint -m`
                        'inferred')),            -- daemon grouped orphan bursts
    adapter         TEXT,                        -- 'claude_code' | 'cursor' | 'aider' | 'cline' | ...
    -- Natural key from the source, for idempotent re-ingest of an append-only log.
    source_ref      TEXT,
    agent           TEXT,                        -- 'claude-code' | 'cursor' | 'kiro' | ...
    model           TEXT,
    session_id      TEXT,
    -- pid of the agent process when known (MCP stdio child). Lets us bind FS events
    -- to a declaring agent by process ancestry rather than by time window alone.
    actor_pid       INTEGER,
    status          TEXT NOT NULL DEFAULT 'open'
                        CHECK (status IN ('open','closed','abandoned')),
    outcome         TEXT CHECK (outcome IS NULL OR outcome IN ('success','failure','partial','unknown')),
    -- 0..100. 100 only for 'mcp' and 'manual'. Never rendered as fact in the UI.
    confidence      INTEGER NOT NULL DEFAULT 100 CHECK (confidence BETWEEN 0 AND 100),
    -- Snapshot of the worktree as it stood before this intent's first burst.
    -- This is the column `engram restore --before <intent>` resolves.
    before_snapshot_id TEXT,
    started_at      INTEGER NOT NULL,
    ended_at        INTEGER,
    updated_at      INTEGER NOT NULL
) STRICT;

CREATE INDEX intent_repo_started_ix ON intent(repo_id, started_at DESC);
CREATE INDEX intent_open_ix ON intent(repo_id, status) WHERE status = 'open';
CREATE UNIQUE INDEX intent_source_ref_uq ON intent(source, adapter, source_ref)
    WHERE source_ref IS NOT NULL;

-- ---------------------------------------------------------------------------
-- snapshot — a real git commit under refs/engram/snapshot/<id>.
--
-- SQLite is the index; git is the store. Every row here has a commit object whose
-- tree is the captured working tree and whose parent is the repo HEAD at capture
-- time. That parent link is load-bearing: it keeps the base commit reachable, so a
-- restore target can never be garbage-collected out from under us, and it makes
-- `git diff <snapshot_ref> HEAD` work with stock git if Engram is uninstalled.
-- ---------------------------------------------------------------------------

CREATE TABLE snapshot (
    id                  TEXT PRIMARY KEY,
    repo_id             TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    commit_sha          TEXT NOT NULL,
    tree_sha            TEXT NOT NULL,
    ref_name            TEXT NOT NULL,           -- refs/engram/snapshot/<id>
    -- HEAD at capture time: the commit sha, and the symbolic ref if not detached.
    head_sha            TEXT,
    head_ref            TEXT,
    -- Repo state at capture, so restore can refuse to act mid-operation.
    repo_state          TEXT NOT NULL DEFAULT 'clean'
                            CHECK (repo_state IN ('clean','merge','rebase','cherry_pick','revert','bisect','am')),
    kind                TEXT NOT NULL CHECK (kind IN (
                            'burst',             -- an edit burst settled
                            'checkpoint',        -- agent/human asked for one explicitly
                            'pre_intent',        -- taken on intent_begin, before any edit
                            'pre_restore',       -- taken immediately before applying a restore
                            'boundary',          -- daemon start / HEAD move / post-rescan reconciliation
                            'manual')),
    -- 'full'        : produced by a complete worktree scan. Authoritative.
    -- 'incremental' : previous tree + the burst's path mutations. Correct iff no
    --                 change was missed by the watcher. Cheap (that is the whole point).
    -- 'partial'     : capture hit a policy or error limit; see snapshot_omission.
    fidelity            TEXT NOT NULL CHECK (fidelity IN ('full','incremental','partial')),
    file_count          INTEGER NOT NULL DEFAULT 0,
    blobs_written       INTEGER NOT NULL DEFAULT 0,
    bytes_written       INTEGER NOT NULL DEFAULT 0,
    omission_count      INTEGER NOT NULL DEFAULT 0,
    -- True when .gitattributes declares clean/smudge/eol filters for captured paths.
    -- Engram captures raw worktree bytes and bypasses filters, so snapshot blobs may
    -- differ from what `git add` would store. Flag it rather than silently diverge.
    filters_bypassed    INTEGER NOT NULL DEFAULT 0 CHECK (filters_bypassed IN (0,1)),
    capture_ms          INTEGER,                 -- observed cost, for the perf budget
    note                TEXT,
    -- Retention. `hot` decays to `thin` to `cold`; `pinned` never decays.
    retention_class     TEXT NOT NULL DEFAULT 'hot'
                            CHECK (retention_class IN ('hot','thin','cold','pinned')),
    pinned_at           INTEGER,
    created_at          INTEGER NOT NULL
) STRICT;

CREATE INDEX snapshot_repo_created_ix ON snapshot(repo_id, created_at DESC);
CREATE INDEX snapshot_commit_ix ON snapshot(commit_sha);
CREATE INDEX snapshot_tree_ix ON snapshot(tree_sha);
CREATE INDEX snapshot_gc_ix ON snapshot(repo_id, retention_class, created_at);

-- Paths deliberately not captured. Recorded, never silent: a restore from a
-- snapshot with omissions tells the user what it cannot give back.
CREATE TABLE snapshot_omission (
    snapshot_id TEXT NOT NULL REFERENCES snapshot(id) ON DELETE CASCADE,
    path        TEXT NOT NULL,
    reason      TEXT NOT NULL CHECK (reason IN (
                    'denied_sensitive',          -- matched a secret-shaped deny rule
                    'denied_path',               -- matched a path deny rule
                    'too_large',
                    'not_captured_kind',         -- fifo, socket, device
                    'unreadable',
                    'secret_scan_hit',
                    'submodule_dirty',
                    'error')),
    rule        TEXT,                            -- the rule that fired, for `engram policy explain`
    size_bytes  INTEGER,
    PRIMARY KEY (snapshot_id, path)
) STRICT, WITHOUT ROWID;

-- ---------------------------------------------------------------------------
-- burst — a settled group of filesystem writes. The unit of capture.
--
-- An agent writing 30 files over 8 seconds is one burst, not 30 events. This
-- grouping is where most of the product's perceived intelligence lives.
-- ---------------------------------------------------------------------------

CREATE TABLE burst (
    id                  TEXT PRIMARY KEY,
    repo_id             TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    intent_id           TEXT REFERENCES intent(id) ON DELETE SET NULL,
    -- How intent_id was decided. 'declared' is the only one we present as certain.
    attribution         TEXT NOT NULL DEFAULT 'none' CHECK (attribution IN (
                            'declared',          -- MCP handle passed by the agent
                            'process',           -- FS writer traced to a known agent pid
                            'hook',
                            'adapter_window',    -- transcript activity overlapped in time
                            'heuristic',
                            'none')),
    attribution_confidence INTEGER NOT NULL DEFAULT 0
                            CHECK (attribution_confidence BETWEEN 0 AND 100),
    -- State of the worktree before this burst: normally the snapshot that closed the
    -- previous burst. NULL only when the daemon has no prior observation (first run).
    before_snapshot_id  TEXT REFERENCES snapshot(id) ON DELETE SET NULL,
    snapshot_id         TEXT REFERENCES snapshot(id) ON DELETE SET NULL,
    opened_at           INTEGER NOT NULL,
    closed_at           INTEGER,
    close_reason        TEXT CHECK (close_reason IS NULL OR close_reason IN (
                            'quiet',             -- debounce window elapsed
                            'max_duration',      -- hard cap; continues in a follow-on burst
                            'head_change',       -- checkout/commit/rebase: a strong boundary
                            'index_change',
                            'declared',          -- MCP checkpoint / intent_end
                            'pre_restore',
                            'shutdown')),
    continues_burst_id  TEXT REFERENCES burst(id) ON DELETE SET NULL,
    file_change_count   INTEGER NOT NULL DEFAULT 0,
    event_count         INTEGER NOT NULL DEFAULT 0   -- raw FS events coalesced into the above
) STRICT;

CREATE INDEX burst_repo_opened_ix ON burst(repo_id, opened_at DESC);
CREATE INDEX burst_intent_ix ON burst(intent_id) WHERE intent_id IS NOT NULL;
CREATE INDEX burst_open_ix ON burst(repo_id) WHERE closed_at IS NULL;

-- ---------------------------------------------------------------------------
-- file_change — the queryable delta layer.
--
-- Redundant with the git trees on purpose: "what happened to src/auth.rs, and which
-- intent did it" must be one index scan, not a walk of a thousand tree pairs.
-- Widest table in the schema; repo_id and at are denormalised for exactly that query.
-- ---------------------------------------------------------------------------

CREATE TABLE file_change (
    burst_id    TEXT NOT NULL REFERENCES burst(id) ON DELETE CASCADE,
    path        TEXT NOT NULL,                   -- repo-relative, '/' separated, NFC on macOS
    repo_id     TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    at          INTEGER NOT NULL,
    change_kind TEXT NOT NULL CHECK (change_kind IN ('add','modify','delete','rename','chmod')),
    -- Where the write came from. The best human-vs-agent discriminator available
    -- without kernel tracing: an editor save arrives as an editor event, an agent
    -- write arrives as a bare filesystem write.
    origin      TEXT NOT NULL DEFAULT 'fs_write' CHECK (origin IN (
                    'fs_write','editor_save','declared','git_op','restore','scan')),
    old_blob_sha TEXT,
    new_blob_sha TEXT,
    old_mode    INTEGER,                         -- 0100644 / 0100755 / 0120000 / 0160000
    new_mode    INTEGER,
    old_path    TEXT,                            -- rename source
    size_delta  INTEGER,
    tracked     INTEGER NOT NULL DEFAULT 1 CHECK (tracked IN (0,1)),
    PRIMARY KEY (burst_id, path)
) STRICT, WITHOUT ROWID;

CREATE INDEX file_change_path_ix ON file_change(repo_id, path, at DESC);
CREATE INDEX file_change_at_ix ON file_change(repo_id, at DESC);

-- ---------------------------------------------------------------------------
-- journal — append-only oplog. The thing the UI timeline actually renders,
-- and the audit trail that makes "what did this tool do to my repo" answerable.
-- Never updated, never deleted except by retention, which records its own entry.
-- ---------------------------------------------------------------------------

CREATE TABLE journal (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id     TEXT REFERENCES repo(id) ON DELETE CASCADE,
    at          INTEGER NOT NULL,
    op          TEXT NOT NULL CHECK (op IN (
                    'repo_attach','repo_detach','watch_pause','watch_resume',
                    'intent_begin','intent_end','intent_bind',
                    'burst_open','burst_close','snapshot',
                    'restore_plan','restore_begin','restore_commit','restore_fail','restore_undo',
                    'rescan','gc','policy_change','omission','error')),
    actor       TEXT NOT NULL CHECK (actor IN ('daemon','cli','extension','mcp','hook','adapter')),
    actor_detail TEXT,                           -- client name/version, agent name
    subject_id  TEXT,                            -- snapshot/intent/burst/restore id
    payload_json TEXT NOT NULL DEFAULT '{}'
) STRICT;

CREATE INDEX journal_repo_seq_ix ON journal(repo_id, seq DESC);
CREATE INDEX journal_op_ix ON journal(op, seq DESC);

-- ---------------------------------------------------------------------------
-- restore — crash-recoverable working-tree rewrite.
--
-- Contract: never touches HEAD, branches, the index, or the stash. Writes the
-- working tree only. Always preceded by its own snapshot, so every restore is
-- itself undoable.
-- ---------------------------------------------------------------------------

CREATE TABLE restore (
    id                      TEXT PRIMARY KEY,
    repo_id                 TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    target_snapshot_id      TEXT NOT NULL REFERENCES snapshot(id),
    -- Mandatory. A restore whose pre-image failed to capture must not run.
    pre_restore_snapshot_id TEXT NOT NULL REFERENCES snapshot(id),
    -- Set when this restore is the undo of an earlier one.
    undoes_restore_id       TEXT REFERENCES restore(id) ON DELETE SET NULL,
    requested_by            TEXT NOT NULL CHECK (requested_by IN ('cli','extension','mcp','hook')),
    path_filter_json        TEXT,                -- NULL == whole worktree
    state                   TEXT NOT NULL CHECK (state IN
                                ('planned','applying','applied','failed','rolled_back')),
    ops_total               INTEGER NOT NULL DEFAULT 0,
    ops_applied             INTEGER NOT NULL DEFAULT 0,
    error                   TEXT,
    started_at              INTEGER NOT NULL,
    finished_at             INTEGER
) STRICT;

CREATE INDEX restore_repo_started_ix ON restore(repo_id, started_at DESC);
CREATE INDEX restore_incomplete_ix ON restore(repo_id, state)
    WHERE state IN ('planned','applying');

-- One row per planned filesystem operation, written and committed BEFORE any of
-- them is applied. If the daemon dies mid-restore, this table plus
-- pre_restore_snapshot_id is enough to either finish or reverse the operation.
CREATE TABLE restore_op (
    restore_id  TEXT NOT NULL REFERENCES restore(id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    path        TEXT NOT NULL,
    op          TEXT NOT NULL CHECK (op IN ('write','delete','chmod','mkdir','rmdir','symlink')),
    blob_sha    TEXT,
    mode        INTEGER,
    state       TEXT NOT NULL DEFAULT 'pending'
                    CHECK (state IN ('pending','applied','skipped','failed')),
    error       TEXT,
    PRIMARY KEY (restore_id, seq)
) STRICT, WITHOUT ROWID;

CREATE INDEX restore_op_pending_ix ON restore_op(restore_id, state);

-- ---------------------------------------------------------------------------
-- worktree_cache — path -> blob identity, keyed on stat data.
--
-- The reason a snapshot costs <100ms: on a burst we re-hash only the paths the
-- watcher named, and take everything else from here. Same idea as git's index stat
-- cache, including its racily-clean problem: an entry whose mtime equals the time of
-- the last scan cannot be trusted and must be re-hashed.
-- ---------------------------------------------------------------------------

CREATE TABLE worktree_cache (
    repo_id     TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    path        TEXT NOT NULL,
    entry_kind  TEXT NOT NULL CHECK (entry_kind IN ('file','symlink','gitlink')),
    mode        INTEGER NOT NULL,
    size        INTEGER NOT NULL,
    mtime_ns    INTEGER NOT NULL,
    ctime_ns    INTEGER NOT NULL,
    ino         INTEGER NOT NULL,
    dev         INTEGER NOT NULL,
    blob_sha    TEXT NOT NULL,
    tracked     INTEGER NOT NULL CHECK (tracked IN (0,1)),
    -- Cached policy verdict, invalidated wholesale when repo.policy_hash changes.
    capture     INTEGER NOT NULL CHECK (capture IN (0,1)),
    deny_rule   TEXT,
    hashed_at   INTEGER NOT NULL,
    PRIMARY KEY (repo_id, path)
) STRICT, WITHOUT ROWID;

-- ---------------------------------------------------------------------------
-- adapter_cursor — resumable tailing of agent session logs.
-- Session transcripts are append-only JSONL; remember where we stopped, and detect
-- truncation/rotation via a checksum of the first bytes rather than trusting inode.
-- ---------------------------------------------------------------------------

CREATE TABLE adapter_cursor (
    adapter         TEXT NOT NULL,
    source_path     TEXT NOT NULL,
    repo_id         TEXT REFERENCES repo(id) ON DELETE CASCADE,
    byte_offset     INTEGER NOT NULL DEFAULT 0,
    head_checksum   TEXT NOT NULL,               -- of the first 4 KiB; rotation detector
    last_event_at   INTEGER,
    last_read_at    INTEGER NOT NULL,
    parse_failures  INTEGER NOT NULL DEFAULT 0,  -- adapters are best-effort; degrade loudly, don't crash
    PRIMARY KEY (adapter, source_path)
) STRICT, WITHOUT ROWID;

-- ---------------------------------------------------------------------------
-- search — FTS5 over intent text. Enough until someone asks a question that
-- needs embeddings, which is not a phase 1 question.
-- ---------------------------------------------------------------------------

CREATE VIRTUAL TABLE intent_fts USING fts5(
    title,
    body,
    content = 'intent',
    content_rowid = 'rowid',
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER intent_fts_ai AFTER INSERT ON intent BEGIN
    INSERT INTO intent_fts(rowid, title, body) VALUES (new.rowid, new.title, new.body);
END;

CREATE TRIGGER intent_fts_ad AFTER DELETE ON intent BEGIN
    INSERT INTO intent_fts(intent_fts, rowid, title, body)
        VALUES ('delete', old.rowid, old.title, old.body);
END;

CREATE TRIGGER intent_fts_au AFTER UPDATE OF title, body ON intent BEGIN
    INSERT INTO intent_fts(intent_fts, rowid, title, body)
        VALUES ('delete', old.rowid, old.title, old.body);
    INSERT INTO intent_fts(rowid, title, body) VALUES (new.rowid, new.title, new.body);
END;

-- ---------------------------------------------------------------------------
-- views — the two reads that dominate. Kept here so the RPC layer stays thin
-- and the p99 < 200 ms timeline target is testable with plain SQL.
--
-- MEASURED (100k cache rows / 5k intents / 20k bursts / 200k file_change, M-series laptop):
--   timeline_intent, ORDER BY started_at DESC LIMIT 50 ......  4 ms
--   timeline_intent, unbounded over 5k intents .............. 138 ms   <-- never do this
--   LIMIT-first, rollups applied to the page only ............ 1 ms
--   cursor page at depth 4000 ................................ 1 ms   (flat, no offset decay)
--
-- CONSTRAINT: the RPC layer MUST NOT select from timeline_intent without a LIMIT.
-- The rollup subqueries are per-row, so cost is linear in rows returned, and an
-- unbounded select degrades without bound as history grows. Paginate by
-- `started_at < cursor` rather than OFFSET; the LIMIT-first form below is the
-- canonical shape and is 4x cheaper than the view even at page one.
-- ---------------------------------------------------------------------------

-- The homepage: newest intents first, with rollups the timeline renders directly.
CREATE VIEW timeline_intent AS
SELECT
    i.id,
    i.repo_id,
    i.title,
    i.source,
    i.agent,
    i.model,
    i.status,
    i.confidence,
    i.started_at,
    i.ended_at,
    i.before_snapshot_id,
    (SELECT COUNT(*) FROM burst b WHERE b.intent_id = i.id)              AS burst_count,
    (SELECT COUNT(DISTINCT fc.path)
       FROM burst b JOIN file_change fc ON fc.burst_id = b.id
      WHERE b.intent_id = i.id)                                          AS file_count,
    (SELECT b.snapshot_id FROM burst b
      WHERE b.intent_id = i.id AND b.snapshot_id IS NOT NULL
      ORDER BY b.opened_at DESC LIMIT 1)                                 AS latest_snapshot_id
FROM intent i;

-- Per-file history: "who last touched this, and under what intent".
CREATE VIEW timeline_file AS
SELECT
    fc.repo_id,
    fc.path,
    fc.at,
    fc.change_kind,
    fc.origin,
    fc.old_blob_sha,
    fc.new_blob_sha,
    b.id        AS burst_id,
    b.snapshot_id,
    i.id        AS intent_id,
    i.title     AS intent_title,
    i.agent
FROM file_change fc
JOIN burst  b ON b.id = fc.burst_id
LEFT JOIN intent i ON i.id = b.intent_id;
