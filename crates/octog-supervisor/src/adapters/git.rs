// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! `GitCheckout` over the `git` command line: every command runs as `git -C <checkout> …` with
//! an empty environment plus a small allow-list, never touches another repository, and the only
//! write is [`GitCheckout::reset_hard`]. Git's stderr is never surfaced (RFC 0269 §9).
//!
//! The Port methods are synchronous: each `git` call blocks the runtime thread until Git exits.
//! That is deliberate and bounded — the executor runs one step at a time and never probes or
//! rebuilds while a Git command is in flight, `rev-parse`/`status` are sub-second, and the
//! one write (`reset --hard`) is sequenced after the child is gone. Wrapping them in
//! `spawn_blocking` would add a task boundary without removing any wait.

use std::path::PathBuf;
use std::process::Command;

use crate::contracts::{GitCheckout, PortError, WorktreeStatus};
use crate::domain::decision::is_commit_id;

/// The managed checkout.
#[derive(Debug, Clone)]
pub struct CliGitCheckout {
    checkout: PathBuf,
}

impl CliGitCheckout {
    /// A checkout at `checkout`; existence is checked by the first command.
    pub fn new(checkout: impl Into<PathBuf>) -> Self {
        Self {
            checkout: checkout.into(),
        }
    }
}

impl GitCheckout for CliGitCheckout {
    fn head(&self) -> Result<String, PortError> {
        let head = self.run(&["rev-parse", "HEAD"])?;
        Ok(head.trim().to_owned())
    }

    fn first_parent(&self) -> Result<Option<String>, PortError> {
        match self.run(&["rev-parse", "--verify", "--quiet", "HEAD^"]) {
            Ok(parent) => Ok(Some(parent.trim().to_owned())),
            Err(PortError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn status(&self) -> Result<WorktreeStatus, PortError> {
        let output = self.run(&[
            "status",
            "--porcelain",
            "-z",
            "--ignored",
            "--untracked-files=all",
        ])?;
        Ok(classify_status(&output))
    }

    fn toplevel(&self) -> Result<PathBuf, PortError> {
        Ok(PathBuf::from(
            self.run(&["rev-parse", "--show-toplevel"])?.trim(),
        ))
    }

    fn reset_hard(&self, commit: &str) -> Result<(), PortError> {
        if !is_commit_id(commit) {
            return Err(PortError::Io);
        }
        self.run(&["reset", "--hard", commit]).map(|_| ())
    }
}

/// Classifies NUL-delimited `--porcelain -z` output. `-z` never quotes paths, so an ignored
/// `target/space file` arrives verbatim; line-based output would quote it as
/// `"target/space file"` and refuse an eligible rollback.
fn classify_status(output: &str) -> WorktreeStatus {
    let mut status = WorktreeStatus {
        clean: true,
        ignored_ok: true,
    };
    for record in output.split('\0').filter(|record| !record.is_empty()) {
        match record.strip_prefix("!! ") {
            Some(path) => {
                if !is_target_path(path) {
                    status.ignored_ok = false;
                }
            }
            None => status.clean = false,
        }
    }
    status
}

impl CliGitCheckout {
    /// Runs one Git command inside the checkout; `Err(NotFound)` when Git reports "no such
    /// revision" (exit 1 with `--quiet --verify`), any other failure is `Err(Io)`. Output is
    /// discarded and only the exit status and stdout are used.
    fn run(&self, args: &[&str]) -> Result<String, PortError> {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(&self.checkout)
            .args(args)
            .env_clear()
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0");
        for name in PLATFORM_ENV {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let output = command.output().map_err(|_| PortError::Io)?;
        match output.status.code() {
            Some(0) => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
            // `rev-parse --verify --quiet` answers an unknown revision with 1 and no output.
            Some(1) if args.contains(&"--verify") => Err(PortError::NotFound),
            _ => Err(PortError::Io),
        }
    }
}

/// Variables Git needs to find its executable and the user's home: `PATH` everywhere, the
/// Windows set of AGENTS.md invariant 8 plus `SystemRoot`, `HOME` on Unix.
#[cfg(windows)]
const PLATFORM_ENV: &[&str] = &[
    "PATH",
    "SystemRoot",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
];
#[cfg(unix)]
const PLATFORM_ENV: &[&str] = &["PATH", "HOME"];

/// `target/` is the one ignored path the RFC allows to be overwritten (E4).
fn is_target_path(path: &str) -> bool {
    path == "target" || path.starts_with("target/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignored_paths_under_target_are_accepted_even_with_spaces() {
        let clean = WorktreeStatus {
            clean: true,
            ignored_ok: true,
        };
        assert_eq!(
            classify_status("!! target/plain\0!! target/space file\0!! target/deep/dir\0"),
            clean
        );
        assert_eq!(classify_status(""), clean);
        assert_eq!(
            classify_status("!! target/plain\0!! node_modules\0"),
            WorktreeStatus {
                clean: true,
                ignored_ok: false,
            }
        );
        assert_eq!(
            classify_status("!! target\0 M src/main.rs\0?? new\0"),
            WorktreeStatus {
                clean: false,
                ignored_ok: true,
            }
        );
    }
}
