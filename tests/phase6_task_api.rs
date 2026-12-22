// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 6 runtime task management API acceptance tests.

use std::sync::Arc;

use octog::adapters::storage::sqlite::ledger::SqliteTaskLedger;
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::contracts::errors::TaskError;
use octog::contracts::models::{TaskId, TaskStatus};
use octog::contracts::ports::{CreateTaskRequest, TaskRepository, TaskTransition};
use octog::runtime::task_manager::TaskManager;
use tempfile::TempDir;

async fn repository() -> (TaskManager, TempDir) {
    let temp = TempDir::new().expect("temporary directory");
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open SQLite");
    migration_delta_after_second_run(&pool)
        .await
        .expect("run migrations");
    let manager = TaskManager::new(Arc::new(SqliteTaskLedger::new(pool)));
    (manager, temp)
}

#[tokio::test]
async fn task_api_creates_lists_and_gets_tasks() {
    let (manager, _temp) = repository().await;
    let first = manager
        .create(TaskId::new("first"), 1)
        .await
        .expect("create first task");
    let second = manager
        .create(TaskId::new("second"), 2)
        .await
        .expect("create second task");

    let tasks = manager.list().await.expect("list tasks");
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0], first);
    assert_eq!(tasks[1], second);
    assert_eq!(
        manager.get(&TaskId::new("first")).await.expect("get task"),
        first
    );
    assert_eq!(second.status, TaskStatus::Created);
}

#[tokio::test]
async fn task_api_rejects_invalid_requests_and_missing_tasks() {
    let (manager, _temp) = repository().await;
    assert!(matches!(
        manager.create(TaskId::new(""), 1).await,
        Err(TaskError::InvalidRequest { .. })
    ));
    assert!(matches!(
        manager.create(TaskId::new("../task"), 1).await,
        Err(TaskError::InvalidRequest { .. })
    ));
    assert!(matches!(
        manager.create(TaskId::new("task with space"), 1).await,
        Err(TaskError::InvalidRequest { .. })
    ));
    assert!(matches!(
        manager.create(TaskId::new("task__id"), 1).await,
        Err(TaskError::InvalidRequest { .. })
    ));
    assert!(matches!(
        manager.create(TaskId::new("task"), 0).await,
        Err(TaskError::InvalidRequest { .. })
    ));
    assert!(matches!(
        manager.get(&TaskId::new("missing")).await,
        Err(TaskError::Storage(storage)) if matches!(storage, octog::contracts::errors::StorageError::NotFound { .. })
    ));
}

#[tokio::test]
async fn task_api_rejects_out_of_range_timestamps() {
    let (manager, _temp) = repository().await;
    let too_large = i64::MAX as u64 + 1;
    assert!(matches!(
        manager.create(TaskId::new("task"), too_large).await,
        Err(TaskError::InvalidRequest { .. })
    ));
    manager
        .create(TaskId::new("task"), 1)
        .await
        .expect("create task");
    assert!(matches!(
        manager.cancel(&TaskId::new("task"), too_large).await,
        Err(TaskError::InvalidRequest { .. })
    ));
}

#[tokio::test]
async fn sqlite_task_ledger_rejects_out_of_range_timestamps() {
    let (_manager, temp) = repository().await;
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open SQLite");
    let ledger = SqliteTaskLedger::new(pool);

    assert!(matches!(
        TaskRepository::create(
            &ledger,
            CreateTaskRequest {
                task_id: TaskId::new("task"),
                status: TaskStatus::Created,
                created_at_millis: i64::MAX as u64 + 1,
            }
        )
        .await,
        Err(octog::contracts::errors::StorageError::PreconditionFailed { .. })
    ));
}

#[tokio::test]
async fn task_transition_creates_missing_task_with_transition_timestamp() {
    let (_manager, temp) = repository().await;
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open SQLite");
    let ledger = SqliteTaskLedger::new(pool);
    let task_id = TaskId::new("task");

    ledger
        .commit_transition(TaskTransition {
            task_id: task_id.clone(),
            from: TaskStatus::Created,
            to: TaskStatus::Cancelled,
            event_kind: "TaskCancelled".to_string(),
            event_payload: "{}".to_string(),
            outbox_event_id: "event".to_string(),
            outbox_topic: "tasks".to_string(),
            timestamp_millis: 42,
        })
        .await
        .expect("commit transition");

    let task = TaskRepository::get(&ledger, &task_id)
        .await
        .expect("get task");
    assert_eq!(task.created_at_millis, 42);
    assert_eq!(task.updated_at_millis, 42);
}

#[tokio::test]
async fn task_api_cancels_created_tasks_through_the_fsm() {
    let (manager, _temp) = repository().await;
    let task_id = TaskId::new("task");
    manager
        .create(task_id.clone(), 1)
        .await
        .expect("create task");
    let cancelled = manager.cancel(&task_id, 2).await.expect("cancel task");
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
    assert_eq!(cancelled.updated_at_millis, 2);
    let error = manager
        .cancel(&task_id, 3)
        .await
        .expect_err("second cancel");
    assert!(matches!(error, TaskError::IllegalTransition { .. }));
}

#[tokio::test]
async fn task_api_reports_one_winner_for_concurrent_cancellation() {
    let (_manager, temp) = repository().await;
    let task_id = TaskId::new("task");
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open SQLite");
    let ledger = Arc::new(SqliteTaskLedger::new(pool.clone()));
    TaskRepository::create(
        ledger.as_ref(),
        CreateTaskRequest {
            task_id: task_id.clone(),
            status: TaskStatus::Created,
            created_at_millis: 1,
        },
    )
    .await
    .expect("create task");

    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let manager = TaskManager::new(Arc::new(SynchronizedGetRepository {
        repository: ledger.clone(),
        barrier: barrier.clone(),
    }));

    let first = manager.cancel(&task_id, 2);
    let second = manager.cancel(&task_id, 3);
    let (first, second) = tokio::join!(first, second);

    assert!(first.is_ok() || second.is_ok());
    assert!(first.is_err() || second.is_err());
    let loser = first.err().or(second.err()).expect("cancellation conflict");
    assert!(matches!(
        loser,
        TaskError::Storage(octog::contracts::errors::StorageError::PreconditionFailed { .. })
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM task_events")
            .fetch_one(&pool)
            .await
            .expect("event count"),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM outbox")
            .fetch_one(&pool)
            .await
            .expect("outbox count"),
        1
    );
}

#[tokio::test]
async fn task_api_rejects_ids_that_violate_the_runtime_boundary_contract() {
    let (manager, _temp) = repository().await;
    let invalid_ids = [
        "", "_task", "-task", ".task", "task/1", "task:1", "task?1", "task 1", "task__1", "task\t1",
    ];
    for task_id in invalid_ids {
        let error = manager
            .create(TaskId::new(task_id), 1)
            .await
            .expect_err("invalid task id");
        assert!(
            matches!(error, TaskError::InvalidRequest { .. }),
            "expected invalid request for {task_id:?}"
        );
    }
}

#[tokio::test]
async fn task_api_accepts_the_specified_id_shape_up_to_255_bytes() {
    let (manager, _temp) = repository().await;
    let task_id = "a".repeat(255);
    let task = manager
        .create(TaskId::new(task_id), 1)
        .await
        .expect("255-byte identifier is valid");
    assert_eq!(task.task_id.as_str().len(), 255);

    let error = manager
        .create(TaskId::new(format!("a{}", "a".repeat(255))), 1)
        .await
        .expect_err("256-byte identifier is invalid");
    assert!(matches!(error, TaskError::InvalidRequest { .. }));
}

struct SynchronizedGetRepository {
    repository: Arc<SqliteTaskLedger>,
    barrier: Arc<tokio::sync::Barrier>,
}

#[async_trait::async_trait]
impl TaskRepository for SynchronizedGetRepository {
    async fn commit_transition(
        &self,
        transition: TaskTransition,
    ) -> Result<
        octog::contracts::ports::CommittedTaskTransition,
        octog::contracts::errors::StorageError,
    > {
        self.repository.commit_transition(transition).await
    }

    async fn create(
        &self,
        task: CreateTaskRequest,
    ) -> Result<octog::contracts::ports::TaskRecord, octog::contracts::errors::StorageError> {
        self.repository.create(task).await
    }

    async fn get(
        &self,
        task_id: &TaskId,
    ) -> Result<octog::contracts::ports::TaskRecord, octog::contracts::errors::StorageError> {
        let task = self.repository.get(task_id).await?;
        self.barrier.wait().await;
        Ok(task)
    }

    async fn list(
        &self,
    ) -> Result<Vec<octog::contracts::ports::TaskRecord>, octog::contracts::errors::StorageError>
    {
        self.repository.list().await
    }
}

#[tokio::test]
async fn task_creation_time_does_not_change_after_lifecycle_updates() {
    let (manager, _temp) = repository().await;
    let task_id = TaskId::new("task");
    let created = manager
        .create(task_id.clone(), 10)
        .await
        .expect("create task");
    let cancelled = manager.cancel(&task_id, 20).await.expect("cancel task");
    let reloaded = manager.get(&task_id).await.expect("reload task");

    assert_eq!(reloaded.created_at_millis, created.created_at_millis);
    assert_eq!(cancelled.created_at_millis, 10);
    assert_eq!(reloaded.updated_at_millis, 20);
}

#[tokio::test]
async fn duplicate_task_creation_is_a_conflict() {
    let (manager, _temp) = repository().await;
    let task_id = TaskId::new("task");
    manager
        .create(task_id.clone(), 1)
        .await
        .expect("create task");
    assert!(matches!(
        manager.create(task_id, 1).await,
        Err(TaskError::Storage(storage)) if matches!(storage, octog::contracts::errors::StorageError::Conflict { .. })
    ));
}

#[tokio::test]
async fn task_api_preserves_repository_transition_errors() {
    struct FailingRepository;

    #[async_trait::async_trait]
    impl TaskRepository for FailingRepository {
        async fn commit_transition(
            &self,
            _transition: TaskTransition,
        ) -> Result<
            octog::contracts::ports::CommittedTaskTransition,
            octog::contracts::errors::StorageError,
        > {
            Err(octog::contracts::errors::StorageError::Unavailable {
                reason: "test failure".to_string(),
            })
        }

        async fn create(
            &self,
            task: octog::contracts::ports::CreateTaskRequest,
        ) -> Result<octog::contracts::ports::TaskRecord, octog::contracts::errors::StorageError>
        {
            Ok(octog::contracts::ports::TaskRecord {
                task_id: task.task_id,
                status: task.status,
                created_at_millis: task.created_at_millis,
                updated_at_millis: task.created_at_millis,
            })
        }

        async fn get(
            &self,
            task_id: &TaskId,
        ) -> Result<octog::contracts::ports::TaskRecord, octog::contracts::errors::StorageError>
        {
            Ok(octog::contracts::ports::TaskRecord {
                task_id: task_id.clone(),
                status: TaskStatus::Created,
                created_at_millis: 1,
                updated_at_millis: 1,
            })
        }

        async fn list(
            &self,
        ) -> Result<Vec<octog::contracts::ports::TaskRecord>, octog::contracts::errors::StorageError>
        {
            Ok(Vec::new())
        }
    }

    let manager = TaskManager::new(Arc::new(FailingRepository));
    manager
        .create(TaskId::new("task"), 1)
        .await
        .expect("create task");
    assert!(matches!(
        manager.cancel(&TaskId::new("task"), 2).await,
        Err(TaskError::Storage(storage)) if matches!(storage, octog::contracts::errors::StorageError::Unavailable { .. })
    ));
}
