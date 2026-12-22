// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic Phase 19 signal polling (RFC 0229 section 4, A5, A6 and A7).
//!
//! The watcher depends only on signal Ports. Each configured source has one sequential task;
//! failures retain the last committed cursor and retry at the same fixed interval.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::contracts::errors::StorageError;
use crate::contracts::notices::Urgency;
use crate::contracts::signals::{
    BlockingSignalSourcePort, SignalCommit, SignalRepository, SignalSourceCounters,
    SignalSourceError, SignalSourceId, SignalSourceKind, SignalSourcePort, SourceCursor,
    SourcePoll,
};
use crate::runtime::notice_worker::NoticeGate;

/// Default delay after one poll completes and the next one starts.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(300);
/// Lowest accepted polling interval.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Injectable wall clock used for the commit timestamp.
pub type WatcherClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Polling cadence shared by every configured source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatcherTiming {
    /// Delay after a poll attempt completes.
    pub poll_interval: Duration,
}

impl Default for WatcherTiming {
    fn default() -> Self {
        Self {
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }
}

impl WatcherTiming {
    /// Validates an explicit polling interval.
    pub fn new(poll_interval: Duration) -> Result<Self, SignalMonitorError> {
        if poll_interval < MIN_POLL_INTERVAL {
            return Err(SignalMonitorError::InvalidTiming {
                reason: "poll interval must be at least 10 seconds".to_string(),
            });
        }
        Ok(Self { poll_interval })
    }
}

enum SourceDriver {
    Async(Arc<dyn SignalSourcePort>),
    Blocking(Arc<dyn BlockingSignalSourcePort>),
}

/// One Port-backed source and the metadata needed for commits and restart comparisons.
pub struct WatcherSource {
    source_id: SignalSourceId,
    kind: SignalSourceKind,
    root: Option<String>,
    feed_url: Option<String>,
    urgency: Urgency,
    driver: SourceDriver,
}

impl std::fmt::Debug for WatcherSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WatcherSource")
            .field("id", &self.source_id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl WatcherSource {
    /// Builds an asynchronous source, such as an HTTPS feed.
    pub fn new(
        source_id: SignalSourceId,
        kind: SignalSourceKind,
        root: Option<String>,
        feed_url: Option<String>,
        port: Arc<dyn SignalSourcePort>,
    ) -> Result<Self, SignalMonitorError> {
        Self::validate_metadata(kind, &root, &feed_url)?;
        Ok(Self {
            source_id,
            kind,
            root,
            feed_url,
            urgency: Urgency::Normal,
            driver: SourceDriver::Async(port),
        })
    }

    /// Builds a blocking source. The watcher owns and awaits every blocking scan task.
    pub fn blocking(
        source_id: SignalSourceId,
        root: String,
        port: Arc<dyn BlockingSignalSourcePort>,
    ) -> Self {
        Self {
            source_id,
            kind: SignalSourceKind::Directory,
            root: Some(root),
            feed_url: None,
            urgency: Urgency::Normal,
            driver: SourceDriver::Blocking(port),
        }
    }

    /// Selects the configured urgency without inferring it from signal content.
    pub fn with_urgency(mut self, urgency: Urgency) -> Self {
        self.urgency = urgency;
        self
    }

    fn validate_metadata(
        kind: SignalSourceKind,
        root: &Option<String>,
        feed_url: &Option<String>,
    ) -> Result<(), SignalMonitorError> {
        let valid = match kind {
            SignalSourceKind::Directory => root.is_some() && feed_url.is_none(),
            SignalSourceKind::Feed => root.is_none() && feed_url.is_some(),
        };
        if valid {
            return Ok(());
        }
        Err(SignalMonitorError::InvalidSource {
            field: if kind == SignalSourceKind::Directory {
                "root"
            } else {
                "feed_url"
            },
        })
    }

    fn source_id(&self) -> &SignalSourceId {
        &self.source_id
    }

    fn counters(&self) -> SignalSourceCounters {
        match &self.driver {
            SourceDriver::Async(source) => source.counters(),
            SourceDriver::Blocking(source) => source.counters(),
        }
    }

    async fn poll(
        &self,
        cursor: Option<&SourceCursor>,
        shutdown: &CancellationToken,
    ) -> Result<Option<SourcePoll>, SignalMonitorError> {
        match &self.driver {
            SourceDriver::Async(source) => tokio::select! {
                biased;
                _ = shutdown.cancelled() => Ok(None),
                result = source.poll(cursor) => result.map(Some).map_err(SignalMonitorError::Source),
            },
            SourceDriver::Blocking(source) => {
                let source = source.clone();
                let cursor = cursor.cloned();
                let cancelled = shutdown.clone();
                let mut blocking = tokio::task::spawn_blocking(move || {
                    source.poll_blocking(cursor.as_ref(), &move || cancelled.is_cancelled())
                });
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {
                        let _ = blocking.await;
                        Ok(None)
                    }
                    result = &mut blocking => result
                        .map_err(|_| SignalMonitorError::Source(SignalSourceError::Cancelled))
                        .and_then(|result| result.map_err(SignalMonitorError::Source))
                        .map(Some),
                }
            }
        }
    }
}

/// Watcher startup or poll failure. Display text is not used as a log field by the loop.
#[derive(Debug, thiserror::Error)]
pub enum SignalMonitorError {
    /// The polling interval would violate the fixed lower bound.
    #[error("invalid signal watcher timing: {reason}")]
    InvalidTiming {
        /// Non-sensitive timing defect.
        reason: String,
    },
    /// Inconsistent kind-specific source metadata.
    #[error("invalid signal source field: {field}")]
    InvalidSource {
        /// Field whose presence contradicts the source kind.
        field: &'static str,
    },
    /// The source rejected or failed a poll.
    #[error(transparent)]
    Source(#[from] SignalSourceError),
    /// Loading, resetting or committing durable state failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// A feed cursor did not contain the digest representation required by the contract.
    #[error("malformed feed cursor: value must be lowercase hexadecimal SHA-256")]
    MalformedCursor,
}

/// Owns one sequential polling task per configured source.
pub struct SignalMonitor {
    sources: Vec<WatcherSource>,
    repository: Arc<dyn SignalRepository>,
    notice_gate: Option<Arc<NoticeGate>>,
    timing: WatcherTiming,
    clock: WatcherClock,
    source_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl std::fmt::Debug for SignalMonitor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SignalMonitor")
            .field("sources", &self.sources)
            .field("timing", &self.timing)
            .finish_non_exhaustive()
    }
}

struct CommittedPoll {
    inserted: u64,
}

impl SignalMonitor {
    /// Builds a watcher from only sources, their repository, timing and a clock.
    pub fn new(
        sources: Vec<WatcherSource>,
        repository: Arc<dyn SignalRepository>,
        timing: WatcherTiming,
        clock: WatcherClock,
    ) -> Result<Self, SignalMonitorError> {
        WatcherTiming::new(timing.poll_interval)?;
        let mut ids = std::collections::BTreeSet::new();
        if sources
            .iter()
            .any(|source| !ids.insert(source.source_id().clone()))
        {
            return Err(SignalMonitorError::InvalidSource { field: "id" });
        }
        Ok(Self {
            sources,
            repository,
            notice_gate: None,
            timing,
            clock,
            source_locks: Mutex::new(HashMap::new()),
        })
    }

    /// Runs the quiet gate after every signal commit in the same source task.
    pub fn with_notice_gate(mut self, notice_gate: Arc<NoticeGate>) -> Self {
        self.notice_gate = Some(notice_gate);
        self
    }

    /// Runs all source tasks until cancellation. With no sources this returns immediately.
    pub async fn run(self: Arc<Self>, shutdown: CancellationToken) {
        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..self.sources.len() {
            let watcher = self.clone();
            let shutdown = shutdown.clone();
            tasks.spawn(async move {
                watcher.run_source(&watcher.sources[index], shutdown).await;
            });
        }
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                let error_class = if error.is_cancelled() {
                    "source_task_cancelled"
                } else {
                    "source_task_panicked"
                };
                tracing::error!(error_class, "signal source task failed");
            }
        }
    }

    /// Performs startup reconciliation and one poll immediately, without waiting for a timer.
    pub async fn poll_once(
        &self,
        source: &WatcherSource,
        shutdown: CancellationToken,
    ) -> Result<Option<u64>, SignalMonitorError> {
        let Some(_guard) = self.lock_source(source, &shutdown).await else {
            return Ok(None);
        };
        let Some(cursor) = self.startup_cursor(source, &shutdown).await? else {
            return Ok(None);
        };
        self.poll_and_commit(source, cursor, shutdown)
            .await
            .map(|outcome| outcome.map(|outcome| outcome.inserted))
    }

    async fn run_source(&self, source: &WatcherSource, shutdown: CancellationToken) {
        loop {
            match self.poll_once(source, shutdown.clone()).await {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => Self::log_error(source.source_id(), &error),
            }
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(self.timing.poll_interval) => {}
            }
        }
    }

    async fn lock_source(
        &self,
        source: &WatcherSource,
        shutdown: &CancellationToken,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let lock = self
            .source_locks
            .lock()
            .expect("signal source locks")
            .entry(source.source_id().as_str().to_string())
            .or_default()
            .clone();
        let guard = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return None,
            guard = lock.lock_owned() => guard,
        };
        Some(guard)
    }

    async fn startup_cursor(
        &self,
        source: &WatcherSource,
        shutdown: &CancellationToken,
    ) -> Result<Option<Option<SourceCursor>>, SignalMonitorError> {
        let loaded = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(None),
            result = self.repository.load_state(source.source_id()) => result?,
        };
        let changed = loaded.as_ref().is_some_and(|state| {
            state.kind != source.kind
                || state.root != source.root
                || state.feed_url != source.feed_url
        });
        if changed {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(None),
                result = self.repository.reset_state(source.source_id()) => result?,
            }
            return Ok(Some(None));
        }
        Ok(Some(loaded.map(|state| state.cursor)))
    }

    async fn poll_and_commit(
        &self,
        source: &WatcherSource,
        cursor: Option<SourceCursor>,
        shutdown: CancellationToken,
    ) -> Result<Option<CommittedPoll>, SignalMonitorError> {
        let started = Instant::now();
        let full_scan = cursor
            .as_ref()
            .is_none_or(|cursor| cursor.resume_after.is_none());
        let Some(outcome) = source.poll(cursor.as_ref(), &shutdown).await? else {
            return Ok(None);
        };
        let (entries, unchanged) = match &outcome {
            SourcePoll::Unchanged { .. } => (&[][..], true),
            SourcePoll::Changed { entries, .. } => (entries.as_slice(), false),
        };
        let body_digest = match source.kind {
            SignalSourceKind::Directory => None,
            SignalSourceKind::Feed => Some(decode_digest(outcome.cursor().value.as_str())?),
        };
        let commit = SignalCommit {
            kind: source.kind,
            root: source.root.clone(),
            cursor: outcome.cursor().clone(),
            feed_url: source.feed_url.clone(),
            body_digest,
            last_polled_at_millis: (self.clock)(),
            files: outcome.files().to_vec(),
            full_scan,
        };
        let inserted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(None),
            result = self.repository.commit_poll(source.source_id(), entries, &commit) => result?,
        };
        if let Some(notice_gate) = &self.notice_gate {
            // The signal batch is already durable. Finish its bounded quiet-gate pass even when
            // shutdown starts, otherwise the advanced cursor could strand unaudited signals.
            notice_gate
                .process(
                    source.source_id(),
                    source.kind,
                    source.urgency,
                    entries,
                    commit.last_polled_at_millis,
                )
                .await?;
        }
        let counters = source.counters();
        tracing::info!(
            source_id = %source.source_id(),
            duration_ms = started.elapsed().as_millis() as u64,
            inserted,
            entries = entries.len(),
            unchanged,
            files_read = counters.files_read,
            skipped_non_utf8_name = counters.skipped_non_utf8_name,
            skipped_special = counters.skipped_special,
            skipped_too_large = counters.skipped_too_large,
            skipped_no_identity = counters.skipped_no_identity,
            "signal source poll committed"
        );
        Ok(Some(CommittedPoll { inserted }))
    }

    fn log_error(source_id: &SignalSourceId, error: &SignalMonitorError) {
        let error_class = match error {
            SignalMonitorError::InvalidTiming { .. } => "invalid_timing",
            SignalMonitorError::InvalidSource { .. } => "invalid_source",
            SignalMonitorError::Source(SignalSourceError::InvalidConfig { .. }) => "invalid_config",
            SignalMonitorError::Source(SignalSourceError::ForbiddenTarget { .. }) => {
                "forbidden_target"
            }
            SignalMonitorError::Source(SignalSourceError::TooLarge { .. }) => "too_large",
            SignalMonitorError::Source(SignalSourceError::Timeout { .. }) => "timeout",
            SignalMonitorError::Source(SignalSourceError::Transport { .. }) => "transport",
            SignalMonitorError::Source(SignalSourceError::Malformed { .. }) => "malformed",
            SignalMonitorError::Source(SignalSourceError::Cancelled) => "cancelled",
            SignalMonitorError::Storage(StorageError::Unavailable { .. }) => "storage_unavailable",
            SignalMonitorError::Storage(StorageError::Conflict { .. }) => "storage_conflict",
            SignalMonitorError::Storage(StorageError::NotFound { .. }) => "storage_not_found",
            SignalMonitorError::Storage(StorageError::Corrupt { .. }) => "storage_corrupt",
            SignalMonitorError::Storage(StorageError::PreconditionFailed { .. }) => {
                "storage_precondition_failed"
            }
            SignalMonitorError::Storage(StorageError::InvalidConfiguration { .. }) => {
                "storage_invalid_configuration"
            }
            SignalMonitorError::Storage(StorageError::RetentionBindingConflict) => {
                "storage_binding_conflict"
            }
            SignalMonitorError::Storage(StorageError::OperationReviewRejected { .. }) => {
                "storage_review_rejected"
            }
            SignalMonitorError::MalformedCursor => "malformed_cursor",
        };
        tracing::warn!(source_id = %source_id, error_class, "signal source poll failed");
    }
}

fn decode_digest(value: &str) -> Result<[u8; 32], SignalMonitorError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(SignalMonitorError::MalformedCursor);
    }
    let mut digest = [0_u8; 32];
    for (index, slot) in digest.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
            .map_err(|_| SignalMonitorError::MalformedCursor)?;
    }
    Ok(digest)
}
