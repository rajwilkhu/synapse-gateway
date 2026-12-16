//! Configurable input guardrails backed by `llm-guard`.
//! Per-route policy selection with fallback to a `default` policy.
pub mod classifier;
pub mod engine;
pub mod leaves;
pub mod mask;
pub mod output;
pub mod policy;
pub mod scanners;
pub mod validate;

pub use engine::{GuardDecision, GuardEngine, GuardLane, OutputScan, Screened};
pub use policy::{Action, GuardrailsConfig, OnError};
#[cfg(feature = "server")]
pub use validate::{validate_a2a_policies, validate_mcp_policies};
pub use validate::{
    validate_a2a_policy_refs, validate_guardrails, validate_mcp_policy_refs, validate_policy_keys,
};
