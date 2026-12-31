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
monta cuatro rutas orientadas al tenant en `SYNAPSE_ADDR` detrás de `GatewayAuth`, para que un tenant
pueda registrar sus propios servidores MCP upstream sin que un operador edite `config/mcp.toml`:

| Ruta | Propósito |
|---|---|
| `POST /mcp/servers` | Registra (o reemplaza en caliente) un upstream en el alcance propio del cliente. |
| `GET /mcp/servers/{name}` | Lee un registro. |
| `PUT /mcp/servers/{name}` | Actualiza un registro que pertenece al alcance propio del cliente: rota su credencial, o lo pausa y lo reanuda. |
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

### Conceder RBAC sobre servidores de autoservicio {#rbac-on-self-service-servers}

Esto es configuración y no código, y es el único punto donde, si no, un lector concluirá que el
registro de autoservicio está roto.

El [RBAC](../../configuration/access-policy.md) es **deniega-por-defecto** cuando la política está
en modo de aplicación (`SYNAPSE_ACCESS_POLICY_MODE=required`, u `optional` con el archivo
presente): `allows_mcp_server` parte de «denegado» y solo una regla `effect = "allow"` coincidente
lo invierte. Por eso un servidor registrado por un cliente se resuelve a través de la cadena de
alcances y aun así lo deniegan ambos filtros —el catálogo lo omite y `/mcp/{name}` responde
`-32003`— hasta que una regla lo nombra.

Los nombres de los servidores de cliente son arbitrarios y se crean en caliente, así que **ninguna
política de arranque puede enumerarlos**. Tanto `server` como `tools` son globs con comodín, de modo
que la concesión que escribe el operador es un `*` acotado al principal de ese tenant:

```toml title="config/access_policy.toml"
# Permite a todo cliente atribuido a `acme` usar los servidores que `acme` registra
# para sí mismo. `server = "*"` es lo que hace concedible un nombre creado en caliente.
[[rules]]
name = "acme-self-service-mcp"
effect = "allow"
tenants = ["acme"]
mcp = [
  { server = "*", tools = ["*"] },
]

# La denegación sigue ganando, y compone por herramienta: las herramientas
# destructivas siguen bloqueadas en todos los servidores, incluidos los de
# autoservicio, sin nombrar ninguno.
[[rules]]
name = "block-destructive-tools-everywhere"
effect = "deny"
mcp = [
  { server = "*", tools = ["delete_*", "drop_*", "destroy_*"] },
]
```

Con esas dos reglas, el `crm` propio de `acme` es descubrible e invocable, el `delete_record` de
`crm` se rechaza en `tools/call` y se oculta de `tools/list`, y un cliente atribuido a cualquier
otro tenant no coincide con ninguna regla y queda denegado sin más.

Fíjate en la asimetría entre los dos filtros, porque es fácil leerla mal: una regla `deny` saca a un
servidor del **descubrimiento** solo cuando bloquea *todas* sus herramientas (`tools = ["*"]`). La
denegación más estrecha de arriba deja el servidor descubrible y bloquea las herramientas
coincidentes una a una, que es lo que quieres: el agente ve el servidor y las herramientas que
realmente puede invocar.

:::warning[Un allow con comodín solo está tan acotado como el tenant que nombra]

`tenants = ["acme"]` coincide con el tenant que el gateway **resolvió** para la petición, y con el
`SYNAPSE_AUTH_MODE=disabled` por defecto eso es `x-synapse-tenant` leído tal cual del cable. Una
regla acotada al principal de un tenant queda entonces acotada a una identidad *afirmada por el
propio cliente*, y `server = "*"` es una concesión amplia en la que afirmar. Combina este patrón con
`SYNAPSE_AUTH_MODE=strict` y un token que lleve tenant, como dice la
[advertencia sobre el alcance](#scopes-and-resolution) de más arriba.

:::

### `POST /mcp/servers` {#post-mcpservers}

```bash
curl -s -X POST https://gateway.internal/mcp/servers \
  -H 'Content-Type: application/json' \
  -H 'x-synapse-tenant: acme' \
  -d '{
    "name": "crm",
    "url": "https://crm.acme.example.com/mcp",
    "ttl_seconds": 3600,
    "policy": "strict-tools",
    "read_only": false,
    "headers": { "Authorization": "Bearer acme-crm-token" }
  }'
```

El cuerpo acepta los mismos campos que `POST /internal/mcp/servers` (`name`, `url`, `ttl_seconds`,
`policy`, `headers`), comprobados por los mismos validadores **más una política de URL orientada al
tenant que las rutas de operador no aplican** (véase [más abajo](#tenant-facing-url-policy)), y los
`headers` también se almacenan
literalmente sin expansión `${ENV_VAR}`. También acepta un campo que la ruta de operador no tiene:
`read_only` (booleano, opcional, `false` por omisión) — véase
[Servidores de solo lectura](#read-only-servers). **No** hay campo `tenant`, `workspace` ni `scope`: el
alcance propietario procede únicamente de la identidad resuelta del cliente (consulta más arriba la
[advertencia sobre el modo de autenticación](#scopes-and-resolution) para saber cuánto vale
«resuelta» en cada modo), y un cuerpo que reclame el alcance de otro tenant no es que se ignore, es
que el campo ni siquiera existe para deserializarse.

| Código | Cuándo |
|---|---|
| `201 Created` | Registrado. El cuerpo repite `name`, la `url` canonicalizada y el `scope` en el que se escribió (`{"tenant": …, "workspace": …}`). |
| `400 Bad Request` | `name`, `url` o `headers` no superan la validación, `name` es el nombre reservado `servers`, o el cuerpo no es JSON válido. |
| `403 Forbidden` | El cliente se resolvió en el alcance de flota, es decir, no tiene tenant (véase [más abajo](#fleet-rows-are-operator-seeded)). |
| `413 Payload Too Large` | El cuerpo superó el límite de 2 MB que axum almacena en búfer en este router. |
| `415 Unsupported Media Type` | La petición no declaró `Content-Type: application/json`. |
| `422 Unprocessable Entity` | El cuerpo es JSON válido pero falta un campo obligatorio o tiene el tipo equivocado. |
| `503 Service Unavailable` | Hay un [almacén de registros](#durable-registration-store) duradero conectado y la escritura falló. No se registró nada; nunca se deja que la memoria se adelante al almacén. |

Todo rechazo en esta superficie lleva además un `error.code` estable: consulta
[Códigos de rechazo](#refusal-codes) para la tabla que un cliente puede mapear.

Registrar un nombre que ya existe en el mismo alcance reemplaza en caliente su URL, política,
encabezados y caducidad, igual que hace la ruta de administración en el alcance de flota.

`servers` se rechaza como nombre de servidor **en el registro de autoservicio**, porque axum
prefiere el segmento estático `/mcp/servers` frente al parámetro del proxy `ANY /mcp/{server}`, de
modo que un servidor con ese nombre podría leerse y eliminarse pero nunca invocarse. La ruta de
administración del operador y la configuración declarativa no aplican esta restricción, así que un
operador sí puede crear esa fila.

### La política de URL orientada al tenant {#tenant-facing-url-policy}

`POST /mcp/servers` y `PUT /mcp/servers/{name}` aplican dos reglas **por encima** del validador
compartido `validate_upstream_url`, y solo en estas dos rutas. El gateway marca un upstream
registrado desde su propia posición de red y con sus propios encabezados de identidad adjuntos, así
que un host suministrado por el tenant al que el tenant no podría llegar por sí mismo sería un SSRF:

- **Solo `https`.** Una URL `http://` plana se rechaza con `upstream_not_https`, aunque
  `config/mcp.toml` y `POST /internal/mcp/servers` sí la acepten: una semilla de operador apunta
  legítimamente a `http://erp-mcp.internal:8080/mcp` dentro del clúster.
- **Un nombre DNS, y enrutable públicamente.** Una IP literal se rechaza de plano en lugar de
  comprobarse por rango, así que **una dirección pública como `https://8.8.8.8/mcp` también se
  rechaza**, con `upstream_host_not_dns_name` y no con `upstream_host_not_public`. Un nombre DNS
  terminado en `.local`, `.internal`, `.svc` o `.localhost`, y el host `localhost` a secas, se
  rechazan con `upstream_host_not_public`.

:::warning[Un nombre público que resuelve a una dirección privada sigue pasando]

Esta es una comprobación en tiempo de análisis sobre la URL, no sobre lo que el nombre resuelve, así
que un nombre DNS público que apunta a una dirección privada (DNS rebinding) se acepta. Cerrarlo
exigiría aplicarlo en el marcador en el momento de la resolución, y este código no lo hace. Mantén
la política de egreso en la capa de red en lugar de tratar esta regla como un control de egreso.

:::

### `PUT /mcp/servers/{name}` {#put-mcpserversname}

La ruta por la que pasa una rotación de credenciales, y la única que puede pausar un servidor.
Actualiza una fila que está **exactamente** en el alcance propio del cliente: una semilla de flota
heredada, la fila de otro tenant y un nombre que nadie registró responden todos el mismo `404` que
da el `GET`, de modo que una actualización nunca puede convertir una fila heredada en una propia.

```bash
curl -s -X PUT https://gateway.internal/mcp/servers/crm \
  -H 'Content-Type: application/json' \
  -H 'x-synapse-tenant: acme' \
  -d '{
    "url": "https://crm.acme.example.com/mcp",
    "headers": { "Authorization": "Bearer acme-crm-token-v2" }
  }'
```

| Campo | Tipo | Obligatorio | Descripción |
|---|---|---|---|
| `url` | string | Sí | La nueva URL upstream, validada exactamente igual que la de `POST`, incluida la [política de URL orientada al tenant](#tenant-facing-url-policy). |
| `policy` | string \| null | No | **Ausente conserva** la política almacenada; un valor la sustituye; un `null` explícito la borra. |
| `read_only` | boolean | No | **Ausente conserva** la declaración almacenada; `true` la activa; `false` la borra. Véase [Servidores de solo lectura](#read-only-servers). |
| `headers` | object | No | **Ausente conserva** la credencial almacenada; un valor la sustituye; un `{}` explícito la borra. |
| `enabled` | boolean | No | **Ausente conserva** el estado actual de la fila; `false` la pausa; `true` la reanuda. |

No hay campo `name` —el destino viene de la ruta— ni `ttl_seconds`: una actualización arrastra la
caducidad existente de la fila sin tocarla, **salvo al pausar, que la borra** (véase
[Pausar y reanudar](#pausing-and-resuming)), porque actualizar no es renovar.

:::info[Unos `headers` ausentes conservan la credencial almacenada, y esa asimetría es deliberada]

`headers` es de **solo escritura**: `GET /mcp/servers/{name}` nunca lo devuelve, ni siquiera al
propietario de la fila. Una semántica de reemplazo para un campo que el cliente no puede leer sería
inutilizable por construcción: no hay ningún cuerpo que un cliente pueda construir que preserve un
valor que no tiene permitido ver. Por eso la forma obvia de pausar un servidor,
`{"url": "…", "enabled": false}`, conserva justamente la credencial que el estado pausado existe
para preservar, y una rotación de URL a secas no la borra en silencio. Envía `"headers": {}` para
borrarla a propósito.

:::

| Código | Cuándo |
|---|---|
| `204 No Content` | Actualizado. No se creó nada y el cliente ya conoce el nombre al que se dirigió, así que no hay cuerpo ni `201`. |
| `400 Bad Request` | La `url` o los `headers` efectivos no superan la validación, o el cuerpo no es JSON válido. |
| `403 Forbidden` | El cliente se resolvió en el alcance de flota, es decir, no tiene tenant. Se comprueba antes de inspeccionar el nombre. |
| `404 Not Found` | No hay ninguna fila exactamente en el alcance propio del cliente. Idéntico byte a byte al `404` del `GET`. |
| `409 Conflict` | `registration_lease_elapsed`: véase [más abajo](#pausing-and-resuming). |
| `413` / `415` / `422` | Igual que en `POST`. |
| `503 Service Unavailable` | Falló la escritura en el almacén duradero. No se cambió nada. |

La validación se ejecuta sobre la fila **efectiva** —la que está a punto de escribirse, con los
`headers` arrastrados incluidos— y no sobre el cuerpo de la petición, porque lo que tiene que ser
válido es lo que se almacena.

La fila se reescribe entera en lugar de parchearse en el sitio, así que dos escrituras concurrentes
sobre el mismo `(scope, name)` resuelven a favor de la última. Eso es el comportamiento de toda esta
superficie, no un accidente de esta ruta: `POST` también es un upsert.

### Pausar y reanudar un servidor {#pausing-and-resuming}

`"enabled": false` escribe la fila como **`Disabled`**: una pausa reversible que conserva su
credencial. Es una tercera visibilidad junto a la fila viva y la lápida `Shadowed` que escribe un
`DELETE`, y se comporta como una lápida en exactamente un aspecto: **bloquea la herencia**.

- **Un servidor pausado deja de resolverse.** `/mcp/{name}` falla con el mismo error de
  «desconocido o caducado» que da un nombre no registrado, y el nombre desaparece del catálogo.
- **No cae hacia el alcance padre.** Un tenant que pausa su propio `crm` no empieza a ser marcado
  contra un `crm` de la flota con el mismo nombre y la credencial de alcance distinto del operador.
  Es la misma razón por la que una lápida termina el recorrido (véase [Lápidas](#tombstones)): una
  fila pausada enmascara en lugar de desaparecer.
- **No es una semilla de flota expuesta al tenant.** Pausar no expone nada que estuviera oculto;
  retira una fila que el cliente posee.

:::warning[Pausar borra el TTL de la fila, y un arrendamiento ya vencido no se puede reanudar]

Una fila escrita como `Disabled` no lleva **ningún `expires_at`**, sea cual sea el que llevaba la
fila que se pausa. El arrendamiento de una fila que no sirve no mide nada —la resolución se detiene
en una fila que enmascara antes de mirar la caducidad— y un arrendamiento vivo sobre una fila que
enmascara lo borra el barrido de caducidad de cualquier réplica cuya compilación sea anterior a la
exención para las filas que enmascaran.

Reanudar una fila cuyo arrendamiento *ya* había vencido antes de que existiera esta regla responde
**`409 registration_lease_elapsed`** en lugar de escribir una fila viva y caducada. Una fila así no
serviría ni enmascararía: el resolutor la podaría, seguiría hasta el alcance padre y marcaría al
tenant contra el upstream del operador con la credencial del operador, mientras el `204` decía que
el servidor se había reanudado. Vuelve a registrar el nombre con `POST`; lo que la fila necesita es
un `ttl_seconds` nuevo.

:::

Un servidor pausado es **legible mediante `GET /mcp/servers/{name}` y está ausente del catálogo**, y
ambas mitades son deliberadas. El catálogo es la superficie de descubrimiento orientada al agente y
omite toda fila que no sirve, así que una interfaz de gestión no puede enumerar desde él los
servidores pausados de un tenant: tiene que dirigirse a cada nombre que ya conoce. No hay ninguna
ruta que los liste, y aquí no se planea ninguna; el comportamiento se describe en lugar de
disimularse.

Un `PUT` sin `enabled` arrastra la visibilidad actual *sea cual sea*, incluida una lápida
`Shadowed`. Un tenant que eliminó un servidor y luego lo actualiza sigue con un servidor eliminado;
volver a crearlo es tarea de `POST`, que siempre ha podido hacer upsert sobre una lápida en el
alcance propio del cliente.

### Servidores de solo lectura {#read-only-servers}

`read_only` es la declaración del tenant propietario de que un servidor registrado se puede llamar
sin riesgo en un **turno de solo lectura**: uno en el que el cliente pretende leer estado y no
cambiarlo. Se establece en `POST`, se cambia en `PUT`, se lee de vuelta en
`GET /mcp/servers/{name}` para las filas propias, y se lee por entrada en el catálogo
`GET /mcp/servers`.

:::warning[Synapse no aplica `read_only`]

El indicador se **almacena e informa, nunca se actúa sobre él**. Ninguna ruta de código de Synapse
filtra un catálogo, rechaza una solicitud, oculta una herramienta ni altera una llamada por su
causa: el catálogo lista por igual los servidores de solo lectura y los de lectura-escritura, y
`/mcp/{name}` hace de proxy a ambos de forma idéntica.

Esto es deliberado, no algo sin terminar. Que un turno dado sea de solo lectura solo lo puede saber
el cliente que lo ejecuta; el gateway ve una solicitud cada vez y ninguna intención. Un gateway que
actuara sobre el indicador bloquearía trabajo que el cliente sí pretendía hacer, o dejaría pasar
trabajo que no. Así que el cliente decide qué servidores puede llamar un turno de solo lectura, y
este indicador es cómo averigua lo que declaró el tenant.

Un cliente que además inspeccione el `annotations.readOnlyHint` de cada herramienta está eligiendo
cómo resolver una herramienta que contradice la declaración de su servidor. Esa resolución también
es política del cliente, no de Synapse.

:::

El indicador viaja con la registración a todas partes donde va la registración: sobrevive a un
reinicio y llega a cada réplica a través del [almacén duradero](#durable-registration-store), lo
conserva una **pausa** (`"enabled": false`) y se restaura intacto al reanudar, y se arrastra a la
lápida `Shadowed` que escribe un `DELETE`, de modo que una fila eliminada sigue describiendo lo que
se eliminó. **No** lo hereda un `POST` posterior sobre esa lápida: una nueva registración toma el
indicador de su propio cuerpo, porque volver a crear un servidor es una declaración nueva y no una
enmienda a la que eliminaste.

:::info[Un servidor de flota sembrado declarativamente siempre es `read_only: false`]

No hay `read_only` en `config/mcp.toml`, ni en la superposición del CRD de Kubernetes, ni en
`POST /internal/mcp/servers`. Por tanto, toda fila de flota sembrada por el operador informa
`false`, y ninguna configuración de operador lo cambia.

Vale la pena decir la consecuencia con claridad: **un cliente que en un turno de solo lectura llame
únicamente a servidores con `read_only` no alcanza ningún servidor sembrado por la flota.** Esa es
la dirección conservadora —un turno de solo lectura obtiene en silencio menos servidores, nunca
más— y es idéntica al comportamiento vigente antes de que existiera el indicador. Si necesitas que
los servidores sembrados por el operador estén disponibles en turnos de solo lectura, hoy las
opciones son que el tenant los registre él mismo con `read_only: true`, o tratar los nombres
sembrados por la flota como de solo lectura en el cliente en vez de preguntarle a Synapse cuáles lo
son.

:::

### `GET /mcp/servers/{name}` {#get-mcpserversname}

Resuelve un nombre a través de la cadena de alcances del cliente, exactamente como hace el plano de
datos. **Lo que contiene el cuerpo del `200` depende de quién sea el propietario de la fila que se
resolvió:**

```json title="Una fila del propio tenant del cliente"
{
  "name": "crm",
  "url": "https://crm.acme.example.com/mcp",
  "policy": "strict-tools",
  "read_only": false,
  "source": "runtime",
  "inherited": false,
  "enabled": true
}
```

```json title="La fila propia del cliente, pausada"
{
  "name": "crm",
  "url": "https://crm.acme.example.com/mcp",
  "policy": "strict-tools",
  "read_only": false,
  "source": "runtime",
  "inherited": false,
  "enabled": false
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
`inherited`.

`read_only` **también se omite del cuerpo heredado de esta ruta, pero por otro motivo**, y vale la
pena tener clara la distinción porque el catálogo *no* lo omite. El indicador de una fila de flota no
tiene nada de confidencial: siempre es `false` y ninguna superficie de operador puede ponerlo de otro
modo, así que no hay nada que revelar. Se omite aquí porque un campo que parece una declaración sin
llevar ninguna decisión invita a que un cliente le lea un significado. El catálogo lo informa en
todas las entradas, incluidas las heredadas, porque esa superficie existe para filtrarse y un cliente
debe poder leer el campo en cada entrada sin casos especiales; esta ruta existe para mostrarle a un
tenant lo que él mismo registró. La frontera de divulgación es el **tenant**, no el alcance exacto: un cliente de
workspace ve las filas de su propio tenant completas, de forma deliberada, porque
`x-synapse-workspace` no es una frontera autenticada en ningún modo de autenticación, de modo que
una frontera exacta por workspace se eludiría con solo omitir el encabezado.

`enabled` solo se informa en una fila de la que el cliente es **propietario**, que es el único caso
en el que leer un solo campo responde a la pregunta. La forma heredada no lleva ningún campo
`enabled`: añadirlo describiría la fila del *operador*, y una fila heredada que se resolvió está
viva por construcción, así que el campo solo diría lo que el `200` ya dice. Un cliente que necesite
distinguir una fila heredada-y-viva de una heredada-y-pausada no puede, y no debe creer que sí.

Los `headers` de salida se omiten en **todas** las formas, incluida la pausada. Son credenciales
upstream y ningún cliente de esta ruta tiene por qué volver a leerlas, ni siquiera el propietario
del registro: la credencial que una pausa conserva se conserva para el upstream, nunca para un
lector.

Un `404` con un único cuerpo fijo cubre todos los motivos por los que un nombre no puede servirse:
no registrado, registrado solo en el alcance de otro tenant, denegado por RBAC, mal formado o **con
una lápida puesta por un `DELETE`**. La
identidad byte a byte es el objetivo: cualquier variación por motivo permitiría a un sondeador
cartografiar los registros de otro tenant. Una lápida sigue respondiendo `404` en lugar de
informarse como fila pausada, porque eliminar no es pausar e informarlo así haría que `DELETE`
pareciera reversible a través de esta ruta.

### `DELETE /mcp/servers/{name}` {#delete-mcpserversname}

| Código | Cuándo |
|---|---|
| `204 No Content` | Se colocó una lápida sobre una fila situada exactamente en el alcance propio del cliente. Repetir la llamada vuelve a responder `204` —la lápida es en sí misma una fila en ese alcance—, de modo que la ruta es idempotente para el cliente. |
| `403 Forbidden` | El cliente se resolvió en el alcance de flota, es decir, no tiene tenant. Se comprueba antes incluso de inspeccionar el nombre. |
| `404 Not Found` | No hay fila exactamente en el alcance propio del cliente, incluido un nombre que se resuelve para el cliente solo porque lo registró un alcance **ancestro**. Idéntico byte a byte al `404` del `GET`, e idéntico para ambos motivos. |
| `503 Service Unavailable` | Falló la escritura de la lápida en el almacén duradero. No se eliminó nada y el registro sigue vivo y sigue enrutando tráfico. |

### Códigos de rechazo {#refusal-codes}

Todo rechazo que devuelven estas rutas lleva un motivo estable legible por máquina en el
`error.code` del sobre que ya existía, para que un cliente mapee un código en lugar de buscar
cadenas en la prosa:

```json title="Un cuerpo de rechazo"
{
  "error": {
    "type": "invalid_request",
    "code": "upstream_not_https",
    "message": "upstream url must use https on a tenant-registered server"
  }
}
```

`error.type` sigue siendo la clase amplia y `code` es lo que concreta dentro de ella. Catorce
códigos repartidos en cinco estados:

| `error.code` | Código HTTP | `error.type` | Qué debe cambiar el cliente |
|---|---|---|---|
| `invalid_server_name` | `400` | `invalid_request` | `name` no son de 1 a 128 bytes ASCII `[A-Za-z0-9._-]`, o es `.`/`..`. |
| `reserved_server_name` | `400` | `invalid_request` | `name` es `servers`, que ensombrecería el propio segmento de ruta de este router. |
| `invalid_upstream_url` | `400` | `invalid_request` | La `url` lleva userinfo, fragmento, barra invertida, espacios en blanco, un carácter de control o un host vacío. |
| `upstream_not_https` | `400` | `invalid_request` | La `url` no es `https://`: una URL `http://` plana, o ningún esquema reconocido. |
| `upstream_host_not_dns_name` | `400` | `invalid_request` | El host es una IP literal. **Incluida una pública como `8.8.8.8`**: la regla es «nombra un host DNS», no «nombra una dirección enrutable». |
| `upstream_host_not_public` | `400` | `invalid_request` | El host es un nombre DNS terminado en `.local`, `.internal`, `.svc` o `.localhost`, o es `localhost` a secas. |
| `invalid_outbound_headers` | `400` | `invalid_request` | El nombre o el valor de un encabezado no es un encabezado HTTP legal. El mensaje nombra el **nombre** del encabezado infractor y nunca su valor. |
| `malformed_request_body` | `400` | `invalid_request` | El cuerpo no es JSON válido. |
| `request_body_unreadable` | `400` | `invalid_request` | El cuerpo no pudo leerse hasta el final: un cliente que se fue a mitad del cuerpo, o un fallo de transporte. |
| `invalid_request` | `400` | `invalid_request` | El registro rechazó la fila por una regla que esta superficie no replica. **Hoy es inalcanzable** —esta superficie establece todas las reglas que el registro comprueba antes de invocarlo— y se mantiene como detector de desviaciones para la primera regla que el registro añada y que estas rutas no repliquen. Aun así es deliberadamente poco concreto: el registro informa *de que* rechazó, no de qué regla aplicó, así que no hay ninguna frase que mapear. Recurre a la prosa. |
| `invalid_request_body` | `422` | `unprocessable_entity` | El cuerpo es JSON válido pero falta un campo obligatorio o tiene el tipo equivocado. |
| `unsupported_media_type` | `415` | `unsupported_media_type` | La petición no declaró `Content-Type: application/json`. |
| `request_body_too_large` | `413` | `payload_too_large` | El cuerpo superó el límite de 2 MB. Envía menos: el payload suele ser JSON válido, y por eso esto no se informa como mal formado. |
| `registration_lease_elapsed` | `409` | `conflict` | Una reanudación cuyo arrendamiento venció mientras la fila no estaba sirviendo: una pausa, o cualquier otro estado de enmascaramiento al que el arrendamiento sobrevivió. El único rechazo que se hace por cuenta de la fila y no del cuerpo. Véase [Pausar y reanudar](#pausing-and-resuming). |

Ningún código ni ningún mensaje a su lado lleva jamás una credencial ni parte de una: el validador de
encabezados informa solo de nombres, y una `url` que lleve userinfo se rechaza antes de que cualquier
mensaje de esta superficie cite un host.

Tres respuestas **no** están en esta tabla, porque cada una tiene exactamente un cuerpo idéntico byte
a byte y nada que concretar; pero un cliente igualmente tiene que tratar sus códigos, así que se
nombran aquí en lugar de dejar que te las encuentres en producción:

| `error.code` | Código HTTP | Cuándo |
|---|---|---|
| `not_found` | `404` | Todos los motivos por los que un nombre no puede servirse, como [más arriba](#get-mcpserversname). La identidad byte a byte es en sí misma la protección frente a la divulgación. |
| `forbidden` | `403` | El cliente se resolvió en el alcance de flota en una ruta de escritura. |
| `registration_store_unavailable` | `503` | Hay un almacén duradero conectado y falló la escritura. No se cambió nada. |

Así que un cliente mapea **diecisiete** códigos en total: los catorce de arriba más estos tres. El
`503` es el que más fácilmente se pasa por alto, porque solo aparece cuando hay un almacén conectado
y únicamente cuando ese almacén está caído.

### Las filas de flota solo las siembra el operador {#fleet-rows-are-operator-seeded}

`POST /mcp/servers`, `PUT /mcp/servers/{name}` y `DELETE /mcp/servers/{name}` **rechazan con `403` a
un cliente que se resuelve en el alcance de flota —uno sin tenant alguno—** y no escriben nada. No pueden crear ni poner lápidas sobre filas de toda la flota. La
asimetría es deliberada y te la vas a encontrar: una fila de flota la hereda cada tenant y una
lápida de flota dejaría ciegos a todos los tenants a la vez, así que las filas de flota las siembra
el operador mediante `config/mcp.toml` (`SYNAPSE_MCP_PATH`), un CRD `SynapseMcpServer` o la API de
administración en loopback.

`GET /mcp/servers/{name}` no lleva esa protección —resolver hacia la flota es justo para lo que
existe la cadena de ancestros—, pero un cliente sin tenant no es propietario de nada, así
que toda fila que pueda resolver vuelve en la forma `{"name": …, "inherited": true}`.

### Observabilidad en estas rutas {#self-service-observability}

Las cuatro rutas de autoservicio **todavía no están medidas ni registradas en el ledger**: no toman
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
| `SYNAPSE_REGISTRY_RESYNC_SECS` | — (desactivado) | Cada cuántos segundos una réplica en ejecución relee el almacén, de modo que un registro, una pausa o una baja hechos en otra réplica lleguen a esta sin reiniciarla. Sin definir o `0` lo deja desactivado, **y ese es el valor por defecto**: véase la [hoja de ruta de MCP](roadmap.md). Registra `synapse_registry_resync_total{outcome}`. |
| `SYNAPSE_REGISTRY_ENCRYPTION_KEY` | — (desactivado) | 32 bytes crudos en base64 estándar con relleno canónico (`openssl rand -base64 32`) — véase [Generar y establecer la clave](#setting-the-encryption-key) para la receta de Kubernetes. Defínela para cifrar en reposo los `headers` de salida. **Sin definir o vacía, la columna se escribe en texto claro, y ese es el valor por defecto**: véase [Credenciales en reposo](#credentials-at-rest). Un valor que esta compilación no pueda usar detiene el gateway al arrancar. |

`registrations-sqlite` **sí** es una feature de Cargo por defecto, así que una compilación estándar
—incluida la imagen publicada— sirve `SYNAPSE_REGISTRY_BACKEND=sqlite` sin más. Nombrar un backend
con el que este binario no se compiló impide el arranque con un mensaje que indica qué feature falta.
Ambos backends crean su esquema al conectar a
partir del mismo `migrations/0003_mcp_registrations.sql`, así que no hay ningún ejecutor de
migraciones aparte que invocar.

:::warning[La imagen publicada no puede servir `SYNAPSE_REGISTRY_BACKEND=postgres`]

`registrations-postgres` es opcional y **la imagen publicada no la activa**.
[`crates/synapse-gateway/Dockerfile`](https://github.com/sustentabilitas/synapse-gateway/blob/main/crates/synapse-gateway/Dockerfile)
compila con `--features "ledger-postgres ledger-pubsub ledger-sns"`, las tres backends del *ledger*.
El ledger de Postgres y el almacén de registros de Postgres son **features distintas**, y tener la
primera no te da la segunda, así que definir `SYNAPSE_REGISTRY_BACKEND=postgres` en esa imagen impide
el arranque:

```
registry backend postgres requested but this binary was not compiled with the registrations-postgres feature
```

Para ejecutar un almacén de registros en Postgres, añade `registrations-postgres` a esa lista
`--features` y compila tu propia imagen. En cualquier caso el gateway falla en cerrado al arrancar en
lugar de ejecutarse en silencio sin almacén, así que es un fallo de arranque que te encuentras una
vez y no una desviación que descubres más tarde.

:::

### Credenciales en reposo {#credentials-at-rest}

Los `headers` de un registro —el campo cuyo propósito es `Authorization: Bearer …`— se serializan a
JSON y se escriben en el almacén. Antes del registro con alcance por
tenant esos valores vivían solo en la memoria del proceso, llegando a ella mediante la
[expansión `${ENV_VAR}`](#env-var-credential-expansion) de `config/mcp.toml` precisamente para que
no estuvieran en ningún fichero; un registro de autoservicio los persiste.

:::danger[El cifrado está desactivado salvo que definas una clave, y no hay relleno retroactivo]

**Con `SYNAPSE_REGISTRY_ENCRYPTION_KEY` sin definir —el valor por defecto, y lo que ejecuta todo
despliegue anterior a ella— la columna `headers` contiene JSON en texto claro.** Nada la redacta en
el almacén, así que:

- **`SYNAPSE_REGISTRY_DSN` apunta a un almacén de secretos** y hay que tratarlo como tal: permisos
  restrictivos en el fichero SQLite, un volumen cifrado o TDE de Postgres.
- **Las copias de seguridad, las instantáneas y las réplicas de lectura de la base de datos llevan
  las credenciales upstream de todos los tenants**, en texto claro si no hay clave configurada y
  como texto cifrado recuperable si la hay, que entonces solo está tan protegido como el sitio donde
  se guarde esa clave.
- **Una lápida conserva la credencial real.** `DELETE` arrastra `url`, `policy` *y* `headers` de la
  fila que reemplaza, sin caducidad, y el barrido nunca elimina una lápida. Eso es cierto de toda
  baja desde que existe el almacén duradero; no es nuevo con el estado pausado.
- **Definir una clave no alcanza a las filas ya escritas.** Solo se cifran las filas escritas
  *después* de definirla, lápidas incluidas. Una tabla que lleva tiempo aceptando registros conserva
  su texto claro hasta que cada fila se reescriba.

`GET /mcp/servers/{name}` nunca devuelve `headers`, y el formateo `Debug` redacta todos los valores,
así que en ningún caso llegan ni a los logs ni a las respuestas de la API.

:::

Con una clave definida, cada columna `headers` se escribe con AES-256-GCM y un nonce nuevo por
escritura, almacenada como `v1:<base64(nonce ‖ texto cifrado ‖ tag)>`. El nonce es por escritura y no
se deriva de la fila, así que dos filas con credenciales iguales no son texto cifrado igual.

**Las lecturas aceptan ambas formas**, de modo que definir la clave es un cambio de configuración sin
migración: una columna que empieza por `{` es el objeto JSON en claro que este almacén siempre ha
escrito y se analiza como tal, y una que empieza por `v1:` se descifra. El marcador es una propiedad
de cómo se escribió la columna, no de su contenido, así que un *valor* de encabezado que resulte ser
`v1:…` es un dato corriente dentro de un objeto que sigue empezando por `{`.

Al arrancar, con un backend conectado, una clave que esta compilación no pueda analizar —no es base64
estándar, o no decodifica a exactamente 32 bytes— **detiene el gateway**, en lugar de aflorar en la
primera petición que escriba un registro. Si no hay clave alguna, se registra una advertencia que
nombra la exposición y el proceso arranca con normalidad.

:::warning[Rotar la clave destruye credenciales; dejar de definirla no, hasta la siguiente escritura]

Los tres casos son distintos, y los resúmenes obvios son los dos equivocados:

- **Dejar de definir la clave** no destruye nada por sí solo. El texto cifrado sigue en la columna y
  restaurar la *misma* clave lo recupera.
- **Rotar a una clave distinta** sí destruye el texto plano de toda fila escrita con la anterior. No
  queda nada de donde recuperarlo.
- **En medio: cualquier escritura sobre una fila cuyos `headers` no se pudieron decodificar vuelve a
  codificar la columna a partir de un mapa vacío sustituido** y sobrescribe el texto cifrado. Una
  fila leída con la clave equivocada o sin clave se conserva sin encabezados cuando su visibilidad es
  lo que protege el alcance —una lápida o una pausa—, así que se hidrata, así que un `PUT` o un
  `DELETE` llegan a ella en vez de un `404`, y cualquiera de los dos destruye el texto cifrado
  almacenado. Un servidor pausado que se reanuda en ese estado vuelve sin credencial, y restaurar la
  clave después no recupera nada.

Una fila `Visible` cuyos `headers` no se pueden decodificar se **omite** al cargar, con una
advertencia que nombra la fila: servirla marcaría su upstream sin autenticar. Omitirla resuelve ese
alcance en su padre, que es el menor de los dos males. El barrido de caducidad no la limpiará. La
solución es restaurar la clave.

:::

:::note[Qué protege y qué no protege el cifrado en reposo]

Protege la exposición de **solo lectura** de los bytes almacenados: copias de seguridad,
instantáneas, réplicas de lectura, un fichero SQLite filtrado. **No** protege frente a un atacante
con acceso de **escritura** al almacén, que ya puede exfiltrar cualquier credencial reapuntando la
`url` de una fila a un servidor bajo su control y dejando que el gateway entregue el encabezado por
él. Por la misma razón nada vincula un texto cifrado a la fila en la que está: eso es un no-objetivo
deliberado, no un descuido.

:::

### Generar y establecer la clave {#setting-the-encryption-key}

#### Generarla

```bash
openssl rand -base64 32
```

Esa forma es exacta, no una sugerencia: el gateway descodifica el valor como **base64 estándar con
relleno canónico** y exige **32 bytes una vez descodificado**. Se rechazan el base64 seguro para
URL (`-`/`_` en lugar de `+`/`/`), el base64 sin relleno, una cadena hexadecimal y una frase de
contraseña. `openssl rand -base64 32` emite una sola línea; si la generas de otro modo, compruébala:

```bash
# Debe imprimir 32. Cualquier otra cosa detendrá el gateway al arrancar.
printf %s "$KEY" | base64 -d | wc -c
```

Un valor que esta compilación no pueda usar **detiene el gateway al arrancar**, en vez de aparecer
en la primera solicitud que escriba una registración: así una clave mal formada falla de forma
ruidosa, inmediata y en el entorno al que la desplegaste primero.

#### Establecerla fuera de Kubernetes

La variable se lee del entorno del proceso:

```bash
SYNAPSE_REGISTRY_ENCRYPTION_KEY="$(openssl rand -base64 32)" synapse-gateway
```

Mantenla fuera del historial del shell y de cualquier archivo que llegue al control de versiones.
Para desarrollo local contra un archivo SQLite desechable nada de esto importa demasiado; para
cualquier cosa que guarde una credencial real de un tenant, todo importa.

#### Establecerla en Kubernetes

Ponla en un `Secret` y referénciala con `secretKeyRef`. **Nunca en un ConfigMap**: cualquiera con
`get configmap` en el namespace puede leerlos, y acaban rutinariamente en diffs, paneles y paquetes
de soporte.

```bash
kubectl create secret generic synapse-registry-encryption \
  --namespace infrastructure \
  --from-literal=key="$(openssl rand -base64 32)"
```

```yaml title="deployment.yaml"
env:
  - name: SYNAPSE_REGISTRY_ENCRYPTION_KEY
    valueFrom:
      secretKeyRef:
        name: synapse-registry-encryption
        key: key
        # Deliberadamente SIN `optional: true` — véase más abajo.
```

:::danger[No pongas `optional: true` en este `secretKeyRef`]

Es un valor por omisión frecuente, y copiarlo de una variable de entorno vecina es la vía más
probable a que esto salga mal. Con `optional: true`, un `Secret` que falte, esté mal nombrado o esté
en el namespace equivocado produce **ninguna variable, ningún fallo de arranque y ninguna
advertencia de que se esperaba algo**: porque «sin establecer» es una configuración legítima que
significa «escribir en texto claro», y el gateway no puede distinguir una clave deliberadamente
ausente de un `secretKeyRef` que se resolvió en nada.

El resultado es un gateway que arranca limpiamente y escribe en texto plano todas las credenciales
de los tenants. Sin `optional` (el valor por omisión, y el que quieres), el pod no arranca y te
enteras en segundos en vez de en la próxima auditoría.

:::

Si escribes el `Secret` como YAML en lugar de con `kubectl create`, usa **`stringData`, no `data`**:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: synapse-registry-encryption
  namespace: infrastructure
stringData:
  key: "<salida de openssl rand -base64 32>"
```

Los valores de `data` deben ir ya codificados en base64, así que poner ahí una clave que ya es
base64 significa codificarla en base64 **dos veces**. El gateway descodifica entonces una capa,
encuentra unos 44 bytes de texto base64 en lugar de 32 bytes crudos, y se niega a arrancar.
`stringData` toma el valor literal y deja que Kubernetes haga la única codificación. (Aquí un fallo
de arranque es el buen resultado: es la misma validación que detecta un pegado truncado.)

#### Cambiarla después exige reiniciar los pods

La variable se lee del entorno **dos veces, ambas temprano**: una al arrancar para validarla (esto es
lo que detiene el gateway ante un valor mal formado, y lo que registra la advertencia de texto claro
cuando falta), y otra en el primer uso, donde la clave ya analizada se cachea para el resto de la
vida del proceso. Kubernetes tampoco actualiza las variables de entorno de `secretKeyRef` en un
contenedor en marcha. Así que editar el `Secret` no cambia nada hasta que los pods se reinicien, y
un rollout es justo el momento en que descubres si el nuevo valor se analiza bien.

Antes de hacerlo, lee [Rotar la clave destruye credenciales](#credentials-at-rest) más arriba. Rotar
no es aquí una operación rutinaria: una clave *distinta* destruye el texto plano de todas las filas
escritas bajo la anterior, y cualquier escritura sobre una fila cuyos encabezados no se puedan
descodificar vuelve a cifrar la columna a partir de un mapa vacío sustituido y destruye también el
texto cifrado. Restaurar la *misma* clave lo recupera todo; restaurar una distinta no recupera nada.

#### Establécela antes de la primera escritura, no después

**No hay relleno retroactivo.** Solo se cifran las filas escritas después de establecer la clave, así
que una tabla que ya ha aceptado registraciones conserva su texto claro —lápidas incluidas, que
retienen una credencial real sin caducidad y que la barrida nunca elimina—. En un despliegue donde el
almacén y la clave se introducen a la vez, configura la clave en el **mismo cambio** que
`SYNAPSE_REGISTRY_BACKEND`, o antes; «ya activaremos el cifrado luego» deja filas que nada volverá a
reescribir.

Cómo se relacionan el almacén y la memoria:

- **Escritura directa (write-through), no diferida.** `POST`, `PUT` y `DELETE` persisten primero y
  solo mutan la memoria cuando la escritura en el almacén ha tenido éxito; por eso un fallo del
  almacén es un `503` y no un éxito que solo la memoria cree.
- **Una baja se persiste como lápida, nunca como borrado de fila.** Borrar la fila haría que un
  reinicio (o la carga de otra réplica) no viera fila alguna y cayera hacia un alcance padre con
  credenciales distintas.
- **Las filas se cargan en memoria al arrancar**, antes de reconciliar la
  configuración declarativa, de modo que una entrada de `config/mcp.toml` o de un CRD anula de forma
  determinista una fila persistida obsoleta con el mismo nombre, y la sigue anulando en cada recarga
  posterior. Una recarga vuelve a reconciliar la configuración declarativa pero nunca vuelve a leer
  el almacén. Por defecto esa carga de arranque es la **única** lectura: define
  `SYNAPSE_REGISTRY_RESYNC_SECS` para añadir una periódica, que mantiene ganando a las entradas
  declarativas y nunca revierte una escritura que esta réplica acaba de hacer. Consulta la
  [hoja de ruta de MCP](roadmap.md) para ver qué significa eso entre réplicas.
- **La lectura sin alcance que las carga se detiene en 50 000 filas.** A partir de ahí la réplica
  sirve tan contenta mientras algunos registros nunca se cargaron, y esos alcances se resuelven en un
  ancestro o no se resuelven. Cada lectura truncada —la de arranque incluida, así que esto no depende
  de que haya una resincronización configurada— registra una advertencia que indica cuántas filas
  obtuvo e incrementa `synapse_registry_list_all_truncated_total`. Alerta sobre el valor, no sobre una
  tasa: es una condición que persiste hasta que la tabla se reduzca.

:::warning[Desplegar una compilación que entiende un estado nuevo]

Toda garantía que vive en el código de **lectura** solo es tan fuerte como la réplica más antigua que
lee. La exención del barrido para las filas que enmascaran protege frente al barrido de *esta*
compilación. Fallar en cerrado ante una `visibility` que no se puede analizar protege frente a la
decodificación de *esta* compilación. Ninguna de las dos protege frente a una réplica anterior a
ellas: una compilación antigua que lee un valor que no reconoce falla en la dirección que eligió *ese*
código, y solo la garantía de la compilación nueva sabe cuál es la dirección segura. Las garantías que
sobreviven a un despliegue progresivo son las que están escritas en los **datos** —como borrar
`expires_at` al crear una lápida o una pausa—, no las que se evalúan en el momento de la lectura.

Así que cuando una versión enseña al gateway una visibilidad nueva o un valor de columna nuevo, el
orden es: **una compilación capaz de leer un estado nuevo tiene que estar en todas partes antes que
cualquier compilación que lo escriba.** Despliega primero la flota lectora, confírmalo, y solo
entonces habilita lo que escribe el valor nuevo.

:::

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
