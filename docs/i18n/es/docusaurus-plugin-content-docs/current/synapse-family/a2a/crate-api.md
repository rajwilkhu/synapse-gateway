---
sidebar_position: 5
title: API del crate
description: Sirve el registro de synapse-a2a desde tu propia aplicación axum, reescribe URLs de descubrimiento, siémbralo y registra agentes desde código.
---

El binario del gateway es uno de los usuarios de `synapse-a2a`. El crate proporciona el
registro, los routers de administración y descubrimiento público para axum (con reescritura
opcional de URLs hacia un gateway) y las funciones de siembra, así que puedes servir los mismos
endpoints de descubrimiento desde tu propio servicio.

```toml
[dependencies]
synapse-a2a = "1.0"
```

## Servir los endpoints {#serve-the-endpoints}

```rust
use std::sync::Arc;

use synapse_a2a::{
    a2a_admin_router, a2a_public_router_with_options, seed_from_path, validate_public_base_url,
    A2aPublicOptions, A2aRegistry,
};

async fn app() -> anyhow::Result<axum::Router> {
    let registry = Arc::new(A2aRegistry::new());

    let seed = "config/a2a.toml";
    if std::path::Path::new(seed).exists() {
        seed_from_path(&registry, seed).await?;
    }

    let base = validate_public_base_url("https://gateway.example.com")?;
    let options = A2aPublicOptions {
        rewrite_urls: true,
        public_base_url: Some(base),
        default_https: false,
    };

    Ok(axum::Router::new()
        .merge(a2a_admin_router(registry.clone()))
        .merge(a2a_public_router_with_options(registry, options)))
}
```

- Comparte un único `Arc<A2aRegistry>` entre los routers, para que los registros sean visibles
  para el descubrimiento.
- Los routers están separados, así que puedes servir `a2a_admin_router` en un listener privado y
  solo el router público en el listener público.
- Llama a `a2a_public_router(registry)` cuando quieras que el descubrimiento devuelva
  `endpoint_url`, `card_url` y `card` sin cambios. Llama a
  `a2a_public_router_with_options(registry, options)` con `rewrite_urls: true` cuando tu servicio
  haga de proxy en `/a2a/agents/{id}`:
  - Fija `public_base_url` (validada al arrancar con `validate_public_base_url`) para anclar un
    origen canónico `http://` o `https://`.
  - Deja `public_base_url: None` para derivar `{scheme}://{authority}` en cada petición a partir
    de un encabezado `Host` estrictamente validado (o la autoridad de la URI). Inserta
    `A2aHttpsExtension` en las extensiones de la petición en conexiones TLS, o fija
    `default_https: true`, para que las URLs derivadas usen `https://`.
- `parse_seed_toml` y `seed_from_path` devuelven un error (`Err`) si el archivo no existe, no se
  puede leer, no es TOML válido o contiene algún agente con un `id` no válido; comprueba primero
  que el archivo existe, como hace el gateway. Los agentes cuya `card_url` no se puede obtener (o
  con `id` duplicados) se registran en el log y se omiten, como se describe en
  [Semilla estática](./static-seed.md#what-happens-at-startup).
- Para sembrar a partir de agentes que ya tienes en memoria, llama a `seed_agents` con un slice
  de `A2aSeedAgent` y tu propio `reqwest::Client` (`seed_agents` omite las entradas con un `id`
  no válido con un aviso en lugar de devolver un error).

## Registrar agentes desde código {#register-agents-in-code}

```rust
use std::time::Duration;

use synapse_a2a::{is_valid_agent_id, A2aRegistration, A2aRegistry};

fn register(registry: &A2aRegistry, card: serde_json::Value) -> bool {
    assert!(is_valid_agent_id("invoice-agent"));
    registry.try_register(A2aRegistration {
        id: "invoice-agent".into(),
        name: "Invoice agent".into(),
        description: "Extracts line items from invoices".into(),
        endpoint_url: "http://invoice-svc.internal:8000/a2a".into(),
        card_url: "http://invoice-svc.internal:8000/.well-known/agent-card.json".into(),
        tags: vec!["finance".into()],
        card,
        ttl: Some(Duration::from_secs(3600)),
        policy: None,
    })
}
```

Pasa `policy: Some("strict-pii".into())` para asociar un nombre explícito de política de
guardrails (`RegisteredA2aAgent` devuelve la `policy: Option<String>` normalizada en `resolve` y
`list`).

| Elemento | Qué hace |
|---|---|
| `is_valid_agent_id(&str) -> bool` | Comprueba que un id tenga `1..=128` bytes ASCII `[A-Za-z0-9._-]` y no sea `.` ni `..`. |
| `validate_public_base_url(&str) -> anyhow::Result<String>` | Valida una URL base `http://` o `https://` (host no vacío, sin userinfo, query, fragment ni barra invertida) y recorta la `/` final. |
| `try_register(A2aRegistration) -> bool` | Inserta el agente; devuelve `false`, sin cambiar nada, si `id` no es válido o ya está presente. |
| `deregister(&str)` | Elimina un agente; no hace nada si el id no existe. |
| `resolve(&str) -> Option<RegisteredA2aAgent>` | Busca un agente que no haya caducado (conservando su `endpoint_url` de origen y su `policy`). |
| `list() -> Vec<RegisteredA2aAgent>` | Todos los agentes que no han caducado. |

`resolve` y `list` descartan las entradas caducadas a medida que las encuentran. El registro es
síncrono y seguro para compartir entre hilos; no se mantiene ningún lock a través de un
`.await`.

También se exportan los tipos de transporte: `RegisterA2aAgentRequest`, `A2aCatalog`,
`A2aCatalogEntry` y `A2aResolveResponse`, todos tipos `serde`, para que un cliente pueda
deserializar con ellos las respuestas del gateway. La API completa está en
[docs.rs](https://docs.rs/synapse-a2a).
