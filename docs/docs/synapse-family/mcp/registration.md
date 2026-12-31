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

Besides the operator-only admin API below, `synapse-gateway` mounts four tenant-facing routes on
`SYNAPSE_ADDR` behind `GatewayAuth`, so a tenant can register its own upstream MCP servers without
an operator editing `config/mcp.toml`:

| Route | Purpose |
|---|---|
| `POST /mcp/servers` | Register (or hot-swap) an upstream at the caller's own scope. |
| `GET /mcp/servers/{name}` | Read one registration back. |
| `PUT /mcp/servers/{name}` | Update a registration the caller's own scope owns — rotate its credential, or pause and resume it. |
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

### Granting RBAC on self-service servers {#rbac-on-self-service-servers}

This is configuration rather than code, and it is the one place a reader will otherwise conclude
self-service registration is broken.

[RBAC](../../configuration/access-policy.md) is **default-deny** when the policy is enforcing
(`SYNAPSE_ACCESS_POLICY_MODE=required`, or `optional` with the file present): `allows_mcp_server`
starts from "denied" and only a matching `effect = "allow"` rule flips it. A customer-registered
server therefore resolves through the scope chain and is still denied by both gates — the catalog
omits it and `/mcp/{name}` answers `-32003` — until a rule names it.

Customer server names are arbitrary and created at runtime, so **no startup policy can enumerate
them**. Both `server` and `tools` are wildcard globs, so the grant an operator writes is a `*`
scoped to that tenant's principal:

```toml title="config/access_policy.toml"
# Let every caller attributed to `acme` use the servers `acme` registers for itself.
# `server = "*"` is what makes a name created at runtime grantable at all.
[[rules]]
name = "acme-self-service-mcp"
effect = "allow"
tenants = ["acme"]
mcp = [
  { server = "*", tools = ["*"] },
]

# Deny still wins, and it composes per-tool: destructive tools stay blocked on
# every server, self-service ones included, without naming any of them.
[[rules]]
name = "block-destructive-tools-everywhere"
effect = "deny"
mcp = [
  { server = "*", tools = ["delete_*", "drop_*", "destroy_*"] },
]
```

With those two rules, `acme`'s own `crm` is discoverable and callable, `crm`'s `delete_record` is
refused on `tools/call` and hidden from `tools/list`, and a caller attributed to any other tenant
matches neither rule and is denied outright.

Note the asymmetry between the two gates, because it is easy to misread: a `deny` rule removes a
server from **discovery** only when it blocks *all* that server's tools (`tools = ["*"]`). The
narrower deny above leaves the server discoverable and blocks the matching tools individually, which
is what you want — an agent sees the server and the tools it may actually call.

:::warning[A wildcard allow is only as scoped as the tenant it names]

`tenants = ["acme"]` matches the tenant the gateway **resolved** for the request, and under the
default `SYNAPSE_AUTH_MODE=disabled` that is `x-synapse-tenant` read straight off the wire. A rule
scoped to a tenant principal is then scoped to a *caller-asserted* identity, and `server = "*"` is a
broad grant to assert into. Pair this pattern with `SYNAPSE_AUTH_MODE=strict` and a tenant-bearing
token, as the [scope caveat](#scopes-and-resolution) above says.

:::

### `POST /mcp/servers` {#post-mcpservers}

```bash
curl -s -X POST https://gateway.internal/mcp/servers \
  -H 'Content-Type: application/json' \
  -H 'x-synapse-tenant: acme' \
  -d '{
    "name": "crm",
    "url": "https://crm.acme.example.com/mcp",
    "ttl_seconds": 3600,
    "policy": "strict-tools",
    "read_only": false,
    "headers": { "Authorization": "Bearer acme-crm-token" }
  }'
```

The body takes the same fields as `POST /internal/mcp/servers` (`name`, `url`, `ttl_seconds`,
`policy`, `headers`), checked by the same validators **plus a tenant-facing URL policy the operator
routes do not apply** (see [below](#tenant-facing-url-policy)), and `headers` are likewise stored
verbatim without `${ENV_VAR}` expansion. It also takes one field the operator route does not:
`read_only` (boolean, optional, default `false`) — see
[Read-only servers](#read-only-servers). There is **no** `tenant`, `workspace`, or `scope` field: the owning
scope comes only from the caller's resolved identity (see the
[auth-mode caveat](#scopes-and-resolution) above for what "resolved" is worth in each mode), and a
body claiming another tenant's scope is not merely ignored — the field does not exist to
deserialize.

| Status | When |
|---|---|
| `201 Created` | Registered. The body echoes `name`, the canonicalized `url`, and the `scope` it was written at (`{"tenant": …, "workspace": …}`). |
| `400 Bad Request` | `name`, `url`, or `headers` fail validation, `name` is the reserved name `servers`, or the body is not valid JSON. |
| `403 Forbidden` | The caller resolved at fleet scope, i.e. has no tenant (see [below](#fleet-rows-are-operator-seeded)). |
| `413 Payload Too Large` | The body exceeded the 2 MB limit axum buffers on this router. |
| `415 Unsupported Media Type` | The request did not declare `Content-Type: application/json`. |
| `422 Unprocessable Entity` | The body is valid JSON but a required field is missing or has the wrong type. |
| `503 Service Unavailable` | A durable [registration store](#durable-registration-store) is attached and the write to it failed. Nothing was registered; memory is never allowed to run ahead of the store. |

Every refusal on this surface also carries a stable `error.code` — see
[Refusal codes](#refusal-codes) for the table a client can map.

Registering a name that already exists at the same scope hot-swaps its URL, policy, headers, and
expiry, exactly as the admin route does at fleet scope.

`servers` is rejected as a server name **on self-service registration**, because axum prefers the
static `/mcp/servers` segment over the `ANY /mcp/{server}` proxy parameter, so a server by that name
could be read and deleted but never actually called. The operator admin route and declarative config
do not enforce the restriction, so an operator can still create such a row.

### The tenant-facing URL policy {#tenant-facing-url-policy}

`POST /mcp/servers` and `PUT /mcp/servers/{name}` apply two rules **on top of** the shared
`validate_upstream_url`, and only on these two routes. The gateway dials a registered upstream from
its own network position with its own identity headers attached, so a tenant-supplied host that the
tenant could not reach itself would be an SSRF:

- **`https` only.** A plain `http://` URL is refused with `upstream_not_https`, even though
  `config/mcp.toml` and `POST /internal/mcp/servers` accept one — an operator seed legitimately
  points at `http://erp-mcp.internal:8080/mcp` inside the cluster.
- **A DNS name, and a publicly routable one.** An IP literal is refused outright rather than
  range-checked, so **a public address such as `https://8.8.8.8/mcp` is refused too**, with
  `upstream_host_not_dns_name` rather than `upstream_host_not_public`. A DNS name ending in
  `.local`, `.internal`, `.svc`, or `.localhost`, and the bare host `localhost`, are refused with
  `upstream_host_not_public`.

:::warning[A public name that resolves privately still passes]

This is a parse-time check on the URL, not a check on what the name resolves to, so a public DNS
name pointing at a private address (DNS rebinding) is accepted. Closing that needs enforcement in
the dialler at resolution time, which this codebase does not do. Keep egress policy at the network
layer rather than treating this rule as an egress control.

:::

### `PUT /mcp/servers/{name}` {#put-mcpserversname}

The route a credential rotation goes through, and the only one that can pause a server. It updates
a row at **exactly** the caller's own scope — an inherited fleet seed, another tenant's row, and a
name nobody registered all answer the same `404` the `GET` gives, so an update can never convert an
inherited row into one of the caller's own.

```bash
curl -s -X PUT https://gateway.internal/mcp/servers/crm \
  -H 'Content-Type: application/json' \
  -H 'x-synapse-tenant: acme' \
  -d '{
    "url": "https://crm.acme.example.com/mcp",
    "headers": { "Authorization": "Bearer acme-crm-token-v2" }
  }'
```

| Field | Type | Required | Description |
|---|---|---|---|
| `url` | string | Yes | The new upstream URL, validated exactly as `POST`'s is — the [tenant-facing URL policy](#tenant-facing-url-policy) included. |
| `policy` | string \| null | No | **Absent keeps** the stored policy; a value replaces it; an explicit `null` clears it. |
| `read_only` | boolean | No | **Absent keeps** the stored declaration; `true` sets it; `false` clears it. See [Read-only servers](#read-only-servers). |
| `headers` | object | No | **Absent keeps** the stored credential; a value replaces it; an explicit `{}` clears it. |
| `enabled` | boolean | No | **Absent keeps** the row's current state; `false` pauses it; `true` resumes it. |

There is no `name` field — the target comes from the path — and no `ttl_seconds`: an update carries
the row's existing expiry forward untouched, **except on a pause, which clears it** (see
[Pausing and resuming](#pausing-and-resuming)), because an update is not a renewal.

:::info[Absent `headers` keeps the stored credential — and that asymmetry is deliberate]

`headers` is **write-only**: `GET /mcp/servers/{name}` never returns it, not even to the row's
owner. A replace semantic for a field the caller cannot read would be unusable by construction —
there is no body a client could build that preserves a value it is not allowed to see. So the
obvious way to pause a server, `{"url": "…", "enabled": false}`, keeps the very credential the
paused state exists to preserve, and a plain URL rotation does not silently blank it. Send
`"headers": {}` to clear it on purpose.

:::

| Status | When |
|---|---|
| `204 No Content` | Updated. Nothing was created and the caller already knows the name it addressed, so there is no body and no `201`. |
| `400 Bad Request` | `url` or the effective `headers` fail validation, or the body is not valid JSON. |
| `403 Forbidden` | The caller resolved at fleet scope, i.e. has no tenant. Checked before the name is inspected. |
| `404 Not Found` | No row at exactly the caller's own scope. Byte-identical to the `GET` `404`. |
| `409 Conflict` | `registration_lease_elapsed` — see [below](#pausing-and-resuming). |
| `413` / `415` / `422` | As on `POST`. |
| `503 Service Unavailable` | The durable store write failed. Nothing was changed. |

Validation runs over the **effective** row — the one about to be written, carried-forward `headers`
included — rather than over the request body, because it is what gets stored that has to be valid.

The row is re-written whole rather than patched in place, so two concurrent writes to the same
`(scope, name)` are last-writer-wins. That is this surface's behaviour everywhere, not an accident
of this route: `POST` is an upsert too.

### Pausing and resuming a server {#pausing-and-resuming}

`"enabled": false` writes the row as **`Disabled`**: a reversible pause that keeps its credential.
It is a third visibility beside the live row and the `Shadowed` tombstone a `DELETE` writes, and it
behaves like a tombstone in exactly one respect — **it blocks inheritance**:

- **A paused server stops resolving.** `/mcp/{name}` fails with the same "unknown or expired" error
  an unregistered name gives, and the name disappears from the catalog.
- **It does not fall through to the parent scope.** A tenant that pauses its own `crm` does not
  start being dialled at a fleet `crm` of the same name, with the operator's differently scoped
  credential. This is the same reason a tombstone terminates the walk (see
  [Tombstones](#tombstones)) — a paused row masks rather than disappears.
- **It is not a fleet seed exposed to the tenant.** Pausing exposes nothing that was hidden; it
  withdraws a row the caller owns.

:::warning[Pausing clears the row's TTL, and a lease that already elapsed cannot be resumed]

A row written as `Disabled` carries **no `expires_at`**, whatever the row being paused carried.
A non-serving row's lease measures nothing — resolution stops at a masking row before it looks at
expiry — and a live lease on a masking row is deleted by the expiry sweep of any replica whose build
predates the exemption for masking rows.

Resuming a row whose lease had *already* elapsed before this rule existed answers
**`409 registration_lease_elapsed`** rather than writing an expired live row. Such a row would
neither serve nor mask: the resolver would prune it, walk on to the parent scope, and dial the
tenant at the operator's upstream with the operator's credential — while the `204` said the server
was resumed. Re-register the name with `POST` instead; a fresh `ttl_seconds` is what the row needs.

:::

A paused server is **readable through `GET /mcp/servers/{name}` and absent from the catalog**, and
both halves are deliberate. The catalog is the agent-facing discovery surface and omits every
non-serving row, so a management UI cannot enumerate a tenant's paused servers from it — it has to
address each name it already knows. There is no route that lists them, and none is planned here; the
behaviour is described rather than papered over.

`PUT` with `enabled` absent carries the current visibility forward *whatever it is* — a `Shadowed`
tombstone included. A tenant that deleted a server and then updates it keeps a deleted server;
re-creating one is `POST`'s job, which has always been able to upsert over a tombstone at the
caller's own scope.

### Read-only servers {#read-only-servers}

`read_only` is the owning tenant's declaration that a registered server is safe to call on a
**read-only turn** — one where the caller intends to read state and not change it. Set it on `POST`,
change it on `PUT`, read it back on `GET /mcp/servers/{name}` for your own rows, and read it per
entry in the `GET /mcp/servers` catalog.

:::warning[Synapse does not enforce `read_only`]

The flag is **stored and reported, never acted on**. No Synapse code path filters a catalog,
refuses a request, hides a tool, or alters a dial because of it — the catalog lists read-only and
read-write servers alike, and `/mcp/{name}` proxies to both identically.

This is deliberate, not unfinished. Whether a given turn is read-only is knowable only to the
caller running it; the gateway sees one request at a time and no intent. A gateway that acted on the
flag would either block work the caller meant to do or wave through work it did not. So the caller
decides which servers a read-only turn may dial, and this flag is how it learns what the tenant
declared.

A caller that also inspects per-tool `annotations.readOnlyHint` is choosing how to resolve a tool
that contradicts its server's declaration. That resolution is the caller's policy too, not
Synapse's.

:::

The flag travels with the registration everywhere the registration goes: it survives a restart and
reaches every replica through the [durable store](#durable-registration-store), it is kept by a
**pause** (`"enabled": false`) and restored intact on resume, and it is carried into the `Shadowed`
tombstone a `DELETE` writes, so a deleted row still describes what was deleted. It is **not**
inherited by a later `POST` over that tombstone: a re-registration takes the flag from its own body,
because re-creating a server is a fresh declaration rather than an amendment to the one you deleted.

:::info[A declaratively seeded fleet server is always `read_only: false`]

There is no `read_only` in `config/mcp.toml`, in the Kubernetes CRD overlay, or on
`POST /internal/mcp/servers`. Every operator-seeded fleet row therefore reports `false`, and no
operator configuration changes that.

The consequence is worth stating plainly: **a caller that dials only `read_only` servers on a
read-only turn reaches no fleet-seeded server at all.** That is the conservative direction — a
read-only turn silently gets fewer servers, never more — and it is identical to the behaviour in
force before the flag existed. If you need operator-seeded servers available on read-only turns, the
options today are to have the tenant register them itself with `read_only: true`, or to treat
fleet-seeded names as read-only in the caller rather than asking Synapse which they are.

:::

### `GET /mcp/servers/{name}` {#get-mcpserversname}

Resolves one name through the caller's scope chain, exactly as the data plane does. **What the `200`
body contains depends on who owns the row that resolved:**

```json title="A row owned by the caller's own tenant"
{
  "name": "crm",
  "url": "https://crm.acme.example.com/mcp",
  "policy": "strict-tools",
  "read_only": false,
  "source": "runtime",
  "inherited": false,
  "enabled": true
}
```

```json title="The caller's own row, paused"
{
  "name": "crm",
  "url": "https://crm.acme.example.com/mcp",
  "policy": "strict-tools",
  "read_only": false,
  "source": "runtime",
  "inherited": false,
  "enabled": false
}
```

```json title="A row inherited from the fleet"
{
  "name": "github",
  "inherited": true
}
```

An operator-authored fleet row's upstream URL, policy, and source are never disclosed to a tenant —
the catalog takes the same position — so only the name and the `inherited` flag come back.

`read_only` is **also withheld from this route's inherited body, for a different reason**, and the
distinction is worth keeping straight because the catalog does *not* withhold it. Nothing about a
fleet row's flag is confidential: it is always `false` and no operator surface can set it otherwise,
so there is nothing to disclose. It is omitted here because a field that looks like a declaration
while carrying no decision invites a client to read meaning into it. The catalog reports it on every
entry, inherited rows included, because that surface exists to be filtered on and a client must be
able to read the field off every entry without special-casing; this route exists to show a tenant
what it itself registered. The
disclosure boundary is the **tenant**, not the exact scope: a workspace caller sees its own tenant's
rows in full, deliberately, because `x-synapse-workspace` is not an authenticated boundary in any
auth mode, so a workspace-exact boundary would be bypassed by simply dropping the header.

`enabled` is reported only on a row the caller **owns**, which is the one case where reading a
single field answers the question. The inherited shape carries no `enabled` field at all: adding one
would describe the *operator's* row, and an inherited row that resolved is live by construction, so
the field would say only what the `200` already says. A client that must tell an inherited-and-live
row from an inherited-and-paused one cannot, and must not be told it can.

Outbound `headers` are omitted in **every** shape, the paused one included. They are upstream
credentials, and no caller of this route has reason to read them back, not even the registration's
owner — the credential a pause retains is retained for the upstream, never for a reader.

A `404` with a single fixed body covers every reason a name cannot be served — unregistered,
registered only in another tenant's scope, RBAC-denied, malformed, or **tombstoned by a `DELETE`**.
The byte identity is the point: anything that varied by reason would let a prober map another
tenant's registrations. A tombstone keeps answering `404` rather than reporting itself as a paused
row, because a deletion is not a pause and reporting it as one would make `DELETE` look reversible
through this route.

### `DELETE /mcp/servers/{name}` {#delete-mcpserversname}

| Status | When |
|---|---|
| `204 No Content` | A row at exactly the caller's own scope was tombstoned. Repeating the call answers `204` again — the tombstone is itself a row at that scope — so the route is idempotent for the caller. |
| `403 Forbidden` | The caller resolved at fleet scope, i.e. has no tenant. Checked before the name is even inspected. |
| `404 Not Found` | No row at exactly the caller's own scope, including a name that resolves for the caller only because an **ancestor** scope registered it. Byte-identical to the `GET` `404`, and identical for both reasons. |
| `503 Service Unavailable` | The durable store's tombstone write failed. Nothing was deregistered, and the registration is still live and still routing traffic. |

### Refusal codes {#refusal-codes}

Every refusal these routes return carries a stable machine-readable reason in `error.code` of the
existing envelope, so a client maps a code rather than string-matching prose:

```json title="A refusal body"
{
  "error": {
    "type": "invalid_request",
    "code": "upstream_not_https",
    "message": "upstream url must use https on a tenant-registered server"
  }
}
```

`error.type` stays the broad class and `code` narrows within it. Fourteen codes across five
statuses:

| `error.code` | Status | `error.type` | What the caller must change |
|---|---|---|---|
| `invalid_server_name` | `400` | `invalid_request` | `name` is not `1..=128` ASCII `[A-Za-z0-9._-]` bytes, or is `.`/`..`. |
| `reserved_server_name` | `400` | `invalid_request` | `name` is `servers`, which would shadow this router's own path segment. |
| `invalid_upstream_url` | `400` | `invalid_request` | `url` carries userinfo, a fragment, a backslash, whitespace, a control character, or an empty host. |
| `upstream_not_https` | `400` | `invalid_request` | `url` is not `https://` — a plain `http://` URL, or no recognised scheme at all. |
| `upstream_host_not_dns_name` | `400` | `invalid_request` | The host is an IP literal. **Including a public one such as `8.8.8.8`** — the rule is "name a DNS host", not "name a routable address". |
| `upstream_host_not_public` | `400` | `invalid_request` | The host is a DNS name ending in `.local`, `.internal`, `.svc`, or `.localhost`, or is `localhost` itself. |
| `invalid_outbound_headers` | `400` | `invalid_request` | A header name or value is not a legal HTTP header. The message names the offending header **name** and never its value. |
| `malformed_request_body` | `400` | `invalid_request` | The body is not valid JSON. |
| `request_body_unreadable` | `400` | `invalid_request` | The body could not be read to completion — a client that went away mid-body, or a transport fault. |
| `invalid_request` | `400` | `invalid_request` | The registry refused the row for a rule this surface does not mirror. **Unreachable today** — this surface establishes every rule the registry checks before calling it — and kept as a drift detector for the first rule the registry grows that these routes do not mirror. Deliberately not specific even so: the registry reports *that* it refused, not which rule applied, so there is no sentence to map. Fall back to the prose. |
| `invalid_request_body` | `422` | `unprocessable_entity` | The body is valid JSON but a required field is missing or has the wrong type. |
| `unsupported_media_type` | `415` | `unsupported_media_type` | The request did not declare `Content-Type: application/json`. |
| `request_body_too_large` | `413` | `payload_too_large` | The body exceeded the 2 MB limit. Send less — the payload is often valid JSON, which is why this is not reported as malformed. |
| `registration_lease_elapsed` | `409` | `conflict` | A resume whose lease elapsed while the row was not serving — a pause, or any other masking state a lease outlived. The one refusal made on the row's account rather than the body's. See [Pausing and resuming](#pausing-and-resuming). |

No code and no message beside it ever carries a credential or any part of one: the header validator
reports names only, and a `url` carrying userinfo is refused before any message on this surface
quotes a host.

Three responses are **not** in this table, because each has exactly one byte-identical body and
nothing to narrow — but a client still has to handle their codes, so they are named here rather than
left to be met in production:

| `error.code` | Status | When |
|---|---|---|
| `not_found` | `404` | Every reason a name cannot be served, as [above](#get-mcpserversname). The byte identity is itself the disclosure guard. |
| `forbidden` | `403` | The caller resolved at fleet scope on a write route. |
| `registration_store_unavailable` | `503` | A durable store is attached and the write to it failed. Nothing was changed. |

So a client maps **seventeen** codes in total: the fourteen above plus these three. The `503` is the
one most easily missed, since it appears only once a store is attached and only when that store is
down.

### Fleet rows are operator-seeded only {#fleet-rows-are-operator-seeded}

`POST /mcp/servers`, `PUT /mcp/servers/{name}` and `DELETE /mcp/servers/{name}` **reject a caller
that resolves at fleet scope — one with no tenant at all — with `403`** and write nothing. They cannot create or tombstone fleet-wide rows at all. The asymmetry is
deliberate and you will hit it: a fleet row is inherited by every tenant and a fleet tombstone would
blind every tenant at once, so fleet rows stay operator-seeded through `config/mcp.toml`
(`SYNAPSE_MCP_PATH`), a `SynapseMcpServer` CRD, or the loopback admin API.

`GET /mcp/servers/{name}` carries no such guard — resolving fleet-ward is exactly what the ancestor
chain is for — but a caller with no tenant owns nothing, so every row it can resolve comes
back in the `{"name": …, "inherited": true}` shape.

### Observability on these routes {#self-service-observability}

The four self-service routes are **not yet metered or ledgered**: they take no quota lease, record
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
| `SYNAPSE_REGISTRY_RESYNC_SECS` | — (off) | How often, in seconds, a running replica re-reads the store, so a registration, pause, or deregistration made on another replica reaches this one without restarting it. Unset or `0` leaves it off, **and that is the default** — see the [MCP roadmap](roadmap.md). Records `synapse_registry_resync_total{outcome}`. |
| `SYNAPSE_REGISTRY_ENCRYPTION_KEY` | — (off) | 32 raw bytes as standard base64 with canonical padding (`openssl rand -base64 32`) — see [Generating and setting the key](#setting-the-encryption-key) for the Kubernetes recipe. Set it to encrypt outbound `headers` at rest. **Unset or empty means the column is written in cleartext, and that is the default** — see [Credentials at rest](#credentials-at-rest). A value this build cannot use stops the gateway at startup. |

`registrations-sqlite` is a **default** Cargo feature, so a stock build — the published image
included — serves `SYNAPSE_REGISTRY_BACKEND=sqlite` out of the box. Naming a backend this binary was
not compiled with fails startup with a message saying which feature is missing. Both backends create
their schema on connect from the same `migrations/0003_mcp_registrations.sql`, so there is no
separate migration runner to invoke.

:::warning[The published image cannot serve `SYNAPSE_REGISTRY_BACKEND=postgres`]

`registrations-postgres` is opt-in and **the published image does not enable it**.
[`crates/synapse-gateway/Dockerfile`](https://github.com/sustentabilitas/synapse-gateway/blob/main/crates/synapse-gateway/Dockerfile)
builds `--features "ledger-postgres ledger-pubsub ledger-sns"` — all three of them *ledger*
backends. The Postgres ledger and the Postgres registration store are **separate features**, and
having the first does not give you the second, so setting `SYNAPSE_REGISTRY_BACKEND=postgres` on
that image refuses to boot:

```
registry backend postgres requested but this binary was not compiled with the registrations-postgres feature
```

To run a Postgres registration store, add `registrations-postgres` to that `--features` list and
build your own image. Either way the gateway fails closed at startup rather than running silently
storeless, so this is a boot failure you meet once and not a drift you discover later.

:::

### Credentials at rest {#credentials-at-rest}

A registration's `headers` — the field whose purpose is `Authorization: Bearer …` — are serialised
to JSON and written into the store. Before tenant-scoped registration these values lived only in
process memory, reaching it through `config/mcp.toml`'s
[`${ENV_VAR}` expansion](#env-var-credential-expansion) precisely so they were never in a file; a
self-service registration persists them.

:::danger[Encryption is off unless you set a key, and there is no backfill]

**With `SYNAPSE_REGISTRY_ENCRYPTION_KEY` unset — the default, and what every deployment predating
it runs — the `headers` column holds cleartext JSON.** Nothing redacts it in the store, so:

- **`SYNAPSE_REGISTRY_DSN` points at a secret store** and must be treated as one — restrictive
  filesystem permissions on a SQLite file, an encrypted volume, or Postgres TDE.
- **Database backups, snapshots, and read replicas carry every tenant's upstream credentials**, in
  cleartext with no key configured and as recoverable ciphertext with one — which is then only as
  protected as wherever that key is kept.
- **A tombstone keeps the real credential.** `DELETE` copies `url`, `policy` *and* `headers` forward
  from the row it replaces, with no expiry, and the sweep never removes a tombstone. That has been
  true of every deregistration since the durable store shipped; it is not new with the paused state.
- **Setting a key does not reach rows already written.** Only rows written *after* it is set are
  encrypted, tombstones included. A table that has been accepting registrations keeps its cleartext
  until each row is rewritten.

`GET /mcp/servers/{name}` never returns `headers`, and `Debug` formatting redacts every value, so
they reach neither logs nor API responses either way.

:::

With a key set, each `headers` column is written as AES-256-GCM with a fresh nonce per write, stored
as `v1:<base64(nonce ‖ ciphertext ‖ tag)>`. The nonce is per-write and not derived from the row, so
two rows holding equal credentials are not equal ciphertext.

**Reads accept both forms**, so setting the key is a configuration change with no migration: a
column beginning with `{` is the plaintext JSON object this store has always written and is parsed
as such, and one beginning with `v1:` is decrypted. The marker is a property of how the column was
written, not of its contents, so a header *value* that happens to read `v1:…` is ordinary data
inside an object that still begins with `{`.

At startup, with a backend attached, a key this build cannot parse — not standard base64, or not 32
bytes once decoded — **stops the gateway**, rather than surfacing on whichever request first wrote a
registration. No key at all logs one warning naming the exposure and starts normally.

:::warning[Rotating the key destroys credentials; unsetting it does not, until the next write]

The three cases differ, and the obvious summaries are both wrong:

- **Unsetting the key** destroys nothing by itself. The ciphertext is still in the column and
  restoring the *same* key recovers it.
- **Rotating to a different key** destroys the plaintext of every row written under the old one.
  There is nothing to recover it from.
- **In between: any write to a row whose `headers` could not be decoded re-encodes the column from
  a substituted empty map** and overwrites the ciphertext. A row read with the wrong key or no key
  is retained with no headers when its visibility is what protects the scope — a tombstone or a
  pause — so it hydrates, so a `PUT` or a `DELETE` reaches it instead of a `404`, and either one
  destroys the stored ciphertext. A paused server resumed in that state comes back with no
  credential, and restoring the key afterwards recovers nothing.

A `Visible` row whose `headers` cannot be decoded is **skipped** at load instead, with a warning
naming the row: serving it would dial its upstream unauthenticated. Skipping it resolves that scope
at its parent, which is the lesser of the two. The expiry sweep will not clear it. The fix is to
restore the key.

:::

:::note[What encryption at rest does and does not protect]

It protects **read-only** exposure of the stored bytes: backups, snapshots, read replicas, a leaked
SQLite file. It does **not** protect against an attacker with **write** access to the store, who can
already exfiltrate any credential by repointing a row's `url` at a server they control and letting
the gateway deliver the header itself. For the same reason nothing binds a ciphertext to the row it
sits in — that is a deliberate non-goal, not an oversight.

:::

### Generating and setting the key {#setting-the-encryption-key}

#### Generate it

```bash
openssl rand -base64 32
```

That form is exact, not a suggestion: the gateway decodes the value as **standard base64 with
canonical padding** and requires **32 bytes once decoded**. URL-safe base64 (`-`/`_` instead of
`+`/`/`), unpadded base64, a hex string, or a passphrase are all rejected. `openssl rand -base64 32`
emits a single line with no trailing newline issues; if you generate it another way, check it:

```bash
# Must print 32. Anything else will stop the gateway at startup.
printf %s "$KEY" | base64 -d | wc -c
```

A value this build cannot use **stops the gateway at startup** rather than surfacing on whichever
request first writes a registration — so a malformed key fails loudly, immediately, and in whichever
environment you rolled it to first.

#### Set it outside Kubernetes

The variable is read from the process environment:

```bash
SYNAPSE_REGISTRY_ENCRYPTION_KEY="$(openssl rand -base64 32)" synapse-gateway
```

Keep it out of shell history and out of any file that reaches version control. For local
development against a throwaway SQLite file none of this matters much; for anything holding a real
tenant credential, all of it does.

#### Set it in Kubernetes

Put it in a `Secret` and reference it with `secretKeyRef`. **Never a ConfigMap** — those are
readable by anything with `get configmap` in the namespace and are routinely dumped into diffs,
dashboards and support bundles.

```bash
kubectl create secret generic synapse-registry-encryption \
  --namespace infrastructure \
  --from-literal=key="$(openssl rand -base64 32)"
```

```yaml title="deployment.yaml"
env:
  - name: SYNAPSE_REGISTRY_ENCRYPTION_KEY
    valueFrom:
      secretKeyRef:
        name: synapse-registry-encryption
        key: key
        # Deliberately NOT `optional: true` — see below.
```

:::danger[Do not set `optional: true` on this `secretKeyRef`]

It is a common default, and copying it from a neighbouring env var is the likely way this goes
wrong. With `optional: true`, a `Secret` that is missing, misnamed, or in the wrong namespace
yields **no variable, no boot failure, and no warning that anything was expected** — because unset
is a legitimate configuration meaning "write cleartext", and the gateway cannot tell an
intentionally unset key from a `secretKeyRef` that silently resolved to nothing.

The result is a gateway that starts cleanly and writes every tenant credential to the database in
plaintext. With `optional` omitted (the default, and what you want), the pod fails to start and you
find out in seconds instead of at the next audit.

:::

If you are writing the `Secret` as YAML rather than with `kubectl create`, use **`stringData`, not
`data`**:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: synapse-registry-encryption
  namespace: infrastructure
stringData:
  key: "<output of openssl rand -base64 32>"
```

`data` values must themselves be base64-encoded, so putting an already-base64 key there means
base64-encoding it **twice**. The gateway then decodes one layer, finds 44-ish bytes of base64 text
rather than 32 raw bytes, and refuses to start. `stringData` takes the value verbatim and lets
Kubernetes do the one encoding. (A startup failure is the good outcome here — it is the same
validation that catches a truncated paste.)

#### Changing it later needs a pod restart

The variable is read from the environment **twice, both times early**: once at boot to validate it
(this is what stops the gateway on a malformed value, and what logs the cleartext warning when it is
absent), and once more on first use, where the parsed key is cached for the rest of the process
lifetime. Kubernetes also does not update `secretKeyRef` environment variables in a running
container. So editing the `Secret` changes nothing until the pods restart — and a rollout is
precisely when you find out whether the new value parses.

Before you do that, read
[Rotating the key destroys credentials](#credentials-at-rest) above. Rotation is not a routine
operation here: a *different* key destroys the plaintext of every row written under the old one, and
any write to a row whose headers cannot be decoded re-encodes the column from a substituted empty
map and destroys the ciphertext too. Restoring the *same* key recovers everything; restoring a
different one recovers nothing.

#### Set it before the first write, not after

There is **no backfill**. Only rows written after the key is set are encrypted, so a table that has
already accepted registrations keeps its cleartext — tombstones included, which retain a real
credential with no expiry and are never swept. In a deployment where the store and the key are
introduced together, configure the key in the **same change** as
`SYNAPSE_REGISTRY_BACKEND`, or earlier; "we will turn encryption on afterwards" leaves rows that
nothing will rewrite.

How the store and memory relate:

- **Write-through, not write-behind.** `POST`, `PUT` and `DELETE` persist first and mutate memory
  only once the store write succeeded, which is why a store failure is a `503` rather than a success
  that memory alone believes.
- **A deregistration is persisted as a tombstone, never as a row deletion.** Deleting the row would
  let a restart (or another replica's load) see no row at all and fall through to a
  differently-credentialed parent scope.
- **Rows are loaded back into memory at boot**, before declarative config is reconciled — so a
  `config/mcp.toml` or CRD entry deterministically overrides a stale persisted row of the same name,
  and keeps overriding it on every subsequent reload. A reload re-reconciles declarative config but
  never re-reads the store. By default that boot load is the **only** read: set
  `SYNAPSE_REGISTRY_RESYNC_SECS` to add a periodic one, which keeps declarative entries winning and
  never rolls back a write this replica has just made. See the [MCP roadmap](roadmap.md) for what
  that means across replicas.
- **The unscoped read that loads them stops at 50,000 rows.** Past that the replica serves happily
  while some registrations never loaded, resolving those scopes at an ancestor or not at all. Each
  truncating read — the boot one included, so this does not depend on a re-sync being configured —
  logs a warning naming how many rows it fetched and increments
  `synapse_registry_list_all_truncated_total`. Alert on the value, not on a rate: it is a condition
  that persists until the table shrinks.

:::warning[Rolling out a build that understands a new state]

Every guard that lives in **reading** code is only as strong as the oldest replica reading. The
sweep's exemption for masking rows protects against *this* build's sweep. Failing closed on an
unparseable `visibility` protects against *this* build's decode. Neither protects against a replica
that predates them: an older build reading a value it does not recognise fails in whatever direction
*that* code chose, and only the newer build's guard knows the safe direction. The guards that
survive a rolling deploy are the ones written into the **data** — such as clearing `expires_at` when
a tombstone or a pause is created — not the ones evaluated at read time.

So when a release teaches the gateway a new visibility or a new column value, the ordering is:
**a build that can read a new state must be everywhere before any build that writes it.** Deploy the
reader fleet-wide first, confirm it, and only then enable whatever writes the new value.

:::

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
