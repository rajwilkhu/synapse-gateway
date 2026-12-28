//! MCP registration-store backends.
//!
//! `SqliteRegistrationStore` (feature `registrations-sqlite`) and
//! `PostgresRegistrationStore` (feature `registrations-postgres`) both
//! implement `synapse_registration_store::RegistrationStore` against the
//! schema described by `migrations/0003_mcp_registrations.sql` —
//! `postgres.rs`'s module docs explain why that backend loads the same
//! migration file rather than re-implementing it inline, unlike
//! `tasks::postgres`. Neither feature is default-on, and this module
//! declares no unconditional dependency beyond
//! `synapse-registration-store`'s trait and types, so `cargo build -p
//! synapse-gateway --no-default-features` still succeeds with this module
//! compiled in (empty).
//!
//! `SqliteRegistrationStore` is meant to be proven correct by running the
//! shared conformance suite from `synapse_registration_store::conformance`
//! against it — see `tests/registration_store_conformance.rs`, which also
//! pins that `list_for_scope`'s query plan is an index range scan on
//! `(tenant, workspace, name)` with no separate sort pass, served by the
//! primary key's own index (see the migration file for why there is no
//! secondary index). `PostgresRegistrationStore`'s conformance run is
//! `#[ignore]`-gated on `SYNAPSE_TEST_POSTGRES_DSN`, matching
//! `tasks-postgres`'s precedent, since CI provides no Postgres service.
//! `synapse_registration_store::memory::MemoryRegistrationStore` (behind
//! that crate's `conformance` feature) is the reference implementation both
//! backends follow in structure and naming, exactly as
//! `tasks::sqlite::SqliteTaskStore`/`tasks::postgres::PostgresTaskStore`
//! follow `MemoryTaskStore`.
//!
//! [`connect_store`] mirrors `tasks::connect_backend`'s backend-selection
//! shape (match on a backend enum, fail naming the missing feature when the
//! match arm is compiled out), scoped down to what this task actually
//! wires: there is no fleet-wide "disabled" mode for registrations the way
//! `TasksMode` has one for tasks — a registration store, once a caller asks
//! `connect_store` for one, is not optional the way a task store can be —
//! and there is no gateway startup call site yet. Wiring `RegistryStoreConfig`
//! into `crate::config::Config`/`main.rs` (reading `SYNAPSE_REGISTRY_*` env
//! vars, the way `TasksMode`/`TaskBackend` already do for tasks) is left to
//! the task that actually needs a running registry backed by this store —
//! `config.rs` is not among this task's files, and no code here reads from
//! `crate::config::Config`.

#[cfg(feature = "registrations-postgres")]
pub mod postgres;
#[cfg(feature = "registrations-sqlite")]
pub mod sqlite;

use std::sync::Arc;

use synapse_registration_store::RegistrationStore;

/// The registration-store backend named by [`RegistryStoreConfig::backend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryBackend {
    Sqlite,
    Postgres,
}

/// What [`connect_store`] needs in order to connect: which backend, and its
/// DSN.
#[derive(Debug, Clone)]
pub struct RegistryStoreConfig {
    pub backend: RegistryBackend,
    pub dsn: String,
}

/// Connects the registration-store backend named by `cfg.backend`, failing
/// with a message naming it when this binary was not compiled with the
/// matching `registrations-*` feature.
pub async fn connect_store(
    cfg: &RegistryStoreConfig,
) -> anyhow::Result<Arc<dyn RegistrationStore>> {
    match cfg.backend {
        #[cfg(feature = "registrations-sqlite")]
        RegistryBackend::Sqlite => Ok(Arc::new(
            sqlite::SqliteRegistrationStore::connect(&cfg.dsn)
                .await
                .map_err(|e| anyhow::anyhow!("connecting registry backend sqlite: {e}"))?,
        )),
        #[cfg(not(feature = "registrations-sqlite"))]
        RegistryBackend::Sqlite => anyhow::bail!(
            "registry backend sqlite requested but this binary was not compiled with the \
             registrations-sqlite feature"
        ),
        #[cfg(feature = "registrations-postgres")]
        RegistryBackend::Postgres => Ok(Arc::new(
            postgres::PostgresRegistrationStore::connect(&cfg.dsn)
                .await
                .map_err(|e| anyhow::anyhow!("connecting registry backend postgres: {e}"))?,
        )),
        #[cfg(not(feature = "registrations-postgres"))]
        RegistryBackend::Postgres => anyhow::bail!(
            "registry backend postgres requested but this binary was not compiled with the \
             registrations-postgres feature"
        ),
    }
}

#[cfg(all(test, feature = "registrations-sqlite"))]
mod tests {
    use super::*;

    /// `connect_store` is not yet called from anywhere in this binary (no
    /// `config.rs`/`main.rs` wiring — see the module doc above), so without
    /// this test it would be entirely uncalled and untested code. Proves it
    /// actually connects the sqlite arm end to end, not just that the match
    /// compiles.
    #[tokio::test]
    async fn connect_store_connects_the_sqlite_backend() {
        let cfg = RegistryStoreConfig {
            backend: RegistryBackend::Sqlite,
            dsn: "sqlite::memory:".to_string(),
        };
        assert!(connect_store(&cfg).await.is_ok());
    }
}
