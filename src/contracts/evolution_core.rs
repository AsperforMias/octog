// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Core core-change Ports (RFC 0268 section 4).
//!
//! The runtime Core pipeline orchestrates the ledger, a Worktree Port and a gate runner; Git,
//! the file system and `cargo` stay behind these Ports in the adapter layer (spec §3.2
//! dependency direction). Nothing here can reach the default branch: the Worktree Port only
//! ever operates on `evolution/<request_id>` and on the Worktree checked out from it.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

/// Branch prefix of every Core Worktree; the request id completes the name.
pub const CORE_BRANCH_PREFIX: &str = "evolution/";

/// Tool name of the Operation the approval ticket authorizes: recording `Applied`.
pub const CORE_OPERATION_TOOL: &str = "evolution_core_apply";

/// Path prefixes that stay forbidden for Core even when configured (RFC 0268 section 4).
///
/// The Supervisor crate is reserved for Phase 22; the archcheck fixtures pin the Phase 21
/// gate phase and must not be rewritten by the process they gate.
pub const FORBIDDEN_CORE_PATHS: [&str; 7] = [
    "crates/octog-supervisor",
    "tools/archcheck/tests/fixtures/v55_",
    "tools/archcheck/tests/fixtures/v56_",
    "tools/archcheck/tests/fixtures/v57_",
    "tools/archcheck/tests/fixtures/v58_",
    "tools/archcheck/tests/fixtures/v59_",
    "tools/archcheck/tests/fixtures/v6",
];

/// Whether `path` is a Supervisor path, sits inside one, or covers one.
///
/// Paths are compared component by component on both platforms (separators and letter case
/// carry no meaning), so `crates/octog-supervisor-tools` is not a Supervisor path while
/// `crates\Octog-Supervisor\src` is. The last component of the entry matches the candidate's
/// component when both are equal, when the entry ends in `_` and is a prefix of it (`v55_`
/// for `v55_phase21_allowlist`), or when the candidate continues with a `_`-separated part
/// (`v6` for `v61_phase22`); `v54_x` therefore stays allowed. A configured prefix is forbidden
/// when it covers a Supervisor path or sits inside one.
pub fn covers_forbidden_core_path(path: &str) -> bool {
    let normalized = normalize_repo_path(path);
    let components: Vec<&str> = normalized
        .split('/')
        .filter(|component| !component.is_empty())
        .collect();
    FORBIDDEN_CORE_PATHS.iter().any(|forbidden| {
        let forbidden: Vec<&str> = forbidden.split('/').collect();
        has_component_prefix(&components, &forbidden)
            || has_component_prefix(&forbidden, &components)
    })
}

/// Whether `candidate` starts with `prefix`, component by component. The last prefix
/// component matches exactly, as a prefix when it ends in `_`, or when the candidate's
/// component continues with a `_`-separated part.
fn has_component_prefix(candidate: &[&str], prefix: &[&str]) -> bool {
    let Some((last, head)) = prefix.split_last() else {
        return false;
    };
    let Some(component) = candidate.get(head.len()) else {
        return false;
    };
    let matches_last = component == last
        || (last.ends_with('_') && component.starts_with(last))
        || component
            .strip_prefix(last)
            .is_some_and(|rest| rest.contains('_'));
    candidate.len() >= prefix.len() && candidate[..head.len()] == *head && matches_last
}

/// Normalizes a repository-relative path for lexical comparison: `/` separators, no
/// empty or `.` segments (so `crates/./x` is seen as `crates/x`), lowercase. `..` is not
/// resolved here; the policy refuses it on the raw path.
fn normalize_repo_path(path: &str) -> String {
    path.replace('\\', "/")
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<&str>>()
        .join("/")
        .to_ascii_lowercase()
}

/// Outcome of the Core path policy for one touched path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathPolicyVerdict {
    /// The path matches one allowed prefix and no forbidden one.
    Allowed,
    /// The path is absolute, empty, contains `..` or NUL, or escapes the repository root.
    Malformed,
    /// The path is a Supervisor path; always refused, whatever the configuration says.
    Forbidden,
    /// The path matches no configured allowed prefix.
    NotAllowed,
}

/// Decides whether one repository-relative path may be touched by a Core patch.
pub fn check_path_policy(path: &str, allowed_paths: &[String]) -> PathPolicyVerdict {
    let normalized = normalize_repo_path(path);
    let bytes = path.as_bytes();
    // Lexical on every platform: a leading separator or a drive prefix is absolute, whether
    // or not the host `Path` agrees.
    let absolute = path.starts_with(['/', '\\'])
        || (bytes.len() >= 2 && bytes[1] == b':')
        || Path::new(path).is_absolute();
    if path.is_empty()
        || path.contains('\0')
        // A lossy decode of a non-UTF-8 name: the policy cannot vet what it cannot read.
        || path.contains('\u{FFFD}')
        || absolute
        || path.split(['/', '\\']).any(|segment| segment == "..")
        || normalized.is_empty()
        || normalized == ".git"
        || normalized.starts_with(".git/")
    {
        return PathPolicyVerdict::Malformed;
    }
    if covers_forbidden_core_path(path) {
        return PathPolicyVerdict::Forbidden;
    }
    let allowed = allowed_paths.iter().any(|prefix| {
        let prefix = normalize_repo_path(prefix);
        !prefix.is_empty()
            && (normalized == prefix || normalized.starts_with(&format!("{prefix}/")))
    });
    if allowed {
        PathPolicyVerdict::Allowed
    } else {
        PathPolicyVerdict::NotAllowed
    }
}

/// Failures of the Core Worktree steps.
///
/// Variants name the Git operation, never its output: stderr can contain full paths and is
/// therefore not carried into errors that may reach the audit ledger.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreWorktreeError {
    /// `worktree_root/<request_id>` already exists; nothing was created.
    #[error("worktree directory already exists")]
    AlreadyExists,
    /// A Git command failed.
    #[error("git {0} failed")]
    Git(&'static str),
    /// The patch does not apply to the Worktree.
    #[error("patch does not apply")]
    PatchRejected,
    /// `git apply` failed for a reason other than a rejected hunk (for example a write
    /// error); the pre-call state was restored.
    #[error("patch could not be written")]
    PatchWriteFailed,
    /// A path Git listed cannot be represented as text (a lossy decode), so the content
    /// digest cannot name it; it is never dropped silently.
    #[error("a path cannot be represented as text")]
    MalformedPath,
    /// A failed step left the Worktree dirty and restoring it failed; it is kept as is.
    #[error("worktree cleanup unresolved")]
    CleanupUnresolved,
    /// No Worktree is checked out on `evolution/<request_id>`.
    #[error("worktree not found")]
    Missing,
    /// The Worktree holds uncommitted content and is kept for inspection.
    #[error("worktree has uncommitted content")]
    NotClean,
    /// An entry Git listed is neither a regular file nor a symlink (a FIFO, socket or
    /// device). Reading it could block, so the digest refuses it before opening it.
    #[error("worktree entry is a {0}, not a regular file")]
    NotRegularFile(&'static str),
}

impl CoreWorktreeError {
    /// Stable, path-free reason text for audit events.
    pub const fn audit_reason(&self) -> &'static str {
        match self {
            Self::AlreadyExists => "worktree directory already exists",
            Self::Git(_) => "git failure",
            Self::PatchRejected => "patch does not apply",
            Self::PatchWriteFailed => "patch could not be written",
            Self::MalformedPath => "a path cannot be represented as text",
            Self::CleanupUnresolved => "worktree cleanup unresolved",
            Self::Missing => "worktree not found",
            Self::NotClean => "worktree has uncommitted content",
            Self::NotRegularFile(_) => "worktree entry is not a regular file",
        }
    }
}

/// One Worktree per Core request, created from the stable commit on `evolution/<request_id>`.
///
/// Enforcement points: `create` refuses an existing directory without creating anything and
/// returns the path Git actually allocated; `remove` never deletes a Worktree that still has
/// uncommitted content.
pub trait CoreWorktreePort: Send + Sync {
    /// Creates the Worktree on `evolution/<request_id>` at `stable_commit` and returns the
    /// real path read back from Git.
    fn create(&self, request_id: &str, stable_commit: &str) -> Result<PathBuf, CoreWorktreeError>;

    /// The real path of the Worktree checked out on `evolution/<request_id>`.
    fn resolve(&self, request_id: &str) -> Result<PathBuf, CoreWorktreeError>;

    /// The commit `HEAD` of the Worktree points to.
    fn head(&self, worktree: &Path) -> Result<String, CoreWorktreeError>;

    /// Applies `patch` to the Worktree's working tree only.
    ///
    /// Precondition: the Worktree is clean (no uncommitted change, tracked or not). A dirty
    /// Worktree returns [`CoreWorktreeError::NotClean`] before Git runs, so an unrelated edit
    /// is never discarded. On failure the pre-call state (which is `HEAD`) is restored: a
    /// rejected hunk is [`CoreWorktreeError::PatchRejected`], any other Git failure is
    /// [`CoreWorktreeError::PatchWriteFailed`]; when the restore itself fails the error is
    /// [`CoreWorktreeError::CleanupUnresolved`] and the Worktree must be kept for inspection.
    fn apply_patch(&self, worktree: &Path, patch: &[u8]) -> Result<(), CoreWorktreeError>;

    /// Repository-relative paths the working tree differs in, tracked or not.
    fn changed_paths(&self, worktree: &Path) -> Result<Vec<String>, CoreWorktreeError>;

    /// Digest of the Worktree's content: every tracked and untracked non-ignored file that
    /// exists on disk, as the Tool scheme (sorted repository-relative path plus content
    /// SHA-256, canonical JSON, SHA-256). A tracked file the patch deleted contributes
    /// nothing, so does a directory entry (its children are listed on their own); the Git
    /// mode is part of every member, read from disk (the executable bit on Unix, `100644`
    /// on Windows) and, for tracked entries, also from the index, so a mode change in
    /// either is a different tree; a symbolic link is digested by
    /// its target text and never followed; a path that is not valid UTF-8 is
    /// [`CoreWorktreeError::MalformedPath`]. Two equal digests mean the same bytes and modes
    /// are on disk.
    fn content_digest(&self, worktree: &Path) -> Result<String, CoreWorktreeError>;

    /// Whether the Worktree holds ignored files other than the gate build output
    /// (`target/`), which a non-forced `git worktree remove` would delete.
    fn has_ignored_files(&self, worktree: &Path) -> Result<bool, CoreWorktreeError>;

    /// Discards every uncommitted change in the Worktree, tracked or not.
    fn discard_changes(&self, worktree: &Path) -> Result<(), CoreWorktreeError>;

    /// Commits every change as one commit authored by the Runtime and returns its id.
    fn commit_all(&self, worktree: &Path, request_id: &str) -> Result<String, CoreWorktreeError>;

    /// The first parent of `commit`, or `None` for a root commit.
    fn first_parent(
        &self,
        worktree: &Path,
        commit: &str,
    ) -> Result<Option<String>, CoreWorktreeError>;

    /// Whether the Worktree has uncommitted or untracked content.
    fn has_uncommitted_changes(&self, worktree: &Path) -> Result<bool, CoreWorktreeError>;

    /// Removes the Worktree and deletes `evolution/<request_id>`; refuses uncommitted content.
    fn remove(&self, worktree: &Path, request_id: &str) -> Result<(), CoreWorktreeError>;

    /// Deletes `evolution/<request_id>` when the Worktree is already gone; `Ok(false)` when
    /// no such branch exists.
    fn remove_branch(&self, request_id: &str) -> Result<bool, CoreWorktreeError>;
}

/// The fixed Core gates, in execution order (RFC 0268 section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoreGate {
    /// `cargo fmt --all -- --check`
    Fmt,
    /// `cargo clippy --locked --workspace --all-targets -- -D warnings`
    Clippy,
    /// `cargo test --locked --workspace`
    Test,
    /// `cargo run --locked --quiet -p octog-archcheck`
    Archcheck,
}

impl CoreGate {
    /// Every gate in execution order.
    pub const ALL: [CoreGate; 4] = [
        CoreGate::Fmt,
        CoreGate::Clippy,
        CoreGate::Test,
        CoreGate::Archcheck,
    ];

    /// Short gate name recorded on audit rows.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fmt => "fmt",
            Self::Clippy => "clippy",
            Self::Test => "test",
            Self::Archcheck => "archcheck",
        }
    }

    /// The exact command of the gate: program followed by its arguments.
    pub fn command(self) -> Vec<&'static str> {
        match self {
            Self::Fmt => vec!["cargo", "fmt", "--all", "--", "--check"],
            Self::Clippy => vec![
                "cargo",
                "clippy",
                "--locked",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
            Self::Test => vec!["cargo", "test", "--locked", "--workspace"],
            Self::Archcheck => vec![
                "cargo",
                "run",
                "--locked",
                "--quiet",
                "-p",
                "octog-archcheck",
            ],
        }
    }
}

impl std::fmt::Display for CoreGate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Result of one gate that ran to completion within its budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateResult {
    /// Exit status zero.
    Passed,
    /// Non-zero exit status.
    Failed,
}

/// Why a gate produced no result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GateError {
    /// The gate exceeded `gate_timeout_millis`; its process tree was killed.
    #[error("gate {gate} timed out")]
    Timeout {
        /// Gate that timed out.
        gate: CoreGate,
    },
    /// The caller cancelled; the process tree was killed.
    #[error("gate {gate} cancelled")]
    Cancelled {
        /// Gate that was cancelled.
        gate: CoreGate,
    },
    /// The gate could not be started or waited for.
    #[error("gate {gate} could not run: {reason}")]
    Spawn {
        /// Gate that did not start.
        gate: CoreGate,
        /// Sanitized failure description; never the gate's output.
        reason: String,
    },
    /// The gate was stopped, but terminating its whole process tree could not be
    /// established (only the direct child was killed). The caller must keep the Worktree.
    #[error("gate {gate} stopped but its process tree cleanup is unresolved")]
    CleanupUnresolved {
        /// Gate whose tree may still be running.
        gate: CoreGate,
    },
}

/// Runs one fixed gate inside a Worktree with a bounded budget.
///
/// Enforcement point: an implementation must clear the environment and forward only an
/// explicit allow-list (AGENTS.md invariant 8), run with the Worktree as working directory and
/// kill the whole process tree on timeout or cancellation.
#[async_trait]
pub trait GateRunner: Send + Sync {
    /// Runs `gate` in `worktree`; `Ok(Failed)` is a completed gate with a non-zero status.
    async fn run(
        &self,
        gate: CoreGate,
        worktree: &Path,
        timeout_millis: u64,
        cancellation: CancellationToken,
    ) -> Result<GateResult, GateError>;
}
