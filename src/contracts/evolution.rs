// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 21 controlled-evolution contracts (RFC 0268, spec section 16 Phase 21).
//!
//! Every capability change is one [`EvolutionRequest`] with a tier fixed at creation and an
//! append-only audit ledger. A failure never changes the tier; only a human can, through a new
//! authorization reference recorded as a tier-change audit event.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::contracts::errors::StorageError;

/// Risk tier of a request, ordered `Skill < Tool < Core`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EvolutionTier {
    /// Skill file written inside the data directory.
    Skill,
    /// Tool directory validated offline in the Sandbox.
    Tool,
    /// Core change inside a Runtime-created Worktree with human approval.
    Core,
}

impl EvolutionTier {
    /// Stable database spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "Skill",
            Self::Tool => "Tool",
            Self::Core => "Core",
        }
    }

    /// Parses the stable database spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "Skill" => Some(Self::Skill),
            "Tool" => Some(Self::Tool),
            "Core" => Some(Self::Core),
            _ => None,
        }
    }
}

/// Lifecycle state of a request. `Applied` means approved and gated, never merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvolutionStatus {
    /// Created and waiting for its pipeline to start.
    Requested,
    /// Validation, write or gates are in progress.
    Validating,
    /// Waiting for a human decision; resource locks are released.
    AwaitingApproval,
    /// Finished successfully.
    Applied,
    /// Refused by validation, gates or a human.
    Rejected,
    /// A previous `Applied` result was rolled back.
    RolledBack,
    /// The outcome is uncertain and a human must inspect it.
    NeedsHumanCheck,
    /// The pipeline failed.
    Failed,
}

impl EvolutionStatus {
    /// Stable database spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "Requested",
            Self::Validating => "Validating",
            Self::AwaitingApproval => "AwaitingApproval",
            Self::Applied => "Applied",
            Self::Rejected => "Rejected",
            Self::RolledBack => "RolledBack",
            Self::NeedsHumanCheck => "NeedsHumanCheck",
            Self::Failed => "Failed",
        }
    }

    /// Parses the stable database spelling.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "Requested" => Self::Requested,
            "Validating" => Self::Validating,
            "AwaitingApproval" => Self::AwaitingApproval,
            "Applied" => Self::Applied,
            "Rejected" => Self::Rejected,
            "RolledBack" => Self::RolledBack,
            "NeedsHumanCheck" => Self::NeedsHumanCheck,
            "Failed" => Self::Failed,
            _ => return None,
        })
    }

    /// Whether the request has reached a terminal status (`Applied`, `Rejected`, `RolledBack`)
    /// from which its tier can no longer change.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Applied | Self::Rejected | Self::RolledBack)
    }
}

/// Identifier of one evolution request.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RequestId(String);

impl RequestId {
    /// Wraps a non-empty identifier.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The identifier as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Tier-specific target of a request; validated against the tier at creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvolutionTarget {
    /// Skill: one Skill file inside `skills_dir`.
    Skill {
        /// Skill slug matching `^[a-z0-9][a-z0-9-]{0,62}$`.
        slug: String,
        /// Path relative to `skills_dir`.
        relative_path: String,
        /// SHA-256 of the content to write.
        content_sha256: String,
    },
    /// Tool: a tool directory to validate offline.
    Tool {
        /// Directory to validate, relative to the data directory.
        directory: String,
        /// Entry point relative to the directory.
        entry_point: String,
    },
    /// Core: a patch touching only these paths.
    CorePatch {
        /// Repository-relative paths touched by the patch.
        paths: Vec<String>,
    },
}

impl EvolutionTarget {
    /// The tier this target belongs to.
    pub fn tier(&self) -> EvolutionTier {
        match self {
            Self::Skill { .. } => EvolutionTier::Skill,
            Self::Tool { .. } => EvolutionTier::Tool,
            Self::CorePatch { .. } => EvolutionTier::Core,
        }
    }

    /// Stable database spelling of the variant.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Skill { .. } => "Skill",
            Self::Tool { .. } => "Tool",
            Self::CorePatch { .. } => "CorePatch",
        }
    }
}

/// One capability change request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvolutionRequest {
    /// Request identifier.
    pub request_id: RequestId,
    /// Risk tier, fixed at creation.
    pub tier: EvolutionTier,
    /// Tier-specific payload.
    pub target: EvolutionTarget,
    /// Core only: the 40-hex commit every gate and approval is bound to.
    pub stable_commit: Option<String>,
    /// Non-empty reference of the authority that allowed this tier.
    pub authorization_ref: String,
    /// Creation time in epoch milliseconds.
    pub created_at_millis: i64,
}

impl EvolutionRequest {
    /// Checks the RFC 0268 section 1 creation rules and returns the first violated rule.
    ///
    /// Returns the non-sensitive reason so the caller can reject before anything is audited.
    pub fn creation_violation(&self) -> Option<&'static str> {
        if self.request_id.as_str().trim().is_empty() {
            return Some("request_id must not be empty");
        }
        if self.authorization_ref.trim().is_empty() {
            return Some("authorization_ref must not be empty");
        }
        if self.target.tier() != self.tier {
            return Some("target does not match the request tier");
        }
        match (&self.stable_commit, self.tier) {
            (None, EvolutionTier::Core) => Some("Core requests require stable_commit"),
            (Some(_), tier) if tier != EvolutionTier::Core => {
                Some("stable_commit is only allowed for Core requests")
            }
            (Some(commit), _) if !is_sha256_hex(commit) => {
                Some("stable_commit must be 40 hex characters")
            }
            _ => None,
        }
    }
}

/// Whether `value` is exactly 40 lowercase hexadecimal characters.
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Request plus its current status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvolutionRecord {
    /// The request as created, with the tier and authorization of the latest tier change.
    pub request: EvolutionRequest,
    /// Current status.
    pub status: EvolutionStatus,
    /// Epoch time of the last status change; the base of the Core retention window.
    pub updated_at_millis: i64,
}

/// Append-only audit event (RFC 0268 section 5).
///
/// Field values must be sanitized: no prompt, model output, credential or full path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvolutionAuditEvent {
    /// The request passed creation validation.
    RequestCreated {
        /// Tier fixed at creation.
        tier: EvolutionTier,
        /// Authority that allowed the tier.
        authorization_ref: String,
    },
    /// A human moved the request to a higher tier.
    TierEscalated {
        /// Previous tier.
        from: EvolutionTier,
        /// New tier.
        to: EvolutionTier,
        /// The new authorization reference.
        authorization_ref: String,
    },
    /// A human moved the request to a lower tier.
    TierDeescalated {
        /// Previous tier.
        from: EvolutionTier,
        /// New tier.
        to: EvolutionTier,
        /// The new authorization reference.
        authorization_ref: String,
    },
    /// A write, validation or gate started.
    ValidationStarted {
        /// Gate that started. Every pipeline records its own gate name (RFC 0268 v2
        /// section 5): `"skill_write"` for Skill, `"tool_sandbox"` for Tool and the cargo command
        /// for each Core gate.
        gate: Option<String>,
    },
    /// A write, validation or gate finished.
    ValidationFinished {
        /// Gate that finished; the same gate name the matching `ValidationStarted` recorded.
        gate: Option<String>,
        /// Whether the step passed.
        passed: bool,
        /// Sanitized detail, for example `"tampered"` on a Tool digest mismatch.
        detail: Option<String>,
    },
    /// The request waits for a human decision.
    AwaitingApproval {
        /// Identifier of the approval record.
        approval_id: String,
    },
    /// A human decided.
    HumanDecided {
        /// Whether the request was approved.
        granted: bool,
        /// Sanitized approver identity.
        approver: String,
        /// Commit the decision is bound to (`None` outside Core, whose approval names a commit).
        commit: Option<String>,
        /// Task the decision was given for (`None` outside Core). The pruned-approval
        /// recovery compares it with the binding that asks to resume.
        #[serde(default)]
        task_id: Option<String>,
        /// Attempt the decision was given for (`None` outside Core).
        #[serde(default)]
        attempt_id: Option<String>,
        /// Snapshot hash the approval was granted for (`None` outside Core and on rows
        /// written before it was persisted). The pruned-approval resume compares it with
        /// the Worktree instead of trusting the current state.
        #[serde(default)]
        snapshot_hash: Option<String>,
    },
    /// The request reached `Applied`.
    Applied {
        /// Content digest or commit the result is bound to.
        digest_or_commit: String,
    },
    /// A rollback completed.
    RolledBack {
        /// Commit rolled back to.
        commit: String,
    },
    /// The pipeline failed.
    Failed {
        /// Sanitized reason.
        reason: String,
    },
    /// The outcome is uncertain.
    NeedsHumanCheck {
        /// Sanitized reason.
        reason: String,
    },
}

impl EvolutionAuditEvent {
    /// Stable event name stored beside the payload.
    pub fn name(&self) -> &'static str {
        match self {
            Self::RequestCreated { .. } => "RequestCreated",
            Self::TierEscalated { .. } => "TierEscalated",
            Self::TierDeescalated { .. } => "TierDeescalated",
            Self::ValidationStarted { .. } => "ValidationStarted",
            Self::ValidationFinished { .. } => "ValidationFinished",
            Self::AwaitingApproval { .. } => "AwaitingApproval",
            Self::HumanDecided { .. } => "HumanDecided",
            Self::Applied { .. } => "Applied",
            Self::RolledBack { .. } => "RolledBack",
            Self::Failed { .. } => "Failed",
            Self::NeedsHumanCheck { .. } => "NeedsHumanCheck",
        }
    }
}

/// Durable append-only evolution ledger.
///
/// Every method writes inside one `BEGIN IMMEDIATE` transaction. The Port has no way to
/// update or delete an audit row; audit rows are never removed.
#[async_trait]
#[allow(clippy::too_many_arguments)]
pub trait EvolutionRepository: Send + Sync {
    /// Inserts the request with status `Requested` and its `RequestCreated` audit row.
    ///
    /// Enforcement point: a request with an [`EvolutionRequest::creation_violation`] returns
    /// `StorageError::PreconditionFailed` and writes nothing; an existing id returns
    /// `StorageError::Conflict`.
    async fn create(&self, request: EvolutionRequest) -> Result<(), StorageError>;

    /// Loads the request and its current status.
    async fn get(&self, request_id: &RequestId) -> Result<EvolutionRecord, StorageError>;

    /// Moves the request from `expected` to `next` and appends `event`, in one transaction.
    ///
    /// Enforcement point: the status update is conditional on the stored status, on the
    /// stored tier being `expected_tier` and on the stored target equaling `expected_target`
    /// (what the caller read and whose pipeline it runs; a tier change that went
    /// Skill -> Tool -> Skill leaves the tier equal but the target different). Any mismatch returns
    /// `StorageError::Conflict` and no audit row is written.
    async fn record_status(
        &self,
        request_id: &RequestId,
        expected: EvolutionStatus,
        expected_tier: EvolutionTier,
        expected_target: &EvolutionTarget,
        next: EvolutionStatus,
        event: EvolutionAuditEvent,
        at_millis: i64,
    ) -> Result<(), StorageError>;

    /// Changes the tier on human authority.
    ///
    /// Enforcement point: every rejection below returns `StorageError::PreconditionFailed` before
    /// anything is written; otherwise the tier, `stable_commit`, status and authorization are
    /// updated and one `TierEscalated` or `TierDeescalated` audit row is written in the same
    /// transaction. A stored status other than `expected_status` returns `StorageError::Conflict`
    /// with nothing written: the caller's read of the status is only a fast path.
    ///
    /// Failure semantics:
    ///
    /// - An empty or blank `authorization_ref` is rejected.
    /// - `next` equal to the stored tier is rejected.
    /// - A request in a terminal status (`Applied`, `Rejected`, `RolledBack`) cannot change tier.
    /// - `restart` moves the request to `Requested` and writes the
    ///   `ValidationStarted { gate: "core_escalation" }` restart marker beside the tier event,
    ///   so a crash between the two cannot leave a restart without its marker. The caller runs
    ///   the new tier's pipeline right away. Without `restart` the request moves to
    ///   `AwaitingApproval`, which is refused whenever Core is the source or the target
    ///   tier: only the Core pipeline creates the approval row that status waits for.
    /// - Escalation to Core requires a `stable_commit` of exactly 40 lowercase hex characters
    ///   (RFC 0268 section 1); it is stored on the row.
    /// - `target` must belong to `next`; it replaces the stored payload, because a request
    ///   promoted to Core has to carry the `CorePatch` its pipeline applies.
    /// - Any other tier must be called with `None`; the stored `stable_commit` is cleared, since
    /// only Core requests may carry one.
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
    ) -> Result<(), StorageError>;

    /// Lists the audit events of one request oldest first.
    async fn list_audit(
        &self,
        request_id: &RequestId,
    ) -> Result<Vec<EvolutionAuditEvent>, StorageError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn target(tier: EvolutionTier) -> EvolutionTarget {
        match tier {
            EvolutionTier::Skill => EvolutionTarget::Skill {
                slug: "demo".to_string(),
                relative_path: "SKILL.md".to_string(),
                content_sha256: "a".repeat(64),
            },
            EvolutionTier::Tool => EvolutionTarget::Tool {
                directory: "tools/demo".to_string(),
                entry_point: "run.py".to_string(),
            },
            EvolutionTier::Core => EvolutionTarget::CorePatch {
                paths: vec!["src/runtime/".to_string()],
            },
        }
    }

    fn request(
        tier: EvolutionTier,
        target_tier: EvolutionTier,
        stable_commit: Option<&str>,
    ) -> EvolutionRequest {
        EvolutionRequest {
            request_id: RequestId::new("request"),
            tier,
            target: target(target_tier),
            stable_commit: stable_commit.map(str::to_string),
            authorization_ref: "approval-1".to_string(),
            created_at_millis: 10,
        }
    }

    #[test]
    fn creation_violation_covers_every_branch() {
        let cases: Vec<(EvolutionRequest, Option<&'static str>)> = vec![
            (
                request(EvolutionTier::Skill, EvolutionTier::Skill, None),
                None,
            ),
            (
                request(EvolutionTier::Tool, EvolutionTier::Tool, None),
                None,
            ),
            (
                request(EvolutionTier::Core, EvolutionTier::Core, Some(COMMIT)),
                None,
            ),
            (
                EvolutionRequest {
                    request_id: RequestId::new("  "),
                    ..request(EvolutionTier::Skill, EvolutionTier::Skill, None)
                },
                Some("request_id must not be empty"),
            ),
            (
                EvolutionRequest {
                    authorization_ref: " \t".to_string(),
                    ..request(EvolutionTier::Skill, EvolutionTier::Skill, None)
                },
                Some("authorization_ref must not be empty"),
            ),
            (
                request(EvolutionTier::Skill, EvolutionTier::Core, None),
                Some("target does not match the request tier"),
            ),
            (
                request(EvolutionTier::Core, EvolutionTier::Skill, Some(COMMIT)),
                Some("target does not match the request tier"),
            ),
            (
                request(EvolutionTier::Core, EvolutionTier::Core, None),
                Some("Core requests require stable_commit"),
            ),
            (
                request(EvolutionTier::Skill, EvolutionTier::Skill, Some(COMMIT)),
                Some("stable_commit is only allowed for Core requests"),
            ),
            (
                request(EvolutionTier::Tool, EvolutionTier::Tool, Some(COMMIT)),
                Some("stable_commit is only allowed for Core requests"),
            ),
            (
                request(
                    EvolutionTier::Core,
                    EvolutionTier::Core,
                    Some("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"),
                ),
                Some("stable_commit must be 40 hex characters"),
            ),
            (
                request(
                    EvolutionTier::Core,
                    EvolutionTier::Core,
                    Some("0123456789ABCDEF0123456789ABCDEF01234567"),
                ),
                Some("stable_commit must be 40 hex characters"),
            ),
            (
                request(EvolutionTier::Core, EvolutionTier::Core, Some("abc")),
                Some("stable_commit must be 40 hex characters"),
            ),
        ];
        for (index, (candidate, expected)) in cases.into_iter().enumerate() {
            assert_eq!(candidate.creation_violation(), expected, "case {index}");
        }
    }
}
