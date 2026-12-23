// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! P23-C step C-2 storage coverage on a temporary SQLite database (Issue #11).
//!
//! - Row C-01 at the database layer: the unique child slot is `(parent_task_id, title)`, `agent`
//!   is not part of the key, top-level Tasks never collide with each other, and lineage survives
//!   a reopen.
//! - The generic transition path refuses every `WaitingChildren` edge (no human-resume entry,
//!   no bypass of the wait/wake rows), and a parent cannot complete or be cancelled while a
//!   descendant is non-terminal.
//! - The orchestration tables enforce their storage-level invariants (wake key, inbox key,
//!   quota cap, dispatch handle, standing authorization, `ask_timeout` deadline).
//!
//! These are schema and guard tests only. The orchestration behaviour rows (C-02, C-03, C-05,
//! C-07, C-12, C-20, C-21, ...) are proven by later P23-C steps, not by this file.

use std::path::Path;
use std::sync::Arc;

use octog::adapters::storage::sqlite::ledger::SqliteTaskLedger;
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::contracts::errors::{StorageError, TaskError};
use octog::contracts::models::{TaskId, TaskStatus};
use octog::contracts::ports::{CreateTaskRequest, TaskRepository, TaskTransition};
use octog::runtime::task_manager::TaskManager;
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

async fn status_of(pool: &SqlitePool, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM tasks WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("task status")
}

async fn seed_attempt(pool: &SqlitePool, task: &str, attempt: &str) {
    sqlx::query("INSERT OR IGNORE INTO sessions (id, created_at) VALUES ('session', 1)")
        .execute(pool)
        .await
        .expect("seed session");
    sqlx::query(
        "INSERT INTO attempts (id, task_id, session_id, reason, started_at)
         VALUES (?, ?, 'session', 'initial', 1)",
    )
    .bind(attempt)
    .bind(task)
    .execute(pool)
    .await
    .expect("seed attempt");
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

#[tokio::test]
async fn migration_adds_the_orchestration_schema_once() {
    let (pool, _temp) = pool().await;

    let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .expect("migration version");
    assert_eq!(version, 16);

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
    let expectations: [(&str, &[&str]); 5] = [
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
            ],
        ),
        ("approvals", &["ask_deadline_at"]),
        ("sandbox_tickets", &["standing_authorization_id"]),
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
async fn c01_unique_slot_is_parent_and_title_not_agent() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent-a", "running").await;
    insert_top_level(&pool, "parent-b", "running").await;

    insert_child(&pool, "child-1", "parent-a", "codex", "fix-bug", "queued")
        .await
        .expect("first dispatch creates the child");

    // Same (agent, title) again: a follow-up is a new Attempt of child-1, never a second row.
    let same_slot = insert_child(&pool, "child-2", "parent-a", "codex", "fix-bug", "queued")
        .await
        .expect_err("same slot must not create a second child");
    assert!(is_unique_violation(&same_slot), "{same_slot}");

    // Same title under the same parent with another agent: a slot conflict, not a second child.
    let other_agent = insert_child(&pool, "child-3", "parent-a", "claude", "fix-bug", "queued")
        .await
        .expect_err("agent is not part of the slot key");
    assert!(is_unique_violation(&other_agent), "{other_agent}");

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
    ];
    for sql in partial_rows {
        let error = sqlx::query(sql)
            .execute(&pool)
            .await
            .expect_err("partial lineage must be rejected");
        assert!(is_check_violation(&error), "{sql}: {error}");
    }

    let unknown_parent = sqlx::query(
        "INSERT INTO tasks
            (id, status, updated_at, parent_task_id, root_task_id, agent, title, lineage_seq)
         VALUES ('t5', 'queued', 1, 'missing', 'missing', 'codex', 'x', 1)",
    )
    .execute(&pool)
    .await
    .expect_err("a parent must exist");
    assert!(
        matches!(&unknown_parent, sqlx::Error::Database(database) if database.is_foreign_key_violation()),
        "{unknown_parent}"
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
            error.to_string().contains("task lineage is immutable"),
            "{sql}: {error}"
        );
    }

    sqlx::query("UPDATE tasks SET status = 'running', updated_at = 2 WHERE id = 'child'")
        .execute(&pool)
        .await
        .expect("status updates are unaffected");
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
    let causal_seq: i64 = sqlx::query_scalar("SELECT causal_seq FROM tasks WHERE id = 'parent'")
        .fetch_one(&pool)
        .await
        .expect("parent counter after reopen");
    assert_eq!(causal_seq, 1);

    let error = insert_child(&pool, "again", "parent", "claude", "fix-bug", "queued")
        .await
        .expect_err("the slot is still enforced after reopen");
    assert!(is_unique_violation(&error), "{error}");
    let error = sqlx::query("UPDATE tasks SET title = 'renamed' WHERE id = 'child'")
        .execute(&pool)
        .await
        .expect_err("the immutability trigger is still installed after reopen");
    assert!(error.to_string().contains("task lineage is immutable"));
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

    let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_events")
        .fetch_one(&pool)
        .await
        .expect("events");
    let outbox: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
        .fetch_one(&pool)
        .await
        .expect("outbox");
    assert_eq!((events, outbox), (0, 0), "a refused edge writes nothing");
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
async fn wait_resolution_key_admits_one_resolution_per_parent_attempt() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent", waiting_children().as_str()).await;
    insert_child(&pool, "child", "parent", "codex", "implement", "completed")
        .await
        .expect("child");
    seed_attempt(&pool, "parent", "attempt-1").await;
    seed_attempt(&pool, "parent", "attempt-2").await;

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

    let resolve = "UPDATE child_waits SET resolution = ?, resolved_at = 15,
                       resolved_by_child_task_id = ?
                   WHERE parent_task_id = 'parent' AND parent_attempt_id = 'attempt-1'
                     AND resolution IS NULL";
    let first = sqlx::query(resolve)
        .bind("woken")
        .bind("child")
        .execute(&pool)
        .await
        .expect("first resolution")
        .rows_affected();
    let second = sqlx::query(resolve)
        .bind("timed_out")
        .bind(None::<String>)
        .execute(&pool)
        .await
        .expect("second resolution is a no-op")
        .rows_affected();
    assert_eq!((first, second), (1, 0));

    let timeout_by_child = sqlx::query(
        "INSERT INTO child_waits
            (parent_task_id, parent_attempt_id, entered_at, resolution, resolved_at,
             resolved_by_child_task_id)
         VALUES ('parent', 'attempt-2', 11, 'timed_out', 12, 'child')",
    )
    .execute(&pool)
    .await
    .expect_err("only a wake names the child that triggered it");
    assert!(is_check_violation(&timeout_by_child), "{timeout_by_child}");
    let past_deadline = sqlx::query(
        "INSERT INTO child_waits (parent_task_id, parent_attempt_id, entered_at, deadline_at)
         VALUES ('parent', 'attempt-2', 11, 11)",
    )
    .execute(&pool)
    .await
    .expect_err("a wait deadline lies after entry");
    assert!(is_check_violation(&past_deadline), "{past_deadline}");
}

#[tokio::test]
async fn inbox_key_and_causal_number_are_unique_per_parent() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent-a", "running").await;
    insert_top_level(&pool, "parent-b", "running").await;
    let insert = "INSERT INTO outbox
                      (event_id, topic, payload, created_at, parent_task_id, inbox_key, parent_seq)
                  VALUES (?, 'task.child', '{}', 1, ?, ?, ?)";

    sqlx::query(insert)
        .bind("e1")
        .bind("parent-a")
        .bind("child-terminal:c1:a1")
        .bind(1)
        .execute(&pool)
        .await
        .expect("first notice");
    let duplicate_key = sqlx::query(insert)
        .bind("e2")
        .bind("parent-a")
        .bind("child-terminal:c1:a1")
        .bind(2)
        .execute(&pool)
        .await
        .expect_err("the same completion delivered twice has one inbox effect");
    assert!(is_unique_violation(&duplicate_key), "{duplicate_key}");
    let duplicate_seq = sqlx::query(insert)
        .bind("e3")
        .bind("parent-a")
        .bind("child-terminal:c2:a1")
        .bind(1)
        .execute(&pool)
        .await
        .expect_err("a causal number is issued once per parent");
    assert!(is_unique_violation(&duplicate_seq), "{duplicate_seq}");
    sqlx::query(insert)
        .bind("e4")
        .bind("parent-b")
        .bind("child-terminal:c1:a1")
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
async fn dispatch_quota_cap_is_enforced_by_storage() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent", "running").await;
    seed_attempt(&pool, "parent", "attempt-1").await;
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
    let used: i64 = sqlx::query_scalar(
        "SELECT used FROM dispatch_quotas WHERE parent_attempt_id = 'attempt-1'",
    )
    .fetch_one(&pool)
    .await
    .expect("quota row");
    assert_eq!(used, 6);
}

#[tokio::test]
async fn dispatch_mapping_binds_one_operation_and_a_complete_handle() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "parent", "running").await;
    insert_child(&pool, "child", "parent", "codex", "implement", "queued")
        .await
        .expect("child");
    seed_attempt(&pool, "parent", "parent-attempt").await;
    seed_attempt(&pool, "child", "child-attempt-1").await;
    seed_attempt(&pool, "child", "child-attempt-2").await;
    sqlx::query(
        "INSERT INTO operations (id, task_id, attempt_id, status, args_hash, created_at, tool_name)
         VALUES ('op-1', 'parent', 'parent-attempt', 'Executing', 'hash', 1, 'sys_session_send')",
    )
    .execute(&pool)
    .await
    .expect("executing operation");
    let insert = "INSERT INTO task_dispatches
        (dispatch_id, operation_id, parent_task_id, parent_attempt_id, child_task_id,
         child_attempt_id, tool_name, purpose, engine_id, session_id, fencing_token, parent_seq,
         created_at, worker_pid, worker_start_time, handle_recorded_at)
        VALUES (?, 'op-1', 'parent', 'parent-attempt', 'child', ?, 'sys_session_send', ?,
                'acp:codex', 'session', 1, ?, 1, ?, ?, ?)";

    let handle_without_record = sqlx::query(insert)
        .bind("d0")
        .bind("child-attempt-1")
        .bind("implement")
        .bind(2)
        .bind(Some(4242_i64))
        .bind(Some(99_i64))
        .bind(None::<i64>)
        .execute(&pool)
        .await
        .expect_err("a worker handle is only present once it was written back");
    assert!(
        is_check_violation(&handle_without_record),
        "{handle_without_record}"
    );
    let unknown_purpose = sqlx::query(insert)
        .bind("d0")
        .bind("child-attempt-1")
        .bind("narrower-review")
        .bind(2)
        .bind(None::<i64>)
        .bind(None::<i64>)
        .bind(None::<i64>)
        .execute(&pool)
        .await
        .expect_err("purpose is the flat P0 set");
    assert!(is_check_violation(&unknown_purpose), "{unknown_purpose}");

    // Committed before the worker starts: no handle yet, as after a crash in between.
    sqlx::query(insert)
        .bind("d1")
        .bind("child-attempt-1")
        .bind("implement")
        .bind(2)
        .bind(None::<i64>)
        .bind(None::<i64>)
        .bind(None::<i64>)
        .execute(&pool)
        .await
        .expect("dispatch mapping before worker start");
    let second_for_operation = sqlx::query(insert)
        .bind("d2")
        .bind("child-attempt-2")
        .bind("implement")
        .bind(3)
        .bind(None::<i64>)
        .bind(None::<i64>)
        .bind(None::<i64>)
        .execute(&pool)
        .await
        .expect_err("one ledger operation maps to one dispatch");
    assert!(
        is_unique_violation(&second_for_operation),
        "{second_for_operation}"
    );

    sqlx::query(
        "UPDATE task_dispatches SET worker_pid = 4242, worker_start_time = 99,
             handle_recorded_at = 5
         WHERE dispatch_id = 'd1'",
    )
    .execute(&pool)
    .await
    .expect("handle write-back");
}

#[tokio::test]
async fn standing_authorization_and_ask_deadline_constraints() {
    let (pool, _temp) = pool().await;
    insert_top_level(&pool, "task", "running").await;
    seed_attempt(&pool, "task", "attempt").await;
    let insert = "INSERT INTO standing_authorizations
        (authorization_id, principal, subject_id, purpose, tool_scope, source_ref, task_id,
         attempt_id, issued_at, expires_at)
        VALUES (?, 'operator', 'acp:codex', 'implement', ?, 'agent_defaults.implement', 'task',
                'attempt', 10, ?)";

    sqlx::query(insert)
        .bind("sa-1")
        .bind(r#"["fs_write","git_commit"]"#)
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
            .bind(expires_at)
            .execute(&pool)
            .await
            .expect_err("scope must be a JSON array and the TTL positive");
        assert!(is_check_violation(&error), "{id}: {error}");
    }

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
