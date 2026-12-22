// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic Operation Review retention planning (spec Phase 10).

use serde::Serialize;

use crate::contracts::errors::OperationRetentionError;
use crate::contracts::models::{OperationRetentionAction, OperationRetentionWindowOrigin};
use crate::contracts::ports::OperationRetentionPolicyInput;

/// Sanitized category targeted by a retention erasure plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum OperationRetentionTargetCategory {
    /// Payload references belonging to reviewed Operations.
    ReviewedOperationReferencedPayloads,
}

impl OperationRetentionTargetCategory {
    /// Stable sanitized string used by host inspection.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReviewedOperationReferencedPayloads => "ReviewedOperationReferencedPayloads",
        }
    }
}

/// Sanitized target shape for host-owned erasure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum OperationRetentionTargetShape {
    /// Host-held references; authoritative ledger records are not targets.
    HostHeldPayloadReferences,
}

/// Sanitized source category of a plan's retention-window origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum OperationRetentionWindowOriginKind {
    /// The origin timestamp came from the Runtime's injected clock.
    InjectedClock,
    /// The origin timestamp came from an immutable persisted review time.
    PersistedReviewTime,
}

impl OperationRetentionWindowOriginKind {
    /// Stable sanitized string used by host inspection.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InjectedClock => "InjectedClock",
            Self::PersistedReviewTime => "PersistedReviewTime",
        }
    }
}

impl OperationRetentionTargetShape {
    /// Stable sanitized string used by host inspection.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostHeldPayloadReferences => "HostHeldPayloadReferences",
        }
    }
}

/// Deterministic, sanitized instruction describing host-owned erasure work.
///
/// The plan deliberately contains no target identifiers, credentials, authorization context,
/// evidence bodies, prompts, model output, session records, paths, reviewer identities, or
/// execution results. It never carries permission to mutate ledger facts or Task state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OperationRetentionErasurePlan {
    /// Controlled payload-reference category selected by the only supported action.
    target_category: OperationRetentionTargetCategory,
    /// Validated retention-window origin.
    window_origin_kind: OperationRetentionWindowOriginKind,
    /// Epoch-millisecond origin timestamp copied without transformation.
    window_origin_millis: u64,
    /// Representable epoch-millisecond endpoint computed during policy validation.
    window_endpoint_millis: u64,
    /// Shape the host must use when selecting and erasing its own targets.
    target_shape: OperationRetentionTargetShape,
}

impl OperationRetentionErasurePlan {
    /// Returns the controlled target category.
    pub const fn target_category(&self) -> OperationRetentionTargetCategory {
        self.target_category
    }

    /// Returns the sanitized kind of the plan's retention-window origin.
    pub const fn window_origin_kind(&self) -> OperationRetentionWindowOriginKind {
        self.window_origin_kind
    }

    /// Returns the validated epoch-millisecond window origin.
    pub const fn window_origin_millis(&self) -> u64 {
        self.window_origin_millis
    }

    /// Returns the validated epoch-millisecond window endpoint.
    pub const fn window_endpoint_millis(&self) -> u64 {
        self.window_endpoint_millis
    }

    /// Returns the shape the trusted host must use for its own target selection.
    pub const fn target_shape(&self) -> OperationRetentionTargetShape {
        self.target_shape
    }
}

/// ```compile_fail,E0451
/// let input = octog::contracts::ports::OperationRetentionPolicyInput {
///     retention_duration_millis: 1,
///     window_origin: octog::contracts::models::OperationRetentionWindowOrigin::InjectedClock {
///         timestamp_millis: 0,
///     },
///     action: Some(octog::contracts::models::OperationRetentionAction::EraseReferencedPayloads),
/// };
/// let plan = octog::runtime::operation_retention_host::OperationRetentionHostService::plan(input).unwrap();
/// let _direct = octog::runtime::operation_retention_host::OperationRetentionErasurePlan {
///     target_category: plan.target_category(),
///     window_origin_kind: plan.window_origin_kind(),
///     window_origin_millis: plan.window_origin_millis(),
///     window_endpoint_millis: plan.window_endpoint_millis(),
///     target_shape: plan.target_shape(),
/// };
/// ```
/// ```
/// let input = octog::contracts::ports::OperationRetentionPolicyInput {
///     retention_duration_millis: 1,
///     window_origin: octog::contracts::models::OperationRetentionWindowOrigin::InjectedClock {
///         timestamp_millis: 0,
///     },
///     action: Some(octog::contracts::models::OperationRetentionAction::EraseReferencedPayloads),
/// };
/// let plan = octog::runtime::operation_retention_host::OperationRetentionHostService::plan(input).unwrap();
/// assert_eq!(plan.target_category().as_str(), "ReviewedOperationReferencedPayloads");
/// assert_eq!(plan.target_shape().as_str(), "HostHeldPayloadReferences");
/// ```
/// Fail-closed trusted-host boundary for planning Operation payload retention.
pub struct OperationRetentionHostService;

impl OperationRetentionHostService {
    /// Creates the pure planning boundary.
    pub const fn new() -> Self {
        Self
    }

    /// Maps an already-validated policy to its deterministic plan without any side effect.
    ///
    /// A missing or unsupported action is a validation-time failure; it never becomes an empty
    /// plan or a no-op. The only currently controlled action selects reviewed Operation payload
    /// references while requiring the host to retain minimum audit fields.
    pub fn plan(
        policy_input: OperationRetentionPolicyInput,
    ) -> Result<OperationRetentionErasurePlan, OperationRetentionHostError> {
        let policy = policy_input.validate()?;
        match policy.action() {
            OperationRetentionAction::EraseReferencedPayloads => {}
        }

        let (window_origin_kind, window_origin_millis) = match policy.window_origin() {
            OperationRetentionWindowOrigin::InjectedClock { timestamp_millis } => (
                OperationRetentionWindowOriginKind::InjectedClock,
                timestamp_millis,
            ),
            OperationRetentionWindowOrigin::PersistedReviewTime { timestamp_millis } => (
                OperationRetentionWindowOriginKind::PersistedReviewTime,
                timestamp_millis,
            ),
        };

        Ok(OperationRetentionErasurePlan {
            target_category: OperationRetentionTargetCategory::ReviewedOperationReferencedPayloads,
            window_origin_kind,
            window_origin_millis,
            window_endpoint_millis: policy.window_endpoint_millis(),
            target_shape: OperationRetentionTargetShape::HostHeldPayloadReferences,
        })
    }
}

impl Default for OperationRetentionHostService {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for OperationRetentionHostService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("OperationRetentionHostService")
    }
}

/// Failures of the trusted-host retention boundary.
#[derive(Debug, thiserror::Error)]
pub enum OperationRetentionHostError {
    /// Policy validation failed before planning or any boundary call.
    #[error(transparent)]
    InvalidPolicy(#[from] OperationRetentionError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy_input() -> OperationRetentionPolicyInput {
        OperationRetentionPolicyInput {
            retention_duration_millis: 1_000,
            window_origin: OperationRetentionWindowOrigin::PersistedReviewTime {
                timestamp_millis: 42,
            },
            action: Some(OperationRetentionAction::EraseReferencedPayloads),
        }
    }

    #[test]
    fn identical_policies_have_identical_plans_and_selections() {
        let first = OperationRetentionHostService::plan(policy_input()).unwrap();
        let second = OperationRetentionHostService::plan(policy_input()).unwrap();

        assert_eq!(first, second);
        assert_eq!(
            first.target_category(),
            OperationRetentionTargetCategory::ReviewedOperationReferencedPayloads
        );
        assert_eq!(
            first.target_shape(),
            OperationRetentionTargetShape::HostHeldPayloadReferences
        );
    }

    #[test]
    fn plan_inspection_contains_only_sanitized_shape_fields() {
        let plan = OperationRetentionHostService::plan(policy_input()).unwrap();
        let inspection = serde_json::to_value(plan).unwrap();

        assert_eq!(
            inspection,
            json!({
                "target_category": "ReviewedOperationReferencedPayloads",
                "window_origin_kind": "PersistedReviewTime",
                "window_origin_millis": 42,
                "window_endpoint_millis": 1_042,
                "target_shape": "HostHeldPayloadReferences"
            })
        );
    }

    #[test]
    fn invalid_policy_produces_no_plan() {
        let mut invalid = policy_input();
        invalid.action = None;

        let error =
            OperationRetentionHostService::plan(invalid).expect_err("invalid policy must fail");

        assert!(matches!(
            error,
            OperationRetentionHostError::InvalidPolicy(OperationRetentionError::MissingAction)
        ));
    }
}
