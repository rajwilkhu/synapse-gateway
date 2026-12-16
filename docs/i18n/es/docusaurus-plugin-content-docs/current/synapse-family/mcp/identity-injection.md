---
sidebar_position: 3
title: Inyección de identidad
description: Cómo inyecta Synapse credenciales por servidor y encabezados verificados de tenant/carga en synapse-gateway y en synapse-mcp independiente.
---

El cliente Streamable HTTP de `rmcp` fija los encabezados HTTP cuando se crea la sesión de
transporte hacia el upstream, no en cada llamada individual a una herramienta. Tanto
`synapse-gateway` como `synapse-mcp` independiente tienen esto en cuenta abriendo conexiones
upstream dedicadas e indexadas por el conjunto resuelto de encabezados de salida, de modo que
nunca se confía en los encabezados del cliente ni se reenvían directamente.

## `synapse-gateway` gobernado (pool LRU multitenant) {#governed-synapse-gateway}

Cuando las peticiones llegan a `synapse-gateway` en `/mcp/{server}`, el gateway construye el mapa
de encabezados HTTP hacia el upstream a partir de dos fuentes:

1. **Credenciales de backend por servidor (`RegisteredUpstream.headers`)** — encabezados
   estáticos procedentes de [`config/mcp.toml`](./registration.md#static-seed-file) (tras la
   expansión `${ENV_VAR}`) o de `POST /internal/mcp/servers`, como `Authorization: Bearer ...` o
   `X-Api-Key: ...`. Los agentes nunca poseen ni ven estos secretos del backend.
2. **Encabezados de atribución verificados de Synapse (`AuthenticatedCtx`)** — sellados a partir
   del SVID SPIFFE mTLS, token DPoP/STS o JWT OIDC verificado del cliente:
   - `x-synapse-tenant` (tenant resuelto, o `SYNAPSE_DEFAULT_TENANT` por defecto)
   - `x-synapse-workspace` (cuando está presente)
   - `x-synapse-user` (cuando está presente)
   - `x-synapse-agent-id` (SPIFFE ID verificado del par o claim `act.sub` del token, cuando está presente)

Cualquier clave estática `x-synapse-*` en `RegisteredUpstream.headers` se descarta antes del
sellado para que prevalezca siempre la atribución verificada del cliente, y los encabezados
entrantes del cliente (`Authorization`, `DPoP`, `x-synapse-*` falsificados) nunca se reenvían al
upstream.

`synapse-gateway` almacena en caché los clientes `rmcp` upstream en un **pool LRU acotado de 256
entradas** indexado por `(server_name, upstream_url, sorted_headers)`. Varios tenants y cargas de
trabajo que llaman al mismo servidor MCP de forma concurrente utilizan cada uno su propia sesión
upstream aislada sin expulsarse ni contaminarse entre sí; las entradas obsoletas se desalojan
automáticamente al eliminar el servidor, vencer su TTL, cambiar su URL en caliente o producirse
un timeout de transporte RPC.

## `synapse-mcp` independiente (reglas `ContextStore`) {#rules}

Cuando integras `synapse-mcp::mcp_gateway_router` de forma independiente junto a `synapse-proxy`,
el router lee el contexto actual de un `ContextStore` compartido y lo convierte en encabezados
según `McpGatewayConfig`:

```rust
use synapse_mcp::{IdentityHeaderRule, McpGatewayConfig};

let config = McpGatewayConfig {
    inject: vec![
        IdentityHeaderRule { context_key: "org".into(), header: "x-org-id".into(), required: true },
        IdentityHeaderRule { context_key: "workspace".into(), header: "x-workspace-id".into(), required: true },
        IdentityHeaderRule { context_key: "user".into(), header: "x-user-id".into(), required: false },
    ],
};
```

Ambos tipos implementan `serde::Deserialize`, así que puedes cargar las reglas desde tu propio
archivo de configuración. En TOML, las mismas reglas son:

```toml
[[inject]]
context_key = "org"
header = "x-org-id"
required = true

[[inject]]
context_key = "workspace"
header = "x-workspace-id"
required = true

[[inject]]
context_key = "user"
header = "x-user-id"
```

`required` vale `false` por defecto. Con una lista `inject` vacía, `mcp_gateway_router`
independiente reenvía las llamadas sin encabezados de identidad.

## Qué ocurre en una llamada independiente {#what-happens-on-a-call}

En `mcp_gateway_router` independiente, para cada `tools/list` o `tools/call`, antes de cualquier
llamada de red:

1. Se busca en el registro el nombre de servidor de `/mcp/{server}`. Un nombre desconocido o
   caducado hace fallar la llamada.
2. Cada regla se aplica al overlay resuelto del `ContextStore`:
   - una clave fijada establece su encabezado;
   - una clave ausente en una regla `required` **hace fallar la llamada de forma cerrada**, con
     el error MCP `context not bound: missing identity key '<key>'` y, cuando las métricas están
     activadas, cuenta en `broker_identity_injection_failures_total` (consulta el
     [catálogo de métricas](../../reference/metrics-catalogue.md#synapse-mcp));
   - una clave ausente en una regla opcional deja fuera su encabezado.
3. La llamada se envía por una conexión con el upstream que lleva esos encabezados.

## Una conexión por identidad {#one-connection-per-identity}

Dado que `rmcp` fija los encabezados HTTP al iniciar la sesión:

- En **`mcp_gateway_router` independiente**, `ContextStore` mantiene una única vinculación activa
  por proceso de sandbox, por lo que el router conserva una conexión upstream por servidor para la
  identidad actual y la reconstruye cada vez que cambia la vinculación o la URL registrada.
- En **`synapse-gateway`**, el pool LRU de 256 clientes mantiene conexiones upstream concurrentes
  por `(server, url, headers)` para que múltiples tenants y agentes compartan un mismo proceso de
  gateway de forma segura.

## Elegir las reglas {#choosing-rules}

En `McpGatewayConfig` independiente, marca como `required` todos los encabezados de los que
depende el upstream para la autorización o el aislamiento de tenants. Una regla opcional sirve
para encabezados de los que el upstream puede prescindir, como un id de usuario para logs de
auditoría que recurre a una identidad de servicio.
