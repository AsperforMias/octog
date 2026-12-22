// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! At-least-once Outbox delivery (spec §11.3).
//!
//! The publisher runs inside the service lifecycle (Phase 18): it scans pending rows at startup,
//! polls with a bounded interval, retries a failed delivery with bounded exponential backoff, and
//! marks a row published only after the sink accepted it. A row may therefore be delivered twice
//! after a crash between delivery and marking; consumers must stay idempotent on `event_id`.
//! No exactly-once claim is made.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;

use crate::contracts::errors::StorageError;
use crate::contracts::ports::{OutboxMessage, OutboxRepository};

/// Timing knobs for the publisher loop; injected so tests never wait on production intervals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublisherTiming {
    /// Delay between two scans when the previous scan left nothing to retry.
    pub poll_interval: Duration,
    /// Delay before the first retry of a failed row; doubles per consecutive failure.
    pub retry_backoff: Duration,
    /// Upper bound of the retry delay.
    pub max_backoff: Duration,
}

impl Default for PublisherTiming {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(1),
            retry_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
        }
    }
}

impl PublisherTiming {
    /// Builds timing from explicit durations; invalid values fail instead of spinning.
    pub fn new(
        poll_interval: Duration,
        retry_backoff: Duration,
        max_backoff: Duration,
    ) -> Result<Self, OutboxPublisherError> {
        // A zero poll interval would spin, and a backoff above its bound would make the bound
        // meaningless; both are rejected.
        if poll_interval.is_zero() || retry_backoff.is_zero() {
            return Err(OutboxPublisherError::InvalidTiming {
                reason: "poll interval and retry backoff must be non-zero".to_string(),
            });
        }
        if retry_backoff > max_backoff {
            return Err(OutboxPublisherError::InvalidTiming {
                reason: "retry backoff must not exceed max backoff".to_string(),
            });
        }
        Ok(Self {
            poll_interval,
            retry_backoff,
            max_backoff,
        })
    }

    /// Delay before the retry that follows `failures` consecutive failures of one row.
    pub fn backoff_after(&self, failures: u32) -> Duration {
        let mut delay = self.retry_backoff;
        for _ in 1..failures {
            match delay.checked_mul(2) {
                Some(doubled) if doubled <= self.max_backoff => delay = doubled,
                _ => return self.max_backoff,
            }
        }
        delay.min(self.max_backoff)
    }
}

/// Publisher configuration failure.
#[derive(Debug, thiserror::Error)]
pub enum OutboxPublisherError {
    /// The injected timing cannot drive a bounded loop.
    #[error("invalid outbox publisher timing: {reason}")]
    InvalidTiming {
        /// Operator-facing, non-sensitive reason.
        reason: String,
    },
}

/// Where a pending message is delivered before it is marked published.
///
/// The default is the in-process sink; a real cross-process consumer would implement this and
/// must stay idempotent on `event_id`.
#[async_trait::async_trait]
pub trait OutboxDelivery: Send + Sync {
    /// Hands one message to the consumer. `Ok` means the consumer accepted it.
    async fn deliver(&self, message: &OutboxMessage) -> Result<(), StorageError>;
}

/// In-process sink: delivery succeeds by definition and leaves a debug trace.
#[derive(Debug, Default)]
pub struct InProcessDelivery;

#[async_trait::async_trait]
impl OutboxDelivery for InProcessDelivery {
    async fn deliver(&self, message: &OutboxMessage) -> Result<(), StorageError> {
        tracing::debug!(event_id = %message.event_id, topic = %message.topic, "outbox delivered");
        Ok(())
    }
}

/// Observable counters of one publisher loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PublisherStats {
    /// Rows marked published after an accepted delivery.
    pub published: u64,
    /// Delivery attempts the sink rejected.
    pub delivery_failures: u64,
    /// All delivery attempts, successful or not.
    pub attempts: u64,
}

#[derive(Debug, Default)]
struct Counters {
    published: AtomicU64,
    delivery_failures: AtomicU64,
    attempts: AtomicU64,
}

/// What the loop does after one scan.
#[derive(Debug, PartialEq, Eq)]
enum Scan {
    /// Nothing is left to retry; wait for the poll interval.
    Idle,
    /// A delivery failed; wait for the bounded retry delay.
    RetryAfter(Duration),
    /// Cancellation arrived mid-scan.
    Cancelled,
}

/// Delivers pending outbox messages at least once and marks them published after success.
pub struct OutboxPublisher {
    repository: Arc<dyn OutboxRepository>,
    delivery: Arc<dyn OutboxDelivery>,
    timing: PublisherTiming,
    counters: Arc<Counters>,
}

impl OutboxPublisher {
    /// Builds the publisher over an outbox adapter with the in-process sink and default timing.
    pub fn new(repository: Arc<dyn OutboxRepository>) -> Self {
        Self {
            repository,
            delivery: Arc::new(InProcessDelivery),
            timing: PublisherTiming::default(),
            counters: Arc::default(),
        }
    }

    /// Replaces the delivery sink.
    pub fn with_delivery(mut self, delivery: Arc<dyn OutboxDelivery>) -> Self {
        self.delivery = delivery;
        self
    }

    /// Replaces the poll/backoff timing; invalid timing fails instead of spinning.
    pub fn with_timing(mut self, timing: PublisherTiming) -> Result<Self, OutboxPublisherError> {
        PublisherTiming::new(
            timing.poll_interval,
            timing.retry_backoff,
            timing.max_backoff,
        )?;
        self.timing = timing;
        Ok(self)
    }

    /// Returns the current counters.
    pub fn stats(&self) -> PublisherStats {
        PublisherStats {
            published: self.counters.published.load(Ordering::Relaxed),
            delivery_failures: self.counters.delivery_failures.load(Ordering::Relaxed),
            attempts: self.counters.attempts.load(Ordering::Relaxed),
        }
    }

    /// Runs until `shutdown` is cancelled: scan, deliver, back off on failure, poll when idle.
    ///
    /// Cancellation is honoured while idle, while backing off, and while a delivery is in flight;
    /// an interrupted delivery leaves its row pending, which is the at-least-once contract.
    pub async fn run(&self, shutdown: CancellationToken) {
        let mut failures: HashMap<String, u32> = HashMap::new();
        loop {
            let outcome = tokio::select! {
                _ = shutdown.cancelled() => break,
                outcome = self.scan(&mut failures, &shutdown) => match outcome {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        // Storage is unavailable: keep the row pending and retry with backoff
                        // rather than spinning or silently dropping the event.
                        tracing::warn!(error = %error, "outbox scan failed; retrying with backoff");
                        Scan::RetryAfter(self.timing.retry_backoff)
                    }
                },
            };
            let wait = match outcome {
                Scan::Idle => self.timing.poll_interval,
                Scan::RetryAfter(delay) => delay,
                Scan::Cancelled => break,
            };
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Runs a single scan: delivers every pending message once, stopping at the first failure.
    pub async fn publish_pending(&self) -> Result<(), StorageError> {
        self.scan(&mut HashMap::new(), &CancellationToken::new())
            .await
            .map(|_| ())
    }

    async fn scan(
        &self,
        failures: &mut HashMap<String, u32>,
        shutdown: &CancellationToken,
    ) -> Result<Scan, StorageError> {
        let pending = self.repository.pending().await?;
        for message in &pending {
            let delivered = tokio::select! {
                _ = shutdown.cancelled() => return Ok(Scan::Cancelled),
                result = self.delivery.deliver(message) => result,
            };
            self.counters.attempts.fetch_add(1, Ordering::Relaxed);
            if let Err(error) = delivered {
                let count = failures.entry(message.event_id.clone()).or_insert(0);
                *count = count.saturating_add(1);
                self.counters
                    .delivery_failures
                    .fetch_add(1, Ordering::Relaxed);
                let delay = self.timing.backoff_after(*count);
                tracing::warn!(
                    event_id = %message.event_id,
                    attempt = *count,
                    retry_in_ms = delay.as_millis() as u64,
                    error = %error,
                    "outbox delivery failed; retrying with backoff"
                );
                return Ok(Scan::RetryAfter(delay));
            }
            if let Err(error) = self
                .repository
                .mark_published(&message.event_id, now_millis())
                .await
            {
                // The consumer already accepted the event, so the row stays pending and will be
                // delivered again; that is why consumers deduplicate on `event_id`.
                tracing::error!(event_id = %message.event_id, error = %error, "outbox mark failed");
                return Err(error);
            }
            failures.remove(&message.event_id);
            self.counters.published.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Scan::Idle)
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}
