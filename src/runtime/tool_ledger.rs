// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Fail-closed production boundary for side-effect tool calls.

use async_trait::async_trait;

use crate::contracts::errors::ToolError;
use crate::contracts::ports::{ToolCallOutcome, ToolCallRequest, ToolExecutor};

/// Wraps a tool executor but refuses calls that lack a durable operation binding.
///
/// The current engine request shape does not carry the Attempt, Approval, Session and snapshot
/// context required by the fused Operation Ledger transaction. Production must fail closed until
/// that context exists; silently forwarding the call would create a second production path.
pub struct LedgerBoundToolExecutor;

#[async_trait]
impl ToolExecutor for LedgerBoundToolExecutor {
    async fn execute(&self, request: &ToolCallRequest) -> Result<ToolCallOutcome, ToolError> {
        Err(ToolError::LedgerBindingUnavailable {
            tool: request.normalized_name.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn production_wrapper_fails_closed_without_durable_binding() {
        let executor = LedgerBoundToolExecutor;
        let request = ToolCallRequest {
            call_id: "call".to_string(),
            normalized_name: "mcp__server__tool".to_string(),
            arguments_json: "{}".to_string(),
        };
        assert!(matches!(
            executor.execute(&request).await,
            Err(ToolError::LedgerBindingUnavailable { .. })
        ));
    }
}
