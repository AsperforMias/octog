// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Read-only Skill discovery (RFC 0006 §1.1 F3, P23-B B-08).
//!
//! Walks `skills/<slug>/SKILL.md`, parses the small front matter and validates every referenced
//! file against the existing path rules. Nothing is written or executed, links are not followed,
//! and a bad Skill is reported with its path instead of aborting the whole catalog.

use std::path::{Path, PathBuf};

use crate::contracts::skills::{RejectedSkill, SkillEntry, SkillRejection};

use super::paths::{is_link_metadata, validate_relative_path, validate_slug};

/// The Skill file name inside a Skill directory.
pub const SKILL_FILE: &str = "SKILL.md";
/// Front matter key holding the human-readable name.
const NAME_KEY: &str = "name";
/// Front matter key holding the description.
const DESCRIPTION_KEY: &str = "description";
/// Front matter key listing files the Skill uses, one per `- path` entry.
const FILES_KEY: &str = "files";

/// A discovered catalog: accepted Skills sorted by slug, rejected ones with their paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillCatalog {
    /// Accepted entries, sorted by slug.
    entries: Vec<SkillEntry>,
    /// Rejected Skill directories in discovery order.
    rejected: Vec<RejectedSkill>,
}

impl SkillCatalog {
    /// Discovers Skills under `skills_dir` (`skills/` of the agent directory).
    ///
    /// A missing `skills_dir` yields an empty catalog rather than an error: an agent directory
    /// without Skills is valid.
    pub fn discover(skills_dir: &Path) -> Self {
        let mut catalog = Self::default();
        let Ok(read) = std::fs::read_dir(skills_dir) else {
            return catalog;
        };
        let mut dirs: Vec<PathBuf> = read
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let shown = dir.display().to_string();
            let Some(slug) = dir.file_name().and_then(|name| name.to_str()) else {
                catalog.rejected.push(RejectedSkill {
                    path: shown,
                    reason: SkillRejection::InvalidSlug,
                });
                continue;
            };
            if validate_slug(slug).is_err() {
                catalog.rejected.push(RejectedSkill {
                    path: shown,
                    reason: SkillRejection::InvalidSlug,
                });
                continue;
            }
            match load_skill(&dir, slug) {
                Ok(entry) => catalog.entries.push(entry),
                Err(reason) => catalog.rejected.push(RejectedSkill {
                    path: shown,
                    reason,
                }),
            }
        }
        catalog.entries.sort_by(|a, b| a.slug.cmp(&b.slug));
        catalog
    }

    /// Accepted entries, sorted by slug.
    pub fn entries(&self) -> &[SkillEntry] {
        &self.entries
    }

    /// Rejected Skill directories with their paths.
    pub fn rejected(&self) -> &[RejectedSkill] {
        &self.rejected
    }
}

fn load_skill(dir: &Path, slug: &str) -> Result<SkillEntry, SkillRejection> {
    let skill_file = dir.join(SKILL_FILE);
    let metadata = std::fs::metadata(&skill_file).map_err(|_| SkillRejection::MissingSkillFile)?;
    if !metadata.is_file() || is_link_metadata(&metadata) {
        return Err(SkillRejection::MissingSkillFile);
    }
    let text =
        std::fs::read_to_string(&skill_file).map_err(|_| SkillRejection::MissingSkillFile)?;
    let (front, body) = split_front_matter(&text)?;
    let mut name = None;
    let mut description = None;
    let mut files: Vec<String> = Vec::new();
    let mut in_files = false;
    for raw in front.lines() {
        let line = raw.trim_end();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(item) = trimmed.strip_prefix("- ") {
            if !in_files {
                return Err(SkillRejection::InvalidFrontMatter);
            }
            files.push(item.trim().to_string());
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(SkillRejection::InvalidFrontMatter);
        };
        let key = key.trim();
        let value = value.trim();
        in_files = false;
        match key {
            NAME_KEY => name = Some(non_blank(value, NAME_KEY)?),
            DESCRIPTION_KEY => description = Some(non_blank(value, DESCRIPTION_KEY)?),
            FILES_KEY => {
                if !value.is_empty() {
                    return Err(SkillRejection::InvalidFrontMatter);
                }
                in_files = true;
            }
            _ => return Err(SkillRejection::InvalidFrontMatter),
        }
    }
    let name = name.ok_or(SkillRejection::MissingField { field: NAME_KEY })?;
    let description = description.ok_or(SkillRejection::MissingField {
        field: DESCRIPTION_KEY,
    })?;
    for reference in &files {
        if validate_relative_path(reference).is_err() {
            return Err(SkillRejection::InvalidReference {
                reference: reference.clone(),
            });
        }
    }
    Ok(SkillEntry {
        slug: slug.to_string(),
        name,
        description,
        body: body.trim().to_string(),
        files,
    })
}

fn non_blank(value: &str, field: &'static str) -> Result<String, SkillRejection> {
    if value.is_empty() {
        Err(SkillRejection::MissingField { field })
    } else {
        Ok(value.to_string())
    }
}

/// Splits `---\n<front>\n---\n<body>`; the front matter must open on the first line and close.
fn split_front_matter(text: &str) -> Result<(&str, &str), SkillRejection> {
    let rest = text
        .strip_prefix("---")
        .filter(|rest| rest.starts_with(['\n', '\r']))
        .ok_or(SkillRejection::InvalidFrontMatter)?;
    let end = rest
        .find("\n---")
        .ok_or(SkillRejection::InvalidFrontMatter)?;
    let front = &rest[..end];
    let body = rest[end + "\n---".len()..].trim_start_matches(['\r', '\n']);
    Ok((front, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(dir: &Path, slug: &str, text: &str) {
        let path = dir.join(slug);
        std::fs::create_dir_all(&path).expect("mkdir");
        std::fs::write(path.join(SKILL_FILE), text).expect("write");
    }

    /// B-08: four directories, exactly two discovered, the others reported with their paths.
    #[test]
    fn b08_only_valid_skills_are_discovered_and_the_rest_reported() {
        let dir = tempfile::TempDir::new().expect("temp");
        let root = dir.path().join("skills");
        skill(
            &root,
            "skill-b",
            "---\nname: B\ndescription: second\n---\nbody b\n",
        );
        skill(
            &root,
            "skill-a",
            "---\nname: A\ndescription: first\nfiles:\n  - reference/guide.md\n---\nbody a\n",
        );
        skill(
            &root,
            "skill-c",
            "---\nname: C\nno colon here\n---\nbody c\n",
        );
        skill(
            &root,
            "skill-d",
            "---\nname: D\ndescription: traversal\nfiles:\n  - ../../etc/passwd\n---\nbody d\n",
        );
        let catalog = SkillCatalog::discover(&root);
        let slugs: Vec<&str> = catalog.entries().iter().map(|e| e.slug.as_str()).collect();
        assert_eq!(slugs, vec!["skill-a", "skill-b"], "sorted by slug");
        assert_eq!(
            catalog.entries()[0].files,
            vec!["reference/guide.md".to_string()]
        );
        assert_eq!(catalog.entries()[0].body, "body a");
        let rejected: Vec<(&String, &SkillRejection)> = catalog
            .rejected()
            .iter()
            .map(|r| (&r.path, &r.reason))
            .collect();
        assert_eq!(rejected.len(), 2);
        assert!(rejected[0].0.ends_with("skill-c"));
        assert_eq!(rejected[0].1, &SkillRejection::InvalidFrontMatter);
        assert!(rejected[1].0.ends_with("skill-d"));
        assert_eq!(
            rejected[1].1,
            &SkillRejection::InvalidReference {
                reference: "../../etc/passwd".to_string()
            }
        );
    }

    /// Discovery is deterministic: repeated runs produce the same order.
    #[test]
    fn b08_discovery_is_deterministic() {
        let dir = tempfile::TempDir::new().expect("temp");
        let root = dir.path().join("skills");
        for slug in ["z", "a", "m"] {
            skill(
                &root,
                slug,
                &format!("---\nname: {slug}\ndescription: d\n---\nb\n"),
            );
        }
        let first = SkillCatalog::discover(&root);
        let second = SkillCatalog::discover(&root);
        assert_eq!(first, second);
        assert_eq!(
            first
                .entries()
                .iter()
                .map(|e| e.slug.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "m", "z"]
        );
    }

    /// Missing front matter fields and a missing SKILL.md are rejected with distinct reasons.
    #[test]
    fn missing_fields_and_missing_file_are_rejected() {
        let dir = tempfile::TempDir::new().expect("temp");
        let root = dir.path().join("skills");
        skill(&root, "no-desc", "---\nname: x\n---\nb\n");
        std::fs::create_dir_all(root.join("empty")).expect("mkdir");
        let catalog = SkillCatalog::discover(&root);
        assert!(catalog.entries().is_empty());
        let reasons: Vec<&SkillRejection> = catalog.rejected().iter().map(|r| &r.reason).collect();
        assert!(reasons.iter().any(|r| **r
            == SkillRejection::MissingField {
                field: "description"
            }));
        assert!(
            reasons
                .iter()
                .any(|r| **r == SkillRejection::MissingSkillFile)
        );
    }

    /// A missing skills directory is an empty catalog, not an error.
    #[test]
    fn a_missing_skills_dir_is_an_empty_catalog() {
        let dir = tempfile::TempDir::new().expect("temp");
        let catalog = SkillCatalog::discover(&dir.path().join("skills"));
        assert!(catalog.entries().is_empty() && catalog.rejected().is_empty());
    }

    /// The repository's polly fixture (B-01) is discovered by the real catalog: three Skills,
    /// nothing rejected.
    #[test]
    fn polly_fixture_skills_are_discovered() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/polly/skills");
        let catalog = SkillCatalog::discover(&root);
        assert!(catalog.rejected().is_empty(), "{:?}", catalog.rejected());
        let slugs: Vec<&str> = catalog.entries().iter().map(|e| e.slug.as_str()).collect();
        assert_eq!(slugs, vec!["cross-review", "fanout", "investigate"]);
        assert!(
            catalog
                .entries()
                .iter()
                .all(|e| !e.name.is_empty() && !e.description.is_empty())
        );
    }
}
