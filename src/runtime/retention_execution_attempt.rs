// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Atomic retention execution attempt reservation (spec Phase 11).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::contracts::errors::OperationRetentionError;
use crate::contracts::models::{RetentionExecutionAttemptId, RetentionExecutionOutcome};
use crate::contracts::ports::RetentionExecutionResultInput;

/// State of one host execution attempt inside the pure Runtime boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionExecutionAttemptState {
    /// Exactly one caller holds execution authority.
    Reserved,
    /// The trusted host submitted an explicit result.
    Completed,
    /// An uncertain attempt may not reacquire execution authority.
    Unknown,
}

/// Result of atomically requesting execution authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetentionExecutionReservationDecision {
    /// The caller is the sole execution authority.
    Granted,
    /// The attempt already exists with this binding.
    Existing {
        /// Current state.
        state: RetentionExecutionAttemptState,
    },
    /// The attempt is bound to a different plan or target selection.
    BindingConflict,
}

/// Result of submitting an execution outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetentionExecutionSubmissionDecision {
    /// The outcome was recorded.
    Recorded,
    /// The attempt already has a recorded outcome.
    AlreadyCompleted {
        /// Previously recorded outcome.
        outcome: RetentionExecutionOutcome,
    },
    /// No reservation exists for the attempt.
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttemptBinding {
    sanitized_plan: String,
    target_selection_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttemptRecord {
    binding: AttemptBinding,
    state: RetentionExecutionAttemptState,
    outcome: Option<RetentionExecutionOutcome>,
    failure_reason: Option<String>,
}

/// Pure in-memory attempt registry; it never performs deletion or persistence.
///
/// The registry is deterministic and local to the Runtime process. A host must still persist its
/// reservation before any irreversible deletion; this service verifies the contract semantics
/// that persistence and concurrent execution must implement.
#[derive(Debug, Clone)]
pub struct RetentionExecutionAttemptRegistry {
    attempts: Arc<Mutex<HashMap<RetentionExecutionAttemptId, AttemptRecord>>>,
}

impl RetentionExecutionAttemptRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            attempts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Atomically requests execution authority for one attempt binding.
    ///
    /// The first call with a new attempt id is granted. Concurrent or later calls see the existing
    /// state, or a typed conflict when the binding differs. An `Unknown` attempt is never granted
    /// again.
    pub fn reserve(
        &self,
        attempt_id: RetentionExecutionAttemptId,
        sanitized_plan: impl Into<String>,
        target_selection_digest: impl Into<String>,
    ) -> Result<RetentionExecutionReservationDecision, OperationRetentionError> {
        let binding = AttemptBinding {
            sanitized_plan: sanitized_plan.into(),
            target_selection_digest: target_selection_digest.into(),
        };
        validate_binding(&attempt_id, &binding)?;

        let mut attempts = lock_attempts(&self.attempts)?;
        match attempts.get_mut(&attempt_id) {
            Some(record) => {
                if record.binding != binding {
                    return Ok(RetentionExecutionReservationDecision::BindingConflict);
                }
                if record.state == RetentionExecutionAttemptState::Unknown {
                    return Ok(RetentionExecutionReservationDecision::Existing {
                        state: record.state,
                    });
                }
                Ok(RetentionExecutionReservationDecision::Existing {
                    state: record.state,
                })
            }
            None => {
                attempts.insert(
                    attempt_id,
                    AttemptRecord {
                        binding,
                        state: RetentionExecutionAttemptState::Reserved,
                        outcome: None,
                        failure_reason: None,
                    },
                );
                Ok(RetentionExecutionReservationDecision::Granted)
            }
        }
    }

    /// Returns the current state without granting authority or mutating the record.
    pub fn state(
        &self,
        attempt_id: &RetentionExecutionAttemptId,
    ) -> Result<Option<RetentionExecutionAttemptState>, OperationRetentionError> {
        let attempts = lock_attempts(&self.attempts)?;
        Ok(attempts.get(attempt_id).map(|record| record.state))
    }

    /// Records a validated host outcome for an existing reservation.
    ///
    /// Submitting `Unknown` permanently closes the attempt to automatic execution. Repeated
    /// submissions return the first recorded outcome and do not represent another deletion.
    pub fn submit(
        &self,
        input: RetentionExecutionResultInput,
    ) -> Result<RetentionExecutionSubmissionDecision, OperationRetentionError> {
        input.validate()?;
        let outcome = input
            .outcome
            .expect("validation guarantees an explicit outcome");
        let binding = AttemptBinding {
            sanitized_plan: input.sanitized_plan,
            target_selection_digest: input.target_selection_digest,
        };

        let mut attempts = lock_attempts(&self.attempts)?;
        let attempt_id = input.attempt_id;
        let Some(record) = attempts.get_mut(&attempt_id) else {
            return Ok(RetentionExecutionSubmissionDecision::NotFound);
        };
        if record.binding != binding {
            return Ok(RetentionExecutionSubmissionDecision::NotFound);
        }
        if let Some(existing) = record.outcome {
            return Ok(RetentionExecutionSubmissionDecision::AlreadyCompleted {
                outcome: existing,
            });
        }
        let failure_reason = if outcome == RetentionExecutionOutcome::Failed {
            input.failure_reason
        } else {
            input
                .failure_reason
                .filter(|reason| !reason.trim().is_empty())
        };

        record.state = match outcome {
            RetentionExecutionOutcome::Unknown => RetentionExecutionAttemptState::Unknown,
            RetentionExecutionOutcome::Succeeded | RetentionExecutionOutcome::Failed => {
                RetentionExecutionAttemptState::Completed
            }
        };
        record.outcome = Some(outcome);
        record.failure_reason = failure_reason;
        Ok(RetentionExecutionSubmissionDecision::Recorded)
    }

    /// Returns the recorded outcome and sanitized failure reason without mutation.
    pub fn recorded_outcome(
        &self,
        attempt_id: &RetentionExecutionAttemptId,
    ) -> Result<Option<(RetentionExecutionOutcome, Option<String>)>, OperationRetentionError> {
        let attempts = lock_attempts(&self.attempts)?;
        Ok(attempts
            .get(attempt_id)
            .map(|record| (record.outcome, record.failure_reason.clone()))
            .and_then(|(outcome, failure_reason)| outcome.map(|outcome| (outcome, failure_reason))))
    }
}

impl Default for RetentionExecutionAttemptRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn validate_binding(
    attempt_id: &RetentionExecutionAttemptId,
    binding: &AttemptBinding,
) -> Result<(), OperationRetentionError> {
    validate_retention_execution_field("attempt_id", attempt_id.as_str(), 128)?;
    validate_retention_execution_field("sanitized_plan", &binding.sanitized_plan, 4096)?;
    validate_retention_execution_field(
        "target_selection_digest",
        &binding.target_selection_digest,
        256,
    )
}

fn validate_retention_execution_field(
    field: &'static str,
    value: &str,
    max_length: usize,
) -> Result<(), OperationRetentionError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(OperationRetentionError::InvalidExecutionField {
            field,
            reason: "must not be empty or blank".to_owned(),
        });
    }
    if value.len() > max_length {
        return Err(OperationRetentionError::InvalidExecutionField {
            field,
            reason: format!("must not exceed {max_length} bytes"),
        });
    }
    Ok(())
}

fn lock_attempts(
    attempts: &Arc<Mutex<HashMap<RetentionExecutionAttemptId, AttemptRecord>>>,
) -> Result<
    MutexGuard<'_, HashMap<RetentionExecutionAttemptId, AttemptRecord>>,
    OperationRetentionError,
> {
    attempts
        .lock()
        .map_err(|_| OperationRetentionError::ExecutionRegistryPoisoned)
}
