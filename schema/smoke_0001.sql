-- Smoke test for migration 0001.
-- Doubles as executable documentation of the write order the daemon must follow:
--   intent_begin -> pre_intent snapshot -> burst open -> file_change -> burst close
--   -> burst snapshot -> restore (pre_restore snapshot first, ops planned, then applied)
--
-- Run:  sqlite3 :memory: ".read schema/0001_init.sql" ".read schema/smoke_0001.sql"

PRAGMA foreign_keys = ON;

BEGIN;

INSERT INTO repo(id, root_path, git_dir, common_dir, root_commit_sha, policy_json,
                 policy_hash, needs_full_scan, created_at, updated_at)
VALUES ('01JAAAAAAAAAAAAAAAAAAAAAAA', '/w/api', '/w/api/.git', '/w/api/.git',
        'aaaa000000000000000000000000000000000000', '{"tier":"tracked_plus_untracked"}',
        'p0', 0, 1000, 1000);

-- Daemon start: no trustworthy prior observation, so a full-fidelity boundary snapshot.
INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, head_sha, head_ref,
                     kind, fidelity, file_count, created_at)
VALUES ('01JS000000000000000000BASE', '01JAAAAAAAAAAAAAAAAAAAAAAA',
        'c000000000000000000000000000000000000000',
        't000000000000000000000000000000000000000',
        'refs/engram/snapshot/01JS000000000000000000BASE',
        'aaaa000000000000000000000000000000000000', 'refs/heads/main',
        'boundary', 'full', 1204, 1000);

-- Agent declares intent over MCP. Confidence 100 is only ever legitimate here.
INSERT INTO intent(id, repo_id, title, body, source, adapter, agent, model, session_id,
                   actor_pid, status, confidence, before_snapshot_id, started_at, updated_at)
VALUES ('01JI00000000000000000RATELIM', '01JAAAAAAAAAAAAAAAAAAAAAAA',
        'add rate limiting to the public API',
        'add a token bucket rate limiter to the public API, 100 req/min per key',
        'mcp', 'claude_code', 'claude-code', 'claude-opus-5', 'sess-7', 44321,
        'open', 100, '01JS000000000000000000BASE', 1100, 1100);

INSERT INTO burst(id, repo_id, intent_id, attribution, attribution_confidence,
                  before_snapshot_id, opened_at, closed_at, close_reason,
                  file_change_count, event_count)
VALUES ('01JB0000000000000000000001', '01JAAAAAAAAAAAAAAAAAAAAAAA', '01JI00000000000000000RATELIM',
        'declared', 100, '01JS000000000000000000BASE', 1200, 1208, 'quiet', 3, 47);

INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, head_sha, head_ref,
                     kind, fidelity, file_count, blobs_written, bytes_written,
                     capture_ms, created_at)
VALUES ('01JS0000000000000000000B01', '01JAAAAAAAAAAAAAAAAAAAAAAA',
        'c111111111111111111111111111111111111111',
        't111111111111111111111111111111111111111',
        'refs/engram/snapshot/01JS0000000000000000000B01',
        'aaaa000000000000000000000000000000000000', 'refs/heads/main',
        'burst', 'incremental', 1206, 3, 9310, 41, 1208);

UPDATE burst SET snapshot_id = '01JS0000000000000000000B01' WHERE id = '01JB0000000000000000000001';

-- Two agent writes and one human save inside the same burst. The origin column is
-- what makes the mixed-authorship case answerable later.
INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, origin,
                        old_blob_sha, new_blob_sha, old_mode, new_mode, size_delta, tracked)
VALUES
 ('01JB0000000000000000000001', 'src/ratelimit.rs', '01JAAAAAAAAAAAAAAAAAAAAAAA', 1201,
  'add', 'fs_write', NULL, 'b111111111111111111111111111111111111111', NULL, 33188, 4102, 0),
 ('01JB0000000000000000000001', 'src/router.rs', '01JAAAAAAAAAAAAAAAAAAAAAAA', 1203,
  'modify', 'fs_write', 'b000000000000000000000000000000000000000',
  'b222222222222222222222222222222222222222', 33188, 33188, 180, 1),
 ('01JB0000000000000000000001', 'src/config.rs', '01JAAAAAAAAAAAAAAAAAAAAAAA', 1207,
  'modify', 'editor_save', 'b333333333333333333333333333333333333333',
  'b444444444444444444444444444444444444444', 33188, 33188, 24, 1);

-- .env.local was created by the agent and refused by policy. Recorded, not silent.
INSERT INTO snapshot_omission(snapshot_id, path, reason, rule, size_bytes)
VALUES ('01JS0000000000000000000B01', '.env.local', 'denied_sensitive', 'builtin:dotenv', 312);
UPDATE snapshot SET omission_count = 1, fidelity = 'partial'
 WHERE id = '01JS0000000000000000000B01';

UPDATE intent SET status = 'closed', outcome = 'partial', ended_at = 1300, updated_at = 1300
 WHERE id = '01JI00000000000000000RATELIM';

-- Restore: pre-image first, always.
INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, head_sha,
                     kind, fidelity, file_count, created_at)
VALUES ('01JS00000000000000000PRERS', '01JAAAAAAAAAAAAAAAAAAAAAAA',
        'c222222222222222222222222222222222222222',
        't111111111111111111111111111111111111111',
        'refs/engram/snapshot/01JS00000000000000000PRERS',
        'aaaa000000000000000000000000000000000000', 'pre_restore', 'full', 1206, 1400);

INSERT INTO restore(id, repo_id, target_snapshot_id, pre_restore_snapshot_id, requested_by,
                    path_filter_json, state, ops_total, started_at)
VALUES ('01JR0000000000000000000001', '01JAAAAAAAAAAAAAAAAAAAAAAA',
        '01JS000000000000000000BASE', '01JS00000000000000000PRERS', 'cli',
        NULL, 'planned', 3, 1401);

INSERT INTO restore_op(restore_id, seq, path, op, blob_sha, mode)
VALUES
 ('01JR0000000000000000000001', 1, 'src/ratelimit.rs', 'delete', NULL, NULL),
 ('01JR0000000000000000000001', 2, 'src/router.rs', 'write',
  'b000000000000000000000000000000000000000', 33188),
 ('01JR0000000000000000000001', 3, 'src/config.rs', 'write',
  'b333333333333333333333333333333333333333', 33188);

UPDATE restore_op SET state = 'applied' WHERE restore_id = '01JR0000000000000000000001';
UPDATE restore SET state = 'applied', ops_applied = 3, finished_at = 1402
 WHERE id = '01JR0000000000000000000001';

INSERT INTO journal(repo_id, at, op, actor, actor_detail, subject_id, payload_json)
VALUES
 ('01JAAAAAAAAAAAAAAAAAAAAAAA', 1100, 'intent_begin', 'mcp', 'claude-code/2.1',
  '01JI00000000000000000RATELIM', '{"title":"add rate limiting to the public API"}'),
 ('01JAAAAAAAAAAAAAAAAAAAAAAA', 1208, 'snapshot', 'daemon', NULL,
  '01JS0000000000000000000B01', '{"kind":"burst","files":3,"ms":41}'),
 ('01JAAAAAAAAAAAAAAAAAAAAAAA', 1208, 'omission', 'daemon', NULL,
  '01JS0000000000000000000B01', '{"path":".env.local","rule":"builtin:dotenv"}'),
 ('01JAAAAAAAAAAAAAAAAAAAAAAA', 1402, 'restore_commit', 'cli', 'engram/0.1.0',
  '01JR0000000000000000000001', '{"ops":3,"undoable_via":"01JS00000000000000000PRERS"}');

COMMIT;

.print '--- timeline_intent (the homepage query) ---'
.mode line
SELECT title, source, agent, status, confidence, burst_count, file_count,
       before_snapshot_id, latest_snapshot_id
  FROM timeline_intent
 WHERE repo_id = '01JAAAAAAAAAAAAAAAAAAAAAAA'
 ORDER BY started_at DESC;

.print '--- timeline_file: history of src/router.rs ---'
.mode column
SELECT path, change_kind, origin, intent_title, agent FROM timeline_file
 WHERE repo_id = '01JAAAAAAAAAAAAAAAAAAAAAAA' AND path = 'src/router.rs';

.print '--- mixed authorship inside one burst ---'
SELECT origin, COUNT(*) AS n FROM file_change
 WHERE burst_id = '01JB0000000000000000000001' GROUP BY origin;

.print '--- FTS: find the intent by prompt text ---'
SELECT id, title FROM intent
 WHERE rowid IN (SELECT rowid FROM intent_fts WHERE intent_fts MATCH 'token AND bucket');

.print '--- what restore --before <intent> resolves to ---'
SELECT i.title, s.id AS restore_target, s.kind, s.fidelity
  FROM intent i JOIN snapshot s ON s.id = i.before_snapshot_id
 WHERE i.id = '01JI00000000000000000RATELIM';

.print '--- undo target for the last restore ---'
SELECT id, state, pre_restore_snapshot_id FROM restore
 WHERE repo_id = '01JAAAAAAAAAAAAAAAAAAAAAAA' ORDER BY started_at DESC LIMIT 1;

.print '--- omissions a restore must warn about ---'
SELECT path, reason, rule FROM snapshot_omission;

.print '--- constraint guards (each must print an error) ---'
.mode list
INSERT INTO snapshot(id, repo_id, commit_sha, tree_sha, ref_name, kind, fidelity, created_at)
VALUES ('bad1', '01JAAAAAAAAAAAAAAAAAAAAAAA', 'x', 'y', 'r', 'nonsense', 'full', 1);
INSERT INTO restore(id, repo_id, target_snapshot_id, pre_restore_snapshot_id, requested_by,
                    state, started_at)
VALUES ('bad2', '01JAAAAAAAAAAAAAAAAAAAAAAA', '01JS000000000000000000BASE', NULL, 'cli',
        'planned', 1);
INSERT INTO file_change(burst_id, path, repo_id, at, change_kind, origin)
VALUES ('01JB0000000000000000000001', 'src/x.rs', '01JAAAAAAAAAAAAAAAAAAAAAAA', 1, 'add', 'telepathy');
INSERT INTO intent(id, repo_id, title, source, status, confidence, started_at, updated_at)
VALUES ('bad3', '01JAAAAAAAAAAAAAAAAAAAAAAA', 't', 'mcp', 'open', 900, 1, 1);
.print '--- end ---'
