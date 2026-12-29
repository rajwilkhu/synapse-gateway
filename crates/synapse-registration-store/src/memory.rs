//! An in-process `RegistrationStore` backend.
//!
//! `MemoryRegistrationStore` satisfies every `RegistrationStore` guarantee within
//! one process: it is the reference implementation the conformance suite is proven
//! against first. It is not durable (state lives only in the process's heap), which
//! is fine — none of the guarantees are about durability.
//!
//! Every read-modify-write (`upsert`, `delete`, `delete_expired`) happens under a
//! single `parking_lot::RwLock` write-guard acquisition, with no `.await` point
//! inside the critical section. That single acquisition is what makes
//! `concurrent_upserts_of_one_scope_yield_one_row_and_one_winner` pass rather than
//! flake: two racing callers cannot both observe pre-mutation state before either
//! writes.
//!
//! The map key is a plain `(Option<String>, Option<String>, String)` tuple of
//! `(scope.tenant, scope.workspace, name)` rather than `McpScope` itself. This
//! mirrors the established precedent in `synapse_mcp::registry::McpRegistry`
//! (its own `ScopeKey`, chosen for the identical reason: so the map key is
//! `Hash`-able without extending `McpScope` — a Task 1 type this task does not
//! own — with a `Hash` derive it does not otherwise need).

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use parking_lot::RwLock;

use crate::types::McpScope;
use crate::{RegistrationStore, RegistrationStoreError, ScopedRegistration};

/// Map key mirroring `synapse_mcp::registry::ScopeKey`: `(tenant, workspace,
/// name)`. See the module doc above for why this is a plain tuple rather
/// than `McpScope` itself.
type ScopeKey = (Option<String>, Option<String>, String);

fn scope_key(scope: &McpScope, name: &str) -> ScopeKey {
    (
        scope.tenant.clone(),
        scope.workspace.clone(),
        name.to_string(),
    )
}

/// An in-process, non-durable `RegistrationStore`.
pub struct MemoryRegistrationStore {
    registrations: RwLock<HashMap<ScopeKey, ScopedRegistration>>,
}

impl MemoryRegistrationStore {
    pub fn new() -> Self {
        Self {
            registrations: RwLock::new(HashMap::new()),
        }
    }
}

impl Default for MemoryRegistrationStore {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl RegistrationStore for MemoryRegistrationStore {
    async fn upsert(&self, reg: &ScopedRegistration) -> Result<(), RegistrationStoreError> {
        reg.scope.validate()?;
        let key = scope_key(&reg.scope, &reg.name);
        self.registrations.write().insert(key, reg.clone());
        Ok(())
    }

    async fn get(
        &self,
        scope: &McpScope,
        name: &str,
    ) -> Result<Option<ScopedRegistration>, RegistrationStoreError> {
        Ok(self
            .registrations
            .read()
            .get(&scope_key(scope, name))
            .cloned())
    }

    async fn list_for_scope(
        &self,
        scope: &McpScope,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
        let registrations = self.registrations.read();
        let mut rows: Vec<&ScopedRegistration> = registrations
            .values()
            .filter(|reg| reg.scope == *scope)
            .filter(|reg| after.is_none_or(|cursor| reg.name.as_str() > cursor))
            .collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(rows.into_iter().take(limit).cloned().collect())
    }

    async fn delete(&self, scope: &McpScope, name: &str) -> Result<bool, RegistrationStoreError> {
        Ok(self
            .registrations
            .write()
            .remove(&scope_key(scope, name))
            .is_some())
    }

    async fn delete_expired(&self, now: DateTime<Utc>) -> Result<u64, RegistrationStoreError> {
        let mut registrations = self.registrations.write();
        let before = registrations.len();
        // A row that masks its parent scope — a `Shadowed` tombstone or a
        // `Disabled` pause — is never deleted here regardless of its
        // `expires_at`. See `Visibility::is_expiry_exempt` and this trait
        // method's own doc for why.
        registrations.retain(|_, reg| {
            reg.visibility.is_expiry_exempt()
                || !reg.expires_at.is_some_and(|expires_at| expires_at <= now)
        });
        Ok((before - registrations.len()) as u64)
    }

    async fn list_all(&self) -> Result<Vec<ScopedRegistration>, RegistrationStoreError> {
        let mut rows: Vec<ScopedRegistration> =
            self.registrations.read().values().cloned().collect();
        rows.sort_by(|a, b| {
            (&a.scope.tenant, &a.scope.workspace, &a.name).cmp(&(
                &b.scope.tenant,
                &b.scope.workspace,
                &b.name,
            ))
        });
        Ok(rows)
    }
}
