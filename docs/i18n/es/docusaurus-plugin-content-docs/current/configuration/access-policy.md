---
sidebar_position: 6
title: Política de acceso (RBAC)
description: Referencia de access_policy.toml — control de acceso basado en roles (RBAC) de mínimo privilegio y denegación por defecto para servidores/herramientas MCP y agentes pares A2A según cargas SPIFFE, tenants, usuarios y scopes OAuth 2.0.
---

`access_policy.toml` define el control de acceso basado en roles (RBAC) de mínimo privilegio y denegación por defecto tanto en la superficie **Agente-a-Herramienta (`MCP`)** como en **Agente-a-Agente (`A2A`)** dentro de `synapse-gateway`. Cuando está activo, los clientes solo pueden descubrir e invocar los servidores MCP, las herramientas MCP individuales y los agentes pares A2A concedidos explícitamente a su identidad verificada, tenant, usuario y scopes OAuth 2.0.

El gateway lee la política desde `SYNAPSE_ACCESS_POLICY_PATH` (por defecto `config/access_policy.toml`) al arrancar según `SYNAPSE_ACCESS_POLICY_MODE` (por defecto `optional`). `access_policy.toml` usa `deny_unknown_fields`, por lo que claves desconocidas, listas de patrones vacías o patrones SPIFFE mal formados provocan un fallo inmediato al arrancar en lugar de ignorarse en silencio.

## Modos de aplicación {#enforcement-modes}

`SYNAPSE_ACCESS_POLICY_MODE` controla cómo carga y aplica el gateway `SYNAPSE_ACCESS_POLICY_PATH`:

| Modo | Archivo ausente al arrancar | Archivo presente al arrancar | Comportamiento en ejecución |
| --- | --- | --- | --- |
| `disabled` | Permitido (no se lee el archivo) | Se ignora | Permisivo (`is_enforcing() == false`): todos los clientes autenticados pueden descubrir e invocar los servidores/herramientas MCP y agentes A2A registrados |
| `optional` *(por defecto)* | Registra `info` y arranca en modo permisivo | Se analiza y valida al arrancar; se niega a arrancar si hay errores de sintaxis o validación | Permisivo cuando no existe (preserva la compatibilidad hacia atrás); **denegación estricta por defecto** cuando el archivo existe |
| `required` | Se niega a arrancar | Se analiza y valida al arrancar; se niega a arrancar si hay errores de sintaxis o validación | **Denegación estricta por defecto** (`Deny > Allow > Default-Deny`); un archivo vacío (`rules = []`) deniega todo acceso MCP y A2A |

Combina `SYNAPSE_ACCESS_POLICY_MODE=required` con `SYNAPSE_AUTH_MODE=strict` en producción para que los atributos del principal (`agent_id`, `tenant`, `user`, `scopes`) provengan exclusivamente de SVIDs SPIFFE mTLS, tokens STS RFC 8693 / DPoP RFC 9449 o JWTs OIDC verificados criptográficamente.

## Orden de evaluación {#evaluation-order}

Cuando una `AccessPolicy` está activa (`is_enforcing() == true`), cada comprobación de descubrimiento e invocación se evalúa con precedencia estricta **`Deny > Allow > Default-Deny`** sobre todas las entradas `[[rules]]` cuyos selectores de principal coincidan con el cliente:

1. **`deny` explícito gana primero**: si **cualquier** regla coincidente con `effect = "deny"` cubre la herramienta MCP o el agente A2A objetivo, el acceso se **deniega** de inmediato sin importar el orden de las reglas ni reglas `allow` más amplias.
2. **`allow` explícito**: en caso contrario, si **al menos una** regla coincidente con `effect = "allow"` cubre el objetivo, el acceso se **permite**.
3. **Denegación por defecto**: en cualquier otro caso, el acceso se **deniega**.

El orden de las reglas en `access_policy.toml` no altera la precedencia: una regla `effect = "deny"` específica colocada en cualquier parte del archivo prevalece siempre sobre una regla `effect = "allow"` más general.

## Esquema de reglas {#rule-schema}

```toml title="config/access_policy.toml"
[[rules]]
name = "finance-agents-to-erp-and-invoice-a2a"
effect = "allow" # "allow" (por defecto) o "deny"

# Selectores de principal (AND entre los campos definidos; omite un campo para aceptar cualquier cliente)
agents = ["spiffe://prod.acme.internal/ns/finance/sa/*"]
tenants = ["acme"]
users = ["*"]
scopes = ["mcp:erp:read"]

# Objetivos de recurso (se requiere al menos uno de `mcp` o `a2a_agents` por regla)
mcp = [
  { server = "erp", tools = ["get_*", "list_*"] },
]
a2a_agents = ["invoice-agent", "ghg-*"]

[[rules]]
name = "platform-admins-readonly-github"
effect = "allow"
agents = ["*"]
tenants = ["acme", "globex-*"]
scopes = ["mcp:github:*"]
mcp = [
  { server = "github", tools = ["search_*", "get_*", "list_*"] },
]

[[rules]]
name = "block-destructive-tools-everywhere"
effect = "deny"
mcp = [
  { server = "*", tools = ["delete_*", "drop_*", "destroy_*"] },
]
```

### Selectores de principal {#principal-matchers}

Una regla coincide con un cliente solo cuando **todos** los campos de principal presentes en la regla coinciden (**AND** entre campos). Dentro de la lista de cada campo basta con que coincida un solo patrón (**OR** dentro de la lista). Omite por completo un campo de principal cuando la regla deba aplicarse con independencia de ese atributo: las listas vacías como `agents = []` o `scopes = []` se rechazan al arrancar para que una lista accidentalmente vacía nunca amplíe el acceso.

| Campo | Tipo | Origen en `RequestCtx` | Semántica de coincidencia |
| --- | --- | --- | --- |
| `agents` | `string[]` | `ctx.agent_id` (SVID X.509 SPIFFE verificado del par o claim `act.sub` del JWT) | Requiere un `agent_id` no vacío. Acepta `"*"` (cualquier `agent_id` no vacío; si lleva prefijo `spiffe:`, debe seguir siendo un ID SPIFFE canónico), `"spiffe://<trust-domain>"` (raíz exacta del dominio de confianza) o `"spiffe://<trust-domain>/<path-glob>"`. El dominio de confianza se comprueba de forma **exacta** antes de evaluar el glob de la ruta de carga (`*` coincide dentro de segmentos no vacíos y rechaza `.` y `..`), de modo que `"spiffe://a/*"` nunca coincide con `"spiffe://ab/x"`. |
| `tenants` | `string[]` | `tenant` resuelto (`ctx.tenant`, o `SYNAPSE_DEFAULT_TENANT`) | Glob con comodín `*` no vacío (`*` coincide con cero o más caracteres), p. ej. `"acme"` o `"org-*"`. |
| `users` | `string[]` | `ctx.user` (`sub` verificado del JWT, o `x-synapse-user` cuando `SYNAPSE_AUTH_MODE=disabled`) | Requiere un `ctx.user` no vacío que coincida con al menos un glob (`*`). |
| `scopes` | `string[]` | `ctx.scopes` (claims OAuth 2.0 `scope` / `scopes` verificados de tokens STS, DPoP o JWT OIDC) | El cliente debe poseer al menos un scope verificado que coincida con un glob (`*`), p. ej. `"mcp:erp:*"`. Las peticiones no autenticadas o basadas solo en cabeceras tienen siempre `scopes` vacío: las cabeceras HTTP del cliente nunca pueden suplantar scopes OAuth. |

### Objetivos de recurso {#resource-targets}

Cada entrada `[[rules]]` debe declarar al menos un objetivo `mcp` o `a2a_agents` no vacío (o ambos):

- **`mcp`**: lista de tablas `{ server = "<glob>", tools = ["<glob>", ...] }`. Tanto `server` como `tools` son obligatorios y no pueden estar vacíos; `*` coincide con cero o más caracteres en nombres de servidor y de herramienta.
- **`a2a_agents`**: lista no vacía de globs de ID de agente (`*` coincide con cero o más caracteres), p. ej. `["invoice-agent", "ghg-*"]`.

Consulta [`configuration-keys.md`](../reference/configuration-keys.md#access_policytoml) para ver la tabla completa de claves.

## Filtrado de descubrimiento y antienumeración {#discovery-filtering-and-anti-enumeration}

Cuando `AccessPolicy` está activa, los endpoints de descubrimiento filtran los inventarios a lo que el cliente tiene permitido usar y evitan revelar si existen objetivos no autorizados:

- **`GET /mcp/servers`**: devuelve únicamente los servidores MCP registrados donde `allows_mcp_server` es `true`, es decir, donde al menos una regla coincidente con `effect = "allow"` concede herramientas en ese servidor y ninguna regla coincidente con `effect = "deny"` bloquea todas las herramientas del servidor (`tools = ["*"]`). Cada `endpoint_url` devuelto se reescribe a `{gateway}/mcp/{server}` para que las URLs upstream privadas y las cabeceras de backend permanezcan ocultas.
- **Frontera HTTP `ANY /mcp/{server}`**: la comprobación RBAC a nivel de servidor se ejecuta **antes** de asignar un `Mcp-Session-Id` o abrir un stream SSE, esté o no registrado `{server}` en `McpRegistry`. Las peticiones JSON-RPC `POST` denegadas reciben `-32003` (`"Access denied to MCP server '<server>'"`) y las peticiones `GET`/`DELETE` denegadas reciben `403 Forbidden`, evitando la enumeración de nombres de servidor y el agotamiento de sesiones sin autorización.
- **`tools/list` en `/mcp/{server}`**: tras comprobar `allows_mcp_server`, el gateway obtiene la lista de herramientas del servidor upstream y conserva únicamente las herramientas donde `allows_mcp_tool` es `true` (de modo que las herramientas bloqueadas por una regla `deny`, como `delete_*`, se ocultan en `tools/list` además de bloquearse en `tools/call`).
- **`GET /.well-known/a2a-agent-catalog.json`**: filtra el array `agents` del catálogo a las entradas donde `allows_a2a_agent` es `true`.
- **`GET` / `HEAD` `/a2a/agents/{id}/resolve` y `/a2a/agents/{id}/.well-known/agent-card.json`**: evalúa `allows_a2a_agent` **antes** de consultar `A2aRegistry` y devuelve `403 Forbidden` de forma uniforme para IDs de agente no autorizados, impidiendo enumerar agentes registrados frente a no registrados.

## Códigos de error de invocación {#invocation-error-codes}

| Superficie | Endpoint / Método | Estado HTTP | Código JSON-RPC | Mensaje |
| --- | --- | --- | --- | --- |
| Compuerta de servidor MCP | `POST /mcp/{server}` (cualquier petición JSON-RPC cuando se deniega el servidor) | `200 OK` (sobre de error JSON-RPC) | `-32003` | `"Access denied to MCP server '<server>'"` |
| Compuerta de sesión / stream MCP | `GET` o `DELETE /mcp/{server}` (servidor denegado o `Mcp-Session-Id` perteneciente a otro `(server, principal)`) | `403 Forbidden` | — | Cuerpo vacío |
| Compuerta de herramientas MCP | `POST /mcp/{server}` (`tools/list` cuando se deniega el servidor) | `200 OK` (error JSON-RPC MCP) | `-32003` | `"Access denied to MCP server '<server>'"` |
| Compuerta de herramientas MCP | `POST /mcp/{server}` (`tools/call` cuando se deniega la herramienta) | `200 OK` (error JSON-RPC MCP) | `-32003` | `"Access denied for tool '<tool>' on MCP server '<server>'"` |
| Descubrimiento A2A | `GET` / `HEAD` `/a2a/agents/{id}/resolve`, `/.well-known/agent-card.json` | `403 Forbidden` | — | Cuerpo vacío |
| Invocación A2A | `POST /a2a/agents/{id}` | `403 Forbidden` | `-32005` | `"Access to A2A agent '<id>' denied by policy"` |

Las peticiones `tools/call` y `POST /a2a/agents/{id}` denegadas se cierran en seco dentro del gateway sin abrir ni reutilizar ninguna conexión upstream.

## Métricas y libro mayor de costes {#metrics-and-cost-ledger}

Cuando `AccessPolicy` está activa (`is_enforcing() == true`), cada evaluación de política registra:

- **`synapse_rbac_decisions_total{surface, effect}`** — contador con `surface = "mcp" | "a2a"` y `effect = "allow" | "deny"`.
- **Contadores de peticiones por superficie** — las llamadas MCP denegadas incrementan `synapse_mcp_requests_total{server, tool, outcome="denied"}` (`tool = "_list"` para `tools/list`), y las llamadas A2A denegadas incrementan `synapse_a2a_requests_total{agent, method, mode, outcome="denied"}`.
- **Filas del libro mayor de auditoría** — las llamadas `tools/call` denegadas escriben un `UsageEntry` con `provider = "mcp"`, `model = "<server>/<tool>"`, `route = "mcp:<server>"`, `lane = "mcp"`, `op = "mcp_call"` y `status = "denied"`. Las peticiones `POST /a2a/agents/{id}` denegadas escriben un `UsageEntry` con `provider = "a2a"`, `model = "<id>"`, `route = "a2a:<id>"`, `lane = "a2a"`, `op = "a2a_call"` y `status = "denied"`.

Consulta el [Catálogo de métricas](../reference/metrics-catalogue.md#access-policy-rbac) y el [Libro mayor de costes](../guides/cost-ledger.md) para ver los esquemas completos.
