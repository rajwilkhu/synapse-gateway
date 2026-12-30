//! What hydration does with a row one of whose columns this process cannot
//! decode — the consequence at-rest encryption introduced for `headers`,
//! and version skew introduces for `source` and `expires_at` — asserted
//! where it actually bites: `McpRegistry::hydrate` followed by a resolving
//! read.
//!
//! The rule under test (see `registry::decode_fallible_columns` and the
//! `registry::retain_if_masking` it is built from) is that such a row
//! **fails closed to masking**: a `Shadowed` tombstone or a `Disabled`
//! pause is hydrated anyway, with a masking-safe substitute for the column
//! that failed, because nothing in resolution reads a masking row past its
//! visibility and dropping the row would un-mask the scope onto its
//! parent's differently-credentialed registration; a `Visible` row is still
//! skipped, because serving it would dial its upstream unauthenticated, or
//! under a provenance or lease this build cannot read.
//!
//! The rule is per *column* only in its substitute, not in its decision, so
//! each column gets a case here: `headers` (the key-loss shape),
//! `source` (an older replica reading a newer build's enum value) and
//! `expires_at` (a timestamp written before `to_text` clamped the year).
//! Each masking case also asserts the substitute the store reads back, so
//! none of them can pass by the column having decoded after all.
//!
//! **The filename says `headers` and this binary covers three columns.**
//! `headers` was the column the rule was written for and the name predates
//! the generalisation; the file was not renamed because `axonal.toml`'s
//! targets are keyed on features rather than filenames, so a rename is
//! churn with no change in coverage. Read the name as the rule's origin,
//! not its scope.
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
    insert_row(
        dsn,
        tenant,
        name,
        visibility,
        &format!("v1:{UNDECODABLE_PAYLOAD}"),
        "runtime",
        None,
    )
    .await;
}

/// [`insert_undecodable_row`] with every fallible column as a parameter, so
/// a case can make exactly one of them unreadable and leave the rest valid.
///
/// Raw SQL for the same reason: `upsert` can only write values this build
/// can read back, so none of these shapes is reachable through the trait.
async fn insert_row(
    dsn: &str,
    tenant: &str,
    name: &str,
    visibility: &str,
    headers: &str,
    source: &str,
    expires_at: Option<&str>,
) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(dsn)
        .await
        .expect("open a raw connection to write an undecodable row");
    sqlx::query(
        "INSERT INTO mcp_registrations \
         (tenant, workspace, name, url, policy, headers, visibility, source, expires_at) \
         VALUES (?, '', ?, 'https://tenant-own.internal/mcp', NULL, ?, ?, ?, ?)",
    )
    .bind(tenant)
    .bind(name)
    .bind(headers)
    .bind(visibility)
    .bind(source)
    .bind(expires_at)
    .execute(&pool)
    .await
    .expect("insert a row with a column this process cannot decode");
    pool.close().await;
}

fn fleet_seed(name: &str) -> ScopedRegistration {
    ScopedRegistration {
        scope: McpScope::fleet(),
        name: name.to_string(),
        url: FLEET_URL.to_string(),
        policy: None,
        read_only: false,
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

/// A `source` value this build has never heard of — the version-skew shape:
/// an older replica reading a store a newer build writes, where
/// `RegistrationSource` has grown an `Imported` variant for a marketplace
/// cutover.
const UNKNOWN_SOURCE: &str = "imported";

/// An `expires_at` an older build wrote before `to_text` clamped the year:
/// `to_rfc3339_opts` emits a signed, variable-width year outside
/// `0000..=9999`, and `parse_ts` cannot read it back.
const UNPARSEABLE_EXPIRY: &str = "+262143-01-01T00:00:00.000000000Z";

/// **The mask survives a `source` this build cannot decode.** The third
/// column found with the same answer, and the one that used to be thrown
/// away by the struct literal's next field *after* the headers rule had
/// already retained the row.
///
/// Decodable headers here, deliberately: this isolates `source` as the only
/// failing column, so the case cannot pass through the headers rule.
#[tokio::test]
async fn a_tombstone_with_an_undecodable_source_still_masks_the_fleet_seed() {
    let dir = tempfile::tempdir().unwrap();
    let (store, dsn) = file_backed_store(&dir).await;
    store
        .upsert(&fleet_seed("github"))
        .await
        .expect("seed the operator's fleet registration");
    insert_row(
        &dsn,
        "masked-tenant",
        "github",
        "shadowed",
        "{}",
        UNKNOWN_SOURCE,
        None,
    )
    .await;

    let store: Arc<dyn RegistrationStore> = Arc::new(store);
    let probe = Arc::clone(&store);
    let registry = McpRegistry::with_store(store);
    let hydrated = registry.hydrate().await.expect("hydrate must succeed");

    let resolved =
        registry.resolve_scoped_at(&McpScope::tenant("masked-tenant"), "github", Utc::now());
    assert!(
        resolved.is_none(),
        "a tombstone whose source this build cannot read must still terminate the walk, not \
         fall through to the operator's fleet row; resolved to {:?}",
        resolved.map(|upstream| upstream.url)
    );
    assert_eq!(
        hydrated, 2,
        "both the fleet seed and the tombstone must hydrate; dropping the tombstone over an \
         unreadable source is exactly what loses the mask"
    );

    // Non-vacuous: the substitute proves the column really did fail to
    // decode. `Runtime` is the masking-safe choice — a declarative
    // reconcile prunes only rows it reads as `Declarative`.
    assert_eq!(
        probe
            .get(&McpScope::tenant("masked-tenant"), "github")
            .await
            .expect("a scope-exact read of a retained row succeeds")
            .expect("the row is present")
            .source,
        RegistrationSource::Runtime,
        "the unreadable source must come back as the masking-safe substitute, which is also \
         what proves this case is not passing by the column having decoded"
    );
}

/// The same for `expires_at`, closing the series: a `Disabled` pause whose
/// lease this build cannot parse keeps masking, with no lease.
///
/// The least likely of the three — `to_text`'s clamp means no in-tree writer
/// produces such a value — and closed anyway so that the rule is a property
/// of every fallible column rather than of the two that were reported.
#[tokio::test]
async fn a_paused_row_with_an_undecodable_expiry_still_masks_the_fleet_seed() {
    let dir = tempfile::tempdir().unwrap();
    let (store, dsn) = file_backed_store(&dir).await;
    store
        .upsert(&fleet_seed("erp"))
        .await
        .expect("seed the operator's fleet registration");
    insert_row(
        &dsn,
        "paused-tenant",
        "erp",
        "disabled",
        "{}",
        "runtime",
        Some(UNPARSEABLE_EXPIRY),
    )
    .await;

    let store: Arc<dyn RegistrationStore> = Arc::new(store);
    let probe = Arc::clone(&store);
    let registry = McpRegistry::with_store(store);
    let hydrated = registry.hydrate().await.expect("hydrate must succeed");

    let resolved =
        registry.resolve_scoped_at(&McpScope::tenant("paused-tenant"), "erp", Utc::now());
    assert!(
        resolved.is_none(),
        "a pause whose lease this build cannot read must not silently resolve at the \
         operator's fleet row; resolved to {:?}",
        resolved.map(|upstream| upstream.url)
    );
    assert_eq!(
        hydrated, 2,
        "the paused row must hydrate alongside the fleet seed"
    );
    assert_eq!(
        probe
            .get(&McpScope::tenant("paused-tenant"), "erp")
            .await
            .expect("a scope-exact read of a retained row succeeds")
            .expect("the row is present")
            .expires_at,
        None,
        "no lease is the masking-safe substitute: resolution stops at the mask before it \
         inspects expiry, and the sweep exempts it either way"
    );
}

/// The other half of the rule, for `source` as for `headers`: a **`Visible`**
/// row whose source this build cannot decode is still skipped.
///
/// Retention is for masks. A serving row whose provenance decides whether a
/// declarative reconcile owns it must not be hydrated under a guess, and
/// skipping it resolves that scope at its parent exactly as before.
#[tokio::test]
async fn a_visible_row_with_an_undecodable_source_is_still_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let (store, dsn) = file_backed_store(&dir).await;
    store
        .upsert(&fleet_seed("crm"))
        .await
        .expect("seed a decodable row so the read is not trivially empty");
    insert_row(
        &dsn,
        "visible-tenant",
        "crm",
        "visible",
        "{}",
        UNKNOWN_SOURCE,
        None,
    )
    .await;

    let registry = McpRegistry::with_store(Arc::new(store) as Arc<dyn RegistrationStore>);
    assert_eq!(
        registry
            .hydrate()
            .await
            .expect("one bad row must not fail the whole boot"),
        1,
        "only the decodable fleet seed may hydrate; the visible row with an unreadable source \
         is skipped"
    );
    assert_eq!(
        registry
            .resolve_scoped_at(&McpScope::tenant("visible-tenant"), "crm", Utc::now())
            .expect("resolution continues to the fleet row, as an absent tenant row implies")
            .url,
        FLEET_URL,
        "a skipped visible row leaves the scope resolving at its parent, as before"
    );
}
