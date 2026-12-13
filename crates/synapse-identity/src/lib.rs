//! Workload identity, DPoP proof-of-possession, and OAuth token exchange primitives for Synapse.

pub mod dpop;
pub mod error;
pub mod spiffe;

pub use dpop::{canonical_htu, compute_ec_jkt, DpopSigner, DpopVerifier, VerifiedDpopProof};
pub use error::IdentityError;
pub use spiffe::{
    extract_spiffe_id_from_der, validate_trust_domain, PeerSpiffeId, SpiffeCredentials, SpiffeId,
    SpiffeSourceConfig,
};
