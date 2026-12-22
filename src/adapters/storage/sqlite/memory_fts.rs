// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite FTS5 derived memory search index.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::adapters::memory::markdown::MarkdownMemoryRepository;
use crate::contracts::{
    errors::MemoryError,
    memory::{MemoryHit, MemoryKind, MemoryRecord, MemoryStatus, MemoryWrite},
    ports::MemoryRepository,
};

/// Composite repository keeping Markdown authoritative while searching through FTS5.
pub struct SqliteFtsMemoryRepository {
    markdown: MarkdownMemoryRepository,
    pool: SqlitePool,
}

impl SqliteFtsMemoryRepository {
    /// Opens Markdown and SQLite storage, runs migrations, and rebuilds the derived index.
    pub async fn open(markdown_root: &Path, database_path: &Path) -> Result<Self, MemoryError> {
        let pool = super::open(database_path).await.map_err(storage_error)?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        let markdown = MarkdownMemoryRepository::open(markdown_root).await?;
        let repository = Self { markdown, pool };
        repository.reindex().await?;
        Ok(repository)
    }

    async fn index_record(
        &self,
        pool: &mut sqlx::SqliteConnection,
        record: &MemoryRecord,
    ) -> Result<(), MemoryError> {
        sqlx::query("INSERT INTO memory_fts (memory_id, kind, title, body) VALUES (?, ?, ?, ?)")
            .bind(&record.id)
            .bind(kind_string(record.kind))
            .bind(&record.title)
            .bind(&record.body)
            .execute(&mut *pool)
            .await
            .map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        sqlx::query(
            "INSERT INTO memory_fts_state (memory_id, markdown_sha256, indexed_at) \
             VALUES (?, ?, ?) ON CONFLICT(memory_id) DO UPDATE SET \
             markdown_sha256 = excluded.markdown_sha256, indexed_at = excluded.indexed_at",
        )
        .bind(&record.id)
        .bind(markdown_sha256(record))
        .bind(record.updated_at)
        .execute(&mut *pool)
        .await
        .map_err(|error| MemoryError::Unavailable {
            reason: error.to_string(),
        })?;
        Ok(())
    }

    async fn remove_from_index(&self, memory_id: &str) -> Result<(), MemoryError> {
        let mut transaction = super::begin_immediate(&self.pool)
            .await
            .map_err(storage_error)?;
        sqlx::query("DELETE FROM memory_fts WHERE memory_id = ?")
            .bind(memory_id)
            .execute(&mut *transaction)
            .await
            .map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        sqlx::query("DELETE FROM memory_fts_state WHERE memory_id = ?")
            .bind(memory_id)
            .execute(&mut *transaction)
            .await
            .map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        transaction
            .commit()
            .await
            .map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        Ok(())
    }

    async fn replace_index(
        &self,
        memory_id: &str,
        record: &MemoryRecord,
    ) -> Result<(), MemoryError> {
        let mut transaction = super::begin_immediate(&self.pool)
            .await
            .map_err(storage_error)?;
        sqlx::query("DELETE FROM memory_fts WHERE memory_id = ?")
            .bind(memory_id)
            .execute(&mut *transaction)
            .await
            .map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        if record.status == MemoryStatus::Confirmed {
            self.index_record(&mut transaction, record).await?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl MemoryRepository for SqliteFtsMemoryRepository {
    async fn write(
        &self,
        memory_id: String,
        record: MemoryWrite,
        now_millis: i64,
    ) -> Result<MemoryRecord, MemoryError> {
        let persisted = self.markdown.write(memory_id, record, now_millis).await?;
        if persisted.status != MemoryStatus::Confirmed {
            self.remove_from_index(&persisted.id).await?;
        } else {
            self.replace_index(&persisted.id, &persisted).await?;
        }
        Ok(persisted)
    }

    async fn read(&self, memory_id: &str) -> Result<MemoryRecord, MemoryError> {
        self.markdown.read(memory_id).await
    }

    async fn archive(&self, memory_id: &str, now_millis: i64) -> Result<MemoryRecord, MemoryError> {
        let record = self.markdown.archive(memory_id, now_millis).await?;
        self.remove_from_index(memory_id).await?;
        Ok(record)
    }

    async fn forget(&self, memory_id: &str) -> Result<(), MemoryError> {
        self.markdown.forget(memory_id).await?;
        self.remove_from_index(memory_id).await
    }

    async fn search(&self, query: &str, limit: u8) -> Result<Vec<MemoryHit>, MemoryError> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_index_current().await?;
        let rows = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT memory_id, kind, title, snippet(memory_fts, 3, '', '', '...', 24) \
             FROM memory_fts WHERE memory_fts MATCH ? ORDER BY rank LIMIT ?",
        )
        .bind(sanitize_query(query))
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| MemoryError::Unavailable {
            reason: error.to_string(),
        })?;
        Ok(rows
            .into_iter()
            .map(|(id, kind, title, snippet)| MemoryHit {
                id,
                kind: kind_from_string(&kind),
                title,
                snippet,
            })
            .collect())
    }

    async fn reindex(&self) -> Result<usize, MemoryError> {
        let records = self.collect_markdown_records().await?;
        let mut transaction = super::begin_immediate(&self.pool)
            .await
            .map_err(storage_error)?;
        sqlx::query("DELETE FROM memory_fts")
            .execute(&mut *transaction)
            .await
            .map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        sqlx::query("DELETE FROM memory_fts_state")
            .execute(&mut *transaction)
            .await
            .map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        for record in records.values() {
            self.index_record(&mut transaction, record).await?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        Ok(records.len())
    }

    async fn audit_commit(&self, message: &str) -> Result<String, MemoryError> {
        let commit = self.markdown.audit_commit(message).await?;
        self.reindex().await?;
        Ok(commit)
    }
}

impl SqliteFtsMemoryRepository {
    async fn ensure_index_current(&self) -> Result<(), MemoryError> {
        let authoritative = self.collect_markdown_records().await?;
        let indexed = self.collect_indexed_state().await?;
        let fts_rows = self.collect_fts_rows().await?;
        let current = authoritative
            .iter()
            .map(|(memory_id, record)| (memory_id.clone(), markdown_sha256(record)))
            .collect::<BTreeMap<_, _>>();
        if indexed != current || fts_rows != current {
            self.reindex().await?;
        }
        Ok(())
    }

    async fn collect_indexed_state(&self) -> Result<BTreeMap<String, String>, MemoryError> {
        let state_rows = sqlx::query_as::<_, (String, String)>(
            "SELECT memory_id, markdown_sha256 FROM memory_fts_state",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|error| MemoryError::Unavailable {
            reason: error.to_string(),
        })?;
        Ok(state_rows.into_iter().collect())
    }

    async fn collect_fts_rows(&self) -> Result<BTreeMap<String, String>, MemoryError> {
        let fts_rows = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT memory_id, kind, title, body FROM memory_fts",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|error| MemoryError::Unavailable {
            reason: error.to_string(),
        })?;
        let unique_ids = fts_rows
            .iter()
            .map(|row| row.0.as_str())
            .collect::<BTreeSet<_>>();
        if fts_rows.len() != unique_ids.len() {
            return Ok(BTreeMap::from([(String::new(), String::new())]));
        }
        Ok(fts_rows
            .into_iter()
            .map(|(memory_id, kind, title, body)| {
                let digest = markdown_sha256(&MemoryRecord {
                    id: memory_id.clone(),
                    kind: kind_from_string(&kind),
                    title,
                    body,
                    source: String::new(),
                    created_at: 0,
                    updated_at: 0,
                    status: MemoryStatus::Confirmed,
                });
                (memory_id, digest)
            })
            .collect())
    }

    async fn collect_markdown_records(
        &self,
    ) -> Result<BTreeMap<String, MemoryRecord>, MemoryError> {
        let mut records = BTreeMap::new();
        collect_active_records(&self.markdown, MemoryKind::Core, &mut records).await?;
        collect_active_records(&self.markdown, MemoryKind::Project, &mut records).await?;
        collect_active_records(&self.markdown, MemoryKind::Insight, &mut records).await?;
        Ok(records)
    }
}

async fn collect_active_records(
    repository: &MarkdownMemoryRepository,
    kind: MemoryKind,
    records: &mut BTreeMap<String, MemoryRecord>,
) -> Result<(), MemoryError> {
    for id in repository.active_ids(kind).await? {
        let record = repository.read(&id).await?;
        if record.status == MemoryStatus::Confirmed {
            records.insert(id, record);
        }
    }
    Ok(())
}

fn sanitize_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn markdown_sha256(record: &MemoryRecord) -> String {
    let mut hasher = Sha256::new();
    hasher.update(kind_string(record.kind).as_bytes());
    hasher.update([0_u8]);
    hasher.update(record.title.as_bytes());
    hasher.update([0_u8]);
    hasher.update(record.body.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn kind_string(kind: MemoryKind) -> &'static str {
    match kind {
        MemoryKind::Core => "core",
        MemoryKind::Project => "project",
        MemoryKind::Insight => "lesson",
        MemoryKind::Archive => "archive",
    }
}

fn kind_from_string(kind: &str) -> MemoryKind {
    match kind {
        "project" => MemoryKind::Project,
        "lesson" => MemoryKind::Insight,
        "archive" => MemoryKind::Archive,
        _ => MemoryKind::Core,
    }
}

fn storage_error(error: crate::contracts::errors::StorageError) -> MemoryError {
    MemoryError::Unavailable {
        reason: error.to_string(),
    }
}
