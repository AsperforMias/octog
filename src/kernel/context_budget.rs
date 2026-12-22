// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Five-slot context budget policy (spec §13).

/// Context slot kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContextSlot {
    /// Stable identity and user preferences.
    Identity,
    /// Confirmed long-term memory.
    CoreMemory,
    /// Current task or project scope.
    DynamicScope,
    /// Compact recent-turn history and references.
    WorkingHistory,
    /// Retrieved artifact references and summaries.
    Retrieval,
}

/// Token budgets for the five context slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    /// Identity slot budget.
    pub identity: usize,
    /// Core memory slot budget.
    pub core_memory: usize,
    /// Dynamic scope slot budget.
    pub dynamic_scope: usize,
    /// Working history slot budget.
    pub working_history: usize,
    /// Retrieval slot budget.
    pub retrieval: usize,
}

impl Default for ContextBudget {
    fn default() -> Self {
        Self {
            identity: 500,
            core_memory: 1500,
            dynamic_scope: 2000,
            working_history: 2000,
            retrieval: 1000,
        }
    }
}

impl ContextBudget {
    /// Returns the budget for a slot.
    pub fn slot(&self, slot: ContextSlot) -> usize {
        match slot {
            ContextSlot::Identity => self.identity,
            ContextSlot::CoreMemory => self.core_memory,
            ContextSlot::DynamicScope => self.dynamic_scope,
            ContextSlot::WorkingHistory => self.working_history,
            ContextSlot::Retrieval => self.retrieval,
        }
    }

    /// Total token budget.
    pub fn total(&self) -> usize {
        self.identity
            + self.core_memory
            + self.dynamic_scope
            + self.working_history
            + self.retrieval
    }
}

/// A slot entry and its approximate token cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextEntry {
    /// Slot owning this entry.
    pub slot: ContextSlot,
    /// Text or artifact reference.
    pub content: String,
    /// Approximate token count used for budgeting.
    pub token_count: usize,
}

/// Builds a bounded five-slot context.
pub struct ContextManager {
    budget: ContextBudget,
}

impl ContextManager {
    /// Creates a manager with a token budget.
    pub fn new(budget: ContextBudget) -> Self {
        Self { budget }
    }

    /// Builds the context, offloading entries that exceed a slot budget.
    pub fn build(&self, entries: Vec<ContextEntry>) -> (Vec<ContextEntry>, Vec<ContextEntry>) {
        let mut included = Vec::new();
        let mut offloaded = Vec::new();
        let mut used = [0_usize; 5];
        for entry in entries {
            let index = slot_index(entry.slot);
            if used[index] + entry.token_count <= self.budget.slot(entry.slot) {
                used[index] += entry.token_count;
                included.push(entry);
            } else {
                offloaded.push(entry);
            }
        }
        (included, offloaded)
    }

    /// Decides whether token usage requires session rotation.
    pub fn should_rotate(&self, token_count: usize, model_window: usize) -> bool {
        token_count >= self.budget.total() || token_count >= model_window
    }
}

fn slot_index(slot: ContextSlot) -> usize {
    match slot {
        ContextSlot::Identity => 0,
        ContextSlot::CoreMemory => 1,
        ContextSlot::DynamicScope => 2,
        ContextSlot::WorkingHistory => 3,
        ContextSlot::Retrieval => 4,
    }
}
