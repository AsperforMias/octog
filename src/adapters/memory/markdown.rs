// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! File-system Markdown memory repository with an in-memory derived search index.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::RwLock,
};

use async_trait::async_trait;

use crate::contracts::errors::MemoryError;
use crate::contracts::memory::{MemoryHit, MemoryKind, MemoryRecord, MemoryStatus, MemoryWrite};
use crate::contracts::ports::MemoryRepository;

/// A rebuildable index entry; Markdown remains the authoritative representation.
#[derive(Clone)]
struct IndexedMemory {
    kind: MemoryKind,
    title: String,
    body: String,
}

/// Markdown repository rooted at `workspace/memory`.
pub struct MarkdownMemoryRepository {
    root: PathBuf,
    index: RwLock<BTreeMap<String, IndexedMemory>>,
    git_audit: bool,
}

impl MarkdownMemoryRepository {
    /// Opens a repository and rebuilds its derived index from Markdown files.
    pub async fn open(root: &Path) -> Result<Self, MemoryError> {
        let repository = Self {
            root: root.to_path_buf(),
            index: RwLock::new(BTreeMap::new()),
            git_audit: root.join(".git").exists(),
        };
        repository.ensure_layout()?;
        repository.reindex().await?;
        Ok(repository)
    }

    fn ensure_layout(&self) -> Result<(), MemoryError> {
        create_dir(self.root.join("projects"))?;
        create_dir(self.root.join("insights"))?;
        create_dir(self.root.join("archive"))
    }

    /// Returns active memory identifiers for one category; archive is intentionally excluded.
    pub async fn active_ids(&self, kind: MemoryKind) -> Result<Vec<String>, MemoryError> {
        let directory = match kind {
            MemoryKind::Core => self.root.clone(),
            MemoryKind::Project => self.root.join("projects"),
            MemoryKind::Insight => self.root.join("insights"),
            MemoryKind::Archive => {
                return Err(MemoryError::Unavailable {
                    reason: "archive memory is not active".to_string(),
                });
            }
        };
        if !directory.exists() {
            return Ok(Vec::new());
        }
        let read_dir = std::fs::read_dir(&directory).map_err(|error| MemoryError::Unavailable {
            reason: error.to_string(),
        })?;
        let mut ids = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("md") {
                continue;
            }
            if let Some(id) = path.file_stem().and_then(|value| value.to_str()) {
                ids.push(id.to_string());
            }
        }
        ids.sort();
        Ok(ids)
    }

    fn path_for(&self, id: &str, kind: MemoryKind) -> Result<PathBuf, MemoryError> {
        validate_id(id)?;
        let file_name = format!("{id}.md");
        Ok(match kind {
            MemoryKind::Core => self.root.join(file_name),
            MemoryKind::Project => self.root.join("projects").join(file_name),
            MemoryKind::Insight => self.root.join("insights").join(file_name),
            MemoryKind::Archive => self.root.join("archive").join(file_name),
        })
    }

    fn read_record(&self, id: &str) -> Result<MemoryRecord, MemoryError> {
        for (kind, path) in self.candidate_paths(id)? {
            if !path.exists() {
                continue;
            }
            let raw = std::fs::read_to_string(&path).map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
            return parse_markdown(id, kind, &raw);
        }
        Err(MemoryError::NotFound {
            memory_id: id.to_string(),
        })
    }

    fn candidate_paths(&self, id: &str) -> Result<Vec<(MemoryKind, PathBuf)>, MemoryError> {
        validate_id(id)?;
        Ok(vec![
            (MemoryKind::Core, self.root.join(format!("{id}.md"))),
            (
                MemoryKind::Project,
                self.root.join("projects").join(format!("{id}.md")),
            ),
            (
                MemoryKind::Insight,
                self.root.join("insights").join(format!("{id}.md")),
            ),
            (
                MemoryKind::Archive,
                self.root.join("archive").join(format!("{id}.md")),
            ),
        ])
    }

    fn remove_everywhere(&self, id: &str) -> Result<(), MemoryError> {
        for (_, path) in self.candidate_paths(id)? {
            if path.exists() {
                std::fs::remove_file(&path).map_err(|error| MemoryError::Unavailable {
                    reason: error.to_string(),
                })?;
            }
        }
        if let Ok(mut index) = self.index.write() {
            index.remove(id);
        }
        Ok(())
    }
}

#[async_trait]
impl MemoryRepository for MarkdownMemoryRepository {
    async fn write(
        &self,
        memory_id: String,
        record: MemoryWrite,
        now_millis: i64,
    ) -> Result<MemoryRecord, MemoryError> {
        let existing = self.read_record(&memory_id).ok();
        let persisted = MemoryRecord {
            id: memory_id.clone(),
            kind: record.kind,
            title: record.title,
            body: record.body,
            source: record.source,
            created_at: existing.as_ref().map_or(now_millis, |old| old.created_at),
            updated_at: now_millis,
            status: record.status,
        };
        let new_path = self.path_for(&memory_id, persisted.kind)?;
        if let Some(old) = existing {
            let old_path = self.path_for(&memory_id, old.kind)?;
            if old_path != new_path && old_path.exists() {
                std::fs::remove_file(&old_path).map_err(|error| MemoryError::Unavailable {
                    reason: error.to_string(),
                })?;
            }
        }
        let rendered = render_markdown(&persisted);
        std::fs::write(&new_path, rendered).map_err(|error| MemoryError::Unavailable {
            reason: error.to_string(),
        })?;
        if let Ok(mut index) = self.index.write() {
            index.insert(
                memory_id,
                IndexedMemory {
                    kind: persisted.kind,
                    title: persisted.title.clone(),
                    body: persisted.body.clone(),
                },
            );
        }
        Ok(persisted)
    }

    async fn read(&self, memory_id: &str) -> Result<MemoryRecord, MemoryError> {
        self.read_record(memory_id)
    }

    async fn archive(&self, memory_id: &str, now_millis: i64) -> Result<MemoryRecord, MemoryError> {
        let mut record = self.read_record(memory_id)?;
        let source = self.path_for(memory_id, record.kind)?;
        record.kind = MemoryKind::Archive;
        record.status = MemoryStatus::Archived;
        record.updated_at = now_millis;
        let target = self.path_for(memory_id, record.kind)?;
        if source != target {
            std::fs::rename(&source, &target).map_err(|error| MemoryError::Unavailable {
                reason: error.to_string(),
            })?;
        }
        std::fs::write(&target, render_markdown(&record)).map_err(|error| {
            MemoryError::Unavailable {
                reason: error.to_string(),
            }
        })?;
        if let Ok(mut index) = self.index.write() {
            index.remove(memory_id);
        }
        Ok(record)
    }

    async fn forget(&self, memory_id: &str) -> Result<(), MemoryError> {
        self.read_record(memory_id)?;
        self.remove_everywhere(memory_id)
    }

    async fn search(&self, query: &str, limit: u8) -> Result<Vec<MemoryHit>, MemoryError> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let terms: Vec<String> = query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let index = self.index.read().map_err(|_| MemoryError::Unavailable {
            reason: "index lock poisoned".to_string(),
        })?;
        let mut hits = Vec::new();
        for (id, memory) in index.iter() {
            let haystack = format!("{} {}", memory.title, memory.body).to_lowercase();
            if terms.iter().all(|term| haystack.contains(term)) {
                hits.push(MemoryHit {
                    id: id.clone(),
                    kind: memory.kind,
                    title: memory.title.clone(),
                    snippet: snippet(&memory.body, query),
                });
            }
            if hits.len() >= limit as usize {
                break;
            }
        }
        Ok(hits)
    }

    async fn reindex(&self) -> Result<usize, MemoryError> {
        let mut entries = Vec::new();
        collect_markdown(&self.root, MemoryKind::Core, &mut entries)?;
        collect_markdown(
            &self.root.join("projects"),
            MemoryKind::Project,
            &mut entries,
        )?;
        collect_markdown(
            &self.root.join("insights"),
            MemoryKind::Insight,
            &mut entries,
        )?;
        collect_markdown(
            &self.root.join("archive"),
            MemoryKind::Archive,
            &mut entries,
        )?;
        let mut index = self.index.write().map_err(|_| MemoryError::Unavailable {
            reason: "index lock poisoned".to_string(),
        })?;
        index.clear();
        for (id, record) in entries {
            index.insert(
                id,
                IndexedMemory {
                    kind: record.kind,
                    title: record.title,
                    body: record.body,
                },
            );
        }
        Ok(index.len())
    }

    async fn audit_commit(&self, message: &str) -> Result<String, MemoryError> {
        if !self.git_audit {
            return Ok(String::new());
        }
        run_git(&self.root, &["add", "."])?;
        run_git(&self.root, &["commit", "-m", message])?;
        let output = run_git_output(&self.root, &["rev-parse", "HEAD"])?;
        Ok(output.trim().to_string())
    }
}

fn run_git(root: &Path, arguments: &[&str]) -> Result<(), MemoryError> {
    let output = std::process::Command::new("git")
        .args(arguments)
        .current_dir(root)
        .output()
        .map_err(|error| MemoryError::Unavailable {
            reason: format!("failed to launch git: {error}"),
        })?;
    if output.status.success() {
        Ok(())
    } else {
        Err(MemoryError::Unavailable {
            reason: format!(
                "git {} failed: {}",
                arguments.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        })
    }
}

fn run_git_output(root: &Path, arguments: &[&str]) -> Result<String, MemoryError> {
    let output = std::process::Command::new("git")
        .args(arguments)
        .current_dir(root)
        .output()
        .map_err(|error| MemoryError::Unavailable {
            reason: format!("failed to launch git: {error}"),
        })?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(MemoryError::Unavailable {
            reason: format!(
                "git {} failed: {}",
                arguments.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        })
    }
}

fn create_dir(path: PathBuf) -> Result<(), MemoryError> {
    std::fs::create_dir_all(&path).map_err(|error| MemoryError::Unavailable {
        reason: error.to_string(),
    })
}

fn validate_id(id: &str) -> Result<(), MemoryError> {
    let valid = !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|char| char.is_ascii_alphanumeric() || matches!(char, '-' | '_'));
    if valid {
        Ok(())
    } else {
        Err(MemoryError::Unavailable {
            reason: format!("invalid memory id '{id}'"),
        })
    }
}

fn status_string(status: MemoryStatus) -> &'static str {
    match status {
        MemoryStatus::Pending => "pending",
        MemoryStatus::Confirmed => "confirmed",
        MemoryStatus::Archived => "archived",
    }
}

fn kind_string(kind: MemoryKind) -> &'static str {
    match kind {
        MemoryKind::Core => "core",
        MemoryKind::Project => "project",
        MemoryKind::Insight => "lesson",
        MemoryKind::Archive => "archive",
    }
}

fn status_from_string(status: &str) -> Option<MemoryStatus> {
    match status {
        "pending" => Some(MemoryStatus::Pending),
        "confirmed" => Some(MemoryStatus::Confirmed),
        "archived" => Some(MemoryStatus::Archived),
        _ => None,
    }
}

fn render_markdown(record: &MemoryRecord) -> String {
    format!(
        "---\nid: {}\nkind: {}\ntitle: {}\nsource: {}\ncreated_at: {}\nupdated_at: {}\nstatus: {}\n---\n\n# {}\n\n{}\n",
        record.id,
        kind_string(record.kind),
        record.title,
        record.source,
        record.created_at,
        record.updated_at,
        status_string(record.status),
        record.title,
        record.body
    )
}

fn parse_markdown(id: &str, kind: MemoryKind, raw: &str) -> Result<MemoryRecord, MemoryError> {
    let front_matter = raw
        .strip_prefix("---\n")
        .and_then(|remainder| remainder.split_once("\n---\n"))
        .ok_or_else(|| MemoryError::Unavailable {
            reason: format!("memory {id} has no front matter"),
        })?
        .0;
    let mut title = None;
    let mut source = None;
    let mut created_at = None;
    let mut updated_at = None;
    let mut status = None;
    for line in front_matter.lines() {
        if let Some((key, value)) = line.split_once(": ") {
            match key {
                "title" => title = Some(value.to_string()),
                "source" => source = Some(value.to_string()),
                "created_at" => created_at = value.parse::<i64>().ok(),
                "updated_at" => updated_at = value.parse::<i64>().ok(),
                "status" => status = status_from_string(value),
                _ => {}
            }
        }
    }
    let body_start =
        raw.find("\n---\n")
            .map(|index| index + 5)
            .ok_or_else(|| MemoryError::Unavailable {
                reason: format!("memory {id} has no closing front matter"),
            })?;
    let body = raw[body_start..]
        .trim_start_matches("\n")
        .strip_prefix("# ")
        .and_then(|body| body.split_once("\n\n"))
        .map(|(_, body)| body.trim_end().to_string())
        .unwrap_or_default();
    Ok(MemoryRecord {
        id: id.to_string(),
        kind,
        title: title.ok_or_else(|| MemoryError::Unavailable {
            reason: format!("memory {id} has no title"),
        })?,
        body,
        source: source.ok_or_else(|| MemoryError::Unavailable {
            reason: format!("memory {id} has no source"),
        })?,
        created_at: created_at.ok_or_else(|| MemoryError::Unavailable {
            reason: format!("memory {id} has no created_at"),
        })?,
        updated_at: updated_at.ok_or_else(|| MemoryError::Unavailable {
            reason: format!("memory {id} has no updated_at"),
        })?,
        status: status.ok_or_else(|| MemoryError::Unavailable {
            reason: format!("memory {id} has invalid status"),
        })?,
    })
}

fn collect_markdown(
    directory: &Path,
    kind: MemoryKind,
    entries: &mut Vec<(String, MemoryRecord)>,
) -> Result<(), MemoryError> {
    if !directory.exists() {
        return Ok(());
    }
    let read_dir = std::fs::read_dir(directory).map_err(|error| MemoryError::Unavailable {
        reason: error.to_string(),
    })?;
    for entry in read_dir {
        let entry = entry.map_err(|error| MemoryError::Unavailable {
            reason: error.to_string(),
        })?;
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("md") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        let raw = std::fs::read_to_string(&path).map_err(|error| MemoryError::Unavailable {
            reason: error.to_string(),
        })?;
        entries.push((id.to_string(), parse_markdown(id, kind, &raw)?));
    }
    Ok(())
}

fn snippet(body: &str, query: &str) -> String {
    let term = query
        .split_whitespace()
        .next()
        .map(String::from)
        .unwrap_or_default();
    let lowered = body.to_lowercase();
    if let Some(index) = lowered.find(&term.to_lowercase()) {
        let start = index.saturating_sub(30);
        let end = (start + 100).min(body.len());
        body[start..end].to_string()
    } else {
        body.chars().take(100).collect()
    }
}
