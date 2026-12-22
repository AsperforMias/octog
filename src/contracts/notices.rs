// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 20 notice contracts (RFC 0246, spec section 16 Phase 20).
//!
//! Notice delivery is a side effect. A dispatcher must persist the in-flight operation before
//! calling [`NoticeTransportPort`], and no Phase 20 channel adapter is assembled by default.

use async_trait::async_trait;

use crate::contracts::errors::StorageError;
use crate::contracts::signals::ExternalSignal;
use crate::contracts::signals::SignalSourceId;

/// Urgency configured on a signal source; it is never inferred from content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    /// Normal notices are throttled by every quiet gate.
    Normal,
    /// Urgent notices bypass cooldown, threshold, quiet hours and the daily quota.
    Urgent,
}

impl NoticeError {
    /// Field name for configuration boundary mapping.
    pub fn field(&self) -> &'static str {
        match self {
            Self::InvalidValue { field, .. } => field,
            Self::TooLarge => "effective_delta",
        }
    }

    /// Non-sensitive reason for configuration boundary mapping.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::InvalidValue { reason, .. } => reason,
            Self::TooLarge => "value is too large",
        }
    }
}

impl Urgency {
    /// Stable database spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Urgent => "urgent",
        }
    }
}

/// Stable identity of a topic derived from a signal source and its parent path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicId(String);

impl TopicId {
    /// Creates `"{source_id}/{topic_path}"`.
    pub fn new(source_id: &str, topic_path: &str) -> Self {
        Self(format!("{source_id}/{topic_path}"))
    }

    /// The identifier as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Persisted quiet-gate accumulation for one topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicState {
    /// Current accumulated priority_score.
    pub priority_score: u32,
    /// Number of user-initiated ignores applied to this topic.
    pub dismiss_count: u32,
    /// Epoch milliseconds of the last accepted notice, if any.
    pub last_notice_at_millis: Option<i64>,
}

/// Reason a signal stayed as a user-visible Inbox fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxReason {
    /// A non-urgent notice is still inside the topic cooldown.
    Cooldown,
    /// The accumulated priority_score is below the configured threshold.
    BelowThreshold,
    /// Every gate passed, but no delivery channel is configured.
    NoChannel,
    /// A numeric overflow made the effective increment unsafe to apply.
    TooLarge,
}

/// Reason an accepted Intent is deferred instead of delivered now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferReason {
    /// The current local time is inside quiet hours.
    QuietHours,
    /// The normal-notice daily quota is exhausted.
    DailyQuota,
}

/// The one deterministic outcome of evaluating a new signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    /// The signal identity was already processed.
    Duplicate,
    /// Persist a user-visible Inbox fact; do not deliver.
    Inbox {
        /// Why delivery was not attempted.
        reason: InboxReason,
    },
    /// Persist a deferred Intent with an explicit local delivery boundary.
    Deferred {
        /// Why delivery was deferred.
        reason: DeferReason,
        /// Epoch millis after which delivery becomes eligible.
        deliver_after_millis: i64,
    },
    /// All gates passed; the dispatcher may create a notice Intent.
    Notice,
}

/// A signal offered to the Notification Policy, with the identity needed for durable audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateInput {
    /// Signal source identifier.
    pub source_id: String,
    /// Stable signal key inside the source.
    pub signal_key: String,
    /// SHA-256 content digest observed by the signal source.
    pub content_digest: [u8; 32],
    /// Signal headline, already sanitised by the signal source.
    pub headline: String,
    /// Topic selected by the configured source kind.
    pub topic_id: String,
    /// Notice urgency configured on the source.
    pub urgency: Urgency,
    /// Signal observation time supplied by the injected watcher clock.
    pub observed_at_millis: i64,
}

/// One new notice fact that must be persisted exactly once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedNotice {
    /// Stable intent identifier supplied by the caller.
    pub intent_id: String,
    /// Canonical RFC 0246 signal identity.
    pub dedupe_key: String,
    /// Topic that accumulated this notice.
    pub topic_id: String,
    /// Configured urgency.
    pub urgency: Urgency,
    /// Sanitised signal headline.
    pub headline: String,
    /// One of `inbox`, `deferred` or `queued`.
    pub state: &'static str,
    /// Sanitised reason stored with the intent.
    pub reason: &'static str,
    /// Delivery eligibility boundary for a deferred intent.
    pub deliver_after_millis: Option<i64>,
    /// Deterministic decision outcome for metrics and audit.
    pub decision: &'static str,
}

/// Errors defined by the notice domain.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NoticeError {
    /// A value is outside its RFC 0246 domain.
    #[error("invalid notice value {field}: {reason}")]
    InvalidValue {
        /// Field that failed validation.
        field: &'static str,
        /// Non-sensitive failure class.
        reason: &'static str,
    },
    /// Effective-priority_score accumulation would overflow and is rejected fail-closed.
    #[error("notice priority_score value is too large")]
    TooLarge,
}

/// Delivery boundary for a fully queued notice Intent.
///
/// Enforcement point: callers must win and commit the conditional `Pending` to `Executing`
/// transition before this method is invoked. An uncertain transport result must remain unknown;
/// it must never be automatically classified as success or retried.
#[async_trait]
pub trait NoticeTransportPort: Send + Sync {
    /// Delivers one already persisted Intent and returns a transport-level outcome.
    async fn deliver(&self, intent_id: &str) -> Result<bool, NoticeError>;
}

/// Durable notice ledger operations required by the Notification Policy and dispatcher.
#[async_trait]
pub trait NoticeRepository: Send + Sync {
    /// Reconciles every in-flight delivery to `Unknown` at startup and records one recovery
    /// event per changed operation.
    async fn reconcile_executing(&self, now_millis: i64) -> Result<u64, StorageError>;

    /// Signals already committed by the watcher that still have no gate outcome, so a failed or
    /// interrupted gate pass is retried instead of being skipped by the advanced cursor.
    async fn pending_signals(
        &self,
        source_id: &SignalSourceId,
    ) -> Result<Vec<ExternalSignal>, StorageError>;

    /// Loads accumulated topic state and whether this exact signal was already processed.
    async fn load_topic_and_duplicate(
        &self,
        input: &GateInput,
        dedupe_key: &str,
    ) -> Result<(TopicState, bool), StorageError>;

    /// Counts normal deliveries recorded on the current local day.
    async fn count_local_dispatched(
        &self,
        now_millis: i64,
        utc_offset_minutes: i32,
    ) -> Result<u64, StorageError>;

    /// Persists one new gate outcome atomically, including the accumulated topic state.
    ///
    /// Enforcement point: the topic snapshot, the daily-quota count and every write are read and
    /// compared inside one `BEGIN IMMEDIATE` transaction. A stale snapshot returns
    /// [`GateApplyOutcome::Conflict`] without writing; an exhausted quota replaces `Notice` with
    /// `quota_fallback` inside the same transaction.
    async fn apply_gate_decision(
        &self,
        write: GateWrite<'_>,
    ) -> Result<GateApplyOutcome, StorageError>;

    /// Claims one due queued intent for delivery.
    ///
    /// Returns `None` when no eligible work exists. The returned operation is already
    /// `Executing`; no delivery call may occur unless this method returns an operation.
    /// Enforcement point: a normal intent is deferred with `quota_fallback` inside the same
    /// transaction when the in-transaction dispatched count already reached `limit`, so a
    /// dispatcher can never send more normal notices than the daily quota.
    async fn claim_due_notice(
        &self,
        now_millis: i64,
        quota: Option<QuotaGuard<'_>>,
    ) -> Result<Option<NoticeOperation>, StorageError>;

    /// Records the verified transport result after `NoticeTransportPort` returned.
    async fn complete_notice(
        &self,
        operation_id: &str,
        succeeded: bool,
        now_millis: i64,
    ) -> Result<(), StorageError>;

    /// Marks an interrupted delivery as unconfirmable after a cancellation race.
    async fn mark_unknown(
        &self,
        operation_id: &str,
        now_millis: i64,
        reason: &str,
    ) -> Result<(), StorageError>;

    /// Resolves an `Unknown` notice operation after external human verification.
    async fn submit_review(&self, review: NoticeReview) -> Result<(), StorageError>;

    /// Number of persisted `Unknown` operations.
    async fn unknown_count(&self) -> Result<u64, StorageError>;

    /// Lists Inbox intents newest first, strictly before `before` when a cursor is given.
    ///
    /// Only intents in the `inbox` state are user-visible Inbox facts; `limit` is clamped to
    /// [`INBOX_MAX_PAGE_SIZE`] by the adapter.
    async fn list_inbox(
        &self,
        before: Option<&InboxCursor>,
        limit: u32,
    ) -> Result<InboxPage, StorageError>;

    /// Applies a manual action to one Inbox intent inside a single `BEGIN IMMEDIATE` transaction.
    ///
    /// Enforcement point: `Ignore` raises the topic `dismiss_count` exactly once and writes no
    /// Operation; a repeated action on an already closed intent changes nothing. Returns
    /// `StorageError::NotFound` when the intent does not exist or is not an Inbox fact.
    async fn resolve_inbox_intent(
        &self,
        intent_id: &str,
        action: InboxAction,
        now_millis: i64,
    ) -> Result<InboxEntry, StorageError>;
}

/// Largest Inbox page an adapter may return.
pub const INBOX_MAX_PAGE_SIZE: u32 = 200;

/// Default Inbox page size when the caller sends no `limit`.
pub const INBOX_DEFAULT_PAGE_SIZE: u32 = 50;

/// Manual action on an Inbox entry (RFC 0246 section 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxAction {
    /// Closes the Intent without touching the topic.
    Close,
    /// Closes the Intent and raises the topic `dismiss_count`; no Operation is created.
    Ignore,
}

/// One Inbox intent as shown to the user; `headline` is already notice-sanitised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxEntry {
    /// Intent identifier.
    pub intent_id: String,
    /// Topic that produced the intent.
    pub topic_id: String,
    /// Configured urgency.
    pub urgency: Urgency,
    /// Notice-sanitised headline (RFC 0246 section 6).
    pub headline: String,
    /// Why the intent stayed in the Inbox.
    pub reason: String,
    /// `inbox` or `closed`.
    pub state: String,
    /// Creation time in epoch milliseconds.
    pub created_at_millis: i64,
}

/// Keyset cursor for the next Inbox page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxCursor {
    /// `created_at_millis` of the last returned entry.
    pub created_at_millis: i64,
    /// `intent_id` of the last returned entry.
    pub intent_id: String,
}

/// One Inbox page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxPage {
    /// Entries ordered by `created_at_millis` descending, then `intent_id` descending.
    pub entries: Vec<InboxEntry>,
    /// Cursor for the next page, absent when the Inbox is exhausted.
    pub next: Option<InboxCursor>,
}

/// One conditional quiet-gate write over a caller-read topic snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateWrite<'a> {
    /// Signal identity offered to the gate.
    pub input: &'a GateInput,
    /// Decision computed from `topic_before`.
    pub decision: &'a GateDecision,
    /// Canonical RFC 0246 signal identity.
    pub dedupe_key: &'a str,
    /// Injected decision timestamp.
    pub now_millis: i64,
    /// Topic snapshot the decision was computed from.
    pub topic_before: TopicState,
    /// Topic state to persist; compared against `topic_before` inside the transaction.
    pub topic_after: TopicState,
    /// Daily-quota guard evaluated inside the same transaction.
    pub quota: Option<QuotaGuard<'a>>,
}

/// Daily-quota guard evaluated inside the gate's write transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaGuard<'a> {
    /// Maximum normal deliveries in one local day.
    pub limit: u64,
    /// Fixed UTC offset in minutes used for the local-day window.
    pub utc_offset_minutes: i32,
    /// Deferred decision to persist when the in-transaction count already reached the limit.
    pub quota_fallback: &'a GateDecision,
}

/// Result of one conditional gate write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateApplyOutcome {
    /// The decision or its quota fallback was persisted exactly once.
    Applied(GateDecision),
    /// Another writer already persisted the same signal.
    Duplicate,
    /// The topic snapshot or quota basis was stale; nothing was written.
    Conflict,
}

/// One crash-safe in-flight notice delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeOperation {
    /// Delivery operation identifier.
    pub operation_id: String,
    /// Intent passed to the delivery adapter.
    pub intent_id: String,
}

/// Human review of an uncertain notice delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeReview {
    /// Unique review identifier supplied by the trusted boundary.
    pub review_id: String,
    /// Uncertain operation identifier.
    pub operation_id: String,
    /// Sanitized reviewer identity supplied by the trusted boundary.
    pub reviewer: String,
    /// Epoch milliseconds supplied by an injected clock.
    pub reviewed_at_millis: i64,
    /// Human conclusion; only a confirmed failure permits a later attempt.
    pub outcome: NoticeReviewOutcome,
    /// Evidence classification.
    pub evidence_type: NoticeEvidenceType,
    /// Controlled evidence reference, never raw external output.
    pub evidence_ref: String,
}

/// Human conclusion for an uncertain notice delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeReviewOutcome {
    /// Evidence proves the uncertain side effect succeeded.
    ConfirmedSuccess,
    /// Evidence proves the uncertain side effect failed.
    ConfirmedFailure,
    /// A human decided not to continue this notice; the Intent is closed and never claimed again.
    ManuallyClosed,
}

impl NoticeReviewOutcome {
    /// Stable database spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConfirmedSuccess => "ConfirmedSuccess",
            Self::ConfirmedFailure => "ConfirmedFailure",
            Self::ManuallyClosed => "ManuallyClosed",
        }
    }
}

/// Evidence class accepted for notice review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeEvidenceType {
    /// Read-only query against the external system.
    ReadOnlyExternalQuery,
    /// Query for the result of an explicitly idempotent side effect.
    IdempotentResultQuery,
    /// Human voucher bound to the notice operation.
    HumanVoucher,
}

impl NoticeEvidenceType {
    /// Stable database spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnlyExternalQuery => "ReadOnlyExternalQuery",
            Self::IdempotentResultQuery => "IdempotentResultQuery",
            Self::HumanVoucher => "HumanVoucher",
        }
    }
}
