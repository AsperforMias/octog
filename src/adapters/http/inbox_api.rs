// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Axum protocol boundary for the Phase 20 Inbox (RFC 0246 section 7).
//!
//! `GET /api/inbox` lists user-visible notice intents newest first. `close` and `ignore` are
//! idempotent manual actions; `ignore` additionally raises the topic's ignore count and never
//! creates an Operation. The response headline is the notice-sanitised headline; nothing here
//! logs it.

use std::collections::HashMap;
use std::sync::Arc;

use super::protocol::ErrorResponseDto;
use crate::contracts::errors::StorageError;
use crate::contracts::notices::{
    INBOX_DEFAULT_PAGE_SIZE, INBOX_MAX_PAGE_SIZE, InboxAction, InboxCursor, NoticeRepository,
};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;

/// Creates the Inbox routes over the notice ledger.
pub fn router(notices: Arc<dyn NoticeRepository>) -> Router {
    Router::new()
        .route("/api/inbox", get(list_inbox))
        .route("/api/inbox/{intent_id}/close", post(close_inbox))
        .route("/api/inbox/{intent_id}/ignore", post(ignore_inbox))
        .with_state(notices)
}

/// One Inbox intent.
#[derive(Debug, Serialize)]
pub struct InboxEntryDto {
    /// Intent identifier used by the manual actions.
    pub intent_id: String,
    /// Topic that produced the intent.
    pub topic_id: String,
    /// `normal` or `urgent`.
    pub urgency: &'static str,
    /// Notice-sanitised headline (RFC 0246 section 6).
    pub headline: String,
    /// Why the intent stayed in the Inbox (`cooldown`, `below_threshold`, `no_channel`, `too_large`).
    pub reason: String,
    /// `inbox` or `closed`.
    pub state: String,
    /// Creation time in epoch milliseconds.
    pub created_at_millis: i64,
}

/// Cursor pointing at the last entry of a page.
#[derive(Debug, Serialize)]
pub struct InboxCursorDto {
    /// `created_at_millis` of the last returned entry.
    pub created_at_millis: i64,
    /// `intent_id` of the last returned entry.
    pub intent_id: String,
}

/// One Inbox page.
#[derive(Debug, Serialize)]
pub struct InboxPageDto {
    /// Entries ordered by `created_at_millis` descending, then `intent_id` descending.
    pub items: Vec<InboxEntryDto>,
    /// Cursor to pass back as `before_created_at_millis` / `before_intent_id`.
    pub next: Option<InboxCursorDto>,
}

async fn list_inbox(
    State(notices): State<Arc<dyn NoticeRepository>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<InboxPageDto>, InboxApiError> {
    let limit = match query.get("limit") {
        None => INBOX_DEFAULT_PAGE_SIZE,
        Some(raw) => raw
            .parse::<u32>()
            .ok()
            .filter(|limit| (1..=INBOX_MAX_PAGE_SIZE).contains(limit))
            .ok_or(InboxApiError::invalid_request())?,
    };
    let before = match (
        query.get("before_created_at_millis"),
        query.get("before_intent_id"),
    ) {
        (None, None) => None,
        (Some(millis), Some(intent_id)) => Some(InboxCursor {
            created_at_millis: millis
                .parse::<i64>()
                .map_err(|_| InboxApiError::invalid_request())?,
            intent_id: intent_id.clone(),
        }),
        _ => return Err(InboxApiError::invalid_request()),
    };
    let page = notices.list_inbox(before.as_ref(), limit).await?;
    Ok(Json(InboxPageDto {
        items: page.entries.iter().map(entry_dto).collect(),
        next: page.next.map(|cursor| InboxCursorDto {
            created_at_millis: cursor.created_at_millis,
            intent_id: cursor.intent_id,
        }),
    }))
}

async fn close_inbox(
    State(notices): State<Arc<dyn NoticeRepository>>,
    Path(intent_id): Path<String>,
) -> Result<Json<InboxEntryDto>, InboxApiError> {
    resolve(notices, intent_id, InboxAction::Close).await
}

async fn ignore_inbox(
    State(notices): State<Arc<dyn NoticeRepository>>,
    Path(intent_id): Path<String>,
) -> Result<Json<InboxEntryDto>, InboxApiError> {
    resolve(notices, intent_id, InboxAction::Ignore).await
}

async fn resolve(
    notices: Arc<dyn NoticeRepository>,
    intent_id: String,
    action: InboxAction,
) -> Result<Json<InboxEntryDto>, InboxApiError> {
    let entry = notices
        .resolve_inbox_intent(&intent_id, action, now_millis())
        .await?;
    let action = match action {
        InboxAction::Close => "close",
        InboxAction::Ignore => "ignore",
    };
    tracing::debug!(intent_id = %entry.intent_id, action, state = %entry.state, "inbox action applied");
    Ok(Json(entry_dto(&entry)))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(i64::MAX)
}

fn entry_dto(entry: &crate::contracts::notices::InboxEntry) -> InboxEntryDto {
    let urgency = match entry.urgency {
        crate::contracts::notices::Urgency::Normal => "normal",
        crate::contracts::notices::Urgency::Urgent => "urgent",
    };
    InboxEntryDto {
        intent_id: entry.intent_id.clone(),
        topic_id: entry.topic_id.clone(),
        urgency,
        headline: entry.headline.clone(),
        reason: entry.reason.clone(),
        state: entry.state.clone(),
        created_at_millis: entry.created_at_millis,
    }
}

#[derive(Debug)]
struct InboxApiError {
    status: StatusCode,
    body: ErrorResponseDto,
}

impl InboxApiError {
    fn invalid_request() -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: ErrorResponseDto {
                error: "invalid_inbox_request",
            },
        }
    }
}

impl From<StorageError> for InboxApiError {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::NotFound { .. } => Self {
                status: StatusCode::NOT_FOUND,
                body: ErrorResponseDto {
                    error: "inbox_not_found",
                },
            },
            StorageError::Conflict { .. } | StorageError::PreconditionFailed { .. } => Self {
                status: StatusCode::CONFLICT,
                body: ErrorResponseDto {
                    error: "inbox_conflict",
                },
            },
            _ => Self {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: ErrorResponseDto {
                    error: "inbox_service_unavailable",
                },
            },
        }
    }
}

impl IntoResponse for InboxApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}
