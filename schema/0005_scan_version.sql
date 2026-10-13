-- ---------------------------------------------------------------------------
-- 0005 — which scanner derived each row, and in what order.
--
-- `file_import_scan` memoised on blob SHA alone, so an Engram upgrade that
-- changed edge extraction never re-derived edges for unchanged files. The
-- memo key needs the deriving code's version in it, not just the input's.
--
-- DEFAULT 0 is deliberate: every existing row becomes older than any
-- `SCANNER_VERSION` this build ships, so the first full scan after the
-- upgrade re-derives all of them exactly once.
--
-- `derived_seq` is the fence between the two writers of this table. The
-- one-shot full scan runs on its own thread now, concurrently with the
-- incremental refresh a settling burst performs, and the two do not have
-- equal claim on the truth: the burst's row is derived from the newest
-- snapshot tree in existence, the pass's from whatever tree was latest when
-- it started. So the pass's writes and prunes are conditional on the row it
-- would overwrite being older than the pass, and "older" is a sequence
-- allocated from `meta.derive_seq` inside the write transaction — not a wall
-- clock, which `Micros::now()` cannot promise advances monotonically. A row
-- at 0 predates every pass, which is exactly right for rows this migration
-- back-fills.
-- ---------------------------------------------------------------------------

ALTER TABLE file_import_scan ADD COLUMN scanner INTEGER NOT NULL DEFAULT 0;
ALTER TABLE file_import_scan ADD COLUMN derived_seq INTEGER NOT NULL DEFAULT 0;

-- Seeded so the counter is discoverable with the `sqlite3` CLI rather than
-- appearing out of nowhere on the first write. The allocating upsert in
-- `engram-store::imports` works either way.
INSERT INTO meta(key, value) VALUES ('derive_seq', '0')
ON CONFLICT(key) DO NOTHING;
