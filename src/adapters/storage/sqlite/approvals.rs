// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite approval adapter (spec section 10).

use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::adapters::storage::sqlite::{begin_immediate, busy_as_conflict};
use crate::contracts::errors::{ApprovalError, StorageError};
use crate::contracts::models::{ApprovalId, AttemptId, TaskId, TaskStatus};
use crate::contracts::ports::{ApprovalDecision, ApprovalRecord, ApprovalRepository};

/// Creates and loads durable approval records.
#[derive(Debug, Clone)]
pub struct SqliteApprovalRepository {
    pool: SqlitePool,
}

impl SqliteApprovalRepository {
    /// Creates an adapter over the supplied pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

fn storage_to_approval(error: StorageError, approval_id: &ApprovalId) -> ApprovalError {
    match error {
        StorageError::Conflict { .. } => ApprovalError::IllegalTransition {
            approval_id: approval_id.to_string(),
            from: "created",
            to: "created",
        },
        other => ApprovalError::Storage(other),
    }
}

#[async_trait]
impl ApprovalRepository for SqliteApprovalRepository {
    async fn create(&self, approval: ApprovalRecord) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        sqlx::query(
            "INSERT INTO approvals
             (id, task_id, attempt_id, status, worktree_head, snapshot_hash, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(approval.approval_id.as_str())
        .bind(approval.task_id.as_str())
        .bind(approval.attempt_id.as_str())
        .bind(&approval.status)
        .bind(&approval.worktree_head)
        .bind(&approval.snapshot_hash)
        .bind(approval.created_at_millis as i64)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        tx.commit().await.map_err(busy_as_conflict)?;
        Ok(())
    }

    async fn enter_waiting(
        &self,
        approval: ApprovalRecord,
        revoked_tokens: Vec<String>,
        timestamp_millis: u64,
    ) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let task_id = approval.task_id.as_str();
        let exists =
            sqlx::query_scalar::<_, i64>("SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?)")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(busy_as_conflict)?;
        if exists == 0 {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(StorageError::NotFound {
                entity: "task".to_string(),
                id: task_id.to_string(),
            });
        }
        let moved =
            sqlx::query("UPDATE tasks SET status = ?, updated_at = ? WHERE id = ? AND status = ?")
                .bind(TaskStatus::WaitingApproval.as_str())
                .bind(timestamp_millis as i64)
                .bind(task_id)
                .bind(TaskStatus::Running.as_str())
                .execute(&mut *tx)
                .await
                .map_err(busy_as_conflict)?
                .rows_affected();
        // Exactly one Task row must move; otherwise nothing below (approval, revocation, lock
        // release, event, outbox) may be written and the whole transaction rolls back.
        if moved != 1 {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(StorageError::Conflict {
                resource: format!("task {task_id} transition from running"),
            });
        }
        sqlx::query(
            "INSERT INTO approvals
             (id, task_id, attempt_id, status, worktree_head, snapshot_hash, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(approval.approval_id.as_str())
        .bind(task_id)
        .bind(approval.attempt_id.as_str())
        .bind(&approval.status)
        .bind(&approval.worktree_head)
        .bind(&approval.snapshot_hash)
        .bind(approval.created_at_millis as i64)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        for token in revoked_tokens {
            sqlx::query("INSERT INTO engine_configs (id, updated_at) VALUES (?, ?)")
                .bind(token)
                .bind(timestamp_millis as i64)
                .execute(&mut *tx)
                .await
                .map_err(busy_as_conflict)?;
        }
        sqlx::query("DELETE FROM resource_locks WHERE owner_task_id = ?")
            .bind(task_id)
            .execute(&mut *tx)
            .await
            .map_err(busy_as_conflict)?;
        let event_seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM task_events WHERE task_id = ?",
        )
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        let payload = format!(r#"{{"approval_id":"{}"}}"#, approval.approval_id.as_str());
        sqlx::query(
            "INSERT INTO task_events (task_id, seq, kind, payload, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(approval.task_id.as_str())
        .bind(event_seq)
        .bind("approval_requested")
        .bind(&payload)
        .bind(timestamp_millis as i64)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        sqlx::query(
            "INSERT INTO outbox (event_id, topic, payload, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(format!(
            "approval-requested-{}",
            approval.approval_id.as_str()
        ))
        .bind("task.approval")
        .bind(&payload)
        .bind(timestamp_millis as i64)
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        tx.commit().await.map_err(busy_as_conflict)?;
        Ok(())
    }

    async fn mark_decided(
        &self,
        approval_id: &ApprovalId,
        task_id: &TaskId,
        granted: bool,
    ) -> Result<ApprovalDecision, StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let decision = if granted { "approved" } else { "denied" };
        let updated = sqlx::query(
            "UPDATE approvals SET status = ? WHERE id = ? AND task_id = ? AND status = 'requested'",
        )
        .bind(decision)
        .bind(approval_id.as_str())
        .bind(task_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?
        .rows_affected();
        if updated != 1 {
            // Retry of the same decision is a no-op; anything else is a real conflict.
            let stored = sqlx::query_scalar::<_, String>(
                "SELECT status FROM approvals WHERE id = ? AND task_id = ?",
            )
            .bind(approval_id.as_str())
            .bind(task_id.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(busy_as_conflict)?;
            if stored.as_deref() != Some(decision) {
                tx.rollback().await.map_err(busy_as_conflict)?;
                return Err(StorageError::Conflict {
                    resource: format!("approval {} decision", approval_id.as_str()),
                });
            }
            tx.commit().await.map_err(busy_as_conflict)?;
            return Ok(ApprovalDecision::AlreadyDecided);
        }
        tx.commit().await.map_err(busy_as_conflict)?;
        Ok(ApprovalDecision::Applied)
    }

    async fn get(&self, approval_id: &ApprovalId) -> Result<ApprovalRecord, ApprovalError> {
        sqlx::query_as::<_, (String, String, String, String, String, String, i64)>(
            "SELECT id, task_id, attempt_id, status, worktree_head, snapshot_hash, created_at
             FROM approvals WHERE id = ?",
        )
        .bind(approval_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| storage_to_approval(busy_as_conflict(error), approval_id))?
        .map(
            |(id, task_id, attempt_id, status, worktree_head, snapshot_hash, created_at)| {
                ApprovalRecord {
                    approval_id: ApprovalId::new(id),
                    task_id: TaskId::new(task_id),
                    attempt_id: AttemptId::new(attempt_id),
                    status,
                    worktree_head,
                    snapshot_hash,
                    created_at_millis: created_at as u64,
                }
            },
        )
        .ok_or_else(|| ApprovalError::NotFound {
            approval_id: approval_id.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::migrate;
    use tempfile::TempDir;

    async fn repository() -> (SqliteApprovalRepository, TempDir) {
        let temp = TempDir::new().expect("temporary directory");
        let pool = crate::adapters::storage::sqlite::open(&temp.path().join("octog.db"))
            .await
            .expect("open SQLite");
        migrate!("./migrations")
            .run(&pool)
            .await
            .expect("run migrations");
        sqlx::query("INSERT INTO sessions (id, created_at) VALUES ('session', 1)")
            .execute(&pool)
            .await
            .expect("seed session");
        sqlx::query("INSERT INTO tasks (id, status, updated_at) VALUES ('task', 'running', 1)")
            .execute(&pool)
            .await
            .expect("seed task");
        sqlx::query(
            "INSERT INTO attempts (id, task_id, session_id, reason, started_at) \
             VALUES ('attempt', 'task', 'session', 'initial', 1)",
        )
        .execute(&pool)
        .await
        .expect("seed attempt");
        (SqliteApprovalRepository::new(pool), temp)
    }

    fn record() -> ApprovalRecord {
        ApprovalRecord {
            approval_id: ApprovalId::new("approval"),
            task_id: TaskId::new("task"),
            attempt_id: AttemptId::new("attempt"),
            status: "requested".to_string(),
            worktree_head: "head".to_string(),
            snapshot_hash: "snapshot".to_string(),
            created_at_millis: 42,
        }
    }

    #[tokio::test]
    async fn creates_and_loads_approvals() {
        let (repository, _temp) = repository().await;
        repository.create(record()).await.expect("create approval");
        let loaded = repository
            .get(&ApprovalId::new("approval"))
            .await
            .expect("load approval");
        assert_eq!(loaded, record());
        assert!(matches!(
            repository.get(&ApprovalId::new("missing")).await,
            Err(ApprovalError::NotFound { .. })
        ));
    }
}
