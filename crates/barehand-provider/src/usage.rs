//! Token accounting across the three wire shapes.

use serde_json::Value;

use crate::Usage;

fn number(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

fn set(target: &mut u64, value: Option<u64>) {
    if let Some(value) = value {
        *target = value;
    }
}

/// OpenAI-compatible Chat Completions usage (`prompt_tokens`, `completion_tokens`, details).
pub(crate) fn apply_chat(usage: &mut Usage, value: &Value) {
    if !value.is_object() {
        return;
    }
    set(
        &mut usage.input_tokens,
        number(value.get("prompt_tokens")).or_else(|| number(value.get("input_tokens"))),
    );
    set(
        &mut usage.output_tokens,
        number(value.get("completion_tokens")).or_else(|| number(value.get("output_tokens"))),
    );
    let cached = number(value.get("prompt_cache_hit_tokens"))
        .or_else(|| number(value.get("cached_tokens")))
        .or_else(|| value.get("prompt_tokens_details").and_then(|d| number(d.get("cached_tokens"))))
        .or_else(|| value.get("input_tokens_details").and_then(|d| number(d.get("cached_tokens"))));
    set(&mut usage.cached_tokens, cached);
    let reasoning = number(value.get("reasoning_tokens"))
        .or_else(|| value.get("completion_tokens_details").and_then(|d| number(d.get("reasoning_tokens"))))
        .or_else(|| value.get("output_tokens_details").and_then(|d| number(d.get("reasoning_tokens"))));
    set(&mut usage.reasoning_tokens, reasoning);
}

/// Anthropic usage (`input_tokens`, `output_tokens`, cache read fields).
pub(crate) fn apply_anthropic(usage: &mut Usage, value: &Value) {
    if !value.is_object() {
        return;
    }
    let direct = number(value.get("input_tokens"));
    let cached = number(value.get("cache_read_input_tokens"));
    let created = number(value.get("cache_creation_input_tokens"));
    if direct.is_some() || cached.is_some() || created.is_some() {
        // Anthropic reports uncached input, cache reads and cache writes separately. Store their
        // sum as total input so context and usage use one consistent quantity.
        let total = direct.unwrap_or(0)
            .saturating_add(cached.unwrap_or(0))
            .saturating_add(created.unwrap_or(0));
        usage.input_tokens = total;
    }
    set(&mut usage.output_tokens, number(value.get("output_tokens")));
    set(&mut usage.cached_tokens, cached);
    set(&mut usage.reasoning_tokens, number(value.get("reasoning_tokens")));
}

/// OpenAI Responses usage (`input_tokens`, `output_tokens`, details).
pub(crate) fn apply_responses(usage: &mut Usage, value: &Value) {
    if value.is_object() {
        apply_chat(usage, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chat_usage_reads_both_dialects() {
        let mut usage = Usage::default();
        apply_chat(
            &mut usage,
            &json!({"prompt_tokens": 100, "completion_tokens": 20, "prompt_tokens_details": {"cached_tokens": 60}}),
        );
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cached_tokens, 60);
        apply_chat(&mut usage, &json!({"input_tokens": 5, "output_tokens": 7, "cached_tokens": 3}));
        assert_eq!(usage.input_tokens, 5);
        assert_eq!(usage.cached_tokens, 3);
    }

    #[test]
    fn anthropic_usage_reads_cache_reads() {
        let mut usage = Usage::default();
        apply_anthropic(&mut usage, &json!({"input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 990}));
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.cached_tokens, 990);
        assert_eq!(usage.output_tokens, 4);
    }
}
