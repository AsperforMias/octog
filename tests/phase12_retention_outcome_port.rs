// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 12 outcome persistence port acceptance tests (spec section 17.12).

use std::sync::{Arc, Mutex};

use octog::contracts::errors::StorageError;
use octog::contracts::models::{RetentionExecutionAttemptId, RetentionExecutionOutcome};
use octog::contracts::ports::{
    RetentionAuditPage, RetentionAuditPageQuery, RetentionExecutionResultInput,
    RetentionOrchestrationOutcomeRepository, RetentionOrchestrationRepository,
    RetentionOrchestrationRequest, RetentionOrchestrationReservationDecision,
    RetentionOrchestrationState, RetentionOrchestrationStatus,
    RetentionOrchestrationSubmissionDecision,
};
use octog::runtime::retention_orchestration_host::RetentionOrchestrationHostService;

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
    rejection: Option<&'static str>,
    output: Option<RetentionOrchestrationSubmissionDecision>,
    status_output: Option<RetentionOrchestrationStatus>,
}

#[async_trait::async_trait]
impl RetentionOrchestrationOutcomeRepository for RecordingOutcomeRepository {
    async fn submit(
        &self,
        outcome: RetentionExecutionResultInput,
    ) -> Result<RetentionOrchestrationSubmissionDecision, StorageError> {
        self.submissions.lock().expect("outcome lock").push(outcome);
        if let Some(reason) = self.rejection {
            return Err(StorageError::Unavailable {
                reason: reason.to_owned(),
            });
        }
        self.output.clone().ok_or(StorageError::Corrupt {
            reason: "test outcome output unset".to_owned(),
        })
    }

    async fn status(
        &self,
        attempt_id: &RetentionExecutionAttemptId,
    ) -> Result<Option<RetentionOrchestrationStatus>, StorageError> {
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

fn attempt_id() -> RetentionExecutionAttemptId {
    RetentionExecutionAttemptId::new("attempt")
}

fn result_input(outcome: RetentionExecutionOutcome) -> RetentionExecutionResultInput {
    RetentionExecutionResultInput {
        attempt_id: attempt_id(),
        sanitized_plan: "HostHeldPayloadReferences".to_owned(),
        target_selection_digest: "target-digest".to_owned(),
        completed_at_millis: 42,
        outcome: Some(outcome),
        failure_reason: if outcome == RetentionExecutionOutcome::Failed {
            Some("sanitized-failure-evidence".to_owned())
        } else {
            None
        },
    }
}

fn service_with(
    repository: RecordingOutcomeRepository,
) -> (
    RetentionOrchestrationHostService,
    Arc<RecordingOutcomeRepository>,
) {
    let repository = Arc::new(repository);
    let service = RetentionOrchestrationHostService::new(
        Arc::new(NoopReservationRepository),
        repository.clone(),
    );
    (service, repository)
}

#[tokio::test]
async fn explicit_failed_outcome_is_persisted_once() {
    let (service, repository) = service_with(RecordingOutcomeRepository {
        submissions: Mutex::new(Vec::new()),
        rejection: None,
        output: Some(RetentionOrchestrationSubmissionDecision::Recorded),
        status_output: None,
    });

    let decision = service
        .submit(result_input(RetentionExecutionOutcome::Failed))
        .await
        .expect("submit");

    assert_eq!(decision, RetentionOrchestrationSubmissionDecision::Recorded);
    assert_eq!(repository.submissions.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn repository_failure_does_not_infer_success() {
    let (service, repository) = service_with(RecordingOutcomeRepository {
        submissions: Mutex::new(Vec::new()),
        rejection: Some("outcome storage unavailable"),
        output: Some(RetentionOrchestrationSubmissionDecision::Recorded),
        status_output: None,
    });

    let error = service
        .submit(result_input(RetentionExecutionOutcome::Succeeded))
        .await
        .expect_err("repository failure");

    assert!(matches!(
        error,
        octog::runtime::retention_orchestration_host::RetentionOrchestrationHostError::Repository(
            StorageError::Unavailable { .. }
        )
    ));
    assert_eq!(repository.submissions.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn invalid_outcome_never_reaches_repository() {
    let (service, repository) = service_with(RecordingOutcomeRepository {
        submissions: Mutex::new(Vec::new()),
        rejection: None,
        output: Some(RetentionOrchestrationSubmissionDecision::Recorded),
        status_output: None,
    });
    let mut invalid = result_input(RetentionExecutionOutcome::Succeeded);
    invalid.outcome = None;

    let error = service.submit(invalid).await.expect_err("must reject");

    assert!(matches!(
        error,
        octog::runtime::retention_orchestration_host::RetentionOrchestrationHostError::InvalidRequest(
            _
        )
    ));
    assert!(repository.submissions.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn status_is_read_only() {
    let (service, repository) = service_with(RecordingOutcomeRepository {
        submissions: Mutex::new(Vec::new()),
        rejection: None,
        output: None,
        status_output: Some(RetentionOrchestrationStatus {
            attempt_id: attempt_id(),
            state: RetentionOrchestrationState::Unknown,
            outcome: Some(RetentionExecutionOutcome::Unknown),
        }),
    });

    let status = service.status(&attempt_id()).await.expect("status");

    assert_eq!(
        status,
        Some(RetentionOrchestrationStatus {
            attempt_id: attempt_id(),
            state: RetentionOrchestrationState::Unknown,
            outcome: Some(RetentionExecutionOutcome::Unknown),
        })
    );
    assert!(repository.submissions.lock().expect("lock").is_empty());
}
