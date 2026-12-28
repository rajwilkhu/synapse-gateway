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

pub use types::{McpScope, RegistrationSource, ScopedRegistration, Visibility};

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
    async fn upsert(&self, reg: &ScopedRegistration) -> Result<(), RegistrationStoreError>;

    /// Fetch the row at exactly `(scope, name)`, or `None` if no row
    /// exists there.
    ///
    /// A `Visibility::Shadowed` tombstone is a present row, not an absent
    /// one: `get` on a tombstoned `(scope, name)` returns
    /// `Some(registration)` with `visibility == Visibility::Shadowed`,
    /// distinct from the `None` a truly unregistered `(scope, name)`
    /// returns.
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
    /// **A `Visibility::Shadowed` row is never deleted by this method,
    /// regardless of its `expires_at`.** A tombstone is never read back out
    /// by resolution — only its presence (not its content or expiry)
    /// matters to a caller walking a scope's ancestor chain — so an expired
    /// tombstone is not "cleanup due," the way an expired `Visible` row is.
    /// Deleting one anyway would let a restart, or a later replica's
    /// hydrate, see no row at all where the tombstone used to be and fall
    /// through to a differently-credentialed parent scope — exactly what a
    /// tombstone exists to prevent. Every in-tree caller that creates a
    /// tombstone (`synapse_mcp::registry::McpRegistry::deregister_scoped`)
    /// already persists it with `expires_at: None`, so this exclusion is a
    /// second, independent guard against the same failure mode — belt and
    /// braces for a tombstone written by a caller or an older build that
    /// did not.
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
    ///
    /// Ordering is unspecified beyond being stable for a given backend
    /// (the in-tree backends sort ascending by `(tenant, workspace,
    /// name)`). There is no keyset cursor: hydration reads the whole table
    /// once at boot rather than paging through it the way an
    /// admin-facing listing (`list_for_scope`) must.
    async fn list_all(&self) -> Result<Vec<ScopedRegistration>, RegistrationStoreError>;
}
