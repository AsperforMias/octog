-- Phase 21 controlled evolution (RFC 0268 sections 1 and 5).
--
-- One row per request plus an append-only audit ledger. The audit table is enforced as
-- append-only by triggers: no UPDATE or DELETE is accepted, whatever the caller.
-- The audit foreign key is deferred so `create` can write the audit row before the request
-- row inside one transaction; the constraint is checked when that transaction commits.
CREATE TABLE evolution_requests (
    request_id          TEXT PRIMARY KEY,
    tier                TEXT NOT NULL CHECK (tier IN ('L1', 'L2', 'L3')),
    status              TEXT NOT NULL CHECK (status IN
        ('Requested', 'Validating', 'AwaitingApproval', 'Applied', 'Rejected', 'RolledBack',
         'NeedsHumanCheck', 'Failed')),
    target_kind         TEXT NOT NULL,
    target_payload      TEXT NOT NULL,
    stable_commit       TEXT,
    authorization_ref   TEXT NOT NULL CHECK (length(trim(authorization_ref)) > 0),
    created_at_millis   INTEGER NOT NULL,
    updated_at_millis   INTEGER NOT NULL
);

CREATE INDEX idx_evolution_requests_status ON evolution_requests (status);

CREATE TABLE evolution_audit (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id    TEXT NOT NULL
                  REFERENCES evolution_requests (request_id) DEFERRABLE INITIALLY DEFERRED,
    event         TEXT NOT NULL,
    payload       TEXT NOT NULL,
    at_millis     INTEGER NOT NULL
);

CREATE INDEX idx_evolution_audit_request ON evolution_audit (request_id, id);

CREATE TRIGGER evolution_audit_rejects_update
BEFORE UPDATE ON evolution_audit
BEGIN
    SELECT RAISE(ABORT, 'evolution_audit is append-only');
END;

CREATE TRIGGER evolution_audit_rejects_delete
BEFORE DELETE ON evolution_audit
BEGIN
    SELECT RAISE(ABORT, 'evolution_audit is append-only');
END;
