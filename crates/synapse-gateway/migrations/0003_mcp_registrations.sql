-- `tenant` and `workspace` are NOT NULL, using '' (never NULL) to represent an
-- absent scope component. This is about primary-key *totality*, not about
-- what SQLite's comparisons can express — SQLite does support `IS ?` as
-- `IS NOT DISTINCT FROM` (this repo already relies on it: `tasks/sqlite.rs`'s
-- `claim_lease` binds `WHERE lease_owner IS ?`), so a nullable column plus
-- `IS`-based reads was a real option here too, not a dead end. The reason to
-- avoid it is narrower and SQLite-specific: SQLite's uniqueness check for a
-- non-INTEGER PRIMARY KEY treats NULL as distinct from NULL, so two rows of
-- (NULL, NULL, 'same-name') would not violate the implicit unique index it
-- creates, which would let a second `upsert` at the fleet scope (tenant:
-- None, workspace: None) insert a duplicate row instead of replacing the
-- first one. '' is an ordinary, equal-to-itself value, so
-- `ON CONFLICT(tenant, workspace, name)` in the backend actually fires for
-- the fleet scope the same way it does for every other scope, and reads can
-- bind plain `tenant = ?` / `workspace = ?` equality.
--
-- On Postgres (a later task's backend, not this one) the same column design
-- is not just a stylistic match: Postgres implies `NOT NULL` on every column
-- of a `PRIMARY KEY`, so a nullable scope component could not participate in
-- that constraint there at all without `NULLS NOT DISTINCT` (parenthesized
-- per-index syntax, not available on a plain `PRIMARY KEY` clause) or a
-- `COALESCE(...)` expression index standing in for it.
--
-- Consequence, documented rather than accidental: `McpScope { tenant: None,
-- .. }` and `McpScope { tenant: Some(String::new()), .. }` would both map to
-- the same stored row (tenant = '') if both ever reached this table. They
-- cannot: `synapse_registration_store::McpScope::validate` — called by every
-- backend's `upsert`, including this one, before any encoding in this file
-- runs — rejects an empty-string `tenant`/`workspace` component with
-- `RegistrationStoreError::InvalidScope`. Without that guard, an empty
-- identity string reaching `upsert` (an empty `x-synapse-tenant` header is
-- legal HTTP, and not every extraction site filters it) would silently
-- overwrite the fleet row every tenant resolves through, or a tenant's own
-- row inherited by every workspace under it — found in review of this
-- backend, fixed at the shared-crate layer so all backends refuse it alike,
-- not by this schema. Tenant/workspace strings that do pass validation are
-- stored byte-for-byte, with no case-folding or trimming: `''` is the one
-- intentional encoding choice here, not a general normalisation pass over
-- tenant/workspace spelling.
--
-- `url` and `headers` are NOT NULL but their *content* is unconstrained: a
-- `Visibility::Shadowed` tombstone stores `url = ''` and `headers = '{}'`
-- deliberately unvalidated (see synapse-registration-store's trait doc on
-- `RegistrationStore::upsert`), so neither column may carry a CHECK that
-- would reject an empty value.
--
-- CREDENTIALS AT REST. `headers` holds the outbound headers the gateway
-- attaches when it calls the registered upstream — the field whose whole
-- purpose is `Authorization: Bearer ...` — serialised to JSON and written
-- here **verbatim and unencrypted**. Before tenant-scoped registration these
-- values lived only in process memory, reaching it from `config/mcp.toml`'s
-- `${ENV_VAR}` indirection precisely so they were never in a file; a
-- self-service registration persists them. Consequences an operator must
-- plan for: the registration DSN is a secret store and has to be treated as
-- one (filesystem permissions, an encrypted volume, or Postgres TDE), and
-- database backups, snapshots and read replicas now carry every tenant's
-- upstream credentials. `ScopedRegistration`'s hand-written `Debug` redacts
-- these values, so they do not reach logs; nothing redacts them here.
--
-- `expires_at` is RFC3339 TEXT, not a native timestamp type, so that one
-- encoding serves both backends and `expires_at <= ?` can compare as text
-- (see `registry/sqlite.rs`'s `delete_expired`). That comparison is only
-- chronologically correct while every stored value is fixed-width and
-- zero-padded, which holds for years 0000..=9999 and not outside them;
-- `registry/mod.rs`'s `to_text` clamps through
-- `synapse_registration_store::clamp_expiry` to enforce it. A row written
-- by a build predating that clamp may hold a `+11533-...`-shaped value: it
-- is undecodable, and `list_all` logs and skips it rather than failing boot.
-- Such a row is then normally removed on its own, by the very comparison
-- that makes it dangerous — `'+'` sorts below every digit, so
-- `expires_at <= <now>` matches it and the background expiry sweep deletes
-- it. The exception is `SYNAPSE_REGISTRY_EXPIRY_SWEEP_SECS=0`, which
-- disables that sweep: there the row is permanent and an operator must
-- `DELETE` it by hand, which is what the skipped-row warning names it for.
--
-- No secondary index: the composite PRIMARY KEY's own implicit unique index
-- on exactly (tenant, workspace, name) already serves both `get`'s
-- exact-match lookup and `list_for_scope`'s range scan
-- (`tenant = ? AND workspace = ? AND name > ? ORDER BY name ASC`) as a plain
-- index SEARCH with no extra sort pass — confirmed with `EXPLAIN QUERY PLAN`
-- before committing to this schema. A second, non-unique index on the same
-- three columns would only double the index-write cost on `upsert`'s hot
-- path for a query the PK index already serves, which is exactly
-- `0002_a2a_tasks.sql:36-39`'s rule for `a2a_task_events`'s
-- `(task_id, seq)`.
CREATE TABLE IF NOT EXISTS mcp_registrations (
    tenant      TEXT NOT NULL DEFAULT '',
    workspace   TEXT NOT NULL DEFAULT '',
    name        TEXT NOT NULL,
    url         TEXT NOT NULL,
    policy      TEXT,
    headers     TEXT NOT NULL DEFAULT '{}',
    visibility  TEXT NOT NULL,
    source      TEXT NOT NULL,
    expires_at  TEXT,
    PRIMARY KEY (tenant, workspace, name)
);
