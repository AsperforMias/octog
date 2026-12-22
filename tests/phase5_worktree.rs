// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 5 Git Worktree adapter tests (spec §14).

use octog::{
    adapters::worktree::git::GitWorktreeAdapter,
    contracts::ports::{WorktreeSnapshot, WorktreeStatePort, WorktreeStateValidator},
};
use tempfile::TempDir;

fn git(root: &std::path::Path, arguments: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(arguments)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        arguments,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn worktrees_are_task_isolated_and_snapshots_detect_drift() {
    let temp = TempDir::new().expect("temporary directory");
    let source = temp.path().join("source");
    let root = temp.path().join("worktrees");
    std::fs::create_dir_all(&source).expect("create source");
    git(&source, &["init", "--initial-branch", "main"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    git(&source, &["config", "user.name", "Test"]);
    std::fs::write(source.join("file.txt"), "initial").expect("write initial file");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "initial"]);

    let adapter = GitWorktreeAdapter::new(&source, &root);
    let first = adapter
        .create("task-1", "octog/task-1")
        .expect("create first worktree");
    let second = adapter
        .create("task-2", "octog/task-2")
        .expect("create second worktree");
    assert_ne!(first.path, second.path);
    assert!(first.path.join(".git").exists());

    let snapshot = adapter
        .snapshot(first.path.to_string_lossy().to_string())
        .await
        .expect("capture snapshot");
    std::fs::write(first.path.join("file.txt"), "drift").expect("introduce drift");
    let drift = adapter
        .validate(
            &WorktreeSnapshot {
                head: snapshot.head.clone(),
                state_hash: snapshot.state_hash.clone(),
                clean: true,
            },
            first.path.to_string_lossy().to_string(),
        )
        .await
        .expect("validate drift");
    assert_eq!(drift, octog::contracts::ports::WorktreeValidation::Mismatch);
}

#[tokio::test]
async fn cleanup_refuses_uncommitted_changes() {
    let temp = TempDir::new().expect("temporary directory");
    let source = temp.path().join("source");
    let root = temp.path().join("worktrees");
    std::fs::create_dir_all(&source).expect("create source");
    git(&source, &["init", "--initial-branch", "main"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    git(&source, &["config", "user.name", "Test"]);
    std::fs::write(source.join("file.txt"), "initial").expect("write initial file");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "initial"]);

    let adapter = GitWorktreeAdapter::new(&source, &root);
    let worktree = adapter
        .create("task-1", "octog/task-1")
        .expect("create worktree");
    std::fs::write(worktree.path.join("file.txt"), "uncommitted").expect("modify worktree");
    let result = adapter.remove(&worktree);
    assert!(result.is_err());
    assert!(worktree.path.exists());
}
