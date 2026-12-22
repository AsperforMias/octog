// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite adapters for Phase 13 durable retention orchestration repositories.

use sqlx::SqlitePool;

use crate::contracts::errors::StorageError;
use crate::contracts::models::{RetentionExecutionAttemptId, RetentionExecutionOutcome};
use crate::contracts::ports::RETENTION_AUDIT_SCHEMA_VERSION;
use crate::contracts::ports::{
    RetentionAuditCursor, RetentionAuditPage, RetentionAuditPageQuery, RetentionAuditRecord,
    RetentionExecutionResultInput, RetentionOrchestrationOutcomeRepository,
    RetentionOrchestrationRepository, RetentionOrchestrationRequest,
    RetentionOrchestrationReservationDecision, RetentionOrchestrationState,
    RetentionOrchestrationStatus, RetentionOrchestrationSubmissionDecision,
};
use crate::kernel::retention_audit::{
    retention_audit_cursor_token, retention_audit_digest, validate_retention_audit_cursor_token,
};

use super::{begin_immediate, busy_as_conflict};

/// Durable SQLite repository for Phase 12 retention orchestration ports.
#[derive(Debug, Clone)]
pub struct SqliteRetentionOrchestrationRepository {
    pool: SqlitePool,
}

impl SqliteRetentionOrchestrationRepository {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl RetentionOrchestrationRepository for SqliteRetentionOrchestrationRepository {
    async fn reserve(
        &self,
        request: RetentionOrchestrationRequest,
    ) -> Result<RetentionOrchestrationReservationDecision, StorageError> {
        let mut transaction = begin_immediate(&self.pool).await?;
        let stored = sqlx::query_as::<_, (String, String, String)>(
            "SELECT sanitized_plan, target_selection_digest, reserved_state
             FROM retention_orchestration_attempts WHERE attempt_id = ?",
        )
        .bind(request.attempt_id.as_str())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(busy_as_conflict)?;

        let Some((stored_plan, stored_digest, stored_state)) = stored else {
            sqlx::query(
                "INSERT INTO retention_orchestration_attempts
                 (attempt_id, sanitized_plan, target_selection_digest,
                  retention_audit_cursor_token, reserved_state)
                 VALUES (?, ?, ?, ?, 'Reserved')",
            )
            .bind(request.attempt_id.as_str())
            .bind(&request.sanitized_plan)
            .bind(&request.target_selection_digest)
            .bind(retention_audit_cursor_token(request.attempt_id.as_str()))
            .execute(&mut *transaction)
            .await
            .map_err(busy_as_conflict)?;
            transaction.commit().await.map_err(busy_as_conflict)?;
            return Ok(RetentionOrchestrationReservationDecision::Granted);
        };

        transaction.rollback().await.map_err(busy_as_conflict)?;
        if stored_plan != request.sanitized_plan || stored_digest != request.target_selection_digest
        {
            return Err(StorageError::RetentionBindingConflict);
        }
        Ok(RetentionOrchestrationReservationDecision::Existing {
            state: parse_state(&stored_state)?,
        })
    }
}

#[async_trait::async_trait]
impl RetentionOrchestrationOutcomeRepository for SqliteRetentionOrchestrationRepository {
    async fn submit(
        &self,
        input: RetentionExecutionResultInput,
    ) -> Result<RetentionOrchestrationSubmissionDecision, StorageError> {
        let outcome = input
            .outcome
            .ok_or_else(|| StorageError::PreconditionFailed {
                reason: "retention outcome is required".to_string(),
            })?;
        let completed_at = i64::try_from(input.completed_at_millis).map_err(|_| {
            StorageError::PreconditionFailed {
                reason: "retention completed_at_millis exceeds SQLite integer range".to_string(),
            }
        })?;
        let mut transaction = begin_immediate(&self.pool).await?;
        let stored = sqlx::query_as::<_, (String, String)>(
            "SELECT sanitized_plan, target_selection_digest
             FROM retention_orchestration_attempts WHERE attempt_id = ?",
        )
        .bind(input.attempt_id.as_str())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(busy_as_conflict)?;

        let Some((stored_plan, stored_digest)) = stored else {
            transaction.rollback().await.map_err(busy_as_conflict)?;
            return Err(StorageError::PreconditionFailed {
                reason: "retention attempt reservation is missing".to_string(),
            });
        };
        if stored_plan != input.sanitized_plan || stored_digest != input.target_selection_digest {
            transaction.rollback().await.map_err(busy_as_conflict)?;
            return Err(StorageError::RetentionBindingConflict);
        }

        let existing = sqlx::query_scalar::<_, String>(
            "SELECT outcome FROM retention_orchestration_outcomes WHERE attempt_id = ?",
        )
        .bind(input.attempt_id.as_str())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(busy_as_conflict)?;
        if let Some(existing) = existing {
            transaction.rollback().await.map_err(busy_as_conflict)?;
            return Ok(RetentionOrchestrationSubmissionDecision::AlreadyCompleted {
                outcome: parse_outcome(&existing)?,
            });
        }

        sqlx::query(
            "INSERT INTO retention_orchestration_outcomes
             (attempt_id, outcome, failure_reason, completed_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(input.attempt_id.as_str())
        .bind(outcome.as_str())
        .bind(&input.failure_reason)
        .bind(completed_at)
        .execute(&mut *transaction)
        .await
        .map_err(busy_as_conflict)?;
        let state = if outcome == RetentionExecutionOutcome::Unknown {
            "Unknown"
        } else {
            "Completed"
        };
        let updated = sqlx::query(
            "UPDATE retention_orchestration_attempts
             SET reserved_state = ? WHERE attempt_id = ? AND reserved_state = 'Reserved'",
        )
        .bind(state)
        .bind(input.attempt_id.as_str())
        .execute(&mut *transaction)
        .await
        .map_err(busy_as_conflict)?
        .rows_affected();
        if updated != 1 {
            transaction.rollback().await.map_err(busy_as_conflict)?;
            return Err(StorageError::PreconditionFailed {
                reason: "retention attempt is no longer Reserved".to_string(),
            });
        }
        transaction.commit().await.map_err(busy_as_conflict)?;
        Ok(RetentionOrchestrationSubmissionDecision::Recorded)
    }

    async fn status(
        &self,
        attempt_id: &RetentionExecutionAttemptId,
    ) -> Result<Option<RetentionOrchestrationStatus>, StorageError> {
        let stored = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT reserved_state, outcome
             FROM retention_orchestration_attempts AS attempts
             LEFT JOIN retention_orchestration_outcomes AS outcomes
               ON outcomes.attempt_id = attempts.attempt_id
             WHERE attempts.attempt_id = ?",
        )
        .bind(attempt_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(busy_as_conflict)?;

        stored
            .map(|(state, outcome)| {
                Ok(RetentionOrchestrationStatus {
                    attempt_id: attempt_id.clone(),
                    state: parse_state(&state)?,
                    outcome: outcome.map(|value| parse_outcome(&value)).transpose()?,
                })
            })
            .transpose()
    }

    async fn audit_page(
        &self,
        query: RetentionAuditPageQuery,
    ) -> Result<RetentionAuditPage, StorageError> {
        query.validate()?;
        let cursor_attempt_id = match &query.cursor {
            None => Ok(None),
            Some(cursor) => {
                validate_retention_audit_cursor_token(&cursor.token)?;
                let stored_token = sqlx::query_scalar::<_, String>(
                    "SELECT attempt_id FROM retention_orchestration_attempts
                     WHERE retention_audit_cursor_token = ?
                     ORDER BY attempt_id ASC
                     LIMIT 1",
                )
                .bind(&cursor.token)
                .fetch_optional(&self.pool)
                .await
                .map_err(busy_as_conflict)?;
                if let Some(attempt_id) = stored_token {
                    Ok(Some(attempt_id))
                } else {
                    // Rows that predate migration 0008 have no stored token. Resolve them
                    // in memory instead of writing from this read-only projection.
                    let legacy_attempt_ids = sqlx::query_scalar::<_, String>(
                        "SELECT attempt_id FROM retention_orchestration_attempts
                         WHERE retention_audit_cursor_token IS NULL
                         ORDER BY attempt_id ASC",
                    )
                    .fetch_all(&self.pool)
                    .await
                    .map_err(busy_as_conflict)?;
                    legacy_attempt_ids
                        .into_iter()
                        .find(|attempt_id| retention_audit_cursor_token(attempt_id) == cursor.token)
                        .map(Some)
                        .ok_or(StorageError::PreconditionFailed {
                            reason: "retention audit cursor token does not match an ordering key"
                                .to_owned(),
                        })
                }
            }
        }?;

        let stored =
            sqlx::query_as::<_, (String, String, String, String, Option<String>, Option<i64>)>(
                r#"
            SELECT attempts.attempt_id, attempts.sanitized_plan,
                   attempts.target_selection_digest,
                   attempts.reserved_state, outcomes.outcome, outcomes.completed_at
            FROM retention_orchestration_attempts AS attempts
            LEFT JOIN retention_orchestration_outcomes AS outcomes
              ON outcomes.attempt_id = attempts.attempt_id
            WHERE (? IS NULL OR attempts.attempt_id > ?)
            ORDER BY attempts.attempt_id ASC
            LIMIT ?
            "#,
            )
            .bind(cursor_attempt_id.as_deref())
            .bind(cursor_attempt_id.as_deref())
            .bind(i64::try_from(query.page_size + 1).map_err(|_| {
                StorageError::PreconditionFailed {
                    reason: "retention audit page size exceeds SQLite integer range".to_owned(),
                }
            })?)
            .fetch_all(&self.pool)
            .await
            .map_err(busy_as_conflict)?;

        let has_next = stored.len() > query.page_size;
        let records = stored
            .into_iter()
            .take(query.page_size)
            .map(
                |(
                    attempt_id,
                    sanitized_plan,
                    target_selection_digest,
                    state,
                    outcome,
                    completed_at,
                )| {
                    Ok(RetentionAuditRecord {
                        attempt_id: RetentionExecutionAttemptId::new(attempt_id.clone()),
                        sanitized_plan_digest: retention_audit_digest(&sanitized_plan),
                        target_selection_digest: retention_audit_digest(&target_selection_digest),
                        reservation_decision: parse_state(&state)?,
                        outcome: outcome.map(|value| parse_outcome(&value)).transpose()?,
                        completed_at_millis: completed_at
                            .map(|value| {
                                u64::try_from(value).map_err(|_| StorageError::Corrupt {
                                    reason: "retention audit completion time is negative"
                                        .to_owned(),
                                })
                            })
                            .transpose()?,
                        schema_version: RETENTION_AUDIT_SCHEMA_VERSION,
                    })
                },
            )
            .collect::<Result<Vec<_>, _>>()?;
        let next_page = has_next
            .then(|| {
                records.last().map(|record| RetentionAuditCursor {
                    token: retention_audit_cursor_token(record.attempt_id.as_str()),
                })
            })
            .flatten();
        Ok(RetentionAuditPage { records, next_page })
    }
}

fn parse_state(value: &str) -> Result<RetentionOrchestrationState, StorageError> {
    match value {
        "Reserved" => Ok(RetentionOrchestrationState::Reserved),
        "Completed" => Ok(RetentionOrchestrationState::Completed),
        "Unknown" => Ok(RetentionOrchestrationState::Unknown),
        _ => Err(StorageError::Corrupt {
            reason: format!("unrecognized retention orchestration state {value}"),
        }),
    }
}

fn parse_outcome(value: &str) -> Result<RetentionExecutionOutcome, StorageError> {
    RetentionExecutionOutcome::parse(value).ok_or_else(|| StorageError::Corrupt {
        reason: format!("unrecognized retention execution outcome {value}"),
    })
}
