---
sidebar_position: 2
title: Registration
description: Seed upstream MCP servers from config/mcp.toml with ${ENV_VAR} backend credential isolation, let tenants register their own at /mcp/servers, manage them over /internal/mcp/servers, or register them in Rust.
---

Synapse only routes MCP calls to registered servers. You can seed fleet-wide upstream MCP servers
declaratively at startup from `config/mcp.toml`, let a tenant register its own over the self-service
API, register and deregister fleet-wide servers over the admin API, or populate `McpRegistry`
directly in Rust.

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

## Tenant-scoped self-service registration {#self-service-registration}

Besides the operator-only admin API below, `synapse-gateway` mounts three tenant-facing routes on
`SYNAPSE_ADDR` behind `GatewayAuth`, so a tenant can register its own upstream MCP servers without
an operator editing `config/mcp.toml`:

| Route | Purpose |
|---|---|
| `POST /mcp/servers` | Register (or hot-swap) an upstream at the caller's own scope. |
| `GET /mcp/servers/{name}` | Read one registration back. |
| `DELETE /mcp/servers/{name}` | Tombstone a registration the caller's own scope owns. |

There is **no new list route**. `GET /mcp/servers` is the pre-existing governed catalog, and it is
scope-aware: it lists every name that resolves through the caller's scope chain, still RBAC-filtered
and still rewritten to `{gateway}/mcp/{name}` with no upstream URL, policy, or source.

### Scopes and most-specific-first resolution {#scopes-and-resolution}

Every registration is owned by exactly one scope:

| Scope | Components | Who writes it |
|---|---|---|
| Fleet | neither tenant nor workspace | Operators only, via `config/mcp.toml` (`SYNAPSE_MCP_PATH`), a `SynapseMcpServer` CRD, or `POST /internal/mcp/servers`. |
| Tenant | tenant | The tenant itself, via `POST /mcp/servers`. |
| Workspace | tenant + workspace | A caller sending both headers, via `POST /mcp/servers`. |

The caller's own scope comes from the tenant `GatewayAuth` resolved for the request
(`x-synapse-tenant`) plus `x-synapse-workspace`.
Both components are ignored when empty, a workspace never substitutes for a missing tenant, and a
caller with no tenant resolves at **fleet** scope. A scope with a workspace but no tenant is invalid
and is rejected at registration, as is an empty-string tenant or workspace component.

:::warning[Tenant scoping is an isolation boundary only under `SYNAPSE_AUTH_MODE=strict`]

How much of a boundary the owning scope is depends entirely on
[`SYNAPSE_AUTH_MODE`](security.md), and **the default is the weakest
setting**:

| `SYNAPSE_AUTH_MODE` | Where the tenant comes from | Is the scope a boundary? |
|---|---|---|
| `strict` | The verified token's own `tenant` claim. `x-synapse-tenant` is ignored. | **Yes** — and an unauthenticated request never reaches these routes. |
| `permissive` | The token's `tenant` claim, falling back to `x-synapse-tenant` when the token carries none. | Only for callers whose token carries a tenant. |
| `disabled` *(the default when the variable is unset)* | `x-synapse-tenant`, read straight off the wire. | **No** — the scope is caller-asserted. |

Under `disabled` and under `permissive` with a tenant-less token, any caller can register at another
tenant's scope, tombstone that tenant's registrations, and read back its upstream URLs in full,
simply by setting a header. The self-service routes are what first make `x-synapse-tenant` a
*write-authorization and disclosure* boundary rather than an attribution label, so run them under
`strict` if you rely on that boundary.

A tenant string is also taken byte-for-byte, with no trimming: a whitespace-only
`x-synapse-tenant: " "` is non-empty, so it resolves to its own tenant namespace — distinct from the
fleet and from any trimmed spelling of the same value.

:::

Resolving a server name walks that chain **most specific first** — workspace, then tenant, then
fleet — and the first row found at any level ends the walk. So a tenant's own `github` wins over a
fleet `github`, and a workspace's own `github` wins over both.

### A tombstone blocks inheritance; it does not unmask a parent {#tombstones}

`DELETE /mcp/servers/{name}` does not delete the row. It rewrites it as a **tombstone** at the
caller's own scope, and a tombstone *terminates* the walk rather than falling through to the parent
scope. Two consequences matter in practice:

- **`DELETE` only removes a registration the caller made at its own scope.** Deleting a name the
  tenant merely *inherits* from the fleet returns `404` and leaves the server visible — there is no
  row at the tenant's own scope to tombstone.
- **A tenant can still opt out of an operator-provided server, in two steps.** Registering its own
  `github` and then deleting it leaves a tombstone at tenant scope, so after that sequence the
  tenant sees **no** `github` at all — not from `GET /mcp/servers/{name}`, not in the catalog, and
  not through the `/mcp/github` proxy — while the fleet row stays untouched for every other tenant.
  This is deliberate: falling back to the fleet seed once a tenant removes its own registration
  would silently route that tenant's traffic to a **differently credentialed** upstream. The block
  is one-way — registering the name again replaces the tombstone with a fresh row of the tenant's
  own, but nothing restores inheritance from the parent scope.

A tombstone never expires. It is persisted with no expiry regardless of the TTL of the registration
it replaced, and the expiry sweep skips it, so neither a restart nor a replica's boot-time load can
turn a blocked name back into an inherited one.

### Two gates, and deny wins {#two-gates}

Scope resolution decides **existence**; [`access_policy.toml`](../../configuration/access-policy.md)
RBAC decides **access**. Both must pass, and either failing denies. On the data plane RBAC is
evaluated first and unconditionally — it reads no registry state — so a denied caller gets the same
answer whether or not the server exists anywhere in or out of its scope.

`GET /mcp/servers/{name}` is RBAC-gated on the same policy as the catalog, and returns the *same*
`404` body for "RBAC denies you this server" as for "no such server". Existence is never revealed to
a caller who is not allowed the server.

### `POST /mcp/servers` {#post-mcpservers}

```bash
curl -s -X POST https://gateway.internal/mcp/servers \
  -H 'Content-Type: application/json' \
  -H 'x-synapse-tenant: acme' \
  -d '{
    "name": "crm",
    "url": "https://crm.acme.internal/mcp",
    "ttl_seconds": 3600,
    "policy": "strict-tools",
    "headers": { "Authorization": "Bearer acme-crm-token" }
  }'
```

The body takes the same fields as `POST /internal/mcp/servers` (`name`, `url`, `ttl_seconds`,
`policy`, `headers`), checked by the same validators, and `headers` are likewise stored verbatim
without `${ENV_VAR}` expansion. There is **no** `tenant`, `workspace`, or `scope` field: the owning
scope comes only from the caller's resolved identity (see the
[auth-mode caveat](#scopes-and-resolution) above for what "resolved" is worth in each mode), and a
body claiming another tenant's scope is not merely ignored — the field does not exist to
deserialize.

| Status | When |
|---|---|
| `201 Created` | Registered. The body echoes `name`, the canonicalized `url`, and the `scope` it was written at (`{"tenant": …, "workspace": …}`). |
| `400 Bad Request` | `name`, `url`, or `headers` fail validation, or `name` is the reserved name `servers`. |
| `403 Forbidden` | The caller resolved at fleet scope, i.e. has no tenant (see [below](#fleet-rows-are-operator-seeded)). |
| `503 Service Unavailable` | A durable [registration store](#durable-registration-store) is attached and the write to it failed. Nothing was registered; memory is never allowed to run ahead of the store. |

Registering a name that already exists at the same scope hot-swaps its URL, policy, headers, and
expiry, exactly as the admin route does at fleet scope.

`servers` is rejected as a server name **on self-service registration**, because axum prefers the
static `/mcp/servers` segment over the `ANY /mcp/{server}` proxy parameter, so a server by that name
could be read and deleted but never actually called. The operator admin route and declarative config
do not enforce the restriction, so an operator can still create such a row.

### `GET /mcp/servers/{name}` {#get-mcpserversname}

Resolves one name through the caller's scope chain, exactly as the data plane does. **What the `200`
body contains depends on who owns the row that resolved:**

```json title="A row owned by the caller's own tenant"
{
  "name": "crm",
  "url": "https://crm.acme.internal/mcp",
  "policy": "strict-tools",
  "source": "runtime",
  "inherited": false
}
```

```json title="A row inherited from the fleet"
{
  "name": "github",
  "inherited": true
}
```

An operator-authored fleet row's upstream URL, policy, and source are never disclosed to a tenant —
the catalog takes the same position — so only the name and the `inherited` flag come back. The
disclosure boundary is the **tenant**, not the exact scope: a workspace caller sees its own tenant's
rows in full, deliberately, because `x-synapse-workspace` is not an authenticated boundary in any
auth mode, so a workspace-exact boundary would be bypassed by simply dropping the header.

Outbound `headers` are omitted in **both** shapes. They are upstream credentials, and no caller of
this route has reason to read them back, not even the registration's owner.

A `404` with a single fixed body covers every reason a name cannot be served — unregistered,
registered only in another tenant's scope, RBAC-denied, or malformed. The byte identity is the
point: anything that varied by reason would let a prober map another tenant's registrations.

### `DELETE /mcp/servers/{name}` {#delete-mcpserversname}

| Status | When |
|---|---|
| `204 No Content` | A row at exactly the caller's own scope was tombstoned. Repeating the call answers `204` again — the tombstone is itself a row at that scope — so the route is idempotent for the caller. |
| `403 Forbidden` | The caller resolved at fleet scope, i.e. has no tenant. Checked before the name is even inspected. |
| `404 Not Found` | No row at exactly the caller's own scope, including a name that resolves for the caller only because an **ancestor** scope registered it. Byte-identical to the `GET` `404`, and identical for both reasons. |
| `503 Service Unavailable` | The durable store's tombstone write failed. Nothing was deregistered, and the registration is still live and still routing traffic. |

### Fleet rows are operator-seeded only {#fleet-rows-are-operator-seeded}

`POST /mcp/servers` and `DELETE /mcp/servers/{name}` **reject a caller that resolves at fleet
scope — one with no tenant at all — with `403`** and write nothing. They cannot create or tombstone fleet-wide rows at all. The asymmetry is
deliberate and you will hit it: a fleet row is inherited by every tenant and a fleet tombstone would
blind every tenant at once, so fleet rows stay operator-seeded through `config/mcp.toml`
(`SYNAPSE_MCP_PATH`), a `SynapseMcpServer` CRD, or the loopback admin API.

`GET /mcp/servers/{name}` carries no such guard — resolving fleet-ward is exactly what the ancestor
chain is for — but a caller with no tenant owns nothing, so every row it can resolve comes
back in the `{"name": …, "inherited": true}` shape.

### Observability on these routes {#self-service-observability}

The three self-service routes are **not yet metered or ledgered**: they take no quota lease, record
no request metrics, write no `mcp_call` usage-ledger rows, and run no
[Service Extension](../../configuration/service-extensions.md) callout. The catalog route
(`GET /mcp/servers`) and the `/mcp/{server}` data plane do all of those, and are unchanged. Letting
an extension rewrite the tenant on a write path would make it a second input to a registration's
owning scope, so it is deliberately absent here rather than copied from the catalog handler.

## Durable registration store {#durable-registration-store}

By default the registry lives in memory only and nothing registered at runtime survives a restart.
Set `SYNAPSE_REGISTRY_BACKEND` to attach a durable store, and scoped registrations become durable
and shared through it:

| Variable | Default | Description |
|---|---|---|
| `SYNAPSE_REGISTRY_BACKEND` | — | `sqlite` or `postgres`. Unset or empty attaches no store — the zero-change default. |
| `SYNAPSE_REGISTRY_DSN` | — | Connection string for the registration store, its own pool. Required once `SYNAPSE_REGISTRY_BACKEND` is set; naming a backend without one fails startup. |
| `SYNAPSE_REGISTRY_EXPIRY_SWEEP_SECS` | `60` | How often, in seconds, the background sweep deletes expired rows from the store. Records `synapse_registry_expiry_sweep_total{outcome}`. |
| `SYNAPSE_REGISTRY_RESYNC_SECS` | — (off) | How often, in seconds, a running replica re-reads the store, so a registration made on another replica reaches this one without restarting it. Unset or `0` leaves it off. Records `synapse_registry_resync_total{outcome}`. |

Each backend sits behind its own non-default Cargo feature — `registrations-sqlite` and
`registrations-postgres` — and naming a backend this binary was not compiled with fails startup with
a message saying which feature is missing. Both backends create their schema on connect from the
same `migrations/0003_mcp_registrations.sql`, so there is no separate migration runner to invoke.

:::danger[Credentials at rest]

A registration's `headers` — the field whose purpose is `Authorization: Bearer …` — are serialised
to JSON and written to the store **verbatim and unencrypted**. Before tenant-scoped registration
these values lived only in process memory, reaching it through `config/mcp.toml`'s
[`${ENV_VAR}` expansion](#env-var-credential-expansion) precisely so they were never in a file; a
self-service registration persists them. So:

- **`SYNAPSE_REGISTRY_DSN` points at a secret store** and must be treated as one — restrictive
  filesystem permissions on a SQLite file, an encrypted volume, or Postgres TDE.
- **Database backups, snapshots, and read replicas now carry every tenant's upstream credentials.**
  Anyone who can restore a backup can read them.

`GET /mcp/servers/{name}` never returns `headers`, and `Debug` formatting redacts every value, so
they do not reach logs or API responses. Nothing redacts them in the store itself.

:::

How the store and memory relate:

- **Write-through, not write-behind.** `POST` and `DELETE` persist first and mutate memory only once
  the store write succeeded, which is why a store failure is a `503` rather than a success that
  memory alone believes.
- **A deregistration is persisted as a tombstone, never as a row deletion.** Deleting the row would
  let a restart (or another replica's load) see no row at all and fall through to a
  differently-credentialed parent scope.
- **Rows are loaded back into memory once, at boot**, before declarative config is reconciled — so a
  `config/mcp.toml` or CRD entry deterministically overrides a stale persisted row of the same name,
  and keeps overriding it on every subsequent reload. A reload re-reconciles declarative config but
  never re-loads from the store. See the [MCP roadmap](roadmap.md) for what that means across
  replicas.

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

| Status | When |
|---|---|
| `204 No Content` | Registered. |
| `400 Bad Request` | `name`, `url`, or `headers` fail validation — for example path traversal characters in `name`, a non-`http(s)` or credential-bearing `url`, or CR/LF in header names or values. |
| `503 Service Unavailable` | A durable [registration store](#durable-registration-store) is attached and the write to it failed. Nothing was registered. The payload was fine, so this is not a `400`: an operator must not be sent to debug a request that was never the problem. |

Registering a name that already exists hot-swaps its URL, policy, headers, and expiry: stale
pooled upstream connections for the old URL are swept automatically on subsequent lookups.

### `DELETE /internal/mcp/servers/{name}` {#delete-internalmcpserversname}

Removes the fleet-scoped registration.

| Status | When |
|---|---|
| `204 No Content` | The row was tombstoned, **or** no such name was registered. This route does not distinguish the two. |
| `503 Service Unavailable` | A durable [registration store](#durable-registration-store) is attached and the tombstone write to it failed. Nothing was deregistered and the server is still live and still routing traffic, so a `204` here would tell an operator it was gone while it demonstrably was not — the same answer the tenant-facing `DELETE /mcp/servers/{name}` gives for the same failure. |

Internally the row is tombstoned rather than erased, exactly as at tenant scope; because the fleet
scope has no parent to fall through to, a tombstoned fleet row is indistinguishable from an absent
one through every read. A tenant's own registration of the same name is more specific and keeps
resolving.

## Expiry {#expiry}

A registration with `ttl_seconds` stops resolving once that many seconds have passed:

- In `synapse-gateway`, authorized calls to an unknown or expired server fail without any
  upstream network call with JSON-RPC error `-32004` (`"Unknown or expired MCP server '<name>'"`),
  and expired servers disappear immediately from `GET /mcp/servers`. (When `access_policy.toml` is
  enforcing, disallowed callers receive `-32003` before registry lookup so they cannot probe
  which servers are registered.)
- In standalone `synapse-mcp::mcp_gateway_router`, calls fail with MCP error
  `unknown or expired mcp server '<name>'`.

Two `ttl_seconds` boundaries are worth knowing, since callers reach both:

- **`ttl_seconds: 0`** is accepted and answers `201`, writing a row that is already expired. It
  never resolves, and the next expiry sweep removes it.
- **A very large `ttl_seconds`** means "expires at the maximum representable instant",
  `9999-12-31T23:59:59.999999999Z`, not an overflow. Expiries are clamped to that ceiling because
  the durable store encodes them as fixed-width RFC3339 text and compares them as text; a year past
  9999 would widen the encoding, becoming unreadable on the next boot and sorting as though it had
  already expired. `ttl_seconds` beyond roughly 8.3e12 is treated as no expiry at all — the same
  "effectively never" answer by another route.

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

Scoped registrations use `register_scoped` / `deregister_scoped` / `resolve_scoped_at` with an
`McpScope`, and `McpRegistry::with_store` attaches a `RegistrationStore`. Call
`McpRegistry::hydrate` once at boot — before the first `reconcile_declarative` — to load persisted
rows back into memory.

## Not built: delegated user OAuth {#not-built-delegated-user-oauth}

**Synapse does not broker OAuth to upstream MCP servers on an end user's behalf.** There is no
user-consent flow, no authorization-code exchange, no per-user token store, and no refresh handling
for upstream MCP servers anywhere in this codebase.

An OAuth-protected MCP server therefore still needs a **static credential supplied in `headers`** at
registration time — a long-lived token, a service-account credential, or an API key — exactly like
any other upstream. That credential is shared by every caller the registration serves, is injected by
the gateway on upstream connections, and is never returned by any read route.

Verified caller identity (`x-synapse-tenant`, `x-synapse-workspace`, `x-synapse-user`,
`x-synapse-agent-id`) is still stamped on upstream calls, so an upstream can attribute a request to
a user — see [Identity injection](identity-injection.md) — but attribution is not delegated
authorization, and the upstream credential is the registration's, not the user's.
