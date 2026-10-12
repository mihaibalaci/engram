-- ---------------------------------------------------------------------------
-- 0003 — import edges.
--
-- The causal half of the blast radius. `file_change` can show that two files
-- historically moved together; this says one imports the other, which is a
-- different and stronger claim and the only one that justifies the words
-- "depends on" in front of a user about to destroy work.
--
-- Scanned from source and resolved against a snapshot tree, so an edge exists
-- only when its target is a file Engram actually captured. See
-- `engram-graph`'s module docs for why that resolve-or-drop rule is what makes
-- a scanner acceptable in place of a parser.
-- ---------------------------------------------------------------------------

CREATE TABLE file_import (
    repo_id     TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    from_path   TEXT NOT NULL,
    to_path     TEXT NOT NULL,
    lang        TEXT NOT NULL CHECK (lang IN ('rust','python','typescript','go')),
    -- How the specifier was resolved. Carried so a precise relative import and a
    -- coarse package-directory match are not presented as the same claim.
    how         TEXT NOT NULL CHECK (how IN ('relative','module_decl','rooted','package')),
    -- 0..100, derived from `how`. Stored rather than computed at read time so a
    -- change to the weighting does not silently rewrite history already shown
    -- to a user.
    confidence  INTEGER NOT NULL CHECK (confidence BETWEEN 0 AND 100),
    scanned_at  INTEGER NOT NULL,
    PRIMARY KEY (repo_id, from_path, to_path)
) STRICT, WITHOUT ROWID;

-- The blast-radius query is the *reverse* one — "which files import these" —
-- so this index is the reason the feature is affordable at all. Without it,
-- every restore plan would table-scan every edge in the repository.
CREATE INDEX file_import_to_ix ON file_import(repo_id, to_path);

-- Which files have been scanned, and when.
--
-- Without this, a file with no imports is indistinguishable from a file that was
-- never looked at, and "no dependencies found" would be unable to tell the
-- difference between a leaf module and an unscanned language. Coverage is a
-- number the user is entitled to see before trusting the answer.
CREATE TABLE file_import_scan (
    repo_id     TEXT NOT NULL REFERENCES repo(id) ON DELETE CASCADE,
    path        TEXT NOT NULL,
    lang        TEXT NOT NULL,
    -- Blob the edges were derived from. An unchanged blob needs no rescan, which
    -- is what makes the incremental refresh after each burst nearly free.
    blob_sha    TEXT NOT NULL,
    edges       INTEGER NOT NULL DEFAULT 0,
    scanned_at  INTEGER NOT NULL,
    PRIMARY KEY (repo_id, path)
) STRICT, WITHOUT ROWID;
