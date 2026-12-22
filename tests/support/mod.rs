// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Shared helpers for the Phase 22 integration tests: starting the real `octog` binary against a
//! temporary data directory and waiting for its `/healthz` identity.

// Each integration test compiles this module on its own, so no single test uses every helper.
#![allow(dead_code)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Upper bound for a cold start (SQLite migrations included) before the test gives up.
pub const START_DEADLINE: Duration = Duration::from_secs(120);

/// An `octog` process started by the test; stopping it reaps the child so its pid is dead, and
/// dropping it un-stopped kills the child so a failed assertion leaves no orphan behind.
pub struct Instance {
    /// Port the instance listens on.
    pub port: u16,
    /// Data directory the instance was given.
    pub data_dir: PathBuf,
    /// The child process.
    child: Option<Child>,
}

impl Instance {
    /// Process id of the instance, as recorded in the data-directory lease.
    pub fn pid(&self) -> u32 {
        self.child
            .as_ref()
            .expect("the instance is still running")
            .id()
    }

    /// The child process, while the instance still owns it.
    fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("the instance is still running")
    }

    /// Stops the instance and returns its exit status.
    pub fn stop(mut self) -> ExitStatus {
        let mut child = self.child.take().expect("the instance is still running");
        let _ = child.kill();
        child.wait().expect("reap the octog process")
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A loopback port that was free a moment ago.
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind an ephemeral port")
        .local_addr()
        .expect("local address")
        .port()
}

/// Starts the real binary with `OCTOG_DATA_DIR` and `OCTOG_SERVICE_BIND` set, plus `extra_env`.
pub fn spawn(data_dir: &Path, port: u16, extra_env: &[(&str, &str)]) -> Instance {
    let mut command = Command::new(env!("CARGO_BIN_EXE_octog"));
    command
        .env("OCTOG_DATA_DIR", data_dir)
        .env("OCTOG_SERVICE_BIND", format!("127.0.0.1:{port}"))
        .env_remove("OCTOG_BOOT_ID")
        .env_remove("OCTOG_SIGNAL_SOURCES_FILE");
    for (name, value) in extra_env {
        command.env(name, value);
    }
    let child = command.spawn().expect("spawn octog");
    Instance {
        port,
        data_dir: data_dir.to_path_buf(),
        child: Some(child),
    }
}

/// Polls `/healthz` until it answers `200`, panicking with the child's exit status when the
/// process gives up first.
pub async fn wait_healthy(instance: &mut Instance) -> Value {
    let client = reqwest::Client::builder()
        // The probe targets the loopback interface; a host proxy must never intercept it.
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("http client");
    let started = Instant::now();
    loop {
        if let Some(status) = instance.child().try_wait().expect("poll the octog process") {
            panic!("octog exited with {status} before answering /healthz");
        }
        if let Ok(response) = client
            .get(format!("http://127.0.0.1:{}/healthz", instance.port))
            .send()
            .await
        {
            let status = response.status();
            let body = response.bytes().await.expect("health body");
            assert_eq!(status, reqwest::StatusCode::OK, "{:?}", body);
            return serde_json::from_slice(&body).expect("health JSON");
        }
        assert!(
            started.elapsed() < START_DEADLINE,
            "octog did not answer /healthz within {START_DEADLINE:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Issues `GET <path>` and returns the status and JSON body.
pub async fn get_json(port: u16, path: &str) -> (reqwest::StatusCode, Value) {
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client")
        .get(format!("http://127.0.0.1:{port}{path}"))
        .send()
        .await
        .expect("request");
    let status = response.status();
    let body = response.bytes().await.expect("body");
    (status, serde_json::from_slice(&body).expect("JSON body"))
}

/// Whether `value` is `len` lowercase hex characters.
pub fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
