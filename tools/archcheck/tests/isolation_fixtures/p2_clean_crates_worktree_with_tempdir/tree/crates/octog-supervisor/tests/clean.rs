// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

fn worktree_uses_a_temporary_directory() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let _adapter = GitWorktreeAdapter::new(dir.path(), dir.path());
}
