-- Phase 4 storage base (spec §11.1, §9.1 and §11.4).
-- Sessions and engine configs keep only their identity/timestamp columns here; later phases
-- must extend them with new numbered migrations rather than adding business columns in place.
CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    created_at INTEGER NOT NULL
);

CREATE TABLE tasks (
    id TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE task_events (
    task_id TEXT NOT NULL REFERENCES tasks(id),
    seq INTEGER NOT NULL,
    kind TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (task_id, seq)
);

CREATE TABLE outbox (
    event_id TEXT PRIMARY KEY,
    topic TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE resource_locks (
    key TEXT NOT NULL,
    owner_task_id TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (key, owner_task_id)
);

CREATE INDEX idx_resource_locks_owner ON resource_locks(owner_task_id);
CREATE INDEX idx_resource_locks_expiry ON resource_locks(expires_at);

CREATE TABLE approvals (
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    status TEXT NOT NULL,
    worktree_head TEXT NOT NULL,
    snapshot_hash TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_approvals_task ON approvals(task_id);

CREATE TABLE sandbox_tickets (
    id TEXT PRIMARY KEY,
    approval_id TEXT NOT NULL REFERENCES approvals(id),
    expires_at INTEGER NOT NULL,
    consumed_at INTEGER
);

CREATE INDEX idx_sandbox_tickets_approval ON sandbox_tickets(approval_id);
CREATE INDEX idx_sandbox_tickets_expiry ON sandbox_tickets(expires_at);

CREATE TABLE operations (
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    status TEXT NOT NULL,
    args_hash TEXT NOT NULL,
    result TEXT,
    created_at INTEGER NOT NULL,
    claimed_at INTEGER,
    completed_at INTEGER
);

CREATE INDEX idx_operations_task ON operations(task_id);
CREATE INDEX idx_operations_status ON operations(status);

CREATE TABLE idempotency_keys (
    key TEXT PRIMARY KEY,
    operation_id TEXT NOT NULL REFERENCES operations(id),
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_idempotency_keys_operation ON idempotency_keys(operation_id);

CREATE TABLE engine_configs (
    id TEXT PRIMARY KEY,
    updated_at INTEGER NOT NULL
);
