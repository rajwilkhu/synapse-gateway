-- `tenant` and `workspace` are NOT NULL, using '' (never NULL) to represent an
-- absent scope component. This is the detail that makes the composite primary
-- key below actually total: SQLite's uniqueness check for a non-INTEGER
-- PRIMARY KEY treats NULL as distinct from NULL (two rows of (NULL, NULL,
-- 'same-name') would not violate the implicit unique index it creates), which
-- would let a second `upsert` at the fleet scope (tenant: None, workspace:
-- None) insert a duplicate row instead of replacing the first one. '' is an
-- ordinary, equal-to-itself value, so `ON CONFLICT(tenant, workspace, name)`
-- in the backend actually fires for the fleet scope the same way it does for
-- every other scope, and reads can bind plain `tenant = ?` / `workspace = ?`
-- equality instead of an `IS NOT DISTINCT FROM`-style comparison.
--
-- Consequence, documented rather than accidental: `McpScope { tenant: None,
-- .. }` and `McpScope { tenant: Some(String::new()), .. }` both map to the
-- same stored row (tenant = ''), and a row read back always reports
-- `tenant: None` for that bucket, never `Some("")` — the same holds for
-- `workspace`. Tenant/workspace strings are otherwise stored byte-for-byte,
-- with no case-folding, trimming, or other normalisation: this is the one
-- intentional collapse, scoped to exactly the "no tenant"/"no workspace"
-- case the primary key must make total, not a general normalisation pass
-- over tenant/workspace spelling.
--
-- `url` and `headers` are NOT NULL but their *content* is unconstrained: a
-- `Visibility::Shadowed` tombstone stores `url = ''` and `headers = '{}'`
-- deliberately unvalidated (see synapse-registration-store's trait doc on
-- `RegistrationStore::upsert`), so neither column may carry a CHECK that
-- would reject an empty value.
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

-- `RegistrationStore::list_for_scope` always binds both `tenant` and
-- `workspace` to a concrete value (never unconstrained the way
-- `tasks::dispatch::sweep_state`'s query is — see 0002_a2a_tasks.sql:25-34
-- for that exact mistake and its remediation), so a tenant-leading index
-- matches what this query actually constrains, unlike there.
--
-- This index's columns are identical to the implicit unique index the
-- PRIMARY KEY above already creates, which looks redundant — and for an
-- exact-match `get` (`tenant = ? AND workspace = ? AND name = ?`) SQLite's
-- planner does prefer that PK autoindex over this one. But for
-- `list_for_scope`'s range scan (`tenant = ? AND workspace = ? AND name > ?
-- ORDER BY name ASC`), confirmed with `EXPLAIN QUERY PLAN` before committing
-- to this schema, the planner picks this named index, not the PK's. Without
-- it the list query would still execute correctly (via the PK autoindex),
-- just not nameable/assertable the way
-- `list_for_scope_uses_the_scope_name_index` (tests/registration_store_conformance.rs)
-- checks for.
CREATE INDEX IF NOT EXISTS idx_mcp_registrations_scope_name
    ON mcp_registrations (tenant, workspace, name);
