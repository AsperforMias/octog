---
title: "RFC 246: Phase 20 — Quiet Proactivity and Crash-Safe Notice Delivery"
description: "Phase 20 proposal: deterministic priority_score gating, Inbox/deferred facts and a crash-safe notice delivery ledger."
---

[简体中文](246-phase20-notice-delivery-policy.md) | English

- Proposal Name: `phase20_quiet_proactivity_notice_delivery`
- Start Date: 2026-12-18
- RFC PR: [octog/octog#246](https://github.com/octog/octog/pull/246)
- Tracking Issue: [octog/octog#220](https://github.com/octog/octog/issues/220)

# Summary

Phase 20 defines a **deterministic, silent-by-default** chain on top of the Phase 19 persisted
signals: `Signal Ledger -> Notification Policy -> Inbox / Notice Intent -> Notice Ledger -> (no default channel)`.
The Notification Policy only does local integer arithmetic and never calls a model. Every new signal yields
exactly one auditable outcome: dropped as a strict duplicate, written as an Inbox fact, or turned
into a Notice Intent. An Intent blocked by quiet hours or the daily quota becomes `deferred` with a
`deliver_after`; nothing is dropped, recomputed or handed to a delivery adapter.

External delivery is a side effect: before every call the Notice ledger row must be conditionally
moved from `Pending` to `Executing` and committed. Startup reconciliation turns a leftover
`Executing` into `Unknown`; it must never infer success or resend automatically. No channel is
configured by default; every concrete channel requires its own RFC.

This RFC adds no dependency, does not bump the root `Cargo.toml` `phase`, and does not implement
Phase 21–22.

# Motivation

Phase 19 only answers "which content changed". Spec §1 requires proactive reach to be quiet by
default: without a deterministic gate any polled change can become an interruption, and without a
crash-safe ledger one restart can duplicate a notice. This RFC pins every boundary of spec §16
Phase 20 and §17.20 into a testable contract so implementation PRs follow this text instead of
each interpreting "priority_score", "quiet" and "quota".

# Guide-level explanation

1. After each `SignalMonitor` poll commits new signals, the `NotificationPolicy` evaluates them per **topic**.
   A topic is derived deterministically from the source and the entry path; the body is never read.
2. Each topic keeps an integer `priority_score` and an `dismiss_count`. The **effective delta** of a new
   signal is `max(delta - 15 × dismiss_count, 5)` with `delta` = 35 (normal) or 100 (urgent).
3. The evaluation order is fixed: **strict dedup -> cooldown -> threshold -> quiet hours -> daily
   quota**. When any gate fails only a fact is written (Inbox or a deferred Intent); the delivery
   Port is never called.
4. An Intent that passes every gate enters the Notice ledger; with a channel the dispatcher delivers
   it, without one it stays in the Inbox (`Inbox` state), readable and manually closable.
5. Every default is configurable; any invalid configuration is `InvalidConfig` at startup and the
   service loop never starts.

# Reference-level explanation

## 1. Topics and priority_score

```rust
pub struct TopicId(String);        // "{source_id}/{topic_path}"
pub enum Urgency { Normal, Urgent }

pub struct TopicState {
    pub priority_score: u32,             // must stay <= priority_cap (default 1_000_000); exceeding it fails accumulation
    pub dismiss_count: u32,
    pub last_notice_at_millis: Option<i64>,
}

pub fn effective_delta(delta: u32, dismiss_count: u32, floor: u32) -> Option<u32>
pub fn accumulate(state: &TopicState, delta: u32, cfg: &NotificationPolicyConfig) -> Result<TopicState, NoticeError>
```

- `topic_path`: for a directory source it is the parent directory of `ExternalSignal.key` (empty
  string for the root, `/` as separator); for a feed source it is always empty (the whole feed is
  one topic). `TopicId` uses only `source_id` and `topic_path`, never the file name, so "a new file
  in the same directory every time" accumulates on one topic.
- `Urgency` comes from a new optional `[[signal_sources]]` field `urgency` (`"normal"` | `"urgent"`,
  default `"normal"`); it is never inferred from file names, content or a model.
- The effective-delta floor defaults to 5; `effective_delta` returns `None` when the `delta` or
  penalty calculation overflows `u32`, and `accumulate` returns `TooLarge` when the accumulated
  value overflows `u32` or exceeds `cap`. The caller records an `Inbox{TooLarge}` fact and neither
  wraps around nor saturates silently; the topic's priority_score is treated as consumed (reset to zero
  with `last_notice_at` refreshed), so later signals accumulate from zero instead of staying
  overflowed forever.
- `dismiss_count` is increased by the user's "ignore" action on the Inbox (§7), at most once per
  Intent, and the action is refused on `u32` overflow.
- Every identity hash (`dedupe_key`, `idempotency_key`) follows the `args_hash` rule: it is computed by the existing `kernel::json_digest::canonical_sha256` (the Canonical JSON + SHA-256 implementation of spec section 10); raw string concatenation is forbidden so that (`ab`, `c`) and (`a`, `bc`) never share a hash.

## 2. Gate order and decisions

```rust
pub enum GateDecision {
    Duplicate,                                      // the same signal was already processed
    Inbox { reason: InboxReason },                  // cooldown / threshold / no channel
    Deferred { reason: DeferReason, deliver_after_millis: i64 }, // quiet hours / quota
    Notice,                                         // delivery allowed
}
```

| Order | Gate | Rule | On failure |
| --- | --- | --- | --- |
| 1 | Strict dedup | duplicate when `(source_id, key, content_digest)` already exists in `signal_ledger` (Phase 19) | `Duplicate`, no fact |
| 2 | Cooldown (non-urgent only) | `now - last_notice_at < cooldown` for the topic (default 12h) | `Inbox{Cooldown}` |
| 3 | Threshold | `priority_score < threshold` (default 75, `>=` passes) | `Inbox{BelowThreshold}` |
| 4 | Quiet hours (non-urgent only) | `local_time ∈ [start, end)`, default 22:30–07:30 | `Deferred{QuietHours, deliver_after = end of interval}` |
| 5 | Daily quota (non-urgent only) | non-urgent notices `dispatched` on the local day `>= daily_quota` (default 5) | `Deferred{DailyQuota, deliver_after = next local 00:00 outside quiet hours}` |
| 6 | Channel | no notice_channels configured (the Phase 20 default) | Inbox{NoChannel}; the Intent stays in the Inbox for manual reading |

- Urgent signals skip cooldown, threshold, quiet hours and quota (`delta = 100` already exceeds the
  threshold) but are **always** subject to strict dedup.
- The decisions `Deferred`, `Notice`, `Inbox{NoChannel}` and `Inbox{TooLarge}` all "consume"
  priority_score: writing that fact resets the topic's `priority_score` to 0 and sets `last_notice_at = now`,
  whether the Intent is finally delivered or deferred; a deferred Intent is never accumulated or
  re-gated. `Cooldown` and `BelowThreshold` do not consume priority_score.
- Threshold boundaries: 74 -> `BelowThreshold`; 75 -> passes; 76 -> passes. Cooldown boundary:
  `11:59:59.999` fails, `12:00:00.000` passes.

## 3. Local time, quiet hours and day rollover

```toml
[notification_policy]
normal_delta = 35
urgent_delta = 100
dismiss_penalty = 15
min_delta = 5
threshold = 75
cooldown_secs = 43200
daily_quota = 5

[notification_policy.quiet_hours]
start = "22:30"
end = "07:30"
utc_offset = "+08:00"
```

- Phase 20 **adds no time-zone database**. Local time = `epoch_millis + utc_offset`, where
  `utc_offset` is a fixed offset in `-14:00..=+14:00` written as `HH:MM`. IANA names (such as
  `Asia/Shanghai`) and any DST semantics are rejected explicitly (`InvalidConfig`) rather than
  approximated silently. DST-aware zones are a future possibility needing a new dependency and a
  separate RFC.
- `start == end` means no quiet hours; `start < end` is a same-day interval; `start > end` is a
  cross-midnight interval (22:30–07:30). Both are judged on the local clock only; the day rolls over
  at local 00:00.
- Fail-closed startup validation: `min_delta <= normal_delta`, `min_delta <= urgent_delta`,
  `threshold >= 1`, `cooldown_secs >= 1`, `daily_quota >= 1` (zero or negative rejected),
  `dismiss_penalty >= 1`, `quiet_hours` time format, `utc_offset` range and format,
  `priority_cap >= urgent_delta`. Any failure prevents the SignalMonitor from starting.
- The daily quota count is the number of `notice_operations` rows joined through `intent_id` to
  `notice_intents.urgency = normal` whose `dispatched_at_millis` falls on the current local day,
  regardless of final status (`Succeeded` / `Failed` / `Unknown` all consume one slot). It is
  computed by a SQLite query, so it is consistent across restarts and never depends on an in-memory
  counter.

## 4. Persistence model

All write transactions use `BEGIN IMMEDIATE` (spec §11.1).

```sql
CREATE TABLE notice_topics (
    topic_id            TEXT PRIMARY KEY,
    source_id           TEXT NOT NULL,
    urgency             TEXT NOT NULL CHECK (urgency IN ('normal','urgent')),
    priority_score            INTEGER NOT NULL,
    dismiss_count        INTEGER NOT NULL,
    last_notice_at_millis INTEGER,
    updated_at_millis   INTEGER NOT NULL
);

CREATE TABLE notice_intents (
    intent_id           TEXT PRIMARY KEY,
    topic_id            TEXT NOT NULL REFERENCES notice_topics(topic_id),
    urgency             TEXT NOT NULL CHECK (urgency IN ('normal','urgent')),
    dedupe_key          TEXT NOT NULL UNIQUE,   -- triggering signal identity: SHA-256(Canonical JSON {source_id, key, content_digest})
    headline            TEXT NOT NULL,          -- DLP-processed (§6)
    state               TEXT NOT NULL CHECK (state IN ('inbox','deferred','queued','closed')),
    reason              TEXT NOT NULL,          -- quiet_hours / daily_quota / no_channel
    deliver_after_millis INTEGER,
    created_at_millis   INTEGER NOT NULL,
    updated_at_millis   INTEGER NOT NULL
);

CREATE TABLE notice_operations (
    operation_id        TEXT PRIMARY KEY,
    intent_id           TEXT NOT NULL REFERENCES notice_intents(intent_id),
    channel             TEXT NOT NULL,          -- always "" in Phase 20 (no channel)
    attempt             INTEGER NOT NULL,
    idempotency_key     TEXT NOT NULL UNIQUE,
    status              TEXT NOT NULL CHECK (status IN ('Pending','Executing','Succeeded','Failed','Unknown')),
    review_status       TEXT NOT NULL CHECK (review_status IN ('Unreviewed','ConfirmedSuccess','ConfirmedFailure','ManuallyClosed')),
    created_at_millis   INTEGER NOT NULL,
    started_at_millis   INTEGER,
    dispatched_at_millis INTEGER,
    finished_at_millis  INTEGER,
    result_summary      TEXT NOT NULL DEFAULT ''
);
CREATE UNIQUE INDEX idx_notice_ops_pending ON notice_operations(intent_id) WHERE status IN ('Pending','Executing');
```

- `inbox`: a user-visible fact that is never delivered; `deferred`: waiting for `deliver_after`;
  `queued`: handed to the dispatcher; `closed`: closed manually by the user.
- At most one `Pending`/`Executing` Operation exists per Intent at a time (partial unique index),
  which prevents concurrent resends at the storage layer.

## 5. Notice ledger and the Operations Ledger

Spec §12 declares `operations.task_id` as `NOT NULL REFERENCES tasks(id)`, but notice delivery has
no Task. Decision: **reuse the Operations Ledger state machine, the `Executing -> Unknown`
recovery semantics, the manual-review vocabulary and audit requirements, but in a dedicated
`notice_operations` table**; `operations.task_id` is not relaxed and no synthetic Task is created.
Spec §12 and §16 Phase 20 gain this clarification in the same PR.

Delivery flow (with a channel; Phase 20 itself has none, `channel = ""` and no Operation is created):

1. The dispatcher takes a `queued` Intent and, inside one `BEGIN IMMEDIATE` transaction, inserts a
   `Pending` Operation and conditionally updates it to `Executing` (`WHERE status = 'Pending'`); the
   `NoticeTransportPort` is called only after that commit.
2. On return it records `Succeeded` / `Failed`; an unconfirmable result (timeout, broken connection,
   killed process) is recorded as `Unknown`.
3. Startup reconciliation: every `Executing` -> `Unknown` with `review_status = Unreviewed` plus a
   recovery event; automatic `Executing -> Pending` and `Unknown -> Succeeded` transitions are
   **forbidden**.
4. Manual resolution reuses the Phase 8 outcomes `ConfirmedSuccess` / `ConfirmedFailure` /
   `ManuallyClosed`, stored in a dedicated `notice_operation_reviews` table with the same columns as
   `operation_reviews`. Only after `ConfirmedFailure` may a **new** attempt be created for the same
   Intent; `ManuallyClosed` closes the Intent for good and no further attempt may be created; an
   Intent whose Operation is `Unreviewed` or `ConfirmedSuccess` must not get another attempt.

## 6. DLP

- Notices, events, logs and audits carry only `intent_id`, `topic_id`, `urgency`, state and lengths.
  `headline` goes through the Phase 19 `sanitise_headline` and then notice-specific rules: strip
  paths (including Windows drive letters and UNC), strip credential patterns such as `token=`,
  `Bearer `, `AKIA`, `-----BEGIN`, and replace anything still longer than 512 bytes with
  `[redacted]`.
- Logs (`tracing`) **never** print `headline`, even sanitised; events only print `intent_id`.
- `key=value` and `Key: value` separators are handled the same way: assignments of `token`,
  `password`, `secret`, `api_key`/`apikey`/`api-key`, `private_key` and `authorization` are
  replaced by `[credential]`; an `authorization` value of `<scheme> <token>` is replaced as a whole.
- Tests feed credentials, absolute paths and an oversized line and prove none of the three outputs
  contains the original text.

## 7. Inbox API and manual actions

- Add a read-only `GET /api/inbox` (paginated, `created_at_millis` descending) on the main-service
  Task HTTP API (the Phase 13 Axum router), together with
  `POST /api/inbox/{intent_id}/close` and `POST /api/inbox/{intent_id}/ignore`; `ignore` increments the
  topic's `dismiss_count` at most once per Intent, closes the Intent and creates no Operation.
  Both `close` and `ignore` are idempotent; `ignore` after `close` records the single ignore if none
  was recorded before, while repeated `ignore` calls do not increase the count again.
- Phase 20 adds no notice-review endpoint; writes to `notice_operation_reviews` reuse the existing
  review API shape and ship with the first channel RFC.

## 8. Wiring and observability

- `runtime/notification_policy.rs`: pure evaluation, no I/O; `runtime/notice_worker.rs`: ledger state
  transitions only, with no adapter to call in Phase 20; `contracts/notices.rs`: the
  `NoticeTransportPort` and domain errors; `adapters/storage/sqlite/notices.rs`: the §4 tables and
  queries; wiring only in `composition_root.rs`.
- The Notification Policy runs after each SignalMonitor poll commit, in the same task, in its own
  transaction; cancellation propagates through the `CancellationToken` and shutdown leaves no
  `Executing` behind.
- Metrics: `notification_policy_decisions_total{decision}`, `notice_operations_unknown_total`.

## 9. Test mapping (spec §17.20)

| §17.20 item | Tests |
| --- | --- |
| PriorityScore 74/75/76 | `threshold_74_is_below_75_passes_76_passes` |
| Ignore 0/1/many, floor 5 | `dismiss_penalty_0_1_many_min_delta_5`, `effective_delta_overflow_is_rejected` |
| 22:29/22:30/07:29/07:30, cross-midnight, explicit time zone | `quiet_hours_boundaries`, `quiet_hours_cross_midnight`, `quiet_hours_fixed_offset_day_rollover`, `rejects_malformed_values_and_startup_boundaries` |
| Quota 5/6, urgent events, cooldown boundary, restart consistency | `daily_quota_5_6_normal_and_quota_survives_restart`, `urgent_bypasses_quota_and_quiet_hours`, `cooldown_boundary_12h` |
| Failed gates only write Inbox/deferred | `failed_gates_never_call_delivery_port` (probe Port asserts zero calls) |
| `Executing` recovers to `Unknown`, no resend, new attempt after manual resolution | `executing_becomes_unknown_on_restart_unknown_is_not_replayed_and_manual_resolution_allows_new_attempt` |
| Recovery after priority_score reaches `priority_cap` | `topic_that_hits_priority_cap_recovers_on_the_next_signal` |
| DLP | `dlp_strips_credentials_paths_and_long_lines`, `logs_never_contain_headline` |
| Fail-closed configuration | `rejects_malformed_values_and_startup_boundaries`, `config_startup_calls_the_validator` (table-driven: time zone, interval, zero/negative quota, overflow) |

# Drawbacks

- A fixed UTC offset cannot express DST; users must change the configuration when DST switches.
- The "consume" semantics mean changes during a cooldown accumulate again and may fire once more
  after the cooldown ends. This is deliberate: cooldown limits frequency, not facts.
- A priority_score overflow (`Inbox{TooLarge}`) is also treated as consumed and therefore starts the
  cooldown: for 24 hours after an overflow, normal signals on that topic answer `Cooldown`, while
  urgent signals are unaffected.

# Rationale and alternatives

- **Dedicated `notice_operations` vs relaxing `operations.task_id`**: relaxing would touch the
  Phase 8 Task closing guards and every `idx_operations_task` query, far beyond Phase 20; a
  dedicated table reuses the semantics without changing the invariant.
- **Fixed offset vs IANA zones**: the latter needs a new dependency and allowlist change, which #220
  does not allow; a fixed offset is deterministically testable and fail-closed, DST is left to a
  later RFC.
- **Fixed gate order vs configurable order**: the order changes observable behaviour and tests; a
  fixed order is simpler and more auditable.

# Prior art

- Spec §12 Operations Ledger and the manual review model of RFC 0093; signal keys and DLP
  sanitisation of RFC 0229.

# Unresolved questions

- The first real channel (authentication, rate limiting, idempotency-key mapping) is decided by that
  channel's RFC; this document only pins the ledger-side contract.

# Future possibilities

- DST support based on an IANA time-zone database (new dependency, RFC + allowlist required).
- Deterministic topic clustering (still rule-based, never model-based).

# Amendments

- v1 (2026-12-18): initial proposal.
- v2 (2026-12-19): §5(4) clarifies that `ManuallyClosed` closes the Intent with no new attempt,
  consistent with the spec §12 rule that `Unknown` is never replayed automatically.
- v3 (2026-12-19): §7 — the three Inbox routes ship under the Task API prefix
  (`/api/inbox`, `/api/inbox/{intent_id}/close`, `/api/inbox/{intent_id}/ignore`) on the main
  service, which has no authenticator; the English text wrongly sent the writes to the
  trusted-host API and now matches the Chinese original. `close` / `ignore` are idempotent: one
  Intent raises `dismiss_count` at most once, and `ignore` on an already closed Inbox Intent
  still records that one penalty; intents that are not Inbox facts (including those closed
  by a manual review) answer `404 inbox_not_found`.
- v4 (2026-12-19, #258): §1 and §2 state that `Inbox{TooLarge}` also consumes priority_score and
  refreshes `last_notice_at`; an overflowed topic accumulates from zero instead of staying
  overflowed forever.
- v5 (2026-12-19, #259): §6 states that `api-key=`, `private_key=` and `authorization=` are handled
  like their `:` forms, and `authorization=<scheme> <token>` is replaced as a whole.
