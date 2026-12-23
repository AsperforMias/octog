// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C `WaitingChildren` transition acceptance (Issue #11 row C-04, spec §8.2, RFC 0006 §2.1).
//!
//! The legal edges touching `WaitingChildren` are exactly `Running -> WaitingChildren` and
//! `WaitingChildren -> Queued | Cancelled | NeedsHumanCheck`; there is no
//! `WaitingChildren -> Completed` and no direct resume to `Running`; every pre-Phase-23 edge
//! stays exactly as it was.

use std::collections::BTreeSet;

use octog::contracts::errors::TaskError;
use octog::contracts::models::TaskStatus;
use octog::domain::task_fsm::{LEGAL_TRANSITIONS, TaskStateMachine, is_allowed};

/// Resolved through the persisted name rather than the enum variant, so this file also compiles
/// against the pre-P23-C base and fails there on the missing behaviour, not on a compile error
/// (row C-16).
fn waiting_children() -> TaskStatus {
    TaskStatus::parse("waiting_children").expect("TaskStatus has no `waiting_children` status")
}

fn names(statuses: impl IntoIterator<Item = TaskStatus>) -> BTreeSet<&'static str> {
    statuses.into_iter().map(TaskStatus::as_str).collect()
}

/// The edge set before Phase 23 (spec §8.2 at Phase 22 acceptance), written out literally so a
/// change to any existing edge fails here instead of being absorbed by `LEGAL_TRANSITIONS`.
const PRE_PHASE23_EDGES: [(&str, &str); 14] = [
    ("created", "queued"),
    ("created", "cancelled"),
    ("queued", "running"),
    ("queued", "cancelled"),
    ("running", "waiting_approval"),
    ("running", "completed"),
    ("running", "failed"),
    ("running", "cancelled"),
    ("running", "needs_human_check"),
    ("waiting_approval", "queued"),
    ("waiting_approval", "needs_human_check"),
    ("waiting_approval", "cancelled"),
    ("needs_human_check", "queued"),
    ("needs_human_check", "cancelled"),
];

#[test]
fn c04_waiting_children_leaves_only_to_queued_cancelled_or_needs_human_check() {
    let waiting = waiting_children();
    let next = TaskStateMachine::from_status(waiting).allowed_next();

    assert_eq!(
        names(next),
        BTreeSet::from(["cancelled", "needs_human_check", "queued"])
    );
    for to in [
        TaskStatus::Queued,
        TaskStatus::Cancelled,
        TaskStatus::NeedsHumanCheck,
    ] {
        let mut fsm = TaskStateMachine::from_status(waiting);
        assert_eq!(fsm.transition(to).expect("legal edge"), to);
        assert_eq!(fsm.status(), to);
    }
}

#[test]
fn c04_waiting_children_is_entered_only_from_running() {
    let waiting = waiting_children();
    let predecessors = TaskStatus::ALL
        .into_iter()
        .filter(|from| is_allowed(*from, waiting));

    assert_eq!(names(predecessors), BTreeSet::from(["running"]));
}

#[test]
fn c04_waiting_children_cannot_complete_or_resume_directly() {
    let waiting = waiting_children();
    // `Completed` would skip the woken Attempt; `Running` would be a resume without the
    // scheduler re-acquiring locks; the rest would invent new suspended or terminal paths.
    let forbidden = TaskStatus::ALL.into_iter().filter(|to| {
        !matches!(
            to,
            TaskStatus::Queued | TaskStatus::Cancelled | TaskStatus::NeedsHumanCheck
        )
    });

    let mut checked = BTreeSet::new();
    for to in forbidden {
        let mut fsm = TaskStateMachine::from_status(waiting);
        match fsm.transition(to) {
            Err(TaskError::IllegalTransition { from, to: target }) => {
                assert_eq!(from, "waiting_children");
                assert_eq!(target, to.as_str());
            }
            other => panic!("waiting_children -> {to} must be illegal, got {other:?}"),
        }
        assert_eq!(
            fsm.status(),
            waiting,
            "a rejected edge must not mutate state"
        );
        checked.insert(to.as_str());
    }

    assert_eq!(
        checked,
        BTreeSet::from([
            "completed",
            "created",
            "failed",
            "running",
            "waiting_approval",
            "waiting_children",
        ])
    );
}

#[test]
fn c04_waiting_children_is_not_terminal_and_not_the_human_suspended_state() {
    let waiting = waiting_children();

    assert_eq!(waiting.as_str(), "waiting_children");
    assert!(!waiting.is_terminal());
    // It waits for child terminal events, not for a human decision.
    assert!(!waiting.is_suspended());
    assert_eq!(
        serde_json::to_string(&waiting).expect("serialize"),
        "\"waiting_children\""
    );
    assert_eq!(
        serde_json::from_str::<TaskStatus>("\"waiting_children\"").expect("deserialize"),
        waiting
    );
}

#[test]
fn c04_pre_phase23_edges_are_unchanged() {
    let waiting = waiting_children();
    let existing: BTreeSet<(&str, &str)> = LEGAL_TRANSITIONS
        .into_iter()
        .filter(|(from, to)| *from != waiting && *to != waiting)
        .map(|(from, to)| (from.as_str(), to.as_str()))
        .collect();
    let added: BTreeSet<(&str, &str)> = LEGAL_TRANSITIONS
        .into_iter()
        .filter(|(from, to)| *from == waiting || *to == waiting)
        .map(|(from, to)| (from.as_str(), to.as_str()))
        .collect();

    assert_eq!(existing, BTreeSet::from(PRE_PHASE23_EDGES));
    assert_eq!(
        added,
        BTreeSet::from([
            ("running", "waiting_children"),
            ("waiting_children", "cancelled"),
            ("waiting_children", "needs_human_check"),
            ("waiting_children", "queued"),
        ])
    );
    assert_eq!(LEGAL_TRANSITIONS.len(), PRE_PHASE23_EDGES.len() + 4);
}

#[test]
fn c04_parent_completes_only_inside_a_woken_attempt() {
    let waiting = waiting_children();
    let mut fsm = TaskStateMachine::from_status(TaskStatus::Running);

    fsm.transition(waiting)
        .expect("turn ends with live children");
    assert!(!fsm.can_transition(TaskStatus::Completed));
    fsm.transition(TaskStatus::Queued)
        .expect("child terminal wake");
    fsm.transition(TaskStatus::Running)
        .expect("scheduler starts a new Attempt");
    fsm.transition(TaskStatus::Completed)
        .expect("completion goes through Running");
    assert!(fsm.status().is_terminal());
}

#[test]
fn c04_human_intervention_goes_through_needs_human_check() {
    let waiting = waiting_children();
    let mut fsm = TaskStateMachine::from_status(waiting);

    fsm.transition(TaskStatus::NeedsHumanCheck)
        .expect("wait timeout or reconciliation anomaly");
    assert!(!fsm.can_transition(waiting));
    fsm.transition(TaskStatus::Queued)
        .expect("human resume from NeedsHumanCheck");
    assert_eq!(fsm.status(), TaskStatus::Queued);
}
