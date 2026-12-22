# RFC 0093: Operation Ledger human review and fail-closed closure

- Proposal Name: `operation_ledger_human_review`
- Start Date: 2026-12-16
- RFC PR: [octog/octog#93](https://github.com/octog/octog/pull/93)

# Summary

Phase 8 defines the missing end of the Operations Ledger contract: an auditable human decision for
`Unknown` external side effects. This RFC adds operation review records, a fail-closed Task closure
guard, and atomic release of the resources held by a `NeedsHumanCheck` Task. It changes persistence
and recovery semantics only; it does not add external side effects, engines, permissions, HTTP APIs,
or deployment features.

# Motivation

The current ledger can persist `Succeeded`, `Failed`, and `Unknown`. Startup reconciliation correctly
moves Tasks with uncertain effects to `NeedsHumanCheck` and prohibits automatic replay. There is no
contract for how a human turns evidence into a final result, or when resource locks, tickets, and
approvals may be released. The result is an unavoidable gap: Phase 7 can expose the suspended state,
but the operation cannot be closed safely or its evidence audited.

Phase 8 therefore completes the Phase 4 Operations Ledger boundary instead of opening a new product
surface. The RFC treats `Unknown` as an unproven fact, not a status that a reviewer may overwrite.

# Guide-level explanation

A reviewer inspects the evidence, chooses exactly one outcome, and records the decision with the
operation. The evidence must be one of the three types already required by spec §11.4: a read-only
external query, an idempotent result query, or a human voucher. Accepted outcomes are:

- `ConfirmedSuccess`: the evidence proves success; the Task may return to the queue only after the
  normal scheduler revalidation.
- `ConfirmedFailure`: the evidence proves failure; the Task closes as `Failed`.
- `ManuallyClosed`: the human decides not to relitigate the uncertain result; the operation remains
  `Unknown`, and the Task closes as `Cancelled`.

No accepted input sets an operation to `Succeeded` or `Failed` while keeping it `Unknown`; no path
changes a reviewed `Unknown` back to `Executing`; and no path deletes the review before the task
state and audit event commit.

Resources held for the Task are released only in the same transaction that persists the review,
operation closure, task transition, and audit event. A commit failure leaves the Task suspended and
its resources in place. Subsequent reconciliation remains idempotent.

# Reference-level explanation

## Data model

The migration extends `operations` with a review state, then adds the immutable review record table
already drafted in spec §11.4:

```sql
ALTER TABLE operations
  ADD COLUMN review_status TEXT NOT NULL DEFAULT 'Unreviewed'
  CHECK (review_status IN ('Unreviewed','ConfirmedSuccess','ConfirmedFailure','ManuallyClosed'));

CREATE TABLE operation_reviews (
    review_id       TEXT PRIMARY KEY,
    operation_id    TEXT NOT NULL REFERENCES operations(id),
    reviewer        TEXT NOT NULL,
    reviewed_at     INTEGER NOT NULL,
    review_outcome  TEXT NOT NULL CHECK (review_outcome IN
                      ('ConfirmedSuccess','ConfirmedFailure','ManuallyClosed')),
    evidence_type   TEXT NOT NULL CHECK (evidence_type IN
                      ('ReadOnlyExternalQuery','IdempotentResultQuery','HumanVoucher')),
    evidence_ref    TEXT NOT NULL
);

CREATE INDEX idx_operation_reviews_operation
  ON operation_reviews(operation_id);
```

`evidence_ref` is the persisted digest or controlled reference of the evidence, never a full prompt,
model output, credential, token, or unrestricted sensitive path. `reviewer` is an operator identity
supplied by the trusted host boundary; Phase 8 does not add a public endpoint. The review table is
append-only. A second review for the same operation is rejected after it has a non-`Unreviewed`
status.

The SQLite driver remains the only storage driver and stays confined to `adapters/storage/`. The
Phase 8 dependency allowlist is the cumulative Phase 7 set with no additions.

## Repository contract

A single storage-boundary method owns the transactional transition. Its inputs contain the operation
and task ids, review outcome, evidence type and reference, sanitized reviewer identity, epoch-
millisecond review time, and explicit task-event and optional outbox records. No transaction handle
or infrastructure type crosses the Port.

The fused `BEGIN IMMEDIATE` transaction performs these steps in order:

1. Load the operation and its task and reject the request unless the operation is `Unknown`,
   `review_status` is `Unreviewed`, and the task is `NeedsHumanCheck`.
2. Insert one review record with the evidence type and reference.
3. Conditionally update `operations.review_status`; `ManuallyClosed` leaves operation status
   `Unknown`, while confirmed outcomes set `Succeeded` or `Failed` and `completed_at`.
4. Transition the task through the existing FSM rules: `ConfirmedSuccess` -> `Queued`,
   `ConfirmedFailure` or `ManuallyClosed` -> `Cancelled`.
5. Write the task audit event and optional outbox event in the same transaction.
6. Release this task's resource locks, unconsumed tickets, and open approval, recording the cleanup
   in the task event's sanitized payload.
7. Commit or roll back all of the above atomically.

A conditional update that does not affect exactly the expected row is a precondition failure and
rolls back the transaction. Task transitions reuse `TaskStateMachine`; a caller must not write a
task status directly. Events and logs never carry raw evidence content, prompt, model output,
credentials, tokens, or sensitive paths.

## Ledger guard

Before a task may leave `NeedsHumanCheck` or enter a terminal state, every operation belonging to it
must be reviewed or have a proven outcome. The persisted guard is evaluated in the same transaction
as the state transition:

- Any `Executing` operation blocks terminal closure.
- Any `Unknown` operation without `review_status != 'Unreviewed'` blocks terminal closure and allows
  only the `NeedsHumanCheck -> Queued` edge after a successful review.
- A confirmed review is required before `NeedsHumanCheck -> Queued`; manual closure uses the
  `NeedsHumanCheck -> Cancelled` edge and retains operation status `Unknown`.
- Existing FSM invalid transitions remain invalid, including direct movement from
  `NeedsHumanCheck` to `Running`.

The guard is an additional fail-closed check, not a replacement for the FSM or for approval and
ticket validation already enforced elsewhere.

## Security and failure semantics

The trusted boundary must authenticate the reviewer before invoking the Port; Phase 8 neither adds
a public HTTP route nor accepts anonymous review identities. The evidence is responsible for proving
an external fact, but its full content is not a log event. Success confirmation does not erase
uncertainty history: the original `Unknown` lifecycle, review record, reviewer decision, and cleanup
event remain queryable.

Failure at any transaction step leaves the operation unreviewed, the task in `NeedsHumanCheck`, and
resources intact. A process crash before commit is recovered by the existing startup rule; it cannot
create a half-review. Re-running review after a failed precondition is safe only when the failed
transaction left no persistent row, which the unique operation state and conditional updates enforce.

## Observability

The task event records stable categories: review outcome, evidence type, operation id, task id,
reviewer-role or sanitized reviewer identity, resource cleanup results, and a digest/reference
identifier. It does not include evidence bodies or provider output. Existing metrics should be able
to distinguish reviewed success, reviewed failure, manual closure, and rejected review attempts
without expanding payload capture.

## Migration

The migration is additive and must succeed on an existing Phase 7 database. Existing operations are
backfilled to the default `Unreviewed`. Startup reconciliation continues to mark `Executing`
operations `Unknown` and suspend their tasks. After migration, those tasks remain suspended until a
valid review is supplied. There is no automatic migration of uncertain operations to a terminal
state and no replay.

# Drawbacks

This makes recovery closure an explicit human workflow instead of allowing an operator to clean up
suspended tasks by database edits. The immediate cost is another migration, Port method, and tests.
The benefit is that every terminal answer for an uncertain side effect has persisted evidence and an
auditable actor, which is the property the existing ledger cannot provide.

# Rationale and alternatives

- Leave the gap as Future RFC: rejected. The suspended state is already delivered, and terminal
  closure without evidence violates the ledger's fail-closed purpose.
- Allow direct database administration: rejected. It bypasses the FSM, transaction guard, audit, and
  resource cleanup order.
- Add a public review API in Phase 8: rejected. Host integration can invoke the contract after
  authenticating its operator; adding an API expands the trust surface before the ledger semantics
  are proven.
- Add evidence storage to the ledger: rejected. Storing external artifacts increases retention,
  privacy, and size risk. A bounded reference or digest is enough to audit the decision.

# Prior art

The proposal follows the repository's Operations Ledger recovery model: uncertain external calls are
marked unknown and suspended for human inspection rather than retried. It also follows the approval
pattern of binding a decision to validated evidence and recording the transition atomically.

# Unresolved questions

None. The reviewer identity representation and exact event field names remain implementation details
bounded by this contract and existing sanitization rules.

# Future possibilities

After the ledger semantics are delivered, a later contract may expose authenticated review workflows
through the existing service boundary. Any such API must reuse this Port, the same review evidence
constraints, and the same fail-closed transaction guard; it must not perform state transitions in a
handler.