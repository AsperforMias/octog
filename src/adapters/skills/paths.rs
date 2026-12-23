// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Skill Tier path validation and atomic file replacement (RFC 0268 section 2).
//!
//! A Skill target is `skills_dir/<slug>/<relative_path>`. Every path is assembled from
//! validated components, never by string concatenation, and containment is checked by
//! comparing path components so that a sibling such as `skills_dir-other` never matches.

use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::contracts::evolution_skill::SkillFileError;

/// Windows `FILE_ATTRIBUTE_REPARSE_POINT` (winnt.h), defined locally to avoid a new crate.
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Longest valid slug: one leading character plus up to 62 of `[a-z0-9-]`.
const SLUG_MAX_LEN: usize = 63;
/// Longest request identifier embedded verbatim in a temporary file name.
const SAFE_REQUEST_ID_MAX_LEN: usize = 128;

/// Checks `^[a-z0-9][a-z0-9-]{0,62}$` without a regex dependency.
pub fn validate_slug(slug: &str) -> Result<(), SkillFileError> {
    let bytes = slug.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= SLUG_MAX_LEN
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(SkillFileError::InvalidSlug)
    }
}

/// A validated, lexically normalized path relative to the Skill directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelativePath {
    components: Vec<String>,
}

impl RelativePath {
    /// The validated components; every one is a normal, non-empty segment.
    pub fn components(&self) -> &[String] {
        &self.components
    }

    /// Joins the components with `/` for audit commit subjects and Git tree lookups.
    pub fn to_forward_slash_string(&self) -> String {
        self.components.join("/")
    }
}

/// Validates a path relative to `skills_dir/<slug>`.
///
/// Rejects absolute paths (including Windows prefixes and drive letters), parent references,
/// `.`-only paths and NUL. The result contains only normal components.
pub fn validate_relative_path(path: &str) -> Result<RelativePath, SkillFileError> {
    if path.is_empty() || path.contains('\0') {
        return Err(SkillFileError::InvalidRelativePath);
    }
    // A backslash is a separator on Windows and a plain character on Unix: accepting it here
    // would let the same Skill string escape the Skills directory when it is later used on
    // Windows (`..\..\x`). A portable Skill tree cannot contain one, so it is rejected on every
    // platform (AGENTS.md test rules: no platform-dependent validation results).
    if path.contains('\\') {
        return Err(SkillFileError::InvalidRelativePath);
    }
    let mut components = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(segment) => match segment.to_str() {
                Some(segment) if is_valid_segment(segment) => components.push(segment.to_string()),
                _ => return Err(SkillFileError::InvalidRelativePath),
            },
            _ => return Err(SkillFileError::InvalidRelativePath),
        }
    }
    if components.is_empty() {
        return Err(SkillFileError::InvalidRelativePath);
    }
    Ok(RelativePath { components })
}

/// Windows reserved device names; a segment with such a base name is rejected on every
/// platform so a Skill tree stays portable.
const RESERVED_DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Whether one path segment is a plain, portable file name.
///
/// Rejects `:` and the other characters Windows forbids, control characters, trailing dots
/// or spaces, and reserved device names (with or without an extension).
pub fn is_valid_segment(segment: &str) -> bool {
    if segment.is_empty() || segment.ends_with('.') || segment.ends_with(' ') {
        return false;
    }
    if segment
        .chars()
        .any(|char| char.is_control() || matches!(char, ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return false;
    }
    let base = segment.split('.').next().unwrap_or(segment);
    let base = base.trim_end_matches(' ');
    let reserved = RESERVED_DEVICE_NAMES
        .iter()
        .any(|name| base.eq_ignore_ascii_case(name));
    let console = base.eq_ignore_ascii_case("CONIN$") || base.eq_ignore_ascii_case("CONOUT$");
    !reserved && !console
}

/// Whether a Windows file-attributes value carries the reparse-point bit.
///
/// Every reparse type is rejected rather than classified (RFC 0268 Drawbacks).
pub fn is_reparse_point(file_attributes: u32) -> bool {
    file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Whether `metadata` (from `symlink_metadata`, so links are not followed) is a link.
pub fn is_link_metadata(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || is_reparse_point(metadata.file_attributes())
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Rejects the target when `skills_dir` or any existing component below it is a link.
///
/// Enforcement point: a link anywhere from `skills_dir` down to and including the target
/// returns [`SkillFileError::SymlinkedComponent`] before anything is created or written.
/// Missing components end the walk; they are checked again after directory creation by
/// [`write_atomic`].
pub fn reject_symlinked_components(skills_dir: &Path, target: &Path) -> Result<(), SkillFileError> {
    let relative = target
        .strip_prefix(skills_dir)
        .map_err(|_| SkillFileError::OutsideSkillsDir)?;
    let mut current = skills_dir.to_path_buf();
    let mut pending = vec![current.clone()];
    for component in relative.components() {
        match component {
            Component::Normal(segment) => {
                current.push(segment);
                pending.push(current.clone());
            }
            _ => return Err(SkillFileError::OutsideSkillsDir),
        }
    }
    for path in pending {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if is_link_metadata(&metadata) => {
                return Err(SkillFileError::SymlinkedComponent);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(io_error(&error)),
        }
    }
    Ok(())
}

/// Assembles and validates the target `skills_dir/<slug>/<relative_path>`.
///
/// Returns the target and its parent directory.
pub fn resolve_target(
    skills_dir: &Path,
    slug: &str,
    relative_path: &str,
) -> Result<(PathBuf, PathBuf), SkillFileError> {
    validate_slug(slug)?;
    let relative = validate_relative_path(relative_path)?;
    let mut target = skills_dir.to_path_buf();
    target.push(slug);
    for component in relative.components() {
        target.push(component);
    }
    let parent = target
        .parent()
        .ok_or(SkillFileError::InvalidRelativePath)?
        .to_path_buf();
    if !target.starts_with(skills_dir) || target == skills_dir {
        return Err(SkillFileError::OutsideSkillsDir);
    }
    Ok((target, parent))
}

/// Lowercase SHA-256 of raw bytes, the same digest family as the canonical JSON digest.
pub fn digest_bytes(content: &[u8]) -> String {
    Sha256::digest(content)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Reads `path` and returns its content digest.
pub fn digest_file(path: &Path) -> Result<String, SkillFileError> {
    let content = fs::read(path).map_err(|error| io_error(&error))?;
    Ok(digest_bytes(&content))
}

/// Replaces `target` with `content` atomically.
///
/// The temporary file `.<name>.tmp-<request_id>` is created in the target directory, written,
/// flushed to disk with `sync_all` and renamed over the target. Enforcement point: on any
/// failure the temporary file is removed, the error is returned and the target keeps its
/// previous content. A request identifier that is not file-name safe is replaced by a digest
/// so it can never inject a path separator.
pub fn write_atomic(target: &Path, content: &[u8], request_id: &str) -> Result<(), SkillFileError> {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(SkillFileError::InvalidRelativePath)?;
    let parent = target.parent().ok_or(SkillFileError::InvalidRelativePath)?;
    fs::create_dir_all(parent).map_err(|error| io_error(&error))?;
    reject_symlinked_components(parent, target)?;
    let temp = parent.join(format!(".{name}.tmp-{}", temp_suffix(request_id)));
    // A stale temporary file from an earlier attempt must not make `create_new` fail.
    match fs::remove_file(&temp) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(&error)),
    }
    let result = write_temp_then_rename(&temp, target, content);
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn write_temp_then_rename(
    temp: &Path,
    target: &Path,
    content: &[u8],
) -> Result<(), SkillFileError> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .map_err(|error| io_error(&error))?;
    file.write_all(content)
        .and_then(|()| file.sync_all())
        .map_err(|error| io_error(&error))?;
    drop(file);
    fs::rename(temp, target).map_err(|error| io_error(&error))
}

fn temp_suffix(request_id: &str) -> String {
    let safe = !request_id.is_empty()
        && request_id.len() <= SAFE_REQUEST_ID_MAX_LEN
        && request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if safe {
        request_id.to_string()
    } else {
        digest_bytes(request_id.as_bytes())[..16].to_string()
    }
}

/// Keeps only the error kind so no path or OS detail reaches the audit ledger.
fn io_error(error: &std::io::Error) -> SkillFileError {
    SkillFileError::Io(format!("{:?}", error.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_rules_match_the_rfc_pattern() {
        assert_eq!(validate_slug("a"), Ok(()));
        assert_eq!(validate_slug("sk-ill-2"), Ok(()));
        assert_eq!(validate_slug(&format!("a{}", "b".repeat(62))), Ok(()));
        assert_eq!(validate_slug(""), Err(SkillFileError::InvalidSlug));
        assert_eq!(validate_slug("-skill"), Err(SkillFileError::InvalidSlug));
        assert_eq!(validate_slug("Skill"), Err(SkillFileError::InvalidSlug));
        assert_eq!(validate_slug("skill/md"), Err(SkillFileError::InvalidSlug));
        assert_eq!(
            validate_slug(&format!("a{}", "b".repeat(63))),
            Err(SkillFileError::InvalidSlug)
        );
    }

    #[test]
    fn relative_path_rejects_escape_vectors() {
        for path in ["../x", "/etc/passwd", "a\0b", ".", "..", "a/../b"] {
            assert_eq!(
                validate_relative_path(path).err(),
                Some(SkillFileError::InvalidRelativePath),
                "{path:?}"
            );
        }
        for path in [
            "a:stream",
            "trailing.",
            "trailing ",
            "NUL",
            "aux.md",
            "COM1.txt",
            "lpt9/skill.md",
            "a/b?.md",
        ] {
            assert_eq!(
                validate_relative_path(path).err(),
                Some(SkillFileError::InvalidRelativePath),
                "{path:?}"
            );
        }
        assert_eq!(
            validate_relative_path("console/SKILL.md")
                .unwrap()
                .to_forward_slash_string(),
            "console/SKILL.md"
        );
        assert_eq!(
            validate_relative_path("./SKILL.md").unwrap().components(),
            ["SKILL.md"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn relative_path_rejects_drive_letters() {
        assert_eq!(
            validate_relative_path("C:\\Windows\\x").err(),
            Some(SkillFileError::InvalidRelativePath)
        );
    }

    #[test]
    fn reparse_point_predicate_checks_only_the_attribute_bit() {
        assert!(is_reparse_point(FILE_ATTRIBUTE_REPARSE_POINT));
        assert!(is_reparse_point(0x410));
        assert!(!is_reparse_point(0x10));
        assert!(!is_reparse_point(0));
    }

    #[cfg(windows)]
    #[test]
    fn link_metadata_rejects_fake_reparse_point_attributes() {
        use std::os::windows::fs::MetadataExt;
        let metadata = fs::metadata(".").expect("metadata");
        assert!(!is_link_metadata(&metadata));
        assert!(is_reparse_point(
            metadata.file_attributes() | FILE_ATTRIBUTE_REPARSE_POINT
        ));
    }

    #[test]
    fn target_is_assembled_by_components() {
        let (target, parent) =
            resolve_target(Path::new("/data/skills"), "slug", "sub/SKILL.md").expect("target");
        assert_eq!(target, Path::new("/data/skills/slug/sub/SKILL.md"));
        assert_eq!(parent, Path::new("/data/skills/slug/sub"));
        let error = resolve_target(Path::new("/data/skills"), "../skills-x", "SKILL.md");
        assert_eq!(error.err(), Some(SkillFileError::InvalidSlug));
    }

    #[test]
    fn unsafe_request_ids_cannot_escape_the_temp_directory() {
        assert_eq!(temp_suffix("req-1"), "req-1");
        let suffix = temp_suffix("../../evil");
        assert_eq!(suffix.len(), 16);
        assert!(suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
}
