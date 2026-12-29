---
sidebar_position: 2
title: Registro
description: Carga servidores MCP upstream desde config/mcp.toml con aislamiento de credenciales ${ENV_VAR}, deja que cada tenant registre los suyos en /mcp/servers, gestiónalos en /internal/mcp/servers o regístralos en Rust.
---

Synapse solo enruta llamadas MCP hacia servidores registrados. Puedes cargar servidores MCP upstream
de toda la flota de forma declarativa al arrancar desde `config/mcp.toml`, dejar que un tenant
registre los suyos mediante la API de autoservicio, registrar y eliminar servidores de toda la flota
mediante la API de administración, o poblar `McpRegistry` directamente en Rust.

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

## Registro de autoservicio con alcance por tenant {#self-service-registration}

Además de la API de administración (solo para operadores) descrita más abajo, `synapse-gateway`
monta tres rutas orientadas al tenant en `SYNAPSE_ADDR` detrás de `GatewayAuth`, para que un tenant
pueda registrar sus propios servidores MCP upstream sin que un operador edite `config/mcp.toml`:

| Ruta | Propósito |
|---|---|
| `POST /mcp/servers` | Registra (o reemplaza en caliente) un upstream en el alcance propio del cliente. |
| `GET /mcp/servers/{name}` | Lee un registro. |
| `DELETE /mcp/servers/{name}` | Coloca una lápida sobre un registro que pertenece al alcance propio del cliente. |

**No hay ninguna ruta de listado nueva.** `GET /mcp/servers` es el catálogo gobernado que ya
existía, y tiene en cuenta el alcance: lista todos los nombres que se resuelven a través de la
cadena de alcances del cliente, sigue filtrado por RBAC y sigue reescrito a `{gateway}/mcp/{name}`,
sin URL upstream, política ni origen.

### Alcances y resolución de más específico a menos {#scopes-and-resolution}

Cada registro pertenece exactamente a un alcance:

| Alcance | Componentes | Quién lo escribe |
|---|---|---|
| Flota | ni tenant ni workspace | Solo operadores, mediante `config/mcp.toml` (`SYNAPSE_MCP_PATH`), un CRD `SynapseMcpServer` o `POST /internal/mcp/servers`. |
| Tenant | tenant | El propio tenant, mediante `POST /mcp/servers`. |
| Workspace | tenant + workspace | Un cliente que envía ambos encabezados, mediante `POST /mcp/servers`. |

El alcance propio del cliente se deriva del tenant que `GatewayAuth` resolvió para la petición
(`x-synapse-tenant`) más
`x-synapse-workspace`. Ambos componentes se ignoran si están vacíos, un workspace nunca sustituye a
un tenant ausente, y un cliente sin tenant se resuelve en el alcance de **flota**. Un alcance con
workspace pero sin tenant es inválido y se rechaza al registrar, igual que un componente tenant o
workspace con cadena vacía.

:::warning[El alcance por tenant solo es una frontera de aislamiento con `SYNAPSE_AUTH_MODE=strict`]

Cuánta frontera es el alcance propietario depende por completo de
[`SYNAPSE_AUTH_MODE`](security.md), y **el valor por defecto es el ajuste más débil**:

| `SYNAPSE_AUTH_MODE` | De dónde sale el tenant | ¿Es el alcance una frontera? |
|---|---|---|
| `strict` | Del claim `tenant` del token verificado. `x-synapse-tenant` se ignora. | **Sí**, y una petición no autenticada ni siquiera llega a estas rutas. |
| `permissive` | Del claim `tenant` del token, recurriendo a `x-synapse-tenant` cuando el token no lleva ninguno. | Solo para clientes cuyo token lleva tenant. |
| `disabled` *(el valor por defecto cuando la variable no está definida)* | De `x-synapse-tenant`, leído tal cual del cable. | **No**: el alcance lo afirma el propio cliente. |

Con `disabled`, y con `permissive` cuando el token no lleva tenant, cualquier cliente puede
registrar en el alcance de otro tenant, poner lápidas sobre los registros de ese tenant y leer sus
URLs upstream completas con solo poner una cabecera. Las rutas de autoservicio son lo que convierte
por primera vez `x-synapse-tenant` en una frontera de *autorización de escritura y divulgación* y no
en una mera etiqueta de atribución, así que ejecútalas con `strict` si dependes de esa frontera.

La cadena del tenant también se toma byte a byte, sin recortes: un `x-synapse-tenant: " "` con solo
espacios no está vacío, así que se resuelve en su propio espacio de nombres de tenant, distinto del
de flota y del de cualquier escritura recortada del mismo valor.

:::

Resolver el nombre de un servidor recorre esa cadena **del más específico al menos específico**
—workspace, luego tenant, luego flota— y la primera fila encontrada en cualquier nivel termina el
recorrido. Así, el `github` propio de un tenant gana al `github` de la flota, y el `github` propio
de un workspace gana a ambos.

### Una lápida bloquea la herencia; no deja al descubierto el alcance padre {#tombstones}

`DELETE /mcp/servers/{name}` no borra la fila. La reescribe como una **lápida** en el alcance propio
del cliente, y una lápida *termina* el recorrido en lugar de caer hacia el alcance padre. Dos
consecuencias importan en la práctica:

- **`DELETE` solo elimina un registro que el cliente creó en su propio alcance.** Eliminar un nombre
  que el tenant simplemente *hereda* de la flota devuelve `404` y deja el servidor visible: no hay
  ninguna fila en el alcance propio del tenant sobre la que colocar una lápida.
- **Aun así, un tenant puede renunciar a un servidor provisto por el operador, en dos pasos.**
  Registrar su propio `github` y luego eliminarlo deja una lápida en el alcance del tenant, de modo
  que tras esa secuencia el tenant no ve **ningún** `github` en absoluto —ni en
  `GET /mcp/servers/{name}`, ni en el catálogo, ni a través del proxy `/mcp/github`— mientras la
  fila de la flota queda intacta para todos los demás tenants. Esto es deliberado: volver a la
  semilla de la flota cuando un tenant elimina su propio registro enrutaría silenciosamente el
  tráfico de ese tenant a un upstream con **credenciales distintas**. El bloqueo es de un solo
  sentido: volver a registrar el nombre sustituye la lápida por una fila propia nueva, pero nada
  restaura la herencia del alcance padre.

Una lápida nunca caduca. Se persiste sin caducidad, sea cual sea el TTL del registro al que
sustituyó, y el barrido de caducidad la omite, de modo que ni un reinicio ni el arranque de una
réplica pueden convertir un nombre bloqueado de nuevo en un nombre heredado.

### Dos filtros, y la denegación gana {#two-gates}

La resolución por alcance decide la **existencia**; el RBAC de
[`access_policy.toml`](../../configuration/access-policy.md) decide el **acceso**. Ambos deben
pasar, y basta con que uno falle para denegar. En el plano de datos el RBAC se evalúa primero y de
forma incondicional —no lee nada del registro—, así que un cliente denegado recibe la misma
respuesta exista o no el servidor dentro o fuera de su alcance.

`GET /mcp/servers/{name}` está protegido por el mismo RBAC que el catálogo y devuelve el *mismo*
cuerpo `404` para «el RBAC te deniega este servidor» que para «no existe ese servidor». La
existencia nunca se revela a un cliente que no tiene permitido el servidor.

### `POST /mcp/servers` {#post-mcpservers}

```bash
curl -s -X POST https://gateway.internal/mcp/servers \
  -H 'Content-Type: application/json' \
  -H 'x-synapse-tenant: acme' \
  -d '{
    "name": "crm",
    "url": "https://crm.acme.internal/mcp",
    "ttl_seconds": 3600,
    "policy": "strict-tools",
    "headers": { "Authorization": "Bearer acme-crm-token" }
  }'
```

El cuerpo acepta los mismos campos que `POST /internal/mcp/servers` (`name`, `url`, `ttl_seconds`,
`policy`, `headers`), comprobados por los mismos validadores, y los `headers` también se almacenan
literalmente sin expansión `${ENV_VAR}`. **No** hay campo `tenant`, `workspace` ni `scope`: el
alcance propietario procede únicamente de la identidad resuelta del cliente (consulta más arriba la
[advertencia sobre el modo de autenticación](#scopes-and-resolution) para saber cuánto vale
«resuelta» en cada modo), y un cuerpo que reclame el alcance de otro tenant no es que se ignore, es
que el campo ni siquiera existe para deserializarse.

| Código | Cuándo |
|---|---|
| `201 Created` | Registrado. El cuerpo repite `name`, la `url` canonicalizada y el `scope` en el que se escribió (`{"tenant": …, "workspace": …}`). |
| `400 Bad Request` | `name`, `url` o `headers` no superan la validación, o `name` es el nombre reservado `servers`. |
| `403 Forbidden` | El cliente se resolvió en el alcance de flota, es decir, no tiene tenant (véase [más abajo](#fleet-rows-are-operator-seeded)). |
| `503 Service Unavailable` | Hay un [almacén de registros](#durable-registration-store) duradero conectado y la escritura falló. No se registró nada; nunca se deja que la memoria se adelante al almacén. |

Registrar un nombre que ya existe en el mismo alcance reemplaza en caliente su URL, política,
encabezados y caducidad, igual que hace la ruta de administración en el alcance de flota.

`servers` se rechaza como nombre de servidor **en el registro de autoservicio**, porque axum
prefiere el segmento estático `/mcp/servers` frente al parámetro del proxy `ANY /mcp/{server}`, de
modo que un servidor con ese nombre podría leerse y eliminarse pero nunca invocarse. La ruta de
administración del operador y la configuración declarativa no aplican esta restricción, así que un
operador sí puede crear esa fila.

### `GET /mcp/servers/{name}` {#get-mcpserversname}

Resuelve un nombre a través de la cadena de alcances del cliente, exactamente como hace el plano de
datos. **Lo que contiene el cuerpo del `200` depende de quién sea el propietario de la fila que se
resolvió:**

```json title="Una fila del propio tenant del cliente"
{
  "name": "crm",
  "url": "https://crm.acme.internal/mcp",
  "policy": "strict-tools",
  "source": "runtime",
  "inherited": false
}
```

```json title="Una fila heredada de la flota"
{
  "name": "github",
  "inherited": true
}
```

La URL upstream, la política y el origen de una fila escrita por el operador nunca se revelan a un
tenant —el catálogo adopta la misma postura—, así que solo vuelven el nombre y el indicador
`inherited`. La frontera de divulgación es el **tenant**, no el alcance exacto: un cliente de
workspace ve las filas de su propio tenant completas, de forma deliberada, porque
`x-synapse-workspace` no es una frontera autenticada en ningún modo de autenticación, de modo que
una frontera exacta por workspace se eludiría con solo omitir el encabezado.

Los `headers` de salida se omiten en **ambas** formas. Son credenciales upstream y ningún cliente de
esta ruta tiene por qué volver a leerlas, ni siquiera el propietario del registro.

Un `404` con un único cuerpo fijo cubre todos los motivos por los que un nombre no puede servirse:
no registrado, registrado solo en el alcance de otro tenant, denegado por RBAC o mal formado. La
identidad byte a byte es el objetivo: cualquier variación por motivo permitiría a un sondeador
cartografiar los registros de otro tenant.

### `DELETE /mcp/servers/{name}` {#delete-mcpserversname}

| Código | Cuándo |
|---|---|
| `204 No Content` | Se colocó una lápida sobre una fila situada exactamente en el alcance propio del cliente. Repetir la llamada vuelve a responder `204` —la lápida es en sí misma una fila en ese alcance—, de modo que la ruta es idempotente para el cliente. |
| `403 Forbidden` | El cliente se resolvió en el alcance de flota, es decir, no tiene tenant. Se comprueba antes incluso de inspeccionar el nombre. |
| `404 Not Found` | No hay fila exactamente en el alcance propio del cliente, incluido un nombre que se resuelve para el cliente solo porque lo registró un alcance **ancestro**. Idéntico byte a byte al `404` del `GET`, e idéntico para ambos motivos. |
| `503 Service Unavailable` | Falló la escritura de la lápida en el almacén duradero. No se eliminó nada y el registro sigue vivo y sigue enrutando tráfico. |

### Las filas de flota solo las siembra el operador {#fleet-rows-are-operator-seeded}

`POST /mcp/servers` y `DELETE /mcp/servers/{name}` **rechazan con `403` a un cliente que se
resuelve en el alcance de flota —uno sin tenant alguno—** y no escriben nada. No pueden crear ni poner lápidas sobre filas de toda la flota. La
asimetría es deliberada y te la vas a encontrar: una fila de flota la hereda cada tenant y una
lápida de flota dejaría ciegos a todos los tenants a la vez, así que las filas de flota las siembra
el operador mediante `config/mcp.toml` (`SYNAPSE_MCP_PATH`), un CRD `SynapseMcpServer` o la API de
administración en loopback.

`GET /mcp/servers/{name}` no lleva esa protección —resolver hacia la flota es justo para lo que
existe la cadena de ancestros—, pero un cliente sin tenant no es propietario de nada, así
que toda fila que pueda resolver vuelve en la forma `{"name": …, "inherited": true}`.

### Observabilidad en estas rutas {#self-service-observability}

Las tres rutas de autoservicio **todavía no están medidas ni registradas en el ledger**: no toman
ninguna reserva de cuota, no registran métricas de petición, no escriben filas `mcp_call` en el
ledger de costes y no ejecutan ninguna llamada de
[Service Extension](../../configuration/service-extensions.md). La ruta del catálogo
(`GET /mcp/servers`) y el plano de datos `/mcp/{server}` sí hacen todo eso, y no han cambiado.
Permitir que una extensión reescriba el tenant en una ruta de escritura la convertiría en una
segunda entrada del alcance propietario de un registro, así que está deliberadamente ausente aquí en
lugar de copiarse del handler del catálogo.

## Almacén de registros duradero {#durable-registration-store}

Por defecto el registro vive solo en memoria y nada registrado en caliente sobrevive a un reinicio.
Define `SYNAPSE_REGISTRY_BACKEND` para conectar un almacén duradero y los registros con alcance pasan
a ser duraderos y compartidos a través de él:

| Variable | Valor por defecto | Descripción |
|---|---|---|
| `SYNAPSE_REGISTRY_BACKEND` | — | `sqlite` o `postgres`. Sin definir o vacío no conecta ningún almacén: el valor por defecto sin cambios. |
| `SYNAPSE_REGISTRY_DSN` | — | Cadena de conexión del almacén de registros, con su propio pool. Obligatoria en cuanto se define `SYNAPSE_REGISTRY_BACKEND`; nombrar un backend sin ella impide el arranque. |
| `SYNAPSE_REGISTRY_EXPIRY_SWEEP_SECS` | `60` | Cada cuántos segundos el barrido en segundo plano borra del almacén las filas caducadas. Registra `synapse_registry_expiry_sweep_total{outcome}`. |
| `SYNAPSE_REGISTRY_RESYNC_SECS` | — (desactivado) | Cada cuántos segundos una réplica en ejecución relee el almacén, de modo que un registro hecho en otra réplica llegue a esta sin reiniciarla. Sin definir o `0` lo deja desactivado. Registra `synapse_registry_resync_total{outcome}`. |

Cada backend está tras su propia feature de Cargo, no activada por defecto —`registrations-sqlite` y
`registrations-postgres`—, y nombrar un backend con el que este binario no se compiló impide el
arranque con un mensaje que indica qué feature falta. Ambos backends crean su esquema al conectar a
partir del mismo `migrations/0003_mcp_registrations.sql`, así que no hay ningún ejecutor de
migraciones aparte que invocar.

:::danger[Credenciales en reposo]

Los `headers` de un registro —el campo cuyo propósito es `Authorization: Bearer …`— se serializan a
JSON y se escriben en el almacén **literalmente y sin cifrar**. Antes del registro con alcance por
tenant esos valores vivían solo en la memoria del proceso, llegando a ella mediante la
[expansión `${ENV_VAR}`](#env-var-credential-expansion) de `config/mcp.toml` precisamente para que
no estuvieran en ningún fichero; un registro de autoservicio los persiste. Por tanto:

- **`SYNAPSE_REGISTRY_DSN` apunta a un almacén de secretos** y hay que tratarlo como tal: permisos
  restrictivos en el fichero SQLite, un volumen cifrado o TDE de Postgres.
- **Las copias de seguridad, las instantáneas y las réplicas de lectura de la base de datos ahora
  llevan las credenciales upstream de todos los tenants.** Cualquiera que pueda restaurar una copia
  puede leerlas.

`GET /mcp/servers/{name}` nunca devuelve `headers`, y el formateo `Debug` redacta todos los valores,
así que no llegan a los logs ni a las respuestas de la API. Nada los redacta en el almacén mismo.

:::

Cómo se relacionan el almacén y la memoria:

- **Escritura directa (write-through), no diferida.** `POST` y `DELETE` persisten primero y solo
  mutan la memoria cuando la escritura en el almacén ha tenido éxito; por eso un fallo del almacén
  es un `503` y no un éxito que solo la memoria cree.
- **Una baja se persiste como lápida, nunca como borrado de fila.** Borrar la fila haría que un
  reinicio (o la carga de otra réplica) no viera fila alguna y cayera hacia un alcance padre con
  credenciales distintas.
- **Las filas se cargan en memoria una sola vez, al arrancar**, antes de reconciliar la
  configuración declarativa, de modo que una entrada de `config/mcp.toml` o de un CRD anula de forma
  determinista una fila persistida obsoleta con el mismo nombre, y la sigue anulando en cada recarga
  posterior. Una recarga vuelve a reconciliar la configuración declarativa pero nunca vuelve a leer
  el almacén. Consulta la [hoja de ruta de MCP](roadmap.md) para ver qué significa eso entre
  réplicas.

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

| Código | Cuándo |
|---|---|
| `204 No Content` | Registrado. |
| `400 Bad Request` | `name`, `url` o `headers` no superan la validación: por ejemplo caracteres de recorrido de rutas en `name`, un `url` con esquema distinto de `http(s)` o con userinfo, o CR/LF en nombres o valores de encabezados. |
| `503 Service Unavailable` | Hay un [almacén de registros](#durable-registration-store) duradero conectado y la escritura falló. No se registró nada. La petición era correcta, así que esto no es un `400`: no hay que enviar a un operador a depurar una petición que nunca fue el problema. |

Registrar un nombre que ya existe reemplaza en caliente su URL, política, encabezados y caducidad:
las conexiones upstream en el pool asociadas a la URL anterior se descartan automáticamente en las
siguientes consultas.

### `DELETE /internal/mcp/servers/{name}` {#delete-internalmcpserversname}

Elimina el registro con alcance de flota.

| Código | Cuándo |
|---|---|
| `204 No Content` | Se colocó una lápida sobre la fila, **o** no había ningún nombre así registrado. Esta ruta no distingue ambos casos. |
| `503 Service Unavailable` | Hay un [almacén de registros](#durable-registration-store) duradero conectado y falló la escritura de la lápida. No se eliminó nada y el servidor sigue vivo y sigue enrutando tráfico, así que un `204` aquí le diría a un operador que ya no existe cuando demostrablemente sí existe: es la misma respuesta que da el `DELETE /mcp/servers/{name}` orientado al tenant ante el mismo fallo. |

Internamente la fila recibe una lápida en lugar de borrarse, exactamente igual que en el alcance del
tenant; como el alcance de flota no tiene padre al que caer, una fila de flota con lápida es
indistinguible de una ausente en todas las lecturas. El registro propio de un tenant con el mismo
nombre es más específico y sigue resolviéndose.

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

Conviene conocer dos límites de `ttl_seconds`, porque los clientes alcanzan ambos:

- **`ttl_seconds: 0`** se acepta y responde `201`, escribiendo una fila ya caducada. Nunca se
  resuelve, y el siguiente barrido de caducidad la elimina.
- **Un `ttl_seconds` muy grande** significa «caduca en el instante máximo representable»,
  `9999-12-31T23:59:59.999999999Z`, no un desbordamiento. Las caducidades se acotan a ese techo
  porque el almacén duradero las codifica como texto RFC3339 de anchura fija y las compara como
  texto; un año posterior a 9999 ensancharía la codificación, quedaría ilegible en el siguiente
  arranque y se ordenaría como si ya hubiera caducado. Un `ttl_seconds` por encima de unos 8,3e12 se
  trata como ausencia de caducidad: la misma respuesta de «prácticamente nunca» por otra vía.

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

Los registros con alcance usan `register_scoped` / `deregister_scoped` / `resolve_scoped_at` con un
`McpScope`, y `McpRegistry::with_store` conecta un `RegistrationStore`. Llama a
`McpRegistry::hydrate` una sola vez al arrancar —antes del primer `reconcile_declarative`— para
cargar en memoria las filas persistidas.

## No implementado: OAuth delegado de usuario {#not-built-delegated-user-oauth}

**Synapse no intermedia OAuth hacia servidores MCP upstream en nombre de un usuario final.** No hay
flujo de consentimiento de usuario, ni intercambio de código de autorización, ni almacén de tokens
por usuario, ni gestión de refresco para servidores MCP upstream en ninguna parte de este código.

Por tanto, un servidor MCP protegido por OAuth sigue necesitando una **credencial estática
suministrada en `headers`** en el momento del registro: un token de larga duración, una credencial de
cuenta de servicio o una clave de API, exactamente igual que cualquier otro upstream. Esa credencial
la comparten todos los clientes a los que sirve el registro, el gateway la inyecta en las conexiones
upstream y ninguna ruta de lectura la devuelve nunca.

La identidad verificada del cliente (`x-synapse-tenant`, `x-synapse-workspace`, `x-synapse-user`,
`x-synapse-agent-id`) sí se estampa en las llamadas upstream, de modo que un upstream puede atribuir
una petición a un usuario —consulta [Inyección de identidad](identity-injection.md)—, pero la
atribución no es autorización delegada, y la credencial upstream es la del registro, no la del
usuario.
