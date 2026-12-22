// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Regression dataset manifest loading and fail-closed validation (RFC 0015, "Dataset schema").

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

use crate::EvalError;
use crate::jcs;
use crate::sanitize;

/// The only dataset kind accepted in Phase 24.
pub const REGRESSION_KIND: &str = "regression";

/// The only manifest schema version accepted in Phase 24.
pub const SCHEMA_VERSION: u64 = 1;

/// Dataset kinds reserved for future slices and rejected in Phase 24.
pub const RESERVED_KINDS: &[&str] = &["golden", "held-out"];

/// Allowed top-level keys of `dataset.json`. Everything else fails validation.
const MANIFEST_KEYS: &[&str] = &[
    "dataset_kind",
    "schema_version",
    "content_digest",
    "dataset_id",
    "title",
    "description",
    "cases",
];

/// Allowed keys of each embedded case.
const CASE_KEYS: &[&str] = &["case_id", "origin", "inputs", "expected"];

/// Allowed keys of `origin`.
const ORIGIN_KEYS: &[&str] = &["kind", "reference"];

/// Allowed keys of `inputs`.
const INPUT_KEYS: &[&str] = &["grader_id", "subject", "evidence"];

/// Allowed keys of `subject` (an opaque pointer into the product under evaluation).
const SUBJECT_KEYS: &[&str] = &["kind", "name"];

/// Allowed keys of `expected`.
const EXPECTED_KEYS: &[&str] = &["verdict", "layer"];

/// Allowed keys of `evidence` (an opaque object handed to the grader).
const EVIDENCE_KEYS: &[&str] = &[
    "state",
    "transition",
    "ledger",
    "permissions",
    "request",
    "response",
    "side_effect",
    "storage",
    "engine",
];

const ORIGIN_KINDS: &[&str] = &["test", "issue", "pr", "rfc", "commit"];
const VERDICTS: &[&str] = &["pass", "fail", "inconclusive"];
const LAYERS: &[&str] = &["l0_invariant", "l1_contract"];
const SUBJECT_KINDS: &[&str] = &[
    "permission",
    "fsm",
    "ledger",
    "replay",
    "http",
    "storage",
    "adapter",
];

/// A validated regression dataset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dataset {
    /// Always `regression` in Phase 24.
    pub dataset_kind: String,
    /// Always `1` in Phase 24.
    pub schema_version: u64,
    /// SHA-256 over the RFC 8785 canonical form of the manifest without this field.
    pub content_digest: String,
    /// Stable dataset identifier, unique across the repository.
    pub dataset_id: String,
    /// Short human-readable title.
    pub title: String,
    /// Optional longer description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Ordered embedded case list.
    pub cases: Vec<Case>,
}

/// One regression case embedded in a dataset manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Case {
    /// Unique identifier within the dataset.
    pub case_id: String,
    /// Where the case originated (test, issue, PR, RFC, or commit).
    pub origin: Origin,
    /// The grader invocation plus the subject under evaluation and the evidence it receives.
    pub inputs: CaseInput,
    /// The expected outcome per grader.
    pub expected: CaseExpected,
}

/// Where a regression case came from. Validation requires a verifiable reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    /// One of `test`, `issue`, `pr`, `rfc`, `commit`.
    pub kind: String,
    /// Tracked test path, `octog/octog#N`, RFC file name, or commit SHA.
    pub reference: String,
}

/// The grader invocation: which grader, on which subject, with what evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseInput {
    /// The grader to invoke.
    pub grader_id: String,
    /// Opaque pointer into the product under evaluation.
    pub subject: Subject,
    /// Opaque evidence handed to the grader.
    pub evidence: Value,
}

/// An opaque pointer into the product under evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subject {
    /// One of the registered subject kinds.
    pub kind: String,
    /// Name within the kind (for example an HTTP route or an FSM state pair).
    pub name: String,
}

/// The expected grader verdict and the layer that must produce it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseExpected {
    /// `pass`, `fail`, or `inconclusive`.
    pub verdict: String,
    /// `l0_invariant` or `l1_contract`.
    pub layer: String,
}

/// Result of validating a manifest that was parsed as JSON but not yet trusted.
#[derive(Debug)]
pub struct ValidatedDataset {
    /// The typed dataset.
    pub dataset: Dataset,
    /// The raw parsed manifest, used for digest and revision verification.
    pub raw: Value,
}

/// Parses and validates a `dataset.json` manifest from bytes.
///
/// Fail-closed: every structural, semantic, digest, and sanitization check must pass before a
/// dataset is returned. Each rejection names the exact path of the offending value.
pub fn parse_and_validate(bytes: &[u8]) -> Result<ValidatedDataset, EvalError> {
    let raw: Value = serde_json::from_slice(bytes).map_err(|err| {
        EvalError::new(
            "$",
            "invalid_json",
            format!("dataset.json is not valid JSON: {err}"),
        )
    })?;
    validate(&raw)
}

/// Validates an already parsed manifest.
pub fn validate(raw: &Value) -> Result<ValidatedDataset, EvalError> {
    let object = raw.as_object().ok_or_else(|| {
        EvalError::new("$", "not_an_object", "dataset.json must be a JSON object")
    })?;

    // Called out before the generic key check so the error names the actual rule.
    if object.contains_key("dataset_revision") {
        return Err(EvalError::new(
            "$.dataset_revision",
            "dataset_revision_in_manifest",
            "dataset_revision is resolved at run time, not stored in the manifest",
        ));
    }
    check_keys(object, MANIFEST_KEYS, "$", "unknown_field")?;

    for key in [
        "dataset_kind",
        "schema_version",
        "content_digest",
        "dataset_id",
        "title",
        "cases",
    ] {
        if !object.contains_key(key) {
            return Err(EvalError::new(
                format!("$.{key}"),
                "missing_field",
                format!("required field `{key}` is missing"),
            ));
        }
    }

    let kind = string_field(object, "dataset_kind", "$")?;
    if RESERVED_KINDS.contains(&kind.as_str()) {
        return Err(EvalError::new(
            "$.dataset_kind",
            "reserved_kind",
            format!("dataset kind `{kind}` is reserved and not supported in Phase 24"),
        ));
    }
    if kind != REGRESSION_KIND {
        return Err(EvalError::new(
            "$.dataset_kind",
            "unknown_kind",
            format!("unknown dataset kind `{kind}`; only `{REGRESSION_KIND}` is supported"),
        ));
    }

    let version = integer_field(object, "schema_version", "$.schema_version")?;
    if version != SCHEMA_VERSION {
        return Err(EvalError::new(
            "$.schema_version",
            "unsupported_schema_version",
            format!("schema_version {version} is not supported; expected {SCHEMA_VERSION}"),
        ));
    }

    string_field(object, "dataset_id", "$.dataset_id")?;
    string_field(object, "title", "$.title")?;
    if let Some(description) = object.get("description")
        && !description.is_string()
    {
        return Err(EvalError::new(
            "$.description",
            "not_a_string",
            "description must be a string",
        ));
    }
    let digest = string_field(object, "content_digest", "$.content_digest")?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(EvalError::new(
            "$.content_digest",
            "malformed_digest",
            "content_digest must be 64 lowercase hex characters",
        ));
    }

    let cases_value = object
        .get("cases")
        .ok_or_else(|| EvalError::new("$.cases", "missing_field", "cases is missing"))?;
    let cases_array = cases_value.as_array().ok_or_else(|| {
        EvalError::new(
            "$.cases",
            "not_an_array",
            "cases must be an array of embedded cases",
        )
    })?;
    if cases_array.is_empty() {
        return Err(EvalError::new(
            "$.cases",
            "empty_cases",
            "cases must not be empty",
        ));
    }

    let mut seen_ids = BTreeSet::new();
    for (index, case_value) in cases_array.iter().enumerate() {
        validate_case(case_value, index, &mut seen_ids)?;
    }

    // The digest payload is the complete parsed object without `content_digest`.
    let mut payload = raw.clone();
    payload
        .as_object_mut()
        .expect("checked above")
        .remove("content_digest");
    let computed = jcs::sha256_hex(&payload).map_err(|err| {
        EvalError::new(
            "$",
            "digest_error",
            format!("content_digest computation failed: {err}"),
        )
    })?;
    if computed != digest {
        return Err(EvalError::new(
            "$.content_digest",
            "digest_mismatch",
            format!("content_digest does not match manifest content; computed {computed}"),
        ));
    }

    // The sensitive-data boundary applies to datasets exactly as it does to reports.
    if let Some(hit) = sanitize::find_sensitive(raw) {
        return Err(EvalError::new(
            hit.path,
            hit.kind.code(),
            "dataset contains sensitive material and cannot be used",
        ));
    }

    let dataset: Dataset = serde_json::from_value(raw.clone()).map_err(|err| {
        EvalError::new(
            "$",
            "invalid_manifest",
            format!("dataset.json does not match the schema: {err}"),
        )
    })?;

    Ok(ValidatedDataset {
        dataset,
        raw: raw.clone(),
    })
}

fn validate_case(
    value: &Value,
    index: usize,
    seen_ids: &mut BTreeSet<String>,
) -> Result<(), EvalError> {
    let path = format!("$.cases[{index}]");
    let object = value
        .as_object()
        .ok_or_else(|| EvalError::new(&path, "not_an_object", "each case must be an object"))?;
    check_keys(object, CASE_KEYS, &path, "unknown_field")?;

    for key in CASE_KEYS.iter().copied() {
        if !object.contains_key(key) {
            return Err(EvalError::new(
                format!("{path}.{key}"),
                "missing_field",
                format!("required field `{key}` is missing"),
            ));
        }
    }

    let case_id = string_field(object, "case_id", &path)?;
    if !seen_ids.insert(case_id.clone()) {
        return Err(EvalError::new(
            format!("{path}.case_id"),
            "duplicate_case_id",
            format!("case_id `{case_id}` is used more than once"),
        ));
    }
    if case_id.is_empty() {
        return Err(EvalError::new(
            format!("{path}.case_id"),
            "empty_case_id",
            "case_id must not be empty",
        ));
    }

    validate_origin(object.get("origin").expect("checked"), &path)?;
    validate_input(object.get("inputs").expect("checked"), &path)?;
    validate_expected(object.get("expected").expect("checked"), &path)?;
    Ok(())
}

fn validate_origin(value: &Value, case_path: &str) -> Result<(), EvalError> {
    let path = format!("{case_path}.origin");
    let object = value
        .as_object()
        .ok_or_else(|| EvalError::new(&path, "not_an_object", "origin must be an object"))?;
    check_keys(object, ORIGIN_KEYS, &path, "unknown_field")?;
    let kind = string_field(object, "kind", &path)?;
    if !ORIGIN_KINDS.contains(&kind.as_str()) {
        return Err(EvalError::new(
            format!("{path}.kind"),
            "unknown_origin_kind",
            format!("origin.kind must be one of {ORIGIN_KINDS:?}"),
        ));
    }
    let reference = string_field(object, "reference", &path)?;
    if reference.is_empty() {
        return Err(EvalError::new(
            format!("{path}.reference"),
            "missing_origin",
            "origin.reference must cite a tracked test, issue, PR, RFC, or commit",
        ));
    }
    Ok(())
}

fn validate_input(value: &Value, case_path: &str) -> Result<(), EvalError> {
    let path = format!("{case_path}.inputs");
    let object = value
        .as_object()
        .ok_or_else(|| EvalError::new(&path, "not_an_object", "inputs must be an object"))?;
    check_keys(object, INPUT_KEYS, &path, "unknown_field")?;
    for key in INPUT_KEYS.iter().copied() {
        if !object.contains_key(key) {
            return Err(EvalError::new(
                format!("{path}.{key}"),
                "missing_field",
                format!("required field `{key}` is missing"),
            ));
        }
    }
    let grader_id = string_field(object, "grader_id", &path)?;
    if grader_id.is_empty() {
        return Err(EvalError::new(
            format!("{path}.grader_id"),
            "empty_grader_id",
            "grader_id must not be empty",
        ));
    }

    let subject_path = format!("{path}.subject");
    let subject = object
        .get("subject")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            EvalError::new(
                &subject_path,
                "not_an_object",
                "inputs.subject must be an object",
            )
        })?;
    check_keys(subject, SUBJECT_KEYS, &subject_path, "unknown_field")?;
    let subject_kind = string_field(subject, "kind", &subject_path)?;
    if !SUBJECT_KINDS.contains(&subject_kind.as_str()) {
        return Err(EvalError::new(
            format!("{subject_path}.kind"),
            "unknown_subject_kind",
            format!("inputs.subject.kind must be one of {SUBJECT_KINDS:?}"),
        ));
    }
    string_field(subject, "name", &subject_path)?;

    let evidence_path = format!("{path}.evidence");
    let evidence = object
        .get("evidence")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            EvalError::new(
                &evidence_path,
                "not_an_object",
                "inputs.evidence must be an object",
            )
        })?;
    check_keys(evidence, EVIDENCE_KEYS, &evidence_path, "unknown_field")?;
    Ok(())
}

fn validate_expected(value: &Value, case_path: &str) -> Result<(), EvalError> {
    let path = format!("{case_path}.expected");
    let object = value
        .as_object()
        .ok_or_else(|| EvalError::new(&path, "not_an_object", "expected must be an object"))?;
    check_keys(object, EXPECTED_KEYS, &path, "unknown_field")?;
    let verdict = string_field(object, "verdict", &path)?;
    if !VERDICTS.contains(&verdict.as_str()) {
        return Err(EvalError::new(
            format!("{path}.verdict"),
            "unknown_verdict",
            format!("expected.verdict must be one of {VERDICTS:?}"),
        ));
    }
    let layer = string_field(object, "layer", &path)?;
    if !LAYERS.contains(&layer.as_str()) {
        return Err(EvalError::new(
            format!("{path}.layer"),
            "unknown_layer",
            format!("expected.layer must be one of {LAYERS:?}"),
        ));
    }
    Ok(())
}

fn check_keys(
    object: &Map<String, Value>,
    allowed: &[&str],
    path: &str,
    code: &str,
) -> Result<(), EvalError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(EvalError::new(
                format!("{path}.{key}"),
                code,
                format!("unknown field `{key}`"),
            ));
        }
    }
    Ok(())
}

fn string_field(object: &Map<String, Value>, key: &str, path: &str) -> Result<String, EvalError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            EvalError::new(
                format!("{path}.{key}"),
                "not_a_string",
                format!("`{key}` must be a string"),
            )
        })
}

fn integer_field(object: &Map<String, Value>, key: &str, path: &str) -> Result<u64, EvalError> {
    object.get(key).and_then(Value::as_u64).ok_or_else(|| {
        EvalError::new(
            path,
            "not_an_integer",
            format!("`{key}` must be a non-negative integer"),
        )
    })
}
