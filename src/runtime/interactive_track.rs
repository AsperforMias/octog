// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Interactive Track enforcement and Task dispatch.

use std::sync::Arc;

use crate::contracts::errors::AgentError;
use crate::contracts::models::SessionId;
use crate::contracts::ports::{ExecutionEnginePort, ToolCallRequest, ToolExecutor};
use crate::kernel::tool_registry::InternalToolRegistry;
use crate::runtime::background_track::{BackgroundTrack, TaskSpec};
use crate::runtime::chat_pool::{ChatPrompt, ChatSessionPool};

/// Interactive Track with a read-only tool boundary.
pub struct InteractiveTrack {
    sessions: ChatSessionPool,
    registry: Arc<InternalToolRegistry>,
    tools: Arc<dyn ToolExecutor>,
    background_track: Option<BackgroundTrack>,
}

impl InteractiveTrack {
    /// Creates an Interactive Track; Task dispatch is disabled until [`Self::with_background_track`] is used.
    pub fn new(
        engine: Arc<dyn ExecutionEnginePort>,
        workdir: String,
        registry: InternalToolRegistry,
        tools: Arc<dyn ToolExecutor>,
    ) -> Self {
        Self {
            sessions: ChatSessionPool::new(engine, workdir),
            registry: Arc::new(registry),
            tools,
            background_track: None,
        }
    }

    /// Enables dispatch of side-effecting work to the Background Track.
    pub fn with_background_track(mut self, background_track: BackgroundTrack) -> Self {
        self.background_track = Some(background_track);
        self
    }

    /// Sends an interactive prompt through the Session pool.
    pub async fn prompt(
        &self,
        session_id: SessionId,
        input: String,
    ) -> Result<ChatPrompt, AgentError> {
        self.sessions.prompt(session_id, input).await
    }

    /// Dispatches one background Task.
    pub fn dispatch_task(
        &self,
        spec: TaskSpec,
    ) -> Result<crate::runtime::background_track::TaskHandle, AgentError> {
        let track =
            self.background_track
                .as_ref()
                .ok_or_else(|| AgentError::EngineUnavailable {
                    reason: "chat track has no task track".to_string(),
                })?;
        track.submit(spec)
    }

    /// Executes only a Chat-visible, non-side-effecting tool.
    pub async fn execute_tool(&self, request: &ToolCallRequest) -> Result<(), AgentError> {
        let Some(spec) = self.registry.get(&request.normalized_name) else {
            return Err(AgentError::Permission(
                crate::contracts::errors::PermissionError::InvalidToolName {
                    name: request.normalized_name.clone(),
                    reason: "tool is not registered".to_string(),
                },
            ));
        };
        if !spec.allows_track(crate::contracts::models::Track::Chat)
            || spec.side_effect != crate::kernel::tool_registry::SideEffect::None
        {
            return Err(AgentError::Permission(
                crate::contracts::errors::PermissionError::Denied {
                    tool: request.normalized_name.clone(),
                    reason: "chat track only permits read-only chat tools".to_string(),
                },
            ));
        }
        self.tools
            .execute(request)
            .await
            .map(|_| ())
            .map_err(|error| AgentError::EngineUnavailable {
                reason: error.to_string(),
            })
    }
}
