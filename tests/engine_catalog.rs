// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Catalog behaviour (RFC 0012 §2): ids are validated, duplicates are rejected and lookup
//! failures stay typed, so configuration mistakes surface at registration time instead of on the
//! first prompt.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;

use octog::adapters::engines::registry::EngineCatalog;
use octog::contracts::errors::{AgentError, EngineError};
use octog::contracts::events::AgentEvent;
use octog::contracts::models::EffortTier;
use octog::contracts::ports::{AgentSession, ExecutionEnginePort, SessionOptions};

#[derive(Debug)]
struct FakeSession {
    id: String,
}

#[async_trait]
impl AgentSession for FakeSession {
    fn session_id(&self) -> &str {
        &self.id
    }

    async fn prompt(
        &self,
        _input: String,
        _event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<String, AgentError> {
        Ok(String::new())
    }

    async fn set_effort(&self, _tier: EffortTier) -> Result<(), AgentError> {
        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }

    async fn close(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

#[derive(Debug)]
struct FakeEngine {
    id: &'static str,
}

#[async_trait]
impl ExecutionEnginePort for FakeEngine {
    fn id(&self) -> &'static str {
        self.id
    }

    async fn create_session(
        &self,
        _options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        Ok(Box::new(FakeSession {
            id: format!("{}-session", self.id),
        }))
    }

    async fn health_check(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

fn engine(id: &'static str) -> Arc<dyn ExecutionEnginePort> {
    Arc::new(FakeEngine { id })
}

#[test]
fn registered_engine_is_reachable_by_id() {
    let mut registry = EngineCatalog::new();
    registry
        .register(engine("acp:claude-code"))
        .expect("first registration succeeds");

    let found = registry
        .get("acp:claude-code")
        .expect("engine is registered");
    assert_eq!(found.id(), "acp:claude-code");
    assert_eq!(registry.len(), 1);
    assert!(!registry.is_empty());
}

#[test]
fn ids_are_sorted_regardless_of_registration_order() {
    let mut registry = EngineCatalog::new();
    for id in ["llm:openai", "acp:claude-code", "acp:codex"] {
        registry
            .register(engine(id))
            .expect("registration succeeds");
    }

    assert_eq!(
        registry.ids(),
        ["acp:claude-code", "acp:codex", "llm:openai"],
        "ids must not depend on insertion order"
    );
}

#[test]
fn duplicate_id_is_an_error_instead_of_an_overwrite() {
    let mut registry = EngineCatalog::new();
    registry.register(engine("acp:codex")).expect("first wins");

    let error = registry
        .register(engine("acp:codex"))
        .expect_err("the second registration must be rejected");

    assert_eq!(
        error,
        EngineError::DuplicateId {
            engine: "acp:codex".to_string()
        }
    );
    assert_eq!(registry.len(), 1, "the rejected engine must not replace it");
}

#[test]
fn malformed_ids_are_rejected_at_registration() {
    for id in ["claude-code", "acp:", ":codex", "gemini:cli", "ACP:codex"] {
        let mut registry = EngineCatalog::new();
        let error = registry
            .register(engine(id))
            .expect_err("a malformed id must be rejected");
        assert_eq!(
            error,
            EngineError::InvalidId {
                engine: id.to_string()
            },
            "id {id} must fail validation"
        );
    }
}

#[test]
fn unknown_id_reports_the_full_id() {
    let registry = EngineCatalog::new();
    // `Arc<dyn ExecutionEnginePort>` is not `Debug`, so the result is matched instead of unwrapped.
    match registry.get("acp:gemini") {
        Ok(_) => panic!("an empty registry has no engines"),
        Err(error) => assert_eq!(
            error,
            EngineError::NotFound {
                engine: "acp:gemini".to_string()
            }
        ),
    }
}
