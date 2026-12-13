//! The text leaves a guard scans on each lane, as mutable references so masks
//! write back in place. Each segment is scanned as its leaves joined with
//! `SEPARATOR`.

use serde_json::{Map, Value};

use crate::routing::request::ChatRequest;

pub type Segment<'a> = Vec<&'a mut String>;

pub const SEPARATOR: &str = "\n";

/// A segment's scan text.
pub fn joined(seg: &[&mut String]) -> String {
    seg.iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(SEPARATOR)
}

/// One segment: the text of `system`, `user` and `tool` messages, string
/// content or the `text` of content parts. A message whose text is empty
/// contributes nothing.
pub fn chat_leaves(req: &mut ChatRequest) -> Vec<Segment<'_>> {
    vec![req
        .messages
        .iter_mut()
        .filter(|m| matches!(m.role.as_str(), "system" | "user" | "tool"))
        .flat_map(|m| content_leaves(&mut m.content))
        .collect()]
}

fn content_leaves(content: &mut Value) -> Vec<&mut String> {
    match content {
        Value::String(s) if !s.is_empty() => vec![s],
        Value::Array(parts) => {
            let leaves: Vec<&mut String> = parts
                .iter_mut()
                .filter_map(|p| match p.get_mut("text") {
                    Some(Value::String(s)) => Some(s),
                    _ => None,
                })
                .collect();
            let blank = leaves.iter().all(|s| s.is_empty()) && leaves.len() <= 1;
            if blank {
                Vec::new()
            } else {
                leaves
            }
        }
        _ => Vec::new(),
    }
}

/// One segment for a Gemini request body: the system instruction's text, plus
/// every non-model turn's text parts and the string leaves of its function
/// responses. Turns come from `contents` (generation) and `content`
/// (embedding); a batch body's `requests` are read the same way. Model turns
/// in `contents` (any case), function calls and inline or file data are
/// skipped; embedding `content` is read whatever its role. camelCase
/// and snake_case keys are both read, and both when both are present. A
/// repeated field may be an array or a single object.
pub fn gemini_leaves(body: &mut Value) -> Vec<Segment<'_>> {
    vec![gemini_text(body)]
}

fn gemini_text(body: &mut Value) -> Vec<&mut String> {
    let Some(obj) = body.as_object_mut() else {
        return Vec::new();
    };
    let [camel, snake, contents, content, requests] = pick(
        obj,
        [
            "systemInstruction",
            "system_instruction",
            "contents",
            "content",
            "requests",
        ],
    );
    let system = [camel, snake]
        .into_iter()
        .flatten()
        .filter_map(|s| s.get_mut("parts"))
        .flat_map(parts_leaves);
    let turns = items_mut(contents)
        .filter(|c| !is_model_turn(c))
        .chain(items_mut(content))
        .filter_map(|c| c.get_mut("parts"))
        .flat_map(parts_leaves);
    let batch = items_mut(requests).flat_map(gemini_text);
    system.chain(turns).chain(batch).collect()
}

/// Keys whose values are encoded media or media references, not text.
const MEDIA_KEYS: &[&str] = &[
    "bytesBase64Encoded",
    "gcsUri",
    "inlineData",
    "inline_data",
    "fileData",
    "file_data",
];

/// One segment of every string leaf in a body whose shape is not known, such
/// as a Vertex `predict` body. Numbers, booleans, object keys and values under
/// encoded-media keys (`bytesBase64Encoded`, `gcsUri`, `inlineData`,
/// `fileData`) are skipped.
pub fn body_leaves(body: &mut Value) -> Vec<Segment<'_>> {
    vec![text_leaves(body)]
}

fn text_leaves(v: &mut Value) -> Vec<&mut String> {
    match v {
        Value::String(s) => vec![s],
        Value::Array(items) => items.iter_mut().flat_map(text_leaves).collect(),
        Value::Object(map) => map
            .iter_mut()
            .filter(|(k, _)| !MEDIA_KEYS.contains(&k.as_str()))
            .flat_map(|(_, v)| text_leaves(v))
            .collect(),
        _ => Vec::new(),
    }
}

/// One segment for a Jev System One body: every string leaf of `state` and
/// `questions`. Numbers, booleans and object keys are skipped.
pub fn jev_leaves(body: &mut Value) -> Vec<Segment<'_>> {
    let Some(obj) = body.as_object_mut() else {
        return vec![Vec::new()];
    };
    let [state, questions] = pick(obj, ["state", "questions"]);
    vec![[state, questions]
        .into_iter()
        .flatten()
        .flat_map(string_leaves)
        .collect()]
}

/// One segment per embedding input.
pub fn embedding_leaves(inputs: &mut [String]) -> Vec<Segment<'_>> {
    inputs.iter_mut().map(|s| vec![s]).collect()
}

/// Read-only or task-control A2A JSON-RPC methods that carry no prompt text.
const A2A_CONTROL_METHODS: &[&str] = &[
    "tasks/get",
    "tasks/cancel",
    "tasks/resubscribe",
    "tasks/pushNotificationConfig/get",
    "tasks/pushNotificationConfig/list",
    "tasks/pushNotificationConfig/delete",
    "agent/authenticatedExtendedCard",
];

/// Encoded-media or URI reference keys used in A2A payloads in addition to
/// [`MEDIA_KEYS`].
const A2A_MEDIA_KEYS: &[&str] = &[
    "bytes",
    "uri",
    "fileWithBytes",
    "file_with_bytes",
    "fileWithUri",
    "file_with_uri",
];

/// Input segments for an A2A JSON-RPC request's `params`. Read-only and
/// task-control methods return zero segments; message/task-submission methods
/// scan `params.message.parts[*].text` (or fall back to non-media string
/// leaves of `params` when `message.parts` is absent).
pub fn a2a_request_leaves<'a>(method: &str, params: &'a mut Value) -> Vec<Segment<'a>> {
    if A2A_CONTROL_METHODS.contains(&method) {
        return Vec::new();
    }
    let has_message_parts = params
        .get("message")
        .and_then(|m| m.get("parts"))
        .is_some_and(|p| p.is_array() || p.is_object());
    if has_message_parts {
        let leaves = params
            .get_mut("message")
            .and_then(|m| m.get_mut("parts"))
            .map(a2a_parts_leaves)
            .unwrap_or_default();
        return vec![leaves];
    }
    vec![a2a_fallback_leaves(params)]
}

/// Output segment for an A2A JSON-RPC `result` object across flat v0.2/v0.3
/// shapes and v1.0 wrapper keys (`task`, `message`, `statusUpdate` /
/// `status_update`, `artifactUpdate` / `artifact_update`), skipping echoed
/// user turns (`role == "user"` / `"ROLE_USER"`).
pub fn a2a_result_leaves(result: &mut Value) -> Vec<Segment<'_>> {
    vec![a2a_payload_leaves(result)]
}

fn a2a_payload_leaves(v: &mut Value) -> Vec<&mut String> {
    let Some(obj) = v.as_object_mut() else {
        return Vec::new();
    };
    let is_user = is_user_role_map(obj);
    let [parts, status, artifacts, artifact, history, task, message, status_update_camel, status_update_snake, artifact_update_camel, artifact_update_snake] =
        pick(
            obj,
            [
                "parts",
                "status",
                "artifacts",
                "artifact",
                "history",
                "task",
                "message",
                "statusUpdate",
                "status_update",
                "artifactUpdate",
                "artifact_update",
            ],
        );
    let direct = match is_user {
        true => Vec::new(),
        false => parts.map(a2a_parts_leaves).unwrap_or_default(),
    };
    let status_msg = status
        .and_then(|s| s.get_mut("message"))
        .map(a2a_message_leaves)
        .unwrap_or_default();
    let artifact_list = items_mut(artifacts)
        .chain(items_mut(artifact))
        .filter_map(|a| a.get_mut("parts"))
        .flat_map(a2a_parts_leaves);
    let hist = items_mut(history).flat_map(a2a_message_leaves);
    let wrapped = [
        task,
        message,
        status_update_camel,
        status_update_snake,
        artifact_update_camel,
        artifact_update_snake,
    ]
    .into_iter()
    .flatten()
    .flat_map(a2a_payload_leaves);

    direct
        .into_iter()
        .chain(status_msg)
        .chain(artifact_list)
        .chain(hist)
        .chain(wrapped)
        .collect()
}

fn a2a_message_leaves(msg: &mut Value) -> Vec<&mut String> {
    let Some(obj) = msg.as_object_mut() else {
        return Vec::new();
    };
    if is_user_role_map(obj) {
        return Vec::new();
    }
    obj.get_mut("parts")
        .map(a2a_parts_leaves)
        .unwrap_or_default()
}

fn is_user_role_map(obj: &Map<String, Value>) -> bool {
    obj.get("role")
        .and_then(Value::as_str)
        .is_some_and(|r| r.eq_ignore_ascii_case("user") || r.eq_ignore_ascii_case("role_user"))
}

fn a2a_parts_leaves(parts: &mut Value) -> Vec<&mut String> {
    items_mut(Some(parts))
        .filter_map(|p| match p.get_mut("text") {
            Some(Value::String(s)) => Some(s),
            _ => None,
        })
        .collect()
}

fn a2a_fallback_leaves(v: &mut Value) -> Vec<&mut String> {
    match v {
        Value::String(s) => vec![s],
        Value::Array(items) => items.iter_mut().flat_map(a2a_fallback_leaves).collect(),
        Value::Object(map) => map
            .iter_mut()
            .filter(|(k, _)| {
                !MEDIA_KEYS.contains(&k.as_str()) && !A2A_MEDIA_KEYS.contains(&k.as_str())
            })
            .flat_map(|(_, v)| a2a_fallback_leaves(v))
            .collect(),
        _ => Vec::new(),
    }
}

/// The values under `keys`, in `keys` order.
fn pick<'a, const N: usize>(
    obj: &'a mut Map<String, Value>,
    keys: [&str; N],
) -> [Option<&'a mut Value>; N] {
    let mut slots: [Option<&'a mut Value>; N] = std::array::from_fn(|_| None);
    for (k, v) in obj.iter_mut() {
        if let Some(i) = keys.iter().position(|key| key == k) {
            slots[i] = Some(v);
        }
    }
    slots
}

fn is_model_turn(c: &Value) -> bool {
    c.get("role")
        .and_then(Value::as_str)
        .is_some_and(|r| r.eq_ignore_ascii_case("model"))
}

/// The elements of a repeated field sent as an array, or the field itself when
/// sent as a single object.
fn items_mut(v: Option<&mut Value>) -> Box<dyn Iterator<Item = &mut Value> + '_> {
    match v {
        Some(Value::Array(a)) => Box::new(a.iter_mut()),
        Some(o @ Value::Object(_)) => Box::new(std::iter::once(o)),
        _ => Box::new(std::iter::empty()),
    }
}

fn parts_leaves(parts: &mut Value) -> Vec<&mut String> {
    items_mut(Some(parts))
        .flat_map(|p| {
            let Some(obj) = p.as_object_mut() else {
                return Vec::new();
            };
            let [text, camel, snake] = pick(obj, ["text", "functionResponse", "function_response"]);
            let text = text.and_then(|t| match t {
                Value::String(s) => Some(s),
                _ => None,
            });
            let tool = [camel, snake]
                .into_iter()
                .flatten()
                .filter_map(|f| f.get_mut("response"))
                .flat_map(string_leaves);
            text.into_iter().chain(tool).collect()
        })
        .collect()
}

fn string_leaves(v: &mut Value) -> Vec<&mut String> {
    match v {
        Value::String(s) => vec![s],
        Value::Array(items) => items.iter_mut().flat_map(string_leaves).collect(),
        Value::Object(map) => map.values_mut().flat_map(string_leaves).collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use crate::routing::request::ChatRequest;

    fn one(v: Vec<Segment<'_>>) -> String {
        assert_eq!(v.len(), 1);
        joined(&v[0])
    }

    #[test]
    fn gemini_scans_system_user_text_and_tool_results() {
        let mut body = json!({
            "systemInstruction": {"parts": [{"text": "SYS"}]},
            "contents": [
                {"role": "user", "parts": [{"text": "USER"}, {"inlineData": {"mimeType": "image/png", "data": "QUJD"}}]},
                {"role": "model", "parts": [{"text": "MODEL"}, {"functionCall": {"name": "f", "args": {"q": "CALLARG"}}}]},
                {"parts": [{"text": "NOROLE"}]},
                {"role": "user", "parts": [{"functionResponse": {"name": "f", "response": {"out": ["TOOL1", {"deep": "TOOL2"}], "n": 3}}}]},
                {"role": "function", "parts": [{"functionResponse": {"name": "f", "response": {"out": "LEGACY"}}}]}
            ]
        });
        let s = one(gemini_leaves(&mut body));
        for want in ["SYS", "USER", "NOROLE", "TOOL1", "TOOL2", "LEGACY"] {
            assert!(s.contains(want), "missing {want} in {s}");
        }
        for skip in ["MODEL", "CALLARG", "QUJD"] {
            assert!(!s.contains(skip), "should not scan {skip}: {s}");
        }
    }

    #[test]
    fn gemini_accepts_snake_case_keys() {
        let mut body = json!({
            "system_instruction": {"parts": [{"text": "SYS"}]},
            "contents": [{"role": "user", "parts": [{"function_response": {"name": "f", "response": {"out": "TOOL"}}}]}]
        });
        let s = one(gemini_leaves(&mut body));
        assert!(s.contains("SYS") && s.contains("TOOL"), "{s}");
    }

    #[test]
    fn gemini_scans_both_spellings_when_both_are_present() {
        let mut body = json!({
            "systemInstruction": {"parts": [{"text": "CLEANSYS"}]},
            "system_instruction": {"parts": [{"text": "MARKSYS"}]},
            "contents": [{"role": "user", "parts": [{
                "functionResponse": {"name": "f", "response": {"out": "CLEANTOOL"}},
                "function_response": {"name": "f", "response": {"out": "MARKTOOL"}}
            }]}]
        });
        let s = one(gemini_leaves(&mut body));
        for want in ["CLEANSYS", "MARKSYS", "CLEANTOOL", "MARKTOOL"] {
            assert!(s.contains(want), "missing {want} in {s}");
        }
    }

    #[test]
    fn gemini_scans_single_object_contents_and_parts() {
        let mut body = json!({
            "systemInstruction": {"parts": {"text": "SYS"}},
            "contents": {"role": "user", "parts": {"text": "USER"}}
        });
        let s = one(gemini_leaves(&mut body));
        assert!(s.contains("SYS") && s.contains("USER"), "{s}");
    }

    #[test]
    fn gemini_roles_match_case_insensitively() {
        let mut body = json!({"contents": [
            {"role": "USER", "parts": [{"text": "UPPERUSER"}]},
            {"role": "MODEL", "parts": [{"text": "UPPERMODEL"}]},
            {"role": "Model", "parts": [{"text": "MIXEDMODEL"}]}
        ]});
        let s = one(gemini_leaves(&mut body));
        assert!(s.contains("UPPERUSER"), "{s}");
        assert!(
            !s.contains("UPPERMODEL") && !s.contains("MIXEDMODEL"),
            "{s}"
        );
    }

    #[test]
    fn gemini_scans_embed_and_batch_request_bodies() {
        let mut embed = json!({"content": {"parts": [{"text": "EMBED"}]}});
        assert!(one(gemini_leaves(&mut embed)).contains("EMBED"));
        let mut batch = json!({"requests": [
            {"content": {"parts": [{"text": "BATCHEMBED"}]}},
            {"contents": [{"role": "user", "parts": [{"text": "BATCHGEN"}]}]}
        ]});
        let s = one(gemini_leaves(&mut batch));
        assert!(s.contains("BATCHEMBED") && s.contains("BATCHGEN"), "{s}");
    }

    #[test]
    fn gemini_scans_embed_content_whatever_its_role() {
        let mut embed = json!({"content": {"role": "model", "parts": [{"text": "EMBED"}]}});
        assert!(one(gemini_leaves(&mut embed)).contains("EMBED"));
        let mut batch =
            json!({"requests": [{"content": {"role": "model", "parts": [{"text": "BATCH"}]}}]});
        assert!(one(gemini_leaves(&mut batch)).contains("BATCH"));
    }

    #[test]
    fn body_leaves_scan_every_string_leaf() {
        let mut body = json!({"instances": [{"content": "A", "n": 1}], "parameters": {"k": "B"}});
        let s = one(body_leaves(&mut body));
        assert!(s.contains('A') && s.contains('B'), "{s}");
    }

    #[test]
    fn body_leaves_skip_encoded_media() {
        let mut body = json!({"instances": [{
            "text": "CAPTION",
            "image": {"bytesBase64Encoded": "QUJDIMAGE"},
            "video": {"gcsUri": "gs://b/VIDEO.mp4"},
            "part": {"inlineData": {"mimeType": "image/png", "data": "QUJDINLINE"}},
            "file": {"fileData": {"fileUri": "gs://b/FILE.pdf"}}
        }]});
        let s = one(body_leaves(&mut body));
        assert!(s.contains("CAPTION"), "{s}");
        for skip in ["QUJDIMAGE", "VIDEO", "QUJDINLINE", "FILE"] {
            assert!(!s.contains(skip), "should not scan {skip}: {s}");
        }
    }

    #[test]
    fn gemini_body_without_contents_is_one_empty_segment() {
        assert_eq!(one(gemini_leaves(&mut json!({"cachedContent": "c/1"}))), "");
        assert_eq!(
            one(gemini_leaves(
                &mut json!({"contents": [{"role": "user", "parts": []}]})
            )),
            ""
        );
    }

    #[test]
    fn writing_a_leaf_changes_the_body() {
        let mut body = json!({"contents": [{"role": "user", "parts": [{"text": "a"},
            {"functionResponse": {"name": "f", "response": {"out": "b"}}}]}]});
        for leaf in gemini_leaves(&mut body).into_iter().flatten() {
            leaf.push('!');
        }
        assert_eq!(body["contents"][0]["parts"][0]["text"], "a!");
        assert_eq!(
            body["contents"][0]["parts"][1]["functionResponse"]["response"]["out"],
            "b!"
        );
    }

    #[test]
    fn chat_leaves_cover_system_user_tool_text_only() {
        let mut req: ChatRequest = serde_json::from_value(json!({"model": "m", "messages": [
            {"role": "system", "content": "SYS"},
            {"role": "assistant", "content": "ASSIST"},
            {"role": "user", "content": [{"type": "text", "text": "USER"},
                                         {"type": "image_url", "image_url": {"url": "IMG"}}]},
            {"role": "tool", "tool_call_id": "t", "content": "TOOL"}
        ]}))
        .unwrap();
        assert_eq!(one(chat_leaves(&mut req)), "SYS\nUSER\nTOOL");
    }

    #[test]
    fn chat_leaves_join_like_the_scanned_text() {
        let mut req: ChatRequest = serde_json::from_value(json!({"model": "m", "messages": [
            {"role": "user", "content": ""},
            {"role": "user", "content": [{"text": ""}]},
            {"role": "user", "content": [{"text": ""}, {"text": ""}]},
            {"role": "user", "content": [{"text": "a"}, {"text": ""}, {"text": "b"}]}
        ]}))
        .unwrap();
        assert_eq!(one(chat_leaves(&mut req)), "\n\na\n\nb");
    }

    #[test]
    fn embedding_inputs_are_one_segment_each() {
        let mut inputs = vec!["a".to_string(), "b".to_string()];
        let segs = embedding_leaves(&mut inputs);
        assert_eq!(segs.len(), 2);
        assert_eq!(joined(&segs[1]), "b");
    }

    #[test]
    fn jev_scans_string_leaves_of_state_and_questions_only() {
        let mut body = json!({
            "model": "MODELNAME",
            "state": {"ticket": "STATE", "n": 4, "ok": true},
            "questions": {"KEYNAME": {"type": "noul", "instructions": "QUESTION"}}
        });
        let s = one(jev_leaves(&mut body));
        for want in ["STATE", "QUESTION", "noul"] {
            assert!(s.contains(want), "missing {want} in {s}");
        }
        for skip in ["MODELNAME", "KEYNAME", "4", "true"] {
            assert!(!s.contains(skip), "should not scan {skip}: {s}");
        }
        assert!(one(jev_leaves(&mut json!({"state": "PLAIN"}))).contains("PLAIN"));
    }

    #[test]
    fn a2a_request_leaves_skips_control_and_read_only_methods() {
        let mut params = json!({
            "id": "task-123",
            "message": { "role": "user", "parts": [{ "kind": "text", "text": "Prompt" }] }
        });
        for method in [
            "tasks/get",
            "tasks/cancel",
            "tasks/resubscribe",
            "tasks/pushNotificationConfig/get",
            "tasks/pushNotificationConfig/list",
            "tasks/pushNotificationConfig/delete",
            "agent/authenticatedExtendedCard",
        ] {
            assert!(
                a2a_request_leaves(method, &mut params).is_empty(),
                "expected empty segments for {method}"
            );
        }
    }

    #[test]
    fn a2a_request_leaves_extracts_mutable_text_parts_and_skips_media() {
        for method in [
            "message/send",
            "message/stream",
            "tasks/send",
            "tasks/sendSubscribe",
        ] {
            let mut params = json!({
                "id": "task-999",
                "message": {
                    "role": "user",
                    "messageId": "msg-1",
                    "parts": [
                        { "kind": "text", "text": "first part" },
                        { "kind": "file", "file": { "bytes": "QUJDFILE", "uri": "https://secret.uri/doc.pdf" } },
                        { "fileWithBytes": "QUJDV1", "fileWithUri": "gs://bucket/file.bin" },
                        { "kind": "data", "data": { "nested": "DATA_VALUE" } },
                        { "inlineData": { "mimeType": "image/png", "data": "QUJDINLINE" } },
                        { "text": "second v1 part" }
                    ]
                }
            });
            let segs = a2a_request_leaves(method, &mut params);
            assert_eq!(segs.len(), 1, "method {method}");
            assert_eq!(joined(&segs[0]), "first part\nsecond v1 part");
            for leaf in segs.into_iter().flatten() {
                *leaf = format!("[MASKED:{leaf}]");
            }
            assert_eq!(params["message"]["parts"][0]["text"], "[MASKED:first part]");
            assert_eq!(
                params["message"]["parts"][5]["text"],
                "[MASKED:second v1 part]"
            );
            assert_eq!(params["message"]["parts"][0]["kind"], "text");
            assert_eq!(params["message"]["parts"][1]["file"]["bytes"], "QUJDFILE");
        }

        // Single-object `parts` is also supported.
        let mut single = json!({
            "message": { "role": "user", "parts": { "text": "only one" } }
        });
        assert_eq!(
            one(a2a_request_leaves("message/send", &mut single)),
            "only one"
        );
    }

    #[test]
    fn a2a_request_leaves_falls_back_to_non_media_string_leaves_on_custom_methods() {
        let mut params = json!({
            "query": "custom input",
            "nested": {
                "note": "extra context",
                "bytes": "QUJDBYTES",
                "uri": "https://internal/doc",
                "fileWithBytes": "QUJDFILEBYTES",
                "fileWithUri": "gs://bucket/obj",
                "bytesBase64Encoded": "QUJDB64",
                "inlineData": { "data": "QUJDINLINE" }
            }
        });
        let s = one(a2a_request_leaves("custom/analyze", &mut params));
        assert!(
            s.contains("custom input") && s.contains("extra context"),
            "{s}"
        );
        for skip in [
            "QUJDBYTES",
            "https://internal/doc",
            "QUJDFILEBYTES",
            "gs://bucket/obj",
            "QUJDB64",
            "QUJDINLINE",
        ] {
            assert!(!s.contains(skip), "should skip media field {skip} in {s}");
        }
    }

    #[test]
    fn a2a_result_leaves_extracts_agent_and_artifact_text_across_v02_and_v10_shapes() {
        // 1. Direct Message: agent scanned, user skipped (case-insensitive).
        let mut agent_msg = json!({
            "kind": "message",
            "role": "agent",
            "parts": [{ "kind": "text", "text": "direct reply" }, { "kind": "data", "data": { "x": "SKIP" } }]
        });
        assert_eq!(one(a2a_result_leaves(&mut agent_msg)), "direct reply");

        let mut user_msg = json!({
            "kind": "message",
            "role": "USER",
            "parts": [{ "kind": "text", "text": "echoed user" }]
        });
        assert_eq!(one(a2a_result_leaves(&mut user_msg)), "");

        // 2. Flat Task with status.message, artifacts, and mixed-role history.
        let mut task = json!({
            "kind": "task",
            "id": "t-1",
            "status": {
                "state": "completed",
                "message": { "role": "agent", "parts": [{ "text": "status reply" }] }
            },
            "artifacts": [
                { "artifactId": "a-1", "parts": [{ "kind": "text", "text": "artifact one" }, { "file": { "bytes": "QUJD" } }] },
                { "artifactId": "a-2", "parts": [{ "text": "artifact two" }] }
            ],
            "history": [
                { "role": "user", "parts": [{ "text": "ECHOED_USER_1" }] },
                { "role": "User", "parts": [{ "text": "ECHOED_USER_2" }] },
                { "role": "ROLE_USER", "parts": [{ "text": "ECHOED_USER_3" }] },
                { "role": "agent", "parts": [{ "text": "history agent turn" }] }
            ]
        });
        let s = one(a2a_result_leaves(&mut task));
        for want in [
            "status reply",
            "artifact one",
            "artifact two",
            "history agent turn",
        ] {
            assert!(s.contains(want), "missing {want} in {s}");
        }
        for skip in [
            "ECHOED_USER_1",
            "ECHOED_USER_2",
            "ECHOED_USER_3",
            "QUJD",
            "completed",
            "t-1",
        ] {
            assert!(!s.contains(skip), "should not scan {skip} in {s}");
        }

        // Task whose status.message has role == "user" skips status.message.parts.
        let mut submitted_task = json!({
            "kind": "task",
            "status": {
                "state": "submitted",
                "message": { "role": "user", "parts": [{ "text": "USER_SUBMITTED" }] }
            }
        });
        assert_eq!(one(a2a_result_leaves(&mut submitted_task)), "");

        // 3. Flat TaskStatusUpdateEvent and TaskArtifactUpdateEvent.
        let mut status_ev = json!({
            "kind": "status-update",
            "taskId": "t-1",
            "status": { "state": "working", "message": { "role": "agent", "parts": [{ "text": "working step" }] } }
        });
        assert_eq!(one(a2a_result_leaves(&mut status_ev)), "working step");

        let mut artifact_ev = json!({
            "kind": "artifact-update",
            "taskId": "t-1",
            "artifact": { "artifactId": "a-1", "parts": [{ "text": "chunk text" }] }
        });
        assert_eq!(one(a2a_result_leaves(&mut artifact_ev)), "chunk text");

        // 4. A2A v1.0 wrapped variants: task, message, statusUpdate/status_update, artifactUpdate/artifact_update.
        let mut v1_task = json!({
            "task": {
                "status": { "message": { "role": "ROLE_AGENT", "parts": [{ "text": "v1 task msg" }] } },
                "artifacts": [{ "parts": [{ "text": "v1 task art" }] }],
                "history": [
                    { "role": "user", "parts": [{ "text": "V1_USER_SKIP" }] },
                    { "role": "agent", "parts": [{ "text": "v1 hist agent" }] }
                ]
            }
        });
        let v1_task_s = one(a2a_result_leaves(&mut v1_task));
        assert!(
            v1_task_s.contains("v1 task msg")
                && v1_task_s.contains("v1 task art")
                && v1_task_s.contains("v1 hist agent")
                && !v1_task_s.contains("V1_USER_SKIP"),
            "{v1_task_s}"
        );

        let mut v1_msg =
            json!({ "message": { "role": "agent", "parts": [{ "text": "v1 direct" }] } });
        assert_eq!(one(a2a_result_leaves(&mut v1_msg)), "v1 direct");

        let mut v1_status_camel = json!({
            "statusUpdate": { "status": { "message": { "role": "agent", "parts": [{ "text": "v1 status camel" }] } } }
        });
        assert_eq!(
            one(a2a_result_leaves(&mut v1_status_camel)),
            "v1 status camel"
        );

        let mut v1_status_snake = json!({
            "status_update": { "status": { "message": { "role": "agent", "parts": [{ "text": "v1 status snake" }] } } }
        });
        assert_eq!(
            one(a2a_result_leaves(&mut v1_status_snake)),
            "v1 status snake"
        );

        let mut v1_art_camel = json!({
            "artifactUpdate": { "artifact": { "parts": [{ "text": "v1 art camel" }] } }
        });
        assert_eq!(one(a2a_result_leaves(&mut v1_art_camel)), "v1 art camel");

        let mut v1_art_snake = json!({
            "artifact_update": { "artifact": { "parts": [{ "text": "v1 art snake" }] } }
        });
        assert_eq!(one(a2a_result_leaves(&mut v1_art_snake)), "v1 art snake");
    }
}
