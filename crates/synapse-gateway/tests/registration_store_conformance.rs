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

/// `PostgresRegistrationStore::connect` is idempotent across repeated calls —
/// the `0004` `ALTER TABLE` is skipped on a database that already has the
/// column rather than re-issued.
///
/// The SQLite half of this is
/// `mcp_registration_persistence::connect_is_idempotent_across_repeated_calls`,
/// and it cannot stand in for this one: the two backends' catalog queries
/// share no code, and this one is the harder of the pair to get right.
/// `information_schema.columns` filtered by `table_name` alone would answer
/// about a same-named table in *any* schema, so a cluster with a
/// `mcp_registrations` in some other schema would make the guard report
/// "present" and skip an `ALTER` the table this backend actually reads still
/// needs. `to_regclass` resolves through the same `search_path` that the
/// unqualified `CREATE TABLE` in `0003` used, which is why the guard uses it.
///
/// Multiple replicas against one database is the whole reason this backend
/// exists, so "the second process to start must not fail boot" is a
/// first-class requirement here rather than an edge case.
#[cfg(feature = "registrations-postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SYNAPSE_TEST_POSTGRES_DSN"]
async fn postgres_connect_is_idempotent_across_repeated_calls() {
    use synapse::registry::postgres::PostgresRegistrationStore;
    use synapse_registration_store::{
        McpScope, RegistrationSource, RegistrationStore, ScopedRegistration, Visibility,
    };

    let dsn = std::env::var("SYNAPSE_TEST_POSTGRES_DSN").unwrap_or_else(|_| {
        panic!(
            "postgres_connect_is_idempotent_across_repeated_calls requires \
             SYNAPSE_TEST_POSTGRES_DSN to be set (you asked for it explicitly via --ignored)"
        )
    });

    reset_postgres_schema(&dsn).await;

    let first = PostgresRegistrationStore::connect(&dsn)
        .await
        .expect("first connect creates the table and adds the column");
    first
        .upsert(&ScopedRegistration {
            scope: McpScope::tenant("idempotent-connect-tenant"),
            name: "crm".to_string(),
            url: "https://crm.internal/mcp".to_string(),
            policy: None,
            read_only: true,
            headers: std::collections::HashMap::new(),
            visibility: Visibility::Visible,
            source: RegistrationSource::Runtime,
            expires_at: None,
        })
        .await
        .expect("upsert through the first connection");

    // A second, independent connect against the same database — a second
    // replica starting, or this one restarting. Sequential, so this half
    // exercises only the catalog pre-check.
    let second = PostgresRegistrationStore::connect(&dsn)
        .await
        .expect("a second connect must skip the ALTER, not fail on a duplicate column");

    assert!(
        second
            .get(&McpScope::tenant("idempotent-connect-tenant"), "crm")
            .await
            .expect("get through the second connection")
            .expect("the row written by the first connection must be visible")
            .read_only,
        "the second connection must read the same flag the first one wrote"
    );
}

/// Two replicas booting **at the same time** against one database both
/// succeed.
///
/// This is the case the bare `ALTER` actually depends on, and the one the
/// sequential test above cannot reach: there, the first `connect` always
/// finds the column absent and the second always finds it present, so only
/// the catalog pre-check ever runs. Here both futures can observe the column
/// absent and both issue the `ALTER`; the loser gets a duplicate-column
/// error, and **the post-failure re-check is the only thing that turns that
/// into a successful boot**. Without it, whichever replica loses the race
/// dies on a table that is, in fact, correct.
///
/// `reset_postgres_schema` drops the table, so neither future starts from a
/// migrated state. The assertion is simply that both are `Ok`: a race this
/// test does not win still passes through the pre-check path and proves
/// nothing, but it can never *fail* unless the recovery is broken — so a
/// green run is weak evidence and a red run is conclusive, which is the
/// right asymmetry for a concurrency guard.
#[cfg(feature = "registrations-postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires SYNAPSE_TEST_POSTGRES_DSN"]
async fn two_concurrent_connects_both_succeed() {
    use synapse::registry::postgres::PostgresRegistrationStore;

    let dsn = std::env::var("SYNAPSE_TEST_POSTGRES_DSN").unwrap_or_else(|_| {
        panic!(
            "two_concurrent_connects_both_succeed requires SYNAPSE_TEST_POSTGRES_DSN to be set \
             (you asked for it explicitly via --ignored)"
        )
    });

    reset_postgres_schema(&dsn).await;

    let (a, b) = tokio::join!(
        PostgresRegistrationStore::connect(&dsn),
        PostgresRegistrationStore::connect(&dsn),
    );

    assert!(
        a.is_ok() && b.is_ok(),
        "both concurrent connects must succeed; the loser of the ALTER race must recover via the \
         post-failure catalog re-check rather than failing boot (a: {:?}, b: {:?})",
        a.err(),
        b.err(),
    );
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
