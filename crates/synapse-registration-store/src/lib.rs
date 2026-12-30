//! Tenant-scoped MCP server registration types and store contract.
//!
//! This crate defines the types for managing MCP server registrations scoped to
//! fleets, tenants, or workspaces: `McpScope`, `ScopedRegistration`, `Visibility`,
//! and `RegistrationSource`; and the trait `RegistrationStore` that persists them.
//! Backend implementations (SQLite, Postgres, and any third party's own) live in
//! separate crates and must respect the guarantees that `RegistrationStore`
//! documents. The one exception is `MemoryRegistrationStore`, behind the
//! `conformance` feature: it is the reference backend the conformance suite is
//! proven against first.
//!
//! The `conformance` feature gates `conformance::run_conformance_suite` and
//! `memory::MemoryRegistrationStore`, along with the `tokio`/`parking_lot`
//! dependencies they need, so that depending on this crate for just the trait and
//! types (the normal case for a backend implementer) pulls in nothing beyond
//! `async-trait`, `serde`, `chrono`, and `thiserror`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use thiserror::Error;

#[cfg(feature = "conformance")]
pub mod conformance;
#[cfg(feature = "conformance")]
pub mod memory;
pub mod types;

pub use types::{
    clamp_expiry, max_representable_expiry, min_representable_expiry, McpScope, RegistrationSource,
    ScopedRegistration, Visibility,
};

/// Failure modes a `RegistrationStore` backend can report.
#[derive(Debug, Error)]
pub enum RegistrationStoreError {
    /// A backend-specific failure (connection, I/O, serialization, ...).
    #[error("backend error: {0}")]
    Backend(String),

    /// `upsert` was called with a scope [`McpScope::validate`] rejects:
    /// either `tenant: None, workspace: Some(_)` (`specificity()` returns
    /// `None` for this shape — the registry itself rejects it at
    /// registration, see `synapse_mcp::registry::McpRegistry::register_scoped`,
    /// and a store that persisted it anyway would let a row exist that no
    /// lookup, which always walks a scope's valid ancestor chain, could
    /// ever reach), or a `tenant`/`workspace` that is `Some(String::new())`
    /// — see [`McpScope::validate`]'s doc for why an empty identity string
    /// must be rejected rather than stored.
    #[error("invalid scope: a workspace scope must carry a tenant, and tenant/workspace must not be an empty string")]
    InvalidScope,
}

/// Trait to persist and read tenant-scoped MCP server registrations.
///
/// Implementations must be `Send + Sync` so they can be wrapped in
/// `Arc<dyn RegistrationStore>` and shared across async tasks.
///
/// A backend is chosen by callers at startup and held for the lifetime of the
/// program; the trait is not dynamically switchable at runtime.
///
/// Every method here is scope-**exact**: none of them walk a scope's
/// ancestor chain (workspace → tenant → fleet) the way
/// `synapse_mcp::registry::McpRegistry::resolve_scoped_at` does. Chain
/// resolution is a caller-side concern layered on top of this trait, not
/// something a backend implements — `get`/`list_for_scope`/`delete` must
/// only ever see or touch the single scope they were asked about.
#[async_trait]
pub trait RegistrationStore: Send + Sync {
    /// Insert or replace the row at `reg.scope`/`reg.name` (an upsert, not
    /// a create-or-fail): registering the same `(scope, name)` pair again
    /// hot-swaps the prior row's content rather than erroring or
    /// duplicating it.
    ///
    /// Fails with [`RegistrationStoreError::InvalidScope`] — without
    /// persisting anything — when `reg.scope.validate()` rejects it: either
    /// the invalid scope shape (`tenant: None, workspace: Some(_)`) or an
    /// empty-string `tenant`/`workspace` component; see
    /// [`McpScope::validate`]'s doc for why. Every backend must call
    /// `validate()` before encoding the scope into its own storage format,
    /// not just check `specificity()` — `specificity()` alone reports
    /// `Some(2)` for `(Some(String::new()), Some("finance"))`, which is
    /// exactly the empty-tenant case this must reject.
    /// `reg.url`/`reg.headers` are otherwise stored as given: URL and
    /// header validation (and the exemption for a `Visibility::Shadowed`
    /// tombstone, whose `url`/`headers` are deliberately unvalidated and
    /// possibly empty) is the registry's concern, not this trait's.
    ///
    /// A backend must store `reg.url`/`reg.policy`/`reg.headers` for a
    /// [`Visibility::Disabled`] row exactly as it does for a `Visible` one.
    /// A disabled row is a paused registration, not a tombstone: it is
    /// returned to `Visible` by a later `upsert`, and the credential it
    /// carries is what makes that possible without the caller re-supplying
    /// a key. Blanking those fields for any non-`Visible` row — the natural
    /// generalisation from how a tombstone is stored — loses the customer's
    /// credential.
    ///
    /// `upsert` is also how a disabled row is re-enabled: there is no
    /// separate visibility-flip operation on this trait, and none is
    /// needed, since an upsert of the same `(scope, name)` hot-swaps the
    /// row's content.
    async fn upsert(&self, reg: &ScopedRegistration) -> Result<(), RegistrationStoreError>;

    /// Fetch the row at exactly `(scope, name)`, or `None` if no row
    /// exists there.
    ///
    /// A `Visibility::Shadowed` tombstone is a present row, not an absent
    /// one: `get` on a tombstoned `(scope, name)` returns
    /// `Some(registration)` with `visibility == Visibility::Shadowed`,
    /// distinct from the `None` a truly unregistered `(scope, name)`
    /// returns. The same holds for a [`Visibility::Disabled`] row, which
    /// additionally comes back with the `url`/`policy`/`headers` it was
    /// paused with — reading those back is how a caller re-enables it.
    async fn get(
        &self,
        scope: &McpScope,
        name: &str,
    ) -> Result<Option<ScopedRegistration>, RegistrationStoreError>;

    /// List the rows registered at exactly `scope` — never a sibling
    /// scope, a descendant workspace's, or an ancestor's — ordered
    /// ascending by `name`.
    ///
    /// `after` is an exclusive keyset cursor on `name`: when `Some(cursor)`,
    /// only rows with `name > cursor` are returned, so the row named
    /// `cursor` itself never reappears on the next page. `limit` caps the
    /// number of rows returned.
    ///
    /// **"Ascending by `name`" means ascending under the backend's own
    /// string collation, which this trait deliberately does not pin.** The
    /// cross-backend guarantee is the narrower one that pagination actually
    /// needs: the ordering is *total and stable* for a given backend, and
    /// `after`'s `name > cursor` comparison uses that same ordering, so
    /// successive pages neither skip nor repeat a row. The two in-tree
    /// backends genuinely differ on inputs where collation shows: SQLite's
    /// default `BINARY` collation is byte-ordinal (`'B'` `0x42` before
    /// `'a'` `0x61`), while a Postgres `text` column orders by its
    /// database's locale collation, which typically interleaves case
    /// (`'a'`, `'A'`, `'b'`, `'B'`). A caller that needs one specific order
    /// across backends must sort the result itself; the conformance suite's
    /// pagination case therefore uses digit-suffixed names
    /// (`server-00`…`server-04`), which order identically under every
    /// collation, rather than asserting an order the trait does not
    /// promise.
    async fn list_for_scope(
        &self,
        scope: &McpScope,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<ScopedRegistration>, RegistrationStoreError>;

    /// Delete the row at exactly `(scope, name)`.
    ///
    /// Returns `Ok(true)` if a row was actually removed, `Ok(false)` if no
    /// row existed there — an absent row is an ordinary, expected outcome,
    /// never an error.
    async fn delete(&self, scope: &McpScope, name: &str) -> Result<bool, RegistrationStoreError>;

    /// Delete every row (at any scope) whose `expires_at` is `Some(t)` with
    /// `t <= now`. A row with `expires_at: None` never expires and is
    /// never touched by this method.
    ///
    /// **A row whose `visibility` masks its parent scope — a
    /// `Visibility::Shadowed` tombstone or a `Visibility::Disabled` pause,
    /// exactly the set [`Visibility::is_expiry_exempt`] names — is never
    /// deleted by this method, regardless of its `expires_at`.** A masking
    /// row is never read back out by resolution — only its presence (not
    /// its content or expiry) matters to a caller walking a scope's
    /// ancestor chain — so an expired one is not "cleanup due," the way an
    /// expired `Visible` row is. Deleting one anyway would let a restart, or
    /// a later replica's hydrate, see no row at all where the mask used to
    /// be and fall through to a differently-credentialed parent scope —
    /// exactly what the mask exists to prevent.
    ///
    /// For **both** masking states this is now belt and braces as far as
    /// the in-tree writers go, and a backend must still not rely on that.
    /// Every in-tree caller that creates a tombstone
    /// (`synapse_mcp::registry::McpRegistry::deregister_scoped`) persists it
    /// with `expires_at: None`, and the only in-tree writer of a
    /// `Visibility::Disabled` row (the tenant-facing
    /// `PUT /mcp/servers/{name}`) clears it for the same reasons. What keeps
    /// the exclusion load-bearing rather than decorative is everything
    /// those two do not cover: a row written by an **older build** before
    /// either rule existed, and any **direct caller of this trait** —
    /// `upsert` takes the `ScopedRegistration` it is given verbatim, so a
    /// masking row carrying a live or already-elapsed TTL is a shape a
    /// conforming backend must expect to be handed and must refuse to
    /// sweep.
    ///
    /// Returns the number of rows removed.
    async fn delete_expired(&self, now: DateTime<Utc>) -> Result<u64, RegistrationStoreError>;

    /// List every row in the store, at every scope — the one deliberately
    /// unscoped *read*, mirroring [`RegistrationStore::delete_expired`]'s
    /// own unscoped *write*. Every other read on this trait is scope-exact
    /// by design (see this trait's own doc); this method exists only
    /// because `synapse_mcp::registry::McpRegistry::hydrate` must load
    /// every persisted row back into memory at boot, across every tenant
    /// and workspace a fresh process — or a second replica — has never
    /// seen before, not just a scope a caller already knows to ask about.
    /// `McpRegistry::resync` then re-reads it, periodically, for the same
    /// reason applied to a *running* replica: a registration made
    /// elsewhere is at a scope this process has no reason to ask about by
    /// name. A backend may therefore be called here repeatedly for the
    /// life of the process, not once at startup.
    ///
    /// Ordering is unspecified beyond being stable for a given backend
    /// (the in-tree backends sort ascending by `(tenant, workspace,
    /// name)`). There is no keyset cursor: both callers read the whole
    /// table in one call rather than paging through it the way an
    /// admin-facing listing (`list_for_scope`) must.
    ///
    /// **A backend may cap how many rows it returns, and may omit a row it
    /// could not decode — neither is an error.** Both exist because this
    /// read is on the *boot* path and its input is tenant-driven:
    ///
    /// - A cap bounds what one tenant's unbounded `POST`/`DELETE` history
    ///   (self-service registration is not rate-limited or capped per
    ///   scope, and every `DELETE` leaves a permanent tombstone) can make
    ///   every replica allocate at startup — and, with a periodic re-sync
    ///   configured, on every tick thereafter. The in-tree backends cap at
    ///   50_000 rows and warn when they hit it; a caller should surface that
    ///   truncation more loudly than a log line, since a replica missing
    ///   some registrations otherwise looks healthy (`synapse-gateway`
    ///   records `synapse_registry_list_all_truncated_total`, counting the
    ///   read at boot as well as each re-sync's, since the boot read is the
    ///   only one when no re-sync is configured).
    /// - An undecodable row is logged (naming its tenant, workspace and
    ///   name) and skipped rather than returned as `Err`, because an `Err`
    ///   here stops a replica booting at all: a process that starts having
    ///   skipped one unreadable row beats a process that never starts. A
    ///   *connection or query* failure is still an `Err`, and callers are
    ///   expected to keep treating that as fatal.
    ///
    /// Both are specific to this unscoped read. The scope-exact reads
    /// ([`RegistrationStore::get`], [`RegistrationStore::list_for_scope`])
    /// stay strict: there the caller named what it wanted, and reporting
    /// the failure beats quietly answering "no such row".
    async fn list_all(&self) -> Result<Vec<ScopedRegistration>, RegistrationStoreError>;
}
