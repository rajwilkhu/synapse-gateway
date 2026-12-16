---
sidebar_position: 7
title: Service extensions
description: Reference for extensions.toml — synchronous webhook and Envoy HTTP ext_authz policy callouts across Model, MCP, and A2A surfaces.
---

`extensions.toml` configures external **Service Extensions** — synchronous HTTP policy callouts (Open Policy Agent, Cloud Run microservices, or Envoy HTTP `ext_authz` servers) that evaluate verified caller identity and target resource metadata across **Model**, **MCP**, and **A2A** surfaces before a request reaches guardrails or any upstream backend.

The gateway reads extensions from `SYNAPSE_EXTENSIONS_PATH` (default `config/extensions.toml`) at startup according to `SYNAPSE_EXTENSIONS_MODE` (default `optional`). `extensions.toml` uses `deny_unknown_fields`, so unknown keys, duplicate extension names, forbidden forwarded headers, or unset `${ENV_VAR}` placeholders fail fast at startup.

## Startup modes {#startup-modes}

`SYNAPSE_EXTENSIONS_MODE` controls how the gateway loads `SYNAPSE_EXTENSIONS_PATH`:

| Mode | Missing file at startup | Present file at startup | Broken symlink / directory / permission error |
| --- | --- | --- | --- |
| `disabled` | Allowed (file is not read) | Ignored (`ExtensionChain::noop()`) | Allowed (file is not read) |
| `optional` *(default)* | Logs `info` and runs without service extensions | Parsed and validated at startup; refuses to start on syntax or validation errors | **Fails closed at startup** |
| `required` | **Refuses to start** | Parsed and validated at startup; refuses to start on syntax or validation errors | **Fails closed at startup** |

## Pipeline execution order {#pipeline-execution-order}

Service extensions sit after inbound authentication and static declarative RBAC, and before content guardrails and upstream calls:

```text
Inbound HTTP / JSON-RPC request
  │
  ▼
1. GatewayAuth (SPIFFE mTLS / RFC 9449 DPoP / OIDC JWTs)
  │   Populates verified RequestCtx (tenant, workspace, user, agent_id, scopes)
  ▼
2. AccessPolicy (`config/access_policy.toml`, on MCP & A2A surfaces)
  │   Enforces fast in-process Deny > Allow > Default-Deny rules
  ▼
3. ExtensionChain (`config/extensions.toml`, matching `surfaces`)
  │   • Runs matching `[[extensions]]` sequentially in file order
  │   • First `Deny` or `Unavailable` halts immediately
  │   • Optional `allow_context_override = true` updates tenant / workspace / user
  ▼
4. GuardEngine (`config/guardrails.toml`: span scanners → Jev classifier → Model Armor)
  │
  ▼
5. Upstream provider / MCP tool server / A2A peer agent + Cost Ledger
```

When multiple `[[extensions]]` match a request's `surface`, they execute sequentially in declaration order:

- An `Allow` verdict passes any permitted context overrides (`tenant`, `workspace`, `user`) forward to the next extension in the chain, to upstream `x-synapse-*` headers, and to the cost ledger.
- The first `Deny` or `Unavailable` verdict stops the chain immediately; later extensions and upstream backends are not called.
- On the two list/catalog endpoints (`GET /mcp/servers` and `GET`/`HEAD /.well-known/a2a-agent-catalog.json`), `ExtensionChain` runs **before** `AccessPolicy` filters the returned list so `allow_context_override = true` enriches `tenant`, `workspace`, and `user` prior to catalog filtering.

## Configuration schema {#configuration-schema}

```toml title="config/extensions.toml"
[[extensions]]
name = "opa-agent-policy"
mode = "webhook"
url = "https://opa.internal/v1/synapse"
surfaces = ["model", "mcp", "a2a"]
timeout_ms = 1000
on_error = "deny"
allow_context_override = true
forward_headers = ["x-custom-org", "x-cost-center"]
headers = { Authorization = "Bearer ${OPA_TOKEN}" }

[[extensions]]
name = "envoy-mcp-gate"
mode = "envoy_http"
url = "http://ext-authz.internal:9001/check"
surfaces = ["mcp", "a2a"]
timeout_ms = 500
on_error = "deny"
allow_context_override = false
headers = { x-api-key = "${EXT_AUTHZ_KEY}" }
```

| Key | Type | Required | Default | Description |
| --- | --- | --- | --- | --- |
| `name` | string | Yes | — | Unique identifier (`1..=128` ASCII `[A-Za-z0-9._-]` bytes, not `.` or `..`). |
| `mode` | string | No | `"webhook"` | Wire protocol: `"webhook"` (structured JSON v1.0) or `"envoy_http"` (Envoy HTTP `ext_authz` check). |
| `url` | string | Yes | — | `http://` or `https://` endpoint with non-empty host and no userinfo or fragment. Redirects are disabled (`redirect::Policy::none()`). |
| `surfaces` | array of strings | Yes | — | Non-empty subset of `["model", "mcp", "a2a"]` (duplicates are deduplicated). |
| `timeout_ms` | integer | No | `1000` | Per-callout timeout in milliseconds (`1..=60000`). Responses larger than `256 KiB` are treated as callout errors. |
| `on_error` | string | No | `"deny"` | `"deny"` (fail-closed: returns `503` / JSON-RPC `-32002`) or `"allow"` (fail-open: logs `WARN` and proceeds with `outcome = "error_allow"`). |
| `allow_context_override` | boolean | No | `false` | When `true`, allows the extension to override `tenant`, `workspace`, and `user` on `RequestCtx`. Cryptographic `agent_id` and `scopes` are never overridden. |
| `forward_headers` | array of strings | No | `[]` | Case-insensitive allowlist of inbound request headers forwarded to the extension. Rejects credential and hop-by-hop headers at startup (see [Outbound and forwarded headers](#outbound-and-forwarded-headers)). |
| `headers` | table | No | `{}` | Static outbound HTTP headers sent on every callout, supporting `${ENV_VAR}` expansion (`$${LITERAL}` for literal `${...}`). Redacted as `"[REDACTED]"` in `Debug` output. |

## Callout wire protocols {#callout-wire-protocols}

Every extension HTTP client disables HTTP redirects (`redirect::Policy::none()`) and caps response bodies at `256 KiB`.

### `mode = "webhook"` {#mode-webhook}

Sends `POST {url}` with `Content-Type: application/json` and a v1.0 JSON envelope:

```json title="Webhook request body"
{
  "version": "1.0",
  "request_id": "0f8e5c1e-2d1b-4c7a-9a55-3f0c6f7d9b21",
  "surface": "model",
  "operation": "chat_completions",
  "method": "POST",
  "path": "/v1/chat/completions",
  "principal": {
    "tenant": "acme",
    "workspace": "ws-1",
    "user": "alice",
    "agent_id": "spiffe://prod.acme.internal/ns/finance/sa/bot",
    "scopes": ["mcp:erp:read"]
  },
  "target": {
    "route": "gemini-pro",
    "server": null,
    "tool": null,
    "agent_id": null
  },
  "headers": {
    "x-custom-org": "eng"
  }
}
```

Expected `2xx` JSON response:

```json title="Webhook response body"
{
  "allow": true,
  "reason": null,
  "context": {
    "tenant": "acme-sub",
    "workspace": "ws-override",
    "user": "alice"
  }
}
```

- `"allow": true` allows the request. When `allow_context_override = true` and `"context"` is present, non-empty `tenant`, `workspace`, and `user` strings (without control characters) update `RequestCtx`.
- `"allow": false` denies the request. An optional `"reason"` string is sanitized and truncated to `256` characters (falling back to `"Request denied by service extension '<name>'"`).
- Any non-`2xx` HTTP status, malformed JSON, missing boolean `"allow"`, response `> 256 KiB`, timeout, or transport failure is handled according to `on_error`.

### `mode = "envoy_http"` {#mode-envoy-http}

Sends an Envoy HTTP `ext_authz`-compatible `POST {url}` check request with an empty body, static `headers`, allowlisted `forward_headers`, and Synapse's verified identity and target headers:

| Request header | Value |
| --- | --- |
| `x-request-id` | Correlation request ID |
| `x-forwarded-method` | Inbound HTTP method (`POST`, `GET`, `HEAD`) |
| `x-forwarded-uri` | Inbound request path (for example `/mcp/erp` or `/v1/chat/completions`) |
| `x-synapse-surface` | `model`, `mcp`, or `a2a` |
| `x-synapse-operation` | Surface operation (see [Operations and error mapping](#operations-and-error-mapping)) |
| `x-synapse-tenant` | Verified or default tenant |
| `x-synapse-workspace` | Present when `ctx.workspace` is non-empty |
| `x-synapse-user` | Present when `ctx.user` is non-empty |
| `x-synapse-agent-id` | Present when verified `ctx.agent_id` is non-empty |
| `x-synapse-target-route` | Target model/embedding/harness route when applicable |
| `x-synapse-target-server` | Target MCP server name when applicable |
| `x-synapse-target-tool` | Target MCP tool name on `tools/call` |
| `x-synapse-target-agent` | Target A2A agent ID when applicable |

Synapse clears the 13 Synapse-owned headers listed in the table above (`x-request-id`, `x-forwarded-method`, `x-forwarded-uri`, `x-synapse-{surface,operation,tenant,workspace,user,agent-id}`, and `x-synapse-target-{route,server,tool,agent}`) before stamping its own values so allowlisted inbound headers can never spoof absent attributes (while other allowlisted headers such as `x-forwarded-for` or `x-synapse-thread` pass through).

Response status mapping:

- **`200..=299`**: **Allow**. When `allow_context_override = true`, non-empty `x-synapse-tenant`, `x-synapse-workspace`, and `x-synapse-user` response headers update `RequestCtx`.
- **`401` or `403`**: **Deny**. Uses `x-synapse-deny-reason` if present, else a short plain-text response body (`<= 256` chars), else `"Request denied by service extension '<name>'"`.
- **Any other status (`4xx` / `5xx`), timeout, or transport error**: governed by `on_error`.

## Context enrichment (`allow_context_override`) {#context-enrichment}

By default (`allow_context_override = false`), extensions act strictly as allow/deny gates and any `context` JSON block or `x-synapse-*` response header is ignored.

When `allow_context_override = true`:

- Non-empty `tenant`, `workspace`, and `user` values returned by the extension update `RequestCtx` in place.
- Subsequent extensions in `ExtensionChain` receive the enriched `tenant`, `workspace`, and `user`.
- Downstream MCP and A2A upstream calls stamp the enriched `x-synapse-tenant`, `x-synapse-workspace`, and `x-synapse-user` headers, and [cost ledger](../guides/cost-ledger.md) rows across Model, MCP, and A2A surfaces record the overridden attribution.
- Cryptographic workload and token claims (`agent_id` and `scopes`) are **never** modifiable by an extension.

## Outbound and forwarded headers {#outbound-and-forwarded-headers}

- **Outbound authentication (`headers`)**: values expand `${ENV_VAR}` from the process environment at startup (`$${LITERAL}` produces a literal `${LITERAL}`). Missing or empty environment variables fail startup immediately so extensions are never called unauthenticated. Reserved headers (`x-synapse-*`, `x-forwarded-*`, `x-request-id`, `content-type`, `content-length`, `host`, `connection`, `transfer-encoding`) are rejected in `headers`.
- **Inbound header allowlist (`forward_headers`)**: only headers listed in `forward_headers` are copied from the client request. To prevent credential exfiltration, `authorization`, `proxy-authorization`, `dpop`, `cookie`, `set-cookie`, and hop-by-hop headers (`host`, `connection`, `transfer-encoding`, `content-length`, `keep-alive`, `te`, `trailer`, `upgrade`) are rejected at startup if listed in `forward_headers`.

## Operations and error mapping {#operations-and-error-mapping}

| Surface | Endpoint | `operation` | `target` fields | Deny response | Unavailable response (`on_error = "deny"`) |
| --- | --- | --- | --- | --- | --- |
| `model` | `POST /v1/chat/completions` | `chat_completions` | `route = <model>` | `403` OpenAI `forbidden` | `503` OpenAI `extension_unavailable` |
| `model` | `POST /v1/responses` | `uhp_responses` | `route = <harness \| model>` | `403` OpenAI `forbidden` | `503` OpenAI `extension_unavailable` |
| `model` | `POST /v1/embeddings` | `embeddings` | `route = <model>` | `403` OpenAI `forbidden` | `503` OpenAI `extension_unavailable` |
| `model` | `POST /v1beta\|v1\|google/models/{model}:{action}` | `<action>` | `route = <alias \| model>` | `403` Google `PERMISSION_DENIED` | `503` Google `UNAVAILABLE` (`EXTENSION_UNAVAILABLE`) |
| `model` | `POST /typesafe/v1/systemone` | `jev_passthrough` | `route = <model>` | `403` OpenAI `forbidden` | `503` OpenAI `extension_unavailable` |
| `mcp` | `GET /mcp/servers` | `list_servers` | — | `403 Forbidden` | `503 Service Unavailable` |
| `mcp` | `/mcp/{server}` (`tools/list`) | `tools/list` | `server = <server>` | MCP JSON-RPC `-32003` (`outcome = "denied"`) | MCP JSON-RPC `-32002` (`outcome = "upstream_error"`) |
| `mcp` | `/mcp/{server}` (`tools/call`) | `tools/call` | `server = <server>`, `tool = <tool>` | MCP JSON-RPC `-32003` (`outcome = "denied"`, ledger `status = "denied"`) | MCP JSON-RPC `-32002` (`outcome = "upstream_error"`, ledger `status = "error"`) |
| `a2a` | `GET`/`HEAD /.well-known/a2a-agent-catalog.json` | `catalog` | — | `403 Forbidden` | `503 Service Unavailable` |
| `a2a` | `GET`/`HEAD /a2a/agents/{id}/.well-known/agent-card.json` | `agent_card` | `agent_id = <id>` | `403 Forbidden` | `503 Service Unavailable` |
| `a2a` | `GET`/`HEAD /a2a/agents/{id}/resolve` | `resolve` | `agent_id = <id>` | `403 Forbidden` | `503 Service Unavailable` |
| `a2a` | `POST /a2a/agents/{id}` | `<jsonrpc.method>` | `agent_id = <id>` | `403` JSON-RPC `-32005` (`outcome = "denied"`, ledger `status = "denied"`) | `503` JSON-RPC `-32002` (`outcome = "blocked"`, ledger `status = "error"`) |

## Metrics and logs {#metrics-and-logs}

| Metric | Type | Labels | Description |
| --- | --- | --- | --- |
| `synapse_extension_calls_total` | Counter | `extension`, `surface`, `mode`, `outcome` | Callouts per extension (`outcome` is `allow`, `deny`, `error_allow`, or `error_deny`). |
| `synapse_extension_call_duration_seconds` | Histogram | `extension`, `surface` | Callout latency in seconds (`SECONDS_BUCKETS`). |

Callout failures emit structured `WARN` events under target `synapse::extensions` with `extension`, `surface`, `mode`, `request_id`, and `error` (never logging static outbound header credentials).
