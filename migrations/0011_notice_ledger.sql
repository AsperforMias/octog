-- Phase 20 quiet gate and crash-safe notice ledger (RFC 0246 section 4).
--
-- Notice delivery is intentionally separate from the task-bound operations ledger: it has no
-- Task. The partial index is the storage-level concurrency boundary against duplicate delivery.
CREATE TABLE notice_topics (
    topic_id              TEXT PRIMARY KEY,
    source_id             TEXT NOT NULL,
    urgency               TEXT NOT NULL CHECK (urgency IN ('normal','urgent')),
    salience              INTEGER NOT NULL,
    ignore_count          INTEGER NOT NULL,
    last_notice_at_millis INTEGER,
    updated_at_millis     INTEGER NOT NULL
);

CREATE TABLE notice_intents (
    intent_id             TEXT PRIMARY KEY,
    topic_id              TEXT NOT NULL REFERENCES notice_topics (topic_id),
    urgency               TEXT NOT NULL CHECK (urgency IN ('normal','urgent')),
    dedupe_key            TEXT NOT NULL UNIQUE,
    headline              TEXT NOT NULL,
    state                 TEXT NOT NULL CHECK (state IN ('inbox','deferred','queued','closed')),
    reason                TEXT NOT NULL,
    deliver_after_millis  INTEGER,
    created_at_millis     INTEGER NOT NULL,
    updated_at_millis     INTEGER NOT NULL
);

CREATE TABLE notice_operations (
    operation_id         TEXT PRIMARY KEY,
    intent_id            TEXT NOT NULL REFERENCES notice_intents (intent_id),
    channel              TEXT NOT NULL,
    attempt              INTEGER NOT NULL,
    idempotency_key      TEXT NOT NULL UNIQUE,
    status               TEXT NOT NULL CHECK (status IN ('Pending','Executing','Succeeded','Failed','Unknown')),
    review_status        TEXT NOT NULL CHECK (review_status IN ('Unreviewed','ConfirmedSuccess','ConfirmedFailure','ManuallyClosed')),
    created_at_millis    INTEGER NOT NULL,
    started_at_millis    INTEGER,
    dispatched_at_millis INTEGER,
    finished_at_millis   INTEGER,
    result_summary       TEXT NOT NULL DEFAULT ''
);

CREATE UNIQUE INDEX idx_notice_ops_pending
    ON notice_operations (intent_id)
    WHERE status IN ('Pending','Executing');
