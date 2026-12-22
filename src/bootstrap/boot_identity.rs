// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Boot identity of the process (RFC 0269 §1).
//!
//! Every process start draws 128 random bits and renders them as 32 lowercase hex characters.
//! The value is constant for the process lifetime and is reported by `/healthz` so a supervisor can
//! tell the process it started from an older one answering on the same port. It is never persisted
//! and goes nowhere except logs.
//!
//! The Supervisor passes the identity it expects through the single allow-listed variable
//! `OCTOG_BOOT_ID`: when it is present and well-formed the value is adopted and nothing is
//! generated; any other spelling (or absence) generates a fresh identity.

use std::sync::LazyLock;

use thiserror::Error;

/// Environment variable carrying a Supervisor-assigned boot identity.
pub const ENV_BOOT_ID: &str = "OCTOG_BOOT_ID";

/// Number of hex characters in a boot identity (128 bits).
pub const BOOT_ID_HEX_LEN: usize = 32;

/// Number of hex characters in a full Git commit id.
const COMMIT_HEX_LEN: usize = 40;

/// Value of [`BUILD_COMMIT`] when the build did not receive a usable `OCTOG_COMMIT`.
pub const BUILD_COMMIT_UNKNOWN: &str = "unknown";

/// Commit the binary was built from, from the compile-time `OCTOG_COMMIT`.
///
/// The value is kept only when it is 40 lowercase hex characters; a short SHA, `git describe`
/// output or surrounding whitespace is reported as `unknown`, which the Supervisor treats as
/// unprovable (RFC 0269 §1 and E0 in §6).
pub const BUILD_COMMIT: &str = match option_env!("OCTOG_COMMIT") {
    Some(value) if is_commit_hex(value) => value,
    _ => BUILD_COMMIT_UNKNOWN,
};

/// The operating system entropy source failed, so no identity can be claimed.
#[derive(Debug, Error)]
#[error("the operating system entropy source failed: {source}")]
pub struct BootIdentityError {
    /// Underlying `getrandom` failure.
    #[from]
    source: getrandom::Error,
}

/// The identity of this process, drawn once on first use.
static BOOT_ID: LazyLock<Result<String, BootIdentityError>> =
    LazyLock::new(|| resolve(std::env::var(ENV_BOOT_ID).ok().as_deref(), generate));

/// Boot identity of this process, or the entropy failure that prevented one.
pub fn boot_id() -> Result<&'static str, &'static BootIdentityError> {
    BOOT_ID.as_deref()
}

/// Adopts `assigned` when it is a well-formed identity, otherwise returns what `generate` draws.
pub(crate) fn resolve(
    assigned: Option<&str>,
    generate: impl FnOnce() -> Result<String, BootIdentityError>,
) -> Result<String, BootIdentityError> {
    match assigned {
        Some(value) if is_boot_id_hex(value) => Ok(value.to_string()),
        // The variable name only: a malformed value is not ours to log.
        Some(_) => {
            tracing::warn!(
                variable = ENV_BOOT_ID,
                "ignored a malformed boot identity assignment; generating one"
            );
            generate()
        }
        None => generate(),
    }
}

fn generate() -> Result<String, BootIdentityError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0u8; BOOT_ID_HEX_LEN / 2];
    getrandom::fill(&mut bytes)?;
    let mut id = String::with_capacity(BOOT_ID_HEX_LEN);
    for byte in bytes {
        id.push(HEX[usize::from(byte >> 4)] as char);
        id.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    Ok(id)
}

const fn is_lower_hex(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if !(byte >= b'0' && byte <= b'9' || byte >= b'a' && byte <= b'f') {
            return false;
        }
        index += 1;
    }
    true
}

const fn is_boot_id_hex(value: &str) -> bool {
    value.len() == BOOT_ID_HEX_LEN && is_lower_hex(value)
}

const fn is_commit_hex(value: &str) -> bool {
    value.len() == COMMIT_HEX_LEN && is_lower_hex(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw() -> Result<String, BootIdentityError> {
        generate()
    }

    #[test]
    fn generated_identity_is_32_lowercase_hex() {
        let first = draw().expect("entropy");
        let second = draw().expect("entropy");
        assert!(is_boot_id_hex(&first), "{first}");
        assert!(is_boot_id_hex(&second), "{second}");
        assert_ne!(first, second, "two draws must differ");
    }

    #[test]
    fn well_formed_assignment_is_adopted_and_others_generate() {
        let assigned = "0123456789abcdef0123456789abcdef";
        assert_eq!(resolve(Some(assigned), draw).expect("entropy"), assigned);
        for rejected in [
            Some("0123456789ABCDEF0123456789ABCDEF"),
            Some("0123456789abcdef0123456789abcde"),
            Some(" 0123456789abcdef0123456789abcdef"),
            Some(""),
            None,
        ] {
            let value = resolve(rejected, draw).expect("entropy");
            assert!(is_boot_id_hex(&value), "{rejected:?} → {value}");
            assert_ne!(value, assigned);
        }
    }

    #[test]
    fn process_identity_is_drawn_once() {
        let first = boot_id().expect("entropy");
        assert_eq!(first, boot_id().expect("entropy"));
        assert!(is_boot_id_hex(first), "{first}");
    }

    #[test]
    fn build_commit_is_full_hex_or_unknown() {
        assert!(BUILD_COMMIT == BUILD_COMMIT_UNKNOWN || is_commit_hex(BUILD_COMMIT));
        assert!(is_commit_hex("0123456789abcdef0123456789abcdef01234567"));
        for rejected in [
            "0123456789abcdef",
            "0123456789ABCDEF0123456789ABCDEF01234567",
            "0123456789abcdef0123456789abcdef01234567-dirty",
            "",
        ] {
            assert!(!is_commit_hex(rejected), "{rejected}");
        }
    }
}
