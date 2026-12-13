---
sidebar_position: 3
title: API de administración
description: Registra y elimina agentes A2A en tiempo de ejecución a través de los endpoints /internal/a2a del gateway.
---

Los hosts de agentes usan la API de administración para añadir sus agentes al registro cuando
arrancan y para eliminarlos cuando se detienen. Los endpoints están en el listener de
administración, `SYNAPSE_ADMIN_ADDR` (por defecto `127.0.0.1:8081`); con `shared` están en el
puerto de la API.

:::warning
Los endpoints de administración no tienen autenticación. Cualquiera que pueda alcanzarlos puede
eliminar un agente y registrar otro endpoint bajo su id. Permite `/internal/` solo desde los
servicios que registran agentes; consulta
[Los endpoints de administración de A2A están abiertos](../../operating/security.md#the-a2a-admin-endpoints-are-open).
:::

## `POST /internal/a2a/agents` {#post-internala2aagents}

Registra un agente si su id todavía no está registrado.

```bash
curl -s -X POST localhost:8081/internal/a2a/agents \
  -H 'Content-Type: application/json' \
  -d @agent.json
```

```json
{
  "id": "invoice-agent",
  "name": "Invoice agent",
  "description": "Extracts line items from invoices",
  "endpoint_url": "http://invoice-svc.internal:8000/a2a",
  "card_url": "http://invoice-svc.internal:8000/.well-known/agent-card.json",
  "tags": ["finance"],
  "card": {
    "name": "Invoice agent",
    "description": "Extracts line items from invoices",
    "url": "http://invoice-svc.internal:8000/a2a",
    "version": "1.0",
    "skills": []
  },
  "ttl_seconds": 3600,
  "policy": "strict-pii"
}
```

| Campo | Tipo | Obligatorio | Descripción |
|---|---|---|---|
| `id` | string | Sí | Clave en el registro, usada en `/a2a/agents/{id}/...` (`1..=128` caracteres `[A-Za-z0-9._-]`, distinto de `.` y `..`). |
| `name` | string | Sí | Nombre visible en el catálogo. |
| `description` | string | Sí | Resumen breve en el catálogo. |
| `endpoint_url` | string | Sí | URL absoluta privada o de origen en la que el agente sirve A2A JSON-RPC. |
| `card_url` | string | Sí | URL de origen de la agent card del agente (reescrita en las respuestas de descubrimiento del gateway). |
| `tags` | array of strings | Sí | Etiquetas libres; envía `[]` si no hay ninguna. |
| `card` | any JSON | Sí | La agent card (servida por el gateway con el campo `"url"` de nivel superior reescrito a `{gateway}/a2a/agents/{id}`). |
| `ttl_seconds` | integer | No | Segundos hasta que el agente caduca. Omítelo para que no caduque. |
| `policy` | string | No | Nombre de la política de guardrails de `guardrails.toml` para `POST /a2a/agents/{id}`. Omítelo para usar `"default"`. |

El gateway guarda el registro sin descargar `card_url` ni comprobar que la agent card coincida
con los demás campos. Mantén `card` como una agent card A2A válida: el descubrimiento público la
devuelve tal como se guardó salvo por reescribir su campo `"url"` de nivel superior a la URL de
proxy del gateway, y nunca expone `policy` ni el `endpoint_url` de origen.

Devuelve `204 No Content`. Si `id` incumple las reglas de longitud o caracteres (`1..=128`
caracteres ASCII `[A-Za-z0-9._-]`, excluyendo `.` y `..`), el endpoint devuelve `400 Bad Request`
sin modificar el registro. Un cuerpo que no es JSON, o al que le falta un campo obligatorio, lo
rechaza el parser JSON con un estado `4xx` antes de registrar nada.

### Ids duplicados {#duplicate-ids}

El registro sigue la regla gana el primero que escribe (first-writer-wins). Si el id ya está
registrado, desde el archivo semilla o por un `POST` anterior, la petición se ignora y aun así
devuelve `204`. Se conservan la entrada existente y su caducidad. Para sustituir un agente,
elimínalo primero:

```bash
curl -s -X DELETE localhost:8081/internal/a2a/agents/invoice-agent
curl -s -X POST localhost:8081/internal/a2a/agents -H 'Content-Type: application/json' -d @agent.json
```

Un agente caducado solo se elimina la próxima vez que se lista el catálogo o se consulta el
agente. Hasta entonces, un `POST` con su id se sigue tratando como duplicado. Por eso, un host
de agentes que vuelve a registrarse periódicamente debería hacer siempre `DELETE` antes del
`POST`.

## `DELETE /internal/a2a/agents/{id}` {#delete-internala2aagentsid}

Elimina el agente. Devuelve `204 No Content` tanto si el id estaba registrado como si no, así
que es seguro llamarlo en cada apagado.

## Relacionado {#related}

- [Descubrimiento y proxy](./discovery.md): lo que ven los clientes después de un registro y cómo se hacen de proxy las llamadas.
- [Semilla estática](./static-seed.md): registra agentes al arrancar.
- [API HTTP](../../reference/http-api.md#a2a-agent-registry): los mismos endpoints junto al
  resto de la API del gateway.
