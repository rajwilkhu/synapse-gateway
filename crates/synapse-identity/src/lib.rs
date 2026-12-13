//! Workload identity, DPoP proof-of-possession, and OAuth token exchange primitives for Synapse.

pub mod dpop;
pub mod error;
pub mod jwt;
pub mod spiffe;
pub mod sts;

pub use dpop::{canonical_htu, compute_ec_jkt, DpopSigner, DpopVerifier, VerifiedDpopProof};
pub use error::IdentityError;
pub use jwt::{JwksVerifier, JwksVerifierConfig, JwsAlg, VerifiedToken};
pub use spiffe::{
    extract_spiffe_id_from_der, validate_trust_domain, PeerSpiffeId, SpiffeCredentials, SpiffeId,
    SpiffeSourceConfig,
};
pub use sts::{
    MintTokenParams, StsConfig, StsEngine, StsSigner, TokenExchangeRequest, TokenExchangeResponse,
    TrustedAgentRule, GRANT_TYPE_TOKEN_EXCHANGE, TOKEN_TYPE_ACCESS_TOKEN, TOKEN_TYPE_ID_TOKEN,
    TOKEN_TYPE_JWT,
};
