//! RFC 9449 OAuth 2.0 Demonstrating Proof-of-Possession (DPoP) primitives.

use std::collections::{BTreeSet, HashMap};
use std::fmt;

use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::digest::{digest, SHA256};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    EcdsaKeyPair, KeyPair, ParsedPublicKey, ECDSA_P256_SHA256_FIXED,
    ECDSA_P256_SHA256_FIXED_SIGNING,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::Utc;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use url::Url;
use uuid::Uuid;

use crate::error::IdentityError;

const MAX_PROOF_JWT_LEN: usize = 8192;
const MAX_HTU_LEN: usize = 4096;
const MAX_HTM_LEN: usize = 64;
const MAX_JTI_LEN: usize = 256;
const EC_P256_COORD_LEN: usize = 32;
const EC_P256_UNCOMPRESSED_LEN: usize = 65;
const ECDSA_P256_FIXED_SIG_LEN: usize = 64;
const DEFAULT_MAX_CLOCK_SKEW_SECS: i64 = 60;
const DEFAULT_MAX_REPLAY_ENTRIES: usize = 65_536;

pub(crate) const FORBIDDEN_PRIVATE_JWK_FIELDS: &[&str] =
    &["d", "k", "p", "q", "dp", "dq", "qi", "oth"];

/// Canonicalize an HTTP target URI (`htu`) per RFC 9449 §4.2.
///
/// Accepts only `http` and `https` URIs without userinfo, normalizes scheme, host,
/// and default ports (`80`/`443`), and strips query and fragment components.
pub fn canonical_htu(raw_uri: &str) -> Result<String, IdentityError> {
    if raw_uri.is_empty() || raw_uri.len() > MAX_HTU_LEN {
        return Err(IdentityError::InvalidDpop(format!(
            "DPoP htu length must be 1..={MAX_HTU_LEN} bytes"
        )));
    }

    let mut url = Url::parse(raw_uri)
        .map_err(|e| IdentityError::InvalidDpop(format!("invalid DPoP htu URI: {e}")))?;

    if !matches!(url.scheme(), "http" | "https") {
        return Err(IdentityError::InvalidDpop(format!(
            "DPoP htu scheme must be 'http' or 'https', got '{}'",
            url.scheme()
        )));
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(IdentityError::InvalidDpop(
            "DPoP htu URI must not contain userinfo".into(),
        ));
    }

    if url.host_str().is_none_or(str::is_empty) {
        return Err(IdentityError::InvalidDpop(
            "DPoP htu URI must contain a host".into(),
        ));
    }

    url.set_query(None);
    url.set_fragment(None);
    Ok(url.to_string())
}

/// Compute an RFC 7638 SHA-256 thumbprint (`jkt`) for an EC P-256 public JWK.
///
/// Rejects private key fields (such as `"d"` per RFC 9449 §4.3), non-P-256 keys,
/// non-canonical base64url coordinates, and points not on the NIST P-256 curve.
pub fn compute_ec_jkt(jwk: &Value) -> Result<String, IdentityError> {
    let (jkt, _) = parse_ec_p256_jwk(jwk)?;
    Ok(jkt)
}

fn parse_ec_p256_jwk(jwk: &Value) -> Result<(String, ParsedPublicKey), IdentityError> {
    let obj = jwk
        .as_object()
        .ok_or_else(|| IdentityError::InvalidDpop("DPoP JWK must be a JSON object".into()))?;

    for &field in FORBIDDEN_PRIVATE_JWK_FIELDS {
        if obj.contains_key(field) {
            return Err(IdentityError::InvalidDpop(format!(
                "DPoP JWK must not contain private key parameter '{field}'"
            )));
        }
    }

    let kty = obj
        .get("kty")
        .and_then(Value::as_str)
        .ok_or_else(|| IdentityError::InvalidDpop("DPoP JWK missing string 'kty'".into()))?;
    if kty != "EC" {
        return Err(IdentityError::InvalidDpop(format!(
            "DPoP JWK 'kty' must be 'EC', got '{kty}'"
        )));
    }

    let crv = obj
        .get("crv")
        .and_then(Value::as_str)
        .ok_or_else(|| IdentityError::InvalidDpop("DPoP JWK missing string 'crv'".into()))?;
    if crv != "P-256" {
        return Err(IdentityError::InvalidDpop(format!(
            "DPoP JWK 'crv' must be 'P-256', got '{crv}'"
        )));
    }

    let x_b64 = obj.get("x").and_then(Value::as_str).ok_or_else(|| {
        IdentityError::InvalidDpop("DPoP JWK missing string 'x' coordinate".into())
    })?;
    let y_b64 = obj.get("y").and_then(Value::as_str).ok_or_else(|| {
        IdentityError::InvalidDpop("DPoP JWK missing string 'y' coordinate".into())
    })?;

    let parsed_pub_key =
        parse_ec_p256_public_key_coords(x_b64, y_b64).map_err(IdentityError::InvalidDpop)?;

    // RFC 7638 §3.1 lexicographical canonical JSON representation for EC keys.
    let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x_b64}","y":"{y_b64}"}}"#);
    let jkt = sha256_b64url(canonical.as_bytes());

    Ok((jkt, parsed_pub_key))
}

pub(crate) fn parse_ec_p256_public_key_coords(
    x_b64: &str,
    y_b64: &str,
) -> Result<ParsedPublicKey, String> {
    let x_bytes = decode_b64url_strict_raw(x_b64, "EC JWK 'x'")?;
    let y_bytes = decode_b64url_strict_raw(y_b64, "EC JWK 'y'")?;

    if x_bytes.len() != EC_P256_COORD_LEN || y_bytes.len() != EC_P256_COORD_LEN {
        return Err(format!(
            "P-256 JWK coordinates must each be {EC_P256_COORD_LEN} bytes"
        ));
    }

    let mut uncompressed = [0u8; EC_P256_UNCOMPRESSED_LEN];
    uncompressed[0] = 0x04;
    uncompressed[1..33].copy_from_slice(&x_bytes);
    uncompressed[33..65].copy_from_slice(&y_bytes);

    // Validate that `0x04 || x || y` is a valid affine point on NIST P-256.
    ParsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, uncompressed)
        .map_err(|_| "JWK coordinates are not a valid P-256 curve point".to_owned())
}

pub(crate) fn decode_b64url_strict_raw(input: &str, field: &str) -> Result<Vec<u8>, String> {
    if input.is_empty() || input.contains('=') {
        return Err(format!("invalid base64url encoding in {field}"));
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(input)
        .map_err(|_| format!("invalid base64url encoding in {field}"))?;
    if URL_SAFE_NO_PAD.encode(&decoded) != input {
        return Err(format!("non-canonical base64url encoding in {field}"));
    }
    Ok(decoded)
}

fn decode_b64url_strict(input: &str, field: &str) -> Result<Vec<u8>, IdentityError> {
    decode_b64url_strict_raw(input, field).map_err(IdentityError::InvalidDpop)
}

fn sha256_b64url(data: &[u8]) -> String {
    let hash = digest(&SHA256, data);
    URL_SAFE_NO_PAD.encode(hash.as_ref())
}

fn validate_http_method_token(htm: &str) -> Result<(), IdentityError> {
    if htm.is_empty() || htm.len() > MAX_HTM_LEN {
        return Err(IdentityError::InvalidDpop(
            "DPoP htm must be a non-empty HTTP method token".into(),
        ));
    }
    let is_tchar = |b: u8| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
    };
    if !htm.bytes().all(is_tchar) {
        return Err(IdentityError::InvalidDpop(format!(
            "DPoP htm contains invalid HTTP token characters: '{htm}'"
        )));
    }
    Ok(())
}

/// Ephemeral in-memory `ES256` (ECDSA P-256 + SHA-256) DPoP proof signer.
pub struct DpopSigner {
    key_pair: EcdsaKeyPair,
    public_jwk: Value,
    jkt: String,
}

impl fmt::Debug for DpopSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DpopSigner")
            .field("jkt", &self.jkt)
            .field("public_jwk", &self.public_jwk)
            .finish_non_exhaustive()
    }
}

impl DpopSigner {
    /// Generate a fresh ephemeral P-256 keypair for signing DPoP proofs.
    pub fn generate() -> Result<Self, IdentityError> {
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .map_err(|_| {
                    IdentityError::InvalidDpop("failed to generate P-256 DPoP keypair".into())
                })?;
        Self::from_pkcs8_der(pkcs8.as_ref())
    }

    /// Construct a `DpopSigner` from PKCS#8 v1 DER private key bytes.
    pub fn from_pkcs8_der(der: &[u8]) -> Result<Self, IdentityError> {
        let key_pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der).map_err(|e| {
                IdentityError::InvalidDpop(format!("invalid P-256 PKCS#8 key for DPoP: {e}"))
            })?;

        let pub_bytes = key_pair.public_key().as_ref();
        if pub_bytes.len() != EC_P256_UNCOMPRESSED_LEN || pub_bytes[0] != 0x04 {
            return Err(IdentityError::InvalidDpop(
                "unexpected SEC1 public key encoding from P-256 keypair".into(),
            ));
        }

        let x = URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]);
        let y = URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]);
        let public_jwk = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": x,
            "y": y,
        });
        let jkt = compute_ec_jkt(&public_jwk)?;

        Ok(Self {
            key_pair,
            public_jwk,
            jkt,
        })
    }

    /// Return the public JWK (`{"kty":"EC","crv":"P-256","x":...,"y":...}`) embedded in proof headers.
    pub fn public_jwk(&self) -> &Value {
        &self.public_jwk
    }

    /// Return the RFC 7638 SHA-256 thumbprint (`jkt`) of this signer's public key.
    pub fn jkt(&self) -> &str {
        &self.jkt
    }

    /// Sign an RFC 9449 DPoP proof JWT using the current wall-clock timestamp and a random UUIDv4 `jti`.
    pub fn sign_proof(
        &self,
        htm: &str,
        htu: &str,
        access_token: Option<&str>,
    ) -> Result<String, IdentityError> {
        let now = Utc::now().timestamp();
        let jti = Uuid::new_v4().to_string();
        self.sign_proof_at(htm, htu, access_token, now, &jti)
    }

    /// Sign an RFC 9449 DPoP proof JWT with explicit `iat` and `jti` values.
    pub fn sign_proof_at(
        &self,
        htm: &str,
        htu: &str,
        access_token: Option<&str>,
        iat: i64,
        jti: &str,
    ) -> Result<String, IdentityError> {
        validate_http_method_token(htm)?;
        if jti.is_empty() || jti.len() > MAX_JTI_LEN {
            return Err(IdentityError::InvalidDpop(format!(
                "DPoP jti length must be 1..={MAX_JTI_LEN} bytes"
            )));
        }

        let htm_upper = htm.to_ascii_uppercase();
        let normalized_htu = canonical_htu(htu)?;

        let header = json!({
            "typ": "dpop+jwt",
            "alg": "ES256",
            "jwk": self.public_jwk,
        });

        let mut claims = Map::with_capacity(5);
        claims.insert("jti".into(), Value::String(jti.to_owned()));
        claims.insert("htm".into(), Value::String(htm_upper));
        claims.insert("htu".into(), Value::String(normalized_htu));
        claims.insert("iat".into(), Value::Number(iat.into()));

        if let Some(token) = access_token {
            if token.is_empty() {
                return Err(IdentityError::InvalidDpop(
                    "DPoP access_token must not be empty".into(),
                ));
            }
            claims.insert("ath".into(), Value::String(sha256_b64url(token.as_bytes())));
        }

        let header_bytes = serde_json::to_vec(&header).map_err(|e| {
            IdentityError::InvalidDpop(format!("failed to serialize DPoP header: {e}"))
        })?;
        let claims_bytes = serde_json::to_vec(&Value::Object(claims)).map_err(|e| {
            IdentityError::InvalidDpop(format!("failed to serialize DPoP claims: {e}"))
        })?;

        let header_b64 = URL_SAFE_NO_PAD.encode(&header_bytes);
        let claims_b64 = URL_SAFE_NO_PAD.encode(&claims_bytes);
        let signing_input = format!("{header_b64}.{claims_b64}");

        let sig = self
            .key_pair
            .sign(&SystemRandom::new(), signing_input.as_bytes())
            .map_err(|_| IdentityError::InvalidDpop("failed to sign DPoP proof".into()))?;
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());

        Ok(format!("{signing_input}.{sig_b64}"))
    }
}

/// Verified claims and key thumbprint extracted from a valid DPoP proof JWT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDpopProof {
    /// RFC 7638 SHA-256 thumbprint of the verified EC P-256 public key.
    pub jkt: String,
    /// Unique token identifier (`jti`) recorded in the replay cache.
    pub jti: String,
    /// Issued-at Unix timestamp (`iat`).
    pub iat: i64,
    /// Verified HTTP method (`htm`).
    pub htm: String,
    /// Canonicalized HTTP target URI (`htu`).
    pub htu: String,
}

type ReplayKey = (String, String);

#[derive(Debug)]
struct ReplayCache {
    max_entries: usize,
    ttl_secs: i64,
    state: Mutex<ReplayState>,
}

#[derive(Debug, Default)]
struct ReplayState {
    next_seq: u64,
    entries: HashMap<ReplayKey, (i64, u64)>,
    by_expiry: BTreeSet<(i64, u64, ReplayKey)>,
}

impl ReplayCache {
    fn new(max_entries: usize, ttl_secs: i64) -> Self {
        Self {
            max_entries: max_entries.max(1),
            ttl_secs: ttl_secs.max(1),
            state: Mutex::new(ReplayState::default()),
        }
    }

    fn check_and_insert(&self, jkt: &str, jti: &str, now: i64) -> Result<(), IdentityError> {
        let mut state = self.state.lock();

        // 1. Evict all expired entries (`expires_at <= now`).
        while state
            .by_expiry
            .first()
            .is_some_and(|(expires_at, _, _)| *expires_at <= now)
        {
            if let Some((_, _, expired_key)) = state.by_expiry.pop_first() {
                state.entries.remove(&expired_key);
            }
        }

        // 2. Reject replayed `(jkt, jti)` pair (RFC 9449 §11.1).
        let key = (jkt.to_owned(), jti.to_owned());
        if state.entries.contains_key(&key) {
            return Err(IdentityError::ReplayDetected);
        }

        // 3. Enforce bounded capacity by evicting earliest-expiring entry first.
        while state.entries.len() >= self.max_entries {
            if let Some((_, _, oldest_key)) = state.by_expiry.pop_first() {
                state.entries.remove(&oldest_key);
            } else {
                break;
            }
        }

        // 4. Record `((jkt, jti), expires_at)`.
        let seq = state.next_seq;
        state.next_seq = state.next_seq.wrapping_add(1);
        let expires_at = now.saturating_add(self.ttl_secs);
        state.entries.insert(key.clone(), (expires_at, seq));
        state.by_expiry.insert((expires_at, seq, key));

        Ok(())
    }
}

/// Stateful RFC 9449 DPoP proof verifier with bounded `(jkt, jti)` replay cache.
#[derive(Debug)]
pub struct DpopVerifier {
    max_clock_skew_secs: i64,
    replay_cache: ReplayCache,
}

impl Default for DpopVerifier {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CLOCK_SKEW_SECS, DEFAULT_MAX_REPLAY_ENTRIES)
    }
}

impl DpopVerifier {
    /// Create a new DPoP verifier with the given clock-skew tolerance and replay cache capacity.
    pub fn new(max_clock_skew_secs: i64, max_replay_entries: usize) -> Self {
        let skew = max_clock_skew_secs.max(0);
        // `verify_proof_at` accepts `iat` in `[now - skew, now + skew]` (`2 * skew + 1` inclusive
        // seconds), so a proof with `iat = t0 + skew` verified at `t0` remains within skew until
        // `t0 + 2 * skew` inclusive and must stay cached until `t0 + 2 * skew + 1`.
        let ttl_secs = skew.saturating_mul(2).saturating_add(1);
        Self {
            max_clock_skew_secs: skew,
            replay_cache: ReplayCache::new(max_replay_entries, ttl_secs),
        }
    }

    /// Verify an RFC 9449 DPoP proof against the current wall-clock timestamp.
    pub fn verify_proof(
        &self,
        proof_jwt: &str,
        expected_htm: &str,
        expected_htu: &str,
        access_token: Option<&str>,
        expected_jkt: Option<&str>,
    ) -> Result<VerifiedDpopProof, IdentityError> {
        let now = Utc::now().timestamp();
        self.verify_proof_at(
            proof_jwt,
            expected_htm,
            expected_htu,
            access_token,
            expected_jkt,
            now,
        )
    }

    /// Verify an RFC 9449 DPoP proof at an explicit Unix timestamp (`now_unix_secs`).
    pub fn verify_proof_at(
        &self,
        proof_jwt: &str,
        expected_htm: &str,
        expected_htu: &str,
        access_token: Option<&str>,
        expected_jkt: Option<&str>,
        now_unix_secs: i64,
    ) -> Result<VerifiedDpopProof, IdentityError> {
        // 1. Validate caller expectations & split compact JWS (`header.payload.signature`).
        validate_http_method_token(expected_htm)?;
        let target_htu = canonical_htu(expected_htu)?;

        if proof_jwt.is_empty() || proof_jwt.len() > MAX_PROOF_JWT_LEN {
            return Err(IdentityError::InvalidDpop(format!(
                "DPoP proof length must be 1..={MAX_PROOF_JWT_LEN} bytes"
            )));
        }

        let mut segments = proof_jwt.split('.');
        let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) = (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ) else {
            return Err(IdentityError::InvalidDpop(
                "DPoP proof must have exactly 3 JWT segments".into(),
            ));
        };

        // 2. Decode base64url-no-pad segments.
        let header_bytes = decode_b64url_strict(header_b64, "DPoP header")?;
        let payload_bytes = decode_b64url_strict(payload_b64, "DPoP payload")?;
        let sig_bytes = decode_b64url_strict(sig_b64, "DPoP signature")?;

        if sig_bytes.len() != ECDSA_P256_FIXED_SIG_LEN {
            return Err(IdentityError::InvalidDpop(format!(
                "DPoP ES256 signature must be {ECDSA_P256_FIXED_SIG_LEN} bytes, got {}",
                sig_bytes.len()
            )));
        }

        // 3. Validate JOSE protected header (`typ`, `alg`, `jwk`, no unsupported `crit`).
        let header_val: Value = serde_json::from_slice(&header_bytes)
            .map_err(|e| IdentityError::InvalidDpop(format!("invalid DPoP header JSON: {e}")))?;
        let header_obj = header_val.as_object().ok_or_else(|| {
            IdentityError::InvalidDpop("DPoP header must be a JSON object".into())
        })?;

        if header_obj.contains_key("crit") {
            return Err(IdentityError::InvalidDpop(
                "unsupported critical header parameter 'crit' in DPoP proof".into(),
            ));
        }

        let typ = header_obj
            .get("typ")
            .and_then(Value::as_str)
            .ok_or_else(|| IdentityError::InvalidDpop("DPoP header missing string 'typ'".into()))?;
        if !typ.eq_ignore_ascii_case("dpop+jwt") {
            return Err(IdentityError::InvalidDpop(format!(
                "DPoP header 'typ' must be 'dpop+jwt', got '{typ}'"
            )));
        }

        let alg = header_obj
            .get("alg")
            .and_then(Value::as_str)
            .ok_or_else(|| IdentityError::InvalidDpop("DPoP header missing string 'alg'".into()))?;
        if alg != "ES256" {
            return Err(IdentityError::InvalidDpop(format!(
                "DPoP header 'alg' must be 'ES256', got '{alg}'"
            )));
        }

        let jwk = header_obj
            .get("jwk")
            .ok_or_else(|| IdentityError::InvalidDpop("DPoP header missing 'jwk'".into()))?;
        let (jkt, parsed_pub_key) = parse_ec_p256_jwk(jwk)?;

        // 4. Verify cryptographic ES256 signature over `"{header_b64}.{payload_b64}"`.
        let signing_input_len = header_b64.len() + 1 + payload_b64.len();
        let signing_input = &proof_jwt.as_bytes()[..signing_input_len];
        parsed_pub_key
            .verify_sig(signing_input, &sig_bytes)
            .map_err(|_| IdentityError::InvalidDpop("DPoP signature verification failed".into()))?;

        // Check `expected_jkt` binding (`cnf.jkt`) in constant time.
        if let Some(exp_jkt) = expected_jkt {
            if verify_slices_are_equal(jkt.as_bytes(), exp_jkt.as_bytes()).is_err() {
                return Err(IdentityError::InvalidDpop(
                    "DPoP proof key thumbprint does not match expected cnf.jkt".into(),
                ));
            }
        }

        // 5. Validate JWT payload claims (`jti`, `htm`, `htu`, `iat`, `ath`).
        let payload_val: Value = serde_json::from_slice(&payload_bytes)
            .map_err(|e| IdentityError::InvalidDpop(format!("invalid DPoP payload JSON: {e}")))?;
        let payload_obj = payload_val.as_object().ok_or_else(|| {
            IdentityError::InvalidDpop("DPoP payload must be a JSON object".into())
        })?;

        let jti = payload_obj
            .get("jti")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                IdentityError::InvalidDpop("DPoP payload missing string 'jti'".into())
            })?;
        if jti.is_empty() || jti.len() > MAX_JTI_LEN {
            return Err(IdentityError::InvalidDpop(format!(
                "DPoP 'jti' length must be 1..={MAX_JTI_LEN} bytes"
            )));
        }

        let htm = payload_obj
            .get("htm")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                IdentityError::InvalidDpop("DPoP payload missing string 'htm'".into())
            })?;
        if htm != expected_htm {
            return Err(IdentityError::InvalidDpop(format!(
                "DPoP 'htm' mismatch: expected '{expected_htm}', got '{htm}'"
            )));
        }

        let htu_raw = payload_obj
            .get("htu")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                IdentityError::InvalidDpop("DPoP payload missing string 'htu'".into())
            })?;
        if htu_raw.contains(['?', '#']) {
            return Err(IdentityError::InvalidDpop(
                "DPoP 'htu' claim must not contain query or fragment components".into(),
            ));
        }
        let claim_htu = canonical_htu(htu_raw)?;
        if claim_htu != target_htu {
            return Err(IdentityError::InvalidDpop(format!(
                "DPoP 'htu' mismatch: expected '{target_htu}', got '{claim_htu}'"
            )));
        }

        let iat = payload_obj
            .get("iat")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                IdentityError::InvalidDpop("DPoP payload missing integer 'iat'".into())
            })?;
        let min_iat = now_unix_secs.saturating_sub(self.max_clock_skew_secs);
        let max_iat = now_unix_secs.saturating_add(self.max_clock_skew_secs);
        if iat < min_iat || iat > max_iat {
            return Err(IdentityError::InvalidDpop(format!(
                "DPoP 'iat' ({iat}) outside allowed clock skew window [{min_iat}, {max_iat}]"
            )));
        }

        match access_token {
            Some(token) => {
                if token.is_empty() {
                    return Err(IdentityError::InvalidDpop(
                        "expected access_token must not be empty".into(),
                    ));
                }
                let ath = payload_obj
                    .get("ath")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        IdentityError::InvalidDpop(
                            "DPoP payload missing required 'ath' claim for access token".into(),
                        )
                    })?;
                let expected_ath = sha256_b64url(token.as_bytes());
                if verify_slices_are_equal(ath.as_bytes(), expected_ath.as_bytes()).is_err() {
                    return Err(IdentityError::InvalidDpop(
                        "DPoP 'ath' claim does not match access token hash".into(),
                    ));
                }
            }
            None => {
                if payload_obj.contains_key("ath") {
                    return Err(IdentityError::InvalidDpop(
                        "DPoP payload must not contain 'ath' when no access token is presented"
                            .into(),
                    ));
                }
            }
        }

        // 6. Replay check (performed last so unauthenticated/invalid proofs cannot pollute cache).
        self.replay_cache
            .check_and_insert(&jkt, jti, now_unix_secs)?;

        Ok(VerifiedDpopProof {
            jkt,
            jti: jti.to_owned(),
            iat,
            htm: htm.to_owned(),
            htu: claim_htu,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::ECDSA_P384_SHA384_FIXED_SIGNING;
    use base64::engine::general_purpose::STANDARD;

    fn make_custom_jwt(key_pair: &EcdsaKeyPair, header: &Value, claims: &Value) -> String {
        let h_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).unwrap());
        let p_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        let signing_input = format!("{h_b64}.{p_b64}");
        let sig = key_pair
            .sign(&SystemRandom::new(), signing_input.as_bytes())
            .unwrap();
        let s_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        format!("{signing_input}.{s_b64}")
    }

    fn key_pair_to_jwk(key_pair: &EcdsaKeyPair) -> Value {
        let pub_bytes = key_pair.public_key().as_ref();
        assert_eq!(pub_bytes.len(), 65);
        assert_eq!(pub_bytes[0], 0x04);
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]),
        })
    }

    #[test]
    fn rfc7638_ec_jkt_matches_rfc9449_and_nist_p256_vectors() {
        // Official RFC 9449 §4.2 DPoP JWK -> RFC 9449 §6.1 `cnf.jkt` vector
        let rfc9449_jwk = json!({
            "typ": "dpop+jwt",
            "kid": "ignored-extra-member",
            "y": "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA",
            "x": "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs",
            "crv": "P-256",
            "kty": "EC"
        });
        assert_eq!(
            compute_ec_jkt(&rfc9449_jwk).unwrap(),
            "0ZcOCORZNYy-DWpqq30jZyJGHTN0d2HglBV3uiguA4I"
        );

        // NIST FIPS 186-4 P-256 generator point G deterministic vector
        let nist_g_jwk = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": "axfR8uEsQkf4vOblY6RA8ncDfYEt6zOg9KE5RdiYwpY",
            "y": "T-NC4v4af5uO5-tKfA-eFivOM1drMV7Oy7ZAaDe_UfU",
        });
        assert_eq!(
            compute_ec_jkt(&nist_g_jwk).unwrap(),
            "xx0BcA-wMohw8atYDJOe6peGModklG2wRHBlXHMvl0M"
        );
    }

    #[test]
    fn compute_ec_jkt_rejects_private_material_and_malformed_jwks() {
        // Private parameter `d` MUST be rejected (RFC 9449 §4.3)
        let with_d = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs",
            "y": "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA",
            "d": "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs"
        });
        assert!(matches!(
            compute_ec_jkt(&with_d),
            Err(IdentityError::InvalidDpop(_))
        ));

        // Non-object JWK
        assert!(matches!(
            compute_ec_jkt(&json!("not-an-object")),
            Err(IdentityError::InvalidDpop(_))
        ));

        // Wrong kty / crv
        let wrong_kty = json!({
            "kty": "OKP",
            "crv": "P-256",
            "x": "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs",
            "y": "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA",
        });
        assert!(matches!(
            compute_ec_jkt(&wrong_kty),
            Err(IdentityError::InvalidDpop(_))
        ));

        let wrong_crv = json!({
            "kty": "EC",
            "crv": "P-384",
            "x": "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs",
            "y": "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA",
        });
        assert!(matches!(
            compute_ec_jkt(&wrong_crv),
            Err(IdentityError::InvalidDpop(_))
        ));

        // Base64 padding `=` rejected
        let padded = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs=",
            "y": "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA",
        });
        assert!(matches!(
            compute_ec_jkt(&padded),
            Err(IdentityError::InvalidDpop(_))
        ));

        // Standard base64 (`+` / `/`) rejected
        let std_b64 = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": STANDARD.encode([1u8; 32]).trim_end_matches('='),
            "y": "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA+",
        });
        assert!(matches!(
            compute_ec_jkt(&std_b64),
            Err(IdentityError::InvalidDpop(_))
        ));

        // Non-32-byte coordinate rejected
        let short_x = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": URL_SAFE_NO_PAD.encode([7u8; 31]),
            "y": "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA",
        });
        assert!(matches!(
            compute_ec_jkt(&short_x),
            Err(IdentityError::InvalidDpop(_))
        ));

        // 32-byte coordinates NOT on NIST P-256 curve rejected
        let off_curve = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": URL_SAFE_NO_PAD.encode([0u8; 32]),
            "y": URL_SAFE_NO_PAD.encode([0u8; 32]),
        });
        assert!(matches!(
            compute_ec_jkt(&off_curve),
            Err(IdentityError::InvalidDpop(_))
        ));
    }

    #[test]
    fn canonical_htu_normalizes_and_rejects_invalid_uris() {
        assert_eq!(
            canonical_htu("HTTPS://Example.COM:443/mcp/v1?foo=bar&baz=1#frag").unwrap(),
            "https://example.com/mcp/v1"
        );
        assert_eq!(
            canonical_htu("HTTP://API.Example.com:80/OAuth/Token?grant=1").unwrap(),
            "http://api.example.com/OAuth/Token"
        );
        assert_eq!(
            canonical_htu("https://gateway.internal:8443/mcp?debug=true#top").unwrap(),
            "https://gateway.internal:8443/mcp"
        );
        assert_eq!(
            canonical_htu("http://localhost:8080/mcp").unwrap(),
            "http://localhost:8080/mcp"
        );

        // Reject unsupported schemes, relative URIs, and userinfo
        for bad in [
            "",
            "/mcp",
            "ftp://example.com/resource",
            "ws://example.com/socket",
            "spiffe://corp.internal/ns/default/sa/agent",
            "https://user:secret@example.com/mcp",
            "https://user@example.com/mcp",
        ] {
            assert!(
                matches!(canonical_htu(bad), Err(IdentityError::InvalidDpop(_))),
                "expected canonical_htu({bad:?}) to fail"
            );
        }
    }

    #[test]
    fn signer_pkcs8_roundtrip_and_end_to_end_verification() {
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .unwrap();
        let signer_a = DpopSigner::from_pkcs8_der(pkcs8.as_ref()).unwrap();
        let signer_b = DpopSigner::from_pkcs8_der(pkcs8.as_ref()).unwrap();
        assert_eq!(signer_a.jkt(), signer_b.jkt());
        assert_eq!(signer_a.public_jwk(), signer_b.public_jwk());

        // Wrong curve PKCS#8 (P-384) and garbage DER must be rejected
        let p384_pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, &SystemRandom::new())
                .unwrap();
        assert!(matches!(
            DpopSigner::from_pkcs8_der(p384_pkcs8.as_ref()),
            Err(IdentityError::InvalidDpop(_))
        ));
        assert!(matches!(
            DpopSigner::from_pkcs8_der(b"not-valid-pkcs8"),
            Err(IdentityError::InvalidDpop(_))
        ));

        // Signer input validation
        assert!(matches!(
            signer_a.sign_proof("", "https://auth.example.com/oauth/token", None),
            Err(IdentityError::InvalidDpop(_))
        ));
        assert!(matches!(
            signer_a.sign_proof("POST /bad", "https://auth.example.com/oauth/token", None),
            Err(IdentityError::InvalidDpop(_))
        ));
        assert!(matches!(
            signer_a.sign_proof("POST", "https://gw.example.com/mcp", Some("")),
            Err(IdentityError::InvalidDpop(_))
        ));

        let verifier = DpopVerifier::default();

        // 1. Token-endpoint proof (no access_token -> no `ath`)
        let token_proof = signer_a
            .sign_proof(
                "post",
                "HTTPS://auth.example.com:443/oauth/token?foo=1",
                None,
            )
            .unwrap();
        let verified_token = verifier
            .verify_proof(
                &token_proof,
                "POST",
                "https://auth.example.com/oauth/token",
                None,
                None,
            )
            .unwrap();
        assert_eq!(verified_token.jkt, signer_a.jkt());
        assert_eq!(verified_token.htm, "POST");
        assert_eq!(verified_token.htu, "https://auth.example.com/oauth/token");

        // 2. Resource-server proof (with access_token -> `ath` + `expected_jkt` binding)
        let ephemeral = DpopSigner::generate().unwrap();
        let access_token = "eyJhbGciOiJFUzI1NiJ9.synthetic_access_token.sig";
        let resource_proof = ephemeral
            .sign_proof(
                "POST",
                "https://gw.example.com:8443/mcp",
                Some(access_token),
            )
            .unwrap();
        let verified_res = verifier
            .verify_proof(
                &resource_proof,
                "POST",
                "https://gw.example.com:8443/mcp?session_id=abc#ignore",
                Some(access_token),
                Some(ephemeral.jkt()),
            )
            .unwrap();
        assert_eq!(verified_res.jkt, ephemeral.jkt());
        assert_eq!(verified_res.htm, "POST");
        assert_eq!(verified_res.htu, "https://gw.example.com:8443/mcp");
    }

    #[test]
    fn replay_detection_expiry_and_bounded_capacity_eviction() {
        let signer = DpopSigner::generate().unwrap();
        // Skew = 30s -> replay TTL = 2 * 30 + 1 = 61s; max capacity = 3 entries
        let verifier = DpopVerifier::new(30, 3);
        let now = 1_700_000_000_i64;

        let proof1 = signer
            .sign_proof_at(
                "POST",
                "https://gw.example.com/mcp",
                Some("tok-1"),
                now,
                "jti-1",
            )
            .unwrap();

        // First presentation succeeds
        verifier
            .verify_proof_at(
                &proof1,
                "POST",
                "https://gw.example.com/mcp",
                Some("tok-1"),
                Some(signer.jkt()),
                now,
            )
            .unwrap();

        // Immediate replay of exact proof -> ReplayDetected
        assert!(matches!(
            verifier.verify_proof_at(
                &proof1,
                "POST",
                "https://gw.example.com/mcp",
                Some("tok-1"),
                Some(signer.jkt()),
                now + 10,
            ),
            Err(IdentityError::ReplayDetected)
        ));

        // Even a freshly re-signed proof reusing `jti-1` within TTL -> ReplayDetected
        let proof1_resigned = signer
            .sign_proof_at(
                "POST",
                "https://gw.example.com/mcp",
                Some("tok-1"),
                now + 20,
                "jti-1",
            )
            .unwrap();
        assert!(matches!(
            verifier.verify_proof_at(
                &proof1_resigned,
                "POST",
                "https://gw.example.com/mcp",
                Some("tok-1"),
                Some(signer.jkt()),
                now + 20,
            ),
            Err(IdentityError::ReplayDetected)
        ));

        // After replay window expires (`expires_at = now + 61`), `jti-1` is evicted
        let later = now + 61;
        let proof1_after_expiry = signer
            .sign_proof_at(
                "POST",
                "https://gw.example.com/mcp",
                Some("tok-1"),
                later,
                "jti-1",
            )
            .unwrap();
        verifier
            .verify_proof_at(
                &proof1_after_expiry,
                "POST",
                "https://gw.example.com/mcp",
                Some("tok-1"),
                Some(signer.jkt()),
                later,
            )
            .unwrap();

        // Bounded capacity test (`max_replay_entries = 3`):
        // Cache currently has `jti-1` (expires `later + 60`).
        // Insert `jti-2` at `later + 1`, `jti-3` at `later + 2`, then `jti-4` at `later + 3`.
        // Inserting `jti-4` must evict `jti-1` (earliest expiry) while keeping `jti-2` & `jti-3`!
        for (offset, jti) in [(1, "jti-2"), (2, "jti-3"), (3, "jti-4")] {
            let p = signer
                .sign_proof_at(
                    "POST",
                    "https://gw.example.com/mcp",
                    Some("tok-1"),
                    later + offset,
                    jti,
                )
                .unwrap();
            verifier
                .verify_proof_at(
                    &p,
                    "POST",
                    "https://gw.example.com/mcp",
                    Some("tok-1"),
                    Some(signer.jkt()),
                    later + offset,
                )
                .unwrap();
        }

        // `jti-2`, `jti-3`, and `jti-4` are still in cache -> ReplayDetected
        for jti in ["jti-2", "jti-3", "jti-4"] {
            let dup = signer
                .sign_proof_at(
                    "POST",
                    "https://gw.example.com/mcp",
                    Some("tok-1"),
                    later + 4,
                    jti,
                )
                .unwrap();
            assert!(matches!(
                verifier.verify_proof_at(
                    &dup,
                    "POST",
                    "https://gw.example.com/mcp",
                    Some("tok-1"),
                    Some(signer.jkt()),
                    later + 4,
                ),
                Err(IdentityError::ReplayDetected)
            ));
        }

        // `jti-1` was evicted due to capacity bound -> accepted again
        let jti1_again = signer
            .sign_proof_at(
                "POST",
                "https://gw.example.com/mcp",
                Some("tok-1"),
                later + 4,
                "jti-1",
            )
            .unwrap();
        verifier
            .verify_proof_at(
                &jti1_again,
                "POST",
                "https://gw.example.com/mcp",
                Some("tok-1"),
                Some(signer.jkt()),
                later + 4,
            )
            .unwrap();
    }

    #[test]
    fn verifier_rejects_tampered_malformed_and_mismatched_proofs() {
        let key_pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap();
        let pkcs8 = key_pair.to_pkcs8v1().unwrap();
        let signer = DpopSigner::from_pkcs8_der(pkcs8.as_ref()).unwrap();
        let other_signer = DpopSigner::generate().unwrap();
        let verifier = DpopVerifier::new(60, 1024);
        let now = 1_700_000_000_i64;
        let htu = "https://gw.example.com/mcp";

        // 1. Extra segments (`a.b.c.d`) & missing segments & oversized proof
        let valid = signer
            .sign_proof_at("POST", htu, Some("tok"), now, "jti-struct")
            .unwrap();
        assert!(matches!(
            verifier.verify_proof_at(
                &format!("{valid}.extra"),
                "POST",
                htu,
                Some("tok"),
                None,
                now
            ),
            Err(IdentityError::InvalidDpop(_))
        ));
        assert!(matches!(
            verifier.verify_proof_at("only.two", "POST", htu, Some("tok"), None, now),
            Err(IdentityError::InvalidDpop(_))
        ));
        assert!(matches!(
            verifier.verify_proof_at(&"a".repeat(9000), "POST", htu, Some("tok"), None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        // 2. Tampered payload & tampered signature
        let parts: Vec<&str> = valid.split('.').collect();
        let tampered_claims = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({
                "jti": "jti-tampered",
                "htm": "POST",
                "htu": htu,
                "iat": now,
            }))
            .unwrap(),
        );
        let tampered_payload_jwt = format!("{}.{}.{}", parts[0], tampered_claims, parts[2]);
        assert!(matches!(
            verifier.verify_proof_at(&tampered_payload_jwt, "POST", htu, None, None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        let mut sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        sig_bytes[0] ^= 0x01;
        let bad_sig_jwt = format!(
            "{}.{}.{}",
            parts[0],
            parts[1],
            URL_SAFE_NO_PAD.encode(&sig_bytes)
        );
        assert!(matches!(
            verifier.verify_proof_at(&bad_sig_jwt, "POST", htu, Some("tok"), None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        // 3. Lowercase `htm` in signed claims when `"POST"` expected must fail (case-sensitive RFC 9449 §4.3)
        let jwk = key_pair_to_jwk(&key_pair);
        let lower_htm_jwt = make_custom_jwt(
            &key_pair,
            &json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": jwk}),
            &json!({"jti": "jti-lower", "htm": "post", "htu": htu, "iat": now}),
        );
        assert!(matches!(
            verifier.verify_proof_at(&lower_htm_jwt, "POST", htu, None, None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        // 4. Case-insensitive `typ` ("DPoP+JWT") succeeds, while wrong `typ` ("JWT"), wrong `alg` ("none"), and `crit` fail
        let upper_typ_jwt = make_custom_jwt(
            &key_pair,
            &json!({"typ": "DPoP+JWT", "alg": "ES256", "jwk": jwk}),
            &json!({"jti": "jti-upper-typ", "htm": "POST", "htu": htu, "iat": now}),
        );
        verifier
            .verify_proof_at(&upper_typ_jwt, "POST", htu, None, None, now)
            .unwrap();

        let wrong_typ_jwt = make_custom_jwt(
            &key_pair,
            &json!({"typ": "JWT", "alg": "ES256", "jwk": jwk}),
            &json!({"jti": "jti-wrong-typ", "htm": "POST", "htu": htu, "iat": now}),
        );
        assert!(matches!(
            verifier.verify_proof_at(&wrong_typ_jwt, "POST", htu, None, None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        let wrong_alg_jwt = make_custom_jwt(
            &key_pair,
            &json!({"typ": "dpop+jwt", "alg": "none", "jwk": jwk}),
            &json!({"jti": "jti-wrong-alg", "htm": "POST", "htu": htu, "iat": now}),
        );
        assert!(matches!(
            verifier.verify_proof_at(&wrong_alg_jwt, "POST", htu, None, None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        let crit_jwt = make_custom_jwt(
            &key_pair,
            &json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": jwk, "crit": ["exp"]}),
            &json!({"jti": "jti-crit", "htm": "POST", "htu": htu, "iat": now}),
        );
        assert!(matches!(
            verifier.verify_proof_at(&crit_jwt, "POST", htu, None, None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        // 5. Forged header JWK containing `"d"` private scalar rejected even if validly signed
        let mut jwk_with_d = jwk.clone();
        jwk_with_d["d"] = json!("l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs");
        let leaked_priv_jwt = make_custom_jwt(
            &key_pair,
            &json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": jwk_with_d}),
            &json!({"jti": "jti-priv-d", "htm": "POST", "htu": htu, "iat": now}),
        );
        assert!(matches!(
            verifier.verify_proof_at(&leaked_priv_jwt, "POST", htu, None, None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        // 6. Wrong `htu` path / host
        assert!(matches!(
            verifier.verify_proof_at(
                &valid,
                "POST",
                "https://gw.example.com/other",
                Some("tok"),
                None,
                now
            ),
            Err(IdentityError::InvalidDpop(_))
        ));
        assert!(matches!(
            verifier.verify_proof_at(
                &valid,
                "POST",
                "https://evil.example.com/mcp",
                Some("tok"),
                None,
                now
            ),
            Err(IdentityError::InvalidDpop(_))
        ));

        // 7. Missing `ath` when `access_token` is `Some`, unexpected `ath` (or `"ath": null`) when `None`, wrong `ath`
        let no_ath_proof = signer
            .sign_proof_at("POST", htu, None, now, "jti-no-ath")
            .unwrap();
        assert!(matches!(
            verifier.verify_proof_at(&no_ath_proof, "POST", htu, Some("tok"), None, now),
            Err(IdentityError::InvalidDpop(_))
        ));
        assert!(matches!(
            verifier.verify_proof_at(&valid, "POST", htu, None, None, now),
            Err(IdentityError::InvalidDpop(_))
        ));
        let null_ath_jwt = make_custom_jwt(
            &key_pair,
            &json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": jwk}),
            &json!({"jti": "jti-null-ath", "htm": "POST", "htu": htu, "iat": now, "ath": null}),
        );
        assert!(matches!(
            verifier.verify_proof_at(&null_ath_jwt, "POST", htu, None, None, now),
            Err(IdentityError::InvalidDpop(_))
        ));
        assert!(matches!(
            verifier.verify_proof_at(&valid, "POST", htu, Some("different-tok"), None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        // 8. Mismatched `expected_jkt`
        assert!(matches!(
            verifier.verify_proof_at(
                &valid,
                "POST",
                htu,
                Some("tok"),
                Some(other_signer.jkt()),
                now
            ),
            Err(IdentityError::InvalidDpop(_))
        ));

        // 9. Clock skew boundaries (`now - 60` and `now + 60` pass; `now - 61` and `now + 61` fail)
        let past_too_old = signer
            .sign_proof_at("POST", htu, None, now - 61, "jti-past-old")
            .unwrap();
        assert!(matches!(
            verifier.verify_proof_at(&past_too_old, "POST", htu, None, None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        let future_too_new = signer
            .sign_proof_at("POST", htu, None, now + 61, "jti-future-new")
            .unwrap();
        assert!(matches!(
            verifier.verify_proof_at(&future_too_new, "POST", htu, None, None, now),
            Err(IdentityError::InvalidDpop(_))
        ));

        let exact_past_edge = signer
            .sign_proof_at("POST", htu, None, now - 60, "jti-past-edge")
            .unwrap();
        verifier
            .verify_proof_at(&exact_past_edge, "POST", htu, None, None, now)
            .unwrap();

        let exact_future_edge = signer
            .sign_proof_at("POST", htu, None, now + 60, "jti-future-edge")
            .unwrap();
        verifier
            .verify_proof_at(&exact_future_edge, "POST", htu, None, None, now)
            .unwrap();
    }

    #[test]
    fn invalid_proof_does_not_pollute_replay_cache() {
        let legitimate = DpopSigner::generate().unwrap();
        let attacker = DpopSigner::generate().unwrap();
        let verifier = DpopVerifier::new(60, 64);
        let now = 1_700_000_000_i64;
        let htu = "https://gw.example.com/mcp";
        let shared_jti = "shared-victim-jti";

        // Attacker submits a proof with `shared_jti` that fails verification
        // (wrong `expected_jkt` & wrong `ath`).
        let attacker_proof = attacker
            .sign_proof_at("POST", htu, Some("wrong-token"), now, shared_jti)
            .unwrap();
        assert!(matches!(
            verifier.verify_proof_at(
                &attacker_proof,
                "POST",
                htu,
                Some("real-token"),
                Some(legitimate.jkt()),
                now,
            ),
            Err(IdentityError::InvalidDpop(_))
        ));

        // Legitimate proof with `shared_jti` MUST still succeed (cache not polluted!)
        let legit_proof = legitimate
            .sign_proof_at("POST", htu, Some("real-token"), now, shared_jti)
            .unwrap();
        let verified = verifier
            .verify_proof_at(
                &legit_proof,
                "POST",
                htu,
                Some("real-token"),
                Some(legitimate.jkt()),
                now,
            )
            .unwrap();
        assert_eq!(verified.jti, shared_jti);
        assert_eq!(verified.jkt, legitimate.jkt());
    }

    #[test]
    fn replay_ttl_covers_full_2_skew_plus_1_inclusive_window() {
        let signer = DpopSigner::generate().unwrap();
        let skew = 60_i64;
        let verifier = DpopVerifier::new(skew, 64);
        let t0 = 1_700_000_000_i64;
        let htu = "https://gw.example.com/mcp";

        // Proof signed at upper skew boundary `iat = t0 + skew` and verified at `t0`.
        let future_edge_proof = signer
            .sign_proof_at("POST", htu, Some("tok"), t0 + skew, "jti-skew-boundary")
            .unwrap();
        verifier
            .verify_proof_at(
                &future_edge_proof,
                "POST",
                htu,
                Some("tok"),
                Some(signer.jkt()),
                t0,
            )
            .unwrap();

        // At `now = t0 + 2 * skew`, `iat = t0 + skew == now - skew` is STILL within clock skew,
        // so verbatim replay MUST be caught by the replay cache (`expires_at = t0 + 2 * skew + 1`).
        assert!(matches!(
            verifier.verify_proof_at(
                &future_edge_proof,
                "POST",
                htu,
                Some("tok"),
                Some(signer.jkt()),
                t0 + 2 * skew,
            ),
            Err(IdentityError::ReplayDetected)
        ));

        // At `now = t0 + 2 * skew + 1`, the original proof is outside `[now - skew, now + skew]`
        // AND its replay entry is cleanly evicted so a fresh proof with that `jti` succeeds.
        assert!(matches!(
            verifier.verify_proof_at(
                &future_edge_proof,
                "POST",
                htu,
                Some("tok"),
                Some(signer.jkt()),
                t0 + 2 * skew + 1,
            ),
            Err(IdentityError::InvalidDpop(_))
        ));
        let fresh_after_eviction = signer
            .sign_proof_at(
                "POST",
                htu,
                Some("tok"),
                t0 + 2 * skew + 1,
                "jti-skew-boundary",
            )
            .unwrap();
        verifier
            .verify_proof_at(
                &fresh_after_eviction,
                "POST",
                htu,
                Some("tok"),
                Some(signer.jkt()),
                t0 + 2 * skew + 1,
            )
            .unwrap();
    }

    #[test]
    fn replay_cache_is_scoped_by_jkt_and_jti() {
        let signer_a = DpopSigner::generate().unwrap();
        let signer_b = DpopSigner::generate().unwrap();
        assert_ne!(signer_a.jkt(), signer_b.jkt());

        let verifier = DpopVerifier::new(60, 64);
        let now = 1_700_000_000_i64;
        let htu = "https://gw.example.com/mcp";
        let shared_jti = "same-jti-across-independent-keys";

        let proof_a = signer_a
            .sign_proof_at("POST", htu, Some("tok-a"), now, shared_jti)
            .unwrap();
        let proof_b = signer_b
            .sign_proof_at("POST", htu, Some("tok-b"), now, shared_jti)
            .unwrap();

        // Both independent keys succeed with the same `jti` (no cross-agent squatting).
        verifier
            .verify_proof_at(
                &proof_a,
                "POST",
                htu,
                Some("tok-a"),
                Some(signer_a.jkt()),
                now,
            )
            .unwrap();
        verifier
            .verify_proof_at(
                &proof_b,
                "POST",
                htu,
                Some("tok-b"),
                Some(signer_b.jkt()),
                now,
            )
            .unwrap();

        // Replaying under either `(jkt_a, shared_jti)` or `(jkt_b, shared_jti)` is rejected.
        assert!(matches!(
            verifier.verify_proof_at(
                &proof_a,
                "POST",
                htu,
                Some("tok-a"),
                Some(signer_a.jkt()),
                now + 1,
            ),
            Err(IdentityError::ReplayDetected)
        ));
        assert!(matches!(
            verifier.verify_proof_at(
                &proof_b,
                "POST",
                htu,
                Some("tok-b"),
                Some(signer_b.jkt()),
                now + 1,
            ),
            Err(IdentityError::ReplayDetected)
        ));
    }

    #[test]
    fn verifier_rejects_query_or_fragment_in_signed_htu_claim() {
        let key_pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap();
        let jwk = key_pair_to_jwk(&key_pair);
        let verifier = DpopVerifier::new(60, 64);
        let now = 1_700_000_000_i64;

        for bad_claim_htu in [
            "https://gw.example.com/mcp?foo=1",
            "https://gw.example.com/mcp#frag",
            "https://gw.example.com/mcp?foo=1#frag",
        ] {
            let jwt = make_custom_jwt(
                &key_pair,
                &json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": jwk}),
                &json!({
                    "jti": format!("jti-{bad_claim_htu}"),
                    "htm": "POST",
                    "htu": bad_claim_htu,
                    "iat": now,
                }),
            );
            assert!(
                matches!(
                    verifier.verify_proof_at(
                        &jwt,
                        "POST",
                        "https://gw.example.com/mcp?foo=1#frag",
                        None,
                        None,
                        now,
                    ),
                    Err(IdentityError::InvalidDpop(_))
                ),
                "expected signed htu claim {bad_claim_htu:?} to be rejected"
            );
        }
    }
}
