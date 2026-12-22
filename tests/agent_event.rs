// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Compile-time and serialization tests for the strongly typed AgentEvent (spec §4.1, §17.1).
//!
//! These tests also pin the persisted shape: events use the internal `type` tag and never
//! introduce a free-form `kind: String + payload: Value` payload.

use octog::contracts::events::{AgentEvent, DomainEvent};
use octog::contracts::models::{ApprovalId, TaskId, TaskStatus};

#[test]
fn text_delta_uses_internal_tag() {
    let event = AgentEvent::TextDelta {
        text: "hi".to_string(),
    };

    let json = serde_json::to_value(&event).expect("serialization should succeed");
    assert_eq!(
        json,
        serde_json::json!({ "type": "text_delta", "text": "hi" })
    );
}

#[test]
fn unit_variant_serializes_without_payload() {
    let json = serde_json::to_value(AgentEvent::Completed).expect("serialization should succeed");
    assert_eq!(json, serde_json::json!({ "type": "completed" }));
}

#[test]
fn failed_carries_message() {
    let json = serde_json::to_value(AgentEvent::Failed {
        message: "boom".to_string(),
    })
    .expect("serialization should succeed");

    assert_eq!(
        json,
        serde_json::json!({ "type": "failed", "message": "boom" })
    );
}

#[test]
fn all_variants_round_trip() {
    let events = [
        AgentEvent::TextDelta {
            text: "a".to_string(),
        },
        AgentEvent::ThoughtDelta {
            text: "thinking".to_string(),
        },
        AgentEvent::ToolStarted {
            call_id: "call-1".to_string(),
            normalized_name: "read_file".to_string(),
        },
        AgentEvent::ToolCompleted {
            call_id: "call-1".to_string(),
            ok: true,
        },
        AgentEvent::Completed,
        AgentEvent::Failed {
            message: "boom".to_string(),
        },
    ];

    for event in events {
        let encoded = serde_json::to_string(&event).expect("serialization should succeed");
        let decoded: AgentEvent =
            serde_json::from_str(&encoded).expect("deserialization should succeed");
        assert_eq!(decoded, event);
    }
}

#[test]
fn terminal_and_kind_classification() {
    assert!(AgentEvent::Completed.is_terminal());

    let failed = AgentEvent::Failed {
        message: "boom".to_string(),
    };
    assert!(failed.is_terminal());

    let delta = AgentEvent::TextDelta {
        text: "a".to_string(),
    };
    assert!(!delta.is_terminal());
    assert_eq!(delta.kind(), "text_delta");

    assert_eq!(AgentEvent::Completed.kind(), "completed");
    assert_eq!(
        AgentEvent::ToolStarted {
            call_id: "c".to_string(),
            normalized_name: "n".to_string(),
        }
        .kind(),
        "tool_started"
    );
}

#[test]
fn unknown_event_type_is_rejected() {
    let err = serde_json::from_str::<AgentEvent>(r#"{"type":"something_else"}"#);
    assert!(
        err.is_err(),
        "an unknown event type must fail to deserialize"
    );
}

#[test]
fn domain_event_round_trip() {
    let event = DomainEvent::TaskStatusChanged {
        task_id: TaskId::new("task-1"),
        from: TaskStatus::Queued,
        to: TaskStatus::Running,
    };

    let encoded = serde_json::to_value(&event).expect("serialization should succeed");
    assert_eq!(
        encoded,
        serde_json::json!({
            "type": "task_status_changed",
            "task_id": "task-1",
            "from": "queued",
            "to": "running"
        })
    );

    let decoded: DomainEvent =
        serde_json::from_value(encoded).expect("deserialization should succeed");
    assert_eq!(decoded, event);
}

#[test]
fn approval_events_reference_task_and_approval() {
    let event = DomainEvent::ApprovalResolved {
        task_id: TaskId::new("task-2"),
        approval_id: ApprovalId::new("approval-9"),
        granted: true,
    };

    let json = serde_json::to_value(&event).expect("serialization should succeed");
    assert_eq!(json["type"], "approval_resolved");
    assert_eq!(json["approval_id"], "approval-9");
    assert_eq!(json["granted"], true);
}
