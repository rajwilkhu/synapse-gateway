use chrono::{DateTime, Utc};
use std::collections::HashMap;

/// Visibility state of a scoped registration.
#[derive(Clone, PartialEq, Debug)]
pub enum Visibility {
    Visible,
    Shadowed,
}

/// Origin of an upstream MCP server registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationSource {
    Runtime,
    Declarative,
}

/// Scope of an MCP server registration: fleet-wide, tenant-scoped, or workspace-scoped.
#[derive(Clone, PartialEq, Eq)]
pub struct McpScope {
    pub tenant: Option<String>,
    pub workspace: Option<String>,
}

impl McpScope {
    /// Create a fleet-wide scope (no tenant, no workspace).
    pub fn fleet() -> Self {
        Self {
            tenant: None,
            workspace: None,
        }
    }

    /// Create a tenant-scoped registration.
    pub fn tenant(tenant: &str) -> Self {
        Self {
            tenant: Some(tenant.to_string()),
            workspace: None,
        }
    }

    /// Create a workspace-scoped registration within a tenant.
    pub fn workspace(tenant: &str, workspace: &str) -> Self {
        Self {
            tenant: Some(tenant.to_string()),
            workspace: Some(workspace.to_string()),
        }
    }

    /// Return specificity: 0 for fleet, 1 for tenant, 2 for workspace.
    /// Returns 255 for invalid scope (workspace without tenant), which may occur
    /// if the struct is constructed directly with public fields (e.g., from persisted data).
    pub fn specificity(&self) -> u8 {
        match (&self.tenant, &self.workspace) {
            (None, None) => 0,
            (Some(_), None) => 1,
            (Some(_), Some(_)) => 2,
            (None, Some(_)) => 255, // Invalid state: workspace without tenant
        }
    }
}

impl std::fmt::Debug for McpScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.tenant, &self.workspace) {
            (None, None) => f.write_str("McpScope::fleet()"),
            (Some(t), None) => f.write_fmt(format_args!("McpScope::tenant({t:?})")),
            (Some(t), Some(w)) => f.write_fmt(format_args!("McpScope::workspace({t:?}, {w:?})")),
            (None, Some(_)) => f.write_str("McpScope(INVALID)"),
        }
    }
}

/// Redacted headers for Debug formatting, hiding sensitive credential values.
struct RedactedHeaders<'a>(&'a HashMap<String, String>);

impl std::fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut keys: Vec<&str> = self.0.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut map = f.debug_map();
        for key in keys {
            map.entry(&key, &"[REDACTED]");
        }
        map.finish()
    }
}

/// A scoped MCP server registration with governance metadata.
#[derive(Clone)]
pub struct ScopedRegistration {
    pub scope: McpScope,
    pub name: String,
    pub url: String,
    pub policy: Option<String>,
    pub headers: HashMap<String, String>,
    pub visibility: Visibility,
    pub source: RegistrationSource,
    pub expires_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for ScopedRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedRegistration")
            .field("scope", &self.scope)
            .field("name", &self.name)
            .field("url", &self.url)
            .field("policy", &self.policy)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("visibility", &self.visibility)
            .field("source", &self.source)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specificity_orders_fleet_below_tenant_below_workspace() {
        assert!(McpScope::fleet().specificity() < McpScope::tenant("acme").specificity());
        assert!(
            McpScope::tenant("acme").specificity()
                < McpScope::workspace("acme", "finance").specificity()
        );
    }

    #[test]
    fn a_workspace_scope_always_carries_its_tenant() {
        let scope = McpScope::workspace("acme", "finance");
        assert_eq!(scope.tenant, Some("acme".to_string()));
        assert_eq!(scope.workspace, Some("finance".to_string()));
    }

    #[test]
    fn debug_redacts_headers() {
        let mut headers = HashMap::new();
        headers.insert("authorization".to_string(), "Bearer hunter2".to_string());
        headers.insert("x-api-key".to_string(), "secret-key-value".to_string());

        let reg = ScopedRegistration {
            scope: McpScope::fleet(),
            name: "test-server".to_string(),
            url: "https://example.com".to_string(),
            policy: None,
            headers,
            visibility: Visibility::Visible,
            source: RegistrationSource::Runtime,
            expires_at: None,
        };

        let debug_str = format!("{:?}", reg);

        // Verify that the debug output does NOT contain the sensitive values
        assert!(!debug_str.contains("hunter2"));
        assert!(!debug_str.contains("secret-key-value"));

        // Verify that the debug output contains the header names and redaction marker
        assert!(debug_str.contains("authorization"));
        assert!(debug_str.contains("[REDACTED]"));
    }

    #[test]
    fn fleet_scope_has_zero_specificity() {
        assert_eq!(McpScope::fleet().specificity(), 0);
    }

    #[test]
    fn tenant_scope_has_one_specificity() {
        assert_eq!(McpScope::tenant("acme").specificity(), 1);
    }

    #[test]
    fn workspace_scope_has_two_specificity() {
        assert_eq!(McpScope::workspace("acme", "finance").specificity(), 2);
    }

    #[test]
    fn visibility_derives_clone_and_partialeq() {
        let v1 = Visibility::Visible;
        let v2 = v1.clone();
        assert_eq!(v1, v2);

        assert_ne!(Visibility::Visible, Visibility::Shadowed);
    }

    #[test]
    fn registration_source_derives_clone_copy_partialeq_eq() {
        let rs1 = RegistrationSource::Runtime;
        let rs2 = rs1; // Copy
        assert_eq!(rs1, rs2);

        assert_ne!(RegistrationSource::Runtime, RegistrationSource::Declarative);
    }

    #[test]
    fn specificity_returns_gracefully_on_invalid_scope() {
        // Even though the constructor methods prevent this state, public fields allow
        // struct-literal construction (needed for DB row mapping in later tasks).
        // specificity() should degrade gracefully, not panic.
        let invalid = McpScope {
            tenant: None,
            workspace: Some("finance".to_string()),
        };
        // Should not panic; returns 255 for invalid state
        assert_eq!(invalid.specificity(), 255);
    }
}
