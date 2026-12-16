---
sidebar_position: 6
title: Access policy (RBAC)
description: Reference for access_policy.toml — least-privilege, default-deny RBAC governing MCP servers/tools and A2A peer agents across SPIFFE workloads, tenants, users, and OAuth 2.0 scopes.
---

`access_policy.toml` defines least-privilege, default-deny role-based access control (RBAC) across both **Agent-to-Tool (`MCP`)** and **Agent-to-Agent (`A2A`)** surfaces in `synapse-gateway`. When enforcing, callers can discover and invoke only the MCP servers, individual MCP tools, and A2A peer agents explicitly granted to their verified identity, tenant, user, and OAuth 2.0 scopes.

The gateway reads the policy from `SYNAPSE_ACCESS_POLICY_PATH` (default `config/access_policy.toml`) at startup according to `SYNAPSE_ACCESS_POLICY_MODE` (default `optional`). `access_policy.toml` uses `deny_unknown_fields`, so unknown keys, empty pattern lists, or malformed SPIFFE patterns fail fast at startup instead of being ignored silently.

## Enforcement modes {#enforcement-modes}

`SYNAPSE_ACCESS_POLICY_MODE` controls how the gateway loads and enforces `SYNAPSE_ACCESS_POLICY_PATH`:

| Mode | Missing file at startup | Present file at startup | Runtime behavior |
| --- | --- | --- | --- |
| `disabled` | Allowed (file is not read) | Ignored | Permissive (`is_enforcing() == false`): all authenticated callers can discover and invoke registered MCP servers/tools and A2A agents |
| `optional` *(default)* | Logs `info` and runs with a permissive policy | Parsed and validated at startup; refuses to start on syntax or validation errors | Permissive when absent (preserving backwards compatibility); **strict default-deny** when the file exists |
| `required` | Refuses to start | Parsed and validated at startup; refuses to start on syntax or validation errors | **Strict default-deny** (`Deny > Allow > Default-Deny`); an empty file (`rules = []`) denies all MCP and A2A access |

Pair `SYNAPSE_ACCESS_POLICY_MODE=required` with `SYNAPSE_AUTH_MODE=strict` in production so principal attributes (`agent_id`, `tenant`, `user`, `scopes`) come exclusively from cryptographically verified SPIFFE mTLS SVIDs, RFC 8693 STS / RFC 9449 DPoP tokens, or OIDC JWTs.

## Evaluation order {#evaluation-order}

When an `AccessPolicy` is enforcing (`is_enforcing() == true`), every discovery check and invocation is evaluated in strict **`Deny > Allow > Default-Deny`** precedence across all `[[rules]]` whose principal matchers match the caller:

1. **Explicit `deny` wins first**: if **any** matching rule with `effect = "deny"` matches the target MCP tool or A2A agent, access is **denied** immediately regardless of rule order or broader `allow` rules.
2. **Explicit `allow`**: otherwise, if **at least one** matching rule with `effect = "allow"` matches the target, access is **allowed**.
3. **Default-deny**: otherwise, access is **denied**.

Rule order in `access_policy.toml` does not affect precedence: a narrow `effect = "deny"` rule placed anywhere in the file always overrides a broad `effect = "allow"` rule.

## Rule schema {#rule-schema}

```toml title="config/access_policy.toml"
[[rules]]
name = "finance-agents-to-erp-and-invoice-a2a"
effect = "allow" # "allow" (default) or "deny"

# Principal matchers (AND across specified fields; omit a field to match any caller)
agents = ["spiffe://prod.acme.internal/ns/finance/sa/*"]
tenants = ["acme"]
users = ["*"]
scopes = ["mcp:erp:read"]

# Resource targets (at least one of `mcp` or `a2a_agents` is required per rule)
mcp = [
  { server = "erp", tools = ["get_*", "list_*"] },
]
a2a_agents = ["invoice-agent", "ghg-*"]

[[rules]]
name = "platform-admins-readonly-github"
effect = "allow"
agents = ["*"]
tenants = ["acme", "globex-*"]
scopes = ["mcp:github:*"]
mcp = [
  { server = "github", tools = ["search_*", "get_*", "list_*"] },
]

[[rules]]
name = "block-destructive-tools-everywhere"
effect = "deny"
mcp = [
  { server = "*", tools = ["delete_*", "drop_*", "destroy_*"] },
]
```

### Principal matchers {#principal-matchers}

A rule matches a caller only when **every** principal field present on the rule matches (**AND** across fields). Within each field's list, matching any single pattern is sufficient (**OR** within a list). Omit a principal field entirely when the rule should apply regardless of that attribute — empty lists such as `agents = []` or `scopes = []` are rejected at startup so an accidentally empty list never widens access.

| Field | Type | Source on `RequestCtx` | Matching semantics |
| --- | --- | --- | --- |
| `agents` | `string[]` | `ctx.agent_id` (verified peer SPIFFE X.509-SVID or JWT `act.sub`) | Requires a non-empty `agent_id`. Accepts `"*"` (any non-empty `agent_id`; `spiffe:`-prefixed values must still be canonical SPIFFE IDs), `"spiffe://<trust-domain>"` (exact trust-domain root), or `"spiffe://<trust-domain>/<path-glob>"`. Trust domains are matched **exactly** before globbing the workload path (`*` matches within non-empty path segments, rejecting `.` and `..`), so `"spiffe://a/*"` never matches `"spiffe://ab/x"`. |
| `tenants` | `string[]` | Resolved `tenant` (`ctx.tenant`, else `SYNAPSE_DEFAULT_TENANT`) | Non-empty wildcard glob (`*` matches zero or more characters), e.g. `"acme"` or `"org-*"`. |
| `users` | `string[]` | `ctx.user` (verified JWT `sub`, or `x-synapse-user` when `SYNAPSE_AUTH_MODE=disabled`) | Requires a non-empty `ctx.user` matching at least one wildcard glob (`*`). |
| `scopes` | `string[]` | `ctx.scopes` (verified OAuth 2.0 `scope` / `scopes` claims from STS, DPoP, or OIDC JWTs) | Caller must hold at least one verified scope matching a wildcard glob (`*`), e.g. `"mcp:erp:*"`. Unauthenticated or header-only requests always have an empty `scopes` list — caller HTTP headers can never spoof OAuth scopes. |

### Resource targets {#resource-targets}

Every `[[rules]]` entry must declare at least one non-empty `mcp` or `a2a_agents` target (or both):

- **`mcp`**: list of `{ server = "<glob>", tools = ["<glob>", ...] }` tables. Both `server` and `tools` are required and must be non-empty; `*` matches zero or more characters on server names and tool names.
- **`a2a_agents`**: non-empty list of agent-ID globs (`*` matches zero or more characters), e.g. `["invoice-agent", "ghg-*"]`.

See [`configuration-keys.md`](../reference/configuration-keys.md#access_policytoml) for the complete key table.

## Discovery filtering and anti-enumeration {#discovery-filtering-and-anti-enumeration}

When `AccessPolicy` is enforcing, discovery endpoints filter inventories to what the caller may use and avoid leaking whether unauthorized targets exist:

- **`GET /mcp/servers`**: returns only registered MCP servers where `allows_mcp_server` is `true` — meaning at least one matching `effect = "allow"` rule grants tools on that server and no matching `effect = "deny"` rule blocks all tools on that server (`tools = ["*"]`). Every returned `endpoint_url` is rewritten to `{gateway}/mcp/{server}` so private upstream URLs and backend headers stay hidden.
- **`ANY /mcp/{server}` HTTP boundary**: server-level RBAC runs **before** allocating an `Mcp-Session-Id` or opening an SSE stream, regardless of whether `{server}` is registered in `McpRegistry`. Disallowed JSON-RPC `POST` requests receive `-32003` (`"Access denied to MCP server '<server>'"`), and disallowed `GET`/`DELETE` requests receive `403 Forbidden`, preventing server-name enumeration and unauthenticated session exhaustion.
- **`tools/list` on `/mcp/{server}`**: after checking `allows_mcp_server`, the gateway fetches the upstream tool list and retains only tools where `allows_mcp_tool` is `true` (so tools blocked by a `deny` rule such as `delete_*` are hidden from the agent's tool list as well as blocked on `tools/call`).
- **`GET /.well-known/a2a-agent-catalog.json`**: filters the catalog's `agents` array to entries where `allows_a2a_agent` is `true`.
- **`GET` / `HEAD` `/a2a/agents/{id}/resolve` and `/a2a/agents/{id}/.well-known/agent-card.json`**: evaluates `allows_a2a_agent` **before** checking `A2aRegistry`, returning `403 Forbidden` uniformly for disallowed agent IDs so callers cannot enumerate registered vs unregistered agents.

## Invocation error codes {#invocation-error-codes}

| Surface | Endpoint / Method | HTTP status | JSON-RPC error code | Message |
| --- | --- | --- | --- | --- |
| MCP server gate | `POST /mcp/{server}` (any JSON-RPC request when server denied) | `200 OK` (JSON-RPC error envelope) | `-32003` | `"Access denied to MCP server '<server>'"` |
| MCP session / stream gate | `GET` or `DELETE /mcp/{server}` (when server denied or `Mcp-Session-Id` belongs to another `(server, principal)`) | `403 Forbidden` | — | Empty body |
| MCP tool gate | `POST /mcp/{server}` (`tools/list` when server denied) | `200 OK` (MCP JSON-RPC error) | `-32003` | `"Access denied to MCP server '<server>'"` |
| MCP tool gate | `POST /mcp/{server}` (`tools/call` when tool denied) | `200 OK` (MCP JSON-RPC error) | `-32003` | `"Access denied for tool '<tool>' on MCP server '<server>'"` |
| A2A discovery | `GET` / `HEAD` `/a2a/agents/{id}/resolve`, `/.well-known/agent-card.json` | `403 Forbidden` | — | Empty body |
| A2A invocation | `POST /a2a/agents/{id}` | `403 Forbidden` | `-32005` | `"Access to A2A agent '<id>' denied by policy"` |

Denied `tools/call` and `POST /a2a/agents/{id}` requests fail closed inside the gateway without opening or reusing an upstream connection.

## Metrics and cost ledger {#metrics-and-cost-ledger}

When `AccessPolicy` is enforcing (`is_enforcing() == true`), every policy check records:

- **`synapse_rbac_decisions_total{surface, effect}`** — counter with `surface = "mcp" | "a2a"` and `effect = "allow" | "deny"`.
- **Surface request counters** — denied MCP calls increment `synapse_mcp_requests_total{server, tool, outcome="denied"}` (`tool = "_list"` for `tools/list`), and denied A2A calls increment `synapse_a2a_requests_total{agent, method, mode, outcome="denied"}`.
- **Audit ledger rows** — denied `tools/call` requests write a `UsageEntry` with `provider = "mcp"`, `model = "<server>/<tool>"`, `route = "mcp:<server>"`, `lane = "mcp"`, `op = "mcp_call"`, and `status = "denied"`. Denied `POST /a2a/agents/{id}` requests write a `UsageEntry` with `provider = "a2a"`, `model = "<id>"`, `route = "a2a:<id>"`, `lane = "a2a"`, `op = "a2a_call"`, and `status = "denied"`.

See [Metrics catalogue](../reference/metrics-catalogue.md#access-policy-rbac) and [Cost ledger](../guides/cost-ledger.md) for full schemas.
