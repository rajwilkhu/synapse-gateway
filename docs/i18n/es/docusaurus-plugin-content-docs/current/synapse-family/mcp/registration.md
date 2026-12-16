---
sidebar_position: 2
title: Registro
description: Carga servidores MCP upstream desde config/mcp.toml con aislamiento de credenciales ${ENV_VAR}, gestiónalos dinámicamente en /internal/mcp/servers o regístralos en Rust.
---

Synapse solo enruta llamadas MCP hacia servidores registrados. Puedes cargar servidores MCP
upstream de forma declarativa al arrancar desde `config/mcp.toml`, registrarlos y eliminarlos en
caliente mediante la API de administración, o poblar `McpRegistry` directamente en Rust.

## Archivo semilla estático (`config/mcp.toml`) {#static-seed-file}

`synapse-gateway` lee `SYNAPSE_MCP_PATH` (por defecto `config/mcp.toml`) al arrancar cuando el
archivo existe. Cada entrada `[[mcp_servers]]` registra un servidor MCP Streamable HTTP upstream,
una política opcional de guardrails, un TTL opcional y encabezados HTTP de salida opcionales:

```toml title="config/mcp.toml"
[[mcp_servers]]
name = "github"
url = "https://mcp.github.internal/mcp"
policy = "strict-tools"
ttl_seconds = 86400
headers = { Authorization = "Bearer ${GITHUB_MCP_TOKEN}" }

[[mcp_servers]]
name = "erp"
url = "http://erp-mcp.internal:8080/mcp"
headers = { X-Api-Key = "${ERP_MCP_API_KEY}", X-Literal-Example = "$${LITERAL}" }
```

| Campo | Tipo | Obligatorio | Descripción |
|---|---|---|---|
| `name` | string | Sí | Identificador del servidor usado en `/mcp/{name}` (`1..=128` bytes ASCII `[A-Za-z0-9._-]`, excluyendo `.` y `..`; debe ser único en el archivo). |
| `url` | string | Sí | Endpoint MCP Streamable HTTP upstream (`http://` o `https://` con host no vacío; sin userinfo, fragmento, espacios, caracteres de control ni barras invertidas). |
| `ttl_seconds` | integer | No | Segundos hasta que caduca el registro. Omítelo para que no caduque. |
| `policy` | string | No | Nombre de política de `guardrails.toml` (se recortan espacios; vacío pasa a `None` y usa `"default"`). Se valida al arrancar con `SYNAPSE_GUARDRAILS=required`. |
| `headers` | table | No | Encabezados HTTP de salida inyectados por el gateway hacia el servidor upstream (por ejemplo `Authorization` o `X-Api-Key`). Se redactan en logs `Debug` y nunca se exponen en `GET /mcp/servers`. |

### Expansión de credenciales `${ENV_VAR}` {#env-var-credential-expansion}

Los valores de `headers` en `mcp.toml` expanden marcadores `${VAR_NAME}`
(`[A-Za-z_][A-Za-z0-9_]*`) a partir del entorno del proceso al arrancar:

- **Fallo rápido al arrancar:** si una variable `${VAR_NAME}` referenciada no está definida o
  está vacía, `parse_seed_toml` falla de inmediato para que la falta de credenciales de backend
  nunca falle silenciosamente en tiempo de ejecución.
- **Escape literal:** escribe `$${LITERAL}` para emitir la cadena literal `${LITERAL}` sin
  expansión de entorno. Un `$` suelto no seguido de `{` se conserva tal cual.
- **Filtrado de encabezados reservados:** en `synapse-gateway`, cualquier encabezado estático en
  `headers` que colisione con `x-synapse-*`, `x-request-id`, `accept`, `mcp-session-id`,
  `mcp-protocol-version` o `last-event-id` se ignora para que la atribución verificada del
  gateway y el protocolo MCP tengan siempre prioridad.

## Endpoints de administración {#admin-endpoints}

`mcp_admin_router` sirve dos endpoints. `synapse-gateway` los monta automáticamente en
`SYNAPSE_ADMIN_ADDR` (por defecto `127.0.0.1:8081`, o en el listener principal detrás de
`GatewayAuth` cuando `SYNAPSE_ADMIN_ADDR=shared`). Quienes integren el crate de forma
independiente deben montarlos en loopback o en un listener exclusivo del plano de control.

### `POST /internal/mcp/servers` {#post-internalmcpservers}

```bash
curl -s -X POST http://127.0.0.1:8081/internal/mcp/servers \
  -H 'Content-Type: application/json' \
  -d '{
    "name": "platform",
    "url": "http://platform-mcp:8080/mcp",
    "ttl_seconds": 3600,
    "policy": "strict-tools",
    "headers": {
      "Authorization": "Bearer secret-platform-token"
    }
  }'
```

| Campo | Tipo | Obligatorio | Descripción |
|---|---|---|---|
| `name` | string | Sí | Identificador del servidor usado en `/mcp/{name}` (`is_valid_server_name`). |
| `url` | string | Sí | Endpoint MCP Streamable HTTP upstream (`validate_upstream_url`). |
| `ttl_seconds` | integer | No | Segundos hasta que caduca el registro. Omítelo para que no caduque. |
| `policy` | string | No | Nombre opcional de política de `guardrails.toml` usada por `synapse-gateway` (`GuardLane::Mcp`). |
| `headers` | object | No | Mapa opcional de encabezados HTTP estáticos o de credenciales (`validate_outbound_headers`; se usan literalmente sin expansión `${ENV_VAR}`). |

Devuelve `204 No Content` si tiene éxito, o `400 Bad Request` si `name`, `url` o `headers` no
superan la validación (por ejemplo caracteres de recorrido de rutas en `name`, esquemas distintos
de `http(s)` o userinfo en `url`, o CR/LF en nombres o valores de encabezados).

Registrar un nombre que ya existe reemplaza en caliente su URL, política, encabezados y caducidad:
las conexiones upstream en el pool asociadas a la URL anterior se descartan automáticamente en las
siguientes consultas.

### `DELETE /internal/mcp/servers/{name}` {#delete-internalmcpserversname}

Elimina el registro. Devuelve `204 No Content` tanto si el nombre estaba registrado como si no.

## Caducidad {#expiry}

Un registro con `ttl_seconds` deja de resolverse una vez transcurrido ese número de segundos:

- En `synapse-gateway`, las llamadas autorizadas a un servidor desconocido o caducado fallan sin
  ninguna llamada de red con el error JSON-RPC `-32004`
  (`"Unknown or expired MCP server '<name>'"`), y los servidores caducados desaparecen de
  inmediato de `GET /mcp/servers`. (Cuando `access_policy.toml` está activa, los clientes no
  autorizados reciben `-32003` antes de consultar el registro para impedir enumerar qué
  servidores existen.)
- En `synapse-mcp::mcp_gateway_router` independiente, las llamadas fallan con el error MCP
  `unknown or expired mcp server '<name>'`.

## Registrar desde código {#register-in-code}

Quienes integren la biblioteca en Rust pueden poblar un `McpRegistry` desde un archivo `mcp.toml`
mediante `seed_from_path` (o `seed_from_path_with_env` / `parse_seed_toml`), o registrar entradas
por código con `register_with_options` (metadatos completos + validación) o `register` (URL + TTL
básico):

```rust
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use synapse_mcp::{seed_from_path, McpRegistration, McpRegistry};

let registry = Arc::new(McpRegistry::new());

// Cargar [[mcp_servers]] desde disco con expansión ${ENV_VAR} en encabezados:
seed_from_path(&registry, "config/mcp.toml")?;

// O registrar por código con política y encabezados de salida redactados en Debug:
let inserted = registry.register_with_options(McpRegistration {
    name: "platform".into(),
    url: "http://platform-mcp:8080/mcp".into(),
    ttl: Some(Duration::from_secs(3600)),
    policy: Some("strict-tools".into()),
    headers: HashMap::from([("Authorization".into(), "Bearer token".into())]),
});
assert!(inserted);
```

Pasa el `Arc<McpRegistry>` a `synapse::server::apps_with_registries` (para el gateway gobernado
completo) o a `mcp_admin_router` y `mcp_gateway_router` (para uso independiente en loopback).
