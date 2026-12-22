// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Tool-name normalization (spec §5.1, RFC 0012 §4.7).
//!
//! An ACP agent may expose MCP tools through a single wrapper tool, `call_mcp_tool`, whose
//! structured arguments name the real server and tool. Permission decisions must never use that
//! wrapper name, and must never use an unvalidated string built from the raw arguments: either
//! would let an agent address a different tool than the one that was authorized.
//!
//! This module is the only place that turns a wrapper call into `mcp__<server>__<tool>`, and it is
//! IO-free so the rules can be tested exhaustively.

use serde_json::Value;

use crate::contracts::errors::PermissionError;

/// Name of the ACP wrapper tool that forwards calls to an MCP server.
pub const MCP_WRAPPER_TOOL: &str = "call_mcp_tool";

/// Longest accepted `server` / `tool` segment.
///
/// Bounded so a normalized name stays a usable map key and log field, and so a pathological input
/// cannot be used to exhaust memory in the audit path.
const MAX_SEGMENT_LEN: usize = 64;

/// The name a permission decision must use, plus the MCP server it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedTool {
    /// Name to authorize: either an ordinary tool name or `mcp__<server>__<tool>`.
    pub name: String,
    /// MCP server owning the tool, when the call went through the wrapper.
    pub mcp_server: Option<String>,
}

/// Normalizes one tool call for the permission layer.
///
/// - a call whose name is not the MCP wrapper keeps its own name (there is nothing to expand);
/// - a wrapper call must carry `server` and `tool` as JSON strings, either directly or under the
///   `serverName` / `toolName` aliases, and each segment must pass [`valid_segment`];
/// - everything else is an error, and the caller must treat it as a hard denial.
pub fn normalize_tool_call(
    name: Option<&str>,
    raw_input: Option<&str>,
) -> Result<NormalizedTool, PermissionError> {
    let Some(name) = name else {
        // Without a programmatic name there is nothing to authorize, and guessing from the title
        // would authorize a string the agent chose freely.
        return Err(PermissionError::InvalidToolName {
            name: "<missing>".to_string(),
            reason: "tool call carries no programmatic name".to_string(),
        });
    };

    if !name.eq_ignore_ascii_case(MCP_WRAPPER_TOOL) {
        return Ok(NormalizedTool {
            name: name.to_string(),
            mcp_server: None,
        });
    }

    let (server, tool) = parse_wrapper_arguments(raw_input)?;
    for (segment, label) in [(&server, "server"), (&tool, "tool")] {
        if !valid_segment(segment) {
            return Err(PermissionError::InvalidToolName {
                name: format!("{MCP_WRAPPER_TOOL}({label}={segment})"),
                reason: format!("{label} segment is not a valid MCP identifier"),
            });
        }
    }

    Ok(NormalizedTool {
        name: format!("mcp__{server}__{tool}"),
        mcp_server: Some(server),
    })
}

/// Extracts `server` and `tool` from the wrapper's structured arguments.
///
/// Two spellings are accepted because adapters disagree; accepting both is only safe while a
/// disagreement is an error, so `server` and `serverName` must not contradict each other.
fn parse_wrapper_arguments(raw_input: Option<&str>) -> Result<(String, String), PermissionError> {
    let Some(raw) = raw_input else {
        return Err(invalid_arguments("wrapper call carries no arguments"));
    };
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| invalid_arguments(&format!("arguments are not JSON: {error}")))?;
    let Value::Object(map) = value else {
        return Err(invalid_arguments("arguments are not a JSON object"));
    };

    let server = pick(&map, "server", "serverName")?;
    let tool = pick(&map, "tool", "toolName")?;
    Ok((server, tool))
}

/// Reads one logical field, accepting the primary key or its alias but never both disagreeing.
fn pick(
    map: &serde_json::Map<String, Value>,
    primary: &str,
    alias: &str,
) -> Result<String, PermissionError> {
    let read = |key: &str| -> Result<Option<String>, PermissionError> {
        match map.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(invalid_arguments(&format!("`{key}` is not a string"))),
        }
    };

    let first = read(primary)?;
    let second = read(alias)?;
    match (first, second) {
        (Some(a), Some(b)) if a != b => Err(invalid_arguments(&format!(
            "`{primary}` and `{alias}` disagree"
        ))),
        (Some(value), _) | (None, Some(value)) => Ok(value),
        (None, None) => Err(invalid_arguments(&format!("`{primary}` is missing"))),
    }
}

fn invalid_arguments(reason: &str) -> PermissionError {
    PermissionError::InvalidToolName {
        name: MCP_WRAPPER_TOOL.to_string(),
        reason: reason.to_string(),
    }
}

/// Whether `segment` is usable inside `mcp__<server>__<tool>`.
///
/// Beyond spec §5.1's character class this rejects `__`: with `server = "a__b"`,
/// `mcp__a__b__tool` and `server = "a"`, `tool = "b__tool"` would produce the same name, so two
/// different tools would share one permission object.
pub fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= MAX_SEGMENT_LEN
        && !segment.contains("__")
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}
