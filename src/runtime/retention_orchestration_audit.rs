// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Authorized audit projection for retention orchestration (spec Phase 16).

use std::sync::Arc;

use crate::contracts::errors::StorageError;
use crate::contracts::ports::{
    RetentionAuditPage, RetentionAuditPageQuery, RetentionOrchestrationOutcomeRepository,
};
use crate::runtime::retention_orchestration_api::TrustedHostAuthorization;

/// Re-exported for assembled projection boundaries and focused tests.
pub use crate::contracts::ports::RETENTION_AUDIT_SCHEMA_VERSION;

pub use crate::kernel::retention_audit::{
    retention_audit_cursor_token, retention_audit_digest, validate_retention_audit_cursor_token,
};

/// Authorization-checked, read-only audit projection query service.
#[derive(Clone)]
pub struct RetentionAuditProjection {
    repository: Arc<dyn RetentionOrchestrationOutcomeRepository>,
}

impl RetentionAuditProjection {
    /// Creates the projection over the assembled Phase 13 repository read surface.
    pub fn new(repository: Arc<dyn RetentionOrchestrationOutcomeRepository>) -> Self {
        Self { repository }
    }

    /// Returns one stable, sanitized audit page after authorization.
    ///
    /// Invalid pagination is rejected before repository access. The query never mutates
    /// reservation, outcome, review facts, or Task state.
    pub async fn page(
        &self,
        _authorization: &TrustedHostAuthorization,
        query: RetentionAuditPageQuery,
    ) -> Result<RetentionAuditPage, RetentionAuditProjectionError> {
        query.validate()?;
        let page = self
            .repository
            .audit_page(query)
            .await
            .map_err(RetentionAuditProjectionError::Repository)?;
        if page
            .records
            .iter()
            .any(|record| record.schema_version != RETENTION_AUDIT_SCHEMA_VERSION)
        {
            return Err(RetentionAuditProjectionError::Repository(
                StorageError::Corrupt {
                    reason: "retention audit schema version mismatch".to_owned(),
                },
            ));
        }
        Ok(page)
    }
}

/// Errors returned by the Phase 16 audit projection.
#[derive(Debug, thiserror::Error)]
pub enum RetentionAuditProjectionError {
    /// The repository rejected the read-only query.
    #[error(transparent)]
    Repository(#[from] StorageError),
}

impl std::fmt::Debug for RetentionAuditProjection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RetentionAuditProjection")
            .finish_non_exhaustive()
    }
}
