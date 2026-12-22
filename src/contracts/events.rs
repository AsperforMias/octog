// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Event contracts.
//!
//! [`AgentEvent`] describes execution events of an Agent Session; [`DomainEvent`] describes
//! domain state changes such as Task and approval transitions. The two carry different
//! semantics and must not be mixed, and neither may degrade into
//! `kind: String + payload: serde_json::Value` (spec §4.1).

use serde::{Deserialize, Serialize};

use super::models::{ApprovalId, SessionId, TaskId, TaskStatus, Track};

/// Execution event of an Agent Session.
///
/// Event types are fixed at compile time; adapters translate raw ACP or model-API events into
/// them. Serialization uses an internal tag (the `type` field) so the persisted form stays
/// stable, can evolve per variant, and never carries free-form JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// Incremental text output.
    TextDelta {
        /// Text appended by this event.
        text: String,
    },
    /// Incremental reasoning/thought summary output (not every Engine provides it).
    ThoughtDelta {
        /// Reasoning summary appended by this event.
        text: String,
    },
    /// A tool call started.
    ToolStarted {
        /// Engine-side tool call identifier, used to pair with [`AgentEvent::ToolCompleted`].
        call_id: String,
        /// Normalized tool name. Permission decisions read this field only, never the raw name.
        normalized_name: String,
    },
    /// A tool call finished.
    ToolCompleted {
        /// Same call identifier as [`AgentEvent::ToolStarted`].
        call_id: String,
        /// Whether the call succeeded.
        ok: bool,
    },
    /// One turn completed normally.
    Completed,
    /// One turn failed.
    Failed {
        /// Failure reason for logs and operations (must contain no credentials or prompt content).
        message: String,
    },
}

impl AgentEvent {
    /// Whether this event ends a turn.
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed { .. })
    }

    /// Stable event type name, used for log and metric labels.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::TextDelta { .. } => "text_delta",
            Self::ThoughtDelta { .. } => "thought_delta",
            Self::ToolStarted { .. } => "tool_started",
            Self::ToolCompleted { .. } => "tool_completed",
            Self::Completed => "completed",
            Self::Failed { .. } => "failed",
        }
    }
}

/// Domain state-change event.
///
/// Kept separate from [`AgentEvent`] because the consumers and persistence targets differ:
/// domain events go into the Task event ledger and commit in the same transaction as the
/// state change (Phase 4), while session events are only used for streaming display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DomainEvent {
    /// A Task status transition happened.
    TaskStatusChanged {
        /// The Task that transitioned.
        task_id: TaskId,
        /// Status before the transition.
        from: TaskStatus,
        /// Status after the transition.
        to: TaskStatus,
    },
    /// A Task needs human approval.
    ApprovalRequested {
        /// The Task that requested approval.
        task_id: TaskId,
        /// Identifier of this approval; later grant/deny decisions reference it.
        approval_id: ApprovalId,
    },
    /// A human decided on an approval.
    ApprovalResolved {
        /// The Task that requested approval.
        task_id: TaskId,
        /// Identifier of this approval.
        approval_id: ApprovalId,
        /// Whether it was granted.
        granted: bool,
    },
    /// The configured Engine was unavailable at Session creation, so another one was used.
    ///
    /// Emitted only on the creation path: a Session that already exists is never moved to another
    /// Engine (spec §2.2, RFC 0012 §3). Carries no prompt content and no credentials.
    EngineFallback {
        /// The Session that got the fallback Engine.
        session_id: SessionId,
        /// Track the Session belongs to.
        track: Track,
        /// Engine the routing configuration asked for.
        requested: String,
        /// Engine actually used.
        used: String,
        /// Why the requested Engine was replaced.
        reason: String,
    },
}
