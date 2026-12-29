//! Task 7: proves `McpRegistry` is actually wired to a `RegistrationStore`,
//! not just capable of holding one in theory.
//!
//! Three things are pinned here that no earlier task's tests could pin,
//! because the seam between `synapse_mcp::registry::McpRegistry` (Task 3)
//! and `RegistrationStore` (Tasks 4-6) did not exist until now:
//!
//! - A registration made through one `McpRegistry` is still resolvable
//!   after that registry is dropped and a fresh one is built over the same
//!   durable backend and `hydrate`d — the restart half of this branch's
//!   central durability claim.
//! - A second `McpRegistry`, built over the same DSN, sees a registration
//!   the first one wrote, once it `hydrate`s — the "visible to every
//!   replica" half.
//! - A failing store write leaves memory exactly as it was: write-through,
//!   not write-behind (a ruling from an earlier task this branch must not
//!   regress).
//! - `hydrate` does not resurrect a row that was already past its expiry
//!   when it was persisted.
//! - `RegistrationStore::delete_expired` — previously uncalled by anything
//!   in this codebase — actually evicts a persisted, expired row.
//!
//! Uses the SQLite backend throughout (`registrations-sqlite`), reconnecting
//! to the same on-disk file via a fresh `SqliteRegistrationStore::connect`
//! call wherever the scenario calls for "a second replica" or "a restart",
//! rather than reusing one `Arc`, so a passing test actually proves
//! something survived in the backing file — not just that an `Arc` was
//! kept alive across a `McpRegistry` drop.
#![cfg(feature = "registrations-sqlite")]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;

use synapse::registry::sqlite::SqliteRegistrationStore;
use synapse_mcp::McpRegistry;
use synapse_registration_store::{
    McpScope, RegistrationSource, RegistrationStore, RegistrationStoreError, ScopedRegistration,
    Visibility,
};

/// A visible `ScopedRegistration` with representative non-default values,
/// so a round trip actually exercises more than just `url`.
fn sample(scope: McpScope, name: &str, url: &str) -> ScopedRegistration {
    let mut headers = HashMap::new();
    headers.insert("Authorization".to_string(), "Bearer sample".to_string());
    ScopedRegistration {
        scope,
        name: name.to_string(),
        url: url.to_string(),
        policy: Some("strict-tools".to_string()),
        headers,
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: None,
    }
}

/// A fresh, file-backed SQLite DSN — not `sqlite::memory:`, which is its
/// own isolated database per connection and so cannot prove anything
/// survives a reconnect.
fn file_dsn(dir: &tempfile::TempDir, name: &str) -> String {
    format!("sqlite://{}?mode=rwc", dir.path().join(name).display())
}

#[tokio::test]
async fn a_registration_survives_a_registry_rebuild_from_the_same_store() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "registry-a.db");
    let scope = McpScope::tenant("acme");

    {
        let store: Arc<dyn RegistrationStore> =
            Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
        let registry_a = McpRegistry::with_store(store);
        assert!(
            registry_a
                .register_scoped(sample(
                    scope.clone(),
                    "github",
                    "https://tenant.internal/mcp"
                ))
                .await
        );
        // `registry_a` (and the store handle it held) is dropped here.
    }

    // A fresh connection to the same on-disk file, standing in for the
    // process restarting.
    let store_b: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    let registry_b = McpRegistry::with_store(store_b);
    let hydrated = registry_b.hydrate().await.unwrap();
    assert_eq!(
        hydrated, 1,
        "exactly the one persisted row must be hydrated"
    );

    let resolved = registry_b
        .resolve_scoped_at(&scope, "github", Utc::now())
        .expect("the registration written by registry_a must survive the rebuild");
    assert_eq!(resolved.url, "https://tenant.internal/mcp");
}

#[tokio::test]
async fn a_second_registry_over_one_store_sees_the_first_registrys_writes_after_hydrate() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "fleet-visibility.db");

    // Replica 1: registers a fleet-scoped server through its own connection
    // to the shared DSN.
    let store_1: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    let replica_1 = McpRegistry::with_store(store_1);
    assert!(
        replica_1
            .register_scoped(sample(McpScope::fleet(), "erp", "https://erp.internal/mcp"))
            .await
    );

    // Replica 2: a second, independent `McpRegistry` over its own
    // connection to the *same* DSN — never told about replica 1 directly.
    let store_2: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    let replica_2 = McpRegistry::with_store(store_2);

    // Before hydrating, replica 2's in-memory map is empty.
    assert!(replica_2
        .resolve_scoped_at(&McpScope::fleet(), "erp", Utc::now())
        .is_none());

    let hydrated = replica_2.hydrate().await.unwrap();
    assert_eq!(hydrated, 1);

    let resolved = replica_2
        .resolve_scoped_at(&McpScope::fleet(), "erp", Utc::now())
        .expect("replica 2 must see replica 1's write once it hydrates from the shared store");
    assert_eq!(resolved.url, "https://erp.internal/mcp");
}

/// A `RegistrationStore` test double whose `upsert` fails exactly when
/// told to, and otherwise behaves like an empty store. Every other method
/// is unreachable from the path this test exercises (`register_scoped`
/// only calls `upsert`), so each is a minimal, honest stub rather than a
/// mock expectation.
struct ToggleFailureStore {
    fail: AtomicBool,
}

#[async_trait]
impl RegistrationStore for ToggleFailureStore {
    async fn upsert(&self, _reg: &ScopedRegistration) -> Result<(), RegistrationStoreError> {
        match self.fail.load(Ordering::SeqCst) {
            true => Err(RegistrationStoreError::Backend(
                "simulated store failure".to_string(),
            )),
            false => Ok(()),
        }
    }

    async fn get(
        &self,
        _scope: &McpScope,
        _name: &str,
    ) -> Result<Option<ScopedRegistration>, RegistrationStoreError> {
        Ok(None)
    }

    async fn list_for_scope(
        &self,
        _scope: &McpScope,
        _limit: usize,
        _after: Option<&str>,
    ) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
        Ok(Vec::new())
    }

    async fn delete(&self, _scope: &McpScope, _name: &str) -> Result<bool, RegistrationStoreError> {
        Ok(false)
    }

    async fn delete_expired(
        &self,
        _now: chrono::DateTime<Utc>,
    ) -> Result<u64, RegistrationStoreError> {
        Ok(0)
    }

    async fn list_all(&self) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn a_store_write_failure_leaves_memory_unchanged() {
    let store = Arc::new(ToggleFailureStore {
        fail: AtomicBool::new(false),
    });
    let registry = McpRegistry::with_store(Arc::clone(&store) as Arc<dyn RegistrationStore>);
    let scope = McpScope::tenant("acme");

    assert!(
        registry
            .register_scoped(sample(scope.clone(), "github", "https://good.internal/mcp"))
            .await
    );
    let before = registry
        .resolve_scoped_at(&scope, "github", Utc::now())
        .expect("the first, successful registration must be resolvable");
    assert_eq!(before.url, "https://good.internal/mcp");

    store.fail.store(true, Ordering::SeqCst);
    let accepted = registry
        .register_scoped(sample(
            scope.clone(),
            "github",
            "https://attempted-update.internal/mcp",
        ))
        .await;
    assert!(
        !accepted,
        "register_scoped must return false when the store write fails"
    );

    let after = registry
        .resolve_scoped_at(&scope, "github", Utc::now())
        .expect("the pre-existing registration must still be present");
    assert_eq!(
        after.url, "https://good.internal/mcp",
        "a failed store write must leave memory exactly as it was — write-through, not \
         write-behind"
    );
}

#[tokio::test]
async fn hydrate_drops_rows_already_past_their_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "expired-hydrate.db");
    let scope = McpScope::tenant("acme");

    // Persist directly through the store — bypassing the registry
    // entirely — a row whose `expires_at` is already in the past, the way
    // a row written before a long process pause (or a slow-starting
    // replica) might look by the time anything hydrates it.
    let seed_store = SqliteRegistrationStore::connect(&dsn).await.unwrap();
    let mut expired = sample(scope.clone(), "github", "https://tenant.internal/mcp");
    expired.expires_at = Some(Utc::now() - chrono::Duration::seconds(10));
    seed_store.upsert(&expired).await.unwrap();

    let store: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    let registry = McpRegistry::with_store(store);
    let hydrated = registry.hydrate().await.unwrap();
    assert_eq!(
        hydrated, 0,
        "a row already past its expiry must not be counted as hydrated"
    );

    assert!(
        registry
            .resolve_scoped_at(&scope, "github", Utc::now())
            .is_none(),
        "hydrate must not resurrect a row that was already expired when it was persisted"
    );
}

#[tokio::test]
async fn delete_expired_evicts_persisted_rows_past_their_ttl() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "delete-expired.db");
    let scope = McpScope::tenant("acme");
    let now = Utc::now();

    let store = SqliteRegistrationStore::connect(&dsn).await.unwrap();

    let mut expired = sample(scope.clone(), "github", "https://expired.internal/mcp");
    expired.expires_at = Some(now - chrono::Duration::seconds(10));
    store.upsert(&expired).await.unwrap();

    let mut live = sample(scope.clone(), "jira", "https://live.internal/mcp");
    live.expires_at = Some(now + chrono::Duration::seconds(3600));
    store.upsert(&live).await.unwrap();

    let removed = store.delete_expired(now).await.unwrap();
    assert_eq!(
        removed, 1,
        "delete_expired must evict exactly the one row past its ttl"
    );

    assert!(store.get(&scope, "github").await.unwrap().is_none());
    assert!(
        store.get(&scope, "jira").await.unwrap().is_some(),
        "a row not yet expired must survive delete_expired"
    );
}

/// The CRITICAL fix, proven across the actual restart boundary this task
/// exists to close. Before the fix, `deregister_scoped` copied the
/// replaced entry's `expires_at` onto the tombstone it persisted; neither
/// `delete_expired`'s SQL nor `hydrate`'s own expiry filter special-cased
/// `Visibility::Shadowed`, so a TTL'd registration's tombstone would be
/// swept or skipped once that TTL elapsed, and a restart (or a later
/// hydrate) would then see no row at all and fall through to the fleet's
/// differently-credentialed registration of the same name — silently
/// undoing the isolation `deregister_scoped` exists to guarantee.
#[tokio::test]
async fn a_deregistered_tenant_tombstone_survives_a_restart_and_still_blocks_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "tombstone-restart.db");
    let tenant = McpScope::tenant("acme");

    {
        let store: Arc<dyn RegistrationStore> =
            Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
        let registry_a = McpRegistry::with_store(store);

        // A fleet seed the tenant must never fall through to once its own
        // registration is deregistered.
        registry_a
            .register(
                "github".to_string(),
                "https://fleet.internal/mcp".to_string(),
                None,
            )
            .await;

        // The tenant's own registration, itself TTL'd — the shape that
        // triggered the bug: a real `expires_at` on the row being
        // tombstoned.
        assert!(
            registry_a
                .register_scoped(ScopedRegistration {
                    scope: tenant.clone(),
                    name: "github".to_string(),
                    url: "https://tenant.internal/mcp".to_string(),
                    policy: None,
                    headers: HashMap::new(),
                    visibility: Visibility::Visible,
                    source: RegistrationSource::Runtime,
                    expires_at: Some(Utc::now() + chrono::Duration::seconds(3600)),
                })
                .await
        );

        registry_a.deregister_scoped(&tenant, "github").await;

        // Sanity, pre-restart: the tombstone already blocks resolution.
        assert!(registry_a
            .resolve_scoped_at(&tenant, "github", Utc::now())
            .is_none());

        // Simulate an expiry sweep running a long time later, still before
        // the restart — proving the belt-and-braces `delete_expired`
        // exclusion holds too, not just the primary `expires_at: None` fix.
        let far_future = Utc::now() + chrono::Duration::days(365);
        let sweep_store: Arc<dyn RegistrationStore> =
            Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
        sweep_store.delete_expired(far_future).await.unwrap();

        // `registry_a` is dropped here.
    }

    // The restart: a fresh registry over a fresh connection to the same
    // on-disk file, hydrated from scratch.
    let store_b: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    let registry_b = McpRegistry::with_store(store_b);
    registry_b.hydrate().await.unwrap();

    assert!(
        registry_b
            .resolve_scoped_at(&tenant, "github", Utc::now())
            .is_none(),
        "after a restart, the tenant's tombstone must still block resolution — it must not \
         fall through to the fleet's differently-credentialed registration of the same name"
    );
}

/// The same restart boundary for `Visibility::Disabled`, which needs it more
/// than the tombstone does.
///
/// A tombstone is *created* with `expires_at: None` by `deregister_scoped`,
/// so the sweep and `hydrate`'s expiry filter are only ever a second line of
/// defence for it. The tenant-facing pause route now clears `expires_at`
/// too, so a disabled row with an elapsed TTL is no longer what a fresh
/// pause writes — but it is still what an **older build** persisted and what
/// any direct `register_scoped`/`upsert` caller can persist today, and for
/// such a row the exemptions in `delete_expired` and `hydrate` are the
/// *only* thing standing between it and a parent scope's
/// differently-credentialed row of the same name. The sequence below is the
/// one that would expose it, and it seeds the row the way those writers do:
/// a TTL'd disabled tenant row, a sweep long after that TTL, a restart, a
/// hydrate.
#[tokio::test]
async fn a_disabled_registration_survives_a_restart_and_still_blocks_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "disabled-restart.db");
    let tenant = McpScope::tenant("acme");

    {
        let store: Arc<dyn RegistrationStore> =
            Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
        let registry_a = McpRegistry::with_store(store);

        registry_a
            .register(
                "github".to_string(),
                "https://fleet.internal/mcp".to_string(),
                None,
            )
            .await;

        // The tenant's own row, paused, carrying the expiry it was registered
        // with — exactly what a disable of a TTL'd registration produces.
        assert!(
            registry_a
                .register_scoped(ScopedRegistration {
                    scope: tenant.clone(),
                    name: "github".to_string(),
                    url: "https://tenant.internal/mcp".to_string(),
                    policy: None,
                    headers: HashMap::from([(
                        "Authorization".to_string(),
                        "Bearer tenant-key".to_string(),
                    )]),
                    visibility: Visibility::Disabled,
                    source: RegistrationSource::Runtime,
                    // Already elapsed, not merely TTL'd. A *future* expiry
                    // exercises the SQL sweep's exemption (the sweep below
                    // runs at `now + 365d`) but leaves `hydrate`'s own filter
                    // untested: `hydrate` samples `Utc::now()`, at which a
                    // future expiry is not past, so its exemption disjunct
                    // never carries the assertion. A past instant satisfies
                    // both guards from one row — it is still
                    // `<= far_future` for the sweep, and already expired for
                    // `hydrate`.
                    expires_at: Some(Utc::now() - chrono::Duration::seconds(10)),
                })
                .await
        );

        assert!(registry_a
            .resolve_scoped_at(&tenant, "github", Utc::now())
            .is_none());

        // An expiry sweep running long after that TTL would have elapsed.
        let far_future = Utc::now() + chrono::Duration::days(365);
        let sweep_store: Arc<dyn RegistrationStore> =
            Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
        sweep_store.delete_expired(far_future).await.unwrap();
    }

    let store_b: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    let registry_b = McpRegistry::with_store(Arc::clone(&store_b));
    registry_b.hydrate().await.unwrap();

    assert!(
        registry_b
            .resolve_scoped_at(&tenant, "github", Utc::now())
            .is_none(),
        "after a sweep and a restart, the tenant's disabled row must still block resolution — \
         it must not fall through to the fleet's differently-credentialed registration"
    );

    // And the credential is still there to re-enable with: the whole reason
    // this state exists rather than reusing a tombstone.
    let row = store_b
        .get(&tenant, "github")
        .await
        .unwrap()
        .expect("the disabled row must still be in the store after the sweep");
    assert_eq!(row.visibility, Visibility::Disabled);
    assert_eq!(
        row.headers.get("Authorization").map(String::as_str),
        Some("Bearer tenant-key"),
        "a disabled row keeps its credential across the sweep and the restart"
    );
}

/// IMPORTANT 5: `deregister_scoped`'s own headline claim — a tombstone is
/// `upsert`ed into the store, never `delete`d.
#[tokio::test]
async fn deregister_scoped_upserts_a_tombstone_rather_than_deleting_the_row() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "tombstone-upsert.db");
    let scope = McpScope::tenant("acme");

    let store: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    let registry = McpRegistry::with_store(Arc::clone(&store));

    assert!(
        registry
            .register_scoped(sample(
                scope.clone(),
                "github",
                "https://tenant.internal/mcp"
            ))
            .await
    );
    registry.deregister_scoped(&scope, "github").await;

    let row = store
        .get(&scope, "github")
        .await
        .unwrap()
        .expect("the row must still exist in the store — deregister must upsert, not delete");
    assert_eq!(
        row.visibility,
        Visibility::Shadowed,
        "the surviving row must be a tombstone"
    );
    assert_eq!(
        row.expires_at, None,
        "the persisted tombstone's expires_at must always be None"
    );
}

/// IMPORTANT 5: the other half of write-through for `deregister_scoped` —
/// a failing store write must leave memory exactly as it was (the
/// registration must still resolve), mirroring
/// `a_store_write_failure_leaves_memory_unchanged`'s coverage of
/// `register_scoped`.
#[tokio::test]
async fn a_failed_tombstone_write_leaves_memory_unchanged() {
    let store = Arc::new(ToggleFailureStore {
        fail: AtomicBool::new(false),
    });
    let registry = McpRegistry::with_store(Arc::clone(&store) as Arc<dyn RegistrationStore>);
    let scope = McpScope::tenant("acme");

    assert!(
        registry
            .register_scoped(sample(
                scope.clone(),
                "github",
                "https://tenant.internal/mcp"
            ))
            .await
    );

    store.fail.store(true, Ordering::SeqCst);
    registry.deregister_scoped(&scope, "github").await;

    let resolved = registry
        .resolve_scoped_at(&scope, "github", Utc::now())
        .expect("a failed tombstone write must leave the pre-existing registration resolvable");
    assert_eq!(resolved.url, "https://tenant.internal/mcp");
}

/// A `visibility` value this build cannot parse must be **retained and
/// treated as masking**, never skipped.
///
/// This is the version-skew case, and the direction is the whole point. A
/// replica running an older build reads a store a newer one writes: it hits
/// a `visibility` string it does not know, and `skip_undecodable_row`'s
/// general leniency — right for a bad timestamp or malformed header JSON,
/// where dropping the row is conservative — is *inverted* here, because
/// dropping the row removes a **mask**. Resolution then falls through to
/// the operator's fleet row and the tenant is dialled at the operator's
/// upstream with the operator's credentials, while believing its server is
/// off. Silent, and not a bug in the resolver.
///
/// `'something-from-the-future'` stands in for whatever the next
/// visibility is called: nothing in this tree writes it, which is exactly
/// what makes it the right fixture. The row is written through the store's
/// own `upsert` first and then rewritten in place with raw SQL, because
/// there is deliberately no API that can persist an unknown visibility.
#[tokio::test]
async fn a_row_whose_visibility_does_not_parse_still_masks_its_parent_scope() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "unknown-visibility.db");
    let tenant = McpScope::tenant("acme");

    {
        let store: Arc<dyn RegistrationStore> =
            Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
        // The operator's fleet seed, inherited by every tenant.
        store
            .upsert(&sample(
                McpScope::fleet(),
                "github",
                "https://fleet.internal/mcp",
            ))
            .await
            .unwrap();
        // The tenant's own row, paused — the mask.
        store
            .upsert(&ScopedRegistration {
                visibility: Visibility::Disabled,
                ..sample(tenant.clone(), "github", "https://tenant.internal/mcp")
            })
            .await
            .unwrap();
    }

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&dsn)
        .await
        .unwrap();
    let rewritten = sqlx::query(
        "UPDATE mcp_registrations SET visibility = 'something-from-the-future' \
         WHERE tenant = 'acme' AND name = 'github'",
    )
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(
        rewritten, 1,
        "exactly the tenant's row must carry the unknown visibility"
    );
    pool.close().await;

    let store: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    let registry = McpRegistry::with_store(Arc::clone(&store));
    let hydrated = registry.hydrate().await.unwrap();

    // Asserted before the row count, and mapped to `url` rather than
    // `is_none()`, so that a regression names the upstream that leaked
    // instead of only reporting that a row went missing.
    assert_eq!(
        registry
            .resolve_scoped_at(&tenant, "github", Utc::now())
            .map(|upstream| upstream.url),
        None,
        "a row whose visibility this build cannot parse must keep masking its parent scope — \
         skipping it resolves the tenant at the operator's fleet upstream, with the \
         operator's credentials, while the tenant believes its server is off"
    );
    assert_eq!(
        hydrated, 2,
        "and the row must have been retained by hydration, not dropped: a dropped row is a \
         dropped mask"
    );

    // A control, so the assertion above is about the unknown visibility and
    // not about the fleet row being unreachable in general.
    assert_eq!(
        registry
            .resolve_scoped_at(&McpScope::tenant("other"), "github", Utc::now())
            .map(|upstream| upstream.url),
        Some("https://fleet.internal/mcp".to_string()),
        "a tenant with no row of its own still inherits the fleet seed"
    );
}

/// The other half of the fail-closed guarantee, on the other column that
/// can drop a mask: a row whose `visibility` this build cannot parse must
/// **survive the expiry sweep**, however stale its `expires_at`.
///
/// `visibility_from_str` retains such a row at *read* time, but the sweep
/// is SQL and cannot call it. While that predicate was a deny-list
/// (`visibility NOT IN ('shadowed','disabled')`) an unknown value was not
/// among the values excluded, so the sweep deleted it — the same un-masking
/// the decode guard exists to prevent, reached through `delete_expired`
/// instead of through hydration, and reachable for any masking row that
/// carries a lease at all — one an older build paused, or any direct
/// `upsert` caller wrote, since the route that pauses a row clears its
/// `expires_at` but the store accepts whatever it is handed. An allow-list
/// of *sweepable* states (`visibility IN ('visible')`) is what makes the
/// unknown case fall on the safe side: it is not among the values
/// permitted, so it stays.
#[tokio::test]
async fn a_row_whose_visibility_does_not_parse_survives_the_expiry_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "unknown-visibility-sweep.db");
    let tenant = McpScope::tenant("acme");

    {
        let store: Arc<dyn RegistrationStore> =
            Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
        store
            .upsert(&sample(
                McpScope::fleet(),
                "github",
                "https://fleet.internal/mcp",
            ))
            .await
            .unwrap();
        // Paused with the lease the live registration carried — written
        // straight through `upsert`, the way an older build's pause route
        // did and any direct caller still can, since the store takes a
        // `ScopedRegistration` verbatim.
        store
            .upsert(&ScopedRegistration {
                visibility: Visibility::Disabled,
                expires_at: Some(Utc::now() - chrono::Duration::seconds(10)),
                ..sample(tenant.clone(), "github", "https://tenant.internal/mcp")
            })
            .await
            .unwrap();
    }

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&dsn)
        .await
        .unwrap();
    let rewritten = sqlx::query(
        "UPDATE mcp_registrations SET visibility = 'something-from-the-future' \
         WHERE tenant = 'acme' AND name = 'github'",
    )
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(rewritten, 1);
    pool.close().await;

    let store: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    store
        .delete_expired(Utc::now() + chrono::Duration::days(365))
        .await
        .unwrap();

    let registry = McpRegistry::with_store(Arc::clone(&store));
    registry.hydrate().await.unwrap();
    assert_eq!(
        registry
            .resolve_scoped_at(&tenant, "github", Utc::now())
            .map(|upstream| upstream.url),
        None,
        "the sweep must not delete a row whose visibility it cannot interpret — deleting it \
         un-masks the parent scope and resolves the tenant at the operator's fleet upstream"
    );
    assert!(
        store.get(&tenant, "github").await.unwrap().is_some(),
        "and the row itself must still be in the store, credential and all"
    );
}
