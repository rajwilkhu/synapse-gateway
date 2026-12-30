//! Postgres `RegistrationStore` backend (feature `registrations-postgres`).
//!
//! **Schema: created from the shared migration file, not reimplemented
//! inline.** `tasks/postgres.rs` re-implements `migrations/0002_a2a_tasks.sql`
//! inline, and its own module doc names the duplication a hazard: that
//! schema needs genuinely Postgres-native types (`BIGINT`, `TIMESTAMPTZ`,
//! `BOOLEAN`) in place of SQLite's `TEXT`/`INTEGER` encodings, so reuse
//! wasn't an option there. `migrations/0003_mcp_registrations.sql` is
//! different: every column in it is already `TEXT` — including
//! `expires_at`, stored as an RFC3339 string by
//! [`super::sqlite`]'s own design, not as a SQLite-specific integer
//! timestamp — and the DDL uses nothing SQLite-only (no `AUTOINCREMENT`, no
//! `INTEGER PRIMARY KEY` rowid aliasing). It is already valid, portable SQL.
//! Confirmed, not assumed: `psql` against a live local Postgres 17 instance
//! ran this exact file unmodified and produced the composite primary key
//! `(tenant, workspace, name)` with `tenant`/`workspace` correctly `NOT
//! NULL DEFAULT ''`, byte-for-byte what this backend needs.
//!
//! Loading the same `include_str!` this backend's SQLite sibling loads means
//! there is exactly one copy of this schema in the repository, not two
//! hand-synced ones — the failure mode this repo has no migration runner or
//! version table to catch. The one-time cost is that every value this
//! backend binds or reads is a `&str`/`String`, including `expires_at`:
//! `to_text`/`parse_ts` below are the same RFC3339-round-trip pair
//! `sqlite.rs` uses, not `sqlx`'s native `TIMESTAMPTZ` binding
//! (`headers_to_column`/`headers_from_column` are shared with it for the
//! same reason, and for a sharper one: a backend that encrypted that column
//! while the other did not would write a table neither could fully read).
//! That gives
//! up a native timestamp type's binary compactness and type-checked
//! comparisons; it does not give up correctness, since both sides of every
//! comparison (`expires_at <= $1` in `delete_expired`) go through the same
//! fixed-width, zero-padded, UTC-suffixed formatting, so lexicographic and
//! chronological order agree — exactly `tasks/sqlite.rs`'s own
//! `lease_expires_at <= ?` trick, applied here on the Postgres side instead
//! of only the SQLite one. `to_text` *enforces* that fixed width by
//! clamping (`synapse_registration_store::clamp_expiry`); it is only true
//! for years 0000..=9999, and nothing enforced it until the clamp existed —
//! see `sqlite.rs`'s `delete_expired` comment for what went wrong above
//! that range.
//!
//! The conversion helpers (`scope_part_to_col`, `col_to_scope_part`,
//! `to_text`, `parse_ts`, `visibility_to_str`/`_from_str`,
//! `source_to_str`/`_from_str`, `db_err`) that this backend shares
//! byte-for-byte with `sqlite.rs` now live in `super` (`registry/mod.rs`),
//! the same way `tasks/mod.rs` shares `tasks/sqlite.rs`'s and
//! `tasks/postgres.rs`'s helpers — hoisted by Task 7, which also gave
//! `list_all` (below) to both backends.
//!
//! `upsert` is a single `INSERT ... ON CONFLICT (tenant, workspace, name) DO
//! UPDATE` statement, the same reasoning as the SQLite backend's: the
//! composite primary key's own unique index is the `ON CONFLICT` target, so
//! the 16-way concurrent-upsert conformance case genuinely race-proves a
//! single atomic statement, not a read-then-write pair — and unlike the
//! SQLite backend's single serialized connection, this backend's real
//! `PgPoolOptions` pool (`max_connections(5)`, mirroring
//! `tasks::postgres::PostgresTaskStore`) means that proof actually exercises
//! cross-connection contention, not just cooperative interleaving.
//!
//! `get`/`list_for_scope`/`list_all` carry no `visibility` predicate, and
//! there is no secondary index beyond the schema's own primary key — both
//! decisions are inherited unchanged from the shared schema; see the
//! migration file's own comment for the reasoning (SQLite's totality
//! argument applies to Postgres even more directly, since Postgres implies
//! `NOT NULL` on every `PRIMARY KEY` column).
//!
//! Unproven by CI: the conformance run below is `#[ignore]`-gated on
//! `SYNAPSE_TEST_POSTGRES_DSN`, exactly like `tasks-postgres`'s, because CI
//! provides no Postgres service. See the task report for whether it was run
//! against a live database locally.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgPoolOptions, PgRow};
use sqlx::{PgPool, Row};

use synapse_registration_store::{
    McpScope, RegistrationStore, RegistrationStoreError, ScopedRegistration,
};

use super::{
    col_to_scope_part, db_err, decode_fallible_columns, headers_to_column, list_all_fetch_limit,
    scope_part_to_col, skip_undecodable_row, source_to_str, sweepable_visibilities, to_text,
    visibility_from_str, visibility_to_str, warn_if_list_all_truncated, DecodedColumns,
    StoredColumns, MAX_LIST_ALL_ROWS,
};

/// `sqlite.rs`'s `row_identity`, for `PgRow` — see its doc.
fn row_identity(row: &PgRow) -> String {
    let col = |name: &str| row.try_get::<String, _>(name).unwrap_or_default();
    format!(
        "tenant={:?} workspace={:?} name={:?}",
        col("tenant"),
        col("workspace"),
        col("name")
    )
}

fn row_to_registration(row: &PgRow) -> Result<ScopedRegistration, RegistrationStoreError> {
    let tenant_col: String = row.try_get("tenant").map_err(db_err)?;
    let workspace_col: String = row.try_get("workspace").map_err(db_err)?;
    let visibility_col: String = row.try_get("visibility").map_err(db_err)?;
    let source_col: String = row.try_get("source").map_err(db_err)?;
    let headers_col: String = row.try_get("headers").map_err(db_err)?;
    let expires_at_col: Option<String> = row.try_get("expires_at").map_err(db_err)?;
    // Decoded first — see `sqlite.rs`'s identical binding for why that order
    // is load-bearing.
    let visibility = visibility_from_str(&visibility_col);
    // See `sqlite.rs`'s identical call: one shared seam decodes every
    // fallible column and decides, from the visibility alone, whether an
    // undecodable one keeps the row as masking or refuses it, before any
    // struct literal can `?` a retained row away. A failure names the row
    // and nothing of the column.
    let DecodedColumns {
        headers,
        source,
        expires_at,
    } = decode_fallible_columns(
        || row_identity(row),
        &visibility,
        StoredColumns {
            headers: &headers_col,
            source: &source_col,
            expires_at: expires_at_col.as_deref(),
        },
    )?;

    Ok(ScopedRegistration {
        scope: McpScope {
            tenant: col_to_scope_part(tenant_col),
            workspace: col_to_scope_part(workspace_col),
        },
        name: row.try_get("name").map_err(db_err)?,
        url: row.try_get("url").map_err(db_err)?,
        policy: row.try_get("policy").map_err(db_err)?,
        // `unwrap_or`, never `?` — see `sqlite.rs`'s identical binding for
        // why, and for the retracted argument that had it `?`-ed. In short:
        // an `Err` here is dropped-and-logged by `list_all`, which for a
        // masking row means a lost mask, and `false` is a substitute that is
        // safe at every visibility.
        read_only: row.try_get("read_only").unwrap_or(false),
        headers,
        visibility,
        source,
        expires_at,
    })
}

/// A durable, Postgres-backed `RegistrationStore`.
pub struct PostgresRegistrationStore {
    pool: PgPool,
}

impl PostgresRegistrationStore {
    /// Connect (a standard `postgres://...` DSN), creating the schema if
    /// absent from the shared migration files — see the module docs above
    /// for why this backend loads `migrations/0003_mcp_registrations.sql`
    /// rather than re-implementing it. `0004_mcp_registrations_read_only.sql`
    /// is applied after it, through [`ensure_read_only_column`], which is
    /// where this path's one departure from the paragraph below lives.
    ///
    /// `max_connections(5)`, matching `tasks::postgres::PostgresTaskStore`:
    /// unlike the SQLite backend, a real connection pool is both safe and
    /// desired here, since every statement this backend issues **on the
    /// request path** is either a single, atomic, row-locking SQL statement
    /// or (nowhere in this backend, unlike `PostgresTaskStore`) a
    /// transaction — no request-path read-then-write sequence exists that a
    /// second connection could interleave with.
    ///
    /// That used to be true of *every* statement, without the qualifier.
    /// [`ensure_read_only_column`] is a genuine read-then-write — catalog
    /// read, then `ALTER` — and two replicas connecting at once do
    /// interleave it. It is deliberately not serialised with a lock or a
    /// transaction: the interleaving is *expected*, the loser's `ALTER`
    /// fails with a duplicate column, and the re-check that follows turns
    /// that into success. One boot-time, self-healing race is cheaper than
    /// an advisory lock every replica must take to start.
    pub async fn connect(dsn: &str) -> Result<Self, RegistrationStoreError> {
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect(dsn)
            .await
            .map_err(|e| RegistrationStoreError::Backend(e.to_string()))?;

        ensure_table(&pool).await?;
        ensure_read_only_column(&pool).await?;

        Ok(Self { pool })
    }
}

/// Create `mcp_registrations` from `0003` unless it is already there.
///
/// **`CREATE TABLE IF NOT EXISTS` is not enough on its own here, and the
/// reason is specific to PostgreSQL.** Sequentially it is a no-op, as it
/// looks. Concurrently it is not atomic: a table declares an implicit
/// composite type of the same name, and two simultaneous creates race on
/// `pg_type`'s unique index, so the loser fails with `duplicate key value
/// violates unique constraint "pg_type_typname_nsp_index"` rather than
/// doing nothing. Two replicas starting at once against a fresh database
/// would therefore have had one of them fail boot.
///
/// That hazard predates `read_only` — it has been reachable since this
/// backend existed — and was found by the concurrent-connect test written
/// for `0004`'s guard, which failed here rather than where it was aimed.
/// Routing this through the same check-apply-recheck as `0004` closes it,
/// and costs one catalog query per start.
async fn ensure_table(pool: &PgPool) -> Result<(), RegistrationStoreError> {
    super::ensure_migration_step(
        || async {
            sqlx::query_scalar::<_, bool>("SELECT to_regclass('mcp_registrations') IS NOT NULL")
                .fetch_one(pool)
                .await
                .map_err(db_err)
        },
        || async {
            sqlx::raw_sql(include_str!("../../migrations/0003_mcp_registrations.sql"))
                .execute(pool)
                .await
                .map(|_| ())
                .map_err(db_err)
        },
    )
    .await
}

/// Apply `0004_mcp_registrations_read_only.sql` unless its column is already
/// there. The control flow lives in [`super::ensure_migration_step`], which
/// carries the full reasoning; this supplies the Postgres-specific catalog
/// query and statement.
///
/// Postgres *does* have `ADD COLUMN IF NOT EXISTS`, so this backend alone
/// could have been idempotent in SQL. It is not written that way because the
/// statement lives in a file `sqlite.rs` loads too, and the alternative —
/// one file per backend — is exactly the hand-synced duplication this
/// module's own doc exists to argue against. The concurrent-boot race this
/// guard forgives is also far more real here than on SQLite: several
/// replicas against one database is the reason this backend exists, and
/// `two_concurrent_connects_both_succeed` exercises it against a live
/// database rather than reasoning about it.
async fn ensure_read_only_column(pool: &PgPool) -> Result<(), RegistrationStoreError> {
    super::ensure_migration_step(
        || has_read_only_column(pool),
        || apply_read_only_migration(pool),
    )
    .await
}

/// Run `0004` in a transaction that will not wait indefinitely for its lock.
///
/// **Why the `lock_timeout` matters more than the `ALTER` does.** On
/// PostgreSQL 11+ `ADD COLUMN ... DEFAULT FALSE` is a fast default — no
/// table rewrite — so once the lock is held the statement is brief. Getting
/// it is the hazard: `ALTER TABLE` needs `ACCESS EXCLUSIVE`, and while it
/// *queues* behind any conflicting lock, every later query on
/// `mcp_registrations` queues behind **it** — from every running replica,
/// not just this one. So one idle-in-transaction `psql` session, or a
/// backup holding a lock, would turn a single replica starting into a
/// fleet-wide stall of registration reads, the expiry sweep and the
/// periodic resync. Three seconds bounds that; a timeout then arrives at
/// the re-check above, which fails boot — the right outcome, and a far
/// better one than a healthy fleet grinding to a halt behind a starting
/// replica.
///
/// `SET LOCAL` rather than `SET`, hence the transaction: a plain `SET`
/// would return the connection to the pool with the timeout still on it and
/// leak a three-second lock budget onto the request path. PostgreSQL has
/// transactional DDL, so wrapping the `ALTER` costs nothing and the
/// rollback on failure leaves no partial state.
async fn apply_read_only_migration(pool: &PgPool) -> Result<(), RegistrationStoreError> {
    let mut tx = pool.begin().await.map_err(db_err)?;
    sqlx::raw_sql("SET LOCAL lock_timeout = '3s'")
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    sqlx::raw_sql(include_str!(
        "../../migrations/0004_mcp_registrations_read_only.sql"
    ))
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)
}

/// Whether `mcp_registrations` currently has a `read_only` column **of the
/// type this backend reads**.
///
/// `to_regclass` rather than `information_schema.columns` filtered by
/// `table_name`: `connect()` creates the table unqualified, so it lands in
/// whichever schema `search_path` names first, and a bare `table_name`
/// filter would also match a same-named table in a *different* schema —
/// answering about a table this backend never reads. `to_regclass` resolves
/// through the same `search_path` the unqualified `CREATE TABLE` did, and
/// yields `NULL` (so `attrelid` matches nothing, and the answer is `false`)
/// when no such table is visible at all.
///
/// `atttypid` pins the *type* as well as the name — see `sqlite.rs`'s
/// sibling for why a name-only match lets the gateway start on a column it
/// cannot read.
async fn has_read_only_column(pool: &PgPool) -> Result<bool, RegistrationStoreError> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_attribute \
         WHERE attrelid = to_regclass('mcp_registrations') \
           AND attname = 'read_only' AND NOT attisdropped \
           AND atttypid = 'boolean'::regtype)",
    )
    .fetch_one(pool)
    .await
    .map_err(db_err)
}

#[async_trait]
impl RegistrationStore for PostgresRegistrationStore {
    async fn upsert(&self, reg: &ScopedRegistration) -> Result<(), RegistrationStoreError> {
        // `validate()`, not just `specificity()` — see `sqlite.rs`'s identical
        // call for the cross-tenant-write guard this exists to close, and
        // `McpScope::validate`'s own doc for why `specificity()` alone is
        // insufficient.
        reg.scope.validate()?;

        // The same shared write-side seam `sqlite.rs` uses — see
        // `headers_to_column`; two backends encoding this column
        // differently would write a table neither could fully read.
        let headers = headers_to_column(&reg.headers)?;

        sqlx::query(
            "INSERT INTO mcp_registrations \
             (tenant, workspace, name, url, policy, read_only, headers, visibility, source, expires_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) \
             ON CONFLICT (tenant, workspace, name) DO UPDATE SET \
                url = excluded.url, \
                policy = excluded.policy, \
                read_only = excluded.read_only, \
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
        .bind(reg.read_only)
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
            "SELECT * FROM mcp_registrations WHERE tenant = $1 AND workspace = $2 AND name = $3",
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
        // Clamped against `i64::MAX`, not cast bare — see `sqlite.rs`'s
        // identical clamp for why a `usize` above `i64::MAX` must not reach
        // an `as`-cast unguarded (it would wrap negative, and Postgres
        // rejects a negative `LIMIT` outright rather than silently treating
        // it as unbounded, but there is no reason to rely on that rejection
        // over simply clamping).
        let limit = limit.min(i64::MAX as usize) as i64;

        let rows = match after {
            Some(cursor) => {
                sqlx::query(
                    "SELECT * FROM mcp_registrations \
                     WHERE tenant = $1 AND workspace = $2 AND name > $3 \
                     ORDER BY name ASC LIMIT $4",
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
                     WHERE tenant = $1 AND workspace = $2 \
                     ORDER BY name ASC LIMIT $3",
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
            "DELETE FROM mcp_registrations WHERE tenant = $1 AND workspace = $2 AND name = $3",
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
        // Inclusive boundary (`<=`, not `<`), and a text comparison, not a
        // native timestamp one — see the module docs above for why both
        // sides agree lexicographically and chronologically, and
        // `sqlite.rs`'s identical comment for the inclusivity rationale.
        //
        // `visibility IN ($2)` names the states this sweep may delete,
        // leaving every row that masks its parent scope — a `Shadowed`
        // tombstone and a `Disabled` pause alike — untouched regardless of
        // its own `expires_at`; see the trait doc on `delete_expired` and
        // `sqlite.rs`'s identical predicate for why. An allow-list rather
        // than the deny-list of exempt values it used to be: see
        // [`sweepable_visibilities`], shared with that backend so the two
        // cannot disagree about the set, for the version-skew case the two
        // shapes answer differently.
        let [visible] = sweepable_visibilities();
        let result = sqlx::query(
            "DELETE FROM mcp_registrations \
             WHERE expires_at IS NOT NULL AND expires_at <= $1 AND visibility IN ($2)",
        )
        .bind(to_text(now))
        .bind(visible)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    /// Capped and row-lenient exactly as `sqlite.rs`'s is — see
    /// [`MAX_LIST_ALL_ROWS`] and [`skip_undecodable_row`] for why an
    /// unscoped boot-time read must bound its result and must not let one
    /// undecodable row stop every replica starting.
    async fn list_all(&self) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
        // `MAX_LIST_ALL_ROWS + 1`: one probe row beyond the cap, so a table
        // holding exactly the cap can be told apart from one holding more
        // (see `is_list_all_truncated`). `take` drops it again before any
        // decode.
        let rows = sqlx::query(
            "SELECT * FROM mcp_registrations ORDER BY tenant, workspace, name LIMIT $1",
        )
        .bind(list_all_fetch_limit(MAX_LIST_ALL_ROWS))
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        warn_if_list_all_truncated(rows.len(), MAX_LIST_ALL_ROWS);
        Ok(rows
            .iter()
            .take(MAX_LIST_ALL_ROWS.max(0) as usize)
            .filter_map(|row| skip_undecodable_row(&row_identity(row), row_to_registration(row)))
            .collect())
    }
}
