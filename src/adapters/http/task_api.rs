// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Axum protocol boundary for the Task management API.

use std::sync::Arc;

use super::protocol::{
    API_VERSION, CancelTaskRequestDto, CreateTaskRequestDto, ErrorResponseDto, SchemaResponseDto,
    TaskResponseDto,
};
use crate::contracts::errors::{StorageError, TaskError};
use crate::contracts::models::TaskId;
use crate::contracts::ports::TaskManagement;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};

/// Creates Task routes over the runtime service.
pub fn router(task_manager: Arc<dyn TaskManagement>) -> Router {
    Router::new()
        .route("/api/tasks", get(list_tasks).post(create_task_route))
        .route("/api/tasks/{task_id}", get(get_task))
        .route("/api/tasks/{task_id}/cancel", post(cancel_task_route))
        .route("/api/schema/tasks", get(task_schema))
        .fallback(not_found)
        .with_state(task_manager)
}

async fn not_found() -> (StatusCode, Json<ErrorResponseDto>) {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponseDto { error: "not_found" }),
    )
}

async fn task_schema() -> Json<SchemaResponseDto> {
    Json(SchemaResponseDto {
        api_version: API_VERSION,
        schema: serde_json::from_str(super::protocol::TASK_API_SCHEMA)
            .expect("task API schema is valid JSON"),
    })
}

async fn create_task_route(
    State(task_manager): State<Arc<dyn TaskManagement>>,
    request: Request,
) -> Result<(StatusCode, Json<TaskResponseDto>), CreateTaskError> {
    let Json(request) = Json::<CreateTaskRequestDto>::from_request(request, &())
        .await
        .map_err(CreateTaskError::from_json_rejection)?;
    let task = task_manager
        .create_task(TaskId::new(request.task_id), request.created_at_millis)
        .await?;
    Ok((StatusCode::CREATED, Json(task_response(task))))
}

async fn list_tasks(
    State(task_manager): State<Arc<dyn TaskManagement>>,
) -> Result<Json<Vec<TaskResponseDto>>, TaskApiError> {
    let tasks = task_manager.list_tasks().await?;
    Ok(Json(tasks.into_iter().map(task_response).collect()))
}

async fn get_task(
    State(task_manager): State<Arc<dyn TaskManagement>>,
    Path(task_id): Path<String>,
) -> Result<Json<TaskResponseDto>, TaskApiError> {
    let task = task_manager.get_task(&TaskId::new(task_id)).await?;
    Ok(Json(task_response(task)))
}

async fn cancel_task_route(
    State(task_manager): State<Arc<dyn TaskManagement>>,
    Path(task_id): Path<String>,
    request: Request,
) -> Result<Json<TaskResponseDto>, CancelTaskError> {
    let Json(request) = Json::<CancelTaskRequestDto>::from_request(request, &())
        .await
        .map_err(CancelTaskError::from_json_rejection)?;
    let task = task_manager
        .cancel_task(&TaskId::new(task_id), request.cancelled_at_millis)
        .await?;
    Ok(Json(task_response(task)))
}

fn task_response(task: crate::contracts::ports::TaskRecord) -> TaskResponseDto {
    TaskResponseDto {
        task_id: task.task_id.as_str().to_string(),
        status: task.status.as_str().to_string(),
        created_at_millis: task.created_at_millis,
        updated_at_millis: task.updated_at_millis,
    }
}

#[derive(Debug)]
struct TaskApiError {
    status: StatusCode,
    body: ErrorResponseDto,
}

impl TaskApiError {
    fn from_json_rejection(_: JsonRejection) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: ErrorResponseDto {
                error: "invalid_json",
            },
        }
    }
}

impl CreateTaskError {
    fn from_json_rejection(rejection: JsonRejection) -> Self {
        Self(TaskApiError::from_json_rejection(rejection))
    }
}

#[derive(Debug)]
struct CreateTaskError(TaskApiError);

impl From<TaskError> for CreateTaskError {
    fn from(error: TaskError) -> Self {
        Self(TaskApiError::from(error))
    }
}

impl From<JsonRejection> for CreateTaskError {
    fn from(rejection: JsonRejection) -> Self {
        Self(TaskApiError::from_json_rejection(rejection))
    }
}

impl IntoResponse for CreateTaskError {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

#[derive(Debug)]
struct CancelTaskError(TaskApiError);

impl From<TaskError> for CancelTaskError {
    fn from(error: TaskError) -> Self {
        Self(TaskApiError::from(error))
    }
}

impl From<JsonRejection> for CancelTaskError {
    fn from(rejection: JsonRejection) -> Self {
        Self(TaskApiError::from_json_rejection(rejection))
    }
}

impl CancelTaskError {
    fn from_json_rejection(rejection: JsonRejection) -> Self {
        Self(TaskApiError::from_json_rejection(rejection))
    }
}

impl IntoResponse for CancelTaskError {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

impl From<TaskError> for TaskApiError {
    fn from(error: TaskError) -> Self {
        match error {
            TaskError::InvalidRequest { .. } | TaskError::IllegalTransition { .. } => Self {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                body: ErrorResponseDto {
                    error: "invalid_task_request",
                },
            },
            TaskError::Storage(StorageError::NotFound { .. }) => Self {
                status: StatusCode::NOT_FOUND,
                body: ErrorResponseDto {
                    error: "task_not_found",
                },
            },
            TaskError::Storage(StorageError::Conflict { .. }) => Self {
                status: StatusCode::CONFLICT,
                body: ErrorResponseDto {
                    error: "task_conflict",
                },
            },
            _ => Self {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: ErrorResponseDto {
                    error: "task_service_unavailable",
                },
            },
        }
    }
}

impl IntoResponse for TaskApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}
