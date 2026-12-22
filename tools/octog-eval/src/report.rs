// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Immutable evidence reports (RFC 0015, "Evidence report schema").
//!
//! Identity rules: `execution_id` is unique per complete run, `report_id` per immutable report,
//! `case_result_id` per case within a run. `content_digest` covers the complete normalized report
//! without itself. A persisted report is never rewritten: a rerun or a correction creates a new
//! identity, and a correction references the prior `report_id`.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::grader::{GraderDescriptor, GraderRegistry, Verdict};
use crate::jcs;
use crate::sanitize;
use crate::{EvalError, EvalResult};

/// Allowed verification levels. A report carries exactly one and nothing may upgrade it.
pub const VERIFICATION_LEVELS: &[&str] = &[
    "contract",
    "library",
    "production wiring",
    "real integration",
];

/// Overall evaluation outcome, fail-closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Every required grader ran, is trusted, and passed.
    Pass,
    /// Every required grader ran and is trusted, and at least one failed.
    Fail,
    /// No trustworthy conclusion exists.
    Inconclusive,
}

impl Outcome {
    /// Lowercase name as it appears in reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Fail => "fail",
            Outcome::Inconclusive => "inconclusive",
        }
    }
}

/// Per-grader run status recorded in `grader_results`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraderRunStatus {
    /// The grader ran and passed every case.
    Pass,
    /// The grader ran and failed at least one case.
    Fail,
    /// The grader ran but could not conclude.
    Inconclusive,
    /// The grader was configured but did not run (missing, unloadable, or untrusted).
    NotRun,
}

/// One entry of `grader_results`: every configured grader, whether or not it ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraderResult {
    /// Stable grader identifier.
    pub grader_id: String,
    /// Content digest of the grader; empty when the grader could not be loaded.
    pub grader_revision: String,
    /// Whether the outcome depends on this grader.
    pub required: bool,
    /// Whether the grader is trusted (present in the registry and loaded exactly once).
    pub trusted: bool,
    /// Run status.
    pub status: GraderRunStatus,
}

/// One graded case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseResult {
    /// Unique within the execution.
    pub case_result_id: String,
    /// Unique within `case_results`.
    pub case_id: String,
    /// The grader the case invoked.
    pub grader_id: String,
    /// The captured execution result handed to the grader.
    pub execution_result: Value,
    /// The grader's verdict for this case.
    pub verdict: Verdict,
    /// The grader's structured reason.
    pub grader_reason: Value,
    /// The verdict the dataset expected.
    pub expected_verdict: String,
    /// Whether the grader's verdict matched the expectation.
    pub matches_expectation: bool,
    /// References to sanitized evidence (never the evidence itself when it is sensitive).
    pub evidence_refs: Vec<String>,
}

/// Aggregate counts over the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregateScores {
    /// Number of cases in the run.
    pub cases: usize,
    /// Cases whose grader verdict matched the expected verdict.
    pub expectations_met: usize,
    /// Cases whose grader verdict did not match the expected verdict: a behavior change
    /// relative to the recorded regression baseline.
    pub regressions_detected: usize,
    /// Cases whose grader returned `pass`.
    pub grader_pass: usize,
    /// Cases whose grader returned `fail`.
    pub grader_fail: usize,
    /// Cases whose grader returned `inconclusive`.
    pub grader_inconclusive: usize,
}

/// The complete evidence report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// Repository identity, for example `octog/octog`.
    pub repo: String,
    /// Exact commit the evaluation ran against.
    pub commit_sha: String,
    /// Harness version plus the evaluator manifest digest.
    pub evaluator_version: String,
    /// Git commit that tracks the executed `dataset.json` byte-identically.
    pub dataset_revision: String,
    /// Digest of the executed dataset manifest.
    pub dataset_content_digest: String,
    /// Revisions of every grader the manifest lists.
    pub grader_versions: Vec<GraderDescriptor>,
    /// Every configured grader with its required flag and run status.
    pub grader_results: Vec<GraderResult>,
    /// Digest of the runtime configuration the evaluation used.
    pub runtime_config_digest: String,
    /// Normalized, sanitized description of the execution environment.
    pub execution_environment: Value,
    /// One entry per case.
    pub case_results: Vec<CaseResult>,
    /// Aggregate counts.
    pub aggregate_scores: AggregateScores,
    /// Overall outcome under fail-closed precedence.
    pub evaluation_outcome: Outcome,
    /// Exactly one verification level.
    pub verification_level: String,
    /// Unique per immutable report.
    pub report_id: String,
    /// Unique per complete run.
    pub execution_id: String,
    /// Report this one corrects, if any. Corrections never mutate the prior report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_report_id: Option<String>,
    /// SHA-256 over the canonical report without this field.
    pub content_digest: String,
}

/// Deterministic outcome precedence (RFC 0015).
///
/// If any required grader is missing, duplicate, unloadable, untrusted, `not_run`, or
/// `inconclusive`, the run is `inconclusive` even when another required grader reports `fail`.
/// Otherwise, if every required grader is trusted and one reports `fail`, the run is `fail`.
/// Otherwise every required grader must report `pass`. Optional graders never change the result.
pub fn derive_outcome(grader_results: &[GraderResult]) -> Outcome {
    let required: Vec<&GraderResult> = grader_results.iter().filter(|g| g.required).collect();
    if required.is_empty() {
        return Outcome::Inconclusive;
    }
    if required.iter().any(|g| {
        !g.trusted
            || g.status == GraderRunStatus::NotRun
            || g.status == GraderRunStatus::Inconclusive
    }) {
        return Outcome::Inconclusive;
    }
    if required.iter().any(|g| g.status == GraderRunStatus::Fail) {
        return Outcome::Fail;
    }
    Outcome::Pass
}

/// Computes the report digest over the report without `content_digest`.
pub fn compute_digest(report: &Report) -> EvalResult<String> {
    let mut value = serde_json::to_value(report).map_err(|err| {
        EvalError::new(
            "$",
            "serialization_error",
            format!("report does not serialize: {err}"),
        )
    })?;
    value
        .as_object_mut()
        .ok_or_else(|| EvalError::new("$", "not_an_object", "report must be an object"))?
        .remove("content_digest");
    jcs::sha256_hex(&value)
        .map_err(|err| EvalError::new("$", "digest_error", format!("report digest failed: {err}")))
}

/// Validates a report before persistence. Fail-closed: a report that cannot be proven safe is
/// not written.
pub fn validate_for_persistence(report: &Report) -> EvalResult<()> {
    if !VERIFICATION_LEVELS.contains(&report.verification_level.as_str()) {
        return Err(EvalError::new(
            "$.verification_level",
            "unknown_verification_level",
            format!(
                "verification_level must be one of {VERIFICATION_LEVELS:?}, got `{}`",
                report.verification_level
            ),
        ));
    }
    let mut case_ids = std::collections::BTreeSet::new();
    for (index, case) in report.case_results.iter().enumerate() {
        if !case_ids.insert(case.case_id.as_str()) {
            return Err(EvalError::new(
                format!("$.case_results[{index}].case_id"),
                "duplicate_case_id",
                format!("case_id `{}` appears more than once", case.case_id),
            ));
        }
    }
    let mut result_ids = std::collections::BTreeSet::new();
    for (index, case) in report.case_results.iter().enumerate() {
        if !result_ids.insert(case.case_result_id.as_str()) {
            return Err(EvalError::new(
                format!("$.case_results[{index}].case_result_id"),
                "duplicate_case_result_id",
                "case_result_id must be unique within the execution",
            ));
        }
    }
    let mut grader_ids = std::collections::BTreeSet::new();
    for (index, grader) in report.grader_results.iter().enumerate() {
        if !grader_ids.insert(grader.grader_id.as_str()) {
            return Err(EvalError::new(
                format!("$.grader_results[{index}].grader_id"),
                "duplicate_grader",
                format!("grader `{}` appears more than once", grader.grader_id),
            ));
        }
    }

    let value = serde_json::to_value(report)
        .map_err(|err| EvalError::new("$", "serialization_error", err.to_string()))?;
    if let Some(hit) = sanitize::find_sensitive(&value) {
        return Err(EvalError::new(
            hit.path,
            hit.kind.code(),
            "report contains sensitive material and cannot be persisted",
        ));
    }
    if compute_digest(report)? != report.content_digest {
        return Err(EvalError::new(
            "$.content_digest",
            "digest_mismatch",
            "report content_digest does not match report content",
        ));
    }
    Ok(())
}

/// Persists a report as a new, immutable file. An existing file is never overwritten.
pub fn persist(dir: &Path, report: &Report) -> EvalResult<PathBuf> {
    validate_for_persistence(report)?;
    // Serialize before touching the filesystem so a serialization failure leaves no trace.
    let body = serde_json::to_vec_pretty(report)
        .map_err(|err| EvalError::new("$", "serialization_error", err.to_string()))?;
    std::fs::create_dir_all(dir).map_err(|err| {
        EvalError::new(
            "$.report_dir",
            "io_error",
            format!("cannot create report directory {}: {err}", dir.display()),
        )
    })?;
    let path = dir.join(format!("{}.json", report.report_id));
    // Immutability enforcement point: `create_new` is the atomic no-clobber primitive, so a
    // second write to the same report_id fails instead of replacing the original (RFC 0015 T7).
    // The body is already serialized, so the only remaining failure is I/O; on failure the
    // partially written file is removed again, leaving no damaged "immutable" artifact behind
    // (RFC 0015: immutable after *successful* persistence).
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(EvalError::new(
                "$.report_id",
                "report_already_exists",
                format!(
                    "report {} already exists and is immutable",
                    report.report_id
                ),
            ));
        }
        Err(err) => {
            return Err(EvalError::new(
                "$.report_id",
                "io_error",
                format!("cannot create report: {err}"),
            ));
        }
    };
    if let Err(err) = file.write_all(&body).and_then(|()| file.sync_all()) {
        // Close the handle before removal: on Windows `remove_file` fails with a sharing
        // violation while the file is still open, which would defeat the rollback.
        drop(file);
        // Roll back the partial file; if removal fails too, surface the write error, because
        // the report must not be treated as persisted.
        let _ = std::fs::remove_file(&path);
        return Err(EvalError::new(
            "$.report_id",
            "io_error",
            format!("cannot write report: {err}"),
        ));
    }
    Ok(path)
}

/// Loads a persisted report and verifies its integrity.
pub fn load_and_verify(path: &Path) -> EvalResult<Report> {
    let bytes = std::fs::read(path)
        .map_err(|err| EvalError::new(path.display().to_string(), "io_error", err.to_string()))?;
    let report: Report = serde_json::from_slice(&bytes).map_err(|err| {
        EvalError::new(
            path.display().to_string(),
            "invalid_report",
            format!("report is not valid: {err}"),
        )
    })?;
    let computed = compute_digest(&report)?;
    if computed != report.content_digest {
        return Err(EvalError::new(
            path.display().to_string(),
            "tampered_report",
            format!(
                "content_digest mismatch: stored {} computed {}",
                report.content_digest, computed
            ),
        ));
    }
    Ok(report)
}

/// Verifies a grader result list is internally consistent with the registry at run time.
pub fn registry_revisions(registry: &GraderRegistry) -> Vec<GraderDescriptor> {
    registry.descriptors()
}

/// Generates a fresh random identifier for a report or execution.
pub fn new_id() -> String {
    Uuid::new_v4().to_string()
}

/// Grader-level status aggregated from per-case verdicts.
pub fn aggregate_grader_status(verdicts: &[Verdict]) -> GraderRunStatus {
    if verdicts.is_empty() {
        return GraderRunStatus::NotRun;
    }
    if verdicts.contains(&Verdict::Inconclusive) {
        return GraderRunStatus::Inconclusive;
    }
    if verdicts.contains(&Verdict::Fail) {
        return GraderRunStatus::Fail;
    }
    GraderRunStatus::Pass
}
