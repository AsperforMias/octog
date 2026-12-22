// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 5 context budget, rotation, and offloading tests.

use octog::{
    kernel::context_budget::{ContextBudget, ContextEntry, ContextSlot},
    runtime::context_manager::RuntimeContextManager,
};

fn entry(slot: ContextSlot, content: &str, token_count: usize) -> ContextEntry {
    ContextEntry {
        slot,
        content: content.to_string(),
        token_count,
    }
}

#[test]
fn budget_slots_are_independent_and_overflow_is_offloaded() {
    let manager = RuntimeContextManager::new(ContextBudget {
        identity: 10,
        core_memory: 20,
        dynamic_scope: 30,
        working_history: 40,
        retrieval: 25,
    });
    let (included, offloaded) = manager.assemble(vec![
        entry(ContextSlot::Identity, "identity", 10),
        entry(ContextSlot::Identity, "overflow", 1),
        entry(ContextSlot::CoreMemory, "core", 20),
        entry(ContextSlot::DynamicScope, "dynamic", 30),
        entry(ContextSlot::WorkingHistory, "history", 40),
        entry(ContextSlot::Retrieval, "retrieval", 25),
    ]);
    assert_eq!(included.len(), 5);
    assert_eq!(offloaded.len(), 1);
}

#[test]
fn rotation_uses_token_budget_and_model_window() {
    let manager = RuntimeContextManager::new(ContextBudget {
        identity: 500,
        core_memory: 1500,
        dynamic_scope: 2000,
        working_history: 2000,
        retrieval: 1000,
    });
    assert!(manager.should_rotate(7_000, 128_000));
    assert!(manager.should_rotate(5_000, 4_000));
    assert!(!manager.should_rotate(4_000, 128_000));
}
