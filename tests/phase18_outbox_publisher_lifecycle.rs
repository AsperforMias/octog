// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 18 Outbox publisher lifecycle acceptance tests (spec §11.3, §16, §17.18).
//!
//! The real lifecycle is exercised through `build_persistent` + `ServiceLifecycle::serve`, so a
//! publisher that is assembled but never wired into the service shows up as a row that stays
//! pending forever.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use octog::adapters::storage::sqlite::ledger::SqliteOutbox;
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::bootstrap::{Config, build_persistent};
use octog::contracts::errors::StorageError;
use octog::contracts::ports::{OutboxMessage, OutboxRepository};
use octog::runtime::outbox_publisher::{
    OutboxDelivery, OutboxPublisher, OutboxPublisherError, PublisherTiming,
};
use tokio_util::sync::CancellationToken;

const BIND: &str = "127.0.0.1:0";

fn message(event_id: &str) -> OutboxMessage {
    OutboxMessage {
        event_id: event_id.to_string(),
        topic: "tasks".to_string(),
        payload: format!("{{\"event\":\"{event_id}\"}}"),
        created_at_millis: 1_700_000_000_000,
    }
}

async fn published_at(dir: &std::path::Path, event_id: &str) -> Option<i64> {
    let pool = octog::adapters::storage::sqlite::open(&dir.join("octog.db"))
        .await
        .expect("open database");
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT published_at FROM outbox WHERE event_id = ? AND published_at IS NOT NULL",
    )
    .bind(event_id)
    .fetch_optional(&pool)
    .await
    .expect("query published_at")
    .flatten()
}

/// Waits until `pending` no longer lists `event_id`, bounded by a generous wall-clock budget.
async fn wait_published(dir: &std::path::Path, event_id: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if published_at(dir, event_id).await.is_some() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

async fn sqlite_outbox() -> (Arc<SqliteOutbox>, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().expect("temporary directory");
    let pool = open(&dir.path().join("octog.db"))
        .await
        .expect("open database");
    migration_delta_after_second_run(&pool)
        .await
        .expect("run migrations");
    (Arc::new(SqliteOutbox::new(pool)), dir)
}

fn fast_timing() -> PublisherTiming {
    PublisherTiming::new(
        Duration::from_millis(5),
        Duration::from_millis(20),
        Duration::from_millis(80),
    )
    .expect("valid timing")
}

/// Fails the first `failures` deliveries, records every attempt with its wall-clock time, and
/// checks that the row is still pending while it is being delivered.
struct FlakySink {
    remaining_failures: AtomicU32,
    attempts: Mutex<Vec<(String, Instant, bool)>>,
    outbox: Arc<SqliteOutbox>,
}

#[async_trait::async_trait]
impl OutboxDelivery for FlakySink {
    async fn deliver(&self, message: &OutboxMessage) -> Result<(), StorageError> {
        let still_pending_during_delivery = self
            .outbox
            .pending()
            .await
            .expect("pending during delivery")
            .iter()
            .any(|pending| pending.event_id == message.event_id);
        self.attempts.lock().expect("attempts").push((
            message.event_id.clone(),
            Instant::now(),
            still_pending_during_delivery,
        ));
        if self.remaining_failures.load(Ordering::SeqCst) > 0 {
            self.remaining_failures.fetch_sub(1, Ordering::SeqCst);
            return Err(StorageError::Unavailable {
                reason: "injected delivery failure".to_string(),
            });
        }
        Ok(())
    }
}

async fn publisher_with(
    outbox: &Arc<SqliteOutbox>,
    sink: Arc<dyn OutboxDelivery>,
    timing: PublisherTiming,
) -> OutboxPublisher {
    OutboxPublisher::new(outbox.clone())
        .with_delivery(sink)
        .with_timing(timing)
        .expect("valid timing")
}

/// A-01: a row is marked published only after the sink accepted it, and only then.
#[tokio::test]
async fn a01_row_is_marked_published_only_after_successful_delivery() {
    let (outbox, _dir) = sqlite_outbox().await;
    outbox.append(message("evt-order")).await.expect("append");
    let sink = Arc::new(FlakySink {
        remaining_failures: AtomicU32::new(0),
        attempts: Mutex::new(Vec::new()),
        outbox: outbox.clone(),
    });
    let publisher = publisher_with(&outbox, sink.clone(), fast_timing()).await;

    publisher.publish_pending().await.expect("publish");

    let attempts = sink.attempts.lock().expect("attempts").clone();
    assert_eq!(attempts.len(), 1, "one delivery for one row");
    assert!(
        attempts[0].2,
        "the row must still be pending while it is being delivered"
    );
    assert!(
        outbox.pending().await.expect("pending").is_empty(),
        "a delivered row must be marked published"
    );
    assert_eq!(publisher.stats().published, 1);
    assert_eq!(publisher.stats().delivery_failures, 0);
}

/// A-02: a failed delivery keeps the row pending, is retried with growing, bounded backoff, and
/// never spins: the attempt count over the run is small and observable.
#[tokio::test]
async fn a02_failed_delivery_stays_pending_and_retries_with_bounded_backoff() {
    let (outbox, _dir) = sqlite_outbox().await;
    outbox.append(message("evt-retry")).await.expect("append");
    let sink = Arc::new(FlakySink {
        remaining_failures: AtomicU32::new(3),
        attempts: Mutex::new(Vec::new()),
        outbox: outbox.clone(),
    });
    let publisher = Arc::new(publisher_with(&outbox, sink.clone(), fast_timing()).await);
    let shutdown = CancellationToken::new();
    let loop_shutdown = shutdown.clone();
    let runner_publisher = publisher.clone();
    let runner = tokio::spawn(async move { runner_publisher.run(loop_shutdown).await });

    assert!(
        wait_pending_empty(&outbox).await,
        "the row must be published once the sink accepts it"
    );
    let stats = publisher.stats();
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), runner)
        .await
        .expect("publisher stops")
        .expect("runner task");

    let attempts = sink.attempts.lock().expect("attempts").clone();
    assert_eq!(attempts.len(), 4, "three failures then one success");
    assert_eq!(stats.delivery_failures, 3, "failures must be observable");
    assert_eq!(stats.attempts, 4);
    assert_eq!(stats.published, 1);
    // Backoff: 20ms, 40ms, 80ms (capped). Each gap has its own lower bound, which already proves
    // the delay doubles; wall-clock gaps are not required to be strictly increasing because
    // scheduler latency can stretch an earlier gap past a later one. A busy loop would show
    // near-zero gaps and an unbounded delay would exceed the cap.
    let gaps: Vec<Duration> = attempts
        .windows(2)
        .map(|pair| pair[1].1.duration_since(pair[0].1))
        .collect();
    assert!(
        gaps[0] >= Duration::from_millis(15) && gaps[1] >= Duration::from_millis(35),
        "retry delay must grow: {gaps:?}"
    );
    assert!(
        gaps[2] >= Duration::from_millis(70) && gaps[2] <= Duration::from_secs(2),
        "third retry must wait at least the capped delay and never stall: {gaps:?}"
    );
    // The cap itself is proven deterministically by
    // `timing_rejects_zero_and_unbounded_values_and_backoff_is_capped`;
    // a wall-clock upper bound only rules out a stall and must leave room for scheduler latency.
}

/// A-02: a permanently failing sink never turns into a busy loop; attempts stay bounded by the
/// capped backoff over a fixed window.
#[tokio::test]
async fn a02_permanent_failure_is_bounded_not_a_busy_loop() {
    let (outbox, _dir) = sqlite_outbox().await;
    outbox.append(message("evt-stuck")).await.expect("append");
    let sink = Arc::new(FlakySink {
        remaining_failures: AtomicU32::new(u32::MAX),
        attempts: Mutex::new(Vec::new()),
        outbox: outbox.clone(),
    });
    let publisher = Arc::new(publisher_with(&outbox, sink.clone(), fast_timing()).await);
    let shutdown = CancellationToken::new();
    let loop_shutdown = shutdown.clone();
    let runner_publisher = publisher.clone();
    let runner = tokio::spawn(async move { runner_publisher.run(loop_shutdown).await });

    tokio::time::sleep(Duration::from_millis(600)).await;
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), runner)
        .await
        .expect("publisher stops")
        .expect("runner task");

    let attempts = sink.attempts.lock().expect("attempts").len();
    assert_eq!(outbox.pending().await.expect("pending").len(), 1);
    assert!(
        (3..=12).contains(&attempts),
        "600ms at 20/40/80/80...ms backoff is a handful of attempts, not a busy loop: {attempts}"
    );
}

async fn wait_pending_empty(outbox: &Arc<SqliteOutbox>) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if outbox.pending().await.expect("pending").is_empty() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    false
}

/// A-04: cancellation while backing off (here 60s) and while a delivery hangs (forever) stops
/// the loop well inside the shutdown bound and leaves the row pending.
#[tokio::test]
async fn a04_cancellation_during_retry_and_delivery_stops_within_bound() {
    // During retry: a long backoff must not delay shutdown.
    let (outbox, _dir) = sqlite_outbox().await;
    outbox
        .append(message("evt-cancel-retry"))
        .await
        .expect("append");
    let sink = Arc::new(FlakySink {
        remaining_failures: AtomicU32::new(u32::MAX),
        attempts: Mutex::new(Vec::new()),
        outbox: outbox.clone(),
    });
    let long_backoff = PublisherTiming::new(
        Duration::from_millis(5),
        Duration::from_secs(60),
        Duration::from_secs(120),
    )
    .expect("valid timing");
    let publisher = Arc::new(publisher_with(&outbox, sink.clone(), long_backoff).await);
    let shutdown = CancellationToken::new();
    let loop_shutdown = shutdown.clone();
    let runner = tokio::spawn(async move { publisher.run(loop_shutdown).await });
    while sink.attempts.lock().expect("attempts").is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let started = Instant::now();
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), runner)
        .await
        .expect("stops during retry backoff")
        .expect("runner task");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "shutdown during backoff took {:?}",
        started.elapsed()
    );
    assert_eq!(outbox.pending().await.expect("pending").len(), 1);

    // During delivery: a sink that never returns must not hold the loop hostage.
    let (outbox, _dir) = sqlite_outbox().await;
    outbox
        .append(message("evt-cancel-delivery"))
        .await
        .expect("append");
    let publisher = publisher_with(&outbox, Arc::new(HangingSink), fast_timing()).await;
    let shutdown = CancellationToken::new();
    let loop_shutdown = shutdown.clone();
    let runner = tokio::spawn(async move { publisher.run(loop_shutdown).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = Instant::now();
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), runner)
        .await
        .expect("stops during delivery")
        .expect("runner task");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "shutdown during delivery took {:?}",
        started.elapsed()
    );
    assert_eq!(
        outbox.pending().await.expect("pending").len(),
        1,
        "an interrupted delivery leaves the row pending for at-least-once redelivery"
    );
}

struct HangingSink;

#[async_trait::async_trait]
impl OutboxDelivery for HangingSink {
    async fn deliver(&self, _message: &OutboxMessage) -> Result<(), StorageError> {
        std::future::pending().await
    }
}

/// Timing validation and the backoff schedule are pure and checked directly.
#[test]
fn timing_rejects_zero_and_unbounded_values_and_backoff_is_capped() {
    assert!(
        PublisherTiming::new(
            Duration::ZERO,
            Duration::from_millis(1),
            Duration::from_secs(1)
        )
        .is_err()
    );
    assert!(
        PublisherTiming::new(
            Duration::from_millis(1),
            Duration::ZERO,
            Duration::from_secs(1)
        )
        .is_err()
    );
    assert!(matches!(
        PublisherTiming::new(
            Duration::from_millis(1),
            Duration::from_secs(5),
            Duration::from_secs(1)
        ),
        Err(OutboxPublisherError::InvalidTiming { .. })
    ));

    let timing = fast_timing();
    assert_eq!(timing.backoff_after(1), Duration::from_millis(20));
    assert_eq!(timing.backoff_after(2), Duration::from_millis(40));
    assert_eq!(timing.backoff_after(3), Duration::from_millis(80));
    assert_eq!(
        timing.backoff_after(40),
        Duration::from_millis(80),
        "capped"
    );
}

/// A-01 / A-05: a row committed before the service starts is published by the real lifecycle and
/// marked published only afterwards.
#[tokio::test]
async fn a01_a05_real_lifecycle_publishes_a_committed_pending_row() {
    let dir = tempfile::TempDir::new().expect("temporary directory");
    let config = Config::new(dir.path());
    let (mut composition, publisher) = build_persistent(&config).await.expect("build persistent");
    let outbox = composition.outbox().expect("durable outbox").clone();
    outbox.append(message("evt-1")).await.expect("append");
    assert_eq!(outbox.pending().await.expect("pending").len(), 1);

    let service = composition
        .service()
        .expect("service lifecycle")
        .with_shutdown_timeout(Duration::from_secs(2))
        .expect("shutdown timeout");
    let shutdown = CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    let server = tokio::spawn(async move {
        service
            .serve(BIND.parse::<SocketAddr>().unwrap(), serve_shutdown)
            .await
    });

    assert!(
        wait_published(dir.path(), "evt-1").await,
        "the running service must publish the committed pending row"
    );
    assert!(
        outbox.pending().await.expect("pending").is_empty(),
        "a delivered row must be marked published"
    );
    assert_eq!(
        publisher.stats().published,
        1,
        "the publisher handed out by build_persistent must be the one the service runs"
    );

    shutdown.cancel();
    let elapsed = Instant::now();
    server
        .await
        .expect("serve task")
        .expect("graceful shutdown");
    // A-04 (idle): cancellation while the publisher waits for the next poll exits within the
    // shutdown bound instead of waiting for the poll interval.
    assert!(
        elapsed.elapsed() < Duration::from_secs(2),
        "idle shutdown took {:?}",
        elapsed.elapsed()
    );
}

/// A-03: the same event is still pending after a restart; the stable `event_id` is preserved and
/// the restarted service publishes it without creating a new logical event.
#[tokio::test]
async fn a03_restart_preserves_the_stable_event_id_and_publishes_it() {
    let dir = tempfile::TempDir::new().expect("temporary directory");
    let config = Config::new(dir.path());
    let (first, _publisher) = build_persistent(&config).await.expect("build persistent");
    first
        .outbox()
        .expect("durable outbox")
        .append(message("evt-stable"))
        .await
        .expect("append");
    drop(first);

    let (mut second, _publisher) = build_persistent(&config).await.expect("restart");
    let pending = second
        .outbox()
        .expect("durable outbox")
        .pending()
        .await
        .expect("pending after restart");
    assert_eq!(
        pending
            .iter()
            .map(|message| message.event_id.as_str())
            .collect::<Vec<_>>(),
        ["evt-stable"],
        "restart must resume the committed row with its stable event_id"
    );

    let service = second
        .service()
        .expect("service lifecycle")
        .with_shutdown_timeout(Duration::from_secs(2))
        .expect("shutdown timeout");
    let shutdown = CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    let server = tokio::spawn(async move {
        service
            .serve(BIND.parse::<SocketAddr>().unwrap(), serve_shutdown)
            .await
    });
    assert!(
        wait_published(dir.path(), "evt-stable").await,
        "the restarted service must publish the resumed row"
    );
    shutdown.cancel();
    server
        .await
        .expect("serve task")
        .expect("graceful shutdown");

    let (third, _publisher) = build_persistent(&config).await.expect("second restart");
    assert!(
        third
            .outbox()
            .expect("durable outbox")
            .pending()
            .await
            .expect("pending")
            .is_empty(),
        "a published row must not be re-created or re-delivered on the next restart"
    );
    let pool = octog::adapters::storage::sqlite::open(&config.database_path())
        .await
        .expect("open database");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(rows, 1, "no new logical event may be created");
}
