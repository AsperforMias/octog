// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Trusted-host API boundary for retention orchestration (spec Phase 14).

use std::sync::Arc;

use crate::contracts::models::RetentionExecutionAttemptId;
use crate::contracts::ports::{
    RetentionExecutionResultInput, RetentionOrchestrationOutcomeRepository,
    RetentionOrchestrationStatus, RetentionOrchestrationSubmissionDecision,
};
use crate::runtime::retention_orchestration_host::{
    RetentionOrchestrationHostError, RetentionOrchestrationHostService,
};

/// Authorization context supplied by the trusted host after authentication.
///
/// The context carries no credentials. The host is responsible for producing it only after
/// authenticating the caller and authorizing retention orchestration access.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrustedHostAuthorization {
    _private: (),
}

impl TrustedHostAuthorization {
    /// Creates the only authorized context.
    ///
    /// Hosts construct this value only after authentication and authorization succeed.
    pub fn authorized() -> Self {
        Self { _private: () }
    }
}

/// Authorization-checked API over the Phase 12 orchestration service.
#[derive(Clone)]
pub struct RetentionOrchestrationApi {
    service: RetentionOrchestrationHostService,
}

impl RetentionOrchestrationApi {
    /// Creates the API boundary over the already assembled host service.
    pub fn new(service: RetentionOrchestrationHostService) -> Self {
        Self { service }
    }

    /// Returns the assembled outcome repository used by authorization-checked projections.
    pub fn repository(&self) -> Arc<dyn RetentionOrchestrationOutcomeRepository> {
        self.service.outcome_repository()
    }

    /// Returns a read-only status projection after authorization.
    pub async fn status(
        &self,
        _authorization: &TrustedHostAuthorization,
        attempt_id: &RetentionExecutionAttemptId,
    ) -> Result<Option<RetentionOrchestrationStatus>, RetentionOrchestrationApiError> {
        self.service
            .status(attempt_id)
            .await
            .map_err(RetentionOrchestrationApiError::Orchestration)
    }

    /// Submits one explicit outcome after authorization.
    pub async fn submit(
        &self,
        _authorization: &TrustedHostAuthorization,
        outcome: RetentionExecutionResultInput,
    ) -> Result<RetentionOrchestrationSubmissionDecision, RetentionOrchestrationApiError> {
        self.service
            .submit(outcome)
            .await
            .map_err(RetentionOrchestrationApiError::Orchestration)
    }
}

/// Errors returned by the Phase 14 trusted-host API boundary.
#[derive(Debug, thiserror::Error)]
pub enum RetentionOrchestrationApiError {
    /// The underlying orchestration service rejected the request.
    #[error(transparent)]
    Orchestration(#[from] RetentionOrchestrationHostError),
}

impl std::fmt::Debug for RetentionOrchestrationApi {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RetentionOrchestrationApi")
            .finish_non_exhaustive()
    }
}
