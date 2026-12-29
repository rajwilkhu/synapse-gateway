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

use synapse_registration_store::McpScope;

use crate::registry::{
    DeregisterOutcome, McpRegistration, McpRegistry, RedactedHeaders, RegisterOutcome,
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

/// `POST /internal/mcp/servers` — register (or hot-swap) a **fleet-scoped**
/// upstream.
///
/// Maps [`RegisterOutcome`] rather than `register_with_options`' `bool`, for
/// the reason that type's own doc gives: before this crate grew a durable
/// store, `register_with_options` was synchronous, had no I/O, and returned
/// `false` only for the three validation failures — so mapping `false` to
/// `400 Bad Request` was correct. Making it store-backed gave `false` a
/// second meaning, and a store outage then reported itself to the operator
/// as a malformed request, sending them to debug a payload that was fine.
/// That is a misattribution this branch introduced, not an inherited quirk.
///
/// `400` is therefore kept for exactly the three genuine validation failures
/// and `503` reports the outage, matching this route's own `DELETE` and the
/// tenant-facing `POST /mcp/servers`. `register_with_options`' signature is
/// untouched: it is published API.
///
/// The handler's own up-front `is_valid_server_name` / `validate_upstream_url`
/// / `validate_outbound_headers` calls are **gone**, and that is part of the
/// fix rather than incidental tidying. They ran immediately before
/// `register_scoped`, which checks the identical three things with the
/// identical functions, so `RegisterOutcome::Invalid` was unreachable from
/// here and the `400` came from the duplicate. That is precisely the
/// arrangement that produced the bug: the status was decided by a check
/// standing *beside* the registration rather than by the registration's own
/// answer, so when the registration grew a second failure mode the mapping
/// above it could not see it. Validation still precedes all store I/O —
/// `register_scoped` validates before it writes through — so nothing reaches
/// a backend that would not have before.
async fn register_server(
    State(registry): State<Arc<McpRegistry>>,
    Json(req): Json<RegisterServerRequest>,
) -> StatusCode {
    match registry
        .register_with_options_detailed(McpRegistration {
            name: req.name,
            // Passed through unnormalized: `register_scoped` runs
            // `validate_upstream_url` itself and stores *its* canonical
            // output, so normalizing here too would be a second place for
            // the two to drift.
            url: req.url,
            ttl: req.ttl_seconds.map(Duration::from_secs),
            policy: req.policy,
            headers: req.headers,
        })
        .await
    {
        RegisterOutcome::Registered => StatusCode::NO_CONTENT,
        RegisterOutcome::Invalid => StatusCode::BAD_REQUEST,
        RegisterOutcome::StoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// `DELETE /internal/mcp/servers/{name}` — tombstone the **fleet-scoped**
/// row for `name`.
///
/// Calls [`McpRegistry::deregister_scoped`] at [`McpScope::fleet`] directly
/// rather than the equivalent [`McpRegistry::deregister`] convenience
/// wrapper, for one reason only: `deregister` discards the
/// [`DeregisterOutcome`], and this route needs it. When a durable
/// `RegistrationStore` is attached and its tombstone write fails,
/// `deregister_scoped` leaves memory untouched (write-through, not
/// write-behind) and reports [`DeregisterOutcome::StoreUnavailable`] — the
/// row is still registered and still routing traffic. Answering `204` there,
/// as this handler did before, told an operator the server was gone while it
/// demonstrably was not; the tenant-facing `DELETE /mcp/servers/{name}` has
/// always reported that case as `503`, and the two verbs must not disagree
/// about one failure. `deregister`'s own signature is deliberately left
/// alone: it is public API that predates the store and external consumers
/// depend on it.
///
/// [`DeregisterOutcome::NotRegistered`] keeps answering `204`, which is what
/// this route has always returned for a name nobody registered. That is
/// unchanged on purpose — whether an unknown name *should* be a `404` here
/// is a separate, pre-existing question, and conflating it with the outage
/// fix would make a store outage indistinguishable from the status change.
async fn deregister_server(
    State(registry): State<Arc<McpRegistry>>,
    Path(name): Path<String>,
) -> StatusCode {
    match registry.deregister_scoped(&McpScope::fleet(), &name).await {
        DeregisterOutcome::Tombstoned | DeregisterOutcome::NotRegistered => StatusCode::NO_CONTENT,
        DeregisterOutcome::StoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
    }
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
