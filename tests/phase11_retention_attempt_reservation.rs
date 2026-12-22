// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 11 atomic attempt reservation acceptance tests (spec section 17.11).

use std::sync::Arc;

use octog::contracts::models::{RetentionExecutionAttemptId, RetentionExecutionOutcome};
use octog::contracts::ports::RetentionExecutionResultInput;
use octog::runtime::retention_execution_attempt::{
    RetentionExecutionAttemptRegistry, RetentionExecutionAttemptState,
    RetentionExecutionReservationDecision, RetentionExecutionSubmissionDecision,
};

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

#[test]
fn first_reservation_is_granted_once() {
    let registry = RetentionExecutionAttemptRegistry::new();

    assert_eq!(
        registry
            .reserve(attempt_id(), PLAN, DIGEST)
            .expect("first reservation"),
        RetentionExecutionReservationDecision::Granted
    );
    assert_eq!(
        registry
            .reserve(attempt_id(), PLAN, DIGEST)
            .expect("second reservation"),
        RetentionExecutionReservationDecision::Existing {
            state: RetentionExecutionAttemptState::Reserved
        }
    );
}

#[test]
fn concurrent_first_submissions_have_exactly_one_winner() {
    let registry = Arc::new(RetentionExecutionAttemptRegistry::new());
    let mut joins = Vec::new();
    let mut winners = 0usize;

    for _ in 0..32 {
        let registry = Arc::clone(&registry);
        joins.push(std::thread::spawn(move || {
            registry
                .reserve(attempt_id(), PLAN, DIGEST)
                .expect("reserve attempt")
                == RetentionExecutionReservationDecision::Granted
        }));
    }
    for join in joins {
        if join.join().expect("worker result") {
            winners += 1;
        }
    }

    assert_eq!(winners, 1);
    assert_eq!(
        registry.state(&attempt_id()).expect("read state"),
        Some(RetentionExecutionAttemptState::Reserved)
    );
}

#[test]
fn repeat_submission_returns_existing_outcome_without_new_authority() {
    let registry = RetentionExecutionAttemptRegistry::new();
    registry
        .reserve(attempt_id(), PLAN, DIGEST)
        .expect("reserve");
    registry
        .submit(result_input(RetentionExecutionOutcome::Succeeded))
        .expect("first submission");

    assert_eq!(
        registry
            .submit(result_input(RetentionExecutionOutcome::Succeeded))
            .expect("repeat submission"),
        RetentionExecutionSubmissionDecision::AlreadyCompleted {
            outcome: RetentionExecutionOutcome::Succeeded
        }
    );
    assert_eq!(
        registry
            .reserve(attempt_id(), PLAN, DIGEST)
            .expect("reservation after completion"),
        RetentionExecutionReservationDecision::Existing {
            state: RetentionExecutionAttemptState::Completed
        }
    );
}

#[test]
fn conflicting_binding_is_rejected() {
    let registry = RetentionExecutionAttemptRegistry::new();
    registry
        .reserve(attempt_id(), PLAN, DIGEST)
        .expect("reserve");

    assert_eq!(
        registry
            .reserve(attempt_id(), "different-plan", DIGEST)
            .expect("conflicting reservation"),
        RetentionExecutionReservationDecision::BindingConflict
    );
    assert_eq!(
        registry
            .submit({
                let mut input = result_input(RetentionExecutionOutcome::Succeeded);
                input.target_selection_digest = "different-digest".to_owned();
                input
            })
            .expect("conflicting submission"),
        RetentionExecutionSubmissionDecision::NotFound
    );
}

#[test]
fn unknown_never_reacquires_execution_authority() {
    let registry = RetentionExecutionAttemptRegistry::new();
    registry
        .reserve(attempt_id(), PLAN, DIGEST)
        .expect("reserve");
    registry
        .submit(result_input(RetentionExecutionOutcome::Unknown))
        .expect("record unknown");

    assert_eq!(
        registry.state(&attempt_id()).expect("read state"),
        Some(RetentionExecutionAttemptState::Unknown)
    );
    assert_eq!(
        registry
            .reserve(attempt_id(), PLAN, DIGEST)
            .expect("reserve unknown attempt"),
        RetentionExecutionReservationDecision::Existing {
            state: RetentionExecutionAttemptState::Unknown
        }
    );
}

#[test]
fn invalid_reservation_is_rejected_before_state_change() {
    let registry = RetentionExecutionAttemptRegistry::new();

    assert!(
        registry
            .reserve(RetentionExecutionAttemptId::new(" "), PLAN, DIGEST)
            .is_err()
    );
    assert_eq!(
        registry
            .state(&RetentionExecutionAttemptId::new(" "))
            .expect("read state"),
        None
    );
}
