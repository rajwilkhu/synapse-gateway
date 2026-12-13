---
sidebar_position: 1
title: synapse-a2a
description: synapse-a2a is an in-memory agent-to-agent (A2A) registry that the Synapse gateway pairs with URL-rewritten discovery and a guarded JSON-RPC 2.0 + SSE data-plane proxy on its API port.
---

`synapse-a2a` is an in-memory registry of agent-to-agent
([A2A](https://a2a-protocol.org/)) agents. Services that host agents register them, and
`synapse-gateway` pairs the registry with a data-plane proxy: it rewrites discovery URLs to
`{gateway}/a2a/agents/{id}` so upstream agent URLs remain private, and proxies A2A JSON-RPC 2.0
and Server-Sent Events (SSE) traffic through gateway authentication, verified `x-synapse-*`
identity stamping, input and output guardrail screening (`lane="a2a"`), `synapse_a2a_*` metrics,
and `a2a_call` cost-ledger rows.

The `synapse-a2a` library crate itself stays a lightweight registry and discovery router; the
data-plane proxy lives in `synapse-gateway`.

## When to use it

Use the registry and proxy when several agent hosts and several clients need one stable,
governed place to discover and call agents by id, and you already run the Synapse gateway. Agent
hosts register over HTTP on private cluster addresses or are listed in a seed file; clients
discover and invoke every agent through the gateway's API address without direct network access
to the upstream hosts.

Because the registry lives in the memory of each gateway process, it suits a single gateway
instance or a set of agents that is known at startup. See
[Running more than one instance](#running-more-than-one-instance).

## How it fits

The gateway binary serves both discovery and the data-plane proxy. At startup it creates one
registry, validates any explicit per-agent guardrail `policy` names, seeds the registry from
`a2a.toml` if the file exists, and serves the public discovery and proxy routes on its API
listener, `SYNAPSE_ADDR` (default `0.0.0.0:8080`), and the admin routes on `SYNAPSE_ADMIN_ADDR`
(default `127.0.0.1:8081`). There is no separate process:

```text
agent host ──POST   /internal/a2a/agents────────────────▶ synapse-gateway :8081 (admin)
agent host ──DELETE /internal/a2a/agents/{id}───────────▶ same
client     ──GET    /.well-known/a2a-agent-catalog.json─▶ synapse-gateway :8080 (rewrites URLs)
client     ──GET    /a2a/agents/{id}/resolve────────────▶ same
client     ──POST   /a2a/agents/{id}────────────────────▶ same ──▶ auth + guardrails ──▶ agent host
```

| Method | Path | Purpose |
|---|---|---|
| `POST` | `/internal/a2a/agents` | [Register an agent](./admin-api.md). |
| `DELETE` | `/internal/a2a/agents/{id}` | [Remove an agent](./admin-api.md). |
| `GET` | `/.well-known/a2a-agent-catalog.json` | [List the agents](./discovery.md) (rewritten to gateway URLs). |
| `GET` | `/a2a/agents/{id}/.well-known/agent-card.json` | [One agent's card](./discovery.md) (with `url` rewritten). |
| `GET` | `/a2a/agents/{id}/resolve` | [One agent's gateway endpoint and card](./discovery.md). |
| `POST` | `/a2a/agents/{id}` | [Proxy A2A JSON-RPC 2.0 and SSE calls](./discovery.md#post-a2aagentsid). |

The same endpoints are listed with the rest of the gateway's API in
[A2A agent registry](../../reference/http-api.md#a2a-agent-registry). Public discovery and
`POST /a2a/agents/{id}` sit behind `GatewayAuth` (`SYNAPSE_AUTH_MODE`); proxied calls stamp
verified `x-synapse-*` headers on upstream requests, record `synapse_a2a_requests_total` and
`synapse_a2a_request_duration_seconds`, and write `a2a_call` rows to the cost ledger.

:::warning
The `/internal/` endpoints have no authentication. Keep `SYNAPSE_ADMIN_ADDR` reachable only
by the services that register agents; see
[The A2A admin endpoints are open](../../operating/security.md#the-a2a-admin-endpoints-are-open).
:::

## Running more than one instance

Each gateway process has its own registry, and nothing is persisted. An agent registered
through the admin API exists only on the instance that received the call, and every
registration is lost on restart. Behind a load balancer, clients would see a different
catalogue depending on which instance answered.

To keep instances consistent, list shared agents in [`a2a.toml`](./static-seed.md) so every
instance seeds the same catalogue at startup, and block the admin endpoints. See also
[Limitations](../../reference/limitations-roadmap.md#operations).

## Using the crate

`synapse-a2a` is also a library. To serve the registry from your own axum application, see
[Crate API](./crate-api.md).
