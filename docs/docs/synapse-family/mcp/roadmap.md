---
sidebar_position: 5
title: MCP roadmap
description: What Synapse's MCP gateway surfaces do not support yet.
---

`synapse-gateway` mounts a multi-tenant governed MCP proxy (`GET /mcp/servers`, `ANY /mcp/{server}`)
seeded from `config/mcp.toml` and `/internal/mcp/servers`, with tenant-scoped self-service
registration at `POST /mcp/servers`, `GET`, `PUT` and `DELETE /mcp/servers/{name}`,
while `synapse-mcp` also provides a standalone loopback router (`mcp_gateway_router`). Not yet
supported:

- **Tool aggregation across servers.** There is no merged single-endpoint tool namespace. Callers
  discover authorized servers via `GET /mcp/servers` and connect to each server at its own
  `/mcp/<server>` path.
- **Legacy HTTP+SSE upstream transport.** Upstream MCP servers must speak MCP Streamable HTTP;
  servers that implement only the deprecated HTTP+SSE transport cannot be registered.
- **Resources, prompts, and other MCP capabilities.** Only `tools/list` and `tools/call` are
  proxied.
- **Immediate cross-replica propagation of runtime registrations.** With
  `SYNAPSE_REGISTRY_BACKEND` set, a
  registration made at runtime — through `POST /mcp/servers` or `POST /internal/mcp/servers` — is
  durable and shared through the registration store, and survives a restart of the replica that
  received it. A running replica picks up what the others wrote only as fast as it re-reads the
  store, and a reload is not one of those reads: it re-reconciles `config/mcp.toml` and CRDs
  without touching the store. Set `SYNAPSE_REGISTRY_RESYNC_SECS` to re-read it periodically, which
  bounds how stale a replica can be by that interval (a declarative entry keeps winning over a
  persisted row of the same name, and a write the replica has just made is never rolled back);
  leave it unset — the default — and a registration or deregistration made on one replica
  becomes visible to the others only when they restart. Propagation is never instant either way,
  so two replicas can disagree for up to one interval. A related consequence, which the re-sync
  bounds but does not remove:
  because a deregistration decides whether there is anything to tombstone by reading the replica's
  own memory, deregistering through replica A a row that replica B created after A last read the
  store answers "not registered" and leaves B's row live in the store. Without
  `SYNAPSE_REGISTRY_BACKEND`, runtime registrations are in memory only and are lost on restart.
  Seed servers that must be identical fleet-wide via `config/mcp.toml` (`SYNAPSE_MCP_PATH`) or a
  `SynapseMcpServer` CRD, which every replica re-reads on boot and on every reload.
- **Per-scope rate limits, quotas, or caps on self-service registrations.** `POST /mcp/servers`
  and `PUT`/`DELETE /mcp/servers/{name}` are not rate-limited and there is no cap on how many
  registrations one tenant or workspace may hold. A `DELETE` never removes a row — it rewrites it as
  a permanent tombstone (see [Registration](registration.md#tombstones)) — so repeated
  register/deregister cycles accumulate rows that nothing prunes; the expiry sweep
  (`SYNAPSE_REGISTRY_EXPIRY_SWEEP_SECS`) deliberately never deletes a tombstone. Every row is read
  back by every replica at every boot — and on every re-sync tick where
  `SYNAPSE_REGISTRY_RESYNC_SECS` is set — so growth here is paid at startup on each one, and again
  per interval. That unscoped read stops at 50,000 rows and logs a warning naming how many it
  fetched;
  registrations beyond that point are not loaded and will resolve at an ancestor scope or not at
  all. Every read that hits the cap — the boot one included, so this does not depend on a re-sync
  being configured — also increments `synapse_registry_list_all_truncated_total`, so a
  partially-loaded replica is visible in metrics rather than only in logs. Until quotas exist,
  bound this by operator policy at the edge.
- **Delegated user OAuth to upstream MCP servers.** There is no user-consent flow,
  authorization-code exchange, per-user token store, or refresh handling. An OAuth-protected
  upstream still needs a static credential supplied in a registration's `headers`; see
  [Registration](registration.md#not-built-delegated-user-oauth).
- **Metering and ledgering on the self-service registration routes.** `POST /mcp/servers` and
  `GET`/`PUT`/`DELETE /mcp/servers/{name}` take no quota lease, record no request
  metrics, write no `mcp_call` ledger rows, and run no Service Extension callout. The catalog route
  and the `/mcp/{server}` data plane do all of those.
- **No way to list a tenant's paused servers.** `PUT /mcp/servers/{name}` with `"enabled": false`
  writes a reversible pause that keeps the row's credential, and such a row is deliberately absent
  from the catalog — `GET /mcp/servers` is the agent-facing discovery surface and omits every
  non-serving row. `GET /mcp/servers/{name}` reports it, so a paused server can be inspected and
  resumed **by name**, but there is no route that enumerates them. A management UI has to track the
  names it paused; see [Registration](registration.md#pausing-and-resuming).
- **No backfill for at-rest credential encryption.** `SYNAPSE_REGISTRY_ENCRYPTION_KEY` encrypts
  outbound `headers` on rows written *after* it is set. Rows already in the store — tombstones
  included, which retain a real credential and are never swept — stay in cleartext until something
  rewrites them, and nothing in the gateway rewrites them for you. Unsetting the key is recoverable;
  rotating it is not. See
  [Credentials at rest](registration.md#credentials-at-rest).
- **Single active `ContextStore` binding in standalone `mcp_gateway_router`.** When embedding
  `synapse-mcp::mcp_gateway_router` standalone with `synapse-context` (instead of running
  `synapse-gateway`'s multi-tenant 256-client LRU pool), one `ContextStore` binding is active at
  a time per sandbox process.

The same gaps are listed alongside the rest of Synapse in
[Limitations and roadmap](../../reference/limitations-roadmap.md#synapse-mcp).
