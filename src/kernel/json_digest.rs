// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Canonical JSON encoding and SHA-256 digests.
//!
//! Canonicalization is deterministic and independent of Rust's floating-point formatting:
//! JSON numbers must be pre-encoded as decimal strings using the system that produced them.
//! Integers use no exponent or trailing `.0`; non-integers are bounded decimal forms already
//! agreed by both producer and consumer. Strings use Rust JSON escaping, with non-ASCII
//! characters kept as UTF-8.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Canonicalizes JSON by sorting object keys by their UTF-8 bytes and preserving arrays.
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => Value::String(text.clone()).to_string(),
        Value::Array(items) => {
            let encoded = items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",");
            format!("[{encoded}]")
        }
        Value::Object(map) => {
            let mut keys = map.keys().collect::<Vec<_>>();
            keys.sort_unstable();
            let members = keys
                .iter()
                .map(|key| {
                    let encoded_key = Value::String((*key).clone()).to_string();
                    format!("{encoded_key}:{}", canonical_json(&map[*key]))
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{members}}}")
        }
    }
}

/// Canonicalizes JSON and returns its lowercase SHA-256 digest.
pub fn canonical_sha256(value: &Value) -> String {
    let digest = Sha256::digest(canonical_json(value).as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{canonical_json, canonical_sha256};

    #[test]
    fn object_keys_are_sorted_by_utf8_bytes() {
        let value = json!({"b": 1, "a": {"z": [true, null], "A": "x"}, "C": false});
        assert_eq!(
            canonical_json(&value),
            r#"{"C":false,"a":{"A":"x","z":[true,null]},"b":1}"#
        );
    }

    #[test]
    fn strings_and_numbers_use_fixed_boundaries() {
        let value = json!({"text": "line\nunicode😀", "integer": -12, "decimal": 1.25});
        assert_eq!(
            canonical_json(&value),
            r#"{"decimal":1.25,"integer":-12,"text":"line\nunicode😀"}"#
        );
    }

    #[test]
    fn digest_matches_the_golden_vector_and_is_deterministic() {
        let value = json!({"args": {"path": "workspace", "mode": 2}, "task": "restore"});
        let canonical = canonical_json(&value);
        assert_eq!(
            canonical,
            r#"{"args":{"mode":2,"path":"workspace"},"task":"restore"}"#
        );
        let digest = canonical_sha256(&value);
        assert_eq!(digest.len(), 64);
        assert_eq!(
            digest,
            canonical_sha256(&json!({"task":"restore","args":{"mode":2,"path":"workspace"}}))
        );
        assert_eq!(
            digest,
            "3dab7544dbace415118457b933e5bb733b74751d74c5de4bd548cf986e451754"
        );
    }
}
