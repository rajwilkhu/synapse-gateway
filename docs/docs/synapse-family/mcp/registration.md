---
sidebar_position: 2
title: Registration
description: Seed upstream MCP servers from config/mcp.toml with ${ENV_VAR} backend credential isolation, manage them dynamically via /internal/mcp/servers, or register them in Rust.
---

Synapse only routes MCP calls to registered servers. You can seed upstream MCP servers
declaratively at startup from `config/mcp.toml`, register and deregister them dynamically at
runtime over the admin API, or populate `McpRegistry` directly in Rust.

## Static seed file (`config/mcp.toml`) {#static-seed-file}

`synapse-gateway` reads `SYNAPSE_MCP_PATH` (default `config/mcp.toml`) at startup when the file
exists. Each `[[mcp_servers]]` entry registers an upstream Streamable HTTP MCP server, an
optional guardrail policy, an optional TTL, and optional outbound HTTP headers:

```toml title="config/mcp.toml"
[[mcp_servers]]
name = "github"
url = "https://mcp.github.internal/mcp"
policy = "strict-tools"
ttl_seconds = 86400
headers = { Authorization = "Bearer ${GITHUB_MCP_TOKEN}" }

[[mcp_servers]]
name = "erp"
url = "http://erp-mcp.internal:8080/mcp"
headers = { X-Api-Key = "${ERP_MCP_API_KEY}", X-Literal-Example = "$${LITERAL}" }
```

| Field | Type | Required | Description |
|---|---|---|---|
| `name` | string | Yes | Server identifier used in `/mcp/{name}` (`1..=128` ASCII `[A-Za-z0-9._-]` bytes, excluding `.` and `..`; must be unique in the file). |
| `url` | string | Yes | Upstream Streamable HTTP MCP endpoint (`http://` or `https://` with non-empty host; no userinfo, fragment, whitespace, control characters, or backslashes). |
| `ttl_seconds` | integer | No | Seconds until the registration expires. Omit for no expiry. |
| `policy` | string | No | Guardrail policy name from `guardrails.toml` (trimmed; empty/whitespace collapses to `None`, falling back to `"default"`). Validated at startup under `SYNAPSE_GUARDRAILS=required`. |
| `headers` | table | No | Outbound HTTP headers injected by the gateway on upstream connections (for example `Authorization` or `X-Api-Key`). Redacted in `Debug` logs and never exposed in `GET /mcp/servers`. |

### `${ENV_VAR}` credential expansion {#env-var-credential-expansion}

Header values in `mcp.toml` expand `${VAR_NAME}` placeholders (`[A-Za-z_][A-Za-z0-9_]*`) from the
process environment at startup:

- **Fail-fast startup check:** if a referenced `${VAR_NAME}` is unset or empty, `parse_seed_toml`
  fails immediately so missing backend credentials never fail silently at runtime.
- **Literal escaping:** write `$${LITERAL}` to emit a literal `${LITERAL}` string without
  environment expansion. A standalone `$` not followed by `{` is kept verbatim.
- **Reserved header filtering:** in `synapse-gateway`, any static header in `headers` colliding
  with `x-synapse-*`, `x-request-id`, `accept`, `mcp-session-id`, `mcp-protocol-version`, or
  `last-event-id` is ignored so verified gateway attribution and MCP transport framing always
  take precedence.

## Admin endpoints {#admin-endpoints}

`mcp_admin_router` serves two endpoints. `synapse-gateway` mounts them automatically on
`SYNAPSE_ADMIN_ADDR` (default `127.0.0.1:8081`, or on the main listener behind `GatewayAuth` when
`SYNAPSE_ADMIN_ADDR=shared`). Standalone embedders should mount them on a loopback or
control-plane-only listener.

### `POST /internal/mcp/servers` {#post-internalmcpservers}

```bash
curl -s -X POST http://127.0.0.1:8081/internal/mcp/servers \
  -H 'Content-Type: application/json' \
  -d '{
    "name": "platform",
    "url": "http://platform-mcp:8080/mcp",
    "ttl_seconds": 3600,
    "policy": "strict-tools",
    "headers": {
      "Authorization": "Bearer secret-platform-token"
    }
  }'
```

| Field | Type | Required | Description |
|---|---|---|---|
| `name` | string | Yes | Server identifier used in `/mcp/{name}` (`is_valid_server_name`). |
| `url` | string | Yes | Upstream Streamable HTTP MCP endpoint (`validate_upstream_url`). |
| `ttl_seconds` | integer | No | Seconds until the registration expires. Omit for no expiry. |
| `policy` | string | No | Optional `guardrails.toml` policy name used by `synapse-gateway` (`GuardLane::Mcp`). |
| `headers` | object | No | Optional map of static/credential HTTP headers (`validate_outbound_headers`; passed verbatim without `${ENV_VAR}` expansion). |

Returns `204 No Content` on success, or `400 Bad Request` if `name`, `url`, or `headers` fail
validation (for example path traversal characters in `name`, non-`http(s)` or credential-bearing
`url`, or CR/LF in header names or values).

Registering a name that already exists hot-swaps its URL, policy, headers, and expiry: stale
pooled upstream connections for the old URL are swept automatically on subsequent lookups.

### `DELETE /internal/mcp/servers/{name}` {#delete-internalmcpserversname}

Removes the registration. Returns `204 No Content` whether or not the name was registered.

## Expiry {#expiry}

A registration with `ttl_seconds` stops resolving once that many seconds have passed:

- In `synapse-gateway`, authorized calls to an unknown or expired server fail without any
  upstream network call with JSON-RPC error `-32004` (`"Unknown or expired MCP server '<name>'"`),
  and expired servers disappear immediately from `GET /mcp/servers`. (When `access_policy.toml` is
  enforcing, disallowed callers receive `-32003` before registry lookup so they cannot probe
  which servers are registered.)
- In standalone `synapse-mcp::mcp_gateway_router`, calls fail with MCP error
  `unknown or expired mcp server '<name>'`.

## Register in code {#register-in-code}

Library embedders can seed a `McpRegistry` from a `mcp.toml` file via `seed_from_path` (or
`seed_from_path_with_env` / `parse_seed_toml`), or register entries programmatically with
`register_with_options` (full metadata + validation) or `register` (simple URL + TTL):

```rust
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use synapse_mcp::{seed_from_path, McpRegistration, McpRegistry};

let registry = Arc::new(McpRegistry::new());

// Load [[mcp_servers]] from disk with ${ENV_VAR} header expansion:
seed_from_path(&registry, "config/mcp.toml")?;

// Or register programmatically with policy and secret-redacted outbound headers:
let inserted = registry.register_with_options(McpRegistration {
    name: "platform".into(),
    url: "http://platform-mcp:8080/mcp".into(),
    ttl: Some(Duration::from_secs(3600)),
    policy: Some("strict-tools".into()),
    headers: HashMap::from([("Authorization".into(), "Bearer token".into())]),
});
assert!(inserted);
```

Pass the `Arc<McpRegistry>` to `synapse::server::apps_with_registries` (for the full governed
gateway) or to `mcp_admin_router` and `mcp_gateway_router` (for standalone loopback use).
