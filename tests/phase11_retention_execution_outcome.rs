// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 11 retention execution result contract tests (spec section 17.11).

use octog::contracts::errors::OperationRetentionError;
use octog::contracts::models::{RetentionExecutionAttemptId, RetentionExecutionOutcome};
use octog::contracts::ports::RetentionExecutionResultInput;

fn valid_input() -> RetentionExecutionResultInput {
    RetentionExecutionResultInput {
        attempt_id: RetentionExecutionAttemptId::new("attempt"),
        sanitized_plan: "{\"target_shape\":\"HostHeldPayloadReferences\"}".to_owned(),
        target_selection_digest: "digest".to_owned(),
        completed_at_millis: 42,
        outcome: Some(RetentionExecutionOutcome::Succeeded),
        failure_reason: None,
    }
}

#[test]
fn valid_result_passes_validation() {
    valid_input().validate().expect("valid result must pass");
}

#[test]
fn blank_attempt_id_is_rejected() {
    let mut input = valid_input();
    input.attempt_id = RetentionExecutionAttemptId::new(" \t ");
    assert_eq!(
        input.validate(),
        Err(OperationRetentionError::InvalidExecutionField {
            field: "attempt_id",
            reason: "must not be empty or blank".to_owned(),
        })
    );
}

#[test]
fn oversized_digest_is_rejected() {
    let mut input = valid_input();
    input.target_selection_digest = "x".repeat(257);
    assert!(matches!(
        input.validate(),
        Err(OperationRetentionError::InvalidExecutionField { field, .. }) if field == "target_selection_digest"
    ));
}

#[test]
fn missing_outcome_is_never_success() {
    let mut input = valid_input();
    input.outcome = None;
    assert_eq!(
        input.validate(),
        Err(OperationRetentionError::MissingExecutionOutcome)
    );
}

#[test]
fn timestamp_must_fit_epoch_milliseconds() {
    let mut input = valid_input();
    input.completed_at_millis = 0;
    assert_eq!(
        input.validate(),
        Err(OperationRetentionError::ExecutionTimestampOutOfRange)
    );

    input = valid_input();
    input.completed_at_millis = i64::MAX as u64 + 1;
    assert_eq!(
        input.validate(),
        Err(OperationRetentionError::ExecutionTimestampOutOfRange)
    );
}

#[test]
fn outcome_boundary_accepts_only_the_three_defined_values() {
    let allowed = ["Succeeded", "Failed", "Unknown"];
    for value in allowed {
        let parsed = RetentionExecutionOutcome::parse(value)
            .unwrap_or_else(|| panic!("{value} must be accepted"));
        assert_eq!(parsed.as_str(), value);
    }
    assert!(RetentionExecutionOutcome::parse("").is_none());
    assert!(RetentionExecutionOutcome::parse("Success").is_none());
}

#[test]
fn failed_result_requires_sanitized_failure_reason() {
    let mut input = valid_input();
    input.outcome = Some(RetentionExecutionOutcome::Failed);
    assert_eq!(
        input.validate(),
        Err(OperationRetentionError::MissingExecutionFailureReason)
    );

    input.failure_reason = Some("sanitized failure evidence reference".to_owned());
    input
        .validate()
        .expect("failed result with evidence must pass");
}

#[test]
fn non_failed_result_rejects_failure_reason() {
    let mut input = valid_input();
    input.failure_reason = Some("sanitized failure evidence reference".to_owned());
    assert_eq!(
        input.validate(),
        Err(OperationRetentionError::UnexpectedExecutionFailureReason)
    );
}
