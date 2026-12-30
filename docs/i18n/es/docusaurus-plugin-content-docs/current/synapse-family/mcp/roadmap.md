---
sidebar_position: 5
title: Hoja de ruta de MCP
description: Lo que las superficies de gateway MCP de Synapse todavía no soportan.
---

`synapse-gateway` monta un proxy MCP gobernado multitenant (`GET /mcp/servers`,
`ANY /mcp/{server}`) alimentado desde `config/mcp.toml` y `/internal/mcp/servers`, con registro de
autoservicio con alcance por tenant en `POST /mcp/servers`, `GET`, `PUT` y
`DELETE /mcp/servers/{name}`, mientras que `synapse-mcp` ofrece además un router independiente de
loopback (`mcp_gateway_router`). Todavía no se soporta:

- **Agregación de herramientas entre servidores.** No existe un espacio de nombres combinado en
  un único endpoint. Los clientes descubren los servidores autorizados mediante `GET /mcp/servers`
  y se conectan a cada servidor en su propia ruta `/mcp/<server>`.
- **Transporte upstream heredado HTTP+SSE.** Los servidores MCP upstream deben hablar MCP
  Streamable HTTP; los servidores que solo implementan el transporte HTTP+SSE obsoleto no se
  pueden registrar.
- **Recursos, prompts y otras capacidades MCP.** Solo se reenvían `tools/list` y `tools/call`.
- **Propagación inmediata entre réplicas de los registros creados en caliente.** Con
  `SYNAPSE_REGISTRY_BACKEND` definido, un registro creado en caliente —mediante
  `POST /mcp/servers` o `POST /internal/mcp/servers`— es duradero, se comparte a través del almacén
  de registros y sobrevive al reinicio de la réplica que lo recibió. Una réplica en ejecución
  recoge lo que escribieron las demás solo con la frecuencia con la que relee el almacén, y una
  recarga no es una de esas lecturas: vuelve a reconciliar `config/mcp.toml` y los CRDs sin tocar
  el almacén. Define `SYNAPSE_REGISTRY_RESYNC_SECS` para releerlo periódicamente, lo que acota con
  ese intervalo cuán desactualizada puede estar una réplica (una entrada declarativa sigue ganando
  sobre una fila persistida con el mismo nombre, y una escritura que la réplica acaba de hacer
  nunca se revierte); déjalo sin definir —el valor por defecto— y un registro (o una baja) hecho en
  una réplica se vuelve visible para las demás únicamente cuando estas se reinician. En ningún caso
  la propagación es instantánea, así que dos réplicas pueden discrepar durante un intervalo. Una
  consecuencia relacionada, que la resincronización acota pero no elimina: como
  una baja decide si hay algo a lo que poner lápida leyendo la memoria de la propia réplica, dar de
  baja a través de la réplica A una fila que la réplica B creó después de la última lectura del
  almacén por parte de A
  responde «no registrado» y deja viva en el almacén la fila de B. Sin
  `SYNAPSE_REGISTRY_BACKEND`, los registros creados en caliente viven solo en memoria y se pierden
  al reiniciar. Define los servidores que deben ser idénticos en toda la flota mediante
  `config/mcp.toml` (`SYNAPSE_MCP_PATH`) o un CRD `SynapseMcpServer`, que todas las réplicas releen
  al arrancar y en cada recarga.
- **Límites de tasa, cuotas o topes por alcance en los registros de autoservicio.**
  `POST /mcp/servers` y `PUT`/`DELETE /mcp/servers/{name}` no tienen límite de tasa y no existe tope
  alguno sobre cuántos registros puede tener un tenant o un workspace. Un `DELETE` nunca elimina la
  fila: la reescribe como una lápida permanente (consulta
  [Registro](registration.md#tombstones)), así que repetir ciclos de alta y baja acumula filas que
  nada poda; el barrido de expiración (`SYNAPSE_REGISTRY_EXPIRY_SWEEP_SECS`) nunca borra una lápida,
  de forma deliberada. Todas las réplicas releen cada fila al arrancar —y en cada ciclo de
  resincronización si `SYNAPSE_REGISTRY_RESYNC_SECS` está definido—, así que este crecimiento se
  paga en el arranque de cada una, y de nuevo por intervalo. Esa lectura sin alcance se detiene
  en 50 000 filas y registra una advertencia indicando cuántas recuperó; los registros que queden
  más allá de ese punto no se cargan y se resolverán en un alcance ancestro o no se resolverán. Toda
  lectura que alcance el tope —incluida la del arranque, por lo que esto no depende de que haya una
  resincronización configurada— incrementa además
  `synapse_registry_list_all_truncated_total`, de modo que una réplica cargada a medias se ve en
  las métricas y no solo en los logs. Hasta que existan cuotas, acota esto con política del
  operador en el borde.
- **OAuth delegado de usuario hacia servidores MCP upstream.** No hay flujo de consentimiento de
  usuario, intercambio de código de autorización, almacén de tokens por usuario ni gestión de
  refresco. Un upstream protegido por OAuth sigue necesitando una credencial estática suministrada
  en los `headers` de un registro; consulta
  [Registro](registration.md#not-built-delegated-user-oauth).
- **Medición y registro en el ledger de las rutas de autoservicio.** `POST /mcp/servers` y
  `GET`/`PUT`/`DELETE /mcp/servers/{name}` no toman reserva de cuota, no registran
  métricas de petición, no escriben filas `mcp_call` en el ledger y no ejecutan ninguna llamada de
  Service Extension. La ruta del catálogo y el plano de datos `/mcp/{server}` sí hacen todo eso.
- **No hay forma de listar los servidores pausados de un tenant.** `PUT /mcp/servers/{name}` con
  `"enabled": false` escribe una pausa reversible que conserva la credencial de la fila, y una fila
  así está deliberadamente ausente del catálogo: `GET /mcp/servers` es la superficie de
  descubrimiento orientada al agente y omite toda fila que no sirve. `GET /mcp/servers/{name}` sí la
  informa, así que un servidor pausado se puede inspeccionar y reanudar **por nombre**, pero no hay
  ninguna ruta que los enumere. Una interfaz de gestión tiene que llevar la cuenta de los nombres que
  pausó; consulta [Registro](registration.md#pausing-and-resuming).
- **No hay relleno retroactivo para el cifrado de credenciales en reposo.**
  `SYNAPSE_REGISTRY_ENCRYPTION_KEY` cifra los `headers` de salida de las filas escritas *después* de
  definirla. Las filas que ya están en el almacén —lápidas incluidas, que conservan una credencial
  real y nunca se barren— siguen en texto claro hasta que algo las reescriba, y nada en el gateway
  las reescribe por ti. Dejar de definir la clave es recuperable; rotarla no. Consulta
  [Credenciales en reposo](registration.md#credentials-at-rest).
- **Una única vinculación activa de `ContextStore` en `mcp_gateway_router` independiente.** Al
  integrar `synapse-mcp::mcp_gateway_router` de forma independiente con `synapse-context` (en
  lugar de usar el pool LRU multitenant de 256 clientes de `synapse-gateway`), solo hay una
  vinculación activa de `ContextStore` a la vez por proceso de sandbox.

Las mismas carencias figuran junto a las del resto de Synapse en
[Limitaciones y hoja de ruta](../../reference/limitations-roadmap.md#synapse-mcp).
