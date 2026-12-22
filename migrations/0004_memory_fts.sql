-- Phase 5 derived memory search index (spec section 13).
-- Markdown files remain authoritative; this index is rebuilt and never holds the source of truth.
CREATE VIRTUAL TABLE memory_fts USING fts5(
    memory_id UNINDEXED,
    kind UNINDEXED,
    title,
    body
);

-- One row per indexed memory. Markdown remains authoritative; if these rows and FTS5 rows
-- diverge, `MemoryRepository::reindex` rebuilds the derived state without losing authority.
CREATE TABLE memory_fts_state (
    memory_id TEXT PRIMARY KEY,
    markdown_sha256 TEXT NOT NULL,
    indexed_at INTEGER NOT NULL
);
