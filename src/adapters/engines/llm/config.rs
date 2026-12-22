// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Model-provider engine configuration (RFC 0012 §5).

use std::time::Duration;

use crate::contracts::errors::{AgentError, EngineError};

/// Default step budget for one turn.
const DEFAULT_MAX_STEPS: u32 = 8;

/// Default per-request budget. Long enough for a slow provider, short enough that a hung socket
/// does not pin a Session forever.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Which provider dialect the endpoint speaks.
///
/// The distinction exists because capability claims are only trustworthy for the provider that
/// documents them: an OpenAI-compatible endpoint is compatible in *shape*, not in feature set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// OpenAI itself.
    OpenAi,
    /// Anything that speaks the OpenAI wire format.
    OpenAiCompatible,
}

impl ProviderKind {
    /// Stable string form for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiCompatible => "openai-compatible",
        }
    }
}

/// Configuration for [`super::ModelProviderEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmEngineConfig {
    base_url: String,
    api_key_env: Option<String>,
    model: String,
    provider: ProviderKind,
    max_steps: u32,
    request_timeout: Duration,
    reasoning_field: Option<String>,
    supports_reasoning_effort: bool,
}

impl LlmEngineConfig {
    /// Builds a configuration for `model` at `base_url`.
    pub fn new(model: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key_env: None,
            model: model.into(),
            provider: ProviderKind::OpenAi,
            max_steps: DEFAULT_MAX_STEPS,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            reasoning_field: None,
            supports_reasoning_effort: false,
        }
    }

    /// Name of the environment variable holding the API key.
    ///
    /// Only the **name** is stored; the value is read at request time and never logged.
    pub fn api_key_env(mut self, name: impl Into<String>) -> Self {
        self.api_key_env = Some(name.into());
        self
    }

    /// Selects the provider dialect.
    pub fn provider(mut self, provider: ProviderKind) -> Self {
        self.provider = provider;
        self
    }

    /// Uses a different model for one Session.
    ///
    /// One registration can therefore serve several models; the routing table only has to name
    /// the engine, not every model behind it.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Repoints the endpoint, keeping every other setting.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Sets how many tool-calling rounds one turn may use.
    pub fn max_steps(mut self, steps: u32) -> Self {
        self.max_steps = steps;
        self
    }

    /// Sets the budget for one HTTP request.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Field name that carries reasoning text in `delta` (for example `reasoning_content`).
    ///
    /// Unset means reasoning output is not parsed at all, which is the default: guessing a field
    /// name would silently turn unrelated content into thought events.
    pub fn reasoning_field(mut self, field: impl Into<String>) -> Self {
        self.reasoning_field = Some(field.into());
        self
    }

    /// Declares that an OpenAI-compatible endpoint supports `reasoning_effort`.
    ///
    /// Ignored for [`ProviderKind::OpenAi`], where support comes from the model-family table.
    pub fn supports_reasoning_effort(mut self, supported: bool) -> Self {
        self.supports_reasoning_effort = supported;
        self
    }

    /// Endpoint root, without a trailing slash.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Configured model name.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Provider dialect.
    pub fn provider_kind(&self) -> ProviderKind {
        self.provider
    }

    /// Step budget for one turn.
    pub fn max_steps_value(&self) -> u32 {
        self.max_steps
    }

    /// Per-request budget.
    pub fn request_timeout_value(&self) -> Duration {
        self.request_timeout
    }

    /// Configured reasoning field, if any.
    pub fn reasoning_field_value(&self) -> Option<&str> {
        self.reasoning_field.as_deref()
    }

    /// Whether the configuration claims `reasoning_effort` support (compatible providers only).
    pub fn declares_reasoning_effort(&self) -> bool {
        self.supports_reasoning_effort
    }

    /// Name of the API-key environment variable, if one is configured.
    pub fn api_key_variable(&self) -> Option<&str> {
        self.api_key_env.as_deref()
    }

    /// URL of the chat-completions endpoint.
    pub fn completions_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }

    /// Rejects configurations that cannot work.
    pub fn validate(&self, engine_id: &str) -> Result<(), AgentError> {
        let invalid = |reason: &str| {
            AgentError::Engine(EngineError::StartupFailed {
                engine: engine_id.to_string(),
                reason: reason.to_string(),
            })
        };
        if self.model.trim().is_empty() {
            return Err(invalid("model must not be empty"));
        }
        if !(self.base_url.starts_with("http://") || self.base_url.starts_with("https://")) {
            return Err(invalid(&format!(
                "base_url must start with http:// or https://, got {}",
                self.base_url
            )));
        }
        if self.max_steps == 0 {
            return Err(invalid("max_steps must be greater than zero"));
        }
        if self.request_timeout.is_zero() {
            return Err(invalid("request_timeout must be greater than zero"));
        }
        if let Some(name) = &self.api_key_env
            && name.trim().is_empty()
        {
            return Err(invalid("api_key_env must not be an empty variable name"));
        }
        if let Some(field) = &self.reasoning_field
            && field.trim().is_empty()
        {
            return Err(invalid("reasoning_field must not be empty when set"));
        }
        Ok(())
    }
}
