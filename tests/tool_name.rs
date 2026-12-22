// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Tool-name normalization (spec §5.1, RFC 0012 §4.7).
//!
//! The permission layer authorizes the normalized name, so every rule here is a security rule: a
//! call that cannot be normalized must fail closed, and two different tools must never collapse
//! onto one name.

use octog::contracts::errors::PermissionError;
use octog::kernel::tool_name::{MCP_WRAPPER_TOOL, normalize_tool_call, valid_segment};

fn normalize(
    name: Option<&str>,
    raw_input: Option<&str>,
) -> Result<(String, Option<String>), String> {
    normalize_tool_call(name, raw_input)
        .map(|tool| (tool.name, tool.mcp_server))
        .map_err(|error| error.to_string())
}

#[test]
fn wrapper_call_is_expanded_to_the_standard_name() {
    let (name, server) = normalize(
        Some(MCP_WRAPPER_TOOL),
        Some(r#"{"server":"filesystem","tool":"read_file","arguments":{"path":"/tmp/a"}}"#),
    )
    .expect("a well formed wrapper call normalizes");

    assert_eq!(name, "mcp__filesystem__read_file");
    assert_eq!(server.as_deref(), Some("filesystem"));
}

#[test]
fn the_alias_spellings_are_accepted_when_they_agree() {
    let (name, _) = normalize(
        Some(MCP_WRAPPER_TOOL),
        Some(r#"{"serverName":"github","toolName":"create_issue"}"#),
    )
    .expect("the camelCase spelling normalizes like the primary one");

    assert_eq!(name, "mcp__github__create_issue");
}

#[test]
fn disagreeing_spellings_are_rejected_instead_of_ranked() {
    let error = normalize(
        Some(MCP_WRAPPER_TOOL),
        Some(r#"{"server":"filesystem","serverName":"github","tool":"read_file"}"#),
    )
    .expect_err("two different servers must not be resolved by precedence");

    assert!(error.contains("disagree"), "unexpected reason: {error}");
}

#[test]
fn double_underscore_segments_are_rejected_to_prevent_collisions() {
    // `mcp__a__b__tool` is the same string for these two different calls; allowing either would
    // let one permission object stand for two tools.
    for raw in [
        r#"{"server":"a__b","tool":"tool"}"#,
        r#"{"server":"a","tool":"b__tool"}"#,
    ] {
        let error = normalize(Some(MCP_WRAPPER_TOOL), Some(raw))
            .expect_err("a segment containing `__` must be rejected");
        assert!(
            error.contains("not a valid MCP identifier"),
            "unexpected reason: {error}"
        );
    }
}

#[test]
fn illegal_characters_empty_and_overlong_segments_are_rejected() {
    let cases = [
        r#"{"server":"file system","tool":"read"}"#,
        r#"{"server":"../etc","tool":"read"}"#,
        r#"{"server":"","tool":"read"}"#,
        r#"{"server":"fs","tool":""}"#,
        &format!(r#"{{"server":"fs","tool":"{}"}}"#, "x".repeat(65)),
    ];
    for raw in cases {
        assert!(
            normalize(Some(MCP_WRAPPER_TOOL), Some(raw)).is_err(),
            "expected rejection for {raw}"
        );
    }
}

#[test]
fn malformed_arguments_and_missing_fields_are_rejected() {
    for raw in [
        None,
        Some("not json"),
        Some("[]"),
        Some(r#"{"server":"fs"}"#),
        Some(r#"{"tool":"read"}"#),
        Some(r#"{"server":1,"tool":"read"}"#),
    ] {
        assert!(
            normalize(Some(MCP_WRAPPER_TOOL), raw).is_err(),
            "expected rejection for {raw:?}"
        );
    }
}

#[test]
fn a_call_without_a_name_is_rejected() {
    let error = normalize(None, Some(r#"{"server":"fs","tool":"read"}"#))
        .expect_err("a nameless call cannot be authorized");

    assert!(
        error.contains("no programmatic name"),
        "unexpected reason: {error}"
    );
}

#[test]
fn ordinary_tools_keep_their_own_name() {
    let (name, server) =
        normalize(Some("Bash"), Some(r#"{"command":"ls"}"#)).expect("passes through");

    assert_eq!(name, "Bash");
    assert_eq!(server, None);
}

#[test]
fn segment_rules_match_the_documented_shape() {
    for ok in ["filesystem", "fs.read", "my-tool_1", "A", &"a".repeat(64)] {
        assert!(valid_segment(ok), "{ok} should be valid");
    }
    for bad in ["", "a b", "a/b", "a__b", &"a".repeat(65)] {
        assert!(!valid_segment(bad), "{bad} should be invalid");
    }
}

#[test]
fn normalization_failures_are_permission_errors_not_strings() {
    // The caller must be able to treat the failure as a hard denial without parsing a message.
    assert!(matches!(
        normalize_tool_call(Some(MCP_WRAPPER_TOOL), Some("{}")),
        Err(PermissionError::InvalidToolName { .. })
    ));
}
