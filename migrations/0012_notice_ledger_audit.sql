-- Phase 20 notice decisions, reviews and events (RFC 0246 sections 4, 5 and 8).
--
-- Migration 0011 (already applied) owns topics, intents and operations; this migration only
-- appends the audit tables. Every new signal yields exactly one decision row keyed by its
-- canonical signal identity, so a signal whose gate pass failed after the watcher committed it
-- can be found again by source id, signal key and content digest instead of by a hash.
CREATE TABLE notice_decisions (
    decision_id          TEXT PRIMARY KEY,
    intent_id            TEXT UNIQUE REFERENCES notice_intents (intent_id),
    topic_id             TEXT NOT NULL REFERENCES notice_topics (topic_id),
    source_id            TEXT NOT NULL,
    signal_key           TEXT NOT NULL,
    content_digest       BLOB NOT NULL CHECK (length(content_digest) = 32),
    urgency              TEXT NOT NULL CHECK (urgency IN ('normal', 'urgent')),
    decision             TEXT NOT NULL,
    reason               TEXT NOT NULL,
    deliver_after_millis INTEGER,
    decided_at_millis    INTEGER NOT NULL
);

CREATE UNIQUE INDEX idx_notice_decisions_signal
    ON notice_decisions (source_id, signal_key, content_digest);

CREATE TABLE notice_operation_reviews (
    review_id      TEXT PRIMARY KEY,
    operation_id   TEXT NOT NULL REFERENCES notice_operations (operation_id),
    reviewer       TEXT NOT NULL,
    reviewed_at    INTEGER NOT NULL,
    review_outcome TEXT NOT NULL CHECK (review_outcome IN
        ('ConfirmedSuccess', 'ConfirmedFailure', 'ManuallyClosed')),
    evidence_type  TEXT NOT NULL CHECK (evidence_type IN
        ('ReadOnlyExternalQuery', 'IdempotentResultQuery', 'HumanVoucher')),
    evidence_ref   TEXT NOT NULL
);

CREATE UNIQUE INDEX idx_notice_operation_reviews_operation
    ON notice_operation_reviews (operation_id);

CREATE TABLE notice_events (
    event_id          TEXT PRIMARY KEY,
    intent_id         TEXT REFERENCES notice_intents (intent_id),
    operation_id      TEXT REFERENCES notice_operations (operation_id),
    event_kind        TEXT NOT NULL,
    payload           TEXT NOT NULL,
    created_at_millis INTEGER NOT NULL
);
