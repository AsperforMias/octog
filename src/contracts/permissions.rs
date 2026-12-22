// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Permission contracts (spec §4.4).
//!
//! Permission decisions must be based on the **normalized tool name**, never on the raw name
//! supplied by the Engine: raw names can be forged or disagree with the actual tool, so the
//! normalized name is the only trustworthy input.

use serde::{Deserialize, Serialize};

use super::models::{SessionId, TaskId, Track};

/// Result of a single permission decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PermissionDecision {
    /// Allowed for this call only.
    AllowOnce,
    /// Denied, with a reason that can be recorded.
    Deny {
        /// Denial reason (for logs; must not contain sensitive parts of the raw input).
        reason: String,
    },
}

/// Static permission level of a tool or operation.
///
/// Levels come from the tool registry. `AskHuman` must still go through the approval flow;
/// `HardDeny` is refused in the execution layer, not merely hidden from listings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionLevel {
    /// No human confirmation needed, but the call is still recorded.
    AutoAllow,
    /// Hard denial: not executed even if the Engine insists on calling it.
    HardDeny,
    /// Requires human approval.
    AskHuman,
}

/// A single permission decision request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRequest {
    /// The Session making the call.
    pub session_id: SessionId,
    /// Owning Task; requests from the Interactive Track have no Task.
    pub task_id: Option<TaskId>,
    /// Track that issued the call; determines the locking and approval semantics.
    pub track: Track,
    /// Normalized tool name; permission decisions look at this field only.
    pub normalized_tool_name: String,
    /// Raw input from the Engine (kept verbatim for audit, never written to ordinary logs).
    pub raw_input: String,
    /// Working directory the call runs in.
    pub workdir: String,
    /// MCP server owning the tool (`None` for built-in tools).
    pub mcp_server: Option<String>,
}

impl PermissionRequest {
    /// Whether this request comes from the Background Track.
    pub const fn is_background_track(&self) -> bool {
        matches!(self.track, Track::Task)
    }
}
