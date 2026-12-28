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
/// ? ORDER BY name ASC LIMIT ?`) must use `idx_mcp_registrations_scope_name`
/// — not fall back to the primary key's own unique autoindex (which does
/// serve the equality-only `get` query, but not this range-and-order shape)
/// or a full table scan. Connects through `SqliteRegistrationStore::connect`
/// (so the migration actually runs), then opens a second raw connection to
/// the same file and asks SQLite's own query planner, via `EXPLAIN QUERY
/// PLAN`, which index it picked — mirroring
/// `sweep_state_query_plan_uses_the_state_task_id_index` in
/// `task_store_conformance.rs`.
#[tokio::test]
async fn list_for_scope_uses_the_scope_name_index() {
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
        detail.contains("idx_mcp_registrations_scope_name"),
        "list_for_scope's query must use idx_mcp_registrations_scope_name; got plan: {detail}"
    );
}
