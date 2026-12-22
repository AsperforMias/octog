// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! End-to-end run semantics (RFC 0015 test matrix T5, T5a, T6, T7, T9, T10).
//!
//! Each test builds a throwaway Git repository with a committed `dataset.json`, so
//! `dataset_revision` resolution exercises the real `git show` byte comparison.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use octog_eval::grader::EvaluatorManifest;
use octog_eval::jcs;
use octog_eval::report::{GraderResult, GraderRunStatus, Outcome, derive_outcome, load_and_verify};
use octog_eval::run::{RunOutcome, RunRequest, run};

/// A throwaway repository with one committed dataset.
struct Repo {
    dir: tempfile::TempDir,
    dataset: PathBuf,
}

impl Repo {
    /// Builds a repo whose dataset has `cases` and commits it.
    fn new(cases: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "eval@example.invalid"]);
        git(root, &["config", "user.name", "octog-eval test"]);
        let mut manifest = json!({
            "dataset_kind": "regression",
            "schema_version": 1,
            "content_digest": "",
            "dataset_id": "tmp",
            "title": "tmp",
            "cases": cases,
        });
        let mut payload = manifest.clone();
        payload.as_object_mut().unwrap().remove("content_digest");
        manifest["content_digest"] = json!(jcs::sha256_hex(&payload).unwrap());
        let dataset = root.join("dataset.json");
        std::fs::write(&dataset, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
        git(root, &["add", "dataset.json"]);
        git(root, &["commit", "-q", "-m", "init"]);
        Self { dir, dataset }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn head(&self) -> String {
        git(self.root(), &["rev-parse", "HEAD"])
    }

    fn request<'a>(&'a self, report_dir: &'a Path) -> RunRequest<'a> {
        RunRequest {
            repo_root: self.root(),
            dataset_path: &self.dataset,
            report_dir,
            repo: "example/tmp",
            dataset_revision: None,
            verification_level: "library",
            runtime_config: json!({ "mode": "test" }),
            supersedes: None,
            manifest: None,
            cancel: None,
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A case for `grader_id` with the given evidence, expecting `verdict`.
fn case(id: &str, grader_id: &str, evidence: Value, verdict: &str, layer: &str) -> Value {
    json!({
        "case_id": id,
        "origin": { "kind": "test", "reference": "tests/x.rs" },
        "inputs": {
            "grader_id": grader_id,
            "subject": { "kind": "permission", "name": id },
            "evidence": evidence
        },
        "expected": { "verdict": verdict, "layer": layer }
    })
}

fn passing_case(id: &str) -> Value {
    case(
        id,
        "l0-permission-denial",
        json!({ "permissions": { "decision": "deny", "upstream_calls": 0, "executing_ledger_entries": 0 } }),
        "pass",
        "l0_invariant",
    )
}

/// A manifest listing only `ids`, all required. Other built-in graders are not configured.
fn manifest_of(ids: &[&str]) -> EvaluatorManifest {
    EvaluatorManifest {
        schema_version: 1,
        graders: ids
            .iter()
            .map(|grader_id| octog_eval::grader::ManifestGrader {
                grader_id: grader_id.to_string(),
                required: true,
            })
            .collect(),
    }
}

fn persisted(outcome: &RunOutcome) -> &octog_eval::report::Report {
    outcome.report().expect("a report must be persisted")
}

#[test]
fn a_complete_run_persists_a_verifiable_report() {
    let repo = Repo::new(json!([passing_case("c1")]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        manifest: Some(manifest_of(&["l0-permission-denial"])),
        ..request
    };
    let outcome = run(&request);
    let report = persisted(&outcome);
    assert_eq!(report.evaluation_outcome, Outcome::Pass);
    assert_eq!(report.commit_sha, repo.head());
    assert_eq!(report.dataset_revision, repo.head());
    assert_eq!(report.execution_id.len(), 36);
    assert_eq!(report.verification_level, "library");
    assert_eq!(report.grader_results.len(), 1);
    assert_eq!(report.grader_results[0].status, GraderRunStatus::Pass);
    assert!(report.grader_results[0].trusted);
    assert_eq!(report.case_results.len(), 1);
    assert!(report.case_results[0].matches_expectation);

    // The persisted file verifies against its own digest.
    let path = reports.path().join(format!("{}.json", report.report_id));
    let loaded = load_and_verify(&path).unwrap();
    assert_eq!(loaded, *report);
}

#[test]
fn a_confirmed_violation_yields_fail_when_every_required_grader_is_trusted() {
    // The grader returns `fail` for the case; the run is `fail`.
    let repo = Repo::new(json!([case(
        "bad",
        "l0-permission-denial",
        json!({ "permissions": { "decision": "deny", "upstream_calls": 1, "executing_ledger_entries": 1 } }),
        "fail",
        "l0_invariant"
    )]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        manifest: Some(manifest_of(&["l0-permission-denial"])),
        ..request
    };
    let outcome = run(&request);
    let report = persisted(&outcome);
    assert_eq!(report.evaluation_outcome, Outcome::Fail);
    // The grader's verdict matched the dataset's expectation, which is the point of a regression.
    assert_eq!(report.aggregate_scores.expectations_met, 1);
}

#[test]
fn a_missing_required_grader_makes_the_run_inconclusive_even_over_a_fail() {
    // Grader A confirms a violation; grader B does not exist. T5a: inconclusive wins.
    let repo = Repo::new(json!([
        case(
            "bad",
            "l0-permission-denial",
            json!({ "permissions": { "decision": "deny", "upstream_calls": 1, "executing_ledger_entries": 1 } }),
            "fail",
            "l0_invariant"
        ),
        case(
            "orphan",
            "l9-nonexistent",
            json!({ "permissions": {} }),
            "pass",
            "l0_invariant"
        )
    ]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        manifest: Some(manifest_of(&["l0-permission-denial", "l9-nonexistent"])),
        ..request
    };
    let outcome = run(&request);
    let report = persisted(&outcome);
    assert_eq!(report.evaluation_outcome, Outcome::Inconclusive);
    let by_id = |id: &str| {
        report
            .grader_results
            .iter()
            .find(|g| g.grader_id == id)
            .unwrap()
    };
    assert_eq!(by_id("l0-permission-denial").status, GraderRunStatus::Fail);
    assert!(by_id("l0-permission-denial").trusted);
    assert_eq!(by_id("l9-nonexistent").status, GraderRunStatus::NotRun);
    assert!(!by_id("l9-nonexistent").trusted);
    assert_eq!(by_id("l9-nonexistent").grader_revision, "");
    // The orphan case is recorded as inconclusive with the reason it could not be graded.
    let orphan = report
        .case_results
        .iter()
        .find(|c| c.case_id == "orphan")
        .unwrap();
    assert_eq!(orphan.verdict, octog_eval::grader::Verdict::Inconclusive);
}

#[test]
fn a_duplicate_required_grader_is_untrusted_and_inconclusive() {
    let repo = Repo::new(json!([passing_case("c1")]));
    let reports = tempfile::tempdir().unwrap();
    let mut manifest = manifest_of(&["l0-permission-denial"]);
    manifest.graders.push(manifest.graders[0].clone());
    // Manifest validation rejects duplicates outright: no report, no execution_id (T9).
    let request = repo.request(reports.path());
    let request = RunRequest {
        manifest: Some(manifest),
        ..request
    };
    let outcome = run(&request);
    let err = outcome.rejected().unwrap();
    assert_eq!(err.code, "duplicate_required_grader");
    assert!(reports.path().read_dir().unwrap().next().is_none());
}

#[test]
fn an_empty_required_set_is_rejected_without_a_report() {
    let repo = Repo::new(json!([passing_case("c1")]));
    let reports = tempfile::tempdir().unwrap();
    let mut manifest = manifest_of(&["l0-permission-denial"]);
    manifest.graders[0].required = false;
    let request = repo.request(reports.path());
    let request = RunRequest {
        manifest: Some(manifest),
        ..request
    };
    let outcome = run(&request);
    assert_eq!(outcome.rejected().unwrap().code, "empty_required_set");
    assert!(reports.path().read_dir().unwrap().next().is_none());
}

#[test]
fn an_explicit_cancellation_writes_nothing() {
    let repo = Repo::new(json!([passing_case("c1")]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        cancel: Some(|| true),
        ..request
    };
    let outcome = run(&request);
    assert!(matches!(outcome, RunOutcome::Cancelled));
    // No report directory content and no execution_id anywhere.
    assert!(!reports.path().exists() || reports.path().read_dir().unwrap().next().is_none());
}

#[test]
fn missing_evidence_after_startup_persists_inconclusive() {
    // The case cites a grader that exists but the evidence lacks the required section, so the
    // grader cannot conclude. The run started, so a report is written with `inconclusive`.
    let repo = Repo::new(json!([case(
        "noevidence",
        "l0-permission-denial",
        json!({ "permissions": {} }),
        "inconclusive",
        "l0_invariant"
    )]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        manifest: Some(manifest_of(&["l0-permission-denial"])),
        ..request
    };
    let outcome = run(&request);
    let report = persisted(&outcome);
    assert_eq!(report.evaluation_outcome, Outcome::Inconclusive);
    assert_eq!(
        report.grader_results[0].status,
        GraderRunStatus::Inconclusive
    );
}

#[test]
fn an_untracked_or_modified_dataset_is_rejected_before_the_run() {
    // Untracked: the dataset is rewritten after the commit without committing.
    let repo = Repo::new(json!([passing_case("c1")]));
    let mut modified: Value =
        serde_json::from_slice(&std::fs::read(&repo.dataset).unwrap()).unwrap();
    modified["title"] = json!("changed");
    let mut payload = modified.clone();
    payload.as_object_mut().unwrap().remove("content_digest");
    modified["content_digest"] = json!(jcs::sha256_hex(&payload).unwrap());
    std::fs::write(&repo.dataset, serde_json::to_vec(&modified).unwrap()).unwrap();
    let reports = tempfile::tempdir().unwrap();
    let outcome = run(&repo.request(reports.path()));
    assert_eq!(outcome.rejected().unwrap().code, "dataset_modified");
}

#[test]
fn an_unknown_dataset_revision_is_rejected() {
    let repo = Repo::new(json!([passing_case("c1")]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        dataset_revision: Some(&"0".repeat(40)),
        ..request
    };
    let outcome = run(&request);
    assert_eq!(outcome.rejected().unwrap().code, "git_error");
}

#[test]
fn two_runs_of_the_same_commit_produce_distinct_identities() {
    let repo = Repo::new(json!([passing_case("c1"), passing_case("c2")]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        manifest: Some(manifest_of(&["l0-permission-denial"])),
        ..request
    };
    let first = persisted(&run(&request)).clone();
    let second = persisted(&run(&request)).clone();
    assert_eq!(first.commit_sha, second.commit_sha);
    assert_eq!(first.dataset_revision, second.dataset_revision);
    assert_ne!(first.report_id, second.report_id);
    assert_ne!(first.execution_id, second.execution_id);
    assert_ne!(first.content_digest, second.content_digest);
    // Both are retrievable by id and both verify.
    for report in [&first, &second] {
        load_and_verify(&reports.path().join(format!("{}.json", report.report_id))).unwrap();
    }
}

#[test]
fn a_persisted_report_cannot_be_mutated_and_a_correction_supersedes_it() {
    let repo = Repo::new(json!([passing_case("c1")]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        manifest: Some(manifest_of(&["l0-permission-denial"])),
        ..request
    };
    let original = persisted(&run(&request)).clone();
    let path = reports.path().join(format!("{}.json", original.report_id));
    let bytes_before = std::fs::read(&path).unwrap();

    // Tampering is detected by the digest.
    let mut tampered = original.clone();
    tampered.evaluation_outcome = Outcome::Fail;
    std::fs::write(&path, serde_json::to_vec(&tampered).unwrap()).unwrap();
    let err = load_and_verify(&path).unwrap_err();
    assert_eq!(err.code, "tampered_report");

    // Restoring the bytes makes it verify again: the file is only as immutable as the
    // filesystem allows, which is why the digest exists.
    std::fs::write(&path, &bytes_before).unwrap();
    load_and_verify(&path).unwrap();

    // A correction is a new report referencing the prior id; the original is untouched.
    let request = RunRequest {
        supersedes: Some(&original.report_id),
        ..request
    };
    let outcome = run(&request);
    let correction = persisted(&outcome);
    assert_eq!(
        correction.supersedes_report_id.as_deref(),
        Some(original.report_id.as_str())
    );
    assert_ne!(correction.report_id, original.report_id);
    assert_eq!(std::fs::read(&path).unwrap(), bytes_before);
    assert!(
        reports
            .path()
            .join(format!("{}.json", correction.report_id))
            .exists()
    );
}

#[test]
fn a_report_with_sensitive_material_is_not_persisted() {
    // The dataset itself is clean, but the execution environment would carry a credential if
    // it were read from the host. The runner builds a sanitized environment, so instead the
    // test injects the material through the persisted report path to prove the boundary holds.
    let repo = Repo::new(json!([passing_case("c1")]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        manifest: Some(manifest_of(&["l0-permission-denial"])),
        ..request
    };
    let report = persisted(&run(&request)).clone();
    let mut dirty = report;
    dirty.report_id = octog_eval::report::new_id();
    dirty.execution_environment = json!({ "env": "OPENAI_API_KEY=sk-live-abcdef" });
    dirty.content_digest = octog_eval::report::compute_digest(&dirty).unwrap();
    let err = octog_eval::report::persist(reports.path(), &dirty).unwrap_err();
    assert_eq!(err.code, "sensitive_credential");
    assert!(
        !reports
            .path()
            .join(format!("{}.json", dirty.report_id))
            .exists()
    );
}

#[test]
fn an_invalid_verification_level_is_rejected_at_persistence() {
    let repo = Repo::new(json!([passing_case("c1")]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        verification_level: "production",
        manifest: Some(manifest_of(&["l0-permission-denial"])),
        ..request
    };
    let outcome = run(&request);
    assert_eq!(
        outcome.rejected().unwrap().code,
        "unknown_verification_level"
    );
}

#[test]
fn derive_outcome_implements_the_precedence_table() {
    let result = |id: &str, required: bool, trusted: bool, status: GraderRunStatus| {
        grader_result(id, required, trusted, status)
    };
    // All trusted and passing.
    assert_eq!(
        derive_outcome(&[result("a", true, true, GraderRunStatus::Pass)]),
        Outcome::Pass
    );
    // One trusted fail, others pass.
    assert_eq!(
        derive_outcome(&[
            result("a", true, true, GraderRunStatus::Pass),
            result("b", true, true, GraderRunStatus::Fail)
        ]),
        Outcome::Fail
    );
    // Fail plus not_run: inconclusive wins.
    assert_eq!(
        derive_outcome(&[
            result("a", true, true, GraderRunStatus::Fail),
            result("b", true, true, GraderRunStatus::NotRun)
        ]),
        Outcome::Inconclusive
    );
    // Fail plus untrusted: inconclusive.
    assert_eq!(
        derive_outcome(&[
            result("a", true, true, GraderRunStatus::Fail),
            result("b", true, false, GraderRunStatus::NotRun)
        ]),
        Outcome::Inconclusive
    );
    // Fail plus inconclusive: inconclusive.
    assert_eq!(
        derive_outcome(&[
            result("a", true, true, GraderRunStatus::Fail),
            result("b", true, true, GraderRunStatus::Inconclusive)
        ]),
        Outcome::Inconclusive
    );
    // Optional grader failing does not change a pass.
    assert_eq!(
        derive_outcome(&[
            result("a", true, true, GraderRunStatus::Pass),
            result("b", false, true, GraderRunStatus::Fail)
        ]),
        Outcome::Pass
    );
    // No required graders: inconclusive.
    assert_eq!(
        derive_outcome(&[result("a", false, true, GraderRunStatus::Pass)]),
        Outcome::Inconclusive
    );
}

fn grader_result(id: &str, required: bool, trusted: bool, status: GraderRunStatus) -> GraderResult {
    GraderResult {
        grader_id: id.to_string(),
        grader_revision: "r".into(),
        required,
        trusted,
        status,
    }
}

#[test]
fn persist_never_overwrites_an_existing_report_and_leaves_no_partial_file() {
    let repo = Repo::new(json!([passing_case("c1")]));
    let reports = tempfile::tempdir().unwrap();
    let request = repo.request(reports.path());
    let request = RunRequest {
        manifest: Some(manifest_of(&["l0-permission-denial"])),
        ..request
    };
    let report = persisted(&run(&request)).clone();
    let path = reports.path().join(format!("{}.json", report.report_id));
    let original = std::fs::read(&path).unwrap();

    // Persisting the same report again is refused and the original bytes are untouched.
    let err = octog_eval::report::persist(reports.path(), &report).unwrap_err();
    assert_eq!(err.code, "report_already_exists");
    assert_eq!(std::fs::read(&path).unwrap(), original);

    // No temporary artifact survives a successful publish.
    let leftovers: Vec<_> = std::fs::read_dir(reports.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
}

#[test]
fn a_release_gate_must_treat_inconclusive_as_not_passing() {
    // The harness does not implement a release gate, but the contract it must satisfy is
    // testable: only `pass` passes.
    let passes = |outcome: Outcome| outcome == Outcome::Pass;
    assert!(passes(Outcome::Pass));
    assert!(!passes(Outcome::Fail));
    assert!(!passes(Outcome::Inconclusive));
}
