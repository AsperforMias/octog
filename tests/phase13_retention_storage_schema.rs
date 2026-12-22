// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 13 storage schema acceptance tests (spec section 17.13).

use sqlx::sqlite::SqlitePoolOptions;
use tempfile::TempDir;

async fn pool() -> (sqlx::SqlitePool, TempDir) {
    let temp = TempDir::new().expect("create temporary directory");
    let path = temp.path().join("octog.db");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .expect("open SQLite pool");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("run SQLite migrations");
    (pool, temp)
}

#[tokio::test]
async fn migration_creates_retention_orchestration_schema() {
    let (pool, _temp) = pool().await;

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE ? ORDER BY name",
    )
    .bind("retention_orchestration_%")
    .fetch_all(&pool)
    .await
    .expect("find tables");

    assert_eq!(
        tables,
        vec![
            "retention_orchestration_attempts".to_owned(),
            "retention_orchestration_outcomes".to_owned()
        ]
    );
}

#[tokio::test]
async fn duplicate_attempt_is_rejected_by_the_primary_key() {
    let (pool, _temp) = pool().await;
    insert_attempt(&pool, "attempt", "plan", "digest", "Reserved")
        .await
        .expect("insert first attempt");
    let error = insert_attempt(&pool, "attempt", "plan", "digest", "Reserved")
        .await
        .expect_err("duplicate attempt must fail");

    assert!(
        error
            .to_string()
            .contains("UNIQUE constraint failed: retention_orchestration_attempts.attempt_id")
    );
}

#[tokio::test]
async fn first_outcome_row_is_unique_per_attempt() {
    let (pool, _temp) = pool().await;
    insert_attempt(&pool, "attempt", "plan", "digest", "Reserved")
        .await
        .expect("insert attempt");
    insert_outcome(&pool, "attempt", "Succeeded", None, 1)
        .await
        .expect("insert first outcome");
    let error = insert_outcome(&pool, "attempt", "Failed", Some("second"), 2)
        .await
        .expect_err("duplicate outcome must fail");

    assert!(
        error
            .to_string()
            .contains("UNIQUE constraint failed: retention_orchestration_outcomes.attempt_id")
    );
}

#[tokio::test]
async fn migration_is_idempotent_with_retention_rows() {
    let (pool, _temp) = pool().await;
    insert_attempt(&pool, "attempt", "plan", "digest", "Reserved")
        .await
        .expect("seed retention row");
    insert_outcome(&pool, "attempt", "Unknown", None, 2)
        .await
        .expect("seed first outcome");

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("run migrations again");
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM retention_orchestration_attempts WHERE attempt_id = ?",
    )
    .bind("attempt")
    .fetch_one(&pool)
    .await
    .expect("count retention rows");

    assert_eq!(count, 1);
}

async fn insert_attempt(
    pool: &sqlx::SqlitePool,
    attempt_id: &str,
    sanitized_plan: &str,
    target_selection_digest: &str,
    reserved_state: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retention_orchestration_attempts
         (attempt_id, sanitized_plan, target_selection_digest, reserved_state)
         VALUES (?, ?, ?, ?)",
    )
    .bind(attempt_id)
    .bind(sanitized_plan)
    .bind(target_selection_digest)
    .bind(reserved_state)
    .execute(pool)
    .await?;
    Ok(())
}

async fn insert_outcome(
    pool: &sqlx::SqlitePool,
    attempt_id: &str,
    outcome: &str,
    failure_reason: Option<&str>,
    completed_at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retention_orchestration_outcomes
         (attempt_id, outcome, failure_reason, completed_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(attempt_id)
    .bind(outcome)
    .bind(failure_reason)
    .bind(completed_at)
    .execute(pool)
    .await?;
    Ok(())
}
