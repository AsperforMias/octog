// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 10 retention erasure planner acceptance tests (spec §17.10).

use sqlx::sqlite::SqlitePool;

use octog::adapters::storage::sqlite::open;
use octog::adapters::storage::sqlite::operation_reviews::SqliteOperationReviewRepository;
use octog::contracts::errors::OperationRetentionError;
use octog::contracts::models::{
    OperationId, OperationRetentionAction, OperationRetentionWindowOrigin,
    OperationReviewEvidenceType, OperationReviewId, OperationReviewOutcome, TaskId,
};
use octog::contracts::ports::{
    OperationRetentionPolicyInput, OperationReviewRepository, OperationReviewRequest,
};
use octog::runtime::operation_retention_host::{
    OperationRetentionHostError, OperationRetentionHostService,
};
use tempfile::TempDir;

fn valid_input() -> OperationRetentionPolicyInput {
    OperationRetentionPolicyInput {
        retention_duration_millis: 1_000,
        window_origin: OperationRetentionWindowOrigin::PersistedReviewTime {
            timestamp_millis: 42,
        },
        action: Some(OperationRetentionAction::EraseReferencedPayloads),
    }
}

async fn reviewed_database() -> (
    SqlitePool,
    SqliteOperationReviewRepository,
    OperationRetentionHostService,
    TempDir,
) {
    let temp = TempDir::new().expect("create temporary directory");
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open SQLite pool");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("run SQLite migrations");

    sqlx::query("INSERT INTO sessions (id, created_at) VALUES ('session', 1)")
        .execute(&pool)
        .await
        .expect("seed session");
    sqlx::query(
        "INSERT INTO tasks (id, status, updated_at, created_at) \
         VALUES ('task', 'needs_human_check', 1, 1)",
    )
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
    sqlx::query(
        "INSERT INTO operations \
         (id, task_id, attempt_id, status, review_status, args_hash, tool_name, result, created_at) \
         VALUES ('operation', 'task', 'attempt', 'Unknown', 'Unreviewed', 'args-hash', \
                 'tool', 'uncertain', 1)",
    )
    .execute(&pool)
    .await
    .expect("seed operation");

    let repository = SqliteOperationReviewRepository::new(pool.clone());
    repository
        .submit(OperationReviewRequest {
            review_id: OperationReviewId::new("review"),
            operation_id: OperationId::new("operation"),
            task_id: TaskId::new("task"),
            reviewer: "sanitized-reviewer".to_string(),
            reviewed_at_millis: 2,
            outcome: OperationReviewOutcome::ConfirmedSuccess,
            evidence_type: OperationReviewEvidenceType::ReadOnlyExternalQuery,
            evidence_ref: "evidence-digest-1".to_string(),
        })
        .await
        .expect("seed reviewed operation");

    (pool, repository, OperationRetentionHostService::new(), temp)
}

async fn stored_state(pool: &SqlitePool) -> (String, String, String, String, String, String, i64) {
    sqlx::query_as(
        "SELECT t.status, o.status, o.review_status, r.reviewer, r.review_outcome, \
                r.evidence_type, r.reviewed_at \
         FROM tasks t \
         JOIN operations o ON o.task_id = t.id \
         JOIN operation_reviews r ON r.operation_id = o.id \
         WHERE t.id = 'task' AND o.id = 'operation'",
    )
    .fetch_one(pool)
    .await
    .expect("load authoritative facts")
}

async fn facts_snapshot(pool: &SqlitePool) -> (i64, i64, i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT \
           (SELECT COUNT(*) FROM tasks), \
           (SELECT COUNT(*) FROM task_events), \
           (SELECT COUNT(*) FROM operations), \
           (SELECT COUNT(*) FROM operation_reviews), \
           (SELECT COUNT(*) FROM outbox), \
           (SELECT COUNT(*) FROM sessions)",
    )
    .fetch_one(pool)
    .await
    .expect("count facts")
}

#[tokio::test]
async fn identical_policy_and_origin_produce_identical_plans() {
    let first = OperationRetentionHostService::plan(valid_input()).expect("first plan");
    let second = OperationRetentionHostService::plan(valid_input()).expect("second plan");

    assert_eq!(first, second);
    assert_eq!(
        first.target_category().as_str(),
        "ReviewedOperationReferencedPayloads"
    );
    assert_eq!(first.target_shape().as_str(), "HostHeldPayloadReferences");
}

#[test]
fn invalid_policy_never_creates_a_plan() {
    let mut invalid = valid_input();
    invalid.retention_duration_millis = 0;

    let error =
        OperationRetentionHostService::plan(invalid).expect_err("invalid policy must fail closed");

    assert!(matches!(
        error,
        OperationRetentionHostError::InvalidPolicy(OperationRetentionError::NonPositiveDuration)
    ));
}

#[test]
fn serialized_plan_has_only_sanitized_fields() {
    let inspection =
        serde_json::to_value(OperationRetentionHostService::plan(valid_input()).unwrap()).unwrap();

    assert_eq!(
        inspection,
        serde_json::json!({
            "target_category": "ReviewedOperationReferencedPayloads",
            "window_origin_kind": "PersistedReviewTime",
            "window_origin_millis": 42,
            "window_endpoint_millis": 1_042,
            "target_shape": "HostHeldPayloadReferences"
        })
    );
}

#[tokio::test]
async fn planning_failure_keeps_review_and_task_facts_unchanged() {
    let (pool, _repository, _service, _temp) = reviewed_database().await;
    let before = stored_state(&pool).await;
    let before_snapshot = facts_snapshot(&pool).await;
    let mut invalid = valid_input();
    invalid.retention_duration_millis = 0;

    let error =
        OperationRetentionHostService::plan(invalid).expect_err("invalid policy must fail closed");

    assert!(matches!(
        error,
        OperationRetentionHostError::InvalidPolicy(OperationRetentionError::NonPositiveDuration)
    ));
    assert_eq!(before, stored_state(&pool).await);
    assert_eq!(before_snapshot, facts_snapshot(&pool).await);
}

#[tokio::test]
async fn planning_performs_no_storage_mutation() {
    let (pool, _repository, _service, _temp) = reviewed_database().await;
    let before = facts_snapshot(&pool).await;

    let plan = OperationRetentionHostService::plan(valid_input()).expect("pure plan");

    assert_eq!(before, facts_snapshot(&pool).await);
    assert_eq!(plan.window_endpoint_millis(), 1_042);
}
