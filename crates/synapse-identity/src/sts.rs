//! Built-in RFC 8693 OAuth 2.0 Security Token Service (`StsSigner` and `StsEngine`).

use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair as _, ECDSA_P256_SHA256_FIXED_SIGNING};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::dpop::{canonical_htu, compute_ec_jkt, DpopVerifier};
use crate::error::IdentityError;
use crate::jwt::JwksVerifier;
use crate::spiffe::{validate_trust_domain, SpiffeId};

const EC_P256_UNCOMPRESSED_LEN: usize = 65;
const DEFAULT_STS_TTL_SECS: u64 = 300;
const MIN_STS_TTL_SECS: u64 = 1;
const MAX_STS_TTL_SECS: u64 = 3600;
const DEFAULT_STS_AUDIENCE: &str = "synapse-gateway";

/// RFC 8693 §2.1 grant type URN for OAuth 2.0 Token Exchange.
pub const GRANT_TYPE_TOKEN_EXCHANGE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
/// RFC 8693 §3 token type URN for OAuth 2.0 access tokens.
pub const TOKEN_TYPE_ACCESS_TOKEN: &str = "urn:ietf:params:oauth:token-type:access_token";
/// RFC 8693 §3 token type URN for OIDC ID tokens.
pub const TOKEN_TYPE_ID_TOKEN: &str = "urn:ietf:params:oauth:token-type:id_token";
/// RFC 8693 §3 token type URN for generic JWTs.
pub const TOKEN_TYPE_JWT: &str = "urn:ietf:params:oauth:token-type:jwt";

/// Parameters for minting a Synapse `ES256` (`typ: "at+jwt"`) access token via [`StsSigner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintTokenParams {
    /// Subject principal (`sub`).
    pub sub: String,
    /// Optional target audience (`aud`).
    pub aud: Option<String>,
    /// Optional Synapse tenant binding (`tenant`).
    pub tenant: Option<String>,
    /// OAuth 2.0 scopes serialized as a space-delimited `scope` claim when non-empty.
    pub scopes: Vec<String>,
    /// Optional acting workload principal serialized as RFC 8693 `act: {"sub": ...}`.
    pub agent_id: Option<String>,
    /// Optional RFC 9449 DPoP key thumbprint serialized as `cnf: {"jkt": ...}`.
    pub cnf_jkt: Option<String>,
    /// Token lifetime in seconds (clamped to `1..=3600`).
    pub ttl_secs: u64,
}

/// Asymmetric `ES256` (ECDSA P-256 + SHA-256) signer for Synapse STS access tokens.
pub struct StsSigner {
    issuer: String,
    key_pair: EcdsaKeyPair,
    kid: String,
    x_b64: String,
    y_b64: String,
}

impl fmt::Debug for StsSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StsSigner")
            .field("issuer", &self.issuer)
            .field("kid", &self.kid)
            .field("key_pair", &"[REDACTED]")
            .finish()
    }
}

impl StsSigner {
    /// Load an `ES256` PKCS#8 (`PRIVATE KEY`) PEM file from `path`.
    pub fn from_pem_file(
        path: impl AsRef<Path>,
        issuer: impl Into<String>,
    ) -> Result<Self, IdentityError> {
        let path = path.as_ref();
        let pem = std::fs::read_to_string(path).map_err(|e| {
            IdentityError::Io(std::io::Error::new(
                e.kind(),
                format!("failed to read STS PKCS#8 PEM '{}': {e}", path.display()),
            ))
        })?;
        Self::from_pkcs8_pem(&pem, issuer)
    }

    /// Load an `ES256` PKCS#8 (`PRIVATE KEY`) PEM string.
    pub fn from_pkcs8_pem(pem: &str, issuer: impl Into<String>) -> Result<Self, IdentityError> {
        let mut reader = pem.as_bytes();
        let keys: Vec<_> = rustls_pemfile::pkcs8_private_keys(&mut reader)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| {
                IdentityError::InvalidToken(format!("failed to parse STS PKCS#8 PEM: {e}"))
            })?;

        let pkcs8 = match keys.as_slice() {
            [single] => single,
            [] => {
                return Err(IdentityError::InvalidToken(
                    "STS PEM contains no PKCS#8 'PRIVATE KEY' block".into(),
                ))
            }
            many => {
                return Err(IdentityError::InvalidToken(format!(
                    "STS PEM must contain exactly 1 PKCS#8 'PRIVATE KEY' block, found {}",
                    many.len()
                )))
            }
        };

        Self::from_pkcs8_der(pkcs8.secret_pkcs8_der(), issuer)
    }

    /// Generate an ephemeral in-memory `ES256` keypair for local / single-node STS signing.
    pub fn ephemeral(issuer: impl Into<String>) -> Result<Self, IdentityError> {
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .map_err(|_| {
                    IdentityError::InvalidToken("failed to generate ephemeral STS P-256 key".into())
                })?;
        Self::from_pkcs8_der(pkcs8.as_ref(), issuer)
    }

    fn from_pkcs8_der(der: &[u8], issuer: impl Into<String>) -> Result<Self, IdentityError> {
        let issuer = issuer.into();
        if issuer.trim().is_empty() {
            return Err(IdentityError::InvalidToken(
                "STS issuer must not be empty".into(),
            ));
        }

        let key_pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der).map_err(|e| {
                IdentityError::InvalidToken(format!("invalid P-256 PKCS#8 key for STS: {e}"))
            })?;

        let pub_bytes = key_pair.public_key().as_ref();
        if pub_bytes.len() != EC_P256_UNCOMPRESSED_LEN || pub_bytes[0] != 0x04 {
            return Err(IdentityError::InvalidToken(
                "unexpected SEC1 public key encoding from STS P-256 keypair".into(),
            ));
        }

        let x_b64 = URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]);
        let y_b64 = URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]);
        let minimal_jwk = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": x_b64,
            "y": y_b64,
        });
        let kid = compute_ec_jkt(&minimal_jwk).map_err(|e| {
            IdentityError::InvalidToken(format!("failed to compute STS JWK thumbprint: {e}"))
        })?;

        Ok(Self {
            issuer,
            key_pair,
            kid,
            x_b64,
            y_b64,
        })
    }

    /// Returns the configured JWT `iss` string.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Returns the deterministic RFC 7638 SHA-256 thumbprint (`kid`) of this signer's public key.
    pub fn kid(&self) -> &str {
        &self.kid
    }

    /// Render the public JWKS document (`{"keys": [...]}`) for this signer.
    pub fn jwks_json(&self) -> Value {
        json!({
            "keys": [{
                "kty": "EC",
                "crv": "P-256",
                "use": "sig",
                "alg": "ES256",
                "kid": self.kid,
                "x": self.x_b64,
                "y": self.y_b64,
            }]
        })
    }

    /// Mint a signed `ES256` (`typ: "at+jwt"`) access token at the current wall-clock timestamp,
    /// returning `(compact_jwt, expires_in_secs)`.
    pub fn mint_access_token(
        &self,
        params: &MintTokenParams,
    ) -> Result<(String, u64), IdentityError> {
        let now = Utc::now().timestamp();
        self.mint_access_token_at(params, now)
    }

    /// Mint a signed `ES256` (`typ: "at+jwt"`) access token at an explicit Unix timestamp,
    /// returning `(compact_jwt, expires_in_secs)`.
    pub fn mint_access_token_at(
        &self,
        params: &MintTokenParams,
        now_unix_secs: i64,
    ) -> Result<(String, u64), IdentityError> {
        if params.sub.trim().is_empty() {
            return Err(IdentityError::InvalidToken(
                "cannot mint access token with empty 'sub'".into(),
            ));
        }

        let ttl_secs = params.ttl_secs.clamp(MIN_STS_TTL_SECS, MAX_STS_TTL_SECS);
        let exp = now_unix_secs.saturating_add(ttl_secs as i64);

        let header = json!({
            "typ": "at+jwt",
            "alg": "ES256",
            "kid": self.kid,
        });

        let mut claims = Map::with_capacity(10);
        claims.insert("iss".into(), Value::String(self.issuer.clone()));
        claims.insert("sub".into(), Value::String(params.sub.clone()));
        claims.insert("iat".into(), Value::Number(now_unix_secs.into()));
        claims.insert("nbf".into(), Value::Number(now_unix_secs.into()));
        claims.insert("exp".into(), Value::Number(exp.into()));
        claims.insert("jti".into(), Value::String(Uuid::new_v4().to_string()));

        if let Some(ref aud) = params.aud {
            if !aud.trim().is_empty() {
                claims.insert("aud".into(), Value::String(aud.clone()));
            }
        }

        if let Some(ref tenant) = params.tenant {
            if !tenant.trim().is_empty() {
                claims.insert("tenant".into(), Value::String(tenant.clone()));
            }
        }

        let normalized_scopes: Vec<&str> = params
            .scopes
            .iter()
            .flat_map(|s| s.split_whitespace())
            .collect();
        if !normalized_scopes.is_empty() {
            claims.insert("scope".into(), Value::String(normalized_scopes.join(" ")));
        }

        if let Some(ref agent_id) = params.agent_id {
            if !agent_id.trim().is_empty() {
                claims.insert("act".into(), json!({ "sub": agent_id }));
            }
        }

        if let Some(ref jkt) = params.cnf_jkt {
            if !jkt.trim().is_empty() {
                claims.insert("cnf".into(), json!({ "jkt": jkt }));
            }
        }

        let header_bytes = serde_json::to_vec(&header).map_err(|e| {
            IdentityError::InvalidToken(format!("failed to serialize STS JWT header: {e}"))
        })?;
        let claims_bytes = serde_json::to_vec(&Value::Object(claims)).map_err(|e| {
            IdentityError::InvalidToken(format!("failed to serialize STS JWT claims: {e}"))
        })?;

        let header_b64 = URL_SAFE_NO_PAD.encode(&header_bytes);
        let claims_b64 = URL_SAFE_NO_PAD.encode(&claims_bytes);
        let signing_input = format!("{header_b64}.{claims_b64}");

        let sig = self
            .key_pair
            .sign(&SystemRandom::new(), signing_input.as_bytes())
            .map_err(|_| IdentityError::InvalidToken("failed to sign STS access token".into()))?;
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());

        Ok((format!("{signing_input}.{sig_b64}"), ttl_secs))
    }
}

/// Authorization rule matching SPIFFE workload identities allowed to assert `tenant` / `subject`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum TrustedAgentRule {
    /// `"*"` — matches any valid [`SpiffeId`].
    Any,
    /// `"<trust_domain>/*"` or `"spiffe://<trust_domain>/*"` — matches any [`SpiffeId`] in the trust domain.
    TrustDomain(String),
    /// `"spiffe://<trust_domain>/<path>"` — matches an exact [`SpiffeId`].
    Exact(SpiffeId),
}

impl TrustedAgentRule {
    /// Parse a trusted-agent pattern (`"*"`, `"<trust_domain>/*"`, `"spiffe://<trust_domain>/*"`,
    /// or exact `"spiffe://<trust_domain>/<path>"`).
    pub fn parse(pattern: &str) -> Result<Self, IdentityError> {
        if pattern == "*" {
            return Ok(Self::Any);
        }

        if let Some(rest) = pattern.strip_prefix("spiffe://") {
            if let Some(td) = rest.strip_suffix("/*") {
                validate_trust_domain(td)?;
                return Ok(Self::TrustDomain(td.to_owned()));
            }
            let exact = SpiffeId::parse(pattern)?;
            return Ok(Self::Exact(exact));
        }

        if let Some(td) = pattern.strip_suffix("/*") {
            validate_trust_domain(td)?;
            return Ok(Self::TrustDomain(td.to_owned()));
        }

        Err(IdentityError::InvalidSpiffeId(format!(
            "invalid trusted agent rule '{pattern}': expected '*', '<trust_domain>/*', 'spiffe://<trust_domain>/*', or exact 'spiffe://<trust_domain>/<path>'"
        )))
    }

    /// Returns `true` if `spiffe_id` satisfies this rule.
    pub fn matches(&self, spiffe_id: &SpiffeId) -> bool {
        match self {
            Self::Any => true,
            Self::TrustDomain(td) => spiffe_id.trust_domain() == td,
            Self::Exact(exact) => spiffe_id == exact,
        }
    }
}

impl fmt::Display for TrustedAgentRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => f.write_str("*"),
            Self::TrustDomain(td) => write!(f, "spiffe://{td}/*"),
            Self::Exact(id) => f.write_str(id.as_str()),
        }
    }
}

impl FromStr for TrustedAgentRule {
    type Err = IdentityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for TrustedAgentRule {
    type Error = IdentityError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl TryFrom<&str> for TrustedAgentRule {
    type Error = IdentityError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<TrustedAgentRule> for String {
    fn from(rule: TrustedAgentRule) -> Self {
        rule.to_string()
    }
}

/// Configuration for [`StsEngine`].
#[derive(Debug, Clone)]
pub struct StsConfig {
    /// Public HTTP(S) URL of the `/oauth/token` endpoint (canonicalized with [`canonical_htu`]).
    pub token_endpoint_url: String,
    /// Expected/default `aud` claim minted into access tokens (default `Some("synapse-gateway")`).
    pub audience: Option<String>,
    /// Issued access token lifetime in seconds (default `300`, clamped to `1..=3600`).
    pub ttl_secs: u64,
    /// SPIFFE workload rules permitted to assert `tenant` / `subject` without an external `subject_token`.
    pub trusted_agents: Vec<TrustedAgentRule>,
}

impl StsConfig {
    /// Create an [`StsConfig`] with canonicalized `token_endpoint_url`, `audience = Some("synapse-gateway")`,
    /// `ttl_secs = 300`, and an empty `trusted_agents` list.
    pub fn new(token_endpoint_url: impl Into<String>) -> Result<Self, IdentityError> {
        let raw = token_endpoint_url.into();
        let canonical = canonical_htu(&raw)?;
        Ok(Self {
            token_endpoint_url: canonical,
            audience: Some(DEFAULT_STS_AUDIENCE.to_owned()),
            ttl_secs: DEFAULT_STS_TTL_SECS,
            trusted_agents: Vec::new(),
        })
    }
}

/// RFC 8693 OAuth 2.0 Token Exchange request parameters (`application/x-www-form-urlencoded` or JSON).
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct TokenExchangeRequest {
    /// Must equal `"urn:ietf:params:oauth:grant-type:token-exchange"`.
    pub grant_type: String,
    /// Optional external OIDC / OAuth subject token for On-Behalf-Of (OBO) delegation.
    pub subject_token: Option<String>,
    /// Token type URN of `subject_token` (required when `subject_token` is present).
    pub subject_token_type: Option<String>,
    /// Optional target audience (`aud`).
    pub audience: Option<String>,
    /// Optional space-delimited OAuth 2.0 scopes.
    pub scope: Option<String>,
    /// Optional Synapse extension parameter binding `ContextStore` tenant isolation.
    pub tenant: Option<String>,
    /// Optional Synapse extension parameter asserting a user principal from a trusted sidecar.
    pub subject: Option<String>,
}

impl fmt::Debug for TokenExchangeRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenExchangeRequest")
            .field("grant_type", &self.grant_type)
            .field(
                "subject_token",
                &self.subject_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("subject_token_type", &self.subject_token_type)
            .field("audience", &self.audience)
            .field("scope", &self.scope)
            .field("tenant", &self.tenant)
            .field("subject", &self.subject)
            .finish()
    }
}

/// RFC 8693 §2.2.1 OAuth 2.0 Token Exchange successful response payload.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenExchangeResponse {
    /// Minted `ES256` (`typ: "at+jwt"`) DPoP-bound access token.
    pub access_token: String,
    /// `"urn:ietf:params:oauth:token-type:access_token"`.
    pub issued_token_type: String,
    /// `"DPoP"` per RFC 9449 §5.
    pub token_type: String,
    /// Lifetime in seconds of `access_token`.
    pub expires_in: u64,
    /// Granted space-delimited scopes, omitted when empty per RFC 8693 §2.2.1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl fmt::Debug for TokenExchangeResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenExchangeResponse")
            .field("access_token", &"[REDACTED]")
            .field("issued_token_type", &self.issued_token_type)
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("scope", &self.scope)
            .finish()
    }
}

/// Built-in RFC 8693 Security Token Service binding SPIFFE mTLS workload identity and DPoP proofs.
#[derive(Debug)]
pub struct StsEngine {
    signer: Arc<StsSigner>,
    dpop_verifier: Arc<DpopVerifier>,
    subject_verifier: Option<Arc<JwksVerifier>>,
    config: StsConfig,
}

impl StsEngine {
    /// Construct a new [`StsEngine`], canonicalizing `config.token_endpoint_url` and clamping `ttl_secs`.
    pub fn new(
        signer: Arc<StsSigner>,
        dpop_verifier: Arc<DpopVerifier>,
        subject_verifier: Option<Arc<JwksVerifier>>,
        mut config: StsConfig,
    ) -> Result<Self, IdentityError> {
        config.token_endpoint_url = canonical_htu(&config.token_endpoint_url)?;
        config.ttl_secs = config.ttl_secs.clamp(MIN_STS_TTL_SECS, MAX_STS_TTL_SECS);
        if let Some(ref aud) = config.audience {
            if aud.trim().is_empty() {
                return Err(IdentityError::InvalidToken(
                    "StsConfig audience must not be blank when set".into(),
                ));
            }
        }

        Ok(Self {
            signer,
            dpop_verifier,
            subject_verifier,
            config,
        })
    }

    /// Returns a reference to the underlying [`StsSigner`].
    pub fn signer(&self) -> &Arc<StsSigner> {
        &self.signer
    }

    /// Returns a reference to the [`DpopVerifier`].
    pub fn dpop_verifier(&self) -> &Arc<DpopVerifier> {
        &self.dpop_verifier
    }

    /// Returns the normalized [`StsConfig`].
    pub fn config(&self) -> &StsConfig {
        &self.config
    }

    fn is_trusted_agent(&self, spiffe_id: &SpiffeId) -> bool {
        self.config
            .trusted_agents
            .iter()
            .any(|rule| rule.matches(spiffe_id))
    }

    /// Execute an RFC 8693 token exchange at the current wall-clock timestamp.
    pub async fn exchange(
        &self,
        caller_spiffe: Option<&SpiffeId>,
        dpop_header: Option<&str>,
        req: &TokenExchangeRequest,
    ) -> Result<TokenExchangeResponse, IdentityError> {
        let now = Utc::now().timestamp();
        self.exchange_at(caller_spiffe, dpop_header, req, now).await
    }

    /// Execute an RFC 8693 token exchange against an explicit `expected_htu` at the current
    /// wall-clock timestamp.
    pub async fn exchange_with_htu(
        &self,
        caller_spiffe: Option<&SpiffeId>,
        dpop_header: Option<&str>,
        req: &TokenExchangeRequest,
        expected_htu: &str,
    ) -> Result<TokenExchangeResponse, IdentityError> {
        let now = Utc::now().timestamp();
        self.exchange_with_htu_at(caller_spiffe, dpop_header, req, expected_htu, now)
            .await
    }

    /// Execute an RFC 8693 token exchange at an explicit Unix timestamp (`now_unix_secs`).
    pub async fn exchange_at(
        &self,
        caller_spiffe: Option<&SpiffeId>,
        dpop_header: Option<&str>,
        req: &TokenExchangeRequest,
        now_unix_secs: i64,
    ) -> Result<TokenExchangeResponse, IdentityError> {
        self.exchange_with_htu_at(
            caller_spiffe,
            dpop_header,
            req,
            &self.config.token_endpoint_url,
            now_unix_secs,
        )
        .await
    }

    /// Execute an RFC 8693 token exchange against an explicit `expected_htu` at an explicit Unix
    /// timestamp (`now_unix_secs`).
    pub async fn exchange_with_htu_at(
        &self,
        caller_spiffe: Option<&SpiffeId>,
        dpop_header: Option<&str>,
        req: &TokenExchangeRequest,
        expected_htu: &str,
        now_unix_secs: i64,
    ) -> Result<TokenExchangeResponse, IdentityError> {
        // 1. Require mTLS-attested SPIFFE client identity.
        let spiffe_id = caller_spiffe.ok_or_else(|| {
            IdentityError::UntrustedAgent("missing SPIFFE client certificate".into())
        })?;

        // 2. Validate RFC 8693 grant_type.
        if req.grant_type != GRANT_TYPE_TOKEN_EXCHANGE {
            return Err(IdentityError::InvalidToken(format!(
                "unsupported grant_type '{}', expected '{GRANT_TYPE_TOKEN_EXCHANGE}'",
                req.grant_type
            )));
        }

        // 3. Require and verify RFC 9449 DPoP proof bound to `POST <expected_htu>`.
        let raw_dpop = dpop_header
            .filter(|h| !h.trim().is_empty())
            .ok_or_else(|| IdentityError::InvalidDpop("missing DPoP proof header".into()))?;
        let verified_dpop = self.dpop_verifier.verify_proof_at(
            raw_dpop,
            "POST",
            expected_htu,
            None,
            None,
            now_unix_secs,
        )?;

        // 4. Resolve `(sub, tenant, scopes)` via OBO `subject_token` (Case A) or workload assertion (Case B).
        let (sub, tenant, scopes) = match req.subject_token {
            Some(ref subj_jwt) => {
                if subj_jwt.trim().is_empty() {
                    return Err(IdentityError::InvalidToken(
                        "subject_token must not be empty".into(),
                    ));
                }

                let subj_type = req.subject_token_type.as_deref().ok_or_else(|| {
                    IdentityError::InvalidToken(
                        "subject_token_type is required when subject_token is provided".into(),
                    )
                })?;
                if !matches!(
                    subj_type,
                    TOKEN_TYPE_ACCESS_TOKEN | TOKEN_TYPE_ID_TOKEN | TOKEN_TYPE_JWT
                ) {
                    return Err(IdentityError::InvalidToken(format!(
                        "unsupported subject_token_type '{subj_type}'"
                    )));
                }

                let verifier = self.subject_verifier.as_ref().ok_or_else(|| {
                    IdentityError::InvalidToken(
                        "external subject_token verification is not configured on STS".into(),
                    )
                })?;

                let verified = verifier.verify_at(subj_jwt, now_unix_secs).await?;

                if let Some(req_sub) = req.subject.as_deref().filter(|s| !s.trim().is_empty()) {
                    if req_sub != verified.sub {
                        return Err(IdentityError::InvalidToken(
                            "requested subject conflicts with verified subject_token sub".into(),
                        ));
                    }
                }

                let resolved_tenant = match (&verified.tenant, &req.tenant) {
                    (Some(vt), Some(rt)) => {
                        if !rt.trim().is_empty() && rt != vt {
                            return Err(IdentityError::InvalidToken(
                                "requested tenant conflicts with subject_token tenant".into(),
                            ));
                        }
                        Some(vt.clone())
                    }
                    (Some(vt), None) => Some(vt.clone()),
                    (None, Some(rt)) => {
                        if !self.is_trusted_agent(spiffe_id) {
                            return Err(IdentityError::UntrustedAgent(format!(
                                "SPIFFE workload '{}' is not authorized to assert tenant",
                                spiffe_id
                            )));
                        }
                        if rt.trim().is_empty() {
                            None
                        } else {
                            Some(rt.clone())
                        }
                    }
                    (None, None) => None,
                };

                let resolved_scopes = match req.scope {
                    Some(ref scope_str) => {
                        let requested: Vec<String> =
                            scope_str.split_whitespace().map(str::to_owned).collect();
                        if !requested.iter().all(|s| verified.scopes.contains(s)) {
                            return Err(IdentityError::InvalidToken(
                                "requested scope exceeds subject_token scopes".into(),
                            ));
                        }
                        if requested.is_empty() {
                            verified.scopes
                        } else {
                            requested
                        }
                    }
                    None => verified.scopes,
                };

                (verified.sub, resolved_tenant, resolved_scopes)
            }
            None => {
                if req.subject_token_type.is_some() {
                    return Err(IdentityError::InvalidToken(
                        "subject_token_type must not be set without subject_token".into(),
                    ));
                }

                if (req.tenant.is_some() || req.subject.is_some())
                    && !self.is_trusted_agent(spiffe_id)
                {
                    return Err(IdentityError::UntrustedAgent(format!(
                        "SPIFFE workload '{}' is not in trusted_agents and cannot assert subject or tenant",
                        spiffe_id
                    )));
                }

                let resolved_sub = req
                    .subject
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| spiffe_id.to_string());
                let resolved_tenant = req.tenant.clone().filter(|s| !s.trim().is_empty());
                let resolved_scopes = req
                    .scope
                    .as_deref()
                    .map(|s| s.split_whitespace().map(str::to_owned).collect())
                    .unwrap_or_default();

                (resolved_sub, resolved_tenant, resolved_scopes)
            }
        };

        // 5. Validate and resolve target audience (`aud`).
        let aud = match (&self.config.audience, &req.audience) {
            (Some(cfg_aud), Some(req_aud)) => {
                if req_aud != cfg_aud {
                    return Err(IdentityError::InvalidToken(format!(
                        "requested audience '{req_aud}' does not match STS audience '{cfg_aud}'"
                    )));
                }
                Some(cfg_aud.clone())
            }
            (Some(cfg_aud), None) => Some(cfg_aud.clone()),
            (None, Some(req_aud)) => {
                if req_aud.trim().is_empty() {
                    None
                } else {
                    Some(req_aud.clone())
                }
            }
            (None, None) => None,
        };

        // 6. Mint sender-constrained `ES256` (`typ: "at+jwt"`) token bound to `cnf.jkt` and `act.sub`.
        let (access_token, expires_in) = self.signer.mint_access_token_at(
            &MintTokenParams {
                sub,
                aud,
                tenant,
                scopes: scopes.clone(),
                agent_id: Some(spiffe_id.to_string()),
                cnf_jkt: Some(verified_dpop.jkt),
                ttl_secs: self.config.ttl_secs,
            },
            now_unix_secs,
        )?;

        let scope = if scopes.is_empty() {
            None
        } else {
            Some(scopes.join(" "))
        };

        // 7. Return RFC 8693 DPoP-bound token response.
        Ok(TokenExchangeResponse {
            access_token,
            issued_token_type: TOKEN_TYPE_ACCESS_TOKEN.to_owned(),
            token_type: "DPoP".to_owned(),
            expires_in,
            scope,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dpop::DpopSigner;
    use crate::jwt::{JwksVerifier, JwksVerifierConfig, VerifiedToken};
    use rcgen::{KeyPair as RcgenKeyPair, PKCS_ECDSA_P256_SHA256};
    use tempfile::TempDir;

    #[tokio::test]
    async fn sts_signer_pem_and_ephemeral_round_trip_with_jwks_verifier() {
        let dir = TempDir::new().unwrap();
        let pem_path = dir.path().join("sts-key.pem");
        let rcgen_kp = RcgenKeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let pem = rcgen_kp.serialize_pem();
        std::fs::write(&pem_path, &pem).unwrap();

        let signer_from_file =
            StsSigner::from_pem_file(&pem_path, "https://sts.synapse.local").unwrap();
        let signer_from_str = StsSigner::from_pkcs8_pem(&pem, "https://sts.synapse.local").unwrap();
        assert_eq!(signer_from_file.kid(), signer_from_str.kid());
        assert_eq!(signer_from_file.jwks_json(), signer_from_str.jwks_json());

        // Debug output must redact private key material.
        let debug_str = format!("{signer_from_file:?}");
        assert!(debug_str.contains("[REDACTED]"));
        assert!(!debug_str.contains("PRIVATE KEY"));

        let verifier = JwksVerifier::new(JwksVerifierConfig {
            local_jwks: Some(signer_from_file.jwks_json()),
            allowed_issuers: vec!["https://sts.synapse.local".into()],
            required_audience: Some("synapse-gateway".into()),
            ..JwksVerifierConfig::default()
        })
        .unwrap();

        let now = 1_700_000_000i64;
        let (jwt, expires_in) = signer_from_file
            .mint_access_token_at(
                &MintTokenParams {
                    sub: "alice@acme.io".into(),
                    aud: Some("synapse-gateway".into()),
                    tenant: Some("acme".into()),
                    scopes: vec!["mcp:tools".into(), "a2a:invoke".into()],
                    agent_id: Some("spiffe://prod.synapse.local/ns/agents/sa/router".into()),
                    cnf_jkt: Some("dpop-thumbprint-xyz".into()),
                    ttl_secs: 300,
                },
                now,
            )
            .unwrap();
        assert_eq!(expires_in, 300);

        let verified = verifier.verify_at(&jwt, now).await.unwrap();
        assert_eq!(
            verified,
            VerifiedToken {
                sub: "alice@acme.io".into(),
                tenant: Some("acme".into()),
                agent_id: Some("spiffe://prod.synapse.local/ns/agents/sa/router".into()),
                scopes: vec!["mcp:tools".into(), "a2a:invoke".into()],
                cnf_jkt: Some("dpop-thumbprint-xyz".into()),
                iss: "https://sts.synapse.local".into(),
                exp: now + 300,
            }
        );
    }

    #[test]
    fn trusted_agent_rule_parsing_and_matching() {
        let id_prod_a = SpiffeId::parse("spiffe://prod.synapse.local/ns/agents/sa/a").unwrap();
        let id_prod_b = SpiffeId::parse("spiffe://prod.synapse.local/ns/agents/sa/b").unwrap();
        let id_staging = SpiffeId::parse("spiffe://staging.synapse.local/ns/agents/sa/a").unwrap();

        let any = TrustedAgentRule::parse("*").unwrap();
        assert!(any.matches(&id_prod_a));
        assert!(any.matches(&id_staging));

        let td_short = TrustedAgentRule::parse("prod.synapse.local/*").unwrap();
        let td_full = TrustedAgentRule::parse("spiffe://prod.synapse.local/*").unwrap();
        assert_eq!(td_short, td_full);
        assert!(td_short.matches(&id_prod_a));
        assert!(td_short.matches(&id_prod_b));
        assert!(!td_short.matches(&id_staging));

        let exact = TrustedAgentRule::parse("spiffe://prod.synapse.local/ns/agents/sa/a").unwrap();
        assert!(exact.matches(&id_prod_a));
        assert!(!exact.matches(&id_prod_b));

        // Reject invalid patterns.
        for bad in &[
            "",
            "**",
            "UPPER.DOMAIN/*",
            "spiffe://prod.synapse.local/ns/*",
            "http://prod.synapse.local/ns/a",
        ] {
            assert!(
                TrustedAgentRule::parse(bad).is_err(),
                "expected pattern '{bad}' to fail"
            );
        }
    }

    #[tokio::test]
    async fn sts_engine_happy_path_trusted_sidecar_assertion() {
        let token_url = "https://gateway.synapse.local/oauth/token";
        let sts_signer = Arc::new(StsSigner::ephemeral("https://gateway.synapse.local").unwrap());
        let dpop_verifier = Arc::new(DpopVerifier::default());

        let mut cfg = StsConfig::new(token_url).unwrap();
        cfg.trusted_agents = vec![TrustedAgentRule::parse("prod.synapse.local/*").unwrap()];

        let engine = StsEngine::new(
            Arc::clone(&sts_signer),
            Arc::clone(&dpop_verifier),
            None,
            cfg,
        )
        .unwrap();

        let caller =
            SpiffeId::parse("spiffe://prod.synapse.local/ns/sidecars/sa/agent-proxy").unwrap();
        let dpop_client = DpopSigner::generate().unwrap();
        let now = 1_700_000_000i64;
        let proof = dpop_client
            .sign_proof_at("POST", token_url, None, now, "proof-1")
            .unwrap();

        let resp = engine
            .exchange_at(
                Some(&caller),
                Some(&proof),
                &TokenExchangeRequest {
                    grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                    tenant: Some("acme".into()),
                    subject: Some("alice".into()),
                    scope: Some("mcp:tools mcp:read".into()),
                    ..TokenExchangeRequest::default()
                },
                now,
            )
            .await
            .unwrap();

        assert_eq!(resp.token_type, "DPoP");
        assert_eq!(resp.issued_token_type, TOKEN_TYPE_ACCESS_TOKEN);
        assert_eq!(resp.expires_in, 300);
        assert_eq!(resp.scope.as_deref(), Some("mcp:tools mcp:read"));

        let gateway_verifier = JwksVerifier::new(JwksVerifierConfig {
            local_jwks: Some(sts_signer.jwks_json()),
            allowed_issuers: vec!["https://gateway.synapse.local".into()],
            required_audience: Some("synapse-gateway".into()),
            ..JwksVerifierConfig::default()
        })
        .unwrap();

        let verified = gateway_verifier
            .verify_at(&resp.access_token, now)
            .await
            .unwrap();
        assert_eq!(verified.sub, "alice");
        assert_eq!(verified.tenant.as_deref(), Some("acme"));
        assert_eq!(
            verified.agent_id.as_deref(),
            Some("spiffe://prod.synapse.local/ns/sidecars/sa/agent-proxy")
        );
        assert_eq!(verified.cnf_jkt.as_deref(), Some(dpop_client.jkt()));
        assert_eq!(verified.scopes, vec!["mcp:tools", "mcp:read"]);
    }

    #[tokio::test]
    async fn sts_engine_obo_subject_token_preserves_claims_and_blocks_tenant_escalation() {
        let token_url = "https://gateway.synapse.local/oauth/token";
        let ext_idp = StsSigner::ephemeral("https://idp.enterprise.example").unwrap();
        let subject_verifier = Arc::new(
            JwksVerifier::new(JwksVerifierConfig {
                local_jwks: Some(ext_idp.jwks_json()),
                allowed_issuers: vec!["https://idp.enterprise.example".into()],
                required_audience: Some("synapse-sts".into()),
                ..JwksVerifierConfig::default()
            })
            .unwrap(),
        );

        let sts_signer = Arc::new(StsSigner::ephemeral("https://gateway.synapse.local").unwrap());
        let dpop_verifier = Arc::new(DpopVerifier::default());
        let mut cfg = StsConfig::new(token_url).unwrap();
        cfg.trusted_agents = vec![TrustedAgentRule::parse("prod.synapse.local/*").unwrap()];

        let engine = StsEngine::new(
            Arc::clone(&sts_signer),
            dpop_verifier,
            Some(subject_verifier),
            cfg,
        )
        .unwrap();

        let now = 1_700_000_000i64;
        let (external_jwt, _) = ext_idp
            .mint_access_token_at(
                &MintTokenParams {
                    sub: "carol@enterprise.example".into(),
                    aud: Some("synapse-sts".into()),
                    tenant: Some("tenant-alpha".into()),
                    scopes: vec!["mcp:read".into(), "mcp:write".into()],
                    agent_id: None,
                    cnf_jkt: None,
                    ttl_secs: 600,
                },
                now,
            )
            .unwrap();

        let caller = SpiffeId::parse("spiffe://prod.synapse.local/ns/agents/sa/worker").unwrap();
        let dpop = DpopSigner::generate().unwrap();

        // 1. Valid OBO exchange preserves `sub` and `tenant` (and allows scope downscoping).
        let proof_ok = dpop
            .sign_proof_at("POST", token_url, None, now, "obo-ok")
            .unwrap();
        let resp = engine
            .exchange_at(
                Some(&caller),
                Some(&proof_ok),
                &TokenExchangeRequest {
                    grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                    subject_token: Some(external_jwt.clone()),
                    subject_token_type: Some(TOKEN_TYPE_ACCESS_TOKEN.into()),
                    scope: Some("mcp:read".into()),
                    ..TokenExchangeRequest::default()
                },
                now,
            )
            .await
            .unwrap();

        let gw_verifier = JwksVerifier::new(JwksVerifierConfig {
            local_jwks: Some(sts_signer.jwks_json()),
            allowed_issuers: vec!["https://gateway.synapse.local".into()],
            required_audience: Some("synapse-gateway".into()),
            ..JwksVerifierConfig::default()
        })
        .unwrap();
        let verified = gw_verifier
            .verify_at(&resp.access_token, now)
            .await
            .unwrap();
        assert_eq!(verified.sub, "carol@enterprise.example");
        assert_eq!(verified.tenant.as_deref(), Some("tenant-alpha"));
        assert_eq!(verified.agent_id.as_deref(), Some(caller.as_str()));
        assert_eq!(verified.cnf_jkt.as_deref(), Some(dpop.jkt()));
        assert_eq!(verified.scopes, vec!["mcp:read"]);

        // 2. Conflicting `req.tenant` MUST be rejected even for a trusted sidecar!
        let proof_conflict = dpop
            .sign_proof_at("POST", token_url, None, now, "obo-conflict")
            .unwrap();
        let err = engine
            .exchange_at(
                Some(&caller),
                Some(&proof_conflict),
                &TokenExchangeRequest {
                    grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                    subject_token: Some(external_jwt.clone()),
                    subject_token_type: Some(TOKEN_TYPE_ACCESS_TOKEN.into()),
                    tenant: Some("tenant-beta".into()),
                    ..TokenExchangeRequest::default()
                },
                now,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, IdentityError::InvalidToken(_)));

        // 3. Missing `subject_token_type` MUST be rejected per RFC 8693 §2.1.
        let proof_no_type = dpop
            .sign_proof_at("POST", token_url, None, now, "obo-no-type")
            .unwrap();
        assert!(matches!(
            engine
                .exchange_at(
                    Some(&caller),
                    Some(&proof_no_type),
                    &TokenExchangeRequest {
                        grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                        subject_token: Some(external_jwt),
                        subject_token_type: None,
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::InvalidToken(_))
        ));

        // 4. When `subject_token` has `tenant: None`, trusted sidecar may bind `req.tenant`,
        //    whereas an untrusted workload is rejected with `UntrustedAgent`.
        let (tenantless_jwt, _) = ext_idp
            .mint_access_token_at(
                &MintTokenParams {
                    sub: "dave@enterprise.example".into(),
                    aud: Some("synapse-sts".into()),
                    tenant: None,
                    scopes: vec!["mcp:read".into()],
                    agent_id: None,
                    cnf_jkt: None,
                    ttl_secs: 600,
                },
                now,
            )
            .unwrap();

        let proof_trusted_bind = dpop
            .sign_proof_at("POST", token_url, None, now, "obo-trusted-bind")
            .unwrap();
        let bound_resp = engine
            .exchange_at(
                Some(&caller),
                Some(&proof_trusted_bind),
                &TokenExchangeRequest {
                    grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                    subject_token: Some(tenantless_jwt.clone()),
                    subject_token_type: Some(TOKEN_TYPE_ID_TOKEN.into()),
                    tenant: Some("tenant-bound".into()),
                    ..TokenExchangeRequest::default()
                },
                now,
            )
            .await
            .unwrap();
        let bound_verified = gw_verifier
            .verify_at(&bound_resp.access_token, now)
            .await
            .unwrap();
        assert_eq!(bound_verified.sub, "dave@enterprise.example");
        assert_eq!(bound_verified.tenant.as_deref(), Some("tenant-bound"));

        let untrusted_caller =
            SpiffeId::parse("spiffe://external.untrusted.local/ns/default/sa/bot").unwrap();
        let proof_untrusted_bind = dpop
            .sign_proof_at("POST", token_url, None, now, "obo-untrusted-bind")
            .unwrap();
        assert!(matches!(
            engine
                .exchange_at(
                    Some(&untrusted_caller),
                    Some(&proof_untrusted_bind),
                    &TokenExchangeRequest {
                        grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                        subject_token: Some(tenantless_jwt),
                        subject_token_type: Some(TOKEN_TYPE_ID_TOKEN.into()),
                        tenant: Some("tenant-bound".into()),
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::UntrustedAgent(_))
        ));

        // 5. Explicit OBO scope & subject escalation checks:
        //    (a) Downscoping `["read", "write"]` -> `["read"]` succeeds.
        //    (b) Requesting `"admin"` against `["read"]` fails.
        //    (c) Requesting `"admin"` against a zero-scope `subject_token` fails.
        //    (d) Passing a conflicting `req.subject` against `subject_token` fails.
        let (rw_jwt, _) = ext_idp
            .mint_access_token_at(
                &MintTokenParams {
                    sub: "erin@enterprise.example".into(),
                    aud: Some("synapse-sts".into()),
                    tenant: Some("tenant-alpha".into()),
                    scopes: vec!["read".into(), "write".into()],
                    agent_id: None,
                    cnf_jkt: None,
                    ttl_secs: 600,
                },
                now,
            )
            .unwrap();
        let proof_downscope = dpop
            .sign_proof_at("POST", token_url, None, now, "obo-downscope-a")
            .unwrap();
        let downscoped = engine
            .exchange_at(
                Some(&caller),
                Some(&proof_downscope),
                &TokenExchangeRequest {
                    grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                    subject_token: Some(rw_jwt.clone()),
                    subject_token_type: Some(TOKEN_TYPE_ACCESS_TOKEN.into()),
                    scope: Some("read".into()),
                    ..TokenExchangeRequest::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(downscoped.scope.as_deref(), Some("read"));

        let (read_only_jwt, _) = ext_idp
            .mint_access_token_at(
                &MintTokenParams {
                    sub: "erin@enterprise.example".into(),
                    aud: Some("synapse-sts".into()),
                    tenant: Some("tenant-alpha".into()),
                    scopes: vec!["read".into()],
                    agent_id: None,
                    cnf_jkt: None,
                    ttl_secs: 600,
                },
                now,
            )
            .unwrap();
        let proof_escalate_b = dpop
            .sign_proof_at("POST", token_url, None, now, "obo-escalate-b")
            .unwrap();
        assert!(matches!(
            engine
                .exchange_at(
                    Some(&caller),
                    Some(&proof_escalate_b),
                    &TokenExchangeRequest {
                        grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                        subject_token: Some(read_only_jwt),
                        subject_token_type: Some(TOKEN_TYPE_ACCESS_TOKEN.into()),
                        scope: Some("admin".into()),
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::InvalidToken(_))
        ));

        let (zero_scope_jwt, _) = ext_idp
            .mint_access_token_at(
                &MintTokenParams {
                    sub: "erin@enterprise.example".into(),
                    aud: Some("synapse-sts".into()),
                    tenant: Some("tenant-alpha".into()),
                    scopes: vec![],
                    agent_id: None,
                    cnf_jkt: None,
                    ttl_secs: 600,
                },
                now,
            )
            .unwrap();
        let proof_escalate_c = dpop
            .sign_proof_at("POST", token_url, None, now, "obo-escalate-c")
            .unwrap();
        assert!(matches!(
            engine
                .exchange_at(
                    Some(&caller),
                    Some(&proof_escalate_c),
                    &TokenExchangeRequest {
                        grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                        subject_token: Some(zero_scope_jwt),
                        subject_token_type: Some(TOKEN_TYPE_ID_TOKEN.into()),
                        scope: Some("admin".into()),
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::InvalidToken(_))
        ));

        let proof_subject_conflict_d = dpop
            .sign_proof_at("POST", token_url, None, now, "obo-sub-conflict-d")
            .unwrap();
        assert!(matches!(
            engine
                .exchange_at(
                    Some(&caller),
                    Some(&proof_subject_conflict_d),
                    &TokenExchangeRequest {
                        grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                        subject_token: Some(rw_jwt),
                        subject_token_type: Some(TOKEN_TYPE_ACCESS_TOKEN.into()),
                        subject: Some("impersonated-admin@enterprise.example".into()),
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::InvalidToken(_))
        ));
    }

    #[tokio::test]
    async fn sts_engine_rejects_unauthenticated_untrusted_and_invalid_dpop_or_grant() {
        let token_url = "https://gateway.synapse.local/oauth/token";
        let sts_signer = Arc::new(StsSigner::ephemeral("https://gateway.synapse.local").unwrap());
        let dpop_verifier = Arc::new(DpopVerifier::default());
        let mut cfg = StsConfig::new(token_url).unwrap();
        cfg.trusted_agents =
            vec![
                TrustedAgentRule::parse("spiffe://prod.synapse.local/ns/trusted/sa/proxy").unwrap(),
            ];

        let engine = StsEngine::new(sts_signer, dpop_verifier, None, cfg).unwrap();

        let untrusted_caller =
            SpiffeId::parse("spiffe://prod.synapse.local/ns/untrusted/sa/bot").unwrap();
        let dpop = DpopSigner::generate().unwrap();
        let now = 1_700_000_000i64;

        // 1. Missing `caller_spiffe` -> `UntrustedAgent`.
        let p1 = dpop
            .sign_proof_at("POST", token_url, None, now, "jti-1")
            .unwrap();
        assert!(matches!(
            engine
                .exchange_at(
                    None,
                    Some(&p1),
                    &TokenExchangeRequest {
                        grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::UntrustedAgent(_))
        ));

        // 2. Untrusted `SpiffeId` asserting `tenant` -> `UntrustedAgent`.
        let p2 = dpop
            .sign_proof_at("POST", token_url, None, now, "jti-2")
            .unwrap();
        assert!(matches!(
            engine
                .exchange_at(
                    Some(&untrusted_caller),
                    Some(&p2),
                    &TokenExchangeRequest {
                        grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                        tenant: Some("acme".into()),
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::UntrustedAgent(_))
        ));

        // 3. Replaying the same valid DPoP proof (`p2` was consumed in step 2) -> `ReplayDetected`!
        assert!(matches!(
            engine
                .exchange_at(
                    Some(&untrusted_caller),
                    Some(&p2),
                    &TokenExchangeRequest {
                        grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::ReplayDetected)
        ));

        // 4. Untrusted workload with NO `tenant` and NO `subject` succeeds with self-SPIFFE `sub`.
        let p_self = dpop
            .sign_proof_at("POST", token_url, None, now, "jti-self")
            .unwrap();
        let self_resp = engine
            .exchange_at(
                Some(&untrusted_caller),
                Some(&p_self),
                &TokenExchangeRequest {
                    grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                    ..TokenExchangeRequest::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(self_resp.token_type, "DPoP");

        // 5. Missing DPoP header -> `InvalidDpop`.
        assert!(matches!(
            engine
                .exchange_at(
                    Some(&untrusted_caller),
                    None,
                    &TokenExchangeRequest {
                        grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::InvalidDpop(_))
        ));

        // 6. Wrong-URL DPoP proof -> `InvalidDpop`.
        let p_wrong_url = dpop
            .sign_proof_at(
                "POST",
                "https://evil.example.com/oauth/token",
                None,
                now,
                "jti-wrong-url",
            )
            .unwrap();
        assert!(matches!(
            engine
                .exchange_at(
                    Some(&untrusted_caller),
                    Some(&p_wrong_url),
                    &TokenExchangeRequest {
                        grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::InvalidDpop(_))
        ));

        // 7. Wrong `grant_type` -> `InvalidToken`.
        let p_wrong_grant = dpop
            .sign_proof_at("POST", token_url, None, now, "jti-wrong-grant")
            .unwrap();
        assert!(matches!(
            engine
                .exchange_at(
                    Some(&untrusted_caller),
                    Some(&p_wrong_grant),
                    &TokenExchangeRequest {
                        grant_type: "client_credentials".into(),
                        ..TokenExchangeRequest::default()
                    },
                    now,
                )
                .await,
            Err(IdentityError::InvalidToken(_))
        ));
    }

    #[test]
    fn token_exchange_debug_redacts_subject_and_access_tokens() {
        let req = TokenExchangeRequest {
            grant_type: GRANT_TYPE_TOKEN_EXCHANGE.into(),
            subject_token: Some("super-secret-subject-jwt".into()),
            subject_token_type: Some(TOKEN_TYPE_ID_TOKEN.into()),
            tenant: Some("acme".into()),
            ..TokenExchangeRequest::default()
        };
        let req_dbg = format!("{req:?}");
        assert!(req_dbg.contains("[REDACTED]"), "{req_dbg}");
        assert!(!req_dbg.contains("super-secret-subject-jwt"), "{req_dbg}");

        let resp = TokenExchangeResponse {
            access_token: "super-secret-access-jwt".into(),
            issued_token_type: TOKEN_TYPE_ACCESS_TOKEN.into(),
            token_type: "DPoP".into(),
            expires_in: 300,
            scope: Some("llm:chat".into()),
        };
        let resp_dbg = format!("{resp:?}");
        assert!(resp_dbg.contains("[REDACTED]"), "{resp_dbg}");
        assert!(!resp_dbg.contains("super-secret-access-jwt"), "{resp_dbg}");
    }
}
