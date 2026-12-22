// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Engine routing policy: which Engine serves which Track (spec §2.2).
//!
//! These types carry configuration only; they hold no Engine handles and do no IO, so both the
//! configuration loader and the router adapter can depend on them without inverting the layering
//! (`bootstrap` may name `kernel`, `adapters` may name `kernel`).
//!
//! Whether an id is actually registered is **not** decided here: that is a runtime fact and the
//! router reports it as an error. Rejecting unknown ids at configuration time would require the
//! loader to know the registry, which is exactly the coupling this module avoids.

use crate::contracts::models::Track;

/// Engine id per Track, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineRouting {
    chat: String,
    task: String,
}

impl EngineRouting {
    /// Builds the routing table from the configured ids.
    pub fn new(chat: impl Into<String>, task: impl Into<String>) -> Self {
        Self {
            chat: chat.into(),
            task: task.into(),
        }
    }

    /// Engine id serving `track`.
    pub fn for_track(&self, track: Track) -> &str {
        match track {
            Track::Chat => &self.chat,
            Track::Task => &self.task,
        }
    }

    /// Engine id configured for the Interactive Track.
    pub fn chat(&self) -> &str {
        &self.chat
    }

    /// Engine id configured for the Background Track.
    pub fn task(&self) -> &str {
        &self.task
    }
}

impl Default for EngineRouting {
    /// Defaults from spec §2.2: chat goes straight to a model, tasks go to an external Agent.
    fn default() -> Self {
        Self::new(llm_engine_id("openai"), "acp:claude-code")
    }
}

/// Engine id under which a model-provider dialect is registered (spec §2.2).
///
/// The id names the dialect, not the vendor: a "compatible" endpoint must not answer to the OpenAI
/// id. The default routing target and the registration both resolve through this function, so a
/// configured provider cannot end up on a Track nobody serves.
pub fn llm_engine_id(dialect: &str) -> &'static str {
    if dialect.trim().eq_ignore_ascii_case("openai-compatible") {
        "llm:openai-compatible"
    } else {
        "llm:openai"
    }
}

/// Substitute Engine per Track, used only when the preferred one cannot be reached.
///
/// Each Track carries an `Option`, so "fallback enabled but no target configured" cannot be
/// expressed. `None` for a Track means the spec default: fail, never substitute.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FallbackPolicy {
    chat: Option<String>,
    task: Option<String>,
}

impl FallbackPolicy {
    /// Builds a policy from per-Track targets; `None` disables fallback for that Track.
    pub fn new(chat: Option<String>, task: Option<String>) -> Self {
        Self { chat, task }
    }

    /// Substitute Engine for `track`, or `None` when fallback is disabled for it.
    pub fn target(&self, track: Track) -> Option<&str> {
        match track {
            Track::Chat => self.chat.as_deref(),
            Track::Task => self.task.as_deref(),
        }
    }

    /// Substitute Engine configured for the Interactive Track.
    pub fn chat(&self) -> Option<&str> {
        self.chat.as_deref()
    }

    /// Substitute Engine configured for the Background Track.
    pub fn task(&self) -> Option<&str> {
        self.task.as_deref()
    }

    /// Whether no Track allows a substitute.
    pub fn is_disabled(&self) -> bool {
        self.chat.is_none() && self.task.is_none()
    }
}
