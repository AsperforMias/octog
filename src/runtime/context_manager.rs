// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Context assembly, rotation, and artifact offloading.

use crate::kernel::context_budget::{ContextBudget, ContextEntry, ContextManager};

/// A stored artifact reference returned after offloading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactReference {
    /// Stable artifact identifier.
    pub artifact_id: String,
    /// Summary retained in the context.
    pub summary: String,
}

/// Runtime facade over the deterministic context policy.
pub struct RuntimeContextManager {
    manager: ContextManager,
}

impl RuntimeContextManager {
    /// Creates the runtime manager.
    pub fn new(budget: ContextBudget) -> Self {
        Self {
            manager: ContextManager::new(budget),
        }
    }

    /// Builds a bounded context and artifact summaries for offloaded entries.
    pub fn assemble(
        &self,
        entries: Vec<ContextEntry>,
    ) -> (Vec<ContextEntry>, Vec<ArtifactReference>) {
        let (included, offloaded) = self.manager.build(entries);
        let references = offloaded
            .into_iter()
            .enumerate()
            .map(|(index, entry)| ArtifactReference {
                artifact_id: format!("artifact-{index}"),
                summary: summarize(&entry.content),
            })
            .collect();
        (included, references)
    }

    /// Whether the Session should rotate based on token usage and model window.
    pub fn should_rotate(&self, token_count: usize, model_window: usize) -> bool {
        self.manager.should_rotate(token_count, model_window)
    }
}

fn summarize(content: &str) -> String {
    content.chars().take(160).collect()
}
