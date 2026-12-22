// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Registry of available Engines, keyed by id (RFC 0012 §2).
//!
//! The registry is a lookup table, not a policy: it does not run health checks, does not retry
//! and does not know about Tracks. Those decisions belong to [`super::engine_selector::EngineSelector`].

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::contracts::errors::EngineError;
use crate::contracts::models::EngineKind;
use crate::contracts::ports::ExecutionEnginePort;

/// Engines known to this process, addressable by their stable id.
#[derive(Default)]
pub struct EngineCatalog {
    /// A `BTreeMap` keeps [`EngineCatalog::ids`] deterministic, so logs and tests do not depend
    /// on insertion order.
    engines: BTreeMap<String, Arc<dyn ExecutionEnginePort>>,
}

impl EngineCatalog {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `engine` under its own id.
    ///
    /// Registering the same id twice is an error instead of a silent overwrite: two adapters
    /// fighting over one id is a wiring bug that configuration cannot reveal afterwards.
    /// Ids must also follow `<acp|llm>:<name>`, so a typo cannot create an unreachable Engine.
    pub fn register(&mut self, engine: Arc<dyn ExecutionEnginePort>) -> Result<(), EngineError> {
        let id = engine.id().to_string();
        if EngineKind::from_id(&id).is_none() {
            return Err(EngineError::InvalidId {
                engine: id.to_string(),
            });
        }
        if self.engines.contains_key(id.as_str()) {
            return Err(EngineError::DuplicateId {
                engine: id.to_string(),
            });
        }
        self.engines.insert(id, engine);
        Ok(())
    }

    /// Returns the Engine registered under `id`.
    pub fn get(&self, id: &str) -> Result<Arc<dyn ExecutionEnginePort>, EngineError> {
        self.engines
            .get(id)
            .cloned()
            .ok_or_else(|| EngineError::NotFound {
                engine: id.to_string(),
            })
    }

    /// Registered ids, sorted.
    pub fn ids(&self) -> Vec<&str> {
        self.engines.keys().map(String::as_str).collect()
    }

    /// Number of registered Engines.
    pub fn len(&self) -> usize {
        self.engines.len()
    }

    /// Whether no Engine is registered.
    pub fn is_empty(&self) -> bool {
        self.engines.is_empty()
    }
}

/// Prints the registered ids only: Engines carry runtime handles, and dumping them would either
/// need a `Debug` bound on the Port (which no adapter needs) or print something useless.
impl std::fmt::Debug for EngineCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineCatalog")
            .field("ids", &self.ids())
            .finish()
    }
}
