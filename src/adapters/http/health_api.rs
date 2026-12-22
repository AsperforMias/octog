// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Axum health protocol boundary.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};

use crate::contracts::ports::{ServiceHealth, TaskManagement};

/// Identity the `/healthz` response reports (RFC 0269 §1): the crate version, the build commit
/// (`unknown` when it was not embedded as 40 lowercase hex characters) and the boot identity of
/// this process start. The composition root supplies the values; the adapter only reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    /// Crate version.
    pub version: &'static str,
    /// Build commit or `unknown`.
    pub commit: &'static str,
    /// Boot identity of this process start.
    pub boot_id: &'static str,
}

/// Creates the `/healthz` and `/readyz` routes.
///
/// `/healthz` proves the process can execute a route and reports its identity: version, build
/// commit and the boot identity of this process start (RFC 0269 §1). It says nothing about
/// storage. `/readyz` delegates to the runtime health Port, so a storage failure cannot masquerade
/// as readiness.
pub fn health_router(health: Arc<dyn ServiceHealth>, identity: ProcessIdentity) -> Router {
    Router::new()
        .route("/healthz", get(live))
        .route("/readyz", get(ready))
        .with_state(HealthState { health, identity })
}

/// Combines Task routes and health routes into one service router.
pub fn service_router(
    task_manager: Arc<dyn TaskManagement>,
    health: Arc<dyn ServiceHealth>,
    identity: ProcessIdentity,
) -> Router {
    crate::adapters::http::task_router(task_manager).merge(health_router(health, identity))
}

/// The four fields of RFC 0269 §1, in that order.
#[derive(serde::Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    commit: &'static str,
    boot_id: &'static str,
}

/// Shared state of the two health routes.
#[derive(Clone)]
struct HealthState {
    health: Arc<dyn ServiceHealth>,
    identity: ProcessIdentity,
}

async fn live(State(state): State<HealthState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: state.identity.version,
        commit: state.identity.commit,
        boot_id: state.identity.boot_id,
    })
}

async fn ready(State(state): State<HealthState>) -> Response {
    match state.health.ready().await {
        Ok(()) => (StatusCode::OK, Json(ReadyResponse { ready: true })).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ReadyResponse { ready: false }),
        )
            .into_response(),
    }
}

#[derive(serde::Serialize)]
struct ReadyResponse {
    ready: bool,
}
