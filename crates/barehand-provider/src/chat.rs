//! OpenAI-compatible Chat Completions streaming and non-streaming responses.

use std::collections::BTreeMap;

use barehand_http::SseEvent;
use serde_json::Value;

use crate::usage;
use crate::{Completion, FinishReason, ProviderError, ProviderErrorKind, StreamSink, ToolCall, Usage};

#[derive(Debug, Default)]
struct PartialCall {
    order: i64,
    id: String,
    name: String,
    arguments: String,
    announced: bool,
}

/// A delta's position in `tool_calls` is not a stream index. Keep arrival order for
/// ties and keep *all* owners of an index: some gateways only ever emit index zero.
#[derive(Debug, Default)]
struct Calls {
    slots: Vec<PartialCall>,
    by_index: BTreeMap<i64, Vec<usize>>,
    by_id: BTreeMap<String, usize>,
    last: Option<usize>,
    next_order: i64,
}

impl PartialCall {
    fn complete(&self) -> bool {
        serde_json::from_str::<serde::de::IgnoredAny>(&self.arguments).is_ok()
    }
}

impl Calls {
    fn resolve(&mut self, index: Option<i64>, id: &str, named: bool) -> Result<&mut PartialCall, ProviderError> {
        let indexed = index.and_then(|i| self.by_index.get(&i));
        let recent = indexed.and_then(|owners| owners.last().copied());
        // A second complete call with a repeated ID is not a name/argument fragment.
        // Keep both so the runtime can meter the response and reject the duplicate batch.
        let mut slot = self.by_id.get(id).copied().filter(|&i| {
            let call = &self.slots[i];
            !named || call.name.is_empty() || !call.complete()
        });
        if slot.is_none() && !id.is_empty() {
            // A late ID may identify an anonymous call, but never rename another call.
            slot = recent
                .or_else(|| if index.is_none() && !named { self.last } else { None })
                .filter(|&i| self.slots[i].id.is_empty());
        } else if id.is_empty() {
            slot = recent;
            if indexed.is_some_and(|owners| owners.len() > 1) || (index.is_none() && self.slots.len() > 1) {
                let mut pending = self
                    .slots
                    .iter()
                    .enumerate()
                    .filter(|(i, call)| indexed.is_none_or(|owners| owners.contains(i)) && !call.complete());
                if let Some((i, _)) = pending.next() {
                    if pending.next().is_some() {
                        return Err(ProviderError::new(
                            ProviderErrorKind::MalformedResponse,
                            "ambiguous tool-call continuation without a unique index or ID",
                        ));
                    }
                    slot = Some(i);
                } else if named {
                    slot = None;
                }
            }
            if index.is_none() && slot.is_none() {
                slot = self.last.filter(|&i| {
                    let call = &self.slots[i];
                    !(named && !call.name.is_empty() && call.complete())
                });
            }
        }
        let slot = slot.unwrap_or_else(|| {
            let order = index.unwrap_or(self.next_order);
            self.next_order = self.next_order.max(order.saturating_add(1));
            self.slots.push(PartialCall {
                order,
                ..Default::default()
            });
            self.slots.len() - 1
        });
        if let Some(index) = index
            && recent != Some(slot)
        {
            let owners = self.by_index.entry(index).or_default();
            owners.retain(|&i| i != slot);
            owners.push(slot);
        }
        let call = &mut self.slots[slot];
        if !id.is_empty() && call.id.is_empty() {
            call.id = id.to_owned();
            self.by_id.insert(call.id.clone(), slot);
        }
        self.last = Some(slot);
        Ok(call)
    }
}

/// State for one Chat Completions call.
#[derive(Debug, Default)]
pub(crate) struct ChatState {
    text: String,
    reasoning: String,
    refusal: String,
    tools: Calls,
    usage: Usage,
    finish_reason: Option<String>,
    got_done: bool,
}

impl ChatState {
    /// A fresh accumulator.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_done(&self) -> bool {
        self.got_done
    }

    /// Handle one SSE event.
    pub(crate) fn handle(&mut self, event: &SseEvent, sink: &mut dyn StreamSink) -> Result<(), ProviderError> {
        let data = event.data.trim();
        if data == "[DONE]" {
            self.got_done = true;
            return Ok(());
        }
        if data.is_empty() {
            return Ok(());
        }
        let value = crate::event_json(crate::ApiStyle::Chat, event.event.as_deref(), data)?;
        self.absorb(&value, sink)
    }

    fn absorb(&mut self, value: &Value, sink: &mut dyn StreamSink) -> Result<(), ProviderError> {
        if let Some(object) = value.as_object() {
            if let Some(usage_value) = object.get("usage") {
                usage::apply_chat(&mut self.usage, usage_value);
            }
            let Some(choice) = object
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|choices| choices.first())
            else {
                return Ok(());
            };
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                self.finish_reason = Some(reason.to_owned());
            }
            // Streaming chunks use `delta`; a complete JSON body (or a few gateways) uses `message`.
            let body = choice
                .get("delta")
                .filter(|value| !value.is_null())
                .or_else(|| choice.get("message").filter(|value| !value.is_null()));
            if let Some(body) = body {
                self.absorb_message(body, sink)?;
            }
        }
        Ok(())
    }

    fn absorb_message(&mut self, body: &Value, sink: &mut dyn StreamSink) -> Result<(), ProviderError> {
        if let Some(content) = body.get("content") {
            match content {
                Value::String(text) => {
                    if !text.is_empty() {
                        self.text.push_str(text);
                        sink.on_text(text);
                    }
                }
                Value::Array(parts) => {
                    for part in parts {
                        let Some(text) = part.get("text").and_then(Value::as_str) else {
                            continue;
                        };
                        if text.is_empty() {
                            continue;
                        }
                        match part.get("type").and_then(Value::as_str) {
                            Some("text" | "input_text" | "output_text") => {
                                self.text.push_str(text);
                                sink.on_text(text);
                            }
                            Some("reasoning_text" | "reasoning") => {
                                self.reasoning.push_str(text);
                                sink.on_reasoning(text);
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(refusal) = body.get("refusal").and_then(Value::as_str)
            && !refusal.is_empty()
        {
            self.refusal.push_str(refusal);
        }
        // A gateway may expose the same chain of thought under both names. They are aliases, not
        // two deltas: reading both duplicates the opening words of every reasoning stream.
        let reasoning = body
            .get("reasoning_content")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .or_else(|| {
                body.get("reasoning")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            });
        if let Some(text) = reasoning {
            self.reasoning.push_str(text);
            sink.on_reasoning(text);
        }
        let Some(calls) = body.get("tool_calls").and_then(Value::as_array) else {
            return Ok(());
        };
        for call in calls.iter().filter(|call| call.is_object()) {
            let index = call
                .get("index")
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()));
            let id = call["id"].as_str().unwrap_or_default();
            let function = &call["function"];
            let name = function["name"].as_str().unwrap_or_default();
            let entry = self.tools.resolve(index, id, !name.is_empty())?;
            entry.name.push_str(name);
            if let Some(arguments) = function["arguments"].as_str().filter(|s| !s.is_empty()) {
                entry.arguments.push_str(arguments);
                sink.on_partial_output();
            }
            if !entry.announced && !entry.id.is_empty() && !entry.name.is_empty() {
                entry.announced = true;
                sink.on_tool_call(&entry.id, &entry.name);
            }
        }
        Ok(())
    }

    /// Turn the accumulated chunks into a result, or refuse a stream that never finished.
    pub(crate) fn finish(self) -> Result<Completion, ProviderError> {
        if !self.refusal.trim().is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Refusal,
                format!("the provider refused: {}", self.refusal.trim()),
            ));
        }
        if self.finish_reason.is_none() && !self.got_done {
            return Err(ProviderError::new(
                ProviderErrorKind::Truncated,
                "the provider closed the stream before its completion marker",
            )
            .retryable());
        }
        let mut calls = self.tools.slots;
        calls.sort_by_key(|call| call.order);
        let mut tool_calls = Vec::with_capacity(calls.len());
        for call in calls {
            tool_calls.push(ToolCall {
                id: if call.id.is_empty() {
                    crate::fallback_call_id()
                } else {
                    call.id
                },
                name: call.name,
                arguments: crate::tool_arguments(call.arguments),
            });
        }
        let reason = self
            .finish_reason
            .as_deref()
            .unwrap_or(if self.got_done { "stop" } else { "" });
        let finish = match reason {
            reason if crate::context_exhausted(reason) => FinishReason::ContextFull,
            "tool_calls" | "function_call" => FinishReason::ToolCalls,
            "length" | "max_tokens" => FinishReason::Length,
            "content_filter" => FinishReason::ContentFilter,
            "stop" | "" => {
                if tool_calls.is_empty() {
                    FinishReason::Stop
                } else {
                    FinishReason::ToolCalls
                }
            }
            other => {
                if tool_calls.is_empty() {
                    FinishReason::Other(other.to_owned())
                } else {
                    FinishReason::ToolCalls
                }
            }
        };
        Ok(Completion {
            replay: Vec::new(),
            text: self.text,
            reasoning: self.reasoning,
            reasoning_summary: String::new(),
            summary_phases: 0,
            tool_calls,
            usage: self.usage,
            finish,
        })
    }

    /// Parse a complete, non-streaming Chat Completions response.
    pub(crate) fn from_json(value: &Value, sink: &mut dyn StreamSink) -> Result<Completion, ProviderError> {
        let object = value.as_object().ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the Chat Completions body is not an object",
            )
        })?;
        if let Some(error) = object.get("error")
            && !error.is_null()
        {
            return Err(crate::stream_error(crate::ApiStyle::Chat, None, value));
        }
        let Some(choices) = object.get("choices").and_then(Value::as_array) else {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the Chat Completions body has no choices array",
            ));
        };
        let choice = choices.first().and_then(Value::as_object).ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the Chat Completions body has no choice object",
            )
        })?;
        if !["message", "delta"]
            .iter()
            .any(|key| choice.get(*key).is_some_and(Value::is_object))
        {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the Chat Completions choice has no message or delta object",
            ));
        }
        match choice.get("finish_reason") {
            Some(Value::String(_)) => {}
            Some(Value::Null) | None => {
                return Err(ProviderError::new(
                    ProviderErrorKind::Truncated,
                    "the provider closed the Chat Completions response before its finish_reason",
                )
                .retryable());
            }
            Some(_) => {
                return Err(ProviderError::new(
                    ProviderErrorKind::MalformedResponse,
                    "the Chat Completions finish_reason is not a string",
                ));
            }
        }
        // Validate refusal before emitting text or tool callbacks from a complete body,
        // matching the Responses and Anthropic non-streaming paths.
        let refusal = choice
            .get("message")
            .filter(|body| !body.is_null())
            .or_else(|| choice.get("delta").filter(|body| !body.is_null()))
            .and_then(|body| body.get("refusal"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !refusal.trim().is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Refusal,
                format!("the provider refused: {}", refusal.trim()),
            ));
        }
        let mut state = Self::new();
        state.absorb(value, sink)?;
        state.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct Collect {
        text: String,
        reasoning: String,
        announced: usize,
    }

    impl StreamSink for Collect {
        fn on_text(&mut self, delta: &str) {
            self.text.push_str(delta);
        }
        fn on_tool_call(&mut self, _id: &str, _name: &str) {
            self.announced += 1;
        }
        fn on_reasoning(&mut self, delta: &str) {
            self.reasoning.push_str(delta);
        }
    }

    #[test]
    fn aliased_reasoning_fields_are_read_once() {
        let mut state = ChatState::new();
        let mut sink = Collect::default();
        state
            .handle(
                &event(json!({"choices":[{"delta":{"reasoning_content":"think","reasoning":"think"}}]})),
                &mut sink,
            )
            .unwrap();
        assert_eq!(sink.reasoning, "think");
    }

    #[test]
    fn reasoning_content_parts_do_not_become_assistant_text() {
        let mut state = ChatState::new();
        let mut sink = Collect::default();
        state
            .handle(
                &event(json!({"choices":[{"delta":{"content":[{"type":"reasoning_text","text":"why"},{"type":"text","text":"answer"}]}}]})),
                &mut sink,
            )
            .unwrap();
        assert_eq!(sink.reasoning, "why");
        assert_eq!(sink.text, "answer");
    }

    fn event(data: Value) -> SseEvent {
        SseEvent {
            data: data.to_string(),
            ..SseEvent::default()
        }
    }

    #[test]
    fn text_tool_calls_and_usage_accumulate() {
        let mut state = ChatState::new();
        let mut sink = Collect::default();
        state
            .handle(&event(json!({"choices":[{"delta":{"content":"Hel"}}]})), &mut sink)
            .unwrap();
        state
            .handle(&event(json!({"choices":[{"delta":{"content":"lo","tool_calls":[{"index":0,"id":"call_1","function":{"name":"shell","arguments":"{\"command\":"}}]}}]})), &mut sink)
            .unwrap();
        state
            .handle(
                &event(json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"pwd\"}"}}]}}]})),
                &mut sink,
            )
            .unwrap();
        state
            .handle(&event(json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":12,"completion_tokens":5}})), &mut sink)
            .unwrap();
        state
            .handle(
                &SseEvent {
                    data: "[DONE]".into(),
                    ..SseEvent::default()
                },
                &mut sink,
            )
            .unwrap();
        let done = state.finish().unwrap();
        assert_eq!(done.text, "Hello");
        assert_eq!(sink.text, "Hello");
        assert_eq!(sink.announced, 1);
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].arguments, "{\"command\":\"pwd\"}");
        assert_eq!(done.usage.input_tokens, 12);
        assert_eq!(done.usage.output_tokens, 5);
        assert_eq!(done.finish, FinishReason::ToolCalls);
    }

    #[test]
    fn a_stream_without_finish_or_done_is_truncated() {
        let mut state = ChatState::new();
        let mut sink = Collect::default();
        state
            .handle(&event(json!({"choices":[{"delta":{"content":"half"}}]})), &mut sink)
            .unwrap();
        let error = state.finish().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Truncated);
        assert!(error.is_retryable());
    }

    #[test]
    fn an_error_object_is_not_text() {
        let mut state = ChatState::new();
        let mut sink = Collect::default();
        let error = state
            .handle(
                &event(json!({"error":{"message":"rate limited","type":"rate_limit_exceeded"}})),
                &mut sink,
            )
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::RateLimit);
        assert!(sink.text.is_empty());
    }

    #[test]
    fn non_streaming_responses_parse() {
        let mut sink = Collect::default();
        let value = json!({
            "choices":[{"message":{"content":"hi","tool_calls":[{"id":"c","type":"function","function":{"name":"shell","arguments":"{}"}}]},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":4,"completion_tokens":2}
        });
        let done = ChatState::from_json(&value, &mut sink).unwrap();
        assert_eq!(done.text, "hi");
        assert_eq!(sink.text, "hi");
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.finish, FinishReason::ToolCalls);
    }

    #[test]
    fn a_tool_chunk_with_text_field_does_not_need_content() {
        let mut state = ChatState::new();
        let mut sink = Collect::default();
        let chunk = json!({"choices":[{"delta":{"text":"x","tool_calls":[{"index":0,"id":"call_1","function":{"name":"shell","arguments":"{\"command\":\"Write-Output 'tool-ok'; exit 3\"}"}}]}}]});
        state.handle(&event(chunk), &mut sink).unwrap();
        state
            .handle(
                &event(json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]})),
                &mut sink,
            )
            .unwrap();
        state
            .handle(
                &SseEvent {
                    data: "[DONE]".into(),
                    ..SseEvent::default()
                },
                &mut sink,
            )
            .unwrap();
        let done = state.finish().unwrap();
        assert_eq!(done.tool_calls.len(), 1);
    }

    #[test]
    fn streamed_calls_allow_missing_null_and_reused_indices_without_cross_wiring() {
        let mut state = ChatState::new();
        let mut sink = Collect::default();
        for call in [
            json!({"index":1,"id":"a","function":{"name":"sh","arguments":"{"}}),
            json!({"index":"1","id":"b","function":{"name":"other","arguments":"{}"}}),
            json!({"index":1,"function":{"name":"ell","arguments":"}"}}),
            json!({"index":0,"id":"first","function":{"name":"one","arguments":"{}"}}),
            json!({"index":null,"id":"c","function":{"name":"two","arguments":"{"}}),
            json!({"function":{"arguments":"}"}}),
            json!({"function":{"name":"three","arguments":"{}"}}),
            json!({"function":{"name":"four","arguments":"{}"}}),
        ] {
            state
                .handle(&event(json!({"choices":[{"delta":{"tool_calls":[call]}}]})), &mut sink)
                .unwrap();
        }
        state.got_done = true;
        let calls = state.finish().unwrap().tool_calls;
        assert_eq!(
            calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["one", "shell", "other", "two", "three", "four"]
        );
        assert!(calls.iter().all(|c| !c.id.is_empty() && c.arguments == "{}"));
        assert_ne!(calls[4].id, calls[5].id);
        assert_eq!(sink.announced, 4);
    }

    #[test]
    fn complete_calls_are_independent_even_when_ids_are_missing_or_duplicated() {
        let response = json!({"choices":[{"message":{"tool_calls":[
            {"id":"same","function":{"name":"first","arguments":"{}"}},
            {"id":"same","function":{"name":"second","arguments":"{}"}},
            {"id":"","function":{"name":"third","arguments":"{}"}},
            {"id":null,"function":{"name":"fourth","arguments":"{}"}}
        ]},"finish_reason":"tool_calls"}]});
        let calls = ChatState::from_json(&response, &mut Collect::default())
            .unwrap()
            .tool_calls;
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].id, calls[1].id);
        assert_ne!(calls[2].id, calls[3].id);
        assert!(calls.iter().all(|call| !call.id.is_empty() && call.arguments == "{}"));
    }

    #[test]
    fn ambiguous_parallel_arguments_abort_instead_of_selecting_a_command() {
        for index in [Value::Null, json!(0)] {
            let mut state = ChatState::new();
            let mut sink = Collect::default();
            for id in ["a", "b"] {
                state.absorb_message(&json!({"tool_calls":[{"index": index, "id": id, "function":{"name":"shell","arguments":"{"}}]}), &mut sink).unwrap();
            }
            let error = state
                .absorb_message(
                    &json!({"tool_calls":[{"index": index,"function":{"arguments":"}"}}]}),
                    &mut sink,
                )
                .unwrap_err();
            assert!(error.to_string().contains("ambiguous"));
        }
    }

    #[test]
    fn fragmented_tool_names_and_arguments_are_concatenated_by_index() {
        let mut state = ChatState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c0","function":{"name":"sh","arguments":"{\"command\":"}},{"index":1,"id":"c1","function":{"name":"oth","arguments":"{"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"name":"er","arguments":"}"}},{"index":0,"function":{"name":"ell","arguments":"\"pwd\"}"}}]},"finish_reason":"tool_calls"}]}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let completion = state.finish().unwrap();
        assert_eq!(completion.tool_calls[0].name, "shell");
        assert_eq!(completion.tool_calls[0].arguments, r#"{"command":"pwd"}"#);
        assert_eq!(completion.tool_calls[1].name, "other");
        assert_eq!(completion.tool_calls[1].arguments, "{}");
        assert_eq!(sink.announced, 2);
    }

    #[test]
    fn an_unfinished_json_body_is_rejected_before_any_output_is_emitted() {
        let mut sink = Collect::default();
        for body in [
            json!({"choices": [{"message": {"content": "partial"}}]}),
            json!({"choices": [{"message": {"content": "partial", "tool_calls": [
                {"id": "call_1", "function": {"name": "shell", "arguments": "{}"}}
            ]}, "finish_reason": null}]}),
        ] {
            let error = ChatState::from_json(&body, &mut sink).unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::Truncated);
            assert!(error.is_retryable());
            assert!(sink.text.is_empty());
            assert_eq!(sink.announced, 0);
        }
        let error = ChatState::from_json(
            &json!({"error": {"message": "slow down", "type": "rate_limit_exceeded"}}),
            &mut sink,
        )
        .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::RateLimit);
        let complete = json!({"choices": [{"message": {"content": "done"}, "finish_reason": "stop"}]});
        let done = ChatState::from_json(&complete, &mut sink).unwrap();
        assert_eq!(done.text, "done");
        assert_eq!(sink.text, "done");
    }

    #[test]
    fn a_non_streaming_refusal_is_rejected_before_any_sink_callback() {
        let mut sink = Collect::default();
        let body = json!({"choices":[{"message":{
            "content":"partial", "refusal":"cannot help",
            "tool_calls":[{"id":"call_1","function":{"name":"shell","arguments":"{}"}}]
        },"finish_reason":"stop"}]});
        let error = ChatState::from_json(&body, &mut sink).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Refusal);
        assert!(!error.is_retryable());
        assert!(sink.text.is_empty());
        assert_eq!(sink.announced, 0);
    }

    #[test]
    fn malformed_choice_structures_are_not_retried() {
        let mut sink = Collect::default();
        for body in [
            json!({}),
            json!([]),
            json!({"choices": null}),
            json!({"choices": {}}),
            json!({"choices": []}),
            json!({"choices": [null]}),
            json!({"choices": ["not an object"]}),
            json!({"choices": [{"message": {"content": "partial"}, "finish_reason": 7}]}),
            json!({"choices": [{"finish_reason": "stop"}]}),
            json!({"choices": [{}]}),
        ] {
            let error = ChatState::from_json(&body, &mut sink).unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::MalformedResponse, "{body}");
            assert!(!error.is_retryable(), "{body}");
            assert!(sink.text.is_empty(), "{body}");
        }
    }
}
