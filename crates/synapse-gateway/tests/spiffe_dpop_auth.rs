#![cfg(feature = "server")]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, ExtendedKeyUsagePurpose,
    Ia5String, IsCa, KeyPair, KeyUsagePurpose, SanType,
};
use rustls::pki_types::ServerName;
use serde_json::{json, Value};
use synapse::auth::{build_tls_server_config, serve_tls_with_shutdown, GatewayAuth};
use synapse::config::{AuthMode, IdentitySettings};
use synapse::gateway::Gateway;
use synapse::ledger::{InMemoryLedger, LedgerHandle, LedgerStore, UsageEntry};
use synapse::pricing::PricingTable;
use synapse::providers::Catalog;
use synapse::routing::table::RouteTable;
use synapse::server::{apps_with_auth, router_with_auth};
use synapse::telemetry::{scrape, test_metrics, GatewayMetrics};
use synapse_identity::{
    DpopSigner, MintTokenParams, PeerSpiffeId, SpiffeCredentials, SpiffeId, TokenExchangeResponse,
    GRANT_TYPE_TOKEN_EXCHANGE,
};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_rustls::TlsConnector;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn init_crypto() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

struct TestSpiffePki {
    ca_cert: Certificate,
    ca_key: KeyPair,
}

impl TestSpiffePki {
    fn generate() -> Self {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let mut dn = DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, "synapse-test-spiffe-ca");
        params.distinguished_name = dn;
        let ca_key = KeyPair::generate().unwrap();
        let ca_cert = params.self_signed(&ca_key).unwrap();
        Self { ca_cert, ca_key }
    }

    fn write_spire_bundle_dir(&self, dir: &Path, spiffe_uri: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::URI(Ia5String::try_from(spiffe_uri).unwrap())];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.ca_cert, &self.ca_key).unwrap();

        std::fs::write(dir.join("svid.pem"), cert.pem()).unwrap();
        std::fs::write(dir.join("key.pem"), key.serialize_pem()).unwrap();
        std::fs::write(dir.join("bundle.pem"), self.ca_cert.pem()).unwrap();
    }
}

async fn mock_llm_upstream() -> MockServer {
    let mock = MockServer::start().await;
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n\
               data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6}}\n\n\
               data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&mock)
        .await;
    mock
}

async fn test_gateway(
    mock_uri: &str,
    metrics: Arc<GatewayMetrics>,
) -> (Arc<Gateway>, Arc<InMemoryLedger>) {
    let routes = RouteTable::from_toml_str(
        r#"[routes."fast"]
           legs = [{ provider = "qwen", model = "qwen-max" }]"#,
    )
    .unwrap();
    let env = HashMap::from([
        ("DASHSCOPE_API_KEY".to_string(), "sk-test".to_string()),
        ("DASHSCOPE_BASE_URL".to_string(), format!("{mock_uri}/v1")),
    ]);
    let catalog =
        Catalog::build(&env, &routes.referenced_providers(), Duration::from_secs(5)).unwrap();
    let store = Arc::new(InMemoryLedger::default());
    let ledger = LedgerHandle::spawn_with_metrics(
        store.clone() as Arc<dyn LedgerStore>,
        64,
        metrics.clone(),
    );
    let gw = Gateway::builder()
        .routes(routes)
        .catalog(catalog)
        .pricing(PricingTable::default())
        .ledger(ledger)
        .default_tenant("unattributed")
        .metrics(metrics)
        .build()
        .unwrap();
    (Arc::new(gw), store)
}

async fn wait_for_ledger_rows(store: &InMemoryLedger, count: usize) -> Vec<UsageEntry> {
    for _ in 0..1_000 {
        {
            let entries = store.entries.lock();
            if entries.len() >= count {
                return entries.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    store.entries.lock().clone()
}

fn chat_payload() -> String {
    json!({
        "model": "fast",
        "messages": [{"role": "user", "content": "ping"}]
    })
    .to_string()
}

async fn send_mtls_http1(
    addr: SocketAddr,
    client_tls: Arc<rustls::ClientConfig>,
    req: Request<Body>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let connector = TlsConnector::from(client_tls);
    let server_name = ServerName::try_from("localhost").unwrap();
    let tls_stream = connector.connect(server_name, tcp).await.unwrap();

    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls_stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

#[tokio::test]
async fn disabled_mode_ignores_dummy_bearer_and_uses_legacy_tenant_header() {
    init_crypto();
    let upstream = mock_llm_upstream().await;
    let (gw, store) = test_gateway(&upstream.uri(), GatewayMetrics::noop()).await;
    let app = router_with_auth(gw, GatewayAuth::disabled());

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, "Bearer sk-dummy")
                .header("x-synapse-tenant", "acme")
                .header("x-synapse-user", "legacy-user")
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let rows = wait_for_ledger_rows(&store, 1).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tenant, "acme");
    assert_eq!(rows[0].user.as_deref(), Some("legacy-user"));
}

#[tokio::test]
async fn permissive_mode_allows_anonymous_enforces_verified_dpop_claims_and_rejects_forged_tokens()
{
    init_crypto();
    let upstream = mock_llm_upstream().await;
    let (metrics, exporter) = test_metrics();
    let (gw, store) = test_gateway(&upstream.uri(), metrics.clone()).await;

    let settings = IdentitySettings {
        mode: AuthMode::Permissive,
        sts_ephemeral_key: true,
        sts_issuer: "https://sts.synapse.local".into(),
        ..IdentitySettings::default()
    };
    let auth = GatewayAuth::from_settings(&settings, metrics).unwrap();
    let sts_signer = auth.sts_signer().unwrap().clone();
    let app = router_with_auth(gw, auth);

    // 1. Anonymous request falls back to legacy x-synapse-tenant.
    let anon_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-synapse-tenant", "legacy")
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anon_resp.status(), StatusCode::OK);
    let rows = wait_for_ledger_rows(&store, 1).await;
    assert_eq!(rows[0].tenant, "legacy");

    // 2. Valid DPoP token overrides spoofed x-synapse-tenant and x-synapse-user headers.
    let dpop_signer = DpopSigner::generate().unwrap();
    let (dpop_jwt, _) = sts_signer
        .mint_access_token(&MintTokenParams {
            sub: "alice".into(),
            aud: Some("synapse-gateway".into()),
            tenant: Some("verified-org".into()),
            scopes: vec!["llm:chat".into()],
            agent_id: Some("spiffe://prod.synapse.local/ns/agents/sa/router".into()),
            cnf_jkt: Some(dpop_signer.jkt().to_string()),
            ttl_secs: 300,
        })
        .unwrap();
    let proof = dpop_signer
        .sign_proof(
            "POST",
            "http://localhost/v1/chat/completions",
            Some(&dpop_jwt),
        )
        .unwrap();

    let dpop_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("DPoP {dpop_jwt}"))
                .header("DPoP", proof)
                .header("x-synapse-tenant", "attacker")
                .header("x-synapse-user", "spoofed-eve")
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dpop_resp.status(), StatusCode::OK);

    let rows = wait_for_ledger_rows(&store, 2).await;
    assert_eq!(rows[1].tenant, "verified-org");
    assert_eq!(rows[1].user.as_deref(), Some("alice"));

    // 3. Invalid/forged Authorization: Bearer garbage -> 401 with WWW-Authenticate.
    let bad_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, "Bearer garbage")
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::UNAUTHORIZED);
    let www = bad_resp.headers()[header::WWW_AUTHENTICATE]
        .to_str()
        .unwrap();
    assert!(www.contains("Bearer"), "unexpected WWW-Authenticate: {www}");

    let metrics_text = scrape(&exporter);
    assert!(
        metrics_text.contains(
            r#"synapse_auth_requests_total{mode="permissive",outcome="ok",scheme="none"} 1"#
        ),
        "{metrics_text}"
    );
    assert!(
        metrics_text.contains(
            r#"synapse_auth_requests_total{mode="permissive",outcome="ok",scheme="dpop"} 1"#
        ),
        "{metrics_text}"
    );
    assert!(
        metrics_text.contains(
            r#"synapse_auth_requests_total{mode="permissive",outcome="invalid_token",scheme="bearer"} 1"#
        ),
        "{metrics_text}"
    );
}

#[tokio::test]
async fn strict_mode_unauthenticated_openai_gemini_health_and_jwks_surfaces() {
    init_crypto();
    let upstream = mock_llm_upstream().await;
    let (metrics, exporter) = test_metrics();
    let (gw, _store) = test_gateway(&upstream.uri(), metrics.clone()).await;

    let settings = IdentitySettings {
        mode: AuthMode::Strict,
        sts_ephemeral_key: true,
        sts_issuer: "https://sts.synapse.local".into(),
        ..IdentitySettings::default()
    };
    let auth = GatewayAuth::from_settings(&settings, metrics).unwrap();
    let app = router_with_auth(gw, auth);

    // /health and /.well-known/jwks.json remain public in Strict mode.
    let health = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    let jwks = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/.well-known/jwks.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(jwks.status(), StatusCode::OK);
    let jwks_bytes = jwks.into_body().collect().await.unwrap().to_bytes();
    let jwks_json: Value = serde_json::from_slice(&jwks_bytes).unwrap();
    assert_eq!(jwks_json["keys"].as_array().unwrap().len(), 1);
    assert_eq!(jwks_json["keys"][0]["alg"], "ES256");

    // OpenAI /v1/chat/completions unauthenticated -> 401 OpenAI error + WWW-Authenticate.
    let unauth_chat = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_chat.status(), StatusCode::UNAUTHORIZED);
    assert!(unauth_chat.headers().contains_key(header::WWW_AUTHENTICATE));
    let chat_err: Value =
        serde_json::from_slice(&unauth_chat.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(chat_err["error"]["code"], "unauthorized");

    // Gemini passthrough unauthenticated -> 401 Google error JSON shape + WWW-Authenticate.
    let unauth_gemini = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/gemini-2.5-flash:generateContent")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"contents":[{"parts":[{"text":"hi"}]}]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_gemini.status(), StatusCode::UNAUTHORIZED);
    assert!(unauth_gemini
        .headers()
        .contains_key(header::WWW_AUTHENTICATE));
    let gemini_err: Value = serde_json::from_slice(
        &unauth_gemini
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(gemini_err["error"]["code"], 401);
    assert_eq!(gemini_err["error"]["status"], "UNAUTHENTICATED");

    let metrics_text = scrape(&exporter);
    assert!(
        metrics_text.contains(
            r#"synapse_auth_requests_total{mode="strict",outcome="missing_credentials",scheme="none"} 2"#
        ),
        "{metrics_text}"
    );
}

#[tokio::test]
async fn strict_mode_end_to_end_spiffe_mtls_sts_exchange_dpop_anti_downgrade_replay_and_agent_binding(
) {
    init_crypto();
    let pki = TestSpiffePki::generate();
    let tmp = TempDir::new().unwrap();
    let gw_spiffe_dir = tmp.path().join("gateway");
    let agent_a_dir = tmp.path().join("agent-a");
    let agent_b_dir = tmp.path().join("agent-b");

    pki.write_spire_bundle_dir(
        &gw_spiffe_dir,
        "spiffe://prod.synapse.local/ns/synapse/sa/gateway",
    );
    pki.write_spire_bundle_dir(
        &agent_a_dir,
        "spiffe://prod.synapse.local/ns/agents/sa/agent-a",
    );
    pki.write_spire_bundle_dir(
        &agent_b_dir,
        "spiffe://prod.synapse.local/ns/agents/sa/agent-b",
    );

    let upstream = mock_llm_upstream().await;
    let (metrics, exporter) = test_metrics();
    let (gw, store) = test_gateway(&upstream.uri(), metrics.clone()).await;

    let settings = IdentitySettings {
        mode: AuthMode::Strict,
        spiffe_dir: Some(gw_spiffe_dir.to_string_lossy().into_owned()),
        spiffe_trust_domains: vec!["prod.synapse.local".into()],
        sts_ephemeral_key: true,
        sts_issuer: "https://sts.synapse.local".into(),
        sts_trusted_agents: vec!["spiffe://prod.synapse.local/*".into()],
        ..IdentitySettings::default()
    };

    let auth = GatewayAuth::from_settings(&settings, metrics).unwrap();
    let server_tls = build_tls_server_config(&settings).unwrap().unwrap();
    let app = router_with_auth(gw, auth);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        serve_tls_with_shutdown(listener, server_tls, app, async move {
            let _ = shutdown_rx.await;
        })
        .await
        .unwrap();
    });

    let agent_a_creds = SpiffeCredentials::from_dir(&agent_a_dir).unwrap();
    let agent_a_tls = Arc::new(
        agent_a_creds
            .client_tls_config(vec!["prod.synapse.local".into()])
            .unwrap(),
    );

    let agent_b_creds = SpiffeCredentials::from_dir(&agent_b_dir).unwrap();
    let agent_b_tls = Arc::new(
        agent_b_creds
            .client_tls_config(vec!["prod.synapse.local".into()])
            .unwrap(),
    );

    let host_header = format!("localhost:{}", addr.port());
    let token_url = format!("https://{host_header}/oauth/token");
    let chat_url = format!("https://{host_header}/v1/chat/completions");

    // 1. Agent A exchanges its mTLS SPIFFE identity + DPoP proof at POST /oauth/token (form-encoded).
    let dpop_signer = DpopSigner::generate().unwrap();
    let token_proof = dpop_signer.sign_proof("POST", &token_url, None).unwrap();
    let form_body = format!(
        "grant_type={GRANT_TYPE_TOKEN_EXCHANGE}&tenant=acme&subject=alice&scope=llm%3Achat"
    );

    let (status, token_headers, body) = send_mtls_http1(
        addr,
        agent_a_tls.clone(),
        Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header(header::HOST, &host_header)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("DPoP", token_proof)
            .body(Body::from(form_body))
            .unwrap(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "STS exchange failed: {}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(token_headers[header::CACHE_CONTROL], "no-store");
    let token_resp: TokenExchangeResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(token_resp.token_type, "DPoP");
    let access_token = token_resp.access_token;

    // Also verify JSON Content-Type works on POST /oauth/token.
    let json_token_proof = dpop_signer.sign_proof("POST", &token_url, None).unwrap();
    let (json_status, _, _) = send_mtls_http1(
        addr,
        agent_a_tls.clone(),
        Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header(header::HOST, &host_header)
            .header(header::CONTENT_TYPE, "application/json")
            .header("DPoP", json_token_proof)
            .body(Body::from(
                json!({
                    "grant_type": GRANT_TYPE_TOKEN_EXCHANGE,
                    "tenant": "acme",
                    "subject": "alice"
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(json_status, StatusCode::OK);

    // 2. RFC 9449 §7.1 anti-downgrade: presenting DPoP-bound token as Bearer -> 401.
    let (downgrade_status, downgrade_headers, _) = send_mtls_http1(
        addr,
        agent_a_tls.clone(),
        Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::HOST, &host_header)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {access_token}"))
            .body(Body::from(chat_payload()))
            .unwrap(),
    )
    .await;
    assert_eq!(downgrade_status, StatusCode::UNAUTHORIZED);
    assert!(downgrade_headers[header::WWW_AUTHENTICATE]
        .to_str()
        .unwrap()
        .starts_with("DPoP "));

    // 3. Valid DPoP token + resource DPoP proof over mTLS -> 200 and verified ledger attribution.
    let chat_proof = dpop_signer
        .sign_proof("POST", &chat_url, Some(&access_token))
        .unwrap();
    let (ok_status, _, ok_body) = send_mtls_http1(
        addr,
        agent_a_tls.clone(),
        Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::HOST, &host_header)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("DPoP {access_token}"))
            .header("DPoP", chat_proof.clone())
            .header("x-synapse-tenant", "spoofed-ignored")
            .body(Body::from(chat_payload()))
            .unwrap(),
    )
    .await;
    assert_eq!(
        ok_status,
        StatusCode::OK,
        "DPoP chat failed: {}",
        String::from_utf8_lossy(&ok_body)
    );

    let rows = wait_for_ledger_rows(&store, 1).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tenant, "acme");
    assert_eq!(rows[0].user.as_deref(), Some("alice"));

    // 4. Replaying the exact same resource DPoP proof -> 401 (replayed_jti).
    let (replay_status, replay_headers, _) = send_mtls_http1(
        addr,
        agent_a_tls,
        Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::HOST, &host_header)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("DPoP {access_token}"))
            .header("DPoP", chat_proof)
            .body(Body::from(chat_payload()))
            .unwrap(),
    )
    .await;
    assert_eq!(replay_status, StatusCode::UNAUTHORIZED);
    assert!(replay_headers[header::WWW_AUTHENTICATE]
        .to_str()
        .unwrap()
        .contains("invalid_dpop_proof"));

    // 5. Agent B connecting over mTLS with Agent A's token (act.sub = agent-a) -> 403 (agent_mismatch).
    let fresh_proof = dpop_signer
        .sign_proof("POST", &chat_url, Some(&access_token))
        .unwrap();
    let (mismatch_status, _, mismatch_body) = send_mtls_http1(
        addr,
        agent_b_tls,
        Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::HOST, &host_header)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("DPoP {access_token}"))
            .header("DPoP", fresh_proof)
            .body(Body::from(chat_payload()))
            .unwrap(),
    )
    .await;
    assert_eq!(
        mismatch_status,
        StatusCode::FORBIDDEN,
        "expected 403 on SPIFFE act.sub mismatch: {}",
        String::from_utf8_lossy(&mismatch_body)
    );

    let metrics_text = scrape(&exporter);
    for expected_line in [
        r#"synapse_auth_requests_total{mode="strict",outcome="dpop_required",scheme="bearer"} 1"#,
        r#"synapse_auth_requests_total{mode="strict",outcome="ok",scheme="dpop"} 1"#,
        r#"synapse_auth_requests_total{mode="strict",outcome="replayed_jti",scheme="dpop"} 1"#,
        r#"synapse_auth_requests_total{mode="strict",outcome="agent_mismatch",scheme="dpop"} 1"#,
    ] {
        assert!(
            metrics_text.lines().any(|l| l == expected_line),
            "missing `{expected_line}` in:\n{metrics_text}"
        );
    }

    let _ = shutdown_tx.send(());
    server_task.await.unwrap();
}

#[tokio::test]
async fn permissive_mode_rejects_orphan_and_bearer_mismatched_dpop_headers() {
    init_crypto();
    let upstream = mock_llm_upstream().await;
    let (metrics, exporter) = test_metrics();
    let (gw, store) = test_gateway(&upstream.uri(), metrics.clone()).await;

    let settings = IdentitySettings {
        mode: AuthMode::Permissive,
        sts_ephemeral_key: true,
        sts_issuer: "https://sts.synapse.local".into(),
        ..IdentitySettings::default()
    };
    let auth = GatewayAuth::from_settings(&settings, metrics).unwrap();
    let sts_signer = auth.sts_signer().unwrap().clone();
    let app = router_with_auth(gw, auth);

    // 1. Orphan DPoP header without Authorization in Permissive mode -> 401 (never downgraded to anonymous).
    let dpop_signer = DpopSigner::generate().unwrap();
    let orphan_proof = dpop_signer
        .sign_proof("POST", "http://localhost/v1/chat/completions", None)
        .unwrap();
    let orphan_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header("DPoP", orphan_proof.clone())
                .header("x-synapse-tenant", "should-not-succeed")
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(orphan_resp.status(), StatusCode::UNAUTHORIZED);
    assert!(orphan_resp.headers().contains_key(header::WWW_AUTHENTICATE));
    assert!(store.entries.lock().is_empty());

    // 2. Valid non-DPoP Bearer token WITH an unexpected DPoP header -> 401.
    let (bearer_jwt, _) = sts_signer
        .mint_access_token(&MintTokenParams {
            sub: "bob".into(),
            aud: Some("synapse-gateway".into()),
            tenant: Some("bearer-org".into()),
            scopes: vec!["llm:chat".into()],
            agent_id: None,
            cnf_jkt: None,
            ttl_secs: 300,
        })
        .unwrap();
    let mismatched_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {bearer_jwt}"))
                .header("DPoP", orphan_proof)
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mismatched_resp.status(), StatusCode::UNAUTHORIZED);

    // 3. Same valid Bearer token WITHOUT DPoP header succeeds -> 200.
    let ok_bearer = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {bearer_jwt}"))
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_bearer.status(), StatusCode::OK);

    let metrics_text = scrape(&exporter);
    assert!(
        metrics_text.contains(
            r#"synapse_auth_requests_total{mode="permissive",outcome="invalid_dpop",scheme="dpop"} 1"#
        ),
        "{metrics_text}"
    );
    assert!(
        metrics_text.contains(
            r#"synapse_auth_requests_total{mode="permissive",outcome="invalid_dpop",scheme="bearer"} 1"#
        ),
        "{metrics_text}"
    );
    assert!(
        metrics_text.contains(
            r#"synapse_auth_requests_total{mode="permissive",outcome="ok",scheme="bearer"} 1"#
        ),
        "{metrics_text}"
    );
}

#[tokio::test]
async fn strict_mode_gates_a2a_catalog_and_shared_admin_routes() {
    init_crypto();
    let upstream = mock_llm_upstream().await;
    let (gw, _store) = test_gateway(&upstream.uri(), GatewayMetrics::noop()).await;

    let settings = IdentitySettings {
        mode: AuthMode::Strict,
        sts_ephemeral_key: true,
        sts_issuer: "https://sts.synapse.local".into(),
        ..IdentitySettings::default()
    };
    let auth = GatewayAuth::from_settings(&settings, GatewayMetrics::noop()).unwrap();
    let sts_signer = auth.sts_signer().unwrap().clone();
    let registry = Arc::new(synapse_a2a::A2aRegistry::new());
    let (app, separate_admin) = apps_with_auth(gw, registry, true, auth);
    assert!(separate_admin.is_none());

    // Unauthenticated A2A catalog and shared admin routes must return 401 in Strict mode.
    let unauth_catalog = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/.well-known/a2a-agent-catalog.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_catalog.status(), StatusCode::UNAUTHORIZED);

    let register_payload = json!({
        "id": "ghg-agent",
        "name": "GHG Agent",
        "description": "emissions calculator",
        "endpoint_url": "http://agent.local/a2a",
        "card_url": "http://agent.local/.well-known/agent-card.json",
        "tags": ["ghg"],
        "card": {"name": "GHG Agent", "skills": []}
    })
    .to_string();

    let unauth_admin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/a2a/agents")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(register_payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_admin.status(), StatusCode::UNAUTHORIZED);

    // Authenticated requests with DPoP succeed on both shared-admin registration and catalog discovery.
    let dpop_signer = DpopSigner::generate().unwrap();
    let (dpop_jwt, _) = sts_signer
        .mint_access_token(&MintTokenParams {
            sub: "admin-user".into(),
            aud: Some("synapse-gateway".into()),
            tenant: Some("acme".into()),
            scopes: vec!["a2a:admin".into()],
            agent_id: None,
            cnf_jkt: Some(dpop_signer.jkt().to_string()),
            ttl_secs: 300,
        })
        .unwrap();

    let admin_proof = dpop_signer
        .sign_proof(
            "POST",
            "http://localhost/internal/a2a/agents",
            Some(&dpop_jwt),
        )
        .unwrap();
    let authed_admin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/internal/a2a/agents")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("DPoP {dpop_jwt}"))
                .header("DPoP", admin_proof)
                .body(Body::from(register_payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authed_admin.status(), StatusCode::NO_CONTENT);

    let catalog_proof = dpop_signer
        .sign_proof(
            "GET",
            "http://localhost/.well-known/a2a-agent-catalog.json",
            Some(&dpop_jwt),
        )
        .unwrap();
    let authed_catalog = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/.well-known/a2a-agent-catalog.json")
                .header(header::HOST, "localhost")
                .header(header::AUTHORIZATION, format!("DPoP {dpop_jwt}"))
                .header("DPoP", catalog_proof)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authed_catalog.status(), StatusCode::OK);
    let catalog_body: Value = serde_json::from_slice(
        &authed_catalog
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(catalog_body["agents"].as_array().unwrap().len(), 1);
    assert_eq!(catalog_body["agents"][0]["id"], "ghg-agent");
}

#[test]
fn spiffe_dir_explicit_path_overrides_take_precedence_synchronously() {
    init_crypto();
    let pki = TestSpiffePki::generate();
    let tmp = TempDir::new().unwrap();
    let base_dir = tmp.path().join("spire-base");
    let override_dir = tmp.path().join("override-svid");

    pki.write_spire_bundle_dir(
        &base_dir,
        "spiffe://prod.synapse.local/ns/synapse/sa/gateway-base",
    );
    pki.write_spire_bundle_dir(
        &override_dir,
        "spiffe://prod.synapse.local/ns/synapse/sa/gateway-override",
    );

    // 1. Corrupt bundle.pem in base_dir, but override SYNAPSE_SPIFFE_BUNDLE_PATH to valid bundle.
    let valid_bundle_path = tmp.path().join("valid-ca-bundle.pem");
    std::fs::write(&valid_bundle_path, pki.ca_cert.pem()).unwrap();
    std::fs::write(base_dir.join("bundle.pem"), "corrupt-pem").unwrap();

    let bundle_override_settings = IdentitySettings {
        mode: AuthMode::Strict,
        spiffe_dir: Some(base_dir.to_string_lossy().into_owned()),
        spiffe_bundle_path: Some(valid_bundle_path.to_string_lossy().into_owned()),
        spiffe_trust_domains: vec!["prod.synapse.local".into()],
        sts_ephemeral_key: true,
        ..IdentitySettings::default()
    };
    let mat_a = build_tls_server_config(&bundle_override_settings)
        .unwrap()
        .unwrap();
    assert_eq!(
        mat_a.spiffe.unwrap().current_spiffe_id().as_str(),
        "spiffe://prod.synapse.local/ns/synapse/sa/gateway-base"
    );

    // 2. Restore bundle.pem in base_dir and override SYNAPSE_TLS_CERT_PATH + SYNAPSE_TLS_KEY_PATH.
    std::fs::write(base_dir.join("bundle.pem"), pki.ca_cert.pem()).unwrap();
    let cert_override_settings = IdentitySettings {
        mode: AuthMode::Strict,
        spiffe_dir: Some(base_dir.to_string_lossy().into_owned()),
        tls_cert_path: Some(override_dir.join("svid.pem").to_string_lossy().into_owned()),
        tls_key_path: Some(override_dir.join("key.pem").to_string_lossy().into_owned()),
        spiffe_trust_domains: vec!["prod.synapse.local".into()],
        sts_ephemeral_key: true,
        ..IdentitySettings::default()
    };
    let mat_b = build_tls_server_config(&cert_override_settings)
        .unwrap()
        .unwrap();
    assert_eq!(
        mat_b.spiffe.unwrap().current_spiffe_id().as_str(),
        "spiffe://prod.synapse.local/ns/synapse/sa/gateway-override"
    );
}

#[tokio::test]
async fn rejects_host_header_path_query_injection_and_duplicate_auth_or_dpop_headers() {
    init_crypto();
    let upstream = mock_llm_upstream().await;
    let (metrics, exporter) = test_metrics();
    let (gw, store) = test_gateway(&upstream.uri(), metrics.clone()).await;

    let settings = IdentitySettings {
        mode: AuthMode::Strict,
        sts_ephemeral_key: true,
        sts_issuer: "https://sts.synapse.local".into(),
        ..IdentitySettings::default()
    };
    let auth = GatewayAuth::from_settings(&settings, metrics).unwrap();
    let sts_signer = auth.sts_signer().unwrap().clone();
    let app = router_with_auth(gw, auth);

    let dpop_signer = DpopSigner::generate().unwrap();
    let (dpop_jwt, _) = sts_signer
        .mint_access_token(&MintTokenParams {
            sub: "alice".into(),
            aud: Some("synapse-gateway".into()),
            tenant: Some("acme".into()),
            scopes: vec!["llm:chat".into()],
            agent_id: None,
            cnf_jkt: Some(dpop_signer.jkt().to_string()),
            ttl_secs: 300,
        })
        .unwrap();

    // 1. Crafted Host header attempting path/query confusion (`Host: localhost/v1/embeddings?`)
    // with a proof signed for `/v1/embeddings` MUST be rejected with 401.
    let embeddings_proof = dpop_signer
        .sign_proof("POST", "http://localhost/v1/embeddings", Some(&dpop_jwt))
        .unwrap();
    let host_inject_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::HOST, "localhost/v1/embeddings?")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("DPoP {dpop_jwt}"))
                .header("DPoP", embeddings_proof)
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(host_inject_resp.status(), StatusCode::UNAUTHORIZED);

    // 2. Mismatched Host header vs URI authority MUST be rejected with 401.
    let chat_proof = dpop_signer
        .sign_proof(
            "POST",
            "http://localhost/v1/chat/completions",
            Some(&dpop_jwt),
        )
        .unwrap();
    let mismatch_host_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("http://gateway.internal/v1/chat/completions")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("DPoP {dpop_jwt}"))
                .header("DPoP", chat_proof.clone())
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mismatch_host_resp.status(), StatusCode::UNAUTHORIZED);

    // 3. Duplicate Authorization headers -> 401.
    let dup_auth_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("DPoP {dpop_jwt}"))
                .header(header::AUTHORIZATION, format!("DPoP {dpop_jwt}"))
                .header("DPoP", chat_proof.clone())
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_auth_resp.status(), StatusCode::UNAUTHORIZED);

    // 4. Duplicate DPoP headers -> 401.
    let chat_proof_2 = dpop_signer
        .sign_proof(
            "POST",
            "http://localhost/v1/chat/completions",
            Some(&dpop_jwt),
        )
        .unwrap();
    let dup_dpop_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("DPoP {dpop_jwt}"))
                .header("DPoP", chat_proof)
                .header("DPoP", chat_proof_2)
                .body(Body::from(chat_payload()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_dpop_resp.status(), StatusCode::UNAUTHORIZED);
    assert!(store.entries.lock().is_empty());

    let metrics_text = scrape(&exporter);
    assert!(
        metrics_text.contains(
            r#"synapse_auth_requests_total{mode="strict",outcome="invalid_dpop",scheme="dpop"} 3"#
        ),
        "{metrics_text}"
    );
    assert!(
        metrics_text.contains(
            r#"synapse_auth_requests_total{mode="strict",outcome="invalid_token",scheme="other"} 1"#
        ),
        "{metrics_text}"
    );
}

#[tokio::test]
async fn oauth_token_rejects_unauthenticated_before_reading_body_and_enforces_64kib_limit() {
    init_crypto();
    let upstream = mock_llm_upstream().await;
    let (gw, _store) = test_gateway(&upstream.uri(), GatewayMetrics::noop()).await;

    let settings = IdentitySettings {
        mode: AuthMode::Strict,
        sts_ephemeral_key: true,
        sts_issuer: "https://sts.synapse.local".into(),
        ..IdentitySettings::default()
    };
    let auth = GatewayAuth::from_settings(&settings, GatewayMetrics::noop()).unwrap();
    let app = router_with_auth(gw, auth);

    // 1. Unauthenticated caller (`PeerSpiffeId` absent) is rejected with 401 BEFORE reading body.
    // Use a stream that panics if polled to prove the body is never read!
    let panicking_body = Body::from_stream(futures::stream::poll_fn::<
        Result<bytes::Bytes, std::io::Error>,
        _,
    >(|_cx| {
        panic!("oauth_token_handler must not read request body before verifying PeerSpiffeId");
    }));
    let unauth_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(panicking_body)
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);
    let unauth_json: Value =
        serde_json::from_slice(&unauth_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(unauth_json["error"], "invalid_client");

    // 2. Oversized body (> 64 KiB) from an mTLS-authenticated peer with DPoP header returns 413.
    let peer = SpiffeId::parse("spiffe://prod.synapse.local/ns/agents/sa/agent-a").unwrap();
    let dpop_signer = DpopSigner::generate().unwrap();
    let proof = dpop_signer
        .sign_proof("POST", "https://localhost/oauth/token", None)
        .unwrap();
    let oversized_form = format!(
        "grant_type={GRANT_TYPE_TOKEN_EXCHANGE}&scope={}",
        "a".repeat(70 * 1024)
    );

    let mut req = Request::builder()
        .method("POST")
        .uri("/oauth/token")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("DPoP", proof)
        .body(Body::from(oversized_form))
        .unwrap();
    req.extensions_mut().insert(PeerSpiffeId(Some(peer)));

    let too_large_resp = app.oneshot(req).await.unwrap();
    assert_eq!(too_large_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}
