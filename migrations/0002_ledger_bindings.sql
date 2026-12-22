-- Phase 4 ledger bindings, idempotency and outbox delivery state (spec §11.3-§11.5).
ALTER TABLE operations ADD COLUMN tool_name TEXT NOT NULL DEFAULT '';
ALTER TABLE operations ADD COLUMN idempotency_key TEXT;

CREATE UNIQUE INDEX idx_operations_idempotency
    ON operations(task_id, tool_name, idempotency_key)
    WHERE idempotency_key IS NOT NULL;

ALTER TABLE sandbox_tickets ADD COLUMN task_id TEXT NOT NULL DEFAULT '';
ALTER TABLE sandbox_tickets ADD COLUMN operation_id TEXT;
ALTER TABLE sandbox_tickets ADD COLUMN session_id TEXT NOT NULL DEFAULT '';
ALTER TABLE sandbox_tickets ADD COLUMN tool_name TEXT NOT NULL DEFAULT '';
ALTER TABLE sandbox_tickets ADD COLUMN args_hash TEXT NOT NULL DEFAULT '';
ALTER TABLE sandbox_tickets ADD COLUMN workdir TEXT NOT NULL DEFAULT '';
ALTER TABLE sandbox_tickets ADD COLUMN snapshot_hash TEXT NOT NULL DEFAULT '';

ALTER TABLE outbox ADD COLUMN published_at INTEGER;
