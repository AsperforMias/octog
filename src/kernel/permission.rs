// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Permission policy.
//!
//! Phase 1 has no approval flow yet — `ApprovalControl` arrives with the runtime in a later phase —
//! so the only honest policy is **deny every tool call**. The alternative, allowing calls because
//! "nothing enforces the decision yet", would make an agent able to write files unattended while
//! every log line claims a gate exists. Denying keeps the failure visible and safe: the agent runs,
//! the conversation works, and the first tool call fails with a reason that names the missing
//! policy.

use async_trait::async_trait;

use crate::contracts::errors::PermissionError;
use crate::contracts::permissions::{PermissionDecision, PermissionRequest};
use crate::contracts::ports::PermissionHandler;

/// Denies every tool call until an approval policy exists (fail-closed).
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAllTools;

#[async_trait]
impl PermissionHandler for DenyAllTools {
    async fn decide(
        &self,
        request: &PermissionRequest,
    ) -> Result<PermissionDecision, PermissionError> {
        Ok(PermissionDecision::Deny {
            reason: format!(
                "tool `{}` denied: no approval policy is configured in this phase",
                request.normalized_tool_name
            ),
        })
    }
}
