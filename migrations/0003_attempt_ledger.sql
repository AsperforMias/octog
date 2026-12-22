-- Phase 4 attempt lifecycle and ledger bindings (spec section 8.4).
CREATE TABLE attempts (
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    session_id TEXT NOT NULL REFERENCES sessions(id),
    reason TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    ended_at INTEGER
);

CREATE INDEX idx_attempts_task ON attempts(task_id);
CREATE INDEX idx_attempts_session ON attempts(session_id);

ALTER TABLE approvals ADD COLUMN attempt_id TEXT NOT NULL REFERENCES attempts(id);
ALTER TABLE sandbox_tickets ADD COLUMN attempt_id TEXT NOT NULL REFERENCES attempts(id);
ALTER TABLE operations ADD COLUMN attempt_id TEXT NOT NULL REFERENCES attempts(id);
