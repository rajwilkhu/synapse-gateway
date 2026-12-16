---
sidebar_position: 4
title: MCP security
description: Security controls for MCP in synapse-gateway (GatewayAuth, Mcp-Session-Id ownership binding, RBAC, GuardLane::Mcp, outbound credential isolation) and standalone synapse-mcp.
---

MCP sits on a critical trust boundary: agents or sandboxed code on one side, private MCP tool
servers, backend API credentials, and tenant data on the other. Synapse provides layered controls
depending on whether you run the multi-tenant **`synapse-gateway`** data plane or embed
**`synapse-mcp`** standalone on loopback.

## Inbound authentication and `Mcp-Session-Id` ownership (`synapse-gateway`) {#gateway-auth-and-session-binding}

When served by `synapse-gateway`, `GET /mcp/servers` and `ANY /mcp/{server}` sit behind
`GatewayAuth` (`SYNAPSE_AUTH_MODE=disabled|permissive|strict`):

- **Zero-trust caller verification (`SYNAPSE_AUTH_MODE=strict`):** callers authenticate via
  SPIFFE X.509-SVID mTLS + RFC 8693 STS / RFC 9449 DPoP-bound access tokens or verified OIDC
  JWTs. Spoofed `x-synapse-*` headers and unverified OAuth scopes are rejected or overwritten.
- **HTTP-boundary RBAC gate before session allocation:** when [`access_policy.toml`](../../configuration/access-policy.md)
  is enforcing, `synapse-gateway` evaluates server-level RBAC **before** touching
  `StreamableHttpService` or `LocalSessionManager`, regardless of whether `{server}` is
  registered. Unauthorized callers cannot allocate sessions, open SSE streams, or enumerate
  registered server names.
- **`(server, principal)` `Mcp-Session-Id` ownership binding:** every established
  `Mcp-Session-Id` is bound to `(server, tenant, workspace, user, agent_id, scopes)` in a bounded
  1024-session LRU table. If a different tenant, user, agent, or scope set — or a request to a
  different `/mcp/{other}` path — replays an existing `Mcp-Session-Id` on `POST`, `GET`, or
  `DELETE`, the gateway rejects it immediately with `403 Forbidden`.
- **Inline content guardrails (`GuardLane::Mcp`):** every `tools/call` screens input `arguments`
  and output `Text`, `EmbeddedResource`, `ResourceLink`, and `structured_content` leaves under
  the server's configured `guardrails.toml` policy (default `"default"`), masking PII/secrets in
  place or blocking with JSON-RPC error `-32001` (`-32002` when a fail-closed classifier is
  unavailable).

## Outbound credential isolation {#outbound-credential-isolation}

Upstream MCP server URLs and `headers` (for example `Authorization: Bearer ${GITHUB_MCP_TOKEN}`
in `config/mcp.toml`) stay strictly inside the gateway:

- `GET /mcp/servers` rewrites every `endpoint_url` to `{gateway}/mcp/{server}` and omits
  `headers` and `policy`.
- `RegisteredUpstream`, `McpRegistration`, `McpSeedServer`, `RegisterServerRequest`, and the
  upstream client `PoolKey` all redact header values as `"[REDACTED]"` in `Debug` output, and
  header validation errors report only the header name, never the secret value.

## Standalone loopback listener (`synapse-mcp`) {#listen-on-loopback-only}

When embedding standalone `synapse-mcp::mcp_gateway_router` without `GatewayAuth`, bind the
router to `127.0.0.1` or `::1` so only processes in the same host, container, or pod can reach
it.

## `Host` header handling {#host-header-check}

- **Standalone `synapse-mcp` (`mcp_gateway_router`):** keeps `rmcp`'s DNS-rebinding protection
  switched on. Requests whose `Host` header is not `localhost`, `127.0.0.1`, or `::1` (on any
  port) are rejected with `403 Forbidden`, preventing browser DNS-rebinding attacks against a
  loopback listener.
- **`synapse-gateway` (`/mcp/{server}`):** disables `rmcp`'s loopback-only host filter so
  cluster Services and ingress hostnames work, relying instead on `GatewayAuth` (strict `Host` /
  URI authority / DPoP `htu` validation) and `SYNAPSE_PUBLIC_URL`.

## Identity fails closed {#identity-fails-closed}

- In **`synapse-gateway`**, inbound caller `Authorization`, `DPoP`, and spoofed `x-synapse-*`
  headers are never forwarded upstream; only server-configured `headers` plus verified
  `x-synapse-*` headers are stamped onto pooled upstream connections.
- In **standalone `synapse-mcp`**, a call whose `required` `ContextStore` keys are not all bound
  is refused before any upstream is contacted. See [Identity injection](./identity-injection.md).

## Admin control surfaces {#unauthenticated-control-surfaces}

`POST /internal/mcp/servers` and `DELETE /internal/mcp/servers/{name}` on a dedicated
`SYNAPSE_ADMIN_ADDR` (default `127.0.0.1:8081`) or standalone admin listener have no built-in
authentication (`SYNAPSE_ADMIN_ADDR=shared` places them behind `GatewayAuth` on the main port).
Keep dedicated admin listeners on loopback or a control-plane-only network isolated from
untrusted workloads.

## What errors reveal {#what-errors-reveal}

- **RBAC denials (`synapse-gateway`):** return JSON-RPC `-32003` (`"Access denied to MCP server '<server>'"` or `"Access denied for tool '<tool>' on MCP server '<server>'"`), uniform whether or not `<server>` is registered.
- **Unknown or expired servers:** return JSON-RPC `-32004` (`"Unknown or expired MCP server '<name>'"`) in `synapse-gateway`, or `unknown or expired mcp server '<name>'` in standalone `synapse-mcp`.
- **Upstream transport/connect/timeout failures:** log a warning internally and return only the generic message `upstream MCP server unavailable` (or `upstream MCP call timed out` in standalone `synapse-mcp`), never leaking private upstream URLs. Upstream connect and RPC calls are bounded by `SYNAPSE_REQUEST_TIMEOUT_SECS` (default `120s`) in `synapse-gateway` and `30s` in standalone `synapse-mcp`.
- **Application-level MCP errors from upstream:** an `McpError` returned by an established upstream `call_tool` call is forwarded to the caller; ensure upstream MCP servers do not include secrets in tool error messages.

## Related {#related}

- [Access policy (RBAC)](../../configuration/access-policy.md) for `config/access_policy.toml`.
- [Security](../../operating/security.md) for general gateway hardening.
- [Listeners and endpoints](../proxy/listeners-and-endpoints.md) for `synapse-proxy`'s admin listener.
