// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 15 trusted-host HTTP transport acceptance tests.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use octog::contracts::errors::StorageError;
use octog::contracts::models::{RetentionExecutionAttemptId, RetentionExecutionOutcome};
use octog::contracts::ports::{
    RetentionAuditPage, RetentionAuditPageQuery, RetentionExecutionResultInput,
    RetentionOrchestrationOutcomeRepository, RetentionOrchestrationRepository,
    RetentionOrchestrationRequest, RetentionOrchestrationReservationDecision,
    RetentionOrchestrationState, RetentionOrchestrationStatus,
    RetentionOrchestrationSubmissionDecision,
};
use octog::runtime::retention_orchestration_api::RetentionOrchestrationApi;
use octog::runtime::retention_orchestration_host::RetentionOrchestrationHostService;
use octog::runtime::retention_orchestration_http::{TrustedHostAuthorizationExtractor, router};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Default)]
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

#[derive(Default)]
struct RecordingOutcomeRepository {
    submissions: Mutex<Vec<RetentionExecutionResultInput>>,
    status_calls: Mutex<Vec<RetentionExecutionAttemptId>>,
    status_output: Option<RetentionOrchestrationStatus>,
}

#[async_trait::async_trait]
impl RetentionOrchestrationOutcomeRepository for RecordingOutcomeRepository {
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
        attempt_id: &RetentionExecutionAttemptId,
    ) -> Result<Option<RetentionOrchestrationStatus>, StorageError> {
        self.status_calls
            .lock()
            .expect("status lock")
            .push(attempt_id.clone());
        Ok(self
            .status_output
            .clone()
            .filter(|status| &status.attempt_id == attempt_id))
    }

    async fn audit_page(
        &self,
        _query: RetentionAuditPageQuery,
    ) -> Result<RetentionAuditPage, StorageError> {
        Ok(RetentionAuditPage {
            records: Vec::new(),
            next_page: None,
        })
    }
}

fn api(repository: RecordingOutcomeRepository) -> (axum::Router, Arc<RecordingOutcomeRepository>) {
    let repository = Arc::new(repository);
    let service = RetentionOrchestrationHostService::new(
        Arc::new(NoopReservationRepository),
        repository.clone(),
    );
    let app = router(
        TrustedHostAuthorizationExtractor::Authorized,
        RetentionOrchestrationApi::new(service),
    );
    (app, repository)
}

async fn send(app: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.expect("dispatch request");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("read response body")
        .to_bytes();
    let value = serde_json::from_slice(&body).expect("decode response body");
    (status, value)
}

fn json_request(method: &str, uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("build request")
}

#[tokio::test]
async fn a01_unauthorized_status_does_not_reach_the_domain_api() {
    let repository = Arc::new(RecordingOutcomeRepository::default());
    let service = RetentionOrchestrationHostService::new(
        Arc::new(NoopReservationRepository),
        repository.clone(),
    );
    let app = router(
        TrustedHostAuthorizationExtractor::Unauthorized,
        RetentionOrchestrationApi::new(service),
    );

    let response = send(
        app,
        Request::get("/api/trusted-host/retention-orchestration/attempt/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(response.0, StatusCode::UNAUTHORIZED);
    assert_eq!(response.1, json!({"error": "unauthorized"}));
    assert!(
        repository
            .status_calls
            .lock()
            .expect("status lock")
            .is_empty()
    );
}

#[tokio::test]
async fn a02_unauthorized_submit_does_not_reach_the_domain_api() {
    let repository = Arc::new(RecordingOutcomeRepository::default());
    let service = RetentionOrchestrationHostService::new(
        Arc::new(NoopReservationRepository),
        repository.clone(),
    );
    let app = router(
        TrustedHostAuthorizationExtractor::Unauthorized,
        RetentionOrchestrationApi::new(service),
    );

    let response = send(
        app,
        json_request(
            "POST",
            "/api/trusted-host/retention-orchestration/outcomes",
            outcome_request("Unknown", None),
        ),
    )
    .await;

    assert_eq!(response.0, StatusCode::UNAUTHORIZED);
    assert_eq!(response.1, json!({"error": "unauthorized"}));
    assert!(
        repository
            .submissions
            .lock()
            .expect("submit lock")
            .is_empty()
    );
}

#[tokio::test]
async fn a03_authorized_status_is_read_only() {
    let (app, repository) = api(RecordingOutcomeRepository {
        submissions: Mutex::new(Vec::new()),
        status_calls: Mutex::new(Vec::new()),
        status_output: Some(RetentionOrchestrationStatus {
            attempt_id: RetentionExecutionAttemptId::new("attempt"),
            state: RetentionOrchestrationState::Unknown,
            outcome: Some(RetentionExecutionOutcome::Unknown),
        }),
    });

    let response = send(
        app,
        Request::get("/api/trusted-host/retention-orchestration/attempt/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(response.0, StatusCode::OK);
    assert_eq!(
        response.1,
        json!({
            "attempt_id": "attempt",
            "state": "Unknown",
            "outcome": "Unknown"
        })
    );
    assert_eq!(
        repository.status_calls.lock().expect("status lock").len(),
        1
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
async fn a04_authorized_submit_preserves_first_outcome_semantics() {
    let (app, repository) = api(RecordingOutcomeRepository::default());

    let response = send(
        app,
        json_request(
            "POST",
            "/api/trusted-host/retention-orchestration/outcomes",
            outcome_request("Unknown", None),
        ),
    )
    .await;

    assert_eq!(response.0, StatusCode::CREATED);
    assert_eq!(
        response.1,
        json!({"decision": "AlreadyCompleted", "outcome": "Unknown"})
    );
    assert_eq!(repository.submissions.lock().expect("submit lock").len(), 1);
}

#[tokio::test]
async fn a05_malformed_json_is_rejected_before_submission() {
    let (app, repository) = api(RecordingOutcomeRepository::default());

    let response = send(
        app,
        Request::post("/api/trusted-host/retention-orchestration/outcomes")
            .header("content-type", "application/json")
            .body(Body::from("{"))
            .unwrap(),
    )
    .await;

    assert_eq!(response.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.1, json!({"error": "invalid_json"}));
    assert!(
        repository
            .submissions
            .lock()
            .expect("submit lock")
            .is_empty()
    );
}

#[tokio::test]
async fn a07_unauthorized_requests_are_rejected_before_any_extractor_runs() {
    let repository = Arc::new(RecordingOutcomeRepository::default());
    let unauthorized_app = router(
        TrustedHostAuthorizationExtractor::Unauthorized,
        RetentionOrchestrationApi::new(RetentionOrchestrationHostService::new(
            Arc::new(NoopReservationRepository),
            repository.clone(),
        )),
    );
    let (authorized_app, _authorized_repository) = api(RecordingOutcomeRepository::default());
    let unauthorized = json!({ "error": "unauthorized" });
    let audit = "/api/trusted-host/retention-orchestration/audit?page_size=not-a-number";

    // The same query is a 422 once authorized, which proves the rejection exists and that
    // authorization is what runs first for the unauthorized caller.
    let (status, _) = send(
        authorized_app,
        Request::get(audit).body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let cases = [
        (
            "rejected query",
            Request::get(audit).body(Body::empty()).unwrap(),
        ),
        (
            "malformed body",
            Request::post("/api/trusted-host/retention-orchestration/outcomes")
                .header("content-type", "application/json")
                .body(Body::from("{not json"))
                .unwrap(),
        ),
        (
            "missing content type",
            Request::post("/api/trusted-host/retention-orchestration/outcomes")
                .body(Body::from("{}"))
                .unwrap(),
        ),
    ];
    for (name, request) in cases {
        let (status, body) = send(unauthorized_app.clone(), request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{name} must be 401");
        assert_eq!(body, unauthorized, "{name} must carry the sanitized body");
    }
    assert!(
        repository
            .submissions
            .lock()
            .expect("submit lock")
            .is_empty()
    );
    assert!(
        repository
            .status_calls
            .lock()
            .expect("status lock")
            .is_empty()
    );
}

#[tokio::test]
async fn a06_schema_is_versioned_and_machine_readable() {
    let (app, _repository) = api(RecordingOutcomeRepository::default());

    let response = send(
        app,
        Request::get("/api/schema/trusted-host/retention-orchestration")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(response.0, StatusCode::OK);
    assert_eq!(response.1["api_version"], "1");
    assert_eq!(
        response.1["schema"]["title"],
        "Octog Trusted Host Retention Orchestration API"
    );
}

fn outcome_request(outcome: &str, failure_reason: Option<&str>) -> Value {
    json!({
        "attempt_id": "attempt",
        "sanitized_plan": "HostHeldPayloadReferences",
        "target_selection_digest": "target-digest",
        "completed_at_millis": 42,
        "outcome": outcome,
        "failure_reason": failure_reason
    })
}
