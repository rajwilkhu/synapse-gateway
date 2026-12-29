//! What hydration does with a row whose `headers` column this process
//! cannot decode — the consequence at-rest encryption introduces, asserted
//! where it actually bites: `McpRegistry::hydrate` followed by a resolving
//! read.
//!
//! The rule under test (see `registry::headers_from_column_or_mask`) is that
//! such a row **fails closed to masking**: a `Shadowed` tombstone or a
//! `Disabled` pause is hydrated anyway, with an empty header map, because
//! nothing in resolution reads a masking row's headers and dropping the row
//! would un-mask the scope onto its parent's differently-credentialed
//! registration; a `Visible` row is still skipped, because serving it with
//! no credential would dial its upstream unauthenticated.
//!
//! **No environment is mutated here, deliberately.** A `v1:` column with
//! `SYNAPSE_REGISTRY_ENCRYPTION_KEY` unset is exactly the state key loss or
//! rotation produces, and it is the state this binary wants, so the
//! unconfigured default is what these tests run under — unlike
//! `registration_store_header_encryption.rs`, which has to set the key and
//! therefore has to be its own binary for that reason instead.
//!
//! Gated on `server` as well as `registrations-sqlite`, since `synapse_mcp`
//! is an optional dependency that only `server` pulls in.
#![cfg(all(feature = "server", feature = "registrations-sqlite"))]

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;

use synapse::registry::sqlite::SqliteRegistrationStore;
use synapse_mcp::McpRegistry;
use synapse_registration_store::{
    McpScope, RegistrationSource, RegistrationStore, ScopedRegistration, Visibility,
};

/// The operator's own fleet-wide registration, which a tenant's tombstone
/// exists to keep that tenant away from. Its URL is the string that must
/// never surface for the masked tenant.
const FLEET_URL: &str = "https://operator-fleet.internal/mcp";

/// base64("ABCDEFGHIJKLMNOPQRSTUVWXYZ") — valid base64 that is not a
/// ciphertext any key produces, so the `v1:` column built from it is
/// undecodable whether or not a key is configured.
const UNDECODABLE_PAYLOAD: &str = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=";

/// A store over a fresh temp file, plus its DSN so raw SQL can reach the
/// same database. File-backed, not `sqlite::memory:`, because a second
/// connection to an in-memory DSN is a different database.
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

/// Writes a row whose `headers` column cannot be decoded, at
/// `tenant`/`name` with `visibility`.
///
/// Raw SQL on purpose: `upsert` can only write a form this same process can
/// read back, so the shape under test — a row written under a key this
/// process does not have — is not reachable through the trait.
async fn insert_undecodable_row(dsn: &str, tenant: &str, name: &str, visibility: &str) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(dsn)
        .await
        .expect("open a raw connection to write an undecodable row");
    sqlx::query(
        "INSERT INTO mcp_registrations \
         (tenant, workspace, name, url, policy, headers, visibility, source, expires_at) \
         VALUES (?, '', ?, 'https://tenant-own.internal/mcp', NULL, ?, ?, 'runtime', NULL)",
    )
    .bind(tenant)
    .bind(name)
    .bind(format!("v1:{UNDECODABLE_PAYLOAD}"))
    .bind(visibility)
    .execute(&pool)
    .await
    .expect("insert a row whose headers column this process cannot decode");
    pool.close().await;
}

fn fleet_seed(name: &str) -> ScopedRegistration {
    ScopedRegistration {
        scope: McpScope::fleet(),
        name: name.to_string(),
        url: FLEET_URL.to_string(),
        policy: None,
        headers: HashMap::from([(
            "authorization".to_string(),
            "Bearer operator-credential".to_string(),
        )]),
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: None,
    }
}

/// **The mask survives an unreadable credential.** A tenant tombstone whose
/// headers cannot be decoded still masks the operator's fleet seed after a
/// fresh replica hydrates.
///
/// This is the case the whole rule exists for. Were the row refused instead,
/// `skip_undecodable_row` would drop it from hydration, the walk would
/// continue past the tenant level, and the tenant would be dialled at
/// `FLEET_URL` with the operator's credential while believing it had
/// deregistered that server.
#[tokio::test]
async fn a_tombstone_with_undecodable_headers_still_masks_the_fleet_seed() {
    let dir = tempfile::tempdir().unwrap();
    let (store, dsn) = file_backed_store(&dir).await;
    store
        .upsert(&fleet_seed("github"))
        .await
        .expect("seed the operator's fleet registration");
    insert_undecodable_row(&dsn, "masked-tenant", "github", "shadowed").await;

    let registry = McpRegistry::with_store(Arc::new(store) as Arc<dyn RegistrationStore>);
    let hydrated = registry.hydrate().await.expect("hydrate must succeed");

    // The resolving read is asserted *before* the row count, so that a
    // regression reports the thing that actually matters — the operator's
    // URL surfacing for a tenant that deregistered the server — rather than
    // a count that is only a proxy for it.
    let resolved =
        registry.resolve_scoped_at(&McpScope::tenant("masked-tenant"), "github", Utc::now());
    assert!(
        resolved.is_none(),
        "the tenant's tombstone must still terminate the walk, not fall through to the \
         operator's fleet row; resolved to {:?}",
        resolved.map(|upstream| upstream.url)
    );
    assert_eq!(
        hydrated, 2,
        "both the fleet seed and the undecodable tombstone must hydrate; dropping the \
         tombstone is exactly what loses the mask"
    );

    // And the mask is scoped: the fleet level itself is untouched, so this
    // test cannot pass by the seed simply having failed to hydrate.
    assert_eq!(
        registry
            .resolve_scoped_at(&McpScope::fleet(), "github", Utc::now())
            .expect("the fleet seed itself must still resolve")
            .url,
        FLEET_URL,
        "only the masked tenant resolves to nothing; the fleet row is unaffected"
    );
}

/// A `Disabled` pause with undecodable headers masks exactly as a tombstone
/// does — both visibilities retain headers, so both can reach this state,
/// and `masks_parent_scope()` is what decides for either.
#[tokio::test]
async fn a_paused_row_with_undecodable_headers_still_masks_the_fleet_seed() {
    let dir = tempfile::tempdir().unwrap();
    let (store, dsn) = file_backed_store(&dir).await;
    store
        .upsert(&fleet_seed("erp"))
        .await
        .expect("seed the operator's fleet registration");
    insert_undecodable_row(&dsn, "paused-tenant", "erp", "disabled").await;

    let registry = McpRegistry::with_store(Arc::new(store) as Arc<dyn RegistrationStore>);
    let hydrated = registry.hydrate().await.expect("hydrate must succeed");

    // Resolution first, row count second — see the tombstone case above.
    let resolved =
        registry.resolve_scoped_at(&McpScope::tenant("paused-tenant"), "erp", Utc::now());
    assert!(
        resolved.is_none(),
        "a pause the tenant was told is off must not silently resolve at the operator's \
         fleet row; resolved to {:?}",
        resolved.map(|upstream| upstream.url)
    );
    assert_eq!(
        hydrated, 2,
        "the paused row must hydrate alongside the fleet seed"
    );
}

/// The other half of the rule: a **`Visible`** row with undecodable headers
/// is still skipped, not hydrated with an empty credential.
///
/// Masking fails closed because the mask is the protection; a visible row
/// fails closed the other way, because its headers are dialled. Hydrating it
/// with no credential would send the tenant's own upstream an
/// unauthenticated request — one deliberate action removed from a
/// credential-less dial is not an improvement on an unavailable server.
#[tokio::test]
async fn a_visible_row_with_undecodable_headers_is_skipped_not_served_uncredentialed() {
    let dir = tempfile::tempdir().unwrap();
    let (store, dsn) = file_backed_store(&dir).await;
    store
        .upsert(&fleet_seed("crm"))
        .await
        .expect("seed a decodable row so the read is not trivially empty");
    insert_undecodable_row(&dsn, "visible-tenant", "crm", "visible").await;

    let registry = McpRegistry::with_store(Arc::new(store) as Arc<dyn RegistrationStore>);
    assert_eq!(
        registry
            .hydrate()
            .await
            .expect("one bad row must not fail the whole boot"),
        1,
        "only the decodable fleet seed may hydrate; the visible undecodable row is skipped"
    );

    // Skipped, so the tenant level holds nothing and the walk continues —
    // which for a *visible* row is the correct outcome and not a lost mask:
    // the row never masked anything.
    assert_eq!(
        registry
            .resolve_scoped_at(&McpScope::tenant("visible-tenant"), "crm", Utc::now())
            .expect("resolution continues to the fleet row, as an absent tenant row implies")
            .url,
        FLEET_URL,
        "a skipped visible row leaves the scope resolving at its parent, as before encryption"
    );
}
