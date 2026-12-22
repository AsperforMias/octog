// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 16 trusted-host audit projection acceptance tests (spec section 17.16).

use octog::adapters::storage::sqlite::open;
use octog::adapters::storage::sqlite::retention_orchestration::SqliteRetentionOrchestrationRepository;
use octog::contracts::errors::StorageError;
use octog::contracts::models::{RetentionExecutionAttemptId, RetentionExecutionOutcome};
use octog::contracts::ports::{
    RETENTION_AUDIT_MAX_PAGE_SIZE, RetentionAuditCursor, RetentionAuditPage,
    RetentionAuditPageQuery, RetentionAuditRecord, RetentionExecutionResultInput,
    RetentionOrchestrationOutcomeRepository, RetentionOrchestrationRepository,
    RetentionOrchestrationRequest, RetentionOrchestrationState, RetentionOrchestrationStatus,
    RetentionOrchestrationSubmissionDecision,
};
use octog::runtime::retention_orchestration_api::TrustedHostAuthorization;
use octog::runtime::retention_orchestration_audit::{
    RETENTION_AUDIT_SCHEMA_VERSION, RetentionAuditProjection, retention_audit_cursor_token,
    retention_audit_digest,
};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

struct RecordingAuditRepository {
    audit_calls: Mutex<Vec<RetentionAuditPageQuery>>,
    submissions: Mutex<Vec<RetentionExecutionResultInput>>,
    output: Option<RetentionAuditPage>,
}

impl Default for RecordingAuditRepository {
    fn default() -> Self {
        Self {
            audit_calls: Mutex::new(Vec::new()),
            submissions: Mutex::new(Vec::new()),
            output: None,
        }
    }
}

#[async_trait::async_trait]
impl RetentionOrchestrationOutcomeRepository for RecordingAuditRepository {
    async fn submit(
        &self,
        outcome: RetentionExecutionResultInput,
    ) -> Result<RetentionOrchestrationSubmissionDecision, StorageError> {
        self.submissions.lock().expect("submit lock").push(outcome);
        Ok(RetentionOrchestrationSubmissionDecision::AlreadyCompleted {
            outcome: RetentionExecutionOutcome::Unknown,
        })
    }

    async fn status(
        &self,
        _attempt_id: &RetentionExecutionAttemptId,
    ) -> Result<Option<RetentionOrchestrationStatus>, StorageError> {
        Ok(None)
    }

    async fn audit_page(
        &self,
        query: RetentionAuditPageQuery,
    ) -> Result<RetentionAuditPage, StorageError> {
        self.audit_calls.lock().expect("audit lock").push(query);
        Ok(self
            .output
            .as_ref()
            .expect("audit output is configured")
            .clone())
    }
}

fn record(attempt_id: &str) -> RetentionAuditRecord {
    RetentionAuditRecord {
        attempt_id: RetentionExecutionAttemptId::new(attempt_id),
        sanitized_plan_digest: retention_audit_digest("HostHeldPayloadReferences"),
        target_selection_digest: retention_audit_digest("target-selection-binding"),
        reservation_decision: RetentionOrchestrationState::Unknown,
        outcome: Some(RetentionExecutionOutcome::Unknown),
        completed_at_millis: Some(42),
        schema_version: RETENTION_AUDIT_SCHEMA_VERSION,
    }
}

fn projection(
    repository: RecordingAuditRepository,
) -> (RetentionAuditProjection, Arc<RecordingAuditRepository>) {
    let repository = Arc::new(repository);
    (
        RetentionAuditProjection::new(repository.clone()),
        repository,
    )
}

async fn sqlite_repository(path: &std::path::Path) -> SqliteRetentionOrchestrationRepository {
    let pool = open(path).await.expect("open SQLite");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("run migrations");
    SqliteRetentionOrchestrationRepository::new(pool)
}

fn request(attempt_id: &str) -> RetentionOrchestrationRequest {
    RetentionOrchestrationRequest {
        attempt_id: RetentionExecutionAttemptId::new(attempt_id),
        sanitized_plan: "HostHeldPayloadReferences".to_owned(),
        target_selection_digest: "target-selection-binding".to_owned(),
    }
}

fn unknown_result(attempt_id: &str) -> RetentionExecutionResultInput {
    RetentionExecutionResultInput {
        attempt_id: RetentionExecutionAttemptId::new(attempt_id),
        sanitized_plan: "HostHeldPayloadReferences".to_owned(),
        target_selection_digest: "target-selection-binding".to_owned(),
        completed_at_millis: 42,
        outcome: Some(RetentionExecutionOutcome::Unknown),
        failure_reason: None,
    }
}

#[tokio::test]
async fn invalid_pagination_does_not_reach_the_repository() {
    let (projection, repository) = projection(RecordingAuditRepository::default());

    let zero = projection
        .page(
            &TrustedHostAuthorization::authorized(),
            RetentionAuditPageQuery {
                cursor: None,
                page_size: 0,
            },
        )
        .await
        .expect_err("zero page size");
    let oversized = projection
        .page(
            &TrustedHostAuthorization::authorized(),
            RetentionAuditPageQuery {
                cursor: None,
                page_size: RETENTION_AUDIT_MAX_PAGE_SIZE + 1,
            },
        )
        .await
        .expect_err("oversized page size");

    assert_eq!(
        zero.to_string(),
        "operation precondition failed: retention audit page_size is out of range"
    );
    assert_eq!(
        oversized.to_string(),
        "operation precondition failed: retention audit page_size is out of range"
    );
    assert!(
        repository
            .audit_calls
            .lock()
            .expect("audit lock")
            .is_empty()
    );
}

#[tokio::test]
async fn authorized_projection_is_read_only_and_schema_checked() {
    let (projection, repository) = projection(RecordingAuditRepository {
        output: Some(RetentionAuditPage {
            records: vec![record("attempt")],
            next_page: Some(RetentionAuditCursor {
                token: retention_audit_cursor_token("attempt"),
            }),
        }),
        ..RecordingAuditRepository::default()
    });

    let page = projection
        .page(
            &TrustedHostAuthorization::authorized(),
            RetentionAuditPageQuery {
                cursor: None,
                page_size: 1,
            },
        )
        .await
        .expect("authorized audit page");

    assert_eq!(page.records, vec![record("attempt")]);
    assert_eq!(
        page.next_page,
        Some(RetentionAuditCursor {
            token: retention_audit_cursor_token("attempt")
        })
    );
    assert!(
        repository
            .submissions
            .lock()
            .expect("submit lock")
            .is_empty()
    );
}

#[tokio::test]
async fn repository_records_are_sanitized_and_schema_versioned() {
    let temp = TempDir::new().expect("temporary directory");
    let path = temp.path().join("octog.db");
    let repository = sqlite_repository(&path).await;
    repository
        .reserve(request("attempt"))
        .await
        .expect("reserve");
    repository
        .submit(unknown_result("attempt"))
        .await
        .expect("submit Unknown");
    let pool = open(&path).await.expect("open verification pool");

    let page = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: None,
            page_size: 10,
        })
        .await
        .expect("audit page");

    let record = page.records.first().expect("audit record");
    assert_eq!(record.attempt_id.as_str(), "attempt");
    assert_eq!(
        record.sanitized_plan_digest,
        retention_audit_digest("HostHeldPayloadReferences")
    );
    assert_eq!(
        record.target_selection_digest,
        retention_audit_digest("target-selection-binding")
    );
    assert_eq!(
        record.reservation_decision,
        RetentionOrchestrationState::Unknown
    );
    assert_eq!(record.outcome, Some(RetentionExecutionOutcome::Unknown));
    assert_eq!(record.completed_at_millis, Some(42));
    assert_eq!(record.schema_version, RETENTION_AUDIT_SCHEMA_VERSION);
    assert_ne!(record.sanitized_plan_digest, "HostHeldPayloadReferences");
    assert_ne!(record.target_selection_digest, "target-selection-binding");
    assert!(
        page.next_page
            .as_ref()
            .is_none_or(|cursor| cursor.token == retention_audit_cursor_token("attempt"))
    );
    let row: (String, String, Option<String>) = sqlx::query_as(
        "SELECT sanitized_plan, target_selection_digest, failure_reason
         FROM retention_orchestration_attempts
         LEFT JOIN retention_orchestration_outcomes
           ON retention_orchestration_outcomes.attempt_id =
              retention_orchestration_attempts.attempt_id
         WHERE retention_orchestration_attempts.attempt_id = 'attempt'",
    )
    .fetch_one(&pool)
    .await
    .expect("verify persisted facts");
    assert_eq!(
        row,
        (
            "HostHeldPayloadReferences".to_owned(),
            "target-selection-binding".to_owned(),
            None
        )
    );
}

#[tokio::test]
async fn pagination_is_stable_and_cursors_are_opaque() {
    let temp = TempDir::new().expect("temporary directory");
    let path = temp.path().join("octog.db");
    let repository = sqlite_repository(&path).await;
    for attempt_id in ["attempt-2", "attempt-1", "attempt-3"] {
        repository
            .reserve(request(attempt_id))
            .await
            .expect("reserve");
    }

    let first = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: None,
            page_size: 2,
        })
        .await
        .expect("first audit page");
    assert_eq!(
        first
            .records
            .iter()
            .map(|record| record.attempt_id.as_str())
            .collect::<Vec<_>>(),
        ["attempt-1", "attempt-2"]
    );
    let cursor = first.next_page.expect("next page cursor");
    let first_cursor_token = cursor.token.clone();
    assert_ne!(cursor.token, "attempt-2");
    assert_eq!(cursor.token, retention_audit_cursor_token("attempt-2"));

    let second = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: Some(cursor),
            page_size: 2,
        })
        .await
        .expect("second audit page");
    assert_eq!(
        second
            .records
            .iter()
            .map(|record| record.attempt_id.as_str())
            .collect::<Vec<_>>(),
        ["attempt-3"]
    );
    assert!(second.next_page.is_none());
    let stale_cursor = RetentionAuditCursor {
        token: first_cursor_token,
    };

    let invalid = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: Some(RetentionAuditCursor {
                token: "readable-target-path".to_owned(),
            }),
            page_size: 2,
        })
        .await
        .expect_err("invalid cursor");
    assert_eq!(
        invalid.to_string(),
        "operation precondition failed: retention audit cursor token is invalid"
    );

    let unknown = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: Some(RetentionAuditCursor {
                token: retention_audit_cursor_token("missing-attempt"),
            }),
            page_size: 2,
        })
        .await
        .expect_err("unknown cursor");
    assert_eq!(
        unknown.to_string(),
        "operation precondition failed: retention audit cursor token does not match an ordering key"
    );

    let stale = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: Some(stale_cursor),
            page_size: 1,
        })
        .await
        .expect("stale cursor is bounded by the first page");
    assert_eq!(
        stale
            .records
            .iter()
            .map(|record| record.attempt_id.as_str())
            .collect::<Vec<_>>(),
        ["attempt-3"]
    );
}

#[tokio::test]
async fn cursors_resolve_across_many_page_windows() {
    let temp = TempDir::new().expect("temporary directory");
    let repository = sqlite_repository(&temp.path().join("octog.db")).await;
    for attempt_id in ["a1", "a2", "a3", "a4", "a5", "a6"] {
        repository
            .reserve(request(attempt_id))
            .await
            .expect("reserve");
    }

    let mut cursor = None;
    for expected in [["a1", "a2"], ["a3", "a4"], ["a5", "a6"]] {
        let page = repository
            .audit_page(RetentionAuditPageQuery {
                cursor,
                page_size: 2,
            })
            .await
            .expect("audit page");
        assert_eq!(
            page.records
                .iter()
                .map(|record| record.attempt_id.as_str().to_owned())
                .collect::<Vec<_>>(),
            expected
        );
        cursor = page.next_page;
    }
    assert!(cursor.is_none());
}

#[tokio::test]
async fn existing_database_is_migrated_to_stored_cursor_tokens() {
    let temp = TempDir::new().expect("temporary directory");
    let path = temp.path().join("octog.db");
    let pool = open(&path).await.expect("open initial pool");
    let phase13_migrations = sqlx::migrate!("./migrations");
    let phase13_migrations = sqlx::migrate::Migrator {
        migrations: phase13_migrations
            .migrations
            .iter()
            .filter(|migration| migration.version < 8)
            .cloned()
            .collect(),
        ..phase13_migrations
    };
    phase13_migrations
        .run(&pool)
        .await
        .expect("run Phase 13 migrations");
    sqlx::query(
        "INSERT INTO retention_orchestration_attempts
         (attempt_id, sanitized_plan, target_selection_digest, reserved_state)
         VALUES ('m-legacy-attempt', 'HostHeldPayloadReferences',
                 'target-selection-binding', 'Completed')",
    )
    .execute(&pool)
    .await
    .expect("seed legacy row");

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("apply cursor migration");
    let stored_token: Option<String> = sqlx::query_scalar(
        "SELECT retention_audit_cursor_token
         FROM retention_orchestration_attempts WHERE attempt_id = ?",
    )
    .bind("m-legacy-attempt")
    .fetch_one(&pool)
    .await
    .expect("read stored cursor token");

    assert_eq!(stored_token.as_deref(), None);

    let repository = SqliteRetentionOrchestrationRepository::new(pool);
    for attempt_id in ["a-new-attempt", "z-new-attempt"] {
        repository
            .reserve(request(attempt_id))
            .await
            .expect("reserve a row with a stored token");
    }
    let page = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: None,
            page_size: 2,
        })
        .await
        .expect("first audit page");
    assert_eq!(page.records[1].attempt_id.as_str(), "m-legacy-attempt");
    let legacy_cursor = page.next_page.expect("cursor pointing at the legacy row");
    assert_eq!(
        legacy_cursor.token,
        retention_audit_cursor_token("m-legacy-attempt")
    );

    let second = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: Some(legacy_cursor),
            page_size: 1,
        })
        .await
        .expect("second audit page");
    assert_eq!(second.records[0].attempt_id.as_str(), "z-new-attempt");
    assert!(second.next_page.is_none());

    let unmatched = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: Some(RetentionAuditCursor {
                token: retention_audit_cursor_token("missing-attempt"),
            }),
            page_size: 1,
        })
        .await
        .expect_err("unmatched token must not resolve to a legacy row");
    assert_eq!(
        unmatched.to_string(),
        "operation precondition failed: retention audit cursor token does not match an ordering key"
    );
}

#[tokio::test]
async fn single_page_cursors_cross_the_second_page_boundary() {
    let temp = TempDir::new().expect("temporary directory");
    let repository = sqlite_repository(&temp.path().join("octog.db")).await;
    for attempt_id in ["a1", "a2", "a3", "a4", "a5"] {
        repository
            .reserve(request(attempt_id))
            .await
            .expect("reserve");
    }

    let mut cursor = None;
    for expected in ["a1", "a2", "a3", "a4", "a5"] {
        let page = repository
            .audit_page(RetentionAuditPageQuery {
                cursor,
                page_size: 1,
            })
            .await
            .expect("audit page");
        assert_eq!(
            page.records
                .iter()
                .map(|record| record.attempt_id.as_str().to_owned())
                .collect::<Vec<_>>(),
            [expected]
        );
        cursor = page.next_page;
    }
    assert!(cursor.is_none());
}

#[tokio::test]
async fn negative_completion_time_fails_closed() {
    let temp = TempDir::new().expect("temporary directory");
    let path = temp.path().join("octog.db");
    let repository = sqlite_repository(&path).await;
    let pool = open(&path).await.expect("open verification pool");
    sqlx::query(
        "INSERT INTO retention_orchestration_attempts
         (attempt_id, sanitized_plan, target_selection_digest,
          retention_audit_cursor_token, reserved_state)
         VALUES ('attempt', 'HostHeldPayloadReferences',
                 'target-selection-binding',
                 '9f2e5ac37f0e02fa4a25df1d94d58c4b018e69c2',
                 'Reserved')",
    )
    .execute(&pool)
    .await
    .expect("insert attempt");
    sqlx::query(
        "INSERT INTO retention_orchestration_outcomes
         (attempt_id, outcome, failure_reason, completed_at)
         VALUES ('attempt', 'Unknown', NULL, -1)",
    )
    .execute(&pool)
    .await
    .expect("insert corrupt outcome");

    let error = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: None,
            page_size: 10,
        })
        .await
        .expect_err("negative completion time");
    assert_eq!(
        error.to_string(),
        "storage corruption: retention audit completion time is negative"
    );
}

#[tokio::test]
async fn unknown_projection_survives_restart_and_stays_read_only() {
    let temp = TempDir::new().expect("temporary directory");
    let path = temp.path().join("octog.db");
    let repository = sqlite_repository(&path).await;
    repository
        .reserve(request("attempt"))
        .await
        .expect("reserve");
    repository
        .submit(unknown_result("attempt"))
        .await
        .expect("submit Unknown");
    let before = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: None,
            page_size: 10,
        })
        .await
        .expect("audit before reopen");
    drop(repository);

    let repository = sqlite_repository(&path).await;
    let after = repository
        .audit_page(RetentionAuditPageQuery {
            cursor: None,
            page_size: 10,
        })
        .await
        .expect("audit after reopen");

    assert_eq!(before, after);
    assert_eq!(
        after.records.first().expect("record").outcome,
        Some(RetentionExecutionOutcome::Unknown)
    );
}
