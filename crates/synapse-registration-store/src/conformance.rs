//! The `RegistrationStore` conformance suite.
//!
//! This is the contract every backend — in-tree or third-party — proves itself
//! against: a trait lets someone write a backend, this suite lets them know it
//! works. SQLite and Postgres implementations (the next two tasks on this branch)
//! are judged by whether they pass every case here.
//!
//! Each guarantee below gets its own `pub async fn`. Nine cases are pinned by this
//! task's brief, named exactly as given there (later tasks refer to these names):
//! `upsert_then_get_round_trips_every_field`,
//! `upsert_is_idempotent_on_the_same_scope_and_name`,
//! `get_is_scope_exact_and_never_returns_a_neighbours_row`,
//! `delete_returns_false_for_an_absent_row_and_is_not_an_error`,
//! `list_for_scope_is_keyset_paginated_and_exclusive_of_after`,
//! `list_for_scope_returns_rows_for_that_scope_only`,
//! `delete_expired_removes_only_rows_past_now`,
//! `concurrent_upserts_of_one_scope_yield_one_row_and_one_winner`,
//! `a_shadowed_visibility_round_trips_distinctly_from_an_absent_row`.
//!
//! A tenth case, `upsert_rejects_a_scope_with_workspace_but_no_tenant`, is added
//! beyond those nine for the same reason `synapse_task_store::conformance` has
//! grown cases beyond its own original set over time (see that module's doc): a
//! decision this task's brief could not itself name made `upsert`'s scope-validity
//! check load-bearing — `McpScope::specificity()` returns `None` for the invalid
//! scope (`tenant: None, workspace: Some(_)`), the registry rejects that scope at
//! registration, and a store backend that persisted it anyway would let a row
//! exist that no lookup (which always walks a scope's valid ancestor chain) could
//! ever reach. A backend that skipped this check would pass all nine pinned cases
//! and still be wrong.
//!
//! A twelfth case, `list_all_returns_every_row_at_every_scope`, was added for
//! Task 7 (`synapse_mcp::registry::McpRegistry::hydrate`), which needs to
//! load every persisted row back into memory at boot without being told in
//! advance which tenants or workspaces exist — something no other method on
//! this trait can answer, since every other read is deliberately
//! scope-exact. `list_all` is this trait's one unscoped read, added
//! alongside the already-unscoped `delete_expired`.
//!
//! An eleventh case, `upsert_rejects_an_empty_string_tenant_or_workspace_component`,
//! was added after review of Task 5's SQLite backend found it passing all ten
//! cases above while still letting an empty-string `tenant`/`workspace` through
//! `upsert` and encode as a cross-tenant write: both backends at the time stored
//! `None` and `Some(String::new())` distinctly in memory but one SQL encoding of
//! "totalling" the primary key necessarily collapses them, so two backends that
//! each individually passed every pinned case still *disagreed* with each other
//! on this input — exactly what this suite exists to catch and didn't, because
//! nothing here constructed `Some(String::new())`. `McpScope::validate` (not
//! `specificity()` alone) is now the required guard; see that method's doc for
//! why `specificity()` alone is insufficient (it reports `Some(2)`, a
//! valid-looking result, for a scope with an empty tenant and a present
//! workspace).
//!
//! `concurrent_upserts_of_one_scope_yield_one_row_and_one_winner` uses a
//! `tokio::sync::Barrier` to line every racer up at the same starting line and
//! `tokio::spawn` to put them on the runtime's task scheduler. It only proves what
//! it claims to prove when the calling runtime is genuinely multi-threaded
//! (`#[tokio::test(flavor = "multi_thread", worker_threads = N)]` with `N` at
//! least as large as the racer count) — on a single-threaded runtime the racers
//! merely interleave cooperatively at await points, which would not exercise real
//! contention and could pass against a backend whose upsert is not atomic (for
//! example, a SQL backend that does a non-atomic `SELECT` then `INSERT`/`UPDATE`
//! instead of a real `ON CONFLICT` upsert).

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use tokio::sync::Barrier;

use crate::types::{McpScope, RegistrationSource, ScopedRegistration, Visibility};
use crate::{RegistrationStore, RegistrationStoreError};

/// A visible registration at `scope`/`name`/`url` with representative
/// non-default values in every other field, so a round-trip case actually
/// exercises them instead of letting every field coincidentally match its
/// `Default`.
fn sample_registration(scope: McpScope, name: &str, url: &str) -> ScopedRegistration {
    let mut headers = HashMap::new();
    headers.insert(
        "Authorization".to_string(),
        "Bearer sample-token".to_string(),
    );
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

// --- `upsert`/`get`: every field round-trips, and upsert replaces rather than
// duplicates. ---

/// Every field of a `ScopedRegistration` — scope, name, url, policy, headers,
/// visibility, source, and expires_at — survives an `upsert` then `get`
/// unchanged.
pub async fn upsert_then_get_round_trips_every_field(store: Arc<dyn RegistrationStore>) {
    let scope = McpScope::tenant("conformance-round-trip-tenant");
    let expires_at = Utc::now() + chrono::Duration::seconds(3600);
    let mut headers = HashMap::new();
    headers.insert(
        "Authorization".to_string(),
        "Bearer round-trip-token".to_string(),
    );

    let reg = ScopedRegistration {
        scope: scope.clone(),
        name: "round-trip-server".to_string(),
        url: "https://round-trip.internal/mcp".to_string(),
        policy: Some("strict-tools".to_string()),
        headers: headers.clone(),
        visibility: Visibility::Visible,
        source: RegistrationSource::Declarative,
        expires_at: Some(expires_at),
    };
    store.upsert(&reg).await.expect("upsert");

    let fetched = store
        .get(&scope, "round-trip-server")
        .await
        .expect("get")
        .expect("row must exist after upsert");

    assert_eq!(fetched.scope, scope, "scope must round-trip");
    assert_eq!(fetched.name, "round-trip-server");
    assert_eq!(fetched.url, "https://round-trip.internal/mcp");
    assert_eq!(fetched.policy, Some("strict-tools".to_string()));
    assert_eq!(fetched.headers, headers, "headers must round-trip intact");
    assert_eq!(fetched.visibility, Visibility::Visible);
    assert_eq!(fetched.source, RegistrationSource::Declarative);
    assert_eq!(
        fetched.expires_at,
        Some(expires_at),
        "expires_at must round-trip exactly"
    );
}

/// Upserting the same `(scope, name)` twice with different content leaves
/// exactly one row, holding the second upsert's content — a hot-swap, not a
/// duplicate.
pub async fn upsert_is_idempotent_on_the_same_scope_and_name(store: Arc<dyn RegistrationStore>) {
    let scope = McpScope::tenant("conformance-idempotent-tenant");
    let name = "idempotent-server";

    store
        .upsert(&sample_registration(
            scope.clone(),
            name,
            "https://first.internal/mcp",
        ))
        .await
        .expect("first upsert");
    store
        .upsert(&sample_registration(
            scope.clone(),
            name,
            "https://second.internal/mcp",
        ))
        .await
        .expect("second upsert");

    let rows = store
        .list_for_scope(&scope, 100, None)
        .await
        .expect("list_for_scope");
    assert_eq!(
        rows.len(),
        1,
        "a repeated upsert at the same (scope, name) must replace, not duplicate, the row: \
         {rows:?}"
    );
    assert_eq!(
        rows[0].url, "https://second.internal/mcp",
        "the surviving row must reflect the latest upsert's content"
    );
}

// --- `get`: scope-exact, never a neighbour's row. ---

/// `get` returns exactly the row registered at the queried scope — never an
/// ancestor's, a descendant's, or a sibling tenant's row of the same name,
/// even though all of them are registered simultaneously here. Also proves
/// the fleet scope itself (`tenant: None, workspace: None`) is actually
/// readable through `get` — not just absent from everyone else's result — so
/// a backend that binds the fleet's `NULL` tenant as an equality predicate
/// (`tenant = ?`, never true against `NULL`) rather than an
/// `IS NOT DISTINCT FROM`-style comparison cannot pass by making fleet rows
/// write-only.
pub async fn get_is_scope_exact_and_never_returns_a_neighbours_row(
    store: Arc<dyn RegistrationStore>,
) {
    let name = "exact-scope-server";
    let fleet = McpScope::fleet();
    let tenant_a = McpScope::tenant("conformance-exact-scope-tenant-a");
    let tenant_b = McpScope::tenant("conformance-exact-scope-tenant-b");
    let workspace = McpScope::workspace(
        "conformance-exact-scope-tenant-a",
        "conformance-exact-scope-workspace",
    );

    store
        .upsert(&sample_registration(
            fleet.clone(),
            name,
            "https://fleet.internal/mcp",
        ))
        .await
        .expect("upsert fleet");
    store
        .upsert(&sample_registration(
            tenant_a.clone(),
            name,
            "https://tenant-a.internal/mcp",
        ))
        .await
        .expect("upsert tenant a");
    store
        .upsert(&sample_registration(
            workspace.clone(),
            name,
            "https://workspace.internal/mcp",
        ))
        .await
        .expect("upsert workspace");

    let fetched_fleet = store
        .get(&fleet, name)
        .await
        .expect("get")
        .expect("the fleet's own row must exist");
    assert_eq!(
        fetched_fleet.url, "https://fleet.internal/mcp",
        "get at the fleet scope must return the fleet's own row — a NULL-unaware equality \
         predicate on tenant/workspace would make this row unreadable"
    );

    let fleet_listing = store
        .list_for_scope(&fleet, 100, None)
        .await
        .expect("list_for_scope at the fleet scope");
    assert!(
        fleet_listing
            .iter()
            .any(|r| r.name == name && r.url == "https://fleet.internal/mcp"),
        "list_for_scope at the fleet scope must also surface the fleet's own row: \
         {fleet_listing:?}"
    );

    let fetched_tenant_a = store
        .get(&tenant_a, name)
        .await
        .expect("get")
        .expect("tenant a's own row must exist");
    assert_eq!(
        fetched_tenant_a.url, "https://tenant-a.internal/mcp",
        "get must return exactly tenant a's own row, not the fleet's or the workspace's"
    );

    let fetched_workspace = store
        .get(&workspace, name)
        .await
        .expect("get")
        .expect("the workspace's own row must exist");
    assert_eq!(
        fetched_workspace.url, "https://workspace.internal/mcp",
        "get must return exactly the workspace's own row, not an ancestor's"
    );

    assert!(
        store.get(&tenant_b, name).await.expect("get").is_none(),
        "a sibling tenant with no row of its own must get None, never fall back to a \
         different tenant's or the fleet's row"
    );
}

// --- `delete`: actually deletes, and an absent row is an ordinary outcome,
// not an error. ---

/// Deleting a `(scope, name)` that was never registered reports `Ok(false)`,
/// not an error. Also proves `delete` actually removes a row it is asked to
/// remove — a backend whose `delete` is a stub, or whose scope predicate is
/// mis-bound and matches zero rows, would still pass the absent-row half of
/// this case alone, which is exactly why both halves live in one case.
///
/// Uses a row with `expires_at: None` so this case cannot be mistaken by
/// `delete_expired_removes_only_rows_past_now` (which runs later against
/// the same shared store) for a row it was supposed to clean up itself.
pub async fn delete_returns_false_for_an_absent_row_and_is_not_an_error(
    store: Arc<dyn RegistrationStore>,
) {
    let scope = McpScope::tenant("conformance-delete-absent-tenant");

    let deleted_absent = store
        .delete(&scope, "never-registered")
        .await
        .expect("delete on an absent row must not error");
    assert!(
        !deleted_absent,
        "deleting a row that was never registered must report false"
    );

    let name = "delete-then-gone-server";
    store
        .upsert(&sample_registration(
            scope.clone(),
            name,
            "https://delete-me.internal/mcp",
        ))
        .await
        .expect("upsert before delete");

    let deleted = store
        .delete(&scope, name)
        .await
        .expect("delete of an existing row must not error");
    assert!(
        deleted,
        "deleting a row that does exist must report true, not false"
    );

    assert!(
        store.get(&scope, name).await.expect("get").is_none(),
        "after delete reports true, the row must actually be gone — a governance product \
         cannot tolerate a revoked registration that stays resolvable"
    );

    let deleted_again = store
        .delete(&scope, name)
        .await
        .expect("a second delete of the same key must not error");
    assert!(
        !deleted_again,
        "deleting a row that was already deleted must report false, not true"
    );
}

// --- `list_for_scope`: keyset pagination (exclusive cursor on name) and
// scope isolation. ---

/// `list_for_scope` orders rows ascending by `name`, and `after` is an
/// exclusive cursor: the row named `after` never reappears on the next
/// page, and successive pages continue exactly where the prior one left
/// off.
pub async fn list_for_scope_is_keyset_paginated_and_exclusive_of_after(
    store: Arc<dyn RegistrationStore>,
) {
    let scope = McpScope::tenant("conformance-pagination-tenant");
    let names: Vec<String> = (0..5).map(|i| format!("server-{i:02}")).collect();
    for name in &names {
        store
            .upsert(&sample_registration(
                scope.clone(),
                name,
                "https://page.internal/mcp",
            ))
            .await
            .expect("upsert page row");
    }

    let first_page = store
        .list_for_scope(&scope, 2, None)
        .await
        .expect("list first page");
    let first_names: Vec<&str> = first_page.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        first_names,
        vec!["server-00", "server-01"],
        "list_for_scope must be ordered ascending by name"
    );

    let cursor = first_page
        .last()
        .expect("first page non-empty")
        .name
        .clone();
    let second_page = store
        .list_for_scope(&scope, 2, Some(&cursor))
        .await
        .expect("list second page");
    let second_names: Vec<&str> = second_page.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        second_names,
        vec!["server-02", "server-03"],
        "after must be an exclusive cursor continuing right where the prior page left off"
    );
    assert!(
        second_names.iter().all(|n| *n != cursor),
        "the cursor row itself must never reappear on the next page"
    );

    let next_cursor = second_page
        .last()
        .expect("second page non-empty")
        .name
        .clone();
    let third_page = store
        .list_for_scope(&scope, 2, Some(&next_cursor))
        .await
        .expect("list third page");
    let third_names: Vec<&str> = third_page.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        third_names,
        vec!["server-04"],
        "pagination must terminate exactly at the last row, with no gap or repeat"
    );
}

/// `list_for_scope` returns rows registered at exactly that scope — never a
/// sibling tenant's, a descendant workspace's, or the fleet's — even though
/// all of them share names with rows that must not leak into the result.
/// Also proves the opposite leak direction: listing at the *workspace*
/// scope must not pick up its parent tenant's rows, which a scope predicate
/// shaped like `tenant = ? AND (workspace = ? OR workspace IS NULL)` would
/// let through.
pub async fn list_for_scope_returns_rows_for_that_scope_only(store: Arc<dyn RegistrationStore>) {
    let tenant_a = McpScope::tenant("conformance-list-scope-only-tenant-a");
    let tenant_b = McpScope::tenant("conformance-list-scope-only-tenant-b");
    let workspace = McpScope::workspace(
        "conformance-list-scope-only-tenant-a",
        "conformance-list-scope-only-workspace",
    );
    let fleet = McpScope::fleet();

    store
        .upsert(&sample_registration(
            tenant_a.clone(),
            "alpha",
            "https://a.internal/mcp",
        ))
        .await
        .expect("upsert alpha");
    store
        .upsert(&sample_registration(
            tenant_a.clone(),
            "beta",
            "https://b.internal/mcp",
        ))
        .await
        .expect("upsert beta");
    store
        .upsert(&sample_registration(
            tenant_b.clone(),
            "gamma",
            "https://c.internal/mcp",
        ))
        .await
        .expect("upsert gamma");
    store
        .upsert(&sample_registration(
            workspace.clone(),
            "delta",
            "https://d.internal/mcp",
        ))
        .await
        .expect("upsert delta");
    store
        .upsert(&sample_registration(
            fleet.clone(),
            "epsilon",
            "https://e.internal/mcp",
        ))
        .await
        .expect("upsert epsilon");

    let rows = store
        .list_for_scope(&tenant_a, 100, None)
        .await
        .expect("list tenant a");
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["alpha", "beta"],
        "list_for_scope must return exactly that scope's own rows, never a sibling tenant's, \
         a descendant workspace's, or the fleet's: {names:?}"
    );

    let workspace_rows = store
        .list_for_scope(&workspace, 100, None)
        .await
        .expect("list workspace");
    let workspace_names: Vec<&str> = workspace_rows.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        workspace_names,
        vec!["delta"],
        "list_for_scope at the workspace scope must return only its own row, never the \
         parent tenant's alpha/beta leaking down through an OR-based scope predicate: \
         {workspace_names:?}"
    );
}

// --- `delete_expired`: only rows whose expiry is in the past, never a row
// with no expiry. ---

/// `delete_expired(now)` removes only rows whose `expires_at` is `Some(t)`
/// with `t <= now`; a row expiring in the future and a row with no expiry
/// at all both survive. Also pins the `<=` boundary exactly: a row whose
/// `expires_at` equals `now` precisely must be removed too — matching both
/// the trait doc and `synapse_mcp::registry::McpRegistry`'s own `now >=
/// expires_at` — so a backend using strict `<` instead cannot pass.
pub async fn delete_expired_removes_only_rows_past_now(store: Arc<dyn RegistrationStore>) {
    let scope = McpScope::tenant("conformance-delete-expired-tenant");
    let now = Utc::now();

    let mut expired = sample_registration(
        scope.clone(),
        "expired-server",
        "https://expired.internal/mcp",
    );
    expired.expires_at = Some(now - chrono::Duration::seconds(10));
    store.upsert(&expired).await.expect("upsert expired");

    let mut exactly_now = sample_registration(
        scope.clone(),
        "exactly-now-server",
        "https://exactly-now.internal/mcp",
    );
    exactly_now.expires_at = Some(now);
    store
        .upsert(&exactly_now)
        .await
        .expect("upsert exactly-now");

    let mut live = sample_registration(scope.clone(), "live-server", "https://live.internal/mcp");
    live.expires_at = Some(now + chrono::Duration::seconds(3600));
    store.upsert(&live).await.expect("upsert live");

    let mut no_expiry = sample_registration(
        scope.clone(),
        "no-expiry-server",
        "https://no-expiry.internal/mcp",
    );
    no_expiry.expires_at = None;
    store.upsert(&no_expiry).await.expect("upsert no-expiry");

    // A `Shadowed` tombstone persisted with a real, already-past
    // `expires_at` (not the shape `McpRegistry::deregister_scoped` itself
    // produces today, which always persists `None` — but a prior build, or
    // a third-party caller, might). `delete_expired` must never remove it:
    // doing so would let a restart or a later replica's hydrate fall
    // through to a differently-credentialed parent scope.
    let mut expired_tombstone = sample_registration(
        scope.clone(),
        "expired-tombstone-server",
        "https://expired-tombstone.internal/mcp",
    );
    expired_tombstone.visibility = Visibility::Shadowed;
    expired_tombstone.expires_at = Some(now - chrono::Duration::seconds(10));
    store
        .upsert(&expired_tombstone)
        .await
        .expect("upsert expired tombstone");

    let removed = store
        .delete_expired(now)
        .await
        .expect("delete_expired must succeed");
    assert_eq!(
        removed, 2,
        "exactly the two Visible rows whose expiry is at or before now — including the \
         boundary row expiring at exactly `now` — must be removed; a backend using strict `<` \
         would miss the boundary row and report 1; a Shadowed tombstone must never be counted \
         here regardless of its own expiry"
    );

    assert!(
        store
            .get(&scope, "expired-server")
            .await
            .expect("get")
            .is_none(),
        "an expired row must be gone after delete_expired"
    );
    assert!(
        store
            .get(&scope, "exactly-now-server")
            .await
            .expect("get")
            .is_none(),
        "a row expiring at exactly `now` must be gone after delete_expired(now) — the \
         boundary is inclusive"
    );
    assert!(
        store
            .get(&scope, "live-server")
            .await
            .expect("get")
            .is_some(),
        "a row whose expiry is still in the future must survive delete_expired"
    );
    assert!(
        store
            .get(&scope, "no-expiry-server")
            .await
            .expect("get")
            .is_some(),
        "a row with no expiry at all must never be removed by delete_expired"
    );
    let surviving_tombstone = store
        .get(&scope, "expired-tombstone-server")
        .await
        .expect("get")
        .expect("a Shadowed tombstone must survive delete_expired even past its own expires_at");
    assert_eq!(
        surviving_tombstone.visibility,
        Visibility::Shadowed,
        "the surviving row must still be the tombstone, not some other row"
    );
}

// --- Concurrency: upsert is atomic under contention. ---

/// A registration for racer `i`, with `url`, `policy`, and a header value
/// all independently derived from `i` — so a winner can be checked for
/// internal consistency across all three, not just inspected for `url`
/// alone.
fn racer_registration(scope: McpScope, name: &str, i: usize) -> ScopedRegistration {
    let mut headers = HashMap::new();
    headers.insert("x-racer".to_string(), format!("racer-{i}"));
    ScopedRegistration {
        scope,
        name: name.to_string(),
        url: format!("https://racer-{i}.internal/mcp"),
        policy: Some(format!("racer-{i}-policy")),
        headers,
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: None,
    }
}

/// 16 callers upsert the *same* `(scope, name)` concurrently with distinct
/// content, all released from a barrier at once. Exactly one row must
/// survive, and its `url`, `policy`, and header must all agree on the same
/// racer — not a duplicate, and not a corrupted mix of two racers' writes
/// (for example `url` from racer 3 beside `policy` from racer 9, which a
/// backend doing a non-atomic multi-column `UPDATE` under contention could
/// produce).
pub async fn concurrent_upserts_of_one_scope_yield_one_row_and_one_winner(
    store: Arc<dyn RegistrationStore>,
) {
    let scope = McpScope::tenant("conformance-concurrent-upserts-tenant");
    let name = "concurrent-server";
    let concurrency: usize = 16;
    let barrier = Arc::new(Barrier::new(concurrency));

    let handles: Vec<_> = (0..concurrency)
        .map(|i| {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            let scope = scope.clone();
            tokio::spawn(async move {
                let reg = racer_registration(scope, name, i);
                barrier.wait().await;
                store.upsert(&reg).await.expect("concurrent upsert");
            })
        })
        .collect();

    for handle in handles {
        handle.await.expect("task join");
    }

    let rows = store
        .list_for_scope(&scope, 100, None)
        .await
        .expect("list_for_scope after concurrent upserts");
    assert_eq!(
        rows.len(),
        1,
        "16 concurrent upserts of the same (scope, name) must settle on exactly one row, \
         never a duplicate: {rows:?}"
    );

    let winner = store
        .get(&scope, name)
        .await
        .expect("get")
        .expect("the surviving row must exist");
    let winner_index = (0..concurrency)
        .find(|i| winner.url == format!("https://racer-{i}.internal/mcp"))
        .unwrap_or_else(|| {
            panic!("the surviving row's url must match exactly one racer's write: {winner:?}")
        });
    assert_eq!(
        winner.policy,
        Some(format!("racer-{winner_index}-policy")),
        "the surviving row's policy must come from the same racer as its url, not a \
         corrupted mix of two different racers' writes: {winner:?}"
    );
    assert_eq!(
        winner.headers.get("x-racer"),
        Some(&format!("racer-{winner_index}")),
        "the surviving row's headers must come from the same racer as its url, not a \
         corrupted mix of two different racers' writes: {winner:?}"
    );
}

// --- `Visibility::Shadowed`: a tombstone is present, not absent. ---

/// A `Visibility::Shadowed` tombstone — with deliberately empty, unvalidated
/// `url`/`headers`, the same way the registry stores one (see
/// `synapse_mcp::registry::McpRegistry::register_scoped`) — round-trips as
/// `Some(registration)` with `visibility == Visibility::Shadowed`, distinct
/// from the `None` a genuinely unregistered `(scope, name)` returns. Also
/// proves the tombstone survives `list_for_scope`: a backend that filters
/// its list query to `WHERE visibility = 'visible'` — a very natural thing
/// to write when "shadowed" reads like "hidden" — would pass `get` alone
/// while silently dropping every shadow from any admin or replica path that
/// enumerates a scope, resurrecting exactly the registrations a tombstone
/// exists to suppress.
pub async fn a_shadowed_visibility_round_trips_distinctly_from_an_absent_row(
    store: Arc<dyn RegistrationStore>,
) {
    let scope = McpScope::tenant("conformance-shadowed-distinct-tenant");
    let tombstoned_name = "tombstoned-server";
    let absent_name = "never-registered-server";

    let tombstone = ScopedRegistration {
        scope: scope.clone(),
        name: tombstoned_name.to_string(),
        url: String::new(),
        policy: None,
        headers: HashMap::new(),
        visibility: Visibility::Shadowed,
        source: RegistrationSource::Runtime,
        expires_at: None,
    };
    store.upsert(&tombstone).await.expect("upsert tombstone");

    let fetched = store
        .get(&scope, tombstoned_name)
        .await
        .expect("get")
        .expect("a Shadowed row is a present row, not an absent one — get must return Some");
    assert_eq!(
        fetched.visibility,
        Visibility::Shadowed,
        "the tombstone's visibility must round-trip"
    );

    let listing = store
        .list_for_scope(&scope, 100, None)
        .await
        .expect("list_for_scope must succeed with a tombstone present");
    assert!(
        listing
            .iter()
            .any(|r| r.name == tombstoned_name && r.visibility == Visibility::Shadowed),
        "list_for_scope must surface a Shadowed tombstone, not filter it out of the result: \
         {listing:?}"
    );

    let absent = store
        .get(&scope, absent_name)
        .await
        .expect("get on a name with no row at all must not error");
    assert!(
        absent.is_none(),
        "a row that was never upserted must be None — distinct from a Shadowed tombstone, \
         which is Some"
    );
}

// --- `list_all`: the one unscoped read, across every scope. ---

/// `list_all` returns every row in the store regardless of scope —
/// fleet, tenant, and workspace rows all in one result — including a
/// `Visibility::Shadowed` tombstone, the same way `list_for_scope` must
/// never filter one out. A scope this case never queries directly (no
/// `get`/`list_for_scope` call names it) still must come back, since
/// `list_all`'s entire reason to exist is answering for scopes the caller
/// does not already know about.
pub async fn list_all_returns_every_row_at_every_scope(store: Arc<dyn RegistrationStore>) {
    let fleet = McpScope::fleet();
    let tenant = McpScope::tenant("conformance-list-all-tenant");
    let workspace = McpScope::workspace(
        "conformance-list-all-tenant",
        "conformance-list-all-workspace",
    );

    store
        .upsert(&sample_registration(
            fleet.clone(),
            "list-all-fleet",
            "https://list-all-fleet.internal/mcp",
        ))
        .await
        .expect("upsert fleet");
    store
        .upsert(&sample_registration(
            tenant.clone(),
            "list-all-tenant",
            "https://list-all-tenant.internal/mcp",
        ))
        .await
        .expect("upsert tenant");
    store
        .upsert(&sample_registration(
            workspace.clone(),
            "list-all-workspace",
            "https://list-all-workspace.internal/mcp",
        ))
        .await
        .expect("upsert workspace");

    let tombstone = ScopedRegistration {
        scope: tenant.clone(),
        name: "list-all-tombstone".to_string(),
        url: String::new(),
        policy: None,
        headers: HashMap::new(),
        visibility: Visibility::Shadowed,
        source: RegistrationSource::Runtime,
        expires_at: None,
    };
    store.upsert(&tombstone).await.expect("upsert tombstone");

    let rows = store.list_all().await.expect("list_all");
    let found =
        |scope: &McpScope, name: &str| rows.iter().any(|r| r.scope == *scope && r.name == name);

    assert!(
        found(&fleet, "list-all-fleet"),
        "list_all must surface the fleet's own row: {rows:?}"
    );
    assert!(
        found(&tenant, "list-all-tenant"),
        "list_all must surface a tenant-scoped row the caller never asked about by name: \
         {rows:?}"
    );
    assert!(
        found(&workspace, "list-all-workspace"),
        "list_all must surface a workspace-scoped row too: {rows:?}"
    );
    assert!(
        rows.iter().any(|r| r.scope == tenant
            && r.name == "list-all-tombstone"
            && r.visibility == Visibility::Shadowed),
        "list_all must surface a Shadowed tombstone, not filter it out: {rows:?}"
    );
}

// --- `upsert`: the invalid scope is rejected, not persisted. ---

/// `upsert` refuses a scope with a workspace but no tenant —
/// `McpScope::specificity()` returns `None` for it — with
/// `RegistrationStoreError::InvalidScope`, and persists nothing: `get` on
/// that same `(scope, name)` afterward still returns `None`.
pub async fn upsert_rejects_a_scope_with_workspace_but_no_tenant(
    store: Arc<dyn RegistrationStore>,
) {
    let invalid_scope = McpScope {
        tenant: None,
        workspace: Some("conformance-invalid-workspace".to_string()),
    };
    let reg = sample_registration(
        invalid_scope.clone(),
        "invalid-scope-server",
        "https://invalid.internal/mcp",
    );

    let err = store
        .upsert(&reg)
        .await
        .expect_err("upsert must refuse a scope with a workspace but no tenant");
    assert!(
        matches!(err, RegistrationStoreError::InvalidScope),
        "expected RegistrationStoreError::InvalidScope, got {err:?}"
    );

    assert!(
        store
            .get(&invalid_scope, "invalid-scope-server")
            .await
            .expect("get")
            .is_none(),
        "a rejected upsert must not have persisted anything — a row no lookup can ever reach \
         must never exist"
    );
}

// --- `upsert`: an empty-string tenant/workspace is rejected, not persisted
// or silently aliased to a different, real scope. ---

/// `upsert` refuses a scope whose `tenant` or `workspace` component is
/// `Some(String::new())` with `RegistrationStoreError::InvalidScope`, and
/// persists nothing — the guard against the cross-tenant write found in
/// review of Task 5's SQLite backend. An empty identity string reaching
/// `upsert` is reachable in production (an empty `x-synapse-tenant` or
/// `x-synapse-workspace` header is legal HTTP, and not every extraction
/// site filters it), and every durable backend's storage format must
/// collapse `None` and `Some(String::new())` into the same encoding to make
/// a scope's components total, primary-key-able columns — so without this
/// guard, an empty tenant would silently overwrite the fleet row every
/// tenant resolves through, and a present tenant with an empty workspace
/// would silently overwrite that tenant's own row, inherited by every
/// workspace under it. Also proves the one shape `specificity()` alone
/// cannot catch: `(Some(String::new()), Some("finance"))` reports
/// `specificity() == Some(2)` — a valid-looking workspace scope — so a
/// backend that checked only `specificity().is_some()` (exactly what Task
/// 5's two backends did before this case existed) would accept it.
pub async fn upsert_rejects_an_empty_string_tenant_or_workspace_component(
    store: Arc<dyn RegistrationStore>,
) {
    let empty_tenant = McpScope {
        tenant: Some(String::new()),
        workspace: None,
    };
    let reg = sample_registration(
        empty_tenant.clone(),
        "empty-tenant-server",
        "https://empty-tenant.internal/mcp",
    );
    let err = store
        .upsert(&reg)
        .await
        .expect_err("upsert must refuse an empty-string tenant component");
    assert!(
        matches!(err, RegistrationStoreError::InvalidScope),
        "expected RegistrationStoreError::InvalidScope for an empty tenant, got {err:?}"
    );
    assert!(
        store
            .get(&empty_tenant, "empty-tenant-server")
            .await
            .expect("get")
            .is_none(),
        "a rejected upsert must not have persisted anything"
    );
    assert!(
        store
            .get(&McpScope::fleet(), "empty-tenant-server")
            .await
            .expect("get")
            .is_none(),
        "an empty-string tenant must never land in the fleet scope — the row every tenant \
         resolves through"
    );

    let tenant = "conformance-empty-workspace-tenant";
    let empty_workspace = McpScope {
        tenant: Some(tenant.to_string()),
        workspace: Some(String::new()),
    };
    let reg = sample_registration(
        empty_workspace.clone(),
        "empty-workspace-server",
        "https://empty-workspace.internal/mcp",
    );
    let err = store
        .upsert(&reg)
        .await
        .expect_err("upsert must refuse an empty-string workspace component");
    assert!(
        matches!(err, RegistrationStoreError::InvalidScope),
        "expected RegistrationStoreError::InvalidScope for an empty workspace, got {err:?}"
    );
    assert!(
        store
            .get(&empty_workspace, "empty-workspace-server")
            .await
            .expect("get")
            .is_none(),
        "a rejected upsert must not have persisted anything"
    );
    assert!(
        store
            .get(&McpScope::tenant(tenant), "empty-workspace-server")
            .await
            .expect("get")
            .is_none(),
        "an empty-string workspace must never land in the parent tenant's own scope — \
         inherited by every workspace under it"
    );

    let laundered = McpScope {
        tenant: Some(String::new()),
        workspace: Some("conformance-laundered-workspace".to_string()),
    };
    assert_eq!(
        laundered.specificity(),
        Some(2),
        "this case only proves what it claims if specificity() alone looks valid here"
    );
    let reg = sample_registration(
        laundered.clone(),
        "laundered-scope-server",
        "https://laundered.internal/mcp",
    );
    let err = store.upsert(&reg).await.expect_err(
        "upsert must refuse an empty tenant even when workspace is present and \
         specificity() reports a valid-looking Some(2)",
    );
    assert!(
        matches!(err, RegistrationStoreError::InvalidScope),
        "expected RegistrationStoreError::InvalidScope, got {err:?}"
    );
    assert!(
        store
            .get(&laundered, "laundered-scope-server")
            .await
            .expect("get")
            .is_none(),
        "a rejected upsert must not have persisted anything, even when the empty tenant is \
         paired with a present workspace"
    );
}

/// Runs every conformance case against `store` in turn. Requires a
/// multi-threaded async runtime to call into (see the module doc above) for
/// the concurrent case to actually prove what it claims.
pub async fn run_conformance_suite(store: Arc<dyn RegistrationStore>) {
    upsert_then_get_round_trips_every_field(Arc::clone(&store)).await;
    upsert_is_idempotent_on_the_same_scope_and_name(Arc::clone(&store)).await;
    get_is_scope_exact_and_never_returns_a_neighbours_row(Arc::clone(&store)).await;
    delete_returns_false_for_an_absent_row_and_is_not_an_error(Arc::clone(&store)).await;
    list_for_scope_is_keyset_paginated_and_exclusive_of_after(Arc::clone(&store)).await;
    list_for_scope_returns_rows_for_that_scope_only(Arc::clone(&store)).await;
    delete_expired_removes_only_rows_past_now(Arc::clone(&store)).await;
    concurrent_upserts_of_one_scope_yield_one_row_and_one_winner(Arc::clone(&store)).await;
    a_shadowed_visibility_round_trips_distinctly_from_an_absent_row(Arc::clone(&store)).await;
    upsert_rejects_a_scope_with_workspace_but_no_tenant(Arc::clone(&store)).await;
    upsert_rejects_an_empty_string_tenant_or_workspace_component(Arc::clone(&store)).await;
    list_all_returns_every_row_at_every_scope(store).await;
}
