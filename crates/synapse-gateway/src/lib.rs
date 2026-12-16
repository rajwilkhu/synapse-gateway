//! synapse — LLM router and gateway.
#[cfg(feature = "server")]
pub mod a2a_proxy;
pub mod ai_task_type;
#[cfg(feature = "server")]
pub mod auth;
pub mod config;
pub mod embeddings;
pub mod error;
pub mod gateway;
pub mod guard;
pub mod harness_planner;
pub mod jev_hybrid;
pub mod jev_native;
pub mod ledger;
pub mod observability;
pub mod pricing;
pub mod providers;
pub mod rbac;
pub mod resilience;
mod route_planner;
pub mod routing;
#[cfg(feature = "server")]
pub mod server;
pub mod telemetry;
pub mod vertex_endpoint;
pub mod vertex_native;
