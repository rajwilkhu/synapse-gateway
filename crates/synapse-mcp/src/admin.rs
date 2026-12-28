//! Admin surface: register/deregister upstream MCP servers in the
//! `McpRegistry`. Mirrors `synapse_proxy::admin`'s `bind`/`unbind` shape.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;

use crate::registry::{
    is_valid_server_name, validate_outbound_headers, validate_upstream_url, McpRegistration,
    McpRegistry, RedactedHeaders,
};

#[derive(Clone, Deserialize)]
pub struct RegisterServerRequest {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
    #[serde(default, deserialize_with = "crate::registry::deserialize_policy")]
    pub policy: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

impl std::fmt::Debug for RegisterServerRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisterServerRequest")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("ttl_seconds", &self.ttl_seconds)
            .field("policy", &self.policy)
            .field("headers", &RedactedHeaders(&self.headers))
            .finish()
    }
}

pub fn mcp_admin_router(registry: Arc<McpRegistry>) -> Router {
    Router::new()
        .route("/internal/mcp/servers", post(register_server))
        .route(
            "/internal/mcp/servers/{name}",
            axum::routing::delete(deregister_server),
        )
        .with_state(registry)
}

async fn register_server(
    State(registry): State<Arc<McpRegistry>>,
    Json(req): Json<RegisterServerRequest>,
) -> StatusCode {
    if !is_valid_server_name(&req.name) {
        return StatusCode::BAD_REQUEST;
    }
    let Ok(url) = validate_upstream_url(&req.url) else {
        return StatusCode::BAD_REQUEST;
    };
    if validate_outbound_headers(&req.headers).is_err() {
        return StatusCode::BAD_REQUEST;
    }
    if !registry
        .register_with_options(McpRegistration {
            name: req.name,
            url,
            ttl: req.ttl_seconds.map(Duration::from_secs),
            policy: req.policy,
            headers: req.headers,
        })
        .await
    {
        return StatusCode::BAD_REQUEST;
    }
    StatusCode::NO_CONTENT
}

async fn deregister_server(
    State(registry): State<Arc<McpRegistry>>,
    Path(name): Path<String>,
) -> StatusCode {
    registry.deregister(&name).await;
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[tokio::test]
    async fn register_then_deregister_updates_registry() {
        let registry = Arc::new(McpRegistry::new());
        let app = mcp_admin_router(registry.clone());

        let body = serde_json::json!({ "name": "x", "url": "http://x.local", "ttl_seconds": 3600 })
            .to_string();
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/internal/mcp/servers")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let _ = resp.into_body().collect().await;
        assert_eq!(registry.resolve("x"), Some("http://x.local".to_string()));

        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("DELETE")
                    .uri("/internal/mcp/servers/x")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let _ = resp.into_body().collect().await;
        assert_eq!(registry.resolve("x"), None);
    }

    #[tokio::test]
    async fn register_stores_normalized_policy_and_headers() {
        let registry = Arc::new(McpRegistry::new());
        let app = mcp_admin_router(registry.clone());

        let body = serde_json::json!({
            "name": "github",
            "url": "https://mcp.github.internal/mcp",
            "ttl_seconds": 600,
            "policy": "  strict-tools  ",
            "headers": {
                "Authorization": "Bearer secret-gh-token"
            }
        })
        .to_string();

        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/internal/mcp/servers")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let _ = resp.into_body().collect().await;

        let entry = registry.get("github").expect("registered entry");
        assert_eq!(entry.url, "https://mcp.github.internal/mcp");
        assert_eq!(entry.policy.as_deref(), Some("strict-tools"));
        assert_eq!(
            entry.headers.get("Authorization").map(String::as_str),
            Some("Bearer secret-gh-token")
        );
    }

    #[tokio::test]
    async fn register_rejects_invalid_name_url_or_headers_with_400() {
        let registry = Arc::new(McpRegistry::new());
        let app = mcp_admin_router(registry.clone());

        let cases = [
            serde_json::json!({
                "name": "../bad",
                "url": "https://mcp.github.internal/mcp"
            }),
            serde_json::json!({
                "name": "github",
                "url": "ftp://mcp.github.internal/mcp"
            }),
            serde_json::json!({
                "name": "github",
                "url": "http://user:pass@mcp.github.internal/mcp"
            }),
            serde_json::json!({
                "name": "github",
                "url": "https://mcp.github.internal/mcp",
                "headers": { "bad header": "value" }
            }),
            serde_json::json!({
                "name": "github",
                "url": "https://mcp.github.internal/mcp",
                "headers": { "Authorization": "Bearer bad\r\ninjected: 1" }
            }),
        ];

        for payload in cases {
            let resp = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/internal/mcp/servers")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for payload {payload}"
            );
            let _ = resp.into_body().collect().await;
        }
        assert!(registry.list().is_empty());
    }

    #[tokio::test]
    async fn register_handles_u64_max_ttl_seconds_without_panicking() {
        let registry = Arc::new(McpRegistry::new());
        let app = mcp_admin_router(registry.clone());

        let body = serde_json::json!({
            "name": "immortal",
            "url": "https://mcp.github.internal/mcp",
            "ttl_seconds": u64::MAX
        })
        .to_string();

        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/internal/mcp/servers")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let _ = resp.into_body().collect().await;
        assert_eq!(
            registry.resolve("immortal").as_deref(),
            Some("https://mcp.github.internal/mcp")
        );
    }
}
