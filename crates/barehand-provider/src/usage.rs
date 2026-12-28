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
    let input = number(value.get("prompt_tokens")).or_else(|| number(value.get("input_tokens")));
    let output = number(value.get("completion_tokens")).or_else(|| number(value.get("output_tokens")));
    // Some gateways end an otherwise metered stream with a zero-filled placeholder.
    // A real request cannot have lost both totals while it was running.
    if input == Some(0) && output == Some(0) && (usage.input_tokens != 0 || usage.output_tokens != 0) {
        return;
    }
    set(&mut usage.input_tokens, input);
    set(&mut usage.output_tokens, output);
    let cached = number(value.get("prompt_cache_hit_tokens"))
        .or_else(|| number(value.get("cached_tokens")))
        .or_else(|| {
            value
                .get("prompt_tokens_details")
                .and_then(|d| number(d.get("cached_tokens")))
        })
        .or_else(|| {
            value
                .get("input_tokens_details")
                .and_then(|d| number(d.get("cached_tokens")))
        });
    set(&mut usage.cached_tokens, cached);
    let reasoning = number(value.get("reasoning_tokens"))
        .or_else(|| {
            value
                .get("completion_tokens_details")
                .and_then(|d| number(d.get("reasoning_tokens")))
        })
        .or_else(|| {
            value
                .get("output_tokens_details")
                .and_then(|d| number(d.get("reasoning_tokens")))
        });
    set(&mut usage.reasoning_tokens, reasoning);
}

/// Anthropic sends cumulative snapshots, but a message_delta can omit any
/// component. Keep them separate until the last update, even after overflow.
#[derive(Debug, Default)]
pub(crate) struct AnthropicUsage {
    direct: u64,
    created: u64,
    totals: Usage,
}

impl AnthropicUsage {
    pub(crate) fn update(&mut self, value: &Value) {
        set(&mut self.direct, number(value.get("input_tokens")));
        set(&mut self.created, number(value.get("cache_creation_input_tokens")));
        set(
            &mut self.totals.cached_tokens,
            number(value.get("cache_read_input_tokens")),
        );
        set(&mut self.totals.output_tokens, number(value.get("output_tokens")));
        set(&mut self.totals.reasoning_tokens, number(value.get("reasoning_tokens")));
    }

    pub(crate) fn finish(mut self) -> Usage {
        self.totals.input_tokens = self
            .direct
            .saturating_add(self.created)
            .saturating_add(self.totals.cached_tokens);
        self.totals
    }
}

pub(crate) fn anthropic(value: &Value) -> Usage {
    let mut usage = AnthropicUsage::default();
    usage.update(value);
    usage.finish()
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
        apply_chat(
            &mut usage,
            &json!({"input_tokens": 5, "output_tokens": 7, "cached_tokens": 3}),
        );
        assert_eq!(usage.input_tokens, 5);
        assert_eq!(usage.cached_tokens, 3);
    }

    #[test]
    fn anthropic_usage_reads_cache_reads() {
        let usage = anthropic(&json!({"input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 990}));
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.cached_tokens, 990);
        assert_eq!(usage.output_tokens, 4);
    }
}
