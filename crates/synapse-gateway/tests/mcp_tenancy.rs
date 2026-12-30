//! Task 8: scope resolution on the live call path.
//!
//! Tasks 3-7 built a scoped registry, a `RegistrationStore` seam, and the
//! persistence that wires them together, but nothing on the request path
//! called any `*_scoped` method — every caller still resolved through the
//! fleet-only `McpRegistry::get`/`list`. These tests pin the fix: `GET
//! /mcp/servers` and `tools/list`/`tools/call` against `/mcp/{server}` now
//! resolve through the caller's verified `(tenant, workspace)` scope, and
//! an out-of-scope server is indistinguishable from an unregistered one.
//!
//! A deliberate non-goal, confirmed against two pre-existing tests
//! (`mcp_gateway::tests::session_tracker_evicts_lru_and_closes_evicted_local_session`
//! and `mcp_gateway::tests::mcp_surface_enforces_quotas_on_catalog_list_tools_and_call_tool`):
//! `initialize` against `/mcp/{server}` succeeds regardless of whether
//! `server` is registered anywhere, scoped or not — it is a generic
//! protocol handshake with the gateway itself and never touches an
//! upstream or a credential. Registry/scope resolution happens lazily, at
//! `tools/list`/`tools/call` time, exactly as it already did for a
//! genuinely unknown name (JSON-RPC `-32004`, HTTP 200) before this task.
//! Gating `initialize` itself on scope visibility would be new behaviour
//! well beyond "resolve by scope", and regresses both tests above, which
//! rely on `initialize` succeeding against names nobody ever registered.
//!
//! Auth mode is `GatewayAuth::disabled()` throughout, which runs every
//! request through `auth::legacy_request_ctx` — the exact path where
//! `x-synapse-tenant` / `x-synapse-workspace` are read with no emptiness
//! filter (`auth.rs`'s `header_string`). That is deliberate: it is the
//! most permissive path in the gateway, so if tenant isolation holds here,
//! it holds under every stricter auth mode too.
#![cfg(feature = "server")]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use rmcp::model::{ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerInfo, Tool};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData as McpError, ServerHandler};
use serde_json::{json, Value};
use synapse::auth::GatewayAuth;
use synapse::gateway::Gateway;
use synapse::ledger::{InMemoryLedger, LedgerHandle, LedgerStore};
use synapse::pricing::PricingTable;
use synapse::providers::Catalog;
use synapse::rbac::AccessPolicy;
use synapse::routing::table::RouteTable;
use synapse::server::apps_with_registries;
use synapse_a2a::A2aRegistry;
use synapse_mcp::McpRegistry;
use synapse_registration_store::{McpScope, RegistrationSource, ScopedRegistration, Visibility};
use tower::ServiceExt;

/// A trivial upstream MCP server: enough to complete the `initialize`
/// handshake and answer `tools/list` with an empty tool set.
#[derive(Clone, Default)]
struct EchoMcpServer;

impl ServerHandler for EchoMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }
}

async fn spawn_upstream() -> String {
    let service = StreamableHttpService::new(
        || Ok(EchoMcpServer),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().disable_allowed_hosts(),
    );
    let router = Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}/mcp")
}

/// A second trivial upstream MCP server, beside [`EchoMcpServer`], whose
/// `tools/list` answers with two real tools (`read_repo`, `delete_repo`)
/// rather than an empty set. Needed to observe `allows_mcp_tool`'s `retain`
/// filter in `list_tools_scoped`, which has nothing to remove against
/// `EchoMcpServer`'s empty tool list. Deliberately a separate fixture, not
/// a change to `EchoMcpServer` itself: several existing tests in this file
/// depend on its current (toolless) upstream behaviour.
#[derive(Clone, Default)]
struct TwoToolUpstream;

impl ServerHandler for TwoToolUpstream {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let schema = serde_json::Map::new();
        Ok(ListToolsResult::with_all_items(vec![
            Tool::new("read_repo", "Read a repo", schema.clone()),
            Tool::new("delete_repo", "Delete a repo", schema),
        ]))
    }
}

async fn spawn_two_tool_upstream() -> String {
    let service = StreamableHttpService::new(
        || Ok(TwoToolUpstream),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().disable_allowed_hosts(),
    );
    let router = Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}/mcp")
}

/// Like [`spawn_upstream`], but every inbound HTTP request's headers are
/// captured into the returned handle -- the last request's headers win.
/// Used to prove which `RegisteredUpstream::headers` the gateway actually
/// injected, by inspecting what reached the upstream itself rather than
/// trusting `build_upstream_headers`'s construction.
async fn spawn_header_capturing_upstream(
) -> (String, Arc<std::sync::Mutex<Option<axum::http::HeaderMap>>>) {
    let captured: Arc<std::sync::Mutex<Option<axum::http::HeaderMap>>> =
        Arc::new(std::sync::Mutex::new(None));
    let captured_for_mw = captured.clone();
    let service = StreamableHttpService::new(
        || Ok(EchoMcpServer),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().disable_allowed_hosts(),
    );
    let router = Router::new()
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn(
            move |req: Request<Body>, next: axum::middleware::Next| {
                *captured_for_mw.lock().unwrap() = Some(req.headers().clone());
                next.run(req)
            },
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}/mcp"), captured)
}

fn build_app(mcp_registry: Arc<McpRegistry>) -> Router {
    build_app_with_policy(mcp_registry, AccessPolicy::permissive())
}

/// Like [`build_app`], but with an explicit [`AccessPolicy`] rather than the
/// permissive (non-enforcing) default -- used to pin how registry scope
/// (existence) and RBAC (access) compose: both must pass, and deny wins,
/// regardless of which gate is responsible for the denial.
fn build_app_with_policy(mcp_registry: Arc<McpRegistry>, access_policy: AccessPolicy) -> Router {
    let routes = RouteTable::from_toml_str("[routes.\"d\"]\nlegs = []").unwrap();
    let catalog = Catalog::build(
        &HashMap::new(),
        &routes.referenced_providers(),
        Duration::from_secs(2),
    )
    .unwrap();
    let store = Arc::new(InMemoryLedger::default());
    let ledger = LedgerHandle::spawn(store as Arc<dyn LedgerStore>, 16);
    let gw = Arc::new(
        Gateway::builder()
            .routes(routes)
            .catalog(catalog)
            .pricing(PricingTable::default())
            .ledger(ledger)
            .default_tenant("unattributed")
            .access_policy(access_policy)
            .build()
            .unwrap(),
    );
    let (app, _) = apps_with_registries(
        gw,
        Arc::new(A2aRegistry::new()),
        mcp_registry,
        false,
        GatewayAuth::disabled(),
    );
    app
}

async fn get_servers(app: &Router, headers: &[(&str, &str)]) -> (StatusCode, Value) {
    let builder = headers.iter().fold(
        Request::builder()
            .method("GET")
            .uri("/mcp/servers")
            .header(header::HOST, "localhost"),
        |builder, (k, v)| builder.header(*k, *v),
    );
    let resp = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

fn parse_mcp_http_payload(headers: &axum::http::HeaderMap, body: &[u8]) -> Value {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let raw = String::from_utf8_lossy(body);
    if ct.contains("text/event-stream") {
        return raw
            .split("\n\n")
            .map(|block| {
                block
                    .lines()
                    .map(|l| l.trim_end_matches('\r'))
                    .filter_map(|l| l.strip_prefix("data:"))
                    .map(|l| l.strip_prefix(' ').unwrap_or(l))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|joined| !joined.trim().is_empty())
            .filter_map(|joined| serde_json::from_str::<Value>(&joined).ok())
            .find(|val| val.get("result").is_some() || val.get("error").is_some())
            .unwrap_or_else(|| panic!("no JSON-RPC response found in MCP SSE stream: {raw}"));
    }
    serde_json::from_slice(body)
        .unwrap_or_else(|e| panic!("expected JSON response ({e}), got: {raw}"))
}

async fn mcp_post(
    app: &Router,
    server: &str,
    extra_headers: &[(&str, &str)],
    payload: &Value,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let builder = extra_headers.iter().fold(
        Request::builder()
            .method("POST")
            .uri(format!("/mcp/{server}"))
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream"),
        |builder, (k, v)| builder.header(*k, *v),
    );
    let resp = app
        .clone()
        .oneshot(builder.body(Body::from(payload.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

/// Establish an MCP session against `/mcp/{server}` with `headers` and
/// return its `Mcp-Session-Id`. Per the module doc, this always succeeds
/// (HTTP 200) regardless of whether `server` is registered anywhere — the
/// handshake never touches an upstream.
async fn mcp_initialize_session(app: &Router, server: &str, headers: &[(&str, &str)]) -> String {
    let (status, resp_headers, body) = mcp_post(
        app,
        server,
        headers,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "tenancy-test", "version": "1.0.0" }
            }
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "initialize must always succeed: {}",
        String::from_utf8_lossy(&body)
    );
    let sid = resp_headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .expect("mcp-session-id")
        .to_string();
    let init_val = parse_mcp_http_payload(&resp_headers, &body);
    assert!(init_val.get("result").is_some(), "{init_val}");

    let mut notif_headers = headers.to_vec();
    notif_headers.push(("mcp-session-id", &sid));
    let (notif_status, _, _) = mcp_post(
        app,
        server,
        &notif_headers,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    )
    .await;
    assert!(matches!(
        notif_status,
        StatusCode::ACCEPTED | StatusCode::OK
    ));
    sid
}

/// Run `tools/list` over an established session and return the parsed
/// JSON-RPC response (either a `result` or an `error`).
async fn tools_list(app: &Router, server: &str, headers: &[(&str, &str)], sid: &str) -> Value {
    let mut all_headers = headers.to_vec();
    all_headers.push(("mcp-session-id", sid));
    let (status, resp_headers, body) = mcp_post(
        app,
        server,
        &all_headers,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    parse_mcp_http_payload(&resp_headers, &body)
}

/// Run `tools/call` for `tool` over an established session and return the
/// parsed JSON-RPC response (either a `result` or an `error`).
async fn tools_call(
    app: &Router,
    server: &str,
    headers: &[(&str, &str)],
    sid: &str,
    tool: &str,
    arguments: &Value,
) -> Value {
    let mut all_headers = headers.to_vec();
    all_headers.push(("mcp-session-id", sid));
    let (status, resp_headers, body) = mcp_post(
        app,
        server,
        &all_headers,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    parse_mcp_http_payload(&resp_headers, &body)
}

fn visible(scope: McpScope, name: &str, url: &str) -> ScopedRegistration {
    ScopedRegistration {
        scope,
        name: name.to_string(),
        url: url.to_string(),
        policy: None,
        read_only: false,
        headers: HashMap::new(),
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: None,
    }
}

fn visible_with_headers(
    scope: McpScope,
    name: &str,
    url: &str,
    headers: HashMap<String, String>,
) -> ScopedRegistration {
    ScopedRegistration {
        headers,
        ..visible(scope, name, url)
    }
}

/// A `Visibility::Shadowed` tombstone registered directly at `scope` — the
/// shape an explicit tenant-level deregistration takes when it sits over a
/// still-live parent registration (`deregister_scoped` only tombstones an
/// already-existing entry at that exact scope, so a tombstone created
/// *ahead of* any tenant-level registration is built the same way the
/// registry's own unit tests build one).
fn shadowed(scope: McpScope, name: &str) -> ScopedRegistration {
    ScopedRegistration {
        visibility: Visibility::Shadowed,
        ..visible(scope, name, "https://ignored.internal/mcp")
    }
}

#[tokio::test]
async fn a_tenants_server_is_invisible_to_another_tenant() {
    let upstream = spawn_upstream().await;
    let registry = Arc::new(McpRegistry::new());
    assert!(
        registry
            .register_scoped(visible(McpScope::tenant("acme"), "github", &upstream))
            .await
    );
    let app = build_app(registry);

    // Tenant beta's catalog omits acme's "github" entirely.
    let (status, body) = get_servers(&app, &[("x-synapse-tenant", "beta")]).await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = body["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(!names.contains(&"github"), "{body}");

    // Tenant beta can still open a generic session against the name (that
    // part of the protocol never touches the registry) ...
    let beta_headers = [("x-synapse-tenant", "beta")];
    let beta_sid = mcp_initialize_session(&app, "github", &beta_headers).await;

    // ... but `tools/list` — the point where the registry is actually
    // consulted — resolves it as "not found", exactly as it would for a
    // name nobody ever registered.
    let beta_rpc = tools_list(&app, "github", &beta_headers, &beta_sid).await;
    assert_eq!(beta_rpc["error"]["code"], -32004, "{beta_rpc}");

    // Byte-for-byte proof: an entirely empty registry, probed by tenant
    // beta for the exact same name, produces the identical error.
    let empty_registry = Arc::new(McpRegistry::new());
    let empty_app = build_app(empty_registry);
    let empty_sid = mcp_initialize_session(&empty_app, "github", &beta_headers).await;
    let empty_rpc = tools_list(&empty_app, "github", &beta_headers, &empty_sid).await;
    assert_eq!(
        beta_rpc, empty_rpc,
        "cross-tenant resolution failure must be byte-identical to an unknown name"
    );

    // Tenant acme, meanwhile, can see and actually reach it.
    let (a_cat_status, a_cat_body) = get_servers(&app, &[("x-synapse-tenant", "acme")]).await;
    assert_eq!(a_cat_status, StatusCode::OK);
    assert_eq!(a_cat_body["servers"][0]["name"], "github");

    let acme_headers = [("x-synapse-tenant", "acme")];
    let acme_sid = mcp_initialize_session(&app, "github", &acme_headers).await;
    let acme_rpc = tools_list(&app, "github", &acme_headers, &acme_sid).await;
    assert!(acme_rpc.get("result").is_some(), "{acme_rpc}");
}

#[tokio::test]
async fn a_workspace_header_cannot_widen_access_beyond_the_verified_tenant() {
    let upstream = spawn_upstream().await;
    let registry = Arc::new(McpRegistry::new());
    assert!(
        registry
            .register_scoped(visible(
                McpScope::workspace("beta", "finance"),
                "ledger-tool",
                &upstream,
            ))
            .await
    );
    let app = build_app(registry);

    // Caller is verified as tenant "acme" but claims tenant "beta"'s
    // workspace. That must resolve within acme's own scope, never beta's.
    let acme_claims_beta_ws = [
        ("x-synapse-tenant", "acme"),
        ("x-synapse-workspace", "finance"),
    ];
    let sid = mcp_initialize_session(&app, "ledger-tool", &acme_claims_beta_ws).await;
    let rpc = tools_list(&app, "ledger-tool", &acme_claims_beta_ws, &sid).await;
    assert_eq!(rpc["error"]["code"], -32004, "{rpc}");

    // The legitimate caller (tenant beta, workspace finance) can still
    // reach it.
    let beta_finance = [
        ("x-synapse-tenant", "beta"),
        ("x-synapse-workspace", "finance"),
    ];
    let beta_sid = mcp_initialize_session(&app, "ledger-tool", &beta_finance).await;
    let beta_rpc = tools_list(&app, "ledger-tool", &beta_finance, &beta_sid).await;
    assert!(beta_rpc.get("result").is_some(), "{beta_rpc}");

    // An empty workspace header must not alias into tenant beta's own
    // tenant-wide scope either: with the workspace component filtered to
    // `None`, this resolves at `McpScope::tenant("beta")`, where
    // "ledger-tool" was never registered (only at the workspace level).
    let beta_empty_ws = [("x-synapse-tenant", "beta"), ("x-synapse-workspace", "")];
    let empty_ws_sid = mcp_initialize_session(&app, "ledger-tool", &beta_empty_ws).await;
    let empty_ws_rpc = tools_list(&app, "ledger-tool", &beta_empty_ws, &empty_ws_sid).await;
    assert_eq!(empty_ws_rpc["error"]["code"], -32004, "{empty_ws_rpc}");
}

#[tokio::test]
async fn a_fleet_seed_remains_visible_to_every_tenant() {
    let upstream = spawn_upstream().await;
    let registry = Arc::new(McpRegistry::new());
    registry
        .register("fleet-wide".into(), upstream.clone(), None)
        .await;
    let app = build_app(registry);

    for tenant in ["acme", "beta", "unattributed"] {
        let headers = [("x-synapse-tenant", tenant)];
        let (status, body) = get_servers(&app, &headers).await;
        assert_eq!(status, StatusCode::OK);
        let names: Vec<&str> = body["servers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"fleet-wide"), "{tenant}: {body}");

        let sid = mcp_initialize_session(&app, "fleet-wide", &headers).await;
        let rpc = tools_list(&app, "fleet-wide", &headers, &sid).await;
        assert!(rpc.get("result").is_some(), "tenant {tenant}: {rpc}");
    }

    // Also visible with no tenant header at all.
    let (no_tenant_status, no_tenant_body) = get_servers(&app, &[]).await;
    assert_eq!(no_tenant_status, StatusCode::OK);
    assert_eq!(no_tenant_body["servers"][0]["name"], "fleet-wide");

    // An empty `x-synapse-tenant` header must behave exactly like an
    // absent one end-to-end. This is an end-to-end integration check that
    // `scope_from_ctx`'s `.filter(|s| !s.is_empty())` on the read path and
    // upstream filters (`extract_request_meta_from_parts`, `list_mcp_servers`)
    // work together correctly. The filter itself is pinned by the unit test
    // `scope_from_ctx_handles_all_cases` in `mcp_gateway.rs`.
    let (empty_tenant_status, empty_tenant_body) =
        get_servers(&app, &[("x-synapse-tenant", "")]).await;
    assert_eq!(empty_tenant_status, StatusCode::OK);
    assert_eq!(
        empty_tenant_body, no_tenant_body,
        "an empty x-synapse-tenant header must resolve identically to no header at all"
    );
}

#[tokio::test]
async fn a_tenant_tombstone_over_a_fleet_server_is_invisible_but_only_to_that_tenant() {
    // `Visibility::Shadowed` terminating the ancestor walk is pinned at the
    // registry layer (`registry.rs`'s
    // `an_explicit_tombstone_blocks_inheritance_rather_than_unmasking_the_parent`)
    // but never driven through the live HTTP surface. Register a fleet
    // "github", shadow it with a tenant-level tombstone, and confirm the
    // shadowed tenant gets -32004 from `tools/list` and "github" absent
    // from its catalog, while a second tenant still sees and reaches the
    // fleet row untouched.
    let upstream = spawn_upstream().await;
    let registry = Arc::new(McpRegistry::new());
    registry
        .register("github".into(), upstream.clone(), None)
        .await;
    assert!(
        registry
            .register_scoped(shadowed(McpScope::tenant("acme"), "github"))
            .await
    );
    let app = build_app(registry);

    // Tenant acme: the tombstone blocks inheritance from the fleet row.
    let acme_headers = [("x-synapse-tenant", "acme")];
    let (acme_cat_status, acme_cat_body) = get_servers(&app, &acme_headers).await;
    assert_eq!(acme_cat_status, StatusCode::OK);
    let acme_names: Vec<&str> = acme_cat_body["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(!acme_names.contains(&"github"), "{acme_cat_body}");

    let acme_sid = mcp_initialize_session(&app, "github", &acme_headers).await;
    let acme_rpc = tools_list(&app, "github", &acme_headers, &acme_sid).await;
    assert_eq!(acme_rpc["error"]["code"], -32004, "{acme_rpc}");

    // Tenant beta has no tombstone of its own: the fleet row is untouched.
    let beta_headers = [("x-synapse-tenant", "beta")];
    let (beta_cat_status, beta_cat_body) = get_servers(&app, &beta_headers).await;
    assert_eq!(beta_cat_status, StatusCode::OK);
    assert_eq!(beta_cat_body["servers"][0]["name"], "github");

    let beta_sid = mcp_initialize_session(&app, "github", &beta_headers).await;
    let beta_rpc = tools_list(&app, "github", &beta_headers, &beta_sid).await;
    assert!(beta_rpc.get("result").is_some(), "{beta_rpc}");
}

#[tokio::test]
async fn injected_upstream_headers_follow_the_resolved_scope_not_a_sibling_scope() {
    // `build_upstream_headers` reads `upstream.headers` from exactly the
    // one `RegisteredUpstream` `resolve_scoped_at` returned, so a tenant
    // can never receive another scope's upstream credentials -- that holds
    // by construction, but nothing previously made it explicit by checking
    // what actually lands on the wire. Give a tenant row and the
    // same-named fleet row distinct header values pointing at the same
    // capturing upstream, and assert each caller's request carries its own
    // scope's value, never the other's.
    let (upstream_url, captured) = spawn_header_capturing_upstream().await;
    let registry = Arc::new(McpRegistry::new());
    assert!(
        registry
            .register_scoped(visible_with_headers(
                McpScope::fleet(),
                "secure-tool",
                &upstream_url,
                HashMap::from([("x-upstream-secret".to_string(), "fleet-secret".to_string())]),
            ))
            .await
    );
    assert!(
        registry
            .register_scoped(visible_with_headers(
                McpScope::tenant("acme"),
                "secure-tool",
                &upstream_url,
                HashMap::from([(
                    "x-upstream-secret".to_string(),
                    "acme-tenant-secret".to_string()
                )]),
            ))
            .await
    );
    let app = build_app(registry);

    // Tenant acme resolves its own tenant-scoped row and its own secret.
    let acme_headers = [("x-synapse-tenant", "acme")];
    let acme_sid = mcp_initialize_session(&app, "secure-tool", &acme_headers).await;
    let acme_rpc = tools_list(&app, "secure-tool", &acme_headers, &acme_sid).await;
    assert!(acme_rpc.get("result").is_some(), "{acme_rpc}");
    let acme_seen = captured
        .lock()
        .unwrap()
        .clone()
        .expect("upstream must have received a request");
    assert_eq!(
        acme_seen
            .get("x-upstream-secret")
            .and_then(|v| v.to_str().ok()),
        Some("acme-tenant-secret"),
        "tenant acme must receive its own scope's upstream credential"
    );

    // Tenant beta has no scoped row of its own: it falls back to fleet and
    // must receive the fleet row's secret, never acme's.
    let beta_headers = [("x-synapse-tenant", "beta")];
    let beta_sid = mcp_initialize_session(&app, "secure-tool", &beta_headers).await;
    let beta_rpc = tools_list(&app, "secure-tool", &beta_headers, &beta_sid).await;
    assert!(beta_rpc.get("result").is_some(), "{beta_rpc}");
    let beta_seen = captured
        .lock()
        .unwrap()
        .clone()
        .expect("upstream must have received a request");
    assert_eq!(
        beta_seen
            .get("x-upstream-secret")
            .and_then(|v| v.to_str().ok()),
        Some("fleet-secret"),
        "tenant beta must fall back to the fleet row's upstream credential, never acme's"
    );
}

/// Task 9: registry scope decides *existence*; RBAC decides *access*; both
/// must pass; deny wins — pinned here specifically at the HTTP-boundary gate
/// (`mcp_gateway.rs`'s `handle_mcp_http_request`, around line 453). Tenant
/// acme registers "github" in its own scope -- scope resolution would
/// happily find it -- but a *universal* RBAC deny (`tools = ["*"]`) on
/// "github" makes `allows_mcp_server` false, so the boundary gate denies
/// before `GatewayMcpHandler` -- and therefore `list_tools_scoped` /
/// `call_tool_scoped` -- is ever entered.
///
/// This does not, by itself, pin the same composition *inside* those two
/// handlers: a universal deny short-circuits at the boundary every time, so
/// it can never reach their inner RBAC/scope-resolution checks. That
/// narrower, tool-level composition (a *partial* deny, which leaves
/// `allows_mcp_server` true and lets execution reach past the boundary) is
/// pinned separately by
/// `a_tool_level_rbac_denial_beats_a_resolvable_registration_on_call_tool`
/// and `a_tool_level_rbac_denial_hides_only_the_denied_tool_from_tools_list`
/// below. The reverse direction of *this* test is pinned by
/// `a_registration_absent_from_scope_is_denied_even_when_rbac_allows_it`.
///
/// Hits the boundary directly with a bare `tools/list`, rather than first
/// calling `mcp_initialize_session`: that gate runs `allows_mcp_server`
/// unconditionally, for every method on `/mcp/{server}` including
/// `initialize`, specifically so a denied caller cannot even allocate a
/// session -- so a session could never be established here in the first
/// place.
#[tokio::test]
async fn rbac_denial_beats_a_tenants_own_registration() {
    let upstream = spawn_upstream().await;
    let registry = Arc::new(McpRegistry::new());
    assert!(
        registry
            .register_scoped(visible(McpScope::tenant("acme"), "github", &upstream))
            .await
    );
    let policy = AccessPolicy::from_toml_str(
        r#"
        [[rules]]
        name = "deny-github-everywhere"
        effect = "deny"
        mcp = [{ server = "github", tools = ["*"] }]
        "#,
    )
    .unwrap();
    let app = build_app_with_policy(registry, policy);

    let acme_headers = [("x-synapse-tenant", "acme")];
    let (status, resp_headers, body) = mcp_post(
        &app,
        "github",
        &acme_headers,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let rpc = parse_mcp_http_payload(&resp_headers, &body);
    assert_eq!(
        rpc["error"]["code"], -32003,
        "RBAC denial must win even though the tenant's own registration resolves: {rpc}"
    );
}

/// Task 9, reverse direction: RBAC explicitly allows "github" for every
/// caller, but tenant acme never registered it in its own scope (and no
/// fleet-wide row exists either). RBAC's allow must not rescue a server
/// absent from the caller's scope -- scope resolution's "not found" wins.
#[tokio::test]
async fn a_registration_absent_from_scope_is_denied_even_when_rbac_allows_it() {
    let registry = Arc::new(McpRegistry::new());
    let policy = AccessPolicy::from_toml_str(
        r#"
        [[rules]]
        name = "allow-github-everywhere"
        effect = "allow"
        mcp = [{ server = "github", tools = ["*"] }]
        "#,
    )
    .unwrap();
    let app = build_app_with_policy(registry, policy);

    let acme_headers = [("x-synapse-tenant", "acme")];
    let sid = mcp_initialize_session(&app, "github", &acme_headers).await;
    let rpc = tools_list(&app, "github", &acme_headers, &sid).await;
    assert_eq!(
        rpc["error"]["code"], -32004,
        "an RBAC allow must not rescue a server absent from the caller's scope: {rpc}"
    );
}

/// Task 9 fix round 1 (a): `call_tool_scoped`'s own deny-wins composition,
/// pinned directly rather than only inherited from the HTTP-boundary gate.
/// Uses a *partial* deny (one named tool, not `tools = ["*"]`): a universal
/// deny would make `allows_mcp_server` false and short-circuit at the
/// boundary gate (as in `rbac_denial_beats_a_tenants_own_registration`
/// above), before `call_tool_scoped`'s own RBAC check ever ran. A partial
/// deny leaves `allows_mcp_server` true (`rbac.rs`'s
/// `deny_overrides_allow_and_allows_mcp_server_handles_partial_vs_universal_deny`,
/// `rbac.rs:911-914`) while `allows_mcp_tool` is false for just that one
/// tool, so execution reaches past the boundary and trips the tool-level
/// gate inside `call_tool_scoped` itself.
#[tokio::test]
async fn a_tool_level_rbac_denial_beats_a_resolvable_registration_on_call_tool() {
    let upstream = spawn_upstream().await;
    let registry = Arc::new(McpRegistry::new());
    assert!(
        registry
            .register_scoped(visible(McpScope::tenant("acme"), "github", &upstream))
            .await
    );
    let policy = AccessPolicy::from_toml_str(
        r#"
        [[rules]]
        name = "allow-github-server"
        effect = "allow"
        mcp = [{ server = "github", tools = ["*"] }]

        [[rules]]
        name = "deny-delete-repo-tool"
        effect = "deny"
        mcp = [{ server = "github", tools = ["delete_repo"] }]
        "#,
    )
    .unwrap();
    let app = build_app_with_policy(registry, policy);

    let acme_headers = [("x-synapse-tenant", "acme")];
    let sid = mcp_initialize_session(&app, "github", &acme_headers).await;

    let denied = tools_call(
        &app,
        "github",
        &acme_headers,
        &sid,
        "delete_repo",
        &json!({}),
    )
    .await;
    // Assertion 1: this is what actually catches the gate at `:1545` being
    // wrongly widened from `allows_mcp_tool` to `allows_mcp_server`. A
    // *partial* deny leaves `allows_mcp_server("github")` true (the entire
    // lever this fix is built on -- `rbac.rs:911-914`), so a widened gate
    // would let `delete_repo` sail straight through RBAC and fail some
    // other way upstream instead. Verified locally by making that
    // substitution at the call site: the response becomes `-32601`
    // ("tools/call", from `EchoMcpServer`'s unimplemented `call_tool`), not
    // `-32003`, so this assertion is what fails, not assertion 2 below.
    assert_eq!(
        denied["error"]["code"], -32003,
        "a tool-level RBAC deny must win even though the registration resolves: {denied}"
    );

    // Assertion 2: a *different*, narrower mutation than the one above --
    // an `allows_mcp_tool` whose per-tool deny incorrectly poisons sibling
    // tools on the same server, denying "read_repo" too. `EchoMcpServer`
    // implements no `call_tool`, so a correctly-scoped allow still fails
    // some other way upstream once it clears RBAC and scope resolution --
    // assert only that the code is not `-32003`.
    //
    // Neither assertion is reachable by widening the *policy* itself
    // (`deny-delete-repo-tool`'s `tools` list) to `["*"]`: that also makes
    // `allows_mcp_server` false, which denies at the HTTP boundary gate
    // before a session even exists, so `mcp_initialize_session` above never
    // returns and this whole test body never runs -- verified locally.
    let allowed = tools_call(&app, "github", &acme_headers, &sid, "read_repo", &json!({})).await;
    assert_ne!(
        allowed["error"]["code"],
        json!(-32003),
        "a non-denied tool must not be blocked by the same-server tool-level deny: {allowed}"
    );
}

/// Task 9 fix round 1 (b): `list_tools_scoped`'s tool-level `retain` filter
/// (`allows_mcp_tool`) hides only the RBAC-denied tool from `tools/list`,
/// never a sibling tool on the same server. Same partial-deny policy as
/// `a_tool_level_rbac_denial_beats_a_resolvable_registration_on_call_tool`
/// above, observed here against [`TwoToolUpstream`] instead of the toolless
/// `EchoMcpServer`, since `retain` has nothing to remove against an empty
/// tool list.
#[tokio::test]
async fn a_tool_level_rbac_denial_hides_only_the_denied_tool_from_tools_list() {
    let upstream = spawn_two_tool_upstream().await;
    let registry = Arc::new(McpRegistry::new());
    assert!(
        registry
            .register_scoped(visible(McpScope::tenant("acme"), "github", &upstream))
            .await
    );
    let policy = AccessPolicy::from_toml_str(
        r#"
        [[rules]]
        name = "allow-github-server"
        effect = "allow"
        mcp = [{ server = "github", tools = ["*"] }]

        [[rules]]
        name = "deny-delete-repo-tool"
        effect = "deny"
        mcp = [{ server = "github", tools = ["delete_repo"] }]
        "#,
    )
    .unwrap();
    let app = build_app_with_policy(registry, policy);

    let acme_headers = [("x-synapse-tenant", "acme")];
    let sid = mcp_initialize_session(&app, "github", &acme_headers).await;
    let rpc = tools_list(&app, "github", &acme_headers, &sid).await;
    let names: Vec<&str> = rpc["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("expected a tools/list result: {rpc}"))
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"read_repo"),
        "a non-denied sibling tool must remain listed: {rpc}"
    );
    assert!(
        !names.contains(&"delete_repo"),
        "the RBAC-denied tool must be filtered out of tools/list: {rpc}"
    );
}

/// The catalog reports `read_only` per entry, so a caller can decide which
/// servers a read-only turn may dial without an own-row `GET` per name.
///
/// Three entries in one response, because one would not distinguish a
/// faithful mapping from a hardcoded value: a tenant row declared read-only,
/// a tenant row that is not, and a fleet seed — which is always `false`,
/// since no operator-facing surface can declare a declarative seed read-only
/// (see `synapse_mcp::registry`'s `fleet_registration`).
///
/// Nothing here asserts that the catalog *filters* on the flag, because it
/// does not and must not: Synapse cannot know whether the turn being served
/// is read-only. The catalog reports; the caller decides.
#[tokio::test]
async fn the_catalog_reports_read_only_per_server() {
    let upstream = spawn_upstream().await;
    let registry = Arc::new(McpRegistry::new());

    registry
        .register("fleet-wide".into(), upstream.clone(), None)
        .await;
    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("acme"),
                name: "reporting".to_string(),
                url: upstream.clone(),
                policy: None,
                read_only: true,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
    );
    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("acme"),
                name: "crm".to_string(),
                url: upstream.clone(),
                policy: None,
                read_only: false,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
    );

    let app = build_app(registry);
    let (status, body) = get_servers(&app, &[("x-synapse-tenant", "acme")]).await;
    assert_eq!(status, StatusCode::OK);

    let flags: HashMap<&str, bool> = body["servers"]
        .as_array()
        .expect("servers must be an array")
        .iter()
        .map(|s| {
            (
                s["name"].as_str().expect("every entry has a name"),
                s["read_only"]
                    .as_bool()
                    .unwrap_or_else(|| panic!("every entry must carry read_only: {body}")),
            )
        })
        .collect();

    assert_eq!(
        flags.get("reporting"),
        Some(&true),
        "a server the tenant declared read-only must say so: {body}"
    );
    assert_eq!(
        flags.get("crm"),
        Some(&false),
        "one it did not must not: {body}"
    );
    assert_eq!(
        flags.get("fleet-wide"),
        Some(&false),
        "a fleet seed is always false — there is no operator surface that can declare one \
         read-only: {body}"
    );
}
