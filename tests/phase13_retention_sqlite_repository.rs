// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 13 SQLite repository adapter acceptance tests (spec section 17.13).

use octog::adapters::storage::sqlite::open;
use octog::adapters::storage::sqlite::retention_orchestration::SqliteRetentionOrchestrationRepository;
use octog::contracts::errors::StorageError;
use octog::contracts::models::{RetentionExecutionAttemptId, RetentionExecutionOutcome};
use octog::contracts::ports::{
    RetentionExecutionResultInput, RetentionOrchestrationOutcomeRepository,
    RetentionOrchestrationRepository, RetentionOrchestrationRequest,
    RetentionOrchestrationReservationDecision, RetentionOrchestrationState,
    RetentionOrchestrationSubmissionDecision,
};
use std::sync::Arc;
use tempfile::TempDir;

async fn test_pool(path: &std::path::Path) -> sqlx::SqlitePool {
    open(path).await.expect("open test SQLite")
}

async fn repository() -> (SqliteRetentionOrchestrationRepository, TempDir) {
    let temp = TempDir::new().expect("temporary directory");
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open SQLite");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("run migrations");
    (SqliteRetentionOrchestrationRepository::new(pool), temp)
}

async fn repository_at(path: &std::path::Path) -> SqliteRetentionOrchestrationRepository {
    let pool = open(path).await.expect("open SQLite");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("run migrations");
    SqliteRetentionOrchestrationRepository::new(pool)
}

fn request() -> RetentionOrchestrationRequest {
    RetentionOrchestrationRequest {
        attempt_id: RetentionExecutionAttemptId::new("attempt"),
        sanitized_plan: "HostHeldPayloadReferences".to_owned(),
        target_selection_digest: "target-digest".to_owned(),
    }
}

fn input(outcome: RetentionExecutionOutcome) -> RetentionExecutionResultInput {
    RetentionExecutionResultInput {
        attempt_id: RetentionExecutionAttemptId::new("attempt"),
        sanitized_plan: "HostHeldPayloadReferences".to_owned(),
        target_selection_digest: "target-digest".to_owned(),
        completed_at_millis: 42,
        outcome: Some(outcome),
        failure_reason: (outcome == RetentionExecutionOutcome::Failed)
            .then(|| "sanitized-failure-evidence".to_owned()),
    }
}

#[tokio::test]
async fn reserve_is_idempotent_for_the_same_binding() {
    let (repository, _temp) = repository().await;

    assert_eq!(
        repository.reserve(request()).await.expect("first reserve"),
        RetentionOrchestrationReservationDecision::Granted
    );
    assert_eq!(
        repository.reserve(request()).await.expect("repeat reserve"),
        RetentionOrchestrationReservationDecision::Existing {
            state: RetentionOrchestrationState::Reserved
        }
    );
}

#[tokio::test]
async fn reserve_rejects_a_different_binding() {
    let (repository, _temp) = repository().await;
    repository.reserve(request()).await.expect("reserve");
    let mut conflicting = request();
    conflicting.target_selection_digest = "other-digest".to_owned();

    assert_eq!(
        repository.reserve(conflicting).await.expect_err("conflict"),
        StorageError::RetentionBindingConflict
    );
}

#[tokio::test]
async fn submit_records_the_first_outcome_once() {
    let (repository, _temp) = repository().await;
    repository.reserve(request()).await.expect("reserve");

    assert_eq!(
        repository
            .submit(input(RetentionExecutionOutcome::Succeeded))
            .await
            .expect("submit"),
        RetentionOrchestrationSubmissionDecision::Recorded
    );
    assert_eq!(
        repository
            .submit(input(RetentionExecutionOutcome::Failed))
            .await
            .expect("duplicate submit"),
        RetentionOrchestrationSubmissionDecision::AlreadyCompleted {
            outcome: RetentionExecutionOutcome::Succeeded
        }
    );
}

#[tokio::test]
async fn unknown_outcome_is_persisted_as_unknown() {
    let (repository, _temp) = repository().await;
    repository.reserve(request()).await.expect("reserve");
    repository
        .submit(input(RetentionExecutionOutcome::Unknown))
        .await
        .expect("submit Unknown");

    let status = repository
        .status(&RetentionExecutionAttemptId::new("attempt"))
        .await
        .expect("status");

    assert_eq!(
        status.map(|status| (status.state, status.outcome)),
        Some((
            RetentionOrchestrationState::Unknown,
            Some(RetentionExecutionOutcome::Unknown)
        ))
    );
}

#[tokio::test]
async fn concurrent_first_reserve_has_exactly_one_winner() {
    let temp = TempDir::new().expect("temporary directory");
    let path = temp.path().join("octog.db");
    let repository = repository_at(&path).await;
    let repository = Arc::new(repository);
    let first = repository.clone();
    let second = repository.clone();
    let pool = test_pool(&path).await;

    let (first, second) = tokio::join!(first.reserve(request()), second.reserve(request()));

    let first = first.expect("first reserve");
    let second = second.expect("second reserve");
    assert_eq!(
        vec![first, second]
            .into_iter()
            .filter(|decision| *decision == RetentionOrchestrationReservationDecision::Granted)
            .count(),
        1
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM retention_orchestration_attempts WHERE attempt_id = 'attempt'",
    )
    .fetch_one(&pool)
    .await
    .expect("count attempts");
    assert_eq!(count, 1);
}

#[tokio::test]
async fn reserved_state_and_unknown_outcome_survive_pool_reopen() {
    let temp = TempDir::new().expect("temporary directory");
    let path = temp.path().join("octog.db");
    let repository = repository_at(&path).await;
    repository.reserve(request()).await.expect("reserve");
    repository
        .submit(input(RetentionExecutionOutcome::Unknown))
        .await
        .expect("submit Unknown");
    drop(repository);

    let reopened = repository_at(&path).await;
    let status = reopened
        .status(&RetentionExecutionAttemptId::new("attempt"))
        .await
        .expect("read persisted status");

    assert_eq!(
        status.map(|status| (status.state, status.outcome)),
        Some((
            RetentionOrchestrationState::Unknown,
            Some(RetentionExecutionOutcome::Unknown)
        ))
    );
}

#[tokio::test]
async fn status_query_does_not_write_to_the_database() {
    let temp = TempDir::new().expect("temporary directory");
    let path = temp.path().join("octog.db");
    let repository = repository_at(&path).await;
    let pool = test_pool(&path).await;
    repository.reserve(request()).await.expect("reserve");
    let before: (String, String, String, Option<String>) = sqlx::query_as(
        "SELECT sanitized_plan, target_selection_digest, reserved_state, outcome
         FROM retention_orchestration_attempts AS attempts
         LEFT JOIN retention_orchestration_outcomes AS outcomes
           ON outcomes.attempt_id = attempts.attempt_id
         WHERE attempts.attempt_id = 'attempt'",
    )
    .fetch_one(&pool)
    .await
    .expect("data version before");

    for _ in 0..3 {
        repository
            .status(&RetentionExecutionAttemptId::new("attempt"))
            .await
            .expect("read status");
    }

    let after: (String, String, String, Option<String>) = sqlx::query_as(
        "SELECT sanitized_plan, target_selection_digest, reserved_state, outcome
         FROM retention_orchestration_attempts AS attempts
         LEFT JOIN retention_orchestration_outcomes AS outcomes
           ON outcomes.attempt_id = attempts.attempt_id
         WHERE attempts.attempt_id = 'attempt'",
    )
    .fetch_one(&pool)
    .await
    .expect("row after reads");
    let outcome_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM retention_orchestration_outcomes WHERE attempt_id = 'attempt'",
    )
    .fetch_one(&pool)
    .await
    .expect("outcome count after reads");
    assert_eq!(outcome_count, 0);
    assert_eq!(before, after);
}
