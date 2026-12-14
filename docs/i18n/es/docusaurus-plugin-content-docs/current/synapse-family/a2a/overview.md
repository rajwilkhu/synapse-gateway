---
sidebar_position: 1
title: synapse-a2a
description: synapse-a2a es un registro en memoria de agentes agent-to-agent (A2A) que el gateway Synapse combina con descubrimiento con URLs reescritas y un proxy de plano de datos JSON-RPC 2.0 + SSE con guardrails en su puerto de API.
---

`synapse-a2a` es un registro en memoria de agentes agent-to-agent
([A2A](https://a2a-protocol.org/)). Los servicios que alojan agentes los registran, y
`synapse-gateway` combina el registro con un proxy de plano de datos: reescribe las URLs de
descubrimiento a `{gateway}/a2a/agents/{id}` para que las URLs internas de los agentes sigan
siendo privadas, y hace de proxy del tráfico A2A JSON-RPC 2.0 y Server-Sent Events (SSE) a través
de la autenticación del gateway, el sellado de identidad verificada `x-synapse-*`, el filtrado de
guardrails de entrada y salida (`lane="a2a"`), las métricas `synapse_a2a_*` y las filas `a2a_call`
del registro de costes.

El crate de biblioteca `synapse-a2a` sigue siendo un registro ligero y un router de
descubrimiento; el proxy del plano de datos vive en `synapse-gateway`.

## Cuándo usarlo {#when-to-use-it}

Usa el registro y el proxy cuando varios hosts de agentes y varios clientes necesiten un lugar
estable y gobernado donde descubrir e invocar agentes por id, y ya ejecutes el gateway Synapse.
Los hosts de agentes se registran por HTTP en direcciones privadas del clúster o figuran en un
archivo semilla; los clientes descubren e invocan cada agente a través de la dirección de API del
gateway sin acceso directo de red a los hosts de origen.

Como el registro vive en la memoria de cada proceso del gateway, encaja con una única instancia
del gateway o con un conjunto de agentes conocido al arrancar. Consulta
[Ejecutar más de una instancia](#running-more-than-one-instance).

## Cómo encaja {#how-it-fits}

El binario del gateway sirve tanto el descubrimiento como el proxy del plano de datos. Al
arrancar crea un registro, valida cualquier `policy` de guardrails explícita por agente, siembra
el registro desde `a2a.toml` si el archivo existe, y sirve las rutas públicas de descubrimiento y
proxy en su listener de API, `SYNAPSE_ADDR` (por defecto `0.0.0.0:8080`), y las rutas de
administración en `SYNAPSE_ADMIN_ADDR` (por defecto `127.0.0.1:8081`). No hay un proceso aparte:

```text
agent host ──POST   /internal/a2a/agents────────────────▶ synapse-gateway :8081 (admin)
agent host ──DELETE /internal/a2a/agents/{id}───────────▶ same
client     ──GET    /.well-known/a2a-agent-catalog.json─▶ synapse-gateway :8080 (rewrites URLs)
client     ──GET    /a2a/agents/{id}/resolve────────────▶ same
client     ──POST   /a2a/agents/{id}────────────────────▶ same ──▶ auth + guardrails ──▶ agent host
```

| Método | Path | Propósito |
|---|---|---|
| `POST` | `/internal/a2a/agents` | [Registrar un agente](./admin-api.md). |
| `DELETE` | `/internal/a2a/agents/{id}` | [Eliminar un agente](./admin-api.md). |
| `GET` | `/.well-known/a2a-agent-catalog.json` | [Listar los agentes](./discovery.md) (reescrito a URLs del gateway). |
| `GET` | `/a2a/agents/{id}/.well-known/agent-card.json` | [La agent card de un agente](./discovery.md) (con `url` reescrita). |
| `GET` | `/a2a/agents/{id}/resolve` | [El endpoint en el gateway y la agent card de un agente](./discovery.md). |
| `POST` | `/a2a/agents/{id}` | [Hacer de proxy de llamadas A2A JSON-RPC 2.0 y SSE](./discovery.md#post-a2aagentsid). |

Los mismos endpoints aparecen junto al resto de la API del gateway en
[Registro de agentes A2A](../../reference/http-api.md#a2a-agent-registry). El descubrimiento
público y `POST /a2a/agents/{id}` quedan protegidos por `GatewayAuth` (`SYNAPSE_AUTH_MODE`); las
llamadas que pasan por el proxy sellan encabezados `x-synapse-*` verificados hacia el agente,
registran `synapse_a2a_requests_total` y `synapse_a2a_request_duration_seconds`, y escriben filas
`a2a_call` en el registro de costes.

:::warning
Los endpoints `/internal/` no tienen autenticación. Mantén `SYNAPSE_ADMIN_ADDR` accesible solo
para los servicios que registran agentes; consulta [Los endpoints de administración de A2A
están abiertos](../../operating/security.md#the-a2a-admin-endpoints-are-open).
:::

## Ejecutar más de una instancia {#running-more-than-one-instance}

Cada proceso del gateway tiene su propio registro, y no se persiste nada. Un agente registrado a
través de la API de administración solo existe en la instancia que recibió la llamada, y todos
los registros se pierden al reiniciar. Detrás de un balanceador de carga, los clientes verían un
catálogo distinto según la instancia que respondiera.

Para mantener las instancias coherentes, enumera los agentes compartidos en
[`a2a.toml`](./static-seed.md), de modo que todas las instancias siembren el mismo catálogo al
arrancar, y bloquea los endpoints de administración. Consulta también
[Limitaciones](../../reference/limitations-roadmap.md#operations).

## Usar el crate {#using-the-crate}

`synapse-a2a` también es una biblioteca. Para servir el registro desde tu propia aplicación
axum, consulta [API del crate](./crate-api.md).
