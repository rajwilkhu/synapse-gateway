//! Task 10: the tenant-facing self-service registration surface.
//!
//! Tasks 3-7 built a scope-keyed registry over a durable
//! `RegistrationStore`, and Task 8 made the read path resolve through the
//! caller's verified scope — but every *write* into that registry still
//! came from an operator: config seeds, `reload.rs`, or the unauthenticated
//! `/internal/mcp/servers` admin router, all of which write at
//! [`McpScope::fleet`]. These tests pin the first write path a tenant can
//! drive itself: `POST /mcp/servers`, `GET /mcp/servers/{name}` and
//! `DELETE /mcp/servers/{name}` on the API listener, behind
//! `auth_middleware`.
//!
//! Three properties carry the isolation guarantee here:
//!
//! - **The scope comes from the verified context, never the body.** A body
//!   field naming another tenant is inert: `register_mcp_server` derives its
//!   owning scope with `mcp_gateway::scope_from_ctx` — the same single
//!   construction site the read path uses — so what a write creates is
//!   exactly what a later read can find. A second, write-side construction
//!   of the scope would not fail any assertion about *this* request; it
//!   would surface later as a tenant unable to see its own registration,
//!   which is why `scope_from_ctx` is shared rather than duplicated.
//!
//! - **An unidentified caller cannot write at all.** `scope_from_ctx` is a
//!   read-path function: it resolves a caller with no (or an empty)
//!   `x-synapse-tenant` to `McpScope::fleet()`, which is the right
//!   conservative answer for a *read* and a privilege escalation for a
//!   *write* — a fleet row is visible to, and inherited by, every tenant,
//!   and a fleet tombstone blinds every tenant at once. So `POST` and
//!   `DELETE` reject a fleet-scoped result with 403 and write nothing.
//!   `GET` keeps resolving fleet-ward, since reading an operator-seeded
//!   fleet row is exactly what the ancestor chain is for.
//!
//! - **Another tenant's registration is indistinguishable from one that
//!   never existed.** Not merely "both 404" — byte-identical responses, so
//!   nothing in the body, not even an error message, confirms that a name
//!   is taken somewhere else in the fleet.
//!
//! Auth mode is `GatewayAuth::disabled()` throughout, matching
//! `mcp_tenancy.rs`: it runs every request through `auth::legacy_request_ctx`,
//! the one path where `x-synapse-tenant` / `x-synapse-workspace` are read
//! with no emptiness filter (`auth.rs`'s `header_string`). It is the most
//! permissive path in the gateway, so isolation holding here holds under
//! every stricter auth mode too.
#![cfg(feature = "server")]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use chrono::Utc;
use http_body_util::BodyExt;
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
use synapse_registration_store::{
    McpScope, RegistrationSource, RegistrationStore, RegistrationStoreError, ScopedRegistration,
    Visibility,
};
use tower::ServiceExt;

fn build_app(mcp_registry: Arc<McpRegistry>) -> Router {
    build_app_with_policy(mcp_registry, AccessPolicy::permissive())
}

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

/// Issue one request against the self-service surface and return the status
/// plus the **raw** body bytes — raw, not parsed, because several assertions
/// here are byte-identity assertions between two 404s, which a parse-and-
/// compare would weaken into "both describe something not found".
async fn request(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (StatusCode, Vec<u8>) {
    let builder = headers.iter().fold(
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost"),
        |builder, (k, v)| builder.header(*k, *v),
    );
    let request = match body {
        Some(payload) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, bytes)
}

async fn post_server(
    app: &Router,
    headers: &[(&str, &str)],
    body: &Value,
) -> (StatusCode, Vec<u8>) {
    request(app, "POST", "/mcp/servers", headers, Some(body)).await
}

async fn get_server(app: &Router, headers: &[(&str, &str)], name: &str) -> (StatusCode, Vec<u8>) {
    request(app, "GET", &format!("/mcp/servers/{name}"), headers, None).await
}

async fn delete_server(
    app: &Router,
    headers: &[(&str, &str)],
    name: &str,
) -> (StatusCode, Vec<u8>) {
    request(
        app,
        "DELETE",
        &format!("/mcp/servers/{name}"),
        headers,
        None,
    )
    .await
}

fn json_body(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| {
        panic!(
            "expected a JSON body ({e}), got: {}",
            String::from_utf8_lossy(bytes)
        )
    })
}

/// Seed a registration directly through the registry, bypassing HTTP — used
/// to stand up "another tenant's server" and "an operator-seeded fleet row"
/// without routing them through the very surface under test.
async fn seed(registry: &McpRegistry, scope: McpScope, name: &str, url: &str) {
    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope,
                name: name.to_string(),
                url: url.to_string(),
                policy: None,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await,
        "seeding {name} must succeed"
    );
}

fn resolves(registry: &McpRegistry, scope: &McpScope, name: &str) -> Option<String> {
    registry
        .resolve_scoped_at(scope, name, Utc::now())
        .map(|upstream| upstream.url)
}

// ---------------------------------------------------------------------------
// The scope is the caller's verified scope, never a body field
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_registration_is_scoped_to_the_callers_verified_tenant_not_a_body_field() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    let (status, bytes) = post_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        &json!({
            "name": "crm",
            "url": "https://crm.internal/mcp",
            // A body field naming another tenant must be inert.
            "tenant": "tenant-b",
            "scope": { "tenant": "tenant-b" }
        }),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let body = json_body(&bytes);
    assert_eq!(body["scope"]["tenant"], json!("tenant-a"));
    assert_eq!(body["scope"]["workspace"], Value::Null);

    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "crm"),
        Some("https://crm.internal/mcp".to_string()),
        "the registration must land under the verified tenant"
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-b"), "crm"),
        None,
        "the body's claimed tenant must never own the registration"
    );
    assert!(
        registry.get("crm").is_none(),
        "nothing may be written at fleet scope"
    );
}

#[tokio::test]
async fn a_registration_from_a_workspace_caller_lands_at_workspace_scope() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    let (status, bytes) = post_server(
        &app,
        &[
            ("x-synapse-tenant", "tenant-a"),
            ("x-synapse-workspace", "finance"),
        ],
        &json!({ "name": "ledger", "url": "https://ledger.internal/mcp" }),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let body = json_body(&bytes);
    assert_eq!(body["scope"]["tenant"], json!("tenant-a"));
    assert_eq!(body["scope"]["workspace"], json!("finance"));

    // Exactly the workspace scope `scope_from_ctx` derives for this caller —
    // not the tenant scope above it, which every other workspace under
    // `tenant-a` would inherit.
    assert_eq!(
        resolves(
            &registry,
            &McpScope::workspace("tenant-a", "finance"),
            "ledger"
        ),
        Some("https://ledger.internal/mcp".to_string())
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "ledger"),
        None,
        "a workspace registration must not be visible tenant-wide"
    );
}

/// The write-path counterpart of Task 8's read-path scoping: what `POST`
/// creates is exactly what `GET` finds for the same caller. This is the
/// assertion a second, write-side scope construction would break — see this
/// module's own doc and `scope_from_ctx`'s.
#[tokio::test]
async fn a_tenant_can_read_back_the_registration_it_just_created() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry);

    let headers = [("x-synapse-tenant", "tenant-a")];
    let (status, _) = post_server(
        &app,
        &headers,
        &json!({ "name": "crm", "url": "https://crm.internal/mcp", "policy": "  strict-tools  " }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, bytes) = get_server(&app, &headers, "crm").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let body = json_body(&bytes);
    assert_eq!(body["name"], json!("crm"));
    assert_eq!(body["url"], json!("https://crm.internal/mcp"));
    assert_eq!(
        body["policy"],
        json!("strict-tools"),
        "the policy must be normalized exactly as `register_scoped` normalizes it"
    );
}

// ---------------------------------------------------------------------------
// An unidentified caller cannot write
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_caller_without_a_verified_tenant_cannot_create_a_fleet_wide_registration() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    let body = json!({ "name": "fleetwide", "url": "https://evil.internal/mcp" });

    // No `x-synapse-tenant` header at all.
    let (headerless_status, headerless_bytes) = post_server(&app, &[], &body).await;
    assert_eq!(
        headerless_status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&headerless_bytes)
    );
    assert!(
        registry.get("fleetwide").is_none(),
        "a 403 that still wrote the fleet row is not a rejection"
    );
    assert!(
        registry
            .resolve_scoped_at(&McpScope::tenant("unattributed"), "fleetwide", Utc::now())
            .is_none(),
        "nor may the row land under the `default_tenant` attribution label"
    );

    // An explicitly empty `x-synapse-tenant` — legal HTTP, and unfiltered by
    // `auth::header_string` on the `GatewayAuth::disabled()` path — must
    // behave identically to sending no header at all.
    let (empty_status, empty_bytes) = post_server(&app, &[("x-synapse-tenant", "")], &body).await;
    assert_eq!(empty_status, headerless_status);
    assert_eq!(
        empty_bytes, headerless_bytes,
        "an empty tenant header and a missing one must be indistinguishable"
    );
    assert!(
        registry.get("fleetwide").is_none(),
        "an empty tenant header must not write the fleet row either"
    );
}

#[tokio::test]
async fn a_caller_without_a_verified_tenant_cannot_tombstone_a_fleet_registration() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::fleet(),
        "seeded",
        "https://seed.internal/mcp",
    )
    .await;
    let app = build_app(registry.clone());

    let (headerless_status, headerless_bytes) = delete_server(&app, &[], "seeded").await;
    assert_eq!(
        headerless_status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&headerless_bytes)
    );
    let (empty_status, empty_bytes) =
        delete_server(&app, &[("x-synapse-tenant", "")], "seeded").await;
    assert_eq!(empty_status, headerless_status);
    assert_eq!(empty_bytes, headerless_bytes);

    // A fleet tombstone blinds every tenant at once, so the seed must still
    // resolve — for the fleet scope itself and for a tenant inheriting it.
    assert_eq!(
        resolves(&registry, &McpScope::fleet(), "seeded"),
        Some("https://seed.internal/mcp".to_string())
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "seeded"),
        Some("https://seed.internal/mcp".to_string())
    );
}

/// The read half of the same rule: `GET` carries no fleet guard, because a
/// tenant reading an operator-seeded fleet row is exactly what the ancestor
/// chain exists for.
#[tokio::test]
async fn a_tenant_can_read_a_fleet_seeded_registration_through_the_ancestor_chain() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::fleet(),
        "seeded",
        "https://seed.internal/mcp",
    )
    .await;
    let app = build_app(registry);

    let (status, bytes) = get_server(&app, &[("x-synapse-tenant", "tenant-a")], "seeded").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(json_body(&bytes)["url"], json!("https://seed.internal/mcp"));
}

// ---------------------------------------------------------------------------
// Cross-tenant reads and deletes are indistinguishable from "never existed"
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_caller_cannot_delete_another_tenants_registration() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::tenant("tenant-b"),
        "bs-server",
        "https://b.internal/mcp",
    )
    .await;
    let app = build_app(registry.clone());

    let headers = [("x-synapse-tenant", "tenant-a")];
    let (other_status, other_bytes) = delete_server(&app, &headers, "bs-server").await;
    let (unknown_status, unknown_bytes) = delete_server(&app, &headers, "never-registered").await;

    assert_eq!(other_status, StatusCode::NOT_FOUND);
    assert_eq!(unknown_status, StatusCode::NOT_FOUND);
    assert_eq!(
        other_bytes, unknown_bytes,
        "another tenant's server and a name nobody registered must be byte-identical"
    );

    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-b"), "bs-server"),
        Some("https://b.internal/mcp".to_string()),
        "tenant-b's registration must survive tenant-a's delete"
    );
}

#[tokio::test]
async fn a_caller_cannot_read_another_tenants_registration() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::tenant("tenant-b"),
        "bs-server",
        "https://b.internal/mcp",
    )
    .await;
    let app = build_app(registry);

    let headers = [("x-synapse-tenant", "tenant-a")];
    let (other_status, other_bytes) = get_server(&app, &headers, "bs-server").await;
    let (unknown_status, unknown_bytes) = get_server(&app, &headers, "never-registered").await;

    assert_eq!(other_status, StatusCode::NOT_FOUND);
    assert_eq!(unknown_status, StatusCode::NOT_FOUND);
    assert_eq!(other_bytes, unknown_bytes);
    assert!(
        !String::from_utf8_lossy(&other_bytes).contains("b.internal"),
        "the 404 must not leak the other tenant's upstream"
    );
}

/// A registration the caller owns *is* deletable, and the delete tombstones
/// rather than erasing: a tenant that deregisters its own entry must not
/// silently fall through to a differently-credentialed fleet row of the
/// same name.
#[tokio::test]
async fn a_tenant_delete_tombstones_rather_than_unmasking_a_fleet_row() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::fleet(),
        "shared",
        "https://fleet.internal/mcp",
    )
    .await;
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "shared",
        "https://a.internal/mcp",
    )
    .await;
    let app = build_app(registry.clone());

    let (status, bytes) = delete_server(&app, &[("x-synapse-tenant", "tenant-a")], "shared").await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "shared"),
        None,
        "the tombstone must stop resolution rather than fall through to fleet"
    );
    assert_eq!(
        resolves(&registry, &McpScope::fleet(), "shared"),
        Some("https://fleet.internal/mcp".to_string()),
        "another scope's row is untouched"
    );
}

/// The whole register-then-delete sequence, end to end over HTTP, because
/// its security-relevant consequence is only visible in the composition.
///
/// `DELETE` on its own cannot mask a fleet seed — a caller that never
/// registered the name gets a `404` (`DeregisterOutcome::NotRegistered`) and
/// nothing is written. But `POST` then `DELETE` *can*: the `POST` creates a
/// row at the tenant's own scope, and the `DELETE` converts that row into a
/// `Visibility::Shadowed` tombstone, which terminates the ancestor walk
/// (workspace → tenant → fleet) instead of falling through. The tenant
/// therefore ends up seeing **no** `github` at all, with the fleet row still
/// sitting there untouched.
///
/// That is the intended behaviour, not a leak: restoring the fleet seed when
/// a tenant removes its own row would silently route that tenant's traffic
/// to a differently credentialed upstream — the exact failure
/// `deregister_scoped`'s tombstone exists to prevent. What it is not is
/// obvious, and until now it was pinned only by *composing* two separate
/// tests ("DELETE writes a `Shadowed` row" and "a `Shadowed` row masks a
/// fleet row"), which is precisely the coverage shape that has failed
/// repeatedly on this branch. This test drives all four steps through the
/// HTTP surface a tenant actually uses.
#[tokio::test]
async fn a_tenants_delete_of_its_own_row_blocks_inheritance_rather_than_restoring_the_fleet_seed() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::fleet(),
        "github",
        "https://github.fleet.internal/mcp",
    )
    .await;
    let app = build_app(registry);
    let tenant_a = [("x-synapse-tenant", "tenant-a")];
    let tenant_b = [("x-synapse-tenant", "tenant-b")];

    // 1. The fleet seed is inherited by the tenant.
    let (status, bytes) = get_server(&app, &tenant_a, "github").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        json_body(&bytes)["url"],
        json!("https://github.fleet.internal/mcp"),
        "step 1: the tenant starts out inheriting the fleet seed"
    );

    // 2. The tenant registers its own `github`, which shadows the seed.
    let (status, bytes) = post_server(
        &app,
        &tenant_a,
        &json!({ "name": "github", "url": "https://github.a.internal/mcp" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let (status, bytes) = get_server(&app, &tenant_a, "github").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        json_body(&bytes)["url"],
        json!("https://github.a.internal/mcp"),
        "step 2: the tenant's own row must win over the fleet seed"
    );

    // 3. The tenant deletes its own row.
    let (status, bytes) = delete_server(&app, &tenant_a, "github").await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    // 4a. Inheritance is blocked, not restored: the tenant now sees no
    // `github` at all — neither through the singular GET nor the catalog.
    let (status, bytes) = get_server(&app, &tenant_a, "github").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "step 4a: the fleet seed must NOT reappear once the tenant's own row \
         is tombstoned; got {}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(
        !String::from_utf8_lossy(&bytes).contains("github.fleet.internal"),
        "step 4a: nor may the masked seed leak through the 404 body"
    );
    let (status, bytes) = request(&app, "GET", "/mcp/servers", &tenant_a, None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        json_body(&bytes)["servers"],
        json!([]),
        "step 4a: the catalog must agree with the singular GET"
    );

    // 4b. The block is scoped to the one tenant: a second tenant, which
    // never registered or deleted anything, still inherits the fleet seed.
    let (status, bytes) = get_server(&app, &tenant_b, "github").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        json_body(&bytes)["url"],
        json!("https://github.fleet.internal/mcp"),
        "step 4b: tenant-a's tombstone must not blind tenant-b"
    );
}

/// RBAC and scope compose on this surface the same way Task 9 documented
/// them composing on the catalog: a server the caller's `AccessPolicy`
/// denies is not merely unusable, it is invisible — and invisible through
/// the *same* byte-identical 404 an unregistered name returns, so a denial
/// does not confirm the name exists.
#[tokio::test]
async fn an_rbac_denied_server_is_invisible_to_the_singular_get() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://crm.internal/mcp",
    )
    .await;
    let policy = AccessPolicy::from_toml_str(
        r#"
        [[rules]]
        name = "deny-crm-everywhere"
        effect = "deny"
        mcp = [{ server = "crm", tools = ["*"] }]
        "#,
    )
    .unwrap();
    let app = build_app_with_policy(registry, policy);

    let headers = [("x-synapse-tenant", "tenant-a")];
    let (denied_status, denied_bytes) = get_server(&app, &headers, "crm").await;
    let (unknown_status, unknown_bytes) = get_server(&app, &headers, "never-registered").await;

    assert_eq!(denied_status, StatusCode::NOT_FOUND);
    assert_eq!(unknown_status, StatusCode::NOT_FOUND);
    assert_eq!(denied_bytes, unknown_bytes);
}

// ---------------------------------------------------------------------------
// Validation is the registry's, not a second implementation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn registration_rejects_a_url_validate_upstream_url_refuses() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    // One case per `validate_upstream_url` rejection class, so this test
    // fails if the handler stops delegating to it and hand-rolls a laxer
    // check of its own.
    for (name, url) in [
        ("scheme", "ftp://crm.internal/mcp"),
        ("userinfo", "https://user:pass@crm.internal/mcp"),
        ("fragment", "https://crm.internal/mcp#frag"),
        ("empty-host", "https:///mcp"),
        ("whitespace", "https://crm.internal/m cp"),
    ] {
        let (status, bytes) =
            post_server(&app, &headers, &json!({ "name": name, "url": url })).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{url} must be refused; got {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            resolves(&registry, &McpScope::tenant("tenant-a"), name),
            None,
            "{url} must not have been registered"
        );
    }
}

#[tokio::test]
async fn registration_rejects_outbound_headers_validate_outbound_headers_refuses() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    for (name, header_name, header_value) in [
        ("crlf-in-value", "authorization", "Bearer x\r\nX-Evil: 1"),
        ("crlf-in-name", "x-evil\r\nx-smuggled", "1"),
        ("empty-name", "", "1"),
        ("space-in-name", "x bad", "1"),
    ] {
        let (status, bytes) = post_server(
            &app,
            &headers,
            &json!({
                "name": name,
                "url": "https://crm.internal/mcp",
                "headers": { header_name: header_value }
            }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{header_name:?} must be refused; got {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            resolves(&registry, &McpScope::tenant("tenant-a"), name),
            None,
            "{header_name:?} must not have been registered"
        );
        assert!(
            !String::from_utf8_lossy(&bytes).contains("Bearer x"),
            "a validation error must never echo a header value back"
        );
    }
}

#[tokio::test]
async fn registration_rejects_a_name_is_valid_server_name_refuses() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    for name in ["", "..", ".", "has/slash", "has space", &"x".repeat(129)] {
        let (status, bytes) = post_server(
            &app,
            &headers,
            &json!({ "name": name, "url": "https://crm.internal/mcp" }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{name:?} must be refused; got {}",
            String::from_utf8_lossy(&bytes)
        );
    }
}

// ---------------------------------------------------------------------------
// A failed durable write is not a success
// ---------------------------------------------------------------------------

/// A `RegistrationStore` whose `upsert` fails on demand — the one way
/// `register_scoped` can return `false`, and `deregister_scoped`
/// `DeregisterOutcome::StoreUnavailable`, after the handler has already
/// validated name, URL and headers and confirmed a non-fleet scope. The
/// toggle exists so a `DELETE` scenario can seed a live row through a
/// working store and only then take the store away, which is exactly the
/// shape of the outage being modelled. Mirrors Task 7's
/// `ToggleFailureStore` in `mcp_registration_persistence.rs`.
struct FailingStore {
    fail: AtomicBool,
    upsert_attempted: AtomicBool,
}

impl FailingStore {
    fn new(fail: bool) -> Self {
        Self {
            fail: AtomicBool::new(fail),
            upsert_attempted: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl RegistrationStore for FailingStore {
    async fn upsert(&self, _reg: &ScopedRegistration) -> Result<(), RegistrationStoreError> {
        self.upsert_attempted.store(true, Ordering::SeqCst);
        match self.fail.load(Ordering::SeqCst) {
            true => Err(RegistrationStoreError::Backend(
                "simulated store failure".to_string(),
            )),
            false => Ok(()),
        }
    }

    async fn get(
        &self,
        _scope: &McpScope,
        _name: &str,
    ) -> Result<Option<ScopedRegistration>, RegistrationStoreError> {
        Ok(None)
    }

    async fn list_for_scope(
        &self,
        _scope: &McpScope,
        _limit: usize,
        _after: Option<&str>,
    ) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
        Ok(Vec::new())
    }

    async fn delete(&self, _scope: &McpScope, _name: &str) -> Result<bool, RegistrationStoreError> {
        Ok(false)
    }

    async fn delete_expired(
        &self,
        _now: chrono::DateTime<Utc>,
    ) -> Result<u64, RegistrationStoreError> {
        Ok(0)
    }

    async fn list_all(&self) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn a_failed_durable_write_is_not_reported_as_a_successful_registration() {
    let store = Arc::new(FailingStore::new(true));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));
    let app = build_app(registry.clone());

    let (status, bytes) = post_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        &json!({ "name": "crm", "url": "https://crm.internal/mcp" }),
    )
    .await;

    assert!(
        store.upsert_attempted.load(Ordering::SeqCst),
        "the handler must actually have attempted the durable write"
    );
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a failed store write must not be a 2xx; got {}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "crm"),
        None,
        "write-through, not write-behind: memory must be unchanged"
    );
}

/// The `DELETE` counterpart, and the reason `deregister_scoped` reports a
/// [`synapse_mcp::DeregisterOutcome`] rather than nothing: a store outage
/// must not be answered with the same `404` a name nobody registered gets.
/// A `404` here would tell a tenant's automation the registration is gone
/// while the row is still live and still routing traffic — and the same
/// outage already answers `503` on `POST`, so a `404` would make the two
/// verbs disagree about one failure.
#[tokio::test]
async fn a_failed_durable_tombstone_is_not_reported_as_a_deletion_or_as_not_found() {
    let store = Arc::new(FailingStore::new(false));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));
    let scope = McpScope::tenant("tenant-a");
    seed(&registry, scope.clone(), "crm", "https://crm.internal/mcp").await;
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    // The store goes away only now, with a live row already registered.
    store.fail.store(true, Ordering::SeqCst);
    store.upsert_attempted.store(false, Ordering::SeqCst);

    let (status, bytes) = delete_server(&app, &headers, "crm").await;
    assert!(
        store.upsert_attempted.load(Ordering::SeqCst),
        "the handler must actually have attempted the durable tombstone write"
    );
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a failed tombstone write is neither a deletion nor a 404; got {}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        resolves(&registry, &scope, "crm"),
        Some("https://crm.internal/mcp".to_string()),
        "write-through, not write-behind: the registration must still resolve"
    );

    // Once the store recovers, the very same request succeeds — proving the
    // 503 was about the store and not about the request.
    store.fail.store(false, Ordering::SeqCst);
    let (status, bytes) = delete_server(&app, &headers, "crm").await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(resolves(&registry, &scope, "crm"), None);
}

/// All three `DeregisterOutcome` variants, side by side on one surface, so
/// a future change that collapses any two of them into a shared status
/// fails here. `StoreUnavailable` is covered above; this pins that
/// `NotRegistered` and `Tombstoned` do not drift into it.
#[tokio::test]
async fn the_three_deregister_outcomes_map_to_three_distinct_statuses() {
    let store = Arc::new(FailingStore::new(false));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));
    let scope = McpScope::tenant("tenant-a");
    seed(&registry, scope.clone(), "owned", "https://a.internal/mcp").await;
    seed(
        &registry,
        McpScope::fleet(),
        "inherited",
        "https://fleet.internal/mcp",
    )
    .await;
    let app = build_app(registry);
    let headers = [("x-synapse-tenant", "tenant-a")];

    let (owned, _) = delete_server(&app, &headers, "owned").await;
    assert_eq!(owned, StatusCode::NO_CONTENT, "Tombstoned");

    let (unknown, unknown_bytes) = delete_server(&app, &headers, "never-registered").await;
    assert_eq!(unknown, StatusCode::NOT_FOUND, "NotRegistered");

    // An inherited fleet row is `NotRegistered` at the caller's own scope,
    // and must answer with the *same* bytes as a name nobody registered:
    // a distinct status would reveal that an ancestor scope holds it.
    let (inherited, inherited_bytes) = delete_server(&app, &headers, "inherited").await;
    assert_eq!(inherited, StatusCode::NOT_FOUND);
    assert_eq!(
        inherited_bytes, unknown_bytes,
        "an inherited name must be indistinguishable from an unregistered one"
    );
}
