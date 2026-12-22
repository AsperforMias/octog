-- Preserve applied migration history while moving existing databases to the current domain names.
-- The two CHECK-constrained tables are rebuilt; notice_topics only needs column renames, which
-- preserve its dependent foreign keys and indexes.

CREATE TABLE external_signals_v14 (
    source_id          TEXT    NOT NULL,
    key                TEXT    NOT NULL,
    content_digest     BLOB    NOT NULL CHECK (length(content_digest) = 32),
    headline           TEXT    NOT NULL CHECK (length(CAST(headline AS BLOB)) <= 512),
    observed_at_millis INTEGER NOT NULL,
    cost_class         TEXT    NOT NULL DEFAULT 'free' CHECK (cost_class = 'free'),
    PRIMARY KEY (source_id, key, content_digest)
) WITHOUT ROWID;

INSERT INTO external_signals_v14 (
    source_id,
    key,
    content_digest,
    headline,
    observed_at_millis,
    cost_class
)
SELECT
    source_id,
    key,
    content_digest,
    headline,
    observed_at_millis,
    'free'
FROM external_signals;

DROP TABLE external_signals;
ALTER TABLE external_signals_v14 RENAME TO external_signals;

ALTER TABLE notice_topics RENAME COLUMN salience TO priority_score;
ALTER TABLE notice_topics RENAME COLUMN ignore_count TO dismiss_count;

ALTER TABLE evolution_requests RENAME TO evolution_requests_v13;

CREATE TABLE evolution_requests (
    request_id          TEXT PRIMARY KEY,
    tier                TEXT NOT NULL CHECK (tier IN ('Skill', 'Tool', 'Core')),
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

INSERT INTO evolution_requests (
    request_id,
    tier,
    status,
    target_kind,
    target_payload,
    stable_commit,
    authorization_ref,
    created_at_millis,
    updated_at_millis
)
SELECT
    request_id,
    CASE tier
        WHEN 'L1' THEN 'Skill'
        WHEN 'L2' THEN 'Tool'
        WHEN 'L3' THEN 'Core'
    END,
    status,
    target_kind,
    target_payload,
    stable_commit,
    authorization_ref,
    created_at_millis,
    updated_at_millis
FROM evolution_requests_v13;

CREATE TABLE evolution_audit_v14 (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id    TEXT NOT NULL
                  REFERENCES evolution_requests (request_id) DEFERRABLE INITIALLY DEFERRED,
    event         TEXT NOT NULL,
    payload       TEXT NOT NULL,
    at_millis     INTEGER NOT NULL
);

INSERT INTO evolution_audit_v14 (id, request_id, event, payload, at_millis)
SELECT id, request_id, event, payload, at_millis
FROM evolution_audit;

DROP TABLE evolution_audit;
ALTER TABLE evolution_audit_v14 RENAME TO evolution_audit;
DROP TABLE evolution_requests_v13;

CREATE INDEX idx_evolution_requests_status ON evolution_requests (status);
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
