// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Trusted-host service for Operation Review submission (spec Phase 9).

use std::sync::Arc;

use crate::contracts::errors::{OperationReviewError, StorageError};
use crate::contracts::ports::{OperationReviewRepository, OperationReviewRequest};

/// Errors returned by the trusted-host Operation Review service.
#[derive(Debug, thiserror::Error)]
pub enum OperationReviewHostError {
    /// The host supplied a request that violates the domain contract.
    #[error(transparent)]
    InvalidRequest(#[from] OperationReviewError),
    /// The Repository rejected the request; the service never retries it.
    #[error(transparent)]
    Repository(#[from] StorageError),
}

/// Maps a trusted host request into the Phase 8 review transaction.
///
/// Authentication, authorization, and identity sanitization stay with the host. This service only
/// performs domain validation and delegates once to the Repository; it does not own Task state or
/// transaction semantics.
#[derive(Clone)]
pub struct OperationReviewHostService {
    repository: Arc<dyn OperationReviewRepository>,
}

impl OperationReviewHostService {
    /// Creates a service over the assembled Repository.
    pub fn new(repository: Arc<dyn OperationReviewRepository>) -> Self {
        Self { repository }
    }

    /// Submits one trusted-host review request after domain validation.
    ///
    /// Validation failures return before the Repository is called. Repository failures are passed
    /// through without retry, so transactional rejection semantics remain owned by storage.
    pub async fn submit(
        &self,
        request: OperationReviewRequest,
    ) -> Result<(), OperationReviewHostError> {
        request.validate()?;
        self.repository
            .submit(request)
            .await
            .map_err(OperationReviewHostError::Repository)
    }
}

impl std::fmt::Debug for OperationReviewHostService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OperationReviewHostService")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::contracts::models::{
        OperationId, OperationReviewEvidenceType, OperationReviewId, OperationReviewOutcome, TaskId,
    };

    struct RecordingRepository {
        requests: Mutex<Vec<OperationReviewRequest>>,
        rejection: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl OperationReviewRepository for RecordingRepository {
        async fn submit(&self, request: OperationReviewRequest) -> Result<(), StorageError> {
            self.requests
                .lock()
                .expect("repository test lock")
                .push(request);
            match &self.rejection {
                Some(reason) => Err(StorageError::OperationReviewRejected {
                    reason: (*reason).to_string(),
                }),
                None => Ok(()),
            }
        }
    }

    fn request() -> OperationReviewRequest {
        OperationReviewRequest {
            review_id: OperationReviewId::new("review-1"),
            operation_id: OperationId::new("operation-1"),
            task_id: TaskId::new("task-1"),
            reviewer: "operator".to_string(),
            reviewed_at_millis: 1,
            outcome: OperationReviewOutcome::ConfirmedSuccess,
            evidence_type: OperationReviewEvidenceType::ReadOnlyExternalQuery,
            evidence_ref: "read-only:query:1".to_string(),
        }
    }

    #[tokio::test]
    async fn valid_request_is_delegated_to_repository() {
        let repository = Arc::new(RecordingRepository {
            requests: Mutex::new(Vec::new()),
            rejection: None,
        });
        let service = OperationReviewHostService::new(repository.clone());

        service
            .submit(request())
            .await
            .expect("submission succeeds");

        assert_eq!(repository.requests.lock().expect("test lock").len(), 1);
    }

    #[tokio::test]
    async fn invalid_request_never_reaches_repository() {
        let repository = Arc::new(RecordingRepository {
            requests: Mutex::new(Vec::new()),
            rejection: None,
        });
        let service = OperationReviewHostService::new(repository.clone());
        let mut invalid = request();
        invalid.reviewer = " ".to_string();

        let error = service
            .submit(invalid)
            .await
            .expect_err("invalid request must fail");

        assert!(matches!(
            error,
            OperationReviewHostError::InvalidRequest(OperationReviewError::InvalidField {
                field: "reviewer",
                ..
            })
        ));
        assert!(repository.requests.lock().expect("test lock").is_empty());
    }

    #[tokio::test]
    async fn repository_rejection_is_returned_without_retry() {
        let repository = Arc::new(RecordingRepository {
            requests: Mutex::new(Vec::new()),
            rejection: Some("operation already reviewed"),
        });
        let service = OperationReviewHostService::new(repository.clone());

        let error = service
            .submit(request())
            .await
            .expect_err("repository rejection must propagate");

        assert!(matches!(
            error,
            OperationReviewHostError::Repository(StorageError::OperationReviewRejected { .. })
        ));
        assert_eq!(repository.requests.lock().expect("test lock").len(), 1);
    }
}
