// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 12 durable reservation port acceptance tests (spec section 17.12).

use std::sync::{Arc, Mutex};

use octog::contracts::errors::StorageError;
use octog::contracts::models::RetentionExecutionAttemptId;
use octog::contracts::ports::{
    RetentionAuditPage, RetentionAuditPageQuery, RetentionOrchestrationOutcomeRepository,
    RetentionOrchestrationRepository, RetentionOrchestrationRequest,
    RetentionOrchestrationReservationDecision, RetentionOrchestrationState,
    RetentionOrchestrationSubmissionDecision,
};
use octog::runtime::retention_orchestration_host::RetentionOrchestrationHostService;

#[derive(Default)]
struct RecordingRepository {
    calls: Mutex<Vec<RetentionOrchestrationRequest>>,
    rejection: Option<&'static str>,
    output: Option<RetentionOrchestrationReservationDecision>,
}

#[derive(Default)]
struct NoopOutcomeRepository;

#[async_trait::async_trait]
impl RetentionOrchestrationOutcomeRepository for NoopOutcomeRepository {
    async fn submit(
        &self,
        _outcome: octog::contracts::ports::RetentionExecutionResultInput,
    ) -> Result<RetentionOrchestrationSubmissionDecision, StorageError> {
        Ok(RetentionOrchestrationSubmissionDecision::Recorded)
    }

    async fn status(
        &self,
        _attempt_id: &RetentionExecutionAttemptId,
    ) -> Result<Option<octog::contracts::ports::RetentionOrchestrationStatus>, StorageError> {
        Ok(None)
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

#[async_trait::async_trait]
impl RetentionOrchestrationRepository for RecordingRepository {
    async fn reserve(
        &self,
        request: RetentionOrchestrationRequest,
    ) -> Result<RetentionOrchestrationReservationDecision, StorageError> {
        self.calls
            .lock()
            .expect("repository test lock")
            .push(request);
        if let Some(reason) = self.rejection {
            return Err(StorageError::Unavailable {
                reason: reason.to_owned(),
            });
        }
        self.output.clone().ok_or(StorageError::Corrupt {
            reason: "test repository decision is unset".to_owned(),
        })
    }
}

fn request() -> RetentionOrchestrationRequest {
    RetentionOrchestrationRequest {
        attempt_id: RetentionExecutionAttemptId::new("attempt"),
        sanitized_plan: "HostHeldPayloadReferences".to_owned(),
        target_selection_digest: "target-digest".to_owned(),
    }
}

#[tokio::test]
async fn first_reservation_is_delegated_once() {
    let repository = Arc::new(RecordingRepository {
        calls: Mutex::new(Vec::new()),
        rejection: None,
        output: Some(RetentionOrchestrationReservationDecision::Granted),
    });
    let service =
        RetentionOrchestrationHostService::new(repository.clone(), Arc::new(NoopOutcomeRepository));

    let decision = service.reserve(request()).await.expect("reserve");

    assert_eq!(decision, RetentionOrchestrationReservationDecision::Granted);
    assert_eq!(repository.calls.lock().expect("test lock").len(), 1);
}

#[tokio::test]
async fn repository_failure_does_not_grant_authority() {
    let repository = Arc::new(RecordingRepository {
        calls: Mutex::new(Vec::new()),
        rejection: Some("durable storage unavailable"),
        output: Some(RetentionOrchestrationReservationDecision::Granted),
    });
    let service =
        RetentionOrchestrationHostService::new(repository.clone(), Arc::new(NoopOutcomeRepository));

    let error = service.reserve(request()).await.expect_err("must fail");

    assert!(matches!(
        error,
        octog::runtime::retention_orchestration_host::RetentionOrchestrationHostError::Repository(
            StorageError::Unavailable { .. }
        )
    ));
    assert_eq!(repository.calls.lock().expect("test lock").len(), 1);
}

#[tokio::test]
async fn existing_unknown_reservation_is_returned_without_new_authority() {
    let repository = Arc::new(RecordingRepository {
        calls: Mutex::new(Vec::new()),
        rejection: None,
        output: Some(RetentionOrchestrationReservationDecision::Existing {
            state: RetentionOrchestrationState::Unknown,
        }),
    });
    let service =
        RetentionOrchestrationHostService::new(repository.clone(), Arc::new(NoopOutcomeRepository));

    let decision = service.reserve(request()).await.expect("reserve");

    assert_eq!(
        decision,
        RetentionOrchestrationReservationDecision::Existing {
            state: RetentionOrchestrationState::Unknown
        }
    );
}

#[tokio::test]
async fn invalid_request_never_reaches_repository() {
    let repository = Arc::new(RecordingRepository {
        calls: Mutex::new(Vec::new()),
        rejection: None,
        output: Some(RetentionOrchestrationReservationDecision::Granted),
    });
    let service =
        RetentionOrchestrationHostService::new(repository.clone(), Arc::new(NoopOutcomeRepository));
    let mut invalid = request();
    invalid.attempt_id = RetentionExecutionAttemptId::new(" ");

    let error = service.reserve(invalid).await.expect_err("must reject");

    assert!(matches!(
        error,
        octog::runtime::retention_orchestration_host::RetentionOrchestrationHostError::InvalidRequest(
            _
        )
    ));
    assert!(repository.calls.lock().expect("test lock").is_empty());
}
