//! Temporary Side Chat workers and the text that replaces the composer placeholder.
//!
//! Each Side Chat message gets its own temporary transcript seeded from the main conversation at
//! the moment it is sent; it inherits no earlier Side Chat transcript or log. Its user input is
//! wrapped in `<sidechat>` tags. A message never becomes a Session and never writes into the main
//! transcript; only its progress and final reply, painted in that composer's placeholder, are
//! visible.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use barehand_agent::{AgentEvent, TurnOutcome, TurnStatus};
use barehand_core::CancelToken;
use barehand_core::config::{FontChoice, Language};
use barehand_core::transcript;
use barehand_ui::fonts;
use egui::epaint::text::{LayoutJob, TextFormat};
use egui::{Color32, Context, FontId, Galley};
use serde_json::Value;

use crate::gui::markdown::{ReadingFace, reading_font};

const START_TEXT: &str = "By the way…";

/// The built-in Side Chat default prompt: a quiet, local note-taking pass. The model reviews the
/// session journal, the working folder, AGENTS.md and the conversation, keeps durable notes in the
/// single `# Thoughts` section of AGENTS.md, and lists five next steps. It does not act on them.
pub const DEFAULT_PROMPT: &str = "\
    This is a quiet note-taking pass, not a reply. Review this conversation, the session journal \
    named in its context, the working folder, AGENTS.md, and the conversation. Keep durable lessons \
    in the single `# Thoughts` section of AGENTS.md: create the file or section if missing, otherwise \
    change only that section and preserve the rest. Do not act on what you find.\n\n\
    Then list the five most useful next steps, most important first, as five plain-text lines of one \
    concise sentence each, understandable without this session's context. No title, numbering, \
    bullets, Markdown, preamble, or closing line; avoid em dashes and double hyphens.";

/// The output-language line appended to Side Chat messages, so the five lines use the
/// interface language even when the stored prompt is language-neutral.
fn output_language_line(language: Language) -> &'static str {
    match language {
        Language::Chinese => "请用简体中文写出这五行。",
        Language::English => "Write the five lines in English.",
    }
}

/// Build the Side Chat message for the default prompt, telling the model to write its five-line
/// answer in the interface language. The stored prompt itself stays language-neutral.
pub fn default_message(language: Language) -> String {
    format!("{DEFAULT_PROMPT}\n\n{}", output_language_line(language))
}

/// Build a custom Side Chat default prompt. The output-language instruction is always appended,
/// because the person asked for the five lines in the interface language even when they edit the
/// prompt's wording.
pub fn custom_message(prompt: &str, language: Language) -> String {
    format!("{}\n\n{}", prompt.trim(), output_language_line(language))
}

/// How the placeholder text should be coloured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Progress,
    Reply,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Working,
    Replied,
    Failed,
    Stopped,
}

/// The last Side Chat message output for one composer.
pub struct Chat {
    /// Temporary folder of the running message, removed when that worker ends.
    pub temp_dir: Option<PathBuf>,
    pub cancel: Option<CancelToken>,
    pub running: bool,
    /// Top of the final-reply viewport in the placeholder, in points.
    pub scroll: f32,
    phase: Phase,
    progress: String,
    final_text: String,
    error: String,
}

impl Chat {
    pub fn new() -> Self {
        Self {
            temp_dir: None,
            cancel: None,
            running: false,
            scroll: 0.0,
            phase: Phase::Idle,
            progress: String::new(),
            final_text: String::new(),
            error: String::new(),
        }
    }

    /// Begin one Side Chat message. The previous progress and final reply are cleared.
    pub fn begin_turn(&mut self, temp_dir: PathBuf) {
        self.running = true;
        self.phase = Phase::Working;
        self.progress.clear();
        self.final_text.clear();
        self.error.clear();
        self.scroll = 0.0;
        self.cancel = None;
        self.temp_dir = Some(temp_dir);
    }

    /// Fold one agent event into the live placeholder text.
    ///
    /// Upstream reasoning and reasoning summaries are streamed verbatim. A shell call contributes
    /// only its model-provided `description` (`Running: <description>`); the command, its output, answer
    /// text and local progress phrases never enter the placeholder.
    pub fn apply_event(&mut self, event: AgentEvent) {
        if !self.running {
            return;
        }
        match event {
            AgentEvent::ReasoningDelta { text } => self.progress.push_str(&text),
            AgentEvent::ToolCall { name, args, .. } => {
                if !self.progress.is_empty() && !self.progress.ends_with('\n') {
                    self.progress.push('\n');
                }
                self.progress.push_str("Running: ");
                self.progress.push_str(&description(&name, &args));
                self.progress.push('\n');
            }
            AgentEvent::Retrying { .. } => self.progress.clear(),
            _ => {}
        }
    }

    pub fn finish(&mut self, outcome: TurnOutcome) {
        self.running = false;
        self.cancel = None;
        self.scroll = 0.0;
        match outcome.status {
            TurnStatus::Replied => {
                self.phase = Phase::Replied;
                self.final_text = outcome.final_text;
            }
            TurnStatus::Interrupted => {
                self.phase = Phase::Stopped;
                self.final_text = outcome.final_text;
            }
            TurnStatus::Error | TurnStatus::ContextFull | TurnStatus::Refused => {
                self.phase = Phase::Failed;
                self.error = if outcome.summary.trim().is_empty() {
                    match outcome.status {
                        TurnStatus::ContextFull => "The side chat ran out of context.".to_owned(),
                        TurnStatus::Refused => "The model refused this side chat.".to_owned(),
                        _ => "The side chat failed.".to_owned(),
                    }
                } else {
                    outcome.summary
                };
            }
        }
        // Only the outcome the placeholder shows is kept; streamed reasoning can be much larger.
        self.progress.clear();
    }

    /// Drop the output of a finished Side Chat whose composer is no longer visible. A running
    /// chat keeps everything; an inactive finished lane returns to the normal placeholder.
    pub fn release_finished(&mut self) {
        if self.running {
            return;
        }
        self.phase = Phase::Idle;
        self.progress.clear();
        self.final_text.clear();
        self.error.clear();
        self.scroll = 0.0;
    }

    pub fn cancel(&self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// A finished (replied, failed or stopped) side turn whose output should be shown in full.
    pub fn is_final(&self) -> bool {
        matches!(self.phase, Phase::Replied | Phase::Failed | Phase::Stopped)
    }

    /// Take the temporary folder for removal once the worker has ended.
    pub fn take_temp_dir(&mut self) -> Option<PathBuf> {
        self.temp_dir.take()
    }

    /// The text currently replacing the composer placeholder.
    pub fn display(&self) -> Option<(&str, Tone)> {
        match self.phase {
            Phase::Idle => None,
            Phase::Working => {
                let progress = self.progress.trim_end_matches(['\r', '\n']);
                if progress.is_empty() {
                    Some((START_TEXT, Tone::Progress))
                } else {
                    Some((progress, Tone::Progress))
                }
            }
            Phase::Replied => Some((
                if self.final_text.is_empty() {
                    "The side chat finished without a reply."
                } else {
                    self.final_text.as_str()
                },
                Tone::Reply,
            )),
            Phase::Failed => Some((
                if self.error.is_empty() {
                    "The side chat failed."
                } else {
                    self.error.as_str()
                },
                Tone::Error,
            )),
            Phase::Stopped => Some((
                if self.final_text.is_empty() {
                    "The side chat stopped."
                } else {
                    self.final_text.as_str()
                },
                Tone::Progress,
            )),
        }
    }
}

fn description(name: &str, args: &Value) -> String {
    args.get("description")
        .and_then(Value::as_str)
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| name.to_owned())
}

/// Wrap one user block for a Side Chat. The tag is what tells the model which messages belong to
/// the side lane when the temporary transcript starts from the main conversation.
pub fn wrap_user_input(text: &str) -> String {
    format!("<sidechat>\n{}\n</sidechat>", text.trim())
}

/// Copy the main transcript into a temporary Side Chat transcript, dropping unmatched tool calls
/// and outputs so a Side Chat can start while the main turn is between a model call and its tools.
pub fn seed_context(source: &Path, target: &Path) -> Result<bool, String> {
    if source != target && target.exists() {
        std::fs::remove_file(target).map_err(|error| error.to_string())?;
    }
    if !source.exists() {
        return Ok(false);
    }
    let mut document = transcript::load(source).map_err(|error| error.to_string())?;
    let calls: HashSet<String> = document
        .items
        .iter()
        .filter_map(|item| item_call_id(item, "function_call"))
        .collect();
    let outputs: HashSet<String> = document
        .items
        .iter()
        .filter_map(|item| item_call_id(item, "function_call_output"))
        .collect();
    document.items.retain(|item| match item_type(item) {
        Some("function_call") => item_call_id(item, "function_call").is_some_and(|id| outputs.contains(&id)),
        Some("function_call_output") => {
            item_call_id(item, "function_call_output").is_some_and(|id| calls.contains(&id))
        }
        _ => true,
    });
    transcript::save(target, &document).map_err(|error| error.to_string())?;
    Ok(true)
}

fn item_type(item: &Value) -> Option<&str> {
    item.get("type").and_then(Value::as_str)
}

fn item_call_id(item: &Value, kind: &str) -> Option<String> {
    (item_type(item) == Some(kind))
        .then(|| item.get("call_id").and_then(Value::as_str).map(str::to_owned))
        .flatten()
}

/// Lay out placeholder text with only bold, italic and inline-code Markdown active. The composer's
/// real placeholder and Side Chat both use this function, so replacing the placeholder with a Side
/// Chat lane never introduces a second style.
#[allow(clippy::too_many_arguments)]
pub fn placeholder_galley(
    ctx: &Context,
    text: &str,
    color: Color32,
    font: FontChoice,
    size: f32,
    width: f32,
    line_height: f32,
) -> Arc<Galley> {
    let mut job = LayoutJob::default();
    job.wrap.max_width = width;
    for part in inline_parts(text) {
        let (family, synthesized) = if part.code {
            (
                if part.bold {
                    fonts::named(fonts::MONO_BOLD)
                } else {
                    fonts::named(fonts::MONO)
                },
                false,
            )
        } else {
            let face = if part.bold {
                ReadingFace::Bold
            } else if part.italic {
                ReadingFace::Italic
            } else {
                ReadingFace::Regular
            };
            reading_font(font, face)
        };
        let italic = if part.code {
            part.italic
        } else {
            synthesized || (part.bold && part.italic)
        };
        job.append(
            &part.text,
            0.0,
            TextFormat {
                font_id: FontId::new(size, family),
                color,
                italics: italic,
                line_height: Some(line_height),
                ..Default::default()
            },
        );
    }
    ctx.fonts_mut(|fonts| fonts.layout_job(job))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Style {
    bold: bool,
    italic: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Part {
    text: String,
    bold: bool,
    italic: bool,
    code: bool,
}

fn inline_parts(text: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    parse_inline(text, Style::default(), 0, &mut parts);
    parts
}

fn parse_inline(text: &str, style: Style, depth: usize, out: &mut Vec<Part>) {
    if text.is_empty() {
        return;
    }
    if depth > 6 {
        push_part(out, text, style, false);
        return;
    }
    let mut plain = String::new();
    let mut index = 0usize;
    while index < text.len() {
        let rest = &text[index..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if ch == '\\' {
            let mut chars = rest.chars();
            chars.next();
            if let Some(next) = chars.next()
                && matches!(next, '\\' | '*' | '_' | '`')
            {
                plain.push(next);
                index += 1 + next.len_utf8();
                continue;
            }
            plain.push('\\');
            index += 1;
            continue;
        }
        if ch == '`' {
            let run = run_len(rest, '`');
            if let Some((content, consumed)) = code_span(rest, run) {
                flush_plain(&mut plain, style, out);
                push_part(out, content, style, true);
                index += consumed;
            } else {
                plain.extend(std::iter::repeat_n('`', run));
                index += run;
            }
            continue;
        }
        if ch == '*' || ch == '_' {
            let run = run_len(rest, ch);
            if let Some(extra) = emphasis_extra(run)
                && !(style.bold && extra.bold)
                && !(style.italic && extra.italic)
                && can_open(text, index, rest, run, ch)
                && let Some(close) = find_close(rest, ch, run)
            {
                flush_plain(&mut plain, style, out);
                let mut inner = style;
                inner.bold |= extra.bold;
                inner.italic |= extra.italic;
                parse_inline(&rest[run..close], inner, depth + 1, out);
                index += close + run;
            } else {
                plain.extend(std::iter::repeat_n(ch, run));
                index += run;
            }
            continue;
        }
        plain.push(ch);
        index += ch.len_utf8();
    }
    flush_plain(&mut plain, style, out);
}

fn emphasis_extra(run: usize) -> Option<Style> {
    match run {
        1 => Some(Style {
            bold: false,
            italic: true,
        }),
        2 => Some(Style {
            bold: true,
            italic: false,
        }),
        3 => Some(Style {
            bold: true,
            italic: true,
        }),
        _ => None,
    }
}

fn can_open(text: &str, index: usize, rest: &str, run: usize, ch: char) -> bool {
    let after = &rest[run..];
    if after.is_empty() || after.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    if ch == '_' && text[..index].chars().next_back().is_some_and(char::is_alphanumeric) {
        return false;
    }
    true
}

fn find_close(rest: &str, ch: char, run: usize) -> Option<usize> {
    let mut index = run;
    while index < rest.len() {
        let current = &rest[index..];
        let Some(c) = current.chars().next() else {
            break;
        };
        if c == '\\' {
            let mut chars = current.chars();
            chars.next();
            if let Some(next) = chars.next() {
                index += 1 + next.len_utf8();
            } else {
                index += 1;
            }
            continue;
        }
        if c == '`' {
            let code_run = run_len(current, '`');
            if let Some((_, consumed)) = code_span(current, code_run) {
                index += consumed;
            } else {
                index += code_run;
            }
            continue;
        }
        if c == ch {
            let count = run_len(current, ch);
            if count == run && index > run {
                let previous = rest[..index].chars().next_back();
                let after = &rest[index + run..];
                let boundary = ch != '_' || after.chars().next().is_none_or(|c| !c.is_alphanumeric());
                if boundary && previous.is_some_and(|c| !c.is_whitespace()) {
                    return Some(index);
                }
            }
            index += count;
            continue;
        }
        index += c.len_utf8();
    }
    None
}

fn code_span(rest: &str, run: usize) -> Option<(&str, usize)> {
    if run == 0 {
        return None;
    }
    let mut index = run;
    while index < rest.len() {
        let current = &rest[index..];
        let Some(ch) = current.chars().next() else {
            break;
        };
        if ch == '`' {
            let count = run_len(current, '`');
            if count == run {
                return Some((&rest[run..index], index + run));
            }
            index += count;
        } else {
            index += ch.len_utf8();
        }
    }
    None
}

fn run_len(text: &str, marker: char) -> usize {
    text.chars().take_while(|ch| *ch == marker).count()
}

fn flush_plain(plain: &mut String, style: Style, out: &mut Vec<Part>) {
    if !plain.is_empty() {
        push_part(out, plain, style, false);
        plain.clear();
    }
}

fn push_part(out: &mut Vec<Part>, text: &str, style: Style, code: bool) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.bold == style.bold
        && last.italic == style.italic
        && last.code == code
    {
        last.text.push_str(text);
        return;
    }
    out.push(Part {
        text: text.to_owned(),
        bold: style.bold,
        italic: style.italic,
        code,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::transcript::TranscriptDocument;
    use serde_json::json;

    fn text_parts(text: &str) -> Vec<(String, bool, bool, bool)> {
        inline_parts(text)
            .into_iter()
            .map(|part| (part.text, part.bold, part.italic, part.code))
            .collect()
    }

    #[test]
    fn only_bold_italic_and_code_markup_is_interpreted() {
        assert_eq!(
            text_parts("**bold** *italic* `code`"),
            vec![
                ("bold".to_owned(), true, false, false),
                (" ".to_owned(), false, false, false),
                ("italic".to_owned(), false, true, false),
                (" ".to_owned(), false, false, false),
                ("code".to_owned(), false, false, true),
            ]
        );
        assert_eq!(
            text_parts("# **not a heading** [link](url)"),
            vec![
                ("# ".to_owned(), false, false, false),
                ("not a heading".to_owned(), true, false, false),
                (" [link](url)".to_owned(), false, false, false),
            ]
        );
    }

    #[test]
    fn emphasis_respects_word_boundaries_and_nesting() {
        assert_eq!(
            text_parts("snake_case_name"),
            vec![("snake_case_name".to_owned(), false, false, false)]
        );
        assert_eq!(text_parts("***both***"), vec![("both".to_owned(), true, true, false)]);
        assert_eq!(
            text_parts("**bold `code`**"),
            vec![
                ("bold ".to_owned(), true, false, false),
                ("code".to_owned(), true, false, true),
            ]
        );
        assert_eq!(
            text_parts("unclosed **marker"),
            vec![("unclosed **marker".to_owned(), false, false, false)]
        );
        assert_eq!(
            text_parts("**bold and *italic* here**"),
            vec![
                ("bold and ".to_owned(), true, false, false),
                ("italic".to_owned(), true, true, false),
                (" here".to_owned(), true, false, false),
            ]
        );
    }

    #[test]
    fn sidechat_user_blocks_are_tagged() {
        assert_eq!(
            wrap_user_input("  what changed?  "),
            "<sidechat>\nwhat changed?\n</sidechat>"
        );
    }

    #[test]
    fn a_new_side_message_discards_the_previous_output_state() {
        let mut chat = Chat::new();
        chat.begin_turn(PathBuf::from("first"));
        chat.apply_event(AgentEvent::ReasoningDelta {
            text: "old reasoning".into(),
        });
        chat.finish(TurnOutcome {
            status: TurnStatus::Replied,
            summary: String::new(),
            final_text: "old answer".into(),
            model_calls: 1,
        });
        assert_eq!(chat.display(), Some(("old answer", Tone::Reply)));
        chat.begin_turn(PathBuf::from("second"));
        assert_eq!(chat.display(), Some((START_TEXT, Tone::Progress)));
        assert_eq!(chat.take_temp_dir(), Some(PathBuf::from("second")));
    }

    #[test]
    fn the_placeholder_streams_reasoning_and_tool_descriptions_only() {
        let mut chat = Chat::new();
        assert!(chat.display().is_none());
        chat.begin_turn(PathBuf::from("side-temp"));
        assert_eq!(chat.display(), Some((START_TEXT, Tone::Progress)));
        chat.apply_event(AgentEvent::ReasoningDelta {
            text: "looks useful".into(),
        });
        chat.apply_event(AgentEvent::ToolCall {
            id: "call".into(),
            name: "shell".into(),
            arguments: "{}".into(),
            args: json!({"description": "Inspect the files", "command": "ls"}),
        });
        chat.apply_event(AgentEvent::ToolOutput {
            id: "call".into(),
            text: "secret output".into(),
        });
        assert_eq!(
            chat.display(),
            Some(("looks useful\nRunning: Inspect the files", Tone::Progress))
        );
        chat.finish(TurnOutcome {
            status: TurnStatus::Replied,
            summary: String::new(),
            final_text: "the **answer**".into(),
            model_calls: 1,
        });
        assert_eq!(chat.display(), Some(("the **answer**", Tone::Reply)));
    }

    #[test]
    fn releasing_an_inactive_finished_chat_leaves_a_running_one_alone() {
        let mut chat = Chat::new();
        chat.begin_turn(PathBuf::from("side-temp"));
        chat.apply_event(AgentEvent::ReasoningDelta {
            text: "still working".into(),
        });
        chat.release_finished();
        assert_eq!(chat.display(), Some(("still working", Tone::Progress)));
        chat.finish(TurnOutcome {
            status: TurnStatus::Replied,
            summary: String::new(),
            final_text: "answer".into(),
            model_calls: 1,
        });
        assert_eq!(chat.display(), Some(("answer", Tone::Reply)));
        chat.release_finished();
        assert_eq!(chat.display(), None);
        assert!(!chat.is_running());
    }

    #[test]
    fn context_copy_drops_incomplete_tool_calls() {
        let root = std::env::temp_dir().join(format!(
            "barehand-side-chat-seed-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("main.json");
        let target = root.join("side.json");
        let document = TranscriptDocument::new(vec![
            json!({"type": "message", "role": "system", "content": "prompt"}),
            json!({"type": "message", "role": "user", "content": "hello"}),
            json!({"type": "function_call", "call_id": "done", "name": "shell", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "done", "output": "ok"}),
            json!({"type": "function_call", "call_id": "pending", "name": "shell", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "orphan", "output": "lost"}),
        ]);
        transcript::save(&source, &document).unwrap();
        assert!(seed_context(&source, &target).unwrap());
        let seeded = transcript::load(&target).unwrap();
        assert_eq!(seeded.items.len(), 4);
        assert_eq!(seeded.items[2]["call_id"], "done");
        assert_eq!(seeded.items[3]["call_id"], "done");
        assert!(!seed_context(&root.join("missing.json"), &target).unwrap());
        assert!(!target.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_default_prompt_is_a_quiet_note_taking_pass_with_the_interface_language_line() {
        assert!(DEFAULT_PROMPT.contains("quiet note-taking pass"));
        assert!(DEFAULT_PROMPT.contains("Review this conversation, the session journal"));
        assert!(DEFAULT_PROMPT.contains("named in its context"));
        assert!(DEFAULT_PROMPT.contains("the working folder"));
        assert!(DEFAULT_PROMPT.contains("AGENTS.md"));
        assert!(DEFAULT_PROMPT.contains("the single `# Thoughts` section of AGENTS.md"));
        assert!(DEFAULT_PROMPT.contains("create the file or section if missing"));
        assert!(DEFAULT_PROMPT.contains("change only that section"));
        assert!(DEFAULT_PROMPT.contains("preserve the rest"));
        assert!(DEFAULT_PROMPT.contains("Keep durable lessons"));
        assert!(DEFAULT_PROMPT.contains("Do not act on what you find."));
        assert!(!DEFAULT_PROMPT.contains("Append new durable lessons"));
        assert!(!DEFAULT_PROMPT.contains("never modify"));
        assert!(!DEFAULT_PROMPT.contains("append only"));
        assert!(DEFAULT_PROMPT.contains("five most useful next steps"));
        assert!(DEFAULT_PROMPT.contains("five plain-text lines"));
        assert!(DEFAULT_PROMPT.contains("one concise sentence each"));
        assert!(DEFAULT_PROMPT.contains("understandable without this session's context"));
        assert!(DEFAULT_PROMPT.contains("No title, numbering, bullets, Markdown, preamble, or closing line"));
        assert!(DEFAULT_PROMPT.contains("avoid em dashes and double hyphens"));
        assert!(!DEFAULT_PROMPT.contains("—"));
        assert!(!DEFAULT_PROMPT.contains("--"));
        assert!(!DEFAULT_PROMPT.contains("private dreaming pass"));
        assert!(!DEFAULT_PROMPT.contains("precis"));

        let english = default_message(Language::English);
        assert!(english.contains("five"));
        assert!(english.ends_with("Write the five lines in English."));
        let chinese = default_message(Language::Chinese);
        assert!(chinese.ends_with("请用简体中文写出这五行。"));

        let custom = custom_message("  Remember the release checklist.  ", Language::Chinese);
        assert!(custom.starts_with("Remember the release checklist.\n\n"));
        assert!(custom.ends_with("请用简体中文写出这五行。"));
        assert!(custom_message("Remember the release checklist.", Language::English)
            .ends_with("Write the five lines in English."));
    }
}
