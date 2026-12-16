//! Governed multi-tenant MCP data plane (`GET /mcp/servers` and `ANY /mcp/{server}`).
//!
//! Terminates Streamable HTTP MCP sessions behind `GatewayAuth`, enforces
//! default-deny RBAC (`AccessPolicy`) on discovery, `tools/list`, and
//! `tools/call`, injects server-scoped outbound credentials + verified
//! `x-synapse-*` attribution headers via a bounded LRU upstream `rmcp` client
//! pool, screens tool arguments and results via `GuardLane::Mcp`, and records
//! `synapse_mcp_*` / `synapse_rbac_*` metrics and `mcp_call` ledger rows.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::header::HOST;
use axum::http::uri::Authority;
use axum::http::{Extensions, HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::{any, get};
use axum::{Json, Router};
use futures::StreamExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientInfo, ErrorCode,
    Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerInfo,
};
use rmcp::service::{RequestContext, RoleServer, RunningService, ServiceError};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{ErrorData as McpError, RoleClient, ServerHandler, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use synapse_identity::PeerSpiffeId;
use synapse_mcp::{is_valid_server_name, McpRegistry, RegisteredUpstream};
use tower::Service;

use crate::auth::{AuthenticatedCtx, TlsConnectionMarker};
use crate::error::GatewayError;
use crate::gateway::{Gateway, RequestCtx};
use crate::guard::leaves::{mcp_argument_leaves, mcp_call_result_leaves};
use crate::guard::GuardLane;
use crate::ledger::UsageEntry;
use crate::server::stamped_ctx;

/// Maximum inbound MCP HTTP request body size (`16 MiB`).
const MAX_MCP_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum pooled upstream `rmcp` client connections across `(server, url, identity)`.
const MAX_POOLED_CLIENTS: usize = 256;
/// Maximum MCP tool name length in bytes.
const MAX_TOOL_NAME_LEN: usize = 128;

const UPSTREAM_UNAVAILABLE_MESSAGE: &str = "upstream MCP server unavailable";

type UpstreamClient = RunningService<RoleClient, ClientInfo>;

/// Public `GET /mcp/servers` catalog response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerCatalog {
    pub version: String,
    pub servers: Vec<McpServerCatalogEntry>,
}

/// Single server entry in [`McpServerCatalog`] pointing to the governed gateway proxy URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerCatalogEntry {
    pub name: String,
    pub endpoint_url: String,
}

#[derive(Clone)]
struct CatalogState {
    gateway: Arc<Gateway>,
    registry: Arc<McpRegistry>,
    public_base_url: Option<String>,
}

/// Build the public MCP catalog (`GET /mcp/servers`) and Streamable HTTP proxy
/// (`ANY /mcp/{server}`) router. Callers wrap this router in `auth_middleware`.
pub fn mcp_public_and_proxy_router(
    gateway: Arc<Gateway>,
    registry: Arc<McpRegistry>,
    public_base_url: Option<String>,
) -> Router {
    let catalog_router = Router::new()
        .route("/mcp/servers", get(list_mcp_servers))
        .with_state(CatalogState {
            gateway: gateway.clone(),
            registry: registry.clone(),
            public_base_url,
        });

    let handler = GatewayMcpHandler {
        gateway,
        registry,
        pool: Arc::new(McpClientPool::new(MAX_POOLED_CLIENTS)),
    };
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        // `GatewayAuth` validates inbound `Host` / DPoP `htu`; cluster and ingress
        // deployments send non-loopback `Host` headers.
        StreamableHttpServerConfig::default().disable_allowed_hosts(),
    );

    let proxy_router = Router::new().route(
        "/mcp/{server}",
        any(move |Path(server): Path<String>, req: Request| {
            let mut svc = service.clone();
            async move {
                if !is_valid_server_name(&server) {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                let req = match enforce_body_limit(req) {
                    Ok(r) => r,
                    Err(status) => return status.into_response(),
                };
                match Service::call(&mut svc, req).await {
                    Ok(response) => response.map(Body::new).into_response(),
                    Err(never) => match never {},
                }
            }
        })
        .layer(DefaultBodyLimit::max(MAX_MCP_BODY_BYTES)),
    );

    catalog_router.merge(proxy_router)
}

fn enforce_body_limit(req: Request) -> Result<Request, StatusCode> {
    if let Some(raw_len) = req.headers().get(axum::http::header::CONTENT_LENGTH) {
        let len_str = raw_len.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
        let len: usize = len_str.parse().map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        if len > MAX_MCP_BODY_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
    }
    let (parts, body) = req.into_parts();
    let mut seen_bytes: usize = 0;
    let limited_stream = body.into_data_stream().map(move |chunk_res| {
        let chunk = chunk_res.map_err(std::io::Error::other)?;
        seen_bytes = seen_bytes.saturating_add(chunk.len());
        if seen_bytes > MAX_MCP_BODY_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "MCP request body exceeds 16 MiB limit",
            ));
        }
        Ok(chunk)
    });
    Ok(Request::from_parts(
        parts,
        Body::from_stream(limited_stream),
    ))
}

async fn list_mcp_servers(
    State(state): State<CatalogState>,
    auth_ctx: Option<axum::Extension<AuthenticatedCtx>>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
) -> Result<Json<McpServerCatalog>, StatusCode> {
    let (mut ctx, _request_id) = stamped_ctx(auth_ctx, &headers);
    ctx.tenant = ctx.tenant.filter(|s| !s.is_empty());
    let tenant = ctx
        .tenant
        .as_deref()
        .unwrap_or(&state.gateway.default_tenant)
        .to_string();

    let gateway_base = resolve_gateway_base_url(
        state.public_base_url.as_deref(),
        &headers,
        &uri,
        &extensions,
    )?;

    let policy = state.gateway.access_policy();
    let servers = state
        .registry
        .list()
        .into_iter()
        .filter(|s| policy.allows_mcp_server(&ctx, &tenant, &s.name))
        .map(|s| McpServerCatalogEntry {
            endpoint_url: format!("{gateway_base}/mcp/{}", s.name),
            name: s.name,
        })
        .collect();

    Ok(Json(McpServerCatalog {
        version: "1.0".into(),
        servers,
    }))
}

fn resolve_gateway_base_url(
    public_base_url: Option<&str>,
    headers: &HeaderMap,
    uri: &Uri,
    extensions: &Extensions,
) -> Result<String, StatusCode> {
    if let Some(raw) = public_base_url {
        return synapse_a2a::validate_public_base_url(raw)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
    }

    let uri_https = match uri.scheme_str() {
        Some(s) if s.eq_ignore_ascii_case("https") => true,
        Some(s) if s.eq_ignore_ascii_case("http") => false,
        Some(_) => return Err(StatusCode::BAD_REQUEST),
        None => false,
    };

    let is_https = extensions.get::<TlsConnectionMarker>().is_some()
        || extensions
            .get::<PeerSpiffeId>()
            .is_some_and(|p| p.0.is_some())
        || extensions.get::<synapse_a2a::A2aHttpsExtension>().is_some()
        || uri_https;
    let scheme = if is_https { "https" } else { "http" };

    let mut host_values = headers.get_all(HOST).iter();
    let host_authority = match (host_values.next(), host_values.next()) {
        (None, _) => None,
        (Some(_), Some(_)) => return Err(StatusCode::BAD_REQUEST),
        (Some(val), None) => {
            let raw = val.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
            Some(validate_authority(raw)?)
        }
    };

    let uri_authority = match uri.authority() {
        Some(auth) => Some(validate_authority(auth.as_str())?),
        None => None,
    };

    let authority = match (host_authority, uri_authority) {
        (Some(h), Some(u)) => {
            if !h.eq_ignore_ascii_case(&u) {
                return Err(StatusCode::BAD_REQUEST);
            }
            h
        }
        (Some(h), None) => h,
        (None, Some(u)) => u,
        (None, None) => "localhost".to_owned(),
    };

    Ok(format!("{scheme}://{authority}"))
}

fn validate_authority(raw: &str) -> Result<String, StatusCode> {
    if raw.is_empty()
        || raw.ends_with(':')
        || raw.bytes().any(|b| {
            b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\' | b'%')
        })
    {
        return Err(StatusCode::BAD_REQUEST);
    }

    let auth = raw
        .parse::<Authority>()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if auth.host().is_empty() || !auth.as_str().eq_ignore_ascii_case(raw) {
        return Err(StatusCode::BAD_REQUEST);
    }

    let parsed =
        reqwest::Url::parse(&format!("http://{raw}")).map_err(|_| StatusCode::BAD_REQUEST)?;
    if parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(StatusCode::BAD_REQUEST);
    }

    Ok(auth.as_str().to_ascii_lowercase())
}

/// Cache key for a pooled upstream `rmcp` client.
///
/// Header values may hold server-scoped credentials, so [`std::fmt::Debug`]
/// always redacts every header value.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct PoolKey {
    pub(crate) server_name: String,
    pub(crate) upstream_url: String,
    pub(crate) headers: Vec<(String, String)>,
}

struct RedactedPairList<'a>(&'a [(String, String)]);

impl std::fmt::Debug for RedactedPairList<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut map = f.debug_map();
        for (name, _) in self.0 {
            map.entry(name, &"[REDACTED]");
        }
        map.finish()
    }
}

impl std::fmt::Debug for PoolKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolKey")
            .field("server_name", &self.server_name)
            .field("upstream_url", &self.upstream_url)
            .field("headers", &RedactedPairList(&self.headers))
            .finish()
    }
}

fn is_filtered_static_header(lower_name: &str) -> bool {
    lower_name.starts_with("x-synapse-")
        || lower_name == "x-request-id"
        || matches!(
            lower_name,
            "accept" | "mcp-session-id" | "mcp-protocol-version" | "last-event-id"
        )
}

fn build_upstream_headers(
    upstream: &RegisteredUpstream,
    ctx: &RequestCtx,
    tenant: &str,
) -> Result<(PoolKey, HashMap<HeaderName, HeaderValue>), ()> {
    let mut merged: BTreeMap<String, String> = BTreeMap::new();

    for (raw_name, raw_val) in &upstream.headers {
        let lower = raw_name.trim().to_ascii_lowercase();
        if lower.is_empty() || is_filtered_static_header(&lower) {
            continue;
        }
        merged.insert(lower, raw_val.clone());
    }

    let mut stamp_synapse = |name: &'static str, val: Option<&str>| {
        if let Some(v) = val.filter(|s| !s.is_empty()) {
            if HeaderValue::from_str(v).is_ok() {
                merged.insert(name.to_string(), v.to_string());
            }
        }
    };
    stamp_synapse("x-synapse-tenant", Some(tenant));
    stamp_synapse("x-synapse-workspace", ctx.workspace.as_deref());
    stamp_synapse("x-synapse-user", ctx.user.as_deref());
    stamp_synapse("x-synapse-agent-id", ctx.agent_id.as_deref());

    let mut header_map = HashMap::with_capacity(merged.len());
    let mut sorted_pairs = Vec::with_capacity(merged.len());
    for (name, val) in merged {
        let hn = HeaderName::from_bytes(name.as_bytes()).map_err(|_| ())?;
        let hv = HeaderValue::from_str(&val).map_err(|_| ())?;
        header_map.insert(hn, hv);
        sorted_pairs.push((name, val));
    }

    let key = PoolKey {
        server_name: upstream.name.clone(),
        upstream_url: upstream.url.clone(),
        headers: sorted_pairs,
    };
    Ok((key, header_map))
}

struct PooledEntry {
    client: Arc<UpstreamClient>,
    last_used: u64,
}

struct PoolInner {
    entries: HashMap<PoolKey, PooledEntry>,
    clock: u64,
}

pub(crate) struct McpClientPool {
    inner: parking_lot::Mutex<PoolInner>,
    max_entries: usize,
}

impl McpClientPool {
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            inner: parking_lot::Mutex::new(PoolInner {
                entries: HashMap::new(),
                clock: 0,
            }),
            max_entries: max_entries.max(1),
        }
    }

    fn sweep_stale(entries: &mut HashMap<PoolKey, PooledEntry>, registry: &McpRegistry) {
        entries.retain(|k, _| {
            registry
                .get(&k.server_name)
                .is_some_and(|u| u.url == k.upstream_url)
        });
    }

    fn lookup_cached(&self, registry: &McpRegistry, key: &PoolKey) -> Option<Arc<UpstreamClient>> {
        let mut inner = self.inner.lock();
        Self::sweep_stale(&mut inner.entries, registry);
        inner.clock = inner.clock.saturating_add(1);
        let tick = inner.clock;
        if let Some(entry) = inner.entries.get_mut(key) {
            entry.last_used = tick;
            return Some(entry.client.clone());
        }
        None
    }

    fn insert_connected(
        &self,
        registry: &McpRegistry,
        key: PoolKey,
        client: Arc<UpstreamClient>,
    ) -> Arc<UpstreamClient> {
        let mut inner = self.inner.lock();
        Self::sweep_stale(&mut inner.entries, registry);
        inner.clock = inner.clock.saturating_add(1);
        let tick = inner.clock;

        if let Some(existing) = inner.entries.get_mut(&key) {
            existing.last_used = tick;
            return existing.client.clone();
        }

        // Only cache if the server is still registered at the same URL.
        let still_valid = registry
            .get(&key.server_name)
            .is_some_and(|u| u.url == key.upstream_url);
        if !still_valid {
            return client;
        }

        while inner.entries.len() >= self.max_entries {
            let Some(lru_key) = inner
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            inner.entries.remove(&lru_key);
        }

        inner.entries.insert(
            key,
            PooledEntry {
                client: client.clone(),
                last_used: tick,
            },
        );
        client
    }

    pub(crate) fn evict(&self, key: &PoolKey) {
        self.inner.lock().entries.remove(key);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    async fn get_or_connect(
        &self,
        registry: &McpRegistry,
        upstream: &RegisteredUpstream,
        ctx: &RequestCtx,
        tenant: &str,
    ) -> Result<(PoolKey, Arc<UpstreamClient>), ()> {
        let (key, header_map) = build_upstream_headers(upstream, ctx, tenant)?;
        if let Some(cached) = self.lookup_cached(registry, &key) {
            return Ok((key, cached));
        }

        let config = StreamableHttpClientTransportConfig::with_uri(upstream.url.clone())
            .custom_headers(header_map);
        let transport = StreamableHttpClientTransport::from_config(config);
        let client_info = ClientInfo::new(
            ClientCapabilities::default(),
            Implementation::new("synapse-gateway-mcp", env!("CARGO_PKG_VERSION")),
        );
        let connected = client_info.serve(transport).await.map_err(|err| {
            tracing::warn!(
                target: "synapse::mcp",
                server = %upstream.name,
                error = %err,
                "failed to connect to upstream MCP server"
            );
        })?;

        let pooled = self.insert_connected(registry, key.clone(), Arc::new(connected));
        Ok((key, pooled))
    }
}

struct McpRequestMeta {
    server: String,
    ctx: RequestCtx,
    tenant: String,
    request_id: String,
}

fn extract_request_meta(
    gateway: &Gateway,
    context: &RequestContext<RoleServer>,
) -> Result<McpRequestMeta, McpError> {
    let parts = context
        .extensions
        .get::<axum::http::request::Parts>()
        .ok_or_else(|| McpError::internal_error("missing HTTP request context", None))?;

    let server = parts
        .uri
        .path()
        .strip_prefix("/mcp/")
        .filter(|rest| !rest.is_empty() && !rest.contains('/'))
        .ok_or_else(|| McpError::invalid_request("Invalid MCP server path", None))?;

    if !is_valid_server_name(server) {
        return Err(McpError::invalid_request(
            "Invalid Request: malformed MCP server name",
            None,
        ));
    }

    let auth_ctx = parts
        .extensions
        .get::<AuthenticatedCtx>()
        .cloned()
        .map(axum::Extension);
    let (mut ctx, request_id) = stamped_ctx(auth_ctx, &parts.headers);
    ctx.tenant = ctx.tenant.filter(|s| !s.is_empty());
    let tenant = ctx
        .tenant
        .as_deref()
        .unwrap_or(&gateway.default_tenant)
        .to_string();

    Ok(McpRequestMeta {
        server: server.to_string(),
        ctx,
        tenant,
        request_id,
    })
}

fn enqueue_mcp_usage(
    gateway: &Gateway,
    ctx: &RequestCtx,
    tenant: &str,
    server: &str,
    tool: &str,
    request_id: &str,
    status: &'static str,
) {
    let route = format!("mcp:{server}");
    let attr = gateway.attribution_of(ctx, &route);
    gateway.ledger.enqueue(UsageEntry {
        ts: chrono::Utc::now(),
        tenant: tenant.to_string(),
        workspace: attr.workspace,
        user: attr.user,
        thread: attr.thread,
        message: attr.message,
        route,
        provider: "mcp".into(),
        model: format!("{server}/{tool}"),
        lane: "mcp".into(),
        input_tokens: 0,
        output_tokens: 0,
        cost_usd: 0.0,
        request_id: request_id.to_string(),
        status: status.into(),
        op: "mcp_call".into(),
        user_task_type: attr.user_task_type,
        ai_task_type: attr.ai_task_type,
        score: None,
        confidence: None,
        tier: None,
        outcome: None,
    });
}

enum UpstreamCallFailure {
    Rpc(McpError),
    Transport,
}

#[derive(Clone)]
struct GatewayMcpHandler {
    gateway: Arc<Gateway>,
    registry: Arc<McpRegistry>,
    pool: Arc<McpClientPool>,
}

impl GatewayMcpHandler {
    fn timeout_duration(&self) -> Duration {
        self.gateway.timeouts.first_chunk
    }
}

impl ServerHandler for GatewayMcpHandler {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let started = Instant::now();
        let meta = extract_request_meta(&self.gateway, &context)?;
        let access_policy = self.gateway.access_policy();

        if access_policy.is_enforcing() {
            if !access_policy.allows_mcp_server(&meta.ctx, &meta.tenant, &meta.server) {
                self.gateway.metrics.rbac_decision("mcp", "deny");
                self.gateway.metrics.mcp_request(
                    &meta.server,
                    "_list",
                    "denied",
                    started.elapsed().as_secs_f64(),
                );
                return Err(McpError::new(
                    ErrorCode(-32003),
                    format!("Access denied to MCP server '{}'", meta.server),
                    None,
                ));
            }
            self.gateway.metrics.rbac_decision("mcp", "allow");
        }

        let Some(upstream) = self.registry.get(&meta.server) else {
            return Err(McpError::new(
                ErrorCode(-32004),
                format!("Unknown or expired MCP server '{}'", meta.server),
                None,
            ));
        };

        let timeout = self.timeout_duration();
        let rpc_res = tokio::time::timeout(timeout, async {
            let (key, client) = self
                .pool
                .get_or_connect(&self.registry, &upstream, &meta.ctx, &meta.tenant)
                .await?;
            match client.list_tools(request).await {
                Ok(res) => Ok(res),
                Err(err) => {
                    tracing::warn!(
                        target: "synapse::mcp",
                        server = %meta.server,
                        error = %err,
                        "upstream MCP list_tools failed"
                    );
                    if !matches!(err, ServiceError::McpError(_)) {
                        self.pool.evict(&key);
                    }
                    Err(())
                }
            }
        })
        .await;

        let mut result = match rpc_res {
            Ok(Ok(r)) => r,
            Ok(Err(())) | Err(_) => {
                if rpc_res.is_err() {
                    tracing::warn!(
                        target: "synapse::mcp",
                        server = %meta.server,
                        ?timeout,
                        "upstream MCP list_tools timed out"
                    );
                }
                self.gateway.metrics.mcp_request(
                    &meta.server,
                    "_list",
                    "upstream_error",
                    started.elapsed().as_secs_f64(),
                );
                return Err(McpError::internal_error(UPSTREAM_UNAVAILABLE_MESSAGE, None));
            }
        };

        if access_policy.is_enforcing() {
            result.tools.retain(|t| {
                access_policy.allows_mcp_tool(
                    &meta.ctx,
                    &meta.tenant,
                    &meta.server,
                    t.name.as_ref(),
                )
            });
        }

        self.gateway.metrics.mcp_request(
            &meta.server,
            "_list",
            "ok",
            started.elapsed().as_secs_f64(),
        );
        Ok(result)
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let started = Instant::now();
        let meta = extract_request_meta(&self.gateway, &context)?;
        let tool = request.name.to_string();

        if tool.trim().is_empty()
            || tool.len() > MAX_TOOL_NAME_LEN
            || tool.chars().any(char::is_control)
        {
            return Err(McpError::invalid_params(
                "Invalid params: malformed tool name",
                None,
            ));
        }

        // Step 1 — RBAC check (before `registry.get` when enforcing so unauthorized
        // callers cannot enumerate registered vs unregistered MCP servers).
        let access_policy = self.gateway.access_policy();
        if access_policy.is_enforcing() {
            if !access_policy.allows_mcp_tool(&meta.ctx, &meta.tenant, &meta.server, &tool) {
                self.gateway.metrics.rbac_decision("mcp", "deny");
                self.gateway.metrics.mcp_request(
                    &meta.server,
                    &tool,
                    "denied",
                    started.elapsed().as_secs_f64(),
                );
                enqueue_mcp_usage(
                    &self.gateway,
                    &meta.ctx,
                    &meta.tenant,
                    &meta.server,
                    &tool,
                    &meta.request_id,
                    "denied",
                );
                return Err(McpError::new(
                    ErrorCode(-32003),
                    format!(
                        "Access denied for tool '{tool}' on MCP server '{}'",
                        meta.server
                    ),
                    None,
                ));
            }
            self.gateway.metrics.rbac_decision("mcp", "allow");
        }

        // Step 2 — Resolve server & run Input Guardrails (`GuardLane::Mcp`).
        let Some(upstream) = self.registry.get(&meta.server) else {
            return Err(McpError::new(
                ErrorCode(-32004),
                format!("Unknown or expired MCP server '{}'", meta.server),
                None,
            ));
        };
        let policy = upstream.policy.as_deref().unwrap_or("default");
        let route = format!("mcp:{}", meta.server);

        if let Err(err) = self
            .gateway
            .guard_lane(
                &route,
                Some(policy),
                GuardLane::Mcp,
                mcp_argument_leaves(&mut request.arguments),
                &meta.ctx,
                &meta.request_id,
            )
            .await
        {
            match err {
                GatewayError::ContentBlocked {
                    policy,
                    scanners,
                    patterns,
                } => {
                    self.gateway.metrics.mcp_request(
                        &meta.server,
                        &tool,
                        "blocked",
                        started.elapsed().as_secs_f64(),
                    );
                    enqueue_mcp_usage(
                        &self.gateway,
                        &meta.ctx,
                        &meta.tenant,
                        &meta.server,
                        &tool,
                        &meta.request_id,
                        "blocked",
                    );
                    return Err(McpError::new(
                        ErrorCode(-32001),
                        format!("Tool call blocked by content policy '{policy}'"),
                        Some(json!({
                            "type": "content_policy_violation",
                            "policy": policy,
                            "scanners": scanners,
                            "patterns": patterns,
                        })),
                    ));
                }
                GatewayError::GuardUnavailable { policy } => {
                    self.gateway.metrics.mcp_request(
                        &meta.server,
                        &tool,
                        "blocked",
                        started.elapsed().as_secs_f64(),
                    );
                    enqueue_mcp_usage(
                        &self.gateway,
                        &meta.ctx,
                        &meta.tenant,
                        &meta.server,
                        &tool,
                        &meta.request_id,
                        "error",
                    );
                    return Err(McpError::new(
                        ErrorCode(-32002),
                        format!("Guardrail policy '{policy}' unavailable"),
                        None,
                    ));
                }
                _ => {
                    self.gateway.metrics.mcp_request(
                        &meta.server,
                        &tool,
                        "blocked",
                        started.elapsed().as_secs_f64(),
                    );
                    enqueue_mcp_usage(
                        &self.gateway,
                        &meta.ctx,
                        &meta.tenant,
                        &meta.server,
                        &tool,
                        &meta.request_id,
                        "error",
                    );
                    return Err(McpError::internal_error("Internal guardrail error", None));
                }
            }
        }

        // Step 3 — Upstream `call_tool` execution.
        let timeout = self.timeout_duration();
        let upstream_res = tokio::time::timeout(timeout, async {
            let (key, client) = self
                .pool
                .get_or_connect(&self.registry, &upstream, &meta.ctx, &meta.tenant)
                .await
                .map_err(|()| UpstreamCallFailure::Transport)?;
            match client.call_tool(request).await {
                Ok(res) => Ok(res),
                Err(ServiceError::McpError(mcp_err)) => Err(UpstreamCallFailure::Rpc(mcp_err)),
                Err(err) => {
                    tracing::warn!(
                        target: "synapse::mcp",
                        server = %meta.server,
                        tool = %tool,
                        error = %err,
                        "upstream MCP call_tool transport error"
                    );
                    self.pool.evict(&key);
                    Err(UpstreamCallFailure::Transport)
                }
            }
        })
        .await;

        let mut result = match upstream_res {
            Ok(Ok(r)) => r,
            Ok(Err(UpstreamCallFailure::Rpc(mcp_err))) => {
                self.gateway.metrics.mcp_request(
                    &meta.server,
                    &tool,
                    "rpc_error",
                    started.elapsed().as_secs_f64(),
                );
                enqueue_mcp_usage(
                    &self.gateway,
                    &meta.ctx,
                    &meta.tenant,
                    &meta.server,
                    &tool,
                    &meta.request_id,
                    "error",
                );
                return Err(mcp_err);
            }
            Ok(Err(UpstreamCallFailure::Transport)) | Err(_) => {
                if upstream_res.is_err() {
                    tracing::warn!(
                        target: "synapse::mcp",
                        server = %meta.server,
                        tool = %tool,
                        ?timeout,
                        "upstream MCP call_tool timed out"
                    );
                }
                self.gateway.metrics.mcp_request(
                    &meta.server,
                    &tool,
                    "upstream_error",
                    started.elapsed().as_secs_f64(),
                );
                enqueue_mcp_usage(
                    &self.gateway,
                    &meta.ctx,
                    &meta.tenant,
                    &meta.server,
                    &tool,
                    &meta.request_id,
                    "error",
                );
                return Err(McpError::internal_error(UPSTREAM_UNAVAILABLE_MESSAGE, None));
            }
        };

        // Step 4 — Output Guardrails (`GuardLane::Mcp`).
        if self.gateway.guard.has_output(policy) {
            let scan_started = Instant::now();
            let scan = self.gateway.guard.screen_output_segments(
                policy,
                GuardLane::Mcp,
                mcp_call_result_leaves(&mut result),
            );
            self.gateway.guard.record_lane_output_scan(
                policy,
                GuardLane::Mcp,
                scan.outcome,
                scan_started.elapsed().as_secs_f64(),
                &scan.matched,
            );
            if !scan.blockers.is_empty() {
                self.gateway.metrics.mcp_request(
                    &meta.server,
                    &tool,
                    "blocked",
                    started.elapsed().as_secs_f64(),
                );
                enqueue_mcp_usage(
                    &self.gateway,
                    &meta.ctx,
                    &meta.tenant,
                    &meta.server,
                    &tool,
                    &meta.request_id,
                    "blocked",
                );
                return Err(McpError::new(
                    ErrorCode(-32001),
                    format!("Tool output blocked by content policy '{policy}'"),
                    Some(json!({
                        "type": "content_policy_violation",
                        "policy": policy,
                        "scanners": scan.blockers,
                    })),
                ));
            }
        }

        // Step 5 — Finalize Metrics & Ledger.
        let (outcome, status) = if result.is_error == Some(true) {
            ("rpc_error", "error")
        } else {
            ("ok", "ok")
        };
        self.gateway.metrics.mcp_request(
            &meta.server,
            &tool,
            outcome,
            started.elapsed().as_secs_f64(),
        );
        enqueue_mcp_usage(
            &self.gateway,
            &meta.ctx,
            &meta.tenant,
            &meta.server,
            &tool,
            &meta.request_id,
            status,
        );
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use synapse_mcp::McpRegistration;
    use tower::ServiceExt as _;

    #[test]
    fn pool_key_debug_redacts_secret_header_values_and_strips_spoofed_synapse_headers() {
        let reg = McpRegistry::new();
        assert!(reg.register_with_options(McpRegistration {
            name: "erp".into(),
            url: "https://erp.internal/mcp".into(),
            ttl: None,
            policy: None,
            headers: HashMap::from([
                (
                    "Authorization".into(),
                    "Bearer super-secret-erp-token".into()
                ),
                ("X-Synapse-Tenant".into(), "spoofed-tenant".into()),
                ("X-Request-Id".into(), "spoofed-req-id".into()),
            ]),
        }));
        let upstream = reg.get("erp").unwrap();
        let ctx = RequestCtx {
            workspace: Some("ws-1".into()),
            user: Some("alice".into()),
            agent_id: Some("spiffe://prod.acme/ns/fin/sa/bot".into()),
            request_id: Some("per-call-req-999".into()),
            ..Default::default()
        };
        let (key, hdrs) = build_upstream_headers(&upstream, &ctx, "acme").unwrap();

        let dbg = format!("{key:?}");
        assert!(
            !dbg.contains("super-secret-erp-token"),
            "PoolKey Debug leaked secret: {dbg}"
        );
        assert!(dbg.contains("[REDACTED]"), "{dbg}");

        assert_eq!(
            hdrs.get(&HeaderName::from_static("authorization")).unwrap(),
            "Bearer super-secret-erp-token"
        );
        assert_eq!(
            hdrs.get(&HeaderName::from_static("x-synapse-tenant"))
                .unwrap(),
            "acme"
        );
        assert_eq!(
            hdrs.get(&HeaderName::from_static("x-synapse-workspace"))
                .unwrap(),
            "ws-1"
        );
        assert_eq!(
            hdrs.get(&HeaderName::from_static("x-synapse-user"))
                .unwrap(),
            "alice"
        );
        assert_eq!(
            hdrs.get(&HeaderName::from_static("x-synapse-agent-id"))
                .unwrap(),
            "spiffe://prod.acme/ns/fin/sa/bot"
        );
        assert!(
            !hdrs.contains_key(&HeaderName::from_static("x-request-id")),
            "per-call x-request-id must not be baked into pooled connection headers"
        );
    }

    #[tokio::test]
    async fn pool_enforces_lru_bound_and_sweeps_deregistered_servers() {
        #[derive(Clone, Default)]
        struct NoopServer;
        impl ServerHandler for NoopServer {
            fn get_info(&self) -> ServerInfo {
                ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            }
        }

        let svc = StreamableHttpService::new(
            || Ok(NoopServer),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, Router::new().nest_service("/mcp", svc)).await;
        });

        let registry = McpRegistry::new();
        registry.register("s1".into(), format!("http://{addr}/mcp"), None);
        registry.register("s2".into(), format!("http://{addr}/mcp"), None);
        let u1 = registry.get("s1").unwrap();
        let u2 = registry.get("s2").unwrap();

        let pool = McpClientPool::new(2);
        let ctx_a = RequestCtx {
            user: Some("u-a".into()),
            ..Default::default()
        };
        let ctx_b = RequestCtx {
            user: Some("u-b".into()),
            ..Default::default()
        };
        let ctx_c = RequestCtx {
            user: Some("u-c".into()),
            ..Default::default()
        };

        let (key_a, _) = pool
            .get_or_connect(&registry, &u1, &ctx_a, "t1")
            .await
            .unwrap();
        let (key_b, _) = pool
            .get_or_connect(&registry, &u1, &ctx_b, "t2")
            .await
            .unwrap();
        assert_eq!(pool.len(), 2);

        // Touch key_a so key_b becomes LRU, then insert key_c -> key_b evicted, key_a retained.
        let _ = pool
            .get_or_connect(&registry, &u1, &ctx_a, "t1")
            .await
            .unwrap();
        let _ = pool
            .get_or_connect(&registry, &u2, &ctx_c, "t3")
            .await
            .unwrap();
        assert_eq!(pool.len(), 2);
        assert!(pool.lookup_cached(&registry, &key_a).is_some());
        assert!(pool.lookup_cached(&registry, &key_b).is_none());

        // Deregistering s2 sweeps its pooled entry on next lookup.
        registry.deregister("s2");
        assert!(pool.lookup_cached(&registry, &key_a).is_some());
        assert_eq!(pool.len(), 1);
    }

    #[tokio::test]
    async fn catalog_url_resolution_handles_fallback_public_base_and_bad_hosts() {
        let routes =
            crate::routing::table::RouteTable::from_toml_str("[routes.\"d\"]\nlegs = []").unwrap();
        let catalog = crate::providers::Catalog::build(
            &HashMap::new(),
            &routes.referenced_providers(),
            Duration::from_secs(2),
        )
        .unwrap();
        let store = Arc::new(crate::ledger::InMemoryLedger::default());
        let ledger = crate::ledger::LedgerHandle::spawn(store, 16);
        let gw = Arc::new(
            Gateway::builder()
                .routes(routes)
                .catalog(catalog)
                .pricing(crate::pricing::PricingTable::default())
                .ledger(ledger)
                .build()
                .unwrap(),
        );
        let reg = Arc::new(McpRegistry::new());
        reg.register("erp".into(), "http://127.0.0.1:9999/mcp".into(), None);

        // 1. Missing Host and authority falls back to http://localhost
        let app = mcp_public_and_proxy_router(gw.clone(), reg.clone(), None);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/mcp/servers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        let parsed: McpServerCatalog = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.servers[0].endpoint_url, "http://localhost/mcp/erp");

        // 2. Malformed Host returns 400 Bad Request
        let bad = app
            .oneshot(
                Request::builder()
                    .uri("/mcp/servers")
                    .header(HOST, "evil.com/injected")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // 3. Misconfigured public_base_url returns 500 Internal Server Error
        let misconfig_app =
            mcp_public_and_proxy_router(gw, reg, Some("ftp://invalid.scheme.example".into()));
        let err_resp = misconfig_app
            .oneshot(
                Request::builder()
                    .uri("/mcp/servers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(err_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
