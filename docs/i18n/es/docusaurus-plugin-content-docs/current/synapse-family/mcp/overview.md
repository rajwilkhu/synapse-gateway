---
sidebar_position: 1
title: synapse-mcp
description: Gateway gobernado de herramientas MCP integrado en synapse-gateway y crate de biblioteca independiente sobre Streamable HTTP (synapse-mcp).
---

Synapse gobierna servidores de herramientas [Model Context Protocol](https://modelcontextprotocol.io/)
(MCP) construido sobre [`rmcp`](https://docs.rs/rmcp) 2.2, el SDK oficial de MCP para Rust. Los
clientes hablan MCP sobre Streamable HTTP con `/mcp/{server}` mientras Synapse mantiene privadas
las URLs upstream y las credenciales de API de los backends, sella la identidad verificada del
tenant y de la carga de trabajo, y aplica políticas antes y después de cada ejecución de
herramienta.

## Cuándo usarlo {#when-to-use-it}

MCP funciona en dos modos de despliegue dentro de Synapse:

1. **Integrado en `synapse-gateway` (Agent Gateway multitenant)**:
   - Carga los servidores MCP upstream al arrancar desde `config/mcp.toml` (`SYNAPSE_MCP_PATH`)
     con expansión `${ENV_VAR}` de credenciales de salida hacia el backend, y monta
     `POST /internal/mcp/servers` y `DELETE /internal/mcp/servers/{name}` en
     `SYNAPSE_ADMIN_ADDR` (`127.0.0.1:8081` por defecto).
   - Sirve un catálogo filtrado por RBAC con URLs reescritas al gateway en `GET /mcp/servers` y
     un proxy Streamable HTTP en `POST` / `GET` / `DELETE /mcp/{server}` (límite de cuerpo de
     `16 MiB`) en `SYNAPSE_ADDR` detrás de `GatewayAuth` (`SPIFFE mTLS`, `STS RFC 8693` +
     `DPoP RFC 9449`, o JWTs `OIDC`).
   - Permite que un tenant registre sus propios upstreams en ese mismo listener mediante
     `POST /mcp/servers`, `GET /mcp/servers/{name}`, `PUT /mcp/servers/{name}` y
     `DELETE /mcp/servers/{name}`, cada uno
     propiedad del alcance verificado de tenant o workspace del cliente y resuelto del más
     específico al menos específico (workspace → tenant → flota). `PUT` es la ruta de rotación de
     credenciales y la única que puede pausar un servidor: unos `headers` ausentes conservan la
     credencial almacenada, así que rotar nunca significa destruir y volver a crear. Las filas de
     toda la flota las sigue sembrando el operador. Consulta
     [Registro](registration.md#self-service-registration).
   - Vincula cada `Mcp-Session-Id` a `(server, principal)` en una tabla LRU acotada de 1024
     sesiones y mantiene un pool LRU multitenant concurrente de 256 clientes `rmcp` upstream que
     inyecta las credenciales del servidor junto con los encabezados verificados
     `x-synapse-tenant`, `x-synapse-workspace`, `x-synapse-user` y `x-synapse-agent-id`.
   - Aplica RBAC declarativo de denegación por defecto desde
     [`access_policy.toml`](../../configuration/access-policy.md) (filtrando `GET /mcp/servers` y
     `tools/list`, y protegiendo `tools/call` con `-32003`), inspecciona y enmascara in situ los
     argumentos y resultados de las herramientas mediante
     [`GuardLane::Mcp`](../../configuration/guardrails-policy.md) (`-32001` al bloquear, `-32002`
     cuando un clasificador fail-closed no está disponible), y registra métricas
     `synapse_mcp_*` / `synapse_rbac_decisions_total` junto con filas `mcp_call` en el libro mayor
     de costes.
2. **Integrado de forma independiente mediante el crate `synapse-mcp`**:
   - Úsalo junto a [`synapse-proxy`](../proxy/overview.md) (por ejemplo, en un broker de sandbox)
     cuando código no confiable en loopback `127.0.0.1` deba llamar a servidores MCP en nombre de
     una única sesión activa fijada en un `ContextStore` compartido.

```text
Agente / SDK ──mTLS / DPoP / OIDC──▶ synapse-gateway  GET /mcp/servers y /mcp/<server>
                                       │ GatewayAuth + vínculo (server, principal) de Mcp-Session-Id
                                       │ AccessPolicy (Deny > Allow > Default-Deny)
                                       │ GuardLane::Mcp (escaneo/máscara de argumentos y salida)
                                       │ Pool LRU de 256 clientes rmcp (credenciales ${ENV_VAR} + x-synapse-*)
                                       ▼
                                    servidor MCP upstream
```

## Qué es {#what-it-is}

`crates/synapse-mcp` proporciona el registro compartido de servidores MCP, el cargador semilla
`mcp.toml`, el router de administración y el router independiente de loopback:

- `McpRegistry` + `seed` (`seed_from_path`, `parse_seed_toml`) almacenan las URLs de los
  servidores MCP upstream, los TTL opcionales, los nombres de `policy` de guardrails y los
  encabezados `headers` de salida con redacción de secretos en `Debug` (usados tanto por
  `synapse-gateway` como por integradores independientes).
- `mcp_admin_router` sirve `POST /internal/mcp/servers` y `DELETE /internal/mcp/servers/{name}`
  (montado automáticamente por `synapse-gateway` en `SYNAPSE_ADMIN_ADDR`, o montado por tu propia
  aplicación).
- `mcp_gateway_router` sirve un router `/mcp/{server}` monotenant independiente en loopback
  respaldado por el `ContextStore` de `synapse-context` (mientras que `synapse-gateway` usa su
  propio `mcp_public_and_proxy_router` multitenant en
  `crates/synapse-gateway/src/mcp_gateway.rs`).

Ambas superficies exponen herramientas MCP (`tools/list` y `tools/call`); no se reenvían prompts,
recursos ni otras capacidades del servidor.

## Montarlo junto al proxy {#mount-it-next-to-the-proxy}

Cuando integras `synapse-mcp` de forma independiente junto a `synapse-proxy` (en lugar de ejecutar
`synapse-gateway`), `mcp_gateway_router` lee la identidad de un `ContextStore` (de
`synapse-context`). Comparte el almacén del proxy, y una identidad fijada mediante el
`POST /internal/bind` del proxy se aplica de inmediato a las llamadas MCP:

```rust
use std::sync::Arc;

use synapse_mcp::{
    mcp_admin_router, mcp_gateway_router, GatewayMetrics, IdentityHeaderRule, McpGatewayConfig,
    McpRegistry,
};
use synapse_proxy::{admin::admin_router, config::Config, metrics::Metrics, ProxyBuilder};

async fn serve_mcp() -> anyhow::Result<()> {
    let built = ProxyBuilder::from_config(Config::load()?).build()?;
    let (metrics, _registry) = Metrics::new()?;

    let registry = Arc::new(McpRegistry::new());
    let config = Arc::new(McpGatewayConfig {
        inject: vec![
            IdentityHeaderRule { context_key: "org".into(), header: "x-org-id".into(), required: true },
            IdentityHeaderRule { context_key: "user".into(), header: "x-user-id".into(), required: true },
        ],
    });

    let admin = admin_router(built.context.clone()).merge(mcp_admin_router(registry.clone()));
    let gateway = mcp_gateway_router(
        registry,
        built.context.clone(),
        config,
        Some(GatewayMetrics::new(&metrics.meter())),
    );

    let admin_listener = tokio::net::TcpListener::bind(&built.admin_addr).await?;
    let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:8789").await?;
    tokio::try_join!(
        axum::serve(admin_listener, admin),
        axum::serve(mcp_listener, gateway),
    )?;
    Ok(())
}
```

Un servicio independiente real también sirve los listeners de plano de datos y de métricas del
proxy, y exporta el `Registry` que devuelve `Metrics::new`; el
[`main.rs`](https://github.com/sustentabilitas/synapse-gateway/blob/main/crates/synapse-proxy/src/main.rs)
del proxy muestra cómo. Pasa `None` en lugar de `GatewayMetrics` para no registrar métricas.

## Más información {#learn-more}

- [Registro](./registration.md): carga servidores desde `config/mcp.toml`, usa `/internal/mcp/servers` o regístralos en Rust.
- [Inyección de identidad](./identity-injection.md): credenciales `${ENV_VAR}` de salida + encabezados verificados `x-synapse-*` en `synapse-gateway`, y reglas `ContextStore` en `synapse-mcp` independiente.
- [Política de acceso (RBAC)](../../configuration/access-policy.md): autorización de mínimo privilegio y denegación por defecto para servidores/herramientas MCP y agentes A2A.
- [Seguridad](./security.md): `GatewayAuth`, vinculación de propiedad de `Mcp-Session-Id`, aislamiento de credenciales de salida y comprobaciones de loopback/`Host` en modo independiente.
- [Hoja de ruta](./roadmap.md): lo que todavía no está soportado.
- Las métricas están documentadas en [Métricas MCP del gateway](../../reference/metrics-catalogue.md#mcp) y [métricas independientes de `synapse-mcp`](../../reference/metrics-catalogue.md#synapse-mcp), los contratos HTTP están en [API HTTP](../../reference/http-api.md#mcp-tool-gateway), y la API del crate Rust está en [docs.rs](https://docs.rs/synapse-mcp).
