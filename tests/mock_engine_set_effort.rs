// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! `set_effort` degradation semantics (spec §2.3, §17.1).
//!
//! A minimal Mock Engine proves the contracts themselves are implementable, and that:
//!
//! - when the Engine has no dynamic tiers, `set_effort` returns `Ok(())` and takes no effect;
//! - that "accepted but ignored" behaviour never breaks the Session — a later `prompt` still works;
//! - when the Engine declares support, the tier is actually recorded.

use std::sync::Mutex;

use async_trait::async_trait;
use octog::contracts::errors::AgentError;
use octog::contracts::events::AgentEvent;
use octog::contracts::models::{EffortTier, Track};
use octog::contracts::ports::{AgentSession, ExecutionEnginePort, SessionOptions};
use tokio::sync::mpsc;

/// Records the most recently applied tier. `None` means the request was ignored.
type AppliedTier = std::sync::Arc<Mutex<Option<EffortTier>>>;

struct MockSession {
    id: String,
    supports_dynamic_effort: bool,
    applied: AppliedTier,
    closed: Mutex<bool>,
}

#[async_trait]
impl AgentSession for MockSession {
    fn session_id(&self) -> &str {
        &self.id
    }

    async fn prompt(
        &self,
        input: String,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<String, AgentError> {
        if *self.closed.lock().expect("closed lock poisoned") {
            return Err(AgentError::SessionClosed {
                session_id: self.id.clone(),
            });
        }

        let _ = event_tx
            .send(AgentEvent::TextDelta {
                text: input.clone(),
            })
            .await;

        let _ = event_tx.send(AgentEvent::Completed).await;

        Ok(input)
    }

    async fn set_effort(&self, tier: EffortTier) -> Result<(), AgentError> {
        if self.supports_dynamic_effort {
            *self.applied.lock().expect("applied lock poisoned") = Some(tier);
        } else {
            // Spec §2.3: when unsupported, ignore the request, still return Ok(()) and never
            // interrupt the session.
            tracing::debug!(
                engine_session = %self.id,
                effort = %tier,
                "engine does not support dynamic effort; request ignored"
            );
        }

        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }

    async fn close(&self) -> Result<(), AgentError> {
        *self.closed.lock().expect("closed lock poisoned") = true;
        Ok(())
    }
}

struct MockEngine {
    supports_dynamic_effort: bool,
    applied: AppliedTier,
}

#[async_trait]
impl ExecutionEnginePort for MockEngine {
    fn id(&self) -> &'static str {
        "mock:engine"
    }

    async fn create_session(
        &self,
        options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        Ok(Box::new(MockSession {
            id: format!("mock-session-{}", options.track.as_str()),
            supports_dynamic_effort: self.supports_dynamic_effort,
            applied: self.applied.clone(),
            closed: Mutex::new(false),
        }))
    }

    async fn health_check(&self) -> Result<(), AgentError> {
        Ok(())
    }

    fn supports_dynamic_effort(&self) -> bool {
        self.supports_dynamic_effort
    }
}

fn engine(supports_dynamic_effort: bool) -> (MockEngine, AppliedTier) {
    let applied = AppliedTier::default();
    (
        MockEngine {
            supports_dynamic_effort,
            applied: applied.clone(),
        },
        applied,
    )
}

#[tokio::test]
async fn unsupported_engine_accepts_effort_without_applying_it() {
    let (engine, applied) = engine(false);
    assert!(!engine.supports_dynamic_effort());

    let session = engine
        .create_session(SessionOptions::default())
        .await
        .expect("create_session should succeed");

    session
        .set_effort(EffortTier::High)
        .await
        .expect("must return Ok(()) when dynamic effort is unsupported");

    assert_eq!(*applied.lock().unwrap(), None, "tier must not be applied");
    assert_eq!(session.session_id(), "mock-session-chat");
}

#[tokio::test]
async fn unsupported_effort_does_not_break_the_session() {
    let (engine, applied) = engine(false);
    let session = engine
        .create_session(SessionOptions::default())
        .await
        .expect("create_session should succeed");

    session.set_effort(EffortTier::High).await.unwrap();

    let (tx, mut rx) = mpsc::channel(4);
    let reply = session
        .prompt("hello".to_string(), tx)
        .await
        .expect("degradation must not affect the following prompt");

    assert_eq!(reply, "hello");
    assert_eq!(*applied.lock().unwrap(), None);

    let first = rx.recv().await.expect("an event should arrive");
    assert_eq!(first.kind(), "text_delta");
    let second = rx.recv().await.expect("a terminal event should arrive");
    assert!(second.is_terminal());
}

#[tokio::test]
async fn supported_engine_records_the_requested_tier() {
    let (engine, applied) = engine(true);
    assert!(engine.supports_dynamic_effort());

    let session = engine
        .create_session(SessionOptions {
            track: Track::Task,
            effort: EffortTier::Low,
            ..SessionOptions::default()
        })
        .await
        .expect("create_session should succeed");

    session.set_effort(EffortTier::High).await.unwrap();
    assert_eq!(*applied.lock().unwrap(), Some(EffortTier::High));
}

#[tokio::test]
async fn closed_session_rejects_prompt() {
    let (engine, _applied) = engine(true);
    let session = engine
        .create_session(SessionOptions::default())
        .await
        .expect("create_session should succeed");

    session.close().await.unwrap();

    let (tx, _rx) = mpsc::channel(1);
    let err = session
        .prompt("hello".to_string(), tx)
        .await
        .expect_err("a closed session must reject prompts");

    assert!(matches!(err, AgentError::SessionClosed { .. }));
}
