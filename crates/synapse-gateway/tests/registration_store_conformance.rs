//! Proves the SQLite `RegistrationStore` backend satisfies every
//! conformance case from `synapse_registration_store::conformance`, the
//! same suite `MemoryRegistrationStore` is proven against in that crate's
//! own tests.
#![cfg(feature = "registrations-sqlite")]

use std::sync::Arc;

use synapse_registration_store::conformance::run_conformance_suite;

// `multi_thread` with several worker threads is required, not cosmetic: the
// concurrent conformance case spawns real racers and relies on OS-thread
// parallelism (not just cooperative interleaving at await points) to
// exercise genuine contention against the store's locking — see
// `synapse_registration_store::conformance`'s module doc.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sqlite_store_passes_conformance() {
    use synapse::registry::sqlite::SqliteRegistrationStore;

    let store = SqliteRegistrationStore::connect("sqlite::memory:")
        .await
        .unwrap();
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
