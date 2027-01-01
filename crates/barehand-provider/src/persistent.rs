//! Stateless Responses continuation. Only the service issues deadlines. A configuration update
//! belongs to one completed tool batch, not to the reusable transcript or the retry counter.
use std::collections::{BTreeMap, HashSet};

use barehand_core::{base64, digest, time, transcript};
use serde_json::{Map, Value, json};

use crate::{Completion, CompletionRequest, PreparedCompletion, effort_text};
use barehand_core::models::ApiStyle;

/// Longest cancellable client-side wait, in milliseconds.
pub const MAX_SLEEP_DURATION_MS: u64 = 43_200_000;
const SCOPE: &str = "_barehand_scope";

impl CompletionRequest {
    pub(super) fn persistent_scope(&self) -> Option<String> {
        if self.style != ApiStyle::Responses || !barehand_core::models::is_persistent_effort(effort_text(self)?) {
            return None;
        }
        // Session connections can be edited in place. Do not forward opaque output to a
        // different service, or persist the endpoint (which may have a private query string).
        let endpoint = self
            .url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or(&self.base_url);
        let route = format!(
            "{}\0{}\0{}",
            self.service_id,
            endpoint.trim().trim_end_matches('/'),
            self.model
        );
        Some(base64::encode_urlsafe(&digest::sha256(route.as_bytes())))
    }
}

impl PreparedCompletion {
    /// A tool may have crossed the deadline, or local time may trail the server. Reuse the
    /// completed results at most once, and only after a definite pre-output rejection.
    pub fn renew_after_rejection(&self, request: &mut CompletionRequest) -> bool {
        let Some(scope) = self.persistent.as_deref() else {
            return false;
        };
        if self.renewed || request.renew_deadline || continuation(&request.items, Some(scope)).is_none() {
            return false;
        }
        request.renew_deadline = true;
        true
    }
}

// A user message can also be a steer in the middle of a tool chain. The previous final answer,
// not elapsed wall time or a new model call, closes that chain.
fn continuation(items: &[Value], scope: Option<&str>) -> Option<u64> {
    for (index, item) in items.iter().enumerate().rev() {
        match item["type"].as_str() {
            Some("message") if item["role"] == "assistant" && item["phase"] == "final_answer" => return None,
            Some("reasoning_deadline") => {
                if scope.is_some_and(|key| item[SCOPE] != key) {
                    return None;
                }
                let deadline = time::parse_rfc3339(item["deadline"].as_str()?)?;
                let tail = &items[index + 1..];
                return complete_tools(tail, tail).then_some(deadline);
            }
            _ => {}
        }
    }
    None
}

/// The results can arrive out of order. A missing, repeated or foreign id must never
/// qualify as a completed batch, even if the two counts happen to agree.
pub(super) fn complete_tools(output: &[Value], input: &[Value]) -> bool {
    let mut calls = output
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(call_id);
    let mut results = input
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(call_id);
    let Some(Some(first)) = calls.next() else { return false };
    let Some(second) = calls.next() else {
        return results.next() == Some(Some(first)) && results.next().is_none();
    };
    let mut pending = HashSet::from([first]);
    std::iter::once(second)
        .chain(calls)
        .all(|id| id.is_some_and(|id| pending.insert(id)))
        && results.all(|id| id.is_some_and(|id| pending.remove(id)))
        && pending.is_empty()
}

fn call_id(item: &Value) -> Option<&str> {
    item["call_id"].as_str().filter(|id| !id.is_empty())
}

fn reasoning() -> Value {
    json!({"experimental":{"persistent":{"deadline":"24h"}}})
}

pub(super) fn configure(
    request: &CompletionRequest,
    body: &mut Map<String, Value>,
    input: &mut Vec<Value>,
    tools: &mut Vec<Value>,
) {
    body.insert("reasoning".into(), reasoning());
    tools.push(json!({"type":"clock"}));
    tools.push(json!({
        "type":"function", "name":"sleep", "strict":true,
        "description":"Wait for a duration, waking early on new input or cancellation.",
        "parameters":{"type":"object","properties":{"duration_ms":{"type":"integer","minimum":1,"maximum":MAX_SLEEP_DURATION_MS}},
        "required":["duration_ms"],"additionalProperties":false}
    }));
    // Leave room for one request to reach the service and receive its first model output.
    let t = request.timeouts;
    let budget = [t.resolve_ms, t.connect_ms, t.send_ms, t.idle_ms]
        .into_iter()
        .map(u64::from)
        .sum::<u64>()
        .div_ceil(1000);
    if request.renew_deadline
        || continuation(input, None).is_some_and(|deadline| deadline <= time::now_secs().saturating_add(budget))
    {
        input.push(json!({"type":"configuration_update","reasoning":reasoning()}));
    }
}

pub(super) fn output(response: &mut Value) -> Vec<Value> {
    match response["output"].take() {
        Value::Array(items) => items,
        _ => Vec::new(),
    }
}

pub(super) fn merge(
    mut done: BTreeMap<u64, Value>,
    mut missing: Vec<(u64, Value)>,
    terminal: Vec<Value>,
) -> Vec<Value> {
    // A proxy can return just the visible subset. Its indices no longer identify
    // the same items. Prefer terminal values, never overwrite an omitted clock.
    done.retain(|&index, item| {
        !usize::try_from(index)
            .ok()
            .and_then(|i| terminal.get(i))
            .is_some_and(|last| {
                last["type"] == item["type"] && last["id"] == item["id"] && last["call_id"] == item["call_id"]
            })
    });
    if !done.is_empty() {
        let ids: HashSet<_> = terminal.iter().filter_map(|v| v["id"].as_str()).collect();
        done.retain(|_, item| !item["id"].as_str().is_some_and(|id| ids.contains(id)));
    }
    if done.is_empty() && missing.is_empty() {
        return terminal;
    }
    missing.extend(done);
    missing.sort_by_key(|(index, _)| *index);
    let mut merged = Vec::with_capacity(missing.len() + terminal.len());
    let mut terminal = terminal.into_iter();
    for (index, item) in missing {
        let gap = usize::try_from(index)
            .unwrap_or(usize::MAX)
            .saturating_sub(merged.len());
        merged.extend(terminal.by_ref().take(gap));
        merged.push(item);
    }
    merged.extend(terminal);
    merged
}

fn fields(item: &Value) -> Option<&'static [&'static str]> {
    item["id"].as_str().filter(|s| !s.is_empty())?;
    match item["type"].as_str()? {
        "reasoning_deadline"
            if time::parse_rfc3339(item["deadline"].as_str()?).is_some()
                && matches!(item["reason"].as_str(), Some("activated" | "turn_start" | "updated")) =>
        {
            Some(&["deadline", "reason"])
        }
        "current_time_reminder" if item["current_time"].is_string() => Some(&["current_time"]),
        "clock_call" if item["call_id"].is_string() => Some(&["call_id"]),
        "clock_call_output" if item["call_id"].is_string() && item["output"].is_string() => {
            Some(&["call_id", "output"])
        }
        "reasoning" if item["encrypted_content"].as_str().is_some_and(|s| !s.is_empty()) => {
            Some(&["encrypted_content", "summary"])
        }
        _ => None,
    }
}

pub(super) fn project(item: &Value, scope: &str) -> Option<Value> {
    (item[SCOPE] == scope).then(|| server_record(item))?
}

pub(super) fn server_record(item: &Value) -> Option<Value> {
    let mut projected = Value::Object(Map::new());
    for &key in ["id", "type"].iter().chain(fields(item)?) {
        projected[key] = item[key].clone();
    }
    Some(projected)
}

pub(super) fn finish(completion: &mut Completion, scope: &str) {
    let mut messages = false;
    let mut calls = completion.tool_calls.iter().peekable();
    completion.replay.retain_mut(|item| {
        match item["type"].as_str() {
            Some("function_call") => {
                let Some(call) = calls.next_if(|call| item["call_id"] == call.id) else {
                    return false;
                };
                *item = transcript::function_call(&call.id, &call.name, &call.arguments);
            }
            Some("message") => {
                let text = transcript::message_text(item);
                if text.is_empty() {
                    return false;
                }
                let mut message = transcript::assistant_message(&text);
                if matches!(item["phase"].as_str(), Some("commentary" | "final_answer")) {
                    message["phase"] = item["phase"].take();
                }
                *item = message;
                messages = true;
            }
            _ => {
                let Some(allowed) = fields(item) else { return false };
                if item["type"] == "reasoning" && !item["summary"].is_array() {
                    item["summary"] = json!([]);
                }
                item.as_object_mut()
                    .unwrap()
                    .retain(|key, _| matches!(key.as_str(), "type" | "id") || allowed.contains(&key.as_str()));
                item[SCOPE] = json!(scope);
            }
        }
        true
    });
    if !messages && !completion.text.is_empty() {
        let at = completion
            .replay
            .iter()
            .position(|v| v["type"] == "function_call")
            .unwrap_or(completion.replay.len());
        completion
            .replay
            .insert(at, transcript::assistant_message(&completion.text));
    }
    completion
        .replay
        .extend(calls.map(|call| transcript::function_call(&call.id, &call.name, &call.arguments)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_subset_does_not_overwrite_omitted_time_items() {
        let deadline =
            json!({"id":"d1","type":"reasoning_deadline","reason":"updated","deadline":"2027-01-01T00:00:00Z"});
        let msg = json!({"id":"m1","type":"message","phase":"commentary"});
        let text = json!({"id":"m1","type":"message","phase":"final_answer"});
        let next = json!({"id":"c1","type":"clock_call","call_id":"t"});
        let merged = merge(
            BTreeMap::from([(0, deadline.clone()), (1, msg)]),
            Vec::new(),
            vec![text.clone(), next.clone()],
        );
        assert_eq!(merged, [deadline.clone(), text.clone(), next.clone()]);
        let merged = merge(
            BTreeMap::from([(0, deadline.clone()), (u64::MAX, next.clone())]),
            Vec::new(),
            vec![text.clone()],
        );
        assert_eq!(merged, [deadline, text, next]);
    }

    #[test]
    fn renew_only_complete_calls_in_the_current_deadline() {
        let mut items = vec![
            json!({"type":"reasoning_deadline","deadline":"2025-01-01T00:00:00.135Z",SCOPE:"a"}),
            transcript::function_call("one", "shell", "{}"),
            json!({"type":"clock_call","call_id":"time"}),
            json!({"type":"clock_call_output","call_id":"time"}),
            transcript::function_call("two", "sleep", "{}"),
            transcript::function_call_output("two", "result"),
        ];
        let active = |items: &[Value]| continuation(items, Some("a"));
        assert_eq!(active(&items), None);
        for id in ["two", "time", "", "wrong"] {
            items.push(transcript::function_call_output(id, "other"));
            assert_eq!(active(&items), None);
            items.pop();
        }
        items.push(transcript::function_call_output("one", "other"));
        items.push(transcript::user_message("steer", &[]));
        assert_eq!(active(&items), Some(1_735_689_600));
        assert_eq!(continuation(&items, Some("b")), None);
        items[4]["call_id"] = json!("one");
        assert_eq!(active(&items), None);
        items[4]["call_id"] = json!("two");
        items.push(json!({"type":"message","role":"assistant","phase":"final_answer"}));
        items.push(transcript::user_message("next", &[]));
        assert_eq!(active(&items), None);
    }
}
