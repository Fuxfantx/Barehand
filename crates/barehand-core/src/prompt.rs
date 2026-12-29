//! The one model-facing system prompt.
//!
//! Its wording is a product decision, not an implementation detail. The `{...}` tokens are
//! template slots for the runtime to fill; they are not localization placeholders. The delegate
//! specification and the GUI use this same text.

use crate::models::InputType;

/// The prompt before its slots are filled. Its wording is the product decision the owner made.
pub const SYSTEM_PROMPT_TEMPLATE: &str = "You are an agent inside Barehand - minimal loop sends you the conversation, executes your tool calls, and appends their results, with no prescribing your approach - just endeavor to complete the task as efficiently and accurately as possible.\n\nTool: shell with `barehand -h`.\n\nContext {ctx_size}, transcript: {transcript_path} - keep it compact and relevant; edit it when useful without breaking prefix-cache. After each turn, Barehand appends turn-number, context-used, cost-so-far & time-elapsed. Edits are merged into the context sent next.{modality}\n\nTo finalize, reply with the deliverable and where, without calling a tool.";

/// The exact content-part JSON a user message's `content` array accepts for an image.
pub const IMAGE_PART_EXAMPLE: &str =
    r#"{"type":"input_image","image_url":"data:<mime>;base64,<base64>","detail":"auto"}"#;

/// The exact content-part JSON a user message's `content` array accepts for an audio clip.
pub const AUDIO_PART_EXAMPLE: &str =
    r#"{"type":"input_audio","audio_url":"data:<audio mime>;base64,<base64>","format":"wav"}"#;

/// The sentence after "Edits are merged into the context sent next." for one input tier. A
/// text-only model gets nothing; the other tiers carry the exact JSON inline, so there is no
/// second expansion step and no placeholder the model has to resolve.
fn modality_instructions(input_type: InputType) -> &'static str {
    match input_type {
        InputType::Text => "",
        InputType::TextImages => IMAGE_INSTRUCTION,
        InputType::Full => FULL_MODALITY_INSTRUCTION,
    }
}

const IMAGE_INSTRUCTION: &str = concat!(
    " To view an image, add it as ",
    r#"{"type":"input_image","image_url":"data:<mime>;base64,<base64>","detail":"auto"}"#,
    " as an element of a user message's content array to the transcript; it will appear on the next turn."
);

const FULL_MODALITY_INSTRUCTION: &str = concat!(
    " To view an image, add it as ",
    r#"{"type":"input_image","image_url":"data:<mime>;base64,<base64>","detail":"auto"}"#,
    " as an element of a user message's content array to the transcript; to hear an audio clip, consider ",
    r#"{"type":"input_audio","audio_url":"data:<audio mime>;base64,<base64>","format":"wav"}"#,
    "; the data will appear on the next turn."
);

/// Fill the slots for a concrete transcript path and model context-window label (`128K`, `1M`).
pub fn expand_prompt(transcript_path: &str, context_size: &str) -> String {
    expand_prompt_for(transcript_path, context_size, InputType::TextImages)
}

/// Fill the slots for a concrete transcript path, context-window label and input tier.
pub fn expand_prompt_for(transcript_path: &str, context_size: &str, input_type: InputType) -> String {
    SYSTEM_PROMPT_TEMPLATE
        .replace("{modality}", modality_instructions(input_type))
        .replace("{ctx_size}", context_size)
        .replace("{transcript_path}", transcript_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_slot_is_filled() {
        let text = expand_prompt(r"C:\work\transcript.json", "128K");
        assert!(text.contains(r"C:\work\transcript.json"));
        assert!(text.contains("Context 128K, transcript:"));
        assert!(text.contains("Tool: shell with `barehand -h`."));
        assert!(!text.contains("{transcript_path}"));
        assert!(!text.contains("{image_part}"));
        assert!(!text.contains("{ctx_size}"));
        assert!(!text.contains("{lang}"));
        assert!(!text.contains("{modality}"));
        assert!(!text.contains("{audio_part}"));
        assert!(text.contains("input_image"));
        assert!(text.contains("detail"));
    }

    #[test]
    fn the_modality_sentence_follows_the_model_input_type() {
        let text = expand_prompt_for(r"C:\work\transcript.json", "128K", InputType::Text);
        assert!(text.contains("Edits are merged into the context sent next.\n\n"));
        assert!(!text.contains("input_image"));
        assert!(!text.contains("input_audio"));

        let images = expand_prompt_for(r"C:\work\transcript.json", "128K", InputType::TextImages);
        assert!(images.contains("To view an image"));
        assert!(images.contains("input_image"));
        assert!(!images.contains("input_audio"));

        let full = expand_prompt_for(r"C:\work\transcript.json", "128K", InputType::Full);
        assert!(full.contains("To view an image"));
        assert!(full.contains("to hear an audio clip"));
        assert!(full.contains("input_audio"));
    }

    #[test]
    fn the_prompt_is_the_ratified_wording() {
        assert!(SYSTEM_PROMPT_TEMPLATE.starts_with("You are an agent inside Barehand - minimal loop"));
        assert!(SYSTEM_PROMPT_TEMPLATE.contains("Tool: shell with `barehand -h`."));
        assert!(SYSTEM_PROMPT_TEMPLATE.contains("Context {ctx_size}, transcript: {transcript_path}"));
        assert!(SYSTEM_PROMPT_TEMPLATE.contains("without breaking prefix-cache"));
        assert!(
            SYSTEM_PROMPT_TEMPLATE
                .contains("After each turn, Barehand appends turn-number, context-used, cost-so-far & time-elapsed.")
        );
        assert!(!SYSTEM_PROMPT_TEMPLATE.contains("Context is the percentage"));
        assert!(!SYSTEM_PROMPT_TEMPLATE.ends_with('\n'));
        assert!(SYSTEM_PROMPT_TEMPLATE.ends_with("without calling a tool."));
    }

    #[test]
    fn the_prompt_is_exactly_the_owner_wording_without_a_trailing_newline() {
        let expected = concat!(
            "You are an agent inside Barehand - minimal loop sends you the conversation, executes your tool calls, and appends their results, with no prescribing your approach - just endeavor to complete the task as efficiently and accurately as possible.\n\n",
            "Tool: shell with `barehand -h`.\n\n",
            "Context {ctx_size}, transcript: {transcript_path} - keep it compact and relevant; edit it when useful without breaking prefix-cache. After each turn, Barehand appends turn-number, context-used, cost-so-far & time-elapsed. Edits are merged into the context sent next.{modality}\n\n",
            "To finalize, reply with the deliverable and where, without calling a tool."
        );
        assert_eq!(SYSTEM_PROMPT_TEMPLATE, expected);
    }
}
