// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Dataset manifest validation (RFC 0015 test matrix T1, T2, and the dataset half of T8).

use serde_json::{Value, json};

use octog_eval::dataset::{self, parse_and_validate, validate};
use octog_eval::jcs;

/// A minimal valid regression manifest.
fn manifest() -> Value {
    json!({
        "dataset_kind": "regression",
        "schema_version": 1,
        "content_digest": "",
        "dataset_id": "ds-core-invariants",
        "title": "Core invariant regressions",
        "cases": [
            {
                "case_id": "permission-denied",
                "origin": { "kind": "test", "reference": "tests/permission.rs" },
                "inputs": {
                    "grader_id": "l0-permission",
                    "subject": { "kind": "permission", "name": "high_risk_tool" },
                    "evidence": { "permissions": { "requested": "deny", "actual": "deny" } }
                },
                "expected": { "verdict": "pass", "layer": "l0_invariant" }
            },
            {
                "case_id": "fsm-illegal",
                "origin": { "kind": "issue", "reference": "octog/octog#12" },
                "inputs": {
                    "grader_id": "l0-fsm",
                    "subject": { "kind": "fsm", "name": "Completed->Running" },
                    "evidence": { "transition": { "from": "Completed", "to": "Running" } }
                },
                "expected": { "verdict": "fail", "layer": "l0_invariant" }
            }
        ]
    })
}

/// Seals a manifest with the digest of its own content (excluding the digest field).
fn sealed(mut value: Value) -> Vec<u8> {
    let mut payload = value.clone();
    payload.as_object_mut().unwrap().remove("content_digest");
    let digest = jcs::sha256_hex(&payload).unwrap();
    value["content_digest"] = Value::String(digest);
    serde_json::to_vec(&value).unwrap()
}

fn rejection(bytes: &[u8]) -> (String, String) {
    let err = parse_and_validate(bytes).expect_err("must be rejected");
    (err.code, err.path)
}

#[test]
fn valid_manifest_passes_and_preserves_case_order() {
    let validated = parse_and_validate(&sealed(manifest())).unwrap();
    assert_eq!(validated.dataset.dataset_kind, "regression");
    assert_eq!(validated.dataset.cases.len(), 2);
    assert_eq!(validated.dataset.cases[0].case_id, "permission-denied");
    assert_eq!(validated.dataset.cases[1].case_id, "fsm-illegal");
    assert_eq!(validated.dataset.content_digest.len(), 64);
}

#[test]
fn digest_excludes_itself_and_ignores_source_formatting() {
    // Same semantic content with different source formatting (whitespace and key order in the
    // serialized text): the digest is identical because it is computed over the parsed object.
    let a = sealed(manifest());
    let pretty = serde_json::to_string_pretty(&manifest()).unwrap();
    let b = sealed(serde_json::from_str(&pretty).unwrap());
    let da = parse_and_validate(&a).unwrap().dataset.content_digest;
    let db = parse_and_validate(&b).unwrap().dataset.content_digest;
    assert_eq!(da, db);

    // Reordering the embedded cases changes the digest: array order is digest input.
    let mut reordered = manifest();
    reordered["cases"].as_array_mut().unwrap().reverse();
    let dc = parse_and_validate(&sealed(reordered))
        .unwrap()
        .dataset
        .content_digest;
    assert_ne!(da, dc);

    // A stale digest is rejected at the exact path.
    let mut stale = manifest();
    stale["title"] = json!("renamed");
    stale["content_digest"] = json!(da);
    assert_eq!(
        rejection(&serde_json::to_vec(&stale).unwrap()),
        ("digest_mismatch".into(), "$.content_digest".into())
    );
}

#[test]
fn unknown_kind_and_reserved_kinds_are_rejected() {
    for kind in ["golden", "held-out", "benchmark", "Regression"] {
        let mut value = manifest();
        value["dataset_kind"] = json!(kind);
        let code = if kind == "golden" || kind == "held-out" {
            "reserved_kind"
        } else {
            "unknown_kind"
        };
        assert_eq!(
            rejection(&sealed(value)),
            (code.into(), "$.dataset_kind".into())
        );
    }
}

#[test]
fn unknown_fields_are_rejected_at_the_exact_path() {
    let mut top = manifest();
    top["owner"] = json!("someone");
    assert_eq!(
        rejection(&sealed(top)),
        ("unknown_field".into(), "$.owner".into())
    );

    let mut nested = manifest();
    nested["cases"][1]["inputs"]["evidence"]["transcript"] = json!("x");
    // `transcript` is not an allowed evidence key; it is also a sensitive key, and the
    // structural check runs first.
    let (code, path) = rejection(&sealed(nested));
    assert_eq!(code, "unknown_field");
    assert_eq!(path, "$.cases[1].inputs.evidence.transcript");
}

#[test]
fn duplicate_case_id_and_missing_origin_are_rejected() {
    let mut duplicate = manifest();
    duplicate["cases"][1]["case_id"] = json!("permission-denied");
    assert_eq!(
        rejection(&sealed(duplicate)),
        ("duplicate_case_id".into(), "$.cases[1].case_id".into())
    );

    let mut no_origin = manifest();
    no_origin["cases"][0]["origin"] = json!({ "kind": "issue", "reference": "" });
    assert_eq!(
        rejection(&sealed(no_origin)),
        (
            "missing_origin".into(),
            "$.cases[0].origin.reference".into()
        )
    );

    let mut absent = manifest();
    absent["cases"][0].as_object_mut().unwrap().remove("origin");
    assert_eq!(
        rejection(&sealed(absent)),
        ("missing_field".into(), "$.cases[0].origin".into())
    );
}

#[test]
fn dataset_revision_in_the_manifest_is_rejected() {
    let mut value = manifest();
    value["dataset_revision"] = json!("0123456789abcdef");
    assert_eq!(
        rejection(&sealed(value)),
        (
            "dataset_revision_in_manifest".into(),
            "$.dataset_revision".into()
        )
    );
}

#[test]
fn separate_case_files_and_case_path_references_are_rejected() {
    // Phase 24 supports only the embedded layout: `case_file` / `path` are unknown fields.
    let mut by_path = manifest();
    by_path["cases"][0]["case_file"] = json!("cases/permission.json");
    assert_eq!(
        rejection(&sealed(by_path)),
        ("unknown_field".into(), "$.cases[0].case_file".into())
    );
    let mut top_path = manifest();
    top_path["cases_dir"] = json!("cases/");
    assert_eq!(
        rejection(&sealed(top_path)),
        ("unknown_field".into(), "$.cases_dir".into())
    );
}

#[test]
fn unsupported_schema_version_and_bad_digest_shape_are_rejected() {
    let mut version = manifest();
    version["schema_version"] = json!(2);
    assert_eq!(
        rejection(&sealed(version)),
        (
            "unsupported_schema_version".into(),
            "$.schema_version".into()
        )
    );
    let mut version = manifest();
    version["schema_version"] = json!("1");
    assert_eq!(
        rejection(&sealed(version)),
        ("not_an_integer".into(), "$.schema_version".into())
    );

    let mut digest = manifest();
    digest["content_digest"] = json!("ABC");
    assert_eq!(
        rejection(&serde_json::to_vec(&digest).unwrap()),
        ("malformed_digest".into(), "$.content_digest".into())
    );
}

#[test]
fn sensitive_material_fails_validation_at_the_exact_path() {
    let mut value = manifest();
    value["cases"][0]["inputs"]["evidence"]["request"] = json!({
        "authorization": "Bearer abcdef"
    });
    let (code, path) = rejection(&sealed(value));
    assert_eq!(code, "sensitive_credential");
    assert_eq!(path, "$.cases[0].inputs.evidence.request.authorization");

    let mut value = manifest();
    value["cases"][0]["inputs"]["evidence"]["engine"] = json!("C:\\Users\\alex\\.codex\\x");
    let (code, _) = rejection(&sealed(value));
    assert_eq!(code, "sensitive_path");
}

#[test]
fn empty_cases_and_empty_case_id_are_rejected() {
    let mut value = manifest();
    value["cases"] = json!([]);
    assert_eq!(
        rejection(&sealed(value)),
        ("empty_cases".into(), "$.cases".into())
    );
    let mut value = manifest();
    value["cases"][0]["case_id"] = json!("");
    assert_eq!(
        rejection(&sealed(value)),
        ("empty_case_id".into(), "$.cases[0].case_id".into())
    );
}

#[test]
fn validate_accepts_an_already_parsed_manifest() {
    let mut value = manifest();
    let mut payload = value.clone();
    payload.as_object_mut().unwrap().remove("content_digest");
    value["content_digest"] = json!(jcs::sha256_hex(&payload).unwrap());
    assert!(validate(&value).is_ok());
    assert_eq!(dataset::RESERVED_KINDS, &["golden", "held-out"]);
}
