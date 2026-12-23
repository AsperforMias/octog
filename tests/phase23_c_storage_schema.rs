// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C step C-2 storage coverage on a temporary SQLite database (Issue #11).
//!
//! - Row C-01 at the database layer: the unique child slot is `(parent_task_id, title)`, `agent`
//!   is not part of the key, top-level Tasks never collide with each other, lineage is a valid
//!   forest that cannot be rewritten, and it survives a reopen.
//! - Storage paths outside the orchestration transactions refuse every `WaitingChildren` edge
//!   and every terminal status of a child Task, and a parent cannot complete or be cancelled
//!   while a descendant is non-terminal; generic creation cannot start in `WaitingChildren`.
//! - The orchestration tables enforce their storage-level invariants: ownership between rows,
//!   the wake key and watermark, the inbox key, the quota cap, a complete write-once worker
//!   handle, standing authorization and the `ask_timeout` deadline.
//! - Migration 0016 upgrades a populated version-15 database without losing rows.
//!
//! These are schema and guard tests only. The orchestration behaviour rows (C-02, C-03, C-05,
//! C-07, C-12, C-20, C-21, ...) are proven by later P23-C steps, not by this file.

use std::path::Path;
use std::sync::Arc;

use octog::adapters::storage::sqlite::ledger::SqliteTaskLedger;
use octog::adapters::storage::sqlite::operation_reviews::SqliteOperationReviewRepository;
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::contracts::errors::{StorageError, TaskError};
use octog::contracts::models::{
    OperationId, OperationReviewEvidenceType, OperationReviewId, OperationReviewOutcome, TaskId,
    TaskStatus,
};
use octog::contracts::ports::{
    CreateTaskRequest, OperationReviewRepository, OperationReviewRequest, TaskRepository,
    TaskTransition,
};
use octog::runtime::task_manager::TaskManager;
use sha2::{Digest, Sha384};
use sqlx::SqlitePool;
use tempfile::TempDir;

async fn migrated(path: &Path) -> SqlitePool {
    let pool = open(path).await.expect("open database");
    assert_eq!(
        migration_delta_after_second_run(&pool)
            .await
            .expect("run migrations twice"),
        0,
        "a second migration run must apply nothing"
    );
    pool
}

async fn pool() -> (SqlitePool, TempDir) {
    let temp = TempDir::new().expect("temporary directory");
    let pool = migrated(&temp.path().join("octog.db")).await;
    (pool, temp)
}

/// Resolved through the persisted name (see `phase23_c_task_fsm.rs`, row C-16).
fn waiting_children() -> TaskStatus {
    TaskStatus::parse("waiting_children").expect("TaskStatus has no `waiting_children` status")
}

async fn insert_top_level(pool: &SqlitePool, id: &str, status: &str) {
    sqlx::query("INSERT INTO tasks (id, status, updated_at, created_at) VALUES (?, ?, 1, 1)")
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .expect("insert top-level task");
}

/// Inserts a child the way the dispatch transaction will: one `BEGIN IMMEDIATE`, the parent's
/// root, and a causal number drawn from the parent's counter.
async fn insert_child(
    pool: &SqlitePool,
    id: &str,
    parent: &str,
    agent: &str,
    title: &str,
    status: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let root: String =
        sqlx::query_scalar("SELECT COALESCE(root_task_id, id) FROM tasks WHERE id = ?")
            .bind(parent)
            .fetch_one(&mut *tx)
            .await?;
    let seq: i64 = sqlx::query_scalar(
        "UPDATE tasks SET causal_seq = causal_seq + 1 WHERE id = ? RETURNING causal_seq",
    )
    .bind(parent)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO tasks
            (id, status, updated_at, created_at, parent_task_id, root_task_id, agent, title,
             lineage_seq)
         VALUES (?, ?, 1, 1, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(status)
    .bind(parent)
    .bind(root)
    .bind(agent)
    .bind(title)
    .bind(seq)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database) if database.is_unique_violation())
}

fn is_check_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database) if database.is_check_violation())
}

fn is_foreign_key_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database) if database.is_foreign_key_violation())
}

fn is_not_null_violation(error: &sqlx::Error) -> bool {
    error.to_string().contains("NOT NULL constraint failed")
}

fn raised(error: &sqlx::Error, message: &str) -> bool {
    error.to_string().contains(message)
}

async fn status_of(pool: &SqlitePool, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM tasks WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("task status")
}

/// Seeds an Attempt with its own Session, as the dispatch transaction will (no shared Session).
async fn seed_attempt(pool: &SqlitePool, task: &str, attempt: &str, fencing_token: Option<i64>) {
    let session = format!("session-{attempt}");
    sqlx::query("INSERT INTO sessions (id, created_at) VALUES (?, 1)")
        .bind(&session)
        .execute(pool)
        .await
        .expect("seed session");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at, fencing_token)
         VALUES (?, ?, ?, 'initial', 1, ?)",
    )
    .bind(attempt)
    .bind(task)
    .bind(&session)
    .bind(fencing_token)
    .execute(pool)
    .await
    .expect("seed attempt");
}

async fn seed_operation(pool: &SqlitePool, id: &str, task: &str, attempt: &str, tool: &str) {
    sqlx::query(
        "INSERT INTO operations (id, task_id, attempt_id, status, args_hash, created_at, tool_name)
         VALUES (?, ?, ?, 'Executing', 'hash', 1, ?)",
    )
    .bind(id)
    .bind(task)
    .bind(attempt)
    .bind(tool)
    .execute(pool)
    .await
    .expect("seed operation");
}

fn transition(task: &str, from: TaskStatus, to: TaskStatus) -> TaskTransition {
    TaskTransition {
        task_id: TaskId::new(task),
        from,
        to,
        event_kind: format!("task.{}", to.as_str()),
        event_payload: "{}".to_string(),
        outbox_event_id: format!("{task}-{}-{}", from.as_str(), to.as_str()),
        outbox_topic: "task.lifecycle".to_string(),
        timestamp_millis: 2,
    }
}

async fn column_names(pool: &SqlitePool, table: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
        .bind(table)
        .fetch_all(pool)
        .await
        .expect("table columns")
}

async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("count query")
}

#[tokio::test]
async fn migration_adds_the_orchestration_schema_once() {
    let (pool, _temp) = pool().await;

    let applied: Vec<(String, bool)> =
        sqlx::query_as("SELECT description, success FROM _sqlx_migrations WHERE version = 16")
            .fetch_all(&pool)
            .await
            .expect("migration 16 history");
    assert_eq!(applied, [("subtask orchestration".to_string(), true)]);

    for table in [
        "child_waits",
        "dispatch_quotas",
        "standing_authorizations",
        "task_dispatches",
    ] {
        let exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(&pool)
        .await
        .expect("table lookup");
        assert_eq!(exists, 1, "missing table {table}");
    }
    let expectations: [(&str, &[&str]); 4] = [
        (
            "tasks",
            &[
                "parent_task_id",
                "root_task_id",
                "agent",
                "title",
                "causal_seq",
                "lineage_seq",
            ],
        ),
        ("attempts", &["fencing_token"]),
        (
            "outbox",
            &[
                "parent_task_id",
                "inbox_key",
                "parent_seq",
                "consumed_seq",
                "consumed_attempt_id",
                "handled_at",
            ],
        ),
        ("approvals", &["ask_deadline_at"]),
    ];
    for (table, columns) in expectations {
        let present = column_names(&pool, table).await;
        for column in columns {
            assert!(
                present.iter().any(|name| name == column),
                "{table} lacks column {column}"
            );
        }
    }
}

#[tokio::test]
async fn populated_version_15_database_upgrades_without_losing_rows() {
    const RELEASED: [(i64, &str, &str); 15] = [
        (1, "initial", include_str!("../migrations/0001_initial.sql")),
        (
            2,
            "ledger bindings",
            include_str!("../migrations/0002_ledger_bindings.sql"),
        ),
        (
            3,
            "attempt ledger",
            include_str!("../migrations/0003_attempt_ledger.sql"),
        ),
        (
            4,
            "memory fts",
            include_str!("../migrations/0004_memory_fts.sql"),
        ),
        (
            5,
            "task created at",
            include_str!("../migrations/0005_task_created_at.sql"),
        ),
        (
            6,
            "operation reviews",
            include_str!("../migrations/0006_operation_reviews.sql"),
        ),
        (
            7,
            "retention orchestration",
            include_str!("../migrations/0007_retention_orchestration.sql"),
        ),
        (
            8,
            "retention audit cursor tokens",
            include_str!("../migrations/0008_retention_audit_cursor_tokens.sql"),
        ),
        (
            9,
            "sandbox ticket binding",
            include_str!("../migrations/0009_sandbox_ticket_binding.sql"),
        ),
        (
            10,
            "signal ingestion",
            include_str!("../migrations/0010_signal_ingestion.sql"),
        ),
        (
            11,
            "notice ledger",
            include_str!("../migrations/0011_notice_ledger.sql"),
        ),
        (
            12,
            "notice ledger audit",
            include_str!("../migrations/0012_notice_ledger_audit.sql"),
        ),
        (
            13,
            "evolution ledger",
            include_str!("../migrations/0013_evolution_ledger.sql"),
        ),
        (
            14,
            "domain terminology",
            include_str!("../migrations/0014_domain_terminology.sql"),
        ),
        (
            15,
            "tool operation identity",
            include_str!("../migrations/0015_tool_operation_identity.sql"),
        ),
    ];
    let temp = TempDir::new().expect("temporary directory");
    let pool = open(&temp.path().join("octog.db"))
        .await
        .expect("open version-15 database");
    sqlx::query(
        "CREATE TABLE _sqlx_migrations (
            version BIGINT PRIMARY KEY,
            description TEXT NOT NULL,
            installed_on TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
            success BOOLEAN NOT NULL,
            checksum BLOB NOT NULL,
            execution_time BIGINT NOT NULL
        )",
    )
    .execute(&pool)
    .await
    .expect("migration history table");
    for (version, description, source) in RELEASED {
        sqlx::raw_sql(source)
            .execute(&pool)
            .await
            .expect("released migration");
        sqlx::query(
            "INSERT INTO _sqlx_migrations
                (version, description, success, checksum, execution_time)
             VALUES (?, ?, TRUE, ?, 0)",
        )
        .bind(version)
        .bind(description)
        .bind(Sha384::digest(source.as_bytes()).to_vec())
        .execute(&pool)
        .await
        .expect("released migration history");
    }
    sqlx::raw_sql(
        "INSERT INTO sessions (id, created_at) VALUES ('session', 1);
         INSERT INTO tasks (id, status, updated_at, created_at)
             VALUES ('legacy', 'waiting_approval', 5, 1), ('other', 'completed', 6, 2);
         INSERT INTO attempts (id, task_id, session_id, reason, started_at)
             VALUES ('attempt', 'legacy', 'session', 'initial', 3);
         INSERT INTO operations (id, task_id, attempt_id, status, args_hash, created_at,
                                 tool_name, session_id)
             VALUES ('op', 'legacy', 'attempt', 'Unknown', 'hash', 4, 'fs_write', 'session');
         INSERT INTO approvals (id, task_id, attempt_id, status, worktree_head, snapshot_hash,
                                created_at)
             VALUES ('approval', 'legacy', 'attempt', 'pending', 'head', 'snap', 4);
         INSERT INTO sandbox_tickets (id, approval_id, attempt_id, expires_at, task_id)
             VALUES ('ticket', 'approval', 'attempt', 9, 'legacy');
         INSERT INTO outbox (event_id, topic, payload, created_at)
             VALUES ('event', 'task.lifecycle', '{}', 5);",
    )
    .execute(&pool)
    .await
    .expect("populate version-15 rows");

    assert_eq!(
        migration_delta_after_second_run(&pool)
            .await
            .expect("upgrade to migration 16"),
        0
    );

    let tasks: Vec<(String, String, i64, i64, i64)> = sqlx::query_as(
        "SELECT id, status, created_at, causal_seq,
                parent_task_id IS NULL AND root_task_id IS NULL AND agent IS NULL
                AND title IS NULL AND lineage_seq IS NULL
         FROM tasks ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .expect("upgraded tasks");
    assert_eq!(
        tasks,
        [
            (
                "legacy".to_string(),
                "waiting_approval".to_string(),
                1,
                0,
                1
            ),
            ("other".to_string(), "completed".to_string(), 2, 0, 1),
        ]
    );
    let legacy_rows = (
        count(
            &pool,
            "SELECT COUNT(*) FROM attempts WHERE fencing_token IS NULL",
        )
        .await,
        count(
            &pool,
            "SELECT COUNT(*) FROM operations WHERE status = 'Unknown'",
        )
        .await,
        count(
            &pool,
            "SELECT COUNT(*) FROM approvals WHERE ask_deadline_at IS NULL",
        )
        .await,
        count(&pool, "SELECT COUNT(*) FROM sandbox_tickets").await,
        count(
            &pool,
            "SELECT COUNT(*) FROM outbox WHERE parent_task_id IS NULL AND handled_at IS NULL",
        )
        .await,
    );
    assert_eq!(legacy_rows, (1, 1, 1, 1, 1));
    let foreign_key_violations = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .expect("foreign key check");
    assert!(foreign_key_violations.is_empty());
}

#[tokio::test]
async fn c01_unique_slot_is_parent_and_title_not_agent() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent-a", "running").await;
    insert_top_level(&pool, "parent-b", "running").await;

    insert_child(&pool, "child-1", "parent-a", "codex", "fix-bug", "queued")
        .await
        .expect("first dispatch creates the child");

    // Same (agent, title) again: a follow-up never creates a second row for the slot.
    let same_slot = insert_child(&pool, "child-2", "parent-a", "codex", "fix-bug", "queued")
        .await
        .expect_err("same slot must not create a second child");
    assert!(
        raised(&same_slot, "child slot is already taken"),
        "{same_slot}"
    );

    // Same title under the same parent with another agent: a slot conflict, not a second child.
    let other_agent = insert_child(&pool, "child-3", "parent-a", "claude", "fix-bug", "queued")
        .await
        .expect_err("agent is not part of the slot key");
    assert!(
        raised(&other_agent, "child slot is already taken"),
        "{other_agent}"
    );

    // Same title under a different parent: an independent child.
    insert_child(&pool, "child-4", "parent-b", "codex", "fix-bug", "queued")
        .await
        .expect("a different parent has its own slots");
    // Another title under the first parent: another slot.
    insert_child(&pool, "child-5", "parent-a", "claude", "review", "queued")
        .await
        .expect("a different title is a different slot");

    let children: Vec<(String, String, String, String, i64)> = sqlx::query_as(
        "SELECT id, parent_task_id, root_task_id, agent, lineage_seq FROM tasks
         WHERE parent_task_id IS NOT NULL ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .expect("children");
    assert_eq!(
        children,
        [
            (
                "child-1".to_string(),
                "parent-a".to_string(),
                "parent-a".to_string(),
                "codex".to_string(),
                1
            ),
            (
                "child-4".to_string(),
                "parent-b".to_string(),
                "parent-b".to_string(),
                "codex".to_string(),
                1
            ),
            (
                "child-5".to_string(),
                "parent-a".to_string(),
                "parent-a".to_string(),
                "claude".to_string(),
                // The rejected inserts rolled back their causal number as well.
                2
            ),
        ]
    );
}

#[tokio::test]
async fn c01_unique_index_backs_the_slot_trigger() {
    let (pool, _temp) = pool().await;
    let unique: i64 = sqlx::query_scalar(
        "SELECT \"unique\" FROM pragma_index_list('tasks') WHERE name = 'idx_tasks_child_slot'",
    )
    .fetch_one(&pool)
    .await
    .expect("slot index");
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM pragma_index_info('idx_tasks_child_slot') ORDER BY seqno",
    )
    .fetch_all(&pool)
    .await
    .expect("slot index columns");
    assert_eq!(unique, 1);
    assert_eq!(columns, ["parent_task_id", "title"]);
}

#[tokio::test]
async fn c01_top_level_tasks_are_unaffected_by_the_slot() {
    let (pool, _temp) = pool().await;
    let ledger = SqliteTaskLedger::new(pool.clone());

    for id in ["top-1", "top-2", "top-3"] {
        ledger
            .create(CreateTaskRequest {
                task_id: TaskId::new(id),
                status: TaskStatus::Created,
                created_at_millis: 1,
            })
            .await
            .expect("top-level Tasks never share a slot");
    }

    let lineage: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT parent_task_id IS NULL AND root_task_id IS NULL AND agent IS NULL
                AND title IS NULL AND lineage_seq IS NULL,
                causal_seq
         FROM tasks ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .expect("lineage");
    assert_eq!(lineage, vec![(1, 0); 3], "top-level Tasks carry no lineage");
}

#[tokio::test]
async fn c01_grandchild_inherits_the_root() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "root", "running").await;
    insert_child(&pool, "child", "root", "codex", "implement", "running")
        .await
        .expect("child");
    insert_child(
        &pool,
        "grandchild",
        "child",
        "claude",
        "implement",
        "queued",
    )
    .await
    .expect("a child slot title is scoped to its own parent");

    let row: (String, String) =
        sqlx::query_as("SELECT parent_task_id, root_task_id FROM tasks WHERE id = 'grandchild'")
            .fetch_one(&pool)
            .await
            .expect("grandchild lineage");
    assert_eq!(row, ("child".to_string(), "root".to_string()));
}

#[tokio::test]
async fn c01_lineage_columns_are_all_or_nothing() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent", "running").await;

    let partial_rows = [
        // A title without a parent.
        "INSERT INTO tasks (id, status, updated_at, title) VALUES ('t1', 'queued', 1, 'x')",
        // A parent without a root, agent, title or causal number.
        "INSERT INTO tasks (id, status, updated_at, parent_task_id)
         VALUES ('t2', 'queued', 1, 'parent')",
        // An empty slot title.
        "INSERT INTO tasks
            (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
         VALUES ('t3', 'queued', 1, 'parent', 'parent', 'codex', '', 1)",
        // A Task that is its own parent.
        "INSERT INTO tasks
            (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
         VALUES ('t4', 'queued', 1, 't4', 't4', 'codex', 'x', 1)",
        // A child without an identity.
        "INSERT INTO tasks
            (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
         VALUES (NULL, 'queued', 1, 'parent', 'parent', 'codex', 'x', 1)",
    ];
    for sql in partial_rows {
        let error = sqlx::query(sql)
            .execute(&pool)
            .await
            .expect_err("partial lineage must be rejected");
        // Rows with a parent may be caught by the insert trigger before the CHECK runs.
        assert!(
            is_check_violation(&error)
                || raised(&error, "child root must be the root of its parent")
                || raised(&error, "task parent must exist before its child"),
            "{sql}: {error}"
        );
    }
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM tasks").await, 1);
}

#[tokio::test]
async fn c01_lineage_must_form_a_forest_under_existing_parents() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "root", "running").await;
    insert_top_level(&pool, "unrelated", "running").await;
    insert_child(&pool, "child", "root", "codex", "implement", "running")
        .await
        .expect("child");

    let cases = [
        (
            "an unknown parent",
            "INSERT INTO tasks
                (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
             VALUES ('t1', 'queued', 1, 'missing', 'missing', 'codex', 'x', 1)",
            "task parent must exist before its child",
        ),
        (
            "an unrelated root",
            "INSERT INTO tasks
                (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
             VALUES ('t2', 'queued', 1, 'child', 'unrelated', 'codex', 'x', 1)",
            "child root must be the root of its parent",
        ),
        (
            "itself as root",
            "INSERT INTO tasks
                (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
             VALUES ('t3', 'queued', 1, 'root', 't3', 'codex', 'x', 1)",
            "child root must be the root of its parent",
        ),
        (
            "the parent instead of the root",
            "INSERT INTO tasks
                (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
             VALUES ('t4', 'queued', 1, 'child', 'child', 'codex', 'x', 1)",
            "child root must be the root of its parent",
        ),
        (
            "a two-task cycle in one statement",
            "INSERT INTO tasks
                (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
             VALUES ('c1', 'queued', 1, 'c2', 'c2', 'codex', 'x', 1),
                    ('c2', 'queued', 1, 'c1', 'c1', 'codex', 'y', 1)",
            "task parent must exist before its child",
        ),
    ];
    for (case, sql, message) in cases {
        let error = sqlx::query(sql)
            .execute(&pool)
            .await
            .expect_err("malformed lineage must be rejected");
        assert!(raised(&error, message), "{case}: {error}");
    }
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM tasks WHERE parent_task_id IS NOT NULL"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn c01_lineage_is_immutable_once_written() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent", "running").await;
    insert_top_level(&pool, "other", "running").await;
    insert_top_level(&pool, "top", "queued").await;
    insert_child(&pool, "child", "parent", "codex", "fix-bug", "queued")
        .await
        .expect("child");

    for sql in [
        "UPDATE tasks SET title = 'renamed' WHERE id = 'child'",
        "UPDATE tasks SET agent = 'claude' WHERE id = 'child'",
        "UPDATE tasks SET parent_task_id = 'other', root_task_id = 'other' WHERE id = 'child'",
        "UPDATE tasks SET lineage_seq = 9 WHERE id = 'child'",
        // A top-level Task cannot be adopted after creation either.
        "UPDATE tasks SET parent_task_id = 'parent', root_task_id = 'parent', agent = 'codex',
             title = 'adopted', lineage_seq = 9 WHERE id = 'top'",
    ] {
        let error = sqlx::query(sql)
            .execute(&pool)
            .await
            .expect_err("lineage must not change");
        assert!(
            raised(&error, "task lineage is immutable"),
            "{sql}: {error}"
        );
    }
    // Replacing the row would swap lineage without firing an update trigger; such an insert is
    // either refused or skipped, and the stored lineage is untouched either way.
    for sql in [
        "INSERT OR REPLACE INTO tasks
            (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
         VALUES ('child', 'queued', 1, 'other', 'other', 'codex', 'fix-bug', 1)",
        "INSERT OR REPLACE INTO tasks (id, status, updated_at) VALUES ('child', 'queued', 1)",
        "INSERT INTO tasks (id, status, updated_at) VALUES ('child', 'completed', 1)",
    ] {
        let _ = sqlx::query(sql).execute(&pool).await;
    }
    let replace_slot = sqlx::query(
        "INSERT OR REPLACE INTO tasks
            (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
         VALUES ('usurper', 'queued', 1, 'parent', 'parent', 'claude', 'fix-bug', 2)",
    )
    .execute(&pool)
    .await
    .expect_err("replacement cannot take over an existing slot");
    assert!(
        raised(&replace_slot, "child slot is already taken"),
        "{replace_slot}"
    );

    sqlx::query("UPDATE tasks SET status = 'running', updated_at = 2 WHERE id = 'child'")
        .execute(&pool)
        .await
        .expect("status updates are unaffected");
    let child: (String, String, String, String) = sqlx::query_as(
        "SELECT parent_task_id, root_task_id, title, status FROM tasks WHERE id = 'child'",
    )
    .fetch_one(&pool)
    .await
    .expect("child");
    assert_eq!(
        child,
        (
            "parent".to_string(),
            "parent".to_string(),
            "fix-bug".to_string(),
            "running".to_string()
        )
    );
}

#[tokio::test]
async fn c01_schema_and_lineage_survive_reopen() {
    let temp = TempDir::new().expect("temporary directory");
    let path = temp.path().join("octog.db");
    {
        let pool = migrated(&path).await;
        insert_top_level(&pool, "parent", "running").await;
        insert_child(&pool, "child", "parent", "codex", "fix-bug", "queued")
            .await
            .expect("child");
        pool.close().await;
    }

    let pool = migrated(&path).await;
    let row: (String, String, String, String, i64) = sqlx::query_as(
        "SELECT parent_task_id, root_task_id, agent, title, lineage_seq FROM tasks
         WHERE id = 'child'",
    )
    .fetch_one(&pool)
    .await
    .expect("child after reopen");
    assert_eq!(
        row,
        (
            "parent".to_string(),
            "parent".to_string(),
            "codex".to_string(),
            "fix-bug".to_string(),
            1
        )
    );
    assert_eq!(
        count(&pool, "SELECT causal_seq FROM tasks WHERE id = 'parent'").await,
        1
    );

    let error = insert_child(&pool, "again", "parent", "claude", "fix-bug", "queued")
        .await
        .expect_err("the slot is still enforced after reopen");
    assert!(raised(&error, "child slot is already taken"), "{error}");
    let error = sqlx::query("UPDATE tasks SET title = 'renamed' WHERE id = 'child'")
        .execute(&pool)
        .await
        .expect_err("the immutability trigger is still installed after reopen");
    assert!(raised(&error, "task lineage is immutable"));
}

#[tokio::test]
async fn generic_creation_cannot_start_in_waiting_children() {
    let (pool, _temp) = pool().await;
    let ledger = SqliteTaskLedger::new(pool.clone());

    let error = ledger
        .create(CreateTaskRequest {
            task_id: TaskId::new("parked"),
            status: waiting_children(),
            created_at_millis: 1,
        })
        .await
        .expect_err("a waiting parent cannot be created directly");
    assert!(
        matches!(error, StorageError::PreconditionFailed { .. }),
        "{error:?}"
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM tasks").await, 0);
}

#[tokio::test]
async fn generic_transition_path_refuses_every_waiting_children_edge() {
    let (pool, _temp) = pool().await;
    let waiting = waiting_children();
    let ledger = SqliteTaskLedger::new(pool.clone());
    insert_top_level(&pool, "running", "running").await;
    insert_top_level(&pool, "waiting", waiting.as_str()).await;

    let entering = ledger
        .commit_transition(transition("running", TaskStatus::Running, waiting))
        .await
        .expect_err("entering WaitingChildren needs the orchestration transaction");
    assert!(
        matches!(entering, StorageError::PreconditionFailed { .. }),
        "{entering:?}"
    );
    assert_eq!(status_of(&pool, "running").await, "running");

    // `Queued` here would be a human-resume entry; the other two would skip the wait rows.
    for to in [
        TaskStatus::Queued,
        TaskStatus::Cancelled,
        TaskStatus::NeedsHumanCheck,
    ] {
        let error = ledger
            .commit_transition(transition("waiting", waiting, to))
            .await
            .expect_err("leaving WaitingChildren needs the orchestration transaction");
        assert!(
            matches!(error, StorageError::PreconditionFailed { .. }),
            "waiting_children -> {to}: {error:?}"
        );
        assert_eq!(status_of(&pool, "waiting").await, "waiting_children");
    }

    assert_eq!(
        (
            count(&pool, "SELECT COUNT(*) FROM task_events").await,
            count(&pool, "SELECT COUNT(*) FROM outbox").await
        ),
        (0, 0),
        "a refused edge writes nothing"
    );
}

#[tokio::test]
async fn task_api_cancel_cannot_cancel_a_waiting_parent_without_the_cascade() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "waiting", waiting_children().as_str()).await;
    let manager = TaskManager::new(Arc::new(SqliteTaskLedger::new(pool.clone())));

    let error = manager
        .cancel(&TaskId::new("waiting"), 2)
        .await
        .expect_err("the Task API cancel path does not cascade to descendants");
    assert!(matches!(error, TaskError::Storage(_)), "{error:?}");
    assert_eq!(status_of(&pool, "waiting").await, "waiting_children");
}

#[tokio::test]
async fn generic_path_cannot_end_a_child_task() {
    let (pool, _temp) = pool().await;
    let ledger = SqliteTaskLedger::new(pool.clone());
    let manager = TaskManager::new(Arc::new(SqliteTaskLedger::new(pool.clone())));
    insert_top_level(&pool, "parent", "running").await;
    insert_child(&pool, "child", "parent", "codex", "implement", "running")
        .await
        .expect("child");

    // Completion and failure would skip the parent notice; cancellation would also skip the
    // worker-stop evidence.
    for to in [
        TaskStatus::Completed,
        TaskStatus::Failed,
        TaskStatus::Cancelled,
    ] {
        let error = ledger
            .commit_transition(transition("child", TaskStatus::Running, to))
            .await
            .expect_err("a child ends only through the orchestration transactions");
        assert!(
            matches!(error, StorageError::PreconditionFailed { .. }),
            "running -> {to}: {error:?}"
        );
    }
    let error = manager
        .cancel(&TaskId::new("child"), 2)
        .await
        .expect_err("the Task API cancel path cannot end a child");
    assert!(matches!(error, TaskError::Storage(_)), "{error:?}");
    assert_eq!(status_of(&pool, "child").await, "running");

    ledger
        .commit_transition(transition(
            "child",
            TaskStatus::Running,
            TaskStatus::NeedsHumanCheck,
        ))
        .await
        .expect("a non-terminal suspension of a child is unaffected");
}

#[tokio::test]
async fn parent_cannot_complete_or_cancel_while_a_descendant_is_live() {
    let (pool, _temp) = pool().await;
    let ledger = SqliteTaskLedger::new(pool.clone());
    insert_top_level(&pool, "parent", "running").await;
    insert_child(&pool, "child", "parent", "codex", "implement", "completed")
        .await
        .expect("child");
    insert_child(&pool, "grandchild", "child", "claude", "review", "queued")
        .await
        .expect("grandchild");

    // The direct child is terminal; the live grandchild still blocks the parent.
    for to in [TaskStatus::Completed, TaskStatus::Cancelled] {
        let error = ledger
            .commit_transition(transition("parent", TaskStatus::Running, to))
            .await
            .expect_err("a live descendant blocks the parent's terminal status");
        assert!(
            matches!(error, StorageError::PreconditionFailed { .. }),
            "running -> {to}: {error:?}"
        );
        assert_eq!(status_of(&pool, "parent").await, "running");
    }

    sqlx::query("UPDATE tasks SET status = 'cancelled' WHERE id = 'grandchild'")
        .execute(&pool)
        .await
        .expect("grandchild reaches a terminal status");
    ledger
        .commit_transition(transition(
            "parent",
            TaskStatus::Running,
            TaskStatus::Completed,
        ))
        .await
        .expect("every descendant is terminal");
    assert_eq!(status_of(&pool, "parent").await, "completed");
}

#[tokio::test]
async fn operation_review_cannot_close_a_parent_with_a_live_descendant() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent", "needs_human_check").await;
    insert_child(&pool, "child", "parent", "codex", "implement", "running")
        .await
        .expect("child");
    seed_attempt(&pool, "parent", "parent-attempt", None).await;
    sqlx::query(
        "INSERT INTO operations (id, task_id, attempt_id, status, args_hash, created_at, tool_name)
         VALUES ('op', 'parent', 'parent-attempt', 'Unknown', 'hash', 1, 'sys_session_send')",
    )
    .execute(&pool)
    .await
    .expect("unknown operation");
    let repository = SqliteOperationReviewRepository::new(pool.clone());

    let error = repository
        .submit(OperationReviewRequest {
            review_id: OperationReviewId::new("review"),
            operation_id: OperationId::new("op"),
            task_id: TaskId::new("parent"),
            reviewer: "operator".to_string(),
            reviewed_at_millis: 2,
            outcome: OperationReviewOutcome::ManuallyClosed,
            evidence_type: OperationReviewEvidenceType::HumanVoucher,
            evidence_ref: "voucher".to_string(),
        })
        .await
        .expect_err("closing the parent would reclaim resources of a live child");
    assert!(
        matches!(error, StorageError::OperationReviewRejected { .. }),
        "{error:?}"
    );
    assert_eq!(status_of(&pool, "parent").await, "needs_human_check");
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM operation_reviews").await,
        0
    );
    let review_status: String =
        sqlx::query_scalar("SELECT review_status FROM operations WHERE id = 'op'")
            .fetch_one(&pool)
            .await
            .expect("operation");
    assert_eq!(review_status, "Unreviewed");
}

#[tokio::test]
async fn new_primary_keys_reject_null() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "task", "running").await;
    seed_attempt(&pool, "task", "attempt", Some(1)).await;

    for sql in [
        "INSERT INTO dispatch_quotas
            (parent_attempt_id, parent_task_id, max_dispatches, used, updated_at)
         VALUES (NULL, 'task', 6, 0, 1)",
        "INSERT INTO standing_authorizations
            (authorization_id, principal, subject_id, purpose, tool_scope, source_ref, task_id,
             attempt_id, issued_at, expires_at)
         VALUES (NULL, 'operator', 'acp:codex', 'implement', '[]', 'defaults', 'task',
                 'attempt', 1, 2)",
        "INSERT INTO task_dispatches
            (dispatch_id, operation_id, parent_task_id, parent_attempt_id, child_task_id,
             child_attempt_id, tool_name, purpose, engine_id, session_id, fencing_token,
             parent_seq, created_at)
         VALUES (NULL, 'op', 'task', 'attempt', 'child', 'child-attempt', 'sys_session_send',
                 'implement', 'acp:codex', 'session-attempt', 1, 1, 1)",
    ] {
        let error = sqlx::query(sql)
            .execute(&pool)
            .await
            .expect_err("a NULL identity must be rejected");
        assert!(is_not_null_violation(&error), "{sql}: {error}");
    }
}

#[tokio::test]
async fn wait_resolution_key_admits_one_final_resolution_per_parent_attempt() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent", waiting_children().as_str()).await;
    insert_top_level(&pool, "stranger", "running").await;
    insert_child(&pool, "child", "parent", "codex", "implement", "completed")
        .await
        .expect("child");
    insert_child(
        &pool,
        "other-child",
        "stranger",
        "codex",
        "implement",
        "completed",
    )
    .await
    .expect("child of another parent");
    seed_attempt(&pool, "parent", "attempt-1", None).await;
    seed_attempt(&pool, "parent", "attempt-2", None).await;
    seed_attempt(&pool, "stranger", "stranger-attempt", None).await;

    sqlx::query(
        "INSERT INTO child_waits (parent_task_id, parent_attempt_id, entered_at, deadline_at)
         VALUES ('parent', 'attempt-1', 10, 20)",
    )
    .execute(&pool)
    .await
    .expect("open wait");
    let second_open = sqlx::query(
        "INSERT INTO child_waits (parent_task_id, parent_attempt_id, entered_at)
         VALUES ('parent', 'attempt-2', 11)",
    )
    .execute(&pool)
    .await
    .expect_err("a parent has at most one open wait");
    assert!(is_unique_violation(&second_open), "{second_open}");

    sqlx::query(
        "UPDATE child_waits SET resolution = 'woken', resolved_at = 15,
             resolved_by_child_task_id = 'child', wake_seq = 3
         WHERE parent_task_id = 'parent' AND parent_attempt_id = 'attempt-1'
           AND resolution IS NULL",
    )
    .execute(&pool)
    .await
    .expect("first resolution");
    // Even an unconditional writer cannot overwrite a resolved wait.
    let overwrite = sqlx::query(
        "UPDATE child_waits SET resolution = 'timed_out', resolved_at = 16,
             resolved_by_child_task_id = NULL, wake_seq = NULL
         WHERE parent_task_id = 'parent' AND parent_attempt_id = 'attempt-1'",
    )
    .execute(&pool)
    .await
    .expect_err("a resolution is final");
    assert!(
        raised(&overwrite, "child wait is already resolved"),
        "{overwrite}"
    );

    let malformed = [
        // An unresolved wait naming a child.
        "INSERT INTO child_waits
            (parent_task_id, parent_attempt_id, entered_at, resolved_by_child_task_id)
         VALUES ('parent', 'attempt-2', 11, 'child')",
        // A timeout naming a child.
        "INSERT INTO child_waits
            (parent_task_id, parent_attempt_id, entered_at, resolution, resolved_at,
             resolved_by_child_task_id, wake_seq)
         VALUES ('parent', 'attempt-2', 11, 'timed_out', 12, 'child', 4)",
        // A wake without its watermark.
        "INSERT INTO child_waits
            (parent_task_id, parent_attempt_id, entered_at, resolution, resolved_at,
             resolved_by_child_task_id)
         VALUES ('parent', 'attempt-2', 11, 'woken', 12, 'child')",
        // A deadline before entry.
        "INSERT INTO child_waits (parent_task_id, parent_attempt_id, entered_at, deadline_at)
         VALUES ('parent', 'attempt-2', 11, 11)",
    ];
    for sql in malformed {
        let error = sqlx::query(sql)
            .execute(&pool)
            .await
            .expect_err("malformed wait");
        assert!(is_check_violation(&error), "{sql}: {error}");
    }

    let foreign = [
        // Another Task's Attempt.
        "INSERT INTO child_waits (parent_task_id, parent_attempt_id, entered_at)
         VALUES ('parent', 'stranger-attempt', 11)",
        // A wake by a child of another parent.
        "INSERT INTO child_waits
            (parent_task_id, parent_attempt_id, entered_at, resolution, resolved_at,
             resolved_by_child_task_id, wake_seq)
         VALUES ('parent', 'attempt-2', 11, 'woken', 12, 'other-child', 4)",
    ];
    for sql in foreign {
        let error = sqlx::query(sql)
            .execute(&pool)
            .await
            .expect_err("a wait is owned by its parent");
        assert!(is_foreign_key_violation(&error), "{sql}: {error}");
    }
}

#[tokio::test]
async fn inbox_key_causal_number_and_consumer_are_scoped_to_the_parent() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent-a", "running").await;
    insert_top_level(&pool, "parent-b", "running").await;
    seed_attempt(&pool, "parent-a", "attempt-a", None).await;
    seed_attempt(&pool, "parent-b", "attempt-b", None).await;
    let insert = "INSERT INTO outbox
                      (event_id, topic, payload, created_at, parent_task_id, inbox_key, parent_seq)
                  VALUES (?, 'task.child', '{}', 1, ?, ?, ?)";

    sqlx::query(insert)
        .bind("e1")
        .bind("parent-a")
        .bind("child:c1:a1:completed")
        .bind(1)
        .execute(&pool)
        .await
        .expect("first notice");
    let duplicate_key = sqlx::query(insert)
        .bind("e2")
        .bind("parent-a")
        .bind("child:c1:a1:completed")
        .bind(2)
        .execute(&pool)
        .await
        .expect_err("the same completion delivered twice has one inbox effect");
    assert!(is_unique_violation(&duplicate_key), "{duplicate_key}");
    let duplicate_seq = sqlx::query(insert)
        .bind("e3")
        .bind("parent-a")
        .bind("child:c2:a1:completed")
        .bind(1)
        .execute(&pool)
        .await
        .expect_err("a causal number is issued once per parent");
    assert!(is_unique_violation(&duplicate_seq), "{duplicate_seq}");
    sqlx::query(insert)
        .bind("e4")
        .bind("parent-b")
        .bind("child:c1:a1:completed")
        .bind(1)
        .execute(&pool)
        .await
        .expect("keys and numbers are scoped to their parent");

    let half_addressed = sqlx::query(
        "INSERT INTO outbox (event_id, topic, payload, created_at, parent_task_id)
         VALUES ('e5', 'task.child', '{}', 1, 'parent-a')",
    )
    .execute(&pool)
    .await
    .expect_err("an addressed row needs its key and causal number");
    assert!(is_check_violation(&half_addressed), "{half_addressed}");

    let handled_unread = sqlx::query("UPDATE outbox SET handled_at = 3 WHERE event_id = 'e1'")
        .execute(&pool)
        .await
        .expect_err("only a consumed notice can be handled");
    assert!(is_check_violation(&handled_unread), "{handled_unread}");
    let foreign_reader = sqlx::query(
        "UPDATE outbox SET consumed_seq = 2, consumed_attempt_id = 'attempt-b'
         WHERE event_id = 'e1'",
    )
    .execute(&pool)
    .await
    .expect_err("another Task's Attempt cannot consume this inbox");
    assert!(
        raised(&foreign_reader, "consumed by an Attempt of another Task"),
        "{foreign_reader}"
    );
    sqlx::query(
        "UPDATE outbox SET consumed_seq = 2, consumed_attempt_id = 'attempt-a', handled_at = 3
         WHERE event_id = 'e1'",
    )
    .execute(&pool)
    .await
    .expect("the parent's own Attempt consumes and handles the notice");

    for event_id in ["plain-1", "plain-2"] {
        sqlx::query(
            "INSERT INTO outbox (event_id, topic, payload, created_at)
             VALUES (?, 'task.lifecycle', '{}', 1)",
        )
        .bind(event_id)
        .execute(&pool)
        .await
        .expect("unaddressed outbox rows are unaffected");
    }
}

#[tokio::test]
async fn dispatch_quota_cap_and_owner_are_enforced_by_storage() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent", "running").await;
    insert_top_level(&pool, "stranger", "running").await;
    seed_attempt(&pool, "parent", "attempt-1", None).await;
    sqlx::query(
        "INSERT INTO dispatch_quotas
            (parent_attempt_id, parent_task_id, max_dispatches, used, updated_at)
         VALUES ('attempt-1', 'parent', 6, 6, 1)",
    )
    .execute(&pool)
    .await
    .expect("the cap itself is allowed");

    let over_cap = sqlx::query(
        "UPDATE dispatch_quotas SET used = used + 1 WHERE parent_attempt_id = 'attempt-1'",
    )
    .execute(&pool)
    .await
    .expect_err("a seventh dispatch cannot be committed");
    assert!(is_check_violation(&over_cap), "{over_cap}");
    assert_eq!(
        count(
            &pool,
            "SELECT used FROM dispatch_quotas WHERE parent_attempt_id = 'attempt-1'"
        )
        .await,
        6
    );

    seed_attempt(&pool, "parent", "attempt-2", None).await;
    let wrong_owner = sqlx::query(
        "INSERT INTO dispatch_quotas
            (parent_attempt_id, parent_task_id, max_dispatches, used, updated_at)
         VALUES ('attempt-2', 'stranger', 6, 0, 1)",
    )
    .execute(&pool)
    .await
    .expect_err("a quota row belongs to the Attempt's own Task");
    assert!(is_foreign_key_violation(&wrong_owner), "{wrong_owner}");
}

const DISPATCH_INSERT: &str = "INSERT INTO task_dispatches
    (dispatch_id, operation_id, parent_task_id, parent_attempt_id, child_task_id,
     child_attempt_id, tool_name, purpose, engine_id, session_id, fencing_token, parent_seq,
     created_at)
    VALUES (?, ?, 'parent', ?, ?, ?, 'sys_session_send', ?, 'acp:codex', ?, ?, ?, 1)";

struct Dispatch<'a> {
    id: &'a str,
    operation: &'a str,
    parent_attempt: &'a str,
    child: &'a str,
    child_attempt: &'a str,
    purpose: &'a str,
    session: &'a str,
    fencing_token: i64,
    parent_seq: i64,
}

async fn insert_dispatch(pool: &SqlitePool, dispatch: &Dispatch<'_>) -> Result<(), sqlx::Error> {
    sqlx::query(DISPATCH_INSERT)
        .bind(dispatch.id)
        .bind(dispatch.operation)
        .bind(dispatch.parent_attempt)
        .bind(dispatch.child)
        .bind(dispatch.child_attempt)
        .bind(dispatch.purpose)
        .bind(dispatch.session)
        .bind(dispatch.fencing_token)
        .bind(dispatch.parent_seq)
        .execute(pool)
        .await
        .map(|_| ())
}

async fn dispatch_fixture() -> (SqlitePool, TempDir) {
    let (pool, temp) = pool().await;
    insert_top_level(&pool, "parent", "running").await;
    insert_top_level(&pool, "stranger", "running").await;
    insert_child(&pool, "child", "parent", "codex", "implement", "queued")
        .await
        .expect("child");
    insert_child(
        &pool,
        "foreign-child",
        "stranger",
        "codex",
        "implement",
        "queued",
    )
    .await
    .expect("child of another parent");
    seed_attempt(&pool, "parent", "parent-attempt", None).await;
    seed_attempt(&pool, "stranger", "stranger-attempt", None).await;
    seed_attempt(&pool, "child", "child-attempt-1", Some(1)).await;
    seed_attempt(&pool, "child", "child-attempt-2", Some(2)).await;
    // The parent's governed tool call and the child's own execution operation are distinct rows.
    seed_operation(
        &pool,
        "tool-call",
        "parent",
        "parent-attempt",
        "sys_session_send",
    )
    .await;
    seed_operation(
        &pool,
        "child-op-1",
        "child",
        "child-attempt-1",
        "agent_session",
    )
    .await;
    seed_operation(
        &pool,
        "child-op-2",
        "child",
        "child-attempt-2",
        "agent_session",
    )
    .await;
    (pool, temp)
}

fn valid_dispatch() -> Dispatch<'static> {
    Dispatch {
        id: "d1",
        operation: "child-op-1",
        parent_attempt: "parent-attempt",
        child: "child",
        child_attempt: "child-attempt-1",
        purpose: "implement",
        session: "session-child-attempt-1",
        fencing_token: 1,
        parent_seq: 2,
    }
}

#[tokio::test]
async fn dispatch_mapping_binds_owned_rows_only() {
    let (pool, _temp) = dispatch_fixture().await;

    let mismatches = [
        (
            "the parent's tool-call operation",
            Dispatch {
                operation: "tool-call",
                ..valid_dispatch()
            },
        ),
        (
            "another Attempt's operation",
            Dispatch {
                operation: "child-op-2",
                ..valid_dispatch()
            },
        ),
        (
            "another Task's parent Attempt",
            Dispatch {
                parent_attempt: "stranger-attempt",
                ..valid_dispatch()
            },
        ),
        (
            "a child of another parent",
            Dispatch {
                child: "foreign-child",
                ..valid_dispatch()
            },
        ),
        (
            "another Attempt's Session",
            Dispatch {
                session: "session-child-attempt-2",
                ..valid_dispatch()
            },
        ),
        (
            "a stale fencing token",
            Dispatch {
                fencing_token: 2,
                ..valid_dispatch()
            },
        ),
    ];
    for (case, dispatch) in mismatches {
        let error = insert_dispatch(&pool, &dispatch)
            .await
            .expect_err("a dispatch binds rows it owns");
        assert!(is_foreign_key_violation(&error), "{case}: {error}");
    }
    let narrower = insert_dispatch(
        &pool,
        &Dispatch {
            purpose: "narrower-review",
            ..valid_dispatch()
        },
    )
    .await
    .expect_err("purpose is the flat P0 set");
    assert!(is_check_violation(&narrower), "{narrower}");

    insert_dispatch(&pool, &valid_dispatch())
        .await
        .expect("a dispatch bound to the child's own Attempt, Session, fencing and operation");
    let reused_operation = insert_dispatch(
        &pool,
        &Dispatch {
            id: "d2",
            child_attempt: "child-attempt-2",
            session: "session-child-attempt-2",
            fencing_token: 2,
            parent_seq: 3,
            ..valid_dispatch()
        },
    )
    .await
    .expect_err("one execution operation maps to one dispatch");
    assert!(is_unique_violation(&reused_operation), "{reused_operation}");

    let rebind =
        sqlx::query("UPDATE task_dispatches SET purpose = 'review' WHERE dispatch_id = 'd1'")
            .execute(&pool)
            .await
            .expect_err("the binding never changes");
    assert!(raised(&rebind, "dispatch binding is immutable"), "{rebind}");
}

#[tokio::test]
async fn dispatch_handle_is_complete_and_write_once() {
    let (pool, _temp) = dispatch_fixture().await;
    insert_dispatch(&pool, &valid_dispatch())
        .await
        .expect("dispatch before worker start: no handle yet, as after a crash in between");

    let incomplete: [(&str, &'static str); 6] = [
        (
            "timestamp only",
            "UPDATE task_dispatches SET handle_recorded_at = 5 WHERE dispatch_id = 'd1'",
        ),
        (
            "pid only",
            "UPDATE task_dispatches SET worker_pid = 4242 WHERE dispatch_id = 'd1'",
        ),
        (
            "start identity only",
            "UPDATE task_dispatches SET worker_start_identity = 'linux:boot:99'
             WHERE dispatch_id = 'd1'",
        ),
        (
            "recorded without a start identity",
            "UPDATE task_dispatches SET worker_pid = 4242, handle_recorded_at = 5
             WHERE dispatch_id = 'd1'",
        ),
        (
            "recorded with an empty start identity",
            "UPDATE task_dispatches
             SET worker_pid = 4242, worker_start_identity = '', handle_recorded_at = 5
             WHERE dispatch_id = 'd1'",
        ),
        (
            "engine session without a recorded handle",
            "UPDATE task_dispatches SET engine_session_id = 'acp-session'
             WHERE dispatch_id = 'd1'",
        ),
    ];
    for (case, sql) in incomplete {
        let error = sqlx::query(sql)
            .execute(&pool)
            .await
            .expect_err("a recorded handle carries the full local process identity");
        assert!(is_check_violation(&error), "{case}: {error}");
    }

    sqlx::query(
        "UPDATE task_dispatches
         SET engine_session_id = 'acp-session', worker_pid = 4242,
             worker_start_identity = 'linux:boot:99', handle_recorded_at = 5
         WHERE dispatch_id = 'd1' AND handle_recorded_at IS NULL",
    )
    .execute(&pool)
    .await
    .expect("handle write-back");
    let again = sqlx::query(
        "UPDATE task_dispatches SET worker_pid = 4343, worker_start_identity = 'linux:boot:100'
         WHERE dispatch_id = 'd1'",
    )
    .execute(&pool)
    .await
    .expect_err("a recorded handle is never rewritten");
    assert!(
        raised(&again, "dispatch handle is already recorded"),
        "{again}"
    );
}

#[tokio::test]
async fn standing_authorization_and_ask_deadline_constraints() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "task", "running").await;
    insert_top_level(&pool, "stranger", "running").await;
    seed_attempt(&pool, "task", "attempt", None).await;
    seed_attempt(&pool, "stranger", "stranger-attempt", None).await;
    let insert = "INSERT INTO standing_authorizations
        (authorization_id, principal, subject_id, purpose, tool_scope, source_ref, task_id,
         attempt_id, issued_at, expires_at)
        VALUES (?, 'operator', 'acp:codex', 'implement', ?, 'agent_defaults.implement', 'task',
                ?, 10, ?)";

    sqlx::query(insert)
        .bind("sa-1")
        .bind(r#"["fs_write","git_commit"]"#)
        .bind("attempt")
        .bind(20)
        .execute(&pool)
        .await
        .expect("bounded authorization");
    for (id, scope, expires_at) in [
        ("sa-2", r#"{"tools":"*"}"#, 20),
        ("sa-3", "fs_write", 20),
        ("sa-4", "[]", 10),
    ] {
        let error = sqlx::query(insert)
            .bind(id)
            .bind(scope)
            .bind("attempt")
            .bind(expires_at)
            .execute(&pool)
            .await
            .expect_err("scope must be a JSON array and the TTL positive");
        assert!(is_check_violation(&error), "{id}: {error}");
    }
    let foreign = sqlx::query(insert)
        .bind("sa-5")
        .bind("[]")
        .bind("stranger-attempt")
        .bind(20)
        .execute(&pool)
        .await
        .expect_err("an authorization is bound to an Attempt of its own Task");
    assert!(is_foreign_key_violation(&foreign), "{foreign}");

    let insert_approval = "INSERT INTO approvals
        (id, task_id, attempt_id, status, worktree_head, snapshot_hash, created_at,
         ask_deadline_at)
        VALUES (?, 'task', 'attempt', 'pending', 'head', 'hash', 100, ?)";
    sqlx::query(insert_approval)
        .bind("approval-1")
        .bind(Some(1_100_i64))
        .execute(&pool)
        .await
        .expect("deadline after creation");
    sqlx::query(insert_approval)
        .bind("approval-2")
        .bind(None::<i64>)
        .execute(&pool)
        .await
        .expect("no ask_timeout");
    let stale = sqlx::query(insert_approval)
        .bind("approval-3")
        .bind(Some(100_i64))
        .execute(&pool)
        .await
        .expect_err("a deadline cannot precede the request");
    assert!(is_check_violation(&stale), "{stale}");
}
