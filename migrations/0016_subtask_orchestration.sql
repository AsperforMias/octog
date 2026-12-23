-- Phase 23-C sub-session orchestration storage (RFC 0006 sections 1.2 D2-D5 and D8, 2.1-2.4).
--
-- Every change is additive: new columns default to NULL or 0 and new tables start empty, so
-- existing rows, migration history and startup reconciliation keep their behaviour. The
-- orchestration transactions that write these rows land in later P23-C steps; this migration
-- only fixes the storage-level invariants they rely on.

-- Lineage (D2). A top-level Task keeps every lineage column NULL; a child Task sets all of them.
-- The unique slot is (parent_task_id, title); `agent` is an attribute and an addressing filter,
-- not part of the key. The partial index never compares top-level Tasks with each other.
ALTER TABLE tasks ADD COLUMN parent_task_id TEXT REFERENCES tasks(id)
    CHECK (parent_task_id IS NULL OR parent_task_id <> id);
ALTER TABLE tasks ADD COLUMN root_task_id TEXT REFERENCES tasks(id)
    CHECK ((root_task_id IS NULL) = (parent_task_id IS NULL));
ALTER TABLE tasks ADD COLUMN agent TEXT
    CHECK ((agent IS NULL) = (parent_task_id IS NULL) AND (agent IS NULL OR length(agent) > 0));
ALTER TABLE tasks ADD COLUMN title TEXT
    CHECK ((title IS NULL) = (parent_task_id IS NULL) AND (title IS NULL OR length(title) > 0));

-- Same-parent causal order. `causal_seq` on a parent row is the last number issued for that
-- parent; it is advanced only inside the BEGIN IMMEDIATE transaction that also writes the row
-- carrying the new number (child creation, dispatch, completion notice, inbox read).
-- `lineage_seq` on a child row is the number its creation received under its parent.
ALTER TABLE tasks ADD COLUMN causal_seq INTEGER NOT NULL DEFAULT 0 CHECK (causal_seq >= 0);
ALTER TABLE tasks ADD COLUMN lineage_seq INTEGER
    CHECK ((lineage_seq IS NULL) = (parent_task_id IS NULL)
           AND (lineage_seq IS NULL OR lineage_seq > 0));

CREATE UNIQUE INDEX idx_tasks_child_slot
    ON tasks(parent_task_id, title) WHERE parent_task_id IS NOT NULL;
CREATE UNIQUE INDEX idx_tasks_lineage_seq
    ON tasks(parent_task_id, lineage_seq) WHERE parent_task_id IS NOT NULL;
CREATE INDEX idx_tasks_root ON tasks(root_task_id) WHERE root_task_id IS NOT NULL;

-- Lineage is fixed at creation: re-parenting or renaming a slot would let a child escape the
-- cancel cascade, the quota or its addressing filter.
CREATE TRIGGER tasks_lineage_is_immutable
BEFORE UPDATE OF parent_task_id, root_task_id, agent, title, lineage_seq ON tasks
WHEN OLD.parent_task_id IS NOT NEW.parent_task_id
  OR OLD.root_task_id IS NOT NEW.root_task_id
  OR OLD.agent IS NOT NEW.agent
  OR OLD.title IS NOT NEW.title
  OR OLD.lineage_seq IS NOT NEW.lineage_seq
BEGIN
    SELECT RAISE(ABORT, 'task lineage is immutable');
END;

-- Attempt fencing (D4). Monotonic per Task; legacy Attempts keep NULL and carry no fencing
-- authority.
ALTER TABLE attempts ADD COLUMN fencing_token INTEGER
    CHECK (fencing_token IS NULL OR fencing_token > 0);
CREATE UNIQUE INDEX idx_attempts_fencing
    ON attempts(task_id, fencing_token) WHERE fencing_token IS NOT NULL;

-- Dispatch quota per parent Attempt (D5). The CHECK is the storage-level cap: no writer can
-- commit more dispatches than the cap recorded for that Attempt.
CREATE TABLE dispatch_quotas (
    parent_attempt_id TEXT PRIMARY KEY REFERENCES attempts(id),
    parent_task_id    TEXT NOT NULL REFERENCES tasks(id),
    max_dispatches    INTEGER NOT NULL CHECK (max_dispatches > 0),
    used              INTEGER NOT NULL CHECK (used >= 0 AND used <= max_dispatches),
    updated_at        INTEGER NOT NULL
);

CREATE INDEX idx_dispatch_quotas_parent ON dispatch_quotas(parent_task_id);

-- Dispatch mapping (RFC 0006 section 2.2). Committed together with the Executing operation row
-- before the worker starts; the worker handle columns are written back afterwards and stay
-- NULL when the process dies in between. `worker_start_time` is the OS-reported process start
-- time in the platform's native unit and is compared only for equality, to detect PID reuse.
CREATE TABLE task_dispatches (
    dispatch_id        TEXT PRIMARY KEY,
    operation_id       TEXT NOT NULL UNIQUE REFERENCES operations(id),
    parent_task_id     TEXT NOT NULL REFERENCES tasks(id),
    parent_attempt_id  TEXT NOT NULL REFERENCES attempts(id),
    child_task_id      TEXT NOT NULL REFERENCES tasks(id),
    child_attempt_id   TEXT NOT NULL UNIQUE REFERENCES attempts(id),
    tool_name          TEXT NOT NULL CHECK (tool_name IN ('sys_session_send', 'sys_session_create')),
    purpose            TEXT NOT NULL CHECK (purpose IN ('implement', 'review', 'explore', 'search')),
    engine_id          TEXT NOT NULL CHECK (length(engine_id) > 0),
    session_id         TEXT NOT NULL REFERENCES sessions(id),
    fencing_token      INTEGER NOT NULL CHECK (fencing_token > 0),
    parent_seq         INTEGER NOT NULL CHECK (parent_seq > 0),
    created_at         INTEGER NOT NULL,
    engine_session_id  TEXT,
    worker_pid         INTEGER CHECK (worker_pid IS NULL OR worker_pid > 0),
    worker_start_time  INTEGER,
    handle_recorded_at INTEGER,
    CHECK (child_task_id <> parent_task_id),
    CHECK ((worker_pid IS NULL) = (worker_start_time IS NULL)),
    CHECK (handle_recorded_at IS NOT NULL OR (engine_session_id IS NULL AND worker_pid IS NULL)),
    UNIQUE (parent_task_id, parent_seq)
);

CREATE INDEX idx_task_dispatches_parent_attempt ON task_dispatches(parent_attempt_id);
CREATE INDEX idx_task_dispatches_child ON task_dispatches(child_task_id);

-- Parent inbox read model on the existing outbox (D8: no new storage). A row addressed to a
-- parent carries its idempotency key and causal number; reading it records the causal number
-- of the read and the parent Attempt that consumed it.
ALTER TABLE outbox ADD COLUMN parent_task_id TEXT REFERENCES tasks(id);
ALTER TABLE outbox ADD COLUMN inbox_key TEXT
    CHECK ((inbox_key IS NULL) = (parent_task_id IS NULL)
           AND (inbox_key IS NULL OR length(inbox_key) > 0));
ALTER TABLE outbox ADD COLUMN parent_seq INTEGER
    CHECK ((parent_seq IS NULL) = (parent_task_id IS NULL)
           AND (parent_seq IS NULL OR parent_seq > 0));
ALTER TABLE outbox ADD COLUMN consumed_seq INTEGER
    CHECK (consumed_seq IS NULL OR (parent_seq IS NOT NULL AND consumed_seq > parent_seq));
ALTER TABLE outbox ADD COLUMN consumed_attempt_id TEXT REFERENCES attempts(id)
    CHECK ((consumed_attempt_id IS NULL) = (consumed_seq IS NULL));

CREATE UNIQUE INDEX idx_outbox_inbox_key
    ON outbox(parent_task_id, inbox_key) WHERE parent_task_id IS NOT NULL;
CREATE UNIQUE INDEX idx_outbox_inbox_seq
    ON outbox(parent_task_id, parent_seq) WHERE parent_task_id IS NOT NULL;

-- One WaitingChildren wait per ended parent Attempt (RFC 0006 section 2.1). The primary key is
-- the (parent_task_id, parent_attempt_id) wake idempotency key; `resolution` is set at most once
-- by a conditional update, so a wake, a wait timeout and a cancel cannot all resolve the same
-- wait. A cancel resolves the wait when it is requested; whether the parent then ends Cancelled
-- or NeedsHumanCheck is the Task transition, not the resolution. `deadline_at` is the persisted
-- wall-clock wait deadline (NULL: no wait timeout).
CREATE TABLE child_waits (
    parent_task_id            TEXT NOT NULL REFERENCES tasks(id),
    parent_attempt_id         TEXT NOT NULL REFERENCES attempts(id),
    entered_at                INTEGER NOT NULL,
    deadline_at               INTEGER CHECK (deadline_at IS NULL OR deadline_at > entered_at),
    resolution                TEXT CHECK (resolution IN
        ('woken', 'timed_out', 'reconciliation_anomaly', 'cancelled')),
    resolved_at               INTEGER,
    resolved_by_child_task_id TEXT REFERENCES tasks(id),
    PRIMARY KEY (parent_task_id, parent_attempt_id),
    CHECK ((resolution IS NULL) = (resolved_at IS NULL)),
    CHECK (resolved_by_child_task_id IS NULL OR resolution = 'woken')
);

CREATE UNIQUE INDEX idx_child_waits_open
    ON child_waits(parent_task_id) WHERE resolution IS NULL;
CREATE INDEX idx_child_waits_deadline
    ON child_waits(deadline_at) WHERE resolution IS NULL AND deadline_at IS NOT NULL;

-- Operator standing authorization (RFC 0006 section 2.3). Each instance is bound to one
-- Task/Attempt and is only a policy source for one-shot tickets, never an execution credential.
-- `tool_scope` is the canonical JSON array of exact tool/action names; `source_ref` names the
-- `[agent_defaults]` declaration the instance was derived from.
CREATE TABLE standing_authorizations (
    authorization_id TEXT PRIMARY KEY,
    principal        TEXT NOT NULL CHECK (length(principal) > 0),
    subject_id       TEXT NOT NULL CHECK (length(subject_id) > 0),
    purpose          TEXT NOT NULL CHECK (purpose IN ('implement', 'review', 'explore', 'search')),
    tool_scope       TEXT NOT NULL CHECK (json_valid(tool_scope) AND json_type(tool_scope) = 'array'),
    source_ref       TEXT NOT NULL CHECK (length(source_ref) > 0),
    task_id          TEXT NOT NULL REFERENCES tasks(id),
    attempt_id       TEXT NOT NULL REFERENCES attempts(id),
    issued_at        INTEGER NOT NULL,
    expires_at       INTEGER NOT NULL CHECK (expires_at > issued_at),
    revoked_at       INTEGER CHECK (revoked_at IS NULL OR revoked_at >= issued_at)
);

CREATE INDEX idx_standing_authorizations_attempt ON standing_authorizations(attempt_id);

-- A ticket issued from a standing authorization names it, so revocation or expiry invalidates
-- the ticket at the next authorization checkpoint. Tickets issued by human approval keep NULL.
ALTER TABLE sandbox_tickets ADD COLUMN standing_authorization_id TEXT
    REFERENCES standing_authorizations(authorization_id);

-- Approval timeout (RFC 0006 section 2.4): persisted wall-clock deadline that keeps counting
-- across restarts and downtime. NULL: no ask_timeout for this approval.
ALTER TABLE approvals ADD COLUMN ask_deadline_at INTEGER
    CHECK (ask_deadline_at IS NULL OR ask_deadline_at > created_at);
CREATE INDEX idx_approvals_ask_deadline
    ON approvals(ask_deadline_at) WHERE ask_deadline_at IS NOT NULL;
