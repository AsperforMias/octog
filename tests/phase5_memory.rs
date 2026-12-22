// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 5 Markdown memory acceptance tests (spec §13).

use std::sync::Arc;

use octog::{
    adapters::memory::markdown::MarkdownMemoryRepository,
    adapters::storage::sqlite::memory_fts::SqliteFtsMemoryRepository,
    contracts::{
        errors::MemoryError,
        memory::{MemoryKind, MemoryStatus, MemoryWrite},
        ports::MemoryRepository,
    },
    runtime::memory_manager::MemoryManager,
};
use tempfile::TempDir;

fn write(kind: MemoryKind, title: &str, body: &str) -> MemoryWrite {
    MemoryWrite {
        kind,
        title: title.to_string(),
        body: body.to_string(),
        source: "user:test".to_string(),
        status: MemoryStatus::Pending,
    }
}

#[tokio::test]
async fn sqlite_fts_is_a_rebuildable_derived_index_for_authoritative_markdown() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("memory");
    std::fs::create_dir_all(&root).expect("create memory root");
    let database = temp.path().join("octog.db");

    let repository = SqliteFtsMemoryRepository::open(&root, &database)
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), Vec::new());
    manager
        .write_confirmed(
            "core-memory".to_string(),
            write(
                MemoryKind::Core,
                "Core fact",
                "SQLite FTS5 is a derived search index",
            ),
            1,
        )
        .await
        .expect("write memory");

    let hits = manager.search("derived search", 5).await.expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "core-memory");
    assert_eq!(hits[0].kind, MemoryKind::Core);

    drop(manager);
    let repository = SqliteFtsMemoryRepository::open(&root, &database)
        .await
        .expect("reopen repository");
    let hits = repository
        .search("derived search", 5)
        .await
        .expect("reopen search");
    assert_eq!(hits.len(), 1);

    std::fs::write(
        root.join("core-memory.md"),
        "---\nid: core-memory\nkind: core\ntitle: Core fact\nsource: user:test\ncreated_at: 1\nupdated_at: 2\nstatus: confirmed\n---\n\n# Core fact\n\nExternally updated authoritative text\n",
    )
    .expect("modify markdown");
    let count = repository.reindex().await.expect("rebuild index");
    assert_eq!(count, 1);
    let hits = repository
        .search("externally authoritative", 5)
        .await
        .expect("search rebuild");
    assert_eq!(hits.len(), 1);

    let record = repository
        .read("core-memory")
        .await
        .expect("read authority");
    assert_eq!(record.body, "Externally updated authoritative text");
}

#[tokio::test]
async fn search_detects_markdown_drift_and_rebuilds_the_fts_index() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("memory");
    std::fs::create_dir_all(&root).expect("create memory root");
    let repository = SqliteFtsMemoryRepository::open(&root, &temp.path().join("octog.db"))
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), Vec::new());
    manager
        .write_confirmed(
            "core-memory".to_string(),
            write(
                MemoryKind::Core,
                "Core fact",
                "Search index starts synchronized",
            ),
            1,
        )
        .await
        .expect("write memory");
    let hits = manager
        .search("starts synchronized", 5)
        .await
        .expect("initial search");
    assert_eq!(hits.len(), 1);

    std::fs::write(
        root.join("core-memory.md"),
        "---\nid: core-memory\nkind: core\ntitle: Core fact\nsource: user:test\ncreated_at: 1\nupdated_at: 2\nstatus: confirmed\n---\n\n# Core fact\n\nDrift was repaired before search\n",
    )
    .expect("modify markdown without explicit reindex");
    let hits = manager
        .search("drift repaired", 5)
        .await
        .expect("search after drift");
    assert_eq!(hits.len(), 1);
}

#[tokio::test]
async fn search_detects_fts_row_drift_and_rebuilds_the_index() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("memory");
    std::fs::create_dir_all(&root).expect("create memory root");
    let repository = SqliteFtsMemoryRepository::open(&root, &temp.path().join("octog.db"))
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), Vec::new());
    manager
        .write_confirmed(
            "core-memory".to_string(),
            write(MemoryKind::Core, "Core fact", "Recover corrupted FTS row"),
            1,
        )
        .await
        .expect("write memory");

    let database_path = temp.path().join("octog.db");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect(&database_path.to_string_lossy())
        .await
        .expect("open database");
    sqlx::query("DELETE FROM memory_fts WHERE memory_id = 'core-memory'")
        .execute(&pool)
        .await
        .expect("delete fts row");
    pool.close().await;

    let hits = manager
        .search("recover corrupted", 5)
        .await
        .expect("search after fts drift");
    assert_eq!(hits.len(), 1);
}

#[tokio::test]
async fn search_detects_duplicate_fts_rows_and_rebuilds_the_index() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("memory");
    std::fs::create_dir_all(&root).expect("create memory root");
    let repository = SqliteFtsMemoryRepository::open(&root, &temp.path().join("octog.db"))
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), Vec::new());
    manager
        .write_confirmed(
            "core-memory".to_string(),
            write(
                MemoryKind::Core,
                "Core fact",
                "Deduplicate corrupted FTS rows",
            ),
            1,
        )
        .await
        .expect("write memory");

    let database_path = temp.path().join("octog.db");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect(&database_path.to_string_lossy())
        .await
        .expect("open database");
    sqlx::query(
        "INSERT INTO memory_fts (memory_id, kind, title, body) \
         SELECT memory_id, kind, title, body FROM memory_fts WHERE memory_id = 'core-memory'",
    )
    .execute(&pool)
    .await
    .expect("duplicate fts row");
    pool.close().await;

    let hits = manager
        .search("deduplicate corrupted", 5)
        .await
        .expect("search after duplicate fts rows");
    assert_eq!(hits.len(), 1);
}

#[tokio::test]
async fn archive_and_forget_remove_memory_from_the_fts_index() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("memory");
    std::fs::create_dir_all(&root).expect("create memory root");
    let repository = SqliteFtsMemoryRepository::open(&root, &temp.path().join("octog.db"))
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), Vec::new());
    manager
        .write_confirmed(
            "lesson-1".to_string(),
            write(
                MemoryKind::Insight,
                "Lesson",
                "Archive removes this lesson from search",
            ),
            1,
        )
        .await
        .expect("write lesson");
    manager
        .archive("lesson-1", 2)
        .await
        .expect("archive lesson");
    let hits = manager
        .search("archive removes", 5)
        .await
        .expect("search archived");
    assert!(hits.is_empty());

    manager.forget("lesson-1").await.expect("forget lesson");
    let hits = manager
        .search("archive removes", 5)
        .await
        .expect("search forgotten");
    assert!(hits.is_empty());
    assert!(!root.join("archive").join("lesson-1.md").exists());
}

#[tokio::test]
async fn pending_memory_is_not_searchable() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("memory");
    std::fs::create_dir_all(&root).expect("create memory root");
    let repository = SqliteFtsMemoryRepository::open(&root, &temp.path().join("octog.db"))
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), Vec::new());
    manager
        .propose(
            "project-1".to_string(),
            write(
                MemoryKind::Project,
                "Proposal",
                "Agent inferred this preference",
            ),
            1,
        )
        .await
        .expect("write proposal");
    let hits = manager
        .search("agent inferred", 5)
        .await
        .expect("search pending proposal");
    assert!(hits.is_empty());
}

#[tokio::test]
async fn audit_commit_rebuilds_the_derived_index() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("repo");
    std::fs::create_dir_all(&root).expect("create repository root");
    git(&root, ["init", "--initial-branch", "main"]).expect("init git");
    git(&root, ["config", "user.email", "test@example.com"]).expect("configure git email");
    git(&root, ["config", "user.name", "Test"]).expect("configure git name");

    let repository = SqliteFtsMemoryRepository::open(&root, &temp.path().join("octog.db"))
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), Vec::new());
    manager
        .write_confirmed(
            "core-memory".to_string(),
            write(MemoryKind::Core, "Core fact", "Audited and indexed fact"),
            1,
        )
        .await
        .expect("write memory");
    let commit = manager
        .audit_commit("memory: add audited fact")
        .await
        .expect("audit and reindex");
    assert!(!commit.is_empty());
    let hits = manager
        .search("audited indexed", 5)
        .await
        .expect("search after audit");
    assert_eq!(hits.len(), 1);
}
#[tokio::test]
async fn markdown_is_authoritative_and_the_in_memory_index_is_rebuildable() {
    let temp = TempDir::new().expect("temporary directory");
    let repository = MarkdownMemoryRepository::open(temp.path())
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), Vec::new());
    let record = manager
        .write_confirmed(
            "core-memory".to_string(),
            write(
                MemoryKind::Core,
                "Core fact",
                "Uses Markdown as source of truth",
            ),
            1,
        )
        .await
        .expect("write memory");
    assert_eq!(record.status, MemoryStatus::Confirmed);
    assert!(temp.path().join("core-memory.md").exists());

    let hits = manager.search("markdown truth", 5).await.expect("search");
    assert_eq!(hits.len(), 1);
    let reopened = MarkdownMemoryRepository::open(temp.path())
        .await
        .expect("reopen repository");
    let count = reopened.reindex().await.expect("rebuild index");
    assert_eq!(count, 1);

    std::fs::write(
        temp.path().join("core-memory.md"),
        rendered_markdown("Externally updated"),
    )
    .expect("modify authoritative markdown");
    let reopened = MarkdownMemoryRepository::open(temp.path())
        .await
        .expect("reopen after external edit");
    let record = reopened.read("core-memory").await.expect("reread memory");
    assert_eq!(record.body, "Externally updated");
}

fn rendered_markdown(body: &str) -> String {
    format!(
        "---\nid: core-memory\nkind: core\ntitle: Core fact\nsource: user:test\ncreated_at: 1\nupdated_at: 1\nstatus: confirmed\n---\n\n# Core fact\n\n{body}\n"
    )
}

#[tokio::test]
async fn git_audit_commits_authoritative_markdown_changes() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("repo");
    std::fs::create_dir_all(&root).expect("create repository");
    git(&root, ["init", "--initial-branch", "main"]).expect("init git");
    git(&root, ["config", "user.email", "test@example.com"]).expect("configure git email");
    git(&root, ["config", "user.name", "Test"]).expect("configure git name");

    let repository = MarkdownMemoryRepository::open(&root)
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), Vec::new());
    manager
        .write_confirmed(
            "core-memory".to_string(),
            write(MemoryKind::Core, "Core fact", "Audited fact"),
            1,
        )
        .await
        .expect("write memory");
    let commit = manager
        .audit_commit("memory: add core fact")
        .await
        .expect("audit commit");
    assert!(!commit.is_empty());
}

fn git(
    root: &std::path::Path,
    arguments: impl IntoIterator<Item = &'static str>,
) -> std::io::Result<()> {
    let status = std::process::Command::new("git")
        .args(arguments)
        .current_dir(root)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("git command failed"))
    }
}

#[tokio::test]
async fn archive_and_forget_remove_active_memory_but_preserve_audit_semantics() {
    let temp = TempDir::new().expect("temporary directory");
    let repository = MarkdownMemoryRepository::open(temp.path())
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), Vec::new());
    manager
        .write_confirmed(
            "lesson-1".to_string(),
            write(
                MemoryKind::Insight,
                "Lesson",
                "Do not repeat unsafe commands",
            ),
            1,
        )
        .await
        .expect("write lesson");
    let archived = manager
        .archive("lesson-1", 2)
        .await
        .expect("archive lesson");
    assert!(temp.path().join("archive").join("lesson-1.md").exists());
    assert!(!temp.path().join("insights").join("lesson-1.md").exists());
    assert_eq!(archived.kind, MemoryKind::Archive);

    manager.forget("lesson-1").await.expect("forget lesson");
    assert!(!temp.path().join("archive").join("lesson-1.md").exists());
}

#[tokio::test]
async fn agent_proposals_and_dlp_hits_do_not_become_confirmed_long_term_facts() {
    let temp = TempDir::new().expect("temporary directory");
    let repository = MarkdownMemoryRepository::open(temp.path())
        .await
        .expect("open repository");
    let manager = MemoryManager::new(Arc::new(repository), vec!["SECRET_TOKEN".to_string()]);
    let proposal = manager
        .propose(
            "project-1".to_string(),
            write(
                MemoryKind::Project,
                "Proposal",
                "Agent inferred this preference",
            ),
            1,
        )
        .await
        .expect("write proposal");
    assert_eq!(proposal.status, MemoryStatus::Pending);

    let denied = manager
        .propose(
            "project-2".to_string(),
            write(
                MemoryKind::Project,
                "Denied",
                "SECRET_TOKEN must not persist",
            ),
            2,
        )
        .await;
    assert_eq!(
        denied.unwrap_err(),
        MemoryError::DlpDenied {
            reason: "content contains denied pattern 'SECRET_TOKEN'".to_string()
        }
    );
}
