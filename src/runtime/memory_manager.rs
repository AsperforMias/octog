// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Long-term memory manager (spec §13).

use std::sync::Arc;

use crate::contracts::errors::MemoryError;
use crate::contracts::memory::{MemoryHit, MemoryRecord, MemoryStatus, MemoryWrite};
use crate::contracts::ports::MemoryRepository;

/// Applies the confirmation and DLP policies before persisting Markdown memory.
pub struct MemoryManager {
    repository: Arc<dyn MemoryRepository>,
    deny_patterns: Vec<String>,
}

impl MemoryManager {
    /// Creates a manager with case-insensitive denied-content patterns.
    pub fn new(repository: Arc<dyn MemoryRepository>, deny_patterns: Vec<String>) -> Self {
        Self {
            repository,
            deny_patterns,
        }
    }

    /// Writes a confirmed record after DLP checks.
    pub async fn write_confirmed(
        &self,
        memory_id: String,
        mut write: MemoryWrite,
        now_millis: i64,
    ) -> Result<MemoryRecord, MemoryError> {
        self.inspect(&write)?;
        write.status = MemoryStatus::Confirmed;
        self.repository.write(memory_id, write, now_millis).await
    }

    /// Writes an agent proposal, which is not a long-term user fact until confirmed.
    pub async fn propose(
        &self,
        memory_id: String,
        mut write: MemoryWrite,
        now_millis: i64,
    ) -> Result<MemoryRecord, MemoryError> {
        self.inspect(&write)?;
        write.status = MemoryStatus::Pending;
        self.repository.write(memory_id, write, now_millis).await
    }

    /// Archives a record while retaining audit history.
    pub async fn archive(
        &self,
        memory_id: &str,
        now_millis: i64,
    ) -> Result<MemoryRecord, MemoryError> {
        self.repository.archive(memory_id, now_millis).await
    }

    /// Forgets a record from authoritative memory and the derived index.
    pub async fn forget(&self, memory_id: &str) -> Result<(), MemoryError> {
        self.repository.forget(memory_id).await
    }

    /// Searches the derived index.
    pub async fn search(&self, query: &str, limit: u8) -> Result<Vec<MemoryHit>, MemoryError> {
        self.repository.search(query, limit).await
    }

    /// Commits authoritative Markdown changes for audit.
    pub async fn audit_commit(&self, message: &str) -> Result<String, MemoryError> {
        self.repository.audit_commit(message).await
    }

    fn inspect(&self, write: &MemoryWrite) -> Result<(), MemoryError> {
        let haystack = format!("{}\n{}", write.title, write.body).to_lowercase();
        for pattern in &self.deny_patterns {
            if !pattern.is_empty() && haystack.contains(&pattern.to_lowercase()) {
                return Err(MemoryError::DlpDenied {
                    reason: format!("content contains denied pattern '{pattern}'"),
                });
            }
        }
        Ok(())
    }
}
