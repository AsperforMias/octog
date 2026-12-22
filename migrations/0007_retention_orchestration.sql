-- Phase 13 durable host repository persistence (spec section 17.13).
CREATE TABLE retention_orchestration_attempts (
    attempt_id TEXT PRIMARY KEY,
    sanitized_plan TEXT NOT NULL,
    target_selection_digest TEXT NOT NULL,
    reserved_state TEXT NOT NULL CHECK (reserved_state IN
        ('Reserved', 'Completed', 'Unknown'))
);

CREATE TABLE retention_orchestration_outcomes (
    attempt_id TEXT PRIMARY KEY REFERENCES retention_orchestration_attempts(attempt_id),
    outcome TEXT NOT NULL CHECK (outcome IN ('Succeeded', 'Failed', 'Unknown')),
    failure_reason TEXT,
    completed_at INTEGER NOT NULL
);

CREATE INDEX idx_retention_orchestration_state
    ON retention_orchestration_attempts(reserved_state);
