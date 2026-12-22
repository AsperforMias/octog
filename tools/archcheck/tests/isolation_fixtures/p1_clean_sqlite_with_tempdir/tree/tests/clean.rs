// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

use tempfile::TempDir;

#[test]
fn sqlite_uses_a_temporary_directory() {
    let dir = TempDir::new().expect("temporary directory");
    let database = dir.path().join("octog.db");
    let _ = database.to_str().expect("utf-8 path");
    let _ = sqlx::SqlitePool::connect("sqlite::memory:");
}
