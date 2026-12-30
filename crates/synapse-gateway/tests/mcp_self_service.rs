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
//! - **A caller sees its own tenant's rows in detail, and only the
//!   existence of an operator's.** `GET` resolves fleet-ward, but a row
//!   owned outside the caller's tenant comes back as its name plus
//!   `inherited: true` — no `url`, `policy` or `source`, since those
//!   describe a registration the operator made and an upstream hostname in
//!   particular is operator-private. The catalog on this same surface has
//!   always taken that position (every entry rewritten to
//!   `{gateway}/mcp/{name}`, no upstream URL at all), and two shapes on one
//!   API must not disagree about whether upstreams are tenant-visible. The
//!   boundary is the *tenant* and not the caller's exact scope because
//!   `x-synapse-workspace` is never verified in any auth mode, so a
//!   workspace-exact boundary would be bypassed by dropping the header.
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
use synapse::config::{AuthMode, IdentitySettings};
use synapse::gateway::Gateway;
use synapse::ledger::{InMemoryLedger, LedgerHandle, LedgerStore};
use synapse::pricing::PricingTable;
use synapse::providers::Catalog;
use synapse::rbac::AccessPolicy;
use synapse::routing::table::RouteTable;
use synapse::server::apps_with_registries;
use synapse::telemetry::GatewayMetrics;
use synapse_a2a::A2aRegistry;
use synapse_identity::MintTokenParams;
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
    build_apps_with_policy(mcp_registry, access_policy).0
}

/// The operator's dedicated admin listener, the second router
/// `apps_with_registries` returns when `shared_admin` is `false`. Only the
/// admin-route test at the bottom of this file needs it; every other test
/// here drives the API listener alone.
fn build_admin_app(mcp_registry: Arc<McpRegistry>) -> Router {
    build_apps_with_policy(mcp_registry, AccessPolicy::permissive())
        .1
        .expect("a dedicated admin router is mounted when shared_admin is false")
}

fn build_apps_with_policy(
    mcp_registry: Arc<McpRegistry>,
    access_policy: AccessPolicy,
) -> (Router, Option<Router>) {
    build_apps_with_auth(mcp_registry, access_policy, GatewayAuth::disabled())
}

/// [`build_apps_with_policy`] with the auth mode as a parameter, so the one
/// strict-mode case at the bottom of this file can prove that a verified
/// token's tenant claim beats the `x-synapse-tenant` header. Every other
/// test here passes `GatewayAuth::disabled()` through the wrapper above —
/// see this file's module doc for why that is the right default for the
/// isolation cases.
fn build_apps_with_auth(
    mcp_registry: Arc<McpRegistry>,
    access_policy: AccessPolicy,
    auth: GatewayAuth,
) -> (Router, Option<Router>) {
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
    apps_with_registries(gw, Arc::new(A2aRegistry::new()), mcp_registry, false, auth)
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

/// [`request`] with the body bytes and content type under the test's
/// control, so the rejections axum raises *before* a handler runs can be
/// driven: malformed JSON needs bytes `serde_json::Value` cannot express,
/// and the `415` needs a content type other than `application/json`.
async fn request_raw(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    content_type: Option<&str>,
    body: &str,
) -> (StatusCode, Vec<u8>) {
    let builder = headers.iter().fold(
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost"),
        |builder, (k, v)| builder.header(*k, *v),
    );
    let request = content_type
        .into_iter()
        .fold(builder, |builder, value| {
            builder.header(header::CONTENT_TYPE, value)
        })
        .body(Body::from(body.to_string()))
        .unwrap();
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
                read_only: false,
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
            "url": "https://crm.example.com/mcp",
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
        Some("https://crm.example.com/mcp".to_string()),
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
        &json!({ "name": "ledger", "url": "https://ledger.example.com/mcp" }),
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
        Some("https://ledger.example.com/mcp".to_string())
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
        &json!({ "name": "crm", "url": "https://crm.example.com/mcp", "policy": "  strict-tools  " }),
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
    assert_eq!(body["url"], json!("https://crm.example.com/mcp"));
    assert_eq!(
        body["policy"],
        json!("strict-tools"),
        "the policy must be normalized exactly as `register_scoped` normalizes it"
    );
    assert_eq!(
        body["inherited"],
        json!(false),
        "a row at the caller's own scope is not inherited"
    );
}

/// The one credential-bearing field on this surface, and the only
/// task-specific constraint on it: outbound `headers` go **in** and never
/// come back out.
///
/// This needs its own test because every other header test on this surface
/// registers headers that are *rejected* (a `400` body obviously contains no
/// credential), so nothing exercised a successfully stored credential being
/// read back. `RegisteredUpstream` having no `Serialize` only prevents
/// whole-struct serialization; it does nothing about a hand-added field in
/// `found()`'s `json!`, which is how the body is actually built.
#[tokio::test]
async fn the_get_body_never_returns_the_stored_outbound_credentials() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry);
    let headers = [("x-synapse-tenant", "tenant-a")];

    let (status, bytes) = post_server(
        &app,
        &headers,
        &json!({
            "name": "crm",
            "url": "https://crm.example.com/mcp",
            "headers": {
                "authorization": "Bearer hunter2",
                "x-api-key": "sk-live-do-not-echo"
            }
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a valid credential-bearing registration must be accepted: {}",
        String::from_utf8_lossy(&bytes)
    );
    let created = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        !created.contains("hunter2") && !created.contains("sk-live-do-not-echo"),
        "the 201 body must not echo the credentials either: {created}"
    );

    let (status, bytes) = get_server(&app, &headers, "crm").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let body = String::from_utf8_lossy(&bytes).into_owned();
    // Both the values and the header names: a response listing
    // `authorization` as a configured header name still tells a reader
    // which credential the upstream expects.
    assert!(!body.contains("hunter2"), "credential value leaked: {body}");
    assert!(
        !body.contains("sk-live-do-not-echo"),
        "credential value leaked: {body}"
    );
    assert!(
        !body.contains("authorization"),
        "credential header name leaked: {body}"
    );
    assert!(
        !body.contains("x-api-key"),
        "credential header name leaked: {body}"
    );
    assert!(
        !body.contains("headers"),
        "the body must carry no `headers` field at all: {body}"
    );
    // Still a working read, so the assertions above are not passing merely
    // because nothing was returned.
    assert_eq!(
        json_body(&bytes)["url"],
        json!("https://crm.example.com/mcp"),
        "the registration must still be readable"
    );
}

/// `servers` is a valid `is_valid_server_name` but unreachable through
/// `ANY /mcp/{server}`, which axum resolves after the static `/mcp/servers`
/// this module itself mounts. Registering it would hand a tenant a row it
/// could read and delete but never call.
#[tokio::test]
async fn registration_rejects_the_reserved_name_that_would_shadow_the_proxy() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    let (status, bytes) = post_server(
        &app,
        &headers,
        &json!({ "name": "servers", "url": "https://crm.example.com/mcp" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "servers"),
        None,
        "the reserved name must not have been registered"
    );

    // Neighbouring names that collide with nothing stay registrable, so the
    // guard is a reserved *name* and not a prefix ban.
    let (status, bytes) = post_server(
        &app,
        &headers,
        &json!({ "name": "server", "url": "https://crm.example.com/mcp" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
}

// ---------------------------------------------------------------------------
// An unidentified caller cannot write
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_caller_without_a_verified_tenant_cannot_create_a_fleet_wide_registration() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    let body = json!({ "name": "fleetwide", "url": "https://evil.example.com/mcp" });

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
        "https://seed.example.com/mcp",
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
        Some("https://seed.example.com/mcp".to_string())
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "seeded"),
        Some("https://seed.example.com/mcp".to_string())
    );
}

/// The read half of the same rule: `GET` carries no fleet guard, because a
/// tenant learning that an operator-seeded fleet row *exists* is exactly
/// what the ancestor chain exists for.
///
/// What the tenant may learn about it stops there. The row's `url` is an
/// operator-private internal hostname, and its `policy`/`source` describe a
/// registration the tenant did not make, so an inherited row comes back as
/// its name plus `inherited: true` and nothing else — the same position the
/// catalog on this surface has always taken, where every entry is rewritten
/// to `{gateway}/mcp/{name}` and no upstream URL is returned at all.
#[tokio::test]
async fn a_tenant_sees_that_a_fleet_seed_exists_but_not_the_operators_upstream() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::fleet(),
        "seeded",
        "https://seed.example.com/mcp",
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
    let body = json_body(&bytes);
    assert_eq!(body["name"], json!("seeded"), "the name is disclosed");
    assert_eq!(
        body["inherited"],
        json!(true),
        "and that the row belongs to an ancestor scope"
    );
    assert_eq!(body["url"], Value::Null, "but never the upstream URL");
    assert_eq!(body["source"], Value::Null);
    assert_eq!(body["policy"], Value::Null);
    assert!(
        !String::from_utf8_lossy(&bytes).contains("seed.internal"),
        "the operator's hostname must appear nowhere in the body: {}",
        String::from_utf8_lossy(&bytes)
    );
}

/// The boundary is the caller's **tenant**, not its exact scope: a
/// workspace caller reading its own tenant's row sees it in full.
#[tokio::test]
async fn a_workspace_caller_sees_its_own_tenants_row_in_full() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://crm.example.com/mcp",
    )
    .await;
    let app = build_app(registry);

    let (status, bytes) = get_server(
        &app,
        &[
            ("x-synapse-tenant", "tenant-a"),
            ("x-synapse-workspace", "finance"),
        ],
        "crm",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let body = json_body(&bytes);
    assert_eq!(
        body["url"],
        json!("https://crm.example.com/mcp"),
        "a row owned by the caller's own tenant is not withheld from a \
         workspace under it"
    );
    assert_eq!(
        body["inherited"],
        json!(false),
        "`inherited` tracks ownership outside the tenant, not the chain level"
    );
}

/// *Why* the boundary is the tenant rather than the caller's exact scope,
/// made explicit so a future reader does not have to rediscover it.
///
/// `ctx.workspace` is never verified: both `RequestCtx` construction paths
/// read it straight from `x-synapse-workspace` — `auth.rs`'s
/// `verified_request_ctx` as well as `legacy_request_ctx` — in every auth
/// mode. So a workspace-exact disclosure boundary would be bypassed by
/// simply **dropping the header**: the same caller then resolves as a
/// tenant caller and reads the row it was just denied. This asserts the two
/// requests return the same disclosure, which is what makes that bypass a
/// non-issue rather than a hole.
///
/// Only the *disclosure* has to match. The two callers still resolve at
/// different scopes, which is a separate guarantee pinned by
/// `a_registration_from_a_workspace_caller_lands_at_workspace_scope`.
#[tokio::test]
async fn a_workspace_caller_and_the_same_caller_without_the_header_see_the_same_row() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://crm.example.com/mcp",
    )
    .await;
    let app = build_app(registry);

    let (with_status, with_bytes) = get_server(
        &app,
        &[
            ("x-synapse-tenant", "tenant-a"),
            ("x-synapse-workspace", "finance"),
        ],
        "crm",
    )
    .await;
    let (without_status, without_bytes) =
        get_server(&app, &[("x-synapse-tenant", "tenant-a")], "crm").await;

    assert_eq!(with_status, StatusCode::OK);
    assert_eq!(without_status, StatusCode::OK);
    assert_eq!(
        with_bytes, without_bytes,
        "dropping an unverified header must not change what the caller may \
         see, or the boundary it crosses was never a boundary"
    );
}

/// A caller with **no verified tenant** owns nothing, so an operator's
/// fleet seed is withheld from it too.
///
/// `GET` deliberately carries no fleet guard (unlike `POST`/`DELETE`), so
/// such a caller reaches resolution and resolves at `McpScope::fleet()` —
/// which is also where the row lives. A disclosure test of the form
/// `origin == caller_scope`, or a tenant comparison letting `None` match
/// `None`, would hand an unidentified caller the operator's upstream URL.
#[tokio::test]
async fn a_caller_without_a_verified_tenant_cannot_see_a_fleet_seeds_upstream() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::fleet(),
        "seeded",
        "https://seed.example.com/mcp",
    )
    .await;
    let app = build_app(registry);

    for headers in [&[][..], &[("x-synapse-tenant", "")][..]] {
        let (status, bytes) = get_server(&app, headers, "seeded").await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let body = json_body(&bytes);
        assert_eq!(
            body["url"],
            Value::Null,
            "an unidentified caller must not see the operator's upstream: {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(body["inherited"], json!(true));
        assert!(
            !String::from_utf8_lossy(&bytes).contains("seed.internal"),
            "the operator's hostname must appear nowhere in the body"
        );
    }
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
        "https://b.example.com/mcp",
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
        Some("https://b.example.com/mcp".to_string()),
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
        "https://b.example.com/mcp",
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
        "https://fleet.example.com/mcp",
    )
    .await;
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "shared",
        "https://a.example.com/mcp",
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
        Some("https://fleet.example.com/mcp".to_string()),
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
        "https://github.fleet.example.com/mcp",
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
    let body = json_body(&bytes);
    assert_eq!(
        body["inherited"],
        json!(true),
        "step 1: the tenant starts out inheriting the fleet seed"
    );
    assert_eq!(
        body["url"],
        Value::Null,
        "step 1: an inherited seed discloses no operator upstream"
    );

    // 2. The tenant registers its own `github`, which shadows the seed.
    let (status, bytes) = post_server(
        &app,
        &tenant_a,
        &json!({ "name": "github", "url": "https://github.a.example.com/mcp" }),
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
    let body = json_body(&bytes);
    assert_eq!(
        body["url"],
        json!("https://github.a.example.com/mcp"),
        "step 2: the tenant's own row must win over the fleet seed, and its \
         own URL is its own business"
    );
    assert_eq!(body["inherited"], json!(false));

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
    let body = json_body(&bytes);
    assert_eq!(
        body["inherited"],
        json!(true),
        "step 4b: tenant-a's tombstone must not blind tenant-b"
    );
    assert_eq!(
        body["name"],
        json!("github"),
        "step 4b: tenant-b still resolves the seed by name"
    );
    assert_eq!(
        body["url"],
        Value::Null,
        "step 4b: still without the operator's upstream"
    );
}

/// RBAC and scope compose on this surface the same way Task 9 documented
/// them composing on the catalog: a server the caller's `AccessPolicy`
/// denies is not merely unusable, it is invisible — and invisible through
/// the *same* byte-identical 404 an unregistered name returns, so a denial
/// does not confirm the name exists.
///
/// **The policy allows `crm` *and* denies it, deliberately.**
/// `AccessPolicy::from_toml_str` builds an *enforcing, default-deny* policy
/// and `allows_mcp_server` starts from `allowed = false`, flipped only by a
/// matching `Allow` rule. So a policy carrying nothing but a `deny` rule
/// 404s every server alike — and so does one whose `allow` rule names only
/// *some other* server: in both cases `crm`'s 404 comes from default-deny
/// and the rule under test is never consulted. An `allow` that covers `crm`
/// is what forces the denial to come from the `deny` rule and nowhere else
/// (`allows_mcp_server`'s `Deny … => return false` beating an `allowed =
/// true` already set — the "deny wins" composition Task 9 documented).
/// The second server, allowed and not denied, is the control: it must
/// return 200 or this test is only observing default-deny again.
///
/// Mutation-checked: pointing the `deny` rule at an unrelated server makes
/// this test fail. An earlier draft that allowed only the control server
/// did *not* fail that mutation, which is exactly the false-provenance
/// shape this comment exists to stop coming back.
#[tokio::test]
async fn an_rbac_denied_server_is_invisible_to_the_singular_get() {
    let registry = Arc::new(McpRegistry::new());
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://crm.example.com/mcp",
    )
    .await;
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "allowed",
        "https://allowed.example.com/mcp",
    )
    .await;
    let policy = AccessPolicy::from_toml_str(
        r#"
        [[rules]]
        name = "allow-both-servers"
        effect = "allow"
        mcp = [
          { server = "crm", tools = ["*"] },
          { server = "allowed", tools = ["*"] },
        ]

        [[rules]]
        name = "deny-crm-everywhere"
        effect = "deny"
        mcp = [{ server = "crm", tools = ["*"] }]
        "#,
    )
    .unwrap();
    let app = build_app_with_policy(registry, policy);

    let headers = [("x-synapse-tenant", "tenant-a")];

    // The control: an equally well-registered server the same policy allows.
    // Without this passing, the 404s below prove nothing.
    let (allowed_status, allowed_bytes) = get_server(&app, &headers, "allowed").await;
    assert_eq!(
        allowed_status,
        StatusCode::OK,
        "the allowed server must be visible, or this test is only observing \
         default-deny: {}",
        String::from_utf8_lossy(&allowed_bytes)
    );
    assert_eq!(
        json_body(&allowed_bytes)["url"],
        json!("https://allowed.example.com/mcp")
    );

    let (denied_status, denied_bytes) = get_server(&app, &headers, "crm").await;
    let (unknown_status, unknown_bytes) = get_server(&app, &headers, "never-registered").await;

    assert_eq!(
        denied_status,
        StatusCode::NOT_FOUND,
        "the denied server must be invisible: {}",
        String::from_utf8_lossy(&denied_bytes)
    );
    assert_eq!(unknown_status, StatusCode::NOT_FOUND);
    assert_eq!(
        denied_bytes, unknown_bytes,
        "a denial must be byte-identical to an unregistered name"
    );
    assert!(
        !String::from_utf8_lossy(&denied_bytes).contains("crm.internal"),
        "the denial must not leak the denied server's upstream"
    );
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
        ("scheme", "ftp://crm.example.com/mcp"),
        ("userinfo", "https://user:pass@crm.example.com/mcp"),
        ("fragment", "https://crm.example.com/mcp#frag"),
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
                "url": "https://crm.example.com/mcp",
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
            &json!({ "name": name, "url": "https://crm.example.com/mcp" }),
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

/// Every refusal this surface can diagnose itself carries a **stable,
/// machine-readable `error.code`** beside the human-readable
/// `error.message`.
///
/// The code is the contract and the prose is not: a client — the
/// marketplace's registration sheet is the first — maps a refusal to a
/// sentence of its own, and with prose alone it would have to string-match
/// English, which breaks the moment a message here is reworded. So each
/// case below asserts the code *exactly*, and asserts only that the prose
/// is still there and still says something.
///
/// Seven of `mcp_self_service::RefusalCode`'s fourteen codes are pinned
/// elsewhere, each where its own path is:
///
/// - `registration_lease_elapsed` by
///   `resuming_a_server_whose_lease_already_elapsed_is_refused`, over the
///   one transition that reaches it.
/// - `invalid_request_body`, `malformed_request_body` and
///   `unsupported_media_type` by
///   `a_body_that_never_deserialized_is_refused_with_the_same_envelope`,
///   which needs raw body bytes this test's JSON helper cannot express.
/// - `request_body_too_large` by
///   `a_body_over_the_size_limit_is_refused_with_its_own_code_and_status`,
///   which needs a 3 MB body.
///
/// Two are covered by no request, deliberately, and both are documented as
/// unreachable on their own variants: `invalid_request` needs a registry
/// rule this surface does not mirror, and `request_body_unreadable` needs a
/// transport fault mid-body or a `JsonRejection` variant that does not
/// exist yet.
#[tokio::test]
async fn every_refusal_carries_a_stable_reason_code() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    // One case per *arm* of `validated_upstream_url`'s chain, which is one
    // per code except for `upstream_not_https` — two arms answer that one,
    // and both are here, because a client mapping it to "use an https://
    // URL" needs it on `ftp://` as much as on `http://`. Each case is
    // otherwise valid: the chain reports the first rule a request breaks,
    // so a case failing two of them would only ever prove the earlier.
    let cases: &[(&str, &str, Value)] = &[
        (
            "invalid_server_name",
            "..",
            json!({ "name": "..", "url": "https://crm.example.com/mcp" }),
        ),
        (
            "reserved_server_name",
            "servers",
            json!({ "name": "servers", "url": "https://crm.example.com/mcp" }),
        ),
        (
            // Userinfo: refused by the shared `validate_upstream_url`, so
            // its whole rejection class answers this one code.
            "invalid_upstream_url",
            "with-userinfo",
            json!({
                "name": "with-userinfo",
                "url": "https://user:pass@crm.example.com/mcp",
            }),
        ),
        (
            "upstream_not_https",
            "plaintext",
            json!({ "name": "plaintext", "url": "http://crm.example.com/mcp" }),
        ),
        (
            // The scheme code's other arm: `validate_upstream_url` refuses
            // a scheme it does not recognise, and that must answer the same
            // code `http://` does — "use an https:// URL" is the remedy for
            // both, and a client mapping only the first would miss the case
            // that needs the sentence most.
            "upstream_not_https",
            "wrong-scheme",
            json!({ "name": "wrong-scheme", "url": "ftp://crm.example.com/mcp" }),
        ),
        (
            // An IP literal of a **publicly routable** address: refused for
            // not being a DNS name, which is what the code has to say.
            // `upstream_host_not_public` here would have a client render a
            // sentence that is factually wrong about 8.8.8.8.
            "upstream_host_not_dns_name",
            "ip-literal",
            json!({ "name": "ip-literal", "url": "https://8.8.8.8/mcp" }),
        ),
        (
            "upstream_host_not_public",
            "in-cluster",
            json!({ "name": "in-cluster", "url": "https://erp-mcp.internal/mcp" }),
        ),
        (
            "invalid_outbound_headers",
            "bad-header",
            // A **valid** header name with a credential-bearing bad value,
            // deliberately. An invalid *name* returns before the value is
            // ever read, so pairing one with a credential would make the
            // "no credential in the body" assertion below unfailable — it
            // would be asserting about a value the code never touched.
            json!({
                "name": "bad-header",
                "url": "https://crm.example.com/mcp",
                "headers": { "authorization": "Bearer hunter2\r\nX-Evil: 1" },
            }),
        ),
    ];

    for (code, name, body) in cases {
        let (status, bytes) = post_server(&app, &headers, body).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{code} case must be refused; got {}",
            String::from_utf8_lossy(&bytes)
        );
        let json = json_body(&bytes);
        assert_eq!(
            json["error"]["code"],
            json!(code),
            "the refusal must carry the stable code a client maps, not only prose: {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            json["error"]["type"],
            json!("invalid_request"),
            "`type` stays the broad class; `code` is what narrows"
        );
        assert!(
            json["error"]["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "the human-readable prose must survive beside the code: {}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            !String::from_utf8_lossy(&bytes).contains("hunter2"),
            "no code, and nothing beside one, may carry a credential: {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            resolves(&registry, &McpScope::tenant("tenant-a"), name),
            None,
            "{code} case must not have been registered"
        );
    }

    // `PUT` refuses for the same reasons `POST` does, through the same
    // `validated_upstream_url`, and must answer the same codes — a code on
    // one route only would send the client back to string-matching on the
    // other.
    //
    // Both name codes are reachable on `PUT`, for the same reason: the name
    // comes from the path, and **nothing guarantees a stored row's name was
    // ever validated**. `register_scoped` applies `is_valid_server_name`
    // but not `is_reserved_server_name` (only this surface does), and
    // `hydrate` applies neither — it filters on expiry and calls
    // `insert_scoped`, which validates nothing at all. `reserved_server_name`
    // is covered below; `invalid_server_name` needs a hydrated row and is
    // covered by
    // `a_hydrated_row_whose_name_was_never_validated_is_refused_with_the_name_code`.
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://crm.example.com/mcp",
    )
    .await;
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "servers",
        "https://crm.example.com/mcp",
    )
    .await;
    for (code, name, body) in [
        (
            "reserved_server_name",
            "servers",
            json!({ "url": "https://crm.example.com/mcp" }),
        ),
        (
            "invalid_upstream_url",
            "crm",
            json!({ "url": "https://user:pass@crm.example.com/mcp" }),
        ),
        (
            "upstream_not_https",
            "crm",
            json!({ "url": "http://crm.example.com/mcp" }),
        ),
        (
            "upstream_host_not_dns_name",
            "crm",
            json!({ "url": "https://8.8.8.8/mcp" }),
        ),
        (
            "upstream_host_not_public",
            "crm",
            json!({ "url": "https://erp-mcp.internal/mcp" }),
        ),
        (
            "invalid_outbound_headers",
            "crm",
            json!({
                "url": "https://crm.example.com/mcp",
                "headers": { "authorization": "Bearer hunter2\r\nX-Evil: 1" },
            }),
        ),
    ] {
        let (status, bytes) = put_server(&app, &headers, name, &body).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{code} case must be refused on PUT too; got {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            json_body(&bytes)["error"]["code"],
            json!(code),
            "PUT must answer the same code POST does: {}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            !String::from_utf8_lossy(&bytes).contains("hunter2"),
            "no code, and nothing beside one, may carry a credential: {}",
            String::from_utf8_lossy(&bytes)
        );
    }
}

/// A header refusal reports the header **name** and never the value, on
/// both arms that actually read a value.
///
/// Two things this had to get right, and the first draft got both wrong:
///
/// - **The credential must sit in the value**, not the name. An invalid
///   header name returns before the value is read, so a credential paired
///   with a bad name makes the assertion unfailable — it asserts about
///   bytes the code never touched. That is the defect this test replaced.
/// - **The name is echoed on purpose**, so "never echo" is the wrong rule
///   to assert over a whole body. `validate_outbound_headers` reports the
///   offending name and this surface returns it, because a caller has to
///   know *which* header was refused and a header name is not a secret. The
///   penultimate assertion pins that, so a later tightening of "never echo"
///   cannot quietly redact the one part that is useful.
#[tokio::test]
async fn a_header_refusal_reports_the_name_and_never_the_value() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    for (case, header_value) in [
        // The CR/LF value arm: a valid name, so the value is reached, and
        // the message names the header without quoting what it held.
        ("value-crlf", "Bearer hunter2\r\nX-Evil: 1"),
        // `HeaderValue::from_str`'s own arm, which no test reached before.
        // DEL (0x7f) is not CR/LF, so it passes the explicit check and is
        // refused by `http` instead — the one path that interpolates
        // `http`'s `InvalidHeaderValue`, whose `Display` is the fixed string
        // "failed to parse header value". This case is what keeps that true
        // across an `http` upgrade.
        ("value-not-visible-ascii", "Bearer hunter2\u{7f}"),
    ] {
        let (status, bytes) = post_server(
            &app,
            &headers,
            &json!({
                "name": "crm",
                "url": "https://crm.example.com/mcp",
                "headers": { "authorization": header_value },
            }),
        )
        .await;
        let body = String::from_utf8_lossy(&bytes);
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{case} must be refused; got {body}"
        );
        assert_eq!(
            json_body(&bytes)["error"]["code"],
            json!("invalid_outbound_headers"),
            "{case}: {body}"
        );
        assert!(
            !body.contains("hunter2"),
            "{case}: a header refusal must never echo the value: {body}"
        );
        assert!(
            body.contains("authorization"),
            "{case}: the header *name* is reported deliberately — a caller has to know which \
             header was refused: {body}"
        );
        assert_eq!(
            resolves(&registry, &McpScope::tenant("tenant-a"), "crm"),
            None,
            "{case} must not have been registered"
        );
    }
}

/// A `RegistrationStore` that hands `list_all` one row and nothing else, so
/// a test can put a row into memory through `hydrate` — the one path that
/// validates **neither** the name nor anything else about a row.
///
/// `hydrate` filters on expiry and calls `insert_scoped`, which validates
/// nothing; `register_scoped` would have refused the name this store
/// carries. So this is how a row that no writer on this surface could
/// create still ends up addressable by it — an older build, an operator
/// writing the backend directly, or any other `RegistrationStore` caller.
struct PreloadedStore(Vec<ScopedRegistration>);

#[async_trait]
impl RegistrationStore for PreloadedStore {
    async fn upsert(&self, _reg: &ScopedRegistration) -> Result<(), RegistrationStoreError> {
        Ok(())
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
        Ok(self.0.clone())
    }
}

/// `invalid_server_name` on `PUT`, which looked unreachable and is not.
///
/// The tempting claim is that a row the path can address must already have
/// passed `is_valid_server_name` to exist — and that is false: `hydrate`
/// filters on expiry only and `insert_scoped` validates nothing, so a row
/// named `x bad` loads straight into memory. `PUT` then finds it at the
/// caller's own scope, validates the **effective** row, and refuses the
/// name with a code rather than the `404` an unaddressable row would get.
///
/// Worth keeping as a test and not only as a comment: it is the one place
/// the surface tells a caller a *stored* row is malformed, and the state is
/// otherwise only reachable across a version boundary, where nothing else
/// would notice it.
#[tokio::test]
async fn a_hydrated_row_whose_name_was_never_validated_is_refused_with_the_name_code() {
    let store = Arc::new(PreloadedStore(vec![ScopedRegistration {
        scope: McpScope::tenant("tenant-a"),
        name: "x bad".to_string(),
        url: "https://crm.example.com/mcp".to_string(),
        policy: None,
        read_only: false,
        headers: HashMap::new(),
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: None,
    }]));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));
    assert_eq!(
        registry.hydrate().await.unwrap(),
        1,
        "precondition: hydrate must admit the row — it validates nothing, which is the point"
    );
    let app = build_app(registry.clone());

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "x%20bad",
        &json!({ "url": "https://new.example.com/mcp" }),
    )
    .await;
    let body = String::from_utf8_lossy(&bytes);
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the row is addressable, so this is a validation refusal and not a 404: {body}"
    );
    assert_eq!(
        json_body(&bytes)["error"]["code"],
        json!("invalid_server_name"),
        "{body}"
    );
}

/// The fourth class of refusal: a body axum's `Json` extractor rejects
/// before any handler runs. Each shape must carry the surface's `error`
/// envelope and a code, not axum's bare `text/plain` — a missing required
/// field is the likeliest refusal a new client meets, and it was the one
/// refusal here with no code at all.
///
/// Statuses are axum's own and are deliberately unchanged: this task adds
/// the envelope, it does not relitigate whether a semantically-wrong body
/// deserves `422`.
///
/// The last case is the one with teeth: axum's own `JsonDataError` text
/// renders serde's error, and serde **quotes the offending value**, so
/// echoing it would have put a credential in a `422` body.
#[tokio::test]
async fn a_body_that_never_deserialized_is_refused_with_the_same_envelope() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    for (case, content_type, body, expected_status, expected_code) in [
        (
            "missing required field",
            Some("application/json"),
            r#"{"name":"crm"}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request_body",
        ),
        (
            "field of the wrong type",
            Some("application/json"),
            r#"{"name":"crm","url":42}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request_body",
        ),
        (
            "malformed json",
            Some("application/json"),
            r#"{"name":"crm","url":"#,
            StatusCode::BAD_REQUEST,
            "malformed_request_body",
        ),
        (
            "wrong content type",
            Some("text/plain"),
            r#"{"name":"crm","url":"https://crm.example.com/mcp"}"#,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
        ),
        (
            "no content type at all",
            None,
            r#"{"name":"crm","url":"https://crm.example.com/mcp"}"#,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
        ),
        (
            "a credential where a map belongs",
            Some("application/json"),
            r#"{"name":"crm","url":"https://crm.example.com/mcp","headers":"Bearer hunter2"}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request_body",
        ),
    ] {
        // Both routes: `PUT` deserializes a body of its own, so an envelope
        // on `POST` alone would leave the client string-matching on the
        // other route exactly as it did before this task.
        for (route, method, uri) in [
            ("POST", "POST", "/mcp/servers"),
            ("PUT", "PUT", "/mcp/servers/crm"),
        ] {
            let (status, bytes) =
                request_raw(&app, method, uri, &headers, content_type, body).await;
            let rendered = String::from_utf8_lossy(&bytes);
            assert_eq!(
                status, expected_status,
                "{route} {case}: axum's own status must be preserved: {rendered}"
            );
            let json = json_body(&bytes);
            assert_eq!(
                json["error"]["code"],
                json!(expected_code),
                "{route} {case}: a body rejection must carry a code like every other refusal: \
                 {rendered}"
            );
            assert!(
                json["error"]["message"]
                    .as_str()
                    .is_some_and(|message| !message.is_empty()),
                "{route} {case}: and prose beside it: {rendered}"
            );
            assert!(
                !rendered.contains("hunter2"),
                "{route} {case}: a deserialization refusal must describe the body's shape, never \
                 its contents — axum's own `JsonDataError` text quotes the value: {rendered}"
            );
        }
    }
}

/// A body over axum's `DefaultBodyLimit` answers `413` with a code that
/// says **send less**, not `400` telling the caller to fix its JSON.
///
/// The body here is valid JSON and is refused only for its size, which is
/// the whole point: the first cut of `JsonBody` routed this through the
/// catch-all arm and answered
/// `400 {"code":"malformed_request_body","message":"request body is not
/// valid json"}` — a wrong sentence *and* a silently downgraded status, on
/// a payload that was never the problem.
///
/// Both routes, and both the body's size and its validity are asserted as
/// preconditions, so a future change to the limit or to serde cannot leave
/// this passing for the wrong reason. The router sets no
/// `DefaultBodyLimit` of its own — only `mcp_gateway`'s proxy route does —
/// so axum's 2 MB default is what applies.
#[tokio::test]
async fn a_body_over_the_size_limit_is_refused_with_its_own_code_and_status() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    // 3 MB of valid JSON: a well-formed body whose only fault is its size.
    let oversized = json!({
        "name": "crm",
        "url": "https://crm.example.com/mcp",
        "policy": "x".repeat(3 * 1024 * 1024),
    })
    .to_string();
    assert!(
        oversized.len() > 2 * 1024 * 1024,
        "precondition: the body must exceed axum's 2 MB default, or this proves nothing"
    );
    assert!(
        serde_json::from_str::<Value>(&oversized).is_ok(),
        "precondition: the body must be valid JSON, or `malformed_request_body` would be right"
    );

    for (route, method, uri) in [
        ("POST", "POST", "/mcp/servers"),
        ("PUT", "PUT", "/mcp/servers/crm"),
    ] {
        let (status, bytes) = request_raw(
            &app,
            method,
            uri,
            &headers,
            Some("application/json"),
            &oversized,
        )
        .await;
        let rendered = String::from_utf8_lossy(&bytes);
        assert_eq!(
            status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{route}: enveloping a rejection must not change the status it answered with: \
             {rendered}"
        );
        assert_eq!(
            json_body(&bytes)["error"]["code"],
            json!("request_body_too_large"),
            "{route}: a caller over the limit must be told to send less, not to fix its JSON: \
             {rendered}"
        );
        assert_eq!(
            json_body(&bytes)["error"]["type"],
            json!("payload_too_large"),
            "{route}: {rendered}"
        );
        assert_eq!(
            resolves(&registry, &McpScope::tenant("tenant-a"), "crm"),
            None,
            "{route}: nothing may be registered from a body that was never read"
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
///
/// It records the last `ScopedRegistration` it was handed, not merely that
/// an `upsert` happened: "a write was attempted" says nothing about *what*
/// was written, and the scope a row is persisted under is the whole point
/// of this task. A handler that inserted into memory at the caller's scope
/// while persisting at fleet scope would satisfy an attempt-only assertion.
struct FailingStore {
    fail: AtomicBool,
    last_upsert: std::sync::Mutex<Option<ScopedRegistration>>,
}

impl FailingStore {
    fn new(fail: bool) -> Self {
        Self {
            fail: AtomicBool::new(fail),
            last_upsert: std::sync::Mutex::new(None),
        }
    }

    /// The `ScopedRegistration` most recently passed to `upsert`, or `None`
    /// if `upsert` was never called.
    fn last_upsert(&self) -> Option<ScopedRegistration> {
        self.last_upsert.lock().unwrap().clone()
    }

    fn forget_last_upsert(&self) {
        *self.last_upsert.lock().unwrap() = None;
    }
}

#[async_trait]
impl RegistrationStore for FailingStore {
    async fn upsert(&self, reg: &ScopedRegistration) -> Result<(), RegistrationStoreError> {
        *self.last_upsert.lock().unwrap() = Some(reg.clone());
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
        &json!({ "name": "crm", "url": "https://crm.example.com/mcp" }),
    )
    .await;

    let persisted = store
        .last_upsert()
        .expect("the handler must actually have attempted the durable write");
    // What was written, not merely that something was: the row offered to
    // the store must carry the caller's verified scope, since a durable row
    // under the wrong scope is the failure this whole task exists to avoid
    // and no in-memory assertion can see it.
    assert_eq!(
        persisted.scope,
        McpScope::tenant("tenant-a"),
        "the persisted row must carry the caller's verified scope"
    );
    assert_eq!(persisted.name, "crm");
    assert_eq!(persisted.url, "https://crm.example.com/mcp");
    assert_eq!(persisted.visibility, Visibility::Visible);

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

/// The same scope assertion on the path that **succeeds**, so the
/// persisted-scope guarantee is not pinned only by a failure case: a
/// successful `POST` must offer the store a row at the caller's verified
/// scope, never at fleet.
#[tokio::test]
async fn a_successful_registration_persists_a_row_at_the_callers_verified_scope() {
    let store = Arc::new(FailingStore::new(false));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));
    let app = build_app(registry);

    let (status, bytes) = post_server(
        &app,
        &[
            ("x-synapse-tenant", "tenant-a"),
            ("x-synapse-workspace", "finance"),
        ],
        &json!({ "name": "crm", "url": "https://crm.example.com/mcp", "tenant": "tenant-b" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let persisted = store.last_upsert().expect("the row must be persisted");
    assert_eq!(
        persisted.scope,
        McpScope::workspace("tenant-a", "finance"),
        "the durable row must carry the caller's verified scope, not the \
         body's claimed tenant and not fleet"
    );
    assert_eq!(persisted.source, RegistrationSource::Runtime);
    assert_eq!(persisted.expires_at, None, "no ttl_seconds means no expiry");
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
    seed(
        &registry,
        scope.clone(),
        "crm",
        "https://crm.example.com/mcp",
    )
    .await;
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    // The store goes away only now, with a live row already registered.
    store.fail.store(true, Ordering::SeqCst);
    store.forget_last_upsert();

    let (status, bytes) = delete_server(&app, &headers, "crm").await;
    let attempted = store
        .last_upsert()
        .expect("the handler must actually have attempted the durable tombstone write");
    // A tombstone is an `upsert`, never a `delete` — a deleted row would be
    // resurrected by the next `hydrate`, which is what the tombstone exists
    // to prevent — and it must land at the caller's own scope.
    assert_eq!(attempted.visibility, Visibility::Shadowed);
    assert_eq!(attempted.scope, scope);
    assert_eq!(attempted.name, "crm");
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a failed tombstone write is neither a deletion nor a 404; got {}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        resolves(&registry, &scope, "crm"),
        Some("https://crm.example.com/mcp".to_string()),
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

/// `Tombstoned` and `NotRegistered` side by side, so a change that
/// collapsed the two into one status would fail here. The third variant,
/// `StoreUnavailable`, needs an outage to produce and is covered by the
/// test directly above; this one deliberately does **not** claim to cover
/// it.
///
/// `NotRegistered` is exercised twice — an unregistered name and a name
/// inherited from an ancestor scope — because those two must answer with
/// byte-identical bodies, not merely the same status.
///
/// The repeat of `owned` is the one case the three names above cannot cover:
/// they are three *different* names, so none of them exercises deleting the
/// **same** name twice. A second `DELETE` of the caller's own row must stay
/// `204` — the tombstone is itself a row at that scope, so
/// `deregister_scoped` finds it, re-upserts it, and reports `Tombstoned`
/// again — which is what makes this route idempotent for its own caller.
/// Without this assertion that behaviour rested on reading the handler, and
/// a change collapsing it to the `404` an *inherited* name gets would pass
/// every other assertion in this file.
#[tokio::test]
async fn a_tombstoned_row_and_an_unowned_name_map_to_distinct_delete_statuses() {
    let store = Arc::new(FailingStore::new(false));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));
    let scope = McpScope::tenant("tenant-a");
    seed(
        &registry,
        scope.clone(),
        "owned",
        "https://a.example.com/mcp",
    )
    .await;
    seed(
        &registry,
        McpScope::fleet(),
        "inherited",
        "https://fleet.example.com/mcp",
    )
    .await;
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    let (owned, _) = delete_server(&app, &headers, "owned").await;
    assert_eq!(owned, StatusCode::NO_CONTENT, "Tombstoned");

    // The same name a second time: still the caller's own row — now a
    // tombstone, which is a row at that scope — so still `Tombstoned`, still
    // `204`, and still resolving to nothing.
    let (repeated, repeated_bytes) = delete_server(&app, &headers, "owned").await;
    assert_eq!(
        repeated,
        StatusCode::NO_CONTENT,
        "a repeated DELETE of the caller's own row is idempotent, not a 404; got {}",
        String::from_utf8_lossy(&repeated_bytes)
    );
    assert_eq!(
        resolves(&registry, &scope, "owned"),
        None,
        "the second DELETE must not have unmasked anything"
    );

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

// ---------------------------------------------------------------------------
// The operator admin route must not disagree with the tenant route about a
// store outage
// ---------------------------------------------------------------------------

/// `POST /internal/mcp/servers` under a store outage, alongside a genuinely
/// bad payload under a **healthy** store.
///
/// Both halves are asserted in one test on purpose: the bug was a store
/// outage reporting itself as `400 Bad Request`, so a test that only checked
/// "an outage gives 503" would also pass if the route had simply stopped
/// returning `400` for anything. Pinning `400` for a bad payload next to
/// `503` for an outage is what makes the assertion about *telling them
/// apart*.
///
/// Why this is a regression and not an inherited quirk: on `main`
/// `register_with_options` is a synchronous `pub fn` with no store and no
/// I/O, returning `false` only for the three validation failures — so the
/// route's `false → 400` mapping was correct there. Making the method
/// `async` and store-backed on this branch gave `false` a second meaning
/// without changing the mapping above it, which is what turned an outage
/// into a misattributed `400`. `RegisterOutcome` restores the distinction
/// without touching the published `bool` signature.
#[tokio::test]
async fn the_admin_post_separates_a_store_outage_from_a_bad_payload() {
    let store = Arc::new(FailingStore::new(false));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));
    let admin = build_admin_app(registry.clone());
    let fleet = McpScope::fleet();
    let body = json!({ "name": "erp", "url": "https://erp.example.com/mcp" });

    // Healthy store, bad payload: still `400`. Asserted first, so the `503`
    // below cannot be satisfied by a route that stopped producing `400`.
    let (bad, _) = request(
        &admin,
        "POST",
        "/internal/mcp/servers",
        &[],
        Some(&json!({ "name": "../escape", "url": "https://erp.example.com/mcp" })),
    )
    .await;
    assert_eq!(
        bad,
        StatusCode::BAD_REQUEST,
        "a genuinely invalid name must still be a 400"
    );
    let (bad_url, _) = request(
        &admin,
        "POST",
        "/internal/mcp/servers",
        &[],
        Some(&json!({ "name": "erp", "url": "ftp://erp.example.com/mcp" })),
    )
    .await;
    assert_eq!(
        bad_url,
        StatusCode::BAD_REQUEST,
        "a non-http(s) upstream URL must still be a 400"
    );

    // Healthy store, good payload: `204`, and the row is really there.
    let (ok, _) = request(&admin, "POST", "/internal/mcp/servers", &[], Some(&body)).await;
    assert_eq!(ok, StatusCode::NO_CONTENT);
    assert_eq!(
        resolves(&registry, &fleet, "erp"),
        Some("https://erp.example.com/mcp".to_string())
    );

    // Now the store goes away, and the *same* good payload is sent again.
    store.fail.store(true, Ordering::SeqCst);
    let (status, bytes) = request(
        &admin,
        "POST",
        "/internal/mcp/servers",
        &[],
        Some(&json!({ "name": "crm", "url": "https://crm.example.com/mcp" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a store outage must not be reported to an operator as a malformed request; got {}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        resolves(&registry, &fleet, "crm"),
        None,
        "write-through, not write-behind: nothing may have reached memory"
    );

    // And once the store recovers, that same payload succeeds — proving the
    // 503 was about the store and not about the request.
    store.fail.store(false, Ordering::SeqCst);
    let (status, bytes) = request(
        &admin,
        "POST",
        "/internal/mcp/servers",
        &[],
        Some(&json!({ "name": "crm", "url": "https://crm.example.com/mcp" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        resolves(&registry, &fleet, "crm"),
        Some("https://crm.example.com/mcp".to_string())
    );
}

/// `DELETE /internal/mcp/servers/{name}` under a store outage.
///
/// This is an *admin*-route test in a file about the tenant surface,
/// deliberately: the bug it pins is the admin route disagreeing with the
/// tenant route about one failure, and `FailingStore` — the fixture that can
/// produce that failure on demand, after a live row is already seeded — lives
/// here. Splitting the two halves of one disagreement across two files is how
/// a regression in either half stops being obvious.
///
/// `McpRegistry::deregister` discards the `DeregisterOutcome`, so the handler
/// used to answer `204` unconditionally: during a store outage an operator was
/// told the server was gone while the row stayed live and kept routing
/// traffic — the exact case the tenant-facing `DELETE /mcp/servers/{name}`
/// reports as `503`. The handler now calls `deregister_scoped` at fleet scope
/// itself and maps the outcome. `deregister`'s own signature is untouched: it
/// is public API that predates the store.
#[tokio::test]
async fn the_admin_delete_reports_a_store_outage_instead_of_a_false_204() {
    let store = Arc::new(FailingStore::new(false));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));
    let fleet = McpScope::fleet();
    seed(
        &registry,
        fleet.clone(),
        "erp",
        "https://erp.example.com/mcp",
    )
    .await;
    let admin = build_admin_app(registry.clone());

    // A name nobody registered keeps answering `204`, with the store healthy.
    // That is this route's pre-existing contract and the fix must not change
    // it — otherwise the test below could not tell "outage" from "status
    // change for an unknown name".
    let (unknown, _) = request(&admin, "DELETE", "/internal/mcp/servers/nope", &[], None).await;
    assert_eq!(
        unknown,
        StatusCode::NO_CONTENT,
        "NotRegistered must stay 204 on this route"
    );

    // The store goes away only now, with a live fleet row already registered.
    store.fail.store(true, Ordering::SeqCst);
    store.forget_last_upsert();

    let (status, bytes) = request(&admin, "DELETE", "/internal/mcp/servers/erp", &[], None).await;
    let attempted = store
        .last_upsert()
        .expect("the handler must actually have attempted the durable tombstone write");
    assert_eq!(attempted.visibility, Visibility::Shadowed);
    assert_eq!(attempted.scope, fleet);
    assert_eq!(attempted.name, "erp");
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "an operator must not be told a deregistration succeeded while the row is still live; \
         got {}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        resolves(&registry, &fleet, "erp"),
        Some("https://erp.example.com/mcp".to_string()),
        "write-through, not write-behind: the fleet registration must still resolve"
    );

    // Once the store recovers, the very same request succeeds — proving the
    // 503 was about the store and not about the request.
    store.fail.store(false, Ordering::SeqCst);
    let (status, bytes) = request(&admin, "DELETE", "/internal/mcp/servers/erp", &[], None).await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(resolves(&registry, &fleet, "erp"), None);
}

// ---------------------------------------------------------------------------
// Under SYNAPSE_AUTH_MODE=strict, the token's tenant claim is the scope
// ---------------------------------------------------------------------------

/// Every other test on this surface runs under `GatewayAuth::disabled()`,
/// where `x-synapse-tenant` is read straight off the wire by
/// `auth::legacy_request_ctx`. That is the right default for the isolation
/// cases — holding on the most permissive path means holding everywhere —
/// but it leaves the one claim that makes tenant scoping an actual
/// *security* boundary untested: that when a verified token carries a
/// tenant, **the token wins and the header is inert**.
///
/// Without this, "writes require a verified tenant" is an argument about
/// `verified_request_ctx` rather than a property of these routes. The
/// request below carries a strict-mode Bearer token claiming
/// `token-tenant` and a header claiming `header-tenant`; the registration
/// must land at `token-tenant` and be invisible at `header-tenant`.
///
/// Strict mode is also what the docs now say is required for any of this to
/// be a boundary at all — under `disabled` (the default) and `permissive`
/// with a tenant-less token, the owning scope is caller-asserted, which is
/// what the rest of this file exercises.
#[tokio::test]
async fn under_strict_auth_the_tokens_tenant_claim_beats_the_tenant_header() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let registry = Arc::new(McpRegistry::new());
    let settings = IdentitySettings {
        mode: AuthMode::Strict,
        sts_ephemeral_key: true,
        sts_issuer: "https://sts.synapse.local".into(),
        ..IdentitySettings::default()
    };
    let auth = GatewayAuth::from_settings(&settings, GatewayMetrics::noop()).unwrap();
    let sts_signer = auth.sts_signer().unwrap().clone();
    let app = build_apps_with_auth(Arc::clone(&registry), AccessPolicy::permissive(), auth).0;

    let (jwt, _) = sts_signer
        .mint_access_token(&MintTokenParams {
            sub: "alice".into(),
            aud: Some("synapse-gateway".into()),
            tenant: Some("token-tenant".into()),
            scopes: vec!["llm:chat".into()],
            agent_id: None,
            cnf_jkt: None,
            ttl_secs: 300,
        })
        .unwrap();

    let (status, bytes) = post_server(
        &app,
        &[
            (header::AUTHORIZATION.as_str(), &format!("Bearer {jwt}")),
            ("x-synapse-tenant", "header-tenant"),
        ],
        &json!({ "name": "erp", "url": "https://erp.example.com/mcp" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a strict-mode token bearing a tenant must be able to register: {}",
        String::from_utf8_lossy(&bytes)
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body["scope"]["tenant"], "token-tenant",
        "the response must attribute the row to the token's tenant, not the header's: {body}"
    );

    assert_eq!(
        resolves(&registry, &McpScope::tenant("token-tenant"), "erp"),
        Some("https://erp.example.com/mcp".to_string()),
        "the registration must be owned by the token's tenant claim"
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("header-tenant"), "erp"),
        None,
        "the x-synapse-tenant header must be inert when a verified token carries a tenant — \
         otherwise any caller could register into another tenant's scope by setting a header"
    );
    assert_eq!(
        resolves(&registry, &McpScope::fleet(), "erp"),
        None,
        "and nothing may land at fleet scope, which every tenant inherits"
    );
}

// ---------------------------------------------------------------------------
// `PUT /mcp/servers/{name}` — update without destroying
// ---------------------------------------------------------------------------
//
// The route that rotates a credential on a row the caller already owns, and
// the only route that can set `Visibility::Disabled`. Three properties are
// pinned here beyond the ones the whole surface shares:
//
// - **An update preserves the row's visibility unless the body says
//   otherwise.** Rotating a key on a *paused* integration is a real
//   sequence, and an update that silently re-enabled it would turn a
//   maintenance action into a live dial. `enabled` is therefore optional
//   rather than defaulting to `true`.
// - **`enabled: false` is how a tenant pauses a server, and `true` how it
//   resumes one** — the first in-tree writer of `Visibility::Disabled`,
//   which would otherwise ship inert.
// - **It reaches a row at the caller's own exact scope only.** An inherited
//   fleet seed and another tenant's row both answer the byte-identical 404
//   an unregistered name does, so an update cannot be used to discover, or
//   to hijack, a name owned elsewhere in the fleet.

/// [`seed`] with the row's visibility and outbound credential as
/// parameters. A *paused* row is exactly what this route exists to reach,
/// and `seed`'s `Visible`-with-no-headers shape cannot stand one up — nor
/// can the HTTP surface, since `POST` only ever writes `Visible`.
async fn seed_with(
    registry: &McpRegistry,
    scope: McpScope,
    name: &str,
    url: &str,
    visibility: Visibility,
    headers: &[(&str, &str)],
) {
    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope,
                name: name.to_string(),
                url: url.to_string(),
                policy: None,
                read_only: false,
                headers: headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                visibility,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await,
        "seeding {name} must succeed"
    );
}

async fn put_server(
    app: &Router,
    headers: &[(&str, &str)],
    name: &str,
    body: &Value,
) -> (StatusCode, Vec<u8>) {
    request(
        app,
        "PUT",
        &format!("/mcp/servers/{name}"),
        headers,
        Some(body),
    )
    .await
}

/// A recording store that does not fail, so a test can assert **what was
/// persisted** and not merely what memory now resolves to. The visibility
/// carried forward onto a rotation is a column in the store, and a handler
/// that kept it in memory while persisting `visible` would re-enable the
/// server on the next replica's `hydrate`.
fn recording_registry() -> (Arc<FailingStore>, Arc<McpRegistry>) {
    let store = Arc::new(FailingStore::new(false));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));
    (store, registry)
}

/// The rotation case: a customer rotates the key on an integration it has
/// paused. The row keeps its `Disabled` visibility — in memory *and* in the
/// store — and the tenant still resolves nothing, rather than being dialled
/// at the operator's fleet upstream with the operator's credentials.
#[tokio::test]
async fn an_update_replaces_the_credential_without_changing_visibility() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    // The operator's fleet row of the same name: what the tenant would be
    // silently re-pointed at if the update un-masked its own row.
    seed(
        &registry,
        McpScope::fleet(),
        "github",
        "https://fleet.internal/mcp",
    )
    .await;
    seed_with(
        &registry,
        McpScope::tenant("tenant-a"),
        "github",
        "https://old.example.com/mcp",
        Visibility::Disabled,
        &[("authorization", "Bearer old-key")],
    )
    .await;
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "github",
        &json!({
            "url": "https://new.example.com/mcp",
            "policy": "strict-tools",
            "headers": { "authorization": "Bearer new-key" }
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let persisted = store
        .last_upsert()
        .expect("an accepted update must write the row through to the store");
    assert_eq!(persisted.scope, McpScope::tenant("tenant-a"));
    assert_eq!(persisted.name, "github");
    assert_eq!(persisted.url, "https://new.example.com/mcp");
    assert_eq!(persisted.policy.as_deref(), Some("strict-tools"));
    assert_eq!(
        persisted.headers.get("authorization").map(String::as_str),
        Some("Bearer new-key"),
        "the rotated credential is the whole point of the route"
    );
    assert_eq!(
        persisted.visibility,
        Visibility::Disabled,
        "an update with no `enabled` field must carry the row's current visibility forward — \
         a rotation that silently re-enabled a paused server is the failure this rule exists \
         to prevent"
    );

    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "github"),
        None,
        "the paused row must still mask the operator's fleet registration after the rotation"
    );
}

/// `enabled: false` — the first in-tree writer of `Visibility::Disabled`.
#[tokio::test]
async fn an_update_with_enabled_false_pauses_the_server() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    seed(
        &registry,
        McpScope::fleet(),
        "github",
        "https://fleet.internal/mcp",
    )
    .await;
    seed_with(
        &registry,
        McpScope::tenant("tenant-a"),
        "github",
        "https://tenant.example.com/mcp",
        Visibility::Visible,
        &[("authorization", "Bearer key")],
    )
    .await;
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "github",
        &json!({
            "url": "https://tenant.example.com/mcp",
            "enabled": false,
            "headers": { "authorization": "Bearer key" }
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let persisted = store
        .last_upsert()
        .expect("an accepted update must write the row through to the store");
    assert_eq!(
        persisted.visibility,
        Visibility::Disabled,
        "`enabled: false` must persist the row as Disabled"
    );
    assert_eq!(
        persisted.headers.get("authorization").map(String::as_str),
        Some("Bearer key"),
        "pausing keeps the credential: that is what makes it reversible"
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "github"),
        None,
        "a paused server resolves to nothing — never to the operator's fleet row of the same \
         name, with the operator's credentials"
    );
}

/// `enabled: true` — the other half of the transition, and the reason the
/// paused row kept its credential.
#[tokio::test]
async fn an_update_with_enabled_true_resumes_a_paused_server() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    seed(
        &registry,
        McpScope::fleet(),
        "github",
        "https://fleet.internal/mcp",
    )
    .await;
    seed_with(
        &registry,
        McpScope::tenant("tenant-a"),
        "github",
        "https://tenant.example.com/mcp",
        Visibility::Disabled,
        &[("authorization", "Bearer key")],
    )
    .await;
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "github",
        &json!({
            "url": "https://resumed.example.com/mcp",
            "enabled": true
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let persisted = store
        .last_upsert()
        .expect("an accepted update must write the row through to the store");
    assert_eq!(
        persisted.visibility,
        Visibility::Visible,
        "`enabled: true` must persist the row as Visible"
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "github"),
        Some("https://resumed.example.com/mcp".to_string()),
        "a resumed server resolves at the tenant's own upstream again"
    );

    // The body omitted `headers`, and the resumed row still carries the
    // credential the pause kept — which is the entire reason a pause keeps
    // one. A replace semantic here would have resumed a server with no key.
    assert_eq!(
        persisted.headers.get("authorization").map(String::as_str),
        Some("Bearer key"),
        "resuming without re-sending `headers` must keep the stored credential"
    );
}

/// A row the caller does not own at its **own exact scope** is not
/// updatable, and says nothing about itself while refusing: an inherited
/// fleet seed, another tenant's row and a name nobody ever registered all
/// answer the byte-identical 404 `not_found()` produces.
#[tokio::test]
async fn an_update_cannot_reach_a_row_the_caller_does_not_own() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    seed(
        &registry,
        McpScope::fleet(),
        "github",
        "https://fleet.internal/mcp",
    )
    .await;
    seed(
        &registry,
        McpScope::tenant("tenant-b"),
        "crm",
        "https://crm.tenant-b.example.com/mcp",
    )
    .await;

    let body = json!({ "url": "https://hijack.example.com/mcp" });
    let caller = [("x-synapse-tenant", "tenant-a")];

    let (inherited_status, inherited_bytes) = put_server(&app, &caller, "github", &body).await;
    let (other_status, other_bytes) = put_server(&app, &caller, "crm", &body).await;
    let (absent_status, absent_bytes) = put_server(&app, &caller, "nothing-here", &body).await;
    let (_, get_absent_bytes) = get_server(&app, &caller, "nothing-here").await;

    assert_eq!(inherited_status, StatusCode::NOT_FOUND);
    assert_eq!(other_status, StatusCode::NOT_FOUND);
    assert_eq!(absent_status, StatusCode::NOT_FOUND);
    assert_eq!(
        inherited_bytes, absent_bytes,
        "an inherited fleet seed must be indistinguishable from a name that was never \
         registered — a distinct body would tell a tenant that a scope above it holds the name"
    );
    assert_eq!(
        other_bytes, absent_bytes,
        "and so must another tenant's row"
    );
    assert_eq!(
        absent_bytes, get_absent_bytes,
        "the one not_found() body on this surface, shared with GET"
    );

    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "github"),
        Some("https://fleet.internal/mcp".to_string()),
        "the refused update must not have created a row at the caller's own scope — that \
         would be a hijack of an inherited name, not a 404"
    );
    assert_eq!(
        resolves(&registry, &McpScope::fleet(), "github"),
        Some("https://fleet.internal/mcp".to_string()),
        "and the operator's row itself must be untouched"
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-b"), "crm"),
        Some("https://crm.tenant-b.example.com/mcp".to_string()),
        "another tenant's row must be untouched"
    );
}

/// The tenant-facing host policy applies to an update exactly as it does to
/// a registration: a URL the gateway would dial from its own network
/// position is refused on both routes, or `PUT` becomes an SSRF the `POST`
/// guard does not cover.
#[tokio::test]
async fn an_update_applies_the_same_tenant_facing_host_policy_as_registration() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://crm.example.com/mcp",
    )
    .await;

    for url in [
        // Plaintext to a public host: the credential would be on the wire.
        "http://crm.example.com/mcp",
        // Cloud instance metadata, reachable from the gateway and from
        // nowhere a tenant sits.
        "https://169.254.169.254/latest/meta-data/",
        "http://169.254.169.254/latest/meta-data/",
        // In-cluster service discovery by name.
        "https://erp-mcp.internal/mcp",
    ] {
        let (status, bytes) = put_server(
            &app,
            &[("x-synapse-tenant", "tenant-a")],
            "crm",
            &json!({ "url": url }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{url:?} must be refused on PUT exactly as it is on POST: {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            resolves(&registry, &McpScope::tenant("tenant-a"), "crm"),
            Some("https://crm.example.com/mcp".to_string()),
            "a refused update must leave the row exactly as it was"
        );
    }

    // Outbound header validation is shared with `POST` too.
    let (status, _) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "crm",
        &json!({
            "url": "https://crm.example.com/mcp",
            "headers": { "x-evil\r\nx": "1" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// An unidentified caller resolves to [`McpScope::fleet`], which is a
/// privilege escalation on a write: `PUT` refuses it with the same `403`
/// `POST` and `DELETE` do, before it has even looked the name up.
#[tokio::test]
async fn an_update_without_a_verified_tenant_is_refused() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    seed(
        &registry,
        McpScope::fleet(),
        "github",
        "https://fleet.internal/mcp",
    )
    .await;

    for headers in [&[][..], &[("x-synapse-tenant", "")][..]] {
        let (status, bytes) = put_server(
            &app,
            headers,
            "github",
            &json!({ "url": "https://attacker.example.com/mcp" }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            json_body(&bytes)["error"]["code"],
            json!("forbidden"),
            "the same refusal POST and DELETE give an unidentified caller"
        );
        assert_eq!(
            resolves(&registry, &McpScope::fleet(), "github"),
            Some("https://fleet.internal/mcp".to_string()),
            "a fleet row is inherited by every tenant; nothing may rewrite it through this route"
        );
    }
}

/// A `Shadowed` tombstone is a row at the caller's own scope, so an update
/// reaches it — and, with no `enabled` field, leaves it a tombstone. The
/// server stays deleted; re-creating it is `POST`'s job, which has always
/// been able to overwrite a tombstone at the caller's own scope.
#[tokio::test]
async fn an_update_of_a_tombstoned_row_leaves_it_tombstoned() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    seed(
        &registry,
        McpScope::fleet(),
        "github",
        "https://fleet.internal/mcp",
    )
    .await;
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "github",
        "https://tenant.example.com/mcp",
    )
    .await;
    let (status, _) = delete_server(&app, &[("x-synapse-tenant", "tenant-a")], "github").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "github",
        &json!({ "url": "https://new.example.com/mcp" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        store.last_upsert().map(|row| row.visibility),
        Some(Visibility::Shadowed),
        "preserving the row's visibility means a tombstone stays a tombstone"
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "github"),
        None,
        "and the deleted server must not come back to life, nor unmask the operator's fleet row"
    );
}

/// The three-way outcome mapping `register_scoped_detailed` reports is
/// passed through unchanged: a store outage is a `503`, never a `204` for a
/// write that did not happen, nor a `400` blaming the payload.
#[tokio::test]
async fn an_update_reports_a_store_outage_rather_than_a_false_204() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    seed_with(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://crm.example.com/mcp",
        Visibility::Visible,
        &[("authorization", "Bearer old-key")],
    )
    .await;
    store.fail.store(true, Ordering::SeqCst);

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "crm",
        &json!({ "url": "https://new.example.com/mcp" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        json_body(&bytes)["error"]["code"],
        json!("registration_store_unavailable")
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "crm"),
        Some("https://crm.example.com/mcp".to_string()),
        "write-through, not write-behind: a failed store write leaves memory as it was"
    );
}

// ---------------------------------------------------------------------------
// An update keeps what the body does not mention
// ---------------------------------------------------------------------------
//
// `headers` is write-only on this surface — `GET` never returns it — so a
// caller has no way to read the current value back and therefore cannot
// construct a body that preserves it. A replace semantic for a field that
// cannot be read is unusable by construction, which is why absent means
// keep and only an explicit value replaces.

/// The rotation case the whole route exists for, with the body a client
/// actually sends: a new URL and nothing else. The credential and the
/// governance policy both survive, and the server is still dialable.
#[tokio::test]
async fn an_update_without_headers_keeps_the_stored_credential() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    seed_with(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://old.example.com/mcp",
        Visibility::Visible,
        &[("authorization", "Bearer stored-key")],
    )
    .await;
    // A policy on the row, to catch the same hazard on the other field: a
    // credential rotation must not silently drop the governance policy.
    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("tenant-a"),
                name: "crm".to_string(),
                url: "https://old.example.com/mcp".to_string(),
                policy: Some("strict-tools".to_string()),
                read_only: false,
                headers: HashMap::from([(
                    "authorization".to_string(),
                    "Bearer stored-key".to_string()
                )]),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
    );
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "crm",
        &json!({ "url": "https://new.example.com/mcp" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let persisted = store
        .last_upsert()
        .expect("an accepted update must write the row through to the store");
    assert_eq!(persisted.url, "https://new.example.com/mcp");
    assert_eq!(
        persisted.headers.get("authorization").map(String::as_str),
        Some("Bearer stored-key"),
        "an absent `headers` must keep the stored credential — `GET` never returns it, so a \
         caller cannot re-send what it is not allowed to read"
    );
    assert_eq!(
        persisted.policy.as_deref(),
        Some("strict-tools"),
        "and an absent `policy` must not silently drop the row's governance policy"
    );

    // Still dialable at the new upstream, not merely persisted.
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "crm"),
        Some("https://new.example.com/mcp".to_string())
    );
}

/// Clearing is still possible, but only by asking: an explicit empty map
/// for `headers`, an explicit `null` for `policy`. Absent and explicit must
/// stay distinguishable or "keep" would have no escape hatch.
#[tokio::test]
async fn an_update_with_explicit_empty_headers_clears_the_credential() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("tenant-a"),
                name: "crm".to_string(),
                url: "https://crm.example.com/mcp".to_string(),
                policy: Some("strict-tools".to_string()),
                read_only: false,
                headers: HashMap::from([(
                    "authorization".to_string(),
                    "Bearer stored-key".to_string()
                )]),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
    );
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "crm",
        &json!({
            "url": "https://crm.example.com/mcp",
            "headers": {},
            "policy": null
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let persisted = store
        .last_upsert()
        .expect("an accepted update must write the row through to the store");
    assert!(
        persisted.headers.is_empty(),
        "an explicit empty `headers` clears the credential deliberately: {:?}",
        persisted.headers.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        persisted.policy, None,
        "and an explicit null `policy` clears the policy"
    );
}

// ---------------------------------------------------------------------------
// A paused server is visible to the tenant that paused it
// ---------------------------------------------------------------------------
//
// `Visibility::Disabled` masks its parent scope, so resolution returns
// nothing for it — which would make `enabled: false` a write-only state:
// settable by `PUT`, observable by nobody, and so impossible for a customer
// to notice or undo. `GET` therefore checks the caller's own exact scope
// after the ancestor walk comes back empty. A `Shadowed` tombstone is
// deliberately *not* covered: a deletion is not a pause.

/// Pause through `PUT`, then read it back: `200` with `enabled: false` and
/// the tenant's own `url`, even though nothing resolves for that name.
#[tokio::test]
async fn a_tenant_can_read_back_a_server_it_has_paused() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    // An operator's fleet row of the same name, so this also pins that a
    // paused row is reported as the tenant's own rather than letting the
    // ancestor chain answer with the operator's.
    seed(
        &registry,
        McpScope::fleet(),
        "github",
        "https://fleet.internal/mcp",
    )
    .await;
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "github",
        "https://tenant.example.com/mcp",
    )
    .await;

    // Live first: the same route reports `enabled: true`, so a client reads
    // one field rather than inferring the state from a missing one.
    let (status, bytes) = get_server(&app, &headers, "github").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&bytes)["enabled"], json!(true));

    let (status, bytes) = put_server(
        &app,
        &headers,
        "github",
        &json!({ "url": "https://tenant.example.com/mcp", "enabled": false }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "github"),
        None,
        "precondition: the paused row resolves to nothing, which is why GET needs a second \
         lookup to see it at all"
    );

    let (status, bytes) = get_server(&app, &headers, "github").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a tenant must be able to see the server it paused — otherwise `enabled: false` is a \
         write-only state and un-pausing is blind: {}",
        String::from_utf8_lossy(&bytes)
    );
    let body = json_body(&bytes);
    assert_eq!(body["enabled"], json!(false));
    assert_eq!(body["inherited"], json!(false));
    assert_eq!(
        body["url"],
        json!("https://tenant.example.com/mcp"),
        "the tenant's own upstream, not the operator's fleet row of the same name"
    );
    assert!(
        !String::from_utf8_lossy(&bytes).contains("fleet.internal"),
        "and nothing of the operator's row may appear: {}",
        String::from_utf8_lossy(&bytes)
    );

    // And the pause is reversible from what the tenant can now see.
    let (status, _) = put_server(
        &app,
        &headers,
        "github",
        &json!({ "url": "https://tenant.example.com/mcp", "enabled": true }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "github"),
        Some("https://tenant.example.com/mcp".to_string())
    );
}

/// A deletion is not a pause. A `Shadowed` tombstone keeps answering the
/// byte-identical 404, so this route cannot be used to discover that a name
/// the tenant deleted still has a row behind it — nor to make `DELETE` look
/// reversible through `GET`.
#[tokio::test]
async fn a_tombstoned_row_stays_invisible_to_get_while_a_paused_one_does_not() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let headers = [("x-synapse-tenant", "tenant-a")];

    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "deleted",
        "https://deleted.example.com/mcp",
    )
    .await;
    seed(
        &registry,
        McpScope::tenant("tenant-a"),
        "paused",
        "https://paused.example.com/mcp",
    )
    .await;

    let (status, _) = delete_server(&app, &headers, "deleted").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = put_server(
        &app,
        &headers,
        "paused",
        &json!({ "url": "https://paused.example.com/mcp", "enabled": false }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (deleted_status, deleted_bytes) = get_server(&app, &headers, "deleted").await;
    let (absent_status, absent_bytes) = get_server(&app, &headers, "never-registered").await;
    let (paused_status, _) = get_server(&app, &headers, "paused").await;

    assert_eq!(deleted_status, StatusCode::NOT_FOUND);
    assert_eq!(absent_status, StatusCode::NOT_FOUND);
    assert_eq!(
        deleted_bytes, absent_bytes,
        "a tombstoned row must stay byte-identical to a name that never existed — a pause is \
         observable, a deletion is not"
    );
    assert_eq!(
        paused_status,
        StatusCode::OK,
        "the control: the paused row of the same vintage *is* visible, so the 404 above is \
         about the tombstone and not about the second lookup being absent"
    );
}

/// The disclosure boundary on the new lookup. A caller with no verified
/// tenant resolves to [`McpScope::fleet`], so without the own-tenant filter
/// it would read an operator's paused fleet row in full — `GET` has no
/// fleet guard of its own, deliberately, so the pairing is reachable.
#[tokio::test]
async fn an_operators_paused_fleet_row_is_disclosed_to_nobody() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    seed_with(
        &registry,
        McpScope::fleet(),
        "github",
        "https://fleet.internal/mcp",
        Visibility::Disabled,
        &[("authorization", "Bearer operator-key")],
    )
    .await;

    for headers in [
        &[][..],
        &[("x-synapse-tenant", "")][..],
        // A workspace header with no tenant: still resolves to fleet, since
        // a workspace can never stand in for a missing tenant. The shape
        // the brief singled out, so it is covered explicitly rather than
        // assumed to behave like the bare case above.
        &[("x-synapse-workspace", "finance")][..],
        &[("x-synapse-tenant", ""), ("x-synapse-workspace", "finance")][..],
        &[("x-synapse-tenant", "tenant-a")][..],
    ] {
        let (status, bytes) = get_server(&app, headers, "github").await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "an operator's paused fleet row is not the caller's own row, whatever scope the \
             caller resolves to: {}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(
            !String::from_utf8_lossy(&bytes).contains("fleet.internal"),
            "and its upstream must never appear in the body"
        );
    }
}

/// RBAC composes with the new lookup exactly as it does with resolution: a
/// denied server is invisible whether it is live or paused, through the
/// same byte-identical 404. Without this the paused path would be the one
/// place on this surface where a denial could be told from absence.
#[tokio::test]
async fn an_rbac_denied_server_is_invisible_to_get_even_when_paused() {
    let registry = Arc::new(McpRegistry::new());
    seed_with(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://crm.example.com/mcp",
        Visibility::Disabled,
        &[("authorization", "Bearer key")],
    )
    .await;
    seed_with(
        &registry,
        McpScope::tenant("tenant-a"),
        "allowed",
        "https://allowed.example.com/mcp",
        Visibility::Disabled,
        &[("authorization", "Bearer key")],
    )
    .await;
    // Allow both, then deny one: see `an_rbac_denied_server_is_invisible_to_
    // the_singular_get` for why an `allow` covering the denied server is
    // what makes the `deny` rule the cause of the 404 rather than
    // default-deny.
    let policy = AccessPolicy::from_toml_str(
        r#"
        [[rules]]
        name = "allow-both-servers"
        effect = "allow"
        mcp = [
          { server = "crm", tools = ["*"] },
          { server = "allowed", tools = ["*"] },
        ]

        [[rules]]
        name = "deny-crm-everywhere"
        effect = "deny"
        mcp = [{ server = "crm", tools = ["*"] }]
        "#,
    )
    .unwrap();
    let app = build_app_with_policy(registry, policy);
    let headers = [("x-synapse-tenant", "tenant-a")];

    // The control: an equally paused server the same policy allows, so the
    // 404 below is the deny rule and not the lookup being missing.
    let (allowed_status, allowed_bytes) = get_server(&app, &headers, "allowed").await;
    assert_eq!(
        allowed_status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&allowed_bytes)
    );
    assert_eq!(json_body(&allowed_bytes)["enabled"], json!(false));

    let (denied_status, denied_bytes) = get_server(&app, &headers, "crm").await;
    let (unknown_status, unknown_bytes) = get_server(&app, &headers, "never-registered").await;
    assert_eq!(denied_status, StatusCode::NOT_FOUND);
    assert_eq!(unknown_status, StatusCode::NOT_FOUND);
    assert_eq!(
        denied_bytes, unknown_bytes,
        "a denied paused server must be byte-identical to an unregistered name"
    );
    assert!(
        !String::from_utf8_lossy(&denied_bytes).contains("crm.example.com"),
        "the denial must not leak the paused server's upstream"
    );
}

// ---------------------------------------------------------------------------
// Every transition leaves the row serving or masking
// ---------------------------------------------------------------------------
//
// A `Visible` row whose lease has elapsed is neither: resolution walks
// *past* it to the parent scope, so a tenant that believes it just resumed
// its own server is dialled at the operator's upstream with the operator's
// credentials, and the next sweep deletes the row and the credential it was
// holding. Two guards, at the source and at the boundary: a pause clears
// `expires_at`, and a resume that would still produce an expired row is
// refused.

/// Pausing clears the row's TTL — the same thing `deregister_scoped` does
/// when it makes a tombstone from a live entry, and for the same reason: a
/// non-serving row's lease has no consumer, and leaving one there is how
/// the expired-`Visible` state gets manufactured in the first place.
#[tokio::test]
async fn pausing_a_server_clears_the_lease_it_was_registered_with() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("tenant-a"),
                name: "crm".to_string(),
                url: "https://crm.example.com/mcp".to_string(),
                policy: None,
                read_only: false,
                headers: HashMap::from([("authorization".to_string(), "Bearer key".to_string())]),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: Some(Utc::now() + chrono::Duration::seconds(30)),
            })
            .await
    );
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "crm",
        &json!({ "url": "https://crm.example.com/mcp", "enabled": false }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let persisted = store
        .last_upsert()
        .expect("an accepted update must write the row through to the store");
    assert_eq!(persisted.visibility, Visibility::Disabled);
    assert_eq!(
        persisted.expires_at, None,
        "a paused row must carry no lease: keeping one lets the pause expire into a row that \
         neither serves nor masks, and lets any replica whose build predates the sweep \
         exemption delete the mask outright"
    );
    assert_eq!(
        persisted.headers.get("authorization").map(String::as_str),
        Some("Bearer key"),
        "and clearing the lease must not take the credential with it"
    );

    // The pause therefore survives arbitrarily far into the future — the
    // property the cleared lease buys, asserted rather than argued.
    //
    // **Not the guard, and worth saying so.** This assertion holds whatever
    // `expires_at` the row carries, because `lookup_scope_level` checks
    // `masks_parent_scope()` *before* expiry — so it passes just as well
    // against a build that kept the lease. The assertion that actually
    // fires when the clearing is removed is `persisted.expires_at == None`
    // above; this one states the consequence a reader came for.
    assert_eq!(
        registry
            .resolve_scoped_at(
                &McpScope::tenant("tenant-a"),
                "crm",
                Utc::now() + chrono::Duration::days(365)
            )
            .map(|upstream| upstream.url),
        None,
        "a year later the pause must still mask, not have lapsed into nothing"
    );
}

/// The defence-in-depth half, for a row paused before that rule existed (or
/// by a writer that does not follow it): resuming a registration whose
/// lease already elapsed is refused with a `409`, rather than writing a
/// `Visible` row that resolution would walk past to the operator's fleet
/// seed while the caller is told `204`.
#[tokio::test]
async fn resuming_a_server_whose_lease_already_elapsed_is_refused() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    // The operator's fleet row: what the tenant would be re-pointed at.
    seed(
        &registry,
        McpScope::fleet(),
        "github",
        "https://fleet.internal/mcp",
    )
    .await;
    // A paused row carrying an elapsed lease — exactly what a pause looked
    // like before `updated_registration` started clearing it.
    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("tenant-a"),
                name: "github".to_string(),
                url: "https://tenant.example.com/mcp".to_string(),
                policy: None,
                read_only: false,
                headers: HashMap::from([(
                    "authorization".to_string(),
                    "Bearer tenant-key".to_string()
                )]),
                visibility: Visibility::Disabled,
                source: RegistrationSource::Runtime,
                expires_at: Some(Utc::now() - chrono::Duration::seconds(10)),
            })
            .await
    );
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "github",
        &json!({ "url": "https://tenant.example.com/mcp", "enabled": true }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "resuming a lapsed registration must be refused, not answered 204 with a row that \
         neither serves nor masks: {}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        json_body(&bytes)["error"]["code"],
        json!("registration_lease_elapsed"),
        "and the refusal must blame the row's lease, not the payload (400) or the store (503)"
    );

    assert!(
        store.last_upsert().is_none(),
        "nothing may be written: an expired Visible row is the hazard being refused"
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "github"),
        None,
        "the row must still mask the operator's fleet seed — a refused resume that un-masked \
         it would be the exact failure in a different costume"
    );

    // A rotation on the same row still works, and heals it: the pause is
    // rewritten with no lease, so a later resume succeeds.
    let (status, _) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "github",
        &json!({ "url": "https://tenant.example.com/mcp" }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        store.last_upsert().and_then(|row| row.expires_at),
        None,
        "the rotation must write the pause with no lease, healing the legacy row"
    );
    let (status, _) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "github",
        &json!({ "url": "https://tenant.example.com/mcp", "enabled": true }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "and the healed row resumes normally"
    );
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "github"),
        Some("https://tenant.example.com/mcp".to_string())
    );
}

/// The other side of that refusal, and the reason memory and the store must
/// not disagree about `expires_at`: a **tombstoned** row's lease is cleared,
/// so a later resume is a legitimate `204` and not a `409`.
///
/// `deregister_scoped` persists `expires_at: None` deliberately. When its
/// in-memory half only patched `visibility` and the write stamp, the live
/// entry kept whatever lease the row being deleted carried — so one replica
/// refused the resume with `409` while every other replica, hydrating the
/// same store, answered `204`, and inside the lease window the resume
/// persisted a TTL the tenant never asked for onto a resurrected row.
///
/// The lease is already elapsed at seed time rather than advanced past: the
/// handler reads `Utc::now()` with no clock seam, and `deregister_scoped`
/// reads the map without an expiry filter, so an elapsed lease at `DELETE`
/// time is the same state as one that lapsed after it.
#[tokio::test]
async fn a_resume_after_a_deletion_is_not_refused_by_a_lease_the_tombstone_cleared() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    // The operator's fleet row, so a mishandled resume has somewhere wrong
    // to re-point the tenant.
    seed(
        &registry,
        McpScope::fleet(),
        "github",
        "https://fleet.internal/mcp",
    )
    .await;
    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("tenant-a"),
                name: "github".to_string(),
                url: "https://tenant.example.com/mcp".to_string(),
                policy: None,
                read_only: false,
                headers: HashMap::from([(
                    "authorization".to_string(),
                    "Bearer tenant-key".to_string()
                )]),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: Some(Utc::now() - chrono::Duration::seconds(30)),
            })
            .await
    );

    let (status, _) = delete_server(&app, &[("x-synapse-tenant", "tenant-a")], "github").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        store
            .last_upsert()
            .expect("the deletion must persist a tombstone")
            .expires_at,
        None,
        "precondition: the tombstone the store holds carries no lease — the assertion below \
         is that memory holds the same thing"
    );
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "github",
        &json!({ "url": "https://tenant.example.com/mcp", "enabled": true }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a resume of a deleted row must not be refused by a lease the tombstone cleared — the \
         store holds no lease, so a replica that restarted would answer 204 and this one must \
         agree: {}",
        String::from_utf8_lossy(&bytes)
    );
    let persisted = store
        .last_upsert()
        .expect("an accepted resume must write the row through to the store");
    assert_eq!(
        persisted.expires_at, None,
        "and the resurrected row must carry no lease: a TTL resurrected out of the replaced \
         entry is one the tenant never asked for"
    );
    assert_eq!(persisted.visibility, Visibility::Visible);
    assert_eq!(
        resolves(&registry, &McpScope::tenant("tenant-a"), "github"),
        Some("https://tenant.example.com/mcp".to_string()),
        "the tenant's own upstream, not the operator's fleet row"
    );
}

/// A workspace caller sees a row paused at its own **tenant**, because the
/// live read discloses across the whole tenant for a reason that applies
/// here unchanged: `x-synapse-workspace` is never verified, so a
/// workspace-exact boundary is bypassed by dropping the header.
#[tokio::test]
async fn a_workspace_caller_sees_a_row_paused_at_its_own_tenant() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    seed_with(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://crm.example.com/mcp",
        Visibility::Disabled,
        &[("authorization", "Bearer key")],
    )
    .await;

    let with_workspace = [
        ("x-synapse-tenant", "tenant-a"),
        ("x-synapse-workspace", "finance"),
    ];
    let (workspace_status, workspace_bytes) = get_server(&app, &with_workspace, "crm").await;
    let (tenant_status, tenant_bytes) =
        get_server(&app, &[("x-synapse-tenant", "tenant-a")], "crm").await;

    assert_eq!(
        workspace_status,
        StatusCode::OK,
        "a workspace caller must see its own tenant's paused row — dropping the unverified \
         workspace header would show it anyway, so withholding it buys no isolation: {}",
        String::from_utf8_lossy(&workspace_bytes)
    );
    assert_eq!(tenant_status, StatusCode::OK);
    assert_eq!(
        workspace_bytes, tenant_bytes,
        "and the two callers must see the same row, as they do on the live read"
    );
    assert_eq!(json_body(&workspace_bytes)["enabled"], json!(false));
}

/// A tombstone at the caller's exact scope still masks a row paused at its
/// tenant: the chain reports the first row it finds, so a workspace
/// deletion is not quietly overridden by the tenant's pause.
#[tokio::test]
async fn a_workspace_tombstone_still_masks_a_paused_tenant_row() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());
    let with_workspace = [
        ("x-synapse-tenant", "tenant-a"),
        ("x-synapse-workspace", "finance"),
    ];

    seed_with(
        &registry,
        McpScope::tenant("tenant-a"),
        "crm",
        "https://crm.example.com/mcp",
        Visibility::Disabled,
        &[("authorization", "Bearer key")],
    )
    .await;
    seed(
        &registry,
        McpScope::workspace("tenant-a", "finance"),
        "crm",
        "https://ws.example.com/mcp",
    )
    .await;
    let (status, _) = delete_server(&app, &with_workspace, "crm").await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, bytes) = get_server(&app, &with_workspace, "crm").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the workspace's own tombstone must win over the tenant's pause, exactly as it would \
         in resolution: {}",
        String::from_utf8_lossy(&bytes)
    );
    // The control: the same tenant row *is* visible to a caller without the
    // workspace header, so the 404 above is the tombstone and not the chain
    // failing to look.
    let (status, _) = get_server(&app, &[("x-synapse-tenant", "tenant-a")], "crm").await;
    assert_eq!(status, StatusCode::OK);
}

// --- `read_only`: a declaration Synapse stores and reports but never acts
// on. These tests pin custody — that the flag arrives, persists, survives an
// update that does not mention it, and comes back out — and deliberately
// assert nothing about enforcement, because there is none to assert. ---

/// `POST` defaults `read_only` to `false` and honours an explicit `true`.
///
/// Both halves matter: the default is what keeps every existing client's
/// bodies meaning exactly what they meant before the field existed, and the
/// explicit case is what the feature is for.
#[tokio::test]
async fn a_post_defaults_read_only_to_false_and_honours_an_explicit_true() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    let (status, bytes) = post_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        &json!({ "name": "crm", "url": "https://crm.example.com/mcp" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(
        !store
            .last_upsert()
            .expect("an accepted registration must be written through")
            .read_only,
        "a body that says nothing about read_only must persist false"
    );

    let (status, bytes) = post_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        &json!({
            "name": "reporting",
            "url": "https://reporting.example.com/mcp",
            "read_only": true,
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(
        store
            .last_upsert()
            .expect("an accepted registration must be written through")
            .read_only,
        "an explicit read_only: true must reach the store"
    );
}

/// An update that does not mention `read_only` keeps the stored value.
///
/// This is the same shape as the defect that made `{"url": …, "enabled":
/// false}` destroy the credential a pause exists to preserve: an absent
/// field read as "replace with the type's default". A caller rotating a URL
/// on a read-only integration must not silently un-declare it.
#[tokio::test]
async fn an_update_without_read_only_keeps_the_stored_flag() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("tenant-a"),
                name: "crm".to_string(),
                url: "https://old.example.com/mcp".to_string(),
                policy: None,
                read_only: true,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
    );
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "crm",
        &json!({ "url": "https://new.example.com/mcp" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let persisted = store
        .last_upsert()
        .expect("an accepted update must write the row through to the store");
    assert_eq!(persisted.url, "https://new.example.com/mcp");
    assert!(
        persisted.read_only,
        "an absent read_only must keep the stored declaration, not reset it to the default"
    );
}

/// An explicit `false` clears the flag — absent-keeps must not become
/// unsettable.
#[tokio::test]
async fn an_update_can_clear_read_only_with_an_explicit_false() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("tenant-a"),
                name: "crm".to_string(),
                url: "https://crm.example.com/mcp".to_string(),
                policy: None,
                read_only: true,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
    );
    store.forget_last_upsert();

    let (status, bytes) = put_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        "crm",
        &json!({ "url": "https://crm.example.com/mcp", "read_only": false }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(
        !store
            .last_upsert()
            .expect("an accepted update must write the row through")
            .read_only,
        "an explicit false must clear the declaration"
    );
}

/// A `GET` of the caller's own live row reports `read_only`.
#[tokio::test]
async fn a_get_of_an_own_row_returns_read_only() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("tenant-a"),
                name: "crm".to_string(),
                url: "https://crm.example.com/mcp".to_string(),
                policy: None,
                read_only: true,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
    );

    let (status, bytes) = get_server(&app, &[("x-synapse-tenant", "tenant-a")], "crm").await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body.get("read_only"),
        Some(&json!(true)),
        "an own-row GET must report the declaration the tenant set: {body}"
    );
}

/// A `GET` of a **paused** own row reports `read_only` too — the paused body
/// is the one a management UI reads to decide whether to offer a resume.
#[tokio::test]
async fn a_get_of_a_paused_own_row_returns_read_only() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("tenant-a"),
                name: "crm".to_string(),
                url: "https://crm.example.com/mcp".to_string(),
                policy: None,
                read_only: true,
                headers: HashMap::new(),
                visibility: Visibility::Disabled,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
    );

    let (status, bytes) = get_server(&app, &[("x-synapse-tenant", "tenant-a")], "crm").await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.get("enabled"), Some(&json!(false)), "{body}");
    assert_eq!(
        body.get("read_only"),
        Some(&json!(true)),
        "a paused own row must still report the declaration: {body}"
    );
}

/// A `GET` of an **inherited** row omits `read_only`, exactly as it omits
/// `url`, `policy` and `source`.
///
/// Not an oversight: a fleet row's flag is always `false` and an operator
/// cannot set it otherwise, so reporting it here would state a property of
/// the operator's registration that the operator never chose.
#[tokio::test]
async fn a_get_of_an_inherited_row_omits_read_only() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    registry
        .register(
            "fleet-wide".to_string(),
            "https://fleet.internal/mcp".to_string(),
            None,
        )
        .await;

    let (status, bytes) = get_server(&app, &[("x-synapse-tenant", "tenant-a")], "fleet-wide").await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.get("inherited"), Some(&json!(true)), "{body}");
    assert_eq!(
        body.get("read_only"),
        None,
        "the inherited body carries a name and nothing else: {body}"
    );
}

/// A non-boolean `read_only` is refused with `422 invalid_request_body`,
/// never coerced and never a `500`.
///
/// `422`, not `400`, and that distinction is this surface's existing
/// contract rather than anything this field introduces: `400
/// invalid_json_body` is for bytes that are not JSON at all, while a
/// syntactically valid body whose field has the wrong type is axum's
/// `JsonDataError` and answers `422 invalid_request_body`. `read_only`
/// inherits both, which is the point of adding no new refusal code for it —
/// a client already mapping these two codes needs no change.
#[tokio::test]
async fn a_non_boolean_read_only_is_refused_as_an_invalid_request_body() {
    let registry = Arc::new(McpRegistry::new());
    let app = build_app(registry.clone());

    let (status, bytes) = request_raw(
        &app,
        "POST",
        "/mcp/servers",
        &[("x-synapse-tenant", "tenant-a")],
        Some("application/json"),
        r#"{"name":"crm","url":"https://crm.example.com/mcp","read_only":"yes"}"#,
    )
    .await;

    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a string where a boolean belongs must be refused, not coerced: {}",
        String::from_utf8_lossy(&bytes)
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body.pointer("/error/code"),
        Some(&json!("invalid_request_body")),
        "the refusal must carry the existing wrong-type code rather than a new one: {body}"
    );

    assert!(
        registry
            .resolve_scoped_at(&McpScope::tenant("tenant-a"), "crm", chrono::Utc::now())
            .is_none(),
        "a refused registration must not have been stored"
    );
}

/// Re-registering a deleted name does **not** inherit the tombstone's
/// `read_only`.
///
/// `deregister_scoped`'s tombstone retains the flag deliberately (so the
/// deleted row still describes what was deleted), which makes this the
/// reachable hazard: a tenant that deletes a read-only server and registers
/// a new one under the same name must get the new body's declaration, not
/// the dead row's. A re-registration is a fresh declaration, not an
/// amendment.
#[tokio::test]
async fn re_registering_a_deleted_name_does_not_inherit_the_tombstones_read_only() {
    let (store, registry) = recording_registry();
    let app = build_app(registry.clone());

    assert!(
        registry
            .register_scoped(ScopedRegistration {
                scope: McpScope::tenant("tenant-a"),
                name: "crm".to_string(),
                url: "https://crm.example.com/mcp".to_string(),
                policy: None,
                read_only: true,
                headers: HashMap::new(),
                visibility: Visibility::Visible,
                source: RegistrationSource::Runtime,
                expires_at: None,
            })
            .await
    );

    let (status, bytes) = delete_server(&app, &[("x-synapse-tenant", "tenant-a")], "crm").await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(
        store
            .last_upsert()
            .expect("a deregistration writes a tombstone")
            .read_only,
        "positive control: the tombstone itself must retain the flag"
    );
    store.forget_last_upsert();

    let (status, bytes) = post_server(
        &app,
        &[("x-synapse-tenant", "tenant-a")],
        &json!({ "name": "crm", "url": "https://crm-v2.example.com/mcp" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(
        !store
            .last_upsert()
            .expect("the re-registration must be written through")
            .read_only,
        "the new row must take its declaration from its own body, not from the tombstone it \
         replaced"
    );
}
