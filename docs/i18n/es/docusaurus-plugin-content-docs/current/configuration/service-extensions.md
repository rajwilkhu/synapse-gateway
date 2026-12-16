---
sidebar_position: 7
title: Extensiones de servicio
description: Referencia de extensions.toml — llamadas síncronas de políticas mediante webhooks y Envoy HTTP ext_authz en las superficies de Modelos, MCP y A2A.
---

`extensions.toml` configura **Extensiones de Servicio** externas — llamadas HTTP síncronas a motores de políticas (Open Policy Agent, microservicios en Cloud Run o servidores Envoy HTTP `ext_authz`) que evalúan la identidad verificada del cliente y los metadatos del recurso destino en las superficies de **Modelos**, **MCP** y **A2A** antes de que la petición llegue a los guardrails o a cualquier backend upstream.

El gateway lee las extensiones desde `SYNAPSE_EXTENSIONS_PATH` (por defecto `config/extensions.toml`) al arrancar según `SYNAPSE_EXTENSIONS_MODE` (por defecto `optional`). `extensions.toml` usa `deny_unknown_fields`, por lo que claves desconocidas, nombres de extensión duplicados, encabezados reenviados prohibidos o marcadores `${ENV_VAR}` sin definir hacen fallar el arranque de inmediato.

## Modos de arranque {#startup-modes}

`SYNAPSE_EXTENSIONS_MODE` controla cómo carga el gateway `SYNAPSE_EXTENSIONS_PATH`:

| Modo | Archivo ausente al arrancar | Archivo presente al arrancar | Enlace simbólico roto / directorio / error de permisos |
| --- | --- | --- | --- |
| `disabled` | Permitido (no se lee el archivo) | Se ignora (`ExtensionChain::noop()`) | Permitido (no se lee el archivo) |
| `optional` *(por defecto)* | Registra `info` y arranca sin extensiones de servicio | Se analiza y valida al arrancar; se niega a arrancar ante errores de sintaxis o validación | **Falla en cerrado al arrancar** |
| `required` | **Se niega a arrancar** | Se analiza y valida al arrancar; se niega a arrancar ante errores de sintaxis o validación | **Falla en cerrado al arrancar** |

## Orden de ejecución en la tubería {#pipeline-execution-order}

Las extensiones de servicio se ejecutan después de la autenticación de entrada y del RBAC declarativo estático, y antes de los guardrails de contenido y las llamadas upstream:

```text
Petición entrante HTTP / JSON-RPC
  │
  ▼
1. GatewayAuth (SPIFFE mTLS / DPoP RFC 9449 / JWTs OIDC)
  │   Rellena RequestCtx verificado (tenant, workspace, user, agent_id, scopes)
  ▼
2. AccessPolicy (`config/access_policy.toml`, en superficies MCP y A2A)
  │   Aplica reglas rápidas en proceso Deny > Allow > Default-Deny
  ▼
3. ExtensionChain (`config/extensions.toml`, según `surfaces`)
  │   • Ejecuta las entradas `[[extensions]]` aplicables en orden secuencial
  │   • El primer `Deny` o `Unavailable` detiene la cadena de inmediato
  │   • Con `allow_context_override = true` actualiza tenant / workspace / user
  ▼
4. GuardEngine (`config/guardrails.toml`: escáneres → clasificador Jev → Model Armor)
  │
  ▼
5. Proveedor upstream / servidor MCP / agente par A2A + Registro de costes
```

Cuando varias entradas `[[extensions]]` coinciden con la `surface` de una petición, se ejecutan secuencialmente en el orden declarado:

- Un veredicto `Allow` propaga cualquier enriquecimiento de contexto permitido (`tenant`, `workspace`, `user`) hacia la siguiente extensión de la cadena, los encabezados `x-synapse-*` enviados al upstream y el registro de costes.
- El primer veredicto `Deny` o `Unavailable` detiene la cadena al instante; no se invocan las extensiones posteriores ni el backend upstream.
- En los dos endpoints de listado/catálogo (`GET /mcp/servers` y `GET`/`HEAD /.well-known/a2a-agent-catalog.json`), `ExtensionChain` se ejecuta **antes** de que `AccessPolicy` filtre la lista devuelta para que `allow_context_override = true` enriquezca `tenant`, `workspace` y `user` antes del filtrado del catálogo.

## Esquema de configuración {#configuration-schema}

```toml title="config/extensions.toml"
[[extensions]]
name = "opa-agent-policy"
mode = "webhook"
url = "https://opa.internal/v1/synapse"
surfaces = ["model", "mcp", "a2a"]
timeout_ms = 1000
on_error = "deny"
allow_context_override = true
forward_headers = ["x-custom-org", "x-cost-center"]
headers = { Authorization = "Bearer ${OPA_TOKEN}" }

[[extensions]]
name = "envoy-mcp-gate"
mode = "envoy_http"
url = "http://ext-authz.internal:9001/check"
surfaces = ["mcp", "a2a"]
timeout_ms = 500
on_error = "deny"
allow_context_override = false
headers = { x-api-key = "${EXT_AUTHZ_KEY}" }
```

| Clave | Tipo | Obligatoria | Por defecto | Descripción |
| --- | --- | --- | --- | --- |
| `name` | string | Sí | — | Identificador único (`1..=128` bytes ASCII `[A-Za-z0-9._-]`, distinto de `.` y `..`). |
| `mode` | string | No | `"webhook"` | Protocolo de cable: `"webhook"` (JSON estructurado v1.0) o `"envoy_http"` (comprobación Envoy HTTP `ext_authz`). |
| `url` | string | Sí | — | Endpoint `http://` o `https://` con host no vacío y sin userinfo ni fragmento. Las redirecciones están desactivadas (`redirect::Policy::none()`). |
| `surfaces` | array of strings | Sí | — | Subconjunto no vacío de `["model", "mcp", "a2a"]` (se eliminan duplicados). |
| `timeout_ms` | integer | No | `1000` | Tiempo máximo por llamada en milisegundos (`1..=60000`). Las respuestas mayores de `256 KiB` se tratan como errores de llamada. |
| `on_error` | string | No | `"deny"` | `"deny"` (fallo en cerrado: devuelve `503` / JSON-RPC `-32002`) o `"allow"` (fallo en abierto: registra `WARN` y continúa con `outcome = "error_allow"`). |
| `allow_context_override` | boolean | No | `false` | Con `true`, permite que la extensión sobrescriba `tenant`, `workspace` y `user` en `RequestCtx`. `agent_id` y `scopes` criptográficos nunca se modifican. |
| `forward_headers` | array of strings | No | `[]` | Lista blanca (insensible a mayúsculas) de encabezados de entrada reenviados a la extensión. Rechaza credenciales y encabezados hop-by-hop al arrancar (consulta [Encabezados de salida y reenviados](#outbound-and-forwarded-headers)). |
| `headers` | table | No | `{}` | Encabezados HTTP estáticos enviados en cada llamada, con soporte para expansión `${ENV_VAR}` (`$${LITERAL}` para `${...}` literal). Redactados como `"[REDACTED]"` en `Debug`. |

## Protocolos de llamada {#callout-wire-protocols}

Cada cliente HTTP de extensión desactiva redirecciones HTTP (`redirect::Policy::none()`) y limita el cuerpo de respuesta a `256 KiB`.

### `mode = "webhook"` {#mode-webhook}

Envía `POST {url}` con `Content-Type: application/json` y un sobre JSON v1.0:

```json title="Webhook request body"
{
  "version": "1.0",
  "request_id": "0f8e5c1e-2d1b-4c7a-9a55-3f0c6f7d9b21",
  "surface": "model",
  "operation": "chat_completions",
  "method": "POST",
  "path": "/v1/chat/completions",
  "principal": {
    "tenant": "acme",
    "workspace": "ws-1",
    "user": "alice",
    "agent_id": "spiffe://prod.acme.internal/ns/finance/sa/bot",
    "scopes": ["mcp:erp:read"]
  },
  "target": {
    "route": "gemini-pro",
    "server": null,
    "tool": null,
    "agent_id": null
  },
  "headers": {
    "x-custom-org": "eng"
  }
}
```

Respuesta JSON `2xx` esperada:

```json title="Webhook response body"
{
  "allow": true,
  "reason": null,
  "context": {
    "tenant": "acme-sub",
    "workspace": "ws-override",
    "user": "alice"
  }
}
```

- `"allow": true` permite la petición. Cuando `allow_context_override = true` e incluye `"context"`, los valores no vacíos de `tenant`, `workspace` y `user` (sin caracteres de control) actualizan `RequestCtx`.
- `"allow": false` deniega la petición. Una cadena opcional `"reason"` se sanea y trunca a `256` caracteres (con respaldo en `"Request denied by service extension '<name>'"`).
- Cualquier estado HTTP distinto de `2xx`, JSON mal formado, ausencia del booleano `"allow"`, respuesta `> 256 KiB`, timeout o fallo de transporte se gestiona según `on_error`.

### `mode = "envoy_http"` {#mode-envoy-http}

Envía una petición de comprobación `POST {url}` compatible con Envoy HTTP `ext_authz` con cuerpo vacío, los `headers` estáticos, los `forward_headers` permitidos y los encabezados verificados de identidad y destino de Synapse:

| Encabezado de petición | Valor |
| --- | --- |
| `x-request-id` | ID de correlación de la petición |
| `x-forwarded-method` | Método HTTP entrante (`POST`, `GET`, `HEAD`) |
| `x-forwarded-uri` | Path de la petición entrante (por ejemplo `/mcp/erp` o `/v1/chat/completions`) |
| `x-synapse-surface` | `model`, `mcp` o `a2a` |
| `x-synapse-operation` | Operación de la superficie (consulta [Operaciones y mapeo de errores](#operations-and-error-mapping)) |
| `x-synapse-tenant` | Tenant verificado o por defecto |
| `x-synapse-workspace` | Presente cuando `ctx.workspace` no está vacío |
| `x-synapse-user` | Presente cuando `ctx.user` no está vacío |
| `x-synapse-agent-id` | Presente cuando `ctx.agent_id` verificado no está vacío |
| `x-synapse-target-route` | Ruta destino de modelo/embeddings/harness cuando aplica |
| `x-synapse-target-server` | Nombre del servidor MCP destino cuando aplica |
| `x-synapse-target-tool` | Nombre de la herramienta MCP destino en `tools/call` |
| `x-synapse-target-agent` | ID del agente A2A destino cuando aplica |

Synapse limpia los 13 encabezados propios de Synapse listados en la tabla anterior (`x-request-id`, `x-forwarded-method`, `x-forwarded-uri`, `x-synapse-{surface,operation,tenant,workspace,user,agent-id}` y `x-synapse-target-{route,server,tool,agent}`) antes de estampar sus propios valores para que ningún encabezado de entrada permitido pueda suplantar atributos ausentes (mientras que otros encabezados incluidos en `forward_headers`, como `x-forwarded-for` o `x-synapse-thread`, se reenvían).

Mapeo de estados de respuesta:

- **`200..=299`**: **Allow**. Cuando `allow_context_override = true`, los encabezados de respuesta no vacíos `x-synapse-tenant`, `x-synapse-workspace` y `x-synapse-user` actualizan `RequestCtx`.
- **`401` o `403`**: **Deny**. Usa `x-synapse-deny-reason` si está presente; si no, un cuerpo corto en texto plano (`<= 256` caracteres); y si no, `"Request denied by service extension '<name>'"`.
- **Cualquier otro estado (`4xx` / `5xx`), timeout o error de transporte**: se rige por `on_error`.

## Enriquecimiento de contexto (`allow_context_override`) {#context-enrichment}

Por defecto (`allow_context_override = false`), las extensiones actúan exclusivamente como compuertas de permiso/denegación e ignoran cualquier bloque JSON `context` o encabezado de respuesta `x-synapse-*`.

Con `allow_context_override = true`:

- Los valores no vacíos de `tenant`, `workspace` y `user` devueltos por la extensión actualizan `RequestCtx` in situ.
- Las extensiones siguientes en `ExtensionChain` reciben los valores enriquecidos de `tenant`, `workspace` y `user`.
- Las llamadas upstream de MCP y A2A estampan los encabezados enriquecidos `x-synapse-tenant`, `x-synapse-workspace` y `x-synapse-user`, y las filas del [registro de costes](../guides/cost-ledger.md) en las superficies de Modelos, MCP y A2A registran la atribución actualizada.
- Las claims criptográficas de carga de trabajo y token (`agent_id` y `scopes`) **nunca** pueden ser modificadas por una extensión.

## Encabezados de salida y reenviados {#outbound-and-forwarded-headers}

- **Autenticación de salida (`headers`)**: los valores expanden `${ENV_VAR}` a partir del entorno del proceso al arrancar (`$${LITERAL}` produce `${LITERAL}` literal). Las variables de entorno no definidas o vacías detienen el arranque de inmediato para que nunca se llame a una extensión sin autenticar. Los encabezados reservados (`x-synapse-*`, `x-forwarded-*`, `x-request-id`, `content-type`, `content-length`, `host`, `connection`, `transfer-encoding`) se rechazan en `headers`.
- **Lista blanca de encabezados entrantes (`forward_headers`)**: solo se copian de la petición del cliente los encabezados listados en `forward_headers`. Para impedir la exfiltración de credenciales, `authorization`, `proxy-authorization`, `dpop`, `cookie`, `set-cookie` y los encabezados hop-by-hop (`host`, `connection`, `transfer-encoding`, `content-length`, `keep-alive`, `te`, `trailer`, `upgrade`) se rechazan al arrancar si aparecen en `forward_headers`.

## Operaciones y mapeo de errores {#operations-and-error-mapping}

| Superficie | Endpoint | `operation` | Campos de `target` | Respuesta en denegación | Respuesta si no disponible (`on_error = "deny"`) |
| --- | --- | --- | --- | --- | --- |
| `model` | `POST /v1/chat/completions` | `chat_completions` | `route = <model>` | `403` OpenAI `forbidden` | `503` OpenAI `extension_unavailable` |
| `model` | `POST /v1/responses` | `uhp_responses` | `route = <harness \| model>` | `403` OpenAI `forbidden` | `503` OpenAI `extension_unavailable` |
| `model` | `POST /v1/embeddings` | `embeddings` | `route = <model>` | `403` OpenAI `forbidden` | `503` OpenAI `extension_unavailable` |
| `model` | `POST /v1beta\|v1\|google/models/{model}:{action}` | `<action>` | `route = <alias \| model>` | `403` Google `PERMISSION_DENIED` | `503` Google `UNAVAILABLE` (`EXTENSION_UNAVAILABLE`) |
| `model` | `POST /typesafe/v1/systemone` | `jev_passthrough` | `route = <model>` | `403` OpenAI `forbidden` | `503` OpenAI `extension_unavailable` |
| `mcp` | `GET /mcp/servers` | `list_servers` | — | `403 Forbidden` | `503 Service Unavailable` |
| `mcp` | `/mcp/{server}` (`tools/list`) | `tools/list` | `server = <server>` | JSON-RPC MCP `-32003` (`outcome = "denied"`) | JSON-RPC MCP `-32002` (`outcome = "upstream_error"`) |
| `mcp` | `/mcp/{server}` (`tools/call`) | `tools/call` | `server = <server>`, `tool = <tool>` | JSON-RPC MCP `-32003` (`outcome = "denied"`, ledger `status = "denied"`) | JSON-RPC MCP `-32002` (`outcome = "upstream_error"`, ledger `status = "error"`) |
| `a2a` | `GET`/`HEAD /.well-known/a2a-agent-catalog.json` | `catalog` | — | `403 Forbidden` | `503 Service Unavailable` |
| `a2a` | `GET`/`HEAD /a2a/agents/{id}/.well-known/agent-card.json` | `agent_card` | `agent_id = <id>` | `403 Forbidden` | `503 Service Unavailable` |
| `a2a` | `GET`/`HEAD /a2a/agents/{id}/resolve` | `resolve` | `agent_id = <id>` | `403 Forbidden` | `503 Service Unavailable` |
| `a2a` | `POST /a2a/agents/{id}` | `<jsonrpc.method>` | `agent_id = <id>` | `403` JSON-RPC `-32005` (`outcome = "denied"`, ledger `status = "denied"`) | `503` JSON-RPC `-32002` (`outcome = "blocked"`, ledger `status = "error"`) |

## Métricas y logs {#metrics-and-logs}

| Métrica | Tipo | Etiquetas | Descripción |
| --- | --- | --- | --- |
| `synapse_extension_calls_total` | Counter | `extension`, `surface`, `mode`, `outcome` | Llamadas por extensión (`outcome` es `allow`, `deny`, `error_allow` o `error_deny`). |
| `synapse_extension_call_duration_seconds` | Histogram | `extension`, `surface` | Latencia de llamada en segundos (`SECONDS_BUCKETS`). |

Los fallos de llamada emiten eventos estructurados `WARN` bajo el destino `synapse::extensions` con `extension`, `surface`, `mode`, `request_id` y `error` (sin registrar nunca credenciales estáticas de encabezados de salida).
