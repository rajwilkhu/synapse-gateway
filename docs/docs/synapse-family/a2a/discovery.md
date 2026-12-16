---
sidebar_position: 4
title: Discovery and proxy
description: Discover registered A2A agents with gateway-rewritten URLs and RBAC filtering, and call them through POST /a2a/agents/{id} with authentication, identity stamping, RBAC, and guardrail screening.
---

Clients use three read-only endpoints on the gateway's API port to discover agents, and one
data-plane endpoint (`POST /a2a/agents/{id}`) to invoke them. All four routes sit behind
`GatewayAuth` (`SYNAPSE_AUTH_MODE`) and optional default-deny RBAC
([`access_policy.toml`](../../configuration/access-policy.md), `SYNAPSE_ACCESS_POLICY_MODE`).

When served by `synapse-gateway`, the three discovery endpoints rewrite every advertised URL so
standard A2A SDKs route tasks through the gateway automatically while private upstream origins
never leave the gateway:

- `endpoint_url` becomes `{gateway}/a2a/agents/{id}`
- `card_url` becomes `{gateway}/a2a/agents/{id}/.well-known/agent-card.json`
- `card["url"]` (when `card` is a JSON object) becomes `{gateway}/a2a/agents/{id}`

`{gateway}` is taken from `SYNAPSE_PUBLIC_URL` when set; otherwise it is derived per request from
the validated `Host` header (rejecting malformed or duplicate `Host` headers with `400 Bad
Request`) and the listener scheme (`https` on the mTLS/TLS listener, `http` on plain TCP).

## `GET /.well-known/a2a-agent-catalog.json`

Lists every unexpired agent that the caller is authorized to discover (when
[`access_policy.toml`](../../configuration/access-policy.md) is enforcing, entries where
`allows_a2a_agent` is `false` are filtered out automatically):

```json
{
  "version": "1.0",
  "agents": [
    {
      "id": "invoice-agent",
      "name": "Invoice agent",
      "description": "Extracts line items from invoices",
      "card_url": "https://gateway.example.com/a2a/agents/invoice-agent/.well-known/agent-card.json",
      "endpoint_url": "https://gateway.example.com/a2a/agents/invoice-agent",
      "tags": ["finance"]
    }
  ]
}
```

`version` is always `"1.0"`. The catalogue doesn't include the cards or internal `policy` names,
and the order of `agents` is not defined, so sort it yourself if you display it.

## `GET /a2a/agents/{id}/.well-known/agent-card.json`

Returns the agent's card as registered or fetched at startup, with top-level `"url"` rewritten to
the gateway proxy endpoint:

```json
{
  "name": "Invoice agent",
  "description": "Extracts line items from invoices",
  "url": "https://gateway.example.com/a2a/agents/invoice-agent",
  "version": "1.0",
  "skills": []
}
```

When [`access_policy.toml`](../../configuration/access-policy.md) is enforcing, `GET` and `HEAD`
check `allows_a2a_agent` **before** looking up `A2aRegistry`, returning `403 Forbidden` with an
empty body (and incrementing `synapse_rbac_decisions_total{surface="a2a", effect="deny"}`) for
disallowed principals so callers cannot enumerate registered agent IDs. For authorized callers,
returns `404` with an empty body if the id is unknown or has expired.

## `GET /a2a/agents/{id}/resolve`

Returns the gateway proxy endpoint to call, with the rewritten card, in one request:

```json
{
  "id": "invoice-agent",
  "endpoint_url": "https://gateway.example.com/a2a/agents/invoice-agent",
  "card_url": "https://gateway.example.com/a2a/agents/invoice-agent/.well-known/agent-card.json",
  "card": {
    "name": "Invoice agent",
    "description": "Extracts line items from invoices",
    "url": "https://gateway.example.com/a2a/agents/invoice-agent",
    "version": "1.0",
    "skills": []
  }
}
```

When [`access_policy.toml`](../../configuration/access-policy.md) is enforcing, `GET` and `HEAD`
return `403 Forbidden` with an empty body for disallowed principals (without revealing whether
`{id}` is registered). For authorized callers, returns `404` with an empty body if the id is
unknown or has expired.

## `POST /a2a/agents/{id}`

Proxies a single JSON-RPC 2.0 request to the registered agent's private `endpoint_url`, handling
both unary JSON responses (`message/send`, `tasks/send`, `tasks/get`, `tasks/cancel`, and custom
methods) and Server-Sent Events (`text/event-stream`) streams (`message/stream`,
`tasks/sendSubscribe`, `tasks/resubscribe`, or any request with `Accept: text/event-stream`).

- **Envelope and limits:** the body must be a single JSON-RPC 2.0 object (`"jsonrpc": "2.0"`,
  non-empty `"method"` up to 128 bytes, optional string/number/null `"id"`, optional
  object/array/null `"params"`, and no other top-level keys). Request and unary response bodies
  are capped at `16 MiB`; individual SSE frames are capped at `4 MiB` with a `3600s` total stream
  timeout. HTTP redirects from the upstream agent are never followed.
- **Default-deny RBAC (`access_policy.toml`):** when enforcing, `allows_a2a_agent` runs **before**
  looking up `A2aRegistry` or contacting upstream. Denied calls record
  `synapse_rbac_decisions_total{surface="a2a", effect="deny"}`,
  `synapse_a2a_requests_total{..., outcome="denied"}`, and a cost-ledger row with
  `op = "a2a_call"` and `status = "denied"`, and return HTTP `403 Forbidden` with JSON-RPC error
  `-32005` (`"Access to A2A agent '<id>' denied by policy"`).
- **Verified identity headers:** inbound `Authorization`, `DPoP`, `Cookie`, hop-by-hop headers,
  and caller-supplied `x-synapse-*` headers are stripped before forwarding. The gateway stamps
  verified headers from the authenticated request context: `x-request-id`, `x-synapse-tenant`,
  and (when present) `x-synapse-workspace`, `x-synapse-user`, and `x-synapse-agent-id`.
- **Input and output guardrail screening (`lane="a2a"`):** each agent is screened under its
  configured `policy`, or `"default"` when none is set:
  - **Input (`scanners` + `classifier`):** screens text and structured data leaves in
    `params.message.parts` (`TextPart` and `DataPart`), `metadata`, and custom parameters, while
    skipping encoded media fields and read-only control methods (`tasks/get`, `tasks/cancel`,
    `tasks/resubscribe`, `tasks/pushNotificationConfig/{get,list,delete}`, and
    `agent/authenticatedExtendedCard`). Masking rewrites matched spans in place before forwarding
    and sets `x-synapse-guard: masked` on the response. A blocking match stops before calling the
    upstream agent and returns HTTP `400` with `x-synapse-guard: blocked` and JSON-RPC error
    `-32001`.
  - **Output (`output_scanners`):** screens agent messages and artifact parts (`TextPart` and
    `DataPart`) on unary `result` payloads and on each SSE frame, skipping echoed `"user"` turns
    in `result.history`. Masking rewrites the JSON payload or SSE `data:` frame in place and sets
    `x-synapse-guard: masked` (on unary responses, or when input was also masked on streams). A
    blocking match on a unary response returns HTTP `200` with `x-synapse-guard: blocked` and a
    JSON-RPC `-32001` error body; on an SSE stream it emits one terminal JSON-RPC `-32001` error
    event and closes the stream.

Gateway-generated JSON-RPC 2.0 error responses on `POST /a2a/agents/{id}`:

| HTTP status | JSON-RPC `code` | When |
|---|---|---|
| `400 Bad Request` | `-32700` | Malformed JSON (`Parse error`). |
| `400 Bad Request` | `-32600` | Invalid `{id}` path segment, or invalid single-request JSON-RPC 2.0 envelope (such as a batch array, missing `"jsonrpc": "2.0"`, invalid `id`/`method`/`params`, or unknown top-level fields). |
| `413 Payload Too Large` | `-32600` | Request body exceeds `16 MiB`. |
| `403 Forbidden` | `-32005` | Caller is denied access to `{id}` by `access_policy.toml` (`"Access to A2A agent '<id>' denied by policy"`). |
| `404 Not Found` | `-32004` | Agent `id` is unknown or has expired. |
| `400 Bad Request` | `-32001` | Input guardrail policy blocked the request (`x-synapse-guard: blocked`). |
| `200 OK` / SSE event | `-32001` | Output guardrail policy blocked a unary reply (`200 OK` + `x-synapse-guard: blocked`) or a streamed reply (terminal SSE `-32001` frame). |
| `503 Service Unavailable` | `-32002` | Guardrail classifier unavailable under `on_error = "block"`. |
| `502 Bad Gateway` / SSE event | `-32003` | Upstream agent unreachable, unary response exceeds `16 MiB`, or streamed SSE frame exceeds `4 MiB` (terminal SSE `-32003` frame). |

Example content-policy error payload (`-32001`):

```json
{
  "jsonrpc": "2.0",
  "id": "req-1",
  "error": {
    "code": -32001,
    "message": "Request blocked by content policy 'default'",
    "data": {
      "type": "content_policy_violation",
      "policy": "default",
      "scanners": ["prompt_injection"],
      "patterns": []
    }
  }
}
```

Every proxied call records `synapse_a2a_requests_total` and
`synapse_a2a_request_duration_seconds` (see
[Metrics catalogue](../../reference/metrics-catalogue.md#a2a)) and writes a cost-ledger row with
`provider = "a2a"`, `model = <id>`, `route = "a2a:<id>"`, `lane = "a2a"`, and `op = "a2a_call"`.

## Expiry

An agent registered with `ttl_seconds` disappears from discovery and `POST /a2a/agents/{id}` once
that many seconds have passed since it was registered. Expiry is checked when an endpoint is
called, so there is no background clean-up and no delay: the first request after the deadline no
longer sees the agent.

To keep an agent listed with a time to live, have its host register it again before the
deadline. Because registration is first-writer-wins, the host must `DELETE` the agent and then
`POST` it, and the agent is missing from the catalogue between the two calls; see
[Duplicate ids](./admin-api.md#duplicate-ids).
