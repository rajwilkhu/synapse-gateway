//! SPIFFE ID parsing, X.509-SVID inspection, and live-reloading `rustls` mTLS configurations.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::ResolvesClientCert;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{ClientHello, ParsedCertificate, ResolvesServerCert, WebPkiClientVerifier};
use rustls::sign::CertifiedKey;
use rustls::{DigitallySignedStruct, DistinguishedName, RootCertStore, SignatureScheme};
use serde::{Deserialize, Serialize};
use url::Url;
use x509_parser::extensions::GeneralName;

use crate::error::IdentityError;

const MAX_SPIFFE_ID_LEN: usize = 2048;
const MAX_TRUST_DOMAIN_LEN: usize = 255;

/// A validated SPIFFE ID (`spiffe://<trust-domain>` or `spiffe://<trust-domain>/<path>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SpiffeId {
    full: String,
    trust_domain: String,
    path: String,
}

impl SpiffeId {
    /// Parse and validate a SPIFFE ID according to the SPIFFE ID specification.
    pub fn parse(s: &str) -> Result<Self, IdentityError> {
        if s.is_empty() || s.len() > MAX_SPIFFE_ID_LEN {
            return Err(IdentityError::InvalidSpiffeId(format!(
                "SPIFFE ID length must be 1..={MAX_SPIFFE_ID_LEN} bytes"
            )));
        }

        if s.contains('?') || s.contains('#') || s.ends_with(':') {
            return Err(IdentityError::InvalidSpiffeId(format!(
                "SPIFFE ID must not contain query, fragment, or trailing colon: '{s}'"
            )));
        }

        let rest = s.strip_prefix("spiffe://").ok_or_else(|| {
            IdentityError::InvalidSpiffeId(format!(
                "SPIFFE ID must use lowercase 'spiffe://' scheme: '{s}'"
            ))
        })?;

        let (raw_td, raw_path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };

        if raw_td.is_empty() || raw_td.len() > MAX_TRUST_DOMAIN_LEN {
            return Err(IdentityError::InvalidSpiffeId(format!(
                "SPIFFE trust domain must be non-empty and at most {MAX_TRUST_DOMAIN_LEN} bytes: '{s}'"
            )));
        }

        if !raw_td
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | '_'))
        {
            return Err(IdentityError::InvalidSpiffeId(format!(
                "SPIFFE trust domain contains invalid characters: '{raw_td}'"
            )));
        }

        if !raw_path.is_empty() {
            if raw_path.ends_with('/') {
                return Err(IdentityError::InvalidSpiffeId(format!(
                    "SPIFFE ID path must not end with '/': '{s}'"
                )));
            }
            for segment in raw_path[1..].split('/') {
                if segment.is_empty() || segment == "." || segment == ".." {
                    return Err(IdentityError::InvalidSpiffeId(format!(
                        "SPIFFE ID path contains empty or relative segment: '{s}'"
                    )));
                }
                if !segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
                {
                    return Err(IdentityError::InvalidSpiffeId(format!(
                        "SPIFFE ID path segment '{segment}' contains invalid characters"
                    )));
                }
            }
        }

        let url = Url::parse(s).map_err(|e| {
            IdentityError::InvalidSpiffeId(format!("invalid SPIFFE URI '{s}': {e}"))
        })?;

        if url.scheme() != "spiffe"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.host_str() != Some(raw_td)
        {
            return Err(IdentityError::InvalidSpiffeId(format!(
                "SPIFFE ID failed URI component validation: '{s}'"
            )));
        }

        Ok(Self {
            full: s.to_owned(),
            trust_domain: raw_td.to_owned(),
            path: raw_path.to_owned(),
        })
    }

    /// Returns the full canonical SPIFFE ID string.
    pub fn as_str(&self) -> &str {
        &self.full
    }

    /// Returns the trust domain portion of the SPIFFE ID.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Returns the workload path (starting with `/`, or `""` if none).
    pub fn path(&self) -> &str {
        &self.path
    }
}

impl fmt::Display for SpiffeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full)
    }
}

impl FromStr for SpiffeId {
    type Err = IdentityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// HTTP request/connection extension carrying the authenticated peer's [`SpiffeId`], if any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerSpiffeId(pub Option<SpiffeId>);

/// Extract and validate the single SPIFFE ID from a DER-encoded X.509-SVID certificate.
///
/// Per the SPIFFE X.509-SVID specification, an X.509-SVID MUST contain exactly one URI SAN.
pub fn extract_spiffe_id_from_der(cert_der: &[u8]) -> Result<SpiffeId, IdentityError> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert_der).map_err(|e| {
        IdentityError::InvalidSvid(format!("failed to parse DER X.509 certificate: {e}"))
    })?;

    let san = cert
        .subject_alternative_name()
        .map_err(|e| IdentityError::InvalidSvid(format!("invalid SAN extension: {e}")))?
        .ok_or_else(|| {
            IdentityError::InvalidSvid(
                "X.509 certificate has no SubjectAlternativeName extension".into(),
            )
        })?;

    let uris: Vec<&str> = san
        .value
        .general_names
        .iter()
        .filter_map(|gn| match gn {
            GeneralName::URI(uri) => Some(*uri),
            _ => None,
        })
        .collect();

    match uris.as_slice() {
        [single_uri] => SpiffeId::parse(single_uri),
        [] => Err(IdentityError::InvalidSvid(
            "X.509 certificate contains no URI SAN".into(),
        )),
        many => Err(IdentityError::InvalidSvid(format!(
            "X.509-SVID must contain exactly 1 URI SAN, found {}",
            many.len()
        ))),
    }
}

/// Filesystem paths for a PEM-encoded X.509-SVID chain, private key, and CA trust bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiffeSourceConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub bundle_path: PathBuf,
}

impl SpiffeSourceConfig {
    /// Auto-detect PEM filenames in `dir`:
    /// - GKE Managed Workload Identity: `certificates.pem`, `private_key.pem`, `ca_certificates.pem`
    /// - SPIRE workload bundle: `svid.pem`, `key.pem`, `bundle.pem`
    pub fn from_dir(dir: impl AsRef<Path>) -> Result<Self, IdentityError> {
        let dir = dir.as_ref();
        let gke_cert = dir.join("certificates.pem");
        if gke_cert.exists() {
            return Ok(Self {
                cert_path: gke_cert,
                key_path: dir.join("private_key.pem"),
                bundle_path: dir.join("ca_certificates.pem"),
            });
        }

        let spire_cert = dir.join("svid.pem");
        if spire_cert.exists() {
            return Ok(Self {
                cert_path: spire_cert,
                key_path: dir.join("key.pem"),
                bundle_path: dir.join("bundle.pem"),
            });
        }

        Err(IdentityError::InvalidSvid(format!(
            "no recognized SPIFFE SVID files (certificates.pem or svid.pem) in '{}'",
            dir.display()
        )))
    }
}

#[derive(Debug)]
struct LoadedMaterial {
    certified_key: Arc<CertifiedKey>,
    roots: Arc<RootCertStore>,
    spiffe_id: SpiffeId,
}

/// Live-reloadable SPIFFE X.509-SVID credentials and CA bundle for `rustls` server/client mTLS.
#[derive(Debug)]
pub struct SpiffeCredentials {
    cfg: SpiffeSourceConfig,
    material: Arc<RwLock<LoadedMaterial>>,
}

impl SpiffeCredentials {
    /// Load initial X.509-SVID material from `cfg`.
    pub fn load(cfg: SpiffeSourceConfig) -> Result<Arc<Self>, IdentityError> {
        let loaded = Self::read_material(&cfg)?;
        Ok(Arc::new(Self {
            cfg,
            material: Arc::new(RwLock::new(loaded)),
        }))
    }

    /// Auto-detect layout in `dir` via [`SpiffeSourceConfig::from_dir`] and load credentials.
    pub fn from_dir(dir: impl AsRef<Path>) -> Result<Arc<Self>, IdentityError> {
        let cfg = SpiffeSourceConfig::from_dir(dir)?;
        Self::load(cfg)
    }

    /// Returns the [`SpiffeId`] of the currently loaded leaf X.509-SVID.
    pub fn current_spiffe_id(&self) -> SpiffeId {
        self.material.read().spiffe_id.clone()
    }

    /// Atomically re-read `cert_path`, `key_path`, and `bundle_path` from disk and swap material.
    pub fn reload(&self) -> Result<(), IdentityError> {
        let next = Self::read_material(&self.cfg)?;
        *self.material.write() = next;
        Ok(())
    }

    /// Periodically reload SVID and CA bundle files in the background, logging warnings on failure.
    pub fn spawn_watcher(self: &Arc<Self>, interval: Duration) -> tokio::task::JoinHandle<()> {
        let creds = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate t=0 tick since credentials were already loaded on startup.
            ticker.tick().await;

            loop {
                ticker.tick().await;
                let creds_for_reload = Arc::clone(&creds);
                match tokio::task::spawn_blocking(move || creds_for_reload.reload()).await {
                    Ok(Ok(())) => {
                        tracing::debug!(
                            spiffe_id = %creds.current_spiffe_id(),
                            "reloaded SPIFFE X.509-SVID credentials"
                        );
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(
                            error = %err,
                            "failed to reload SPIFFE X.509-SVID credentials; retaining active material"
                        );
                    }
                    Err(join_err) => {
                        tracing::warn!(
                            error = %join_err,
                            "SPIFFE reload blocking task panicked; retaining active material"
                        );
                    }
                }
            }
        })
    }

    /// Build a live-reloading `rustls::ServerConfig` that presents the current server SVID and
    /// verifies peer client X.509-SVIDs against the current trust bundle and `allowed_trust_domains`.
    pub fn server_tls_config(
        self: &Arc<Self>,
        allowed_trust_domains: Vec<String>,
        client_auth_required: bool,
    ) -> Result<rustls::ServerConfig, IdentityError> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = Arc::new(SpiffeClientCertVerifier {
            creds: Arc::clone(self),
            allowed_trust_domains,
            client_auth_required,
            provider: Arc::clone(&provider),
        });
        let resolver = Arc::new(SpiffeServerCertResolver(Arc::clone(self)));

        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| IdentityError::Tls(format!("TLS protocol version config error: {e}")))?
            .with_client_cert_verifier(verifier)
            .with_cert_resolver(resolver);

        // Disable session resumption so rotated client SVIDs and bundle updates apply immediately
        // on every new connection.
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        config.send_tls13_tickets = 0;
        Ok(config)
    }

    /// Build a live-reloading `rustls::ClientConfig` that presents the current client SVID and
    /// verifies server X.509-SVIDs against the current trust bundle and `allowed_server_trust_domains`.
    pub fn client_tls_config(
        self: &Arc<Self>,
        allowed_server_trust_domains: Vec<String>,
    ) -> Result<rustls::ClientConfig, IdentityError> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = Arc::new(SpiffeServerCertVerifier {
            creds: Arc::clone(self),
            allowed_server_trust_domains,
            provider: Arc::clone(&provider),
        });
        let resolver = Arc::new(SpiffeClientCertResolver(Arc::clone(self)));

        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| IdentityError::Tls(format!("TLS protocol version config error: {e}")))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_cert_resolver(resolver);

        config.resumption = rustls::client::Resumption::disabled();
        Ok(config)
    }

    fn read_material(cfg: &SpiffeSourceConfig) -> Result<LoadedMaterial, IdentityError> {
        let cert_pem = std::fs::read(&cfg.cert_path)?;
        let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_pem.as_slice())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| IdentityError::InvalidSvid(format!("failed to parse cert PEM: {e}")))?;

        let leaf_der = certs.first().ok_or_else(|| {
            IdentityError::InvalidSvid(format!(
                "certificate PEM '{}' contains no certificates",
                cfg.cert_path.display()
            ))
        })?;
        let spiffe_id = extract_spiffe_id_from_der(leaf_der.as_ref())?;

        let key_pem = std::fs::read(&cfg.key_path)?;
        let private_key = rustls_pemfile::private_key(&mut key_pem.as_slice())
            .map_err(|e| IdentityError::InvalidSvid(format!("failed to parse key PEM: {e}")))?
            .ok_or_else(|| {
                IdentityError::InvalidSvid(format!(
                    "private key PEM '{}' contains no private key",
                    cfg.key_path.display()
                ))
            })?;

        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let certified_key = CertifiedKey::from_der(certs, private_key, &provider)
            .map_err(|e| IdentityError::Tls(format!("invalid SVID certificate/key pair: {e}")))?;

        let bundle_pem = std::fs::read(&cfg.bundle_path)?;
        let bundle_certs: Vec<CertificateDer<'static>> =
            rustls_pemfile::certs(&mut bundle_pem.as_slice())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| {
                    IdentityError::InvalidSvid(format!("failed to parse CA bundle PEM: {e}"))
                })?;

        if bundle_certs.is_empty() {
            return Err(IdentityError::InvalidSvid(format!(
                "CA bundle PEM '{}' contains no certificates",
                cfg.bundle_path.display()
            )));
        }

        let mut roots = RootCertStore::empty();
        for ca in bundle_certs {
            roots.add(ca).map_err(|e| {
                IdentityError::InvalidSvid(format!("invalid CA certificate in bundle: {e}"))
            })?;
        }

        Ok(LoadedMaterial {
            certified_key: Arc::new(certified_key),
            roots: Arc::new(roots),
            spiffe_id,
        })
    }
}

#[derive(Debug)]
struct SpiffeServerCertResolver(Arc<SpiffeCredentials>);

impl ResolvesServerCert for SpiffeServerCertResolver {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.0.material.read().certified_key))
    }
}

#[derive(Debug)]
struct SpiffeClientCertResolver(Arc<SpiffeCredentials>);

impl ResolvesClientCert for SpiffeClientCertResolver {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        _sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.0.material.read().certified_key))
    }

    fn has_certs(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct SpiffeClientCertVerifier {
    creds: Arc<SpiffeCredentials>,
    allowed_trust_domains: Vec<String>,
    client_auth_required: bool,
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for SpiffeClientCertVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        self.client_auth_required
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        // Send an empty CA hint list so clients always offer their current X.509-SVID
        // regardless of CA rotation or multi-domain federation.
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let roots = Arc::clone(&self.creds.material.read().roots);
        let builder =
            WebPkiClientVerifier::builder_with_provider(roots, Arc::clone(&self.provider));
        let builder = if self.client_auth_required {
            builder
        } else {
            builder.allow_unauthenticated()
        };
        let webpki_verifier = builder.build().map_err(|e| {
            rustls::Error::General(format!("failed to construct WebPkiClientVerifier: {e}"))
        })?;

        webpki_verifier.verify_client_cert(end_entity, intermediates, now)?;

        let spiffe_id = extract_spiffe_id_from_der(end_entity.as_ref())
            .map_err(|e| rustls::Error::General(format!("invalid client X.509-SVID: {e}")))?;

        if !self.allowed_trust_domains.is_empty()
            && !self
                .allowed_trust_domains
                .iter()
                .any(|d| d == spiffe_id.trust_domain())
        {
            return Err(rustls::Error::General(format!(
                "untrusted client SPIFFE trust domain '{}'",
                spiffe_id.trust_domain()
            )));
        }

        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct SpiffeServerCertVerifier {
    creds: Arc<SpiffeCredentials>,
    allowed_server_trust_domains: Vec<String>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for SpiffeServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let cert = ParsedCertificate::try_from(end_entity)?;
        let roots = Arc::clone(&self.creds.material.read().roots);

        rustls::client::verify_server_cert_signed_by_trust_anchor(
            &cert,
            &roots,
            intermediates,
            now,
            self.provider.signature_verification_algorithms.all,
        )?;

        if cert_has_uri_san(end_entity.as_ref())? {
            let spiffe_id = extract_spiffe_id_from_der(end_entity.as_ref())
                .map_err(|e| rustls::Error::General(format!("invalid server X.509-SVID: {e}")))?;

            if !self.allowed_server_trust_domains.is_empty()
                && !self
                    .allowed_server_trust_domains
                    .iter()
                    .any(|d| d == spiffe_id.trust_domain())
            {
                return Err(rustls::Error::General(format!(
                    "untrusted server SPIFFE trust domain '{}'",
                    spiffe_id.trust_domain()
                )));
            }
            Ok(ServerCertVerified::assertion())
        } else if !self.allowed_server_trust_domains.is_empty() {
            Err(rustls::Error::General(
                "server certificate contains no SPIFFE URI SAN".into(),
            ))
        } else {
            // Standard X.509 server cert with no SPIFFE URI SAN and no SPIFFE domain restriction:
            // enforce normal DNS/IP subject name matching.
            rustls::client::verify_server_name(&cert, server_name)?;
            Ok(ServerCertVerified::assertion())
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn cert_has_uri_san(cert_der: &[u8]) -> Result<bool, rustls::Error> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert_der)
        .map_err(|e| rustls::Error::General(format!("failed to parse server X.509 cert: {e}")))?;
    let Some(san) = cert
        .subject_alternative_name()
        .map_err(|e| rustls::Error::General(format!("invalid server SAN extension: {e}")))?
    else {
        return Ok(false);
    };
    Ok(san
        .value
        .general_names
        .iter()
        .any(|gn| matches!(gn, GeneralName::URI(_))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, Certificate, CertificateParams, DistinguishedName as RcgenDn,
        ExtendedKeyUsagePurpose, Ia5String, IsCa, KeyPair, KeyUsagePurpose, SanType,
    };
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    struct TestCa {
        cert: Certificate,
        key: KeyPair,
    }

    impl TestCa {
        fn generate(common_name: &str) -> Self {
            let mut params = CertificateParams::default();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
            let mut dn = RcgenDn::new();
            dn.push(rcgen::DnType::CommonName, common_name);
            params.distinguished_name = dn;
            let key = KeyPair::generate().expect("generate CA key");
            let cert = params.self_signed(&key).expect("self-sign CA");
            Self { cert, key }
        }

        fn issue_svid(&self, uris: &[&str]) -> (Certificate, KeyPair) {
            let mut params = CertificateParams::default();
            params.subject_alt_names = uris
                .iter()
                .map(|u| SanType::URI(Ia5String::try_from(*u).expect("valid IA5 URI")))
                .collect();
            params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
            params.extended_key_usages = vec![
                ExtendedKeyUsagePurpose::ServerAuth,
                ExtendedKeyUsagePurpose::ClientAuth,
            ];
            let key = KeyPair::generate().expect("generate leaf key");
            let cert = params
                .signed_by(&key, &self.cert, &self.key)
                .expect("sign leaf SVID");
            (cert, key)
        }
    }

    fn write_spire_bundle(dir: &Path, svid: &Certificate, key: &KeyPair, ca_pem: &str) {
        std::fs::write(dir.join("svid.pem"), svid.pem()).expect("write svid.pem");
        std::fs::write(dir.join("key.pem"), key.serialize_pem()).expect("write key.pem");
        std::fs::write(dir.join("bundle.pem"), ca_pem).expect("write bundle.pem");
    }

    fn write_gke_bundle(dir: &Path, svid: &Certificate, key: &KeyPair, ca_pem: &str) {
        std::fs::write(dir.join("certificates.pem"), svid.pem()).expect("write certificates.pem");
        std::fs::write(dir.join("private_key.pem"), key.serialize_pem())
            .expect("write private_key.pem");
        std::fs::write(dir.join("ca_certificates.pem"), ca_pem).expect("write ca_certificates.pem");
    }

    #[test]
    fn spiffe_id_parse_valid_cases() {
        let with_path = SpiffeId::parse("spiffe://acme.internal/ns/synapse/sa/gateway")
            .expect("valid SPIFFE ID with path");
        assert_eq!(
            with_path.as_str(),
            "spiffe://acme.internal/ns/synapse/sa/gateway"
        );
        assert_eq!(with_path.trust_domain(), "acme.internal");
        assert_eq!(with_path.path(), "/ns/synapse/sa/gateway");
        assert_eq!(
            with_path.to_string(),
            "spiffe://acme.internal/ns/synapse/sa/gateway"
        );

        let root_only =
            SpiffeId::parse("spiffe://prod_01.acme-corp.internal").expect("valid root SPIFFE ID");
        assert_eq!(root_only.trust_domain(), "prod_01.acme-corp.internal");
        assert_eq!(root_only.path(), "");

        let from_str_id: SpiffeId = "spiffe://acme.internal/agent/Worker_1"
            .parse()
            .expect("FromStr parse");
        assert_eq!(from_str_id.path(), "/agent/Worker_1");
    }

    #[test]
    fn spiffe_id_parse_rejects_invalid_cases() {
        let invalid_cases = [
            "",
            "https://acme.internal/ns/synapse",
            "SPIFFE://acme.internal/ns/synapse",
            "spiffe:acme.internal/ns/synapse",
            "spiffe:///ns/synapse",
            "spiffe://",
            "spiffe://Acme.Internal/ns/synapse",
            "spiffe://acme.internal:8443/ns/synapse",
            "spiffe://acme.internal:/ns/synapse",
            "spiffe://acme.internal:",
            "spiffe://user@acme.internal/ns/synapse",
            "spiffe://user:pass@acme.internal/ns/synapse",
            "spiffe://acme.internal/ns/synapse?foo=bar",
            "spiffe://acme.internal/ns/synapse?",
            "spiffe://acme.internal/ns/synapse#frag",
            "spiffe://acme.internal/ns/synapse#",
            "spiffe://acme.internal/ns/synapse:",
            "spiffe://acme.internal/ns/synapse/",
            "spiffe://acme.internal/",
            "spiffe://acme.internal//ns",
            "spiffe://acme.internal/./ns",
            "spiffe://acme.internal/../ns",
        ];

        for input in invalid_cases {
            assert!(
                matches!(
                    SpiffeId::parse(input),
                    Err(IdentityError::InvalidSpiffeId(_))
                ),
                "expected '{input}' to be rejected"
            );
        }
    }

    #[test]
    fn extract_spiffe_id_enforces_exactly_one_uri_san() {
        let ca = TestCa::generate("acme-root");

        // 1 URI SAN -> pass
        let (one_uri, _) = ca.issue_svid(&["spiffe://acme.internal/ns/synapse/sa/gateway"]);
        let extracted =
            extract_spiffe_id_from_der(one_uri.der().as_ref()).expect("extract 1 URI SAN");
        assert_eq!(
            extracted.as_str(),
            "spiffe://acme.internal/ns/synapse/sa/gateway"
        );

        // 0 URI SANs -> fail
        let (zero_uris, _) = ca.issue_svid(&[]);
        assert!(matches!(
            extract_spiffe_id_from_der(zero_uris.der().as_ref()),
            Err(IdentityError::InvalidSvid(_))
        ));

        // 2 URI SANs -> fail
        let (two_uris, _) = ca.issue_svid(&[
            "spiffe://acme.internal/ns/synapse/sa/one",
            "spiffe://acme.internal/ns/synapse/sa/two",
        ]);
        assert!(matches!(
            extract_spiffe_id_from_der(two_uris.der().as_ref()),
            Err(IdentityError::InvalidSvid(_))
        ));
    }

    #[test]
    fn source_config_detects_gke_and_spire_layouts() {
        let ca = TestCa::generate("acme-root");
        let (svid, key) = ca.issue_svid(&["spiffe://acme.internal/ns/synapse/sa/gateway"]);

        let gke_dir = TempDir::new().expect("tempdir");
        write_gke_bundle(gke_dir.path(), &svid, &key, &ca.cert.pem());
        let gke_cfg = SpiffeSourceConfig::from_dir(gke_dir.path()).expect("detect GKE layout");
        assert_eq!(gke_cfg.cert_path, gke_dir.path().join("certificates.pem"));
        assert_eq!(gke_cfg.key_path, gke_dir.path().join("private_key.pem"));
        assert_eq!(
            gke_cfg.bundle_path,
            gke_dir.path().join("ca_certificates.pem")
        );
        let creds = SpiffeCredentials::from_dir(gke_dir.path()).expect("load GKE credentials");
        assert_eq!(
            creds.current_spiffe_id().as_str(),
            "spiffe://acme.internal/ns/synapse/sa/gateway"
        );

        let spire_dir = TempDir::new().expect("tempdir");
        write_spire_bundle(spire_dir.path(), &svid, &key, &ca.cert.pem());
        let spire_cfg =
            SpiffeSourceConfig::from_dir(spire_dir.path()).expect("detect SPIRE layout");
        assert_eq!(spire_cfg.cert_path, spire_dir.path().join("svid.pem"));
        assert_eq!(spire_cfg.key_path, spire_dir.path().join("key.pem"));
        assert_eq!(spire_cfg.bundle_path, spire_dir.path().join("bundle.pem"));

        let empty_dir = TempDir::new().expect("tempdir");
        assert!(matches!(
            SpiffeSourceConfig::from_dir(empty_dir.path()),
            Err(IdentityError::InvalidSvid(_))
        ));
    }

    async fn run_duplex_handshake(
        acceptor: &TlsAcceptor,
        connector: &TlsConnector,
    ) -> Result<Option<SpiffeId>, anyhow::Error> {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let acceptor = acceptor.clone();
        let connector = connector.clone();

        let server_fut = async move {
            let mut tls = acceptor.accept(server_io).await?;
            let peer_spiffe = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .map(|leaf| extract_spiffe_id_from_der(leaf.as_ref()))
                .transpose()?;
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await?;
            assert_eq!(&buf, b"ping");
            tls.write_all(b"pong").await?;
            tls.flush().await?;
            let mut eof = [0u8; 1];
            let n = tls.read(&mut eof).await?;
            assert_eq!(n, 0);
            Ok::<Option<SpiffeId>, anyhow::Error>(peer_spiffe)
        };

        let client_fut = async move {
            let server_name = ServerName::try_from("localhost").expect("valid ServerName");
            let mut client_tls = connector.connect(server_name, client_io).await?;
            client_tls.write_all(b"ping").await?;
            client_tls.flush().await?;
            let mut reply = [0u8; 4];
            client_tls.read_exact(&mut reply).await?;
            assert_eq!(&reply, b"pong");
            client_tls.shutdown().await?;
            Ok::<(), anyhow::Error>(())
        };

        let (peer_spiffe, ()) = tokio::try_join!(server_fut, client_fut)?;
        Ok(peer_spiffe)
    }

    #[tokio::test]
    async fn mtls_handshake_pure_uri_san_trust_domain_and_live_rotation() {
        let ca = TestCa::generate("federated-ca");
        // Pure URI-SAN server SVID (NO DNS SAN for "localhost").
        let (server_svid, server_key) =
            ca.issue_svid(&["spiffe://acme.internal/ns/synapse/sa/gateway"]);
        let (client_svid_v1, client_key_v1) =
            ca.issue_svid(&["spiffe://acme.internal/ns/agents/sa/agent-v1"]);

        let server_dir = TempDir::new().expect("server tempdir");
        let client_dir = TempDir::new().expect("client tempdir");
        write_spire_bundle(server_dir.path(), &server_svid, &server_key, &ca.cert.pem());
        write_spire_bundle(
            client_dir.path(),
            &client_svid_v1,
            &client_key_v1,
            &ca.cert.pem(),
        );

        let server_creds = SpiffeCredentials::from_dir(server_dir.path()).expect("server creds");
        let client_creds = SpiffeCredentials::from_dir(client_dir.path()).expect("client creds");

        let server_cfg = server_creds
            .server_tls_config(vec!["acme.internal".into()], true)
            .expect("server_tls_config");
        let client_cfg = client_creds
            .client_tls_config(vec!["acme.internal".into()])
            .expect("client_tls_config");

        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let connector = TlsConnector::from(Arc::new(client_cfg));

        // 1. Initial mTLS handshake succeeds over "localhost" and extracts agent-v1 SpiffeId.
        let peer_v1 = run_duplex_handshake(&acceptor, &connector)
            .await
            .expect("v1 mTLS handshake should succeed")
            .expect("client peer certificate present");
        assert_eq!(
            peer_v1.as_str(),
            "spiffe://acme.internal/ns/agents/sa/agent-v1"
        );

        // 2. Rotate client SVID on disk and reload WITHOUT rebuilding ClientConfig or ServerConfig.
        let (client_svid_v2, client_key_v2) =
            ca.issue_svid(&["spiffe://acme.internal/ns/agents/sa/agent-v2"]);
        write_spire_bundle(
            client_dir.path(),
            &client_svid_v2,
            &client_key_v2,
            &ca.cert.pem(),
        );
        client_creds.reload().expect("reload client SVID");
        assert_eq!(
            client_creds.current_spiffe_id().as_str(),
            "spiffe://acme.internal/ns/agents/sa/agent-v2"
        );

        let peer_v2 = run_duplex_handshake(&acceptor, &connector)
            .await
            .expect("v2 mTLS handshake should succeed")
            .expect("client peer certificate present");
        assert_eq!(
            peer_v2.as_str(),
            "spiffe://acme.internal/ns/agents/sa/agent-v2"
        );

        // 3. Client from untrusted SPIFFE trust domain (even signed by same CA bundle) is rejected.
        let (rogue_svid, rogue_key) = ca.issue_svid(&["spiffe://evil.external/ns/rogue/sa/bot"]);
        let rogue_dir = TempDir::new().expect("rogue tempdir");
        write_spire_bundle(rogue_dir.path(), &rogue_svid, &rogue_key, &ca.cert.pem());
        let rogue_creds = SpiffeCredentials::from_dir(rogue_dir.path()).expect("rogue creds");
        let rogue_connector = TlsConnector::from(Arc::new(
            rogue_creds
                .client_tls_config(vec!["acme.internal".into()])
                .expect("rogue client config"),
        ));
        assert!(
            run_duplex_handshake(&acceptor, &rogue_connector)
                .await
                .is_err(),
            "disallowed client trust domain must fail handshake"
        );

        // 4. Client rejecting untrusted server trust domain also fails handshake.
        let strict_client_connector = TlsConnector::from(Arc::new(
            client_creds
                .client_tls_config(vec!["other.internal".into()])
                .expect("strict client config"),
        ));
        assert!(
            run_duplex_handshake(&acceptor, &strict_client_connector)
                .await
                .is_err(),
            "disallowed server trust domain must fail handshake"
        );
    }

    #[tokio::test]
    async fn optional_client_auth_allows_anonymous_and_rejects_untrusted_cert() {
        let ca = TestCa::generate("federated-ca");
        let (server_svid, server_key) =
            ca.issue_svid(&["spiffe://acme.internal/ns/synapse/sa/gateway"]);
        let server_dir = TempDir::new().expect("server tempdir");
        write_spire_bundle(server_dir.path(), &server_svid, &server_key, &ca.cert.pem());

        let server_creds = SpiffeCredentials::from_dir(server_dir.path()).expect("server creds");
        let optional_acceptor = TlsAcceptor::from(Arc::new(
            server_creds
                .server_tls_config(vec!["acme.internal".into()], false)
                .expect("optional server_tls_config"),
        ));

        // Anonymous client (no client cert) that verifies the pure SPIFFE server SVID.
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let anon_verifier = Arc::new(SpiffeServerCertVerifier {
            creds: Arc::clone(&server_creds),
            allowed_server_trust_domains: vec!["acme.internal".into()],
            provider: Arc::clone(&provider),
        });
        let anon_client_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .dangerous()
            .with_custom_certificate_verifier(anon_verifier)
            .with_no_client_auth();
        let anon_connector = TlsConnector::from(Arc::new(anon_client_cfg));

        let anon_peer = run_duplex_handshake(&optional_acceptor, &anon_connector)
            .await
            .expect("anonymous client should succeed when client_auth_required = false");
        assert_eq!(anon_peer, None);

        // Client presenting a cert from an untrusted domain is STILL rejected even when optional!
        let (rogue_svid, rogue_key) = ca.issue_svid(&["spiffe://evil.external/ns/rogue/sa/bot"]);
        let rogue_dir = TempDir::new().expect("rogue tempdir");
        write_spire_bundle(rogue_dir.path(), &rogue_svid, &rogue_key, &ca.cert.pem());
        let rogue_creds = SpiffeCredentials::from_dir(rogue_dir.path()).expect("rogue creds");
        let rogue_connector = TlsConnector::from(Arc::new(
            rogue_creds
                .client_tls_config(vec!["acme.internal".into()])
                .expect("rogue client config"),
        ));
        assert!(
            run_duplex_handshake(&optional_acceptor, &rogue_connector)
                .await
                .is_err(),
            "untrusted client cert must still fail when client_auth_required = false"
        );
    }

    #[tokio::test]
    async fn spawn_watcher_reloads_rotated_svid_automatically() {
        let ca = TestCa::generate("watcher-ca");
        let (svid_v1, key_v1) = ca.issue_svid(&["spiffe://acme.internal/ns/synapse/sa/w1"]);
        let dir = TempDir::new().expect("watcher tempdir");
        write_spire_bundle(dir.path(), &svid_v1, &key_v1, &ca.cert.pem());

        let creds = SpiffeCredentials::from_dir(dir.path()).expect("load initial");
        let handle = creds.spawn_watcher(Duration::from_millis(25));

        let (svid_v2, key_v2) = ca.issue_svid(&["spiffe://acme.internal/ns/synapse/sa/w2"]);
        write_spire_bundle(dir.path(), &svid_v2, &key_v2, &ca.cert.pem());

        tokio::time::sleep(Duration::from_millis(90)).await;
        handle.abort();

        assert_eq!(
            creds.current_spiffe_id().as_str(),
            "spiffe://acme.internal/ns/synapse/sa/w2"
        );
    }
}
