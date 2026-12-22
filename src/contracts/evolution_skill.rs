// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Skill Tier file Port (RFC 0268 section 2).
//!
//! The runtime Skill pipeline orchestrates the ledger and this Port; the filesystem and Git
//! audit logic live behind it in the adapter layer (spec §3.2 dependency direction).

/// Failures of Skill file and audit steps.
///
/// Reasons are sanitized: they never contain prompt content, model output, credentials or
/// full paths, so they can be stored as audit detail.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SkillFileError {
    /// The slug does not match `^[a-z0-9][a-z0-9-]{0,62}$`.
    #[error("invalid skill slug")]
    InvalidSlug,
    /// The relative path is absolute, empty, contains `..`, NUL or an empty segment.
    #[error("invalid relative path")]
    InvalidRelativePath,
    /// A component of the target is a symbolic link or a reparse point.
    #[error("symlinked component")]
    SymlinkedComponent,
    /// The assembled target does not resolve to a component-wise descendant of `skills_dir`.
    #[error("target outside skills dir")]
    OutsideSkillsDir,
    /// A write, read or Git command failed; the temporary file was removed.
    #[error("i/o failure: {0}")]
    Io(String),
    /// The audit repository directory is not inside the data directory.
    #[error("audit repository outside data dir")]
    AuditRepoOutsideDataDir,
    /// The audit repository and the Skill directory contain one another.
    #[error("audit repository and skills dir overlap")]
    AuditRepoInsideSkillsDir,
}

impl SkillFileError {
    /// Stable, path-free reason text for audit events.
    pub fn audit_reason(&self) -> &'static str {
        match self {
            Self::InvalidSlug => "invalid slug",
            Self::InvalidRelativePath => "invalid relative path",
            Self::SymlinkedComponent => "symlinked component",
            Self::OutsideSkillsDir => "outside skills dir",
            Self::Io(_) => "i/o failure",
            Self::AuditRepoOutsideDataDir => "audit repository outside data dir",
            Self::AuditRepoInsideSkillsDir => "audit repository and skills dir overlap",
        }
    }
}

/// Skill Tier files inside the data directory plus their Git audit repository.
///
/// A Skill target is `skills_dir/<slug>/<relative_path>`. Implementations validate every
/// path component, refuse symbolic links and write atomically; a failed call never leaves
/// a temporary file behind.
pub trait SkillFilePort: Send + Sync {
    /// Validates slug, relative path and link components without writing anything.
    fn validate(&self, slug: &str, relative_path: &str) -> Result<(), SkillFileError>;

    /// The current content of the Skill file, or `None` when it does not exist.
    fn read_current(
        &self,
        slug: &str,
        relative_path: &str,
    ) -> Result<Option<Vec<u8>>, SkillFileError>;

    /// Atomically replaces the Skill file and returns the digest read back from it.
    fn write(
        &self,
        slug: &str,
        relative_path: &str,
        content: &[u8],
        request_id: &str,
    ) -> Result<String, SkillFileError>;

    /// Commits the Skill content to the audit repository as `skill: <slug>` and returns the commit.
    fn audit_commit(
        &self,
        slug: &str,
        relative_path: &str,
        content: &[u8],
        request_id: &str,
        digest: &str,
    ) -> Result<String, SkillFileError>;

    /// The Skill content stored in the parent of `commit`, or `None` when absent.
    fn previous_content(
        &self,
        commit: &str,
        slug: &str,
        relative_path: &str,
    ) -> Result<Option<Vec<u8>>, SkillFileError>;

    /// Reverts `commit` in the audit repository and returns the new `HEAD`.
    fn audit_revert(&self, commit: &str) -> Result<String, SkillFileError>;

    /// Whether the on-disk Skill content is byte-identical to the content recorded in
    /// `commit`; `false` when the file is missing or differs.
    fn matches_applied(
        &self,
        commit: &str,
        slug: &str,
        relative_path: &str,
    ) -> Result<bool, SkillFileError>;

    /// Restores the Skill file to `content`, or removes it when `None`.
    fn restore(
        &self,
        slug: &str,
        relative_path: &str,
        content: Option<&[u8]>,
        request_id: &str,
    ) -> Result<(), SkillFileError>;
}
