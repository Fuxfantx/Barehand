//! OpenAI Responses streaming and non-streaming responses.

use std::collections::BTreeMap;

use barehand_http::SseEvent;
use serde_json::Value;

use crate::usage;
use crate::{Completion, FinishReason, ProviderError, ProviderErrorKind, StreamSink, ToolCall, Usage};

#[derive(Debug, Default)]
struct PartialCall {
    // Response item identity is not the call_id used in subsequent tool results.
    /// Explicit `output_index`, or the arrival position for an item that had no index.
    position: u64,
    item_id: Option<std::sync::Arc<str>>,
    id: String,
    name: String,
    arguments: String,
    announced: bool,
    confirmed: bool,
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
    tool_indices: BTreeMap<std::sync::Arc<str>, CallKey>,
    /// Message item id to its output index, learned only from events that carry both.
    message_indices: BTreeMap<String, u64>,
    usage: Usage,
    final_response: Option<Value>,
    // Sparse output_index values are server-controlled. Never resize a Vec to fit one.
    replay: Option<BTreeMap<u64, Value>>,
    terminal: Option<String>,
}

impl ResponsesState {
    pub(crate) fn for_request(persistent: bool) -> Self {
        Self {
            replay: persistent.then(BTreeMap::new),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_done(&self) -> bool {
        self.terminal.is_some()
    }

    /// Handle one event.
    pub(crate) fn handle(&mut self, event: &SseEvent, sink: &mut dyn StreamSink) -> Result<(), ProviderError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(());
        }
        if data == "[DONE]" {
            // Some gateways leave the connection open after this marker. It cannot
            // substitute for a Responses terminal object or authorize partial tools.
            return Err(Self::truncated());
        }
        let event = event.event.as_deref();
        let value = crate::event_json(crate::ApiStyle::Responses, event, data)?;
        self.handle_value(value, event, sink)
    }

    pub(super) fn handle_value(
        &mut self,
        mut value: Value,
        event: Option<&str>,
        sink: &mut dyn StreamSink,
    ) -> Result<(), ProviderError> {
        let kind = value.get("type").and_then(Value::as_str).or(event).unwrap_or("");
        match kind {
            "response.output_text.delta" => {
                let part = self.text_part(&value);
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.part_mut(part).push_str(delta);
                    sink.on_text(delta);
                }
            }
            "response.output_text.done" | "response.content_part.done" => {
                let content = value.get("part").unwrap_or(&value);
                if kind == "response.content_part.done" {
                    match content.get("type").and_then(Value::as_str) {
                        Some("output_text" | "text") => {}
                        Some("refusal") => {
                            if let Some(text) = content.get("refusal").and_then(Value::as_str) {
                                self.append_refusal_done(text, sink);
                            }
                            return Ok(());
                        }
                        _ => return Ok(()),
                    }
                }
                let part = self.text_part(&value);
                if let Some(text) = content.get("text").and_then(Value::as_str) {
                    let displayed = self.part_mut(part);
                    if let Some(suffix) = text.strip_prefix(displayed.as_str())
                        && !suffix.is_empty()
                    {
                        displayed.push_str(suffix);
                        sink.on_text(suffix);
                    }
                }
            }
            "response.refusal.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    self.refusal.push_str(delta);
                    sink.on_partial_output();
                }
            }
            "response.refusal.done" => {
                if let Some(text) = value.get("refusal").and_then(Value::as_str) {
                    self.append_refusal_done(text, sink);
                }
            }
            "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_summary_part.done" => {
                self.summary.push(&value, kind.ends_with(".done"), sink);
            }
            "response.reasoning_text.delta" | "response.reasoning.delta" | "response.reasoning_text.done" => {
                let delta = if kind.ends_with(".done") {
                    value
                        .get("text")
                        .and_then(Value::as_str)
                        .and_then(|text| text.strip_prefix(&self.reasoning))
                } else {
                    value.get("delta").and_then(Value::as_str)
                };
                if let Some(delta) = delta
                    && !delta.is_empty()
                {
                    self.reasoning.push_str(delta);
                    sink.on_reasoning(delta);
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("message") if kind == "response.output_item.done" => {
                            self.absorb_message_item(&value, item, sink);
                        }
                        Some("reasoning") if kind == "response.output_item.done" => {
                            let index = value.get("output_index").and_then(Value::as_u64).unwrap_or(0);
                            if let Some(parts) = item.get("summary").and_then(Value::as_array) {
                                for (i, part) in parts.iter().enumerate() {
                                    self.summary.push_part((index, i as u64), part, true, sink);
                                }
                            }
                        }
                        Some("message") => self.remember_message_item(&value, item),
                        Some("function_call") => {
                            if kind == "response.output_item.done" {
                                check_call_status(item)?;
                            }
                            let call = self.call_for_event(&value, item.get("id").and_then(Value::as_str))?;
                            apply_call_item(call, item)?;
                            call.confirmed |= kind == "response.output_item.done";
                            announce(call, sink);
                            if !call.announced {
                                sink.on_partial_output();
                            }
                        }
                        Some("clock_call" | "clock_call_output") => sink.on_partial_output(),
                        _ => {}
                    }
                    // Function items are assembled from their argument fragments below.
                    if kind == "response.output_item.done"
                        && item["type"] != "function_call"
                        && let Some(replay) = &mut self.replay
                    {
                        let index = value["output_index"].as_u64().unwrap_or(replay.len() as u64);
                        replay.insert(index, value["item"].take());
                    }
                }
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let item_id = value.get("item_id").and_then(Value::as_str).filter(|id| !id.is_empty());
                let done = kind.ends_with(".done");
                if (item_id.is_some() || value.get("output_index").is_some_and(Value::is_u64))
                    && let Some(text) = value
                        .get(if done { "arguments" } else { "delta" })
                        .and_then(Value::as_str)
                {
                    let call = self.call_for_event(&value, item_id)?;
                    // An empty `arguments` string on `.done` is a placeholder from some
                    // gateways; never erase JSON already streamed through deltas.
                    if done && !text.is_empty() {
                        call.arguments.clear();
                    }
                    call.confirmed |= done;
                    call.arguments.push_str(text);
                    if !text.is_empty() {
                        sink.on_partial_output();
                    }
                }
            }
            "response.created" | "response.in_progress" => {
                if let Some(usage) = value.get("response").and_then(|r| r.get("usage")) {
                    let previous = self.usage.output_tokens;
                    usage::apply_chat(&mut self.usage, usage);
                    if self.usage.output_tokens > previous {
                        sink.on_output_tokens(self.usage.output_tokens);
                    }
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                self.terminal = Some(kind.to_owned());
                self.final_response = value.get_mut("response").map(Value::take);
            }
            "response.failed" => {
                return Err(crate::stream_error(crate::ApiStyle::Responses, Some(kind), &value));
            }
            _ => {}
        }
        Ok(())
    }

    fn part_mut(&mut self, part: (u64, u64)) -> &mut String {
        if part == self.single {
            &mut self.single_text
        } else {
            self.text.entry(part).or_default()
        }
    }

    /// Assemble the streamed text parts in index order; the single-part text slots into its
    /// own place.
    fn take_streamed_text(&mut self) -> String {
        let mut parts = std::mem::take(&mut self.text);
        if parts.is_empty() {
            return std::mem::take(&mut self.single_text);
        }
        if !self.single_text.is_empty() {
            parts.insert(self.single, std::mem::take(&mut self.single_text));
        }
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
            self.append_refusal_done(&refusal, sink);
        }
    }

    fn remember_message_item(&mut self, event: &Value, item: &Value) {
        let item_id = item.get("id").and_then(Value::as_str).filter(|id| !id.is_empty());
        self.remember_message_index(item_id, event.get("output_index").and_then(Value::as_u64));
    }

    fn text_part(&mut self, event: &Value) -> (u64, u64) {
        let item_id = event.get("item_id").and_then(Value::as_str).filter(|id| !id.is_empty());
        let explicit = event.get("output_index").and_then(Value::as_u64);
        self.remember_message_index(item_id, explicit);
        let output = explicit
            .or_else(|| self.message_indices.get(item_id?).copied())
            .unwrap_or(0);
        (output, event.get("content_index").and_then(Value::as_u64).unwrap_or(0))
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

    fn append_refusal_done(&mut self, text: &str, sink: &mut dyn StreamSink) {
        if let Some(suffix) = text.strip_prefix(&self.refusal)
            && !suffix.is_empty()
        {
            self.refusal.push_str(suffix);
            sink.on_partial_output();
        }
    }

    /// A gateway can supply the index later than the item id. Promote the
    /// existing call rather than announcing or running it a second time.
    fn call_for_event(&mut self, event: &Value, item_id: Option<&str>) -> Result<&mut PartialCall, ProviderError> {
        let item_id = item_id.filter(|id| !id.is_empty());
        let known = item_id.and_then(|id| self.tool_indices.get(id)).copied();
        let explicit = event.get("output_index").and_then(Value::as_u64).map(CallKey::Indexed);
        let next = self.tools.len() as u64;
        let key = explicit.or(known).unwrap_or(CallKey::Unindexed(next));
        if let (Some(old), Some(CallKey::Indexed(index))) = (known, explicit)
            && old != key
        {
            if matches!(old, CallKey::Indexed(_)) || self.tools.contains_key(&key) {
                return Err(conflicting_call());
            }
            let mut call = self.tools.remove(&old).ok_or_else(conflicting_call)?;
            call.position = index;
            self.tools.insert(key, call);
        }
        let call = self.tools.entry(key).or_insert_with(|| PartialCall {
            position: match key {
                CallKey::Indexed(index) => index,
                CallKey::Unindexed(_) => next,
            },
            ..PartialCall::default()
        });
        if let Some(id) = item_id
            && known != Some(key)
        {
            if call.item_id.as_deref().is_some_and(|previous| previous != id) {
                return Err(conflicting_call());
            }
            let id = call.item_id.get_or_insert_with(|| id.into());
            self.tool_indices.insert(id.clone(), key);
        }
        Ok(call)
    }

    /// Only item.done, arguments.done or the terminal item itself confirms a call.
    /// A sparse terminal may omit the first two, but an added item alone is not enough.
    fn resolve_calls(&mut self, terminal: &mut [Value], incomplete: bool) -> Result<Vec<(u64, Value)>, ProviderError> {
        if self.tools.is_empty() {
            return Ok(Vec::new());
        }
        for (index, item) in terminal.iter_mut().enumerate() {
            if item["type"] != "function_call" {
                continue;
            }
            let id = nonempty(&item["id"]);
            let call_id = nonempty(&item["call_id"]);
            let key = id
                .and_then(|id| self.tool_indices.get(id).copied())
                .or_else(|| call_id.and_then(|id| self.tools.iter().find_map(|(&k, c)| (c.id == id).then_some(k))))
                .or_else(|| {
                    let key = CallKey::Indexed(index as u64);
                    let call = self.tools.get(&key)?;
                    (call.item_id.is_none() && call.id.is_empty() || id.is_none() && call_id.is_none()).then_some(key)
                });
            let Some(mut call) = key.and_then(|key| self.tools.remove(&key)) else {
                continue;
            };
            if let (Some(a), Some(b)) = (call.item_id.as_deref(), id)
                && a != b
            {
                return Err(conflicting_call());
            }
            if !incomplete {
                check_call_status(item)?;
            }
            apply_call_item(&mut call, item)?;
            *item = call.into_item();
        }
        let mut missing = Vec::with_capacity(self.tools.len());
        for call in std::mem::take(&mut self.tools).into_values() {
            if !incomplete && !call.confirmed {
                return Err(unfinished_call());
            }
            missing.push((call.position, call.into_item()));
        }
        Ok(missing)
    }

    fn truncated() -> ProviderError {
        ProviderError::new(
            ProviderErrorKind::Truncated,
            "the provider closed the Responses stream before response.completed",
        )
        .retryable()
    }

    /// Finalize; without a terminal event this is a retryable truncation.
    pub(crate) fn finish(mut self) -> Result<Completion, ProviderError> {
        let terminal = self.terminal.take().ok_or_else(Self::truncated)?;
        if let Some(mut response) = self.final_response.take().filter(Value::is_object) {
            // A terminal array can be a subset, with new positions. Resolve by identity,
            // then parse the very same ordered items that will be replayed.
            let persistent = self.replay.is_some();
            if !self.tools.is_empty() || self.replay.as_ref().is_some_and(|done| !done.is_empty()) {
                let mut terminal_items = crate::persistent::output(&mut response);
                let incomplete = terminal == "response.incomplete" || response["status"] == "incomplete";
                let missing = self.resolve_calls(&mut terminal_items, incomplete)?;
                response["output"] = Value::Array(crate::persistent::merge(
                    self.replay.take().unwrap_or_default(),
                    missing,
                    terminal_items,
                ));
            }
            let parsed = parse_response_object(&response, self.usage, true)?;
            let replay = if persistent {
                crate::persistent::output(&mut response)
            } else {
                Vec::new()
            };
            // Streaming gateways commonly send the text/tool deltas and item.done events, then
            // a terminal response with an empty `output` list or an empty message. Only final
            // text/tools that actually carry content may replace what was streamed; a final
            // refusal still overrides both below.
            let text = if parsed.text.is_empty() {
                self.take_streamed_text()
            } else {
                parsed.text
            };
            let tools = parsed.tools;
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
            let summary = if parsed.summary.text.is_empty() {
                self.summary
            } else {
                parsed.summary
            };
            return Ok(Completion {
                replay,
                text,
                reasoning: self.reasoning,
                reasoning_summary: summary.text,
                summary_phases: summary.phases,
                tool_calls: tools,
                usage: parsed.usage,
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
        let parsed = parse_response_object(value, Usage::default(), false)?;
        if !parsed.refusal.trim().is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Refusal,
                format!("the provider refused: {}", parsed.refusal.trim()),
            ));
        }
        if !parsed.has_output
            && !parsed
                .incomplete_reason
                .as_deref()
                .is_some_and(crate::context_exhausted)
        {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the Responses body has no output",
            ));
        }
        if !parsed.text.is_empty() {
            sink.on_text(&parsed.text);
        }
        if !parsed.summary.text.is_empty() {
            sink.on_reasoning_summary(&parsed.summary.text, parsed.summary.phases);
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
            replay: Vec::new(),
            text: parsed.text,
            reasoning: String::new(),
            reasoning_summary: parsed.summary.text,
            summary_phases: parsed.summary.phases,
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
    phases: usize,
    part: Option<(u64, u64)>,
    start: usize,
}

impl Summary {
    fn begin_part(&mut self) {
        if self.phases > 0 {
            self.text.push_str("\n\n");
        }
        self.phases += 1;
        self.start = self.text.len();
    }

    fn push(&mut self, value: &Value, done: bool, sink: &mut dyn StreamSink) {
        let part = (
            value.get("output_index").and_then(Value::as_u64).unwrap_or(0),
            value.get("summary_index").and_then(Value::as_u64).unwrap_or(0),
        );
        self.push_part(part, value.get("part").unwrap_or(value), done, sink);
    }

    fn push_part(&mut self, part: (u64, u64), value: &Value, done: bool, sink: &mut dyn StreamSink) {
        // item.done includes earlier, already displayed parts of the same output.
        if done && self.part.is_some_and(|current| part < current) {
            return;
        }
        let Some(text) = value
            .get(if done { "text" } else { "delta" })
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        else {
            return;
        };
        let previous_len = self.text.len();
        if self.part != Some(part) {
            self.begin_part();
            self.part = Some(part);
        }
        let delta = if done {
            text.strip_prefix(&self.text[self.start..]).unwrap_or("")
        } else {
            text
        };
        if !delta.is_empty() {
            self.text.push_str(delta);
            sink.on_reasoning_summary(&self.text[previous_len..], self.phases);
        }
    }
}

fn conflicting_call() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::MalformedResponse,
        "conflicting Responses tool identities",
    )
}

fn unfinished_call() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::MalformedResponse,
        "the provider returned an unfinished tool call; no tools were run",
    )
}

fn check_call_status(item: &Value) -> Result<(), ProviderError> {
    if !item["status"].is_null() && item["status"] != "completed" {
        return Err(unfinished_call());
    }
    Ok(())
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn apply_call_item(call: &mut PartialCall, item: &Value) -> Result<(), ProviderError> {
    if let Some(id) = nonempty(&item["call_id"]) {
        if !call.id.is_empty() && id != call.id {
            return Err(conflicting_call());
        }
        if call.id.is_empty() {
            id.clone_into(&mut call.id);
        }
    }
    if let Some(name) = nonempty(&item["name"]) {
        let name = crate::convert::namespaced_name(item["namespace"].as_str(), name);
        if !call.name.is_empty() && call.name != name {
            return Err(conflicting_call());
        }
        call.name = name;
    }
    match &item["arguments"] {
        Value::String(text) if !text.trim().is_empty() => text.clone_into(&mut call.arguments),
        args @ Value::Object(_) => call.arguments = args.to_string(),
        Value::Null | Value::String(_) => (),
        _ => return Err(unfinished_call()),
    }
    Ok(())
}

impl PartialCall {
    fn into_item(self) -> Value {
        let mut item = Value::Object(serde_json::Map::new());
        item["type"] = Value::from("function_call");
        item["call_id"] = Value::String(if self.id.is_empty() {
            self.item_id.as_deref().unwrap_or_default().into()
        } else {
            self.id
        });
        item["name"] = Value::String(self.name);
        item["arguments"] = Value::String(self.arguments);
        item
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
        Some(reason) if crate::context_exhausted(reason) => FinishReason::ContextFull,
        Some("content_filter") => FinishReason::ContentFilter,
        Some("max_output_tokens") | None => FinishReason::Length,
        Some(other) => FinishReason::Other(other.to_owned()),
    }
}

struct ParsedResponse {
    text: String,
    summary: Summary,
    refusal: String,
    tools: Vec<ToolCall>,
    usage: Usage,
    status: Option<String>,
    incomplete_reason: Option<String>,
    has_output: bool,
}

fn parse_response_object(value: &Value, usage: Usage, terminal_event: bool) -> Result<ParsedResponse, ProviderError> {
    let object = value.as_object().ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            "the Responses body is not a response object",
        )
    })?;
    if object.get("error").is_some_and(|error| !error.is_null()) {
        return Err(crate::stream_error(crate::ApiStyle::Responses, None, value));
    }
    // A terminal SSE event may stand in for an omitted status, never contradict
    // an explicit failure or cancellation and thereby release unfinished tools.
    let status = match object.get("status") {
        None | Some(Value::Null) => None,
        Some(Value::String(status)) => Some(status.as_str()),
        Some(_) => {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedResponse,
                "the Responses status must be a string or null",
            ));
        }
    };
    match status {
        Some("completed" | "incomplete") => {}
        None if terminal_event => {}
        Some("failed" | "cancelled" | "canceled") => {
            return Err(ProviderError::new(
                ProviderErrorKind::Server,
                "the provider marked the response as failed or cancelled",
            ));
        }
        Some("in_progress" | "queued") | None => {
            return Err(ProviderError::new(
                ProviderErrorKind::Truncated,
                match status {
                    Some(status) => format!("the provider returned an unfinished Responses body (status: {status})"),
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
    let mut parsed = ParsedResponse {
        text: String::new(),
        summary: Summary::default(),
        refusal: String::new(),
        tools: Vec::new(),
        usage,
        status: status.map(str::to_owned),
        incomplete_reason: object
            .get("incomplete_details")
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        has_output: false,
    };
    if let Some(usage_value) = object.get("usage") {
        usage::apply_chat(&mut parsed.usage, usage_value);
    }
    let Some(output) = object.get("output").and_then(Value::as_array) else {
        return Ok(parsed);
    };
    parsed.has_output = true;
    let mut tools = Vec::new();
    for item in output {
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
                        if !text.trim().is_empty() {
                            parsed.summary.begin_part();
                            parsed.summary.text.push_str(text);
                        }
                    }
                }
            }
            "function_call" => {
                if status != Some("incomplete") {
                    check_call_status(item)?;
                }
                let id = nonempty(&item["call_id"]).or_else(|| nonempty(&item["id"]));
                let name = nonempty(&item["name"]);
                let arguments = match &item["arguments"] {
                    Value::String(text) => text.trim().to_owned(),
                    args @ Value::Object(_) => args.to_string(),
                    _ => String::new(),
                };
                if status != Some("incomplete") && (id.is_none() || name.is_none() || arguments.is_empty()) {
                    return Err(unfinished_call());
                }
                let id = id.unwrap_or_default().to_owned();
                let name = crate::convert::namespaced_name(item["namespace"].as_str(), name.unwrap_or_default());
                tools.push(ToolCall { id, name, arguments });
            }
            _ => {}
        }
    }
    parsed.tools = tools;
    Ok(parsed)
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
    fn a_late_index_promotes_one_tool_without_losing_arguments_or_reannouncing_it() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type":"response.output_item.added","item":{"type":"function_call","id":"f","call_id":"c","name":"lookup"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"f","delta":"{\"q\":"}),
            json!({"type":"response.function_call_arguments.delta","output_index":4,"item_id":"f","delta":"1}"}),
            json!({"type":"response.output_item.done","output_index":4,"item":{"type":"function_call","id":"f","name":"lookup"}}),
            json!({"type":"response.completed","response":{"output":[]}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].id, "c");
        assert_eq!(done.tool_calls[0].arguments, r#"{"q":1}"#);
        assert_eq!(sink.announced.len(), 1);
    }

    #[test]
    fn conflicting_item_ids_never_mix_tool_arguments() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        let delta = |id| {
            event(json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":id,"delta":"1"}))
        };
        state.handle(&delta("a"), &mut sink).unwrap();
        let error = state.handle(&delta("b"), &mut sink).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
        assert!(!error.is_retryable());
    }

    #[test]
    fn complete_envelope_never_authorizes_explicitly_unfinished_calls() {
        for status in ["incomplete", "cancelled", "in_progress"] {
            let item = json!({"type":"function_call","name":"sleep","call_id":"wait","arguments":"{}","status":status});
            let body = json!({"status":"completed","output":[item]});
            let mut sink = Collect::default();
            let bad = ResponsesState::from_json(&body, &mut sink).unwrap_err();
            assert_eq!(bad.kind, ProviderErrorKind::MalformedResponse);
            assert!(!bad.retryable);
            for val in [
                json!({"type":"response.completed","response":body}),
                json!({"type":"response.output_item.done","item":item}),
            ] {
                let mut state = ResponsesState::new();
                let bad = state
                    .handle(&event(val), &mut sink)
                    .and_then(|()| state.finish())
                    .unwrap_err();
                assert_eq!(bad.kind, ProviderErrorKind::MalformedResponse);
                assert!(!bad.retryable);
            }
            assert!(sink.announced.is_empty());
        }
    }

    #[test]
    fn terminal_marker_cannot_release_tools_from_an_unfinished_response() {
        for status in ["cancelled", "canceled", "queued", "in_progress", "failed", "unknown"] {
            let mut state = ResponsesState::new();
            let mut sink = Collect::default();
            let response = json!({"status":status,"output":[{"type":"function_call","call_id":"c","name":"lookup","arguments":"{}"}]});
            let expected = ResponsesState::from_json(&response, &mut sink).unwrap_err();
            state
                .handle(&event(json!({"type":"response.done","response":response})), &mut sink)
                .unwrap();
            let actual = state.finish().unwrap_err();
            assert_eq!(actual.kind, expected.kind, "{status}");
            assert_eq!(actual.retryable, expected.retryable);
            assert!(sink.announced.is_empty());
        }
    }

    #[test]
    fn terminal_null_status_and_zero_usage_do_not_erase_a_completed_stream() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type":"response.created","response":{"usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":900}}}}),
            json!({"type":"response.output_text.delta","output_index":0,"delta":"hello"}),
            json!({"type":"response.completed","response":{"status":null,"usage":{"input_tokens":0,"output_tokens":0},"output":[]}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(done.text, "hello");
        assert_eq!(done.finish, FinishReason::Stop);
        assert_eq!((done.usage.input_tokens, done.usage.cached_tokens), (1000, 900));
        let error = ResponsesState::from_json(&json!({"status":false,"output":[]}), &mut sink).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
        assert!(!error.is_retryable());
    }

    #[test]
    fn indexless_text_events_use_known_item_identity_and_usage_updates_are_sparse() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type":"response.created","response":{"usage":{"input_tokens":90,"input_tokens_details":{"cached_tokens":45}}}}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"type":"message","id":"m"}}),
            json!({"type":"response.output_text.delta","item_id":"m","delta":"hel"}),
            json!({"type":"response.output_text.done","output_index":2,"item_id":"m","text":"hello"}),
            json!({"type":"response.output_text.done","item_id":"m","text":"hello!"}),
            json!({"type":"response.completed","response":{"usage":{"output_tokens":4,"output_tokens_details":{"reasoning_tokens":2}}}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(sink.text, "hello!");
        assert_eq!(done.text, sink.text);
        assert_eq!(
            done.usage,
            Usage {
                input_tokens: 90,
                cached_tokens: 45,
                output_tokens: 4,
                reasoning_tokens: 2,
                ..Usage::default()
            }
        );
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
    fn an_empty_arguments_done_event_keeps_streamed_tool_json() {
        let mut state = ResponsesState::new();
        let mut sink = Collect::default();
        for value in [
            json!({"type":"response.output_item.added", "output_index":0,
                "item":{"type":"function_call", "id":"fc_1", "call_id":"c1", "name":"shell"}}),
            json!({"type":"response.function_call_arguments.delta", "item_id":"fc_1",
                "output_index":0, "delta":"{\"command\":\"pwd\"}"}),
            json!({"type":"response.function_call_arguments.done", "item_id":"fc_1",
                "output_index":0, "arguments":""}),
            json!({"type":"response.completed", "response":{"status":"completed", "output":[]}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let done = state.finish().unwrap();
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].arguments, "{\"command\":\"pwd\"}");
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
        phases: usize,
    }
    impl StreamSink for Summaries {
        fn on_text(&mut self, _: &str) {}
        fn on_reasoning(&mut self, text: &str) {
            self.raw.push_str(text);
        }
        fn on_reasoning_summary(&mut self, text: &str, phases: usize) {
            self.text.push_str(text);
            self.phases = phases;
        }
    }

    #[test]
    fn summary_parts_are_paragraphs_and_done_events_do_not_replay_deltas() {
        let mut state = ResponsesState::new();
        let mut sink = Summaries::default();
        for value in [
            json!({"type":"response.reasoning_text.delta", "delta":"raw fixture"}),
            json!({"type":"response.reasoning_text.done", "text":"raw fixture"}),
            json!({"type":"response.reasoning_summary_text.delta", "output_index":0, "summary_index":0, "delta":"**First**"}),
            json!({"type":"response.reasoning_summary_text.done", "output_index":0, "summary_index":0, "text":"**First**"}),
            json!({"type":"response.reasoning_summary_text.delta", "output_index":0, "summary_index":1, "delta":"Check `"}),
            json!({"type":"response.reasoning_summary_text.done", "output_index":0, "summary_index":1, "text":"Check `code`."}),
            json!({"type":"response.output_item.done", "output_index":0, "item":{"type":"reasoning","summary":[{"text":"**First**"},{"text":"Check `code`."}]}}),
            json!({"type":"response.reasoning_summary_part.done", "output_index":1, "summary_index":0, "part":{"text":"Next"}}),
            json!({"type":"response.output_item.done", "output_index":1, "item":{"type":"reasoning","summary":[{"text":"Next item"}]}}),
            json!({"type":"response.completed", "response":{"status":"completed"}}),
        ] {
            state.handle(&event(value), &mut sink).unwrap();
        }
        let completion = state.finish().unwrap();
        assert_eq!(sink.text, "**First**\n\nCheck `code`.\n\nNext item");
        assert_eq!(completion.reasoning_summary, sink.text);
        assert_eq!((completion.summary_phases, sink.phases), (3, 3));
        assert_eq!(completion.reasoning, "raw fixture");
        assert_eq!(completion.reasoning, sink.raw);
    }

    #[test]
    fn completed_and_non_streaming_objects_preserve_summary_only_responses() {
        let response = json!({"status":"completed", "output":[
            {"type":"reasoning", "summary":[{"type":"summary_text", "text":"**First**\n\nDetails"},
                {"type":"summary_text", "text":"Second"}]},
            {"type":"message", "content":[{"type":"output_text", "text":"Answer"}]}
        ]});
        let mut sink = Summaries::default();
        let completion = ResponsesState::from_json(&response, &mut sink).unwrap();
        assert_eq!(completion.reasoning_summary, "**First**\n\nDetails\n\nSecond");
        assert_eq!((completion.summary_phases, sink.phases), (2, 2));
        assert_eq!(sink.text, completion.reasoning_summary);
        assert!(completion.reasoning.is_empty());
        let mut state = ResponsesState::new();
        state
            .handle(
                &event(json!({"type":"response.completed", "response":response})),
                &mut sink,
            )
            .unwrap();
        let completed = state.finish().unwrap();
        assert_eq!(completed.reasoning_summary, completion.reasoning_summary);
        assert_eq!(completed.summary_phases, 2);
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
            json!({"type": "response.output_item.added", "output_index": 1, "item": tool}),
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
    fn a_sparse_terminal_keeps_the_same_completed_batch_for_execution_and_replay() {
        let clock =
            json!({"id":"dt", "type":"reasoning_deadline", "reason":"activated", "deadline":"2026-01-01T00:00:00Z"});
        let first = json!({"type":"function_call", "id":"fa", "call_id":"a", "name":"sleep", "status":"completed", "arguments":"{\"duration_ms\":2}"});
        let second = json!({"type":"function_call", "id":"fb", "call_id":"b", "name":"lookup", "status":"completed", "arguments":"{}"});
        let message = |id, phase, text| json!({"id":id, "type":"message", "role":"assistant", "phase":phase, "content":[{"type":"output_text","text":text}]});
        let intro = message("m1", "commentary", "Starting. ");
        let progress = message("m2", "commentary", "Working.");
        for output in [
            json!([second]),
            json!([intro, first, progress]),
            json!([progress, second]),
            json!([]),
        ] {
            let mut state = ResponsesState::for_request(true);
            let mut sink = Collect::default();
            for (i, item) in [&clock, &intro, &first, &progress, &second].into_iter().enumerate() {
                state
                    .handle(
                        &event(json!({"type":"response.output_item.done","output_index":i,"item":item})),
                        &mut sink,
                    )
                    .unwrap();
            }
            state
                .handle(
                    &event(json!({"type":"response.completed","response":{"status":"completed", "output":output}})),
                    &mut sink,
                )
                .unwrap();
            let mut done = state.finish().unwrap();
            crate::persistent::finish(&mut done, "local");
            assert_eq!(done.finish, FinishReason::ToolCalls);
            assert_eq!(
                done.tool_calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
                ["a", "b"]
            );
            assert_eq!(done.tool_calls[0].arguments, r#"{"duration_ms":2}"#);
            assert_eq!(done.text, "Starting. Working.");
            assert_eq!(done.replay.len(), 5);
            assert_eq!(done.replay[0]["id"], "dt");
            assert_eq!(done.replay[1]["phase"], "commentary");
            assert_eq!(done.replay[2]["call_id"], "a");
            assert_eq!(done.replay[3]["phase"], "commentary");
            assert_eq!(done.replay[4]["call_id"], "b");
        }
    }

    #[test]
    fn a_partial_terminal_does_not_replace_streamed_arguments_with_empty_placeholders() {
        for persistent in [false, true] {
            let mut state = ResponsesState::for_request(persistent);
            let mut sink = Collect::default();
            let call = |id| json!({"type":"function_call", "id":id,"call_id":id,"name":"read","arguments":""});
            for id in ["a", "b"] {
                for value in [
                    json!({"type":"response.output_item.added","item":call(id)}),
                    json!({"type":"response.function_call_arguments.delta","item_id":id,"delta":"{\"x\":1}"}),
                    json!({"type":"response.output_item.done","item":call(id)}),
                ] {
                    state.handle(&event(value), &mut sink).unwrap();
                }
            }
            state
                .handle(
                    &event(json!({"type":"response.completed","response":{"output":[call("b")]}})),
                    &mut sink,
                )
                .unwrap();
            let mut result = state.finish().unwrap();
            assert_eq!(result.tool_calls.len(), 2);
            assert_eq!(result.tool_calls[0].id, "a");
            assert_eq!(result.tool_calls[1].id, "b");
            assert!(result.tool_calls.iter().all(|c| c.arguments == r#"{"x":1}"#));
            if persistent {
                crate::persistent::finish(&mut result, "s");
                assert_eq!(result.replay.len(), 2);
            } else {
                assert!(result.replay.is_empty());
            }
        }
    }

    #[test]
    fn empty_or_unconfirmed_argument_streams_never_release_tools() {
        for args in [Value::Null, json!(""), json!("   ")] {
            let call = json!({"type":"function_call","id":"a","call_id":"c","name":"lookup","arguments":args});
            let mut sink = Collect::default();
            let body = json!({"status":"completed","output":[call]});
            assert!(ResponsesState::from_json(&body, &mut sink).is_err());
            for done in [true, false] {
                let mut state = ResponsesState::for_request(true);
                state
                    .handle(
                        &event(json!({"type":"response.output_item.added","item":call})),
                        &mut sink,
                    )
                    .unwrap();
                let next = if done {
                    json!({"type":"response.output_item.done","item":call})
                } else {
                    json!({"type":"response.function_call_arguments.delta","item_id":"a","delta":"{}"})
                };
                state.handle(&event(next), &mut sink).unwrap();
                state
                    .handle(
                        &event(json!({"type":"response.completed","response":{"output":[]}})),
                        &mut sink,
                    )
                    .unwrap();
                assert_eq!(state.finish().unwrap_err().kind, ProviderErrorKind::MalformedResponse);
            }
        }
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
