-- Phase 8 operation review schema (spec §11.4).
ALTER TABLE operations
    ADD COLUMN review_status TEXT NOT NULL DEFAULT 'Unreviewed'
    CHECK (review_status IN
        ('Unreviewed', 'ConfirmedSuccess', 'ConfirmedFailure', 'ManuallyClosed'));

CREATE TABLE operation_reviews (
    review_id TEXT PRIMARY KEY,
    operation_id TEXT NOT NULL REFERENCES operations(id),
    reviewer TEXT NOT NULL,
    reviewed_at INTEGER NOT NULL,
    review_outcome TEXT NOT NULL CHECK (review_outcome IN
        ('ConfirmedSuccess', 'ConfirmedFailure', 'ManuallyClosed')),
    evidence_type TEXT NOT NULL CHECK (evidence_type IN
        ('ReadOnlyExternalQuery', 'IdempotentResultQuery', 'HumanVoucher')),
    evidence_ref TEXT NOT NULL
);

CREATE UNIQUE INDEX idx_operation_reviews_operation
    ON operation_reviews(operation_id);
