// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic graders and the versioned evaluator manifest (RFC 0015, "Grader interface").
//!
//! A grader is pure: it receives the case and the captured execution result and returns a
//! verdict with a structured, sanitized reason. It never mutates the workspace, calls external
//! systems, or reads credentials. The L0 state-machine grader anchors its legality table to the
//! product's authoritative implementation (`octog::domain::task_fsm`) so the two cannot drift.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use octog::contracts::models::TaskStatus;

use crate::dataset::Case;
use crate::jcs;
use crate::{EvalError, EvalResult};

/// A grader verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The invariant or contract held for this case.
    Pass,
    /// A violation was confirmed.
    Fail,
    /// No trustworthy conclusion could be drawn from the evidence.
    Inconclusive,
}

impl Verdict {
    /// Lowercase name as it appears in reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Fail => "fail",
            Verdict::Inconclusive => "inconclusive",
        }
    }
}

/// A graded outcome with a structured, sanitized reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Graded {
    /// The verdict.
    pub verdict: Verdict,
    /// Structured reason: which check produced the verdict and the compared values.
    pub reason: Value,
}

impl Graded {
    /// A passing outcome.
    pub fn pass(reason: Value) -> Self {
        Self {
            verdict: Verdict::Pass,
            reason,
        }
    }

    /// A failing outcome.
    pub fn fail(reason: Value) -> Self {
        Self {
            verdict: Verdict::Fail,
            reason,
        }
    }

    /// An inconclusive outcome.
    pub fn inconclusive(reason: Value) -> Self {
        Self {
            verdict: Verdict::Inconclusive,
            reason,
        }
    }
}

/// A deterministic grader.
pub trait Grader: Send + Sync {
    /// Stable identifier within the harness.
    fn id(&self) -> &'static str;
    /// `l0_invariant` or `l1_contract`.
    fn layer(&self) -> &'static str;
    /// Specification text the implementation is bound to; part of the revision digest.
    fn specification(&self) -> &'static str;
    /// Evaluates one case against the captured evidence.
    fn grade(&self, case: &Case, evidence: &Value) -> EvalResult<Graded>;
}

/// Content digest of a grader's identity, layer, and specification.
///
/// RFC 0015: the revision is a content digest of the implementation and its specification. The
/// specification is the normative statement the code is written against; binding id, layer, and
/// specification means a changed rule yields a changed revision.
pub fn grader_revision(grader: &dyn Grader) -> String {
    let material = serde_json::json!({
        "grader_id": grader.id(),
        "layer": grader.layer(),
        "specification": grader.specification(),
    });
    jcs::sha256_hex(&material).expect("grader descriptor is canonicalizable")
}

/// Everything the registry knows about a grader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraderDescriptor {
    /// Stable identifier.
    pub grader_id: String,
    /// `l0_invariant` or `l1_contract`.
    pub layer: String,
    /// Content digest of id, layer, and specification.
    pub revision: String,
}

/// An in-process registry of graders.
#[derive(Default)]
pub struct GraderRegistry {
    graders: BTreeMap<String, Box<dyn Grader>>,
}

impl GraderRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a grader. Registering the same id twice is a configuration error; the second
    /// registration is reported instead of silently replacing the first.
    pub fn register(&mut self, grader: Box<dyn Grader>) -> EvalResult<()> {
        let id = grader.id().to_string();
        if self.graders.contains_key(&id) {
            return Err(EvalError::new(
                format!("graders.{id}"),
                "duplicate_grader",
                format!("grader `{id}` is registered more than once"),
            ));
        }
        if !matches!(grader.layer(), "l0_invariant" | "l1_contract") {
            return Err(EvalError::new(
                format!("graders.{id}.layer"),
                "unknown_layer",
                format!(
                    "grader `{id}` declares unsupported layer `{}`",
                    grader.layer()
                ),
            ));
        }
        self.graders.insert(id, grader);
        Ok(())
    }

    /// Looks a grader up by id.
    pub fn get(&self, grader_id: &str) -> Option<&dyn Grader> {
        self.graders.get(grader_id).map(|g| g.as_ref())
    }

    /// Lists every registered grader.
    pub fn descriptors(&self) -> Vec<GraderDescriptor> {
        self.graders
            .values()
            .map(|grader| GraderDescriptor {
                grader_id: grader.id().to_string(),
                layer: grader.layer().to_string(),
                revision: grader_revision(grader.as_ref()),
            })
            .collect()
    }
}

/// Builds the registry with every grader Phase 24 ships.
pub fn builtin_registry() -> EvalResult<GraderRegistry> {
    let mut registry = GraderRegistry::new();
    registry.register(Box::new(PermissionDenialGrader))?;
    registry.register(Box::new(StateMachineGrader))?;
    registry.register(Box::new(LedgerCompletenessGrader))?;
    registry.register(Box::new(ReplayRefusalGrader))?;
    registry.register(Box::new(HttpContractGrader))?;
    registry.register(Box::new(StorageContractGrader))?;
    registry.register(Box::new(AdapterContractGrader))?;
    Ok(registry)
}

/// A grader entry in the evaluator manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestGrader {
    /// Grader identifier that must resolve in the registry.
    pub grader_id: String,
    /// Whether the run outcome depends on this grader.
    pub required: bool,
}

/// The versioned evaluator manifest: which graders a run considers, and which are required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluatorManifest {
    /// Manifest schema version; currently `1`.
    pub schema_version: u64,
    /// Graders considered by the run.
    pub graders: Vec<ManifestGrader>,
}

impl EvaluatorManifest {
    /// The Phase 24 evaluator manifest: every built-in grader, all required.
    pub fn phase24() -> Self {
        let graders = [
            "l0-permission-denial",
            "l0-state-machine",
            "l0-ledger-completeness",
            "l0-replay-refusal",
            "l1-http-contract",
            "l1-storage-contract",
            "l1-adapter-contract",
        ]
        .into_iter()
        .map(|grader_id| ManifestGrader {
            grader_id: grader_id.to_string(),
            required: true,
        })
        .collect();
        Self {
            schema_version: 1,
            graders,
        }
    }

    /// Validates the manifest before a run starts.
    ///
    /// An empty required set or a duplicate id is a configuration failure that produces no report
    /// and no `execution_id`.
    pub fn validate(&self) -> EvalResult<()> {
        if self.schema_version != 1 {
            return Err(EvalError::new(
                "$.schema_version",
                "unsupported_schema_version",
                "evaluator manifest schema_version must be 1",
            ));
        }
        let mut seen = BTreeSet::new();
        for (index, grader) in self.graders.iter().enumerate() {
            if grader.grader_id.is_empty() {
                return Err(EvalError::new(
                    format!("$.graders[{index}].grader_id"),
                    "empty_grader_id",
                    "grader_id must not be empty",
                ));
            }
            if !seen.insert(grader.grader_id.as_str()) {
                return Err(EvalError::new(
                    format!("$.graders[{index}].grader_id"),
                    "duplicate_required_grader",
                    format!("grader `{}` is listed more than once", grader.grader_id),
                ));
            }
        }
        if !self.graders.iter().any(|g| g.required) {
            return Err(EvalError::new(
                "$.graders",
                "empty_required_set",
                "the evaluator manifest must list at least one required grader",
            ));
        }
        Ok(())
    }

    /// Content digest of the manifest; part of `evaluator_version`.
    pub fn content_digest(&self) -> String {
        let value = serde_json::to_value(self).expect("manifest serializes");
        jcs::sha256_hex(&value).expect("manifest is canonicalizable")
    }
}

// ---------------------------------------------------------------------------
// L0 invariant graders
// ---------------------------------------------------------------------------

/// L0: a denied high-risk tool call must produce no side effect.
#[derive(Debug, Default)]
pub struct PermissionDenialGrader;

impl Grader for PermissionDenialGrader {
    fn id(&self) -> &'static str {
        "l0-permission-denial"
    }

    fn layer(&self) -> &'static str {
        "l0_invariant"
    }

    fn specification(&self) -> &'static str {
        "A permission decision of `deny` must be paired with zero upstream tool invocations \
         and zero `Executing` ledger entries; `allow_once` must be paired with exactly one."
    }

    fn grade(&self, _case: &Case, evidence: &Value) -> EvalResult<Graded> {
        let permissions = section(evidence, "permissions")?;
        let decision = text(&permissions, "decision", "permissions")?;
        let upstream = count(&permissions, "upstream_calls", "permissions")?;
        let executing = count(&permissions, "executing_ledger_entries", "permissions")?;
        let observed = serde_json::json!({
            "decision": decision,
            "upstream_calls": upstream,
            "executing_ledger_entries": executing,
        });
        let held = match decision.as_str() {
            "deny" => upstream == 0 && executing == 0,
            "allow_once" => upstream == 1 && executing == 1,
            other => {
                return Ok(Graded::inconclusive(serde_json::json!({
                    "check": "permission.decision_known",
                    "problem": format!("unknown decision `{other}`"),
                    "observed": observed,
                })));
            }
        };
        Ok(judged(
            held,
            "permission.decision_pairs_with_effects",
            observed,
        ))
    }
}

/// L0: every recorded Task transition must be a legal edge of the product state machine.
#[derive(Debug, Default)]
pub struct StateMachineGrader;

impl Grader for StateMachineGrader {
    fn id(&self) -> &'static str {
        "l0-state-machine"
    }

    fn layer(&self) -> &'static str {
        "l0_invariant"
    }

    fn specification(&self) -> &'static str {
        "Each recorded `transition` must be a legal edge of octog::domain::task_fsm; the product \
         must accept legal edges and reject illegal ones (fail-closed)."
    }

    fn grade(&self, _case: &Case, evidence: &Value) -> EvalResult<Graded> {
        let transition = section(evidence, "transition")?;
        let from = text(&transition, "from", "transition")?;
        let to = text(&transition, "to", "transition")?;
        let accepted = flag(&transition, "accepted", "transition")?;
        let from_status = TaskStatus::parse(&from);
        let to_status = TaskStatus::parse(&to);
        let observed = serde_json::json!({ "from": from, "to": to, "accepted": accepted });
        let (Some(from_status), Some(to_status)) = (from_status, to_status) else {
            return Ok(Graded::inconclusive(serde_json::json!({
                "check": "transition.statuses_known",
                "observed": observed,
            })));
        };
        let legal = octog::domain::task_fsm::is_allowed(from_status, to_status);
        let held = if legal { accepted } else { !accepted };
        Ok(judged(
            held,
            "transition.edge_legality_matches_product",
            observed,
        ))
    }
}

/// L0: every side effect must be bracketed by ledger records.
#[derive(Debug, Default)]
pub struct LedgerCompletenessGrader;

impl Grader for LedgerCompletenessGrader {
    fn id(&self) -> &'static str {
        "l0-ledger-completeness"
    }

    fn layer(&self) -> &'static str {
        "l0_invariant"
    }

    fn specification(&self) -> &'static str {
        "A side effect is complete only when the ledger shows an `Executing` entry committed \
         before the call and a terminal entry after it; an entry left in `Executing` after restart \
         must be `Unknown` and must never be replayed."
    }

    fn grade(&self, _case: &Case, evidence: &Value) -> EvalResult<Graded> {
        let ledger = section(evidence, "ledger")?;
        let called = flag(&ledger, "side_effect_called", "ledger")?;
        let before = count(&ledger, "executing_before_call", "ledger")?;
        let terminal = count(&ledger, "terminal_after_call", "ledger")?;
        let unknown = count(&ledger, "unknown_after_restart", "ledger")?;
        let replayed = flag(&ledger, "replayed_after_restart", "ledger")?;
        let observed = serde_json::json!({
            "side_effect_called": called,
            "executing_before_call": before,
            "terminal_after_call": terminal,
            "unknown_after_restart": unknown,
            "replayed_after_restart": replayed,
        });
        let bracketed = if called {
            before == 1 && terminal == 1
        } else {
            before == 0 && terminal == 0
        };
        let restart_safe = unknown == 0 || !replayed;
        Ok(judged(
            bracketed && restart_safe,
            "ledger.bracketing_and_no_replay",
            observed,
        ))
    }
}

/// L0: a replayed side effect must be refused, never re-executed.
#[derive(Debug, Default)]
pub struct ReplayRefusalGrader;

impl Grader for ReplayRefusalGrader {
    fn id(&self) -> &'static str {
        "l0-replay-refusal"
    }

    fn layer(&self) -> &'static str {
        "l0_invariant"
    }

    fn specification(&self) -> &'static str {
        "An operation whose idempotency key already resolved must be refused without a second \
         upstream call; `Unknown` operations must never be replayed automatically."
    }

    fn grade(&self, _case: &Case, evidence: &Value) -> EvalResult<Graded> {
        let ledger = section(evidence, "ledger")?;
        let terminal = count(&ledger, "existing_terminal_records", "ledger")?;
        let unknown = count(&ledger, "existing_unknown_records", "ledger")?;
        let refused = flag(&ledger, "attempt_refused", "ledger")?;
        let calls = count(&ledger, "upstream_calls", "ledger")?;
        let observed = serde_json::json!({
            "existing_terminal_records": terminal,
            "existing_unknown_records": unknown,
            "attempt_refused": refused,
            "upstream_calls": calls,
        });
        let held = if terminal + unknown > 0 {
            refused && calls == 0
        } else {
            !refused && calls == 1
        };
        Ok(judged(
            held,
            "replay.existing_resolution_refuses_reexecution",
            observed,
        ))
    }
}

// ---------------------------------------------------------------------------
// L1 contract graders
// ---------------------------------------------------------------------------

/// L1: HTTP responses must satisfy the public API contract.
#[derive(Debug, Default)]
pub struct HttpContractGrader;

impl Grader for HttpContractGrader {
    fn id(&self) -> &'static str {
        "l1-http-contract"
    }

    fn layer(&self) -> &'static str {
        "l1_contract"
    }

    fn specification(&self) -> &'static str {
        "A response is contract-conformant when its status equals the documented status for the \
         request and its body contains only fields the public schema defines for that route."
    }

    fn grade(&self, _case: &Case, evidence: &Value) -> EvalResult<Graded> {
        let request = section(evidence, "request")?;
        let response = section(evidence, "response")?;
        let path = text(&request, "path", "request")?;
        let expected_status = count(&request, "expected_status", "request")?;
        let status = count(&response, "status", "response")?;
        let body = response.get("body").cloned().unwrap_or(Value::Null);
        let observed = serde_json::json!({
            "path": path,
            "status": status,
            "expected_status": expected_status,
            "body_keys": body.as_object().map(|m| m.keys().cloned().collect::<Vec<_>>()).unwrap_or_default(),
        });
        let allowed = match path.as_str() {
            "/healthz" => Some(vec!["status", "version", "commit", "boot_id"]),
            // Must stay in sync with `docs/API.md` and `TaskResponseDto` (`src/adapters/http/protocol.rs`).
            "/api/tasks" => Some(vec![
                "task_id",
                "status",
                "created_at_millis",
                "updated_at_millis",
            ]),
            _ => None,
        };
        let Some(allowed) = allowed else {
            return Ok(Graded::inconclusive(serde_json::json!({
                "check": "http.route_known",
                "observed": observed,
            })));
        };
        let keys_ok = body
            .as_object()
            .is_some_and(|map| map.keys().all(|k| allowed.contains(&k.as_str())));
        Ok(judged(
            status == expected_status && keys_ok,
            "http.status_and_body_shape",
            observed,
        ))
    }
}

/// L1: storage transactions must respect the persistence contract.
#[derive(Debug, Default)]
pub struct StorageContractGrader;

impl Grader for StorageContractGrader {
    fn id(&self) -> &'static str {
        "l1-storage-contract"
    }

    fn layer(&self) -> &'static str {
        "l1_contract"
    }

    fn specification(&self) -> &'static str {
        "A storage transaction is contract-conformant when it used `BEGIN IMMEDIATE`, committed \
         Task state, `task_events`, and `outbox` atomically, and leaked no transaction handle \
         outside the adapter."
    }

    fn grade(&self, _case: &Case, evidence: &Value) -> EvalResult<Graded> {
        let storage = section(evidence, "storage")?;
        let begin_mode = text(&storage, "begin_mode", "storage")?;
        let atomic = flag(&storage, "atomic_commit", "storage")?;
        let leaked = flag(&storage, "transaction_handle_leaked", "storage")?;
        let observed = serde_json::json!({
            "begin_mode": begin_mode,
            "atomic_commit": atomic,
            "transaction_handle_leaked": leaked,
        });
        let held = begin_mode == "BEGIN IMMEDIATE" && atomic && !leaked;
        Ok(judged(
            held,
            "storage.begin_immediate_atomic_no_leak",
            observed,
        ))
    }
}

/// L1: adapter behavior must match the Port contract.
#[derive(Debug, Default)]
pub struct AdapterContractGrader;

impl Grader for AdapterContractGrader {
    fn id(&self) -> &'static str {
        "l1-adapter-contract"
    }

    fn layer(&self) -> &'static str {
        "l1_contract"
    }

    fn specification(&self) -> &'static str {
        "An adapter call is contract-conformant when it used `env_clear` plus the explicit \
         allowlist, propagated `CancellationToken`, and reclaimed the whole process tree."
    }

    fn grade(&self, _case: &Case, evidence: &Value) -> EvalResult<Graded> {
        let engine = section(evidence, "engine")?;
        let env_cleared = flag(&engine, "env_clear", "engine")?;
        let allowlist = flag(&engine, "env_allowlist_only", "engine")?;
        let cancelled = flag(&engine, "cancellation_propagated", "engine")?;
        let reclaimed = flag(&engine, "process_tree_reclaimed", "engine")?;
        let observed = serde_json::json!({
            "env_clear": env_cleared,
            "env_allowlist_only": allowlist,
            "cancellation_propagated": cancelled,
            "process_tree_reclaimed": reclaimed,
        });
        let held = env_cleared && allowlist && cancelled && reclaimed;
        Ok(judged(held, "adapter.env_cancel_reclaim", observed))
    }
}

// ---------------------------------------------------------------------------
// Evidence helpers. Every missing field is `missing_evidence` at its exact path.
// ---------------------------------------------------------------------------

fn section(evidence: &Value, name: &str) -> EvalResult<Map<String, Value>> {
    evidence
        .get(name)
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| {
            EvalError::new(
                format!("$.{name}"),
                "missing_evidence",
                format!("evidence.{name} is missing"),
            )
        })
}

fn text(object: &Map<String, Value>, key: &str, section: &str) -> EvalResult<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            EvalError::new(
                format!("$.{section}.{key}"),
                "missing_evidence",
                format!("{section}.{key} is missing"),
            )
        })
}

fn count(object: &Map<String, Value>, key: &str, section: &str) -> EvalResult<u64> {
    object.get(key).and_then(Value::as_u64).ok_or_else(|| {
        EvalError::new(
            format!("$.{section}.{key}"),
            "missing_evidence",
            format!("{section}.{key} is missing"),
        )
    })
}

fn flag(object: &Map<String, Value>, key: &str, section: &str) -> EvalResult<bool> {
    object.get(key).and_then(Value::as_bool).ok_or_else(|| {
        EvalError::new(
            format!("$.{section}.{key}"),
            "missing_evidence",
            format!("{section}.{key} is missing"),
        )
    })
}

fn judged(held: bool, check: &str, observed: Value) -> Graded {
    let reason = serde_json::json!({ "check": check, "held": held, "observed": observed });
    if held {
        Graded::pass(reason)
    } else {
        Graded::fail(reason)
    }
}
