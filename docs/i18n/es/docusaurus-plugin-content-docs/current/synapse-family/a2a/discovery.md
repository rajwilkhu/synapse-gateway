---
sidebar_position: 4
title: Descubrimiento y proxy
description: Descubre agentes A2A registrados con URLs reescritas hacia el gateway y filtrado RBAC, e invócalos mediante POST /a2a/agents/{id} con autenticación, sellado de identidad, RBAC y filtrado de guardrails.
---

Los clientes usan tres endpoints públicos de solo lectura en el puerto de API del gateway para
descubrir agentes, y un endpoint de plano de datos (`POST /a2a/agents/{id}`) para invocarlos. Las
cuatro rutas quedan protegidas por `GatewayAuth` (`SYNAPSE_AUTH_MODE`) y el RBAC opcional de
denegación por defecto ([`access_policy.toml`](../../configuration/access-policy.md),
`SYNAPSE_ACCESS_POLICY_MODE`).

Cuando los sirve `synapse-gateway`, los tres endpoints de descubrimiento reescriben cada URL
anunciada para que los SDK estándar de A2A enruten las tareas automáticamente a través del
gateway mientras los orígenes privados nunca salen del gateway:

- `endpoint_url` pasa a ser `{gateway}/a2a/agents/{id}`
- `card_url` pasa a ser `{gateway}/a2a/agents/{id}/.well-known/agent-card.json`
- `card["url"]` (cuando `card` es un objeto JSON) pasa a ser `{gateway}/a2a/agents/{id}`

`{gateway}` se toma de `SYNAPSE_PUBLIC_URL` cuando está configurada; en caso contrario se deriva
en cada petición a partir del encabezado `Host` validado (rechazando encabezados `Host` mal
formados o duplicados con `400 Bad Request`) y del esquema del listener (`https` en el listener
mTLS/TLS, `http` en TCP sin cifrar).

## `GET /.well-known/a2a-agent-catalog.json` {#get-well-knowna2a-agent-catalogjson}

Lista todos los agentes no caducados que el cliente está autorizado a descubrir (cuando
[`access_policy.toml`](../../configuration/access-policy.md) está activa, las entradas donde
`allows_a2a_agent` es `false` se filtran automáticamente):

```json
{
  "version": "1.0",
  "agents": [
    {
      "id": "invoice-agent",
      "name": "Invoice agent",
      "description": "Extracts line items from invoices",
      "card_url": "https://gateway.example.com/a2a/agents/invoice-agent/.well-known/agent-card.json",
      "endpoint_url": "https://gateway.example.com/a2a/agents/invoice-agent",
      "tags": ["finance"]
    }
  ]
}
```

`version` siempre es `"1.0"`. El catálogo no incluye las agent cards ni los nombres internos de
`policy`, y el orden de `agents` no está definido, así que ordénalo tú si lo muestras.

## `GET /a2a/agents/{id}/.well-known/agent-card.json` {#get-a2aagentsidwell-knownagent-cardjson}

Devuelve la agent card del agente tal como se registró u obtuvo al arrancar, con el campo `"url"`
de nivel superior reescrito al endpoint de proxy del gateway:

```json
{
  "name": "Invoice agent",
  "description": "Extracts line items from invoices",
  "url": "https://gateway.example.com/a2a/agents/invoice-agent",
  "version": "1.0",
  "skills": []
}
```

Cuando [`access_policy.toml`](../../configuration/access-policy.md) está activa, `GET` y `HEAD`
comprueban `allows_a2a_agent` **antes** de consultar `A2aRegistry`, devolviendo `403 Forbidden`
con cuerpo vacío (e incrementando `synapse_rbac_decisions_total{surface="a2a", effect="deny"}`)
para los principales no autorizados, evitando así enumerar IDs de agentes registrados. Para
clientes autorizados, devuelve `404` con el cuerpo vacío si el id es desconocido o ha caducado.

## `GET /a2a/agents/{id}/resolve` {#get-a2aagentsidresolve}

Devuelve el endpoint de proxy del gateway al que llamar, con la agent card reescrita, en una sola
petición:

```json
{
  "id": "invoice-agent",
  "endpoint_url": "https://gateway.example.com/a2a/agents/invoice-agent",
  "card_url": "https://gateway.example.com/a2a/agents/invoice-agent/.well-known/agent-card.json",
  "card": {
    "name": "Invoice agent",
    "description": "Extracts line items from invoices",
    "url": "https://gateway.example.com/a2a/agents/invoice-agent",
    "version": "1.0",
    "skills": []
  }
}
```

Cuando [`access_policy.toml`](../../configuration/access-policy.md) está activa, `GET` y `HEAD`
devuelven `403 Forbidden` con cuerpo vacío para principales no autorizados (sin revelar si `{id}`
está registrado). Para clientes autorizados, devuelve `404` con el cuerpo vacío si el id es
desconocido o ha caducado.

## `POST /a2a/agents/{id}` {#post-a2aagentsid}

Reenvía una única petición JSON-RPC 2.0 al `endpoint_url` privado del agente registrado,
gestionando tanto respuestas JSON unarias (`message/send`, `tasks/send`, `tasks/get`,
`tasks/cancel` y métodos personalizados) como flujos Server-Sent Events (`text/event-stream`)
(`message/stream`, `tasks/sendSubscribe`, `tasks/resubscribe` o cualquier petición con
`Accept: text/event-stream`).

- **Sobre y límites:** el cuerpo debe ser un único objeto JSON-RPC 2.0 (`"jsonrpc": "2.0"`,
  `"method"` no vacío de hasta 128 bytes, `"id"` opcional de tipo string, número o null,
  `"params"` opcional de tipo objeto, array o null y ninguna otra clave de nivel superior). Los
  cuerpos de petición y respuesta unaria tienen un límite de `16 MiB`; cada trama SSE individual
  tiene un límite de `4 MiB` con un tiempo máximo total de stream de `3600s`. Nunca se siguen
  redirecciones HTTP del agente de origen.
- **RBAC de denegación por defecto (`access_policy.toml`):** cuando está activa,
  `allows_a2a_agent` se ejecuta **antes** de consultar `A2aRegistry` o contactar con el upstream.
  Las llamadas denegadas registran `synapse_rbac_decisions_total{surface="a2a", effect="deny"}`,
  `synapse_a2a_requests_total{..., outcome="denied"}` y una fila en el libro mayor de costes con
  `op = "a2a_call"` y `status = "denied"`, y devuelven HTTP `403 Forbidden` con el error JSON-RPC
  `-32005` (`"Access to A2A agent '<id>' denied by policy"`).
- **Encabezados de identidad verificada:** antes de reenviar la petición se eliminan los
  encabezados entrantes `Authorization`, `DPoP`, `Cookie`, los encabezados salto a salto
  (hop-by-hop) y cualquier `x-synapse-*` enviado por el cliente. El gateway sella encabezados
  verificados a partir del contexto autenticado: `x-request-id`, `x-synapse-tenant` y (cuando
  están presentes) `x-synapse-workspace`, `x-synapse-user` y `x-synapse-agent-id`.
- **Filtrado de guardrails de entrada y salida (`lane="a2a"`):** cada agente se revisa bajo su
  `policy` configurada, o `"default"` si no tiene ninguna:
  - **Entrada (`scanners` + `classifier`):** revisa las hojas de texto y datos estructurados en
    `params.message.parts` (`TextPart` y `DataPart`), `metadata` y parámetros personalizados,
    omitiendo campos multimedia codificados y métodos de control de solo lectura (`tasks/get`,
    `tasks/cancel`, `tasks/resubscribe`, `tasks/pushNotificationConfig/{get,list,delete}` y
    `agent/authenticatedExtendedCard`). El enmascaramiento (`mask`) reescribe las coincidencias
    in situ antes de reenviar y añade `x-synapse-guard: masked` a la respuesta. Un bloqueo detiene
    la llamada antes de contactar con el agente y devuelve HTTP `400` con
    `x-synapse-guard: blocked` y el error JSON-RPC `-32001`.
  - **Salida (`output_scanners`):** revisa los mensajes del agente y las partes de artefactos
    (`TextPart` y `DataPart`) tanto en `result` unarios como en cada trama SSE, omitiendo los
    turnos `"user"` repetidos en `result.history`. El enmascaramiento reescribe el JSON o la
    línea `data:` de SSE in situ y añade `x-synapse-guard: masked` (en respuestas unarias, o en
    streams cuya entrada también fue enmascarada). Un bloqueo en una respuesta unaria devuelve
    HTTP `200` con `x-synapse-guard: blocked` y un error JSON-RPC `-32001`; en un stream SSE
    emite un evento terminal JSON-RPC `-32001` y cierra el stream.

Respuestas de error JSON-RPC 2.0 generadas por el gateway en `POST /a2a/agents/{id}`:

| Estado HTTP | `code` JSON-RPC | Cuándo |
|---|---|---|
| `400 Bad Request` | `-32700` | JSON mal formado (`Parse error`). |
| `400 Bad Request` | `-32600` | Segmento de path `{id}` no válido, o sobre JSON-RPC 2.0 de petición única no válido (como un array por lotes, falta de `"jsonrpc": "2.0"`, `id`/`method`/`params` no válidos o campos desconocidos de nivel superior). |
| `413 Payload Too Large` | `-32600` | El cuerpo de la petición supera `16 MiB`. |
| `403 Forbidden` | `-32005` | `access_policy.toml` denegó el acceso del cliente a `{id}` (`"Access to A2A agent '<id>' denied by policy"`). |
| `404 Not Found` | `-32004` | El `id` del agente es desconocido o ha caducado. |
| `400 Bad Request` | `-32001` | La política de guardrails de entrada bloqueó la petición (`x-synapse-guard: blocked`). |
| `200 OK` / evento SSE | `-32001` | La política de guardrails de salida bloqueó una respuesta unaria (`200 OK` + `x-synapse-guard: blocked`) o una respuesta en streaming (trama SSE terminal `-32001`). |
| `503 Service Unavailable` | `-32002` | Clasificador de guardrails no disponible con `on_error = "block"`. |
| `502 Bad Gateway` / evento SSE | `-32003` | Agente de origen inalcanzable, respuesta unaria superior a `16 MiB` o trama SSE superior a `4 MiB` (trama SSE terminal `-32003`). |

Ejemplo de respuesta de error por política de contenido (`-32001`):

```json
{
  "jsonrpc": "2.0",
  "id": "req-1",
  "error": {
    "code": -32001,
    "message": "Request blocked by content policy 'default'",
    "data": {
      "type": "content_policy_violation",
      "policy": "default",
      "scanners": ["prompt_injection"],
      "patterns": []
    }
  }
}
```

Cada llamada que pasa por el proxy registra `synapse_a2a_requests_total` y
`synapse_a2a_request_duration_seconds` (consulta el
[Catálogo de métricas](../../reference/metrics-catalogue.md#a2a)) y escribe una fila en el
registro de costes con `provider = "a2a"`, `model = <id>`, `route = "a2a:<id>"`, `lane = "a2a"` y
`op = "a2a_call"`.

## Caducidad {#expiry}

Un agente registrado con `ttl_seconds` desaparece del descubrimiento y de `POST /a2a/agents/{id}`
una vez transcurrido ese número de segundos desde su registro. La caducidad se comprueba cuando se
llama a un endpoint, así que no hay limpieza en segundo plano ni retraso: la primera petición tras
el plazo ya no ve el agente.

Para mantener listado un agente con un tiempo de vida, haz que su host lo vuelva a registrar
antes del plazo. Como el registro de agentes sigue la regla «gana el primero que escribe», el
host debe hacer `DELETE` del agente y después `POST`, y el agente no aparece en el catálogo entre
las dos llamadas; consulta [Ids duplicados](./admin-api.md#duplicate-ids).
