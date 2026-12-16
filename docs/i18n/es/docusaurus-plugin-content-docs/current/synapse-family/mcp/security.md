---
sidebar_position: 4
title: Seguridad de MCP
description: Controles de seguridad de MCP en synapse-gateway (GatewayAuth, vinculación de propiedad de Mcp-Session-Id, RBAC, GuardLane::Mcp, aislamiento de credenciales) y en synapse-mcp independiente.
---

MCP se sitúa en una frontera de confianza crítica: agentes o código en sandbox a un lado, y
servidores privados de herramientas MCP, credenciales de API de backend y datos de tenants al
otro. Synapse ofrece controles en capas según ejecutes el plano de datos multitenant de
**`synapse-gateway`** o integres **`synapse-mcp`** de forma independiente en loopback.

## Autenticación de entrada y propiedad de `Mcp-Session-Id` (`synapse-gateway`) {#gateway-auth-and-session-binding}

Cuando los sirve `synapse-gateway`, `GET /mcp/servers` y `ANY /mcp/{server}` quedan detrás de
`GatewayAuth` (`SYNAPSE_AUTH_MODE=disabled|permissive|strict`):

- **Verificación zero-trust del cliente (`SYNAPSE_AUTH_MODE=strict`):** los clientes se
  autentican mediante SPIFFE X.509-SVID mTLS + tokens de acceso STS RFC 8693 / DPoP RFC 9449 o
  JWTs OIDC verificados. Los encabezados `x-synapse-*` falsificados y los scopes OAuth no
  verificados se rechazan o sobrescriben.
- **Compuerta RBAC en la frontera HTTP antes de asignar sesión:** cuando
  [`access_policy.toml`](../../configuration/access-policy.md) está activa, `synapse-gateway`
  evalúa el RBAC a nivel de servidor **antes** de tocar `StreamableHttpService` o
  `LocalSessionManager`, esté o no registrado `{server}`. Los clientes no autorizados no pueden
  asignar sesiones, abrir streams SSE ni enumerar nombres de servidores registrados.
- **Vinculación de propiedad `(server, principal)` de `Mcp-Session-Id`:** cada `Mcp-Session-Id`
  establecido se vincula a `(server, tenant, workspace, user, agent_id, scopes)` en una tabla LRU
  acotada de 1024 sesiones. Si otro tenant, usuario, agente o conjunto de scopes —o una petición
  a otra ruta `/mcp/{other}`— reutiliza un `Mcp-Session-Id` existente en `POST`, `GET` o
  `DELETE`, el gateway lo rechaza de inmediato con `403 Forbidden`.
- **Guardrails de contenido en línea (`GuardLane::Mcp`):** cada `tools/call` revisa los
  `arguments` de entrada y las hojas de salida `Text`, `EmbeddedResource`, `ResourceLink` y
  `structured_content` bajo la política de `guardrails.toml` configurada para el servidor
  (`"default"` por defecto), enmascarando PII/secretos in situ o bloqueando con el error JSON-RPC
  `-32001` (`-32002` cuando un clasificador fail-closed no está disponible).

## Aislamiento de credenciales de salida {#outbound-credential-isolation}

Las URLs de los servidores MCP upstream y sus `headers` (por ejemplo
`Authorization: Bearer ${GITHUB_MCP_TOKEN}` en `config/mcp.toml`) permanecen estrictamente dentro
del gateway:

- `GET /mcp/servers` reescribe cada `endpoint_url` a `{gateway}/mcp/{server}` y omite `headers` y
  `policy`.
- `RegisteredUpstream`, `McpRegistration`, `McpSeedServer`, `RegisterServerRequest` y la clave
  `PoolKey` del pool de clientes redactan siempre los valores de los encabezados como
  `"[REDACTED]"` en `Debug`, y los errores de validación informan únicamente del nombre del
  encabezado, nunca del valor secreto.

## Listener de loopback independiente (`synapse-mcp`) {#listen-on-loopback-only}

Al integrar `synapse-mcp::mcp_gateway_router` de forma independiente sin `GatewayAuth`, enlaza el
router a `127.0.0.1` o `::1` para que solo los procesos del mismo host, contenedor o pod puedan
alcanzarlo.

## Tratamiento del encabezado `Host` {#host-header-check}

- **`synapse-mcp` independiente (`mcp_gateway_router`):** mantiene activada la protección contra
  DNS rebinding de `rmcp`. Las peticiones cuyo encabezado `Host` no sea `localhost`, `127.0.0.1`
  o `::1` (en cualquier puerto) se rechazan con `403 Forbidden`, evitando ataques de DNS
  rebinding desde navegadores contra un listener de loopback.
- **`synapse-gateway` (`/mcp/{server}`):** desactiva el filtro de host exclusivo de loopback de
  `rmcp` para admitir Services de clúster y nombres de host de ingress, apoyándose en su lugar en
  `GatewayAuth` (validación estricta de autoridad `Host` / URI / `htu` de DPoP) y
  `SYNAPSE_PUBLIC_URL`.

## La identidad falla de forma cerrada {#identity-fails-closed}

- En **`synapse-gateway`**, los encabezados `Authorization`, `DPoP` y `x-synapse-*` enviados por
  el cliente nunca se reenvían al upstream; solo se sellan los `headers` configurados del
  servidor junto con los encabezados `x-synapse-*` verificados en las conexiones del pool.
- En **`synapse-mcp` independiente**, una llamada cuyas claves `required` del `ContextStore` no
  estén todas fijadas se rechaza antes de contactar con ningún upstream. Consulta
  [Inyección de identidad](./identity-injection.md).

## Superficies de control de administración {#unauthenticated-control-surfaces}

`POST /internal/mcp/servers` y `DELETE /internal/mcp/servers/{name}` en un `SYNAPSE_ADMIN_ADDR`
dedicado (`127.0.0.1:8081` por defecto) o en un listener de administración independiente no
tienen autenticación propia (`SYNAPSE_ADMIN_ADDR=shared` las sitúa detrás de `GatewayAuth` en el
puerto principal). Mantén los listeners de administración dedicados en loopback o en una red
exclusiva del plano de control aislada de cargas de trabajo no confiables.

## Qué revelan los errores {#what-errors-reveal}

- **Denegaciones RBAC (`synapse-gateway`):** devuelven JSON-RPC `-32003` (`"Access denied to MCP server '<server>'"` o `"Access denied for tool '<tool>' on MCP server '<server>'"`), de forma uniforme esté o no registrado `<server>`.
- **Servidores desconocidos o caducados:** devuelven JSON-RPC `-32004` (`"Unknown or expired MCP server '<name>'"`) en `synapse-gateway`, o `unknown or expired mcp server '<name>'` en `synapse-mcp` independiente.
- **Fallos de transporte, conexión o timeout con el upstream:** registran un aviso interno en el log y devuelven al cliente únicamente el mensaje genérico `upstream MCP server unavailable` (o `upstream MCP call timed out` en `synapse-mcp` independiente), sin filtrar nunca las URLs privadas del upstream. Las conexiones y llamadas RPC al upstream están acotadas por `SYNAPSE_REQUEST_TIMEOUT_SECS` (`120s` por defecto) en `synapse-gateway` y a `30s` en `synapse-mcp` independiente.
- **Errores MCP de aplicación devueltos por el upstream:** un `McpError` devuelto por `call_tool` en una conexión ya establecida se reenvía al cliente; asegúrate de que los servidores MCP upstream no incluyan secretos en los mensajes de error de sus herramientas.

## Relacionado {#related}

- [Política de acceso (RBAC)](../../configuration/access-policy.md) para `config/access_policy.toml`.
- [Seguridad](../../operating/security.md) para el endurecimiento general del gateway.
- [Listeners y endpoints](../proxy/listeners-and-endpoints.md) para el listener de administración de `synapse-proxy`.
