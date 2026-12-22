// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Docker CLI Sandbox adapter.
//!
//! The adapter owns every Docker interaction and never falls back to host execution. A command
//! runner seam keeps lifecycle behavior testable without requiring a real Docker daemon; tests
//! still assert the actual Docker arguments production passes to Docker.

use async_trait::async_trait;
use std::process::Stdio;

use tokio::process::Command;

use crate::contracts::sandbox::{
    Sandbox, SandboxCleanupResult, SandboxConfig, SandboxError, SandboxExecution, SandboxHandle,
};

/// Normalized result of one Docker CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxCommandOutput {
    /// Process exit code.
    pub status: i32,
    /// stdout, used for container IDs and successful command results.
    pub stdout: String,
    /// stderr, used for sanitized failure classification.
    pub stderr: String,
}

/// One Docker CLI invocation, with the program separate from its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxCommand {
    /// Executable name resolved by the command runner.
    pub program: String,
    /// Complete Docker argument vector.
    pub args: Vec<String>,
}

/// Execution seam for Docker CLI commands.
#[async_trait]
pub trait SandboxCommandRunner: Send + Sync {
    /// Runs one complete Docker command and captures its output.
    async fn run(&self, command: SandboxCommand) -> Result<SandboxCommandOutput, SandboxError>;
}

/// Production runner for the Docker CLI.
pub struct TokioSandboxCommandRunner;

#[async_trait]
impl SandboxCommandRunner for TokioSandboxCommandRunner {
    async fn run(&self, command: SandboxCommand) -> Result<SandboxCommandOutput, SandboxError> {
        let output = spawn(command)
            .output()
            .await
            .map_err(|_| SandboxError::Unavailable {
                reason: "docker executable could not be started".to_string(),
            })?;
        Ok(SandboxCommandOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// Docker adapter implementing [`Sandbox`].
pub struct DockerSandboxAdapter<R> {
    runner: R,
}

impl<R: SandboxCommandRunner> DockerSandboxAdapter<R> {
    /// Creates an adapter using the supplied command runner.
    pub fn new(runner: R) -> Self {
        Self { runner }
    }

    fn docker_command<I, A>(&self, args: I) -> SandboxCommand
    where
        I: IntoIterator<Item = A>,
        A: Into<String>,
    {
        SandboxCommand {
            program: "docker".to_string(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }
}

fn validate(config: &SandboxConfig) -> Result<(), SandboxError> {
    if config.image.trim().is_empty() {
        return Err(SandboxError::InvalidConfig {
            reason: "image cannot be empty".to_string(),
        });
    }
    if config.workspace.trim().is_empty() {
        return Err(SandboxError::InvalidConfig {
            reason: "workspace cannot be empty".to_string(),
        });
    }
    if !(config.cpu_count.is_finite() && config.cpu_count > 0.0) {
        return Err(SandboxError::InvalidConfig {
            reason: "cpu_count must be finite and greater than zero".to_string(),
        });
    }
    if config.memory_bytes == 0 {
        return Err(SandboxError::InvalidConfig {
            reason: "memory_bytes must be greater than zero".to_string(),
        });
    }
    if config.process_limit == 0 {
        return Err(SandboxError::InvalidConfig {
            reason: "process_limit must be greater than zero".to_string(),
        });
    }
    let Some((program, arguments)) = config.command.split_first() else {
        return Err(SandboxError::InvalidConfig {
            reason: "command must contain an executable".to_string(),
        });
    };
    if program.trim().is_empty() || !program.starts_with('/') {
        return Err(SandboxError::InvalidConfig {
            reason: "command executable must be an absolute container path".to_string(),
        });
    }
    if arguments.iter().any(String::is_empty) {
        return Err(SandboxError::InvalidConfig {
            reason: "command arguments cannot be empty".to_string(),
        });
    }
    Ok(())
}

fn classify(output: SandboxCommandOutput) -> Result<SandboxCleanupResult, SandboxError> {
    if output.status == 0 {
        return Ok(SandboxCleanupResult::Completed);
    }
    let diagnostics = format!("{} {}", output.stdout, output.stderr);
    if diagnostics
        .to_ascii_lowercase()
        .contains("no such container")
    {
        return Ok(SandboxCleanupResult::AlreadyGone);
    }
    Err(failure_reason(&output, "stop"))
}

fn failure_reason(output: &SandboxCommandOutput, operation: &'static str) -> SandboxError {
    let diagnostics = format!("{} {}", output.stdout, output.stderr);
    let normalized = diagnostics.to_ascii_lowercase();
    if normalized.contains("cannot connect to the docker daemon")
        || normalized.contains("docker daemon is not running")
        || normalized.contains("error during connect")
    {
        return SandboxError::Unavailable {
            reason: "docker daemon is unavailable".to_string(),
        };
    }
    let reason = if diagnostics.trim().is_empty() {
        format!("docker {operation} failed")
    } else {
        diagnostics.trim().to_string()
    };
    SandboxError::Failed { reason }
}

fn spawn(command: SandboxCommand) -> Command {
    let program = command.program;
    let mut process = Command::new(program);
    process
        .args(command.args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    process
}

#[async_trait]
impl<R: SandboxCommandRunner> Sandbox for DockerSandboxAdapter<R> {
    async fn create(&self, config: &SandboxConfig) -> Result<SandboxHandle, SandboxError> {
        validate(config)?;
        let output = self
            .runner
            .run(self.docker_command([
                "create",
                "--read-only",
                "--security-opt=no-new-privileges",
                "--volume",
                &format!("{}:/workspace", config.workspace),
                "--workdir=/workspace",
                "--cpus",
                &config.cpu_count.to_string(),
                "--memory",
                &config.memory_bytes.to_string(),
                "--pids-limit",
                &config.process_limit.to_string(),
                "--network",
                if config.allow_network {
                    "bridge"
                } else {
                    "none"
                },
                "--entrypoint",
                "/bin/sh",
                &config.image,
                "-c",
                "sleep infinity",
            ]))
            .await?;
        if output.status != 0 {
            return Err(failure_reason(&output, "create"));
        }
        let container_id = output.stdout.trim().to_string();
        if container_id.is_empty() {
            return Err(SandboxError::Failed {
                reason: "docker create returned no container id".to_string(),
            });
        }
        Ok(SandboxHandle {
            container_id,
            command: config.command.clone(),
        })
    }

    async fn start(&self, handle: &SandboxHandle) -> Result<(), SandboxError> {
        let output = self
            .runner
            .run(self.docker_command(["start", &handle.container_id]))
            .await?;
        if output.status == 0 {
            return Ok(());
        }
        Err(failure_reason(&output, "start"))
    }

    async fn execute(&self, handle: &SandboxHandle) -> Result<SandboxExecution, SandboxError> {
        let mut args = vec!["exec".to_string(), handle.container_id.clone()];
        args.extend(handle.command.iter().cloned());
        let output = self.runner.run(self.docker_command(args)).await?;
        // `docker exec` returns the tool's exit status: a zero status is a success even when the
        // tool printed something that looks like a Docker diagnostic. Docker errors are only
        // classified for failed invocations, whose output is Docker's own.
        if output.status == 0 {
            return Ok(SandboxExecution {
                exit_code: 0,
                output: format!("{}{}", output.stdout, output.stderr),
            });
        }
        let diagnostics = format!("{}{}", output.stdout, output.stderr).to_ascii_lowercase();
        if diagnostics.contains("cannot connect to the docker daemon")
            || diagnostics.contains("docker daemon is not running")
            || diagnostics.contains("error during connect")
        {
            return Err(SandboxError::Unavailable {
                reason: "docker daemon is unavailable".to_string(),
            });
        }
        if diagnostics.contains("no such container") {
            return Err(SandboxError::NotFound {
                container_id: handle.container_id.clone(),
            });
        }
        Ok(SandboxExecution {
            exit_code: output.status,
            output: format!("{}{}", output.stdout, output.stderr),
        })
    }

    async fn stop(&self, handle: &SandboxHandle) -> Result<SandboxCleanupResult, SandboxError> {
        let output = self
            .runner
            .run(self.docker_command(["stop", &handle.container_id]))
            .await?;
        if output.status == 0 {
            return Ok(SandboxCleanupResult::Completed);
        }
        classify(output)
    }

    async fn cleanup(&self, handle: &SandboxHandle) -> Result<SandboxCleanupResult, SandboxError> {
        let output = self
            .runner
            .run(self.docker_command(["rm", &handle.container_id]))
            .await?;
        if output.status == 0 {
            return Ok(SandboxCleanupResult::Completed);
        }
        classify(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const CONTAINER_ID: &str = "container-id";

    #[derive(Debug, Clone, PartialEq, Eq, Default)]
    enum FixtureBehavior {
        #[default]
        Success,
        SpawnFailure,
        DaemonUnavailable,
        ContainerMissing,
        ToolOutputMentionsDockerError,
        Failure,
    }

    #[derive(Default)]
    struct FixtureRunnerInner {
        behavior: FixtureBehavior,
        commands: Vec<SandboxCommand>,
    }

    #[derive(Clone, Default)]
    struct FixtureRunner {
        inner: Arc<Mutex<FixtureRunnerInner>>,
    }

    impl FixtureRunner {
        fn command(&self) -> SandboxCommand {
            self.inner.lock().unwrap().commands.last().cloned().unwrap()
        }

        fn assert_single_program(&self, expected: &str) {
            assert_eq!(self.command().program, expected);
        }
    }

    #[async_trait]
    impl SandboxCommandRunner for FixtureRunner {
        async fn run(&self, command: SandboxCommand) -> Result<SandboxCommandOutput, SandboxError> {
            self.inner.lock().unwrap().commands.push(command);
            match self.inner.lock().unwrap().behavior.clone() {
                FixtureBehavior::Success => Ok(SandboxCommandOutput {
                    status: 0,
                    stdout: "stdout".to_string(),
                    stderr: String::new(),
                }),
                FixtureBehavior::SpawnFailure => Err(SandboxError::Unavailable {
                    reason: "docker binary not found".to_string(),
                }),
                FixtureBehavior::DaemonUnavailable => Ok(SandboxCommandOutput {
                    status: 1,
                    stdout: String::new(),
                    stderr: "Cannot connect to the Docker daemon".to_string(),
                }),
                FixtureBehavior::ContainerMissing => Ok(SandboxCommandOutput {
                    status: 1,
                    stdout: String::new(),
                    stderr: "Error response from daemon: No such container".to_string(),
                }),
                FixtureBehavior::ToolOutputMentionsDockerError => Ok(SandboxCommandOutput {
                    status: 0,
                    stdout: "no such container; cannot connect to the docker daemon".to_string(),
                    stderr: String::new(),
                }),
                FixtureBehavior::Failure => Ok(SandboxCommandOutput {
                    status: 125,
                    stdout: String::new(),
                    stderr: "docker cleanup failed".to_string(),
                }),
            }
        }
    }

    fn config() -> SandboxConfig {
        SandboxConfig {
            image: "octog-sandbox-image".to_string(),
            workspace: "D:\\test\\workspace".to_string(),
            command: vec!["/bin/echo".to_string(), "sandbox".to_string()],
            cpu_count: 1.5,
            memory_bytes: 268_435_456,
            process_limit: 128,
            allow_network: false,
        }
    }

    fn adapter() -> DockerSandboxAdapter<FixtureRunner> {
        DockerSandboxAdapter::new(FixtureRunner::default())
    }

    fn handle() -> SandboxHandle {
        SandboxHandle {
            container_id: CONTAINER_ID.to_string(),
            command: vec!["/bin/echo".to_string(), "sandbox".to_string()],
        }
    }

    #[tokio::test]
    async fn lifecycle_records_all_docker_commands() {
        let sandbox = adapter();
        let runner = sandbox.runner.clone();
        let created = sandbox.create(&config()).await.unwrap();
        assert_eq!(created.container_id, "stdout");

        sandbox.start(&created).await.unwrap();
        let execution = sandbox.execute(&created).await.unwrap();
        assert_eq!(execution.exit_code, 0);
        assert_eq!(execution.output, "stdout");
        assert_eq!(
            sandbox.stop(&created).await.unwrap(),
            SandboxCleanupResult::Completed
        );
        assert_eq!(
            sandbox.cleanup(&created).await.unwrap(),
            SandboxCleanupResult::Completed
        );

        let commands = runner.inner.lock().unwrap().commands.clone();
        let operations: Vec<_> = commands
            .iter()
            .map(|command| command.args.first().unwrap().as_str())
            .collect();
        assert_eq!(operations, ["create", "start", "exec", "stop", "rm"]);
        runner.assert_single_program("docker");
    }

    #[tokio::test]
    async fn create_contains_all_approved_resource_limits() {
        let sandbox = adapter();
        let runner = sandbox.runner.clone();
        sandbox.create(&config()).await.unwrap();
        let command = runner.command();
        assert_eq!(command.program, "docker");
        assert!(
            command
                .args
                .windows(2)
                .any(|pair| pair == ["--read-only", "--security-opt=no-new-privileges"])
        );
        assert!(command.args.contains(&"--cpus".to_string()));
        assert!(command.args.contains(&"1.5".to_string()));
        assert!(command.args.contains(&"--memory".to_string()));
        assert!(command.args.contains(&"268435456".to_string()));
        assert!(command.args.contains(&"--pids-limit".to_string()));
        assert!(command.args.contains(&"128".to_string()));
        assert!(command.args.contains(&"--network".to_string()));
        assert!(command.args.contains(&"none".to_string()));
        assert!(command.args.windows(2).any(|pair| pair
            == [
                "--volume".to_string(),
                "D:\\test\\workspace:/workspace".to_string()
            ]));
        assert!(command.args.contains(&"--workdir=/workspace".to_string()));
        assert!(
            command
                .args
                .windows(2)
                .any(|pair| pair == ["--entrypoint".to_string(), "/bin/sh".to_string()])
        );
        assert_eq!(command.args.last(), Some(&"sleep infinity".to_string()));
    }

    #[tokio::test]
    async fn allowed_network_uses_the_docker_bridge() {
        let sandbox = adapter();
        let runner = sandbox.runner.clone();
        let mut networked = config();
        networked.allow_network = true;
        sandbox.create(&networked).await.unwrap();
        let command = runner.command();
        assert!(
            command
                .args
                .windows(2)
                .any(|pair| pair == ["--network".to_string(), "bridge".to_string()])
        );
    }

    #[tokio::test]
    async fn docker_unavailable_does_not_fall_back_to_host() {
        let sandbox = adapter();
        let runner = sandbox.runner.clone();
        runner.inner.lock().unwrap().behavior = FixtureBehavior::SpawnFailure;
        let error = sandbox.create(&config()).await.unwrap_err();
        assert_eq!(
            error,
            SandboxError::Unavailable {
                reason: "docker binary not found".to_string()
            }
        );
        let commands = runner.inner.lock().unwrap().commands.clone();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].program, "docker");
    }

    #[tokio::test]
    async fn docker_daemon_unavailability_is_classified() {
        let sandbox = adapter();
        let runner = sandbox.runner.clone();
        runner.inner.lock().unwrap().behavior = FixtureBehavior::DaemonUnavailable;
        let error = sandbox.create(&config()).await.unwrap_err();
        assert_eq!(
            error,
            SandboxError::Unavailable {
                reason: "docker daemon is unavailable".to_string()
            }
        );
    }

    #[tokio::test]
    async fn execute_classifies_docker_failures() {
        let sandbox = adapter();
        let runner = sandbox.runner.clone();
        runner.inner.lock().unwrap().behavior = FixtureBehavior::DaemonUnavailable;
        assert_eq!(
            sandbox.execute(&handle()).await.unwrap_err(),
            SandboxError::Unavailable {
                reason: "docker daemon is unavailable".to_string()
            }
        );
        runner.inner.lock().unwrap().behavior = FixtureBehavior::ContainerMissing;
        assert_eq!(
            sandbox.execute(&handle()).await.unwrap_err(),
            SandboxError::NotFound {
                container_id: CONTAINER_ID.to_string()
            }
        );
    }

    #[tokio::test]
    async fn execute_treats_zero_status_as_success_before_classifying_output() {
        let sandbox = adapter();
        let runner = sandbox.runner.clone();
        runner.inner.lock().unwrap().behavior = FixtureBehavior::ToolOutputMentionsDockerError;

        let execution = sandbox.execute(&handle()).await.unwrap();

        assert_eq!(execution.exit_code, 0);
        assert!(execution.output.contains("no such container"));
        // The same phrase on a failed invocation is still classified as a Docker error.
        runner.inner.lock().unwrap().behavior = FixtureBehavior::ContainerMissing;
        assert_eq!(
            sandbox.execute(&handle()).await,
            Err(SandboxError::NotFound {
                container_id: CONTAINER_ID.to_string()
            })
        );
    }

    #[tokio::test]
    async fn missing_container_is_already_gone_for_stop_and_cleanup() {
        let sandbox = adapter();
        let runner = sandbox.runner.clone();
        runner.inner.lock().unwrap().behavior = FixtureBehavior::ContainerMissing;
        assert_eq!(
            sandbox.stop(&handle()).await.unwrap(),
            SandboxCleanupResult::AlreadyGone
        );
        assert_eq!(
            sandbox.cleanup(&handle()).await.unwrap(),
            SandboxCleanupResult::AlreadyGone
        );
    }

    #[tokio::test]
    async fn cleanup_failure_is_surfaced() {
        let sandbox = adapter();
        let runner = sandbox.runner.clone();
        runner.inner.lock().unwrap().behavior = FixtureBehavior::Failure;
        let error = sandbox.cleanup(&handle()).await.unwrap_err();
        assert_eq!(
            error,
            SandboxError::Failed {
                reason: "docker cleanup failed".to_string()
            }
        );
        assert_eq!(
            runner.command().args,
            vec!["rm".to_string(), CONTAINER_ID.to_string()]
        );
    }

    #[tokio::test]
    async fn rejects_invalid_resource_limits() {
        let sandbox = adapter();
        for (field, value) in [("cpu", 0.0), ("memory", 0.0), ("process", 0.0)] {
            let mut invalid = config();
            match field {
                "cpu" => invalid.cpu_count = value,
                "memory" => invalid.memory_bytes = value as u64,
                _ => invalid.process_limit = value as u32,
            }
            assert!(matches!(
                sandbox.create(&invalid).await,
                Err(SandboxError::InvalidConfig { .. })
            ));
        }
        let mut non_finite = config();
        non_finite.cpu_count = f64::NAN;
        assert!(matches!(
            sandbox.create(&non_finite).await,
            Err(SandboxError::InvalidConfig { .. })
        ));
        let commands = sandbox.runner.inner.lock().unwrap().commands.clone();
        assert!(commands.is_empty());
    }
}
