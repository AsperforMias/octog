// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! End-to-end MCP server behavior over the official Rust SDK transport.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientConfig, ClientRequest, ListToolsRequest,
    RequestMetaObject, ServerResult,
};
use rmcp::serve_client;
use rmcp::service::{PeerRequestOptions, RoleClient, RoleServer};

use octog::adapters::mcp::{MCP_AUTH_META_KEY, McpServer, McpServerConfig, McpServerError};
use octog::contracts::errors::PermissionError;
use octog::contracts::models::TaskId;
use octog::contracts::permissions::{PermissionDecision, PermissionLevel, PermissionRequest};
use octog::contracts::ports::PermissionHandler;
use octog::kernel::scoped_token::{ScopedTokenManager, ScopedTokenValue};
use octog::kernel::tool_registry::{
    InternalToolRegistry, InternalToolSpec, SideEffect, TrackScope,
};

#[derive(Debug)]
struct PermissionRecorder {
    decisions: Mutex<Vec<PermissionRequest>>,
    allow: bool,
}

#[async_trait]
impl PermissionHandler for PermissionRecorder {
    async fn decide(
        &self,
        request: &PermissionRequest,
    ) -> Result<PermissionDecision, PermissionError> {
        self.decisions
            .lock()
            .expect("permission recorder lock is not poisoned")
            .push(request.clone());
        Ok(if self.allow {
            PermissionDecision::AllowOnce
        } else {
            PermissionDecision::Deny {
                reason: "denied by test policy".to_string(),
            }
        })
    }
}

fn registry() -> InternalToolRegistry {
    let mut registry = InternalToolRegistry::new();
    registry
        .register(InternalToolSpec {
            name: "workspace.read".to_string(),
            description: "Read workspace state".to_string(),
            track_scope: TrackScope::TaskOnly,
            permission_level: PermissionLevel::AutoAllow,
            side_effect: SideEffect::None,
            required_scopes: BTreeSet::from(["workspace:read".to_string()]),
        })
        .expect("test tool is valid");
    registry
        .register(InternalToolSpec {
            name: "chat.workspace.read".to_string(),
            description: "Read workspace state from Chat".to_string(),
            track_scope: TrackScope::ChatOnly,
            permission_level: PermissionLevel::AutoAllow,
            side_effect: SideEffect::None,
            required_scopes: BTreeSet::from(["chat:execute".to_string()]),
        })
        .expect("test tool is valid");
    registry
        .register(InternalToolSpec {
            name: "workspace.write".to_string(),
            description: "Write workspace state".to_string(),
            track_scope: TrackScope::TaskOnly,
            permission_level: PermissionLevel::AutoAllow,
            side_effect: SideEffect::Potential,
            required_scopes: BTreeSet::from(["workspace:write".to_string()]),
        })
        .expect("test tool is valid");
    registry
}

fn task_id() -> TaskId {
    TaskId::new("task-1")
}

fn task_token(manager: &mut ScopedTokenManager) -> ScopedTokenValue {
    manager.issue_task(
        task_id(),
        BTreeSet::from(["workspace:read".to_string()]),
        Duration::from_secs(60),
    )
}

type ServerService = tokio::task::JoinHandle<
    Result<
        rmcp::service::RunningService<RoleServer, McpServer>,
        rmcp::service::ServerInitializeError,
    >,
>;

async fn start_in_memory(
    server: McpServer,
) -> (
    ServerService,
    rmcp::service::RunningService<RoleClient, ClientConfig>,
) {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_service = tokio::spawn(server.serve(server_transport));
    let client = serve_client(ClientConfig::default(), client_transport)
        .await
        .expect("MCP handshake completes");
    (server_service, client)
}

async fn shutdown(
    server_service: ServerService,
    client: rmcp::service::RunningService<RoleClient, ClientConfig>,
) {
    client.cancel().await.expect("client stops cleanly");
    server_service
        .await
        .expect("server handshake completes")
        .expect("server service starts")
        .cancel()
        .await
        .expect("server stops cleanly");
}

fn metadata(token: &ScopedTokenValue) -> RequestMetaObject {
    let mut metadata = RequestMetaObject::new();
    metadata.insert(
        MCP_AUTH_META_KEY.to_string(),
        serde_json::Value::String(token.as_str().to_string()),
    );
    metadata
}

fn call_request(token: &ScopedTokenValue, tool: &str, arguments: &str) -> CallToolRequestParams {
    let mut request = CallToolRequestParams::new(tool.to_string());
    request.meta = Some(metadata(token));
    request.arguments = Some(serde_json::from_str(arguments).expect("test arguments are JSON"));
    request
}

#[tokio::test]
async fn reject_non_loopback_listener_before_binding() {
    let error = McpServerConfig::local_ipv4(Ipv4Addr::UNSPECIFIED, 0).unwrap_err();
    assert!(matches!(error, McpServerError::NotLoopback { .. }));
}

#[tokio::test]
async fn rejects_anonymous_listing_and_calling() {
    let mut tokens = ScopedTokenManager::new();
    let _token = task_token(&mut tokens);
    let permission = Arc::new(PermissionRecorder {
        decisions: Mutex::new(Vec::new()),
        allow: true,
    });
    let server = McpServer::new(registry(), tokens, permission, ".".to_string());
    let (server_service, client) = start_in_memory(server).await;

    let listing = client.peer().list_tools(None).await;
    assert!(listing.is_err(), "anonymous listing must not be authorized");

    let request = call_request(
        &ScopedTokenValue::parse(
            "octog_scoped_0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap(),
        "workspace.read",
        &serde_json::json!({
            "sessionId": "session-1",
            "taskId": task_id().as_str(),
        })
        .to_string(),
    );
    let result = client.peer().call_tool_once(request).await.unwrap();
    let CallToolResponse::Complete(result) = result else {
        panic!("anonymous calling must return a complete response");
    };
    assert_eq!(
        result.is_error,
        Some(true),
        "anonymous calling must be denied"
    );
    shutdown(server_service, client).await;
}

#[tokio::test]
async fn background_track_filters_exposure_and_doubles_execution_checks() {
    let mut tokens = ScopedTokenManager::new();
    let token = task_token(&mut tokens);
    let permission = Arc::new(PermissionRecorder {
        decisions: Mutex::new(Vec::new()),
        allow: false,
    });
    let seen_permission = Arc::clone(&permission);
    let server = McpServer::new(registry(), tokens, permission, ".".to_string());
    let (server_service, client) = start_in_memory(server).await;

    let listing = list_tools_with_metadata(&client, &token)
        .await
        .expect("task token authorizes listing");
    assert_eq!(listing.tools.len(), 1);
    assert!(
        listing
            .tools
            .iter()
            .all(|tool| tool.name == "workspace.read"),
        "listing must be filtered by the token scopes"
    );
    let request = call_request(
        &token,
        "chat.workspace.read",
        &serde_json::json!({"sessionId": "session-1"}).to_string(),
    );
    let result = client.peer().call_tool(request).await.unwrap();
    assert_eq!(
        result.is_error,
        Some(true),
        "task tokens must not execute Chat-only tools"
    );

    let request = call_request(
        &token,
        "workspace.read",
        &serde_json::json!({
            "sessionId": "session-1",
            "taskId": task_id().as_str(),
        })
        .to_string(),
    );
    let result = client.peer().call_tool(request).await.unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        seen_permission
            .decisions
            .lock()
            .expect("permission recorder lock is not poisoned")
            .len(),
        1,
        "execution must reach the permission handler after token checks"
    );

    shutdown(server_service, client).await;
}

#[tokio::test]
async fn chat_token_reaches_permissions_and_does_not_fake_execution() {
    let mut tokens = ScopedTokenManager::new();
    let token = tokens.issue_chat(Duration::from_secs(60));
    let permission = Arc::new(PermissionRecorder {
        decisions: Mutex::new(Vec::new()),
        allow: true,
    });
    let seen_permission = Arc::clone(&permission);
    let server = McpServer::new(registry(), tokens, permission, ".".to_string());
    let (server_service, client) = start_in_memory(server).await;

    let listing = list_tools_with_metadata(&client, &token)
        .await
        .expect("chat token authorizes listing");
    assert!(
        listing
            .tools
            .iter()
            .all(|tool| tool.name == "chat.workspace.read"),
        "chat listing must be filtered by the chat scope"
    );

    let request = call_request(
        &token,
        "chat.workspace.read",
        &serde_json::json!({"sessionId": "session-1"}).to_string(),
    );
    let result = client.peer().call_tool(request).await.unwrap();
    assert_eq!(result.is_error, Some(true));
    let response = result
        .content
        .first()
        .and_then(|content| match content {
            rmcp::model::ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .unwrap_or_default();
    assert_eq!(response, "tool execution is not configured in this phase");
    assert_eq!(
        seen_permission
            .decisions
            .lock()
            .expect("permission recorder lock is not poisoned")
            .len(),
        1,
        "chat execution must reach the permission handler"
    );

    shutdown(server_service, client).await;
}

#[tokio::test]
async fn invalid_tokens_do_not_reveal_tool_registration() {
    let mut tokens = ScopedTokenManager::new();
    let _token = task_token(&mut tokens);
    let permission = Arc::new(PermissionRecorder {
        decisions: Mutex::new(Vec::new()),
        allow: true,
    });
    let server = McpServer::new(registry(), tokens, permission, ".".to_string());
    let (server_service, client) = start_in_memory(server).await;
    let token = ScopedTokenValue::parse(
        "octog_scoped_0000000000000000000000000000000000000000000000000000000000000000",
    )
    .unwrap();

    for tool in ["workspace.read", "not.registered"] {
        let request = call_request(
            &token,
            tool,
            &serde_json::json!({"sessionId": "session-1"}).to_string(),
        );
        let result = client.peer().call_tool_once(request).await.unwrap();
        let CallToolResponse::Complete(result) = result else {
            panic!("invalid token calls must return a complete response");
        };
        let message = result
            .content
            .first()
            .and_then(|content| match content {
                rmcp::model::ContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        assert_eq!(message, "invalid or unknown scoped token");
    }

    shutdown(server_service, client).await;
}

async fn list_tools_with_metadata(
    client: &rmcp::service::RunningService<RoleClient, ClientConfig>,
    token: &ScopedTokenValue,
) -> Result<rmcp::model::ListToolsResult, rmcp::ServiceError> {
    let handle = client
        .peer()
        .send_request_with_option(
            ClientRequest::ListToolsRequest(ListToolsRequest {
                method: Default::default(),
                params: None,
                extensions: Default::default(),
            }),
            PeerRequestOptions::default().with_meta(metadata(token)),
        )
        .await?;
    match handle.await_response().await? {
        ServerResult::ListToolsResult(result) => Ok(result),
        _ => Err(rmcp::ServiceError::UnexpectedResponse),
    }
}
