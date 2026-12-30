# Changelog

## Unreleased

- **Added — `ScopedRegistration.read_only`, a declaration the store carries but nothing acts on
  (`types`)**: the owning tenant's statement that a registered server is safe to call on a read-only
  turn. **Nothing in this workspace reads the field to permit or refuse anything** — whether a turn
  is read-only is knowable only to the caller running it, so a gateway acting on the flag would
  either block work the caller intended or wave through work it did not. Defaults to `false`
  everywhere it is not explicitly set, which reproduces the behaviour in force before the field
  existed. The conformance suite gained
  `a_read_only_flag_round_trips_at_every_visibility`, which checks `Visible`, `Disabled` and
  `Shadowed` through `get`, `list_for_scope` and `list_all` — the last of those being the path
  `hydrate` boots from, so a flag lost across a restart would fail there.

- **Added — `Visibility::Disabled`, a reversible pause that keeps its credential (`types`)**:
  a third visibility beside `Visible` and `Shadowed`. Like a tombstone it masks the parent scope, so
  a paused row does not fall through to a differently credentialed registration of the same name at
  an ancestor scope; unlike a tombstone it retains `url`, `policy` and `headers`, so an `upsert`
  back to `Visible` restores a working server without the caller re-supplying the credential.
- **Added — `Visibility::masks_parent_scope()` and `is_expiry_exempt()` (`types`)**: the two
  predicates every reader shares, both true for `Shadowed` and `Disabled`. `is_expiry_exempt` is
  *defined as* `masks_parent_scope`, so `delete_expired`'s exemption cannot drift from what
  resolution treats as masking: the sweep now skips an expired `Disabled` row for the same reason it
  has always skipped a tombstone — deleting it would un-mask the parent scope.
- **Added — `Visibility::ALL`**, so a round-trip or exhaustiveness case can walk every variant
  rather than a hand-written list that a new variant silently escapes.
- **Clarified — a tombstone has always retained the real credential (`types`, trait doc)**: a
  `Shadowed` row written the ordinary way, by `McpRegistry::deregister_scoped`, copies the replaced
  registration's `url`, `policy` **and `headers`** forward verbatim with `expires_at: None`, and the
  sweep never removes it — so that credential is persisted indefinitely. Only a tombstone a caller
  registers *directly*, to pre-emptively block a name it never registered, leaves those fields empty,
  which is the case the trait's "deliberately unvalidated" exemption is about. Credential retention
  is therefore **not** new with `Disabled`; what is new is a masking row whose credential is meant
  to be read back out again. A backend must store `url`/`policy`/`headers` for a `Disabled` row
  exactly as it does for a `Visible` one — blanking them for any non-`Visible` row, the natural
  generalisation from how a tombstone *can* be stored, loses the customer's credential.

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
