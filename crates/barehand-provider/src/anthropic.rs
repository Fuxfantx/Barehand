//! Anthropic Messages streaming and non-streaming responses.

use std::collections::BTreeMap;

use barehand_http::SseEvent;
use serde_json::Value;

use crate::usage;
use crate::{Completion, FinishReason, ProviderError, ProviderErrorKind, StreamSink, ToolCall};

#[derive(Debug, Default)]
struct ToolBuilder {
    id: String,
    name: String,
    partial_json: String,
    initial_input: Option<Value>,
    announced: bool,
}

/// State for one Anthropic Messages call.
#[derive(Debug, Default)]
pub(crate) struct AnthropicState {
    text: String,
    reasoning: String,
    tools: BTreeMap<u64, ToolBuilder>,
    usage: usage::AnthropicUsage,
    stop_reason: Option<String>,
    saw_stop: bool,
}

impl AnthropicState {
    /// Fresh accumulator.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_done(&self) -> bool {
        self.saw_stop
    }

    /// Handle one SSE event.
    pub(crate) fn handle(&mut self, event: &SseEvent, sink: &mut dyn StreamSink) -> Result<(), ProviderError> {
        let data = event.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let Some(value) = crate::event_json(crate::ApiStyle::Anthropic, event.event.as_deref(), data)? else {
            return Ok(());
        };
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");
        match kind {
            "message_start" => {
                let message = value["message"]
                    .as_object()
                    .ok_or_else(|| ProviderError::unreadable("the Anthropic message_start has no message object"))?;
                if let Some(usage_value) = message.get("usage") {
                    self.usage.update(usage_value);
                }
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(block) = value.get("content_block") {
                    match block.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(text) = block.get("text").and_then(Value::as_str)
                                && !text.is_empty()
                            {
                                self.text.push_str(text);
                                sink.on_text(text);
                            }
                        }
                        "thinking" => {
                            if let Some(text) = block.get("thinking").and_then(Value::as_str)
                                && !text.is_empty()
                            {
                                self.reasoning.push_str(text);
                                sink.on_reasoning(text);
                            }
                        }
                        "tool_use" => {
                            let entry = self.tools.entry(index).or_default();
                            entry.id = block.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                            entry.name = block.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
                            if let Some(input) = block.get("input").filter(|v| v.is_object())
                                && input.as_object().is_some_and(|o| !o.is_empty())
                            {
                                entry.initial_input = Some(input.clone());
                            }
                            announce(entry, sink);
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let Some(delta) = value.get("delta") else {
                    return Ok(());
                };
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            self.text.push_str(text);
                            sink.on_text(text);
                        }
                    }
                    "thinking_delta" => {
                        if let Some(text) = delta.get("thinking").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            self.reasoning.push_str(text);
                            sink.on_reasoning(text);
                        }
                    }
                    "input_json_delta" => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                            && !partial.is_empty()
                        {
                            self.tools.entry(index).or_default().partial_json.push_str(partial);
                            sink.on_partial_output();
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = Some(reason.to_owned());
                }
                if let Some(usage_value) = value.get("usage") {
                    self.usage.update(usage_value);
                }
            }
            "message_stop" => {
                self.saw_stop = true;
            }
            _ => {}
        }
        Ok(())
    }

    /// Finalize; a stream without `message_stop` is retryable truncation.
    pub(crate) fn finish(self) -> Result<Completion, ProviderError> {
        if !self.saw_stop {
            return Err(ProviderError::new(
                ProviderErrorKind::Truncated,
                "the provider closed the Anthropic stream before message_stop",
            )
            .retryable());
        }
        let tools = finish_tools(self.tools);
        let finish = finish_reason(self.stop_reason.as_deref(), !tools.is_empty());
        Ok(Completion {
            replay: Vec::new(),
            text: self.text,
            reasoning: self.reasoning,
            reasoning_summary: String::new(),
            summary_phases: 0,
            tool_calls: tools,
            usage: self.usage.finish(),
            finish,
        })
    }

    /// A complete, non-streaming Messages body.
    pub(crate) fn from_json(value: &Value, sink: &mut dyn StreamSink) -> Result<Completion, ProviderError> {
        let object = value
            .as_object()
            .ok_or_else(|| ProviderError::unreadable("the Anthropic body is not an object"))?;
        if object.get("type").and_then(Value::as_str) == Some("error")
            || object.get("error").is_some_and(|error| !error.is_null())
        {
            return Err(crate::stream_error(crate::ApiStyle::Anthropic, None, value));
        }
        if object
            .get("stop_reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
            .is_none()
        {
            return Err(ProviderError::new(
                ProviderErrorKind::Truncated,
                "the provider returned an Anthropic message without a stop_reason",
            )
            .retryable());
        }
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut tools = Vec::new();
        let blocks = object
            .get("content")
            .and_then(Value::as_array)
            .ok_or_else(|| ProviderError::unreadable("the Anthropic message has no content array"))?;
        for block in blocks {
            if !block.is_object() {
                return Err(ProviderError::unreadable(
                    "the Anthropic message contains a non-object block",
                ));
            }
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(part) = block.get("text").and_then(Value::as_str) {
                        text.push_str(part);
                    }
                }
                "thinking" => {
                    if let Some(part) = block.get("thinking").and_then(Value::as_str) {
                        reasoning.push_str(part);
                    }
                }
                "tool_use" => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(crate::fallback_call_id);
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
                    let arguments = match block.get("input") {
                        Some(input) if input.is_object() => input.to_string(),
                        _ => "{}".into(),
                    };
                    tools.push(ToolCall { id, name, arguments });
                }
                _ => {}
            }
        }
        let usage = object.get("usage").map(usage::anthropic).unwrap_or_default();
        if !text.is_empty() {
            sink.on_text(&text);
        }
        if !reasoning.is_empty() {
            sink.on_reasoning(&reasoning);
        }
        for call in &tools {
            sink.on_tool_call(&call.id, &call.name);
        }
        let finish = finish_reason(object.get("stop_reason").and_then(Value::as_str), !tools.is_empty());
        Ok(Completion {
            replay: Vec::new(),
            text,
            reasoning,
            reasoning_summary: String::new(),
            summary_phases: 0,
            tool_calls: tools,
            usage,
            finish,
        })
    }
}

fn finish_reason(reason: Option<&str>, has_tools: bool) -> FinishReason {
    match reason {
        Some(reason) if crate::context_exhausted(reason) => FinishReason::ContextFull,
        Some("tool_use") => FinishReason::ToolCalls,
        Some("max_tokens") => FinishReason::Length,
        Some("refusal") => FinishReason::ContentFilter,
        _ if has_tools => FinishReason::ToolCalls,
        Some("end_turn" | "stop_sequence" | "pause_turn") | None => FinishReason::Stop,
        Some(other) => FinishReason::Other(other.to_owned()),
    }
}

fn announce(call: &mut ToolBuilder, sink: &mut dyn StreamSink) {
    if !call.announced && !call.id.is_empty() && !call.name.is_empty() {
        call.announced = true;
        sink.on_tool_call(&call.id, &call.name);
    }
}

fn finish_tools(tools: BTreeMap<u64, ToolBuilder>) -> Vec<ToolCall> {
    let mut out = Vec::with_capacity(tools.len());
    for call in tools.into_values() {
        let arguments = match call.initial_input {
            Some(input) if call.partial_json.trim().is_empty() => input.to_string(),
            _ => crate::tool_arguments(call.partial_json),
        };
        out.push(ToolCall {
            id: if call.id.is_empty() {
                crate::fallback_call_id()
            } else {
                call.id
            },
            name: call.name,
            arguments,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct Collect {
        text: String,
        tools: usize,
    }

    impl StreamSink for Collect {
        fn on_text(&mut self, delta: &str) {
            self.text.push_str(delta);
        }
        fn on_tool_call(&mut self, _: &str, _: &str) {
            self.tools += 1;
        }
    }

    fn event(value: Value) -> SseEvent {
        SseEvent {
            data: value.to_string(),
            ..SseEvent::default()
        }
    }

    #[test]
    fn context_exhaustion_takes_precedence_over_tool_blocks() {
        assert_eq!(
            finish_reason(Some("model_context_window_exceeded"), true),
            FinishReason::ContextFull
        );
    }

    #[test]
    fn text_thinking_tool_and_usage_are_parsed() {
        let mut state = AnthropicState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":90,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hi"}}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tu1","name":"shell","input":{}}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"pwd\"}"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}),
            json!({"type":"message_stop"}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(done.text, "Hi");
        assert_eq!(sink.text, "Hi");
        assert_eq!(done.tool_calls[0].arguments, "{\"command\":\"pwd\"}");
        assert_eq!(done.usage.cached_tokens, 90);
        assert_eq!(done.usage.output_tokens, 20);
        assert_eq!(done.finish, FinishReason::ToolCalls);
    }

    #[test]
    fn sparse_usage_snapshots_replace_only_present_components() {
        let mut state = AnthropicState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type":"message_start","message":{"usage":{"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":90}}}),
            json!({"type":"message_delta","usage":{"input_tokens":u64::MAX,"output_tokens":4}}),
            json!({"type":"message_delta","usage":{"input_tokens":12,"output_tokens":6}}),
            json!({"type":"message_delta","usage":{"cache_creation_input_tokens":0}}),
            json!({"type":"message_stop"}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let usage = state.finish().unwrap().usage;
        assert_eq!(usage.input_tokens, 102);
        assert_eq!(usage.cached_tokens, 90);
        assert_eq!(usage.output_tokens, 6);
    }

    #[test]
    fn a_stream_without_message_stop_is_truncated() {
        let mut state = AnthropicState::new();
        let mut sink = Collect::default();
        state
            .handle(
                &event(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half"}})),
                &mut sink,
            )
            .unwrap();
        assert_eq!(state.finish().unwrap_err().kind, ProviderErrorKind::Truncated);
    }

    #[test]
    fn error_events_stop_the_call() {
        let mut state = AnthropicState::new();
        let mut sink = Collect::default();
        let error = state
            .handle(
                &event(json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}})),
                &mut sink,
            )
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Overloaded);
    }

    #[test]
    fn non_streaming_messages_parse() {
        let mut sink = Collect::default();
        let value = json!({"content":[{"type":"text","text":"Done"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}});
        let done = AnthropicState::from_json(&value, &mut sink).unwrap();
        assert_eq!(done.text, "Done");
        assert_eq!(sink.text, "Done");
        assert_eq!(done.finish, FinishReason::Stop);
    }

    #[test]
    fn initial_and_non_streaming_thinking_is_not_lost() {
        #[derive(Default)]
        struct Thinking(String);
        impl StreamSink for Thinking {
            fn on_text(&mut self, _: &str) {}
            fn on_reasoning(&mut self, text: &str) {
                self.0.push_str(text);
            }
        }
        let mut state = AnthropicState::new();
        let mut sink = Thinking::default();
        for value in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"first"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":" second"}}),
            json!({"type":"message_stop"}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let completion = state.finish().unwrap();
        assert_eq!(completion.reasoning, "first second");
        assert_eq!(sink.0, completion.reasoning);
        let mut sink = Thinking::default();
        let completion = AnthropicState::from_json(&json!({
            "content":[{"type":"thinking","thinking":"first second"},{"type":"redacted_thinking","data":"opaque"},{"type":"text","text":"answer"}],
            "stop_reason":"end_turn"
        }), &mut sink).unwrap();
        assert_eq!(completion.text, "answer");
        assert_eq!(completion.reasoning, "first second");
        assert_eq!(sink.0, completion.reasoning);
    }
    #[test]
    fn finish_reasons_match_for_streams_and_json_including_refusal() {
        for reason in [
            "end_turn",
            "stop_sequence",
            "pause_turn",
            "max_tokens",
            "refusal",
            "tool_use",
            "unknown",
        ] {
            let mut state = AnthropicState::new();
            let mut sink = Collect::default();
            state
                .handle(
                    &event(json!({"type":"message_delta","delta":{"stop_reason":reason}})),
                    &mut sink,
                )
                .unwrap();
            state.handle(&event(json!({"type":"message_stop"})), &mut sink).unwrap();
            let streamed = state.finish().unwrap();
            let complete = AnthropicState::from_json(&json!({"content":[],"stop_reason":reason}), &mut sink).unwrap();
            assert_eq!(streamed.finish, complete.finish, "{reason}");
            if reason == "refusal" {
                assert_eq!(complete.finish, FinishReason::ContentFilter);
            }
        }
    }

    #[test]
    fn an_unfinished_json_message_is_rejected_before_any_output_is_emitted() {
        let mut sink = Collect::default();
        for value in [
            json!({"content": [{"type": "text", "text": "partial"}]}),
            json!({"content": [{"type": "text", "text": "partial"}], "stop_reason": null}),
            json!({"content": [{"type": "tool_use", "id": "c1", "name": "shell", "input": {}}], "stop_reason": ""}),
        ] {
            let error = AnthropicState::from_json(&value, &mut sink).unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::Truncated);
            assert!(error.is_retryable());
            assert!(sink.text.is_empty());
            assert_eq!(sink.tools, 0);
        }
        let done = AnthropicState::from_json(
            &json!({"content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"}),
            &mut sink,
        )
        .unwrap();
        assert_eq!(done.text, "done");
        assert_eq!(sink.text, "done");
    }
}
