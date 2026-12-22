// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Local filesystem implementation of the Skill [`SkillFilePort`].

use std::fs;
use std::path::{Path, PathBuf};

use super::audit_repo::{AuditRepo, is_nested};
use super::paths::{digest_file, reject_symlinked_components, resolve_target, write_atomic};
use crate::contracts::evolution_skill::{SkillFileError, SkillFilePort};

/// Skill files under `skills_dir` with a Git audit repository in the data directory.
#[derive(Debug, Clone)]
pub struct LocalSkillFiles {
    skills_dir: PathBuf,
    audit: AuditRepo,
}

impl LocalSkillFiles {
    /// Binds the store to the configured Skill directory and audit repository.
    ///
    /// Enforcement point: the audit repository must neither contain nor sit inside the Skill
    /// directory, so no Skill path can reach the audit tree or the other way round.
    pub fn new(skills_dir: PathBuf, audit: AuditRepo) -> Result<Self, SkillFileError> {
        if is_nested(&skills_dir, audit.repo_dir()) {
            return Err(SkillFileError::AuditRepoInsideSkillsDir);
        }
        Ok(Self { skills_dir, audit })
    }

    /// The configured Skill directory.
    pub fn skills_dir(&self) -> &Path {
        &self.skills_dir
    }

    fn target(&self, slug: &str, relative_path: &str) -> Result<PathBuf, SkillFileError> {
        let (target, _) = resolve_target(&self.skills_dir, slug, relative_path)?;
        reject_symlinked_components(&self.skills_dir, &target)?;
        Ok(target)
    }
}

impl SkillFilePort for LocalSkillFiles {
    fn validate(&self, slug: &str, relative_path: &str) -> Result<(), SkillFileError> {
        self.target(slug, relative_path).map(|_| ())
    }

    fn read_current(
        &self,
        slug: &str,
        relative_path: &str,
    ) -> Result<Option<Vec<u8>>, SkillFileError> {
        let target = self.target(slug, relative_path)?;
        match fs::read(&target) {
            Ok(content) => Ok(Some(content)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(SkillFileError::Io(format!("{:?}", error.kind()))),
        }
    }

    fn write(
        &self,
        slug: &str,
        relative_path: &str,
        content: &[u8],
        request_id: &str,
    ) -> Result<String, SkillFileError> {
        let target = self.target(slug, relative_path)?;
        write_atomic(&target, content, request_id)?;
        digest_file(&target)
    }

    fn audit_commit(
        &self,
        slug: &str,
        relative_path: &str,
        content: &[u8],
        request_id: &str,
        digest: &str,
    ) -> Result<String, SkillFileError> {
        self.audit.init()?;
        self.audit
            .commit_skill_change(slug, relative_path, content, request_id, digest)
    }

    fn previous_content(
        &self,
        commit: &str,
        slug: &str,
        relative_path: &str,
    ) -> Result<Option<Vec<u8>>, SkillFileError> {
        let relative = super::paths::validate_relative_path(relative_path)?;
        let audit_file = format!("{slug}/{}", relative.to_forward_slash_string());
        match self.audit.parent_of(commit)? {
            Some(parent) => self.audit.read_file_at(&parent, &audit_file),
            None => Ok(None),
        }
    }

    fn audit_revert(&self, commit: &str) -> Result<String, SkillFileError> {
        self.audit.revert(commit)
    }

    fn matches_applied(
        &self,
        commit: &str,
        slug: &str,
        relative_path: &str,
    ) -> Result<bool, SkillFileError> {
        let relative = super::paths::validate_relative_path(relative_path)?;
        let audit_file = format!("{slug}/{}", relative.to_forward_slash_string());
        let recorded = self.audit.read_file_at(commit, &audit_file)?;
        Ok(match (recorded, self.read_current(slug, relative_path)?) {
            (Some(recorded), Some(current)) => recorded == current,
            (None, None) => true,
            _ => false,
        })
    }

    fn restore(
        &self,
        slug: &str,
        relative_path: &str,
        content: Option<&[u8]>,
        request_id: &str,
    ) -> Result<(), SkillFileError> {
        let target = self.target(slug, relative_path)?;
        match content {
            Some(content) => write_atomic(&target, content, request_id),
            None => match fs::remove_file(&target) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(SkillFileError::Io(format!("{:?}", error.kind()))),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_repo_may_not_overlap_the_skills_dir() {
        let data = Path::new("/data");
        let audit = |dir: &str| AuditRepo::new(data, &data.join(dir)).expect("audit repo");
        assert!(
            LocalSkillFiles::new(data.join("skills"), audit("evolution-audit")).is_ok(),
            "siblings are fine"
        );
        for (skills, repo) in [
            ("skills", "skills/audit"),
            ("skills", "skills"),
            ("skills/audit/x", "skills/audit"),
        ] {
            let audit_repo = AuditRepo::new(data, &data.join(repo)).expect("audit repo");
            assert_eq!(
                LocalSkillFiles::new(data.join(skills), audit_repo).err(),
                Some(SkillFileError::AuditRepoInsideSkillsDir),
                "{skills} vs {repo}"
            );
        }
    }
}
