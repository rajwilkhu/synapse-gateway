use std::time::Duration;

/// Build the shared reqwest client used for upstream forwarding.
///
/// Without explicit timeouts a broken MCS/DNS path can hang until the caller
/// gives up (e.g. sandbox `python` exit 124) while the upstream never logs a
/// request. Configure via:
///
/// - `SYNAPSE_PROXY_UPSTREAM_CONNECT_TIMEOUT_SECS` (default 10)
/// - `SYNAPSE_PROXY_UPSTREAM_TIMEOUT_SECS` (default 120)
pub fn build_http_client() -> reqwest::Result<reqwest::Client> {
    build_http_client_with_tls(None)
}

/// Build the shared reqwest client with an optional preconfigured `rustls::ClientConfig`
/// (e.g. live-reloading SPIFFE X.509-SVID client mTLS).
pub fn build_http_client_with_tls(
    tls: Option<rustls::ClientConfig>,
) -> reqwest::Result<reqwest::Client> {
    let connect_secs = std::env::var("SYNAPSE_PROXY_UPSTREAM_CONNECT_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let request_secs = std::env::var("SYNAPSE_PROXY_UPSTREAM_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);

    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(connect_secs))
        .timeout(Duration::from_secs(request_secs));

    if let Some(mut tls_cfg) = tls {
        if tls_cfg.alpn_protocols.is_empty() {
            tls_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        }
        builder = builder.use_preconfigured_tls(tls_cfg);
    }

    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn builds_client_with_defaults() {
        build_http_client().expect("client");
    }

    #[test]
    fn builds_client_with_preconfigured_rustls() {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        build_http_client_with_tls(Some(tls)).expect("rustls client");
    }

    #[tokio::test]
    async fn does_not_follow_upstream_redirects() {
        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/target", srv.uri())),
            )
            .expect(1)
            .mount(&srv)
            .await;
        Mock::given(method("GET"))
            .and(path("/target"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&srv)
            .await;

        let client = build_http_client().expect("client");
        let resp = client
            .get(format!("{}/start", srv.uri()))
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
    }
}
