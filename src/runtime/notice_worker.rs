// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Quiet-gate persistence and crash-safe notice delivery (RFC 0246 sections 5 and 8).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::contracts::errors::StorageError;
use crate::contracts::notices::{
    DeferReason, GateApplyOutcome, GateDecision, GateInput, GateWrite, InboxReason, NoticeError,
    NoticeRepository, NoticeTransportPort, QuotaGuard, Urgency,
};
use crate::contracts::signals::{ExternalSignal, SignalSourceId, SignalSourceKind};
use crate::runtime::notification_policy::{
    NotificationPolicyConfig, QuietHours, accumulate, dedupe_key, directory_topic_path, evaluate,
    next_local_day_start_after, state_after_notice, topic_id,
};

/// Upper bound for re-evaluating a signal whose topic snapshot lost a concurrent write race.
const MAX_GATE_ATTEMPTS: usize = 8;
/// Ledger-only retries after the delivery port already returned.
const FINALIZATION_ATTEMPTS: usize = 5;
const FINALIZATION_BACKOFF: Duration = Duration::from_millis(100);

/// Sanitized counters for quiet-gate decisions and uncertain delivery operations.
#[derive(Debug, Default)]
pub struct NoticeMetrics {
    decisions: Mutex<BTreeMap<&'static str, u64>>,
    unknown: AtomicU64,
}

impl NoticeMetrics {
    fn record(&self, decision: &GateDecision) {
        let name = match decision {
            GateDecision::Duplicate => "duplicate",
            GateDecision::Inbox { reason } => match reason {
                InboxReason::Cooldown => "cooldown",
                InboxReason::BelowThreshold => "below_threshold",
                InboxReason::NoChannel => "no_channel",
                InboxReason::TooLarge => "too_large",
            },
            GateDecision::Deferred { reason, .. } => match reason {
                crate::contracts::notices::DeferReason::QuietHours => "quiet_hours",
                crate::contracts::notices::DeferReason::DailyQuota => "daily_quota",
            },
            GateDecision::Notice => "notice",
        };
        let mut decisions = self.decisions.lock().expect("notice decision metrics");
        *decisions.entry(name).or_default() += 1;
    }

    pub(crate) fn record_unknown(&self, count: u64) {
        self.unknown.fetch_add(count, Ordering::Relaxed);
    }

    /// Exports only stable decision labels and integer counters.
    pub fn export(&self) -> String {
        let decisions = self.decisions.lock().expect("notice decision metrics");
        let mut lines = decisions
            .iter()
            .map(|(decision, count)| {
                format!("notification_policy_decisions_total{{decision=\"{decision}\"}} {count}")
            })
            .collect::<Vec<_>>();
        lines.push(format!(
            "notice_operations_unknown_total {}",
            self.unknown.load(Ordering::Relaxed)
        ));
        lines.join("\n")
    }
}

/// Applies the pure quiet gate to every signal after its watcher commit.
pub struct NoticeGate {
    repository: Arc<dyn NoticeRepository>,
    config: NotificationPolicyConfig,
    channel_configured: bool,
    metrics: Arc<NoticeMetrics>,
}

impl std::fmt::Debug for NoticeGate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NoticeGate")
            .field("channel_configured", &self.channel_configured)
            .finish_non_exhaustive()
    }
}

impl NoticeGate {
    /// Validates configuration before any watcher can start.
    pub fn new(
        repository: Arc<dyn NoticeRepository>,
        config: NotificationPolicyConfig,
        channel_configured: bool,
        metrics: Arc<NoticeMetrics>,
    ) -> Result<Self, NoticeError> {
        config.validate()?;
        Ok(Self {
            repository,
            config,
            channel_configured,
            metrics,
        })
    }

    /// Persists at most one non-duplicate outcome for each offered signal.
    pub async fn process(
        &self,
        source_id: &SignalSourceId,
        kind: SignalSourceKind,
        urgency: Urgency,
        signals: &[ExternalSignal],
        now_millis: i64,
    ) -> Result<u64, StorageError> {
        let mut persisted = 0;
        // A previous poll may have committed signals and advanced the cursor before its gate
        // pass failed or the process stopped. Retry those durable rows first; a duplicate in the
        // current batch is rejected by the storage-level identity check below.
        let mut batch = self.repository.pending_signals(source_id).await?;
        let persisted_identities = batch
            .iter()
            .map(|signal| (signal.key.clone(), signal.content_digest))
            .collect::<Vec<_>>();
        batch.extend(
            signals
                .iter()
                .filter(|signal| {
                    signal.source_id == *source_id
                        && !persisted_identities.iter().any(|persisted| {
                            persisted.0 == signal.key && persisted.1 == signal.content_digest
                        })
                })
                .cloned(),
        );
        for signal in &batch {
            let topic_path = match kind {
                SignalSourceKind::Directory => directory_topic_path(&signal.key),
                SignalSourceKind::Feed => "",
            };
            let input = GateInput {
                source_id: source_id.as_str().to_string(),
                signal_key: signal.key.clone(),
                content_digest: signal.content_digest,
                headline: crate::kernel::notice_headline::sanitise_notice_headline(
                    &signal.headline,
                ),
                topic_id: topic_id(source_id.as_str(), topic_path)
                    .as_str()
                    .to_string(),
                urgency,
                observed_at_millis: now_millis,
            };
            let delta = match urgency {
                Urgency::Normal => self.config.normal_delta,
                Urgency::Urgent => self.config.urgent_delta,
            };
            let quota_fallback = GateDecision::Deferred {
                reason: DeferReason::DailyQuota,
                deliver_after_millis: next_local_day_start_after(
                    now_millis,
                    self.config.quiet_hours.utc_offset_minutes,
                    self.config.quiet_hours,
                ),
            };
            let quota = (urgency == Urgency::Normal).then_some(QuotaGuard {
                limit: self.config.daily_quota,
                utc_offset_minutes: self.config.quiet_hours.utc_offset_minutes,
                quota_fallback: &quota_fallback,
            });
            let dedupe_key = dedupe_key(source_id.as_str(), &signal.key, &signal.content_digest);
            let mut outcome = None;
            for _ in 0..MAX_GATE_ATTEMPTS {
                let (state, duplicate) = self
                    .repository
                    .load_topic_and_duplicate(&input, &dedupe_key)
                    .await?;
                if duplicate {
                    outcome = Some(GateApplyOutcome::Duplicate);
                    break;
                }
                let topic_before = state.clone();
                let (accumulated, decision) = match accumulate(&state, delta, &self.config) {
                    Ok(accumulated) => {
                        let local_dispatched_count = self
                            .repository
                            .count_local_dispatched(
                                now_millis,
                                self.config.quiet_hours.utc_offset_minutes,
                            )
                            .await?;
                        let decision = evaluate(
                            &accumulated,
                            false,
                            urgency,
                            now_millis,
                            local_dispatched_count,
                            self.channel_configured,
                            &self.config,
                        );
                        (accumulated, decision)
                    }
                    Err(NoticeError::TooLarge) => (
                        state,
                        GateDecision::Inbox {
                            reason: InboxReason::TooLarge,
                        },
                    ),
                    Err(NoticeError::InvalidValue { .. }) => {
                        return Err(StorageError::PreconditionFailed {
                            reason: "quiet gate configuration changed after validation".to_string(),
                        });
                    }
                };
                // RFC 0246 section 2 step 4: without any channel nothing is deferred or queued;
                // every accepted signal stays as a user-visible `Inbox{NoChannel}` fact.
                let decision = if self.channel_configured {
                    decision
                } else {
                    match decision {
                        GateDecision::Deferred { .. } | GateDecision::Notice => {
                            GateDecision::Inbox {
                                reason: InboxReason::NoChannel,
                            }
                        }
                        other => other,
                    }
                };
                // `TooLarge` also consumes the priority_score: the overflowed topic is reset here so the
                // next signal starts from zero instead of overflowing on every later signal.
                let consumes_priority_score = matches!(
                    decision,
                    GateDecision::Deferred { .. }
                        | GateDecision::Notice
                        | GateDecision::Inbox {
                            reason: InboxReason::NoChannel | InboxReason::TooLarge
                        }
                );
                let topic_after = if consumes_priority_score {
                    state_after_notice(&accumulated, now_millis)
                } else {
                    accumulated
                };
                match self
                    .repository
                    .apply_gate_decision(GateWrite {
                        input: &input,
                        decision: &decision,
                        dedupe_key: &dedupe_key,
                        now_millis,
                        topic_before: topic_before.clone(),
                        topic_after,
                        quota,
                    })
                    .await?
                {
                    GateApplyOutcome::Conflict => continue,
                    other => {
                        outcome = Some(other);
                        break;
                    }
                }
            }
            match outcome {
                Some(GateApplyOutcome::Applied(decision)) => {
                    self.metrics.record(&decision);
                    persisted += 1;
                }
                Some(GateApplyOutcome::Duplicate) => {
                    self.metrics.record(&GateDecision::Duplicate);
                }
                Some(GateApplyOutcome::Conflict) | None => {
                    return Err(StorageError::Conflict {
                        resource: format!("quiet gate topic {}", input.topic_id),
                    });
                }
            }
        }
        Ok(persisted)
    }
}

/// Claims durable notice operations before invoking the external delivery boundary.
pub struct NoticeWorker {
    repository: Arc<dyn NoticeRepository>,
    delivery: Arc<dyn NoticeTransportPort>,
    metrics: Arc<NoticeMetrics>,
    poll_interval: Duration,
    daily_quota: Option<(u64, QuietHours)>,
}

impl std::fmt::Debug for NoticeWorker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NoticeWorker")
            .field("poll_interval", &self.poll_interval)
            .finish_non_exhaustive()
    }
}

impl NoticeWorker {
    /// Builds a dispatcher; production Phase 20 does not assemble one without a channel.
    pub fn new(
        repository: Arc<dyn NoticeRepository>,
        delivery: Arc<dyn NoticeTransportPort>,
        metrics: Arc<NoticeMetrics>,
        poll_interval: Duration,
    ) -> Self {
        Self {
            repository,
            delivery,
            metrics,
            poll_interval,
            daily_quota: None,
        }
    }

    /// Enforces the normal-notice daily quota at claim time with the configured local day.
    pub fn with_daily_quota(mut self, limit: u64, quiet_hours: QuietHours) -> Self {
        self.daily_quota = Some((limit, quiet_hours));
        self
    }

    /// Reconciles in-flight work before any new delivery claim.
    pub async fn reconcile(&self, now_millis: i64) -> Result<u64, StorageError> {
        let recovered = self.repository.reconcile_executing(now_millis).await?;
        self.metrics.record_unknown(recovered);
        Ok(recovered)
    }

    /// Performs at most one complete delivery attempt.
    pub async fn dispatch_once(
        &self,
        now_millis: i64,
        shutdown: &CancellationToken,
    ) -> Result<bool, StorageError> {
        if shutdown.is_cancelled() {
            return Ok(false);
        }
        let quota_fallback = self
            .daily_quota
            .map(|(_, quiet_hours)| GateDecision::Deferred {
                reason: DeferReason::DailyQuota,
                deliver_after_millis: next_local_day_start_after(
                    now_millis,
                    quiet_hours.utc_offset_minutes,
                    quiet_hours,
                ),
            });
        let quota = match (self.daily_quota, quota_fallback.as_ref()) {
            (Some((limit, quiet_hours)), Some(fallback)) => Some(QuotaGuard {
                limit,
                utc_offset_minutes: quiet_hours.utc_offset_minutes,
                quota_fallback: fallback,
            }),
            _ => None,
        };
        let Some(operation) = self.repository.claim_due_notice(now_millis, quota).await? else {
            return Ok(false);
        };
        let delivery = self.delivery.deliver(&operation.intent_id);
        tokio::pin!(delivery);
        let outcome = tokio::select! {
            biased;
            _ = shutdown.cancelled() => None,
            outcome = &mut delivery => Some(outcome),
        };
        // Enforcement point: the port is called exactly once per claim. Only the ledger write is
        // retried; a finalization that still fails leaves the operation `Executing`, which the
        // next startup reconciliation turns into `Unknown` without replaying the side effect.
        let uncertain = !matches!(outcome, Some(Ok(_)));
        for attempt in 0..FINALIZATION_ATTEMPTS {
            let write = match outcome {
                Some(Ok(succeeded)) => {
                    self.repository
                        .complete_notice(&operation.operation_id, succeeded, now_millis)
                        .await
                }
                Some(Err(_)) | None => {
                    self.repository
                        .mark_unknown(
                            &operation.operation_id,
                            now_millis,
                            "delivery outcome uncertain",
                        )
                        .await
                }
            };
            match write {
                Ok(()) => break,
                Err(error @ StorageError::Conflict { .. })
                    if attempt + 1 < FINALIZATION_ATTEMPTS =>
                {
                    Self::log_storage_error("notice finalization conflicted", &error);
                    tokio::time::sleep(FINALIZATION_BACKOFF).await;
                }
                Err(error) => return Err(error),
            }
        }
        if uncertain {
            self.metrics.record_unknown(1);
        }
        Ok(true)
    }

    /// Runs recovery and delivery until cancellation, with no executing operation left after a
    /// normal cancellation race has been recorded.
    pub async fn run(
        self: Arc<Self>,
        now_millis: Arc<dyn Fn() -> i64 + Send + Sync>,
        shutdown: CancellationToken,
    ) {
        if let Err(error) = self.reconcile(now_millis()).await {
            Self::log_storage_error("notice recovery failed", &error);
            return;
        }
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            match self.dispatch_once(now_millis(), &shutdown).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => Self::log_storage_error("notice dispatch failed", &error),
            }
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(self.poll_interval) => {}
            }
        }
    }

    fn log_storage_error(message: &'static str, error: &StorageError) {
        let error_class = match error {
            StorageError::Unavailable { .. } => "unavailable",
            StorageError::Conflict { .. } => "conflict",
            StorageError::NotFound { .. } => "not_found",
            StorageError::Corrupt { .. } => "corrupt",
            StorageError::PreconditionFailed { .. } => "precondition_failed",
            StorageError::InvalidConfiguration { .. } => "invalid_configuration",
            StorageError::RetentionBindingConflict => "binding_conflict",
            StorageError::OperationReviewRejected { .. } => "review_rejected",
        };
        tracing::warn!(error_class, "{message}");
    }
}
