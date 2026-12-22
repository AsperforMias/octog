// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Axum transport for the Phase 14 trusted-host retention orchestration API.

use std::sync::Arc;

use super::retention_orchestration_api::{RetentionOrchestrationApi, TrustedHostAuthorization};
use super::retention_orchestration_audit::{
    RetentionAuditProjection, RetentionAuditProjectionError,
};
use crate::contracts::errors::StorageError;
use crate::contracts::models::{RetentionExecutionAttemptId, RetentionExecutionOutcome};
use crate::contracts::ports::{
    RetentionAuditCursor, RetentionExecutionResultInput, RetentionOrchestrationState,
    RetentionOrchestrationSubmissionDecision,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Protocol version of the trusted-host retention orchestration HTTP API.
pub const RETENTION_ORCHESTRATION_API_VERSION: &str = "1";

/// Machine-readable JSON Schema for the trusted-host retention orchestration API.
pub const RETENTION_ORCHESTRATION_API_SCHEMA: &str = r#"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "title": "Octog Trusted Host Retention Orchestration API",
  "type": "object",
  "properties": {
    "api_version": {"const": "1"},
    "attempt_id": {"type": "string", "pattern": "^[A-Za-z0-9][A-Za-z0-9._-]{0,254}$"},
    "sanitized_plan": {"type": "string", "minLength": 1, "maxLength": 4096},
    "target_selection_digest": {"type": "string", "minLength": 1, "maxLength": 512},
    "completed_at_millis": {"type": "integer", "minimum": 1},
    "outcome": {"enum": ["Succeeded", "Failed", "Unknown"]},
    "failure_reason": {"type": ["string", "null"], "minLength": 1, "maxLength": 4096},
    "state": {"enum": ["Reserved", "Completed", "Unknown"]},
    "decision": {"enum": ["Recorded", "AlreadyCompleted"]},
    "error": {"enum": ["unauthorized", "invalid_json", "invalid_request", "not_found", "binding_conflict", "service_unavailable"]}
  },
  "$defs": {
    "outcome_request": {
      "required": ["attempt_id", "sanitized_plan", "target_selection_digest", "completed_at_millis", "outcome"],
      "allOf": [
        {"if": {"properties": {"outcome": {"const": "Failed"}}}, "then": {"required": ["failure_reason"]}},
        {"if": {"properties": {"outcome": {"const": "Succeeded"}}}, "then": {"properties": {"failure_reason": {"const": null}}}},
        {"if": {"properties": {"outcome": {"const": "Unknown"}}}, "then": {"properties": {"failure_reason": {"const": null}}}}
      ]
    },
    "status_response": {"required": ["attempt_id", "state"]},
    "submission_response": {"required": ["decision", "outcome"]},
    "error_response": {"required": ["error"]}
  }
}"#;

/// Authorization state supplied by the trusted host.
///
/// The HTTP transport never parses credentials. The host converts its own authorization result
/// into this state before routes call the Phase 14 API.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TrustedHostAuthorizationExtractor {
    /// Authentication and authorization succeeded.
    Authorized,
    /// Authentication or authorization failed.
    Unauthorized,
}

/// Query parameters for one trusted-host audit page.
#[derive(Debug, Deserialize)]
pub struct RetentionAuditPageQueryDto {
    /// Exact page size.
    pub page_size: usize,
    /// Opaque next-page token.
    pub cursor: Option<String>,
}

/// Request body for an explicit outcome submission.
#[derive(Debug, Deserialize)]
pub struct RetentionOutcomeRequestDto {
    /// Stable execution attempt identifier.
    pub attempt_id: String,
    /// Host-held sanitized plan reference.
    pub sanitized_plan: String,
    /// Sanitized target-selection digest.
    pub target_selection_digest: String,
    /// Host clock time in epoch milliseconds.
    pub completed_at_millis: u64,
    /// Explicit host outcome.
    pub outcome: String,
    /// Sanitized failure evidence reference for `Failed`.
    pub failure_reason: Option<String>,
}

/// Stable protocol error body.
#[derive(Debug, Serialize)]
pub struct RetentionOrchestrationErrorResponseDto {
    /// Stable machine-readable error code.
    pub error: &'static str,
}

/// Versioned schema response.
#[derive(Debug, Serialize)]
pub struct RetentionOrchestrationSchemaResponseDto {
    /// API protocol version.
    pub api_version: &'static str,
    /// JSON Schema document.
    pub schema: serde_json::Value,
}

/// Creates the trusted-host retention orchestration routes.
pub fn router(
    authorization: TrustedHostAuthorizationExtractor,
    api: RetentionOrchestrationApi,
) -> axum::Router {
    let projection = RetentionAuditProjection::new(Arc::clone(&api.repository()));
    router_with_audit(authorization, api, projection)
}

/// Creates the trusted-host retention orchestration routes with an explicit audit projection.
pub fn router_with_audit(
    authorization: TrustedHostAuthorizationExtractor,
    api: RetentionOrchestrationApi,
    projection: RetentionAuditProjection,
) -> axum::Router {
    let state = Arc::new((authorization, api, projection));
    // Extractors run before the handler body, so an in-handler check cannot keep an unauthorized
    // request from being parsed. The protected routes sit behind one layer that rejects first.
    let protected = axum::Router::new()
        .route(
            "/api/trusted-host/retention-orchestration/audit",
            axum::routing::get(audit_page),
        )
        .route(
            "/api/trusted-host/retention-orchestration/{attempt_id}/status",
            axum::routing::get(status),
        )
        .route(
            "/api/trusted-host/retention-orchestration/outcomes",
            axum::routing::post(submit),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authorize_trusted_host,
        ))
        .with_state(state);
    axum::Router::new()
        .route(
            "/api/schema/trusted-host/retention-orchestration",
            axum::routing::get(schema),
        )
        .merge(protected)
}

/// Rejects before any extractor of the protected routes runs.
async fn authorize_trusted_host(
    axum::extract::State(state): axum::extract::State<TransportState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if state.0 == TrustedHostAuthorizationExtractor::Unauthorized {
        return axum::response::IntoResponse::into_response(RetentionHttpError::unauthorized());
    }
    next.run(request).await
}

async fn audit_page(
    axum::extract::State(state): axum::extract::State<TransportState>,
    query: Result<
        axum::extract::Query<RetentionAuditPageQueryDto>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<axum::Json<serde_json::Value>, RetentionHttpError> {
    let authorization = require_authorized(state.0)?;
    let axum::extract::Query(query) = query.map_err(|_| RetentionHttpError::invalid_request())?;
    let page = state
        .2
        .page(
            &authorization,
            RetentionAuditPageQueryDto::into_domain(query),
        )
        .await
        .map_err(RetentionHttpError::from_audit)?;
    Ok(axum::Json(json!({
        "records": page.records.iter().map(|record| json!({
            "attempt_id": record.attempt_id.as_str(),
            "sanitized_plan_digest": record.sanitized_plan_digest,
            "target_selection_digest": record.target_selection_digest,
            "reservation_decision": state_name(record.reservation_decision),
            "outcome": record.outcome.map(|outcome| outcome.as_str()),
            "completed_at_millis": record.completed_at_millis,
            "schema_version": record.schema_version,
        })).collect::<Vec<_>>(),
        "next_page": page.next_page.map(|cursor| json!({"token": cursor.token})),
    })))
}

async fn schema() -> axum::Json<RetentionOrchestrationSchemaResponseDto> {
    axum::Json(RetentionOrchestrationSchemaResponseDto {
        api_version: RETENTION_ORCHESTRATION_API_VERSION,
        schema: serde_json::from_str(RETENTION_ORCHESTRATION_API_SCHEMA)
            .expect("retention orchestration schema is valid JSON"),
    })
}

async fn status(
    axum::extract::State(state): axum::extract::State<TransportState>,
    axum::extract::Path(attempt_id): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, RetentionHttpError> {
    let authorization = require_authorized(state.0)?;
    let attempt_id = RetentionExecutionAttemptId::new(attempt_id);
    let status = state
        .1
        .status(&authorization, &attempt_id)
        .await
        .map_err(RetentionHttpError::from_api)?;
    match status {
        Some(status) => Ok(axum::Json(json!({
            "attempt_id": status.attempt_id.as_str(),
            "state": state_name(status.state),
            "outcome": status.outcome.map(|outcome| outcome.as_str()),
        }))),
        None => Err(RetentionHttpError::not_found()),
    }
}

async fn submit(
    axum::extract::State(state): axum::extract::State<TransportState>,
    extraction: Result<
        axum::Json<RetentionOutcomeRequestDto>,
        axum::extract::rejection::JsonRejection,
    >,
) -> Result<(axum::http::StatusCode, axum::Json<serde_json::Value>), RetentionHttpError> {
    let authorization = require_authorized(state.0)?;
    // Defence in depth: the route layer already rejected unauthorized callers before any
    // extractor ran, so an unauthorized caller never reaches this line.
    let axum::Json(request) = extraction.map_err(RetentionHttpError::from)?;
    let outcome = parse_outcome(&request)?;
    let input = RetentionExecutionResultInput {
        attempt_id: RetentionExecutionAttemptId::new(request.attempt_id),
        sanitized_plan: request.sanitized_plan,
        target_selection_digest: request.target_selection_digest,
        completed_at_millis: request.completed_at_millis,
        outcome: Some(outcome),
        failure_reason: request.failure_reason,
    };
    let decision = state
        .1
        .submit(&authorization, input)
        .await
        .map_err(RetentionHttpError::from_api)?;
    let (decision_name, outcome) = match decision {
        RetentionOrchestrationSubmissionDecision::Recorded => ("Recorded", outcome),
        RetentionOrchestrationSubmissionDecision::AlreadyCompleted { outcome } => {
            ("AlreadyCompleted", outcome)
        }
    };
    Ok((
        axum::http::StatusCode::CREATED,
        axum::Json(json!({"decision": decision_name, "outcome": outcome.as_str()})),
    ))
}

type TransportState = Arc<(
    TrustedHostAuthorizationExtractor,
    RetentionOrchestrationApi,
    RetentionAuditProjection,
)>;

impl RetentionAuditPageQueryDto {
    fn into_domain(self) -> crate::contracts::ports::RetentionAuditPageQuery {
        crate::contracts::ports::RetentionAuditPageQuery {
            cursor: self.cursor.map(|token| RetentionAuditCursor { token }),
            page_size: self.page_size,
        }
    }
}

fn require_authorized(
    extractor: TrustedHostAuthorizationExtractor,
) -> Result<TrustedHostAuthorization, RetentionHttpError> {
    match extractor {
        TrustedHostAuthorizationExtractor::Authorized => Ok(TrustedHostAuthorization::authorized()),
        TrustedHostAuthorizationExtractor::Unauthorized => Err(RetentionHttpError::unauthorized()),
    }
}

fn parse_outcome(
    request: &RetentionOutcomeRequestDto,
) -> Result<RetentionExecutionOutcome, RetentionHttpError> {
    let outcome = match request.outcome.as_str() {
        "Succeeded" => RetentionExecutionOutcome::Succeeded,
        "Failed" => RetentionExecutionOutcome::Failed,
        "Unknown" => RetentionExecutionOutcome::Unknown,
        _ => return Err(RetentionHttpError::invalid_request()),
    };
    match (&request.failure_reason, outcome) {
        (Some(_), RetentionExecutionOutcome::Failed) => Ok(outcome),
        (None, RetentionExecutionOutcome::Failed) => Err(RetentionHttpError::invalid_request()),
        (Some(_), _) => Err(RetentionHttpError::invalid_request()),
        (None, _) => Ok(outcome),
    }
}

fn state_name(state: RetentionOrchestrationState) -> &'static str {
    match state {
        RetentionOrchestrationState::Reserved => "Reserved",
        RetentionOrchestrationState::Completed => "Completed",
        RetentionOrchestrationState::Unknown => "Unknown",
    }
}

#[derive(Debug)]
struct RetentionHttpError {
    status: axum::http::StatusCode,
    body: RetentionOrchestrationErrorResponseDto,
}

impl RetentionHttpError {
    fn unauthorized() -> Self {
        Self {
            status: axum::http::StatusCode::UNAUTHORIZED,
            body: RetentionOrchestrationErrorResponseDto {
                error: "unauthorized",
            },
        }
    }

    fn invalid_request() -> Self {
        Self {
            status: axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            body: RetentionOrchestrationErrorResponseDto {
                error: "invalid_request",
            },
        }
    }

    fn not_found() -> Self {
        Self {
            status: axum::http::StatusCode::NOT_FOUND,
            body: RetentionOrchestrationErrorResponseDto { error: "not_found" },
        }
    }

    fn from_api(error: super::retention_orchestration_api::RetentionOrchestrationApiError) -> Self {
        match error {
            super::retention_orchestration_api::RetentionOrchestrationApiError::Orchestration(
                super::retention_orchestration_host::RetentionOrchestrationHostError::Repository(
                    crate::contracts::errors::StorageError::RetentionBindingConflict,
                ),
            ) => Self {
                status: axum::http::StatusCode::CONFLICT,
                body: RetentionOrchestrationErrorResponseDto {
                    error: "binding_conflict",
                },
            },
            _ => Self {
                status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
                body: RetentionOrchestrationErrorResponseDto {
                    error: "service_unavailable",
                },
            },
        }
    }

    fn from_audit(error: RetentionAuditProjectionError) -> Self {
        match error {
            RetentionAuditProjectionError::Repository(StorageError::PreconditionFailed {
                ..
            }) => Self::invalid_request(),
            RetentionAuditProjectionError::Repository(StorageError::Corrupt { .. }) => Self {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                body: RetentionOrchestrationErrorResponseDto {
                    error: "service_unavailable",
                },
            },
            RetentionAuditProjectionError::Repository(_) => Self {
                status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
                body: RetentionOrchestrationErrorResponseDto {
                    error: "service_unavailable",
                },
            },
        }
    }
}

impl axum::response::IntoResponse for RetentionHttpError {
    fn into_response(self) -> axum::response::Response {
        (self.status, axum::Json(self.body)).into_response()
    }
}

impl From<axum::extract::rejection::JsonRejection> for RetentionHttpError {
    fn from(_: axum::extract::rejection::JsonRejection) -> Self {
        Self {
            status: axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            body: RetentionOrchestrationErrorResponseDto {
                error: "invalid_json",
            },
        }
    }
}

/// Returns the machine-readable trusted-host retention orchestration schema.
pub fn retention_orchestration_api_schema() -> serde_json::Value {
    json!(RetentionOrchestrationSchemaResponseDto {
        api_version: RETENTION_ORCHESTRATION_API_VERSION,
        schema: serde_json::from_str(RETENTION_ORCHESTRATION_API_SCHEMA)
            .expect("retention orchestration schema is valid JSON"),
    })
}
