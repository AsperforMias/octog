// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 12 trusted-host orchestration contract tests (spec section 17.12).

use octog::contracts::errors::OperationRetentionError;
use octog::contracts::models::RetentionExecutionAttemptId;
use octog::contracts::ports::RetentionOrchestrationRequest;

fn valid_request() -> RetentionOrchestrationRequest {
    RetentionOrchestrationRequest {
        attempt_id: RetentionExecutionAttemptId::new("attempt"),
        sanitized_plan: "HostHeldPayloadReferences".to_owned(),
        target_selection_digest: "target-digest".to_owned(),
    }
}

#[test]
fn valid_request_passes_validation() {
    valid_request().validate().expect("valid request");
}

#[test]
fn blank_attempt_id_is_rejected() {
    let mut request = valid_request();
    request.attempt_id = RetentionExecutionAttemptId::new(" \t ");
    assert_eq!(
        request.validate(),
        Err(OperationRetentionError::InvalidExecutionField {
            field: "attempt_id",
            reason: "must not be empty or blank".to_owned(),
        })
    );
}

#[test]
fn blank_plan_is_rejected() {
    let mut request = valid_request();
    request.sanitized_plan = " ".to_owned();
    assert!(matches!(
        request.validate(),
        Err(OperationRetentionError::InvalidExecutionField { field, .. })
            if field == "sanitized_plan"
    ));
}

#[test]
fn oversized_digest_is_rejected() {
    let mut request = valid_request();
    request.target_selection_digest = "x".repeat(257);
    assert!(matches!(
        request.validate(),
        Err(OperationRetentionError::InvalidExecutionField { field, .. })
            if field == "target_selection_digest"
    ));
}
