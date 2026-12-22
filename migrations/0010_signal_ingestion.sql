-- Phase 19 0-Token signal ingestion (RFC 0229 section 5, spec section 16 Phase 19).
--
-- Signals are deduplicated by their full primary key; a restart never re-emits an acknowledged
-- signal because the cursor is committed in the same transaction as the signals.
-- `token_class` is pinned to 'zero' until a later phase migrates the constraint deliberately.
CREATE TABLE external_signals (
    source_id          TEXT    NOT NULL,
    key                TEXT    NOT NULL,
    content_digest     BLOB    NOT NULL CHECK (length(content_digest) = 32),
    headline           TEXT    NOT NULL CHECK (length(CAST(headline AS BLOB)) <= 512),
    observed_at_millis INTEGER NOT NULL,
    token_class        TEXT    NOT NULL DEFAULT 'zero' CHECK (token_class = 'zero'),
    PRIMARY KEY (source_id, key, content_digest)
) WITHOUT ROWID;

-- One row per source. `kind`, `root` and `feed_url` let startup detect a reconfigured source and
-- reset its polling state (RFC 0229 A6); the CHECK keeps every kind-specific column consistent,
-- so a row can always be represented by a valid `SignalCommit`. A reconfigured source has no
-- row at all until its first poll commits (RFC 0229 A6), so no transitional state exists.
CREATE TABLE signal_source_state (
    source_id            TEXT PRIMARY KEY,
    kind                 TEXT    NOT NULL CHECK (kind IN ('directory', 'feed')),
    root                 TEXT,
    cursor_value         TEXT    NOT NULL,
    etag                 TEXT,
    last_modified        TEXT,
    resume_after         TEXT,
    feed_url             TEXT,
    body_digest          BLOB    CHECK (body_digest IS NULL OR length(body_digest) = 32),
    last_polled_at_millis INTEGER NOT NULL,
    CHECK (
        (kind = 'directory' AND root IS NOT NULL AND feed_url IS NULL
            AND etag IS NULL AND last_modified IS NULL AND body_digest IS NULL)
        OR (kind = 'feed' AND root IS NULL AND feed_url IS NOT NULL
            AND resume_after IS NULL AND body_digest IS NOT NULL)
    )
);

-- Complete file table of every directory source after its last committed poll. Rows exist only
-- for a source that has a state row; resetting the source removes them (RFC 0229 A6).
CREATE TABLE signal_source_files (
    source_id    TEXT    NOT NULL REFERENCES signal_source_state (source_id) ON DELETE CASCADE,
    rel_path     TEXT    NOT NULL,
    mtime_millis INTEGER NOT NULL,
    len          INTEGER NOT NULL CHECK (len >= 0),
    digest       BLOB    NOT NULL CHECK (length(digest) = 32),
    PRIMARY KEY (source_id, rel_path)
) WITHOUT ROWID;
