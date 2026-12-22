// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Task FSM acceptance tests (spec §17.1).
//!
//! They cover four facts that must hold:
//! 1. every transition in spec §8.2 is accepted;
//! 2. every other combination (including self-transitions) is rejected;
//! 3. terminal statuses have no outgoing edges;
//! 4. a rejected transition does not mutate the state machine.

use octog::contracts::errors::TaskError;
use octog::contracts::models::TaskStatus;
use octog::domain::task_fsm::{LEGAL_TRANSITIONS, TaskStateMachine, is_allowed};

/// The transition table from spec §8.2 must match `is_allowed` exactly.
#[test]
fn legal_transition_table_matches_predicate() {
    for (from, to) in LEGAL_TRANSITIONS {
        assert!(
            is_allowed(from, to),
            "{from} -> {to} is in the transition table but is_allowed rejects it"
        );
    }

    let legal_count = TaskStatus::ALL
        .into_iter()
        .flat_map(|from| TaskStatus::ALL.into_iter().map(move |to| (from, to)))
        .filter(|(from, to)| is_allowed(*from, *to))
        .count();

    assert_eq!(
        legal_count,
        LEGAL_TRANSITIONS.len(),
        "the number of edges accepted by is_allowed differs from the transition table"
    );
}

/// Every legal transition can really be applied and lands on the target status.
#[test]
fn legal_transitions_are_applied() {
    for (from, to) in LEGAL_TRANSITIONS {
        let mut fsm = TaskStateMachine::from_status(from);
        assert_eq!(fsm.status(), from);

        let applied = fsm.transition(to).expect("a legal transition must succeed");
        assert_eq!(applied, to);
        assert_eq!(fsm.status(), to);
    }
}

/// Every combination outside the legal edges is rejected and leaves the status unchanged.
#[test]
fn illegal_transitions_are_rejected_without_mutation() {
    let legal = |from: TaskStatus, to: TaskStatus| is_allowed(from, to);

    for from in TaskStatus::ALL {
        for to in TaskStatus::ALL {
            if legal(from, to) {
                continue;
            }

            let mut fsm = TaskStateMachine::from_status(from);
            let result = fsm.transition(to);

            match result {
                Err(TaskError::IllegalTransition { from: f, to: t }) => {
                    assert_eq!(f, from.as_str());
                    assert_eq!(t, to.as_str());
                }
                other => panic!("{from} -> {to} should be rejected, got {other:?}"),
            }

            assert_eq!(
                fsm.status(),
                from,
                "a rejected transition must not mutate state"
            );
        }
    }
}

/// Terminal statuses have no outgoing edges, not even an edge back to themselves.
#[test]
fn terminal_states_have_no_outgoing_edges() {
    for status in TaskStatus::ALL.into_iter().filter(|s| s.is_terminal()) {
        for to in TaskStatus::ALL {
            assert!(
                !is_allowed(status, to),
                "terminal status {status} must not allow a transition to {to}"
            );
        }

        let fsm = TaskStateMachine::from_status(status);
        assert!(fsm.allowed_next().is_empty());
    }
}

/// `Running -> Queued` must be illegal: the queue is only reachable through the explicit
/// decision path from `WaitingApproval` or `NeedsHumanCheck`.
#[test]
fn running_cannot_jump_back_to_queue() {
    assert!(!is_allowed(TaskStatus::Running, TaskStatus::Queued));

    let mut fsm = TaskStateMachine::from_status(TaskStatus::Running);
    assert!(matches!(
        fsm.transition(TaskStatus::Queued),
        Err(TaskError::IllegalTransition { .. })
    ));
}

/// An approved Task must return to `Queued`, never jump straight to `Running`: the scheduler
/// re-acquires the locks and re-runs the startup checks (spec §8.1, §17.4).
#[test]
fn waiting_approval_cannot_jump_to_running() {
    assert!(!is_allowed(
        TaskStatus::WaitingApproval,
        TaskStatus::Running
    ));

    let mut fsm = TaskStateMachine::from_status(TaskStatus::WaitingApproval);
    assert!(matches!(
        fsm.transition(TaskStatus::Running),
        Err(TaskError::IllegalTransition { .. })
    ));
    assert_eq!(fsm.status(), TaskStatus::WaitingApproval);

    assert!(is_allowed(TaskStatus::WaitingApproval, TaskStatus::Queued));
}

/// `NeedsHumanCheck` is suspended rather than terminal, and has no direct edge to `Running`.
#[test]
fn needs_human_check_is_suspended_not_terminal() {
    let status = TaskStatus::NeedsHumanCheck;
    assert!(!status.is_terminal());
    assert!(status.is_suspended());

    assert!(!is_allowed(status, TaskStatus::Running));
    assert!(is_allowed(status, TaskStatus::Queued));
    assert!(is_allowed(status, TaskStatus::Cancelled));

    let fsm = TaskStateMachine::from_status(status);
    let mut next = fsm.allowed_next();
    next.sort_by_key(|s| s.as_str());
    assert_eq!(next, vec![TaskStatus::Cancelled, TaskStatus::Queued]);
}

/// A new state machine starts in `Created` and only allows queueing or direct cancellation.
#[test]
fn new_state_machine_starts_created() {
    let fsm = TaskStateMachine::new();
    assert_eq!(fsm.status(), TaskStatus::Created);
    assert_eq!(
        fsm.allowed_next(),
        vec![TaskStatus::Queued, TaskStatus::Cancelled]
    );
}

/// Walks one complete happy path: Created -> Queued -> Running -> Completed.
#[test]
fn happy_path_reaches_completed() {
    let mut fsm = TaskStateMachine::default();

    for step in [
        TaskStatus::Queued,
        TaskStatus::Running,
        TaskStatus::Completed,
    ] {
        fsm.transition(step).expect("the happy path must succeed");
    }

    assert_eq!(fsm.status(), TaskStatus::Completed);
    assert!(fsm.status().is_terminal());
}
