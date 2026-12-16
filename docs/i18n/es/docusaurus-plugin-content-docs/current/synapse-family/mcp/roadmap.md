---
sidebar_position: 5
title: Hoja de ruta de MCP
description: Lo que las superficies de gateway MCP de Synapse todavía no soportan.
---

`synapse-gateway` monta un proxy MCP gobernado multitenant (`GET /mcp/servers`,
`ANY /mcp/{server}`) alimentado desde `config/mcp.toml` y `/internal/mcp/servers`, mientras que
`synapse-mcp` ofrece además un router independiente de loopback (`mcp_gateway_router`). Todavía
no se soporta:

- **Agregación de herramientas entre servidores.** No existe un espacio de nombres combinado en
  un único endpoint. Los clientes descubren los servidores autorizados mediante `GET /mcp/servers`
  y se conectan a cada servidor en su propia ruta `/mcp/<server>`.
- **Transporte upstream heredado HTTP+SSE.** Los servidores MCP upstream deben hablar MCP
  Streamable HTTP; los servidores que solo implementan el transporte HTTP+SSE obsoleto no se
  pueden registrar.
- **Recursos, prompts y otras capacidades MCP.** Solo se reenvían `tools/list` y `tools/call`.
- **Registros dinámicos en memoria por instancia.** Los servidores añadidos en caliente mediante
  `POST /internal/mcp/servers` residen en memoria en la instancia que recibió la llamada; define
  los servidores compartidos en toda la flota mediante `config/mcp.toml` (`SYNAPSE_MCP_PATH`).
- **Una única vinculación activa de `ContextStore` en `mcp_gateway_router` independiente.** Al
  integrar `synapse-mcp::mcp_gateway_router` de forma independiente con `synapse-context` (en
  lugar de usar el pool LRU multitenant de 256 clientes de `synapse-gateway`), solo hay una
  vinculación activa de `ContextStore` a la vez por proceso de sandbox.

Las mismas carencias figuran junto a las del resto de Synapse en
[Limitaciones y hoja de ruta](../../reference/limitations-roadmap.md#synapse-mcp).
