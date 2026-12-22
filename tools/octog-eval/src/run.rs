// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! One evaluation run: provenance, required-grader loading, grading, outcome, persistence.
//!
//! Configuration failures (dataset or evaluator manifest rejected, missing provenance) produce
//! neither a report nor an `execution_id`. A run that has started and then cannot conclude
//! persists `inconclusive`. An explicit cancellation stops before persistence and records nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use crate::dataset::parse_and_validate;
use crate::grader::{EvaluatorManifest, Graded, Verdict, builtin_registry, grader_revision};
use crate::jcs;
use crate::report::{
    AggregateScores, CaseResult, GraderResult, GraderRunStatus, Report, aggregate_grader_status,
    compute_digest, derive_outcome, new_id, persist,
};
use crate::{EvalError, EvalResult};

/// Harness version reported in `evaluator_version`.
pub const HARNESS_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Inputs for a run.
#[derive(Debug)]
pub struct RunRequest<'a> {
    /// Repository root (the Git worktree containing the dataset).
    pub repo_root: &'a Path,
    /// Path to the `dataset.json` being executed.
    pub dataset_path: &'a Path,
    /// Directory reports are written to.
    pub report_dir: &'a Path,
    /// Repository identity recorded in the report.
    pub repo: &'a str,
    /// Explicit dataset revision; when `None` it is resolved from the checkout`s `HEAD`.
    pub dataset_revision: Option<&'a str>,
    /// Verification level; nothing may upgrade it.
    pub verification_level: &'a str,
    /// Sanitized runtime configuration the evaluation used.
    pub runtime_config: Value,
    /// Report being corrected, if any.
    pub supersedes: Option<&'a str>,
    /// Evaluator manifest; when `None` the Phase 24 manifest is used.
    pub manifest: Option<EvaluatorManifest>,
    /// When `Some`, the run is cancelled after validation and before persistence.
    pub cancel: Option<fn() -> bool>,
}

/// The result of a run request.
#[derive(Debug)]
pub enum RunOutcome {
    /// A report was persisted.
    Persisted {
        /// The persisted report.
        report: Box<Report>,
        /// Where it was written.
        path: PathBuf,
    },
    /// The run was rejected before starting: no report, no `execution_id`.
    Rejected(EvalError),
    /// The run was explicitly cancelled: no report, no `execution_id`.
    Cancelled,
}

impl RunOutcome {
    /// The report, when one was persisted.
    pub fn report(&self) -> Option<&Report> {
        match self {
            RunOutcome::Persisted { report, .. } => Some(report.as_ref()),
            _ => None,
        }
    }

    /// The rejection error, when the run was rejected.
    pub fn rejected(&self) -> Option<&EvalError> {
        match self {
            RunOutcome::Rejected(err) => Some(err),
            _ => None,
        }
    }
}

/// Executes one run.
pub fn run(request: &RunRequest<'_>) -> RunOutcome {
    let manifest = request
        .manifest
        .clone()
        .unwrap_or_else(EvaluatorManifest::phase24);
    if let Err(err) = manifest.validate() {
        return RunOutcome::Rejected(err);
    }

    let bytes = match std::fs::read(request.dataset_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            return RunOutcome::Rejected(EvalError::new(
                request.dataset_path.display().to_string(),
                "io_error",
                format!("cannot read dataset: {err}"),
            ));
        }
    };
    let validated = match parse_and_validate(&bytes) {
        Ok(validated) => validated,
        Err(err) => return RunOutcome::Rejected(err),
    };

    // Provenance is resolved and verified before the run starts; a failure here rejects the run.
    let provenance = match resolve_provenance(
        request.repo_root,
        request.dataset_path,
        &bytes,
        request.dataset_revision,
    ) {
        Ok(provenance) => provenance,
        Err(err) => return RunOutcome::Rejected(err),
    };

    // An explicit cancellation is an abort, not an evaluation: nothing is recorded.
    if request.cancel.is_some_and(|cancelled| cancelled()) {
        return RunOutcome::Cancelled;
    }

    // The run has started. From here on, a failure to conclude persists `inconclusive`.
    let execution_id = new_id();
    let registry = builtin_registry().unwrap_or_default();

    // Load the complete required set exactly once. A manifest grader that is missing from the
    // registry, listed more than once, or unsupported is unloadable: untrusted and `not_run`.
    let mut results: BTreeMap<String, GraderResult> = BTreeMap::new();
    for entry in &manifest.graders {
        let occurrences = manifest
            .graders
            .iter()
            .filter(|g| g.grader_id == entry.grader_id)
            .count();
        let loaded = registry.get(&entry.grader_id);
        let trusted = loaded.is_some() && occurrences == 1;
        results.insert(
            entry.grader_id.clone(),
            GraderResult {
                grader_id: entry.grader_id.clone(),
                grader_revision: loaded.map(grader_revision).unwrap_or_default(),
                required: entry.required,
                trusted,
                status: GraderRunStatus::NotRun,
            },
        );
    }

    let mut verdicts_by_grader: BTreeMap<String, Vec<Verdict>> = BTreeMap::new();
    let mut case_results = Vec::with_capacity(validated.dataset.cases.len());
    for case in &validated.dataset.cases {
        let grader_id = &case.inputs.grader_id;
        let evidence = &case.inputs.evidence;
        let trusted = results.get(grader_id).is_some_and(|g| g.trusted);
        let graded = match (trusted, registry.get(grader_id)) {
            (true, Some(grader)) => grader.grade(case, evidence).unwrap_or_else(|err| {
                // Missing or malformed evidence is not a verdict; the case cannot conclude.
                Graded::inconclusive(json!({
                    "check": "evidence.available",
                    "error": err.to_string(),
                }))
            }),
            _ => Graded::inconclusive(json!({
                "check": "grader.loaded",
                "error": format!("grader `{grader_id}` is not loaded and trusted"),
            })),
        };
        verdicts_by_grader
            .entry(grader_id.clone())
            .or_default()
            .push(graded.verdict);
        case_results.push(CaseResult {
            case_result_id: new_id(),
            case_id: case.case_id.clone(),
            grader_id: grader_id.clone(),
            execution_result: evidence.clone(),
            verdict: graded.verdict,
            grader_reason: graded.reason,
            expected_verdict: case.expected.verdict.clone(),
            matches_expectation: graded.verdict.as_str() == case.expected.verdict,
            evidence_refs: vec![format!("dataset:{}", validated.dataset.dataset_id)],
        });
    }

    let grader_results: Vec<GraderResult> = results
        .into_values()
        .map(|mut result| {
            if result.trusted {
                let verdicts = verdicts_by_grader
                    .remove(&result.grader_id)
                    .unwrap_or_default();
                result.status = aggregate_grader_status(&verdicts);
            }
            result
        })
        .collect();

    let aggregate = AggregateScores {
        cases: case_results.len(),
        expectations_met: case_results
            .iter()
            .filter(|c| c.matches_expectation)
            .count(),
        regressions_detected: case_results
            .iter()
            .filter(|c| !c.matches_expectation)
            .count(),
        grader_pass: case_results
            .iter()
            .filter(|c| c.verdict == Verdict::Pass)
            .count(),
        grader_fail: case_results
            .iter()
            .filter(|c| c.verdict == Verdict::Fail)
            .count(),
        grader_inconclusive: case_results
            .iter()
            .filter(|c| c.verdict == Verdict::Inconclusive)
            .count(),
    };
    let outcome = derive_outcome(&grader_results);

    let mut report = Report {
        repo: request.repo.to_string(),
        commit_sha: provenance.commit_sha,
        evaluator_version: format!("{}+manifest:{}", HARNESS_VERSION, manifest.content_digest()),
        dataset_revision: provenance.dataset_revision,
        dataset_content_digest: validated.dataset.content_digest.clone(),
        grader_versions: registry.descriptors(),
        grader_results,
        runtime_config_digest: jcs::sha256_hex(&request.runtime_config)
            .unwrap_or_else(|_| "uncomputable".to_string()),
        execution_environment: execution_environment(),
        case_results,
        aggregate_scores: aggregate,
        evaluation_outcome: outcome,
        verification_level: request.verification_level.to_string(),
        report_id: new_id(),
        execution_id,
        supersedes_report_id: request.supersedes.map(str::to_string),
        content_digest: String::new(),
    };
    report.content_digest = match compute_digest(&report) {
        Ok(digest) => digest,
        Err(err) => return RunOutcome::Rejected(err),
    };

    // A report that fails the persistence boundary is not written at all.
    match persist(request.report_dir, &report) {
        Ok(path) => RunOutcome::Persisted {
            report: Box::new(report),
            path,
        },
        Err(err) => RunOutcome::Rejected(err),
    }
}

struct Provenance {
    commit_sha: String,
    dataset_revision: String,
}

/// Resolves `commit_sha` and `dataset_revision`, verifying that the resolved commit exists and
/// tracks the executed `dataset.json` byte for byte.
fn resolve_provenance(
    repo_root: &Path,
    dataset_path: &Path,
    executed_bytes: &[u8],
    explicit_revision: Option<&str>,
) -> EvalResult<Provenance> {
    let head = git(repo_root, &["rev-parse", "HEAD"])?;
    let revision = explicit_revision.unwrap_or(&head).to_string();
    // The commit must exist.
    git(
        repo_root,
        &["cat-file", "-e", &format!("{revision}^{{commit}}")],
    )?;
    let relative = repo_relative_path(repo_root, dataset_path)?;
    let tracked =
        git_bytes(repo_root, &["show", &format!("{revision}:{relative}")]).map_err(|_| {
            EvalError::new(
                "$.dataset_revision",
                "dataset_untracked",
                format!("commit {revision} does not track {relative}; commit the dataset first"),
            )
        })?;
    if tracked != executed_bytes {
        return Err(EvalError::new(
            "$.dataset_revision",
            "dataset_modified",
            format!("dataset {relative} differs from the copy tracked by commit {revision}"),
        ));
    }
    Ok(Provenance {
        commit_sha: head,
        dataset_revision: revision,
    })
}

fn repo_relative_path(repo_root: &Path, dataset_path: &Path) -> EvalResult<String> {
    let root = repo_root.canonicalize().map_err(|err| {
        EvalError::new(
            "$.repo_root",
            "io_error",
            format!("repo root not found: {err}"),
        )
    })?;
    let dataset = dataset_path.canonicalize().map_err(|err| {
        EvalError::new(
            "$.dataset_path",
            "io_error",
            format!("dataset not found: {err}"),
        )
    })?;
    let relative = dataset.strip_prefix(&root).map_err(|_| {
        EvalError::new(
            "$.dataset_path",
            "dataset_outside_repo",
            "dataset must live inside the repository",
        )
    })?;
    Ok(relative.to_string_lossy().replace('\\', "/"))
}

fn git(repo_root: &Path, args: &[&str]) -> EvalResult<String> {
    let bytes = git_bytes(repo_root, args)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_string())
}

fn git_bytes(repo_root: &Path, args: &[&str]) -> EvalResult<Vec<u8>> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo_root)
        .output()
        .map_err(|err| EvalError::new("$.repo_root", "git_error", format!("git failed: {err}")))?;
    if !output.status.success() {
        return Err(EvalError::new(
            "$.repo_root",
            "git_error",
            format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(output.stdout)
}

/// Normalized, sanitized execution environment. No hostnames, user names, or paths.
fn execution_environment() -> Value {
    json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "harness_version": HARNESS_VERSION,
    })
}

#[cfg(test)]
mod tests {
    use super::execution_environment;

    #[test]
    fn environment_has_no_host_identity() {
        let env = execution_environment();
        assert!(env.get("hostname").is_none());
        assert!(env.get("user").is_none());
        assert!(env.get("path").is_none());
    }
}
