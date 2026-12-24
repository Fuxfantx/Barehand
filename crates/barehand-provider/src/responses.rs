//! OpenAI Responses streaming and non-streaming responses.

use std::collections::BTreeMap;

use barehand_core::time::now_secs;
use barehand_http::SseEvent;
use serde_json::Value;

use crate::usage;
use crate::{Completion, FinishReason, ProviderError, ProviderErrorKind, StreamSink, ToolCall, Usage};

#[derive(Debug, Default)]
struct PartialCall {
    // Response item identity is not the call_id used in subsequent tool results.
    /// Explicit `output_index`, or the arrival position for an item that had no index.
    position: u64,
    /// Insertion order, so indexed and unindexed items that share a position stay in arrival order.
    order: u64,
    item_id: String,
    id: String,
    name: String,
    arguments: String,
    announced: bool,
}

/// One response item's identity. A missing index may not replace an indexed item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CallKey {
    Indexed(u64),
    Unindexed(u64),
}

/// State for one Responses call.
#[derive(Debug, Default)]
pub(crate) struct ResponsesState {
    // Each part owns its prefix once; done events can supply an unstreamed suffix. The common
    // single-part stream is held outside the map so every delta appends without a tree lookup.
    text: BTreeMap<(u64, u64), String>,
    single: (u64, u64),
    single_text: String,
    reasoning: String,
    summary: Summary,
    refusal: String,
    tools: BTreeMap<CallKey, PartialCall>,
    usage: Usage,
    final_response: Option<Value>,
    terminal: Option<String>,
}

impl ResponsesState {
    /// Fresh accumulator.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_done(&self) -> bool {
        self.terminal.is_some()
    }

    /// Handle one event.
    pub(crate) fn handle(&mut self, event: &SseEvent, sink: &mut dyn StreamSink) -> Result<(), ProviderError> {
        let data = event.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let mut value: Value = serde_json::from_str(data).map_err(|_| {
            ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                format!(
                    "the Responses stream carried invalid JSON: {}",
                    crate::error::sanitize(data, 200)
                ),
            )
        })?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.append_text(&value, delta);
                    sink.on_text(delta);
                }
            }
            "response.output_text.done" => {
                if let Some(text) = value.get("text").and_then(Value::as_str) {
                    let suffix = {
                        let suffix = text.strip_prefix(self.part(&value)).unwrap_or("");
                        if suffix.is_empty() {
                            None
                        } else {
                            Some(suffix.to_owned())
                        }
                    };
                    if let Some(suffix) = suffix {
                        self.append_text(&value, &suffix);
                        sink.on_text(&suffix);
                    }
                }
            }
            "response.refusal.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    self.refusal.push_str(delta);
                }
            }
            "response.refusal.done" => {
                if self.refusal.is_empty()
                    && let Some(text) = value.get("refusal").and_then(Value::as_str)
                {
                    self.refusal.push_str(text);
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_summary_text.done" => {
                self.summary.push(&value, kind.ends_with(".done"), sink);
            }
            "response.reasoning_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.reasoning.push_str(delta);
                    sink.on_reasoning(delta);
                }
            }
            "response.output_item.added" => {
                if let Some(item) = value.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let key = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .map(CallKey::Indexed)
                        .or_else(|| self.key_for_item(item.get("id").and_then(Value::as_str)))
                        .unwrap_or(CallKey::Unindexed(self.tools.len() as u64));
                    let call = self.call_mut(key);
                    apply_call_item(call, item);
                    announce(call, sink);
                }
            }
            "response.function_call_arguments.delta" => {
                let index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(CallKey::Indexed)
                    .or_else(|| self.key_for_item(value.get("item_id").and_then(Value::as_str)));
                if let Some(index) = index
                    && let Some(delta) = value.get("delta").and_then(Value::as_str)
                {
                    self.call_mut(index).arguments.push_str(delta);
                }
            }
            "response.function_call_arguments.done" => {
                let index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(CallKey::Indexed)
                    .or_else(|| self.key_for_item(value.get("item_id").and_then(Value::as_str)));
                if let Some(index) = index
                    && let Some(arguments) = value.get("arguments").and_then(Value::as_str)
                {
                    self.call_mut(index).arguments = arguments.to_owned();
                }
            }
            "response.output_item.done" => {
                if let Some(item) = value.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let key = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .map(CallKey::Indexed)
                        .or_else(|| self.key_for_item(item.get("id").and_then(Value::as_str)))
                        .unwrap_or(CallKey::Unindexed(self.tools.len() as u64));
                    let call = self.call_mut(key);
                    apply_call_item(call, item);
                    announce(call, sink);
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                self.terminal = Some(kind.to_owned());
                self.final_response = value.get_mut("response").map(Value::take);
            }
            "response.failed" => {
                let response = value.get("response");
                let error = response
                    .and_then(|r| r.get("error"))
                    .cloned()
                    .unwrap_or_else(|| value.clone());
                return Err(crate::stream_error(crate::ApiStyle::Responses, Some(kind), &error));
            }
            "error" => {
                return Err(crate::stream_error(crate::ApiStyle::Responses, Some(kind), &value));
            }
            _ => {}
        }
        Ok(())
    }

    /// The accumulated text of one part.
    fn part(&self, value: &Value) -> &str {
        let part = text_part(value);
        if part == self.single {
            return &self.single_text;
        }
        self.text.get(&part).map_or("", String::as_str)
    }

    /// Append a delta to the part, keeping the single-part stream out of the map.
    fn append_text(&mut self, value: &Value, delta: &str) {
        let part = text_part(value);
        if part == self.single {
            self.single_text.push_str(delta);
        } else {
            self.text.entry(part).or_default().push_str(delta);
        }
    }

    fn key_for_item(&self, item_id: Option<&str>) -> Option<CallKey> {
        let item_id = item_id?;
        self.tools
            .iter()
            .find(|(_, call)| call.item_id == item_id)
            .map(|(key, _)| *key)
    }

    /// One tool call per identity; replayed indexed items update the call already at that index.
    fn call_mut(&mut self, key: CallKey) -> &mut PartialCall {
        let next = self.tools.len() as u64;
        self.tools.entry(key).or_insert_with(|| PartialCall {
            position: match key {
                CallKey::Indexed(index) => index,
                CallKey::Unindexed(_) => next,
            },
            order: next,
            ..PartialCall::default()
        })
    }

    /// Finalize; without a terminal event this is a retryable truncation.
    pub(crate) fn finish(self) -> Result<Completion, ProviderError> {
        let Some(terminal) = self.terminal else {
            return Err(ProviderError::new(
                ProviderErrorKind::Truncated,
                "the provider closed the Responses stream before response.completed",
            )
            .retryable());
        };
        let parsed = self.final_response.as_ref().and_then(parse_response_object);
        if let Some(parsed) = parsed {
            if let Some(error) = parsed.error {
                return Err(crate::stream_error(crate::ApiStyle::Responses, None, &error));
            }
            if parsed.status.as_deref() == Some("failed") {
                return Err(ProviderError::new(
                    ProviderErrorKind::Server,
                    "the provider marked the response as failed",
                ));
            }
            // Avoid materializing streamed text/tool arguments that the final output replaces.
            let (text, tools) = if parsed.has_output {
                (parsed.text, parsed.tools)
            } else {
                // Parts are ordered by index; the single-part text slots into its own place.
                let mut parts = self.text;
                parts.insert(self.single, self.single_text);
                let text = parts
                    .into_values()
                    .reduce(|mut text, part| {
                        text.push_str(&part);
                        text
                    })
                    .unwrap_or_default();
                (text, finish_tools(self.tools))
            };
            let mut usage = self.usage;
            if parsed.usage.input_tokens > 0 || parsed.usage.cached_tokens > 0 || parsed.usage.output_tokens > 0 {
                usage = parsed.usage;
            }
            let refusal = if parsed.has_output && !parsed.refusal.is_empty() {
                parsed.refusal
            } else {
                self.refusal
            };
            if !refusal.trim().is_empty() {
                return Err(ProviderError::new(
                    ProviderErrorKind::Refusal,
                    format!("the provider refused: {}", refusal.trim()),
                ));
            }
            let finish = if terminal == "response.incomplete" || parsed.status.as_deref() == Some("incomplete") {
                match parsed.incomplete_reason.as_deref() {
                    Some("content_filter") => FinishReason::ContentFilter,
                    Some("max_output_tokens") | None => FinishReason::Length,
                    Some(other) => FinishReason::Other(other.to_owned()),
                }
            } else if tools.is_empty() {
                FinishReason::Stop
            } else {
                FinishReason::ToolCalls
            };
            return Ok(Completion {
                text,
                reasoning: self.reasoning,
                reasoning_summary: if parsed.summary.is_empty() {
                    self.summary.text
                } else {
                    parsed.summary
                },
                tool_calls: tools,
                usage,
                finish,
            });
        }
        Err(ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "the Responses terminal event carried no response object",
        ))
    }

    /// A non-streaming Responses body.
    pub(crate) fn from_json(value: &Value, sink: &mut dyn StreamSink) -> Result<Completion, ProviderError> {
        let parsed = parse_response_object(value).ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the Responses body is not a response object",
            )
        })?;
        if let Some(error) = parsed.error {
            return Err(crate::stream_error(crate::ApiStyle::Responses, None, &error));
        }
        if let Some(status) = parsed.status.as_deref()
            && status == "failed"
        {
            return Err(ProviderError::new(
                ProviderErrorKind::Server,
                "the provider marked the response as failed",
            ));
        }
        if !parsed.refusal.trim().is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Refusal,
                format!("the provider refused: {}", parsed.refusal.trim()),
            ));
        }
        if !parsed.has_output {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the Responses body has no output",
            ));
        }
        if !parsed.text.is_empty() {
            sink.on_text(&parsed.text);
        }
        if !parsed.summary.is_empty() {
            sink.on_reasoning_summary(&parsed.summary);
        }
        for call in &parsed.tools {
            sink.on_tool_call(&call.id, &call.name);
        }
        let finish = if parsed.status.as_deref() == Some("incomplete") {
            match parsed.incomplete_reason.as_deref() {
                Some("content_filter") => FinishReason::ContentFilter,
                Some("max_output_tokens") | None => FinishReason::Length,
                Some(other) => FinishReason::Other(other.to_owned()),
            }
        } else if parsed.tools.is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        };
        Ok(Completion {
            text: parsed.text,
            reasoning: String::new(),
            reasoning_summary: parsed.summary,
            tool_calls: parsed.tools,
            usage: parsed.usage,
            finish,
        })
    }
}

/// Sequential summary parts share one buffer, with no duplicate copy of every streamed delta.
/// A done event may supply an unstreamed suffix, but must never replay text already shown.
#[derive(Debug, Default)]
struct Summary {
    text: String,
    part: Option<(u64, u64)>,
    start: usize,
}

impl Summary {
    fn push(&mut self, value: &Value, done: bool, sink: &mut dyn StreamSink) {
        let Some(text) = value
            .get(if done { "text" } else { "delta" })
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        else {
            return;
        };
        let part = (
            value.get("output_index").and_then(Value::as_u64).unwrap_or(0),
            value.get("summary_index").and_then(Value::as_u64).unwrap_or(0),
        );
        if self.part != Some(part) {
            if !self.text.is_empty() {
                self.text.push_str("\n\n");
                sink.on_reasoning_summary("\n\n");
            }
            self.start = self.text.len();
            self.part = Some(part);
        }
        let delta = if done {
            text.strip_prefix(&self.text[self.start..]).unwrap_or("")
        } else {
            text
        };
        if !delta.is_empty() {
            self.text.push_str(delta);
            sink.on_reasoning_summary(delta);
        }
    }
}

fn text_part(value: &Value) -> (u64, u64) {
    (
        value.get("output_index").and_then(Value::as_u64).unwrap_or(0),
        value.get("content_index").and_then(Value::as_u64).unwrap_or(0),
    )
}

fn apply_call_item(call: &mut PartialCall, item: &Value) {
    if let Some(id) = item.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
        call.item_id = id.to_owned();
    }
    if let Some(id) = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        call.id = id.to_owned();
    }
    if let Some(name) = item.get("name").and_then(Value::as_str)
        && !name.is_empty()
    {
        call.name = name.to_owned();
    }
    if let Some(arguments) = item.get("arguments").and_then(Value::as_str)
        && !arguments.is_empty()
    {
        call.arguments = arguments.to_owned();
    }
}

fn announce(call: &mut PartialCall, sink: &mut dyn StreamSink) {
    if !call.announced && !call.id.is_empty() && !call.name.is_empty() {
        call.announced = true;
        sink.on_tool_call(&call.id, &call.name);
    }
}

fn finish_tools(tools: BTreeMap<CallKey, PartialCall>) -> Vec<ToolCall> {
    let mut out = Vec::new();
    let mut calls: Vec<PartialCall> = tools.into_values().collect();
    calls.sort_by_key(|call| (call.position, call.order));
    for call in calls {
        let arguments = call.arguments.trim();
        out.push(ToolCall {
            id: if call.id.is_empty() {
                format!("call_{}_{}", now_secs(), call.position)
            } else {
                call.id
            },
            name: call.name,
            arguments: if arguments.is_empty() {
                "{}".into()
            } else {
                arguments.to_owned()
            },
        });
    }
    out
}

struct ParsedResponse {
    text: String,
    summary: String,
    refusal: String,
    tools: Vec<ToolCall>,
    usage: Usage,
    status: Option<String>,
    incomplete_reason: Option<String>,
    error: Option<Value>,
    has_output: bool,
}

fn parse_response_object(value: &Value) -> Option<ParsedResponse> {
    let object = value.as_object()?;
    let error = object.get("error").filter(|v| !v.is_null()).cloned();
    let mut parsed = ParsedResponse {
        text: String::new(),
        summary: String::new(),
        refusal: String::new(),
        tools: Vec::new(),
        usage: Usage::default(),
        status: object.get("status").and_then(Value::as_str).map(str::to_owned),
        incomplete_reason: object
            .get("incomplete_details")
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        error,
        has_output: false,
    };
    if let Some(usage_value) = object.get("usage") {
        usage::apply_responses(&mut parsed.usage, usage_value);
    }
    let Some(output) = object.get("output").and_then(Value::as_array) else {
        return Some(parsed);
    };
    parsed.has_output = true;
    let mut tools = Vec::new();
    for (position, item) in output.iter().enumerate() {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "message" => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        match part.get("type").and_then(Value::as_str).unwrap_or("") {
                            "output_text" | "text" => {
                                if let Some(text) = part.get("text").and_then(Value::as_str) {
                                    parsed.text.push_str(text);
                                }
                            }
                            "refusal" => {
                                if let Some(text) = part.get("refusal").and_then(Value::as_str) {
                                    parsed.refusal.push_str(text);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    parsed.text.push_str(text);
                }
            }
            "reasoning" => {
                if let Some(parts) = item.get("summary").and_then(Value::as_array) {
                    for text in parts.iter().filter_map(|part| part.get("text").and_then(Value::as_str)) {
                        if !text.is_empty() {
                            if !parsed.summary.is_empty() {
                                parsed.summary.push_str("\n\n");
                            }
                            parsed.summary.push_str(text);
                        }
                    }
                }
            }
            "function_call" => {
                let id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{}_{}", now_secs(), position));
                let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
                let arguments = match item.get("arguments") {
                    Some(Value::String(text)) => text.clone(),
                    Some(Value::Null) | None => "{}".into(),
                    Some(other) => other.to_string(),
                };
                tools.push(ToolCall { id, name, arguments });
            }
            _ => {}
        }
    }
    parsed.tools = tools;
    Some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct Collect {
        text: String,
        announced: Vec<(String, String)>,
    }

    impl StreamSink for Collect {
        fn on_text(&mut self, delta: &str) {
            self.text.push_str(delta);
        }

        fn on_tool_call(&mut self, id: &str, name: &str) {
            self.announced.push((id.to_owned(), name.to_owned()));
        }
    }

    fn event(value: Value) -> SseEvent {
        SseEvent {
            data: value.to_string(),
            ..SseEvent::default()
        }
    }

    #[test]
    fn completed_response_replaces_deltas_with_the_final_text() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        state
            .handle(
                &event(json!({"type":"response.output_text.delta","delta":"Hel"})),
                &mut sink,
            )
            .unwrap();
        state
            .handle(
                &event(json!({"type":"response.output_text.delta","delta":"lo"})),
                &mut sink,
            )
            .unwrap();
        state
            .handle(
                &event(json!({
                    "type":"response.completed",
                    "response":{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello"}]}],"usage":{"input_tokens":9,"output_tokens":2}}
                })),
                &mut sink,
            )
            .unwrap();
        let done = state.finish().unwrap();
        assert_eq!(done.text, "Hello");
        assert_eq!(sink.text, "Hello");
        assert_eq!(done.usage.input_tokens, 9);
        assert_eq!(done.finish, FinishReason::Stop);
    }

    #[test]
    fn missing_terminal_event_is_truncated() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        state
            .handle(
                &event(json!({"type":"response.output_text.delta","delta":"half"})),
                &mut sink,
            )
            .unwrap();
        assert_eq!(state.finish().unwrap_err().kind, ProviderErrorKind::Truncated);
    }

    #[test]
    fn tool_call_items_are_collected() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        state
            .handle(
                &event(json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","call_id":"c1","name":"shell","arguments":"{\"command\":\"pwd\"}"}]}})),
                &mut sink,
            )
            .unwrap();
        let done = state.finish().unwrap();
        assert_eq!(done.finish, FinishReason::ToolCalls);
        assert_eq!(done.tool_calls[0].id, "c1");
    }

    #[test]
    fn replayed_output_item_done_events_update_one_tool_call() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        let item = |arguments: &str| {
            json!({
                "type":"function_call", "id":"fc_item", "call_id":"call_result",
                "name":"shell", "arguments":arguments
            })
        };
        for value in [
            json!({"type":"response.output_item.added", "output_index":3, "item":item("")}),
            json!({"type":"response.function_call_arguments.delta", "output_index":3,
                "delta":"{\"command\":\"pwd\"}"}),
            json!({"type":"response.output_item.done", "output_index":3,
                "item":item("{\"command\":\"pwd\"}")}),
            json!({"type":"response.output_item.done", "output_index":3,
                "item":item("{\"command\":\"pwd\"}")}),
            json!({"type":"response.completed", "response":{"status":"completed"}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].id, "call_result");
        assert_eq!(done.tool_calls[0].arguments, "{\"command\":\"pwd\"}");
        assert_eq!(sink.announced, [("call_result".to_owned(), "shell".to_owned())]);
    }

    #[test]
    fn unindexed_output_items_keep_their_own_identity_and_order() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        let done = |index: Option<u64>, id: &str, arguments: &str| {
            let mut value = json!({
                "type":"response.output_item.done",
                "item":{"type":"function_call", "id":format!("item-{id}"), "call_id":id,
                    "name":"shell", "arguments":arguments}
            });
            if let Some(index) = index {
                value["output_index"] = json!(index);
            }
            value
        };
        for value in [
            done(Some(1), "c1", "{\"step\":1}"),
            done(None, "unindexed-a", "{}"),
            done(Some(0), "c0", "{}"),
            done(Some(1), "c1", "{\"step\":2}"),
            done(None, "unindexed-b", "{}"),
            json!({"type":"response.completed", "response":{"status":"completed"}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        let ids: Vec<&str> = done.tool_calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, ["c0", "c1", "unindexed-a", "unindexed-b"]);
        assert_eq!(done.tool_calls[1].arguments, "{\"step\":2}");
        assert_eq!(sink.announced.len(), 4);
    }

    #[test]
    fn a_failed_event_is_an_error() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        let error = state
            .handle(
                &event(json!({"type":"response.failed","response":{"status":"failed","error":{"code":"rate_limit_exceeded","message":"slow down"}}})),
                &mut sink,
            )
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::RateLimit);
    }
    #[test]
    fn argument_events_without_an_output_index_use_the_item_id_not_call_id() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type":"response.output_item.added", "output_index":2,
                "item":{"type":"function_call", "id":"fc_item", "call_id":"call_result", "name":"shell", "arguments":""}}),
            json!({"type":"response.function_call_arguments.delta", "item_id":"fc_item", "delta":"{\"command\":"}),
            json!({"type":"response.function_call_arguments.delta", "item_id":"fc_item", "delta":"\"pwd\"}"}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        assert_eq!(state.tools[&CallKey::Indexed(2)].arguments, "{\"command\":\"pwd\"}");
        state
            .handle(
                &event(
                    json!({"type":"response.function_call_arguments.done", "item_id":"fc_item",
            "arguments":"{\"command\":\"Get-Date\"}"}),
                ),
                &mut sink,
            )
            .unwrap();
        state
            .handle(
                &event(json!({"type":"response.completed", "response":{"status":"completed"}})),
                &mut sink,
            )
            .unwrap();
        let done = state.finish().unwrap();
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].id, "call_result");
        assert_eq!(done.tool_calls[0].arguments, "{\"command\":\"Get-Date\"}");
    }

    #[derive(Default)]
    struct Summaries {
        text: String,
        raw: String,
    }
    impl StreamSink for Summaries {
        fn on_text(&mut self, _: &str) {}
        fn on_reasoning(&mut self, text: &str) {
            self.raw.push_str(text);
        }
        fn on_reasoning_summary(&mut self, text: &str) {
            self.text.push_str(text);
        }
    }

    #[test]
    fn summary_parts_are_paragraphs_and_done_events_do_not_replay_deltas() {
        let mut state = ResponsesState::new();
        let mut sink = Summaries::default();
        for value in [
            json!({"type":"response.reasoning_text.delta", "delta":"raw fixture"}),
            json!({"type":"response.reasoning_summary_text.delta", "output_index":0, "summary_index":0, "delta":"**First**"}),
            json!({"type":"response.reasoning_summary_text.done", "output_index":0, "summary_index":0, "text":"**First**"}),
            json!({"type":"response.reasoning_summary_text.delta", "output_index":0, "summary_index":1, "delta":"Check `"}),
            json!({"type":"response.reasoning_summary_text.done", "output_index":0, "summary_index":1, "text":"Check `code`."}),
            json!({"type":"response.reasoning_summary_text.done", "output_index":1, "summary_index":0, "text":"Next item"}),
            json!({"type":"response.completed", "response":{"status":"completed"}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let completion = state.finish().unwrap();
        assert_eq!(sink.text, "**First**\n\nCheck `code`.\n\nNext item");
        assert_eq!(completion.reasoning_summary, sink.text);
        assert_eq!(completion.reasoning, "raw fixture");
        assert_eq!(completion.reasoning, sink.raw);
    }

    #[test]
    fn completed_and_non_streaming_objects_preserve_summary_only_responses() {
        let response = json!({"status":"completed", "output":[
            {"type":"reasoning", "summary":[{"type":"summary_text", "text":"First"},
                {"type":"summary_text", "text":"Second"}]},
            {"type":"message", "content":[{"type":"output_text", "text":"Answer"}]}
        ]});
        let mut sink = Summaries::default();
        let completion = ResponsesState::from_json(&response, &mut sink).unwrap();
        assert_eq!(completion.reasoning_summary, "First\n\nSecond");
        assert_eq!(sink.text, completion.reasoning_summary);
        assert!(completion.reasoning.is_empty());
        let mut state = ResponsesState::new();
        state
            .handle(
                &event(json!({"type":"response.completed", "response":response})),
                &mut sink,
            )
            .unwrap();
        assert_eq!(state.finish().unwrap().reasoning_summary, "First\n\nSecond");
    }

    #[test]
    fn terminal_usage_without_output_still_updates_the_meter() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        state
            .handle(
                &event(json!({"type":"response.output_text.delta", "delta":"answer"})),
                &mut sink,
            )
            .unwrap();
        state
            .handle(
                &event(json!({"type":"response.completed", "response":{"status":"completed",
            "usage":{"input_tokens":27,"output_tokens":4}}})),
                &mut sink,
            )
            .unwrap();
        let completed = state.finish().unwrap();
        assert_eq!(completed.text, "answer");
        assert_eq!(completed.usage.input_tokens, 27);
        assert_eq!(completed.usage.output_tokens, 4);
    }
    #[test]
    fn text_done_events_supply_only_each_parts_unstreamed_suffix() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type":"response.output_text.delta", "output_index":0, "content_index":0, "delta":"Hel"}),
            json!({"type":"response.output_text.done", "output_index":0, "content_index":0, "text":"Hello"}),
            json!({"type":"response.output_text.done", "output_index":0, "content_index":0, "text":"Hello"}),
            json!({"type":"response.output_text.done", "output_index":0, "content_index":1, "text":" world"}),
            json!({"type":"response.output_text.delta", "output_index":1, "content_index":0, "delta":"!"}),
            json!({"type":"response.output_text.done", "output_index":1, "content_index":0, "text":"!"}),
            json!({"type":"response.completed", "response":{"status":"completed"}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        assert_eq!(sink.text, "Hello world!");
        assert_eq!(state.finish().unwrap().text, sink.text);
    }

    #[test]
    fn interleaved_text_parts_keep_independent_done_prefixes() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type":"response.output_text.delta", "output_index":1, "content_index":0, "delta":"B"}),
            json!({"type":"response.output_text.delta", "output_index":0, "content_index":0, "delta":"A"}),
            json!({"type":"response.output_text.done", "output_index":1, "content_index":0, "text":"Beta"}),
            json!({"type":"response.output_text.done", "output_index":0, "content_index":0, "text":"Alpha"}),
            json!({"type":"response.output_text.done", "output_index":0, "content_index":0, "text":"rewritten"}),
            json!({"type":"response.completed", "response":{"status":"completed"}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        assert_eq!(sink.text, "BAetalpha", "do not replay a changed final prefix");
        assert_eq!(state.finish().unwrap().text, "AlphaBeta");
    }
}
