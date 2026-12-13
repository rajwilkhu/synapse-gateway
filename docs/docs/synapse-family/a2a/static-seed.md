---
sidebar_position: 2
title: Static seed
description: Seed the A2A registry at gateway startup from a2a.toml, assign per-agent guardrail policies, and how the gateway fetches each agent's card.
---

List agents in a seed file when they should be in the catalogue from the moment the gateway
starts, on every instance, without anyone calling the admin API.

## The seed file

The gateway reads the file named by `SYNAPSE_A2A_PATH`, by default `config/a2a.toml`
relative to its working directory (`/app/config/a2a.toml` in the Docker image). Each agent is
an `[[a2a_agents]]` table:

```toml
[[a2a_agents]]
id = "invoice-agent"
name = "Invoice agent"
description = "Extracts line items from invoices"
endpoint_url = "http://invoice-svc.internal:8000/a2a"
card_url = "http://invoice-svc.internal:8000/.well-known/agent-card.json"
tags = ["finance"]
policy = "strict-pii"

[[a2a_agents]]
id = "ghg-emissions"
name = "GHG emissions"
description = "Estimates greenhouse gas emissions"
endpoint_url = "http://ghg-svc.internal:8000/a2a"
card_url = "http://ghg-svc.internal:8000/.well-known/agent-card.json"
tags = ["ghg", "emissions"]
ttl_seconds = 86400
```

`id`, `name`, `description`, `endpoint_url` and `card_url` are required; `tags`, `ttl_seconds`,
and `policy` are optional:

- `id` must be 1 to 128 ASCII characters from `[A-Za-z0-9._-]`, and cannot be `.` or `..`. An
  entry with an invalid `id` is skipped with a warning during seeding.
- `policy` names the guardrail policy from `guardrails.toml` used to screen requests and
  responses on `POST /a2a/agents/{id}`. Surrounding whitespace is trimmed, and an omitted or
  blank `policy` falls back to `"default"` when proxied.

Unlike a registration through the admin API, the seed file has no `card` field: the gateway
fetches the card at startup, stores the private `endpoint_url` internally, and rewrites public
discovery responses to point at `{gateway}/a2a/agents/{id}`. Every key is described in
[Configuration keys](../../reference/configuration-keys.md#a2atoml).

## What happens at startup

- **No file:** the registry starts empty and the gateway logs that it found no seed file.
- **A file that can't be read or parsed:** the gateway doesn't start.
- **Undefined `policy` under `SYNAPSE_GUARDRAILS=required`:** before fetching any cards, the
  gateway checks every explicit `policy` in `a2a.toml` against `guardrails.toml`. If the
  guardrails file is missing or doesn't define a named policy, the gateway refuses to start
  (under `SYNAPSE_GUARDRAILS=optional`, it logs a warning instead).
- **Otherwise,** the gateway handles the agents one after another, before it starts serving:
  1. If `id` fails validation (`1..=128` `[A-Za-z0-9._-]` characters, not `.` or `..`), the
     entry is skipped with a warning before any HTTP call is made.
  2. It fetches the card with `GET card_url`, allowing 15 seconds per attempt.
  3. Connection errors, timeouts, `5xx` and `429` responses are retried up to twice, with
     exponential backoff starting at 200 ms. Any other non-`2xx` status, or a body that
     isn't JSON, fails at once.
  4. If the card can't be fetched, the agent is skipped with a warning and the gateway
     carries on without it. An agent host that is still starting can't stop the gateway
     from coming up.
  5. Otherwise the agent is registered with the fetched card.

The card is fetched once. The registry doesn't refresh it later, so an agent whose card
changes needs a gateway restart, or a `DELETE` and `POST` through the
[admin API](./admin-api.md).

Because seeding is sequential and blocks startup, an unreachable agent host adds up to about
45 seconds to startup. Keep the file to agents whose hosts are usually up.

## Registration semantics

Registration is **first-writer-wins**, for the seed file and the admin API alike:

- An `id` that is already registered is not replaced. A duplicate `id` in the seed file is
  skipped with a warning, and the first entry stays.
- To replace an agent, `DELETE` it and register it again.

## Expiry

With `ttl_seconds`, a seeded agent leaves the catalogue that many seconds after the gateway
started. Leave it out for agents that should stay for the life of the process. See
[Expiry](./discovery.md#expiry).
