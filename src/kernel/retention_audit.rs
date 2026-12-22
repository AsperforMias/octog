// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Pure sanitization and cursor rules for the Phase 16 audit projection.

use sha2::{Digest, Sha256};

use crate::contracts::errors::StorageError;

/// Opaque cursor token length in bytes.
const CURSOR_TOKEN_LENGTH: usize = 64;

/// Returns the lowercase SHA-256 digest used by the sanitized audit projection.
///
/// Digest text is not evidence and does not identify a raw target path.
pub fn retention_audit_digest(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Creates an opaque cursor token for a stable ordering key.
pub fn retention_audit_cursor_token(attempt_id: &str) -> String {
    retention_audit_digest(&format!("octog:retention-audit-cursor:{attempt_id}"))
}

/// Validates the opaque cursor token format without revealing its ordering key.
pub fn validate_retention_audit_cursor_token(token: &str) -> Result<(), StorageError> {
    if token.len() != CURSOR_TOKEN_LENGTH
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    {
        return Err(StorageError::PreconditionFailed {
            reason: "retention audit cursor token is invalid".to_owned(),
        });
    }
    Ok(())
}
