// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Trusted-host retention orchestration service (spec Phase 12).

use std::sync::Arc;

use crate::contracts::errors::{OperationRetentionError, StorageError};
use crate::contracts::models::RetentionExecutionAttemptId;
use crate::contracts::ports::{
    RetentionExecutionResultInput, RetentionOrchestrationOutcomeRepository,
    RetentionOrchestrationRepository, RetentionOrchestrationRequest,
    RetentionOrchestrationReservationDecision, RetentionOrchestrationStatus,
    RetentionOrchestrationSubmissionDecision,
};

/// Maps a trusted-host request into the durable reservation boundary.
///
/// Authentication, authorization, target selection and irreversible deletion remain host
/// responsibilities. This service validates the request, delegates exactly once to the host
/// repository, and never retries repository failures.
#[derive(Clone)]
pub struct RetentionOrchestrationHostService {
    repository: Arc<dyn RetentionOrchestrationRepository>,
    outcome_repository: Arc<dyn RetentionOrchestrationOutcomeRepository>,
}

impl RetentionOrchestrationHostService {
    /// Creates a service over the assembled host repository.
    pub fn new(
        repository: Arc<dyn RetentionOrchestrationRepository>,
        outcome_repository: Arc<dyn RetentionOrchestrationOutcomeRepository>,
    ) -> Self {
        Self {
            repository,
            outcome_repository,
        }
    }

    /// Requests durable execution authority after domain validation.
    pub async fn reserve(
        &self,
        request: RetentionOrchestrationRequest,
    ) -> Result<RetentionOrchestrationReservationDecision, RetentionOrchestrationHostError> {
        request.validate()?;
        self.repository
            .reserve(request)
            .await
            .map_err(RetentionOrchestrationHostError::Repository)
    }

    /// Persists a validated host outcome exactly once.
    pub async fn submit(
        &self,
        outcome: RetentionExecutionResultInput,
    ) -> Result<RetentionOrchestrationSubmissionDecision, RetentionOrchestrationHostError> {
        outcome.validate()?;
        self.outcome_repository
            .submit(outcome)
            .await
            .map_err(RetentionOrchestrationHostError::Repository)
    }

    /// Returns a read-only status projection.
    pub async fn status(
        &self,
        attempt_id: &RetentionExecutionAttemptId,
    ) -> Result<Option<RetentionOrchestrationStatus>, RetentionOrchestrationHostError> {
        self.outcome_repository
            .status(attempt_id)
            .await
            .map_err(RetentionOrchestrationHostError::Repository)
    }

    /// Returns the assembled outcome repository used by trusted-host projections.
    ///
    /// The accessor is intentionally narrow: callers construct authorization-checked
    /// read-only projections and must not receive a write surface.
    pub fn outcome_repository(&self) -> Arc<dyn RetentionOrchestrationOutcomeRepository> {
        Arc::clone(&self.outcome_repository)
    }
}

/// Errors returned by the Phase 12 orchestration service.
#[derive(Debug, thiserror::Error)]
pub enum RetentionOrchestrationHostError {
    /// The trusted host supplied an invalid request.
    #[error(transparent)]
    InvalidRequest(#[from] OperationRetentionError),
    /// The host repository rejected the reservation; no execution authority is granted.
    #[error(transparent)]
    Repository(#[from] StorageError),
}

impl std::fmt::Debug for RetentionOrchestrationHostService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RetentionOrchestrationHostService")
            .finish_non_exhaustive()
    }
}
