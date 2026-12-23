// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Assembling the ACP `session/new` request from [`SessionOptions`] (RFC 0006 §2.6 item 4, P23-B B-12).
//!
//! Pure: no I/O and no process. The handshake's `InitializeResponse` decides what may be sent,
//! because the protocol forbids sending `systemPrompt` to an agent that did not advertise it and
//! forbids a mode the agent did not advertise. MCP servers are passed in the SDK's stdio form
//! with `env` as the array of `{name, value}` the schema defines (never the object form).

use std::path::PathBuf;

use agent_client_protocol::v1::schema::{
    ContentBlock, EnvVariable, McpServer, McpServerStdio, NewSessionRequest, SessionCapabilities,
    SystemPrompt, SystemPromptMode, TextContent,
};

use crate::contracts::ports::{SessionOptions, SystemPromptMode as SpecMode};

/// Builds the `session/new` request for `options` against the agent's advertised session
/// capabilities.
pub fn new_session_request(
    options: &SessionOptions,
    capabilities: &SessionCapabilities,
) -> NewSessionRequest {
    let mut request = NewSessionRequest::new(PathBuf::from(&options.workdir))
        .mcp_servers(options.mcp_servers.iter().map(mcp_server).collect());
    if let Some(spec) = &options.system_prompt
        && let Some(prompt) = system_prompt(spec, capabilities)
    {
        request = request.system_prompt(prompt);
    }
    request
}

/// One direct mount in SDK form: stdio only, `env` as the array of `{name, value}`.
///
/// `DirectMcpServer` carries no environment today, so the array is empty; the shape is still
/// the array form so a future `env` field cannot accidentally become the rejected object form.
pub fn mcp_server(server: &crate::contracts::ports::DirectMcpServer) -> McpServer {
    McpServer::Stdio(
        McpServerStdio::new(server.name.clone(), PathBuf::from(&server.command))
            .args(server.args.clone())
            .env(Vec::<EnvVariable>::new()),
    )
}

/// The system prompt if, and only if, the agent lets octog send it.
///
/// - no `sessionCapabilities.systemPrompt` -> `None` (the protocol forbids sending it);
/// - `override` requested but not advertised -> sent as `append`, the mode every advertising
///   agent supports, rather than an error the agent would reject the session for.
pub fn system_prompt(
    spec: &crate::contracts::ports::SystemPromptSpec,
    capabilities: &SessionCapabilities,
) -> Option<SystemPrompt> {
    let advertised = capabilities.system_prompt.as_ref()?;
    let mode = match spec.mode {
        SpecMode::Append => SystemPromptMode::Append,
        SpecMode::Override => match advertised.mode.as_ref() {
            Some(mode) if mode.override_.is_some() => SystemPromptMode::Override,
            _ => SystemPromptMode::Append,
        },
    };
    Some(
        SystemPrompt::new(vec![ContentBlock::Text(TextContent::new(
            spec.text.clone(),
        ))])
        .mode(mode),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::ports::{DirectMcpAccess, DirectMcpServer};
    use crate::contracts::skills::SkillRef;

    fn options() -> SessionOptions {
        SessionOptions {
            workdir: "/work".to_string(),
            mcp_servers: vec![DirectMcpServer {
                name: "fs".to_string(),
                command: "/bin/fs-mcp".to_string(),
                args: vec!["--ro".to_string()],
                access: DirectMcpAccess::ReadOnlyLocal,
            }],
            system_prompt: Some(crate::contracts::ports::SystemPromptSpec {
                mode: SpecMode::Override,
                text: "You are the brain.".to_string(),
            }),
            skills: vec![SkillRef {
                slug: "fanout".to_string(),
            }],
            ..SessionOptions::default()
        }
    }

    fn capabilities(override_mode: Option<bool>) -> SessionCapabilities {
        let mut caps = SessionCapabilities::default();
        caps.system_prompt = override_mode.map(|_| {
            let mut mode =
                agent_client_protocol::v1::schema::SessionSystemPromptModeCapabilities::default();
            mode.override_ = Some(Default::default());
            let mut prompt =
                agent_client_protocol::v1::schema::SessionSystemPromptCapabilities::default();
            prompt.mode = Some(mode);
            prompt
        });
        caps
    }

    /// B-12: the request carries `systemPrompt` (mode honoured) and `mcpServers[].env` in the
    /// array form, recorded via the serialized request (the test double for the wire).
    #[test]
    fn b12_request_carries_system_prompt_and_array_env() {
        let request = new_session_request(&options(), &capabilities(Some(true)));
        let json = serde_json::to_value(&request).expect("serialize");
        assert_eq!(json["cwd"], "/work");
        assert_eq!(json["systemPrompt"]["mode"], "override");
        assert_eq!(
            json["systemPrompt"]["content"][0]["text"],
            "You are the brain."
        );
        let servers = json["mcpServers"].as_array().expect("array");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], "fs");
        assert_eq!(servers[0]["command"], "/bin/fs-mcp");
        assert_eq!(servers[0]["args"], serde_json::json!(["--ro"]));
        assert_eq!(
            servers[0]["env"],
            serde_json::json!([]),
            "env must be an array"
        );
        assert!(
            servers[0]["env"].is_array(),
            "object form must never be produced"
        );
    }

    /// No advertised `systemPrompt` -> the field is omitted entirely (protocol requirement).
    #[test]
    fn b12_system_prompt_is_omitted_without_the_capability() {
        let request = new_session_request(&options(), &capabilities(None));
        let json = serde_json::to_value(&request).expect("serialize");
        assert!(json.get("systemPrompt").is_none());
    }

    /// `override` requested but only `append` advertised -> downgraded to `append`, not sent as
    /// an unsupported mode.
    #[test]
    fn b12_override_falls_back_to_append_when_not_advertised() {
        let mut caps = SessionCapabilities::default();
        caps.system_prompt = Some(Default::default());
        let request = new_session_request(&options(), &caps);
        let json = serde_json::to_value(&request).expect("serialize");
        assert_eq!(json["systemPrompt"]["mode"], "append");
    }

    /// No system prompt requested -> nothing is sent even when the agent advertises it.
    #[test]
    fn b12_no_prompt_requested_sends_none() {
        let mut opts = options();
        opts.system_prompt = None;
        let request = new_session_request(&opts, &capabilities(Some(true)));
        let json = serde_json::to_value(&request).expect("serialize");
        assert!(json.get("systemPrompt").is_none());
    }
}
