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

/// Why the catalog could not be read at all.
///
/// A missing `skills_dir` is not an error (an agent directory without Skills is valid); a
/// directory that exists but cannot be read is: silently treating it as empty would make prompt
/// assembly proceed without the declared Skills and leave nothing to diagnose.
#[derive(Debug)]
pub enum SkillCatalogError {
    /// `skills_dir` itself is a link: the operator pointed discovery somewhere else than the
    /// directory it named.
    #[non_exhaustive]
    LinkedSkillsDir,
    /// `skills_dir` exists but cannot be read (permissions, I/O error).
    #[non_exhaustive]
    ReadFailed(std::io::Error),
}

impl SkillCatalogError {
    /// The path that failed, for audit rows; the error message carries no file contents.
    pub fn reason(&self) -> String {
        match self {
            Self::LinkedSkillsDir => "the skills directory is a link".to_string(),
            Self::ReadFailed(error) => format!("the skills directory cannot be read: {error}"),
        }
    }
}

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
    ///
    /// Links are never followed: `skills_dir` itself must be a real directory and every Skill
    /// directory and its `SKILL.md` must be real files, checked with `symlink_metadata` so a
    /// link is rejected by what it is, not by where it points (RFC 0006: discovery never
    /// follows a link).
    pub fn discover(skills_dir: &Path) -> Result<Self, SkillCatalogError> {
        let mut catalog = Self::default();
        let metadata = match std::fs::symlink_metadata(skills_dir) {
            Ok(metadata) => metadata,
            // A missing directory is an empty catalog: an agent directory without Skills is
            // valid, and the RFC says discovery never creates one.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(catalog),
            Err(error) => return Err(SkillCatalogError::ReadFailed(error)),
        };
        if is_link_metadata(&metadata) {
            return Err(SkillCatalogError::LinkedSkillsDir);
        }
        let read = std::fs::read_dir(skills_dir).map_err(SkillCatalogError::ReadFailed)?;
        // Every entry must be read: an I/O error mid-iteration would otherwise drop Skills
        // without a trace and hand back a catalog that looks complete.
        let mut dirs: Vec<PathBuf> = read
            .map(|entry| {
                entry
                    .map(|entry| entry.path())
                    .map_err(SkillCatalogError::ReadFailed)
            })
            .collect::<Result<_, _>>()?;
        dirs.sort();
        for dir in dirs {
            let shown = dir.display().to_string();
            // One metadata read decides link, kind and (on failure) the error: an entry that
            // vanished or cannot be stat'ed after enumeration is a read failure, not a link,
            // and a plain file (`README.md`) is not a Skill at all rather than a bad slug.
            let metadata =
                std::fs::symlink_metadata(&dir).map_err(SkillCatalogError::ReadFailed)?;
            if is_link_metadata(&metadata) {
                catalog.rejected.push(RejectedSkill {
                    path: shown,
                    reason: SkillRejection::LinkedSkillDir,
                });
                continue;
            }
            if !metadata.is_dir() {
                continue;
            }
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
        Ok(catalog)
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
    let metadata =
        std::fs::symlink_metadata(&skill_file).map_err(|_| SkillRejection::MissingSkillFile)?;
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
    let mut in_files_seen = false;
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
            NAME_KEY => {
                if name.is_some() {
                    return Err(SkillRejection::InvalidFrontMatter);
                }
                name = Some(non_blank(value, NAME_KEY)?);
            }
            DESCRIPTION_KEY => {
                if description.is_some() {
                    return Err(SkillRejection::InvalidFrontMatter);
                }
                description = Some(non_blank(value, DESCRIPTION_KEY)?);
            }
            FILES_KEY => {
                if !value.is_empty() || in_files_seen {
                    return Err(SkillRejection::InvalidFrontMatter);
                }
                in_files_seen = true;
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
        // Portable references only: a backslash is a separator on Windows and a plain
        // character on Unix, so accepting it here would let the same Skill escape its tree when
        // consumed on Windows. This check is deliberately local to the catalog; the shared
        // validator also serves Evolution rollback, where previously applied Windows paths
        // must keep validating.
        if reference.contains('\\') || validate_relative_path(reference).is_err() {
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
///
/// The closing delimiter must be a line of its own: exactly three dashes, optionally followed by
/// whitespace, then the end of the line. `---invalid` or `----` are not delimiters, so a
/// malformed document is rejected instead of being parsed with a shifted body.
fn split_front_matter(text: &str) -> Result<(&str, &str), SkillRejection> {
    let rest = text
        .strip_prefix("---")
        .filter(|rest| rest.starts_with(['\n', '\r']))
        .ok_or(SkillRejection::InvalidFrontMatter)?;
    let mut consumed = 0usize;
    for line in rest.split_inclusive('\n') {
        if is_closing_delimiter(line) {
            let front = &rest[..consumed];
            let body = rest[consumed + line.len()..].trim_start_matches(['\r', '\n']);
            return Ok((front, body));
        }
        consumed += line.len();
    }
    Err(SkillRejection::InvalidFrontMatter)
}

/// Whether `line` (with its newline) is exactly `---` plus optional trailing whitespace.
fn is_closing_delimiter(line: &str) -> bool {
    let line = line.trim_end_matches(['\r', '\n']);
    line.trim_end() == "---"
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
        let catalog = SkillCatalog::discover(&root).expect("readable skills dir");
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
        let first = SkillCatalog::discover(&root).expect("readable skills dir");
        let second = SkillCatalog::discover(&root).expect("readable skills dir");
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
        let catalog = SkillCatalog::discover(&root).expect("readable skills dir");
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
        let catalog = SkillCatalog::discover(&dir.path().join("skills"))
            .expect("a missing dir is empty, not an error");
        assert!(catalog.entries().is_empty() && catalog.rejected().is_empty());
    }

    /// Post-review P1: the skills directory itself must not be a link — discovery would read
    /// someone else's tree and present it as this agent's Skills.
    #[cfg(unix)]
    #[test]
    fn a_linked_skills_dir_is_an_error() {
        let dir = tempfile::TempDir::new().expect("temp");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(outside.join("real")).expect("mkdir");
        std::fs::write(
            outside.join("real").join(SKILL_FILE),
            "---\nname: Outside\ndescription: d\n---\nb\n",
        )
        .expect("write");
        let skills = dir.path().join("skills");
        std::os::unix::fs::symlink(&outside, &skills).expect("symlink");

        let error = SkillCatalog::discover(&skills).expect_err("linked dir is rejected");
        assert!(matches!(error, SkillCatalogError::LinkedSkillsDir));
    }

    /// Post-review P1: a symlinked Skill directory is not discovered (the link's target could
    /// live anywhere), and a symlinked SKILL.md is rejected rather than read.
    #[cfg(unix)]
    #[test]
    fn linked_skill_directories_and_files_are_never_followed() {
        let dir = tempfile::TempDir::new().expect("temp");
        let skills = dir.path().join("skills");
        let outside = tempfile::TempDir::new().expect("outside");
        std::fs::write(
            outside.path().join(SKILL_FILE),
            "---\nname: Outside\ndescription: secret\n---\nsecret body\n",
        )
        .expect("write outside");

        std::fs::create_dir_all(skills.join("linked-dir")).expect("mkdir");
        std::os::unix::fs::symlink(
            outside.path().join(SKILL_FILE),
            skills.join("linked-dir").join(SKILL_FILE),
        )
        .expect("symlink file");
        std::os::unix::fs::symlink(outside.path(), skills.join("linked-skill")).expect("symlink");

        let catalog = SkillCatalog::discover(&skills).expect("readable skills dir");
        assert!(catalog.entries().is_empty(), "{:?}", catalog.entries());
        let rejected: Vec<&String> = catalog.rejected().iter().map(|r| &r.path).collect();
        assert_eq!(rejected.len(), 2, "{rejected:?}");
        assert!(rejected.iter().any(|p| p.ends_with("linked-dir")));
        assert!(rejected.iter().any(|p| p.ends_with("linked-skill")));
        assert!(
            catalog
                .rejected()
                .iter()
                .any(|r| r.reason == SkillRejection::LinkedSkillDir),
            "{:?}",
            catalog.rejected()
        );
    }

    /// Post-review P2: a backslash is a Windows separator; a reference that uses one must be
    /// rejected on every platform so the same Skill cannot escape the tree when its paths are
    /// later consumed on Windows.
    #[test]
    fn backslash_references_are_rejected_on_every_platform() {
        let dir = tempfile::TempDir::new().expect("temp");
        let root = dir.path().join("skills");
        skill(
            &root,
            "windows-ref",
            "---\nname: W\ndescription: d\nfiles:\n  - ..\\..\\secret.txt\n---\nb\n",
        );
        let catalog = SkillCatalog::discover(&root).expect("readable skills dir");
        assert!(catalog.entries().is_empty(), "{:?}", catalog.entries());
        assert!(
            matches!(
                &catalog.rejected()[0].reason,
                SkillRejection::InvalidReference { reference }
                    if reference == "..\\..\\secret.txt"
            ),
            "{:?}",
            catalog.rejected()
        );
    }

    /// Post-review P2 (round 2): the closing delimiter must be a complete line. A prefix match
    /// on `\n---` accepted `---invalid` and shifted the rest into the body.
    #[test]
    fn a_malformed_closing_delimiter_is_rejected() {
        for closing in ["---invalid", "----", "--- trailing-content"] {
            let text = format!("---\nname: X\ndescription: d\n{closing}\nbody\n");
            assert_eq!(
                split_front_matter(&text),
                Err(SkillRejection::InvalidFrontMatter),
                "{closing:?} must not close the front matter"
            );
        }
        // A well-formed delimiter still closes it, with or without CRLF and trailing spaces.
        for text in [
            "---\nname: X\n---\nbody\n",
            "---\r\nname: X\r\n---\r\nbody\r\n",
            "---\nname: X\n---  \nbody\n",
        ] {
            let (front, body) = split_front_matter(text).expect("well-formed document");
            assert!(front.contains("name: X"), "{front:?}");
            assert_eq!(body.trim(), "body", "{body:?}");
        }
    }

    /// Follow-up review: duplicate front matter keys are ambiguous configuration and are
    /// rejected instead of last-one-wins (or, for `files`, accumulation across sections).
    #[test]
    fn duplicate_front_matter_keys_are_rejected() {
        for front in [
            "name: A\nname: B\ndescription: d",
            "name: A\ndescription: one\ndescription: two",
            "name: A\ndescription: d\nfiles:\n  - a.md\nfiles:\n  - b.md",
        ] {
            let text = format!("---\n{front}\n---\nbody\n");
            let dir = tempfile::TempDir::new().expect("temp");
            skill(dir.path(), "x", &text);
            assert_eq!(
                load_skill(&dir.path().join("x"), "x"),
                Err(SkillRejection::InvalidFrontMatter),
                "{front:?}"
            );
        }
    }

    /// Follow-up review: a plain file directly under `skills/` is not a Skill and is neither
    /// discovered nor reported as a bad slug.
    #[test]
    fn plain_files_under_skills_are_skipped() {
        let dir = tempfile::TempDir::new().expect("temp");
        let root = dir.path().join("skills");
        std::fs::create_dir_all(&root).expect("mkdir");
        std::fs::write(root.join("README.md"), "not a skill").expect("write");
        std::fs::write(root.join("notes"), "not a skill").expect("write");
        skill(&root, "ok", "---\nname: OK\ndescription: d\n---\nb\n");
        let catalog = SkillCatalog::discover(&root).expect("readable skills dir");
        assert_eq!(catalog.entries().len(), 1);
        assert_eq!(catalog.entries()[0].slug, "ok");
        assert!(catalog.rejected().is_empty(), "{:?}", catalog.rejected());
    }

    /// Follow-up review P2: the backslash rejection stays local to the catalog. The shared
    /// validator also gates Evolution rollback, where a Windows-applied `docs\guide.md` must
    /// keep validating or an `Applied` record could never be reverted. The catalog itself
    /// still refuses such a reference (see `backslash_references_are_rejected_on_every_platform`).
    #[cfg(windows)]
    #[test]
    fn the_shared_validator_still_accepts_windows_separators_for_rollback() {
        let relative = validate_relative_path("docs\\guide.md").expect("rollback path validates");
        assert_eq!(relative.to_forward_slash_string(), "docs/guide.md");
    }

    /// The repository's polly fixture (B-01) is discovered by the real catalog: three Skills,
    /// nothing rejected.
    #[test]
    fn polly_fixture_skills_are_discovered() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/polly/skills");
        let catalog = SkillCatalog::discover(&root).expect("readable skills dir");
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
