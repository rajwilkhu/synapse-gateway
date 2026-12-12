---
slug: jev-gemini-thought-levels
title: "Cómo Synapse usa Jev para fijar el nivel de razonamiento de Gemini en cada petición"
authors: [rajwilkhu]
tags: [routing, vertex]
date: 2026-12-12T09:00
description: Cómo el router Jev de Synapse evalúa la dificultad de la tarea y la probabilidad de razonamiento en una sola llamada a TypeSafe System One, traduce el esfuerzo resultante a thinkingLevel y thinkingBudget de Gemini en los carriles estándar y Vertex nativo, y transmite los pensamientos de Gemini de forma segura en reasoning_content.
---

Los modelos Gemini 2.5 y Gemini 3 en Google Cloud Vertex AI permiten controlar directamente cuánto
razona el modelo antes de responder: mediante niveles discretos `thinkingLevel` (`MINIMAL`, `LOW`,
`MEDIUM`, `HIGH`) en Gemini 3 y límites de tokens `thinkingBudget` en Gemini 2.5 y en las peticiones
del carril Vertex nativo.

En la práctica, fijar una única configuración de razonamiento para toda una ruta de aplicación
plantea un dilema inmediato:

- **Los tokens de razonamiento se facturan como tokens de salida** y añaden latencia secuencial antes
  de que llegue el primer token de la respuesta.
- **No configurar el razonamiento no equivale a «cero razonamiento».** En muchos modelos Gemini 2.5
  y Gemini 3, omitir `thinkingConfig` activa el **razonamiento dinámico** por defecto del modelo, en
  el que Gemini puede gastar cientos de tokens internos en una simple reescritura o consulta rápida.
- **Fijar un presupuesto bajo penaliza las tareas complejas.** Limitar toda una ruta a `LOW` (o a
  `512` tokens) mantiene ágiles las preguntas cotidianas, pero deja sin margen de deducción la
  depuración de condiciones de carrera, las demostraciones matemáticas o la planificación entre
  varios archivos.

Synapse resuelve este problema situando **TypeSafe System One (Jev)** delante de Gemini. En una ruta
con `strategy = "jev"`, Synapse realiza una única llamada acotada a `/v1/systemone` antes de enviar
la petición a Vertex AI, elige tanto el **nivel de modelo Gemini** como un **`Effort` de razonamiento
en 7 escalones**, sube ese esfuerzo un escalón adicional cuando es probable que haga falta deducción
paso a paso y traduce el resultado al `thinkingLevel` o `thinkingBudget` exacto que exige el carril
de Vertex activo.

<!-- truncate -->

## La trampa oculta de `effort = "none"` en Gemini {#the-hidden-trap-of-effort--none-on-gemini}

Cuando los equipos conectan Gemini por primera vez detrás de un cliente compatible con OpenAI,
suelen asumir que no enviar ningún parámetro de razonamiento desactiva la cadena de pensamiento. En
los modelos de OpenAI sin razonamiento, omitir `reasoning_effort` es obligatorio porque esos modelos
rechazan el campo directamente; por eso `Effort::None` en Synapse no envía nada en ninguno de los
dos carriles.

Sin embargo, en los modelos Gemini con capacidad de pensamiento, *«no enviar nada»* significa *«usar
el comportamiento por defecto del modelo»*, que suele ser el **razonamiento dinámico**. Incluso en
un prompt breve, el razonamiento dinámico puede duplicar fácilmente el consumo de tokens de salida
frente a un límite explícito como `MINIMAL` o `LOW`.

Esa diferencia define cómo conviene configurar los niveles de Jev para Gemini:

- Usa **`effort = "none"`** únicamente en modelos sin razonamiento o cuando quieras de forma
  explícita el comportamiento dinámico por defecto de Gemini.
- Usa **`effort = "minimal"`** en los niveles sencillos de Gemini 3 / 2.5 cuando quieras acotar
  activamente el razonamiento al nivel mínimo (`MINIMAL` o `512` tokens).

## Paso 1: Dos preguntas tipadas a Jev en menos de 400 ms {#step-1-two-typed-jev-questions-in-one-sub-400-ms-call}

Configuremos una ruta Gemini de tres niveles en `config/routes.toml`:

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

Cuando un cliente envía `POST /v1/chat/completions` con `"model": "gemini-auto"`, Synapse construye
un resumen acotado de unos 24.000 caracteres de la conversación (`jev_router::build_state`):

- `latest_user_message`: hasta 16.000 caracteres (conservando los primeros 8.000 y los últimos 8.000 si es más largo);
- `system_prompt`: hasta 2.000 caracteres;
- `recent_history`: los mensajes más recientes primero hasta agotar el presupuesto restante (máximo 2.000 caracteres por turno), reordenados cronológicamente;
- `has_tools` y `has_images`: indicadores booleanos sobre definiciones de herramientas, imágenes en línea o URIs multimedia `gs://`.

Synapse envía ese estado a `POST /v1/systemone` junto con dos preguntas tipadas evaluadas en una
sola pasada en paralelo:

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

Jev no genera texto libre: devuelve una puntuación ponderada por probabilidad `difficulty.score`
(`0.0` a `2.0`) acompañada de una confianza calibrada `difficulty.confidence`, además de una
probabilidad `needs_reasoning.noul` en el rango `[0, 1]`.

## Paso 2: Esfuerzo base del nivel + el impulso `needs_reasoning` {#step-2-tier-baseline--the-needs_reasoning-bump}

En `crates/synapse-gateway/src/routing/effort.rs`, Synapse representa la intensidad de razonamiento
mediante una escala ordenada de 7 escalones:

```text
none ──► minimal ──► low ──► medium ──► high ──► xhigh ──► max
```

A partir de las dos respuestas de Jev, `jev_router::select` calcula el esfuerzo final en dos pasos
independientes:

1. **Seleccionar el nivel inicial**: Si `difficulty.confidence >= min_confidence` (`0.5`), Synapse
   redondea `difficulty.score` al índice del nivel más cercano (`(score + 0.5).floor()`). Por debajo
   de `min_confidence`, recurre a `default_tier` (`moderate`) y marca la respuesta con
   `x-synapse-routing-degraded: low_confidence`.
2. **Aplicar el aumento por razonamiento**: Siempre que `needs_reasoning.noul >= reasoning_threshold`
   (`0.7`), Synapse ejecuta `Effort::bump()`, subiendo el `effort` configurado del nivel **un
   escalón más** (con tope en `max`).

¿Por qué separar `difficulty` de `needs_reasoning`? Porque **el alcance superficial y la profundidad
deductiva no son lo mismo**:

- Una pregunta como *«¿Qué devuelve esta función de Rust de 10 líneas cuando `x = i32::MIN`?»* es
  breve y acotada: Jev puntúa `difficulty` cerca de `1.0` (`moderate`, servido por el rápido
  `gemini-3.6-flash`), pero puntúa `needs_reasoning = 0.89` porque el desbordamiento con signo exige
  seguir los pasos con cuidado. Synapse mantiene la petición en `gemini-3.6-flash`, pero eleva su
  esfuerzo de `low` a `medium`.
- Incluso si Jev duda sobre qué descripción de nivel encaja mejor (`confidence = 0.41` →
  `default_tier`), una puntuación alta en `needs_reasoning` **sigue elevando el esfuerzo** en
  `default_tier`, protegiendo la calidad en preguntas lógicas ambiguas.
- Además, como `needs_reasoning` puede subir `hard` (`effort = "medium"`) hasta `high`, puedes
  mantener la base del nivel `hard` en `medium` sin pagar `high` en todas las tareas de síntesis de
  contexto amplio.

Si los tramos del nivel elegido fallan con un `429` o `5xx` transitorio, `order_legs` recorre
primero los niveles más difíciles y después los más fáciles (`escalation_order`), estampando en
**los tramos de cada nivel su propio esfuerzo** (más el aumento si se activó).

## Paso 3: Traducción de `Effort` a los dos carriles de Gemini {#step-3-translating-effort-onto-geminis-two-lanes}

Una vez que el planificador ha asignado un `Effort` a cada `ChainLeg`, la forma en que ese esfuerzo
llega a Gemini depende del carril que sirva la petición.

```mermaid
flowchart TD
    Req["POST /v1/chat/completions<br/>model: 'gemini-auto'"]
    Jev["TypeSafe Jev (/v1/systemone)<br/>difficulty (score) + needs_reasoning (noul)"]
    Plan["Planificador de rutas<br/>Selección de nivel + Effort::bump()"]
    Lane{"¿Hay disparadores<br/>nativos vertex.*?"}
    StdG3["Carril estándar · Gemini 3<br/>generationConfig.thinkingConfig.thinkingLevel"]
    StdG25["Carril estándar · Gemini 2.5<br/>generationConfig.thinkingConfig.thinkingBudget (3 tramos)"]
    Nat["Carril Vertex nativo · :streamGenerateContent<br/>generationConfig.thinkingConfig.thinkingBudget (6 tramos)"]

    Req --> Jev --> Plan --> Lane
    Lane -- "No (gemini-3*)" --> StdG3
    Lane -- "No (gemini-2.5*)" --> StdG25
    Lane -- "Sí (caché / esquema / gs://)" --> Nat
```

### 1. Carril estándar (`thinkingLevel` en Gemini 3, `thinkingBudget` en Gemini 2.5)

Las peticiones estándar de OpenAI Chat Completions (mensajes, herramientas, `response_format`)
viajan por el **carril estándar** (`executor.rs`), donde Synapse convierte `Effort` en
`genai::chat::ReasoningEffort`. Para `provider = "vertex"`, el adaptador Vertex de `genai` examina
el nombre del modelo de destino:

- **Los modelos cuyo nombre contiene `gemini-3`** (como `gemini-3.5-flash-lite`, `gemini-3.6-flash`
  y `gemini-3.1-pro-preview`) reciben el enumerado discreto `thinkingLevel` de Gemini 3 dentro de
  `generationConfig.thinkingConfig`.
- **Los demás modelos Gemini en Vertex** (como `gemini-2.5-flash` y `gemini-2.5-pro`) reciben un
  `thinkingBudget` en tres escalones.

### 2. Carril Vertex nativo (`thinkingBudget` mediante `with_leg_thinking`)

Cuando una petición incluye un bloque de extensión `vertex` con `cached_content`, `response_schema`,
`thinking_config` o una URI `gs://` en `media_uris`, Synapse conmuta al **carril Vertex nativo**
(`vertex_native.rs`) para preservar todas esas capacidades nativas de Google Cloud.

Justo antes de invocar `:streamGenerateContent?alt=sse`, `with_leg_thinking` (`gateway.rs`)
convierte el `Effort` del tramo mediante `Effort::thinking_budget()` en un presupuesto granular de 6
escalones dentro de `generationConfig.thinkingConfig`:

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

Esta es la matriz completa de traducción en todas las rutas de Gemini dentro de Synapse:

| `Effort` en Synapse | Carril estándar · Gemini 3 (`thinkingLevel`) | Carril estándar · Gemini 2.5 (`thinkingBudget`) | Carril Vertex nativo (`thinkingBudget`) |
|---|---|---|---|
| `none` | *no se envía (por defecto del modelo)* | *no se envía (por defecto del modelo)* | *no se envía (por defecto del modelo)* |
| `minimal` | `"MINIMAL"` | `1000` | `512` |
| `low` | `"LOW"` | `1000` | `1024` |
| `medium` | `"MEDIUM"` | `8000` | `4096` |
| `high` | `"HIGH"` | `24000` | `8192` |
| `xhigh` | `"HIGH"` | `24000` | `16384` |
| `max` | `"HIGH"` | `24000` | `24576` |

Observa lo bien que se combinan las funcionalidades nativas de Vertex con el enrutamiento Jev: si
envías un identificador `cached_content` y un `response_schema` estricto a `"model": "gemini-auto"`,
Jev sigue puntuando el prompt, elige `trivial` / `moderate` / `hard`, sube el esfuerzo si hace falta
razonamiento e inyecta el `thinkingBudget` correspondiente junto a tu `cachedContent` y
`responseSchema` en un único `generationConfig`.

## Prioridad del cliente: fijar el nivel de pensamiento conservando la elección de nivel de Jev {#client-overrides-pinning-thought-level-while-keeping-jev-tier-selection}

En ocasiones el cliente ya conoce la configuración exacta de razonamiento que requiere una llamada
concreta; por ejemplo, un banco de pruebas que evalúa `thinkingLevel: "high"` con
`includeThoughts: true`, o un autocompletado interactivo sensible a la latencia que envía
`"reasoning_effort": "minimal"`.

En Synapse, **el esfuerzo explícito del cliente siempre gana en su carril activo**, mientras Jev
sigue eligiendo qué nivel de modelo atiende la petición:

- **En el carril estándar**, pasa la palabra clave `reasoning_effort` de OpenAI (`"none"`,
  `"minimal"`, `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"`).
- **En el carril Vertex nativo**, pasa `vertex.thinking_config`, que Synapse copia **tal cual** en
  `generationConfig.thinkingConfig`; esto te permite enviar `thinkingLevel` de Gemini 3 o
  `includeThoughts: true` directamente también en el carril nativo:

```python
from openai import OpenAI

client = OpenAI(base_url="http://localhost:8080/v1", api_key="synapse-local")

stream = client.chat.completions.create(
    model="gemini-auto",
    stream=True,
    messages=[
        {
            "role": "user",
            "content": "Demuestra si dos escritores concurrentes pueden violar la linealizabilidad en esta cola sin bloqueos.",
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

Cuando el cliente indica su propio esfuerzo en el carril que sirve la petición, Synapse omite
`Effort::Tier` e incluye `x-synapse-reasoning-effort: client` en los encabezados HTTP de respuesta
para distinguir de inmediato si el nivel de razonamiento lo fijó Jev o el llamador.

## Recepción segura de los pensamientos de Gemini en `reasoning_content` {#receiving-geminis-thoughts-safely-on-reasoning_content}

Controlar cuánto piensa Gemini plantea una cuestión igual de importante en la respuesta: **¿qué
ocurre con las partes `"thought": true` que devuelve Vertex AI?**

Cuando `includeThoughts: true` está activo en el carril Vertex nativo, Gemini transmite fragmentos
de razonamiento interno (`{"text": "**Comprobando invariantes** ...", "thought": true}`) antes de
las partes de respuesta normales o intercalados con ellas. Mezclar esos pensamientos en
`choices[0].message.content` contaminaría el texto visible para el usuario y rompería al instante
los analizadores JSON bajo `response_schema`.

Desde **Synapse v2.0.7**, el carril Vertex nativo separa las partes de pensamiento en un canal
dedicado `reasoning_content` (siguiendo la convención de facto de DeepSeek, vLLM y OpenRouter) en
lugar de descartarlas:

1. **`content` permanece intacto**: `is_thought_part` mantiene cualquier fragmento `"thought": true`
   fuera de `choices[0].message.content` y `choices[0].delta.content`, incluso bajo decodificación
   restringida con `response_schema`.
2. **`reasoning_content` en streaming y en respuestas completas**: Los fragmentos de pensamiento con
   contenido no vacío se emiten como `choices[0].delta.reasoning_content` en cada evento SSE y se
   acumulan en `choices[0].message.reasoning_content` en las respuestas sin streaming. Cuando una
   respuesta no incluye pensamientos, `reasoning_content` se omite por completo para que los
   clientes reciban un JSON idéntico byte a byte.
3. **Escaneo de guardarraíles de salida independiente**: Las trazas de razonamiento pasan por los
   `output_scanners` de la política de la ruta mediante su propio `OutputGuard`. Si un guardarraíl
   bloquea algún patrón dentro del razonamiento interno del modelo, Synapse descarta **únicamente**
   `reasoning_content` y entrega igualmente la respuesta limpia, sin hacer fallar una respuesta
   válida por un desvío en el borrador interno.

```python
for chunk in stream:
    delta = chunk.choices[0].delta
    thought = getattr(delta, "reasoning_content", None)
    if thought:
        print(f"[pensando] {thought}", end="", flush=True)
    if delta.content:
        print(delta.content, end="", flush=True)
```

## Razonamiento elástico multiturno en el enrutador 2D de arneses {#multi-turn-elastic-thinking-in-the-2d-harness-router}

Los mismos mecanismos de esfuerzo de Jev impulsan también las sesiones agénticas multiturno en
`POST /v1/responses` dentro del [enrutador Jev 2D (`arnés × modelo`)](/blog/jev-2d-harness-routing/):

- **Turno 1**: Pides a un arnés de agente (`pi` o `claude-code` hablando `gemini_native` u
  `openai_chat`) que diagnostique un test distribuido inestable. Jev selecciona el nivel `hard`
  (`gemini-3.1-pro-preview`) y eleva `effort` a `high`.
- **Turno 2 (`previous_response_id`)**: Continúas con *«Perfecto, dale formato de resumen para el
  changelog»*. Synapse mantiene fijada la base del arnés para conservar el estado del espacio de
  trabajo, vuelve a puntuar el nuevo turno con Jev y reduce el modelo a `gemini-3.5-flash-lite` con
  `effort = "minimal"`, recortando tanto el coste del modelo como la sobrecarga de razonamiento de
  Gemini en los turnos de seguimiento rutinarios.

## Auditoría de cada decisión de nivel de razonamiento {#auditing-every-thought-level-decision}

Cada respuesta de `"gemini-auto"` indica con exactitud qué decidió Jev y con qué esfuerzo se ejecutó
Gemini:

```http
HTTP/1.1 200 OK
x-synapse-routing: jev
x-synapse-tier: moderate
x-synapse-reasoning-effort: medium
```

Aquí `moderate` tenía configurado `effort = "low"`, de modo que `x-synapse-reasoning-effort: medium`
confirma de un vistazo que la probabilidad `needs_reasoning` de Jev superó `0.7` y subió un escalón
el nivel de razonamiento de Gemini.

Además, en segundo plano Synapse registra:

- **Logs estructurados** (`target = "synapse::routing"`): `routing.tier_decided`, `routing.effort`,
  `routing.difficulty_score`, `routing.confidence` y `routing.needs_reasoning`.
- **Métricas de Prometheus**: `synapse_routing_decisions_total{route, tier, outcome}` y
  `synapse_routing_decision_duration_seconds{route}`.
- **Filas emparejadas en el registro de costes**: Una fila `typesafe` (`lane = "jev"`,
  `op = "route_decision"`) y una fila de completado `vertex` unidas por el mismo `request_id`, lo
  que permite comparar las fracciones de céntimo invertidas en la decisión de Sistema 1 de Jev
  frente a los tokens de razonamiento de salida ahorrados en Gemini en todo tu tráfico.

## Pruébalo {#try-it-out}

- **Crea tu primera ruta Jev**: [Enrutar por dificultad con niveles de Jev](/docs/get-started/tutorials/jev-tiers/)
- **Referencia completa de esfuerzos y niveles**: [Guía del router Jev](/docs/guides/jev-router/) y [Tabla de traducción de esfuerzos](/docs/configuration/routes/#effort)
- **`thinking_config` y `response_schema` en Vertex nativo**: [Funcionalidades nativas de Vertex](/docs/guides/native-vertex/#thinking-configuration)
