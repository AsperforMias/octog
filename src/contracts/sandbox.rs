// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Docker Sandbox contracts (spec section 14.1).

use async_trait::async_trait;
use thiserror::Error;

/// Container filesystem, resource and execution policy.
#[derive(Debug, Clone, PartialEq)]
pub struct SandboxConfig {
    /// Container image providing the filesystem.
    pub image: String,
    /// Host directory mounted read-write at `/workspace`.
    pub workspace: String,
    /// Container-safe executable and arguments run by `docker exec`.
    pub command: Vec<String>,
    /// CPUs available to the container.
    pub cpu_count: f64,
    /// Memory available to the container.
    pub memory_bytes: u64,
    /// Maximum concurrently running container processes.
    pub process_limit: u32,
    /// Whether outbound network access is allowed.
    pub allow_network: bool,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            image: "octog-sandbox-image".to_string(),
            workspace: ".".to_string(),
            command: vec!["/bin/true".to_string()],
            cpu_count: 1.0,
            memory_bytes: 256 * 1024 * 1024,
            process_limit: 128,
            allow_network: false,
        }
    }
}

/// The stable result of creating a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxHandle {
    /// Docker container identity.
    pub container_id: String,
    /// Container-safe executable and arguments used by [`Sandbox::execute`].
    pub command: Vec<String>,
}

/// Normalized process result from a container execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxExecution {
    /// Process exit code.
    pub exit_code: i32,
    /// Combined stdout and stderr.
    pub output: String,
}

/// Result of stopping or deleting a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxCleanupResult {
    /// Docker confirmed the requested lifecycle transition.
    Completed,
    /// Docker reports the container was already absent.
    AlreadyGone,
}

/// Sandbox lifecycle and execution failures.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SandboxError {
    /// Docker is missing or cannot be reached; host execution is never used as a fallback.
    #[error("docker sandbox unavailable: {reason}")]
    Unavailable {
        /// Sanitized reason.
        reason: String,
    },
    /// Configuration or arguments violate the Sandbox policy.
    #[error("invalid sandbox configuration: {reason}")]
    InvalidConfig {
        /// Rejected field or invariant.
        reason: String,
    },
    /// Docker rejected the request.
    #[error("docker sandbox operation failed: {reason}")]
    Failed {
        /// Sanitized reason.
        reason: String,
    },
    /// The requested container does not exist.
    #[error("sandbox container {container_id} not found")]
    NotFound {
        /// Missing container identity.
        container_id: String,
    },
}

/// Lifecycle boundary for one Docker-controlled process tree.
///
/// A Docker Sandbox constrains accidental filesystem, network, CPU, memory and process growth.
/// It is **not** a multi-tenant isolation boundary and must not be presented as one.
#[async_trait]
pub trait Sandbox: Send + Sync {
    /// Creates a stopped container with the configured limits and mounts.
    async fn create(&self, config: &SandboxConfig) -> Result<SandboxHandle, SandboxError>;

    /// Starts a container previously returned by [`Sandbox::create`].
    async fn start(&self, handle: &SandboxHandle) -> Result<(), SandboxError>;

    /// Executes the configured command and captures its result.
    async fn execute(&self, handle: &SandboxHandle) -> Result<SandboxExecution, SandboxError>;

    /// Stops a running container.
    async fn stop(&self, handle: &SandboxHandle) -> Result<SandboxCleanupResult, SandboxError>;

    /// Removes a stopped container and reports any cleanup failure.
    async fn cleanup(&self, handle: &SandboxHandle) -> Result<SandboxCleanupResult, SandboxError>;
}
