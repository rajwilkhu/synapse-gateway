---
sidebar_position: 3
title: Identity injection
description: How Synapse injects server-scoped credentials and verified tenant/workload headers in synapse-gateway and standalone synapse-mcp.
---

`rmcp`'s Streamable HTTP client fixes HTTP headers when an upstream transport session is created
rather than per tool call. Both `synapse-gateway` and standalone `synapse-mcp` account for this
by opening dedicated upstream connections keyed by the resolved outbound header set so caller
headers are never trusted or forwarded directly.

## Governed `synapse-gateway` (multi-tenant LRU pool) {#governed-synapse-gateway}

When requests enter `synapse-gateway` at `/mcp/{server}`, the gateway builds the outbound
upstream header map from two sources:

1. **Server-scoped backend credentials (`RegisteredUpstream.headers`)** — static headers from
   [`config/mcp.toml`](./registration.md#static-seed-file) (after `${ENV_VAR}` expansion) or
   `POST /internal/mcp/servers`, such as `Authorization: Bearer ...` or `X-Api-Key: ...`. Agents
   never hold or see these backend secrets.
2. **Verified Synapse attribution headers (`AuthenticatedCtx`)** — stamped from the caller's
   verified SPIFFE mTLS SVID, DPoP/STS token, or OIDC JWT:
   - `x-synapse-tenant` (resolved tenant, falling back to `SYNAPSE_DEFAULT_TENANT`)
   - `x-synapse-workspace` (when present)
   - `x-synapse-user` (when present)
   - `x-synapse-agent-id` (verified peer SPIFFE ID or token `act.sub`, when present)

Any static `x-synapse-*` key in `RegisteredUpstream.headers` is stripped before stamping so
verified caller attribution always wins, and inbound caller headers (`Authorization`, `DPoP`,
spoofed `x-synapse-*`) are never forwarded upstream.

`synapse-gateway` caches upstream `rmcp` clients in a bounded **256-entry LRU pool** keyed by
`(server_name, upstream_url, sorted_headers)`. Multiple tenants and workloads calling the same
MCP server concurrently each use their own isolated upstream session without evicting or
cross-contaminating one another; stale entries are evicted automatically on deregistration, TTL
expiry, URL hot-swap, or RPC transport timeout.

## Standalone `synapse-mcp` (`ContextStore` rules) {#rules}

When you embed `synapse-mcp::mcp_gateway_router` standalone alongside `synapse-proxy`, the router
reads the current context from a shared `ContextStore` and turns it into headers according to
`McpGatewayConfig`:

```rust
use synapse_mcp::{IdentityHeaderRule, McpGatewayConfig};

let config = McpGatewayConfig {
    inject: vec![
        IdentityHeaderRule { context_key: "org".into(), header: "x-org-id".into(), required: true },
        IdentityHeaderRule { context_key: "workspace".into(), header: "x-workspace-id".into(), required: true },
        IdentityHeaderRule { context_key: "user".into(), header: "x-user-id".into(), required: false },
    ],
};
```

Both types implement `serde::Deserialize`, so you can load the rules from your own configuration
file. In TOML, the same rules are:

```toml
[[inject]]
context_key = "org"
header = "x-org-id"
required = true

[[inject]]
context_key = "workspace"
header = "x-workspace-id"
required = true

[[inject]]
context_key = "user"
header = "x-user-id"
```

`required` defaults to `false`. With an empty `inject` list, standalone `mcp_gateway_router`
forwards calls with no identity headers.

## What happens on a standalone call {#what-happens-on-a-call}

In standalone `mcp_gateway_router`, for each `tools/list` or `tools/call`, before any network
call:

1. The server name from `/mcp/{server}` is looked up in the registry. An unknown or expired name
   fails the call.
2. Every rule is applied to the resolved `ContextStore` overlay:
   - a bound key sets its header;
   - a missing key on a `required` rule **fails the call closed**, with the MCP error
     `context not bound: missing identity key '<key>'`, and, when metrics are enabled, counts in
     `broker_identity_injection_failures_total` (see the
     [metrics catalogue](../../reference/metrics-catalogue.md#synapse-mcp));
   - a missing key on an optional rule leaves its header out.
3. The call is sent on an upstream connection that carries those headers.

## One connection per identity {#one-connection-per-identity}

Because `rmcp` fixes HTTP headers at session start:

- In **standalone `mcp_gateway_router`**, `ContextStore` holds one active binding per sandbox
  process, so the router keeps one upstream connection per server for the current identity and
  rebuilds it whenever the binding or registered URL changes.
- In **`synapse-gateway`**, the 256-entry LRU client pool holds concurrent upstream connections
  across `(server, url, headers)` so many tenants and agents share one gateway process safely.

## Choosing rules {#choosing-rules}

In standalone `McpGatewayConfig`, mark every header the upstream relies on for authorisation or
tenancy as `required`. An optional rule suits headers the upstream can do without, such as a user
id for audit logs that falls back to a service identity.
