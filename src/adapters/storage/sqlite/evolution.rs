// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite evolution ledger (RFC 0268 sections 1 and 5).
//!
//! Every state change and its audit row are written inside one `BEGIN IMMEDIATE` transaction.
//! The audit table is insert-only here and rejects UPDATE/DELETE at the database level.

use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::contracts::errors::StorageError;
use crate::contracts::evolution::{
    EvolutionAuditEvent, EvolutionRecord, EvolutionRepository, EvolutionRequest, EvolutionStatus,
    EvolutionTarget, EvolutionTier, RequestId,
};
use crate::kernel::json_digest::canonical_json;

use super::{begin_immediate, busy_as_conflict};

fn corrupted(reason: &str) -> StorageError {
    StorageError::Corrupt {
        reason: reason.to_string(),
    }
}

fn precondition(reason: impl Into<String>) -> StorageError {
    StorageError::PreconditionFailed {
        reason: reason.into(),
    }
}

fn not_found(request_id: &RequestId) -> StorageError {
    StorageError::NotFound {
        entity: "evolution request".to_string(),
        id: request_id.as_str().to_string(),
    }
}

fn status_conflict(request_id: &RequestId) -> StorageError {
    StorageError::Conflict {
        resource: format!("evolution request {} status", request_id.as_str()),
    }
}

/// Classifies a failed write: lock contention and unique constraints are conflicts.
fn write_error(error: sqlx::Error) -> StorageError {
    match &error {
        sqlx::Error::Database(database_error) if database_error.is_unique_violation() => {
            StorageError::Conflict {
                resource: "evolution request id".to_string(),
            }
        }
        _ => busy_as_conflict(error),
    }
}

/// Canonical JSON of a domain value; serialization cannot fail for these types.
fn canonical_payload<T: serde::Serialize>(value: &T) -> Result<String, StorageError> {
    let json = serde_json::to_value(value).map_err(|_| corrupted("evolution payload"))?;
    Ok(canonical_json(&json))
}

fn parse_tier(value: String) -> Result<EvolutionTier, StorageError> {
    EvolutionTier::parse(&value).ok_or_else(|| corrupted("evolution request tier is invalid"))
}

fn parse_status(value: String) -> Result<EvolutionStatus, StorageError> {
    EvolutionStatus::parse(&value).ok_or_else(|| corrupted("evolution request status is invalid"))
}

fn parse_target(kind: &str, payload: &str) -> Result<EvolutionTarget, StorageError> {
    let json: serde_json::Value =
        serde_json::from_str(payload).map_err(|_| corrupted("evolution target payload"))?;
    let target: EvolutionTarget =
        serde_json::from_value(json).map_err(|_| corrupted("evolution target payload"))?;
    if target.kind() != kind {
        return Err(corrupted(
            "evolution target kind does not match its payload",
        ));
    }
    Ok(target)
}

async fn insert_audit(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    request_id: &RequestId,
    event: &EvolutionAuditEvent,
    at_millis: i64,
) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO evolution_audit (request_id, event, payload, at_millis) VALUES (?, ?, ?, ?)",
    )
    .bind(request_id.as_str())
    .bind(event.name())
    .bind(canonical_payload(event)?)
    .bind(at_millis)
    .execute(&mut **tx)
    .await
    .map_err(write_error)?;
    Ok(())
}

/// SQLite implementation of [`EvolutionRepository`].
#[derive(Debug, Clone)]
pub struct SqliteEvolutionRepository {
    pool: SqlitePool,
}

impl SqliteEvolutionRepository {
    /// Creates the repository over an already migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl EvolutionRepository for SqliteEvolutionRepository {
    async fn create(&self, request: EvolutionRequest) -> Result<(), StorageError> {
        if let Some(reason) = request.creation_violation() {
            return Err(precondition(reason));
        }
        let request_id = request.request_id.clone();
        let mut tx = begin_immediate(&self.pool).await?;
        let target_payload = canonical_payload(&request.target)?;
        let event = EvolutionAuditEvent::RequestCreated {
            tier: request.tier,
            authorization_ref: request.authorization_ref.clone(),
        };
        // The audit row goes first so a failed request insert must roll it back; a duplicate id
        // surfaces as the request PRIMARY KEY violation mapped by `write_error`.
        insert_audit(&mut tx, &request_id, &event, request.created_at_millis).await?;
        sqlx::query(
            "INSERT INTO evolution_requests
                 (request_id, tier, status, target_kind, target_payload, stable_commit,
                  authorization_ref, created_at_millis, updated_at_millis)
             VALUES (?, ?, 'Requested', ?, ?, ?, ?, ?, ?)",
        )
        .bind(request_id.as_str())
        .bind(request.tier.as_str())
        .bind(request.target.kind())
        .bind(target_payload)
        .bind(request.stable_commit.as_deref())
        .bind(request.authorization_ref.as_str())
        .bind(request.created_at_millis)
        .bind(request.created_at_millis)
        .execute(&mut *tx)
        .await
        .map_err(write_error)?;
        tx.commit().await.map_err(busy_as_conflict)
    }

    async fn get(&self, request_id: &RequestId) -> Result<EvolutionRecord, StorageError> {
        let row = sqlx::query_as::<
            _,
            (
                String,
                String,
                String,
                String,
                Option<String>,
                String,
                i64,
                i64,
            ),
        >(
            "SELECT tier, status, target_kind, target_payload, stable_commit,
                    authorization_ref, created_at_millis, updated_at_millis
             FROM evolution_requests WHERE request_id = ?",
        )
        .bind(request_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(busy_as_conflict)?
        .ok_or_else(|| not_found(request_id))?;
        let (
            tier,
            status,
            target_kind,
            target_payload,
            stable_commit,
            authorization_ref,
            created_at_millis,
            updated_at_millis,
        ) = row;
        let tier = parse_tier(tier)?;
        let target = parse_target(&target_kind, &target_payload)?;
        Ok(EvolutionRecord {
            request: EvolutionRequest {
                request_id: request_id.clone(),
                tier,
                target,
                stable_commit,
                authorization_ref,
                created_at_millis,
            },
            status: parse_status(status)?,
            updated_at_millis,
        })
    }

    async fn record_status(
        &self,
        request_id: &RequestId,
        expected: EvolutionStatus,
        expected_tier: EvolutionTier,
        expected_target: &EvolutionTarget,
        next: EvolutionStatus,
        event: EvolutionAuditEvent,
        at_millis: i64,
    ) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let stored = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT status, tier, target_kind, target_payload FROM evolution_requests WHERE request_id = ?",
        )
        .bind(request_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        // Compared in the stored form, the same canonical encoding the row was written
        // with.
        let expected_kind = expected_target.kind();
        let expected_payload = canonical_payload(expected_target)?;
        match stored {
            None => {
                tx.rollback().await.map_err(busy_as_conflict)?;
                return Err(not_found(request_id));
            }
            Some((stored, _, _, _)) if stored != expected.as_str() => {
                tx.rollback().await.map_err(busy_as_conflict)?;
                return Err(status_conflict(request_id));
            }
            Some((_, tier, _, _)) if tier != expected_tier.as_str() => {
                // A restart changed the tier after the caller read it: the caller's
                // pipeline no longer owns this request.
                tx.rollback().await.map_err(busy_as_conflict)?;
                return Err(StorageError::Conflict {
                    resource: format!(
                        "evolution request {} tier (stored {tier})",
                        request_id.as_str()
                    ),
                });
            }
            Some((_, _, kind, payload)) if kind != expected_kind || payload != expected_payload => {
                // A tier round trip left the tier equal but replaced the target: the
                // caller's pipeline no longer owns this request.
                tx.rollback().await.map_err(busy_as_conflict)?;
                return Err(StorageError::Conflict {
                    resource: format!(
                        "evolution request {} target (stored {kind})",
                        request_id.as_str()
                    ),
                });
            }
            _ => {}
        }
        let changed = sqlx::query(
            "UPDATE evolution_requests
             SET status = ?, updated_at_millis = ?
             WHERE request_id = ? AND status = ?",
        )
        .bind(next.as_str())
        .bind(at_millis)
        .bind(request_id.as_str())
        .bind(expected.as_str())
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?
        .rows_affected();
        if changed != 1 {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(status_conflict(request_id));
        }
        insert_audit(&mut tx, request_id, &event, at_millis).await?;
        tx.commit().await.map_err(busy_as_conflict)
    }

    async fn change_tier(
        &self,
        request_id: &RequestId,
        next: EvolutionTier,
        target: EvolutionTarget,
        stable_commit: Option<String>,
        authorization_ref: String,
        expected_status: EvolutionStatus,
        restart: bool,
        at_millis: i64,
    ) -> Result<(), StorageError> {
        // The request as it will be stored must satisfy the same creation rules as a new one
        // (RFC 0268 section 1): tier and target agree, only Core carries a 40-hex commit.
        let candidate = EvolutionRequest {
            request_id: request_id.clone(),
            tier: next,
            target: target.clone(),
            stable_commit,
            authorization_ref: authorization_ref.clone(),
            created_at_millis: at_millis,
        };
        if let Some(reason) = candidate.creation_violation() {
            return Err(precondition(reason));
        }
        let stable_commit = candidate.stable_commit;
        let mut tx = begin_immediate(&self.pool).await?;
        let stored = sqlx::query_as::<_, (String, String, String)>(
            "SELECT tier, status, authorization_ref FROM evolution_requests WHERE request_id = ?",
        )
        .bind(request_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        let Some(stored) = stored else {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(not_found(request_id));
        };
        let from = parse_tier(stored.0)?;
        let status = parse_status(stored.1)?;
        if from == next {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(precondition("tier change must select a different tier"));
        }
        if status.is_terminal() {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(precondition(format!(
                "a request in status {} cannot change tier",
                status.as_str()
            )));
        }
        if status != expected_status {
            // The caller decided on a stale read; nothing below is written.
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(status_conflict(request_id));
        }
        if stored.2 == authorization_ref {
            tx.rollback().await.map_err(busy_as_conflict)?;
            return Err(precondition("tier change requires a new authorization_ref"));
        }
        let event = match next.cmp(&from) {
            std::cmp::Ordering::Greater => EvolutionAuditEvent::TierEscalated {
                from,
                to: next,
                authorization_ref: authorization_ref.clone(),
            },
            _ => EvolutionAuditEvent::TierDeescalated {
                from,
                to: next,
                authorization_ref: authorization_ref.clone(),
            },
        };
        let next_status = if restart {
            EvolutionStatus::Requested
        } else {
            // Only the Core pipeline creates the approval row that `AwaitingApproval`
            // waits for. Leaving or entering Core without a restart would strand the
            // request in a status no pipeline can continue.
            if from == EvolutionTier::Core || next == EvolutionTier::Core {
                tx.rollback().await.map_err(busy_as_conflict)?;
                return Err(precondition(
                    "a tier change involving Core must restart the pipeline (restart = true)",
                ));
            }
            EvolutionStatus::AwaitingApproval
        };
        sqlx::query(
            "UPDATE evolution_requests
             SET tier = ?, target_kind = ?, target_payload = ?, stable_commit = ?,
                 status = ?, authorization_ref = ?, updated_at_millis = ?
             WHERE request_id = ?",
        )
        .bind(next.as_str())
        .bind(target.kind())
        .bind(canonical_payload(&target)?)
        .bind(stable_commit.as_deref())
        .bind(next_status.as_str())
        .bind(authorization_ref.as_str())
        .bind(at_millis)
        .bind(request_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(busy_as_conflict)?;
        insert_audit(&mut tx, request_id, &event, at_millis).await?;
        if restart {
            // The restart marker is the row a restart looks for; it commits with the tier.
            insert_audit(
                &mut tx,
                request_id,
                &EvolutionAuditEvent::ValidationStarted {
                    gate: Some("core_escalation".to_string()),
                },
                at_millis,
            )
            .await?;
        }
        tx.commit().await.map_err(busy_as_conflict)
    }

    async fn list_audit(
        &self,
        request_id: &RequestId,
    ) -> Result<Vec<EvolutionAuditEvent>, StorageError> {
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT event, payload FROM evolution_audit WHERE request_id = ? ORDER BY id",
        )
        .bind(request_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(busy_as_conflict)?;
        rows.into_iter()
            .map(|(event, payload)| {
                let parsed: EvolutionAuditEvent = serde_json::from_str(&payload)
                    .map_err(|_| corrupted("evolution audit payload"))?;
                if parsed.name() != event {
                    return Err(corrupted("evolution audit event name does not match"));
                }
                Ok(parsed)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{begin_immediate, migration_delta_after_second_run, open};
    use super::*;
    use crate::contracts::evolution::EvolutionAuditEvent;
    use tempfile::TempDir;

    const CORE_COMMIT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    async fn pool() -> (TempDir, SqlitePool) {
        let temp = TempDir::new().expect("create temporary directory");
        let pool = open(&temp.path().join("octog.db"))
            .await
            .expect("open SQLite pool");
        migration_delta_after_second_run(&pool)
            .await
            .expect("run migrations");
        (temp, pool)
    }

    fn target(tier: EvolutionTier) -> EvolutionTarget {
        match tier {
            EvolutionTier::Skill => EvolutionTarget::Skill {
                slug: "slug".to_string(),
                relative_path: "SKILL.md".to_string(),
                content_sha256: "a".repeat(64),
            },
            EvolutionTier::Tool => EvolutionTarget::Tool {
                directory: "tools/demo".to_string(),
                entry_point: "run.py".to_string(),
            },
            EvolutionTier::Core => EvolutionTarget::CorePatch {
                paths: vec!["src/runtime/mod.rs".to_string()],
            },
        }
    }

    fn request(id: &str, tier: EvolutionTier, authorization_ref: &str) -> EvolutionRequest {
        EvolutionRequest {
            request_id: RequestId::new(id),
            tier,
            target: target(tier),
            stable_commit: (tier == EvolutionTier::Core).then(|| "b".repeat(40)),
            authorization_ref: authorization_ref.to_string(),
            created_at_millis: 10,
        }
    }

    async fn audit_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM evolution_audit")
            .fetch_one(pool)
            .await
            .expect("count audit")
    }

    async fn request_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM evolution_requests")
            .fetch_one(pool)
            .await
            .expect("count requests")
    }

    async fn block_inserts(pool: &SqlitePool, table: &str) {
        let statement = match table {
            "evolution_requests" => {
                "CREATE TRIGGER block_insert BEFORE INSERT ON evolution_requests
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END"
            }
            "evolution_audit" => {
                "CREATE TRIGGER block_insert BEFORE INSERT ON evolution_audit
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END"
            }
            _ => unreachable!("only the two evolution tables are blocked in tests"),
        };
        sqlx::query(statement)
            .execute(pool)
            .await
            .expect("create blocking trigger");
    }

    #[tokio::test]
    async fn create_and_get_round_trip() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let expected = request("request", EvolutionTier::Core, "approval-1");
        repository
            .create(expected.clone())
            .await
            .expect("create request");
        let record = repository
            .get(&expected.request_id)
            .await
            .expect("get request");
        assert_eq!(record.request, expected);
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(
            repository
                .list_audit(&expected.request_id)
                .await
                .expect("list audit"),
            vec![EvolutionAuditEvent::RequestCreated {
                tier: EvolutionTier::Core,
                authorization_ref: "approval-1".to_string(),
            }]
        );
        assert!(matches!(
            repository.get(&RequestId::new("missing")).await,
            Err(StorageError::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn create_rolls_back_audit_when_request_insert_fails() {
        let (_temp, pool) = pool().await;
        block_inserts(&pool, "evolution_requests").await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let error = repository
            .create(request("request", EvolutionTier::Skill, "approval-1"))
            .await
            .expect_err("request insert is blocked");
        assert!(
            matches!(error, StorageError::Unavailable { .. }),
            "{error:?}"
        );
        assert_eq!(audit_count(&pool).await, 0);
        assert_eq!(request_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn create_rolls_back_request_when_audit_insert_fails() {
        let (_temp, pool) = pool().await;
        block_inserts(&pool, "evolution_audit").await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let error = repository
            .create(request("request", EvolutionTier::Skill, "approval-1"))
            .await
            .expect_err("audit insert is blocked");
        assert!(
            matches!(error, StorageError::Unavailable { .. }),
            "{error:?}"
        );
        assert_eq!(request_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn deferred_fk_violation_fails_at_commit() {
        let (_temp, pool) = pool().await;
        let mut tx = begin_immediate(&pool).await.expect("begin immediate");
        insert_audit(
            &mut tx,
            &RequestId::new("unknown"),
            &EvolutionAuditEvent::ValidationStarted { gate: None },
            10,
        )
        .await
        .expect("the deferred foreign key lets the audit insert succeed");
        tx.commit()
            .await
            .expect_err("the foreign key is checked at commit");
        assert_eq!(audit_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn create_rejects_invalid_requests_and_duplicate_ids_without_writing() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let mut skill_with_commit =
            request("skill-with-commit", EvolutionTier::Skill, "approval-1");
        skill_with_commit.stable_commit = Some(CORE_COMMIT.to_string());
        assert!(matches!(
            repository.create(skill_with_commit).await,
            Err(StorageError::PreconditionFailed { .. })
        ));
        let unauthorized = request("unauthorized", EvolutionTier::Skill, "  ");
        assert!(matches!(
            repository.create(unauthorized).await,
            Err(StorageError::PreconditionFailed { .. })
        ));
        assert_eq!(audit_count(&pool).await, 0);
        let valid = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(valid.clone()).await.expect("create");
        assert!(matches!(
            repository.create(valid).await,
            Err(StorageError::Conflict { .. })
        ));
        assert_eq!(audit_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn record_status_appends_audit_in_same_transaction() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        let event = EvolutionAuditEvent::ValidationStarted { gate: None };
        repository
            .record_status(
                &created.request_id,
                EvolutionStatus::Requested,
                EvolutionTier::Skill,
                &created.target,
                EvolutionStatus::Validating,
                event.clone(),
                20,
            )
            .await
            .expect("record status");
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.status, EvolutionStatus::Validating);
        assert_eq!(
            repository
                .list_audit(&created.request_id)
                .await
                .expect("list audit"),
            vec![
                EvolutionAuditEvent::RequestCreated {
                    tier: EvolutionTier::Skill,
                    authorization_ref: "approval-1".to_string()
                },
                event,
            ]
        );
    }

    #[tokio::test]
    async fn record_status_conflict_does_not_append_audit() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        let error = repository
            .record_status(
                &created.request_id,
                EvolutionStatus::Validating,
                EvolutionTier::Skill,
                &created.target,
                EvolutionStatus::Applied,
                EvolutionAuditEvent::Applied {
                    digest_or_commit: "d".repeat(64),
                },
                20,
            )
            .await
            .expect_err("stale expected status");
        assert!(matches!(error, StorageError::Conflict { .. }), "{error:?}");
        assert_eq!(
            repository
                .get(&created.request_id)
                .await
                .expect("get")
                .status,
            EvolutionStatus::Requested
        );
        assert_eq!(audit_count(&pool).await, 1);
        assert!(matches!(
            repository
                .record_status(
                    &RequestId::new("missing"),
                    EvolutionStatus::Requested,
                    EvolutionTier::Skill,
                    &target(EvolutionTier::Skill),
                    EvolutionStatus::Validating,
                    EvolutionAuditEvent::ValidationStarted { gate: None },
                    20
                )
                .await,
            Err(StorageError::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn record_status_after_a_restart_committed_in_between_is_a_conflict() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        // The Skill pipeline read the request, then a restart moved it to Core before its first
        // transition: the Skill pipeline must not write on the Core row.
        repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Core,
                target(EvolutionTier::Core),
                Some(CORE_COMMIT.to_string()),
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                true,
                20,
            )
            .await
            .expect("restart to Core");
        let error = repository
            .record_status(
                &created.request_id,
                EvolutionStatus::Requested,
                EvolutionTier::Skill,
                &created.target,
                EvolutionStatus::Validating,
                EvolutionAuditEvent::ValidationStarted { gate: None },
                21,
            )
            .await
            .expect_err("the tier no longer matches");
        assert!(matches!(error, StorageError::Conflict { .. }), "{error:?}");
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(record.request.tier, EvolutionTier::Core);
        assert_eq!(
            repository
                .list_audit(&created.request_id)
                .await
                .expect("audit")
                .iter()
                .filter(|event| matches!(event, EvolutionAuditEvent::ValidationStarted { .. }))
                .count(),
            1,
            "only the restart marker exists"
        );
    }

    #[tokio::test]
    async fn record_status_after_a_tier_round_trip_is_a_conflict() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        // The Skill pipeline read the request; a restart to Core and back to Skill replaced the
        // target while the tier is equal again. The stale pipeline must not write.
        let mut replaced = target(EvolutionTier::Skill);
        if let EvolutionTarget::Skill { content_sha256, .. } = &mut replaced {
            *content_sha256 = "c".repeat(64);
        }
        for (leg, (tier, next_target)) in [
            (EvolutionTier::Core, target(EvolutionTier::Core)),
            (EvolutionTier::Skill, replaced.clone()),
        ]
        .into_iter()
        .enumerate()
        {
            repository
                .change_tier(
                    &created.request_id,
                    tier,
                    next_target,
                    (tier == EvolutionTier::Core).then(|| CORE_COMMIT.to_string()),
                    format!("approval-{}", leg + 2),
                    EvolutionStatus::Requested,
                    true,
                    20,
                )
                .await
                .expect("tier change");
        }
        let error = repository
            .record_status(
                &created.request_id,
                EvolutionStatus::Requested,
                EvolutionTier::Skill,
                &created.target,
                EvolutionStatus::Validating,
                EvolutionAuditEvent::ValidationStarted { gate: None },
                21,
            )
            .await
            .expect_err("the target no longer matches");
        assert!(matches!(error, StorageError::Conflict { .. }), "{error:?}");
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(record.request.tier, EvolutionTier::Skill);
        assert_ne!(record.request.target, created.target);
        assert_eq!(record.request.target, replaced);
        assert_eq!(
            repository
                .list_audit(&created.request_id)
                .await
                .expect("audit")
                .iter()
                .filter(|event| matches!(event, EvolutionAuditEvent::ValidationStarted { .. }))
                .count(),
            2,
            "only the two restart markers exist; the stale write added none"
        );
    }

    #[tokio::test]
    async fn change_tier_without_authorization_is_rejected() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        for blank in ["", "   "] {
            let error = repository
                .change_tier(
                    &created.request_id,
                    EvolutionTier::Core,
                    target(EvolutionTier::Core),
                    Some(CORE_COMMIT.to_string()),
                    blank.to_string(),
                    EvolutionStatus::Requested,
                    false,
                    20,
                )
                .await
                .expect_err("blank authorization");
            assert!(
                matches!(error, StorageError::PreconditionFailed { .. }),
                "{error:?}"
            );
        }
        let same = repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Skill,
                target(EvolutionTier::Skill),
                None,
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                false,
                20,
            )
            .await
            .expect_err("same tier");
        assert!(matches!(same, StorageError::PreconditionFailed { .. }));
        let reused = repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Core,
                target(EvolutionTier::Core),
                Some(CORE_COMMIT.to_string()),
                "approval-1".to_string(),
                EvolutionStatus::Requested,
                false,
                20,
            )
            .await
            .expect_err("reused authorization");
        assert!(matches!(reused, StorageError::PreconditionFailed { .. }));
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.request.tier, EvolutionTier::Skill);
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(record.request.authorization_ref, "approval-1");
        assert_eq!(record.request.stable_commit, None);
        assert_eq!(audit_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn escalation_to_core_requires_stable_commit() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        let error = repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Core,
                target(EvolutionTier::Core),
                None,
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                false,
                20,
            )
            .await
            .expect_err("escalation without a stable commit");
        assert!(
            matches!(error, StorageError::PreconditionFailed { .. }),
            "{error:?}"
        );
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.request.tier, EvolutionTier::Skill);
        assert_eq!(record.request.stable_commit, None);
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(audit_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn deescalation_clears_stable_commit() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Core, "approval-1");
        repository.create(created.clone()).await.expect("create");
        let error = repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Tool,
                target(EvolutionTier::Tool),
                Some(CORE_COMMIT.to_string()),
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                false,
                20,
            )
            .await
            .expect_err("a de-escalation must not carry a stable commit");
        assert!(
            matches!(error, StorageError::PreconditionFailed { .. }),
            "{error:?}"
        );
        repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Tool,
                target(EvolutionTier::Tool),
                None,
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                true,
                20,
            )
            .await
            .expect("de-escalate");
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.request.tier, EvolutionTier::Tool);
        assert_eq!(record.request.stable_commit, None);
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(audit_count(&pool).await, 3);
    }

    #[tokio::test]
    async fn tier_change_from_terminal_status_is_rejected() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        for status in [
            EvolutionStatus::Applied,
            EvolutionStatus::Rejected,
            EvolutionStatus::RolledBack,
        ] {
            // The pipeline that reaches a terminal status is not wired yet; only the stored
            // status matters for the guard, so the row is moved directly.
            sqlx::query("UPDATE evolution_requests SET status = ? WHERE request_id = ?")
                .bind(status.as_str())
                .bind(created.request_id.as_str())
                .execute(&pool)
                .await
                .expect("force terminal status");
            for (next, stable_commit) in [
                (EvolutionTier::Core, Some(CORE_COMMIT.to_string())),
                (EvolutionTier::Tool, None),
            ] {
                let error = repository
                    .change_tier(
                        &created.request_id,
                        next,
                        target(next),
                        stable_commit,
                        "approval-2".to_string(),
                        EvolutionStatus::Requested,
                        false,
                        20,
                    )
                    .await
                    .expect_err("terminal requests cannot change tier");
                assert!(
                    matches!(error, StorageError::PreconditionFailed { .. }),
                    "{status:?} -> {next:?}: {error:?}"
                );
            }
            let record = repository.get(&created.request_id).await.expect("get");
            assert_eq!(record.status, status);
            assert_eq!(record.request.tier, EvolutionTier::Skill);
            assert_eq!(record.request.authorization_ref, "approval-1");
            assert_eq!(audit_count(&pool).await, 1);
        }
    }

    #[tokio::test]
    async fn tier_change_with_malformed_stable_commit_is_rejected() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Tool, "approval-1");
        repository.create(created.clone()).await.expect("create");
        for commit in [
            "".to_string(),
            "abc".to_string(),
            "B".repeat(40),
            format!("{}0", "b".repeat(40)),
        ] {
            let error = repository
                .change_tier(
                    &created.request_id,
                    EvolutionTier::Core,
                    target(EvolutionTier::Core),
                    Some(commit.clone()),
                    "approval-2".to_string(),
                    EvolutionStatus::Requested,
                    false,
                    20,
                )
                .await
                .expect_err("malformed stable commit");
            assert!(
                matches!(error, StorageError::PreconditionFailed { .. }),
                "{commit}: {error:?}"
            );
        }
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.request.tier, EvolutionTier::Tool);
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(audit_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn escalation_to_core_without_a_restart_is_rejected() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        let error = repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Core,
                target(EvolutionTier::Core),
                Some(CORE_COMMIT.to_string()),
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                false,
                20,
            )
            .await
            .expect_err("Core without a restart would wait for an approval nothing creates");
        assert!(
            matches!(error, StorageError::PreconditionFailed { .. }),
            "{error:?}"
        );
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.request.tier, EvolutionTier::Skill);
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(audit_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn deescalation_from_core_without_a_restart_is_rejected() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Core,
                target(EvolutionTier::Core),
                Some(CORE_COMMIT.to_string()),
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                true,
                20,
            )
            .await
            .expect("escalate to Core");
        let audit_before = audit_count(&pool).await;
        let error = repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Tool,
                target(EvolutionTier::Tool),
                None,
                "approval-3".to_string(),
                EvolutionStatus::Requested,
                false,
                30,
            )
            .await
            .expect_err(
                "leaving Core without a restart would wait for an approval nothing creates",
            );
        assert!(
            matches!(error, StorageError::PreconditionFailed { .. }),
            "{error:?}"
        );
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.request.tier, EvolutionTier::Core);
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(audit_count(&pool).await, audit_before);
    }

    #[tokio::test]
    async fn change_tier_escalates_and_deescalates_with_audit() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Tool,
                target(EvolutionTier::Tool),
                None,
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                false,
                20,
            )
            .await
            .expect("escalate to Tool");
        let escalated = repository.get(&created.request_id).await.expect("get");
        assert_eq!(escalated.request.tier, EvolutionTier::Tool);
        assert_eq!(escalated.request.stable_commit, None);
        assert_eq!(escalated.request.authorization_ref, "approval-2");
        assert_eq!(escalated.status, EvolutionStatus::AwaitingApproval);
        repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Core,
                target(EvolutionTier::Core),
                Some(CORE_COMMIT.to_string()),
                "approval-3".to_string(),
                EvolutionStatus::AwaitingApproval,
                true,
                20,
            )
            .await
            .expect("escalate to Core with a restart");
        let escalated = repository.get(&created.request_id).await.expect("get");
        assert_eq!(escalated.request.tier, EvolutionTier::Core);
        assert_eq!(
            escalated.request.stable_commit.as_deref(),
            Some(CORE_COMMIT)
        );
        assert_eq!(escalated.request.authorization_ref, "approval-3");
        assert_eq!(escalated.status, EvolutionStatus::Requested);
        repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Tool,
                target(EvolutionTier::Tool),
                None,
                "approval-4".to_string(),
                EvolutionStatus::Requested,
                true,
                30,
            )
            .await
            .expect("deescalate with a restart");
        let deescalated = repository.get(&created.request_id).await.expect("get");
        assert_eq!(deescalated.status, EvolutionStatus::Requested);
        assert_eq!(deescalated.request.stable_commit, None);
        assert_eq!(
            repository
                .get(&created.request_id)
                .await
                .expect("get")
                .status,
            EvolutionStatus::Requested
        );
        assert_eq!(
            repository
                .list_audit(&created.request_id)
                .await
                .expect("list audit"),
            vec![
                EvolutionAuditEvent::RequestCreated {
                    tier: EvolutionTier::Skill,
                    authorization_ref: "approval-1".to_string()
                },
                EvolutionAuditEvent::TierEscalated {
                    from: EvolutionTier::Skill,
                    to: EvolutionTier::Tool,
                    authorization_ref: "approval-2".to_string()
                },
                EvolutionAuditEvent::TierEscalated {
                    from: EvolutionTier::Tool,
                    to: EvolutionTier::Core,
                    authorization_ref: "approval-3".to_string()
                },
                EvolutionAuditEvent::ValidationStarted {
                    gate: Some("core_escalation".to_string()),
                },
                EvolutionAuditEvent::TierDeescalated {
                    from: EvolutionTier::Core,
                    to: EvolutionTier::Tool,
                    authorization_ref: "approval-4".to_string()
                },
                EvolutionAuditEvent::ValidationStarted {
                    gate: Some("core_escalation".to_string()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn change_tier_with_a_foreign_target_is_rejected_before_writing() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        let error = repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Core,
                target(EvolutionTier::Skill),
                Some(CORE_COMMIT.to_string()),
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                false,
                20,
            )
            .await
            .expect_err("foreign target");
        assert!(matches!(error, StorageError::PreconditionFailed { .. }));
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.request.tier, EvolutionTier::Skill);
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(audit_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn restart_commits_the_tier_the_status_and_the_marker_together() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Core,
                target(EvolutionTier::Core),
                Some(CORE_COMMIT.to_string()),
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                true,
                20,
            )
            .await
            .expect("escalate with restart");
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.request.tier, EvolutionTier::Core);
        assert_eq!(record.status, EvolutionStatus::Requested);
        assert_eq!(
            repository
                .list_audit(&created.request_id)
                .await
                .expect("list audit")
                .into_iter()
                .map(|event| event.name())
                .collect::<Vec<_>>(),
            vec!["RequestCreated", "TierEscalated", "ValidationStarted"]
        );
    }

    #[tokio::test]
    async fn tier_change_on_a_stale_status_writes_nothing() {
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        sqlx::query("UPDATE evolution_requests SET status = 'Validating' WHERE request_id = ?")
            .bind(created.request_id.as_str())
            .execute(&pool)
            .await
            .expect("force validating");
        let error = repository
            .change_tier(
                &created.request_id,
                EvolutionTier::Core,
                target(EvolutionTier::Core),
                Some(CORE_COMMIT.to_string()),
                "approval-2".to_string(),
                EvolutionStatus::Requested,
                true,
                20,
            )
            .await
            .expect_err("stale status");
        assert!(matches!(error, StorageError::Conflict { .. }), "{error:?}");
        let record = repository.get(&created.request_id).await.expect("get");
        assert_eq!(record.request.tier, EvolutionTier::Skill);
        assert_eq!(record.request.authorization_ref, "approval-1");
        assert_eq!(record.status, EvolutionStatus::Validating);
        assert_eq!(audit_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn audit_has_no_mutation_path() {
        // The adapter source is the Port's only writer: it must never update or delete audit.
        let source = include_str!("evolution.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source precedes the tests");
        assert!(!source.contains("UPDATE evolution_audit"));
        assert!(!source.contains("DELETE FROM evolution_audit"));
        let (_temp, pool) = pool().await;
        let repository = SqliteEvolutionRepository::new(pool.clone());
        let created = request("request", EvolutionTier::Skill, "approval-1");
        repository.create(created.clone()).await.expect("create");
        for statement in [
            "UPDATE evolution_audit SET payload = '{}' WHERE request_id = 'request'",
            "DELETE FROM evolution_audit WHERE request_id = 'request'",
        ] {
            let error = sqlx::query(statement)
                .execute(&pool)
                .await
                .expect_err("audit rows are append-only");
            assert!(matches!(error, sqlx::Error::Database(_)));
        }
        assert_eq!(audit_count(&pool).await, 1);
    }
}
