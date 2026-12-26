//! Transcript items to each provider's message shapes.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use barehand_core::models::InputType;
use barehand_core::transcript;

use crate::ToolSpec;

/// One piece of message content this crate understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Part<'a> {
    Text(&'a str),
    Image {
        url: &'a str,
        detail: &'a str,
    },
    Audio {
        url: &'a str,
        format: &'a str,
        name: &'a str,
        path: Option<&'a str>,
    },
}

/// Read a message item's content parts. Unknown part kinds are skipped.
#[cfg(test)]
pub(crate) fn parts_of(item: &Value) -> Vec<Part<'_>> {
    parts_of_with(item, InputType::Full)
}

/// Read a message item's content parts, omitting image parts when the target model is text-only
/// and audio parts when it does not accept native audio. `Full` reads every part, which is what
/// the historical `parts_of` callers expect. The transcript item is never modified: only the
/// wire message built from it is narrower.
pub(crate) fn parts_of_with(item: &Value, input_type: InputType) -> Vec<Part<'_>> {
    let Some(object) = item.as_object() else {
        return Vec::new();
    };
    match object.get("content") {
        Some(Value::String(text)) => vec![Part::Text(text)],
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                let object = part.as_object()?;
                match object.get("type").and_then(Value::as_str) {
                    Some("text" | "input_text" | "output_text") => {
                        Some(Part::Text(object.get("text").and_then(Value::as_str).unwrap_or("")))
                    }
                    Some("input_image" | "image_url" | "image") if input_type.supports_image() => {
                        let raw_url = object.get("image_url");
                        let url = raw_url
                            .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)))
                            .or_else(|| object.get("url").and_then(Value::as_str))?;
                        let detail = object
                            .get("detail")
                            .and_then(Value::as_str)
                            .or_else(|| raw_url.and_then(|v| v.get("detail").and_then(Value::as_str)))
                            .unwrap_or("auto");
                        Some(Part::Image { url, detail })
                    }
                    Some("input_image" | "image_url" | "image") => None,
                    Some("input_audio" | "audio") if input_type.supports_audio() => {
                        let raw = object.get("audio_url").or_else(|| object.get("input_audio"));
                        let url = raw
                            .and_then(|value| {
                                value.as_str().or_else(|| {
                                    value
                                        .get("audio_url")
                                        .or_else(|| value.get("url"))
                                        .and_then(Value::as_str)
                                })
                            })
                            .or_else(|| object.get("url").and_then(Value::as_str))?;
                        let format = object
                            .get("format")
                            .and_then(Value::as_str)
                            .or_else(|| raw.and_then(|value| value.get("format")).and_then(Value::as_str))
                            .unwrap_or("");
                        let name = object.get("name").and_then(Value::as_str).unwrap_or("audio");
                        let path = object.get("path").and_then(Value::as_str);
                        Some(Part::Audio {
                            url,
                            format,
                            name,
                            path,
                        })
                    }
                    Some("input_audio" | "audio") => None,
                    _ => None,
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Join the text of a content array with `\n`; a string content is returned unchanged.
pub(crate) fn text_only(item: &Value) -> String {
    transcript::text_of(item)
}

fn output_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let mut out = String::new();
            let mut first = true;
            for part in parts {
                if matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("text" | "input_text" | "output_text")
                ) && let Some(text) = part.get("text").and_then(Value::as_str)
                {
                    if !first {
                        out.push('\n');
                    }
                    first = false;
                    out.push_str(text);
                }
            }
            out
        }
        other => other.to_string(),
    }
}

fn parse_arguments(raw: &Value) -> Value {
    match raw {
        Value::String(text) => serde_json::from_str::<Value>(text)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::Object(Map::new())),
        Value::Object(_) => raw.clone(),
        _ => Value::Object(Map::new()),
    }
}

fn argument_string(raw: &Value) -> String {
    match raw {
        Value::String(text) => text.clone(),
        Value::Null => "{}".into(),
        other => other.to_string(),
    }
}

/// Request-local short ids: the transcript keeps its own tool-call ids, but provider requests use
/// `c1`, `c2`, ... Outputs find their short id through their own `call_id`; there is no positional
/// pairing.
fn tool_ids(items: &[Value]) -> Vec<Option<String>> {
    let mut ids = vec![None; items.len()];
    let mut short_ids: HashMap<&str, String> = HashMap::new();
    let mut next = 1u64;
    for item in items {
        if item.get("type").and_then(Value::as_str) == Some("function_call")
            && let Some(call_id) = item.get("call_id").and_then(Value::as_str)
        {
            short_ids.entry(call_id).or_insert_with(|| short_call_id(&mut next));
        }
    }
    for (index, item) in items.iter().enumerate() {
        if matches!(
            item.get("type").and_then(Value::as_str),
            Some("function_call" | "function_call_output")
        ) {
            ids[index] = item
                .get("call_id")
                .and_then(Value::as_str)
                .and_then(|call_id| short_ids.get(call_id).cloned());
        }
    }
    ids
}

fn short_call_id(next: &mut u64) -> String {
    let id = format!("c{}", *next);
    *next = next.saturating_add(1);
    id
}

fn chat_user_content(parts: &[Part<'_>]) -> Value {
    if parts.iter().all(|part| matches!(part, Part::Text(_))) {
        let joined: String = parts
            .iter()
            .filter_map(|part| match part {
                Part::Text(text) => Some(*text),
                Part::Image { .. } | Part::Audio { .. } => None,
            })
            .collect();
        return Value::String(joined);
    }
    let mut content = Vec::new();
    for part in parts {
        match part {
            Part::Text(text) => content.push(json!({"type": "text", "text": text})),
            Part::Image { url, .. } => {
                content.push(json!({"type": "image_url", "image_url": {"url": url}}));
            }
            Part::Audio {
                url,
                format,
                name,
                path,
            } => {
                if let Some((_, data)) = audio_data_uri(url) {
                    let format = chat_audio_format(format, url);
                    if matches!(format, "wav" | "mp3") {
                        content.push(json!({
                            "type": "input_audio",
                            "input_audio": {"data": data, "format": format}
                        }));
                    } else {
                        content.push(json!({
                            "type": "text",
                            "text": audio_fallback_text(name, *path, format)
                        }));
                    }
                } else {
                    content.push(json!({
                        "type": "text",
                        "text": audio_fallback_text(name, *path, format)
                    }));
                }
            }
        }
    }
    Value::Array(content)
}

fn responses_parts(parts: &[Part<'_>]) -> Vec<Value> {
    let mut out = Vec::new();
    for part in parts {
        match part {
            Part::Text(text) => out.push(json!({"type": "input_text", "text": text})),
            Part::Image { url, detail } => {
                out.push(json!({"type": "input_image", "image_url": url, "detail": detail}));
            }
            Part::Audio {
                url,
                format,
                name,
                path,
            } => {
                if audio_data_uri(url).is_some() && !is_pcm_audio(format, url) {
                    out.push(json!({"type": "input_audio", "audio_url": url}));
                } else {
                    out.push(json!({
                        "type": "input_text",
                        "text": audio_fallback_text(name, *path, format)
                    }));
                }
            }
        }
    }
    out
}

fn data_uri(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let media_type = meta.strip_suffix(";base64")?;
    if media_type.is_empty() || !media_type.starts_with("image/") {
        return None;
    }
    Some((media_type, data))
}

fn audio_data_uri(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let media_type = meta.strip_suffix(";base64")?;
    if !media_type.starts_with("audio/") {
        return None;
    }
    Some((media_type, data))
}

fn chat_audio_format<'a>(format: &'a str, url: &str) -> &'a str {
    if !format.is_empty() {
        return format;
    }
    match audio_data_uri(url).map(|(media_type, _)| media_type) {
        Some("audio/mpeg" | "audio/mp3") => "mp3",
        Some("audio/wav" | "audio/x-wav") => "wav",
        _ => "",
    }
}

fn is_pcm_audio(format: &str, url: &str) -> bool {
    format.eq_ignore_ascii_case("pcm") || audio_data_uri(url).is_some_and(|(media_type, _)| media_type == "audio/pcm")
}

fn audio_fallback_text(name: &str, path: Option<&str>, format: &str) -> String {
    let mut text = format!("[audio attachment: {name}");
    if !format.is_empty() {
        text.push_str(&format!(" ({format})"));
    }
    if let Some(path) = path {
        text.push_str(&format!("; local file: {path}"));
    }
    text.push_str("; native audio is unavailable on this wire protocol]");
    text
}

fn anthropic_parts(parts: &[Part<'_>]) -> Vec<Value> {
    let mut out = Vec::new();
    for part in parts {
        match part {
            Part::Text(text) => {
                if !text.is_empty() {
                    out.push(json!({"type": "text", "text": text}));
                }
            }
            Part::Image { url, .. } => {
                if let Some((media_type, data)) = data_uri(url) {
                    out.push(json!({
                        "type": "image",
                        "source": {"type": "base64", "media_type": media_type, "data": data}
                    }));
                } else {
                    out.push(json!({
                        "type": "text",
                        "text": "[harness] image not sent: only data: image URLs are supported"
                    }));
                }
            }
            Part::Audio { format, name, path, .. } => {
                out.push(json!({
                    "type": "text",
                    "text": audio_fallback_text(name, *path, format)
                }));
            }
        }
    }
    out
}

/// Chat Completions messages, excluding the main system prompt (which the builder prepends).
///
/// The mapping follows FreeHand's wire behaviour: a developer/harness note becomes user text,
/// function calls are grouped into the preceding assistant message, and tool outputs are `tool`
/// messages.
#[cfg(test)]
pub(crate) fn chat_messages(items: &[Value]) -> Vec<Value> {
    chat_messages_with(items, InputType::Full)
}

/// Chat Completions messages for a model with the given input tier.
pub(crate) fn chat_messages_with(items: &[Value], input_type: InputType) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let ids = tool_ids(items);
    for (index, item) in items.iter().enumerate() {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "message" => {
                let role = item.get("role").and_then(Value::as_str).unwrap_or("");
                match role {
                    "system" => {}
                    "developer" => {
                        out.push(json!({"role": "user", "content": text_only(item)}));
                    }
                    "user" => {
                        let parts = parts_of_with(item, input_type);
                        let mut message = json!({"role": "user"});
                        message["content"] = chat_user_content(&parts);
                        out.push(message);
                    }
                    "assistant" => {
                        let text = text_only(item);
                        if !text.is_empty() {
                            out.push(json!({"role": "assistant", "content": text}));
                        }
                    }
                    _ => {}
                }
            }
            "function_call" => {
                let call = json!({
                    "id": ids[index].as_deref().unwrap_or(""),
                    "type": "function",
                    "function": {
                        "name": item.get("name").and_then(Value::as_str).unwrap_or("shell"),
                        "arguments": argument_string(item.get("arguments").unwrap_or(&Value::Null)),
                    }
                });
                if let Some(last) = out.last_mut()
                    && last.get("role").and_then(Value::as_str) == Some("assistant")
                {
                    if let Some(object) = last.as_object_mut() {
                        match object.get_mut("tool_calls") {
                            Some(Value::Array(calls)) => calls.push(call),
                            _ => {
                                object.insert("tool_calls".into(), Value::Array(vec![call]));
                            }
                        }
                    }
                } else {
                    let mut message = json!({"role": "assistant", "content": ""});
                    message["tool_calls"] = Value::Array(vec![call]);
                    out.push(message);
                }
            }
            "function_call_output" => {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": ids[index].as_deref().unwrap_or(""),
                    "content": output_text(item.get("output").unwrap_or(&Value::Null)),
                }));
            }
            _ => {}
        }
    }
    out
}

/// Responses API `input` items. The main system prompt is passed as `instructions` and system items
/// here are skipped; developer notes keep their developer role.
#[cfg(test)]
pub(crate) fn responses_input(items: &[Value]) -> Vec<Value> {
    responses_input_with(items, InputType::Full)
}

/// Responses API `input` items for a model with the given input tier.
pub(crate) fn responses_input_with(items: &[Value], input_type: InputType) -> Vec<Value> {
    let mut out = Vec::new();
    let ids = tool_ids(items);
    for (index, item) in items.iter().enumerate() {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "message" => {
                let role = item.get("role").and_then(Value::as_str).unwrap_or("");
                match role {
                    "system" => {}
                    "developer" => {
                        out.push(json!({
                            "type": "message",
                            "role": "developer",
                            "content": [{"type": "input_text", "text": text_only(item)}]
                        }));
                    }
                    "user" => {
                        let parts = responses_parts(&parts_of_with(item, input_type));
                        if !parts.is_empty() {
                            let mut message = json!({"type": "message", "role": "user"});
                            message["content"] = Value::Array(parts);
                            out.push(message);
                        }
                    }
                    "assistant" => {
                        let text = text_only(item);
                        if !text.is_empty() {
                            let mut message = json!({
                                "type": "message",
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": text}]
                            });
                            // A transcript that recorded which phase this message belonged to
                            // replays it unchanged, so a progress update stays distinguishable from
                            // the final answer on later requests. Ids are still omitted.
                            if let Some(phase) = item.get("phase").and_then(Value::as_str)
                                && !phase.is_empty()
                            {
                                message["phase"] = json!(phase);
                            }
                            out.push(message);
                        }
                    }
                    _ => {}
                }
            }
            "function_call" => {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("shell");
                let mut call = json!({
                    "type": "function_call",
                    "call_id": ids[index].as_deref().unwrap_or(""),
                    "name": name,
                    "arguments": argument_string(item.get("arguments").unwrap_or(&Value::Null)),
                });
                // The Responses API addresses a tool inside a namespace by `namespace` + bare
                // `name`. Only the clock namespace uses dotted transcript names, so it is the one
                // prefix split back into the wire shape; every other name stays exactly as stored.
                if let Some(namespace) = item
                    .get("namespace")
                    .and_then(Value::as_str)
                    .filter(|namespace| !namespace.is_empty())
                {
                    call["namespace"] = json!(namespace);
                } else if let Some(function) = clock_function(name) {
                    call["namespace"] = json!("clock");
                    call["name"] = json!(function);
                }
                out.push(call);
            }
            "function_call_output" => {
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": ids[index].as_deref().unwrap_or(""),
                    "output": output_text(item.get("output").unwrap_or(&Value::Null)),
                }));
            }
            _ => {}
        }
    }
    out
}

fn push_message(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(existing) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        existing.extend(blocks);
        return;
    }
    let mut message = json!({"role": role});
    message["content"] = Value::Array(blocks);
    out.push(message);
}

/// Anthropic Messages messages. The main system prompt is passed separately. Consecutive turns of
/// the same role are merged and tool calls/results become `tool_use`/`tool_result` blocks.
#[cfg(test)]
pub(crate) fn anthropic_messages(items: &[Value]) -> Vec<Value> {
    anthropic_messages_with(items, InputType::Full)
}

/// Anthropic Messages messages for a model with the given input tier.
pub(crate) fn anthropic_messages_with(items: &[Value], input_type: InputType) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let ids = tool_ids(items);
    for (index, item) in items.iter().enumerate() {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "message" => {
                let role = item.get("role").and_then(Value::as_str).unwrap_or("");
                match role {
                    "system" => {}
                    "developer" => {
                        push_message(&mut out, "user", vec![json!({"type": "text", "text": text_only(item)})])
                    }
                    "user" => push_message(&mut out, "user", anthropic_parts(&parts_of_with(item, input_type))),
                    "assistant" => {
                        let text = text_only(item);
                        if !text.is_empty() {
                            push_message(&mut out, "assistant", vec![json!({"type": "text", "text": text})]);
                        }
                    }
                    _ => {}
                }
            }
            "function_call" => {
                let block = json!({
                    "type": "tool_use",
                    "id": ids[index].as_deref().unwrap_or(""),
                    "name": item.get("name").and_then(Value::as_str).unwrap_or("shell"),
                    "input": parse_arguments(item.get("arguments").unwrap_or(&Value::Null)),
                });
                push_message(&mut out, "assistant", vec![block]);
            }
            "function_call_output" => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": ids[index].as_deref().unwrap_or(""),
                    "content": output_text(item.get("output").unwrap_or(&Value::Null)),
                });
                push_message(&mut out, "user", vec![block]);
            }
            _ => {}
        }
    }
    // Anthropic requires the conversation to begin with a user turn. A transcript edited to start
    // with an assistant message gets a small synthetic user prompt, not a silent drop.
    if out.first().and_then(|m| m.get("role")).and_then(Value::as_str) == Some("assistant") {
        out.insert(
            0,
            json!({"role": "user", "content": [{"type": "text", "text": "Continue."}]}),
        );
    }
    out
}

/// Chat tool wrappers.
pub(crate) fn chat_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                }
            })
        })
        .collect()
}

/// The namespace Codex offers to a persistent turn. Its two functions are supplied below as the
/// official tool JSON, so the caller only has to pass one pseudo-tool with this name.
pub(crate) const CLOCK_NAMESPACE: &str = "clock";

/// The bare function name inside the clock namespace for a transcript tool name, or `None` when
/// the name is not a clock call. Only names that carry the namespace prefix are split: a plain
/// tool merely named `sleep` (or `curr_time`) is not a clock call and must never be rewritten
/// into the `clock` namespace. The transcript stores namespaced calls dotted (`clock.curr_time`),
/// and a few hand-edited/legacy spellings use `clock_`.
pub(crate) fn clock_function(name: &str) -> Option<&'static str> {
    const FUNCTIONS: [&str; 2] = ["curr_time", "sleep"];
    let lower = name.trim().to_ascii_lowercase();
    if let Some(function) = lower.strip_prefix("clock.") {
        return FUNCTIONS.iter().copied().find(|known| *known == function);
    }
    if let Some(function) = lower.strip_prefix("clock_") {
        return FUNCTIONS.iter().copied().find(|known| *known == function);
    }
    None
}

/// Join a `namespace` field and a function `name` into the dotted transcript name. A name that
/// already carries a namespace (contains a `.`) is kept as it came from the provider.
pub(crate) fn namespaced_name(namespace: Option<&str>, name: &str) -> String {
    match namespace.map(str::trim).filter(|namespace| !namespace.is_empty()) {
        Some(namespace) if !name.is_empty() && !name.contains('.') => format!("{namespace}.{name}"),
        _ => name.to_owned(),
    }
}

/// The clock namespace tool exactly as the official Codex client sends it. It is a single
/// `namespace` tool with two functions; the function names are bare (`curr_time`, `sleep`) and
/// the model addresses them as `clock.curr_time` / `clock.sleep`.
pub(crate) fn clock_namespace_tool() -> Value {
    json!({
        "type": "namespace",
        "name": CLOCK_NAMESPACE,
        "description": "Tools for reading and waiting on time.",
        "tools": [
            {
                "type": "function",
                "name": "curr_time",
                "description": "Return the current time in UTC.",
                "strict": false,
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "type": "function",
                "name": "sleep",
                "description": "Pause execution for a specified duration. The sleep ends early when new input arrives for the active turn. Returns the elapsed wall-clock time.",
                "strict": false,
                "parameters": {
                    "type": "object",
                    "properties": {
                        "duration_ms": {
                            "type": "number",
                            "description": "How long to sleep in milliseconds. Must be between 1 and 43200000."
                        }
                    },
                    "required": ["duration_ms"],
                    "additionalProperties": false
                }
            }
        ]
    })
}

/// Responses tool wrappers.
pub(crate) fn responses_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            // `clock` is the one pseudo-tool whose wire shape is a namespace. It is serialized
            // from the official tool JSON, not from `tool.parameters`, so the caller can offer it
            // with any placeholder description/schema while ToolSpec keeps its three fields.
            if tool.name.trim() == CLOCK_NAMESPACE {
                return clock_namespace_tool();
            }
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
            })
        })
        .collect()
}

/// Anthropic tool wrappers.
pub(crate) fn anthropic_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters,
                "eager_input_streaming": true,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::transcript::{assistant_message, function_call, function_call_output, user_message};

    #[test]
    fn a_replayed_assistant_message_keeps_its_phase_but_never_its_id() {
        // A transcript recorded from a Responses reply carries the phase so a later request can
        // still tell a progress update from the final answer. Replay keeps it and still omits ids.
        let mut progress = assistant_message("checking the file");
        progress["phase"] = json!("commentary");
        progress["id"] = json!("msg_should_not_replay");
        let mut answer = assistant_message("here it is");
        answer["phase"] = json!("final_answer");
        let plain = assistant_message("no phase recorded");
        let items = vec![user_message("go", &[]), progress, answer, plain];

        // Even externally edited history must not replay provider reasoning ids.
        let mut edited = items.to_vec();
        edited.push(json!({"type":"reasoning", "id":"removed", "encrypted_content":"old"}));
        let responses = responses_input(&items);
        assert_eq!(responses_input(&edited), responses);
        assert_eq!(responses[1]["phase"], "commentary");
        assert_eq!(responses[2]["phase"], "final_answer");
        assert_eq!(responses[1]["role"], "assistant");
        assert!(
            responses.iter().all(|item| item.get("id").is_none()),
            "message ids must still be omitted: {responses:?}"
        );
        assert!(
            responses[3].get("phase").is_none(),
            "a message without a phase must not gain one: {:?}",
            responses[3]
        );
    }

    #[test]
    fn chat_groups_tool_calls_into_the_assistant_message() {
        let items = vec![
            transcript::developer_note("[harness] turn 1"),
            user_message("hi", &[]),
            assistant_message("checking"),
            function_call("server-call-1", "shell", r#"{"command":"echo hi"}"#),
            function_call("server-call-2", "shell", r#"{"command":"echo bye"}"#),
            function_call_output("server-call-2", "bye"),
            function_call_output("server-call-1", "hi"),
        ];
        let messages = chat_messages(&items);
        assert_eq!(messages[0], json!({"role":"user","content":"[harness] turn 1"}));
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(messages[2]["tool_calls"][0]["id"], "c1");
        assert_eq!(messages[2]["tool_calls"][1]["id"], "c2");
        // The outputs arrive in the opposite order; each follows its own call_id.
        assert_eq!(messages[3], json!({"role":"tool","tool_call_id":"c2","content":"bye"}));
        assert_eq!(messages[4]["tool_call_id"], "c1");
        assert_eq!(messages[4]["content"], "hi");
    }

    #[test]
    fn images_use_each_api_shape() {
        let url = "data:image/png;base64,AAAA";
        let items = vec![user_message("look", &[(url.into(), "high".into())])];
        let chat = chat_messages(&items);
        assert_eq!(chat[0]["content"][1]["type"], "image_url");
        assert_eq!(chat[0]["content"][1]["image_url"]["url"], url);
        let responses = responses_input(&items);
        assert_eq!(responses[0]["content"][1]["detail"], "high");
        let anthropic = anthropic_messages(&items);
        assert_eq!(anthropic[0]["content"][1]["type"], "image");
        assert_eq!(anthropic[0]["content"][1]["source"]["media_type"], "image/png");
    }

    #[test]
    fn audio_uses_native_shapes_where_supported_and_a_file_reference_elsewhere() {
        let url = "data:audio/wav;base64,QUJD";
        let audio = transcript::audio_part(url, "wav", "clip.wav", Some(r"C:\work\clip.wav"));
        let items = vec![transcript::user_message_with_audio("listen", &[], &[audio])];

        let chat = chat_messages(&items);
        assert_eq!(chat[0]["content"][1]["type"], "input_audio");
        assert_eq!(chat[0]["content"][1]["input_audio"]["data"], "QUJD");
        assert_eq!(chat[0]["content"][1]["input_audio"]["format"], "wav");

        let responses = responses_input(&items);
        assert_eq!(responses[0]["content"][1]["type"], "input_audio");
        assert_eq!(responses[0]["content"][1]["audio_url"], url);

        let anthropic = anthropic_messages(&items);
        assert_eq!(anthropic[0]["content"][1]["type"], "text");
        assert!(
            anthropic[0]["content"][1]["text"]
                .as_str()
                .unwrap()
                .contains("clip.wav")
        );

        // Chat Completions accepts only wav/mp3; m4a still travels natively on Responses.
        let m4a_url = "data:audio/mp4;base64,QUJD";
        let m4a = transcript::audio_part(m4a_url, "m4a", "clip.m4a", None);
        let items = vec![transcript::user_message_with_audio("listen", &[], &[m4a])];
        let chat = chat_messages(&items);
        assert_eq!(chat[0]["content"][1]["type"], "text");
        assert!(chat[0]["content"][1]["text"].as_str().unwrap().contains("clip.m4a"));
        let responses = responses_input(&items);
        assert_eq!(responses[0]["content"][1]["audio_url"], m4a_url);
    }

    #[test]
    fn anthropic_groups_calls_and_outputs_and_starts_with_user() {
        let items = vec![
            assistant_message("looking"),
            function_call("server-call-1", "shell", r#"{"command":"pwd"}"#),
            function_call_output("server-call-1", "/work"),
        ];
        let messages = anthropic_messages(&items);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"][0]["text"], "Continue.");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][1]["type"], "tool_use");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    }

    #[test]
    fn malformed_arguments_become_an_empty_object_for_anthropic() {
        let items = vec![function_call("server-call-1", "shell", "not json")];
        let messages = anthropic_messages(&items);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["content"][0]["input"], json!({}));
    }

    #[test]
    fn outputs_without_a_matching_call_id_get_no_positional_pairing() {
        let items = vec![
            function_call("server-call-1", "shell", "{}"),
            function_call_output("server-call-1", "paired"),
            function_call_output("missing", "orphan"),
        ];
        let chat = chat_messages(&items);
        assert_eq!(chat[1]["tool_call_id"], "c1");
        assert_eq!(chat[2]["tool_call_id"], "");
        let responses = responses_input(&items);
        assert_eq!(responses[0]["call_id"], "c1");
        assert_eq!(responses[1]["call_id"], "c1");
        assert_eq!(responses[2]["call_id"], "");
    }

    #[test]
    fn tool_wrappers_have_the_right_top_level_shape() {
        let tools = vec![ToolSpec {
            name: "shell".into(),
            description: "run".into(),
            parameters: json!({"type":"object"}),
        }];
        assert_eq!(chat_tools(&tools)[0]["function"]["name"], "shell");
        assert_eq!(responses_tools(&tools)[0]["name"], "shell");
        assert_eq!(anthropic_tools(&tools)[0]["input_schema"]["type"], "object");
    }
    #[test]
    fn the_clock_pseudo_tool_serializes_as_the_official_namespace_tool() {
        let tools = vec![
            ToolSpec::shell("Run a command.".into()),
            ToolSpec {
                name: "clock".into(),
                description: "placeholder".into(),
                parameters: json!({"type":"object"}),
            },
        ];
        let wire = responses_tools(&tools);
        // The shell tool is unchanged.
        assert_eq!(wire[0]["type"], "function");
        assert_eq!(wire[0]["name"], "shell");
        // `clock` becomes one namespace tool with the two official functions, regardless of the
        // placeholder description/parameters on the ToolSpec.
        let clock = &wire[1];
        assert_eq!(clock["type"], "namespace");
        assert_eq!(clock["name"], "clock");
        assert_eq!(clock["description"], "Tools for reading and waiting on time.");
        let functions = clock["tools"].as_array().unwrap();
        assert_eq!(functions.len(), 2);
        assert_eq!(functions[0]["type"], "function");
        assert_eq!(functions[0]["name"], "curr_time");
        assert_eq!(functions[0]["parameters"]["additionalProperties"], false);
        assert_eq!(functions[1]["name"], "sleep");
        assert_eq!(functions[1]["parameters"]["required"], json!(["duration_ms"]));
        assert_eq!(
            functions[1]["parameters"]["properties"]["duration_ms"]["type"],
            "number"
        );
        // Other dialects do not have namespace tools; persistent is a Responses-only feature.
        assert_eq!(chat_tools(&tools)[1]["function"]["name"], "clock");
    }

    #[test]
    fn a_clock_function_call_replays_with_its_namespace_and_other_names_are_untouched() {
        let items = vec![
            function_call("call-ct", "clock.curr_time", "{}"),
            function_call("call-sl", "clock.sleep", r#"{"duration_ms":1000}"#),
            function_call("call-sh", "shell", r#"{"command":"Get-Date","description":"time"}"#),
            function_call_output("call-ct", "time"),
        ];
        let responses = responses_input(&items);
        assert_eq!(responses[0]["type"], "function_call");
        assert_eq!(responses[0]["namespace"], "clock");
        assert_eq!(responses[0]["name"], "curr_time");
        assert_eq!(responses[0]["call_id"], "c1");
        assert_eq!(responses[1]["namespace"], "clock");
        assert_eq!(responses[1]["name"], "sleep");
        // An ordinary tool keeps its exact name and gains no namespace.
        assert_eq!(responses[2]["name"], "shell");
        assert!(responses[2].get("namespace").is_none());
        // The output still matches by call_id.
        assert_eq!(responses[3]["type"], "function_call_output");
        assert_eq!(responses[3]["call_id"], "c1");
        // A name that merely contains a dot but is not the clock namespace is not split.
        let other = vec![function_call("call-x", "mcp.vendor.tool", "{}")];
        let responses = responses_input(&other);
        assert_eq!(responses[0]["name"], "mcp.vendor.tool");
        assert!(responses[0].get("namespace").is_none());
        // A plain tool called `sleep` is not a clock call and is never rewritten.
        let plain = vec![function_call("call-p", "sleep", "{}")];
        let responses = responses_input(&plain);
        assert_eq!(responses[0]["name"], "sleep");
        assert!(responses[0].get("namespace").is_none());
        // A transcript item that already carries a namespace keeps it on the wire.
        let mut explicit = function_call("call-ns", "curr_time", "{}");
        explicit["namespace"] = json!("clock");
        let responses = responses_input(&[explicit]);
        assert_eq!(responses[0]["namespace"], "clock");
        assert_eq!(responses[0]["name"], "curr_time");
        // `namespaced_name` joins when the function name is bare and leaves dotted names alone.
        assert_eq!(namespaced_name(Some("clock"), "sleep"), "clock.sleep");
        assert_eq!(namespaced_name(Some("clock"), "clock.sleep"), "clock.sleep");
        assert_eq!(namespaced_name(None, "sleep"), "sleep");
        assert_eq!(namespaced_name(Some("  "), "sleep"), "sleep");
    }

    #[test]
    fn tool_output_arrays_keep_text_order_empty_parts_and_newlines() {
        let content = json!([
            {"type": "text", "text": ""},
            {"type": "image", "url": "ignored"},
            {"type": "input_text", "text": "one"},
            {"type": "output_text", "text": "two"},
            {"type": "text"}
        ]);
        assert_eq!(output_text(&content), "\none\ntwo");
        let item = json!({"content": content});
        assert_eq!(output_text(&item["content"]), text_only(&item));
    }

    #[test]
    fn content_parts_borrow_large_text_and_image_data() {
        let item = json!({"content": [
            {"type": "input_text", "text": "large text"},
            {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "high"}
        ]});
        let parts = parts_of(&item);
        let Part::Text(text) = parts[0] else {
            panic!("text part");
        };
        assert_eq!(text.as_ptr(), item["content"][0]["text"].as_str().unwrap().as_ptr());
        let Part::Image { url, .. } = parts[1] else {
            panic!("image part");
        };
        assert_eq!(url.as_ptr(), item["content"][1]["image_url"].as_str().unwrap().as_ptr());
    }
    #[test]
    fn twenty_thousand_turns_keep_order_and_source_content_in_each_dialect() {
        let mut items = Vec::with_capacity(40_000);
        for turn in 0..20_000 {
            items.push(user_message(&format!("question {turn}"), &[]));
            items.push(assistant_message(&format!("answer {turn}")));
        }
        let chat = chat_messages(&items);
        assert_eq!(chat.len(), 40_000);
        assert_eq!(chat[39_999]["content"], "answer 19999");
        drop(chat);
        let responses = responses_input(&items);
        assert_eq!(responses.len(), 40_000);
        assert_eq!(responses[39_999]["content"][0]["text"], "answer 19999");
        drop(responses);
        let anthropic = anthropic_messages(&items);
        assert_eq!(anthropic.len(), 40_000);
        assert_eq!(anthropic[39_999]["content"][0]["text"], "answer 19999");
        assert_eq!(text_only(&items[39_999]), "answer 19999");
    }
}
