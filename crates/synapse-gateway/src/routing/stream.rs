//! Lane-agnostic streaming primitives shared by both lanes and both consumers.
//! Pure: no I/O, no provider types. Heavily unit-tested.

use serde_json::{json, Value};

/// Why the model stopped. Maps to the OpenAI `finish_reason` string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FinishReason {
    #[default]
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
}

impl FinishReason {
    pub fn as_str(self) -> &'static str {
        match self {
            FinishReason::Stop => "stop",
            FinishReason::ToolCalls => "tool_calls",
            FinishReason::Length => "length",
            FinishReason::ContentFilter => "content_filter",
        }
    }
}

/// A fully-reassembled tool call (buffered output / final message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallOut {
    pub id: String,
    pub name: String,
    /// JSON arguments as a STRING (OpenAI wire shape), reassembled from fragments.
    pub arguments: String,
    /// Gemini 3+'s per-call "thought signature", carried opaquely end to
    /// end — Synapse never validates, interprets or synthesises it. `None`
    /// means absent; it must never become `Some(String::new())` (see
    /// `with_thought_signature`, which gates on `.trim()`). Shaped on the
    /// wire as `thought_signature`: Synapse's own addition to the wire
    /// contract, not an OpenAI field — the same posture `reasoning_content`
    /// already takes.
    pub signature: Option<String>,
}

/// One lane-agnostic streaming item. Both lanes normalize their upstream
/// events into this; both consumers read it.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamItem {
    /// A text content delta.
    Delta(String),
    /// A tool-call delta. `index` is the stable position within the (possibly
    /// parallel) tool-call set. `id`/`name` appear on the first delta for an
    /// index; later deltas carry only `args_fragment`. `signature` is
    /// Gemini 3+'s thought signature for this call — which delta carries it
    /// is provider-defined, so any delta may carry `Some` and the
    /// accumulator folds it in whenever it appears (see `Accumulator::push`).
    ToolCallDelta {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        signature: Option<String>,
        args_fragment: String,
    },
    /// Terminal item: usage + finish reason. Exactly one per successful stream.
    Done {
        input_tokens: u64,
        output_tokens: u64,
        finish_reason: FinishReason,
    },
    /// Output screening blocked the reply. Follows a `Done` with
    /// `FinishReason::ContentFilter` and ends the stream.
    Blocked {
        policy: String,
        scanners: Vec<String>,
    },
    /// A fragment of the model's reasoning / "thinking" trace — never answer
    /// content. It is emitted on a channel separate from `Delta` for exactly
    /// the reason `is_thought_part` (see `vertex_native.rs`) excludes thought
    /// parts from `content`: merging reasoning into the answer pollutes it
    /// and, under a `responseSchema`, invalidates structured output. Shaped
    /// on the wire as `reasoning_content` — a de-facto convention used by
    /// DeepSeek, vLLM and OpenRouter, not an OpenAI specification field.
    Reasoning(String),
}

/// Folds a stream of `StreamItem` into final content + tool calls + usage.
/// Used by the buffered consumer and (for the running totals) by the stream guard.
#[derive(Debug, Default)]
pub struct Accumulator {
    pub content: String,
    /// Concatenated `Reasoning` fragments. Never mixed into `content` — see
    /// `StreamItem::Reasoning`.
    pub reasoning: String,
    pub tool_calls: Vec<ToolCallOut>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub finish_reason: FinishReason,
    pub got_done: bool,
}

impl Accumulator {
    /// Fold one item into the running result.
    ///
    /// Assumes `ToolCallDelta.index` values are **dense and 0-based** — which both
    /// lanes guarantee by construction (the standard lane assigns indices by
    /// first-seen call id, the native lane by a running counter). A sparse index
    /// would leave empty `ToolCallOut` slots; we never produce one.
    pub fn push(&mut self, item: StreamItem) {
        match item {
            StreamItem::Delta(t) => self.content.push_str(&t),
            StreamItem::Reasoning(t) => self.reasoning.push_str(&t),
            StreamItem::ToolCallDelta {
                index,
                id,
                name,
                signature,
                args_fragment,
            } => {
                let i = index as usize;
                if self.tool_calls.len() <= i {
                    self.tool_calls.resize(
                        i + 1,
                        ToolCallOut {
                            id: String::new(),
                            name: String::new(),
                            arguments: String::new(),
                            // Absent by default, same as `id`/`name` default
                            // to empty — a slot created to hold a *later*
                            // index's fragments has seen no signature yet.
                            signature: None,
                        },
                    );
                }
                let slot = &mut self.tool_calls[i];
                if let Some(id) = id {
                    slot.id = id;
                }
                if let Some(name) = name {
                    slot.name = name;
                }
                // Unlike `id`/`name`, which the first fragment for an index
                // always carries, which fragment carries the signature is
                // provider-defined. Fold it in like `id`/`name`: a later
                // `Some` overwrites, a later `None` leaves whatever is
                // already there untouched — so one fragment carrying it and
                // a sibling not carrying it never regresses to absent.
                if let Some(signature) = signature {
                    slot.signature = Some(signature);
                }
                slot.arguments.push_str(&args_fragment);
            }
            StreamItem::Done {
                input_tokens,
                output_tokens,
                finish_reason,
            } => {
                self.input_tokens = input_tokens;
                self.output_tokens = output_tokens;
                self.finish_reason = finish_reason;
                self.got_done = true;
            }
            StreamItem::Blocked { .. } => {}
        }
    }

    pub fn has_tool_calls(&self) -> bool {
        !self.tool_calls.is_empty()
    }

    /// Serialize the accumulated result as an OpenAI `chat.completion` object.
    pub fn to_openai_response(&self, id: &str, model: &str) -> Value {
        let message = with_reasoning_content(
            if self.has_tool_calls() {
                json!({
                    "role": "assistant",
                    "content": Value::Null,
                    "tool_calls": self.tool_calls.iter().map(|c| with_thought_signature(json!({
                        "id": c.id,
                        "type": "function",
                        "function": { "name": c.name, "arguments": c.arguments },
                    }), &c.signature)).collect::<Vec<_>>(),
                })
            } else {
                json!({ "role": "assistant", "content": self.content })
            },
            &self.reasoning,
        );
        json!({
            "id": format!("chatcmpl-{id}"),
            "object": "chat.completion",
            "created": chrono::Utc::now().timestamp(),
            "model": model,
            "choices": [{ "index": 0, "message": message, "finish_reason": self.finish_reason.as_str() }],
            "usage": {
                "prompt_tokens": self.input_tokens,
                "completion_tokens": self.output_tokens,
                "total_tokens": self.input_tokens + self.output_tokens
            }
        })
    }
}

/// Attach `reasoning_content` to an OpenAI message object, but only when
/// `reasoning.trim()` is non-empty. `reasoning_content` is a de-facto
/// convention (DeepSeek, vLLM, OpenRouter) rather than an OpenAI
/// specification field — do not "correct" the name to a spec field, there
/// isn't one. A caller that never sees reasoning must see byte-identical
/// output: an empty or whitespace-only reasoning emits no key at all, since
/// a client that renders the first non-empty of `[thinking, reasoning,
/// text]` would otherwise show a blank "thinking" block.
fn with_reasoning_content(mut message: Value, reasoning: &str) -> Value {
    if !reasoning.trim().is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    message
}

/// Attach `thought_signature` to an OpenAI `tool_call` object (sibling of
/// `id`/`type`/`function`, not nested inside `function`), but only when
/// `signature` is `Some` and non-empty after `.trim()`. `thought_signature`
/// is Synapse's own addition to the wire contract — not an OpenAI field, the
/// same posture `reasoning_content` takes above — so do not "correct" the
/// name to a spec field; there isn't one. Absent-vs-empty matters the same
/// way it does for `reasoning_content`: a tool call with no signature must
/// emit byte-identical JSON to today, so a missing or whitespace-only
/// signature emits no key at all.
fn with_thought_signature(mut call: Value, signature: &Option<String>) -> Value {
    if let Some(sig) = signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        call["thought_signature"] = json!(sig);
    }
    call
}

/// Render one `StreamItem` as an OpenAI `chat.completion.chunk` object.
/// Tool-call deltas omit `id`/`function.name` when absent (continuation fragments).
pub fn stream_item_to_sse_json(item: &StreamItem, id: &str, model: &str) -> Value {
    let base = |delta: Value, finish: Value| {
        json!({
            "id": format!("chatcmpl-{id}"),
            "object": "chat.completion.chunk",
            "created": 0,
            "model": model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
        })
    };
    match item {
        StreamItem::Delta(t) => base(json!({ "content": t }), Value::Null),
        // Gate on the same rule as the buffered message path: an empty or
        // whitespace-only reasoning fragment emits no `reasoning_content`
        // key at all, not an empty one (see `with_reasoning_content`). This
        // layer can't skip the chunk entirely (`stream_item_to_sse_json`
        // must return a `Value`), so an empty delta stands in — ordinary in
        // OpenAI streams (the opening chunk routinely carries only a role)
        // and renders nothing on the client.
        StreamItem::Reasoning(t) => match t.trim().is_empty() {
            true => base(json!({}), Value::Null),
            false => base(json!({ "reasoning_content": t }), Value::Null),
        },
        StreamItem::ToolCallDelta {
            index,
            id: cid,
            name,
            signature,
            args_fragment,
        } => {
            let mut func = json!({ "arguments": args_fragment });
            if let Some(name) = name {
                func["name"] = json!(name);
            }
            let mut call = json!({ "index": index, "type": "function", "function": func });
            if let Some(cid) = cid {
                call["id"] = json!(cid);
            }
            let call = with_thought_signature(call, signature);
            base(json!({ "tool_calls": [call] }), Value::Null)
        }
        StreamItem::Done { finish_reason, .. } => base(json!({}), json!(finish_reason.as_str())),
        StreamItem::Blocked { policy, scanners } => json!({
            "error": {
                "type": "content_policy_violation",
                "code": "content_blocked",
                "message": format!(
                    "Response blocked by content policy '{policy}' (scanners: {})",
                    scanners.join(", ")
                ),
                "scanners": scanners,
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_reason_strings() {
        assert_eq!(FinishReason::Stop.as_str(), "stop");
        assert_eq!(FinishReason::ToolCalls.as_str(), "tool_calls");
        assert_eq!(FinishReason::Length.as_str(), "length");
    }

    #[test]
    fn accumulates_text_and_usage() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::Delta("Hel".into()));
        acc.push(StreamItem::Delta("lo".into()));
        acc.push(StreamItem::Done {
            input_tokens: 3,
            output_tokens: 2,
            finish_reason: FinishReason::Stop,
        });
        assert_eq!(acc.content, "Hello");
        assert!(acc.tool_calls.is_empty());
        assert_eq!(acc.input_tokens, 3);
        assert_eq!(acc.output_tokens, 2);
        assert_eq!(acc.finish_reason, FinishReason::Stop);
    }

    #[test]
    fn accumulates_parallel_tool_calls_from_fragments() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_a".into()),
            name: Some("f".into()),
            signature: None,
            args_fragment: "{\"x\":".into(),
        });
        acc.push(StreamItem::ToolCallDelta {
            index: 1,
            id: Some("call_b".into()),
            name: Some("g".into()),
            signature: None,
            args_fragment: "{\"y\":2}".into(),
        });
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: None,
            name: None,
            signature: None,
            args_fragment: "1}".into(),
        });
        acc.push(StreamItem::Done {
            input_tokens: 5,
            output_tokens: 9,
            finish_reason: FinishReason::ToolCalls,
        });
        assert_eq!(acc.tool_calls.len(), 2);
        assert_eq!(
            acc.tool_calls[0],
            ToolCallOut {
                id: "call_a".into(),
                name: "f".into(),
                arguments: "{\"x\":1}".into(),
                signature: None,
            }
        );
        assert_eq!(
            acc.tool_calls[1],
            ToolCallOut {
                id: "call_b".into(),
                name: "g".into(),
                arguments: "{\"y\":2}".into(),
                signature: None,
            }
        );
        assert_eq!(acc.finish_reason, FinishReason::ToolCalls);
    }

    #[test]
    fn buffered_json_text_response() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::Delta("hi".into()));
        acc.push(StreamItem::Done {
            input_tokens: 1,
            output_tokens: 1,
            finish_reason: FinishReason::Stop,
        });
        let v = acc.to_openai_response("abc", "gemini-3-pro");
        assert_eq!(v["object"], "chat.completion");
        assert_eq!(v["choices"][0]["message"]["content"], "hi");
        assert_eq!(v["choices"][0]["finish_reason"], "stop");
        assert_eq!(v["usage"]["total_tokens"], 2);
        assert!(v["choices"][0]["message"].get("tool_calls").is_none());
    }

    #[test]
    fn buffered_json_tool_call_response() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: None,
            args_fragment: "{}".into(),
        });
        acc.push(StreamItem::Done {
            input_tokens: 4,
            output_tokens: 2,
            finish_reason: FinishReason::ToolCalls,
        });
        let v = acc.to_openai_response("abc", "m");
        assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
        assert!(v["choices"][0]["message"]["content"].is_null());
        let tc = &v["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(tc["id"], "call_0");
        assert_eq!(tc["type"], "function");
        assert_eq!(tc["function"]["name"], "f");
        assert_eq!(tc["function"]["arguments"], "{}");
    }

    #[test]
    fn sse_text_chunk() {
        let v = stream_item_to_sse_json(&StreamItem::Delta("hi".into()), "abc", "m");
        assert_eq!(v["object"], "chat.completion.chunk");
        assert_eq!(v["choices"][0]["delta"]["content"], "hi");
        assert!(v["choices"][0]["finish_reason"].is_null());
    }

    #[test]
    fn sse_tool_call_chunk() {
        let item = StreamItem::ToolCallDelta {
            index: 2,
            id: Some("call_2".into()),
            name: Some("f".into()),
            signature: None,
            args_fragment: "{\"a\":1}".into(),
        };
        let v = stream_item_to_sse_json(&item, "abc", "m");
        // Full-literal comparison (not per-field spot checks), matching the
        // strength of the buffered shaper's
        // `a_tool_call_without_a_signature_is_byte_identical_to_today`: this
        // proves there is no stray `thought_signature` key, not merely that
        // one particular lookup of it comes back empty.
        assert_eq!(
            v["choices"][0]["delta"],
            json!({
                "tool_calls": [{
                    "index": 2,
                    "id": "call_2",
                    "type": "function",
                    "function": { "name": "f", "arguments": "{\"a\":1}" },
                }]
            })
        );
    }

    #[test]
    fn sse_done_chunk_sets_finish_reason() {
        let item = StreamItem::Done {
            input_tokens: 1,
            output_tokens: 1,
            finish_reason: FinishReason::ToolCalls,
        };
        let v = stream_item_to_sse_json(&item, "abc", "m");
        assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(v["choices"][0]["delta"], serde_json::json!({}));
    }

    #[test]
    fn accumulator_concatenates_reasoning_across_items() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::Reasoning("think1".into()));
        acc.push(StreamItem::Reasoning("think2".into()));
        assert_eq!(acc.reasoning, "think1think2");
        assert_eq!(acc.content, "");
    }

    #[test]
    fn response_carries_reasoning_content_on_the_message() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::Reasoning("let me think".into()));
        acc.push(StreamItem::Delta("the answer".into()));
        acc.push(StreamItem::Done {
            input_tokens: 1,
            output_tokens: 1,
            finish_reason: FinishReason::Stop,
        });
        let v = acc.to_openai_response("abc", "m");
        assert_eq!(
            v["choices"][0]["message"]["reasoning_content"],
            "let me think"
        );
        assert_eq!(v["choices"][0]["message"]["content"], "the answer");
    }

    #[test]
    fn response_without_reasoning_is_unchanged() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::Delta("hi".into()));
        acc.push(StreamItem::Done {
            input_tokens: 1,
            output_tokens: 1,
            finish_reason: FinishReason::Stop,
        });
        let v = acc.to_openai_response("abc", "m");
        let message = &v["choices"][0]["message"];
        assert_eq!(message, &json!({ "role": "assistant", "content": "hi" }));
        assert!(message.get("reasoning_content").is_none());
    }

    #[test]
    fn whitespace_only_reasoning_is_omitted() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::Reasoning("  \n\t ".into()));
        acc.push(StreamItem::Delta("hi".into()));
        acc.push(StreamItem::Done {
            input_tokens: 1,
            output_tokens: 1,
            finish_reason: FinishReason::Stop,
        });
        let v = acc.to_openai_response("abc", "m");
        assert!(v["choices"][0]["message"]
            .get("reasoning_content")
            .is_none());
    }

    #[test]
    fn sse_delta_carries_reasoning_content() {
        let v = stream_item_to_sse_json(&StreamItem::Reasoning("t".into()), "abc", "m");
        assert_eq!(
            v["choices"][0]["delta"],
            json!({ "reasoning_content": "t" })
        );
        assert_eq!(v["choices"][0]["finish_reason"], Value::Null);
    }

    #[test]
    fn sse_delta_without_reasoning_is_unchanged() {
        let v = stream_item_to_sse_json(&StreamItem::Delta("hi".into()), "abc", "m");
        assert_eq!(v["choices"][0]["delta"], json!({ "content": "hi" }));
    }

    #[test]
    fn reasoning_is_not_mistaken_for_a_tool_call() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::Reasoning("thinking".into()));
        acc.push(StreamItem::Delta("the answer".into()));
        acc.push(StreamItem::Done {
            input_tokens: 1,
            output_tokens: 1,
            finish_reason: FinishReason::Stop,
        });
        assert!(!acc.has_tool_calls());
        let v = acc.to_openai_response("abc", "m");
        assert_eq!(v["choices"][0]["message"]["content"], "the answer");
        assert!(!v["choices"][0]["message"]["content"].is_null());
    }

    #[test]
    fn whitespace_only_reasoning_delta_carries_no_key() {
        let v = stream_item_to_sse_json(&StreamItem::Reasoning("  \n\t ".into()), "abc", "m");
        assert!(v["choices"][0]["delta"].get("reasoning_content").is_none());
        assert_eq!(v["choices"][0]["delta"], json!({}));
        assert_eq!(v["choices"][0]["finish_reason"], Value::Null);
    }

    #[test]
    fn reasoning_only_message_keeps_an_empty_answer_content() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::Reasoning("let me think".into()));
        acc.push(StreamItem::Done {
            input_tokens: 1,
            output_tokens: 1,
            finish_reason: FinishReason::Stop,
        });
        let v = acc.to_openai_response("abc", "m");
        let message = &v["choices"][0]["message"];
        assert_eq!(message["reasoning_content"], "let me think");
        assert_eq!(message["content"], "");
        assert!(!message["content"].is_null());
    }

    #[test]
    fn accumulator_keeps_a_tool_call_signature() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: Some("sig-abc".into()),
            args_fragment: "{}".into(),
        });
        assert_eq!(acc.tool_calls[0].signature, Some("sig-abc".to_string()));
    }

    #[test]
    fn accumulator_leaves_signature_none_when_absent() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: None,
            args_fragment: "{}".into(),
        });
        assert_eq!(acc.tool_calls[0].signature, None);
        // The default must be absent, not an empty-string sentinel.
        assert_ne!(acc.tool_calls[0].signature, Some(String::new()));
    }

    #[test]
    fn a_later_fragment_without_a_signature_does_not_erase_an_earlier_one() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: Some("sig-first".into()),
            args_fragment: "{\"x\":".into(),
        });
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: None,
            name: None,
            signature: None,
            args_fragment: "1}".into(),
        });
        assert_eq!(acc.tool_calls[0].signature, Some("sig-first".to_string()));
        assert_eq!(acc.tool_calls[0].arguments, "{\"x\":1}");
    }

    #[test]
    fn response_carries_thought_signature_on_the_tool_call() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: Some("sig-xyz".into()),
            args_fragment: "{}".into(),
        });
        acc.push(StreamItem::Done {
            input_tokens: 1,
            output_tokens: 1,
            finish_reason: FinishReason::ToolCalls,
        });
        let v = acc.to_openai_response("abc", "m");
        assert_eq!(
            v["choices"][0]["message"]["tool_calls"][0]["thought_signature"],
            "sig-xyz"
        );
    }

    #[test]
    fn response_without_signature_has_no_thought_signature_key() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: None,
            args_fragment: "{}".into(),
        });
        acc.push(StreamItem::Done {
            input_tokens: 1,
            output_tokens: 1,
            finish_reason: FinishReason::ToolCalls,
        });
        let v = acc.to_openai_response("abc", "m");
        assert!(v["choices"][0]["message"]["tool_calls"][0]
            .get("thought_signature")
            .is_none());
    }

    #[test]
    fn empty_signature_is_not_emitted() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: Some("".into()),
            args_fragment: "{}".into(),
        });
        acc.push(StreamItem::Done {
            input_tokens: 1,
            output_tokens: 1,
            finish_reason: FinishReason::ToolCalls,
        });
        let v = acc.to_openai_response("abc", "m");
        assert!(v["choices"][0]["message"]["tool_calls"][0]
            .get("thought_signature")
            .is_none());
    }

    #[test]
    fn sse_empty_signature_is_not_emitted() {
        // The SSE shaper's own proof, independent of the buffered shaper's
        // test above — both happen to share `with_thought_signature`, but
        // this asserts the SSE path's behavior directly rather than
        // inferring it from the other shaper.
        let item = StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: Some("".into()),
            args_fragment: "{}".into(),
        };
        let v = stream_item_to_sse_json(&item, "abc", "m");
        assert!(v["choices"][0]["delta"]["tool_calls"][0]
            .get("thought_signature")
            .is_none());
    }

    #[test]
    fn sse_tool_call_delta_carries_the_signature() {
        let with_sig = StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: Some("sig-123".into()),
            args_fragment: "{}".into(),
        };
        let v = stream_item_to_sse_json(&with_sig, "abc", "m");
        assert_eq!(
            v["choices"][0]["delta"]["tool_calls"][0]["thought_signature"],
            "sig-123"
        );

        let without_sig = StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: None,
            args_fragment: "{}".into(),
        };
        let v = stream_item_to_sse_json(&without_sig, "abc", "m");
        assert!(v["choices"][0]["delta"]["tool_calls"][0]
            .get("thought_signature")
            .is_none());
    }

    /// The installed base's only proof: a tool call with no signature must
    /// emit byte-identical JSON to today's code, literally spelled out.
    #[test]
    fn a_tool_call_without_a_signature_is_byte_identical_to_today() {
        let mut acc = Accumulator::default();
        acc.push(StreamItem::ToolCallDelta {
            index: 0,
            id: Some("call_0".into()),
            name: Some("f".into()),
            signature: None,
            args_fragment: "{}".into(),
        });
        acc.push(StreamItem::Done {
            input_tokens: 4,
            output_tokens: 2,
            finish_reason: FinishReason::ToolCalls,
        });
        let v = acc.to_openai_response("abc", "m");
        let message = &v["choices"][0]["message"];
        assert_eq!(
            message,
            &json!({
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": [{
                    "id": "call_0",
                    "type": "function",
                    "function": { "name": "f", "arguments": "{}" },
                }],
            })
        );
    }
}
