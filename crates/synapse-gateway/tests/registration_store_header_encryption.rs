//! At-rest encryption of the `headers` column, proven end to end through
//! `SqliteRegistrationStore` with `SYNAPSE_REGISTRY_ENCRYPTION_KEY` actually
//! set in the process environment.
//!
//! **Why a separate test binary**, like `a2a_tasks_replica_identity.rs`'s:
//! this file mutates the process environment. `registry::headers_to_column`
//! reads the real `std::env::vars()` and caches the parse in a `OnceLock`,
//! so a sibling test that wrote a registration before the variable was set
//! would latch the *unkeyed* configuration for the whole binary and make
//! every test here pass or fail by scheduling order. One binary whose every
//! test wants the same key has no such race.
//!
//! **What this covers that the unit tests in `registry/mod.rs` cannot.**
//! Those exercise `headers_to_column_with`/`headers_from_column_with`
//! against explicitly-passed keys, which says nothing about whether the
//! backends call the seam at all, or whether the seam reads the variable it
//! documents. Here the key arrives the way a deployment's does, the write
//! goes through `RegistrationStore::upsert`, and the stored bytes are read
//! back with raw SQL over a second connection — so a backend that quietly
//! kept `serde_json::to_string` would fail.
#![cfg(feature = "registrations-sqlite")]

use std::collections::HashMap;
use std::sync::{Arc, Once};

use synapse::registry::sqlite::SqliteRegistrationStore;
use synapse_registration_store::conformance::run_conformance_suite;
use synapse_registration_store::{
    McpScope, RegistrationSource, RegistrationStore, ScopedRegistration, Visibility,
};

/// 32 bytes of `0x5a`, base64-encoded — the shape
/// `openssl rand -base64 32` produces. A fixed value, because nothing here
/// depends on it being secret; what matters is that it is the key the
/// process is configured with.
const TEST_KEY: &str = "WlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlo=";

/// The credential a tenant's own MCP server would be dialled with, and the
/// string the stored column must not contain.
const CREDENTIAL: &str = "Bearer tenant-owned-mcp-token";

/// Installs [`TEST_KEY`] into the process environment exactly once, and
/// orders every reader after that write.
///
/// `Once::call_once` is what makes the `set_var` sound here: each test calls
/// this as its first statement, and `call_once` blocks until initialisation
/// has completed, so no thread in this binary can read the variable — or
/// initialise `configured_header_key`'s `OnceLock` from it — concurrently
/// with the write.
fn with_encryption_key() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        // SAFETY: the only environment mutation in this binary, performed
        // under this `Once` before any test reads the variable; see the
        // module doc for why this file is its own binary.
        unsafe { std::env::set_var("SYNAPSE_REGISTRY_ENCRYPTION_KEY", TEST_KEY) };
    });
}

/// A file-backed store plus its DSN, so a second, raw connection can read
/// the same database and see what was actually written. `sqlite::memory:`
/// would not do: every connection to it is its own isolated database.
async fn file_backed_store(dir: &tempfile::TempDir) -> (SqliteRegistrationStore, String) {
    let dsn = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("mcp-registrations.db").display()
    );
    let store = SqliteRegistrationStore::connect(&dsn)
        .await
        .expect("connect the sqlite registration store");
    (store, dsn)
}

/// Reads one row's `headers` column as it sits on disk, over a connection
/// that knows nothing about this crate's encoding.
async fn stored_headers_column(dsn: &str, tenant: &str, name: &str) -> String {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(dsn)
        .await
        .expect("open a second raw connection to the same database file");
    let (column,): (String,) = sqlx::query_as(
        "SELECT headers FROM mcp_registrations WHERE tenant = ? AND workspace = '' AND name = ?",
    )
    .bind(tenant)
    .bind(name)
    .fetch_one(&pool)
    .await
    .expect("read the stored headers column back");
    pool.close().await;
    column
}

fn registration(
    scope: McpScope,
    name: &str,
    headers: HashMap<String, String>,
) -> ScopedRegistration {
    ScopedRegistration {
        scope,
        name: name.to_string(),
        url: "https://byo.internal/mcp".to_string(),
        policy: None,
        read_only: false,
        headers,
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: None,
    }
}

/// With the key configured, `upsert` writes a `v1:` column that holds
/// neither the header name nor the credential, and `get` still returns both.
#[tokio::test]
async fn a_configured_key_encrypts_the_stored_column_and_still_reads_it_back() {
    with_encryption_key();
    let dir = tempfile::tempdir().unwrap();
    let (store, dsn) = file_backed_store(&dir).await;
    let scope = McpScope::tenant("encrypting-tenant");
    let headers = HashMap::from([("authorization".to_string(), CREDENTIAL.to_string())]);

    store
        .upsert(&registration(scope.clone(), "byo-server", headers.clone()))
        .await
        .expect("upsert with a key configured");

    assert_eq!(
        store
            .get(&scope, "byo-server")
            .await
            .expect("get")
            .expect("the row must exist after upsert")
            .headers,
        headers,
        "the registration must read back with its credential intact"
    );

    let column = stored_headers_column(&dsn, "encrypting-tenant", "byo-server").await;
    assert!(
        column.starts_with("v1:"),
        "the stored column must carry the encrypted form marker: {column}"
    );
    ["authorization", CREDENTIAL, "Bearer"]
        .iter()
        .for_each(|secret| {
            assert!(
                !column.contains(secret),
                "the stored column must not contain {secret:?}"
            );
        });
}

/// A `Shadowed` tombstone and a `Disabled` pause both retain their headers
/// — which is exactly why this task exists — so both must be encrypted on
/// the way out and readable on the way back.
///
/// Not covered by the case above: that one writes a `Visible` row, and a
/// backend is free to treat the masking visibilities differently (an
/// earlier review found `deregister_scoped` copying credentials into
/// tombstones that nothing ever sweeps).
#[tokio::test]
async fn a_masking_row_keeps_its_credential_encrypted_too() {
    with_encryption_key();
    let dir = tempfile::tempdir().unwrap();
    let (store, dsn) = file_backed_store(&dir).await;
    let scope = McpScope::tenant("masking-tenant");

    for (name, visibility) in [
        ("tombstoned-server", Visibility::Shadowed),
        ("paused-server", Visibility::Disabled),
    ] {
        let headers = HashMap::from([("authorization".to_string(), CREDENTIAL.to_string())]);
        store
            .upsert(&ScopedRegistration {
                visibility: visibility.clone(),
                ..registration(scope.clone(), name, headers.clone())
            })
            .await
            .expect("upsert a masking row");

        let column = stored_headers_column(&dsn, "masking-tenant", name).await;
        assert!(
            column.starts_with("v1:") && !column.contains(CREDENTIAL),
            "a {visibility:?} row's retained credential must be encrypted too: {column}"
        );
        assert_eq!(
            store
                .get(&scope, name)
                .await
                .expect("get")
                .expect("the row must exist after upsert")
                .headers,
            headers,
            "a {visibility:?} row must still hand its credential back — a pause is resumable \
             and a tombstone is still read by hydration"
        );
    }
}

/// The backward-compatibility guarantee at the backend level: a row written
/// before encryption existed — a bare JSON object in the column — still
/// reads once a key is configured. This is what makes adopting the key a
/// configuration change with no migration.
///
/// Written with raw SQL because `upsert` under a configured key can no
/// longer produce this row, which is the whole point: the shape under test
/// belongs to an older build.
#[tokio::test]
async fn a_plaintext_row_written_before_encryption_still_reads_with_the_key_set() {
    with_encryption_key();
    let dir = tempfile::tempdir().unwrap();
    let (store, dsn) = file_backed_store(&dir).await;

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&dsn)
        .await
        .expect("open a second raw connection to write a legacy row");
    sqlx::query(
        "INSERT INTO mcp_registrations \
         (tenant, workspace, name, url, policy, headers, visibility, source, expires_at) \
         VALUES ('legacy-tenant', '', 'legacy-server', 'https://legacy.internal/mcp', NULL, ?, \
         'visible', 'runtime', NULL)",
    )
    .bind(format!(r#"{{"authorization":"{CREDENTIAL}"}}"#))
    .execute(&pool)
    .await
    .expect("insert a pre-encryption plaintext row");
    pool.close().await;

    assert_eq!(
        store
            .get(&McpScope::tenant("legacy-tenant"), "legacy-server")
            .await
            .expect("a plaintext row must keep reading with a key configured")
            .expect("the legacy row must be found")
            .headers
            .get("authorization")
            .map(String::as_str),
        Some(CREDENTIAL),
        "a row written before encryption must still hand its credential back"
    );

    assert_eq!(
        store
            .list_all()
            .await
            .expect("list_all must not fail over a plaintext row")
            .len(),
        1,
        "and must hydrate at boot rather than being skipped as undecodable"
    );
}

/// The contract itself, run against a backend configured for encryption:
/// every case in `synapse_registration_store::conformance` must hold
/// whichever form the `headers` column is stored in.
///
/// `multi_thread` with eight workers for the same reason
/// `registration_store_conformance.rs` needs it — the concurrent case
/// relies on real OS-thread parallelism, not cooperative interleaving.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sqlite_store_passes_conformance_with_headers_encrypted() {
    with_encryption_key();
    let store = SqliteRegistrationStore::connect("sqlite::memory:")
        .await
        .expect("connect an in-memory store");
    run_conformance_suite(Arc::new(store)).await;
}
