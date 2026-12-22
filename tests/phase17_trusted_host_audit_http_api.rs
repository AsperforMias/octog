// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 17 trusted-host audit HTTP transport acceptance tests.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use octog::contracts::errors::StorageError;
use octog::contracts::models::{RetentionExecutionAttemptId, RetentionExecutionOutcome};
use octog::contracts::ports::{
    RetentionAuditPage, RetentionAuditPageQuery, RetentionAuditRecord,
    RetentionExecutionResultInput, RetentionOrchestrationOutcomeRepository,
    RetentionOrchestrationRepository, RetentionOrchestrationRequest,
    RetentionOrchestrationReservationDecision, RetentionOrchestrationState,
    RetentionOrchestrationStatus, RetentionOrchestrationSubmissionDecision,
};
use octog::runtime::retention_orchestration_api::RetentionOrchestrationApi;
use octog::runtime::retention_orchestration_audit::{
    RETENTION_AUDIT_SCHEMA_VERSION, retention_audit_cursor_token, retention_audit_digest,
};
use octog::runtime::retention_orchestration_host::RetentionOrchestrationHostService;
use octog::runtime::retention_orchestration_http::{TrustedHostAuthorizationExtractor, router};
use serde_json::{Value, json};
use tower::ServiceExt;

struct NoopReservationRepository;

#[async_trait::async_trait]
impl RetentionOrchestrationRepository for NoopReservationRepository {
    async fn reserve(
        &self,
        _request: RetentionOrchestrationRequest,
    ) -> Result<RetentionOrchestrationReservationDecision, StorageError> {
        Ok(RetentionOrchestrationReservationDecision::Granted)
    }
}

struct RecordingAuditRepository {
    audit_calls: Mutex<Vec<RetentionAuditPageQuery>>,
    submissions: Mutex<Vec<RetentionExecutionResultInput>>,
    output: RetentionAuditPage,
    error: Mutex<Option<StorageError>>,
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
        if let Some(error) = self.error.lock().expect("error lock").take() {
            return Err(error);
        }
        Ok(self.output.clone())
    }
}

fn record(attempt_id: &str) -> RetentionAuditRecord {
    RetentionAuditRecord {
        attempt_id: RetentionExecutionAttemptId::new(attempt_id),
        sanitized_plan_digest: retention_audit_digest("HostHeldPayloadReferences"),
        target_selection_digest: retention_audit_digest("target-selection-binding"),
        reservation_decision: RetentionOrchestrationState::Reserved,
        outcome: Some(RetentionExecutionOutcome::Unknown),
        completed_at_millis: Some(42),
        schema_version: RETENTION_AUDIT_SCHEMA_VERSION,
    }
}

fn audit_page() -> RetentionAuditPage {
    RetentionAuditPage {
        records: vec![record("attempt")],
        next_page: Some(octog::contracts::ports::RetentionAuditCursor {
            token: retention_audit_cursor_token("attempt"),
        }),
    }
}

fn app(
    authorized: bool,
    repository: RecordingAuditRepository,
) -> (axum::Router, Arc<RecordingAuditRepository>) {
    let repository = Arc::new(repository);
    let service = RetentionOrchestrationHostService::new(
        Arc::new(NoopReservationRepository),
        repository.clone(),
    );
    (
        router(
            if authorized {
                TrustedHostAuthorizationExtractor::Authorized
            } else {
                TrustedHostAuthorizationExtractor::Unauthorized
            },
            RetentionOrchestrationApi::new(service),
        ),
        repository,
    )
}

async fn send(app: axum::Router, uri: &str) -> (StatusCode, Value) {
    let (status, _, body) = send_response(app, uri).await;
    (status, body)
}

async fn send_response(app: axum::Router, uri: &str) -> (StatusCode, String, Value) {
    let response = app
        .oneshot(
            Request::get(uri)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("dispatch request");
    let status = response.status();
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .map(|value| value.to_str().expect("content type").to_owned())
        .expect("response content type");
    let body = response
        .into_body()
        .collect()
        .await
        .expect("read response body")
        .to_bytes();
    (
        status,
        content_type,
        serde_json::from_slice(&body).expect("decode response body"),
    )
}

#[tokio::test]
async fn a01_unauthorized_audit_page_does_not_reach_the_projection() {
    let (app, repository) = app(
        false,
        RecordingAuditRepository {
            audit_calls: Mutex::new(Vec::new()),
            submissions: Mutex::new(Vec::new()),
            output: audit_page(),
            error: Mutex::new(None),
        },
    );

    let response = send(
        app,
        "/api/trusted-host/retention-orchestration/audit?page_size=1",
    )
    .await;

    assert_eq!(response.0, StatusCode::UNAUTHORIZED);
    assert_eq!(response.1, json!({"error": "unauthorized"}));
    assert!(
        repository
            .audit_calls
            .lock()
            .expect("audit lock")
            .is_empty()
    );
}

#[tokio::test]
async fn a02_authorized_audit_page_is_sanitized_and_read_only() {
    let (app, repository) = app(
        true,
        RecordingAuditRepository {
            audit_calls: Mutex::new(Vec::new()),
            submissions: Mutex::new(Vec::new()),
            output: audit_page(),
            error: Mutex::new(None),
        },
    );

    let response = send(
        app,
        "/api/trusted-host/retention-orchestration/audit?page_size=1",
    )
    .await;

    assert_eq!(response.0, StatusCode::OK);
    assert_eq!(
        response.1,
        json!({
            "records": [{
                "attempt_id": "attempt",
                "sanitized_plan_digest": retention_audit_digest("HostHeldPayloadReferences"),
                "target_selection_digest": retention_audit_digest("target-selection-binding"),
                "reservation_decision": "Reserved",
                "outcome": "Unknown",
                "completed_at_millis": 42,
                "schema_version": "1"
            }],
            "next_page": {"token": retention_audit_cursor_token("attempt")}
        })
    );
    assert_eq!(repository.audit_calls.lock().expect("audit lock").len(), 1);
    assert!(
        repository
            .submissions
            .lock()
            .expect("submit lock")
            .is_empty()
    );
}

#[tokio::test]
async fn a03_invalid_page_size_is_explicitly_rejected() {
    let (app, repository) = app(
        true,
        RecordingAuditRepository {
            audit_calls: Mutex::new(Vec::new()),
            submissions: Mutex::new(Vec::new()),
            output: audit_page(),
            error: Mutex::new(None),
        },
    );

    let response = send(
        app,
        "/api/trusted-host/retention-orchestration/audit?page_size=0",
    )
    .await;

    assert_eq!(response.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.1, json!({"error": "invalid_request"}));
    assert!(
        repository
            .audit_calls
            .lock()
            .expect("audit lock")
            .is_empty()
    );
}

#[tokio::test]
async fn a04_invalid_and_unknown_cursors_are_explicitly_rejected() {
    let malformed = RecordingAuditRepository {
        audit_calls: Mutex::new(Vec::new()),
        submissions: Mutex::new(Vec::new()),
        output: audit_page(),
        error: Mutex::new(Some(StorageError::PreconditionFailed {
            reason: "retention audit cursor token is invalid".to_owned(),
        })),
    };
    let (malformed_app, repository) = app(true, malformed);
    let response = send(
        malformed_app,
        "/api/trusted-host/retention-orchestration/audit?page_size=1&cursor=readable-target",
    )
    .await;
    assert_eq!(response.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.1, json!({"error": "invalid_request"}));
    assert_eq!(repository.audit_calls.lock().expect("audit lock").len(), 1);

    let unknown = RecordingAuditRepository {
        audit_calls: Mutex::new(Vec::new()),
        submissions: Mutex::new(Vec::new()),
        output: audit_page(),
        error: Mutex::new(Some(StorageError::PreconditionFailed {
            reason: "retention audit cursor token does not match an ordering key".to_owned(),
        })),
    };
    let (app, repository) = app(true, unknown);
    let response = send(
        app,
        &format!(
            "/api/trusted-host/retention-orchestration/audit?page_size=1&cursor={}",
            retention_audit_cursor_token("missing")
        ),
    )
    .await;
    assert_eq!(response.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.1, json!({"error": "invalid_request"}));
    assert_eq!(repository.audit_calls.lock().expect("audit lock").len(), 1);
}

#[tokio::test]
async fn a05_repository_failure_is_reported_as_service_unavailable() {
    let (app, repository) = app(
        true,
        RecordingAuditRepository {
            audit_calls: Mutex::new(Vec::new()),
            submissions: Mutex::new(Vec::new()),
            output: audit_page(),
            error: Mutex::new(Some(StorageError::Unavailable {
                reason: "database is offline".to_owned(),
            })),
        },
    );
    let response = send(
        app,
        "/api/trusted-host/retention-orchestration/audit?page_size=1",
    )
    .await;

    assert_eq!(response.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.1, json!({"error": "service_unavailable"}));
    assert_eq!(repository.audit_calls.lock().expect("audit lock").len(), 1);
}

#[tokio::test]
async fn a06_malformed_queries_are_generic_invalid_requests_after_authorization() {
    let (app, repository) = app(
        true,
        RecordingAuditRepository {
            audit_calls: Mutex::new(Vec::new()),
            submissions: Mutex::new(Vec::new()),
            output: audit_page(),
            error: Mutex::new(None),
        },
    );
    for query in [
        "",
        "?page_size=abc",
        "?page_size=1.5",
        "?page_size=-1",
        "?page_size=99999999999999999999",
    ] {
        let response = send_response(
            app.clone(),
            &format!("/api/trusted-host/retention-orchestration/audit{query}"),
        )
        .await;
        let (status, content_type, body) = response;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(content_type, "application/json");
        assert_eq!(body, json!({"error": "invalid_request"}));
    }
    assert!(
        repository
            .audit_calls
            .lock()
            .expect("audit lock")
            .is_empty()
    );
}

#[tokio::test]
async fn a07_unauthorized_malformed_query_reaches_neither_projection_nor_repository() {
    let (app, repository) = app(
        false,
        RecordingAuditRepository {
            audit_calls: Mutex::new(Vec::new()),
            submissions: Mutex::new(Vec::new()),
            output: audit_page(),
            error: Mutex::new(None),
        },
    );
    let response = send_response(
        app,
        "/api/trusted-host/retention-orchestration/audit?page_size=abc",
    )
    .await;
    let (status, content_type, body) = response;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(content_type, "application/json");
    assert_eq!(body, json!({"error": "unauthorized"}));
    assert!(
        repository
            .audit_calls
            .lock()
            .expect("audit lock")
            .is_empty()
    );
}

#[tokio::test]
async fn a08_audit_corruption_is_non_retryable_and_sanitized() {
    let (app, repository) = app(
        true,
        RecordingAuditRepository {
            audit_calls: Mutex::new(Vec::new()),
            submissions: Mutex::new(Vec::new()),
            output: audit_page(),
            error: Mutex::new(Some(StorageError::Corrupt {
                reason: "internal storage details".to_owned(),
            })),
        },
    );
    let response = send(
        app,
        "/api/trusted-host/retention-orchestration/audit?page_size=1",
    )
    .await;
    assert_eq!(
        response,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "service_unavailable"})
        )
    );
    assert_eq!(repository.audit_calls.lock().expect("audit lock").len(), 1);
}
