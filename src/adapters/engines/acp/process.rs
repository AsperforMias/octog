// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Child-process lifecycle for an ACP agent (spec §5 items 1, 6, 7, 9).
//!
//! Two responsibilities live here: capturing stderr from the moment the process exists (so an
//! agent that dies during the handshake still produces a diagnosable error), and tearing the whole
//! process tree down in two stages.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::contracts::errors::{AgentError, EngineError};

use super::config::AcpEngineConfig;

/// Upper bound on the stderr text kept for diagnostics.
///
/// stderr is an unbounded stream from an untrusted process; keeping all of it would let an agent
/// exhaust memory. 8 KiB is enough to carry a stack trace tail or a CLI usage error.
const STDERR_CAP: usize = 8 * 1024;

/// Marker appended when the capture was truncated.
const TRUNCATION_MARKER: &str = "\n[stderr truncated]";

/// A bounded, shared capture of the child's stderr.
#[derive(Debug, Default)]
struct StderrBuffer {
    bytes: Vec<u8>,
    truncated: bool,
}

impl StderrBuffer {
    /// Appends `chunk`, keeping at most [`STDERR_CAP`] bytes.
    fn push(&mut self, chunk: &[u8]) {
        let room = STDERR_CAP.saturating_sub(self.bytes.len());
        if room == 0 {
            self.truncated = true;
            return;
        }
        let take = room.min(chunk.len());
        self.bytes.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            self.truncated = true;
        }
    }

    /// Renders the captured text, with the marker when it was cut.
    fn render(&self) -> String {
        let text = String::from_utf8_lossy(&self.bytes).trim_end().to_string();
        if self.truncated {
            format!("{text}{TRUNCATION_MARKER}")
        } else {
            text
        }
    }
}

/// How long to wait for the exit status once stderr has closed.
///
/// stderr reaching EOF means the child is gone, but `try_wait` only *samples* the status: on a
/// loaded runner the exit can still be a moment away from being observable, and reporting
/// "still running" for a process that has plainly died reads as a contradiction.
const EXIT_STATUS_GRACE: Duration = Duration::from_millis(500);

/// A spawned agent process plus its stderr capture.
#[derive(Debug)]
pub(super) struct SpawnedAgent {
    child: Child,
    stderr: Arc<Mutex<StderrBuffer>>,
    stderr_reader: JoinHandle<()>,
}

impl SpawnedAgent {
    /// Spawns the agent with the isolated environment from [`AcpEngineConfig`].
    ///
    /// The caller owns stdin/stdout and hands them to the protocol transport; stderr stays here so
    /// errors can quote it.
    pub(super) async fn spawn(
        config: &AcpEngineConfig,
        engine_id: &str,
        workdir: &Path,
    ) -> Result<(Self, ChildStdin, ChildStdout), AgentError> {
        let (mut command, profile) = config.build_command(engine_id, workdir)?;
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let mut child = command
            .spawn()
            .map_err(|error| startup_failed(engine_id, format!("cannot spawn agent: {error}")))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| startup_failed(engine_id, "agent stdin was not captured".to_string()))?;
        let stdout = child.stdout.take().ok_or_else(|| {
            startup_failed(engine_id, "agent stdout was not captured".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            startup_failed(engine_id, "agent stderr was not captured".to_string())
        })?;

        debug!(
            engine = engine_id,
            profile = %profile.display(),
            workdir = %workdir.display(),
            "acp agent spawned with a cleared environment"
        );

        let capture = Arc::new(Mutex::new(StderrBuffer::default()));
        let stderr_reader = spawn_stderr_reader(stderr, capture.clone());

        Ok((
            Self {
                child,
                stderr: capture,
                stderr_reader,
            },
            stdin,
            stdout,
        ))
    }

    /// Captured stderr so far, for error messages and audit logs.
    pub(super) fn stderr_text(&self) -> String {
        self.stderr
            .lock()
            .map(|buffer| buffer.render())
            .unwrap_or_default()
    }

    /// Exit status if the process already finished.
    pub(super) fn exit_status(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.to_string()),
            Ok(None) => None,
            Err(error) => Some(format!("cannot read exit status: {error}")),
        }
    }

    /// Builds the error raised when the agent dies before or during the handshake.
    ///
    /// stderr is drained first: the reader task is the only writer of the capture, and calling
    /// this microseconds after the child died would otherwise quote a half-written buffer. The
    /// exit status is then awaited for a bounded time rather than sampled once, so a runner that is
    /// slow to make the status observable still reports the real status instead of "still running".
    pub(super) async fn early_exit_error(&mut self, engine_id: &str) -> AgentError {
        self.finish().await;
        let status = match self.exit_status() {
            Some(status) => Some(status),
            None => match timeout(EXIT_STATUS_GRACE, self.child.wait()).await {
                Ok(Ok(status)) => Some(status.to_string()),
                _ => None,
            },
        };

        let stderr = self.stderr_text();
        // An unobserved status is not the same claim as "it exited": the connection can close while
        // the process is still alive, so the wording must not invent an exit.
        let reason = match (status, stderr.is_empty()) {
            (Some(status), false) => {
                format!("agent exited during the handshake ({status}): {stderr}")
            }
            (Some(status), true) => {
                format!("agent exited during the handshake ({status}) with no stderr output")
            }
            (None, false) => format!(
                "the agent connection closed during the handshake (no exit status observed): {stderr}"
            ),
            (None, true) => {
                "the agent connection closed during the handshake (no exit status observed)"
                    .to_string()
            }
        };
        AgentError::Engine(EngineError::StartupFailed {
            engine: engine_id.to_string(),
            reason,
        })
    }

    /// Stops the agent: stdin EOF, then `SIGTERM`, then `SIGKILL`, all aimed at the process tree.
    ///
    /// Escalation is bounded in time so `close()` cannot hang on an agent that ignores both EOF
    /// and `SIGTERM`: each stage gets `grace`, and the final `SIGKILL` is followed by a bounded
    /// wait for the reaping.
    pub(super) async fn terminate(&mut self, engine_id: &str, grace: Duration) {
        if let Ok(status) = timeout(grace, self.child.wait()).await {
            debug!(engine = engine_id, status = ?status.map(|s| s.to_string()), "agent exited after stdin EOF");
            self.finish().await;
            return;
        }

        warn!(
            engine = engine_id,
            "agent did not exit after stdin EOF; escalating to SIGTERM"
        );
        signal_tree(&mut self.child, SignalKind::Term);

        if let Ok(status) = timeout(grace, self.child.wait()).await {
            debug!(engine = engine_id, status = ?status.map(|s| s.to_string()), "agent exited after SIGTERM");
            self.finish().await;
            return;
        }

        warn!(
            engine = engine_id,
            "agent ignored SIGTERM; escalating to SIGKILL"
        );
        signal_tree(&mut self.child, SignalKind::Kill);
        let _ = timeout(grace, self.child.wait()).await;
        self.finish().await;
    }

    /// Waits for the stderr reader to observe EOF, so the capture is complete before an error is
    /// built from it.
    pub(super) async fn finish(&mut self) {
        if !self.stderr_reader.is_finished() {
            let _ = timeout(Duration::from_millis(500), &mut self.stderr_reader).await;
        }
    }
}

/// Signals the whole process tree the child leads.
///
/// The tree, not the child: an agent launched through `npx` is `npx -> node`, and killing only the
/// direct child leaves `node` running and holding the pipes, so the transport never sees EOF and
/// the Session leaks a process it can no longer reach (spec §5.2).
fn signal_tree(child: &mut Child, kind: SignalKind) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal};
        let Some(pid) = child.id() else {
            return;
        };
        let Some(pid) = Pid::from_raw(pid.cast_signed()) else {
            return;
        };
        let signal = match kind {
            SignalKind::Term => Signal::TERM,
            SignalKind::Kill => Signal::KILL,
        };
        // ESRCH just means the group is already gone.
        let _ = rustix::process::kill_process_group(pid, signal);
    }
    #[cfg(windows)]
    {
        // Windows has no signal a console process can handle the way SIGTERM is handled: an
        // unforced `taskkill` only posts `WM_CLOSE`, which a Node CLI never sees, and the command
        // fails without terminating anything. Attempting it would spend a whole grace period on a
        // stage that cannot succeed, so escalation starts at the forced tree kill. The wait that
        // precedes it (stdin EOF) is unchanged.
        if matches!(kind, SignalKind::Term) {
            return;
        }
        // A Job Object is the documented mechanism, but every API that creates one is `unsafe`,
        // and this crate forbids unsafe code. `taskkill /T /F` is the safe equivalent: it walks
        // the tree by parent id and terminates every member.
        let Some(pid) = child.id() else {
            return;
        };
        let killed = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        // `taskkill` missing or refusing: killing the direct child still beats leaving it, even
        // though the grandchildren are then out of reach.
        if !killed {
            let _ = child.start_kill();
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = kind;
        let _ = child.start_kill();
    }
}

/// Signal to send during teardown.
#[derive(Debug, Clone, Copy)]
enum SignalKind {
    Term,
    Kill,
}

fn startup_failed(engine_id: &str, reason: String) -> AgentError {
    AgentError::Engine(EngineError::StartupFailed {
        engine: engine_id.to_string(),
        reason,
    })
}

/// Drains stderr into the bounded capture until the stream closes.
fn spawn_stderr_reader(
    mut stderr: ChildStderr,
    capture: Arc<Mutex<StderrBuffer>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = [0u8; 1024];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => {
                    if let Ok(mut buffer) = capture.lock() {
                        buffer.push(&chunk[..read]);
                    }
                }
                Err(error) => {
                    debug!(error = %error, "agent stderr could not be read");
                    break;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_capture_is_bounded_and_marked() {
        let mut buffer = StderrBuffer::default();
        buffer.push(&vec![b'a'; STDERR_CAP - 10]);
        assert!(!buffer.truncated);
        buffer.push(b"0123456789abcdef");
        assert!(buffer.truncated, "overflow must be recorded");
        assert_eq!(buffer.bytes.len(), STDERR_CAP);
        assert!(buffer.render().ends_with(TRUNCATION_MARKER.trim()));
    }

    #[tokio::test]
    async fn terminate_escalates_to_sigkill_and_reaps() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        // `sh` that ignores SIGTERM and never reads stdin: EOF and SIGTERM are both ineffective,
        // so only the SIGKILL stage can end it.
        let config = AcpEngineConfig::new("sh", dir.path())
            .args(["-c", "trap '' TERM; while :; do sleep 0.05; done"]);
        let (mut agent, stdin, _stdout) = SpawnedAgent::spawn(&config, "acp:test", dir.path())
            .await
            .expect("spawn succeeds");
        drop(stdin);

        let grace = Duration::from_millis(100);
        let started = std::time::Instant::now();
        agent.terminate("acp:test", grace).await;
        let elapsed = started.elapsed();

        assert!(
            agent.exit_status().is_some(),
            "the child must be reaped after SIGKILL"
        );
        // Three stages of `grace` are expected. The extra second covers what the stages do not
        // bound: on Windows the forced kill runs `taskkill`, and the cost of starting that
        // process is outside this code's control. A teardown that failed to terminate would be
        // an order of magnitude above this bound, not a few milliseconds.
        assert!(
            elapsed < grace * 4 + Duration::from_secs(1),
            "teardown must stay bounded, took {elapsed:?}"
        );
    }

    /// The grandchild is the point: `npx -> node` and `cmd -> ping` both leave a process that
    /// inherited the pipes.
    ///
    /// The assertion does not enumerate processes (which would be racy and platform specific) but
    /// reads stdout to the end: a leaked grandchild still holds the write end, so the read would
    /// block instead of seeing EOF. That is exactly the failure the protocol transport shows when
    /// the tree is not reclaimed. The consequence for a *failing* run is worth knowing: the
    /// grandchild also holds this test binary's stdout, so the report arrives only once that
    /// process is gone — the defect being demonstrated is the hang.
    #[tokio::test]
    async fn terminate_reclaims_grandchildren_that_hold_the_pipes() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        #[cfg(unix)]
        let config = AcpEngineConfig::new("sh", dir.path()).args(["-c", "sleep 60 & wait"]);
        #[cfg(windows)]
        let config = AcpEngineConfig::new("cmd", dir.path()).args(["/c", "ping -t 127.0.0.1"]);

        let (mut agent, stdin, mut stdout) = SpawnedAgent::spawn(&config, "acp:test", dir.path())
            .await
            .expect("spawn succeeds");
        drop(stdin);

        agent
            .terminate("acp:test", Duration::from_millis(200))
            .await;

        let drained = tokio::time::timeout(Duration::from_secs(10), async {
            let mut sink = Vec::new();
            let _ = stdout.read_to_end(&mut sink).await;
        })
        .await;

        assert!(
            drained.is_ok(),
            "a grandchild is still holding the pipe open: the process tree was not reclaimed"
        );
        assert!(
            agent.exit_status().is_some(),
            "the direct child must be reaped"
        );
    }
}
