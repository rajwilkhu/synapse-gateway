//! SQLite `RegistrationStore` backend (feature `registrations-sqlite`).
//!
//! `max_connections(1)` plus WAL journaling mirrors `tasks/sqlite.rs`'s
//! rationale exactly: one connection makes both file-backed and
//! `sqlite::memory:` DSNs behave correctly, since every `sqlite::memory:`
//! connection is otherwise its own isolated database, and WAL keeps a read
//! from blocking an in-flight write.
//!
//! Decisions this backend's schema (`migrations/0003_mcp_registrations.sql`)
//! makes, both load-bearing for the conformance suite:
//!
//! - `tenant`/`workspace` are stored as `''` (never SQL `NULL`) for an
//!   absent scope component, so the primary key is total and plain `=`
//!   equality binds everywhere — see the migration file's own comment for
//!   why, and for why this is about primary-key totality, not about SQLite
//!   being unable to express `IS NOT DISTINCT FROM` (it can, via `IS ?`).
//!   [`scope_part_to_col`]/[`col_to_scope_part`] are the one pair of
//!   functions that encode/decode this; every other field is stored as
//!   given. `upsert` calls `McpScope::validate` *before* either function
//!   runs, so an empty-string `tenant`/`workspace` — which this encoding
//!   cannot distinguish from `None` — is rejected rather than silently
//!   aliasing a different, real scope.
//! - `upsert` is a single `INSERT ... ON CONFLICT(...) DO UPDATE` statement,
//!   not a read-then-write, so the 16-way concurrent-upsert conformance case
//!   cannot observe (or produce) a row with columns from two different
//!   racers' writes.
//! - No secondary index beyond the primary key: see the migration file's
//!   comment for why one index on `(tenant, workspace, name)` already
//!   serves both `get` and `list_for_scope`.
//!
//! `get`/`list_for_scope` both read with a bare `SELECT *` and no
//! `visibility` filter: a `Visibility::Shadowed` tombstone is a present row
//! like any other, and filtering it out of either query would resurrect
//! exactly what the tombstone exists to suppress.

use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteRow};
use sqlx::{Row, SqlitePool};

use synapse_registration_store::{
    McpScope, RegistrationSource, RegistrationStore, RegistrationStoreError, ScopedRegistration,
    Visibility,
};

fn db_err(e: sqlx::Error) -> RegistrationStoreError {
    RegistrationStoreError::Backend(e.to_string())
}

fn to_text(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_ts(s: &str) -> Result<DateTime<Utc>, RegistrationStoreError> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| RegistrationStoreError::Backend(format!("invalid timestamp {s:?}: {e}")))
}

/// Maps an absent scope component (`None`) to the `''` sentinel the schema
/// stores, and a present one to its own borrowed content. See the migration
/// file's comment for why `''`, not SQL `NULL`.
fn scope_part_to_col(part: &Option<String>) -> &str {
    part.as_deref().unwrap_or("")
}

/// The inverse of [`scope_part_to_col`]: collapses the stored `''` sentinel
/// back to `None`. `Some(String::new())` and `None` are therefore
/// indistinguishable after a round trip through this backend — a decision
/// documented in the migration file, not an oversight.
fn col_to_scope_part(col: String) -> Option<String> {
    Some(col).filter(|c| !c.is_empty())
}

fn visibility_to_str(visibility: &Visibility) -> &'static str {
    match visibility {
        Visibility::Visible => "visible",
        Visibility::Shadowed => "shadowed",
    }
}

fn visibility_from_str(s: &str) -> Result<Visibility, RegistrationStoreError> {
    match s {
        "visible" => Ok(Visibility::Visible),
        "shadowed" => Ok(Visibility::Shadowed),
        other => Err(RegistrationStoreError::Backend(format!(
            "unknown visibility {other:?}"
        ))),
    }
}

fn source_to_str(source: &RegistrationSource) -> &'static str {
    match source {
        RegistrationSource::Runtime => "runtime",
        RegistrationSource::Declarative => "declarative",
    }
}

fn source_from_str(s: &str) -> Result<RegistrationSource, RegistrationStoreError> {
    match s {
        "runtime" => Ok(RegistrationSource::Runtime),
        "declarative" => Ok(RegistrationSource::Declarative),
        other => Err(RegistrationStoreError::Backend(format!(
            "unknown registration source {other:?}"
        ))),
    }
}

fn row_to_registration(row: &SqliteRow) -> Result<ScopedRegistration, RegistrationStoreError> {
    let tenant_col: String = row.try_get("tenant").map_err(db_err)?;
    let workspace_col: String = row.try_get("workspace").map_err(db_err)?;
    let visibility_col: String = row.try_get("visibility").map_err(db_err)?;
    let source_col: String = row.try_get("source").map_err(db_err)?;
    let headers_col: String = row.try_get("headers").map_err(db_err)?;
    let expires_at_col: Option<String> = row.try_get("expires_at").map_err(db_err)?;

    Ok(ScopedRegistration {
        scope: McpScope {
            tenant: col_to_scope_part(tenant_col),
            workspace: col_to_scope_part(workspace_col),
        },
        name: row.try_get("name").map_err(db_err)?,
        url: row.try_get("url").map_err(db_err)?,
        policy: row.try_get("policy").map_err(db_err)?,
        headers: serde_json::from_str(&headers_col)
            .map_err(|e| RegistrationStoreError::Backend(format!("parse headers: {e}")))?,
        visibility: visibility_from_str(&visibility_col)?,
        source: source_from_str(&source_col)?,
        expires_at: expires_at_col.map(|s| parse_ts(&s)).transpose()?,
    })
}

/// A durable, SQLite-backed `RegistrationStore`.
pub struct SqliteRegistrationStore {
    pool: SqlitePool,
}

impl SqliteRegistrationStore {
    /// Connect (DSN like `sqlite://mcp-registrations.db?mode=rwc` or
    /// `sqlite::memory:`), create the schema if absent, and enable WAL
    /// journaling.
    ///
    /// `max_connections(1)`: see the module docs above for why a single
    /// connection is required for both file-backed and in-memory DSNs to
    /// behave correctly.
    pub async fn connect(dsn: &str) -> Result<Self, RegistrationStoreError> {
        let opts = SqliteConnectOptions::from_str(dsn)
            .map_err(|e| RegistrationStoreError::Backend(e.to_string()))?
            .create_if_missing(true)
            .pragma("journal_mode", "WAL");

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .map_err(|e| RegistrationStoreError::Backend(e.to_string()))?;

        sqlx::raw_sql(include_str!("../../migrations/0003_mcp_registrations.sql"))
            .execute(&pool)
            .await
            .map_err(|e| RegistrationStoreError::Backend(e.to_string()))?;

        Ok(Self { pool })
    }
}

#[async_trait]
impl RegistrationStore for SqliteRegistrationStore {
    async fn upsert(&self, reg: &ScopedRegistration) -> Result<(), RegistrationStoreError> {
        // `validate()`, not just `specificity()`: it also rejects an
        // empty-string tenant/workspace component, which `specificity()`
        // alone would let through (see that method's doc — this is the
        // cross-tenant-write guard review found missing here).
        reg.scope.validate()?;

        let headers = serde_json::to_string(&reg.headers)
            .map_err(|e| RegistrationStoreError::Backend(format!("serialize headers: {e}")))?;

        sqlx::query(
            "INSERT INTO mcp_registrations \
             (tenant, workspace, name, url, policy, headers, visibility, source, expires_at) \
             VALUES (?,?,?,?,?,?,?,?,?) \
             ON CONFLICT(tenant, workspace, name) DO UPDATE SET \
                url = excluded.url, \
                policy = excluded.policy, \
                headers = excluded.headers, \
                visibility = excluded.visibility, \
                source = excluded.source, \
                expires_at = excluded.expires_at",
        )
        .bind(scope_part_to_col(&reg.scope.tenant))
        .bind(scope_part_to_col(&reg.scope.workspace))
        .bind(&reg.name)
        .bind(&reg.url)
        .bind(&reg.policy)
        .bind(&headers)
        .bind(visibility_to_str(&reg.visibility))
        .bind(source_to_str(&reg.source))
        .bind(reg.expires_at.map(to_text))
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(db_err)
    }

    async fn get(
        &self,
        scope: &McpScope,
        name: &str,
    ) -> Result<Option<ScopedRegistration>, RegistrationStoreError> {
        sqlx::query(
            "SELECT * FROM mcp_registrations WHERE tenant = ? AND workspace = ? AND name = ?",
        )
        .bind(scope_part_to_col(&scope.tenant))
        .bind(scope_part_to_col(&scope.workspace))
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .as_ref()
        .map(row_to_registration)
        .transpose()
    }

    async fn list_for_scope(
        &self,
        scope: &McpScope,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
        let tenant_col = scope_part_to_col(&scope.tenant);
        let workspace_col = scope_part_to_col(&scope.workspace);
        // Clamped to `i64::MAX`, not cast bare: a `usize` above `i64::MAX`
        // would wrap negative on an as-cast, and SQLite reads a negative
        // `LIMIT` as unbounded — silently turning a huge caller-supplied
        // limit into no limit at all. `tasks/sqlite.rs` avoids the same
        // hazard with `MAX_TASK_LIST_LIMIT`; this clamps against the cast's
        // own range instead, since this trait places no fixed page cap.
        let limit = limit.min(i64::MAX as usize) as i64;

        let rows = match after {
            Some(cursor) => {
                sqlx::query(
                    "SELECT * FROM mcp_registrations \
                     WHERE tenant = ? AND workspace = ? AND name > ? \
                     ORDER BY name ASC LIMIT ?",
                )
                .bind(tenant_col)
                .bind(workspace_col)
                .bind(cursor)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
            }
            None => {
                sqlx::query(
                    "SELECT * FROM mcp_registrations \
                     WHERE tenant = ? AND workspace = ? \
                     ORDER BY name ASC LIMIT ?",
                )
                .bind(tenant_col)
                .bind(workspace_col)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
            }
        }
        .map_err(db_err)?;

        rows.iter().map(row_to_registration).collect()
    }

    async fn delete(&self, scope: &McpScope, name: &str) -> Result<bool, RegistrationStoreError> {
        let result = sqlx::query(
            "DELETE FROM mcp_registrations WHERE tenant = ? AND workspace = ? AND name = ?",
        )
        .bind(scope_part_to_col(&scope.tenant))
        .bind(scope_part_to_col(&scope.workspace))
        .bind(name)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    async fn delete_expired(&self, now: DateTime<Utc>) -> Result<u64, RegistrationStoreError> {
        // Inclusive boundary (`<=`, not `<`): a row expiring at exactly `now`
        // must be removed too (trait doc on `delete_expired`; matches
        // `synapse_mcp::registry::McpRegistry`'s own `now >= expires_at`).
        // Both sides compare as RFC3339 text with a fixed-width, zero-padded,
        // UTC-suffixed representation (`to_text`), so lexicographic ordering
        // agrees with chronological ordering — the same trick
        // `tasks/sqlite.rs`'s `lease_expires_at <= ?` relies on.
        let result = sqlx::query(
            "DELETE FROM mcp_registrations WHERE expires_at IS NOT NULL AND expires_at <= ?",
        )
        .bind(to_text(now))
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }
}
