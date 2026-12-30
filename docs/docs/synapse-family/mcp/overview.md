---
sidebar_position: 1
title: synapse-mcp
description: Governed MCP tool gateway in synapse-gateway and standalone Streamable HTTP MCP library crate (synapse-mcp).
---

Synapse governs [Model Context Protocol](https://modelcontextprotocol.io/) (MCP) tool servers
built on [`rmcp`](https://docs.rs/rmcp) 2.2, the official Rust MCP SDK. Callers speak Streamable
HTTP MCP to `/mcp/{server}` while Synapse keeps upstream server URLs and backend API credentials
private, stamps verified tenant and workload identity, and enforces policy before and after tool
execution.

## When to use it {#when-to-use-it}

MCP runs in two deployment modes in Synapse:

1. **Built into `synapse-gateway` (multi-tenant Agent Gateway)**:
   - Seeds upstream MCP servers at startup from `config/mcp.toml` (`SYNAPSE_MCP_PATH`) with
     `${ENV_VAR}` outbound backend credential expansion, and mounts `POST /internal/mcp/servers`
     and `DELETE /internal/mcp/servers/{name}` on `SYNAPSE_ADMIN_ADDR` (`127.0.0.1:8081` by
     default).
   - Serves an RBAC-filtered, gateway-URL-rewritten catalog at `GET /mcp/servers` and a
     Streamable HTTP proxy at `POST` / `GET` / `DELETE /mcp/{server}` (`16 MiB` body limit) on
     `SYNAPSE_ADDR` behind `GatewayAuth` (`SPIFFE mTLS`, `RFC 8693 STS` + `RFC 9449 DPoP`, or
     `OIDC` JWTs).
   - Lets a tenant register its own upstreams on that same listener via `POST /mcp/servers`,
     `GET /mcp/servers/{name}`, `PUT /mcp/servers/{name}`, and `DELETE /mcp/servers/{name}`, each
     owned by the caller's verified tenant or workspace scope and resolved most-specific-first
     (workspace → tenant → fleet). `PUT` is the credential-rotation route and the only one that can
     pause a server: an absent `headers` keeps the stored credential, so rotation never means
     destroy-and-recreate. Fleet-wide rows stay operator-seeded. See
     [Registration](registration.md#self-service-registration).
   - Binds each `Mcp-Session-Id` to `(server, principal)` in a bounded 1024-session LRU table and
     maintains a concurrent 256-entry LRU upstream `rmcp` client pool injecting server-scoped
     backend credentials alongside verified `x-synapse-tenant`, `x-synapse-workspace`,
     `x-synapse-user`, and `x-synapse-agent-id` headers.
   - Enforces declarative default-deny RBAC from [`access_policy.toml`](../../configuration/access-policy.md)
     (filtering `GET /mcp/servers` and `tools/list`, and gating `tools/call` with `-32003`),
     screens tool arguments and tool outputs in place via [`GuardLane::Mcp`](../../configuration/guardrails-policy.md)
     (`-32001` on block, `-32002` when a fail-closed classifier is unavailable), and records
     `synapse_mcp_*` / `synapse_rbac_decisions_total` metrics plus `mcp_call` cost-ledger rows.
2. **Embedded standalone via the `synapse-mcp` library crate**:
   - Use it alongside [`synapse-proxy`](../proxy/overview.md) (for example in a sandbox broker)
     when untrusted code on loopback `127.0.0.1` must call MCP servers on behalf of a single
     active sandbox session bound in a shared `ContextStore`.

```text
Agent / SDK ──mTLS / DPoP / OIDC──▶ synapse-gateway  GET /mcp/servers & /mcp/<server>
                                      │ GatewayAuth + (server, principal) Mcp-Session-Id check
                                      │ AccessPolicy (Deny > Allow > Default-Deny)
                                      │ GuardLane::Mcp (input arguments & output result scan/mask)
                                      │ 256-entry LRU rmcp pool (${ENV_VAR} creds + x-synapse-*)
                                      ▼
                                   upstream MCP server
```

## What it is {#what-it-is}

`crates/synapse-mcp` provides the shared MCP server registry, `mcp.toml` seed loader, admin
router, and standalone loopback router:

- `McpRegistry` + `seed` (`seed_from_path`, `parse_seed_toml`) store upstream MCP server URLs,
  optional TTLs, guardrail `policy` names, and secret-redacted outbound `headers` (used by both
  `synapse-gateway` and standalone embedders).
- `mcp_admin_router` serves `POST /internal/mcp/servers` and
  `DELETE /internal/mcp/servers/{name}` (mounted automatically by `synapse-gateway` on
  `SYNAPSE_ADMIN_ADDR`, or mounted by your own application).
- `mcp_gateway_router` serves a standalone single-tenant loopback `/mcp/{server}` router backed
  by `synapse-context`'s `ContextStore` (while `synapse-gateway` uses its own multi-tenant
  `mcp_public_and_proxy_router` in `crates/synapse-gateway/src/mcp_gateway.rs`).

Both surfaces expose MCP tools (`tools/list` and `tools/call`); prompts, resources, and other
server capabilities are not proxied.

## Mount it next to the proxy {#mount-it-next-to-the-proxy}

When embedding `synapse-mcp` standalone next to `synapse-proxy` (instead of running
`synapse-gateway`), `mcp_gateway_router` reads identity from a `ContextStore` (from
`synapse-context`). Share the proxy's store, and an identity bound through the proxy's
`POST /internal/bind` applies to MCP calls straight away:

```rust
use std::sync::Arc;

use synapse_mcp::{
    mcp_admin_router, mcp_gateway_router, GatewayMetrics, IdentityHeaderRule, McpGatewayConfig,
    McpRegistry,
};
use synapse_proxy::{admin::admin_router, config::Config, metrics::Metrics, ProxyBuilder};

async fn serve_mcp() -> anyhow::Result<()> {
    let built = ProxyBuilder::from_config(Config::load()?).build()?;
    let (metrics, _registry) = Metrics::new()?;

    let registry = Arc::new(McpRegistry::new());
    let config = Arc::new(McpGatewayConfig {
        inject: vec![
            IdentityHeaderRule { context_key: "org".into(), header: "x-org-id".into(), required: true },
            IdentityHeaderRule { context_key: "user".into(), header: "x-user-id".into(), required: true },
        ],
    });

    let admin = admin_router(built.context.clone()).merge(mcp_admin_router(registry.clone()));
    let gateway = mcp_gateway_router(
        registry,
        built.context.clone(),
        config,
        Some(GatewayMetrics::new(&metrics.meter())),
    );

    let admin_listener = tokio::net::TcpListener::bind(&built.admin_addr).await?;
    let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:8789").await?;
    tokio::try_join!(
        axum::serve(admin_listener, admin),
        axum::serve(mcp_listener, gateway),
    )?;
    Ok(())
}
```

A real standalone service also serves the proxy's data plane and metrics listeners, and exports
the `Registry` returned by `Metrics::new`; the proxy's
[`main.rs`](https://github.com/sustentabilitas/synapse-gateway/blob/main/crates/synapse-proxy/src/main.rs)
shows how. Pass `None` instead of `GatewayMetrics` to record no metrics.

## Learn more {#learn-more}

- [Registration](./registration.md): seed servers from `config/mcp.toml`, call `/internal/mcp/servers`, or register in Rust.
- [Identity injection](./identity-injection.md): outbound `${ENV_VAR}` credentials + verified `x-synapse-*` headers in `synapse-gateway`, and `ContextStore` rules in standalone `synapse-mcp`.
- [Access policy (RBAC)](../../configuration/access-policy.md): default-deny tool and server authorization across MCP and A2A.
- [Security](./security.md): `GatewayAuth`, `Mcp-Session-Id` ownership binding, outbound credential isolation, and standalone loopback/`Host` checks.
- [Roadmap](./roadmap.md): what isn't supported yet.
- Metrics are documented under [Gateway MCP metrics](../../reference/metrics-catalogue.md#mcp) and [standalone `synapse-mcp` metrics](../../reference/metrics-catalogue.md#synapse-mcp), HTTP wire contracts are in [HTTP API](../../reference/http-api.md#mcp-tool-gateway), and the Rust crate API is on [docs.rs](https://docs.rs/synapse-mcp).
