---
slug: jev-gemini-thought-levels
title: "How Synapse uses Jev to set Gemini's thought level per request"
authors: [rajwilkhu]
tags: [routing, vertex]
date: 2026-12-12T09:00
description: How Synapse's Jev router evaluates task difficulty and reasoning probability in one TypeSafe System One call, maps the resulting effort to Gemini thinkingLevel and thinkingBudget across standard and native Vertex lanes, and streams Gemini thoughts safely on reasoning_content.
---

Gemini 2.5 and Gemini 3 models on Google Cloud Vertex AI give you direct control over how hard the
model thinks before it speaks—via discrete `thinkingLevel` settings (`MINIMAL`, `LOW`, `MEDIUM`,
`HIGH`) on Gemini 3 and token-denominated `thinkingBudget` caps on Gemini 2.5 and native Vertex
requests.

In practice, hardcoding a single thinking configuration across an application route creates an
immediate trade-off:

- **Thinking tokens are billed as output tokens** and add sequential latency before the first answer
  token arrives.
- **Leaving thinking unset is not "zero thinking".** On many Gemini 2.5 and Gemini 3 models,
  omitting `thinkingConfig` falls back to **dynamic thinking**, where the model decides on its own
  to spend hundreds of reasoning tokens on a routine rewrite or lookup.
- **Pinning a low budget hurts hard prompts.** Locking an entire route to `LOW` (or `512` tokens)
  keeps everyday turns snappy, then starves race-condition debugging, mathematical proofs, and
  multi-file planning of the reasoning headroom they need.

Synapse solves this by putting **TypeSafe System One (Jev)** in front of Gemini. On a
`strategy = "jev"` route, Synapse makes a single bounded `/v1/systemone` call before dispatching to
Vertex AI, picks both the **Gemini model tier** and a **7-step reasoning `Effort`**, bumps that
effort one notch higher when step-by-step deduction is likely, and translates the result into the
exact `thinkingLevel` or `thinkingBudget` shape required by the active Vertex lane.

<!-- truncate -->

## The hidden trap of `effort = "none"` on Gemini

When teams first wire Gemini behind an OpenAI-compatible client, they often assume that sending no
reasoning parameter disables chain-of-thought. On OpenAI non-reasoning models, omitting
`reasoning_effort` is mandatory because those models reject the field outright—which is why
Synapse's `Effort::None` intentionally sends nothing on either lane.

On Gemini thinking models, however, *"send nothing"* means *"use the model's built-in default"*,
which is typically **dynamic thinking**. Even on a short prompt, dynamic thinking can easily double
completion token spend compared to an explicit `MINIMAL` or `LOW` cap.

That distinction shapes how you configure Jev tiers for Gemini:

- Use **`effort = "none"`** only on non-thinking models, or when you explicitly want Gemini's
  unbounded default behaviour.
- Use **`effort = "minimal"`** on easy Gemini 3 / 2.5 tiers when you want thinking actively clamped
  to the smallest level (`MINIMAL` or `512` tokens).

## Step 1: Two typed Jev questions in one sub-400 ms call

Let's configure a three-tier Gemini route in `config/routes.toml`:

```toml
[routes."gemini-auto"]
strategy = "jev"

[routes."gemini-auto".jev_router]
default_tier = "moderate"
model = "jev-latest"
timeout_ms = 400
min_confidence = 0.5
reasoning_threshold = 0.7

[[routes."gemini-auto".tiers]]
name = "trivial"
description = "Greetings, chit-chat, formatting rewrites, or one-line factual lookups"
effort = "minimal"
legs = [{ provider = "vertex", model = "gemini-3.5-flash-lite", region = "us" }]

[[routes."gemini-auto".tiers]]
name = "moderate"
description = "Everyday Q&A, summarising documents, structured extraction, or straightforward code edits"
effort = "low"
legs = [{ provider = "vertex", model = "gemini-3.6-flash", region = "global" }]

[[routes."gemini-auto".tiers]]
name = "hard"
description = "Multi-step systems architecture, mathematical proofs, subtle concurrency debugging, or complex refactors"
effort = "medium"
legs = [{ provider = "vertex", model = "gemini-3.1-pro-preview", region = "global" }]
```

When a client sends `POST /v1/chat/completions` with `"model": "gemini-auto"`, Synapse builds a
bounded ~24,000-character snapshot of the conversation (`jev_router::build_state`):

- `latest_user_message`: up to 16,000 characters (preserving the first 8,000 and last 8,000 characters if longer);
- `system_prompt`: up to 2,000 characters;
- `recent_history`: newest messages first up to the remaining character budget (2,000 characters per turn), restored in chronological order;
- `has_tools` and `has_images`: boolean flags indicating tool definitions, inline images, or `gs://` media URIs.

Synapse sends that state to `POST /v1/systemone` alongside two typed questions evaluated in a single
parallel pass:

```json
{
  "difficulty": {
    "type": "score",
    "instructions": "How demanding is it to produce a high-quality reply to `latest_user_message`, given `recent_history` and `system_prompt`?",
    "criteria": [
      "Greetings, chit-chat, formatting rewrites, or one-line factual lookups",
      "Everyday Q&A, summarising documents, structured extraction, or straightforward code edits",
      "Multi-step systems architecture, mathematical proofs, subtle concurrency debugging, or complex refactors"
    ]
  },
  "needs_reasoning": {
    "type": "noul",
    "instructions": "Does replying well to `latest_user_message` require careful step-by-step reasoning such as maths, logic, planning, or debugging?"
  }
}
```

Jev does not generate prose. It returns a probability-weighted `difficulty.score` (`0.0` to `2.0`)
with an epistemically calibrated `difficulty.confidence`, plus a `needs_reasoning.noul` probability
in `[0, 1]`.

## Step 2: Tier baseline + the `needs_reasoning` bump

Inside `crates/synapse-gateway/src/routing/effort.rs`, Synapse represents thought intensity on a
7-step ordered ladder:

```text
none ──► minimal ──► low ──► medium ──► high ──► xhigh ──► max
```

From Jev's two answers, `jev_router::select` computes the final effort in two independent steps:

1. **Select the starting tier**: If `difficulty.confidence >= min_confidence` (`0.5`), Synapse rounds
   `difficulty.score` to the nearest tier index (`(score + 0.5).floor()`). Below `min_confidence`,
   Synapse falls back to `default_tier` (`moderate`) and marks the response
   `x-synapse-routing-degraded: low_confidence`.
2. **Apply the reasoning bump**: Whenever `needs_reasoning.noul >= reasoning_threshold` (`0.7`),
   Synapse calls `Effort::bump()`, stepping the tier's configured `effort` **one level higher**
   (saturating at `max`).

Why separate `difficulty` from `needs_reasoning`? Because **surface scope and deductive depth are
not identical**:

- A prompt like *"What does this 10-line Rust function return when `x = i32::MIN`?"* is compact and
  single-purpose: Jev scores `difficulty` near `1.0` (`moderate`, served by fast `gemini-3.6-flash`),
  but scores `needs_reasoning = 0.89` because signed overflow semantics require careful step-by-step
  tracing. Synapse keeps the request on `gemini-3.6-flash` while bumping its effort from `low` to
  `medium`.
- Even if Jev is uncertain which tier description fits best (`confidence = 0.41` → `default_tier`),
  a high `needs_reasoning` score **still bumps the effort** on `default_tier`, protecting answer
  quality on ambiguous logical questions.
- And because `needs_reasoning` can bump `hard` (`effort = "medium"`) up to `high`, you can keep
  your `hard` tier's baseline at `medium` rather than overpaying for `high` on every large-context
  synthesis prompt.

If the chosen tier's legs fail with a transient `429` or `5xx`, `order_legs` walks harder tiers
first and easier tiers second (`escalation_order`), stamping **each tier's legs with that tier's own
effort** (plus the bump if active).

## Step 3: Translating `Effort` onto Gemini's two lanes

Once the route plan has stamped an `Effort` onto each `ChainLeg`, how that effort reaches Gemini
depends on which lane serves the request.

```mermaid
flowchart TD
    Req["POST /v1/chat/completions<br/>model: 'gemini-auto'"]
    Jev["TypeSafe Jev (/v1/systemone)<br/>difficulty (score) + needs_reasoning (noul)"]
    Plan["Route Planner<br/>Tier selection + Effort::bump()"]
    Lane{"vertex.* native<br/>triggers present?"}
    StdG3["Standard Lane · Gemini 3<br/>generationConfig.thinkingConfig.thinkingLevel"]
    StdG25["Standard Lane · Gemini 2.5<br/>generationConfig.thinkingConfig.thinkingBudget (coarse)"]
    Nat["Native Vertex Lane · :streamGenerateContent<br/>generationConfig.thinkingConfig.thinkingBudget (granular)"]

    Req --> Jev --> Plan --> Lane
    Lane -- "No (gemini-3*)" --> StdG3
    Lane -- "No (gemini-2.5*)" --> StdG25
    Lane -- "Yes (cache / schema / gs://)" --> Nat
```

### 1. Standard lane (`thinkingLevel` on Gemini 3, `thinkingBudget` on Gemini 2.5)

Plain OpenAI Chat Completions requests (messages, tools, `response_format`) ride the **standard
lane** (`executor.rs`), where Synapse converts `Effort` into `genai::chat::ReasoningEffort`. For
`provider = "vertex"`, the `genai` Vertex adapter inspects the target model name:

- **Models containing `gemini-3`** (such as `gemini-3.5-flash-lite`, `gemini-3.6-flash`, and
  `gemini-3.1-pro-preview`) receive Gemini 3's discrete `thinkingLevel` enum inside
  `generationConfig.thinkingConfig`.
- **Other Vertex Gemini models** (such as `gemini-2.5-flash` and `gemini-2.5-pro`) receive a
  3-step `thinkingBudget`.

### 2. Native Vertex lane (`thinkingBudget` via `with_leg_thinking`)

When a request includes a `vertex` extension block with `cached_content`, `response_schema`,
`thinking_config`, or a `gs://` `media_uris` entry, Synapse switches to the **native Vertex lane**
(`vertex_native.rs`) so none of those Google-specific capabilities are lost.

Right before calling `:streamGenerateContent?alt=sse`, `with_leg_thinking` (`gateway.rs`) converts
the leg's `Effort` via `Effort::thinking_budget()` into a fine-grained 6-step token budget inside
`generationConfig.thinkingConfig`:

```rust
pub fn thinking_budget(self) -> Option<u32> {
    match self {
        Self::None => Option::None,
        Self::Minimal => Some(512),
        Self::Low => Some(1024),
        Self::Medium => Some(4096),
        Self::High => Some(8192),
        Self::Xhigh => Some(16384),
        Self::Max => Some(24576),
    }
}
```

Here is the complete translation matrix across every Gemini path in Synapse:

| Synapse `Effort` | Standard lane · Gemini 3 (`thinkingLevel`) | Standard lane · Gemini 2.5 (`thinkingBudget`) | Native Vertex lane (`thinkingBudget`) |
|---|---|---|---|
| `none` | *not sent (model default)* | *not sent (model default)* | *not sent (model default)* |
| `minimal` | `"MINIMAL"` | `1000` | `512` |
| `low` | `"LOW"` | `1000` | `1024` |
| `medium` | `"MEDIUM"` | `8000` | `4096` |
| `high` | `"HIGH"` | `24000` | `8192` |
| `xhigh` | `"HIGH"` | `24000` | `16384` |
| `max` | `"HIGH"` | `24000` | `24576` |

Notice how cleanly native Vertex features compose with Jev routing: if you send a `cached_content`
handle and a strict `response_schema` to `"model": "gemini-auto"`, Jev still scores the prompt,
picks `trivial` / `moderate` / `hard`, bumps the effort if reasoning is needed, and injects the
matching `thinkingBudget` alongside your `cachedContent` and `responseSchema` in one
`generationConfig` payload.

## Client overrides: pinning thought level while keeping Jev tier selection

Sometimes a caller already knows the exact thought configuration a specific turn requires—for
example, a benchmark harness testing `thinkingLevel: "high"` with `includeThoughts: true`, or a
latency-critical UI autocomplete passing `"reasoning_effort": "minimal"`.

In Synapse, **an explicit client effort always wins on its active lane**, while Jev still chooses
which model tier serves the request:

- **On the standard lane**, pass OpenAI's `reasoning_effort` keyword (`"none"`, `"minimal"`,
  `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"`).
- **On the native Vertex lane**, pass `vertex.thinking_config`, which Synapse copies **verbatim**
  into `generationConfig.thinkingConfig`—meaning you can send Gemini 3's `thinkingLevel` or
  `includeThoughts: true` directly on the native lane as well:

```python
from openai import OpenAI

client = OpenAI(base_url="http://localhost:8080/v1", api_key="synapse-local")

stream = client.chat.completions.create(
    model="gemini-auto",
    stream=True,
    messages=[
        {
            "role": "user",
            "content": "Prove whether two concurrent writers can violate linearizability in this lock-free queue.",
        }
    ],
    extra_body={
        "vertex": {
            "thinking_config": {
                "thinkingLevel": "high",
                "includeThoughts": True,
            }
        }
    },
)
```

When a client supplies its own effort on the serving lane, Synapse skips `Effort::Tier` and stamps
`x-synapse-reasoning-effort: client` on the HTTP response headers so you can tell immediately
whether Jev or the caller set the thought level.

## Receiving Gemini's thoughts safely on `reasoning_content`

Controlling how much Gemini thinks raises an equally important response-side question: **what
happens to the `"thought": true` parts Vertex AI sends back?**

When `includeThoughts: true` is active on the native Vertex lane, Gemini streams internal reasoning
parts (`{"text": "**Checking invariants** ...", "thought": true}`) ahead of—or interleaved
with—normal answer parts. Merging those thought parts into `choices[0].message.content` would
pollute user-visible prose and immediately break JSON parsers under `response_schema`.

Starting in **Synapse v2.0.7**, the native Vertex lane separates thought parts onto a dedicated
`reasoning_content` channel (following the convention established by DeepSeek, vLLM, and
OpenRouter) instead of discarding them:

1. **`content` stays pure**: `is_thought_part` keeps every `"thought": true` fragment out of
   `choices[0].message.content` and `choices[0].delta.content`, even under strict
   `response_schema` constrained decoding.
2. **Live streaming & buffered `reasoning_content`**: Non-whitespace thought fragments emit as
   `choices[0].delta.reasoning_content` on SSE chunks and accumulate into
   `choices[0].message.reasoning_content` on buffered responses. When a response contains no
   thoughts, `reasoning_content` is omitted completely so callers see byte-identical OpenAI JSON.
3. **Independent output guardrail screening**: Reasoning traces are screened by your route's
   `output_scanners` policy through a dedicated `OutputGuard`. If a guardrail blocks something
   inside the model's internal reasoning, Synapse drops **only** `reasoning_content` and still
   delivers the clean answer—never failing a valid completion because of an internal scratchpad
   detour.

```python
for chunk in stream:
    delta = chunk.choices[0].delta
    thought = getattr(delta, "reasoning_content", None)
    if thought:
        print(f"[thinking] {thought}", end="", flush=True)
    if delta.content:
        print(delta.content, end="", flush=True)
```

## Multi-turn elastic thinking in the 2D Harness Router

The same Jev effort mechanics also power multi-turn agentic sessions on `POST /v1/responses` in the
[2D (`harness × model`) Jev router](/blog/jev-2d-harness-routing/):

- **Turn 1**: You ask an agent harness (`pi` or `claude-code` speaking `gemini_native` or
  `openai_chat`) to diagnose a flaky distributed test. Jev selects the `hard` tier
  (`gemini-3.1-pro-preview`) and bumps `effort` to `high`.
- **Turn 2 (`previous_response_id`)**: You follow up with *"Great, format the summary for our
  changelog."* Synapse keeps the harness session pinned so workspace state stays warm, re-scores the
  new turn with Jev, and down-shifts to `gemini-3.5-flash-lite` at `effort = "minimal"`—cutting
  both model cost and Gemini thinking overhead on routine follow-ups.

## Auditing every thought-level decision

Every response on `"gemini-auto"` tells you exactly what Jev decided and what effort Gemini ran
with:

```http
HTTP/1.1 200 OK
x-synapse-routing: jev
x-synapse-tier: moderate
x-synapse-reasoning-effort: medium
```

Here `moderate` was configured with `effort = "low"`, so `x-synapse-reasoning-effort: medium` tells
you at a glance that Jev's `needs_reasoning` probability crossed `0.7` and bumped Gemini's thought
level one step higher.

Behind the scenes, Synapse also records:

- **Structured logs** (`target = "synapse::routing"`): `routing.tier_decided`, `routing.effort`,
  `routing.difficulty_score`, `routing.confidence`, and `routing.needs_reasoning`.
- **Prometheus metrics**: `synapse_routing_decisions_total{route, tier, outcome}` and
  `synapse_routing_decision_duration_seconds{route}`.
- **Paired cost-ledger rows**: One `typesafe` row (`lane = "jev"`, `op = "route_decision"`) and one
  `vertex` completion row sharing the same `request_id`, letting you compare the fractions of a cent
  spent on Jev's System 1 decision against the Gemini output thinking tokens saved across your
  traffic.

## Try it out

- **Build your first Jev route**: [Route by difficulty with Jev tiers](/docs/get-started/tutorials/jev-tiers/)
- **Full effort & tier reference**: [Jev router guide](/docs/guides/jev-router/) and [Effort translation table](/docs/configuration/routes/#effort)
- **Native Vertex `thinking_config` & `response_schema`**: [Native Vertex features](/docs/guides/native-vertex/#thinking-configuration)
