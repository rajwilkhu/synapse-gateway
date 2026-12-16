use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use tracing_subscriber::{fmt, EnvFilter};

use synapse::ai_task_type::AiTaskTypeTable;
use synapse::auth::{build_tls_server_config, serve_tls, GatewayAuth};
use synapse::config::{vertex_project_from_env, AdminAddr, Config, ProviderValidation};
use synapse::embeddings::openai::OpenAiEmbedder;
use synapse::embeddings::vertex::VertexEmbedder;
use synapse::embeddings::EmbeddingProvider;
use synapse::jev_native::JevNativeProvider;
use synapse::ledger::LedgerHandle;
use synapse::pricing::PricingTable;
use synapse::providers::vertex_auth::VertexAuth;
use synapse::providers::{unsatisfiable_providers, Catalog};
use synapse::routing::embeddings::EmbeddingRouteTable;
use synapse::routing::table::RouteTable;
use synapse::server::apps_with_registries;
use synapse::vertex_native::VertexNativeProvider;

fn read_optional_file(path: &str, label: &str) -> Result<Option<String>> {
    let p = std::path::Path::new(path);
    match std::fs::read_to_string(p) {
        Ok(raw) => Ok(Some(raw)),
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                && matches!(
                    std::fs::symlink_metadata(p),
                    Err(ref meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound
                ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err).with_context(|| format!("reading {label} '{path}'")),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("install rustls CryptoProvider");
    fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let env: HashMap<String, String> = std::env::vars().collect();
    let config = Config::from_env_map(&env)?;

    // Prometheus is served on the metrics port; OTLP/HTTP is pushed as well
    // when OTEL_EXPORTER_OTLP_ENDPOINT is set.
    let metrics_sockaddr: std::net::SocketAddr = config
        .metrics_addr
        .parse()
        .with_context(|| format!("parsing SYNAPSE_METRICS_ADDR '{}'", config.metrics_addr))?;
    let non_empty = |key: &str| env.get(key).map(|s| s.trim()).filter(|s| !s.is_empty());
    let otlp_endpoint = non_empty("OTEL_EXPORTER_OTLP_ENDPOINT");
    let (metrics, exporter) = synapse::telemetry::install(
        otlp_endpoint,
        non_empty("OTEL_SERVICE_NAME").unwrap_or("synapse-gateway"),
    )
    .context("installing metrics exporters")?;
    let metrics_listener = tokio::net::TcpListener::bind(metrics_sockaddr)
        .await
        .with_context(|| format!("binding SYNAPSE_METRICS_ADDR '{}'", config.metrics_addr))?;
    tokio::spawn(async move {
        axum::serve(
            metrics_listener,
            synapse::telemetry::metrics_router(exporter),
        )
        .await
        .unwrap_or_else(|e| tracing::error!(error = %e, "metrics server stopped"));
    });
    tracing::info!(
        addr = %config.metrics_addr,
        otlp = otlp_endpoint.is_some(),
        "synapse-gateway metrics listening"
    );

    let routes_content = std::fs::read_to_string(&config.routes_path)
        .with_context(|| format!("reading {}", config.routes_path))?;
    let routes = RouteTable::from_toml_str(&routes_content)?;
    // Embedding aliases live in the same file under a different top-level table.
    let embed_routes = EmbeddingRouteTable::from_toml_str(&routes_content)?;

    // Under lenient validation, drop what this process cannot serve rather than
    // refusing to start. One route table is commonly shared by a gateway and its
    // in-process consumers; a leg added for one of them should not take the
    // others down. Strict (the default) still fails fast below.
    let (routes, embed_routes) = match config.provider_validation {
        ProviderValidation::Strict => (routes, embed_routes),
        ProviderValidation::Lenient => {
            let referenced: std::collections::HashSet<String> = routes
                .referenced_providers()
                .union(&embed_routes.referenced_providers())
                .cloned()
                .collect();
            let unsatisfiable = unsatisfiable_providers(&env, &referenced);
            let drop: std::collections::HashSet<String> = unsatisfiable
                .iter()
                .map(|u| u.provider().to_string())
                .collect();
            for u in &unsatisfiable {
                tracing::warn!(provider = %u.provider(), "dropping route legs: {u}");
            }
            let pruned = routes.without_providers(&drop);
            let pruned_embed = embed_routes.without_providers(&drop);
            if !drop.is_empty() {
                tracing::warn!(
                    dropped_providers = ?{ let mut v: Vec<&str> = drop.iter().map(String::as_str).collect(); v.sort(); v },
                    aliases_before = routes.aliases().len(),
                    aliases_after = pruned.aliases().len(),
                    embedding_aliases_before = embed_routes.aliases().len(),
                    embedding_aliases_after = pruned_embed.aliases().len(),
                    "lenient provider validation pruned the route table"
                );
            }
            (pruned, pruned_embed)
        }
    };
    let pricing = PricingTable::from_toml_str(
        &std::fs::read_to_string(&config.pricing_path)
            .with_context(|| format!("reading {}", config.pricing_path))?,
    )?;

    // Optional AI task types: absent file ⇒ empty table ⇒ everything "simple".
    let ai_task_types = if std::path::Path::new(&config.ai_task_types_path).exists() {
        let content = std::fs::read_to_string(&config.ai_task_types_path)
            .with_context(|| format!("reading {}", config.ai_task_types_path))?;
        AiTaskTypeTable::from_toml_str(&content)
            .with_context(|| format!("parsing {}", config.ai_task_types_path))?
    } else {
        AiTaskTypeTable::default()
    };

    let guardrails = if std::path::Path::new(&config.guardrails_path).exists() {
        let content = std::fs::read_to_string(&config.guardrails_path)
            .with_context(|| format!("reading {}", config.guardrails_path))?;
        Some(synapse::guard::GuardrailsConfig::from_toml_str(&content)?)
    } else {
        None
    };
    let a2a_seed = match read_optional_file(&config.a2a_path, "a2a seed file")? {
        Some(raw) => Some(
            synapse_a2a::parse_seed_toml(&raw)
                .with_context(|| format!("parsing {}", config.a2a_path))?,
        ),
        None => None,
    };
    let mcp_seed = match read_optional_file(&config.mcp_path, "mcp seed file")? {
        Some(raw) => Some(
            synapse_mcp::parse_seed_toml_with_env(&raw, &env)
                .with_context(|| format!("parsing {}", config.mcp_path))?,
        ),
        None => None,
    };
    let access_policy =
        synapse::rbac::AccessPolicy::load(config.access_policy_mode, &config.access_policy_path)?;
    let extensions = synapse::extensions::ExtensionChain::load_with_env(
        config.extensions_mode,
        &config.extensions_path,
        &env,
    )?;
    synapse::guard::validate_guardrails(
        config.guardrails_mode,
        &config.guardrails_path,
        guardrails.as_ref(),
        &routes,
        &embed_routes,
    )?;
    synapse::guard::validate_a2a_policies(
        config.guardrails_mode,
        &config.guardrails_path,
        guardrails.as_ref(),
        a2a_seed.as_ref(),
    )?;
    synapse::guard::validate_mcp_policies(
        config.guardrails_mode,
        &config.guardrails_path,
        guardrails.as_ref(),
        mcp_seed.as_ref(),
    )?;
    tracing::info!(
        guardrails = ?config.guardrails_mode,
        access_policy_mode = ?config.access_policy_mode,
        access_policy_enforcing = access_policy.is_enforcing(),
        extensions_mode = ?config.extensions_mode,
        extensions_count = extensions.len(),
        passthrough_models = ?config.passthrough_models,
        admin_addr = ?config.admin_addr,
        "guard settings"
    );

    // Fail-fast: build every referenced provider's client + validate creds.
    let catalog = Catalog::build(&env, &routes.referenced_providers(), config.request_timeout)?;

    // Native TypeSafe (Jev) lane is available when TYPESAFE_API_KEY is configured;
    // TYPESAFE_BASE_URL overrides the hosted endpoint (self-hosted, tests).
    let jev_native = JevNativeProvider::from_env(&env, config.request_timeout);

    // Native Vertex lane is available when VERTEX_PROJECT_ID or VERTEX_PROJECT is configured.
    // Region defaults to the global endpoint; override with VERTEX_LOCATION.
    let vertex_location = env
        .get("VERTEX_LOCATION")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("global")
        .to_string();
    let vertex_native = vertex_project_from_env(&env).map(|project| {
        Arc::new(VertexNativeProvider::new(
            Arc::new(VertexAuth::from_adc()),
            project,
            vertex_location.clone(),
            config.request_timeout,
            None,
        ))
    });

    // One embedder per referenced provider, mirroring Catalog::build creds.
    let mut embedders: HashMap<String, Arc<dyn EmbeddingProvider>> = HashMap::new();
    for id in embed_routes.referenced_providers() {
        let embedder: Arc<dyn EmbeddingProvider> = match id.as_str() {
            "vertex" => {
                let project = vertex_project_from_env(&env).ok_or_else(|| {
                    anyhow::anyhow!(
                        "embedding alias references provider 'vertex' but VERTEX_PROJECT_ID and VERTEX_PROJECT are unset"
                    )
                })?;
                Arc::new(VertexEmbedder::new(
                    Arc::new(VertexAuth::from_adc()),
                    project,
                    vertex_location.clone(),
                    config.request_timeout,
                ))
            }
            "openai" => {
                let api_key = env
                    .get("OPENAI_API_KEY")
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "embedding alias references provider 'openai' but OPENAI_API_KEY is unset"
                        )
                    })?;
                let base_url = env
                    .get("OPENAI_BASE_URL")
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
                    .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
                Arc::new(OpenAiEmbedder::new(
                    base_url,
                    api_key,
                    config.request_timeout,
                ))
            }
            other => anyhow::bail!("embedding provider '{other}' not supported"),
        };
        embedders.insert(id, embedder);
    }

    let auth = GatewayAuth::from_settings(&config.identity, metrics.clone())
        .context("initializing gateway identity and authentication")?;
    let tls = build_tls_server_config(&config.identity)
        .context("initializing gateway TLS / SPIFFE mTLS server config")?;

    let store = synapse::ledger::connect::build_store(&config, metrics.clone()).await;
    let ledger = LedgerHandle::spawn_with_metrics(store, 10_000, metrics.clone());

    let needs_model_armor_auth = guardrails
        .as_ref()
        .is_some_and(|g| g.guardrails.values().any(|p| p.model_armor.is_some()));
    let has_vertex_native = vertex_native.is_some();

    let mut builder = synapse::gateway::Gateway::builder()
        .routes(routes)
        .catalog(catalog)
        .pricing(pricing)
        .ai_task_types(ai_task_types)
        .ledger(ledger)
        .vertex_native(vertex_native.map(|a| (*a).clone()))
        .jev_native(jev_native)
        .timeouts(synapse::routing::executor::StreamTimeouts {
            first_chunk: config.request_timeout,
            idle: config.stream_idle_timeout,
        })
        .default_tenant(config.default_tenant.clone())
        .passthrough_models(config.passthrough_models)
        .embed_routes(embed_routes)
        .embed_default_input_per_mtok(config.embed_default_input_per_mtok)
        .access_policy(access_policy)
        .extensions(extensions)
        .metrics(metrics);
    if needs_model_armor_auth && !has_vertex_native {
        builder = builder.model_armor_auth(
            Arc::new(VertexAuth::from_adc()),
            vertex_project_from_env(&env),
            Some(vertex_location.clone()).filter(|l| !l.eq_ignore_ascii_case("global")),
        );
    }
    if let Some(cfg) = guardrails {
        builder = builder.guardrails(cfg);
    }
    let gateway = embedders
        .into_iter()
        .fold(builder, |b, (id, e)| b.embedder(id, e))
        .build()?;

    // A2A registry is a process-lifetime in-memory catalog.
    // Static seed is optional, like guardrails: absent file => empty registry.
    let a2a_registry = Arc::new(synapse_a2a::A2aRegistry::new());
    if let Some(ref a2a_seed) = a2a_seed {
        let seed_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .context("building reqwest client for a2a seed")?;
        synapse_a2a::seed_agents(&a2a_registry, &a2a_seed.a2a_agents, &seed_client)
            .await
            .with_context(|| format!("seeding A2A registry from {}", config.a2a_path))?;
    } else {
        tracing::info!(
            path = %config.a2a_path,
            "a2a seed file absent; starting with empty A2A registry"
        );
    }
    let mcp_registry = Arc::new(synapse_mcp::McpRegistry::new());
    if let Some(ref mcp_seed) = mcp_seed {
        synapse_mcp::seed_servers(&mcp_registry, &mcp_seed.mcp_servers);
    } else {
        tracing::info!(
            path = %config.mcp_path,
            "mcp seed file absent; starting with empty MCP registry"
        );
    }
    let (app, admin_app) = apps_with_registries(
        Arc::new(gateway),
        a2a_registry,
        mcp_registry,
        config.admin_addr == AdminAddr::Shared,
        auth,
    );
    if let (Some(admin_app), AdminAddr::Listen(addr)) = (admin_app, &config.admin_addr) {
        let admin_listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("binding SYNAPSE_ADMIN_ADDR '{addr}'"))?;
        tracing::info!(addr = %addr, "synapse-gateway admin listening");
        tokio::spawn(async move {
            axum::serve(admin_listener, admin_app)
                .await
                .unwrap_or_else(|e| tracing::error!(error = %e, "admin server stopped"));
        });
    }

    tracing::info!(
        addr = %config.addr,
        auth_mode = config.identity.mode.as_str(),
        tls = tls.is_some(),
        "synapse-gateway listening"
    );
    let listener = tokio::net::TcpListener::bind(&config.addr).await?;
    match tls {
        Some(tls_material) => serve_tls(listener, tls_material, app).await?,
        None => axum::serve(listener, app).await?,
    }
    Ok(())
}
