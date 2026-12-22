// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Local MCP server lifecycle and request enforcement.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode, ErrorData,
    Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, serve_server};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::contracts::models::{SessionId, TaskId, Track};
use crate::contracts::permissions::{PermissionDecision, PermissionLevel, PermissionRequest};
use crate::contracts::ports::PermissionHandler;
use crate::kernel::scoped_token::{ScopedToken, ScopedTokenManager, ScopedTokenValue};
use crate::kernel::tool_registry::{InternalToolRegistry, SideEffect};

/// Request metadata key carrying the scoped Bearer Token.
pub const MCP_AUTH_META_KEY: &str = "io.octog/authToken";

/// Server lifecycle failure.
#[derive(Debug, Error)]
pub enum McpServerError {
    /// The requested listen address is not loopback.
    #[error("MCP server listen address {address} is not loopback")]
    NotLoopback {
        /// The rejected address.
        address: String,
    },
    /// The loopback listener could not be bound.
    #[error("failed to bind MCP server: {reason}")]
    BindFailed {
        /// Why binding failed.
        reason: String,
    },
}

/// Listener configuration.
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    bind_ip: IpAddr,
    port: u16,
}

impl McpServerConfig {
    /// Binds the loopback interface and an OS-assigned port.
    pub const fn local() -> Self {
        Self {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
        }
    }

    /// Binds an explicit loopback port.
    pub const fn local_port(port: u16) -> Self {
        Self {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
        }
    }

    /// Binds the supplied IPv4 address when it is loopback.
    ///
    /// IPv6 loopback is intentionally not accepted: the protocol boundary does not need it, and
    /// keeping the default to one address family makes accidental dual-stack exposure impossible.
    pub fn local_ipv4(ip: Ipv4Addr, port: u16) -> Result<Self, McpServerError> {
        if ip.is_loopback() {
            Ok(Self {
                bind_ip: IpAddr::V4(ip),
                port,
            })
        } else {
            Err(McpServerError::NotLoopback {
                address: SocketAddr::new(IpAddr::V4(ip), port).to_string(),
            })
        }
    }

    /// Address the server will bind.
    pub const fn bind_address(&self) -> SocketAddr {
        SocketAddr::new(self.bind_ip, self.port)
    }
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self::local()
    }
}

/// Request authorization failure.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RequestAuthorizationError {
    MissingToken,
    MalformedToken,
    ScopedToken(String),
    PermissionDenied(String),
}

/// Implements the official RMCP server handler with Octog's enforcement points.
#[derive(Clone)]
pub struct McpServer {
    registry: Arc<InternalToolRegistry>,
    tokens: Arc<Mutex<ScopedTokenManager>>,
    permission: Arc<dyn PermissionHandler>,
    workdir: Arc<String>,
}

impl McpServer {
    /// Creates a server handler.
    pub fn new(
        registry: InternalToolRegistry,
        tokens: ScopedTokenManager,
        permission: Arc<dyn PermissionHandler>,
        workdir: String,
    ) -> Self {
        Self {
            registry: Arc::new(registry),
            tokens: Arc::new(Mutex::new(tokens)),
            permission,
            workdir: Arc::new(workdir),
        }
    }

    /// Starts a loopback listener and serves connections until cancelled.
    ///
    /// The returned handle owns the external cancellation token. Dropping it does not force a
    /// shutdown; callers must call [`McpServerHandle::shutdown`] so shutdown is explicit.
    pub async fn start(self, config: McpServerConfig) -> Result<McpServerHandle, McpServerError> {
        let bind = config.bind_address();
        Self::validate_loopback(bind)?;
        let listener = Self::bind(bind).await?;
        let local_address = listener
            .local_addr()
            .map_err(|error| McpServerError::BindFailed {
                reason: error.to_string(),
            })?;
        let cancellation = CancellationToken::new();
        let connections = Arc::new(tokio::sync::Mutex::new(JoinSet::new()));
        let task = tokio::spawn(Self::serve_connections(
            self,
            listener,
            cancellation.clone(),
            Arc::clone(&connections),
        ));

        Ok(McpServerHandle {
            local_address,
            cancellation,
            task,
            connections,
        })
    }

    /// Accepts loopback connections until the server is cancelled.
    async fn serve_connections(
        self,
        listener: TcpListener,
        cancellation: CancellationToken,
        connections: Arc<tokio::sync::Mutex<JoinSet<()>>>,
    ) {
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let server = self.clone();
                    let connection_cancellation = cancellation.clone();
                    let task = async move {
                        tokio::select! {
                            _ = connection_cancellation.cancelled() => {}
                            service = serve_server(server, stream) => {
                                if let Ok(service) = service {
                                    tokio::select! {
                                        _ = connection_cancellation.cancelled() => {}
                                        outcome = service.waiting() => {
                                            let _ = outcome;
                                        }
                                    }
                                }
                            }
                        }
                    };
                    connections.lock().await.spawn(task);
                }
                _ = cancellation.cancelled() => break,
            }
        }
    }

    /// Rejects every non-loopback listener address.
    fn validate_loopback(bind: SocketAddr) -> Result<(), McpServerError> {
        if !bind.ip().is_loopback() {
            return Err(McpServerError::NotLoopback {
                address: bind.to_string(),
            });
        }
        Ok(())
    }

    /// Binds a loopback listener.
    async fn bind(bind: SocketAddr) -> Result<TcpListener, McpServerError> {
        TcpListener::bind(bind)
            .await
            .map_err(|error| McpServerError::BindFailed {
                reason: error.to_string(),
            })
    }

    /// Exposes tools available to an authenticated caller, after static filtering.
    async fn authorized_tools(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> Result<Vec<Tool>, RequestAuthorizationError> {
        let authorization = self.authorize_unbound(&context.meta).await?;
        let allowed_scopes = authorization.context.allowed_scopes;
        Ok(self
            .registry
            .list()
            .into_iter()
            .filter(|spec| spec.allows_track(authorization.context.track))
            .filter(|spec| spec.required_scopes.is_subset(&allowed_scopes))
            .filter(|spec| spec.permission_level != PermissionLevel::HardDeny)
            .map(|spec| exposed_tool(&spec.name, &spec.description, spec.side_effect))
            .collect())
    }

    /// Validates token, registry, track and permission policy for one request.
    async fn authorize(
        &self,
        meta: &rmcp::model::RequestMetaObject,
        requested_tool: Option<&str>,
    ) -> Result<AuthorizedRequest<'_>, RequestAuthorizationError> {
        let raw_token = meta
            .get(MCP_AUTH_META_KEY)
            .and_then(serde_json::Value::as_str)
            .ok_or(RequestAuthorizationError::MissingToken)?;
        let token =
            ScopedTokenValue::parse(raw_token).ok_or(RequestAuthorizationError::MalformedToken)?;
        let (track, task_id, allowed_scopes) = {
            let tokens = self.tokens.lock().map_err(|_| {
                RequestAuthorizationError::ScopedToken("token manager lock is poisoned".to_string())
            })?;
            let validated = {
                let expected_track = tokens.binding(&token).map(ScopedToken::track);
                let expected_task = tokens
                    .binding(&token)
                    .and_then(ScopedToken::task_id)
                    .cloned();
                let track = expected_track.unwrap_or(Track::Chat);
                let required_scopes = BTreeSet::new();
                tokens
                    .validate(&token, expected_task.as_ref(), track, &required_scopes)
                    .map_err(|error| RequestAuthorizationError::ScopedToken(error.to_string()))?
            };
            (
                validated.track(),
                validated.task_id().cloned(),
                validated.allowed_scopes().clone(),
            )
        };

        let spec = requested_tool
            .and_then(|name| self.registry.get(name))
            .map(|spec| {
                if !spec.allows_track(track) {
                    return Err(RequestAuthorizationError::ScopedToken(
                        "tool is not allowed on this track".to_string(),
                    ));
                }
                if spec.permission_level == PermissionLevel::HardDeny {
                    return Err(RequestAuthorizationError::PermissionDenied(
                        "tool is hard-denied".to_string(),
                    ));
                }
                if !spec.required_scopes.is_subset(&allowed_scopes) {
                    return Err(RequestAuthorizationError::ScopedToken(
                        "tool is not allowed for this token scope".to_string(),
                    ));
                }
                Ok(spec)
            })
            .transpose()?;

        Ok(AuthorizedRequest {
            context: AuthorizedContext {
                allowed_scopes,
                track,
                task_id,
            },
            spec,
        })
    }

    /// Validates a listing request without caller-supplied identity.
    ///
    /// The token record itself supplies the Track and Task binding used to filter tools.
    async fn authorize_unbound(
        &self,
        meta: &rmcp::model::RequestMetaObject,
    ) -> Result<AuthorizedRequest<'_>, RequestAuthorizationError> {
        let raw_token = meta
            .get(MCP_AUTH_META_KEY)
            .and_then(serde_json::Value::as_str)
            .ok_or(RequestAuthorizationError::MissingToken)?;
        let token =
            ScopedTokenValue::parse(raw_token).ok_or(RequestAuthorizationError::MalformedToken)?;
        let tokens = self.tokens.lock().map_err(|_| {
            RequestAuthorizationError::ScopedToken("token manager lock is poisoned".to_string())
        })?;
        let track = validated_track(&tokens, &token);
        let task_id = validated_task_id(&tokens, &token);
        let validated = tokens
            .validate(&token, task_id.as_ref(), track, &BTreeSet::new())
            .map_err(|error| RequestAuthorizationError::ScopedToken(error.to_string()))?;

        Ok(AuthorizedRequest {
            context: AuthorizedContext {
                allowed_scopes: validated.allowed_scopes().clone(),
                track: validated.track(),
                task_id: validated.task_id().cloned(),
            },
            spec: None,
        })
    }

    /// Executes one call after token and registry checks, then asks the Permission Handler.
    async fn execute_tool(
        &self,
        request: &CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResult {
        let tool_name = request.name.to_string();
        let Some(session_id) = extract_session_id(request) else {
            return denied("tool call is missing a session identity");
        };

        let authorization = match self.authorize(&context.meta, Some(&tool_name)).await {
            Ok(authorization) => authorization,
            Err(error) => return denied(&authorization_reason(error)),
        };
        let Some(spec) = authorization.spec else {
            return denied("tool is not registered");
        };

        let permission_request = PermissionRequest {
            session_id: SessionId::new(session_id),
            task_id: authorization.context.task_id,
            track: authorization.context.track,
            normalized_tool_name: tool_name.clone(),
            raw_input: serde_json::to_string(&request.arguments.clone().unwrap_or_default())
                .unwrap_or_default(),
            workdir: (*self.workdir).clone(),
            mcp_server: None,
        };
        match self.permission.decide(&permission_request).await {
            Ok(PermissionDecision::AllowOnce) => {
                let _ = spec;
                denied("tool execution is not configured in this phase")
            }
            Ok(PermissionDecision::Deny { reason }) => denied(&reason),
            Err(error) => denied(&error.to_string()),
        }
    }
}

#[derive(Debug)]
struct AuthorizedRequest<'a> {
    context: AuthorizedContext,
    spec: Option<&'a crate::kernel::tool_registry::InternalToolSpec>,
}

#[derive(Debug, Clone)]
struct AuthorizedContext {
    allowed_scopes: BTreeSet<String>,
    track: Track,
    task_id: Option<TaskId>,
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("octog-mcp", crate::VERSION))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self.authorized_tools(&context).await;
        match tools {
            Ok(tools) => Ok(ListToolsResult::with_all_items(tools)),
            Err(error) => Err(authorization_error(error)),
        }
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        Ok(self.execute_tool(&request, &context).await.into())
    }
}

/// Running server handle.
#[derive(Debug)]
pub struct McpServerHandle {
    local_address: SocketAddr,
    cancellation: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    connections: Arc<tokio::sync::Mutex<JoinSet<()>>>,
}

impl McpServerHandle {
    /// Actual bound loopback address.
    pub const fn local_address(&self) -> SocketAddr {
        self.local_address
    }

    /// Cancels the accept loop and each connection, then awaits both.
    pub async fn shutdown(self) {
        self.cancellation.cancel();
        let _ = self.task.await;
        while self.connections.lock().await.join_next().await.is_some() {}
    }
}

fn exposed_tool(name: &str, description: &str, side_effect: SideEffect) -> Tool {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "sessionId": {"type": "string"},
            "arguments": {"type": "object"}
        },
        "required": ["sessionId"]
    });
    let mut tool = Tool::new(
        name.to_string(),
        description.to_string(),
        rmcp::model::object(schema),
    );
    if let Some(annotations) = tool.annotations.as_mut() {
        annotations.read_only_hint = Some(matches!(side_effect, SideEffect::None));
    }
    tool
}

fn extract_session_id(request: &CallToolRequestParams) -> Option<String> {
    request
        .arguments
        .as_ref()
        .and_then(|arguments| arguments.get("sessionId"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn denied(reason: &str) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(reason)])
}

fn authorization_reason(error: RequestAuthorizationError) -> String {
    match error {
        RequestAuthorizationError::MissingToken => "scoped token is required".to_string(),
        RequestAuthorizationError::MalformedToken => "scoped token is malformed".to_string(),
        RequestAuthorizationError::ScopedToken(reason)
        | RequestAuthorizationError::PermissionDenied(reason) => reason,
    }
}

fn authorization_error(error: RequestAuthorizationError) -> ErrorData {
    ErrorData::new(
        ErrorCode::INVALID_REQUEST,
        authorization_reason(error),
        None,
    )
}

fn validated_track(tokens: &ScopedTokenManager, token: &ScopedTokenValue) -> Track {
    tokens
        .binding(token)
        .map(|binding| binding.track())
        .unwrap_or(Track::Chat)
}

fn validated_task_id(tokens: &ScopedTokenManager, token: &ScopedTokenValue) -> Option<TaskId> {
    tokens
        .binding(token)
        .and_then(|binding| binding.task_id().cloned())
}
