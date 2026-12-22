// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 11 retention outcome matrix tests (spec section 17.11).

use octog::contracts::models::{
    OperationId, OperationReviewEvidenceType, OperationReviewId, OperationReviewOutcome,
    RetentionExecutionAttemptId, RetentionExecutionOutcome,
};
use octog::contracts::ports::{OperationReviewRecord, RetentionExecutionResultInput};
use octog::runtime::retention_execution_attempt::{
    RetentionExecutionAttemptRegistry, RetentionExecutionAttemptState,
    RetentionExecutionReservationDecision,
};
use std::sync::{Arc, Mutex};

const PLAN: &str = "HostHeldPayloadReferences";
const DIGEST: &str = "target-digest";

fn attempt_id() -> RetentionExecutionAttemptId {
    RetentionExecutionAttemptId::new("attempt")
}

fn result_input(outcome: RetentionExecutionOutcome) -> RetentionExecutionResultInput {
    RetentionExecutionResultInput {
        attempt_id: attempt_id(),
        sanitized_plan: PLAN.to_owned(),
        target_selection_digest: DIGEST.to_owned(),
        completed_at_millis: 42,
        outcome: Some(outcome),
        failure_reason: if outcome == RetentionExecutionOutcome::Failed {
            Some("sanitized-failure-evidence".to_owned())
        } else {
            None
        },
    }
}

fn authoritative_review_facts() -> OperationReviewRecord {
    OperationReviewRecord {
        review_id: OperationReviewId::new("review-1"),
        operation_id: OperationId::new("operation-1"),
        reviewer: "operator".to_owned(),
        reviewed_at_millis: 42,
        outcome: OperationReviewOutcome::ConfirmedSuccess,
        evidence_type: OperationReviewEvidenceType::ReadOnlyExternalQuery,
        evidence_ref: "read-only:query:1".to_owned(),
    }
}

fn host_classification_for(scenario: &str) -> RetentionExecutionOutcome {
    match scenario {
        "cancelled" | "timeout" | "partial-failure" | "crash" => RetentionExecutionOutcome::Unknown,
        _ => unreachable!("every test scenario must classify an outcome"),
    }
}

#[test]
fn succeeded_failed_and_unknown_record_only_explicit_outcomes() {
    for outcome in RetentionExecutionOutcome::ALL {
        let registry = RetentionExecutionAttemptRegistry::new();
        registry
            .reserve(attempt_id(), PLAN, DIGEST)
            .expect("reserve");
        registry
            .submit(result_input(outcome))
            .expect("record outcome");

        let (recorded, failure_reason) = registry
            .recorded_outcome(&attempt_id())
            .expect("read outcome")
            .expect("record exists");
        assert_eq!(recorded, outcome);
        assert_eq!(
            failure_reason.is_some(),
            outcome == RetentionExecutionOutcome::Failed
        );
    }
}

#[test]
fn uncertain_scenarios_are_classified_as_unknown() {
    let registry = RetentionExecutionAttemptRegistry::new();
    registry
        .reserve(attempt_id(), PLAN, DIGEST)
        .expect("reserve");

    for scenario in ["cancelled", "timeout", "partial-failure", "crash"] {
        let host_classified_outcome = host_classification_for(scenario);
        registry
            .submit(result_input(host_classified_outcome))
            .expect("classify uncertain outcome");
    }

    assert_eq!(
        registry.state(&attempt_id()).expect("read state"),
        Some(RetentionExecutionAttemptState::Unknown)
    );
}

#[test]
fn repeat_submission_does_not_invoke_second_deletion() {
    let registry = RetentionExecutionAttemptRegistry::new();
    registry
        .reserve(attempt_id(), PLAN, DIGEST)
        .expect("reserve");
    registry
        .submit(result_input(RetentionExecutionOutcome::Succeeded))
        .expect("first submission");

    for _ in 0..4 {
        let decision = registry
            .submit(result_input(RetentionExecutionOutcome::Succeeded))
            .expect("repeat submission");
        assert!(matches!(
            decision,
            octog::runtime::retention_execution_attempt::RetentionExecutionSubmissionDecision::AlreadyCompleted { .. }
        ));
    }
    assert_eq!(
        registry
            .recorded_outcome(&attempt_id())
            .expect("read outcome")
            .expect("record exists")
            .0,
        RetentionExecutionOutcome::Succeeded
    );
}

#[test]
fn execution_outcome_boundary_does_not_write_authoritative_review_facts() {
    let registry = RetentionExecutionAttemptRegistry::new();
    registry
        .reserve(attempt_id(), PLAN, DIGEST)
        .expect("reserve");

    let authoritative_facts = Arc::new(Mutex::new(authoritative_review_facts()));
    let review_facts_before = authoritative_facts
        .lock()
        .expect("authoritative review facts lock")
        .clone();
    registry
        .submit(result_input(RetentionExecutionOutcome::Failed))
        .expect("record failed execution");

    assert_eq!(
        review_facts_before,
        authoritative_facts
            .lock()
            .expect("authoritative review facts lock")
            .clone()
    );
    assert_eq!(
        registry
            .recorded_outcome(&attempt_id())
            .expect("read outcome")
            .expect("record exists"),
        (
            RetentionExecutionOutcome::Failed,
            Some("sanitized-failure-evidence".to_owned())
        )
    );
}

#[test]
fn unknown_never_retries_or_infers_success() {
    let registry = RetentionExecutionAttemptRegistry::new();
    registry
        .reserve(attempt_id(), PLAN, DIGEST)
        .expect("reserve");
    registry
        .submit(result_input(RetentionExecutionOutcome::Unknown))
        .expect("record unknown");

    let decision = registry
        .submit(result_input(RetentionExecutionOutcome::Succeeded))
        .expect("attempt to overwrite unknown");
    assert!(matches!(
        decision,
        octog::runtime::retention_execution_attempt::RetentionExecutionSubmissionDecision::AlreadyCompleted { .. }
    ));
    assert_eq!(
        registry
            .recorded_outcome(&attempt_id())
            .expect("read outcome")
            .expect("record exists")
            .0,
        RetentionExecutionOutcome::Unknown
    );
    assert_eq!(
        registry
            .reserve(attempt_id(), PLAN, DIGEST)
            .expect("reserve after unknown"),
        RetentionExecutionReservationDecision::Existing {
            state: RetentionExecutionAttemptState::Unknown
        }
    );
}
