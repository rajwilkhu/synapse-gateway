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
        // Non-default, like `policy` and `headers` above and for the reason
        // this helper's doc gives: `false` is this field's default, so a
        // hydrate that dropped it would still read back `false` and every
        // assertion made against a row built here would hold anyway.
        read_only: true,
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
    assert!(
        resolved.read_only,
        "read_only must survive the restart too — `sample` sets it `true`, so a hydrate that \
         dropped the column would resolve a server the tenant never registered"
    );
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
    assert!(
        resolved.read_only,
        "read_only must reach the second replica as well: this is the cross-replica half of \
         the durability claim, and the flag is part of what crosses"
    );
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
                    read_only: false,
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
                    read_only: false,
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

/// Task 5, the headline claim: a registration made on one replica becomes
/// visible to another **without restarting it**.
///
/// The `hydrate` test above proves the same store reaches a second replica
/// at *boot*; this one proves a running replica converges on its own. The
/// pre-resync assertion is the control that makes the post-resync one mean
/// something: without it, a registry that happened to share memory with
/// the writer would pass just as well.
#[tokio::test]
async fn a_resync_makes_another_replicas_registration_visible() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "resync-visibility.db");

    let store_1: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    let replica_1 = McpRegistry::with_store(store_1);

    // Replica 2 boots first, over the same DSN, and hydrates an empty store.
    let store_2: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    let replica_2 = McpRegistry::with_store(store_2);
    assert_eq!(
        replica_2.hydrate().await.unwrap(),
        0,
        "replica 2 boots before anything is registered"
    );

    assert!(
        replica_1
            .register_scoped(sample(McpScope::fleet(), "erp", "https://erp.internal/mcp"))
            .await
    );
    assert_eq!(
        replica_2
            .resolve_scoped_at(&McpScope::fleet(), "erp", Utc::now())
            .map(|upstream| upstream.url),
        None,
        "control: replica 2 cannot see the write before it re-reads the store"
    );

    assert_eq!(
        replica_2.resync().await.unwrap(),
        1,
        "the one row replica 1 wrote must be applied"
    );
    assert_eq!(
        replica_2
            .resolve_scoped_at(&McpScope::fleet(), "erp", Utc::now())
            .map(|upstream| upstream.url),
        Some("https://erp.internal/mcp".to_string()),
        "a re-sync must make another replica's registration resolvable without a restart"
    );
}

/// A `RegistrationStore` test layer that holds open the race a re-sync has
/// to survive: `list_all` snapshots the table, announces that it has done
/// so, and only then waits to be released — so the test can perform a local
/// write *after* the snapshot was taken and before `resync` applies it.
///
/// Not a mock: `upsert` really stores, and `get`/`list_for_scope`/`list_all`
/// really read back what was stored. The two semaphores are a rendezvous,
/// not an expectation — `sleep`-based interleaving would be both slower and
/// flaky, and the window under test is precisely the one a real store's
/// latency opens.
struct SnapshotRaceStore {
    rows: std::sync::Mutex<Vec<ScopedRegistration>>,
    /// Gains a permit once `list_all` has taken its snapshot.
    snapshotted: tokio::sync::Semaphore,
    /// `list_all` waits here for a permit before returning that snapshot.
    release: tokio::sync::Semaphore,
}

impl SnapshotRaceStore {
    fn seeded(rows: Vec<ScopedRegistration>) -> Self {
        Self {
            rows: std::sync::Mutex::new(rows),
            snapshotted: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        }
    }
}

#[async_trait]
impl RegistrationStore for SnapshotRaceStore {
    async fn upsert(&self, reg: &ScopedRegistration) -> Result<(), RegistrationStoreError> {
        let mut rows = self.rows.lock().unwrap();
        rows.retain(|row| !(row.scope == reg.scope && row.name == reg.name));
        rows.push(reg.clone());
        Ok(())
    }

    async fn get(
        &self,
        scope: &McpScope,
        name: &str,
    ) -> Result<Option<ScopedRegistration>, RegistrationStoreError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .find(|row| &row.scope == scope && row.name == name)
            .cloned())
    }

    async fn list_for_scope(
        &self,
        scope: &McpScope,
        _limit: usize,
        _after: Option<&str>,
    ) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|row| &row.scope == scope)
            .cloned()
            .collect())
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
        let snapshot = self.rows.lock().unwrap().clone();
        self.snapshotted.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        Ok(snapshot)
    }
}

/// Invariant (a): a re-sync must not clobber a write this replica made
/// while the re-sync's own read was in flight.
///
/// The ordering is the test. `resync` samples the store *before* the local
/// `register_scoped` lands, so its rows are already stale by the time it
/// has them — and applying them wholesale would roll this replica's memory
/// back to a URL its own successful, write-through-persisted registration
/// had just replaced. A replica that does that reports success to the
/// tenant and then keeps serving the previous upstream until some later
/// tick happens to correct it.
///
/// A sequential write-then-resync would prove nothing: the store would
/// already hold the new row, so applying the snapshot would be a no-op and
/// the assertion would pass under any merge rule, an unconditional
/// overwrite included. The rendezvous is what makes it load-bearing.
#[tokio::test]
async fn a_resync_does_not_clobber_a_write_this_replica_just_made() {
    let store = Arc::new(SnapshotRaceStore::seeded(vec![sample(
        McpScope::fleet(),
        "erp",
        "https://stale-snapshot.internal/mcp",
    )]));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));

    let resyncing = tokio::spawn({
        let registry = Arc::clone(&registry);
        async move { registry.resync().await }
    });

    // Wait until the re-sync holds a snapshot that predates the write below.
    store.snapshotted.acquire().await.unwrap().forget();
    assert!(
        registry
            .register_scoped(sample(
                McpScope::fleet(),
                "erp",
                "https://just-registered.internal/mcp"
            ))
            .await,
        "the local write must succeed: it is what the re-sync must not undo"
    );
    store.release.add_permits(1);
    let applied = resyncing.await.unwrap().unwrap();

    assert_eq!(
        registry
            .resolve_scoped_at(&McpScope::fleet(), "erp", Utc::now())
            .map(|upstream| upstream.url),
        Some("https://just-registered.internal/mcp".to_string()),
        "a re-sync must not roll back a write this replica made while the re-sync's own read \
         was in flight"
    );
    assert_eq!(
        applied, 0,
        "and must report that it applied nothing, rather than counting a row it skipped"
    );
}

/// The same race in the direction that matters most: a **tombstone**
/// written while a re-sync's read was in flight must not be un-masked by
/// the snapshot that predates it.
///
/// `deregister_scoped` does not insert an entry — it flips an existing
/// one's visibility in place — so it is the one local write that could
/// easily have been left unstamped, and the consequence of rolling it back
/// is the sharpest on this surface: the tenant is told the `DELETE`
/// succeeded while the registration it deleted keeps resolving.
#[tokio::test]
async fn a_resync_does_not_un_mask_a_tombstone_this_replica_just_wrote() {
    let store = Arc::new(SnapshotRaceStore::seeded(Vec::new()));
    let registry = Arc::new(McpRegistry::with_store(
        Arc::clone(&store) as Arc<dyn RegistrationStore>
    ));
    let tenant = McpScope::tenant("acme");

    assert!(
        registry
            .register_scoped(sample(
                tenant.clone(),
                "github",
                "https://tenant.internal/mcp"
            ))
            .await
    );

    let resyncing = tokio::spawn({
        let registry = Arc::clone(&registry);
        async move { registry.resync().await }
    });

    // The snapshot now holds the row as it was *before* the deregistration.
    store.snapshotted.acquire().await.unwrap().forget();
    assert_eq!(
        registry.deregister_scoped(&tenant, "github").await,
        synapse_mcp::DeregisterOutcome::Tombstoned
    );
    store.release.add_permits(1);
    assert_eq!(
        resyncing.await.unwrap().unwrap(),
        0,
        "the pre-tombstone snapshot row must be skipped"
    );

    assert_eq!(
        registry
            .resolve_scoped_at(&tenant, "github", Utc::now())
            .map(|upstream| upstream.url),
        None,
        "a re-sync must not restore a registration this replica tombstoned while the \
         re-sync's own read was in flight — the tenant was told the deregistration succeeded"
    );
}

/// Invariant (b): declarative config keeps winning over a persisted
/// `Runtime` row of the same name, on every re-sync, exactly as it does at
/// boot.
///
/// `bootstrap_with_tracer` gets this for free from ordering — `hydrate`
/// then `reconcile_declarative`, once, with no third call to flip it back
/// (see `reload.rs`'s
/// `declarative_mcp_config_overrides_a_persisted_runtime_row_at_boot`). A
/// re-sync is that third call: it re-reads the very row the declarative
/// reconcile overrode, so without a rule of its own it would resurrect it
/// on a timer, silently, minutes after boot — with the operator's GitOps
/// config still claiming the other URL.
#[tokio::test]
async fn a_resync_leaves_a_declarative_row_winning_over_a_persisted_runtime_row() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "resync-declarative.db");

    let store: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    store
        .upsert(&sample(
            McpScope::fleet(),
            "erp",
            "https://persisted-runtime.internal/mcp",
        ))
        .await
        .unwrap();

    // Boot: hydrate, then reconcile declaratives — the one ordering that
    // makes the declarative row win in the first place.
    let registry = McpRegistry::with_store(Arc::clone(&store));
    assert_eq!(registry.hydrate().await.unwrap(), 1);
    registry.reconcile_declarative(vec![synapse_mcp::McpRegistration {
        name: "erp".to_string(),
        url: "https://declarative-erp.internal/mcp".to_string(),
        ttl: None,
        policy: None,
        headers: HashMap::new(),
    }]);
    let booted = registry
        .get("erp")
        .expect("declarative row must be present");
    assert_eq!(booted.url, "https://declarative-erp.internal/mcp");

    assert_eq!(
        registry.resync().await.unwrap(),
        0,
        "the persisted Runtime row must be skipped, not applied over the declarative one"
    );

    let after = registry
        .get("erp")
        .expect("the declarative row must still be present after a re-sync");
    assert_eq!(
        after.url, "https://declarative-erp.internal/mcp",
        "a re-sync must not resurrect the persisted Runtime row the declarative reconcile \
         overrode"
    );
    assert_eq!(
        after.source,
        RegistrationSource::Declarative,
        "and the surviving row must still be the declarative one"
    );
}

/// The other half of that invariant, and the one a rule keyed on the stored
/// `source` column gets wrong: a fleet row whose **stored** `source` is
/// `declarative` but which no reconcile placed must still update on a later
/// re-sync.
///
/// Such a row is not hypothetical. `deregister_scoped` carries
/// `entry.upstream.source` forward into the tombstone it upserts, so an
/// admin `DELETE` of a `config/mcp.toml` entry persists
/// `{fleet, erp, source = declarative, Shadowed}` — indistinguishable, in
/// the store, from a row a reconcile would place. Pinning it in memory
/// would mean the fleet key the re-sync exists to converge is the one key
/// it freezes: a later `POST /internal/mcp/servers` on another replica
/// would never reach this one, with no metric and no log, until a restart.
///
/// This replica never calls `reconcile_declarative`, deliberately: the
/// in-memory declarative pin is a stamp the reconcile sets, and the whole
/// point here is that nothing set it.
#[tokio::test]
async fn a_store_sourced_declarative_fleet_row_still_updates_on_a_later_resync() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "resync-store-sourced-declarative.db");

    let store: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    // What an admin `DELETE` of a declarative entry leaves behind.
    store
        .upsert(&ScopedRegistration {
            visibility: Visibility::Shadowed,
            source: RegistrationSource::Declarative,
            ..sample(McpScope::fleet(), "erp", "https://deleted-erp.internal/mcp")
        })
        .await
        .unwrap();

    let registry = McpRegistry::with_store(Arc::clone(&store));
    assert_eq!(registry.hydrate().await.unwrap(), 1);
    assert!(
        registry.get("erp").is_none(),
        "the tombstone must read as absent at the fleet scope, which has no parent to mask"
    );

    // Another replica re-registers the name at runtime.
    store
        .upsert(&sample(
            McpScope::fleet(),
            "erp",
            "https://re-registered-erp.internal/mcp",
        ))
        .await
        .unwrap();

    assert_eq!(
        registry.resync().await.unwrap(),
        1,
        "a row no reconcile placed must be applied, whatever its stored source"
    );
    assert_eq!(
        registry.get("erp").map(|upstream| upstream.url),
        Some("https://re-registered-erp.internal/mcp".to_string()),
        "a persisted `declarative`-sourced fleet row must not be pinned in memory: the key the \
         re-sync exists to converge would be the one key it froze"
    );
}

/// Addendum A: a masking row whose `expires_at` has **already elapsed**
/// must survive a re-sync, for the same reason it survives `hydrate` and
/// the SQL sweep — a mask's whole effect is its presence, and dropping it
/// resolves the scope at its parent's differently-credentialed upstream
/// while the tenant believes its server is paused.
///
/// The expiry is seeded in the **past**, not the future: a future
/// `expires_at` sails through an expiry filter untouched, so the
/// `is_expiry_exempt()` disjunct would never carry the assertion and the
/// test would pass with the exemption removed. That is exactly how an
/// earlier task shipped a test whose doc comment described a scenario it
/// did not set up.
///
/// Memory starts empty (no `hydrate` call) so the re-sync is the only
/// thing that can put the mask there — otherwise "retained" and "never
/// removed" would be indistinguishable.
#[tokio::test]
async fn a_resync_retains_a_disabled_row_whose_expiry_has_already_elapsed() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "resync-elapsed-mask.db");
    let tenant = McpScope::tenant("acme");

    let store: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    // The operator's fleet seed, inherited by every tenant that has no row.
    store
        .upsert(&sample(
            McpScope::fleet(),
            "github",
            "https://fleet.internal/mcp",
        ))
        .await
        .unwrap();
    // The tenant's own row, paused, carrying a lease that ran out an hour ago.
    store
        .upsert(&ScopedRegistration {
            visibility: Visibility::Disabled,
            expires_at: Some(Utc::now() - chrono::Duration::hours(1)),
            ..sample(tenant.clone(), "github", "https://tenant.internal/mcp")
        })
        .await
        .unwrap();

    let registry = McpRegistry::with_store(Arc::clone(&store));
    let applied = registry.resync().await.unwrap();

    assert_eq!(
        registry
            .resolve_scoped_at(&tenant, "github", Utc::now())
            .map(|upstream| upstream.url),
        None,
        "a paused row whose expiry has elapsed must still mask its parent scope after a \
         re-sync — dropping it resolves the tenant at the operator's fleet upstream, with the \
         operator's credentials, while the tenant believes its server is paused"
    );
    assert_eq!(
        applied, 2,
        "both rows must have been applied: the mask is exempt from the expiry filter, not \
         merely tolerated by it"
    );
    assert_eq!(
        registry
            .resolve_scoped_at(&McpScope::tenant("other"), "github", Utc::now())
            .map(|upstream| upstream.url),
        Some("https://fleet.internal/mcp".to_string()),
        "control: a tenant with no row of its own still inherits the fleet seed"
    );
}

/// The spawner's zero-interval guard, mirroring `spawn_expiry_sweep`'s:
/// `SYNAPSE_REGISTRY_RESYNC_SECS=0` must disable the task outright rather
/// than spin, and must not need a shutdown signal to stop.
///
/// Both halves are asserted. The task returning is not on its own proof
/// that nothing ran, so the store is seeded with a row that any re-sync at
/// all would make resolvable, and the registry is then checked for it.
#[tokio::test]
async fn a_resync_interval_of_zero_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "resync-disabled.db");

    let store: Arc<dyn RegistrationStore> =
        Arc::new(SqliteRegistrationStore::connect(&dsn).await.unwrap());
    store
        .upsert(&sample(
            McpScope::fleet(),
            "erp",
            "https://erp.internal/mcp",
        ))
        .await
        .unwrap();

    let registry = Arc::new(McpRegistry::with_store(Arc::clone(&store)));
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let handle = synapse::registry::spawn_registration_resync(
        Arc::clone(&registry),
        std::time::Duration::ZERO,
        synapse::telemetry::GatewayMetrics::noop(),
        shutdown_rx,
    );

    tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("a zero interval must stop the task before its first tick, not spin")
        .unwrap();
    assert_eq!(
        registry
            .resolve_scoped_at(&McpScope::fleet(), "erp", Utc::now())
            .map(|upstream| upstream.url),
        None,
        "a disabled re-sync must not have read the store at all"
    );
}

// --- `0004_mcp_registrations_read_only.sql`: the repository's first
// `ALTER TABLE`, and the two things that makes newly possible to get wrong.
// ---

/// A row written before the `read_only` column existed reads back as
/// `read_only: false` rather than failing the read.
///
/// This is the only test that proves the `DEFAULT FALSE` backfill instead of
/// assuming it. The pre-migration table is built by running
/// `0003_mcp_registrations.sql` **alone** against a raw pool and inserting a
/// row directly — `connect()` cannot produce this state, because it applies
/// `0004` on the way in, which is precisely the thing under test.
///
/// What the `DEFAULT` buys, stated accurately: without it the `ALTER` is
/// refused outright by SQLite on a non-empty table (a `NOT NULL` column
/// needs a default to backfill with), so this is the clause that makes the
/// migration applicable to a populated database at all.
///
/// An earlier revision of this comment claimed instead that a `NULL` here
/// would make every read of the row fail and that `hydrate` would propagate
/// that into a failed boot. Both halves were wrong. `read_only` is read with
/// `unwrap_or(false)`, so no value in that column can fail a read; and
/// `hydrate` reads through `list_all`, which routes a decode failure through
/// `skip_undecodable_row` — logging and **dropping** the row rather than
/// propagating, precisely so one bad row cannot stop every replica
/// starting. The old claim had the failure mode backwards, which is why the
/// `?` it was defending is gone.
#[tokio::test]
async fn a_row_written_before_the_column_existed_reads_back_not_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "pre-migration.db");

    // The 0003-only table, exactly as a deployment that last ran PR #62
    // would have it.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&dsn)
        .await
        .expect("open the file directly, before any `connect()` applies 0004");
    sqlx::raw_sql(include_str!("../migrations/0003_mcp_registrations.sql"))
        .execute(&pool)
        .await
        .expect("create the table from 0003 alone");
    sqlx::query(
        "INSERT INTO mcp_registrations \
         (tenant, workspace, name, url, policy, headers, visibility, source, expires_at) \
         VALUES ('acme', '', 'legacy-crm', 'https://legacy.internal/mcp', NULL, '{}', \
         'visible', 'runtime', NULL)",
    )
    .execute(&pool)
    .await
    .expect("insert a row into the pre-migration table");
    pool.close().await;

    // Now connect the way the gateway does, which applies 0004.
    let store = SqliteRegistrationStore::connect(&dsn)
        .await
        .expect("connect must apply 0004 to an existing, populated table");

    let fetched = store
        .get(&McpScope::tenant("acme"), "legacy-crm")
        .await
        .expect("a pre-migration row must still be readable after the column is added")
        .expect("the row must survive the ALTER");

    assert!(
        !fetched.read_only,
        "a row that predates the column must read back as not-read-only, which is the \
         behaviour that was in force before the column existed"
    );
}

/// `connect()` succeeds on a database that already has the `read_only`
/// column — the `ALTER` must be skipped, not re-run.
///
/// SQLite has no `ADD COLUMN IF NOT EXISTS`, and every migration file runs
/// on every start, so without `ensure_read_only_column`'s catalog check the
/// *second* start of any gateway would fail with `duplicate column name`.
/// That makes this the single-process half of the concurrent-boot hazard;
/// the multi-replica half is forgiven by the re-check after a failed
/// `ALTER`, which needs a live Postgres to exercise.
#[tokio::test]
async fn connect_is_idempotent_across_repeated_calls() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "double-connect.db");

    let first = SqliteRegistrationStore::connect(&dsn)
        .await
        .expect("first connect creates the table and adds the column");
    first
        .upsert(&sample(
            McpScope::tenant("acme"),
            "crm",
            "https://crm.internal/mcp",
        ))
        .await
        .expect("upsert through the first connection");
    drop(first);

    let second = SqliteRegistrationStore::connect(&dsn)
        .await
        .expect("a second connect must skip the ALTER, not fail on a duplicate column");

    assert!(
        second
            .get(&McpScope::tenant("acme"), "crm")
            .await
            .expect("get after reconnect")
            .expect("the row must survive the reconnect")
            .read_only,
        "the reconnected store must read the same flag the first one wrote"
    );
}

/// A pre-existing `read_only` column of the **wrong type** fails boot,
/// rather than starting on a column the gateway cannot use.
///
/// This is the deterministic half of the recovery branch in
/// `ensure_read_only_column`, and the reason its catalog check matches on
/// type and not only on name. A name-only check would report "present" here,
/// skip `0004`, and let the gateway start while every read of the column
/// failed — accepting `read_only: true` writes it could not store and
/// reporting every row as not-read-only. Instead: the check reports absent,
/// `0004` runs and fails with a duplicate column, the re-check *still*
/// reports absent, and the error is returned.
///
/// This is also the one path that proves the re-check is a genuine
/// re-examination and not an unconditional "forgive the error": a lost
/// `ALTER` race recovers (the column is there, of the right type), and this
/// does not.
#[tokio::test]
async fn a_read_only_column_of_the_wrong_type_fails_connect() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = file_dsn(&dir, "wrong-type.db");

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&dsn)
        .await
        .expect("open the file directly to plant a conflicting column");
    sqlx::raw_sql(include_str!("../migrations/0003_mcp_registrations.sql"))
        .execute(&pool)
        .await
        .expect("create the table from 0003 alone");
    sqlx::query("ALTER TABLE mcp_registrations ADD COLUMN read_only TEXT")
        .execute(&pool)
        .await
        .expect("plant a read_only column of a type this backend cannot read");
    pool.close().await;

    // `SqliteRegistrationStore` has no `Debug`, so `expect_err` is not
    // available; match the result instead.
    let error = match SqliteRegistrationStore::connect(&dsn).await {
        Err(error) => error,
        Ok(_) => panic!(
            "a conflicting read_only column must fail boot, not be silently tolerated — a \
             name-only catalog check is what lets this through"
        ),
    };

    assert!(
        format!("{error}").contains("read_only"),
        "the failure must name the conflicting column so an operator can act on it, got: {error}"
    );
}
