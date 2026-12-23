// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Read-side Skill catalog values (RFC 0006 §1.1 F3).
//!
//! F3 discovers `skills/<slug>/SKILL.md` read-only and feeds prompt assembly. It is a separate
//! path from the Evolution L1 write side (`SkillFilePort`) and shares only the directory and
//! path validation. Discovery never writes, never executes, and never follows a link.

/// One discovered Skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    /// Directory name under `skills/`, validated as a slug.
    pub slug: String,
    /// `name` from the SKILL.md front matter.
    pub name: String,
    /// `description` from the SKILL.md front matter.
    pub description: String,
    /// The SKILL.md body (everything after the front matter), for prompt assembly.
    pub body: String,
    /// Files the Skill references, each validated relative to the Skill directory.
    pub files: Vec<String>,
}

/// Why a Skill directory was not discovered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillRejection {
    /// The directory name is not a valid slug.
    InvalidSlug,
    /// The Skill directory itself is a link (or a Windows reparse point).
    LinkedSkillDir,
    /// `SKILL.md` is missing or cannot be read.
    MissingSkillFile,
    /// The front matter is absent, unterminated or not a `key: value` mapping.
    InvalidFrontMatter,
    /// A required front matter key is missing or blank.
    MissingField {
        /// The missing key (`name` or `description`).
        field: &'static str,
    },
    /// A referenced file is not a valid path relative to the Skill directory.
    InvalidReference {
        /// The offending reference as written.
        reference: String,
    },
}

impl SkillRejection {
    /// Stable, path-free reason text.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::InvalidSlug => "invalid skill slug",
            Self::LinkedSkillDir => "skill directory is a link",
            Self::MissingSkillFile => "SKILL.md is missing",
            Self::InvalidFrontMatter => "invalid front matter",
            Self::MissingField { .. } => "required front matter field is missing",
            Self::InvalidReference { .. } => "referenced file is not a valid relative path",
        }
    }
}

/// A Skill directory that was skipped, with the path as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedSkill {
    /// Skill directory path exactly as discovered (not resolved).
    pub path: String,
    /// Why it was rejected.
    pub reason: SkillRejection,
}

/// How a Skill is placed into a session's context.
///
/// A reference (not the content) travels through `SessionOptions`; the ACP adapter renders
/// the catalog entry it already discovered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRef {
    /// Slug of a discovered Skill.
    pub slug: String,
}
