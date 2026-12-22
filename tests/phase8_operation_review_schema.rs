// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 8 operation-review migration acceptance tests (spec §11.4, §17.8).

use std::borrow::Cow;

use sqlx::migrate::{Migration, Migrator};
use sqlx::sqlite::SqlitePool;

use octog::adapters::storage::sqlite::open;
use octog::contracts::models::{
    OperationReviewEvidenceType, OperationReviewOutcome, OperationReviewStatus,
};
use tempfile::TempDir;

async fn pool() -> (SqlitePool, TempDir) {
    let temp = TempDir::new().expect("create temporary directory");
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open SQLite pool");
    (pool, temp)
}

fn migrator_through_phase(version: i64) -> Migrator {
    let all = sqlx::migrate!("./migrations");
    let migrations = all
        .migrations
        .iter()
        .filter(|migration| migration.version <= version)
        .cloned()
        .collect::<Vec<Migration>>();
    Migrator {
        migrations: Cow::Owned(migrations),
        ..Migrator::DEFAULT
    }
}

async fn run(migrator: &Migrator, pool: &SqlitePool) {
    migrator.run(pool).await.expect("run migrations");
}

async fn seed_phase7_unknown_operation(pool: &SqlitePool) {
    sqlx::query("INSERT INTO sessions (id, created_at) VALUES ('session', 1)")
        .execute(pool)
        .await
        .expect("seed session");
    sqlx::query(
        "INSERT INTO tasks (id, status, updated_at) VALUES ('task', 'needs_human_check', 1)",
    )
    .execute(pool)
    .await
    .expect("seed task");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at) \
         VALUES ('attempt', 'task', 'session', 'initial', 1)",
    )
    .execute(pool)
    .await
    .expect("seed attempt");
    sqlx::query(
        "INSERT INTO operations \
         (id, task_id, attempt_id, status, args_hash, tool_name, created_at) \
         VALUES ('operation', 'task', 'attempt', 'Unknown', 'args-hash', 'tool', 1)",
    )
    .execute(pool)
    .await
    .expect("seed operation");
}

#[tokio::test]
async fn empty_database_creates_an_append_only_review_schema() {
    let (pool, _temp) = pool().await;
    run(&sqlx::migrate!("./migrations"), &pool).await;
    seed_phase7_unknown_operation(&pool).await;

    sqlx::query(
        "INSERT INTO operation_reviews \
         (review_id, operation_id, reviewer, reviewed_at, review_outcome, evidence_type, evidence_ref) \
         VALUES ('review', 'operation', 'operator', 2, 'ConfirmedSuccess', \
                 'ReadOnlyExternalQuery', 'external:query:1')",
    )
    .execute(&pool)
    .await
    .expect("insert one review");

    let duplicate = sqlx::query(
        "INSERT INTO operation_reviews \
         (review_id, operation_id, reviewer, reviewed_at, review_outcome, evidence_type, evidence_ref) \
         VALUES ('other-review', 'operation', 'operator', 3, 'ManuallyClosed', \
                 'HumanVoucher', 'voucher:1')",
    )
    .execute(&pool)
    .await
    .expect_err("second review for one operation must fail");
    assert!(duplicate.as_database_error().is_some());

    let status = sqlx::query_scalar::<_, String>(
        "SELECT review_status FROM operations WHERE id = 'operation'",
    )
    .fetch_one(&pool)
    .await
    .expect("load review status");
    assert_eq!(status, OperationReviewStatus::Unreviewed.as_str());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM operation_reviews")
            .fetch_one(&pool)
            .await
            .expect("count reviews"),
        1
    );
}

#[tokio::test]
async fn phase7_data_is_preserved_and_reviewed_as_unreviewed() {
    let (pool, _temp) = pool().await;
    let phase7 = migrator_through_phase(5);
    run(&phase7, &pool).await;
    seed_phase7_unknown_operation(&pool).await;
    let phase8 = sqlx::migrate!("./migrations");

    run(&phase8, &pool).await;
    let applied_again = phase8.run(&pool).await;
    assert!(applied_again.is_ok(), "repeat migration must be idempotent");

    let (task_status, operation_status, review_status) =
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT t.status, o.status, o.review_status \
         FROM tasks t JOIN operations o ON o.task_id = t.id \
         WHERE t.id = 'task' AND o.id = 'operation'",
        )
        .fetch_one(&pool)
        .await
        .expect("load pre-existing ledger row");
    assert_eq!(task_status, "needs_human_check");
    assert_eq!(operation_status, "Unknown");
    assert_eq!(review_status, OperationReviewStatus::Unreviewed.as_str());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM operation_reviews")
            .fetch_one(&pool)
            .await
            .expect("count reviews"),
        0
    );
}

#[test]
fn contract_enums_round_trip_the_database_vocabulary() {
    for status in OperationReviewStatus::ALL {
        assert_eq!(OperationReviewStatus::parse(status.as_str()), Some(status));
    }
    for outcome in OperationReviewOutcome::ALL {
        assert_eq!(
            OperationReviewOutcome::parse(outcome.as_str()),
            Some(outcome)
        );
    }
    for evidence_type in OperationReviewEvidenceType::ALL {
        assert_eq!(
            OperationReviewEvidenceType::parse(evidence_type.as_str()),
            Some(evidence_type)
        );
    }
}
