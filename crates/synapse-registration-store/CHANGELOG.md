# Changelog

## Unreleased

## 0.1.0

- Initial release: the `RegistrationStore` trait (tenant-scoped MCP server registration storage
  contract — scope-exact `upsert` / `get` / `list_for_scope` / `delete` with keyset pagination on
  `name`, `list_all` for boot-time hydration, and a `delete_expired` sweep that never deletes a
  `Visibility::Shadowed` tombstone regardless of its `expires_at`) and its types (`McpScope`, `ScopedRegistration`, `Visibility`,
  `RegistrationSource`, `RegistrationStoreError`), extracted so `synapse-gateway`'s durable
  registration-store backends (`registrations-sqlite`, `registrations-postgres`) and any
  third-party backend implement one shared contract.
- `McpScope` models the three scopes — fleet (no tenant, no workspace), tenant, and workspace
  (tenant + workspace) — with `specificity()` as the ordering key for most-specific-first
  resolution (`None` for the invalid `workspace`-without-`tenant` shape, so it can never rank
  against a valid scope) and `validate()` as the separate persistence guard, which also rejects an
  empty-string `tenant`/`workspace` component that `specificity()` alone would let through.
- `Debug` on `McpScope` and `ScopedRegistration` redacts every outbound header value, printing
  header names only.
- Optional `conformance` feature: `conformance::run_conformance_suite` (the shared backend
  acceptance suite) and `memory::MemoryRegistrationStore` (its reference implementation). Kept
  off by default so a third-party backend depending on this crate for the trait and types does not
  inherit `tokio`/`parking_lot`.
