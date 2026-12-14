---
sidebar_position: 5
title: Crate API
description: Serve the synapse-a2a registry from your own axum application, rewrite discovery URLs, seed it, and register agents in code.
---

The gateway binary is one user of `synapse-a2a`. The crate provides the registry, the admin and
public discovery axum routers (with optional gateway URL rewriting), and the seeding functions,
so you can serve the same discovery endpoints from your own service.

```toml
[dependencies]
synapse-a2a = "1.0"
```

## Serve the endpoints

```rust
use std::sync::Arc;

use synapse_a2a::{
    a2a_admin_router, a2a_public_router_with_options, seed_from_path, validate_public_base_url,
    A2aPublicOptions, A2aRegistry,
};

async fn app() -> anyhow::Result<axum::Router> {
    let registry = Arc::new(A2aRegistry::new());

    let seed = "config/a2a.toml";
    if std::path::Path::new(seed).exists() {
        seed_from_path(&registry, seed).await?;
    }

    let base = validate_public_base_url("https://gateway.example.com")?;
    let options = A2aPublicOptions {
        rewrite_urls: true,
        public_base_url: Some(base),
        default_https: false,
    };

    Ok(axum::Router::new()
        .merge(a2a_admin_router(registry.clone()))
        .merge(a2a_public_router_with_options(registry, options)))
}
```

- Share one `Arc<A2aRegistry>` between the routers so registrations are visible to discovery.
- The routers are separate, so you can serve `a2a_admin_router` on a private listener and
  only the public router on the public one.
- Call `a2a_public_router(registry)` when you want discovery to return upstream `endpoint_url`,
  `card_url`, and `card` unchanged. Call `a2a_public_router_with_options(registry, options)` with
  `rewrite_urls: true` when your service proxies `/a2a/agents/{id}`:
  - Set `public_base_url` (validated at startup with `validate_public_base_url`) to pin a
    canonical `http://` or `https://` origin.
  - Leave `public_base_url: None` to derive `{scheme}://{authority}` per request from a strictly
    validated `Host` header (or request URI authority). Insert `A2aHttpsExtension` into request
    extensions on TLS connections, or set `default_https: true`, so derived URLs use `https://`.
- `parse_seed_toml` and `seed_from_path` return an error (`Err`) if the file is missing, can't be
  read, isn't valid TOML, or contains an agent with an invalid `id`; check that the file exists
  first, as the gateway does. Agents whose `card_url` can't be fetched (or duplicate `id`s) are
  logged and skipped, as described in [Static seed](./static-seed.md#what-happens-at-startup).
- To seed from agents you already have in memory, call `seed_agents` with a slice of
  `A2aSeedAgent` and your own `reqwest::Client` (`seed_agents` skips entries with an invalid `id`
  with a warning instead of returning an error).

## Register agents in code

```rust
use std::time::Duration;

use synapse_a2a::{is_valid_agent_id, A2aRegistration, A2aRegistry};

fn register(registry: &A2aRegistry, card: serde_json::Value) -> bool {
    assert!(is_valid_agent_id("invoice-agent"));
    registry.try_register(A2aRegistration {
        id: "invoice-agent".into(),
        name: "Invoice agent".into(),
        description: "Extracts line items from invoices".into(),
        endpoint_url: "http://invoice-svc.internal:8000/a2a".into(),
        card_url: "http://invoice-svc.internal:8000/.well-known/agent-card.json".into(),
        tags: vec!["finance".into()],
        card,
        ttl: Some(Duration::from_secs(3600)),
        policy: None,
    })
}
```

Pass `policy: Some("strict-pii".into())` to attach an explicit guardrail policy name (`RegisteredA2aAgent`
carries the normalised `policy: Option<String>` back out of `resolve` and `list`).

| Item | Does |
|---|---|
| `is_valid_agent_id(&str) -> bool` | Checks that an id is `1..=128` ASCII `[A-Za-z0-9._-]` bytes and neither `.` nor `..`. |
| `validate_public_base_url(&str) -> anyhow::Result<String>` | Validates an `http://` or `https://` base URL (non-empty host, no userinfo, query, fragment, or backslash) and trims trailing `/`. |
| `try_register(A2aRegistration) -> bool` | Inserts the agent; returns `false`, and changes nothing, if `id` is invalid or already present. |
| `deregister(&str)` | Removes an agent; does nothing if the id is absent. |
| `resolve(&str) -> Option<RegisteredA2aAgent>` | Looks up an unexpired agent (retaining its upstream `endpoint_url` and `policy`). |
| `list() -> Vec<RegisteredA2aAgent>` | Every unexpired agent. |

`resolve` and `list` drop expired entries as they go. The registry is synchronous and safe to
share between threads; no lock is held across an `.await`.

The wire types are exported too: `RegisterA2aAgentRequest`, `A2aCatalog`, `A2aCatalogEntry`
and `A2aResolveResponse`, all `serde` types, so a client can deserialise the gateway's
responses with them. The full API is on [docs.rs](https://docs.rs/synapse-a2a).
