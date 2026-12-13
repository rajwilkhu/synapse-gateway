//! Error types for workload identity, DPoP proof-of-possession, and OAuth token exchange.

use thiserror::Error;

/// Errors produced by `synapse-identity`.
#[derive(Debug, Error)]
pub enum IdentityError {
    /// A SPIFFE ID string violates the SPIFFE ID specification.
    #[error("invalid SPIFFE ID: {0}")]
    InvalidSpiffeId(String),

    /// An X.509-SVID certificate, private key, or trust bundle is malformed or missing required SANs.
    #[error("invalid X.509-SVID: {0}")]
    InvalidSvid(String),

    /// The peer's SPIFFE trust domain is not in the configured allowlist.
    #[error("untrusted SPIFFE trust domain: {0}")]
    UntrustedDomain(String),

    /// An RFC 9449 DPoP proof is missing, malformed, or cryptographically invalid.
    #[error("invalid DPoP proof: {0}")]
    InvalidDpop(String),

    /// A DPoP proof `jti` was already observed within the replay window.
    #[error("DPoP replay detected")]
    ReplayDetected,

    /// An OAuth / OIDC token or token exchange response is invalid.
    #[error("invalid token: {0}")]
    InvalidToken(String),

    /// The calling agent identity is not authorized for the requested operation.
    #[error("untrusted agent: {0}")]
    UntrustedAgent(String),

    /// Underlying filesystem or network I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Rustls configuration or handshake error.
    #[error("TLS error: {0}")]
    Tls(String),
}
