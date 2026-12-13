//! Outbound RFC 8693 OAuth 2.0 Token Exchange + RFC 9449 DPoP proof signing manager.

use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

use aws_lc_rs::digest::{digest, SHA256};
use futures::StreamExt;
use serde::Deserialize;
use synapse_identity::{
    canonical_htu, DpopSigner, IdentityError, TokenExchangeRequest, TokenExchangeResponse,
    GRANT_TYPE_TOKEN_EXCHANGE,
};

use crate::config::ProxyDpopConfig;
use crate::context::ResolvedContext;
use crate::metrics::Metrics;

const REFRESH_MARGIN_SECS: u64 = 30;
const MAX_CACHE_ENTRIES: usize = 1024;
const MAX_TOKEN_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_OAUTH_ERROR_CHARS: usize = 256;

/// Errors produced during outbound DPoP token exchange or proof signing.
#[derive(Debug)]
pub enum DpopClientError {
    Identity(IdentityError),
    Transport(String),
    TokenEndpointRejected {
        status: u16,
        error: Option<String>,
        description: Option<String>,
    },
    InvalidResponse(String),
}

impl fmt::Display for DpopClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Identity(err) => write!(f, "DPoP identity error: {err}"),
            Self::Transport(msg) => write!(f, "token endpoint transport error: {msg}"),
            Self::TokenEndpointRejected {
                status,
                error,
                description,
            } => match (error.as_deref(), description.as_deref()) {
                (Some(code), Some(desc)) => {
                    write!(f, "token endpoint returned HTTP {status} ({code}: {desc})")
                }
                (Some(code), None) => write!(f, "token endpoint returned HTTP {status} ({code})"),
                _ => write!(f, "token endpoint returned HTTP {status}"),
            },
            Self::InvalidResponse(msg) => write!(f, "invalid token endpoint response: {msg}"),
        }
    }
}

impl std::error::Error for DpopClientError {}

impl From<IdentityError> for DpopClientError {
    fn from(value: IdentityError) -> Self {
        Self::Identity(value)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct TokenCacheKey {
    tenant: Option<String>,
    user: Option<String>,
    subject_token_sha256: Option<[u8; 32]>,
}

impl fmt::Debug for TokenCacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenCacheKey")
            .field("tenant", &self.tenant)
            .field("user", &self.user)
            .field(
                "has_subject_token",
                &self.subject_token_sha256.as_ref().map(|_| true),
            )
            .finish()
    }
}

struct CachedAccessToken {
    access_token: String,
    refresh_at: Instant,
    inserted_seq: u64,
}

impl fmt::Debug for CachedAccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedAccessToken")
            .field("access_token", &"[REDACTED]")
            .field("refresh_at", &self.refresh_at)
            .finish()
    }
}

#[derive(Default)]
struct TokenCache {
    next_seq: u64,
    entries: HashMap<TokenCacheKey, CachedAccessToken>,
}

impl TokenCache {
    fn get_fresh(&self, key: &TokenCacheKey, now: Instant) -> Option<String> {
        self.entries
            .get(key)
            .filter(|entry| now < entry.refresh_at)
            .map(|entry| entry.access_token.clone())
    }

    fn insert(
        &mut self,
        key: TokenCacheKey,
        access_token: String,
        refresh_at: Instant,
        now: Instant,
        max_entries: usize,
    ) {
        let cap = max_entries.max(1);
        if !self.entries.contains_key(&key) && self.entries.len() >= cap {
            self.entries.retain(|_, entry| now < entry.refresh_at);
            while self.entries.len() >= cap {
                let oldest_key = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| (entry.refresh_at, entry.inserted_seq))
                    .map(|(k, _)| k.clone());
                if let Some(evict_key) = oldest_key {
                    self.entries.remove(&evict_key);
                } else {
                    break;
                }
            }
        }

        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.entries.insert(
            key,
            CachedAccessToken {
                access_token,
                refresh_at,
                inserted_seq: seq,
            },
        );
    }

    fn remove(&mut self, key: &TokenCacheKey) {
        self.entries.remove(key);
    }
}

struct ResolvedTokenParams {
    key: TokenCacheKey,
    tenant: Option<String>,
    user: Option<String>,
    subject_token: Option<String>,
}

#[derive(Deserialize)]
struct OAuthErrorPayload {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

/// Manages an ephemeral in-RAM `ES256` DPoP keypair, bounded sender-constrained
/// access token cache, RFC 8693 token exchanges, and per-request DPoP proof signing.
pub struct DpopTokenManager {
    signer: DpopSigner,
    config: ProxyDpopConfig,
    cache: tokio::sync::Mutex<TokenCache>,
}

impl fmt::Debug for DpopTokenManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DpopTokenManager")
            .field("jkt", &self.signer.jkt())
            .field("token_url", &self.config.token_url)
            .field("cache", &"[REDACTED]")
            .finish()
    }
}

impl DpopTokenManager {
    /// Construct a new [`DpopTokenManager`], validating `config.token_url` with
    /// [`canonical_htu`] and generating a fresh ephemeral P-256 keypair in RAM.
    pub fn new(mut config: ProxyDpopConfig) -> Result<Self, IdentityError> {
        config.token_url = canonical_htu(&config.token_url)?;
        let signer = DpopSigner::generate()?;
        Ok(Self {
            signer,
            config,
            cache: tokio::sync::Mutex::new(TokenCache::default()),
        })
    }

    /// Return the RFC 7638 JWK thumbprint (`jkt`) of this manager's ephemeral DPoP keypair.
    pub fn jkt(&self) -> &str {
        self.signer.jkt()
    }

    /// Return a fresh or cached DPoP-bound access token for `ctx`, coalescing concurrent
    /// token exchanges under an async mutex.
    pub async fn get_or_exchange_token(
        &self,
        client: &reqwest::Client,
        ctx: &ResolvedContext,
        metrics: &Metrics,
    ) -> Result<String, DpopClientError> {
        let resolved = self.resolve_params(ctx);
        let mut cache = self.cache.lock().await;

        let now = Instant::now();
        if let Some(cached) = cache.get_fresh(&resolved.key, now) {
            return Ok(cached);
        }

        match self.exchange_remote(client, &resolved).await {
            Ok((access_token, expires_in)) => {
                metrics.token_exchange("ok");
                let fetched_at = Instant::now();
                let lifetime = compute_refresh_lifetime(expires_in);
                let refresh_at = fetched_at.checked_add(lifetime).unwrap_or(fetched_at);
                if lifetime > Duration::ZERO {
                    cache.insert(
                        resolved.key,
                        access_token.clone(),
                        refresh_at,
                        fetched_at,
                        MAX_CACHE_ENTRIES,
                    );
                } else {
                    cache.remove(&resolved.key);
                }
                Ok(access_token)
            }
            Err(err) => {
                metrics.token_exchange("error");
                Err(err)
            }
        }
    }

    /// Evict any cached token for `ctx` (e.g. when an upstream rejects a token with `401`).
    pub async fn invalidate_token(&self, ctx: &ResolvedContext) {
        let resolved = self.resolve_params(ctx);
        let mut cache = self.cache.lock().await;
        cache.remove(&resolved.key);
    }

    /// Sign a fresh single-use RFC 9449 DPoP proof (`htm`, `htu`, `ath`, fresh UUIDv4 `jti`)
    /// for an outbound HTTP attempt.
    pub fn sign_request_proof(
        &self,
        method: &str,
        url: &str,
        access_token: &str,
    ) -> Result<String, IdentityError> {
        self.signer.sign_proof(method, url, Some(access_token))
    }

    fn resolve_params(&self, ctx: &ResolvedContext) -> ResolvedTokenParams {
        let tenant = resolve_context_field(ctx, self.config.tenant_context_key.as_deref());
        let user = resolve_context_field(ctx, self.config.user_context_key.as_deref());
        let subject_token =
            resolve_context_field(ctx, self.config.subject_token_context_key.as_deref());
        let subject_token_sha256 = subject_token.as_deref().map(sha256_array);

        ResolvedTokenParams {
            key: TokenCacheKey {
                tenant: tenant.clone(),
                user: user.clone(),
                subject_token_sha256,
            },
            tenant,
            user,
            subject_token,
        }
    }

    async fn exchange_remote(
        &self,
        client: &reqwest::Client,
        resolved: &ResolvedTokenParams,
    ) -> Result<(String, u64), DpopClientError> {
        let proof = self
            .signer
            .sign_proof("POST", &self.config.token_url, None)?;

        let req_body = TokenExchangeRequest {
            grant_type: GRANT_TYPE_TOKEN_EXCHANGE.to_string(),
            subject_token: resolved.subject_token.clone(),
            subject_token_type: resolved
                .subject_token
                .as_ref()
                .map(|_| self.config.subject_token_type.clone()),
            audience: non_blank(self.config.audience.as_deref()),
            scope: non_blank(self.config.scope.as_deref()),
            tenant: resolved.tenant.clone(),
            subject: resolved.user.clone(),
        };

        let resp = client
            .post(&self.config.token_url)
            .header("DPoP", proof)
            .form(&req_body)
            .send()
            .await
            .map_err(|e| DpopClientError::Transport(e.to_string()))?;

        let status = resp.status();
        let body_bytes = read_capped_body(resp, MAX_TOKEN_RESPONSE_BYTES).await?;

        if !status.is_success() {
            let parsed_err: Option<OAuthErrorPayload> = serde_json::from_slice(&body_bytes).ok();
            let error = parsed_err
                .as_ref()
                .and_then(|p| p.error.as_deref())
                .map(|s| truncate_chars(s, MAX_OAUTH_ERROR_CHARS));
            let description = parsed_err
                .as_ref()
                .and_then(|p| p.error_description.as_deref())
                .map(|s| truncate_chars(s, MAX_OAUTH_ERROR_CHARS));
            return Err(DpopClientError::TokenEndpointRejected {
                status: status.as_u16(),
                error,
                description,
            });
        }

        let token_resp: TokenExchangeResponse = serde_json::from_slice(&body_bytes)
            .map_err(|e| DpopClientError::InvalidResponse(format!("malformed JSON: {e}")))?;

        if !token_resp.token_type.eq_ignore_ascii_case("dpop") {
            return Err(DpopClientError::InvalidResponse(format!(
                "expected token_type 'DPoP', got '{}'",
                truncate_chars(&token_resp.token_type, 64)
            )));
        }

        if token_resp.access_token.trim().is_empty() {
            return Err(DpopClientError::InvalidResponse(
                "token endpoint returned empty access_token".into(),
            ));
        }

        if token_resp.expires_in == 0 {
            return Err(DpopClientError::InvalidResponse(
                "token endpoint returned expires_in = 0".into(),
            ));
        }

        Ok((token_resp.access_token, token_resp.expires_in))
    }
}

fn compute_refresh_lifetime(expires_in: u64) -> Duration {
    let secs = if expires_in <= REFRESH_MARGIN_SECS * 2 {
        expires_in / 2
    } else {
        expires_in - REFRESH_MARGIN_SECS
    };
    Duration::from_secs(secs)
}

fn resolve_context_field(ctx: &ResolvedContext, key_opt: Option<&str>) -> Option<String> {
    let key = key_opt?.trim();
    if key.is_empty() {
        return None;
    }
    let val = ctx.get(key)?.trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn non_blank(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn sha256_array(input: &str) -> [u8; 32] {
    let d = digest(&SHA256, input.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

async fn read_capped_body(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, DpopClientError> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(DpopClientError::InvalidResponse(format!(
                "response Content-Length ({len}) exceeds {max_bytes} byte limit"
            )));
        }
    }

    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| DpopClientError::Transport(e.to_string()))?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(DpopClientError::InvalidResponse(format!(
                "response body exceeds {max_bytes} byte limit"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ContextStore;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sample_config(token_url: String) -> ProxyDpopConfig {
        ProxyDpopConfig {
            token_url,
            audience: Some("synapse-gateway".into()),
            scope: Some("llm:chat".into()),
            tenant_context_key: Some("tenant".into()),
            user_context_key: Some("user".into()),
            subject_token_context_key: Some("subject_jwt".into()),
            subject_token_type: "urn:ietf:params:oauth:token-type:access_token".into(),
        }
    }

    #[test]
    fn rejects_invalid_token_url_at_construction() {
        let err = DpopTokenManager::new(sample_config("ftp://bad-scheme/oauth/token".into()))
            .unwrap_err();
        assert!(err.to_string().contains("scheme"));
    }

    #[test]
    fn debug_redacts_sensitive_fields() {
        let mgr =
            DpopTokenManager::new(sample_config("https://sts.local/oauth/token".into())).unwrap();
        let dbg = format!("{mgr:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(dbg.contains("https://sts.local/oauth/token"));
    }

    #[test]
    fn refresh_lifetime_handles_standard_and_short_ttls() {
        assert_eq!(compute_refresh_lifetime(300), Duration::from_secs(270));
        assert_eq!(compute_refresh_lifetime(61), Duration::from_secs(31));
        assert_eq!(compute_refresh_lifetime(60), Duration::from_secs(30));
        assert_eq!(compute_refresh_lifetime(10), Duration::from_secs(5));
        assert_eq!(compute_refresh_lifetime(1), Duration::from_secs(0));
    }

    #[test]
    fn token_cache_evicts_expired_and_oldest_when_bounded() {
        let mut cache = TokenCache::default();
        let now = Instant::now();

        for i in 0..4 {
            let key = TokenCacheKey {
                tenant: Some(format!("t-{i}")),
                user: None,
                subject_token_sha256: None,
            };
            cache.insert(
                key,
                format!("tok-{i}"),
                now + Duration::from_secs(10 + i as u64),
                now,
                3,
            );
        }

        assert_eq!(cache.entries.len(), 3);
        // Earliest-refreshing entry (t-0) should have been evicted.
        assert!(cache
            .get_fresh(
                &TokenCacheKey {
                    tenant: Some("t-0".into()),
                    user: None,
                    subject_token_sha256: None,
                },
                now,
            )
            .is_none());
        assert_eq!(
            cache.get_fresh(
                &TokenCacheKey {
                    tenant: Some("t-3".into()),
                    user: None,
                    subject_token_sha256: None,
                },
                now,
            ),
            Some("tok-3".into())
        );
    }

    #[tokio::test]
    async fn exchanges_caches_invalidates_and_enforces_response_guards() {
        let sts = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-1",
                "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
                "token_type": "DPoP",
                "expires_in": 300
            })))
            .expect(2)
            .mount(&sts)
            .await;

        let mgr =
            DpopTokenManager::new(sample_config(format!("{}/oauth/token", sts.uri()))).unwrap();
        let client = crate::http_client::build_http_client().unwrap();
        let (metrics, _reg) = Metrics::new().unwrap();
        let store = ContextStore::new(HashMap::from([
            ("tenant".into(), "acme".into()),
            ("user".into(), "alice".into()),
        ]));
        let ctx = store.resolve();

        let t1 = mgr
            .get_or_exchange_token(&client, &ctx, &metrics)
            .await
            .unwrap();
        let t2 = mgr
            .get_or_exchange_token(&client, &ctx, &metrics)
            .await
            .unwrap();
        assert_eq!(t1, "at-1");
        assert_eq!(t2, "at-1");

        // Invalidate forces a second call to the mock token endpoint.
        mgr.invalidate_token(&ctx).await;
        let t3 = mgr
            .get_or_exchange_token(&client, &ctx, &metrics)
            .await
            .unwrap();
        assert_eq!(t3, "at-1");
    }

    #[tokio::test]
    async fn rejects_oversized_or_non_dpop_token_response() {
        let sts = MockServer::start().await;
        let huge = "x".repeat(MAX_TOKEN_RESPONSE_BYTES + 1024);
        Mock::given(method("POST"))
            .and(path("/huge"))
            .respond_with(ResponseTemplate::new(200).set_body_string(huge))
            .mount(&sts)
            .await;
        Mock::given(method("POST"))
            .and(path("/bearer"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-bearer",
                "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
                "token_type": "Bearer",
                "expires_in": 300
            })))
            .mount(&sts)
            .await;

        let client = crate::http_client::build_http_client().unwrap();
        let (metrics, _reg) = Metrics::new().unwrap();
        let ctx = ContextStore::new(HashMap::new()).resolve();

        let mgr_huge = DpopTokenManager::new(sample_config(format!("{}/huge", sts.uri()))).unwrap();
        let err_huge = mgr_huge
            .get_or_exchange_token(&client, &ctx, &metrics)
            .await
            .unwrap_err();
        assert!(err_huge.to_string().contains("byte limit"));

        let mgr_bearer =
            DpopTokenManager::new(sample_config(format!("{}/bearer", sts.uri()))).unwrap();
        let err_bearer = mgr_bearer
            .get_or_exchange_token(&client, &ctx, &metrics)
            .await
            .unwrap_err();
        assert!(err_bearer
            .to_string()
            .contains("expected token_type 'DPoP'"));
    }
}
