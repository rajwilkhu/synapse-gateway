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
//! A thirteenth and fourteenth case,
//! `an_absent_policy_and_an_empty_headers_map_round_trip` and
//! `a_far_future_expires_at_stays_readable_and_survives_the_sweep`, were added
//! by the whole-branch review, which observed that every case above writes an
//! `expires_at` of `now ± 3600s`, a `policy` of `Some(..)` and a non-empty
//! `headers` map — so the suite never exercised a value its own encoding
//! could not represent, and the far-future case failed on both durable
//! backends the moment it existed (a `+`-prefixed RFC3339 year the backends'
//! own reader rejects, and which their text comparison in `delete_expired`
//! sweeps as already-expired). A suite whose inputs are all comfortably
//! mid-range proves less than its case count suggests.
//!
//! A fifteenth case, `a_disabled_visibility_round_trips_and_retains_its_headers`,
//! came with `Visibility::Disabled` — the reversible, credential-keeping pause
//! that sits beside the `Shadowed` tombstone. It is a distinct contract from
//! the tombstone's, not a rename of it: a tombstone's `url`/`headers` are
//! deliberately empty and never read back, so nothing above would catch a
//! backend that blanked or dropped them, while a disabled row's whole purpose
//! is to still hold the credential when it is switched back on.
//! `delete_expired_removes_only_rows_past_now` grew a matching expired-
//! `Disabled` row alongside its expired-tombstone one, since both visibilities
//! mask their parent scope and so share the same exemption from the sweep.
//!
//! A sixteenth case, `a_header_map_with_awkward_names_and_values_round_trips`,
//! came with at-rest encryption of the `headers` column: a backend may now
//! store that one column in a form of its own choosing (`synapse-gateway`'s two
//! durable backends write a `v1:`-prefixed AES-256-GCM value when
//! `SYNAPSE_REGISTRY_ENCRYPTION_KEY` is set, and the bare JSON object when it
//! is not), and every case above writes a single header with an unremarkable
//! ASCII name and value — which cannot tell a faithful encoding from one that
//! merely survives easy input. See that case for which entry is load-bearing
//! and why.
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

use chrono::{NaiveDate, Utc};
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
        // `true`, for this helper's stated reason: `false` is this field's
        // `Default`, so a backend that dropped the column entirely would
        // still satisfy every assertion made against a sample built here.
        read_only: true,
        headers,
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: None,
    }
}

// --- `upsert`/`get`: every field round-trips, and upsert replaces rather than
// duplicates. ---

/// Every field of a `ScopedRegistration` — scope, name, url, policy,
/// read_only, headers, visibility, source, and expires_at — survives an
/// `upsert` then `get` unchanged.
///
/// `read_only` is set to `true` here rather than left at its `false`
/// default, because this case's name claims *every* field: a backend that
/// never persisted the column at all would read back `false` and pass, and
/// the assertion would hold by construction rather than by evidence.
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
        read_only: true,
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
    assert!(
        fetched.read_only,
        "read_only must round-trip: a backend that never persisted the column reads back false"
    );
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
///
/// The names are deliberately digit-suffixed and share a prefix
/// (`server-00`…`server-04`): they order identically under SQLite's
/// byte-ordinal `BINARY` collation and under a Postgres locale collation,
/// so this case asserts only the ordering the trait actually promises. A
/// mixed-case or punctuated name set would order *differently* on the two
/// in-tree backends and so cannot be asserted here — see
/// [`RegistrationStore::list_for_scope`]'s own doc on what "ascending by
/// name" does and does not guarantee across backends.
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

    // A `Visibility::Disabled` row with an already-past `expires_at`. It is
    // exempt for the same reason the tombstone above is, and the reason is
    // *stronger* here: a disabled row masks its parent scope exactly as a
    // tombstone does, so sweeping it would make a server the tenant
    // deliberately paused start resolving again — at the parent scope, with
    // the parent's credentials. The in-tree route that pauses a row now
    // clears its `expires_at`, as `deregister_scoped` does for a tombstone,
    // so this is not the shape a fresh pause produces — but `upsert` takes
    // whatever a caller hands it, and older builds persisted pauses with
    // their leases intact, so a conforming backend must expect a `Disabled`
    // row with a real past expiry and must not sweep it.
    let mut expired_disabled = sample_registration(
        scope.clone(),
        "expired-disabled-server",
        "https://expired-disabled.internal/mcp",
    );
    expired_disabled.visibility = Visibility::Disabled;
    expired_disabled.expires_at = Some(now - chrono::Duration::seconds(10));
    store
        .upsert(&expired_disabled)
        .await
        .expect("upsert expired disabled row");

    let removed = store
        .delete_expired(now)
        .await
        .expect("delete_expired must succeed");
    // `>=`, not `==`: every case in this suite shares one store, so an
    // exact count here is a claim about rows this case never wrote. It held
    // only by accident of which cases ran first, and the next case anyone
    // adds upstream that leaves an expired row behind would break it with no
    // defect in any backend. The two named-absence assertions below carry
    // what the count was really pinning — including the `<` vs `<=` boundary
    // a backend could get wrong — and the tombstone assertion at the end
    // carries the rest.
    assert!(
        removed >= 2,
        "both Visible rows whose expiry is at or before now — including the boundary row \
         expiring at exactly `now` — must be removed, so at least 2; got {removed}"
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
    let surviving_disabled = store
        .get(&scope, "expired-disabled-server")
        .await
        .expect("get")
        .expect(
            "a Disabled row must survive delete_expired even past its own expires_at — sweeping \
             it would un-mask the parent scope a paused server is masking",
        );
    assert_eq!(
        surviving_disabled.visibility,
        Visibility::Disabled,
        "the surviving row must still be disabled, not some other row"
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
        read_only: false,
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
/// `url`/`headers`, which is what `register_scoped` *permits* for one (see
/// `synapse_mcp::registry::McpRegistry::register_scoped`), though not what a
/// deregistration writes: `deregister_scoped` copies the replaced entry's
/// real `url`/`policy`/`headers` forward, so most tombstones in a live store
/// carry a credential rather than an empty string. The empty shape is used
/// here because it is the one a backend is most likely to mishandle, not
/// because it is the common one — round-trips as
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
        read_only: false,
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

// --- `Visibility::Disabled`: a reversible pause that keeps its credential. ---

/// A `Visibility::Disabled` row round-trips as `Some(registration)` with
/// `visibility == Visibility::Disabled` **and its `headers` intact**, and a
/// later `upsert` can return it to `Visibility::Visible`.
///
/// The retained credential is the whole point, and it is what separates this
/// state from a `Shadowed` tombstone: a tombstone's `url`/`headers` are
/// deliberately empty and never read back, so a backend could blank them (or
/// skip persisting them) without any case above noticing. A `Disabled` row
/// exists precisely so a customer can pause an MCP server and switch it back
/// on later without re-supplying the key, which means the `headers` column
/// has to survive the disable. Both halves are asserted: the disable keeps
/// the header, and the re-enable produces a row equal in every field to the
/// one that was paused.
///
/// `list_for_scope` is checked for the same reason it is checked for a
/// tombstone: "disabled" reads even more like "hide this from listings" than
/// "shadowed" does, and a backend that filtered it out of the admin/replica
/// enumeration path would make a paused server look deleted — and, worse,
/// make a `hydrate` over `list_all` see no row at all where the mask used to
/// be.
pub async fn a_disabled_visibility_round_trips_and_retains_its_headers(
    store: Arc<dyn RegistrationStore>,
) {
    let scope = McpScope::tenant("conformance-disabled-tenant");
    let name = "pausable-server";
    let visible = sample_registration(scope.clone(), name, "https://pausable.internal/mcp");

    store.upsert(&visible).await.expect("upsert visible");

    let disabled = ScopedRegistration {
        visibility: Visibility::Disabled,
        ..visible.clone()
    };
    store.upsert(&disabled).await.expect("upsert disabled");

    let paused = store
        .get(&scope, name)
        .await
        .expect("get")
        .expect("a Disabled row is a present row, not an absent one — get must return Some");
    assert_eq!(
        paused.visibility,
        Visibility::Disabled,
        "the disabled state must round-trip as its own visibility, neither collapsed to \
         Visible nor laundered into a Shadowed tombstone"
    );
    assert_eq!(
        paused.url, visible.url,
        "a Disabled row keeps its url — unlike a tombstone, it is meant to be switched back on"
    );
    assert_eq!(
        paused.headers, visible.headers,
        "a Disabled row keeps its headers: pausing a server must not cost the customer the \
         credential they would need to re-enable it"
    );
    assert_eq!(
        paused.policy, visible.policy,
        "a Disabled row keeps its policy for the same reason it keeps its headers"
    );

    let listing = store
        .list_for_scope(&scope, 100, None)
        .await
        .expect("list_for_scope must succeed with a disabled row present");
    assert!(
        listing
            .iter()
            .any(|r| r.name == name && r.visibility == Visibility::Disabled),
        "list_for_scope must surface a Disabled row, not filter it out of the result: {listing:?}"
    );

    store
        .upsert(&visible)
        .await
        .expect("upsert visible again — re-enabling is an ordinary upsert");

    let reenabled = store
        .get(&scope, name)
        .await
        .expect("get")
        .expect("the re-enabled row must exist");
    assert_eq!(
        reenabled.visibility,
        Visibility::Visible,
        "disabling must be reversible: a later upsert returns the row to Visible"
    );
    assert_eq!(
        reenabled.headers, visible.headers,
        "and the re-enabled row carries the same headers it was paused with"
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
        read_only: false,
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

// --- Values at the edge of what a backend's own encoding can represent. ---

/// A far-future `expires_at` — past the year a fixed-width textual encoding
/// of an instant can represent — must leave the row **readable** and must
/// not be mistaken for an already-expired one.
///
/// Every other case in this suite writes `expires_at` as `now ± 3600s`,
/// which is exactly why a defect sitting above year 9999 passed all of
/// them. `to_rfc3339_opts` — the encoding both in-tree durable backends use
/// — is fixed-width and zero-padded only for years `0000..=9999`; above
/// that it emits a `+`-prefixed, variable-width year
/// (`+11533-08-12T20:48:44.000000000Z`) that strict RFC3339 parsing then
/// refuses to read back. Two separate guarantees break at once when that
/// happens, and this case pins both:
///
/// - **The row must still decode.** A backend that writes a value its own
///   reader rejects has created a row that no `get` and no
///   [`RegistrationStore::list_all`] can return — and `list_all` is the
///   boot path (`synapse_mcp::registry::McpRegistry::hydrate`), so one such
///   row can stop a whole fleet of replicas starting. A backend whose
///   encoding cannot represent the value must clamp it to the latest
///   instant it *can* represent (see
///   [`crate::types::max_representable_expiry`]), never persist something
///   it can no longer read.
/// - **The sweep must not take it.** [`RegistrationStore::delete_expired`]
///   is free to compare `expires_at` in its stored representation, which
///   only agrees with chronological ordering while every stored value is
///   the same shape: `'+'` is `0x2B` and sorts *below* `'2'`, so a
///   `+11533-…` row compares as older than a present-day `now` and gets
///   deleted as though it had expired — silently destroying a live
///   registration.
///
/// An in-memory backend that holds the instant natively passes this case
/// unchanged; the point of the case is that a *textual* backend must reach
/// the same answer.
pub async fn a_far_future_expires_at_stays_readable_and_survives_the_sweep(
    store: Arc<dyn RegistrationStore>,
) {
    let scope = McpScope::tenant("conformance-far-future-tenant");
    let now = Utc::now();
    let far_future = NaiveDate::from_ymd_opt(11533, 8, 12)
        .and_then(|d| d.and_hms_opt(20, 48, 44))
        .map(|dt| dt.and_utc())
        .expect("11533-08-12T20:48:44Z is a valid instant");

    let reg = ScopedRegistration {
        expires_at: Some(far_future),
        ..sample_registration(
            scope.clone(),
            "far-future-server",
            "https://far-future.internal/mcp",
        )
    };
    store
        .upsert(&reg)
        .await
        .expect("upsert must accept a far-future expires_at");

    let fetched = store
        .get(&scope, "far-future-server")
        .await
        .expect(
            "get must not fail on a far-future expires_at — a backend whose encoding cannot \
             represent the value must clamp it on the way in, never write a row its own reader \
             rejects",
        )
        .expect("the row must still exist after upserting a far-future expires_at");
    let fetched_expiry = fetched
        .expires_at
        .expect("a far-future expires_at must not round-trip as None");
    assert!(
        fetched_expiry > now,
        "a far-future expires_at must still read back as being in the future, not as an \
         already-expired instant: got {fetched_expiry:?} against a now of {now:?}"
    );

    let rows = store.list_all().await.expect(
        "list_all must not fail because one row holds a far-future expires_at — this is the \
         boot-time hydration path, and failing it stops every replica starting",
    );
    assert!(
        rows.iter()
            .any(|r| r.scope == scope && r.name == "far-future-server"),
        "list_all must surface the far-future row, not silently omit it: {rows:?}"
    );

    store
        .delete_expired(now)
        .await
        .expect("delete_expired must succeed");
    assert!(
        store
            .get(&scope, "far-future-server")
            .await
            .expect("get after delete_expired")
            .is_some(),
        "delete_expired(now) must never remove a row expiring far in the future — a backend \
         comparing a variable-width encoding as text would sweep it, since '+' sorts below any \
         digit"
    );
}

/// `policy: None` and an **empty** `headers` map round-trip as `None` and
/// empty — not as `Some("")` and not as a populated map.
///
/// Every other case in this suite builds its rows through
/// `sample_registration`, which always sets `policy: Some("strict-tools")`
/// and a one-entry `headers` map, so neither absent value was ever
/// exercised: a backend that encoded a missing policy as `''` (which
/// `col_to_scope_part`'s own sentinel convention would make a tempting
/// choice) or that skipped writing an empty `headers` map altogether would
/// have passed the whole suite.
pub async fn an_absent_policy_and_an_empty_headers_map_round_trip(
    store: Arc<dyn RegistrationStore>,
) {
    let scope = McpScope::tenant("conformance-empty-optional-fields-tenant");
    let reg = ScopedRegistration {
        scope: scope.clone(),
        name: "empty-optional-fields-server".to_string(),
        url: "https://empty-optional-fields.internal/mcp".to_string(),
        policy: None,
        read_only: false,
        headers: HashMap::new(),
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: None,
    };
    store
        .upsert(&reg)
        .await
        .expect("upsert with no policy and no headers");

    let fetched = store
        .get(&scope, "empty-optional-fields-server")
        .await
        .expect("get")
        .expect("row must exist after upsert");
    assert_eq!(
        fetched.policy, None,
        "an absent policy must round-trip as None, never as Some(\"\")"
    );
    assert!(
        fetched.headers.is_empty(),
        "an empty headers map must round-trip empty, not populated: {:?}",
        fetched.headers
    );
}

/// A `headers` map round-trips **whatever form the backend stores it in**,
/// including entries chosen to break a careless encoding.
///
/// This exists because a backend is free to transform this one column —
/// `synapse-gateway`'s two durable backends encrypt it at rest when
/// `SYNAPSE_REGISTRY_ENCRYPTION_KEY` is configured, writing a
/// `v1:`-prefixed value instead of the JSON object they otherwise write —
/// and every other case in this suite writes one header with an
/// unremarkable ASCII name and value, so none of them could tell a faithful
/// encoding from one that happened to survive easy input.
///
/// The entry that reads `v1:…` is here for that property — a form marker
/// belongs to how the *column* was written and must never be inferred from
/// anything inside a header value — but **be precise about what this case
/// can and cannot prove**. A backend that sniffed for its marker anywhere
/// in the column rather than at its start is caught here only while the
/// backend under test is *unkeyed*: with a key configured the column is
/// `v1:<ciphertext>` whatever the values are, so this value sits inside the
/// ciphertext and never reaches the discriminator, and the keyed run
/// survives that mutation. The guarantee is held directly, with a key set,
/// by `synapse-gateway`'s own
/// `a_header_value_that_reads_like_the_form_marker_is_still_plaintext_data`
/// unit assertion; this case is the unkeyed half, not the whole of it.
///
/// The remaining entries are unconditionally load-bearing, and cover what
/// any column encoding can get wrong: an empty value (distinct from an
/// absent entry), non-ASCII bytes, JSON's own metacharacters, and a value
/// long enough that a fixed-width column or a truncating encode would
/// show.
pub async fn a_header_map_with_awkward_names_and_values_round_trips(
    store: Arc<dyn RegistrationStore>,
) {
    let scope = McpScope::tenant("conformance-awkward-headers-tenant");
    let headers = HashMap::from([
        (
            "Authorization".to_string(),
            "Bearer v1:looks-like-a-form-marker".to_string(),
        ),
        ("X-Empty-Value".to_string(), String::new()),
        ("X-Unicode".to_string(), "ünïcøde-ペイロード".to_string()),
        (
            "X-Metacharacters".to_string(),
            "a \"quoted\" value, a \\ backslash and a \n newline".to_string(),
        ),
        ("X-Long".to_string(), "t".repeat(4096)),
    ]);
    let reg = ScopedRegistration {
        scope: scope.clone(),
        name: "awkward-headers-server".to_string(),
        url: "https://awkward-headers.internal/mcp".to_string(),
        policy: Some("strict-tools".to_string()),
        read_only: false,
        headers: headers.clone(),
        visibility: Visibility::Visible,
        source: RegistrationSource::Runtime,
        expires_at: None,
    };
    store
        .upsert(&reg)
        .await
        .expect("upsert with awkward header names and values");

    let fetched = store
        .get(&scope, "awkward-headers-server")
        .await
        .expect("get")
        .expect("row must exist after upsert");

    // Compared key by key, and by count, rather than only as whole maps, so
    // a failure names which entry the encoding mangled instead of printing
    // two redacted maps that cannot be told apart (`ScopedRegistration`'s
    // `Debug` renders every value as `[REDACTED]`).
    headers.iter().for_each(|(name, value)| {
        assert_eq!(
            fetched.headers.get(name),
            Some(value),
            "header {name:?} must round-trip through whatever form the backend stores \
             (length {} in, {:?} out)",
            value.len(),
            fetched.headers.get(name).map(String::len)
        );
    });
    assert_eq!(
        fetched.headers.len(),
        headers.len(),
        "the stored map must hold exactly the entries written, no more"
    );
}

/// A `read_only: true` registration keeps that flag at **every** visibility,
/// and all three read paths report it as faithfully as `get` does.
///
/// Two things make this worth a case of its own rather than one more
/// assertion on the round-trip case:
///
/// - **Visibility.** A `Visibility::Disabled` pause and a
///   `Visibility::Shadowed` tombstone are the two states whose whole purpose
///   is to carry a row's content forward while it does not serve —
///   `deregister_scoped` copies `url`, `policy` and `headers` into its
///   tombstone, and a pause stores all three exactly as a live row does. A
///   flag that silently reset on either would make a resumed server differ
///   from the one the tenant paused.
/// - **Read path.** `get`, `list_for_scope` and `list_all` decode rows
///   through the same `row_to_registration` in both durable backends today,
///   but nothing in the trait requires that, and `list_all` in particular
///   is the path `hydrate` boots from. Asserting through all three is what
///   makes "the flag survives a restart" evidence rather than inference.
/// - **Both directions.** Every case carries a `false` twin alongside its
///   `true` row. Without one, a backend that bound a literal `TRUE` — or
///   ignored the field and happened to default it — would satisfy the whole
///   suite, since no other case asserts anything about `false`. The twin is
///   what makes this a round-trip rather than a one-way check.
pub async fn a_read_only_flag_round_trips_at_every_visibility(store: Arc<dyn RegistrationStore>) {
    let scope = McpScope::tenant("conformance-read-only-tenant");
    let cases = [
        ("read-only-visible", Visibility::Visible),
        ("read-only-disabled", Visibility::Disabled),
        ("read-only-shadowed", Visibility::Shadowed),
    ];

    let row = |name: &str, visibility: &Visibility, read_only: bool| ScopedRegistration {
        scope: scope.clone(),
        name: name.to_string(),
        url: format!("https://{name}.internal/mcp"),
        policy: None,
        read_only,
        headers: HashMap::new(),
        visibility: visibility.clone(),
        source: RegistrationSource::Runtime,
        expires_at: None,
    };
    let twin = |name: &str| format!("{name}-read-write");

    for (name, visibility) in &cases {
        store
            .upsert(&row(name, visibility, true))
            .await
            .expect("upsert a read-only row");
        store
            .upsert(&row(&twin(name), visibility, false))
            .await
            .expect("upsert its read-write twin");

        let fetched = store
            .get(&scope, name)
            .await
            .expect("get")
            .expect("row must exist after upsert");
        assert!(
            fetched.read_only,
            "read_only must survive `get` at visibility {visibility:?}"
        );
        assert!(
            !store
                .get(&scope, &twin(name))
                .await
                .expect("get the twin")
                .expect("the twin must exist after upsert")
                .read_only,
            "and a row written read-write must not come back read-only at visibility \
             {visibility:?} — a backend binding a literal TRUE would pass every other assertion \
             in this suite"
        );
    }

    // One `list_for_scope` page covers all six rows: the scope holds exactly
    // these, so an omission shows as a missing name rather than being paged
    // past.
    let listed = store
        .list_for_scope(&scope, 16, None)
        .await
        .expect("list_for_scope");
    for (name, visibility) in &cases {
        let found = |wanted: &str| {
            listed
                .iter()
                .find(|r| r.name == wanted)
                .unwrap_or_else(|| {
                    panic!("{wanted} must appear in list_for_scope at {visibility:?}")
                })
                .read_only
        };
        assert!(
            found(name),
            "read_only must survive `list_for_scope` at visibility {visibility:?}"
        );
        assert!(
            !found(&twin(name)),
            "and a read-write row must not become read-only across `list_for_scope` at \
             visibility {visibility:?}"
        );
    }

    let all = store.list_all().await.expect("list_all");
    for (name, visibility) in &cases {
        let found = |wanted: &str| {
            all.iter()
                .find(|r| r.scope == scope && r.name == wanted)
                .unwrap_or_else(|| panic!("{wanted} must appear in list_all at {visibility:?}"))
                .read_only
        };
        assert!(
            found(name),
            "read_only must survive `list_all` at visibility {visibility:?} — this is the path \
             `hydrate` boots from, so a false here is a flag lost across a restart"
        );
        assert!(
            !found(&twin(name)),
            "and a read-write row must not become read-only across `list_all` at visibility \
             {visibility:?}"
        );
    }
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
    a_disabled_visibility_round_trips_and_retains_its_headers(Arc::clone(&store)).await;
    upsert_rejects_a_scope_with_workspace_but_no_tenant(Arc::clone(&store)).await;
    upsert_rejects_an_empty_string_tenant_or_workspace_component(Arc::clone(&store)).await;
    list_all_returns_every_row_at_every_scope(Arc::clone(&store)).await;
    an_absent_policy_and_an_empty_headers_map_round_trip(Arc::clone(&store)).await;
    a_header_map_with_awkward_names_and_values_round_trips(Arc::clone(&store)).await;
    a_read_only_flag_round_trips_at_every_visibility(Arc::clone(&store)).await;
    // Last, deliberately: this is the only case that calls `delete_expired`
    // besides `delete_expired_removes_only_rows_past_now`, and the suite
    // shares one store across every case — running it at the end keeps its
    // sweep from reaching a row a later case still depends on.
    a_far_future_expires_at_stays_readable_and_survives_the_sweep(store).await;
}
