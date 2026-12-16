---
sidebar_position: 5
title: MCP roadmap
description: What Synapse's MCP gateway surfaces do not support yet.
---

`synapse-gateway` mounts a multi-tenant governed MCP proxy (`GET /mcp/servers`, `ANY /mcp/{server}`)
seeded from `config/mcp.toml` and `/internal/mcp/servers`, while `synapse-mcp` also provides a
standalone loopback router (`mcp_gateway_router`). Not yet supported:

- **Tool aggregation across servers.** There is no merged single-endpoint tool namespace. Callers
  discover authorized servers via `GET /mcp/servers` and connect to each server at its own
  `/mcp/<server>` path.
- **Legacy HTTP+SSE upstream transport.** Upstream MCP servers must speak MCP Streamable HTTP;
  servers that implement only the deprecated HTTP+SSE transport cannot be registered.
- **Resources, prompts, and other MCP capabilities.** Only `tools/list` and `tools/call` are
  proxied.
- **In-memory dynamic registrations per instance.** Servers added at runtime via
  `POST /internal/mcp/servers` live in memory on the instance that received the admin call; seed
  shared fleet-wide servers via `config/mcp.toml` (`SYNAPSE_MCP_PATH`).
- **Single active `ContextStore` binding in standalone `mcp_gateway_router`.** When embedding
  `synapse-mcp::mcp_gateway_router` standalone with `synapse-context` (instead of running
  `synapse-gateway`'s multi-tenant 256-client LRU pool), one `ContextStore` binding is active at
  a time per sandbox process.

The same gaps are listed alongside the rest of Synapse in
[Limitations and roadmap](../../reference/limitations-roadmap.md#synapse-mcp).
