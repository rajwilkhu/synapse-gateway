//! Proves the SQLite and Postgres `RegistrationStore` backends satisfy
//! every conformance case from `synapse_registration_store::conformance`,
//! the same suite `MemoryRegistrationStore` is proven against in that
//! crate's own tests.
//!
//! The Postgres case, like `tasks-postgres`'s own, is `#[ignore]`-gated
//! behind `SYNAPSE_TEST_POSTGRES_DSN` because CI has no Postgres service to
//! run it against — see `reset_postgres_schema`'s doc for why a fresh
//! schema is dropped and recreated on every run, and the task report for
//! whether this was exercised against a live database locally.
#![cfg(any(feature = "registrations-sqlite", feature = "registrations-postgres"))]

use std::sync::Arc;

use synapse_registration_store::conformance::run_conformance_suite;

// `multi_thread` with several worker threads is required, not cosmetic: the
// concurrent conformance case spawns real racers and relies on OS-thread
// parallelism (not just cooperative interleaving at await points) to
// exercise genuine contention against the store's locking — see
// `synapse_registration_store::conformance`'s module doc.
#[cfg(feature = "registrations-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sqlite_store_passes_conformance() {
    use synapse::registry::sqlite::SqliteRegistrationStore;

    let store = SqliteRegistrationStore::connect("sqlite::memory:")
        .await
        .unwrap();
    run_conformance_suite(Arc::new(store)).await;
}

/// Drops `mcp_registrations` so `PostgresRegistrationStore::connect`'s
/// `CREATE TABLE IF NOT EXISTS` starts from a clean schema.
/// `SYNAPSE_TEST_POSTGRES_DSN` points at a database that persists between
/// runs (unlike SQLite's tempfile or `:memory:` DSNs), and the conformance
/// suite's hardcoded scope/name pairs mean a second run against leftover
/// data would collide with the first (an `upsert` is idempotent, but
/// `list_for_scope`/pagination cases assert on an exact row count and
/// exact cursor positions) — see `task_store_conformance.rs`'s identical
/// `reset_postgres_schema` for the same reasoning on `tasks-postgres`.
#[cfg(feature = "registrations-postgres")]
async fn reset_postgres_schema(dsn: &str) {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(dsn)
        .await
        .expect("connect to SYNAPSE_TEST_POSTGRES_DSN to reset schema");
    sqlx::query("DROP TABLE IF EXISTS mcp_registrations")
        .execute(&pool)
        .await
        .expect("drop mcp_registrations before re-running conformance");
    pool.close().await;
}

/// Reaching this body at all means `--ignored` was passed deliberately, so
/// a missing `SYNAPSE_TEST_POSTGRES_DSN` is a misconfigured invocation, not
/// a reason to report a quiet (false) pass on the one backend with no
/// other verification — matching `tasks-postgres`'s own
/// `postgres_store_passes_conformance` in `task_store_conformance.rs`.
#[cfg(feature = "registrations-postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires SYNAPSE_TEST_POSTGRES_DSN"]
async fn postgres_store_passes_conformance() {
    use synapse::registry::postgres::PostgresRegistrationStore;

    let dsn = std::env::var("SYNAPSE_TEST_POSTGRES_DSN").unwrap_or_else(|_| {
        panic!(
            "postgres_store_passes_conformance requires SYNAPSE_TEST_POSTGRES_DSN to be set \
             (you asked for it explicitly via --ignored)"
        )
    });

    reset_postgres_schema(&dsn).await;

    let store = PostgresRegistrationStore::connect(&dsn).await.unwrap();
    run_conformance_suite(Arc::new(store)).await;
}

/// `list_for_scope`'s query (`WHERE tenant = ? AND workspace = ? AND name >
/// ? ORDER BY name ASC LIMIT ?`) must be served by an index range scan on
/// `(tenant, workspace, name)` with no separate sort pass for `ORDER BY
/// name` — not a full table scan. This schema has no secondary index (see
/// `migrations/0003_mcp_registrations.sql`'s comment and
/// `0002_a2a_tasks.sql:36-39`'s precedent for why one over the same columns
/// as the primary key would only double the write cost): the primary key's
/// own implicit unique index already serves this range-and-order shape, so
/// the assertion below names the shape the plan must have, not a specific
/// index — confirmed empirically with `sqlite3`/`EXPLAIN QUERY PLAN` before
/// writing this schema. Connects through `SqliteRegistrationStore::connect`
/// (so the migration actually runs), then opens a second raw connection to
/// the same file and asks SQLite's own query planner, via `EXPLAIN QUERY
/// PLAN`, what it picked — mirroring
/// `sweep_state_query_plan_uses_the_state_task_id_index` in
/// `task_store_conformance.rs`.
#[cfg(feature = "registrations-sqlite")]
#[tokio::test]
async fn list_for_scope_query_plan_is_an_index_search_not_a_scan() {
    use synapse::registry::sqlite::SqliteRegistrationStore;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp-registrations.db");
    let dsn = format!("sqlite://{}?mode=rwc", path.display());

    // Runs the migration this test is asking about.
    let _store = SqliteRegistrationStore::connect(&dsn).await.unwrap();

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect(&dsn)
        .await
        .expect("open a second raw connection to the same file");
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN SELECT * FROM mcp_registrations \
         WHERE tenant = ? AND workspace = ? AND name > ? ORDER BY name ASC LIMIT ?",
    )
    .bind("acme")
    .bind("")
    .bind("")
    .bind(100_i64)
    .fetch_all(&pool)
    .await
    .expect("EXPLAIN QUERY PLAN");
    let detail = plan
        .iter()
        .map(|(_, _, _, detail)| detail.as_str())
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        detail.contains("SEARCH mcp_registrations USING INDEX")
            && detail.contains("tenant=? AND workspace=? AND name>?"),
        "list_for_scope's query must be served by an index range scan constraining \
         tenant, workspace and name, not a table scan; got plan: {detail}"
    );
    assert!(
        !detail.to_uppercase().contains("TEMP B-TREE"),
        "ORDER BY name must be satisfied by the index's own order, not a separate sort \
         pass; got plan: {detail}"
    );
}
