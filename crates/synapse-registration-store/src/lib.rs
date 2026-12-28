//! Tenant-scoped MCP server registration types and store contract.
//!
//! This crate defines the types for managing MCP server registrations scoped to
//! fleets, tenants, or workspaces: `McpScope`, `ScopedRegistration`, `Visibility`,
//! and `RegistrationSource`. Backend implementations (SQLite, Postgres, and any
//! third party's own) live in separate crates.

pub mod types;

pub use types::{McpScope, RegistrationSource, ScopedRegistration, Visibility};
