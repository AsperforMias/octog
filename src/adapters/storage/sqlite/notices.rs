// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite notice ledger (RFC 0246 sections 4, 5 and 8).
//!
//! Every state-changing method owns one `BEGIN IMMEDIATE` transaction. Delivery operations are
//! claimed to `Executing` before any transport is called, while uncertain results remain
//! permanent until reviewed.

use sqlx::SqlitePool;

use crate::contracts::errors::StorageError;
use crate::contracts::notices::{
    GateApplyOutcome, GateDecision, GateInput, GateWrite, INBOX_MAX_PAGE_SIZE, InboxAction,
    InboxCursor, InboxEntry, InboxPage, NoticeOperation, NoticeRepository, NoticeReview,
    NoticeReviewOutcome, QuotaGuard, TopicState, Urgency,
};
use crate::contracts::signals::{ExternalSignal, SignalSourceId};
use crate::kernel::json_digest::canonical_sha256;

use super::{begin_immediate, busy_as_conflict};

fn corrupted(reason: &str) -> StorageError {
    StorageError::Corrupt {
        reason: reason.to_string(),
    }
}

fn precondition(reason: String) -> StorageError {
    StorageError::PreconditionFailed { reason }
}

fn decision_fields(decision: &GateDecision) -> (&'static str, &'static str, Option<i64>) {
    match decision {
        GateDecision::Duplicate => ("duplicate", "", None),
        GateDecision::Inbox { reason } => (
            "inbox",
            match reason {
                crate::contracts::notices::InboxReason::Cooldown => "cooldown",
                crate::contracts::notices::InboxReason::BelowThreshold => "below_threshold",
                crate::contracts::notices::InboxReason::NoChannel => "no_channel",
                crate::contracts::notices::InboxReason::TooLarge => "too_large",
            },
            None,
        ),
        GateDecision::Deferred {
            reason,
            deliver_after_millis,
        } => (
            "deferred",
            match reason {
                crate::contracts::notices::DeferReason::QuietHours => "quiet_hours",
                crate::contracts::notices::DeferReason::DailyQuota => "daily_quota",
            },
            Some(*deliver_after_millis),
        ),
        GateDecision::Notice => ("queued", "", None),
    }
}

fn urgency_text(urgency: Urgency) -> &'static str {
    match urgency {
        Urgency::Normal => "normal",
        Urgency::Urgent => "urgent",
    }
}

/// SQLite implementation of the notice ledger contract.
#[derive(Debug, Clone)]
pub struct SqliteNoticeRepository {
    pool: SqlitePool,
}

impl SqliteNoticeRepository {
    /// Builds the repository over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    fn operation_id(prefix: &str, intent_id: &str, attempt: i64) -> String {
        format!("{prefix}-{intent_id}-{attempt}")
    }

    fn event_id(kind: &str, operation_id: &str) -> String {
        format!("{kind}-{operation_id}")
    }
}

#[async_trait::async_trait]
impl NoticeRepository for SqliteNoticeRepository {
    async fn reconcile_executing(&self, now_millis: i64) -> Result<u64, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let executing = sqlx::query_as::<_, (String, String)>(
            "SELECT operation_id, intent_id FROM notice_operations WHERE status = 'Executing'",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        for (operation_id, intent_id) in &executing {
            let updated = sqlx::query(
                "UPDATE notice_operations \
                 SET status = 'Unknown', review_status = 'Unreviewed', \
                 finished_at_millis = ?, result_summary = 'startup reconciliation' \
                 WHERE operation_id = ? AND status = 'Executing'",
            )
            .bind(now_millis)
            .bind(operation_id)
            .execute(&mut *tx)
            .await
            .map_err(busy_as_conflict)?
            .rows_affected();
            if updated != 1 {
                return Err(precondition(format!(
                    "operation {operation_id} changed during notice recovery"
                )));
            }
            let event_id = Self::event_id("notice-recovery", operation_id);
            let payload = serde_json::json!({
                "intent_id": intent_id,
                "operation_id": operation_id,
            })
            .to_string();
            sqlx::query(
                "INSERT INTO notice_events \
                 (event_id, intent_id, operation_id, event_kind, payload, created_at_millis) \
                 VALUES (?, ?, ?, 'executing_recovered_unknown', ?, ?)",
            )
            .bind(&event_id)
            .bind(intent_id)
            .bind(operation_id)
            .bind(&payload)
            .bind(now_millis)
            .execute(&mut *tx)
            .await
            .map_err(busy_as_conflict)?;
        }
        tx.commit().await.map_err(busy_as_conflict)?;
        Ok(executing.len() as u64)
    }

    async fn pending_signals(
        &self,
        source_id: &SignalSourceId,
    ) -> Result<Vec<ExternalSignal>, StorageError> {
        let rows = sqlx::query_as::<_, (String, Vec<u8>, String, i64)>(
            "SELECT s.key, s.content_digest, s.headline, s.observed_at_millis \
             FROM external_signals s \
             WHERE s.source_id = ? AND NOT EXISTS ( \
                 SELECT 1 FROM notice_decisions d \
                 WHERE d.source_id = s.source_id AND d.signal_key = s.key \
                   AND d.content_digest = s.content_digest) \
             ORDER BY s.observed_at_millis, s.key",
        )
        .bind(source_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(busy_as_conflict)?;
        rows.into_iter()
            .map(|(key, content_digest, headline, observed_at_millis)| {
                let content_digest: [u8; 32] = content_digest
                    .try_into()
                    .map_err(|_| corrupted("signal content digest is invalid"))?;
                Ok(ExternalSignal {
                    source_id: source_id.clone(),
                    key,
                    content_digest,
                    headline,
                    observed_at_millis,
                })
            })
            .collect()
    }

    async fn load_topic_and_duplicate(
        &self,
        input: &GateInput,
        _dedupe_key: &str,
    ) -> Result<(TopicState, bool), StorageError> {
        let duplicate = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM notice_decisions \
             WHERE source_id = ? AND signal_key = ? AND content_digest = ?",
        )
        .bind(&input.source_id)
        .bind(&input.signal_key)
        .bind(&input.content_digest[..])
        .fetch_one(&self.pool)
        .await
        .map_err(busy_as_conflict)?
            != 0;
        let topic = sqlx::query_as::<_, (i64, i64, Option<i64>)>(
            "SELECT priority_score, dismiss_count, last_notice_at_millis \
             FROM notice_topics WHERE topic_id = ?",
        )
        .bind(&input.topic_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(busy_as_conflict)?;
        let state = topic_state(topic)?;
        Ok((state, duplicate))
    }

    async fn count_local_dispatched(
        &self,
        now_millis: i64,
        utc_offset_minutes: i32,
    ) -> Result<u64, StorageError> {
        count_local_dispatched_in(&self.pool, now_millis, utc_offset_minutes).await
    }

    async fn apply_gate_decision(
        &self,
        write: GateWrite<'_>,
    ) -> Result<GateApplyOutcome, StorageError> {
        let GateWrite {
            input,
            decision,
            dedupe_key,
            now_millis,
            topic_before,
            ref topic_after,
            quota,
        } = write;
        if matches!(decision, GateDecision::Duplicate) {
            return Ok(GateApplyOutcome::Duplicate);
        }
        let mut tx = begin_immediate(&self.pool).await?;
        let existing = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM notice_decisions WHERE decision_id = ?",
        )
        .bind(format!("notice-decision-{dedupe_key}"))
        .fetch_one(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        if existing != 0 {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Ok(GateApplyOutcome::Duplicate);
        }
        // Enforcement point: the caller's topic snapshot is compared inside the write
        // transaction, so two gates cannot both accumulate from the same priority_score or both take
        // the last quota slot. A stale snapshot writes nothing and is re-evaluated by the caller.
        let current = sqlx::query_as::<_, (i64, i64, Option<i64>)>(
            "SELECT priority_score, dismiss_count, last_notice_at_millis \
             FROM notice_topics WHERE topic_id = ?",
        )
        .bind(&input.topic_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        let current_state = topic_state(current)?;
        if current_state != topic_before {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Ok(GateApplyOutcome::Conflict);
        }
        let (decision, state, reason, deliver_after) = match quota {
            Some(guard) if matches!(decision, GateDecision::Notice) => {
                let dispatched =
                    count_local_dispatched_in(&mut *tx, now_millis, guard.utc_offset_minutes)
                        .await?;
                if dispatched >= guard.limit {
                    let (state, reason, deliver_after) = decision_fields(guard.quota_fallback);
                    (guard.quota_fallback, state, reason, deliver_after)
                } else {
                    let (state, reason, deliver_after) = decision_fields(decision);
                    (decision, state, reason, deliver_after)
                }
            }
            _ => {
                let (state, reason, deliver_after) = decision_fields(decision);
                (decision, state, reason, deliver_after)
            }
        };
        sqlx::query(
            "INSERT INTO notice_topics \
             (topic_id, source_id, urgency, priority_score, dismiss_count, last_notice_at_millis, \
              updated_at_millis) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (topic_id) DO UPDATE SET \
             priority_score = excluded.priority_score, dismiss_count = excluded.dismiss_count, \
             last_notice_at_millis = excluded.last_notice_at_millis, \
             updated_at_millis = excluded.updated_at_millis",
        )
        .bind(&input.topic_id)
        .bind(&input.source_id)
        .bind(urgency_text(input.urgency))
        .bind(i64::from(topic_after.priority_score))
        .bind(i64::from(topic_after.dismiss_count))
        .bind(topic_after.last_notice_at_millis)
        .bind(now_millis)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;

        let decision_id = format!("notice-decision-{dedupe_key}");
        let insert_decision = sqlx::query(
            "INSERT INTO notice_decisions \
             (decision_id, topic_id, source_id, signal_key, content_digest, urgency, decision, reason, \
              deliver_after_millis, decided_at_millis) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&decision_id)
        .bind(&input.topic_id)
        .bind(&input.source_id)
        .bind(&input.signal_key)
        .bind(&input.content_digest[..])
        .bind(urgency_text(input.urgency))
        .bind(state)
        .bind(reason)
        .bind(deliver_after)
        .bind(now_millis)
        .execute(&mut *tx)
        .await;
        if let Err(error) = insert_decision {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(busy_as_conflict(error));
        }
        let intent_id = format!("notice-intent-{dedupe_key}");
        let intent_state = if state == "deferred" {
            "deferred"
        } else {
            state
        };
        let intent_reason = if reason.is_empty() { state } else { reason };
        sqlx::query(
            "INSERT INTO notice_intents \
             (intent_id, topic_id, urgency, dedupe_key, headline, state, reason, \
              deliver_after_millis, created_at_millis, updated_at_millis) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&intent_id)
        .bind(&input.topic_id)
        .bind(urgency_text(input.urgency))
        .bind(dedupe_key)
        .bind(&input.headline)
        .bind(intent_state)
        .bind(intent_reason)
        .bind(deliver_after)
        .bind(now_millis)
        .bind(now_millis)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        sqlx::query("UPDATE notice_decisions SET intent_id = ? WHERE decision_id = ?")
            .bind(&intent_id)
            .bind(&decision_id)
            .execute(&mut *tx)
            .await
            .map_err(busy_as_conflict)?;

        let event_id = format!("notice-gate-{decision_id}");
        let payload = serde_json::json!({
            "decision": state,
            "intent_id": intent_id,
            "topic_id": input.topic_id,
            "urgency": urgency_text(input.urgency),
        })
        .to_string();
        sqlx::query(
            "INSERT INTO notice_events \
             (event_id, intent_id, operation_id, event_kind, payload, created_at_millis) \
             VALUES (?, ?, NULL, 'notification_policy_decision', ?, ?)",
        )
        .bind(&event_id)
        .bind(&intent_id)
        .bind(&payload)
        .bind(now_millis)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        tx.commit().await.map_err(busy_as_conflict)?;
        Ok(GateApplyOutcome::Applied(decision.clone()))
    }

    async fn claim_due_notice(
        &self,
        now_millis: i64,
        quota: Option<QuotaGuard<'_>>,
    ) -> Result<Option<NoticeOperation>, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let eligible = sqlx::query_as::<_, (String, i64, String)>(
            "SELECT i.intent_id, COALESCE(MAX(o.attempt), 0) + 1, i.urgency \
             FROM notice_intents i LEFT JOIN notice_operations o ON o.intent_id = i.intent_id \
             WHERE i.state IN ('queued', 'deferred') \
             AND COALESCE(i.deliver_after_millis, 0) <= ? \
             AND NOT EXISTS ( \
                 SELECT 1 FROM notice_operations active \
                 WHERE active.intent_id = i.intent_id AND active.status IN ('Pending', 'Executing')) \
             AND NOT EXISTS ( \
                 SELECT 1 FROM notice_operations last \
                 WHERE last.intent_id = i.intent_id AND last.review_status IN \
                     ('Unreviewed', 'ConfirmedSuccess')) \
             GROUP BY i.intent_id \
             ORDER BY CASE i.urgency WHEN 'urgent' THEN 0 ELSE 1 END, \
                      COALESCE(i.deliver_after_millis, 0), i.intent_id \
             LIMIT 64",
        )
        .bind(now_millis)
        .fetch_all(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        // Urgent intents sort first, and a quota-blocked normal intent is deferred without
        // ending the scan, so it can never delay an eligible urgent delivery by a poll interval.
        let mut selected = None;
        for (intent_id, attempt, intent_urgency) in eligible {
            if let Some(guard) = quota.filter(|_| intent_urgency == "normal") {
                let dispatched =
                    count_local_dispatched_in(&mut *tx, now_millis, guard.utc_offset_minutes)
                        .await?;
                if dispatched >= guard.limit {
                    let GateDecision::Deferred {
                        deliver_after_millis,
                        ..
                    } = guard.quota_fallback
                    else {
                        return Err(precondition(
                            "notice quota fallback must be a deferred decision".to_string(),
                        ));
                    };
                    let deferred = sqlx::query(
                        "UPDATE notice_intents SET state = 'deferred', reason = 'daily_quota', \
                         deliver_after_millis = ?, updated_at_millis = ? \
                         WHERE intent_id = ? AND state IN ('queued', 'deferred')",
                    )
                    .bind(*deliver_after_millis)
                    .bind(now_millis)
                    .bind(&intent_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(busy_as_conflict)?
                    .rows_affected();
                    if deferred != 1 {
                        return Err(precondition(format!(
                            "notice intent {intent_id} changed during quota deferral"
                        )));
                    }
                    let event_id = Self::event_id(
                        "notice-quota",
                        &format!("{intent_id}-{deliver_after_millis}"),
                    );
                    let payload = serde_json::json!({
                        "intent_id": intent_id,
                        "reason": "daily_quota",
                    })
                    .to_string();
                    sqlx::query(
                        "INSERT INTO notice_events \
                         (event_id, intent_id, operation_id, event_kind, payload, created_at_millis) \
                         VALUES (?, ?, NULL, 'delivery_deferred_by_quota', ?, ?)",
                    )
                    .bind(&event_id)
                    .bind(&intent_id)
                    .bind(&payload)
                    .bind(now_millis)
                    .execute(&mut *tx)
                    .await
                    .map_err(busy_as_conflict)?;
                    continue;
                }
            }
            selected = Some((intent_id, attempt));
            break;
        }
        let Some((intent_id, attempt)) = selected else {
            tx.commit().await.map_err(busy_as_conflict)?;
            return Ok(None);
        };
        let operation_id = Self::operation_id("notice-op", &intent_id, attempt);
        let idempotency_key = canonical_sha256(&serde_json::json!({
            "attempt": attempt,
            "intent_id": intent_id,
        }));
        sqlx::query(
            "INSERT INTO notice_operations \
             (operation_id, intent_id, channel, attempt, idempotency_key, status, review_status, \
              created_at_millis) \
             VALUES (?, ?, '', ?, ?, 'Pending', 'Unreviewed', ?)",
        )
        .bind(&operation_id)
        .bind(&intent_id)
        .bind(attempt)
        .bind(&idempotency_key)
        .bind(now_millis)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        let claimed_operation = sqlx::query(
            "UPDATE notice_operations \
             SET status = 'Executing', started_at_millis = ?, dispatched_at_millis = ? \
             WHERE operation_id = ? AND status = 'Pending'",
        )
        .bind(now_millis)
        .bind(now_millis)
        .bind(&operation_id)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?
        .rows_affected();
        if claimed_operation != 1 {
            return Err(precondition(format!(
                "notice operation {operation_id} could not be claimed"
            )));
        }
        let claimed = sqlx::query(
            "UPDATE notice_intents SET state = 'queued', updated_at_millis = ? \
             WHERE intent_id = ? AND state IN ('queued', 'deferred')",
        )
        .bind(now_millis)
        .bind(&intent_id)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        if claimed.rows_affected() != 1 {
            return Err(precondition(format!(
                "notice intent {intent_id} changed during delivery claim"
            )));
        }
        let event_id = Self::event_id("notice-claim", &operation_id);
        let payload = serde_json::json!({
            "attempt": attempt,
            "intent_id": intent_id,
            "operation_id": operation_id,
        })
        .to_string();
        sqlx::query(
            "INSERT INTO notice_events \
             (event_id, intent_id, operation_id, event_kind, payload, created_at_millis) \
             VALUES (?, ?, ?, 'delivery_claimed', ?, ?)",
        )
        .bind(&event_id)
        .bind(&intent_id)
        .bind(&operation_id)
        .bind(&payload)
        .bind(now_millis)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        tx.commit().await.map_err(busy_as_conflict)?;
        Ok(Some(NoticeOperation {
            operation_id,
            intent_id,
        }))
    }

    async fn complete_notice(
        &self,
        operation_id: &str,
        succeeded: bool,
        now_millis: i64,
    ) -> Result<(), StorageError> {
        let status = if succeeded { "Succeeded" } else { "Failed" };
        let mut tx = begin_immediate(&self.pool).await?;
        let updated = sqlx::query(
            "UPDATE notice_operations \
             SET status = ?, finished_at_millis = ?, result_summary = 'transport result' \
             WHERE operation_id = ? AND status = 'Executing'",
        )
        .bind(status)
        .bind(now_millis)
        .bind(operation_id)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        if updated.rows_affected() != 1 {
            return Err(precondition(format!(
                "notice operation {operation_id} is not Executing"
            )));
        }
        tx.commit().await.map_err(busy_as_conflict)?;
        Ok(())
    }

    async fn mark_unknown(
        &self,
        operation_id: &str,
        now_millis: i64,
        reason: &str,
    ) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let intent_id = sqlx::query_scalar::<_, String>(
            "SELECT intent_id FROM notice_operations WHERE operation_id = ?",
        )
        .bind(operation_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        let Some(intent_id) = intent_id else {
            return Err(precondition(format!(
                "notice operation {operation_id} does not exist"
            )));
        };
        let updated = sqlx::query(
            "UPDATE notice_operations \
             SET status = 'Unknown', review_status = 'Unreviewed', \
             finished_at_millis = ?, result_summary = ? \
             WHERE operation_id = ? AND status = 'Executing'",
        )
        .bind(now_millis)
        .bind(reason)
        .bind(operation_id)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        if updated.rows_affected() != 1 {
            return Err(precondition(format!(
                "notice operation {operation_id} is not Executing"
            )));
        }
        let event_id = Self::event_id("notice-unknown", operation_id);
        let payload = serde_json::json!({
            "intent_id": intent_id,
            "operation_id": operation_id,
            "reason": reason,
        })
        .to_string();
        sqlx::query(
            "INSERT INTO notice_events \
             (event_id, intent_id, operation_id, event_kind, payload, created_at_millis) \
             VALUES (?, ?, ?, 'delivery_unknown', ?, ?)",
        )
        .bind(&event_id)
        .bind(&intent_id)
        .bind(operation_id)
        .bind(&payload)
        .bind(now_millis)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        tx.commit().await.map_err(busy_as_conflict)?;
        Ok(())
    }

    async fn submit_review(&self, review: NoticeReview) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let operation = sqlx::query_as::<_, (String, String)>(
            "SELECT status, review_status FROM notice_operations WHERE operation_id = ?",
        )
        .bind(&review.operation_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        let Some((status, review_status)) = operation else {
            return Err(precondition(format!(
                "notice operation {} does not exist",
                review.operation_id
            )));
        };
        if status != "Unknown" || review_status != "Unreviewed" {
            return Err(precondition(format!(
                "notice operation {} is not an unreviewed Unknown operation",
                review.operation_id
            )));
        }
        let reviewed = sqlx::query(
            "UPDATE notice_operations SET review_status = ? WHERE operation_id = ? \
             AND status = 'Unknown' AND review_status = 'Unreviewed'",
        )
        .bind(review.outcome.as_str())
        .bind(&review.operation_id)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?
        .rows_affected();
        if reviewed != 1 {
            return Err(precondition(format!(
                "notice operation {} changed during review",
                review.operation_id
            )));
        }
        // `ManuallyClosed` is the human decision to abandon this notice: the intent is closed so
        // no later claim can replay it. Only `ConfirmedFailure` leaves the intent eligible for a
        // new attempt.
        if review.outcome == NoticeReviewOutcome::ManuallyClosed {
            let closed = sqlx::query(
                "UPDATE notice_intents SET state = 'closed', updated_at_millis = ? \
                 WHERE intent_id = (SELECT intent_id FROM notice_operations WHERE operation_id = ?) \
                 AND state IN ('queued', 'deferred')",
            )
            .bind(review.reviewed_at_millis)
            .bind(&review.operation_id)
            .execute(&mut *tx)
            .await
            .map_err(busy_as_conflict)?
            .rows_affected();
            if closed != 1 {
                return Err(precondition(format!(
                    "notice intent of operation {} cannot be closed",
                    review.operation_id
                )));
            }
        }
        sqlx::query(
            "INSERT INTO notice_operation_reviews \
             (review_id, operation_id, reviewer, reviewed_at, review_outcome, evidence_type, \
              evidence_ref) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&review.review_id)
        .bind(&review.operation_id)
        .bind(&review.reviewer)
        .bind(review.reviewed_at_millis)
        .bind(review.outcome.as_str())
        .bind(review.evidence_type.as_str())
        .bind(&review.evidence_ref)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        let intent_id = sqlx::query_scalar::<_, String>(
            "SELECT intent_id FROM notice_operations WHERE operation_id = ?",
        )
        .bind(&review.operation_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        let event_id = format!("notice-review-{}", review.review_id);
        let payload = serde_json::json!({
            "intent_id": intent_id,
            "operation_id": review.operation_id,
            "review_id": review.review_id,
            "review_outcome": review.outcome.as_str(),
            "evidence_type": review.evidence_type.as_str(),
        })
        .to_string();
        sqlx::query(
            "INSERT INTO notice_events \
             (event_id, intent_id, operation_id, event_kind, payload, created_at_millis) \
             VALUES (?, ?, ?, 'delivery_reviewed', ?, ?)",
        )
        .bind(&event_id)
        .bind(&intent_id)
        .bind(&review.operation_id)
        .bind(&payload)
        .bind(review.reviewed_at_millis)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        tx.commit().await.map_err(busy_as_conflict)?;
        Ok(())
    }

    async fn unknown_count(&self) -> Result<u64, StorageError> {
        let count = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM notice_operations WHERE status = 'Unknown'",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(busy_as_conflict)?;
        u64::try_from(count).map_err(|_| corrupted("notice unknown count is invalid"))
    }

    async fn list_inbox(
        &self,
        before: Option<&InboxCursor>,
        limit: u32,
    ) -> Result<InboxPage, StorageError> {
        let limit = limit.clamp(1, INBOX_MAX_PAGE_SIZE);
        let mut rows = match before {
            None => {
                sqlx::query_as::<_, InboxRow>(
                    "SELECT intent_id, topic_id, urgency, headline, reason, state, \
                     created_at_millis FROM notice_intents WHERE state = 'inbox' \
                     ORDER BY created_at_millis DESC, intent_id DESC LIMIT ?",
                )
                .bind(i64::from(limit) + 1)
                .fetch_all(&self.pool)
                .await
            }
            Some(cursor) => {
                sqlx::query_as::<_, InboxRow>(
                    "SELECT intent_id, topic_id, urgency, headline, reason, state, \
                     created_at_millis FROM notice_intents WHERE state = 'inbox' \
                     AND (created_at_millis < ? \
                          OR (created_at_millis = ? AND intent_id < ?)) \
                     ORDER BY created_at_millis DESC, intent_id DESC LIMIT ?",
                )
                .bind(cursor.created_at_millis)
                .bind(cursor.created_at_millis)
                .bind(&cursor.intent_id)
                .bind(i64::from(limit) + 1)
                .fetch_all(&self.pool)
                .await
            }
        }
        .map_err(busy_as_conflict)?;
        let has_more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let next = has_more.then(|| {
            let last = rows.last().expect("a page with more rows is not empty");
            InboxCursor {
                created_at_millis: last.6,
                intent_id: last.0.clone(),
            }
        });
        let entries = rows
            .iter()
            .map(InboxEntry::try_from)
            .collect::<Result<_, _>>()?;
        Ok(InboxPage { entries, next })
    }

    async fn resolve_inbox_intent(
        &self,
        intent_id: &str,
        action: InboxAction,
        now_millis: i64,
    ) -> Result<InboxEntry, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let not_found = || StorageError::NotFound {
            entity: "notice inbox intent".to_string(),
            id: intent_id.to_string(),
        };
        let row = sqlx::query_as::<_, InboxRow>(
            "SELECT intent_id, topic_id, urgency, headline, reason, state, created_at_millis \
             FROM notice_intents WHERE intent_id = ?",
        )
        .bind(intent_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(busy_as_conflict)?
        .ok_or_else(not_found)?;
        if row.5 == "closed" {
            // Closed through the Inbox: a repeated close or ignore changes nothing, in
            // particular it never raises `dismiss_count` twice. An intent closed elsewhere (a
            // manual review) was never an Inbox fact, so it is reported like an unknown one.
            let closed_here = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM notice_events \
                 WHERE intent_id = ? AND event_kind IN ('inbox_closed', 'inbox_ignored')",
            )
            .bind(intent_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(busy_as_conflict)?;
            if closed_here == 0 {
                tx.commit().await.map_err(busy_as_conflict)?;
                return Err(not_found());
            }
            let ignored_here = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM notice_events WHERE intent_id = ? AND event_kind = 'inbox_ignored'",
            )
            .bind(intent_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(busy_as_conflict)?;
            // `ignore` means "count one ignore and close": when the intent was only closed
            // before, the first ignore still records the penalty exactly once.
            if action == InboxAction::Ignore && ignored_here == 0 {
                Self::record_ignore(&mut tx, intent_id, &row.1, now_millis).await?;
            }
            tx.commit().await.map_err(busy_as_conflict)?;
            return InboxEntry::try_from(&row);
        }
        if row.5 != "inbox" {
            return Err(not_found());
        }
        let closed = sqlx::query(
            "UPDATE notice_intents SET state = 'closed', updated_at_millis = ? \
             WHERE intent_id = ? AND state = 'inbox'",
        )
        .bind(now_millis)
        .bind(intent_id)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?
        .rows_affected();
        if closed != 1 {
            return Err(precondition(format!(
                "notice intent {intent_id} changed while being closed"
            )));
        }
        // Events carry identifiers only; the headline never leaves the Inbox response.
        match action {
            InboxAction::Close => {
                let payload = serde_json::json!({
                    "intent_id": intent_id,
                    "topic_id": row.1,
                    "ignored": false,
                })
                .to_string();
                sqlx::query(
                    "INSERT INTO notice_events \
                     (event_id, intent_id, operation_id, event_kind, payload, created_at_millis) \
                     VALUES (?, ?, NULL, 'inbox_closed', ?, ?)",
                )
                .bind(format!("inbox_closed-{intent_id}"))
                .bind(intent_id)
                .bind(&payload)
                .bind(now_millis)
                .execute(&mut *tx)
                .await
                .map_err(busy_as_conflict)?;
            }
            InboxAction::Ignore => {
                Self::record_ignore(&mut tx, intent_id, &row.1, now_millis).await?
            }
        }
        tx.commit().await.map_err(busy_as_conflict)?;
        let mut closed_row = row;
        closed_row.5 = "closed".to_string();
        InboxEntry::try_from(&closed_row)
    }
}

impl SqliteNoticeRepository {
    /// Raises the topic `dismiss_count` by one and appends the identifier-only ignore event.
    ///
    /// Enforcement point: both writes run in the caller's `BEGIN IMMEDIATE` transaction, and the
    /// caller invokes this at most once per intent (the `inbox_ignored` event is the record).
    async fn record_ignore(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        intent_id: &str,
        topic_id: &str,
        now_millis: i64,
    ) -> Result<(), StorageError> {
        let raised = sqlx::query(
            "UPDATE notice_topics SET dismiss_count = dismiss_count + 1, updated_at_millis = ? \
             WHERE topic_id = ? AND dismiss_count < 4294967295",
        )
        .bind(now_millis)
        .bind(topic_id)
        .execute(&mut **tx)
        .await
        .map_err(busy_as_conflict)?
        .rows_affected();
        if raised != 1 {
            return Err(precondition(format!(
                "notice topic {topic_id} cannot record another ignore"
            )));
        }
        let payload = serde_json::json!({
            "intent_id": intent_id,
            "topic_id": topic_id,
            "ignored": true,
        })
        .to_string();
        sqlx::query(
            "INSERT INTO notice_events \
             (event_id, intent_id, operation_id, event_kind, payload, created_at_millis) \
             VALUES (?, ?, NULL, 'inbox_ignored', ?, ?)",
        )
        .bind(format!("inbox_ignored-{intent_id}"))
        .bind(intent_id)
        .bind(&payload)
        .bind(now_millis)
        .execute(&mut **tx)
        .await
        .map_err(busy_as_conflict)?;
        Ok(())
    }
}

/// `(intent_id, topic_id, urgency, headline, reason, state, created_at_millis)`.
type InboxRow = (String, String, String, String, String, String, i64);

impl TryFrom<&InboxRow> for InboxEntry {
    type Error = StorageError;

    fn try_from(row: &InboxRow) -> Result<Self, Self::Error> {
        let urgency = match row.2.as_str() {
            "normal" => Urgency::Normal,
            "urgent" => Urgency::Urgent,
            _ => return Err(corrupted("notice intent urgency is invalid")),
        };
        Ok(InboxEntry {
            intent_id: row.0.clone(),
            topic_id: row.1.clone(),
            urgency,
            // Rows written before the notice DLP existed are sanitised on the way out as well.
            headline: crate::kernel::notice_headline::sanitise_notice_headline(&row.3),
            reason: row.4.clone(),
            state: row.5.clone(),
            created_at_millis: row.6,
        })
    }
}

fn topic_state(row: Option<(i64, i64, Option<i64>)>) -> Result<TopicState, StorageError> {
    let Some((priority_score, dismiss_count, last_notice_at_millis)) = row else {
        return Ok(TopicState {
            priority_score: 0,
            dismiss_count: 0,
            last_notice_at_millis: None,
        });
    };
    Ok(TopicState {
        priority_score: u32::try_from(priority_score)
            .map_err(|_| corrupted("notice topic priority_score is invalid"))?,
        dismiss_count: u32::try_from(dismiss_count)
            .map_err(|_| corrupted("notice topic ignore count is invalid"))?,
        last_notice_at_millis,
    })
}

async fn count_local_dispatched_in(
    executor: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
    now_millis: i64,
    utc_offset_minutes: i32,
) -> Result<u64, StorageError> {
    let millis_per_day = 24 * 60 * 60 * 1000;
    let offset_millis = i64::from(utc_offset_minutes) * 60 * 1000;
    let local_day = (now_millis + offset_millis).div_euclid(millis_per_day);
    let day_start = local_day * millis_per_day - offset_millis;
    let day_end = (local_day + 1) * millis_per_day - offset_millis;
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM notice_operations o \
         JOIN notice_intents i ON i.intent_id = o.intent_id \
         WHERE i.urgency = 'normal' AND o.dispatched_at_millis IS NOT NULL \
         AND o.dispatched_at_millis >= ? AND o.dispatched_at_millis < ?",
    )
    .bind(day_start)
    .bind(day_end)
    .fetch_one(executor)
    .await
    .map_err(busy_as_conflict)?;
    u64::try_from(count).map_err(|_| corrupted("notice dispatch count is invalid"))
}

#[cfg(test)]
mod tests {
    use super::super::{migration_delta_after_second_run, open};
    use super::*;
    use crate::contracts::notices::NoticeEvidenceType;
    use tempfile::TempDir;

    fn fresh_topic() -> TopicState {
        TopicState {
            priority_score: 0,
            dismiss_count: 0,
            last_notice_at_millis: None,
        }
    }

    #[tokio::test]
    async fn notice_ledger_schema_is_created_and_dedupe_is_unique() {
        let (_temp, pool) = pool().await;
        sqlx::query(
            "INSERT INTO notice_topics              (topic_id, source_id, urgency, priority_score, dismiss_count, updated_at_millis)              VALUES ('topic', 'docs', 'normal', 0, 0, 1)",
        )
        .execute(&pool)
        .await
        .expect("insert topic");
        sqlx::query(
            "INSERT INTO notice_intents              (intent_id, topic_id, urgency, dedupe_key, headline, state, reason,               created_at_millis, updated_at_millis)              VALUES ('intent', 'topic', 'normal', 'digest', 'headline', 'inbox', 'no_channel', 1, 1)",
        )
        .execute(&pool)
        .await
        .expect("insert intent");
        let error = sqlx::query(
            "INSERT INTO notice_intents              (intent_id, topic_id, urgency, dedupe_key, headline, state, reason,               created_at_millis, updated_at_millis)              VALUES ('other', 'topic', 'normal', 'digest', 'headline', 'inbox', 'no_channel', 2, 2)",
        )
        .execute(&pool)
        .await
        .expect_err("dedupe key must be unique");
        assert!(matches!(error, sqlx::Error::Database(_)));
        let audit = sqlx::query_scalar::<_, i64>(
            "SELECT (SELECT COUNT(*) FROM notice_decisions) \
             + (SELECT COUNT(*) FROM notice_operation_reviews) \
             + (SELECT COUNT(*) FROM notice_events)",
        )
        .fetch_one(&pool)
        .await
        .expect("audit tables exist");
        assert_eq!(audit, 0);
    }

    #[tokio::test]
    async fn only_one_pending_or_executing_operation_is_allowed_per_intent() {
        let (_temp, pool) = pool().await;
        sqlx::query(
            "INSERT INTO notice_topics              (topic_id, source_id, urgency, priority_score, dismiss_count, updated_at_millis)              VALUES ('topic', 'docs', 'normal', 0, 0, 1)",
        )
        .execute(&pool)
        .await
        .expect("insert topic");
        sqlx::query(
            "INSERT INTO notice_intents              (intent_id, topic_id, urgency, dedupe_key, headline, state, reason,               created_at_millis, updated_at_millis)              VALUES ('intent', 'topic', 'normal', 'digest', 'headline', 'queued', 'no_channel', 1, 1)",
        )
        .execute(&pool)
        .await
        .expect("insert intent");
        let insert = "INSERT INTO notice_operations              (operation_id, intent_id, channel, attempt, idempotency_key, status, review_status,               created_at_millis)              VALUES (?, 'intent', '', 1, ?, ?, 'Unreviewed', 1)";
        sqlx::query(insert)
            .bind("pending")
            .bind("idempotent-pending")
            .bind("Pending")
            .execute(&pool)
            .await
            .expect("insert pending operation");
        let conflicting = sqlx::query(insert)
            .bind("executing")
            .bind("idempotent-executing")
            .bind("Executing")
            .execute(&pool)
            .await
            .expect_err("partial index must block a second active operation");
        assert!(matches!(conflicting, sqlx::Error::Database(_)));
        sqlx::query(insert)
            .bind("succeeded")
            .bind("idempotent-succeeded")
            .bind("Succeeded")
            .execute(&pool)
            .await
            .expect("terminal operations do not conflict");
        let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notice_operations")
            .fetch_one(&pool)
            .await
            .expect("count operations");
        assert_eq!(count, 2);
    }

    async fn pool() -> (TempDir, SqlitePool) {
        let temp = TempDir::new().expect("create temporary directory");
        let pool = open(&temp.path().join("octog.db"))
            .await
            .expect("open SQLite pool");
        migration_delta_after_second_run(&pool)
            .await
            .expect("run migrations");
        (temp, pool)
    }

    fn input() -> GateInput {
        GateInput {
            source_id: "docs".to_string(),
            signal_key: "a.md".to_string(),
            content_digest: [1; 32],
            headline: "headline".to_string(),
            topic_id: "docs".to_string(),
            urgency: Urgency::Normal,
            observed_at_millis: 100,
        }
    }

    #[tokio::test]
    async fn gate_decision_is_persisted_exactly_once() {
        let (_temp, pool) = pool().await;
        let repository = SqliteNoticeRepository::new(pool);
        let no_channel = GateDecision::Inbox {
            reason: crate::contracts::notices::InboxReason::NoChannel,
        };
        let first = repository
            .apply_gate_decision(GateWrite {
                input: &input(),
                decision: &no_channel,
                dedupe_key: "digest",
                now_millis: 100,
                topic_before: fresh_topic(),
                topic_after: fresh_topic(),
                quota: None,
            })
            .await
            .expect("apply first decision");
        assert_eq!(first, GateApplyOutcome::Applied(no_channel.clone()));
        let second = repository
            .apply_gate_decision(GateWrite {
                input: &input(),
                decision: &no_channel,
                dedupe_key: "digest",
                now_millis: 101,
                topic_before: fresh_topic(),
                topic_after: fresh_topic(),
                quota: None,
            })
            .await
            .expect("apply duplicate decision");
        assert_eq!(second, GateApplyOutcome::Duplicate);
        let decisions = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notice_decisions")
            .fetch_one(&repository.pool)
            .await
            .expect("count decisions");
        assert_eq!(decisions, 1);
    }

    #[tokio::test]
    async fn claim_and_unknown_lifecycle_never_replays() {
        let (_temp, pool) = pool().await;
        let repository = SqliteNoticeRepository::new(pool);
        repository
            .apply_gate_decision(GateWrite {
                input: &input(),
                decision: &GateDecision::Notice,
                dedupe_key: "digest",
                now_millis: 100,
                topic_before: fresh_topic(),
                topic_after: TopicState {
                    priority_score: 0,
                    dismiss_count: 0,
                    last_notice_at_millis: Some(100),
                },
                quota: None,
            })
            .await
            .expect("queue notice");
        let operation = repository
            .claim_due_notice(101, None)
            .await
            .expect("claim notice")
            .expect("queued notice");
        assert!(
            repository
                .claim_due_notice(102, None)
                .await
                .expect("second claim")
                .is_none()
        );
        repository
            .mark_unknown(&operation.operation_id, 103, "startup reconciliation")
            .await
            .expect("mark unknown");
        assert_eq!(repository.unknown_count().await.expect("unknown count"), 1);
        repository
            .submit_review(NoticeReview {
                review_id: "review".to_string(),
                operation_id: operation.operation_id,
                reviewer: "operator".to_string(),
                reviewed_at_millis: 104,
                outcome: NoticeReviewOutcome::ConfirmedFailure,
                evidence_type: NoticeEvidenceType::HumanVoucher,
                evidence_ref: "voucher".to_string(),
            })
            .await
            .expect("submit review");
        let replay = repository
            .claim_due_notice(105, None)
            .await
            .expect("claim after confirmed failure");
        assert!(replay.is_some());
    }
}
