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
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::ServerHandler;
use serde_json::{json, Value};
use synapse::auth::GatewayAuth;
use synapse::gateway::Gateway;
use synapse::ledger::{InMemoryLedger, LedgerHandle, LedgerStore};
use synapse::pricing::PricingTable;
use synapse::providers::Catalog;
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

fn build_app(mcp_registry: Arc<McpRegistry>) -> Router {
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
    let mut builder = Request::builder()
        .method("GET")
        .uri("/mcp/servers")
        .header(header::HOST, "localhost");
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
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
        for block in raw.split("\n\n") {
            let joined: String = block
                .lines()
                .map(|l| l.trim_end_matches('\r'))
                .filter_map(|l| l.strip_prefix("data:"))
                .map(|l| l.strip_prefix(' ').unwrap_or(l))
                .collect::<Vec<_>>()
                .join("\n");
            if joined.trim().is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(&joined) {
                if val.get("result").is_some() || val.get("error").is_some() {
                    return val;
                }
            }
        }
        panic!("no JSON-RPC response found in MCP SSE stream: {raw}");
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
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/mcp/{server}"))
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream");
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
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

fn visible(scope: McpScope, name: &str, url: &str) -> ScopedRegistration {
    ScopedRegistration {
        scope,
        name: name.to_string(),
        url: url.to_string(),
        policy: None,
        headers: HashMap::new(),
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: None,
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
}
