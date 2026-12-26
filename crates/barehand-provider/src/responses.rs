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
    /// Message item id to its output index, learned only from events that carry both.
    message_indices: BTreeMap<String, u64>,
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
                self.remember_message_event(&value);
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.append_text(&value, delta);
                    sink.on_text(delta);
                }
            }
            "response.output_text.done" => {
                self.remember_message_event(&value);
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
                if let Some(item) = value.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("message") => self.remember_message_item(&value, item),
                        Some("function_call") => {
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
                        _ => {}
                    }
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
                if let Some(item) = value.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("message") => self.absorb_message_item(&value, item, sink),
                        Some("function_call") => {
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
                        _ => {}
                    }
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

    /// Assemble the streamed text parts in index order; the single-part text slots into its
    /// own place.
    fn take_streamed_text(&mut self) -> String {
        let mut parts = std::mem::take(&mut self.text);
        parts.insert(self.single, std::mem::take(&mut self.single_text));
        parts
            .into_values()
            .reduce(|mut text, part| {
                text.push_str(&part);
                text
            })
            .unwrap_or_default()
    }

    /// A completed message item carries the full text of every content part, including a suffix
    /// a gateway did not stream as deltas. Compare the whole item with the whole displayed output
    /// for its index: some gateways stream several parts without `content_index`, and per-part
    /// comparison would then append the later parts twice.
    fn absorb_message_item(&mut self, event: &Value, item: &Value, sink: &mut dyn StreamSink) {
        let mut text = String::new();
        let mut refusal = String::new();
        if let Some(content) = item.get("content") {
            match content {
                Value::Array(parts) => {
                    for part in parts {
                        match part.get("type").and_then(Value::as_str) {
                            Some("output_text" | "text") => {
                                if let Some(part_text) = part.get("text").and_then(Value::as_str) {
                                    text.push_str(part_text);
                                }
                            }
                            Some("refusal") => {
                                if let Some(part_text) = part.get("refusal").and_then(Value::as_str) {
                                    refusal.push_str(part_text);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Value::String(part_text) => text.push_str(part_text),
                _ => {}
            }
        }
        if let Some(part_text) = item.get("text").and_then(Value::as_str) {
            text.push_str(part_text);
        }
        if !text.is_empty()
            && let Some(output_index) = self.resolve_message_output_index(event, item, &text)
        {
            self.append_message_done_text(output_index, &text, sink);
        }
        if !refusal.is_empty() {
            self.append_refusal_done(&refusal);
        }
    }

    fn remember_message_item(&mut self, event: &Value, item: &Value) {
        let item_id = item.get("id").and_then(Value::as_str).filter(|id| !id.is_empty());
        self.remember_message_index(item_id, event.get("output_index").and_then(Value::as_u64));
    }

    fn remember_message_event(&mut self, event: &Value) {
        let item_id = event.get("item_id").and_then(Value::as_str).filter(|id| !id.is_empty());
        self.remember_message_index(item_id, event.get("output_index").and_then(Value::as_u64));
    }

    fn remember_message_index(&mut self, item_id: Option<&str>, index: Option<u64>) {
        if let (Some(index), Some(item_id)) = (index, item_id)
            && self.message_indices.get(item_id) != Some(&index)
        {
            self.message_indices.insert(item_id.to_owned(), index);
        }
    }

    /// Resolve a completed message's output index. A missing index is never turned into 0 when
    /// that could repeat text already shown for another output: prefer the item's identity, then
    /// only accept a unique displayed-prefix match. With nothing displayed yet, 0 is safe.
    fn resolve_message_output_index(&mut self, event: &Value, item: &Value, text: &str) -> Option<u64> {
        let explicit = event.get("output_index").and_then(Value::as_u64);
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| event.get("item_id").and_then(Value::as_str))
            .filter(|id| !id.is_empty());
        self.remember_message_index(item_id, explicit);
        if let Some(index) = explicit {
            return Some(index);
        }
        if let Some(item_id) = item_id
            && let Some(index) = self.message_indices.get(item_id)
        {
            return Some(*index);
        }
        // One pass groups the displayed parts by output index (the map is ordered by it).
        let mut parts: Vec<(u64, &str)> = Vec::new();
        if !self.single_text.is_empty() {
            parts.push((self.single.0, self.single_text.as_str()));
        }
        for ((index, _), part) in &self.text {
            if !part.is_empty() {
                parts.push((*index, part.as_str()));
            }
        }
        let mut i = 0;
        let mut groups = 0usize;
        let mut matches = 0usize;
        let mut matched = None;
        while i < parts.len() {
            let index = parts[i].0;
            let mut consumed = 0usize;
            let mut prefix = true;
            while i < parts.len() && parts[i].0 == index {
                let part = parts[i].1;
                if text[consumed..].strip_prefix(part).is_some() {
                    consumed += part.len();
                } else {
                    prefix = false;
                }
                i += 1;
            }
            groups += 1;
            if prefix {
                matches += 1;
                matched = Some(index);
            }
        }
        if groups == 0 {
            Some(0)
        } else if matches == 1 {
            matched
        } else {
            None
        }
    }

    fn append_message_done_text(&mut self, output_index: u64, text: &str, sink: &mut dyn StreamSink) {
        let suffix = self.streamed_text_suffix(output_index, text);
        if suffix.is_empty() {
            return;
        }
        if let Some(key) = self
            .text
            .range((output_index, 0)..=(output_index, u64::MAX))
            .next_back()
            .map(|(key, _)| *key)
        {
            self.text.entry(key).or_default().push_str(suffix);
        } else if output_index == self.single.0 {
            self.single_text.push_str(suffix);
        } else {
            self.text.entry((output_index, 0)).or_default().push_str(suffix);
        }
        sink.on_text(suffix);
    }

    /// The part of `text` beyond the displayed text for `output_index`, or "" when `text` does
    /// not extend that prefix. No aggregate string is materialized.
    fn streamed_text_suffix<'a>(&self, output_index: u64, text: &'a str) -> &'a str {
        let mut rest = text;
        if output_index == self.single.0 && !self.single_text.is_empty() {
            let Some(next) = rest.strip_prefix(self.single_text.as_str()) else {
                return "";
            };
            rest = next;
        }
        for part in self
            .text
            .range((output_index, 0)..=(output_index, u64::MAX))
            .map(|(_, part)| part)
        {
            if part.is_empty() {
                continue;
            }
            let Some(next) = rest.strip_prefix(part.as_str()) else {
                return "";
            };
            rest = next;
        }
        rest
    }

    fn append_refusal_done(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.refusal.is_empty() {
            self.refusal.push_str(text);
            return;
        }
        if let Some(suffix) = text.strip_prefix(&self.refusal)
            && !suffix.is_empty()
        {
            self.refusal.push_str(suffix);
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
    pub(crate) fn finish(mut self) -> Result<Completion, ProviderError> {
        let Some(terminal) = self.terminal.take() else {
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
            // Streaming gateways commonly send the text/tool deltas and item.done events, then
            // a terminal response with an empty `output` list or an empty message. Only final
            // text/tools that actually carry content may replace what was streamed; a final
            // refusal still overrides both below.
            let (text, tools) = if !parsed.text.is_empty() || !parsed.tools.is_empty() {
                let text = if !parsed.text.is_empty() {
                    parsed.text
                } else {
                    self.take_streamed_text()
                };
                let tools = if parsed.tools.is_empty() {
                    finish_tools(std::mem::take(&mut self.tools))
                } else {
                    parsed.tools
                };
                (text, tools)
            } else {
                (self.take_streamed_text(), finish_tools(std::mem::take(&mut self.tools)))
            };
            let mut usage = self.usage;
            if parsed.usage.input_tokens > 0 || parsed.usage.cached_tokens > 0 || parsed.usage.output_tokens > 0 {
                usage = parsed.usage;
            }
            let refusal = if !parsed.refusal.is_empty() {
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
                incomplete_finish(parsed.incomplete_reason.as_deref())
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
        match parsed.status.as_deref() {
            Some("completed" | "incomplete") => {}
            Some("cancelled" | "canceled") => {
                return Err(ProviderError::new(
                    ProviderErrorKind::Server,
                    "the provider cancelled the response",
                ));
            }
            Some("in_progress" | "queued") | None => {
                return Err(ProviderError::new(
                    ProviderErrorKind::Truncated,
                    match parsed.status.as_deref() {
                        Some(status) => {
                            format!("the provider returned an unfinished Responses body (status: {status})")
                        }
                        None => "the provider returned a Responses body without a completion status".to_owned(),
                    },
                )
                .retryable());
            }
            Some(other) => {
                return Err(ProviderError::new(
                    ProviderErrorKind::MalformedResponse,
                    format!(
                        "the provider returned an unknown Responses status: {}",
                        crate::error::sanitize(other, 40)
                    ),
                ));
            }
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
            incomplete_finish(parsed.incomplete_reason.as_deref())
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
    // A namespaced tool call (for example `namespace: "clock"`, `name: "curr_time"`) is stored
    // in the transcript under its dotted name (`clock.curr_time`). A model that already wrote
    // the dotted name is kept as is; the `namespace` field is joined only when it is present
    // and the name is bare.
    if let Some(name) = item.get("name").and_then(Value::as_str)
        && !name.is_empty()
    {
        call.name = crate::convert::namespaced_name(item.get("namespace").and_then(Value::as_str), name);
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

/// How a `response.incomplete` terminal is reported. `reasoning_deadline_exceeded` is the
/// persistent-mode deadline reached mid-turn; it is kept as `Other("reasoning_deadline_exceeded")`
/// so the runtime ends the turn instead of treating it as an empty reply, while the token limit
/// and safety filter keep their own meanings.
fn incomplete_finish(reason: Option<&str>) -> FinishReason {
    match reason {
        Some("content_filter") => FinishReason::ContentFilter,
        Some("max_output_tokens") | None => FinishReason::Length,
        Some(other) => FinishReason::Other(other.to_owned()),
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
                let name = crate::convert::namespaced_name(
                    item.get("namespace").and_then(Value::as_str),
                    item.get("name").and_then(Value::as_str).unwrap_or(""),
                );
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
    fn a_namespaced_clock_call_is_kept_under_its_dotted_name_in_every_shape() {
        // The official namespace shape: `namespace: "clock"`, `name: "curr_time"`.
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        state
            .handle(
                &event(json!({
                    "type":"response.output_item.done",
                    "output_index":0,
                    "item":{"type":"function_call","id":"fc_clock","call_id":"call_clock",
                        "namespace":"clock","name":"curr_time","arguments":"{}"}
                })),
                &mut sink,
            )
            .unwrap();
        state
            .handle(
                &event(json!({"type":"response.completed","response":{"status":"completed"}})),
                &mut sink,
            )
            .unwrap();
        let done = state.finish().unwrap();
        assert_eq!(done.tool_calls[0].name, "clock.curr_time");
        assert_eq!(done.tool_calls[0].id, "call_clock");
        assert_eq!(
            sink.announced,
            [("call_clock".to_owned(), "clock.curr_time".to_owned())]
        );

        // A flat dotted name from the model is kept as is.
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        state
            .handle(
                &event(json!({
                    "type":"response.completed",
                    "response":{"status":"completed","output":[
                        {"type":"function_call","call_id":"call_sleep","name":"clock.sleep",
                         "arguments":"{\"duration_ms\":5000}"}
                    ]}
                })),
                &mut sink,
            )
            .unwrap();
        let done = state.finish().unwrap();
        assert_eq!(done.tool_calls[0].name, "clock.sleep");
        assert_eq!(done.tool_calls[0].arguments, "{\"duration_ms\":5000}");
        // A call that only arrives inside the terminal `output` is announced by the completed
        // response path (non-streaming `from_json`), not by the streamed item events.
        assert!(sink.announced.is_empty());

        // A namespaced item inside the terminal response object is joined the same way.
        let mut sink = Collect::default();
        let completion = ResponsesState::from_json(
            &json!({"status":"completed","output":[
                {"type":"function_call","call_id":"c1","namespace":"clock","name":"sleep","arguments":"{}"}
            ]}),
            &mut sink,
        )
        .unwrap();
        assert_eq!(completion.tool_calls[0].name, "clock.sleep");
        assert_eq!(completion.finish, FinishReason::ToolCalls);

        // A non-clock tool is untouched even if the provider adds a namespace it does not use.
        let mut sink = Collect::default();
        let completion = ResponsesState::from_json(
            &json!({"status":"completed","output":[
                {"type":"function_call","call_id":"c2","name":"shell","arguments":"{}"}
            ]}),
            &mut sink,
        )
        .unwrap();
        assert_eq!(completion.tool_calls[0].name, "shell");
    }

    #[test]
    fn a_reasoning_deadline_incomplete_is_reported_as_its_own_finish_reason() {
        // The persistent-mode deadline is `incomplete_details.reason = reasoning_deadline_exceeded`
        // with an incomplete status; it must not look like a token-length stop.
        let mut sink = Collect::default();
        let completion = ResponsesState::from_json(
            &json!({"status":"incomplete",
                "incomplete_details":{"reason":"reasoning_deadline_exceeded"},
                "output":[]}),
            &mut sink,
        )
        .unwrap();
        assert_eq!(
            completion.finish,
            FinishReason::Other("reasoning_deadline_exceeded".into())
        );

        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        state
            .handle(
                &event(json!({"type":"response.incomplete",
                    "response":{"status":"incomplete",
                        "incomplete_details":{"reason":"reasoning_deadline_exceeded"},
                        "output":[]}})),
                &mut sink,
            )
            .unwrap();
        let done = state.finish().unwrap();
        assert_eq!(done.finish, FinishReason::Other("reasoning_deadline_exceeded".into()));

        // The existing token-limit and content-filter meanings are unchanged.
        for (reason, expected) in [
            ("max_output_tokens", FinishReason::Length),
            ("content_filter", FinishReason::ContentFilter),
        ] {
            let completion = ResponsesState::from_json(
                &json!({"status":"incomplete","incomplete_details":{"reason":reason},"output":[]}),
                &mut sink,
            )
            .unwrap();
            assert_eq!(completion.finish, expected, "{reason}");
        }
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

    #[test]
    fn an_empty_terminal_output_keeps_the_streamed_text_and_tools() {
        // The synthetic streaming shape: item.done carries complete items, then the terminal
        // response deliberately carries usage and an empty output list.
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        let message = |text: &str| {
            json!({
                "type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": text}]
            })
        };
        let tool = json!({
            "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "shell",
            "arguments": "{\"command\":\"pwd\"}"
        });
        for value in [
            json!({"type": "response.created", "response": {"id": "resp_1", "status": "in_progress", "output": []}}),
            json!({"type": "response.output_item.added", "output_index": 0, "item": message("Hello")}),
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "Hello"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": message("Hello")}),
            json!({"type": "response.output_item.added", "output_index": 1, "item": tool.clone()}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": tool}),
            json!({"type": "response.completed", "response": {"status": "completed", "output": [],
                "usage": {"input_tokens": 5, "output_tokens": 1}}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(sink.text, "Hello");
        assert_eq!(done.text, "Hello");
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].id, "call_1");
        assert_eq!(done.tool_calls[0].name, "shell");
        assert_eq!(done.tool_calls[0].arguments, "{\"command\":\"pwd\"}");
        assert_eq!(done.usage.input_tokens, 5);
        assert_eq!(done.usage.output_tokens, 1);
        assert_eq!(sink.announced, [("call_1".to_owned(), "shell".to_owned())]);
    }

    #[test]
    fn a_completed_message_item_supplies_text_missing_from_the_deltas() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "Hel"}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"type": "message", "content": [{"type": "output_text", "text": "Hello"}]}}),
            json!({"type": "response.completed", "response": {"status": "completed", "output": []}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(sink.text, "Hello");
        assert_eq!(done.text, "Hello");
    }

    #[test]
    fn an_item_done_without_output_index_uses_its_item_id_instead_of_index_zero() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        let message = |text: &str| {
            json!({"type": "message", "id": "msg_1",
                "content": [{"type": "output_text", "text": text}]})
        };
        for value in [
            json!({"type": "response.output_item.added", "output_index": 1, "item": message("Hello")}),
            json!({"type": "response.output_text.delta", "output_index": 1, "delta": "Hello"}),
            json!({"type": "response.output_item.done", "item": message("Hello")}),
            json!({"type": "response.completed", "response": {"status": "completed", "output": []}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(sink.text, "Hello");
        assert_eq!(done.text, "Hello");
    }

    #[test]
    fn an_item_id_seen_on_a_delta_resolves_an_ambiguous_missing_output_index() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_1", "delta": "A"}),
            json!({"type": "response.output_text.delta", "output_index": 2, "item_id": "msg_2", "delta": "AB"}),
            json!({"type": "response.output_item.done", "item": {"type": "message", "id": "msg_1",
                "content": [{"type": "output_text", "text": "AB"}]}}),
            json!({"type": "response.completed", "response": {"status": "completed", "output": []}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(sink.text, "AABB");
        assert_eq!(done.text, "ABAB");
    }

    #[test]
    fn a_missing_output_index_uses_a_unique_displayed_prefix() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type": "response.output_text.delta", "output_index": 1, "delta": "Hello"}),
            json!({"type": "response.output_item.done",
                "item": {"type": "message", "content": [{"type": "output_text", "text": "Hello!"}]}}),
            json!({"type": "response.completed", "response": {"status": "completed", "output": []}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(sink.text, "Hello!");
        assert_eq!(done.text, "Hello!");
    }

    #[test]
    fn a_missing_output_index_does_not_guess_between_two_matching_slots() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type": "response.output_text.delta", "output_index": 1, "delta": "A"}),
            json!({"type": "response.output_text.delta", "output_index": 2, "delta": "AB"}),
            json!({"type": "response.output_item.done",
                "item": {"type": "message", "content": [{"type": "output_text", "text": "ABC"}]}}),
            json!({"type": "response.completed", "response": {"status": "completed", "output": []}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(sink.text, "AAB", "do not append a guessed suffix to either slot");
        assert_eq!(done.text, "AAB");
    }

    #[test]
    fn an_empty_final_message_does_not_erase_streamed_text() {
        for content in [json!([]), json!([{"type": "output_text", "text": ""}])] {
            let mut state = ResponsesState::new();
            let mut sink = Collect::default();
            for value in [
                json!({"type": "response.output_text.delta", "delta": "streamed"}),
                json!({"type": "response.completed", "response": {"status": "completed",
                    "output": [{"type": "message", "content": content}]}}),
            ] {
                state.handle(&event(value), &mut sink).unwrap();
            }
            let done = state.finish().unwrap();
            assert_eq!(sink.text, "streamed");
            assert_eq!(done.text, "streamed");
        }
    }

    #[test]
    fn a_final_refusal_overrides_streamed_text_and_an_empty_message_keeps_streamed_refusal() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type": "response.output_text.delta", "delta": "shown"}),
            json!({"type": "response.completed", "response": {"status": "completed",
                "output": [{"type": "message", "content": [{"type": "refusal", "refusal": "no"}]}]}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        assert_eq!(state.finish().unwrap_err().kind, ProviderErrorKind::Refusal);
        assert_eq!(sink.text, "shown");

        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type": "response.refusal.delta", "delta": "no"}),
            json!({"type": "response.completed", "response": {"status": "completed",
                "output": [{"type": "message", "content": []}]}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        assert_eq!(state.finish().unwrap_err().kind, ProviderErrorKind::Refusal);
        assert!(sink.text.is_empty());
    }

    #[test]
    fn a_multi_part_message_item_does_not_repeat_deltas_without_content_index() {
        // Synthetic gateways stream each content part without `content_index`, so both parts
        // accumulate in part 0; the completed item must not make part 1 look unstreamed.
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "A"}),
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "B"}),
            json!({"type": "response.output_item.done", "output_index": 0,
            "item": {"type": "message", "content": [
                {"type": "output_text", "text": "A"},
                {"type": "output_text", "text": "B"}
            ]}}),
            json!({"type": "response.completed", "response": {"status": "completed", "output": []}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(sink.text, "AB");
        assert_eq!(done.text, "AB");
    }

    #[test]
    fn unfinished_json_bodies_are_rejected_before_they_reach_the_sink() {
        let mut sink = Collect::default();
        for status in [None, Some("in_progress"), Some("queued")] {
            let mut body = json!({
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "partial"}]}]
            });
            if let Some(status) = status {
                body["status"] = json!(status);
            }
            let error = ResponsesState::from_json(&body, &mut sink).unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::Truncated, "{status:?}");
            assert!(error.is_retryable(), "{status:?}");
            assert!(sink.text.is_empty(), "{status:?}");
        }
        // A finished body still succeeds and supplies its text.
        let complete = json!({
            "status": "completed",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "done"}]}]
        });
        assert_eq!(ResponsesState::from_json(&complete, &mut sink).unwrap().text, "done");
    }

    #[test]
    fn cancelled_and_unknown_provider_statuses_are_not_retried_like_unfinished_ones() {
        let mut sink = Collect::default();
        for status in ["cancelled", "canceled"] {
            let body = json!({"status": status,
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "partial"}]}]});
            let error = ResponsesState::from_json(&body, &mut sink).unwrap_err();
            assert_eq!(error.kind, ProviderErrorKind::Server, "{status}");
            assert!(!error.is_retryable(), "{status}");
            assert!(sink.text.is_empty(), "{status}");
        }
        let error = ResponsesState::from_json(&json!({"status": "mystery", "output": []}), &mut sink).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
        assert!(!error.is_retryable());
    }
}
