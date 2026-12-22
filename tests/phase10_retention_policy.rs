// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 10 retention-policy contract acceptance tests (spec §17.10).

use octog::contracts::errors::OperationRetentionError;
use octog::contracts::models::{OperationRetentionAction, OperationRetentionWindowOrigin};
use octog::contracts::ports::OperationRetentionPolicyInput;

fn valid_input() -> OperationRetentionPolicyInput {
    OperationRetentionPolicyInput {
        retention_duration_millis: 1_000,
        window_origin: OperationRetentionWindowOrigin::InjectedClock {
            timestamp_millis: 42,
        },
        action: Some(OperationRetentionAction::EraseReferencedPayloads),
    }
}

#[test]
fn valid_policy_preserves_fields_and_endpoint() {
    let policy = valid_input().validate().unwrap();

    assert_eq!(policy.retention_duration_millis(), 1_000);
    assert_eq!(
        policy.window_origin(),
        OperationRetentionWindowOrigin::InjectedClock {
            timestamp_millis: 42
        }
    );
    assert_eq!(policy.window_endpoint_millis(), 1_042);
    assert_eq!(
        policy.action(),
        OperationRetentionAction::EraseReferencedPayloads
    );
}

#[test]
fn zero_duration_is_rejected() {
    let mut input = valid_input();
    input.retention_duration_millis = 0;

    assert_eq!(
        input.validate(),
        Err(OperationRetentionError::NonPositiveDuration)
    );
}

#[test]
fn endpoint_overflow_is_rejected() {
    let mut input = valid_input();
    input.window_origin = OperationRetentionWindowOrigin::PersistedReviewTime {
        timestamp_millis: i64::MAX as u64,
    };
    input.retention_duration_millis = 1;

    assert_eq!(
        input.validate(),
        Err(OperationRetentionError::EndpointOutOfRange)
    );
}

#[test]
fn out_of_range_origin_is_rejected() {
    let mut input = valid_input();
    input.window_origin = OperationRetentionWindowOrigin::InjectedClock {
        timestamp_millis: u64::MAX,
    };

    assert_eq!(
        input.validate(),
        Err(OperationRetentionError::OriginOutOfRange)
    );
}

#[test]
fn missing_action_is_rejected_without_noop_interpretation() {
    let mut input = valid_input();
    input.action = None;

    assert_eq!(
        input.validate(),
        Err(OperationRetentionError::MissingAction)
    );
}

#[test]
fn identical_inputs_produce_identical_results() {
    let first = valid_input().validate();
    let second = valid_input().validate();

    assert_eq!(first, second);
}

#[test]
fn identical_invalid_inputs_produce_identical_errors() {
    let mut first = valid_input();
    first.retention_duration_millis = 0;
    let mut second = valid_input();
    second.retention_duration_millis = 0;

    assert_eq!(first.validate(), second.validate());
}

#[test]
fn invalid_policy_is_rejected_before_planning_boundary() {
    let mut input = valid_input();
    input.action = None;

    let mut boundary_entries = 0;
    let result = input.validate().inspect(|_policy| boundary_entries += 1);

    assert_eq!(result, Err(OperationRetentionError::MissingAction));
    assert_eq!(boundary_entries, 0);
}
