// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Domain vocabulary for Markdown-backed long-term memory (spec §13).

use serde::{Deserialize, Serialize};

/// Memory record category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// Stable user facts and preferences.
    Core,
    /// Project-specific knowledge.
    Project,
    /// Durable insights and operational guidance.
    Insight,
    /// Retired memory retained for audit and recovery.
    Archive,
}

/// Whether a record is accepted long-term knowledge or still awaiting confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    /// Proposed by an agent and not yet accepted as a user fact.
    Pending,
    /// Confirmed by a human or an explicit user instruction.
    Confirmed,
    /// Removed from active memory but retained in the archive.
    Archived,
}

/// A Markdown-backed memory record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRecord {
    /// Opaque memory identifier.
    pub id: String,
    /// Category controlling the storage directory.
    pub kind: MemoryKind,
    /// Human-readable title used in the Markdown front matter.
    pub title: String,
    /// Markdown body without front matter.
    pub body: String,
    /// Source of the record, such as `user:<id>` or `task:<id>`.
    pub source: String,
    /// Epoch milliseconds when the record was created.
    pub created_at: i64,
    /// Epoch milliseconds when the record was last updated.
    pub updated_at: i64,
    /// Confirmation state.
    pub status: MemoryStatus,
}

/// Parameters for creating or replacing a memory record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryWrite {
    /// Category controlling the storage directory.
    pub kind: MemoryKind,
    /// Human-readable title.
    pub title: String,
    /// Markdown body without front matter.
    pub body: String,
    /// Source of the record.
    pub source: String,
    /// Confirmation state.
    pub status: MemoryStatus,
}

/// A compact memory search hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryHit {
    /// Opaque memory identifier.
    pub id: String,
    /// Category of the matching record.
    pub kind: MemoryKind,
    /// Matched title.
    pub title: String,
    /// Snippet returned by the derived search index.
    pub snippet: String,
}
