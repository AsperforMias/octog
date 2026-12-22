// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 20 quiet-gate wiring and crash-safe delivery acceptance tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use octog::adapters::storage::sqlite::notices::SqliteNoticeRepository;
use octog::adapters::storage::sqlite::signals::SqliteSignalRepository;
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::contracts::notices::{
    GateDecision, GateInput, GateWrite, NoticeError, NoticeEvidenceType, NoticeRepository,
    NoticeReview, NoticeReviewOutcome, NoticeTransportPort, TopicState, Urgency,
};
use octog::contracts::signals::{
    BlockingSignalSourcePort, ExternalSignal, SignalSourceError, SignalSourceId, SignalSourceKind,
    SourceCursor, SourcePoll,
};
use octog::runtime::notice_worker::{NoticeGate, NoticeMetrics, NoticeWorker};
use octog::runtime::notification_policy::{
    NotificationPolicyConfig, QuietHours, dedupe_key, evaluate,
};
use octog::runtime::signal_monitor::{SignalMonitor, WatcherSource, WatcherTiming};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const HOUR: i64 = 60 * 60 * 1000;

fn config() -> NotificationPolicyConfig {
    NotificationPolicyConfig {
        threshold: 35,
        quiet_hours: QuietHours {
            start_minute: 0,
            end_minute: 0,
            utc_offset_minutes: 0,
        },
        ..NotificationPolicyConfig::default()
    }
}

fn fresh_topic() -> TopicState {
    TopicState {
        priority_score: 0,
        dismiss_count: 0,
        last_notice_at_millis: None,
    }
}

fn signal(source: &str, key: &str, digest: u8) -> ExternalSignal {
    ExternalSignal {
        source_id: SignalSourceId::new(source).expect("source id"),
        key: key.to_string(),
        content_digest: [digest; 32],
        headline: "headline".to_string(),
        observed_at_millis: 12 * HOUR,
    }
}

async fn database() -> (TempDir, SqlitePool) {
    let temp = TempDir::new().expect("tempdir");
    let pool = open(&temp.path().join("octog.db")).await.expect("open");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    (temp, pool)
}

async fn process(gate: &NoticeGate, source: &str, signals: &[ExternalSignal], now: i64) -> u64 {
    gate.process(
        &SignalSourceId::new(source).expect("source id"),
        SignalSourceKind::Directory,
        Urgency::Normal,
        signals,
        now,
    )
    .await
    .expect("process signals")
}

#[derive(Default)]
struct Probe {
    calls: AtomicUsize,
    block: bool,
}

#[async_trait]
impl NoticeTransportPort for Probe {
    async fn deliver(&self, _intent_id: &str) -> Result<bool, NoticeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.block {
            std::future::pending::<()>().await;
        }
        Ok(true)
    }
}

fn dispatcher(
    repository: Arc<SqliteNoticeRepository>,
    delivery: Arc<Probe>,
    metrics: Arc<NoticeMetrics>,
) -> Arc<NoticeWorker> {
    Arc::new(NoticeWorker::new(
        repository,
        delivery,
        metrics,
        Duration::from_millis(10),
    ))
}

#[tokio::test]
async fn daily_quota_5_6_normal_and_quota_survives_restart() {
    let temp = TempDir::new().expect("tempdir");
    let path = temp.path().join("octog.db");
    let pool = open(&path).await.expect("open");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    {
        let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
        let metrics = Arc::new(NoticeMetrics::default());
        let gate =
            NoticeGate::new(repository.clone(), config(), true, metrics.clone()).expect("gate");
        let probe = Arc::new(Probe::default());
        let dispatcher = dispatcher(repository.clone(), probe.clone(), metrics);
        for digest in 1..=5 {
            let signals = [signal("docs", &format!("topic-{digest}/file"), digest)];
            assert_eq!(process(&gate, "docs", &signals, 12 * HOUR).await, 1);
            assert!(
                dispatcher
                    .dispatch_once(12 * HOUR, &CancellationToken::new())
                    .await
                    .expect("dispatch")
            );
        }
        assert_eq!(probe.calls.load(Ordering::SeqCst), 5);
    }
    pool.close().await;
    let pool = open(&path).await.expect("reopen");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let metrics = Arc::new(NoticeMetrics::default());
    let gate = NoticeGate::new(repository.clone(), config(), true, metrics).expect("gate");
    let signals = [signal("docs", "topic-6/file", 6)];
    process(&gate, "docs", &signals, 12 * HOUR).await;
    let decision = sqlx::query_scalar::<_, String>(
        "SELECT decision FROM notice_decisions WHERE signal_key = 'topic-6/file'",
    )
    .fetch_one(&pool)
    .await
    .expect("decision");
    assert_eq!(decision, "deferred");
    assert_eq!(
        repository
            .count_local_dispatched(12 * HOUR, 0)
            .await
            .expect("persisted quota"),
        5
    );
}

#[tokio::test]
async fn urgent_bypasses_quota_and_quiet_hours() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let mut quiet = config();
    quiet.daily_quota = 1;
    quiet.quiet_hours = QuietHours {
        start_minute: 22 * 60 + 30,
        end_minute: 7 * 60 + 30,
        utc_offset_minutes: 0,
    };
    let metrics = Arc::new(NoticeMetrics::default());
    let gate = NoticeGate::new(repository.clone(), quiet, true, metrics.clone()).expect("gate");
    let probe = Arc::new(Probe::default());
    let dispatcher = dispatcher(repository, probe.clone(), metrics);
    let signals = [signal("docs", "normal/file", 1)];
    gate.process(
        &SignalSourceId::new("docs").expect("source id"),
        SignalSourceKind::Directory,
        Urgency::Normal,
        &signals,
        0,
    )
    .await
    .expect("normal signal");
    let urgent = [signal("docs", "urgent/file", 2)];
    gate.process(
        &SignalSourceId::new("docs").expect("source id"),
        SignalSourceKind::Directory,
        Urgency::Urgent,
        &urgent,
        0,
    )
    .await
    .expect("urgent signal");
    assert!(
        dispatcher
            .dispatch_once(0, &CancellationToken::new())
            .await
            .expect("urgent delivery")
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn cooldown_boundary_12h() {
    let state = TopicState {
        priority_score: 100,
        dismiss_count: 0,
        last_notice_at_millis: Some(0),
    };
    assert_eq!(
        evaluate(
            &state,
            false,
            Urgency::Normal,
            12 * HOUR - 1,
            0,
            true,
            &config()
        ),
        GateDecision::Inbox {
            reason: octog::contracts::notices::InboxReason::Cooldown,
        }
    );
    assert_eq!(
        evaluate(
            &state,
            false,
            Urgency::Normal,
            12 * HOUR,
            0,
            true,
            &config()
        ),
        GateDecision::Notice
    );
}

#[tokio::test]
async fn failed_gates_never_call_delivery_port() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool));
    let mut quiet = config();
    quiet.threshold = 60;
    quiet.quiet_hours = QuietHours {
        start_minute: 22 * 60 + 30,
        end_minute: 7 * 60 + 30,
        utc_offset_minutes: 0,
    };
    let metrics = Arc::new(NoticeMetrics::default());
    let gate = NoticeGate::new(repository.clone(), quiet, true, metrics.clone()).expect("gate");
    let probe = Arc::new(Probe::default());
    let dispatcher = dispatcher(repository, probe.clone(), metrics);
    let below = [signal("docs", "below/file", 1)];
    process(&gate, "docs", &below, 12 * HOUR).await;
    let deferred = [
        signal("docs", "deferred-a/file", 1),
        signal("docs", "deferred-a/other", 2),
    ];
    process(&gate, "docs", &deferred, 0).await;
    assert!(
        !dispatcher
            .dispatch_once(0, &CancellationToken::new())
            .await
            .expect("no eligible delivery")
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn executing_becomes_unknown_on_restart_unknown_is_not_replayed_and_manual_resolution_allows_new_attempt()
 {
    let temp = TempDir::new().expect("tempdir");
    let path = temp.path().join("octog.db");
    let pool = open(&path).await.expect("open");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    let operation_id;
    {
        let repository = SqliteNoticeRepository::new(pool.clone());
        let input = GateInput {
            source_id: "docs".to_string(),
            signal_key: "topic/file".to_string(),
            content_digest: [9; 32],
            headline: "headline".to_string(),
            topic_id: "docs/topic".to_string(),
            urgency: Urgency::Normal,
            observed_at_millis: 12 * HOUR,
        };
        let key = dedupe_key("docs", "topic/file", &[9; 32]);
        repository
            .apply_gate_decision(GateWrite {
                input: &input,
                decision: &GateDecision::Notice,
                dedupe_key: &key,
                now_millis: 12 * HOUR,
                topic_before: fresh_topic(),
                topic_after: TopicState {
                    priority_score: 0,
                    dismiss_count: 0,
                    last_notice_at_millis: Some(12 * HOUR),
                },
                quota: None,
            })
            .await
            .expect("queue");
        operation_id = repository
            .claim_due_notice(12 * HOUR, None)
            .await
            .expect("claim")
            .expect("operation")
            .operation_id;
    }
    pool.close().await;
    let pool = open(&path).await.expect("reopen");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let metrics = Arc::new(NoticeMetrics::default());
    let probe = Arc::new(Probe::default());
    let dispatcher = dispatcher(repository.clone(), probe.clone(), metrics.clone());
    assert_eq!(dispatcher.reconcile(13 * HOUR).await.expect("recover"), 1);
    assert!(
        !dispatcher
            .dispatch_once(14 * HOUR, &CancellationToken::new())
            .await
            .expect("unknown blocked")
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
    repository
        .submit_review(NoticeReview {
            review_id: "review".to_string(),
            operation_id: operation_id.clone(),
            reviewer: "operator".to_string(),
            reviewed_at_millis: 15 * HOUR,
            outcome: NoticeReviewOutcome::ConfirmedFailure,
            evidence_type: NoticeEvidenceType::HumanVoucher,
            evidence_ref: "voucher".to_string(),
        })
        .await
        .expect("review");
    assert!(
        dispatcher
            .dispatch_once(16 * HOUR, &CancellationToken::new())
            .await
            .expect("manual retry")
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    let status = sqlx::query_scalar::<_, String>(
        "SELECT status FROM notice_operations WHERE operation_id = ?",
    )
    .bind(&operation_id)
    .fetch_one(&pool)
    .await
    .expect("status");
    assert_eq!(status, "Unknown");
    assert!(
        metrics
            .export()
            .contains("notice_operations_unknown_total 1")
    );
}

#[tokio::test]
async fn cancellation_records_unknown_without_leaving_executing() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let input = GateInput {
        source_id: "docs".to_string(),
        signal_key: "topic/file".to_string(),
        content_digest: [7; 32],
        headline: "headline".to_string(),
        topic_id: "docs/topic".to_string(),
        urgency: Urgency::Normal,
        observed_at_millis: 12 * HOUR,
    };
    repository
        .apply_gate_decision(GateWrite {
            input: &input,
            decision: &GateDecision::Notice,
            dedupe_key: "cancel",
            now_millis: 12 * HOUR,
            topic_before: fresh_topic(),
            topic_after: TopicState {
                priority_score: 0,
                dismiss_count: 0,
                last_notice_at_millis: Some(12 * HOUR),
            },
            quota: None,
        })
        .await
        .expect("queue");
    let probe = Arc::new(Probe {
        calls: AtomicUsize::new(0),
        block: true,
    });
    let metrics = Arc::new(NoticeMetrics::default());
    let dispatcher = dispatcher(repository, probe.clone(), metrics);
    let shutdown = CancellationToken::new();
    let task = {
        let dispatcher = dispatcher.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { dispatcher.dispatch_once(12 * HOUR, &shutdown).await })
    };
    while probe.calls.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    shutdown.cancel();
    assert!(task.await.expect("join").expect("dispatch"));
    let executing = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM notice_operations WHERE status = 'Executing'",
    )
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(executing, 0);
}

#[tokio::test]
async fn gate_retries_signals_committed_by_a_failed_or_interrupted_pass() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    // The watcher committed the signal and advanced its cursor; the gate pass never ran.
    let committed = signal("docs", "topic/file", 5);
    sqlx::query(
        "INSERT INTO external_signals (source_id, key, content_digest, headline, observed_at_millis) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(committed.source_id.as_str())
    .bind(&committed.key)
    .bind(&committed.content_digest[..])
    .bind(&committed.headline)
    .bind(committed.observed_at_millis)
    .execute(&pool)
    .await
    .expect("committed signal");
    let metrics = Arc::new(NoticeMetrics::default());
    let gate = NoticeGate::new(repository.clone(), config(), false, metrics).expect("gate");
    let pending = repository
        .pending_signals(&SignalSourceId::new("docs").expect("source id"))
        .await
        .expect("pending");
    assert_eq!(pending, vec![committed.clone()]);
    // The next poll reports nothing new, but the gate still catches the stranded row.
    assert_eq!(process(&gate, "docs", &[], 12 * HOUR).await, 1);
    let decisions = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notice_decisions")
        .fetch_one(&pool)
        .await
        .expect("decisions");
    assert_eq!(decisions, 1);
    assert!(
        repository
            .pending_signals(&SignalSourceId::new("docs").expect("source id"))
            .await
            .expect("pending after retry")
            .is_empty()
    );
}

async fn run_two_concurrent_gates(
    gate: Arc<NoticeGate>,
    first: &ExternalSignal,
    second: &ExternalSignal,
) -> (u64, u64) {
    let source = SignalSourceId::new("docs").expect("source id");
    let first = std::slice::from_ref(first);
    let second = std::slice::from_ref(second);
    let (left, right) = tokio::join!(
        gate.process(
            &source,
            SignalSourceKind::Directory,
            Urgency::Normal,
            first,
            12 * HOUR,
        ),
        gate.process(
            &source,
            SignalSourceKind::Directory,
            Urgency::Normal,
            second,
            12 * HOUR,
        ),
    );
    (left.expect("first gate"), right.expect("second gate"))
}

#[tokio::test]
async fn concurrent_gates_accumulate_one_topic_without_losing_priority_score() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let mut quiet = config();
    quiet.threshold = 200;
    let gate = Arc::new(
        NoticeGate::new(repository, quiet, true, Arc::new(NoticeMetrics::default())).expect("gate"),
    );
    let persisted = run_two_concurrent_gates(
        gate,
        &signal("docs", "topic/a", 1),
        &signal("docs", "topic/b", 2),
    )
    .await;
    assert_eq!(persisted, (1, 1));
    let priority_score = sqlx::query_scalar::<_, i64>(
        "SELECT priority_score FROM notice_topics WHERE topic_id = 'docs/topic'",
    )
    .fetch_one(&pool)
    .await
    .expect("priority_score");
    assert_eq!(priority_score, 70, "both increments must survive the race");
}

#[tokio::test]
async fn topic_that_hits_priority_cap_recovers_on_the_next_signal() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let mut capped = config();
    capped.threshold = 200;
    capped.priority_cap = 130;
    let gate = NoticeGate::new(repository, capped, true, Arc::new(NoticeMetrics::default()))
        .expect("gate");
    // 35 normal priority_score plus an urgent increment of 100 exceeds the cap of 130.
    assert_eq!(
        process(&gate, "docs", &[signal("docs", "topic/a", 1)], 12 * HOUR).await,
        1
    );
    let urgent = NoticeGate::new(
        Arc::new(SqliteNoticeRepository::new(pool.clone())),
        capped,
        true,
        Arc::new(NoticeMetrics::default()),
    )
    .expect("urgent gate");
    assert_eq!(
        urgent
            .process(
                &SignalSourceId::new("docs").expect("source id"),
                SignalSourceKind::Directory,
                Urgency::Urgent,
                &[signal("docs", "topic/b", 2)],
                12 * HOUR
            )
            .await
            .expect("overflow"),
        1
    );
    let reason =
        sqlx::query_scalar::<_, String>("SELECT reason FROM notice_intents WHERE intent_id = ?")
            .bind(format!(
                "notice-intent-{}",
                dedupe_key("docs", "topic/b", &[2; 32])
            ))
            .fetch_one(&pool)
            .await
            .expect("overflowing intent");
    assert_eq!(reason, "too_large");
    let (priority_score, last_notice_at) = sqlx::query_as::<_, (i64, Option<i64>)>(
        "SELECT priority_score, last_notice_at_millis FROM notice_topics WHERE topic_id = 'docs/topic'",
    )
    .fetch_one(&pool)
    .await
    .expect("topic");
    assert_eq!(priority_score, 0, "the cap must not lock the topic");
    assert_eq!(last_notice_at, Some(12 * HOUR));
    // The next urgent signal starts from zero and no longer overflows.
    assert_eq!(
        urgent
            .process(
                &SignalSourceId::new("docs").expect("source id"),
                SignalSourceKind::Directory,
                Urgency::Urgent,
                &[signal("docs", "topic/c", 3)],
                12 * HOUR + 25 * HOUR
            )
            .await
            .expect("recovered"),
        1
    );
    let (reason, priority_score) = sqlx::query_as::<_, (String, i64)>(
        "SELECT i.reason, t.priority_score FROM notice_intents i \
         JOIN notice_topics t ON t.topic_id = i.topic_id \
         WHERE i.intent_id = 'notice-intent-' || ?",
    )
    .bind(dedupe_key("docs", "topic/c", &[3; 32]))
    .fetch_one(&pool)
    .await
    .expect("recovered intent");
    assert_eq!(
        reason, "queued",
        "100 urgent priority_score is no longer TooLarge"
    );
    assert_eq!(priority_score, 0);
}

#[tokio::test]
async fn dispatcher_never_exceeds_the_last_daily_quota_slot() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let mut quiet = config();
    quiet.daily_quota = 1;
    let quiet_hours = quiet.quiet_hours;
    let gate = Arc::new(
        NoticeGate::new(
            repository.clone(),
            quiet,
            true,
            Arc::new(NoticeMetrics::default()),
        )
        .expect("gate"),
    );
    let persisted = run_two_concurrent_gates(
        gate,
        &signal("docs", "one/file", 1),
        &signal("docs", "two/file", 2),
    )
    .await;
    assert_eq!(persisted, (1, 1));
    let probe = Arc::new(Probe::default());
    let dispatcher = Arc::new(
        NoticeWorker::new(
            repository,
            probe.clone(),
            Arc::new(NoticeMetrics::default()),
            Duration::from_millis(10),
        )
        .with_daily_quota(1, quiet_hours),
    );
    let shutdown = CancellationToken::new();
    assert!(
        dispatcher
            .dispatch_once(12 * HOUR, &shutdown)
            .await
            .expect("first claim")
    );
    // The second intent loses the quota race inside the claim transaction and is deferred.
    assert!(
        !dispatcher
            .dispatch_once(12 * HOUR, &shutdown)
            .await
            .expect("second claim")
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    let deferred = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT state, reason, deliver_after_millis FROM notice_intents \
         WHERE state <> 'queued'",
    )
    .fetch_all(&pool)
    .await
    .expect("deferred intent");
    assert_eq!(deferred.len(), 1);
    assert_eq!(deferred[0].0, "deferred");
    assert_eq!(deferred[0].1, "daily_quota");
    assert!(deferred[0].2 > 12 * HOUR);
}

#[tokio::test]
async fn quota_blocked_normal_intent_does_not_delay_an_urgent_one() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let probe = Arc::new(Probe::default());
    let dispatcher = Arc::new(
        NoticeWorker::new(
            repository.clone(),
            probe.clone(),
            Arc::new(NoticeMetrics::default()),
            Duration::from_millis(10),
        )
        .with_daily_quota(0, config().quiet_hours),
    );
    // The urgent signal is queued directly; the normal one is deferred by the gate's quota
    // fallback and then made due.
    let urgent = GateInput {
        source_id: "docs".to_string(),
        signal_key: "urgent/file".to_string(),
        content_digest: [3; 32],
        headline: "headline".to_string(),
        topic_id: "docs/urgent".to_string(),
        urgency: Urgency::Urgent,
        observed_at_millis: 12 * HOUR,
    };
    repository
        .apply_gate_decision(GateWrite {
            input: &urgent,
            decision: &GateDecision::Notice,
            dedupe_key: "urgent",
            now_millis: 12 * HOUR,
            topic_before: fresh_topic(),
            topic_after: TopicState {
                priority_score: 0,
                dismiss_count: 0,
                last_notice_at_millis: Some(12 * HOUR),
            },
            quota: None,
        })
        .await
        .expect("queue urgent");
    let normal = GateInput {
        source_id: "docs".to_string(),
        signal_key: "normal/file".to_string(),
        content_digest: [4; 32],
        headline: "headline".to_string(),
        topic_id: "docs/normal".to_string(),
        urgency: Urgency::Normal,
        observed_at_millis: 12 * HOUR,
    };
    let deferred = GateDecision::Deferred {
        reason: octog::contracts::notices::DeferReason::DailyQuota,
        deliver_after_millis: 12 * HOUR,
    };
    repository
        .apply_gate_decision(GateWrite {
            input: &normal,
            decision: &deferred,
            dedupe_key: "normal",
            now_millis: 12 * HOUR,
            topic_before: fresh_topic(),
            topic_after: fresh_topic(),
            quota: None,
        })
        .await
        .expect("defer normal");
    let normal_decision = sqlx::query_scalar::<_, String>(
        "SELECT decision || ':' || reason FROM notice_decisions WHERE signal_key = 'normal/file'",
    )
    .fetch_one(&pool)
    .await
    .expect("normal decision");
    assert_eq!(normal_decision, "deferred:daily_quota");
    let shutdown = CancellationToken::new();
    // Both intents are due; the urgent one is claimed although the normal one is quota-blocked.
    assert!(
        dispatcher
            .dispatch_once(12 * HOUR, &shutdown)
            .await
            .expect("first claim")
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    let delivered = sqlx::query_scalar::<_, String>(
        "SELECT i.urgency FROM notice_operations o \
         JOIN notice_intents i ON i.intent_id = o.intent_id",
    )
    .fetch_one(&pool)
    .await
    .expect("delivered urgency");
    assert_eq!(delivered, "urgent");
    // With no urgent intent left, the blocked normal one is deferred to the next local day.
    assert!(
        !dispatcher
            .dispatch_once(12 * HOUR, &shutdown)
            .await
            .expect("second claim")
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    let deliver_after = sqlx::query_scalar::<_, i64>(
        "SELECT i.deliver_after_millis FROM notice_intents i \
         JOIN notice_decisions d ON d.intent_id = i.intent_id \
         WHERE d.signal_key = 'normal/file'",
    )
    .fetch_one(&pool)
    .await
    .expect("deferred until");
    assert!(deliver_after > 12 * HOUR);
}

#[tokio::test]
async fn manually_closed_notice_is_never_claimed_again() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let input = GateInput {
        source_id: "docs".to_string(),
        signal_key: "topic/file".to_string(),
        content_digest: [6; 32],
        headline: "headline".to_string(),
        topic_id: "docs/topic".to_string(),
        urgency: Urgency::Normal,
        observed_at_millis: 12 * HOUR,
    };
    repository
        .apply_gate_decision(GateWrite {
            input: &input,
            decision: &GateDecision::Notice,
            dedupe_key: "closed",
            now_millis: 12 * HOUR,
            topic_before: fresh_topic(),
            topic_after: TopicState {
                priority_score: 0,
                dismiss_count: 0,
                last_notice_at_millis: Some(12 * HOUR),
            },
            quota: None,
        })
        .await
        .expect("queue");
    let operation = repository
        .claim_due_notice(12 * HOUR, None)
        .await
        .expect("claim")
        .expect("operation");
    repository
        .mark_unknown(&operation.operation_id, 13 * HOUR, "startup reconciliation")
        .await
        .expect("unknown");
    repository
        .submit_review(NoticeReview {
            review_id: "closed".to_string(),
            operation_id: operation.operation_id,
            reviewer: "operator".to_string(),
            reviewed_at_millis: 14 * HOUR,
            outcome: NoticeReviewOutcome::ManuallyClosed,
            evidence_type: NoticeEvidenceType::HumanVoucher,
            evidence_ref: "voucher".to_string(),
        })
        .await
        .expect("review");
    let state =
        sqlx::query_scalar::<_, String>("SELECT state FROM notice_intents WHERE intent_id = ?")
            .bind(&operation.intent_id)
            .fetch_one(&pool)
            .await
            .expect("intent state");
    assert_eq!(state, "closed");
    assert!(
        repository
            .claim_due_notice(15 * HOUR, None)
            .await
            .expect("claim after closure")
            .is_none()
    );
}

#[tokio::test]
async fn no_channel_records_inbox_instead_of_deferred_delivery_work() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let mut quiet = config();
    quiet.quiet_hours = QuietHours {
        start_minute: 22 * 60 + 30,
        end_minute: 7 * 60 + 30,
        utc_offset_minutes: 0,
    };
    let gate = NoticeGate::new(repository, quiet, false, Arc::new(NoticeMetrics::default()))
        .expect("gate");
    // 00:00 is inside quiet hours, but without a channel the fact is still Inbox{NoChannel}.
    process(&gate, "docs", &[signal("docs", "topic/file", 8)], 0).await;
    let intent = sqlx::query_as::<_, (String, String, Option<i64>)>(
        "SELECT state, reason, deliver_after_millis FROM notice_intents",
    )
    .fetch_all(&pool)
    .await
    .expect("intents");
    assert_eq!(
        intent,
        vec![("inbox".to_string(), "no_channel".to_string(), None)]
    );
    let decisions = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM notice_decisions WHERE decision = 'deferred'",
    )
    .fetch_one(&pool)
    .await
    .expect("deferred count");
    assert_eq!(decisions, 0);
}

struct RepeatedSource {
    signal: ExternalSignal,
}

impl BlockingSignalSourcePort for RepeatedSource {
    fn poll_blocking(
        &self,
        _cursor: Option<&SourceCursor>,
        _is_cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<SourcePoll, SignalSourceError> {
        Ok(SourcePoll::Changed {
            cursor: SourceCursor {
                value: "cursor".to_string(),
                resume_after: None,
                validators: Default::default(),
            },
            entries: vec![self.signal.clone()],
            budget_exhausted: false,
            files: Vec::new(),
        })
    }
}

#[tokio::test]
async fn watcher_persists_exactly_one_outcome_for_a_new_signal() {
    let (_temp, pool) = database().await;
    let notices = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let gate_metrics = Arc::new(NoticeMetrics::default());
    let gate =
        Arc::new(NoticeGate::new(notices, config(), false, gate_metrics.clone()).expect("gate"));
    let watcher = SignalMonitor::new(
        Vec::new(),
        Arc::new(SqliteSignalRepository::new(pool.clone())),
        WatcherTiming::new(Duration::from_secs(10)).expect("timing"),
        Arc::new(|| 12 * HOUR),
    )
    .expect("watcher")
    .with_notice_gate(gate);
    for expected in [1, 0] {
        let source = WatcherSource::blocking(
            SignalSourceId::new("docs").expect("source id"),
            "/docs".to_string(),
            Arc::new(RepeatedSource {
                signal: signal("docs", "topic/file", 1),
            }),
        );
        assert_eq!(
            watcher
                .poll_once(&source, CancellationToken::new())
                .await
                .expect("poll"),
            Some(expected)
        );
    }
    let outcomes = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM notice_decisions")
        .fetch_one(&pool)
        .await
        .expect("outcomes");
    assert_eq!(outcomes, 1);
    // The second poll re-offers the same signal, which is exactly one legitimate duplicate;
    // the first poll must not evaluate the just-committed batch a second time.
    assert!(
        gate_metrics
            .export()
            .lines()
            .any(|line| line == "notification_policy_decisions_total{decision=\"duplicate\"} 1"),
        "the gate must report exactly one duplicate across both polls: {}",
        gate_metrics.export()
    );
}
