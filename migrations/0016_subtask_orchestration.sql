-- Copyright (c) 2026 octog Authors.
-- SPDX-License-Identifier: Apache-2.0

-- Phase 23-C sub-session orchestration storage (RFC 0006 sections 1.2 D2-D5 and D8, 2.1-2.4).
--
-- Every change is additive: new columns default to NULL or 0 and new tables start empty, so
-- existing rows, migration history and startup reconciliation keep their behaviour. The
-- orchestration transactions that write these rows land in later P23-C steps; this migration
-- only fixes the storage-level invariants they rely on. Ownership between rows (an Attempt of
-- this Task, a child of this parent, an operation of this Attempt) is enforced by composite
-- foreign keys or triggers, not left to the writer.

-- Lineage (D2). A top-level Task keeps every lineage column NULL; a child Task sets all of them.
-- The unique slot is (parent_task_id, title); `agent` is an attribute and an addressing filter,
-- not part of the key. The partial index never compares top-level Tasks with each other.
ALTER TABLE tasks ADD COLUMN parent_task_id TEXT REFERENCES tasks(id)
    CHECK (parent_task_id IS NULL OR (id IS NOT NULL AND parent_task_id <> id));
ALTER TABLE tasks ADD COLUMN root_task_id TEXT REFERENCES tasks(id)
    CHECK ((root_task_id IS NULL) = (parent_task_id IS NULL));
ALTER TABLE tasks ADD COLUMN agent TEXT
    CHECK ((agent IS NULL) = (parent_task_id IS NULL) AND (agent IS NULL OR length(agent) > 0));
ALTER TABLE tasks ADD COLUMN title TEXT
    CHECK ((title IS NULL) = (parent_task_id IS NULL) AND (title IS NULL OR length(title) > 0));

-- Same-parent causal order. `causal_seq` on a parent row is the last number issued for that
-- parent; it is advanced only inside the BEGIN IMMEDIATE transaction that also writes the row
-- carrying the new number (child creation, dispatch, completion notice, non-empty inbox read).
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

-- Composite parent keys for the ownership foreign keys below. `tasks.id`, `attempts.id` and
-- `operations.id` are already unique, so these indexes never reject an existing row.
CREATE UNIQUE INDEX idx_tasks_id_parent ON tasks(id, parent_task_id);

-- A child is inserted only under a parent that already exists, with the parent's root. Because
-- the parent must pre-exist and lineage never changes afterwards, the lineage graph is a forest:
-- no multi-row statement can insert a cycle and no child can name an unrelated root.
CREATE TRIGGER tasks_child_lineage_is_valid
BEFORE INSERT ON tasks
WHEN NEW.parent_task_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'task parent must exist before its child')
    WHERE NOT EXISTS (SELECT 1 FROM tasks WHERE id = NEW.parent_task_id);
    SELECT RAISE(ABORT, 'child root must be the root of its parent')
    WHERE NEW.root_task_id IS NOT
        (SELECT COALESCE(root_task_id, id) FROM tasks WHERE id = NEW.parent_task_id);
    SELECT RAISE(ABORT, 'child slot is already taken')
    WHERE EXISTS (
        SELECT 1 FROM tasks
        WHERE parent_task_id = NEW.parent_task_id AND title = NEW.title AND id IS NOT NEW.id
    );
END;

-- Lineage is fixed at creation: re-parenting or renaming a slot would let a child escape the
-- cancel cascade, the quota or its addressing filter. An insert that reuses an existing Task id
-- with different lineage is skipped rather than aborted: `INSERT OR REPLACE` would otherwise
-- swap the row without firing an update trigger, while the existing `INSERT OR IGNORE` of a
-- known id (startup and transition paths) must stay a no-op.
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

CREATE TRIGGER tasks_lineage_is_not_replaced
BEFORE INSERT ON tasks
WHEN EXISTS (
    SELECT 1 FROM tasks
    WHERE id = NEW.id
      AND (parent_task_id IS NOT NEW.parent_task_id
           OR root_task_id IS NOT NEW.root_task_id
           OR agent IS NOT NEW.agent
           OR title IS NOT NEW.title
           OR lineage_seq IS NOT NEW.lineage_seq)
)
BEGIN
    SELECT RAISE(IGNORE);
END;

-- Attempt fencing (D4). Monotonic per Task; legacy Attempts keep NULL and carry no fencing
-- authority.
ALTER TABLE attempts ADD COLUMN fencing_token INTEGER
    CHECK (fencing_token IS NULL OR fencing_token > 0);
CREATE UNIQUE INDEX idx_attempts_fencing
    ON attempts(task_id, fencing_token) WHERE fencing_token IS NOT NULL;
CREATE UNIQUE INDEX idx_attempts_owner ON attempts(id, task_id);
CREATE UNIQUE INDEX idx_attempts_binding ON attempts(id, task_id, session_id, fencing_token);
CREATE UNIQUE INDEX idx_operations_owner ON operations(id, task_id, attempt_id);

-- Dispatch quota per parent Attempt (D5). The CHECK is the storage-level cap: no writer can
-- commit more dispatches than the cap recorded for that Attempt.
CREATE TABLE dispatch_quotas (
    parent_attempt_id TEXT NOT NULL PRIMARY KEY,
    parent_task_id    TEXT NOT NULL REFERENCES tasks(id),
    max_dispatches    INTEGER NOT NULL CHECK (max_dispatches > 0),
    used              INTEGER NOT NULL CHECK (used >= 0 AND used <= max_dispatches),
    updated_at        INTEGER NOT NULL,
    FOREIGN KEY (parent_attempt_id, parent_task_id) REFERENCES attempts(id, task_id)
);

CREATE INDEX idx_dispatch_quotas_parent ON dispatch_quotas(parent_task_id);

-- Dispatch mapping (RFC 0006 section 2.2). Committed in the dispatch transaction, before the
-- worker starts, together with the child's own Session, Attempt and `Executing` execution
-- operation; the parent's governed tool-call operation is a separate ledger row. The binding
-- columns never change. The worker handle is written back once, after the worker started, and
-- stays NULL when the process dies in between. A recorded handle always carries the local
-- process identity (C-18): `worker_start_identity` is an opaque, platform-tagged start identity
-- (for example boot id plus start time) compared only for equality, to detect PID reuse.
CREATE TABLE task_dispatches (
    dispatch_id           TEXT NOT NULL PRIMARY KEY,
    operation_id          TEXT NOT NULL UNIQUE,
    parent_task_id        TEXT NOT NULL REFERENCES tasks(id),
    parent_attempt_id     TEXT NOT NULL,
    child_task_id         TEXT NOT NULL,
    child_attempt_id      TEXT NOT NULL UNIQUE,
    tool_name             TEXT NOT NULL
        CHECK (tool_name IN ('sys_session_send', 'sys_session_create')),
    purpose               TEXT NOT NULL
        CHECK (purpose IN ('implement', 'review', 'explore', 'search')),
    engine_id             TEXT NOT NULL CHECK (length(engine_id) > 0),
    session_id            TEXT NOT NULL REFERENCES sessions(id),
    fencing_token         INTEGER NOT NULL CHECK (fencing_token > 0),
    parent_seq            INTEGER NOT NULL CHECK (parent_seq > 0),
    created_at            INTEGER NOT NULL,
    engine_session_id     TEXT CHECK (engine_session_id IS NULL OR length(engine_session_id) > 0),
    worker_pid            INTEGER CHECK (worker_pid IS NULL OR worker_pid > 0),
    worker_start_identity TEXT,
    handle_recorded_at    INTEGER,
    CHECK (child_task_id <> parent_task_id),
    CHECK ((handle_recorded_at IS NULL
            AND engine_session_id IS NULL
            AND worker_pid IS NULL
            AND worker_start_identity IS NULL)
        OR (handle_recorded_at IS NOT NULL
            AND worker_pid IS NOT NULL
            AND worker_start_identity IS NOT NULL
            AND length(worker_start_identity) > 0)),
    UNIQUE (parent_task_id, parent_seq),
    FOREIGN KEY (parent_attempt_id, parent_task_id) REFERENCES attempts(id, task_id),
    FOREIGN KEY (child_task_id, parent_task_id) REFERENCES tasks(id, parent_task_id),
    FOREIGN KEY (child_attempt_id, child_task_id, session_id, fencing_token)
        REFERENCES attempts(id, task_id, session_id, fencing_token),
    FOREIGN KEY (operation_id, child_task_id, child_attempt_id)
        REFERENCES operations(id, task_id, attempt_id)
);

CREATE INDEX idx_task_dispatches_parent_attempt ON task_dispatches(parent_attempt_id);
CREATE INDEX idx_task_dispatches_child ON task_dispatches(child_task_id);

CREATE TRIGGER task_dispatches_binding_is_immutable
BEFORE UPDATE OF dispatch_id, operation_id, parent_task_id, parent_attempt_id, child_task_id,
    child_attempt_id, tool_name, purpose, engine_id, session_id, fencing_token, parent_seq,
    created_at ON task_dispatches
BEGIN
    SELECT RAISE(ABORT, 'dispatch binding is immutable');
END;

CREATE TRIGGER task_dispatches_handle_is_write_once
BEFORE UPDATE OF engine_session_id, worker_pid, worker_start_identity, handle_recorded_at
    ON task_dispatches
WHEN OLD.handle_recorded_at IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'dispatch handle is already recorded');
END;

-- Parent inbox read model on the existing outbox (D8: no new storage). A row addressed to a
-- parent carries its idempotency key and causal number. Reading it records the causal number
-- of the read and the parent Attempt that consumed it; `handled_at` is set when that Attempt
-- ends through a normal turn end, so a result consumed by an Attempt that crashed stays
-- recoverable instead of disappearing.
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
ALTER TABLE outbox ADD COLUMN handled_at INTEGER
    CHECK (handled_at IS NULL OR consumed_seq IS NOT NULL);

CREATE UNIQUE INDEX idx_outbox_inbox_key
    ON outbox(parent_task_id, inbox_key) WHERE parent_task_id IS NOT NULL;
CREATE UNIQUE INDEX idx_outbox_inbox_seq
    ON outbox(parent_task_id, parent_seq) WHERE parent_task_id IS NOT NULL;

CREATE TRIGGER outbox_inbox_consumer_insert_is_owned
BEFORE INSERT ON outbox
WHEN NEW.consumed_attempt_id IS NOT NULL
 AND NOT EXISTS (
    SELECT 1 FROM attempts WHERE id = NEW.consumed_attempt_id AND task_id = NEW.parent_task_id
 )
BEGIN
    SELECT RAISE(ABORT, 'inbox row consumed by an Attempt of another Task');
END;

CREATE TRIGGER outbox_inbox_consumer_update_is_owned
BEFORE UPDATE OF consumed_attempt_id, parent_task_id ON outbox
WHEN NEW.consumed_attempt_id IS NOT NULL
 AND NOT EXISTS (
    SELECT 1 FROM attempts WHERE id = NEW.consumed_attempt_id AND task_id = NEW.parent_task_id
 )
BEGIN
    SELECT RAISE(ABORT, 'inbox row consumed by an Attempt of another Task');
END;

-- One WaitingChildren wait per ended parent Attempt (RFC 0006 section 2.1). The primary key is
-- the (parent_task_id, parent_attempt_id) wake idempotency key, and a resolved wait never
-- changes again, so a wake, a wait timeout and a cancel cannot all resolve the same wait. A
-- cancel resolves the wait when it is requested; whether the parent then ends Cancelled or
-- NeedsHumanCheck is the Task transition, not the resolution. A wake names the child and the
-- inbox `parent_seq` of the notice that caused it; that number is the parent's wake watermark,
-- so the same notice can never wake a later wait again. `deadline_at` is the persisted
-- wall-clock wait deadline (NULL: no wait timeout).
CREATE TABLE child_waits (
    parent_task_id            TEXT NOT NULL,
    parent_attempt_id         TEXT NOT NULL,
    entered_at                INTEGER NOT NULL,
    deadline_at               INTEGER CHECK (deadline_at IS NULL OR deadline_at > entered_at),
    resolution                TEXT CHECK (resolution IN
        ('woken', 'timed_out', 'reconciliation_anomaly', 'cancelled')),
    resolved_at               INTEGER,
    resolved_by_child_task_id TEXT,
    wake_seq                  INTEGER CHECK (wake_seq IS NULL OR wake_seq > 0),
    PRIMARY KEY (parent_task_id, parent_attempt_id),
    CHECK ((resolution IS NULL) = (resolved_at IS NULL)),
    CHECK ((resolution IS 'woken') = (resolved_by_child_task_id IS NOT NULL)),
    CHECK ((resolution IS 'woken') = (wake_seq IS NOT NULL)),
    FOREIGN KEY (parent_attempt_id, parent_task_id) REFERENCES attempts(id, task_id),
    FOREIGN KEY (resolved_by_child_task_id, parent_task_id) REFERENCES tasks(id, parent_task_id)
);

CREATE UNIQUE INDEX idx_child_waits_open
    ON child_waits(parent_task_id) WHERE resolution IS NULL;
CREATE INDEX idx_child_waits_deadline
    ON child_waits(deadline_at) WHERE resolution IS NULL AND deadline_at IS NOT NULL;

CREATE TRIGGER child_waits_resolution_is_final
BEFORE UPDATE ON child_waits
WHEN OLD.resolution IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'child wait is already resolved');
END;

-- Operator standing authorization (RFC 0006 section 2.3). Each instance is bound to one
-- Task/Attempt and is only a policy source for one-shot tickets, never an execution credential.
-- `tool_scope` is the canonical JSON array of exact tool/action names; `source_ref` names the
-- `[agent_defaults]` declaration the instance was derived from. How a ticket names the
-- authorization it was issued from is defined together with ticket issuance (C-6).
CREATE TABLE standing_authorizations (
    authorization_id TEXT NOT NULL PRIMARY KEY,
    principal        TEXT NOT NULL CHECK (length(principal) > 0),
    subject_id       TEXT NOT NULL CHECK (length(subject_id) > 0),
    purpose          TEXT NOT NULL CHECK (purpose IN ('implement', 'review', 'explore', 'search')),
    tool_scope       TEXT NOT NULL
        CHECK (json_valid(tool_scope) AND json_type(tool_scope) = 'array'),
    source_ref       TEXT NOT NULL CHECK (length(source_ref) > 0),
    task_id          TEXT NOT NULL REFERENCES tasks(id),
    attempt_id       TEXT NOT NULL,
    issued_at        INTEGER NOT NULL,
    expires_at       INTEGER NOT NULL CHECK (expires_at > issued_at),
    revoked_at       INTEGER CHECK (revoked_at IS NULL OR revoked_at >= issued_at),
    FOREIGN KEY (attempt_id, task_id) REFERENCES attempts(id, task_id)
);

CREATE INDEX idx_standing_authorizations_attempt ON standing_authorizations(attempt_id);

-- Approval timeout (RFC 0006 section 2.4): persisted wall-clock deadline that keeps counting
-- across restarts and downtime. NULL: no ask_timeout for this approval.
ALTER TABLE approvals ADD COLUMN ask_deadline_at INTEGER
    CHECK (ask_deadline_at IS NULL OR ask_deadline_at > created_at);
CREATE INDEX idx_approvals_ask_deadline
    ON approvals(ask_deadline_at) WHERE ask_deadline_at IS NOT NULL;
