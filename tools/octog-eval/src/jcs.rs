// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! RFC 8785 JSON Canonicalization Scheme (JCS) encoding and SHA-256 digests.
//!
//! The product crate keeps its own bounded canonical encoder (`src/kernel/json_digest.rs`); this
//! module implements the full RFC 8785 data model required by RFC 0015, including
//! `Number.prototype.toString` serialization for non-integers (section 3.2.2.3) and the
//! ECMAScript string escaping rules (section 3.2.2.2).

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// A value that is outside the RFC 8785 data model and therefore cannot be canonicalized.
#[derive(Debug, PartialEq, Eq)]
pub enum JcsError {
    /// The payload contains a non-finite number (`NaN` or `Infinity`).
    NonFinite { path: String },
    /// The payload contains a number that is finite but not representable as IEEE 754 binary64
    /// (for example a u64 above 2^53 or an i64 below -2^53).
    Unrepresentable { path: String },
}

impl std::fmt::Display for JcsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JcsError::NonFinite { path } => write!(
                f,
                "non-finite number at `{path}`: RFC 8785 rejects NaN and Infinity"
            ),
            JcsError::Unrepresentable { path } => write!(
                f,
                "number at `{path}` is not exactly representable as IEEE 754 binary64"
            ),
        }
    }
}

impl std::error::Error for JcsError {}

/// Serializes `value` per RFC 8785 and returns the UTF-8 bytes.
///
/// Object keys are sorted by UTF-16 code units (RFC 8785 section 3.2.3), strings use ECMAScript
/// single-character escapes and a lowercase `\uXXXX` form, and numbers follow
/// `Number.prototype.toString`. Non-finite numbers are rejected before serialization.
pub fn canonicalize(value: &Value) -> Result<Vec<u8>, JcsError> {
    let mut out = Vec::new();
    write_value(value, "", &mut out)?;
    Ok(out)
}

/// Returns the lowercase hex SHA-256 of the RFC 8785 canonical form of `value`.
pub fn sha256_hex(value: &Value) -> Result<String, JcsError> {
    Ok(Sha256::digest(canonicalize(value)?)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn write_value(value: &Value, path: &str, out: &mut Vec<u8>) -> Result<(), JcsError> {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::String(text) => write_string(text, out),
        Value::Number(number) => write_number(number, path, out)?,
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_value(item, &format!("{path}[{index}]"), out)?;
            }
            out.push(b']');
        }
        Value::Object(map) => write_object(map, path, out)?,
    }
    Ok(())
}

fn write_object(map: &Map<String, Value>, path: &str, out: &mut Vec<u8>) -> Result<(), JcsError> {
    out.push(b'{');
    let mut keys: Vec<&String> = map.keys().collect();
    // RFC 8785 3.2.3: sort on UTF-16 code units. UTF-8 byte order diverges from UTF-16 order
    // only for keys with supplementary-plane characters (U+10000..U+10FFFF), which encode as a
    // surrogate pair in UTF-16 and four bytes in UTF-8.
    keys.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    for (index, key) in keys.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        write_string(key, out);
        out.push(b':');
        write_value(&map[*key], &format!("{path}.{key}"), out)?;
    }
    out.push(b'}');
    Ok(())
}

/// Writes an ECMAScript-compatible JSON string: two-character escapes for the short set and
/// `\u00XX` for the remaining control characters.
pub fn write_string(text: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    for ch in text.chars() {
        match ch {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\u{8}' => out.extend_from_slice(b"\\b"),
            '\u{c}' => out.extend_from_slice(b"\\f"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            c if (c as u32) < 0x20 => {
                out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes())
            }
            c => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    out.push(b'"');
}

fn write_number(
    number: &serde_json::Number,
    path: &str,
    out: &mut Vec<u8>,
) -> Result<(), JcsError> {
    // RFC 8785 numbers are IEEE 754 binary64. An integer outside the exact range must be
    // rejected rather than silently rounded: its canonical form would not round-trip.
    if let Some(value) = number.as_i64() {
        // A cast that rounds would not round-trip, so the integer is outside the data model.
        if (value as f64) as i64 != value {
            return Err(JcsError::Unrepresentable {
                path: path.to_string(),
            });
        }
        out.extend_from_slice(value.to_string().as_bytes());
        return Ok(());
    }
    if let Some(value) = number.as_u64() {
        if (value as f64) as u64 != value {
            return Err(JcsError::Unrepresentable {
                path: path.to_string(),
            });
        }
        out.extend_from_slice(value.to_string().as_bytes());
        return Ok(());
    }
    match number.as_f64() {
        Some(value) if value.is_finite() => {
            if value == 0.0 {
                // RFC 8785: negative zero serializes as `0`.
                out.push(b'0');
            } else {
                out.extend_from_slice(es_number_to_string(value).as_bytes());
            }
            Ok(())
        }
        Some(_) => Err(JcsError::NonFinite {
            path: path.to_string(),
        }),
        None => Err(JcsError::Unrepresentable {
            path: path.to_string(),
        }),
    }
}

/// Serializes a finite non-zero binary64 as ECMAScript `Number.prototype.toString`
/// (RFC 8785 section 3.2.2.3). Rust's shortest round-trip digits are the same digits ECMAScript
/// produces; this function only selects the notation: plain decimal for exponents in
/// `[-6, 20]`, otherwise `d.ddde+XX` / `d.ddde-XX` with no zero padding.
fn es_number_to_string(value: f64) -> String {
    // `<mantissa>e<exp>` with the mantissa in [1, 10): "1.5e-7", "1e30". A negative value keeps
    // its sign on the mantissa ("-1.5e-7"), so the sign is peeled off first.
    let scientific = format!("{value:e}");
    let (sign, unsigned) = match scientific.strip_prefix('-') {
        Some(rest) => ("-", rest.to_string()),
        None => ("", scientific),
    };
    let (mantissa, exponent) = unsigned.split_once('e').expect("exponent form");
    let exponent: i32 = exponent.parse().expect("signed integer exponent");
    // Significant digits without the decimal point ("1.5" -> "15") and the position of the
    // decimal point relative to the start of those digits (123 -> k=3; 0.15 -> k=0).
    let significant: String = mantissa.chars().filter(|c| *c != '.').collect();
    let point = exponent + 1;
    let render = |text: String| format!("{sign}{text}");
    if (-6..=20).contains(&exponent) {
        if point <= 0 {
            format!("0.{}{significant}", "0".repeat((-point) as usize))
        } else if (point as usize) >= significant.len() {
            format!(
                "{significant}{}",
                "0".repeat(point as usize - significant.len())
            )
        } else {
            let split = point as usize;
            format!(
                "{}.{}{significant}",
                &significant[..split],
                &significant[split..]
            )
        }
    } else {
        let body = if significant.len() == 1 {
            significant.clone()
        } else {
            format!("{}.{}", &significant[..1], &significant[1..])
        };
        if exponent >= 0 {
            render(format!("{body}e+{exponent}"))
        } else {
            render(format!("{body}e{exponent}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{canonicalize, sha256_hex};

    #[test]
    fn rfc8785_appendix_b_unicode_examples() {
        // RFC 8785 Appendix B.1: keys sort on UTF-16 code units, so U+1D400 precedes U+1D401
        // (a UTF-8 byte sort would put U+1D401 first because of its trailing byte).
        let value = json!({
            "k\u{1d401}": "\u{6}",
            "k\u{1d400}": "ሴ"
        });
        let canonical = String::from_utf8(canonicalize(&value).unwrap()).unwrap();
        assert_eq!(canonical, "{\"k𝐀\":\"ሴ\",\"k𝐁\":\"\\u0006\"}");
    }

    #[test]
    fn rfc8785_appendix_b_numbers() {
        // RFC 8785 Appendix B.2 (the subset serde_json can represent without precision loss).
        let value = json!({
            "numbers": [1.0, 2.00, 34.00, 1e30, 1.5e-7, 50.0, 1e27, 10.0, 0.1, 1.0e-9]
        });
        let canonical = String::from_utf8(canonicalize(&value).unwrap()).unwrap();
        assert_eq!(
            canonical,
            r#"{"numbers":[1,2,34,1e+30,1.5e-7,50,1e+27,10,0.1,1e-9]}"#
        );
    }

    #[test]
    fn plain_notation_boundaries() {
        // 1e-6 is the smallest magnitude printed in plain form; 1e21 is the smallest printed
        // in exponent form (ECMAScript thresholds).
        assert_eq!(es_number_to_string(1e-6), "0.000001");
        assert_eq!(es_number_to_string(1.5e-6), "0.0000015");
        assert_eq!(es_number_to_string(1e21), "1e+21");
        assert_eq!(
            es_number_to_string(123456789012345680000.0),
            "123456789012345680000"
        );
        assert_eq!(es_number_to_string(-1.5e-7), "-1.5e-7");
        assert_eq!(es_number_to_string(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(
            es_number_to_string(1.7976931348623157e308),
            "1.7976931348623157e+308"
        );
    }

    #[test]
    fn safe_integer_limits_are_accepted_and_unsafe_are_rejected() {
        let ok = json!({ "big": 9_007_199_254_740_992u64 });
        assert_eq!(canonicalize(&ok).unwrap(), br#"{"big":9007199254740992}"#);
        // 2^53 + 1 cannot be represented exactly as binary64; the fail-closed answer is an
        // error, never a silently rounded integer.
        let too_big = json!({ "big": 9_007_199_254_740_993u64 });
        assert!(canonicalize(&too_big).is_err());
        let too_negative = json!({ "n": -9_007_199_254_740_993i64 });
        assert!(canonicalize(&too_negative).is_err());
    }

    #[test]
    fn negative_zero_serializes_as_zero() {
        let value = json!({ "neg": -0.0, "pos": 0.0 });
        assert_eq!(canonicalize(&value).unwrap(), br#"{"neg":0,"pos":0}"#);
    }

    #[test]
    fn control_characters_use_lowercase_hex_escapes() {
        let value = json!({ "ctl": "\u{1f}\u{7f}\t" });
        // Only U+0000..U+001F are escaped; U+007F is kept raw, as ECMAScript does.
        let canonical = String::from_utf8(canonicalize(&value).unwrap()).unwrap();
        assert_eq!(canonical, "{\"ctl\":\"\\u001f\u{7f}\\t\"}");
    }

    #[test]
    fn digest_is_stable_across_key_order_and_formatting() {
        let a = json!({"b": 1, "a": [1.0, 2.5], "c": {"y": "z", "x": null}});
        let b = json!({"c": {"x": null, "y": "z"}, "a": [1, 2.5], "b": 1});
        assert_eq!(sha256_hex(&a).unwrap(), sha256_hex(&b).unwrap());
        assert_eq!(sha256_hex(&a).unwrap().len(), 64);
    }

    use super::es_number_to_string;
}
