// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Composition tests: what the runtime can actually reach after wiring (spec §3.2 item 6).
//!
//! These assertions are deliberately about **ids**, not about whether the agent binaries happen to
//! be installed: registration must not depend on the host, or the same build would report different
//! capabilities on different machines. Whether `npx` exists is `health_check`'s question.

use tempfile::TempDir;

use octog::bootstrap::{Composition, Config, LlmSettings, build};
use octog::contracts::models::{EngineKind, Track};
use octog::contracts::ports::SessionOptions;

fn composition() -> (TempDir, Composition) {
    let dir = TempDir::new().expect("temporary directory");
    let config = Config::new(dir.path());
    let composition = build(&config);
    (dir, composition)
}

#[test]
fn the_acp_presets_are_registered() {
    let (_dir, composition) = composition();

    assert_eq!(
        composition.engine_ids(),
        ["acp:claude-code", "acp:codex"],
        "the two ACP agents this phase supports must be reachable by id"
    );
}

#[test]
fn every_registered_id_parses_as_an_engine_id() {
    let (_dir, composition) = composition();

    for id in composition.engine_ids() {
        let (kind, name) = EngineKind::from_id(id)
            .unwrap_or_else(|| panic!("registered engine `{id}` is malformed"));
        assert_eq!(kind, EngineKind::Acp, "`{id}` must be an ACP engine");
        assert!(
            !name.is_empty(),
            "the `<name>` half of `{id}` must not be empty"
        );
    }
}

#[test]
fn routing_and_fallback_come_from_configuration_not_from_the_wiring() {
    let dir = TempDir::new().expect("temporary directory");
    let config = Config::new(dir.path());
    let composition = build(&config);

    // The registry never rewrites the routing table: what the config said is what the router uses.
    assert_eq!(composition.routing(), config.routing());
    assert_eq!(composition.fallback(), config.fallback());
    assert_eq!(
        composition.routing().for_track(Track::Chat),
        "llm:openai",
        "the chat track default is the model-provider engine"
    );
    assert_eq!(
        composition.routing().for_track(Track::Task),
        "acp:claude-code",
        "the task track default is an ACP agent"
    );
}

/// The chat track defaults to an engine that is not registered in this phase. Asking for it must
/// produce a diagnosed error, not a panic and not a silent substitution.
#[tokio::test]
async fn an_unregistered_engine_fails_with_its_id() {
    let (dir, composition) = composition();
    let options = SessionOptions {
        track: Track::Chat,
        workdir: dir.path().display().to_string(),
        ..SessionOptions::default()
    };

    let error = match composition.router().create_session(options).await {
        Ok(_) => panic!("llm:openai is not registered in this phase"),
        Err(error) => error,
    };

    assert!(
        error.to_string().contains("llm:openai"),
        "the failure must name the engine that is missing: {error}"
    );
}

#[test]
fn a_configured_provider_is_registered_under_its_dialect() {
    let dir = TempDir::new().expect("temporary directory");
    let config = Config::new(dir.path()).with_llm(LlmSettings {
        base_url: "https://api.example.invalid/v1".to_string(),
        model: "gpt-4o".to_string(),
        api_key_env: None,
        provider: "openai".to_string(),
    });

    let composition = build(&config);
    let ids = composition.engine_ids();
    assert!(
        ids.iter().any(|id| id == "llm:openai:chat"),
        "a configured OpenAI endpoint must be reachable: {ids:?}"
    );
}

#[test]
fn a_compatible_provider_does_not_claim_to_be_openai() {
    let dir = TempDir::new().expect("temporary directory");
    let config = Config::new(dir.path()).with_llm(LlmSettings {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        model: "local-model".to_string(),
        api_key_env: None,
        provider: "openai-compatible".to_string(),
    });

    let ids = build(&config).engine_ids().to_vec();
    assert!(
        ids.iter().any(|id| id == "llm:openai-compatible:chat"),
        "a compatible endpoint must be addressable as itself: {ids:?}"
    );
    assert!(
        !ids.iter().any(|id| id == "llm:openai"),
        "a compatible endpoint must not answer to the OpenAI id: {ids:?}"
    );
}

/// A compatible endpoint is registered as `llm:openai-compatible`. Leaving the Interactive Track on the
/// built-in `llm:openai` default would make every turn fail with "not found" on a runtime that was
/// configured correctly, so the default has to follow the dialect.
#[test]
fn the_chat_default_follows_the_configured_dialect() {
    let dir = TempDir::new().expect("temporary directory");
    let config = Config::new(dir.path()).with_llm(LlmSettings {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        model: "local-model".to_string(),
        api_key_env: None,
        provider: "openai-compatible".to_string(),
    });

    let composition = build(&config);
    let chat = composition.routing().for_track(Track::Chat);

    assert_eq!(chat, "llm:openai-compatible:chat");
    assert!(
        composition.engine_ids().iter().any(|id| id == chat),
        "the Interactive Track must point at an engine that is registered: {:?}",
        composition.engine_ids()
    );
}

/// Two provider profiles can coexist under distinct names and therefore remain reachable by
/// distinct Track bindings.
#[test]
fn two_named_providers_can_share_the_same_dialect() {
    let dir = TempDir::new().expect("temporary directory");
    let settings = |model: &str| LlmSettings {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        model: model.to_string(),
        api_key_env: None,
        provider: "openai-compatible".to_string(),
    };
    let config = Config::new(dir.path())
        .with_named_llm("chat", settings("group/flash"))
        .with_named_llm("task", settings("group/pro"));

    let composition = build(&config);
    let ids = composition.engine_ids().to_vec();

    assert!(
        ids.iter().any(|id| id == "llm:openai-compatible:chat")
            || ids.iter().any(|id| id == "llm:openai-compatible:task"),
        "the shared dialect must resolve to a registered engine id: {ids:?}"
    );
    assert_eq!(composition.routing().chat(), "llm:openai-compatible:chat");
    assert_eq!(composition.routing().task(), "llm:openai-compatible:task");
}
