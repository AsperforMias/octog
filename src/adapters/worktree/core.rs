// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Core Worktrees on `evolution/<request_id>` (RFC 0268 section 4).
//!
//! Every Worktree is created by [`GitWorktreeAdapter`] from the request's stable commit and
//! its real path is read back from Git. The adapter only ever writes inside the Worktree and
//! to the two places Git reserves for it in the source repository (`refs/heads/evolution/*`
//! and `.git/worktrees/*`); it never touches the source index, working tree or `HEAD`.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

use sha2::{Digest, Sha256};

use crate::adapters::skills::audit_repo::{AUDIT_AUTHOR_EMAIL, AUDIT_AUTHOR_NAME};
use crate::adapters::worktree::git::{GitWorktree, GitWorktreeAdapter, git_command, git_output};
use crate::contracts::errors::StorageError;
use crate::contracts::evolution::is_sha256_hex;
use crate::contracts::evolution_core::{CORE_BRANCH_PREFIX, CoreWorktreeError, CoreWorktreePort};
use crate::kernel::json_digest::canonical_sha256;

/// Core Worktrees rooted under `worktree_root`, created from a source repository.
pub struct GitCoreWorktree {
    adapter: GitWorktreeAdapter,
}

impl std::fmt::Debug for GitCoreWorktree {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GitCoreWorktree")
            .finish_non_exhaustive()
    }
}

impl GitCoreWorktree {
    /// Serves Core requests for the repository at `source` under `worktree_root`.
    pub fn new(source: impl Into<PathBuf>, worktree_root: impl Into<PathBuf>) -> Self {
        Self {
            adapter: GitWorktreeAdapter::new(source, worktree_root),
        }
    }

    fn source(&self) -> PathBuf {
        self.adapter.source()
    }

    /// The checkout registered for `request_id`, as Git sees it.
    fn checkout(&self, request_id: &str) -> Result<Checkout, CoreWorktreeError> {
        let listing = git(
            &self.source(),
            "worktree list",
            &["worktree", "list", "--porcelain", "-z"],
        )?;
        let expected = format!("branch refs/heads/{}{request_id}", CORE_BRANCH_PREFIX);
        let mut record: Vec<&str> = Vec::new();
        // `-z` keeps a path with an embedded newline whole; records end with an empty field.
        for line in listing.split('\0') {
            if line.is_empty() {
                if let Some(path) = checkout_path(&record, &expected) {
                    return path;
                }
                record.clear();
            } else {
                record.push(line);
            }
        }
        checkout_path(&record, &expected).unwrap_or(Ok(Checkout::Absent))
    }
}

impl CoreWorktreePort for GitCoreWorktree {
    fn create(&self, request_id: &str, stable_commit: &str) -> Result<PathBuf, CoreWorktreeError> {
        if !is_sha256_hex(stable_commit) {
            return Err(CoreWorktreeError::Git("worktree add"));
        }
        // `create_at` refuses an existing directory before running Git, so nothing is created.
        let worktree = self
            .adapter
            .create_at(request_id, &branch(request_id), Some(stable_commit))
            .map_err(|error| match error {
                StorageError::Conflict { .. } => CoreWorktreeError::AlreadyExists,
                _ => CoreWorktreeError::Git("worktree add"),
            })?;
        // Git allocates the `.git/worktrees/<name>` entry; the path is read back instead of
        // being derived from the request id.
        self.resolve(request_id).inspect_err(|_| {
            let _ = self.adapter.remove(&worktree);
        })
    }

    fn resolve(&self, request_id: &str) -> Result<PathBuf, CoreWorktreeError> {
        match self.checkout(request_id)? {
            Checkout::Present(path) => Ok(path),
            // A directory deleted behind Git's back, or one that lost its `.git` file,
            // leaves a record that still names the branch but is `prunable`, and that is
            // not a Worktree.
            Checkout::Absent | Checkout::Stale => Err(CoreWorktreeError::Missing),
        }
    }
    fn head(&self, worktree: &Path) -> Result<String, CoreWorktreeError> {
        git(worktree, "rev-parse", &["rev-parse", "HEAD"]).map(|output| output.trim().to_string())
    }

    fn apply_patch(&self, worktree: &Path, patch: &[u8]) -> Result<(), CoreWorktreeError> {
        // Precondition: a clean Worktree, so that "restore" below means "back to the
        // pre-call state" and an unrelated edit is never discarded.
        if self.has_uncommitted_changes(worktree)? {
            return Err(CoreWorktreeError::NotClean);
        }
        // `git apply` does not roll back a write failure: a partially written tree is
        // restored here, and a restore that fails is reported instead of being hidden.
        let mut process = git_command(worktree).map_err(|_| CoreWorktreeError::Git("apply"))?;
        process.args(["apply", "--whitespace=nowarn", "-"]);
        let mut child = process
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| CoreWorktreeError::Git("apply"))?;
        if let Some(mut stdin) = child.stdin.take()
            && stdin.write_all(patch).is_err()
        {
            // The pipe closed because Git already refused the patch; fall through to the status.
        }
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        match child.wait() {
            Ok(status) if status.success() => Ok(()),
            Ok(_) => {
                // The text is only classified here; it can name host paths and is never
                // returned.
                let rejected = stderr.contains("patch failed")
                    || stderr.contains("does not apply")
                    || stderr.contains("No valid patches")
                    || stderr.contains("corrupt patch");
                let failure = if rejected {
                    CoreWorktreeError::PatchRejected
                } else {
                    CoreWorktreeError::PatchWriteFailed
                };
                // No bytes were written for a rejected hunk; anything else may be partial.
                match self.discard_changes(worktree) {
                    Ok(()) => Err(failure),
                    Err(_) => Err(CoreWorktreeError::CleanupUnresolved),
                }
            }
            Err(_) => Err(CoreWorktreeError::Git("apply")),
        }
    }

    fn changed_paths(&self, worktree: &Path) -> Result<Vec<String>, CoreWorktreeError> {
        let output = git(
            worktree,
            "status",
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        )?;
        Ok(parse_status_z(&output))
    }

    fn discard_changes(&self, worktree: &Path) -> Result<(), CoreWorktreeError> {
        git(worktree, "reset", &["reset", "--hard", "HEAD", "--quiet"])?;
        // Ignored build output stays: it is not patch content and `worktree remove` deletes it.
        git(worktree, "clean", &["clean", "-fd", "--quiet"])?;
        // `clean -fd` leaves a nested Git checkout (its own `.git`) in place and still exits
        // zero. Whatever remains is reported, never force-deleted.
        if self.has_uncommitted_changes(worktree)? {
            return Err(CoreWorktreeError::CleanupUnresolved);
        }
        Ok(())
    }

    fn content_digest(&self, worktree: &Path) -> Result<String, CoreWorktreeError> {
        let mut members = Vec::new();
        // Tracked entries as `<mode> <object> <stage>\t<path>`. Both modes are bound:
        // the one on disk (what `git add --all` stages after a working-tree `chmod +x`)
        // and the index one (what stays staged when only the index was changed).
        let staged = git(worktree, "ls-files", &["ls-files", "-z", "--stage"])?;
        for entry in staged.split('\0').filter(|entry| !entry.is_empty()) {
            let Some((metadata, path)) = entry.split_once('\t') else {
                return Err(CoreWorktreeError::Git("ls-files"));
            };
            let mode = metadata.split(' ').next().unwrap_or_default();
            // A gitlink is a commit reference, not Worktree content.
            if mode == "160000" {
                continue;
            }
            if let Some(member) = disk_member(worktree, path, Some(mode))? {
                members.push(member);
            }
        }
        // Untracked non-ignored files: exactly what `commit_all` stages besides the above.
        let others = git(
            worktree,
            "ls-files",
            &["ls-files", "-z", "--others", "--exclude-standard"],
        )?;
        for path in others.split('\0').filter(|path| !path.is_empty()) {
            if let Some(member) = disk_member(worktree, path, None)? {
                members.push(member);
            }
        }
        members.sort_by(|left, right| left["path"].as_str().cmp(&right["path"].as_str()));
        Ok(canonical_sha256(&serde_json::Value::Array(members)))
    }

    fn has_ignored_files(&self, worktree: &Path) -> Result<bool, CoreWorktreeError> {
        // `!! <path>` records; the gate build output (`target/`) is the one explicitly
        // managed kind, everything else ignored belongs to whoever put it there.
        // Untracked-file visibility is fixed here: a repository `status.showUntrackedFiles`
        // setting must not hide ignored operator files from the retention guard.
        let output = git(
            worktree,
            "status",
            &[
                "status",
                "--porcelain=v1",
                "--ignored",
                "--untracked-files=normal",
            ],
        )?;
        Ok(output
            .lines()
            .filter_map(|line| line.strip_prefix("!! "))
            .any(|path| !is_gate_build_output(path)))
    }

    fn commit_all(&self, worktree: &Path, request_id: &str) -> Result<String, CoreWorktreeError> {
        git(worktree, "add", &["add", "--all"])?;
        git(
            worktree,
            "commit",
            &[
                "-c",
                &format!("user.name={AUDIT_AUTHOR_NAME}"),
                "-c",
                &format!("user.email={AUDIT_AUTHOR_EMAIL}"),
                "commit",
                "--quiet",
                "--no-verify",
                "-m",
                &format!("evolution: {request_id}"),
            ],
        )?;
        self.head(worktree)
    }

    fn first_parent(
        &self,
        worktree: &Path,
        commit: &str,
    ) -> Result<Option<String>, CoreWorktreeError> {
        if !is_sha256_hex(commit) {
            return Err(CoreWorktreeError::Git("rev-list"));
        }
        let output = git(
            worktree,
            "rev-list",
            &["rev-list", "--parents", "-n", "1", commit],
        )?;
        Ok(output.split_whitespace().nth(1).map(str::to_string))
    }

    fn has_uncommitted_changes(&self, worktree: &Path) -> Result<bool, CoreWorktreeError> {
        // Untracked files count as uncommitted: a repository `status.showUntrackedFiles=no`
        // must not let `apply_patch` run (and later `git clean`) over an untracked file.
        let output = git(
            worktree,
            "status",
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )?;
        Ok(!output.trim().is_empty())
    }

    fn remove(&self, worktree: &Path, request_id: &str) -> Result<(), CoreWorktreeError> {
        let recorded = GitWorktree {
            path: worktree.to_path_buf(),
            branch: branch(request_id),
        };
        self.adapter
            .remove(&recorded)
            .map_err(|error| match error {
                StorageError::PreconditionFailed { .. } => CoreWorktreeError::NotClean,
                _ => CoreWorktreeError::Git("worktree remove"),
            })?;
        self.remove_branch(request_id).map(|_| ())
    }

    fn remove_branch(&self, request_id: &str) -> Result<bool, CoreWorktreeError> {
        // Git refuses to delete a branch that a registration still names as checked out.
        // Only a registration whose checkout directory is gone is stale: `prune` drops it
        // and touches no directory. A directory that still exists, with or without its
        // `.git` file, is never removed here; the branch is kept for `remove` or a human.
        match self.checkout(request_id)? {
            Checkout::Absent => {}
            Checkout::Present(_) | Checkout::Stale => {
                return Err(CoreWorktreeError::CleanupUnresolved);
            }
        }
        git(&self.source(), "worktree prune", &["worktree", "prune"])?;
        let branch = branch(request_id);
        let source = self.source();
        let reference = format!("refs/heads/{branch}");
        let status = git_command(&source)
            .and_then(|mut command| {
                command.args(["show-ref", "--verify", "--quiet", &reference]);
                command.output().map_err(|error| StorageError::Unavailable {
                    reason: error.kind().to_string(),
                })
            })
            .map_err(|_| CoreWorktreeError::Git("show-ref"))?
            .status
            .code();
        match status {
            // Exit 1 is the missing ref; any other failure is a Git error the caller
            // retries after repair, never reported as an absent branch.
            Some(0) => {}
            Some(1) => return Ok(false),
            _ => return Err(CoreWorktreeError::Git("show-ref")),
        }
        git(&source, "branch", &["branch", "-D", "--", &branch])?;
        Ok(true)
    }
}

fn branch(request_id: &str) -> String {
    format!("{}{request_id}", CORE_BRANCH_PREFIX)
}

/// Whether an ignored path is the gate build output directory, the only ignored content
/// the pipeline itself produces in a Worktree. Porcelain marks a directory with a trailing
/// `/`; an ignored regular file that merely is named `target` is not managed output.
fn is_gate_build_output(path: &str) -> bool {
    let path = path.replace('\\', "/");
    path.ends_with('/') && path.trim_end_matches('/') == "target"
}

/// The checkout registered for a Core request, as Git sees it.
enum Checkout {
    /// A registration whose checkout directory is on disk.
    Present(PathBuf),
    /// A `prunable` registration whose directory is still on disk (it lost its `.git`
    /// file): not a Worktree, and never removed by the branch cleanup.
    Stale,
    /// No registration, or one whose checkout directory is gone.
    Absent,
}

/// The checkout of the record naming `expected`. A `prunable` record or an absent
/// directory is not a Worktree: with the directory gone the registration is `Absent`
/// (the branch cleanup prunes it), with the directory still on disk it is `Stale` (kept
/// for a human). A directory that cannot be inspected is an error.
fn checkout_path(record: &[&str], expected: &str) -> Option<Result<Checkout, CoreWorktreeError>> {
    if !record.contains(&expected) {
        return None;
    }
    let path = PathBuf::from(
        record
            .iter()
            .find_map(|line| line.strip_prefix("worktree "))?,
    );
    let metadata = std::fs::symlink_metadata(&path);
    let on_disk = matches!(&metadata, Ok(metadata) if metadata.is_dir());
    if record.iter().any(|line| line.starts_with("prunable")) {
        return Some(Ok(if on_disk {
            Checkout::Stale
        } else {
            Checkout::Absent
        }));
    }
    match metadata {
        Ok(_) if on_disk => Some(Ok(Checkout::Present(path))),
        Ok(_) => Some(Ok(Checkout::Absent)),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Some(Ok(Checkout::Absent))
        }
        Err(_) => Some(Err(CoreWorktreeError::Git("worktree list"))),
    }
}
/// One digest member for `path`, or `None` when nothing stageable is on disk there: a
/// tracked file the patch deleted, or a path that became a directory (its children are
/// listed on their own) or a tracked child below a file that replaced its directory. The
/// mode is read from the file system for every entry; a tracked entry also carries its
/// index mode, so a change in either is a different tree. Any other file type is refused
/// before it is opened: reading a FIFO would block the pipeline past every gate timeout.
fn disk_member(
    worktree: &Path,
    path: &str,
    index_mode: Option<&str>,
) -> Result<Option<serde_json::Value>, CoreWorktreeError> {
    // Git's output reached us as text; a name that needed a lossy decode cannot be
    // named, so it is refused rather than dropped.
    if path.contains('\u{FFFD}') {
        return Err(CoreWorktreeError::MalformedPath);
    }
    let full = worktree.join(path);
    let metadata = match std::fs::symlink_metadata(&full) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(_) => return Err(CoreWorktreeError::Git("ls-files")),
    };
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        return Ok(None);
    }
    let path = path.replace('\\', "/");
    let member = if file_type.is_symlink() {
        // Never followed: a link outside the Worktree must not be read.
        let target = std::fs::read_link(&full).map_err(|_| CoreWorktreeError::Git("ls-files"))?;
        serde_json::json!({
            "path": path,
            "mode": "120000",
            "symlink_sha256": hex(Sha256::digest(symlink_target_bytes(target.as_os_str()))),
        })
    } else if file_type.is_file() {
        let content = std::fs::read(&full).map_err(|_| CoreWorktreeError::Git("ls-files"))?;
        let digest = hex(Sha256::digest(&content));
        let mut member = serde_json::json!({
            "path": path,
            "mode": disk_mode(&metadata),
            "sha256": digest,
        });
        if let Some(index_mode) = index_mode {
            member["index_mode"] = serde_json::json!(index_mode);
        }
        member
    } else {
        // Names the type only; the path is never put into an error.
        return Err(CoreWorktreeError::NotRegularFile(special_kind(&file_type)));
    };
    Ok(Some(member))
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Names the kind of a non-regular, non-symlink entry for the error text.
fn special_kind(file_type: &std::fs::FileType) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if file_type.is_fifo() {
            "fifo"
        } else if file_type.is_socket() {
            "socket"
        } else {
            "device"
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file_type;
        "device"
    }
}

/// The raw bytes of a symlink target: the OS string itself on Unix, the UTF-16 code units
/// on Windows. No decoding, so two different targets never share a digest.
fn symlink_target_bytes(target: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        target.as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        target
            .encode_wide()
            .flat_map(|unit| unit.to_le_bytes())
            .collect()
    }
    #[cfg(not(any(unix, windows)))]
    {
        target.to_string_lossy().into_owned().into_bytes()
    }
}

/// The mode `git add` records for an untracked regular file: the executable bit on Unix
/// (`core.fileMode` is true there by default), `100644` elsewhere.
fn disk_mode(metadata: &std::fs::Metadata) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 != 0 {
            "100755"
        } else {
            "100644"
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        "100644"
    }
}

fn git(
    root: &Path,
    operation: &'static str,
    arguments: &[&str],
) -> Result<String, CoreWorktreeError> {
    git_output(root, arguments).map_err(|_| CoreWorktreeError::Git(operation))
}

/// Parses `git status --porcelain=v1 -z`: one record per path, `XY <path>`.
///
/// Rename and copy records carry two NUL-separated paths: the record holds the new path
/// (`XY <new>`) and the following NUL-terminated field the original. Both are returned, so
/// the path policy also sees a rename that moves a file out of a forbidden path. Paths come
/// back with `/` separators, sorted and unique.
fn parse_status_z(output: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut records = output.split('\0').filter(|record| !record.is_empty());
    while let Some(record) = records.next() {
        let status = record.get(..2).unwrap_or_default();
        // `X` describes the index and `Y` the working tree: a rename or copy in either
        // column is followed by the original path as its own NUL-terminated field.
        let renamed = status.starts_with(['R', 'C'])
            || status.get(1..2).is_some_and(|y| y == "R" || y == "C");
        paths.push(record.get(3..).unwrap_or_default().replace('\\', "/"));
        let path = if renamed {
            records.next().unwrap_or_default()
        } else {
            continue;
        };
        paths.push(path.replace('\\', "/"));
    }
    paths.sort();
    paths.dedup();
    paths
}

#[cfg(test)]
mod tests {
    use super::parse_status_z;

    #[test]
    fn parses_added_modified_untracked_and_rename_records() {
        let output =
            // `-z` prints a rename as `R  <new>` NUL `<original>` (verified with git 2.x).
            " M crates/old.rs\0?? crates\\new.rs\0A  docs/guide.md\0R  crates/b.rs\0crates/a.rs\0";
        assert_eq!(
            parse_status_z(output),
            vec![
                "crates/a.rs",
                "crates/b.rs",
                "crates/new.rs",
                "crates/old.rs",
                "docs/guide.md"
            ]
        );
    }

    #[test]
    fn a_rename_in_either_status_column_consumes_the_original_path() {
        // Unstaged (working-tree `Y`) and staged (index `X`) renames both carry the
        // original as the next NUL-terminated field.
        let unstaged = " R src/new.rs\0src/old.rs\0 M src/other.rs\0";
        assert_eq!(
            parse_status_z(unstaged),
            vec!["src/new.rs", "src/old.rs", "src/other.rs"]
        );
        let staged = "R  src/new.rs\0src/old.rs\0C  src/copy.rs\0src/origin.rs\0";
        assert_eq!(
            parse_status_z(staged),
            vec!["src/copy.rs", "src/new.rs", "src/old.rs", "src/origin.rs"]
        );
    }

    #[test]
    fn an_empty_status_has_no_paths() {
        assert_eq!(parse_status_z(""), Vec::<String>::new());
        assert_eq!(parse_status_z("\0\0"), Vec::<String>::new());
    }
}
