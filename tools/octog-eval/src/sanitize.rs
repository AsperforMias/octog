// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Sensitive-data boundary shared by datasets and evidence reports (RFC 0015).
//!
//! The detector scope is explicit and conservative: it rejects credentials and tokens by
//! pattern, sensitive paths by well-known location, and raw prompt or model-output material by
//! structural position (any key whose name marks it as a transcript). An artifact that cannot be
//! proven safe is rejected rather than redacted, because a redacted artifact could no longer be
//! bound to the content that actually produced it.

use serde_json::Value;

/// The kinds of sensitive material the harness refuses to persist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensitiveKind {
    /// A credential or secret-bearing string (API keys, bearer tokens, private keys).
    Credential,
    /// A filesystem path pointing at private user state (home directories, key stores, agents).
    SensitivePath,
    /// A field that structurally holds a raw prompt or raw model output.
    RawTranscript,
}

impl SensitiveKind {
    /// Machine-readable reason code for this kind.
    pub fn code(self) -> &'static str {
        match self {
            SensitiveKind::Credential => "sensitive_credential",
            SensitiveKind::SensitivePath => "sensitive_path",
            SensitiveKind::RawTranscript => "sensitive_raw_transcript",
        }
    }
}

/// Keys whose presence alone marks an artifact as unsafe: they structurally hold raw prompt or
/// model-output material, which the harness must never persist.
const TRANSCRIPT_KEYS: &[&str] = &[
    "prompt",
    "prompts",
    "system_prompt",
    "systemprompt",
    "model_output",
    "modeloutput",
    "raw_prompt",
    "raw_model_output",
    "transcript",
    "messages",
    "completion",
    "response_text",
    "content",
];

/// Substrings (lowercase) that mark a string value as a credential or token.
const CREDENTIAL_PATTERNS: &[&str] = &[
    "sk-",
    "ghp_",
    "gho_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "akia",
    "-----begin",
    "bearer ",
    "api_key",
    "apikey",
    "password",
    "token",
];

/// Lowercase key names that structurally hold a credential or token. The value under such a
/// key is rejected whatever it looks like, because a JWT or opaque token matches no value
/// pattern. RFC 0015 names credentials and tokens explicitly; a key-name check is the only
/// way to catch arbitrary token formats.
const CREDENTIAL_KEYS: &[&str] = &[
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "api_key",
    "apikey",
    "secret",
    "password",
    "authorization",
];

/// Substrings (lowercase, separators normalized to `/`) that mark a string as a sensitive path.
const SENSITIVE_PATH_PATTERNS: &[&str] = &[
    "/home/",
    "/root/",
    "/users/",
    "~/.ssh",
    "~/.aws",
    "~/.config",
    "~/.gnupg",
    "~/.codex",
    "~/.claude",
    "/programdata/",
];

/// A detected sensitive item with the exact path of the offending value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensitiveHit {
    /// Exact path of the offending value.
    pub path: String,
    /// What was detected.
    pub kind: SensitiveKind,
}

/// Returns the first sensitive item found in `value`, or `None` when the artifact is safe.
///
/// Strings are inspected as credentials (lowercase) and as paths (lowercase, separators
/// normalized). Object keys are checked against the transcript list; a key that marks raw prompt
/// or model output fails closed regardless of its value.
pub fn find_sensitive(value: &Value) -> Option<SensitiveHit> {
    walk(value, "$")
}

fn walk(value: &Value, path: &str) -> Option<SensitiveHit> {
    match value {
        Value::String(text) => inspect_string(text, path),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(index, item)| walk(item, &format!("{path}[{index}]"))),
        Value::Object(map) => map.iter().find_map(|(key, item)| {
            let lowered_key = key.to_ascii_lowercase();
            if TRANSCRIPT_KEYS.contains(&lowered_key.as_str()) {
                return Some(SensitiveHit {
                    path: format!("{path}.{key}"),
                    kind: SensitiveKind::RawTranscript,
                });
            }
            if CREDENTIAL_KEYS.contains(&lowered_key.as_str()) {
                return Some(SensitiveHit {
                    path: format!("{path}.{key}"),
                    kind: SensitiveKind::Credential,
                });
            }
            walk(item, &format!("{path}.{key}"))
        }),
        _ => None,
    }
}

fn inspect_string(text: &str, path: &str) -> Option<SensitiveHit> {
    let lowered = text.to_ascii_lowercase();
    if CREDENTIAL_PATTERNS.iter().any(|p| lowered.contains(p)) {
        return Some(SensitiveHit {
            path: path.to_string(),
            kind: SensitiveKind::Credential,
        });
    }
    let path_form = lowered.replace('\\', "/");
    if SENSITIVE_PATH_PATTERNS
        .iter()
        .any(|p| path_form.contains(p))
    {
        return Some(SensitiveHit {
            path: path.to_string(),
            kind: SensitiveKind::SensitivePath,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{SensitiveKind, find_sensitive};

    #[test]
    fn detects_credential_patterns_and_sensitive_paths() {
        assert_eq!(
            find_sensitive(&json!({ "a": "token sk-abc123" })).map(|h| h.kind),
            Some(SensitiveKind::Credential)
        );
        assert_eq!(
            find_sensitive(&json!({ "a": "C:\\Users\\alex\\.ssh\\id_rsa" })).map(|h| h.kind),
            Some(SensitiveKind::SensitivePath)
        );
    }

    #[test]
    fn detects_raw_transcript_keys() {
        let hit = find_sensitive(&json!({ "case": { "prompt": "hello" } })).unwrap();
        assert_eq!(hit.path, "$.case.prompt");
        assert_eq!(hit.kind, SensitiveKind::RawTranscript);
    }

    #[test]
    fn detects_token_fields_and_jwt_values() {
        // RFC 0015 names `tokens` explicitly; a JWT value matches no key-based pattern.
        assert_eq!(
            find_sensitive(&json!({ "auth": { "token": "eyJhbGciOiJIUzI1NiJ9.e30.x" } }))
                .map(|h| h.kind),
            Some(SensitiveKind::Credential)
        );
        assert_eq!(
            find_sensitive(&json!({ "a": "refresh_token=abc" })).map(|h| h.kind),
            Some(SensitiveKind::Credential)
        );
    }

    #[test]
    fn accepts_ordinary_evidence() {
        assert!(find_sensitive(&json!({ "state": "WaitingApproval", "allowed": true })).is_none());
    }
}
