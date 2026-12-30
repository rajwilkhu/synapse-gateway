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
//!   functions that encode/decode this; every other field but `headers` is
//!   stored as given, and `headers` has its own encoding for its own
//!   reason — see the note below this list.
//!   `upsert` calls `McpScope::validate` *before* either function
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
//! `get`/`list_for_scope`/`list_all` all read with a bare `SELECT *` and no
//! `visibility` filter: a `Visibility::Shadowed` tombstone and a
//! `Visibility::Disabled` pause are both present rows like any other, and
//! filtering either out of any of them would resurrect exactly what the row
//! exists to suppress — and, for a disabled row, would also lose the
//! credential a caller re-enables it with. `list_all` orders by the
//! primary key's own columns (`tenant, workspace, name`), so it is served by
//! that same index without a separate sort pass, same as `list_for_scope`.
//!
//! The conversion helpers this backend shares byte-for-byte with
//! `postgres.rs` (`scope_part_to_col`, `col_to_scope_part`, `to_text`,
//! `parse_ts`, `headers_to_column`/`headers_from_column`,
//! `visibility_to_str`/`_from_str`, `source_to_str`/`_from_str`,
//! `db_err`) live in `super` (`registry/mod.rs`), not duplicated here — see
//! that module's own doc for why.
//!
//! **The `headers` note the scope bullet above defers to.** That column
//! carries a tenant's own outbound `Authorization`, so with
//! `SYNAPSE_REGISTRY_ENCRYPTION_KEY` configured it is written as a
//! `v1:`-prefixed AES-256-GCM value rather than as given; with the key
//! unset it is the bare JSON object it has always been. A read accepts
//! both, which is what lets a deployment adopt encryption without a
//! migration — see `headers_to_column`/`headers_from_column`.

use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteRow};
use sqlx::{Row, SqlitePool};

use synapse_registration_store::{
    McpScope, RegistrationStore, RegistrationStoreError, ScopedRegistration,
};

use super::{
    col_to_scope_part, db_err, decode_fallible_columns, headers_to_column, list_all_fetch_limit,
    scope_part_to_col, skip_undecodable_row, source_to_str, sweepable_visibilities, to_text,
    visibility_from_str, visibility_to_str, warn_if_list_all_truncated, DecodedColumns,
    StoredColumns, MAX_LIST_ALL_ROWS,
};

/// A row's `(tenant, workspace, name)` identity, rendered for a log line
/// about a row that failed to decode — see [`skip_undecodable_row`].
///
/// Reads only the three primary-key columns, which are plain `TEXT` and so
/// still decode when `expires_at`, `headers` or `source` does
/// not; `unwrap_or_default` covers the case where even those are
/// unreadable, since a log line about an unidentifiable row still beats no
/// log line.
fn row_identity(row: &SqliteRow) -> String {
    let col = |name: &str| row.try_get::<String, _>(name).unwrap_or_default();
    format!(
        "tenant={:?} workspace={:?} name={:?}",
        col("tenant"),
        col("workspace"),
        col("name")
    )
}

fn row_to_registration(row: &SqliteRow) -> Result<ScopedRegistration, RegistrationStoreError> {
    let tenant_col: String = row.try_get("tenant").map_err(db_err)?;
    let workspace_col: String = row.try_get("workspace").map_err(db_err)?;
    let visibility_col: String = row.try_get("visibility").map_err(db_err)?;
    let source_col: String = row.try_get("source").map_err(db_err)?;
    let headers_col: String = row.try_get("headers").map_err(db_err)?;
    let expires_at_col: Option<String> = row.try_get("expires_at").map_err(db_err)?;
    // Decoded first, and that order is load-bearing: it is the input the
    // retain-or-refuse rule reads, and `visibility_from_str` is total, so it
    // is always in hand before any fallible column is decided about.
    let visibility = visibility_from_str(&visibility_col);
    // **Every fallible column is decoded here, before the struct literal,
    // and none of them is `?`-ed inside it.** Struct-literal fields evaluate
    // in source order, so a retain-or-refuse rule applied to one field was
    // simply undone by the next field's `?` — see
    // `decode_fallible_columns`, which is where that whole class now lives.
    // `row_identity` is passed as a closure, so it is only paid for on a row
    // that actually failed, and a decode failure names its row without the
    // error itself ever having seen the column.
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
        // **`unwrap_or`, never `?`.** An earlier revision of this line used
        // `?`, with a comment arguing that a `BOOLEAN NOT NULL` has no
        // per-row decode failure and so nothing for the retain-or-refuse
        // rule to decide. The first half is nearly true; the second half was
        // wrong about the *consequence*, and that is what mattered. An `Err`
        // out of this function does not surface as a backend fault on the
        // read that matters: `list_all_capped` routes it through
        // `skip_undecodable_row`, which logs and **drops** the row. A
        // dropped tombstone or paused row stops masking, so its scope
        // resolves at the parent — exactly the protection-removal
        // `decode_fallible_columns` exists to prevent, reached by the one
        // route the old comment called harmless.
        //
        // It does not need that machinery, though, because unlike `headers`
        // this column has a substitute that is safe at *every* visibility:
        // `false` is already what a pre-migration row, an absent `POST`
        // field, and every fleet row report, and the flag is advisory — a
        // caller filtering read-only turns simply does not dial a server
        // reporting `false`. So an undecodable value degrades to
        // not-declared rather than deciding anything, and the column can
        // never be the reason a row is lost.
        //
        // The reachable way to get here at all is a database that already
        // had a `read_only` column of another type;
        // `ensure_read_only_column` now checks the type for that reason and
        // refuses to boot rather than running on a column it cannot use.
        read_only: row.try_get("read_only").unwrap_or(false),
        headers,
        visibility,
        source,
        expires_at,
    })
}

/// [`SqliteRegistrationStore::list_all`]'s body with its row cap as a
/// parameter.
///
/// Split out purely so the cap itself is testable: the public method always
/// passes [`MAX_LIST_ALL_ROWS`], and a test that had to insert 50_001 rows
/// to prove the `LIMIT` clause is load-bearing would prove it far too
/// slowly to be worth running.
async fn list_all_capped(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
    // `limit + 1`: one row beyond the cap, purely as a probe, so that a
    // table holding exactly `limit` rows can be told apart from one holding
    // more — see `is_list_all_truncated`. The probe row is counted and then
    // dropped by `take`, never decoded or returned.
    let rows =
        sqlx::query("SELECT * FROM mcp_registrations ORDER BY tenant, workspace, name LIMIT ?")
            .bind(list_all_fetch_limit(limit))
            .fetch_all(pool)
            .await
            .map_err(db_err)?;
    warn_if_list_all_truncated(rows.len(), limit);
    Ok(rows
        .iter()
        .take(limit.max(0) as usize)
        .filter_map(|row| skip_undecodable_row(&row_identity(row), row_to_registration(row)))
        .collect())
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

        // Plain `IF NOT EXISTS`, where `postgres.rs` routes this same file
        // through `ensure_migration_step`. **The asymmetry is deliberate,
        // not an oversight to tidy up.** On PostgreSQL `CREATE TABLE IF NOT
        // EXISTS` is not atomic against a concurrent create — two replicas
        // starting at once race on the implicit composite type and one
        // fails — which is why that backend guards it. SQLite has no such
        // type, and serialises writers with a file lock: a concurrent create
        // waits and then finds the table present, or reports `SQLITE_BUSY`,
        // neither of which the guard would improve. Adding it here would buy
        // a catalog query per start and nothing else.
        sqlx::raw_sql(include_str!("../../migrations/0003_mcp_registrations.sql"))
            .execute(&pool)
            .await
            .map_err(|e| RegistrationStoreError::Backend(e.to_string()))?;

        ensure_read_only_column(&pool).await?;

        Ok(Self { pool })
    }
}

/// Apply `0004_mcp_registrations_read_only.sql` unless its column is already
/// there.
///
/// The control flow — check, apply, re-check on failure — lives in
/// [`super::ensure_migration_step`], which carries the full reasoning for why the
/// guard is in Rust rather than in the shared SQL file and why a failed
/// `ALTER` is forgiven only conditionally. This function supplies the two
/// halves that are genuinely SQLite's: the catalog query and the statement.
async fn ensure_read_only_column(pool: &SqlitePool) -> Result<(), RegistrationStoreError> {
    super::ensure_migration_step(
        || has_read_only_column(pool),
        || async {
            sqlx::raw_sql(include_str!(
                "../../migrations/0004_mcp_registrations_read_only.sql"
            ))
            .execute(pool)
            .await
            .map(|_| ())
            .map_err(db_err)
        },
    )
    .await
}

/// Whether `mcp_registrations` currently has a `read_only` column **of the
/// type this backend reads**.
///
/// `pragma_table_info` as a table-valued function rather than the
/// `PRAGMA table_info(...)` statement form, so the answer arrives as an
/// ordinary scalar query this can `COUNT` and compare.
///
/// **The `type` predicate is not pedantry.** Matching on name alone would
/// report "present" for a `read_only` column of some other type — an
/// operator's own column, a divergent pre-release, a hand-applied
/// migration — skip `0004`, and leave every `try_get::<bool>` on it
/// failing. The gateway would then start, accept `read_only: true` writes
/// it cannot store, and report every row as not-read-only. Reporting
/// "absent" instead means `0004` runs, fails with a duplicate column, the
/// re-check still reports absent, and **boot fails** naming the conflict —
/// which is the right outcome for a schema the gateway cannot use.
async fn has_read_only_column(pool: &SqlitePool) -> Result<bool, RegistrationStoreError> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM pragma_table_info('mcp_registrations') \
         WHERE name = 'read_only' AND UPPER(type) = 'BOOLEAN'",
    )
    .fetch_one(pool)
    .await
    .map(|count| count > 0)
    .map_err(db_err)
}

#[async_trait]
impl RegistrationStore for SqliteRegistrationStore {
    async fn upsert(&self, reg: &ScopedRegistration) -> Result<(), RegistrationStoreError> {
        // `validate()`, not just `specificity()`: it also rejects an
        // empty-string tenant/workspace component, which `specificity()`
        // alone would let through (see that method's doc — this is the
        // cross-tenant-write guard review found missing here).
        reg.scope.validate()?;

        // Both backends encode this column through the one shared seam —
        // see `headers_to_column` for the `v1:` form marker and why
        // encryption is opt-in.
        let headers = headers_to_column(&reg.headers)?;

        sqlx::query(
            "INSERT INTO mcp_registrations \
             (tenant, workspace, name, url, policy, read_only, headers, visibility, source, expires_at) \
             VALUES (?,?,?,?,?,?,?,?,?,?) \
             ON CONFLICT(tenant, workspace, name) DO UPDATE SET \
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
        //
        // That fixed width is now *enforced*, not merely assumed: `to_text`
        // clamps through `synapse_registration_store::clamp_expiry` before
        // formatting, because `to_rfc3339_opts` is only fixed-width for
        // years 0000..=9999 and emits a signed, variable-width year outside
        // that range. Before the clamp this comment was simply false above
        // year 9999, and the consequence was concrete: `'+'` is 0x2B and
        // sorts *below* `'2'`, so a `+11533-…` row compared as older than a
        // present-day `now` and this very statement deleted a live
        // registration as though it had expired.
        //
        // `visibility IN (?)` names the states this sweep may delete, which
        // leaves every row that masks its parent scope — a `Shadowed`
        // tombstone and a `Disabled` pause alike — untouched regardless of
        // its own `expires_at`; see the trait doc on `delete_expired` for
        // why deleting one here would let a restart or a later replica's
        // hydrate fall through to a differently-credentialed parent scope.
        // An allow-list and not the deny-list of exempt values it used to
        // be: see [`sweepable_visibilities`] for the version-skew case the
        // two predicates answer differently, and why only this one fails
        // safe. The values come from there so this backend and
        // `postgres.rs` cannot disagree about the set.
        let [visible] = sweepable_visibilities();
        let result = sqlx::query(
            "DELETE FROM mcp_registrations \
             WHERE expires_at IS NOT NULL AND expires_at <= ? AND visibility IN (?)",
        )
        .bind(to_text(now))
        .bind(visible)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    /// Capped at [`MAX_LIST_ALL_ROWS`] and lenient about a row it cannot
    /// decode — see [`list_all_capped`], [`MAX_LIST_ALL_ROWS`] and
    /// [`skip_undecodable_row`]. Both properties belong to this unscoped
    /// boot-time read only; `get` and `list_for_scope` stay strict and
    /// uncapped beyond their caller's own `limit`.
    async fn list_all(&self) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
        list_all_capped(&self.pool, MAX_LIST_ALL_ROWS).await
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        is_list_all_truncated, list_all_fetch_limit, list_all_truncations, parse_ts,
    };
    use super::*;
    use std::collections::HashMap;
    use synapse_registration_store::{RegistrationSource, Visibility};

    async fn store() -> SqliteRegistrationStore {
        SqliteRegistrationStore::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite")
    }

    fn registration(name: &str) -> ScopedRegistration {
        ScopedRegistration {
            scope: McpScope::tenant("cap-tenant"),
            name: name.to_string(),
            url: "https://cap.internal/mcp".to_string(),
            policy: None,
            read_only: false,
            headers: HashMap::new(),
            visibility: Visibility::Visible,
            source: RegistrationSource::Runtime,
            expires_at: None,
        }
    }

    /// The `LIMIT` on the unscoped read is real: with three rows present and
    /// a cap of two, `list_all` returns two — **and that truncation reaches
    /// the counter both metric reporters read.**
    ///
    /// Exercised through [`list_all_capped`] with a small cap rather than
    /// through `list_all` with its production 50_000, which would need
    /// 50_001 inserts to say the same thing.
    ///
    /// The counter assertion is a strict *increase*, not an exact delta, and
    /// the difference is the whole point. `LIST_ALL_TRUNCATIONS` is
    /// process-global and only ever incremented, so `after > before` cannot
    /// fail spuriously however many other threads in this binary bump it
    /// meanwhile — whereas an exact delta is precisely the coupling that
    /// made `super::tests::a_truncating_unscoped_read_is_counted_and_a_full_one_is_not`
    /// flaky, and which that test shed by asserting on a return value
    /// instead. This is the only coverage of the `fetch_add` itself: the
    /// return value a caller sees is the *predicate's* answer, which a build
    /// that never touched the counter would still get right, while
    /// `main.rs`'s post-boot report and every re-sync tick's delta have
    /// nothing to read but the counter.
    #[tokio::test]
    async fn an_unscoped_read_stops_at_its_row_cap() {
        let store = store().await;
        for name in ["cap-a", "cap-b", "cap-c"] {
            store.upsert(&registration(name)).await.expect("upsert");
        }

        let truncations_before = list_all_truncations();
        let rows = list_all_capped(&store.pool, 2).await.expect("list_all");

        assert_eq!(
            rows.len(),
            2,
            "the unscoped read must stop at its cap, not return every row: {rows:?}"
        );
        assert!(
            list_all_truncations() > truncations_before,
            "a truncating read must increment LIST_ALL_TRUNCATIONS: that counter is the whole \
             transport between a backend that truncated and the two places that report it — \
             `main.rs`'s post-boot read and each re-sync tick's delta"
        );

        // The probe row is counted, not returned: at a cap of three the same
        // three rows all come back, which is what distinguishes "exactly
        // full" from "truncated" below.
        let all = list_all_capped(&store.pool, 3).await.expect("list_all");
        assert_eq!(
            all.len(),
            3,
            "a table holding exactly the cap must return every row, not cap minus the probe: \
             {all:?}"
        );
    }

    /// Truncation is reported on `fetched > limit`, never `>=`.
    ///
    /// The unscoped read asks for `limit + 1` rows precisely so this is
    /// answerable: a table holding exactly `limit` rows has lost nothing and
    /// must not warn, and only the extra probe row tells it apart from a
    /// table holding more. Warning at `>=` cried wolf on the first case.
    #[test]
    fn truncation_is_reported_only_when_a_row_was_actually_left_behind() {
        assert_eq!(
            list_all_fetch_limit(MAX_LIST_ALL_ROWS),
            50_001,
            "the read must ask for one row beyond the cap"
        );
        assert!(
            !is_list_all_truncated(50_000, MAX_LIST_ALL_ROWS),
            "a table holding exactly the cap has truncated nothing and must not warn"
        );
        assert!(
            is_list_all_truncated(50_001, MAX_LIST_ALL_ROWS),
            "the probe row coming back means rows were left behind, which must warn"
        );
        assert_eq!(
            list_all_fetch_limit(i64::MAX),
            i64::MAX,
            "a saturating increment: wrapping would bind a negative LIMIT, which SQLite reads as \
             unbounded"
        );
    }

    /// A row whose `expires_at` this build's own reader rejects — the shape
    /// a build predating `to_text`'s clamp could persist — is skipped, and
    /// the rest of the table still hydrates.
    ///
    /// `list_all` returning `Err` here is what made one such row able to
    /// stop every replica booting: `McpRegistry::hydrate` propagates it and
    /// `ReloadCoordinator::bootstrap_with_tracer` `?`s it. The poison row is
    /// inserted with raw SQL on purpose — `upsert` can no longer create one.
    #[tokio::test]
    async fn an_unscoped_read_skips_an_undecodable_row_instead_of_failing() {
        let store = store().await;
        store
            .upsert(&registration("good-row"))
            .await
            .expect("upsert");
        sqlx::query(
            "INSERT INTO mcp_registrations \
             (tenant, workspace, name, url, policy, headers, visibility, source, expires_at) \
             VALUES ('cap-tenant', '', 'poison-row', 'https://poison.internal/mcp', NULL, '{}', \
             'visible', 'runtime', '+11533-08-12T20:48:44.910405000Z')",
        )
        .execute(&store.pool)
        .await
        .expect("insert a row with a year-11533 expires_at directly");

        let rows = store
            .list_all()
            .await
            .expect("one undecodable row must not fail the whole unscoped read");

        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["good-row"],
            "the decodable row must still hydrate and the undecodable one must be skipped: \
             {rows:?}"
        );
    }

    /// base64("ABCDEFGHIJKLMNOPQRSTUVWXYZ") — valid base64 that is not a
    /// ciphertext any key produces, so a `v1:` column carrying it is
    /// undecodable in *both* configurations: with no key the read is refused
    /// for the absent key, and with any key the AEAD tag refuses it.
    const UNDECODABLE_PAYLOAD: &str = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=";

    /// Writes a row whose `headers` column this process cannot decode.
    ///
    /// Raw SQL because `upsert` can only ever write a form this same process
    /// can read back: the shape under test is a row written under a
    /// `SYNAPSE_REGISTRY_ENCRYPTION_KEY` this process does not have, which
    /// is what key rotation or an unset key produces.
    async fn insert_undecodable_row(store: &SqliteRegistrationStore, name: &str, visibility: &str) {
        sqlx::query(
            "INSERT INTO mcp_registrations \
             (tenant, workspace, name, url, policy, headers, visibility, source, expires_at) \
             VALUES ('cap-tenant', '', ?, 'https://x.internal/mcp', NULL, ?, ?, 'runtime', NULL)",
        )
        .bind(name)
        .bind(format!("v1:{UNDECODABLE_PAYLOAD}"))
        .bind(visibility)
        .execute(&store.pool)
        .await
        .expect("insert a row whose headers column this process cannot decode");
    }

    /// A **masking** row whose headers cannot be decoded is kept as masking,
    /// with an empty header map, rather than refused.
    ///
    /// Nothing in resolution reads a masking row's headers
    /// (`lookup_scope_level` answers `Some(None)` on
    /// `masks_parent_scope()` and never touches the upstream), so the
    /// unreadable credential costs this row nothing — whereas refusing the
    /// row would, on the boot path, drop it and un-mask the scope onto its
    /// parent's differently-credentialed registration. Both masking
    /// visibilities are asserted, because both retain headers and so both
    /// can reach this state.
    #[tokio::test]
    async fn an_undecodable_headers_column_on_a_masking_row_is_kept_as_masking() {
        let store = store().await;
        insert_undecodable_row(&store, "tombstoned-row", "shadowed").await;
        insert_undecodable_row(&store, "paused-row", "disabled").await;

        for (name, expected) in [
            ("tombstoned-row", Visibility::Shadowed),
            ("paused-row", Visibility::Disabled),
        ] {
            let row = store
                .get(&McpScope::tenant("cap-tenant"), name)
                .await
                .expect("a masking row must not be refused for an unreadable credential")
                .expect("the row must still be present");
            assert_eq!(
                row.visibility, expected,
                "the row must come back with the visibility that saved it"
            );
            assert!(
                row.headers.is_empty(),
                "an unreadable credential must become an empty map, never a partial one: {:?}",
                row.headers
            );
        }

        assert_eq!(
            store
                .list_all()
                .await
                .expect("the unscoped read must not fail either")
                .len(),
            2,
            "both masking rows must hydrate, since dropping either is what loses a mask"
        );
    }

    /// A **non-masking** row whose headers cannot be decoded is still
    /// refused, and the refusal names the row — `tenant`, `workspace`,
    /// `name` — and nothing of the column itself.
    ///
    /// The counterpart to the case above, and the reason the rule is not
    /// simply "retain everything": a `Visible` row served with an empty
    /// header map would dial its upstream unauthenticated.
    #[tokio::test]
    async fn an_undecodable_headers_column_fails_naming_the_row_and_nothing_of_the_column() {
        const PAYLOAD: &str = UNDECODABLE_PAYLOAD;
        let store = store().await;
        insert_undecodable_row(&store, "unreadable-row", "visible").await;

        let rendered = store
            .get(&McpScope::tenant("cap-tenant"), "unreadable-row")
            .await
            .expect_err("an undecodable headers column must fail a scope-exact read")
            .to_string();

        assert!(
            rendered.contains("cap-tenant") && rendered.contains("unreadable-row"),
            "the failure must name the row an operator has to go and fix: {rendered}"
        );
        assert!(
            !rendered.contains(PAYLOAD),
            "the failure must not echo any part of the stored value: {rendered}"
        );
    }

    /// `to_text` clamps rather than emitting a year its own `parse_ts`
    /// cannot read back, so a far-future instant survives the round trip as
    /// the maximum representable one instead of becoming a poison row.
    #[test]
    fn to_text_clamps_a_year_past_the_representable_range() {
        let far_future = chrono::NaiveDate::from_ymd_opt(11533, 8, 12)
            .and_then(|d| d.and_hms_opt(20, 48, 44))
            .map(|dt| dt.and_utc())
            .expect("11533-08-12T20:48:44Z is a valid instant");

        let encoded = to_text(far_future);

        assert_eq!(
            encoded, "9999-12-31T23:59:59.999999999Z",
            "a year past 9999 must encode as the maximum representable instant, fixed-width \
             and with no sign prefix"
        );
        assert_eq!(
            parse_ts(&encoded).expect("the clamped encoding must parse back"),
            synapse_registration_store::max_representable_expiry(),
            "and must parse back to exactly that instant"
        );
    }
}
