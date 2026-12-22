// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! `octog-eval`: the dev-only Phase 24 evaluation harness (RFC 0015).
//!
//! The harness runs versioned regression datasets through deterministic graders and writes
//! immutable evidence reports bound to exact provenance. It measures and reports; it never
//! grants release approval, modifies agent behavior, bypasses Permission Handler / Approval /
//! Operation Ledger, or adds a production runtime dependency.

#![forbid(unsafe_code)]

pub mod dataset;
pub mod grader;
pub mod jcs;
pub mod report;
pub mod run;
pub mod sanitize;

/// A structured validation or execution failure with a precise path into the offending value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalError {
    /// Exact path of the offending value, for example `cases[2].origin`.
    pub path: String,
    /// Machine-readable reason code.
    pub code: String,
    /// Human-readable detail.
    pub message: String,
}

impl EvalError {
    /// Creates an error.
    pub fn new(
        path: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for EvalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({} at `{}`)", self.message, self.code, self.path)
    }
}

impl std::error::Error for EvalError {}

pub type EvalResult<T> = Result<T, EvalError>;
