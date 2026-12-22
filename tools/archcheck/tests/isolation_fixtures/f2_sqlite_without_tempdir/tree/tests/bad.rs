// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

use sqlx::SqlitePool;

#[test]
fn sqlite_without_temporary_directory() {
    let _ = SqlitePool::connect("file:octog.db");
}
