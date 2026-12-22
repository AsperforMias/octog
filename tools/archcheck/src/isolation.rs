// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Test isolation check for integration tests (spec §3.3).
//!
//! Two high-value rules are enforced over the integration test sources (`tests/` and
//! `crates/*/tests/`):
//!
//! - TI-1: tests must not target the user's default data directory (`~/.octog/...` or the
//!   environment variables that resolve to it) and must not call home-directory APIs to build a
//!   path.
//! - TI-2: a test file that touches SQLite, Worktree or Artifacts must create its working
//!   directories with `tempfile::TempDir` / `tempfile::tempdir`.
//!
//! Violations name the repository-relative file and line so CI points at the exact test to fix.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::{Outcome, line_of, literal_spans, strip_non_code};

/// Prefixes that resolve to the user's default data directory outside a temporary root.
const FORBIDDEN_LITERAL_PREFIXES: &[&str] = &[
    "~/.octog",
    "~\\.octog",
    "$HOME/.octog",
    "${HOME}/.octog",
    "%USERPROFILE%/.octog",
    "%USERPROFILE%\\.octog",
];

/// Calls and environment reads that derive a path from the developer's real home directory.
fn home_api_regex() -> &'static Regex {
    static REGEX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\b(?:std::env::)?home_dir\s*\(|\bdirs::home_dir\b|\bdirs::data_dir\b"#)
            .expect("valid home API regex")
    });
    &REGEX
}

fn home_env_regex() -> &'static Regex {
    static REGEX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?:^|[^\w])(env::var(?:_os)?|std::env::var(?:_os)?)\(\s*"(?:HOME|USERPROFILE)"\s*\)"#,
        )
        .expect("valid home environment regex")
    });
    &REGEX
}

/// APIs that require isolated temporary directories in tests (spec §3.3).
fn isolation_trigger_regex() -> &'static Regex {
    static REGEX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"\bsqlx::|\bSqlite[A-Za-z0-9_]*\b|\bstorage::sqlite\b|\bGitWorktreeAdapter\b|\bWorktreePort\b|\badapters::worktree\b|\bArtifactStore\b|\bartifact_dir\b"#,
        )
        .expect("valid isolation trigger regex")
    });
    &REGEX
}

/// Evidence that a test creates a temporary directory through `tempfile`.
fn tempdir_regex() -> &'static Regex {
    static REGEX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\bTempDir\b|\btempdir(?:_in)?\b|\btempfile\b").expect("valid tempdir regex")
    });
    &REGEX
}

/// Runs the test isolation check against `root`.
///
/// Scans every `.rs` file under `tests/` and `crates/*/tests/`, in sorted order.
pub fn run(root: &Path) -> Outcome {
    let files = test_files(root);
    if files.is_empty() {
        return Outcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "no test files found under tests/ or crates/*/tests/\n".to_string(),
        };
    }

    let mut violations = Vec::new();
    for path in &files {
        let relative = relative_path(root, path);
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) => {
                return Outcome {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("cannot read {relative}: {error}\n"),
                };
            }
        };
        let code = strip_non_code(&text);
        check_forbidden_literals(&text, &relative, &mut violations);
        check_home_api(&code, &relative, &mut violations);
        check_home_env(&text, &code, &relative, &mut violations);
        check_tempdir_requirement(&code, &relative, &mut violations);
    }

    if violations.is_empty() {
        return Outcome {
            exit_code: 0,
            stdout: format!(
                "test isolation check passed: {} test files checked\n",
                files.len()
            ),
            stderr: String::new(),
        };
    }

    let mut stderr = format!(
        "test isolation check failed: {} violation(s)\n\n",
        violations.len()
    );
    for violation in &violations {
        stderr.push_str("  - ");
        stderr.push_str(violation);
        stderr.push('\n');
    }
    Outcome {
        exit_code: 1,
        stdout: String::new(),
        stderr,
    }
}

/// TI-1: string literals naming the user's default data directory.
fn check_forbidden_literals(text: &str, relative: &str, violations: &mut Vec<String>) {
    for (start, end) in literal_spans(text) {
        let Some(content) = string_literal_content(&text[start..end]) else {
            continue;
        };
        let trimmed = content.trim();
        if let Some(prefix) = FORBIDDEN_LITERAL_PREFIXES
            .iter()
            .find(|prefix| trimmed.starts_with(**prefix))
        {
            violations.push(format!(
                "{relative}:{}: test isolation rule TI-1: test must not use the default data directory (`{prefix}`)",
                line_of(text, start)
            ));
        }
    }
}

/// TI-1: calls that read the developer's home directory to construct a path.
fn check_home_api(code: &str, relative: &str, violations: &mut Vec<String>) {
    let regex = home_api_regex();
    for found in regex.find_iter(code) {
        violations.push(format!(
            "{relative}:{}: test isolation rule TI-1: test must not derive a path from the user's home directory (`{}`)",
            line_of(code, found.start()),
            found.as_str().trim()
        ));
    }
}

/// TI-1: string arguments that read the developer's home directory from the environment.
///
/// The argument is a literal, so the match is taken from raw source but accepted only when its
/// call path survives literal and comment stripping. That covers real calls without treating a
/// comment or raw-string example as code.
fn check_home_env(text: &str, code: &str, relative: &str, violations: &mut Vec<String>) {
    let regex = home_env_regex();
    for found in regex.captures_iter(text) {
        let Some(call) = found.get(1) else {
            continue;
        };
        if !code.as_bytes()[call.start()].is_ascii_alphabetic() {
            continue;
        }
        violations.push(format!(
            "{relative}:{}: test isolation rule TI-1: test must not derive a path from the user's home directory (`{}`)",
            line_of(text, found.get(0).unwrap().start()),
            found.get(0).unwrap().as_str().trim_start()
        ));
    }
}

/// TI-2: files touching SQLite, Worktree or Artifacts must use a temporary directory.
fn check_tempdir_requirement(code: &str, relative: &str, violations: &mut Vec<String>) {
    let Some(trigger) = isolation_trigger_regex().find(code) else {
        return;
    };
    if tempdir_regex().is_match(code) {
        return;
    }
    violations.push(format!(
        "{relative}:{}: test isolation rule TI-2: test touches SQLite/Worktree/Artifacts (`{}`) without `tempfile::TempDir`",
        line_of(code, trigger.start()),
        trigger.as_str()
    ));
}

/// Every `.rs` file under `tests/` and `crates/*/tests/`, sorted for stable output.
fn test_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_rs(&root.join("tests"), &mut files);
    if let Ok(entries) = std::fs::read_dir(root.join("crates")) {
        for entry in entries.flatten() {
            let crate_dir = entry.path();
            if crate_dir.is_dir() {
                collect_rs(&crate_dir.join("tests"), &mut files);
            }
        }
    }
    files.sort_by(|left, right| left.to_string_lossy().cmp(&right.to_string_lossy()));
    files
}

fn collect_rs(dir: &Path, files: &mut Vec<PathBuf>) {
    if !dir.is_dir() {
        return;
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
}

fn relative_path(root: &Path, path: &Path) -> String {
    let stripped = path.strip_prefix(root).unwrap_or(path);
    stripped
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// The content of a string literal, or `None` for a character literal.
fn string_literal_content(raw: &str) -> Option<&str> {
    let bytes = raw.as_bytes();
    let mut index = 0usize;
    if bytes.len() > 1
        && matches!(bytes[index], b'b' | b'c')
        && matches!(bytes[index + 1], b'"' | b'r' | b'\'')
    {
        index += 1;
    }
    if bytes.get(index) == Some(&b'r') {
        let mut probe = index + 1;
        let mut hashes = 0usize;
        while probe < bytes.len() && bytes[probe] == b'#' {
            hashes += 1;
            probe += 1;
        }
        if bytes.get(probe) != Some(&b'"') {
            return None;
        }
        let closing = format!("\"{}", "#".repeat(hashes));
        if !raw.ends_with(&closing) {
            return None;
        }
        let start = probe + 1;
        let end = raw.len() - closing.len();
        return (start <= end).then_some(&raw[start..end]);
    }
    if bytes.get(index) == Some(&b'"') && raw.len() >= index + 2 {
        return Some(&raw[index + 1..raw.len() - 1]);
    }
    None
}
