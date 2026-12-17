# Changelog

## Unreleased

- **Declarative hot-reload reconciliation & header expansion (`registry`, `seed`)**:
  - Added `RegistrationSource` (`Runtime` vs `Declarative`, exposed on `RegisteredUpstream::source`) and `McpRegistry::reconcile_declarative` to atomically add, replace, and prune declarative upstream servers under a single write lock while leaving runtime `/internal/mcp/servers` registrations intact.
  - Added `build_seed_registrations` (building validated `McpRegistration` entries without mutating `McpRegistry`) and `expand_headers_with_env` (reusable `${ENV_VAR}` outbound header expansion with `$${LITERAL}` escaping and header validation for both `mcp.toml` and `SynapseMcpServer` CRDs).
- **Governance metadata, validation helpers, and admin hardening (`registry`, `admin`)**:
  - Added `is_valid_server_name` (`1..=128` ASCII `[A-Za-z0-9._-]` bytes, rejecting `.` and `..`), `validate_upstream_url` (`http://` or `https://` with non-empty host, rejecting userinfo, fragments, control/whitespace characters, and backslashes), and `validate_outbound_headers` (rejecting CR/LF and invalid HTTP header names/values without echoing secret values in errors).
  - Extended `RegisteredUpstream` with optional normalized `policy: Option<String>` and outbound `headers: HashMap<String, String>`, and added `McpRegistration` (`name`, `url`, `ttl`, `policy`, `headers`) with secret-redacted `Debug` formatting on both structs and `RegisterServerRequest`.
  - Added `McpRegistry::register_with_options`, `get` / `get_at`, and `list` / `list_at` (lazily sweeping expired entries while preserving existing `register` and `resolve` / `resolve_at` signatures).
  - Extended `POST /internal/mcp/servers` (`RegisterServerRequest`) with optional `policy` and `headers`, returning `400 Bad Request` when `name`, `url`, or `headers` fail validation.
- **Boot-time static TOML seeding (`seed`)**:
  - Added `McpSeedFile`, `McpSeedServer`, `parse_seed_toml_with_env`, `parse_seed_toml`, `seed_servers`, `seed_from_path_with_env`, and `seed_from_path` for loading `[[mcp_servers]]` from `mcp.toml` with `${ENV_VAR}` header credential expansion (`$${LITERAL}` escaping for literal `${...}`, failing fast when a referenced environment variable is unset or empty).

## 1.0.0

- Relicensed from AGPL-3.0-only to MPL-2.0 (Mozilla Public License 2.0).

## 0.1.4


## 0.1.3

- Bound upstream MCP connect, `list_tools`, and `call_tool` with a 30s timeout; return a stable `upstream MCP call timed out` error instead of hanging the sandbox-facing SSE stream.

## 0.1.2


## 0.1.1


## 0.1.0

- Initial release. On-demand MCP gateway for the `synapse-proxy` sandbox broker: transparent per-server routing over Streamable HTTP, a TTL-scoped upstream registry with admin routes, and per-session tenant-identity injection driven by a generic `McpGatewayConfig` (context-key → header mapping) resolved from the shared `ContextStore`. Loopback-only with DNS-rebinding protection.
