// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! SQLite adapter that persists Phase 19 signals and their cursors atomically.
//!
//! Enforcement point (RFC 0229 section 5): signals, the source state row and the file table are
//! written in one `BEGIN IMMEDIATE` transaction. A failure anywhere leaves the previously
//! committed state untouched, so a restart resumes from the last acknowledged poll.

use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::contracts::errors::StorageError;
use crate::contracts::signals::{
    ConditionalValidators, ExternalSignal, SignalCommit, SignalFileState, SignalRepository,
    SignalSourceId, SignalSourceKind, SourceCursor, StoredSourceState,
};
use crate::kernel::signal_headline::{MAX_HEADLINE_BYTES, sanitise_headline};

use super::{begin_immediate, busy_as_conflict};

/// SQLite extended result codes with primary code `SQLITE_CONSTRAINT` (19).
fn is_constraint_error(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|database_error| database_error.code())
        .and_then(|code| code.parse::<i32>().ok())
        .is_some_and(|code| code & 0xff == 19)
}

/// Classifies a failed write: lock contention is a conflict, a violated constraint is a
/// rejected precondition of this commit, anything else leaves the database unavailable.
///
/// A constraint violation must not read as a transient outage, otherwise a caller would retry an
/// input that can never succeed.
fn write_error(error: sqlx::Error) -> StorageError {
    if is_constraint_error(&error) {
        let message = error
            .as_database_error()
            .map(|database_error| database_error.message().to_string())
            .unwrap_or_default();
        return StorageError::PreconditionFailed {
            reason: format!("signal persistence constraint violated: {message}"),
        };
    }
    busy_as_conflict(error)
}

fn corrupted(reason: impl Into<String>) -> StorageError {
    StorageError::Corrupt {
        reason: reason.into(),
    }
}

fn digest_bytes(digest: &[u8; 32]) -> Vec<u8> {
    digest.to_vec()
}

fn fixed_digest(column: &str, bytes: Vec<u8>) -> Result<[u8; 32], StorageError> {
    bytes.try_into().map_err(|_| {
        corrupted(format!(
            "{column} is not a 32-byte digest in signal_source_state"
        ))
    })
}

fn nullable_digest(bytes: Option<Vec<u8>>) -> Result<Option<[u8; 32]>, StorageError> {
    bytes
        .map(|bytes| fixed_digest("body_digest", bytes))
        .transpose()
}

/// SQLite signal repository.
#[derive(Debug, Clone)]
pub struct SqliteSignalRepository {
    pool: SqlitePool,
}

impl SqliteSignalRepository {
    /// Builds the adapter over an already-migrated pool.
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl SignalRepository for SqliteSignalRepository {
    async fn load_state(
        &self,
        source_id: &SignalSourceId,
    ) -> Result<Option<StoredSourceState>, StorageError> {
        let row = sqlx::query_as::<
            _,
            (
                String,
                Option<String>,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<Vec<u8>>,
                i64,
            ),
        >(
            "SELECT kind, root, cursor_value, etag, last_modified, resume_after, feed_url, \
             body_digest, last_polled_at_millis FROM signal_source_state WHERE source_id = ?",
        )
        .bind(source_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(write_error)?;

        let Some(row) = row else {
            return Ok(None);
        };
        let kind = SignalSourceKind::parse(&row.0)
            .ok_or_else(|| corrupted("unknown kind in signal_source_state"))?;
        Ok(Some(StoredSourceState {
            kind,
            root: row.1,
            cursor: SourceCursor {
                value: row.2,
                validators: ConditionalValidators {
                    etag: row.3,
                    last_modified: row.4,
                },
                resume_after: row.5,
            },
            feed_url: row.6,
            body_digest: nullable_digest(row.7)?,
            last_polled_at_millis: row.8,
        }))
    }

    async fn commit_poll(
        &self,
        source_id: &SignalSourceId,
        signals: &[ExternalSignal],
        commit: &SignalCommit,
    ) -> Result<u64, StorageError> {
        commit
            .validate()
            .map_err(|error| StorageError::PreconditionFailed {
                reason: error.to_string(),
            })?;
        if signals.iter().any(|signal| signal.source_id != *source_id) {
            return Err(StorageError::PreconditionFailed {
                reason: "signal.source_id differs from the committed source".to_string(),
            });
        }
        if signals
            .iter()
            .any(|signal| signal.headline.len() > MAX_HEADLINE_BYTES)
        {
            return Err(StorageError::PreconditionFailed {
                reason: format!("headline exceeds {MAX_HEADLINE_BYTES} bytes"),
            });
        }
        if signals
            .iter()
            .any(|signal| sanitise_headline(&signal.headline) != signal.headline)
        {
            return Err(StorageError::PreconditionFailed {
                reason: "headline was not produced by sanitise_headline".to_string(),
            });
        }
        if commit.files.iter().any(|file| file.len < 0) {
            return Err(StorageError::PreconditionFailed {
                reason: "negative file length".to_string(),
            });
        }
        let mut inserted = 0_u64;
        let mut tx = begin_immediate(&self.pool).await?;
        // Where the previous commit of this scan left off.
        let previous_resume_after = sqlx::query_scalar::<_, Option<String>>(
            "SELECT resume_after FROM signal_source_state WHERE source_id = ?",
        )
        .bind(source_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(write_error)?
        .flatten();
        // Enforcement point (RFC 0229 section 2): a scan may span several polls. Each commit
        // owns exactly the leg it processed, `(previous resume point, new resume point]`; rows
        // outside the leg belong to earlier legs of the same scan or to the not-yet-scanned
        // part and are left alone. A scan that started from the root owns `(-inf, resume point]`,
        // a finished leg owns `(previous, +inf)`, so a completed scan always converges to the
        // exact file table, however many polls it took. A continuation without a stored resume
        // point has no leg and would claim the whole table, so it is rejected before any write.
        let leg = match commit.kind {
            SignalSourceKind::Directory => {
                if !commit.full_scan && previous_resume_after.is_none() {
                    return Err(StorageError::PreconditionFailed {
                        reason: "continuation without a stored resume point".to_string(),
                    });
                }
                let leg_start = if commit.full_scan {
                    None
                } else {
                    previous_resume_after.as_deref()
                };
                Some((leg_start, commit.cursor.resume_after.as_deref()))
            }
            SignalSourceKind::Feed => None,
        };
        if let Some((leg_start, leg_end)) = leg {
            if let (Some(start), Some(end)) = (leg_start, leg_end)
                && end <= start
            {
                return Err(StorageError::PreconditionFailed {
                    reason: "continuation resume point must advance".to_string(),
                });
            }
            let outside = commit.files.iter().any(|file| {
                leg_start.is_some_and(|start| file.rel_path.as_str() <= start)
                    || leg_end.is_some_and(|end| file.rel_path.as_str() > end)
            });
            if outside {
                return Err(StorageError::PreconditionFailed {
                    reason: "file rows outside the processed scan leg".to_string(),
                });
            }
        }

        for signal in signals {
            let result = sqlx::query(
                "INSERT INTO external_signals \
                 (source_id, key, content_digest, headline, observed_at_millis) \
                 VALUES (?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
            )
            .bind(source_id.as_str())
            .bind(&signal.key)
            .bind(digest_bytes(&signal.content_digest))
            .bind(&signal.headline)
            .bind(signal.observed_at_millis)
            .execute(&mut *tx)
            .await
            .map_err(write_error)?;
            inserted += result.rows_affected();
        }

        sqlx::query(
            "INSERT INTO signal_source_state \
             (source_id, kind, root, cursor_value, etag, last_modified, resume_after, feed_url, \
             body_digest, last_polled_at_millis) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (source_id) DO UPDATE SET \
             kind = excluded.kind, root = excluded.root, \
             cursor_value = excluded.cursor_value, etag = excluded.etag, \
             last_modified = excluded.last_modified, resume_after = excluded.resume_after, \
             feed_url = excluded.feed_url, body_digest = excluded.body_digest, \
             last_polled_at_millis = excluded.last_polled_at_millis",
        )
        .bind(source_id.as_str())
        .bind(commit.kind.as_str())
        .bind(&commit.root)
        .bind(&commit.cursor.value)
        .bind(&commit.cursor.validators.etag)
        .bind(&commit.cursor.validators.last_modified)
        .bind(&commit.cursor.resume_after)
        .bind(&commit.feed_url)
        .bind(commit.body_digest.map(|digest| digest_bytes(&digest)))
        .bind(commit.last_polled_at_millis)
        .execute(&mut *tx)
        .await
        .map_err(write_error)?;

        if let Some((leg_start, leg_end)) = leg {
            sqlx::query(
                "DELETE FROM signal_source_files \
                 WHERE source_id = ? \
                 AND (? IS NULL OR rel_path > ?) \
                 AND (? IS NULL OR rel_path <= ?)",
            )
            .bind(source_id.as_str())
            .bind(leg_start)
            .bind(leg_start)
            .bind(leg_end)
            .bind(leg_end)
            .execute(&mut *tx)
            .await
            .map_err(write_error)?;
        }
        for file in &commit.files {
            upsert_file(&mut tx, source_id, file).await?;
        }

        tx.commit().await.map_err(write_error)?;
        Ok(inserted)
    }

    async fn reset_state(&self, source_id: &SignalSourceId) -> Result<(), StorageError> {
        let mut tx = begin_immediate(&self.pool).await?;
        sqlx::query("DELETE FROM signal_source_state WHERE source_id = ?")
            .bind(source_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(write_error)?;
        sqlx::query("DELETE FROM signal_source_files WHERE source_id = ?")
            .bind(source_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(write_error)?;
        tx.commit().await.map_err(write_error)?;
        Ok(())
    }
}

async fn upsert_file(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    source_id: &SignalSourceId,
    file: &SignalFileState,
) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO signal_source_files (source_id, rel_path, mtime_millis, len, digest) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT (source_id, rel_path) DO UPDATE SET \
         mtime_millis = excluded.mtime_millis, len = excluded.len, digest = excluded.digest",
    )
    .bind(source_id.as_str())
    .bind(&file.rel_path)
    .bind(file.mtime_millis)
    .bind(file.len)
    .bind(digest_bytes(&file.digest))
    .execute(&mut **tx)
    .await
    .map_err(write_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::storage::sqlite::{migration_delta_after_second_run, open};
    use tempfile::TempDir;

    const NOW: i64 = 1_700_000_000_000;

    async fn repository() -> (SqliteSignalRepository, TempDir) {
        let temp = TempDir::new().expect("create temporary directory");
        let pool = open(&temp.path().join("octog.db"))
            .await
            .expect("open SQLite pool");
        migration_delta_after_second_run(&pool)
            .await
            .expect("run migrations");
        (SqliteSignalRepository::new(pool), temp)
    }

    fn source() -> SignalSourceId {
        SignalSourceId::new("docs").expect("valid id")
    }

    fn feed_commit(etag: Option<&str>) -> SignalCommit {
        SignalCommit {
            kind: SignalSourceKind::Feed,
            root: None,
            cursor: SourceCursor {
                value: "v1".to_string(),
                resume_after: None,
                validators: ConditionalValidators {
                    etag: etag.map(str::to_string),
                    last_modified: None,
                },
            },
            feed_url: Some("https://example.com/feed.json".to_string()),
            body_digest: Some([9; 32]),
            last_polled_at_millis: NOW,
            files: Vec::new(),
            full_scan: true,
        }
    }

    fn signal(key: &str, digest: u8) -> ExternalSignal {
        ExternalSignal {
            source_id: source(),
            key: key.to_string(),
            content_digest: [digest; 32],
            headline: "entry".to_string(),
            observed_at_millis: NOW,
        }
    }

    fn directory_commit() -> SignalCommit {
        SignalCommit {
            kind: SignalSourceKind::Directory,
            root: Some("/tmp/docs".to_string()),
            cursor: SourceCursor::default(),
            feed_url: None,
            body_digest: None,
            last_polled_at_millis: NOW,
            files: Vec::new(),
            full_scan: true,
        }
    }

    #[tokio::test]
    async fn load_state_is_none_before_the_first_commit() {
        let (repository, _temp) = repository().await;
        assert_eq!(repository.load_state(&source()).await, Ok(None));
    }

    #[tokio::test]
    async fn commit_rejects_signals_of_another_source() {
        let (repository, _temp) = repository().await;
        let mut foreign = signal("a", 1);
        foreign.source_id = SignalSourceId::new("other").expect("valid id");
        let error = repository
            .commit_poll(&source(), &[foreign], &feed_commit(None))
            .await
            .expect_err("a signal of another source must not be stored here");
        assert!(matches!(error, StorageError::PreconditionFailed { .. }));
        assert_eq!(repository.load_state(&source()).await, Ok(None));
    }

    #[tokio::test]
    async fn schema_rejects_states_that_mix_kind_specific_columns() {
        let (repository, _temp) = repository().await;
        let pool = repository.pool.clone();
        let insert = "INSERT INTO signal_source_state \
             (source_id, kind, root, cursor_value, etag, last_modified, resume_after, feed_url, \
             body_digest, last_polled_at_millis) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
        let feed_body = Some(vec![0_u8; 32]);
        for (label, kind, root, etag, resume_after, feed_url, body_digest) in [
            (
                "directory with validators",
                "directory",
                Some("/tmp/docs"),
                Some("\"etag\""),
                None,
                None,
                None,
            ),
            (
                "directory with a body digest",
                "directory",
                Some("/tmp/docs"),
                None,
                None,
                None,
                feed_body.clone(),
            ),
            (
                "feed with a resume point",
                "feed",
                None,
                None,
                Some("a.md"),
                Some("https://example.com/feed.json"),
                feed_body.clone(),
            ),
            (
                "feed without a body digest",
                "feed",
                None,
                None,
                None,
                Some("https://example.com/feed.json"),
                None,
            ),
        ] {
            let result = sqlx::query(insert)
                .bind("mixed")
                .bind(kind)
                .bind(root)
                .bind("v1")
                .bind(etag)
                .bind(Option::<String>::None)
                .bind(resume_after)
                .bind(feed_url)
                .bind(body_digest)
                .bind(NOW)
                .execute(&pool)
                .await;
            assert!(result.is_err(), "{label} must violate the table CHECK");
        }

        let orphan = sqlx::query(
            "INSERT INTO signal_source_files (source_id, rel_path, mtime_millis, len, digest) \
             VALUES ('nowhere', 'a.md', 1, 1, \
             X'0000000000000000000000000000000000000000000000000000000000000000')",
        )
        .execute(&pool)
        .await;
        assert!(
            orphan.is_err(),
            "file rows must belong to a source that has a state row"
        );
    }

    #[tokio::test]
    async fn a_scan_that_always_needs_continuation_still_removes_stale_rows() {
        let (repository, _temp) = repository().await;
        let source = source();
        let pool = repository.pool.clone();
        let file = |rel_path: &str| SignalFileState {
            rel_path: rel_path.to_string(),
            mtime_millis: 1,
            len: 1,
            digest: [1; 32],
        };
        let mut baseline = directory_commit();
        baseline.files = vec![file("a.md"), file("b.md"), file("c.md")];
        repository
            .commit_poll(&source, &[], &baseline)
            .await
            .expect("baseline");

        // Every scan of this tree needs two polls; `c.md` was deleted since the baseline.
        let mut first_leg = directory_commit();
        first_leg.cursor.resume_after = Some("a.md".to_string());
        first_leg.files = vec![file("a.md")];
        repository
            .commit_poll(&source, &[], &first_leg)
            .await
            .expect("first leg");
        let mut last_leg = directory_commit();
        last_leg.full_scan = false;
        last_leg.files = vec![file("b.md")];
        repository
            .commit_poll(&source, &[], &last_leg)
            .await
            .expect("last leg finishes the scan");
        for (rel_path, expected) in [("a.md", 1), ("b.md", 1), ("c.md", 0)] {
            let rows: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM signal_source_files WHERE rel_path = ?")
                    .bind(rel_path)
                    .fetch_one(&pool)
                    .await
                    .expect("count rows");
            assert_eq!(rows, expected, "{rel_path} after the completed scan");
        }
    }

    #[tokio::test]
    async fn continuation_without_a_stored_resume_point_is_rejected_before_writing() {
        let (repository, _temp) = repository().await;
        let source = source();
        let mut stray = directory_commit();
        stray.full_scan = false;
        stray.cursor.resume_after = Some("b.md".to_string());
        stray.files = vec![SignalFileState {
            rel_path: "c.md".to_string(),
            mtime_millis: 1,
            len: 1,
            digest: [1; 32],
        }];
        let error = repository
            .commit_poll(&source, &[signal("a", 1)], &stray)
            .await
            .expect_err("a continuation needs a stored resume point");
        assert!(matches!(error, StorageError::PreconditionFailed { .. }));
        assert_eq!(repository.load_state(&source).await, Ok(None));
    }

    #[tokio::test]
    async fn continuation_resume_point_must_advance() {
        let (repository, _temp) = repository().await;
        let source = source();
        let mut baseline = directory_commit();
        baseline.cursor.resume_after = Some("b.md".to_string());
        repository
            .commit_poll(&source, &[], &baseline)
            .await
            .expect("baseline");
        for resume_after in ["b.md", "a.md"] {
            let mut continuation = directory_commit();
            continuation.full_scan = false;
            continuation.cursor.resume_after = Some(resume_after.to_string());
            let error = repository
                .commit_poll(&source, &[], &continuation)
                .await
                .expect_err("non-advancing continuation must be rejected");
            assert!(matches!(error, StorageError::PreconditionFailed { .. }));
            assert_eq!(
                repository
                    .load_state(&source)
                    .await
                    .unwrap()
                    .unwrap()
                    .cursor
                    .resume_after
                    .as_deref(),
                Some("b.md")
            );
        }
    }

    #[tokio::test]
    async fn file_rows_outside_the_processed_leg_are_rejected() {
        let (repository, _temp) = repository().await;
        let source = source();
        let mut partial = directory_commit();
        partial.cursor.resume_after = Some("b.md".to_string());
        repository
            .commit_poll(&source, &[], &partial)
            .await
            .expect("first leg");

        let mut next_leg = directory_commit();
        next_leg.full_scan = false;
        next_leg.files = vec![SignalFileState {
            rel_path: "a.md".to_string(),
            mtime_millis: 1,
            len: 1,
            digest: [2; 32],
        }];
        let error = repository
            .commit_poll(&source, &[], &next_leg)
            .await
            .expect_err("a row before the leg start must be rejected");
        assert!(matches!(error, StorageError::PreconditionFailed { .. }));
    }

    #[tokio::test]
    async fn commit_deduplicates_on_the_whole_primary_key() {
        let (repository, _temp) = repository().await;
        let first = repository
            .commit_poll(
                &source(),
                &[signal("a", 1), signal("b", 1)],
                &feed_commit(None),
            )
            .await
            .expect("first commit");
        assert_eq!(first, 2);

        let repeat = repository
            .commit_poll(
                &source(),
                &[signal("a", 1), signal("a", 2), signal("b", 1)],
                &feed_commit(None),
            )
            .await
            .expect("second commit");
        assert_eq!(repeat, 1, "only the new digest counts as a new signal");
    }

    #[tokio::test]
    async fn commit_replaces_state_validators_and_the_file_table() {
        let (repository, _temp) = repository().await;
        let source = source();
        repository
            .commit_poll(&source, &[], &feed_commit(None))
            .await
            .expect("commit without validators");
        let loaded = repository
            .load_state(&source)
            .await
            .expect("load state")
            .expect("state exists");
        assert!(loaded.cursor.validators.is_empty());
        assert_eq!(
            loaded.feed_url.as_deref(),
            Some("https://example.com/feed.json")
        );
        assert_eq!(loaded.body_digest, Some([9; 32]));

        repository
            .commit_poll(&source, &[], &feed_commit(Some("\"v2\"")))
            .await
            .expect("commit with validators");
        let loaded = repository
            .load_state(&source)
            .await
            .expect("load state")
            .expect("state exists");
        assert_eq!(loaded.cursor.validators.etag.as_deref(), Some("\"v2\""));

        let stale = SignalFileState {
            rel_path: "old.md".to_string(),
            mtime_millis: 1,
            len: 1,
            digest: [1; 32],
        };
        let mut directory = directory_commit();
        directory.files = vec![stale.clone()];
        repository
            .commit_poll(&source, &[], &directory)
            .await
            .expect("commit directory state");

        directory.files.clear();
        repository
            .commit_poll(&source, &[], &directory)
            .await
            .expect("commit without files");
        let pool = repository.pool.clone();
        let files: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM signal_source_files")
            .fetch_one(&pool)
            .await
            .expect("count files");
        assert_eq!(files, 0, "rows missing from the new table are deleted");
    }

    #[tokio::test]
    async fn resume_after_is_persisted_and_cleared_with_the_cursor() {
        let (repository, _temp) = repository().await;
        let source = source();
        let mut commit = directory_commit();
        commit.cursor.resume_after = Some("b.md".to_string());
        repository
            .commit_poll(&source, &[], &commit)
            .await
            .expect("commit resume point");
        let loaded = repository
            .load_state(&source)
            .await
            .expect("load state")
            .expect("state exists");
        assert_eq!(loaded.cursor.resume_after.as_deref(), Some("b.md"));
        assert_eq!(loaded.kind, SignalSourceKind::Directory);
        assert_eq!(loaded.root.as_deref(), Some("/tmp/docs"));

        commit.cursor.resume_after = None;
        repository
            .commit_poll(&source, &[], &commit)
            .await
            .expect("clear resume point");
        let loaded = repository
            .load_state(&source)
            .await
            .expect("load state")
            .expect("state exists");
        assert_eq!(loaded.cursor.resume_after, None);
    }

    #[tokio::test]
    async fn invalid_input_is_rejected_as_a_precondition_without_writing() {
        let (repository, _temp) = repository().await;
        let source = source();
        repository
            .commit_poll(&source, &[signal("a", 1)], &feed_commit(None))
            .await
            .expect("first commit");

        let mut broken = directory_commit();
        broken.files = vec![SignalFileState {
            rel_path: "x".to_string(),
            mtime_millis: 0,
            len: -1,
            digest: [0; 32],
        }];
        let error = repository
            .commit_poll(&source, &[signal("b", 1)], &broken)
            .await
            .expect_err("a negative length is a rejected precondition");
        assert!(matches!(error, StorageError::PreconditionFailed { .. }));

        let inconsistent = repository
            .commit_poll(
                &source,
                &[],
                &SignalCommit {
                    files: vec![SignalFileState {
                        rel_path: "x".to_string(),
                        mtime_millis: 0,
                        len: 0,
                        digest: [0; 32],
                    }],
                    ..feed_commit(None)
                },
            )
            .await
            .expect_err("a feed source cannot carry file rows");
        assert!(matches!(
            inconsistent,
            StorageError::PreconditionFailed { .. }
        ));

        let mut oversized = signal("b", 1);
        oversized.headline = "é".repeat(300);
        let error = repository
            .commit_poll(&source, &[oversized], &feed_commit(None))
            .await
            .expect_err("a headline over 512 bytes is a rejected precondition");
        assert!(matches!(error, StorageError::PreconditionFailed { .. }));

        let mut at_limit = signal("c", 1);
        at_limit.headline = "é".repeat(256);
        assert_eq!(
            repository
                .commit_poll(&source, &[at_limit], &feed_commit(None))
                .await
                .expect("a 512-byte headline is accepted"),
            1
        );

        let mut unsanitised = signal("d", 1);
        unsanitised.headline = "\u{1b}[31mred".to_string();
        let error = repository
            .commit_poll(&source, &[unsanitised], &feed_commit(None))
            .await
            .expect_err("a headline with a terminal sequence is a rejected precondition");
        assert!(matches!(error, StorageError::PreconditionFailed { .. }));

        let loaded = repository
            .load_state(&source)
            .await
            .expect("load state")
            .expect("state exists");
        assert_eq!(loaded.cursor.value, "v1");
        assert!(loaded.cursor.validators.is_empty());
        let pool = repository.pool.clone();
        let stored: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM external_signals WHERE key = 'b'")
                .fetch_one(&pool)
                .await
                .expect("count signals");
        assert_eq!(stored, 0, "the rejected signal was never written");
    }

    #[tokio::test]
    async fn failure_inside_the_transaction_rolls_back_everything() {
        let (repository, _temp) = repository().await;
        let source = source();
        repository
            .commit_poll(&source, &[signal("a", 1)], &feed_commit(None))
            .await
            .expect("first commit");
        let pool = repository.pool.clone();
        sqlx::query("DROP TABLE signal_source_files")
            .execute(&pool)
            .await
            .expect("remove the file table to fail the commit mid-transaction");

        let mut commit = directory_commit();
        commit.cursor.value = "v2".to_string();
        commit.files = vec![SignalFileState {
            rel_path: "x".to_string(),
            mtime_millis: 0,
            len: 0,
            digest: [0; 32],
        }];
        let error = repository
            .commit_poll(&source, &[signal("b", 1)], &commit)
            .await
            .expect_err("the file insert fails after the signal insert");
        assert!(matches!(error, StorageError::Unavailable { .. }));

        let loaded = repository
            .load_state(&source)
            .await
            .expect("load state")
            .expect("state exists");
        assert_eq!(loaded.cursor.value, "v1");
        assert_eq!(loaded.kind, SignalSourceKind::Feed);
        let stored: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM external_signals WHERE key = 'b'")
                .fetch_one(&pool)
                .await
                .expect("count signals");
        assert_eq!(
            stored, 0,
            "the signal of the failed transaction is rolled back"
        );
    }

    #[tokio::test]
    async fn partial_scan_keeps_untouched_file_rows_until_a_full_scan() {
        let (repository, _temp) = repository().await;
        let source = source();
        let pool = repository.pool.clone();
        let file = |rel_path: &str| SignalFileState {
            rel_path: rel_path.to_string(),
            mtime_millis: 1,
            len: 1,
            digest: [1; 32],
        };
        let mut full = directory_commit();
        full.files = vec![file("a.md"), file("b.md"), file("c.md")];
        repository
            .commit_poll(&source, &[], &full)
            .await
            .expect("baseline full scan");

        let mut partial = directory_commit();
        partial.cursor.resume_after = Some("b.md".to_string());
        partial.files = vec![file("a.md"), file("b.md")];
        repository
            .commit_poll(&source, &[], &partial)
            .await
            .expect("partial scan");
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM signal_source_files WHERE rel_path = 'c.md'")
                .fetch_one(&pool)
                .await
                .expect("count untouched rows");
        assert_eq!(rows, 1, "a partial scan must not erase untouched file rows");

        // The continuation finishes (no resume point) but did not start from the root, so the
        // prefix committed by the partial scan must survive.
        let mut continuation = directory_commit();
        continuation.full_scan = false;
        continuation.files = vec![file("c.md")];
        continuation.cursor.resume_after = None;
        repository
            .commit_poll(&source, &[], &continuation)
            .await
            .expect("second leg of the continuation");
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM signal_source_files WHERE rel_path = 'a.md'")
                .fetch_one(&pool)
                .await
                .expect("count prefix rows");
        assert_eq!(
            rows, 1,
            "a finished continuation keeps the committed prefix"
        );

        let mut full_again = directory_commit();
        full_again.files = vec![file("b.md"), file("c.md")];
        repository
            .commit_poll(&source, &[], &full_again)
            .await
            .expect("full scan on the poll after the continuation");
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM signal_source_files WHERE rel_path = 'a.md'")
                .fetch_one(&pool)
                .await
                .expect("count stale rows");
        assert_eq!(
            rows, 0,
            "a full scan removes rows missing from the new table"
        );
    }

    #[tokio::test]
    async fn reset_state_clears_the_source_but_keeps_signals() {
        let (repository, _temp) = repository().await;
        let source = source();
        let pool = repository.pool.clone();
        let mut original = directory_commit();
        original.files = vec![SignalFileState {
            rel_path: "old.md".to_string(),
            mtime_millis: 1,
            len: 1,
            digest: [1; 32],
        }];
        repository
            .commit_poll(&source, &[signal("a", 1)], &original)
            .await
            .expect("commit original root");

        repository
            .reset_state(&source)
            .await
            .expect("reset a reconfigured source");
        assert_eq!(repository.load_state(&source).await, Ok(None));
        let stale: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM signal_source_files WHERE rel_path = 'old.md'",
        )
        .fetch_one(&pool)
        .await
        .expect("count old rows");
        assert_eq!(
            stale, 0,
            "file rows of the previous configuration are cleared"
        );
        let signals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM external_signals")
            .fetch_one(&pool)
            .await
            .expect("count signals");
        assert_eq!(signals, 1, "signals of the old configuration are kept");
    }

    #[tokio::test]
    async fn reset_state_is_idempotent_for_an_unknown_source() {
        let (repository, _temp) = repository().await;
        repository
            .reset_state(&source())
            .await
            .expect("reset a source that never committed");
        assert_eq!(repository.load_state(&source()).await, Ok(None));
    }

    #[tokio::test]
    async fn first_poll_after_reset_persists_its_own_state_unchanged() {
        let (repository, _temp) = repository().await;
        let source = source();
        repository
            .commit_poll(&source, &[signal("a", 1)], &feed_commit(Some("\"old\"")))
            .await
            .expect("commit original URL");
        repository
            .reset_state(&source)
            .await
            .expect("reset the reconfigured source");

        let mut moved = feed_commit(Some("\"new\""));
        moved.feed_url = Some("https://other.example.com/feed.json".to_string());
        repository
            .commit_poll(&source, &[], &moved)
            .await
            .expect("commit the first unconditional poll of the new URL");
        let loaded = repository
            .load_state(&source)
            .await
            .expect("load state")
            .expect("state exists");
        assert_eq!(
            loaded.feed_url.as_deref(),
            Some("https://other.example.com/feed.json")
        );
        assert_eq!(
            loaded.cursor.validators.etag.as_deref(),
            Some("\"new\""),
            "the validators of the new upstream are persisted"
        );
        assert_eq!(loaded.body_digest, Some([9; 32]));
    }
}
