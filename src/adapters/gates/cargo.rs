// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Runs the fixed Core gates with `cargo` inside the Worktree (RFC 0268 section 4).
//!
//! Enforcement point (AGENTS.md invariant 8): the child gets `env_clear()` plus an explicit
//! allow-list, the Worktree as its only working directory and its own process group, so a
//! timeout or a cancellation kills the whole tree instead of the direct child only. Output is
//! drained but never retained: cargo's output names host paths and has no audit value.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::adapters::engines::acp::config::resolve_executable;
use crate::contracts::evolution_core::{CoreGate, GateError, GateResult, GateRunner};

/// Parent variables forwarded to `cargo` after `env_clear()`.
///
/// Windows needs the profile and temp directories besides `PATH`; `SystemRoot`, `COMSPEC`
/// and `PATHEXT` let `CreateProcess` and the rustup proxies resolve `link.exe` and friends.
#[cfg(windows)]
pub const CARGO_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "SystemRoot",
    "COMSPEC",
    "PATHEXT",
];

/// Parent variables forwarded to `cargo` after `env_clear()`.
///
/// `HOME` stays out: a deployment that relies on the rustup fallbacks sets `CARGO_HOME` and
/// `RUSTUP_HOME` explicitly, which are forwarded.
#[cfg(not(windows))]
pub const CARGO_ENV_ALLOWLIST: &[&str] = &["PATH", "CARGO_HOME", "RUSTUP_HOME"];

/// Reads a child stream into a stack buffer and discards it, so the child never blocks
/// on a full pipe and no output is retained (cargo output names host paths).
async fn drain<S: AsyncRead + Unpin>(stream: S) {
    let mut reader = stream;
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// Runs every [`CoreGate`] with `cargo`, resolved on `PATH` unless a program is pinned.
#[derive(Debug, Default, Clone)]
pub struct CargoGateRunner {
    program: Option<PathBuf>,
    /// Test-only replacement for the gate arguments, so a pinned helper ignores cargo's.
    #[cfg(test)]
    arguments: Vec<String>,
}

impl CargoGateRunner {
    /// Pins the executable started for every gate; production resolves `cargo` on `PATH`.
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: Some(program.into()),
            #[cfg(test)]
            arguments: Vec::new(),
        }
    }

    /// Pins the executable and its arguments (tests only).
    #[cfg(test)]
    fn with_arguments(program: impl Into<PathBuf>, arguments: &[&str]) -> Self {
        Self {
            program: Some(program.into()),
            arguments: arguments
                .iter()
                .map(|argument| (*argument).to_string())
                .collect(),
        }
    }

    /// The gate arguments, or the pinned ones in tests.
    #[cfg(not(test))]
    fn arguments(&self, command: &[&'static str]) -> Vec<String> {
        command[1..]
            .iter()
            .map(|argument| (*argument).to_string())
            .collect()
    }

    #[cfg(test)]
    fn arguments(&self, command: &[&'static str]) -> Vec<String> {
        if self.arguments.is_empty() {
            command[1..]
                .iter()
                .map(|argument| (*argument).to_string())
                .collect()
        } else {
            self.arguments.clone()
        }
    }

    /// The exact environment names forwarded to the child on this platform.
    pub fn forwarded_env_names() -> &'static [&'static str] {
        CARGO_ENV_ALLOWLIST
    }
}

#[async_trait]
impl GateRunner for CargoGateRunner {
    async fn run(
        &self,
        gate: CoreGate,
        worktree: &Path,
        timeout_millis: u64,
        cancellation: CancellationToken,
    ) -> Result<GateResult, GateError> {
        let spawn_error = |reason: String| GateError::Spawn { gate, reason };
        // Cancellation that arrived while the caller awaited its audit write must not start
        // the gate at all, and must not be reported as a lookup failure below.
        if cancellation.is_cancelled() {
            return Err(GateError::Cancelled { gate });
        }
        let command = gate.command();
        let program = self
            .program
            .clone()
            .or_else(|| resolve_executable(command[0]))
            .ok_or_else(|| spawn_error("cargo is not an executable on PATH".to_string()))?;
        // The child runs with the Worktree as its working directory, so a program found
        // through a relative `PATH` entry is made absolute first.
        let program = if program.is_absolute() {
            program
        } else {
            std::env::current_dir()
                .map_err(|error| spawn_error(error.kind().to_string()))?
                .join(program)
        };
        let mut process = Command::new(&program);
        process
            .args(self.arguments(&command))
            .current_dir(worktree)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for name in CARGO_ENV_ALLOWLIST {
            if let Some(value) = std::env::var_os(name) {
                process.env(name, value);
            }
        }
        process.env("SQLX_OFFLINE", "true");
        #[cfg(unix)]
        process.process_group(0);

        // Cancellation that arrived while the caller awaited its audit write must not start
        // the gate at all.
        if cancellation.is_cancelled() {
            return Err(GateError::Cancelled { gate });
        }
        let mut child = process
            .spawn()
            .map_err(|error| spawn_error(error.kind().to_string()))?;
        // The child's id is gone once it is waited on; the group it leads is what has to
        // be empty before a result is returned.
        #[cfg(unix)]
        let group = child.id();
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(drain(stdout));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(drain(stderr));
        }

        let status = tokio::select! {
            status = child.wait() => status.map_err(|error| spawn_error(error.kind().to_string()))?,
            _ = tokio::time::sleep(Duration::from_millis(timeout_millis)) => {
                return Err(stopped(kill_tree(&mut child).await, gate, GateError::Timeout { gate }));
            }
            _ = cancellation.cancelled() => {
                return Err(stopped(
                    kill_tree(&mut child).await,
                    gate,
                    GateError::Cancelled { gate },
                ));
            }
        };
        // Cargo can exit while a grandchild it started is still alive in its group. The
        // result is only returned once the group is empty, so the next gate (or the
        // discard on failure) never runs against a Worktree a process still writes to.
        // Windows has no group primitive without Job Objects (unsafe is banned); see RFC
        // 0268 Drawbacks for that limitation.
        #[cfg(unix)]
        if let Some(group) = group
            && !group_stopped(group).await
        {
            return Err(GateError::CleanupUnresolved { gate });
        }
        Ok(if status.success() {
            GateResult::Passed
        } else {
            GateResult::Failed
        })
    }
}

/// Whether any process remains in the group `pid` leads (`killpg(pgid, 0)`).
#[cfg(unix)]
fn group_alive(pid: u32) -> bool {
    use rustix::process::Pid;
    Pid::from_raw(pid.cast_signed()).is_some_and(|group| {
        match rustix::process::test_kill_process_group(group) {
            Ok(()) => true,
            Err(rustix::io::Errno::SRCH) => false,
            // The group exists but is not ours to signal: it is alive.
            Err(_) => true,
        }
    })
}

/// After the direct child exited: `true` when its group is empty, killing what is left
/// and waiting a bounded time for it to go; `false` when that cannot be established.
#[cfg(unix)]
async fn group_stopped(pid: u32) -> bool {
    if !group_alive(pid) {
        return true;
    }
    if !kill_whole_tree(pid) {
        return false;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while group_alive(pid) {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

/// The stopped-gate error, or `CleanupUnresolved` when only the direct child was killed.
fn stopped(tree_killed: bool, gate: CoreGate, resolved: GateError) -> GateError {
    if tree_killed {
        resolved
    } else {
        GateError::CleanupUnresolved { gate }
    }
}

/// Kills the whole process tree the child leads and reaps it.
/// Returns whether terminating the whole tree is established. Killing only the direct
/// child (the fallback when the platform helper cannot run) reports `false`: grandchildren
/// may still run, and the caller must keep the Worktree for inspection.
async fn kill_tree(child: &mut tokio::process::Child) -> bool {
    kill_tree_with(child, kill_whole_tree).await
}

/// [`kill_tree`] with the platform tree kill injected, so the fallback branch is testable.
async fn kill_tree_with(
    child: &mut tokio::process::Child,
    kill_whole_tree: impl FnOnce(u32) -> bool,
) -> bool {
    let resolved = child.id().is_some_and(kill_whole_tree);
    if !resolved {
        let _ = child.start_kill();
    }
    let _ = child.wait().await;
    resolved
}

/// Platform tree kill of the process `pid` leads; `false` when only the direct child can be
/// killed.
fn kill_whole_tree(pid: u32) -> bool {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal};
        // The child leads its own process group; ESRCH means the group is already gone,
        // which is a confirmed kill, not an unresolved one.
        Pid::from_raw(pid.cast_signed()).is_some_and(|group| {
            matches!(
                rustix::process::kill_process_group(group, Signal::KILL),
                Ok(()) | Err(rustix::io::Errno::SRCH)
            )
        })
    }
    #[cfg(windows)]
    {
        // A Job Object is the documented mechanism, but every API that creates one is
        // `unsafe`; `taskkill /T /F` is the safe equivalent that walks the tree by parent id.
        // It is resolved through `SystemRoot` so the helper itself is not searched on an
        // inherited, uncleared `PATH`.
        std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .map(|root| root.join("System32").join("taskkill.exe"))
            .and_then(|taskkill| {
                std::process::Command::new(taskkill)
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .ok()
            })
            .is_some_and(|status| status.success())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_exactly_the_platform_allow_list() {
        #[cfg(windows)]
        let expected = [
            "PATH",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "TEMP",
            "TMP",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "SystemRoot",
            "COMSPEC",
            "PATHEXT",
        ];
        #[cfg(not(windows))]
        let expected = ["PATH", "CARGO_HOME", "RUSTUP_HOME"];
        assert_eq!(CargoGateRunner::forwarded_env_names(), &expected[..]);
        assert!(!expected.contains(&"HOME"));
    }

    /// A real child that outlives any budget: `ping` on Windows, `sleep` elsewhere.
    fn long_running_program() -> CargoGateRunner {
        #[cfg(windows)]
        {
            CargoGateRunner::with_arguments(
                std::env::var_os("SystemRoot")
                    .map(PathBuf::from)
                    .expect("SystemRoot")
                    .join("System32")
                    .join("ping.exe"),
                &["-n", "1000", "127.0.0.1"],
            )
        }
        #[cfg(not(windows))]
        {
            // coreutils `sleep` ignores no arguments, so its 30 s budget is pinned as well.
            CargoGateRunner::with_arguments(
                resolve_executable("sleep").expect("sleep on PATH"),
                &["30"],
            )
        }
    }

    #[tokio::test]
    async fn a_program_that_cannot_start_is_a_spawn_error() {
        let missing = std::env::temp_dir().join("octog-gate-missing-program");
        let error = CargoGateRunner::with_program(missing)
            .run(
                CoreGate::Fmt,
                &std::env::temp_dir(),
                1_000,
                CancellationToken::new(),
            )
            .await
            .expect_err("missing program");
        assert!(
            matches!(
                error,
                GateError::Spawn {
                    gate: CoreGate::Fmt,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_timed_out_gate_kills_its_child() {
        let started = std::time::Instant::now();
        let error = long_running_program()
            .run(
                CoreGate::Clippy,
                &std::env::temp_dir(),
                500,
                CancellationToken::new(),
            )
            .await
            .expect_err("the child outlives the budget");
        assert_eq!(
            error,
            GateError::Timeout {
                gate: CoreGate::Clippy
            }
        );
        // `kill_tree` reaps the child before returning, so the call ends with the budget.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    /// Whether a process with `pid` still exists (`kill -0` on Unix, `tasklist` on Windows,
    /// both resolved like the runner resolves its helpers).
    fn process_exists(pid: u32) -> bool {
        #[cfg(unix)]
        {
            let kill = resolve_executable("kill").expect("kill on PATH");
            std::process::Command::new(kill)
                .args(["-0", &pid.to_string()])
                .status()
                .is_ok_and(|status| status.success())
        }
        #[cfg(windows)]
        {
            let tasklist = std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .expect("SystemRoot")
                .join("System32")
                .join("tasklist.exe");
            let output = std::process::Command::new(tasklist)
                .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
                .output()
                .expect("tasklist");
            // A match is one CSV row (starts with `"`); "no tasks" is an INFO line.
            String::from_utf8_lossy(&output.stdout)
                .trim_start()
                .starts_with('"')
        }
    }

    #[tokio::test]
    async fn kill_tree_reaps_the_child_process() {
        let runner = long_running_program();
        let mut command = tokio::process::Command::new(runner.program.clone().expect("pinned"));
        command.args(&runner.arguments);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().expect("spawn helper");
        let pid = child.id().expect("pid");
        assert!(process_exists(pid), "the helper runs before the kill");
        assert!(
            kill_tree(&mut child).await,
            "the platform tree kill is established"
        );
        assert!(
            !process_exists(pid),
            "pid {pid} must be gone after kill_tree"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_grandchild_that_outlives_the_child_is_stopped_before_the_result() {
        // Relies on the orphaned grandchild being reaped once killed: run containerized
        // CI with an init (`docker run --init`) or a zombie keeps the group alive.
        // `sh` exits at once; the `sleep` it started stays in the group it leads.
        let runner = CargoGateRunner::with_arguments(
            resolve_executable("sh").expect("sh on PATH"),
            &["-c", "sleep 30 & exit 0"],
        );
        let mut command =
            tokio::process::Command::new(resolve_executable("sh").expect("sh on PATH"));
        command.args(["-c", "sleep 30 & exit 0"]).process_group(0);
        let mut child = command.spawn().expect("spawn helper");
        let group = child.id().expect("pid");
        child.wait().await.expect("the shell exits");
        assert!(group_alive(group), "the grandchild keeps the group alive");
        assert!(
            group_stopped(group).await,
            "the leftover grandchild is terminated and reaped by init"
        );
        assert!(!group_alive(group));
        // Through the runner the same shape yields a result, not `CleanupUnresolved`.
        assert!(matches!(
            runner
                .run(
                    CoreGate::Fmt,
                    &std::env::temp_dir(),
                    60_000,
                    CancellationToken::new()
                )
                .await,
            Ok(GateResult::Passed)
        ));
    }

    #[tokio::test]
    async fn a_cancelled_gate_is_cancelled_without_waiting() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        // A program that does not exist proves the child was never spawned.
        let error = CargoGateRunner::with_program(std::env::temp_dir().join("octog-gate-never"))
            .run(CoreGate::Test, &std::env::temp_dir(), 60_000, cancellation)
            .await
            .expect_err("cancelled");
        assert_eq!(
            error,
            GateError::Cancelled {
                gate: CoreGate::Test
            }
        );
    }

    #[tokio::test]
    async fn a_fallback_that_kills_only_the_child_reports_an_unresolved_tree() {
        let runner = long_running_program();
        let mut command = tokio::process::Command::new(runner.program.clone().expect("pinned"));
        command.args(&runner.arguments);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().expect("spawn helper");
        let pid = child.id().expect("pid");
        let resolved = kill_tree_with(&mut child, |_| false).await;
        assert!(!resolved, "only the direct child was killed");
        assert!(!process_exists(pid), "the direct child is still reaped");
        assert_eq!(
            stopped(
                resolved,
                CoreGate::Fmt,
                GateError::Timeout {
                    gate: CoreGate::Fmt
                }
            ),
            GateError::CleanupUnresolved {
                gate: CoreGate::Fmt
            }
        );
        assert_eq!(
            stopped(
                true,
                CoreGate::Fmt,
                GateError::Timeout {
                    gate: CoreGate::Fmt
                }
            ),
            GateError::Timeout {
                gate: CoreGate::Fmt
            }
        );
    }
}
