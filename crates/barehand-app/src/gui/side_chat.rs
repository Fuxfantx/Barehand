//! Temporary Side Chat workers and the text that replaces the composer placeholder.
//!
//! Each Side Chat message gets its own temporary transcript seeded from the main conversation at
//! the moment it is sent; it inherits no earlier Side Chat transcript or log. Its user input is
//! wrapped in `<sidechat>` tags. A message never becomes a Session and never writes into the main
//! transcript; only its progress and final reply, painted in that composer's placeholder, are
//! visible.

use std::collections::HashMap;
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

/// The UI owns text and cancellation, not the files the worker is still using.
#[derive(Default)]
pub struct Chat {
    pub scroll: f32,
    phase: Phase,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Working {
        progress: String,
        retry: Option<super::conversation::RetryInfo>,
        cancel: CancelToken,
        unconfirmed: String,
    },
    Finished(String, Tone),
}

impl Chat {
    pub fn begin_turn(&mut self, cancel: CancelToken, unconfirmed: String) {
        self.scroll = 0.0;
        self.phase = Phase::Working {
            progress: String::new(),
            retry: None,
            cancel,
            unconfirmed,
        };
    }

    pub fn apply_event(&mut self, event: AgentEvent) {
        let Phase::Working {
            progress,
            retry,
            unconfirmed,
            ..
        } = &mut self.phase
        else {
            return;
        };
        match event {
            AgentEvent::InputAccepted => *unconfirmed = String::new(),
            AgentEvent::ReasoningDelta { text } => {
                *retry = None;
                progress.push_str(&text);
            }
            AgentEvent::TurnStarted { .. }
            | AgentEvent::TextDelta { .. }
            | AgentEvent::ReasoningSummaryDelta { .. }
            | AgentEvent::OutputTokens { .. }
            | AgentEvent::ToolPreparing { .. } => *retry = None,
            AgentEvent::ToolCall { name, args, .. } => {
                *retry = None;
                if !progress.is_empty() && !progress.ends_with('\n') {
                    progress.push('\n');
                }
                progress.push_str("Running: ");
                progress.push_str(&crate::tool_description(&name, &args));
                progress.push('\n');
            }
            AgentEvent::Retrying {
                retry: attempt,
                started_at,
                delay_ms,
                message,
            } => {
                progress.clear();
                *retry = Some(super::conversation::RetryInfo::new(
                    attempt, started_at, delay_ms, message,
                ));
            }
            _ => {}
        }
    }

    /// Local setup failed before the agent accepted the message: return the original draft.
    pub fn finish(&mut self, outcome: TurnOutcome) -> Option<String> {
        self.scroll = 0.0;
        let (text, tone) = match outcome.status {
            TurnStatus::Replied => (
                if outcome.final_text.is_empty() {
                    "The side chat finished without a reply.".into()
                } else {
                    outcome.final_text
                },
                Tone::Reply,
            ),
            TurnStatus::Interrupted => (
                if outcome.final_text.is_empty() {
                    "The side chat stopped.".into()
                } else {
                    outcome.final_text
                },
                Tone::Progress,
            ),
            TurnStatus::Error | TurnStatus::ContextFull | TurnStatus::Refused => {
                let error = if outcome.summary.trim().is_empty() {
                    match outcome.status {
                        TurnStatus::ContextFull => "The side chat ran out of context.".to_owned(),
                        TurnStatus::Refused => "The model refused this side chat.".to_owned(),
                        _ => "The side chat failed.".to_owned(),
                    }
                } else {
                    outcome.summary
                };
                (error, Tone::Error)
            }
        };
        let previous = std::mem::replace(&mut self.phase, Phase::Finished(text, tone));
        if let Phase::Working { unconfirmed, .. } = previous
            && !unconfirmed.is_empty()
            && matches!(outcome.status, TurnStatus::Error | TurnStatus::Interrupted)
        {
            Some(unconfirmed)
        } else {
            None
        }
    }

    pub fn cancel(&self) {
        if let Phase::Working { cancel, .. } = &self.phase {
            cancel.cancel();
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self.phase, Phase::Working { .. })
    }

    pub fn awaiting_input(&self) -> bool {
        matches!(&self.phase, Phase::Working { unconfirmed, .. } if !unconfirmed.is_empty())
    }

    pub fn is_final(&self) -> bool {
        matches!(self.phase, Phase::Finished(..))
    }

    pub fn retry_note(&self, ctx: &Context, language: Language) -> Option<String> {
        match &self.phase {
            Phase::Working { retry: Some(retry), .. } => Some(retry.note(ctx, language)),
            _ => None,
        }
    }

    pub fn display(&self) -> Option<(&str, Tone)> {
        match &self.phase {
            Phase::Idle => None,
            Phase::Working { progress, .. } => {
                let progress = progress.trim_end_matches(['\r', '\n']);
                Some((if progress.is_empty() { START_TEXT } else { progress }, Tone::Progress))
            }
            Phase::Finished(text, tone) => Some((text, *tone)),
        }
    }
}

/// Other windows can be using this profile. Never remove the whole side-chat
/// tree, follow a junction, or infer that an inaccessible process is dead.
pub(super) fn clean_abandoned(parent: &Path) {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let regular_dir =
        |meta: &std::fs::Metadata| meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0;
    if !parent.symlink_metadata().is_ok_and(|meta| regular_dir(&meta)) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(parent) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, worker)) = name.to_str().and_then(|name| name.split_once('-')) else {
            continue;
        };
        let (Ok(pid), Ok(_)) = (pid.parse::<u32>(), worker.parse::<u64>()) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else { continue };
        if regular_dir(&meta) && barehand_platform::instance_cap::temporary_owner_gone(pid) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The directory belongs to a single worker, including while it unwinds or loses its UI.
pub(super) struct Workspace(PathBuf);

impl Workspace {
    pub(super) fn create(dir: PathBuf) -> std::io::Result<Self> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir(&dir)?;
        Ok(Self(dir))
    }

    pub(super) fn resolve_cwd(&self, desired: PathBuf) -> std::io::Result<PathBuf> {
        // Only a blank, project-less conversation has no working folder. Running the tool in
        // throwaway storage when an explicit project is offline would silently lose its edits.
        if !desired.as_os_str().is_empty() {
            if !desired.metadata()?.is_dir() {
                return Err(std::io::ErrorKind::NotADirectory.into());
            }
            return Ok(desired);
        }
        let fallback = self.0.join("workspace");
        std::fs::create_dir(&fallback)?;
        Ok(fallback)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Wrap one user block for a Side Chat. The tag is what tells the model which messages belong to
/// the side lane when the temporary transcript starts from the main conversation.
pub fn wrap_user_input(text: &str) -> String {
    format!("<sidechat>\n{}\n</sidechat>", text.trim())
}

/// Copy the main transcript into a temporary Side Chat transcript, dropping unmatched tool calls
/// and outputs so a Side Chat can start while the main turn is between a model call and its tools.
pub fn seed_context(source: &Path, target: &Path) -> Result<bool, String> {
    if source == target {
        return Err("The side chat needs its own transcript.".into());
    }
    let mut document = match transcript::load(source) {
        Ok(document) => document,
        Err(barehand_core::Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::remove_file(target) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
            return Ok(false);
        }
        Err(error) => return Err(error.to_string()),
    };
    // Pair each result with one preceding call. A reused ID must not keep an unmatched
    // later call, and a result preceding its call cannot make that call complete.
    let mut keep = vec![true; document.items.len()];
    let mut pending = HashMap::new();
    for (index, item) in document.items.iter().enumerate() {
        let kind = item.get("type").and_then(Value::as_str);
        if !matches!(kind, Some("function_call" | "function_call_output")) {
            continue;
        }
        keep[index] = false;
        let Some(id) = item.get("call_id").and_then(Value::as_str).filter(|id| !id.is_empty()) else {
            continue;
        };
        if kind == Some("function_call") {
            pending.entry(id).or_insert(index);
        } else if let Some(call) = pending.remove(id) {
            keep[call] = true;
            keep[index] = true;
        }
    }
    let mut keep = keep.into_iter();
    document.items.retain(|_| keep.next().unwrap());
    transcript::save(target, &document).map_err(|error| error.to_string())?;
    Ok(true)
}

/// Lay out placeholder text with only bold, italic and inline-code Markdown active. The composer's
/// real placeholder and Side Chat both use this function, so replacing the placeholder with a Side
/// Chat lane never introduces a second style.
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
        let mut chat = Chat::default();
        chat.begin_turn(CancelToken::new(), String::new());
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
        chat.begin_turn(CancelToken::new(), String::new());
        assert_eq!(chat.display(), Some((START_TEXT, Tone::Progress)));
        assert!(chat.is_running());
    }

    #[test]
    fn retry_note_is_live_only_until_side_chat_resumes() {
        let mut chat = Chat::default();
        chat.begin_turn(CancelToken::new(), String::new());
        chat.apply_event(AgentEvent::Retrying {
            started_at: std::time::Instant::now(),
            retry: 1,
            delay_ms: 0,
            message: "Busy".into(),
        });
        let ctx = Context::default();
        assert_eq!(
            chat.retry_note(&ctx, Language::English).as_deref(),
            Some("Retrying now — Busy")
        );
        chat.apply_event(AgentEvent::TextDelta { text: "ok".into() });
        assert!(chat.retry_note(&ctx, Language::English).is_none());
    }

    #[test]
    fn the_placeholder_streams_reasoning_and_tool_descriptions_only() {
        let mut chat = Chat::default();
        assert!(chat.display().is_none());
        chat.begin_turn(CancelToken::new(), String::new());
        assert_eq!(chat.display(), Some((START_TEXT, Tone::Progress)));
        chat.apply_event(AgentEvent::ReasoningDelta {
            text: "looks useful".into(),
        });
        chat.apply_event(AgentEvent::ToolCall {
            started_at: std::time::Instant::now(),
            id: "call".into(),
            name: "shell".into(),
            arguments: "{}".into(),
            args: json!({"description": "Inspect the files", "command": "ls"}),
        });
        chat.apply_event(AgentEvent::ToolOutput {
            replace_from: None,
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
    fn failed_setup_returns_only_unaccepted_input_and_cancellation_reaches_the_worker() {
        let mut chat = Chat::default();
        let error = || TurnOutcome {
            status: TurnStatus::Error,
            summary: "bad source".into(),
            final_text: String::new(),
            model_calls: 0,
        };
        let cancel = CancelToken::new();
        chat.begin_turn(cancel.clone(), "keep me".into());
        chat.cancel();
        assert!(cancel.is_cancelled());
        assert_eq!(chat.finish(error()).as_deref(), Some("keep me"));
        chat.begin_turn(CancelToken::new(), "sent".into());
        chat.apply_event(AgentEvent::InputAccepted);
        assert_eq!(chat.finish(error()), None);
        assert_eq!(chat.display(), Some(("bad source", Tone::Error)));
    }

    #[test]
    fn startup_cleanup_leaves_live_and_unrecognized_workspaces_alone() {
        let session = crate::test_support::TempSession::new();
        let parent = &session.files.dir;
        let live = parent.join(format!("{}-1", std::process::id()));
        let unknown = parent.join("unrecognized");
        let gone = parent.join("4294967295-12");
        for path in [&live, &unknown, &gone] {
            std::fs::create_dir(path).unwrap();
        }
        clean_abandoned(parent);
        assert!(live.is_dir() && unknown.is_dir());
        assert!(!gone.exists());
    }

    #[test]
    fn workspace_cleanup_is_scoped_to_its_owner() {
        let session = crate::test_support::TempSession::new();
        let root = &session.files.dir;
        let dir = root.join("side-chat").join("worker");
        let workspace = Workspace::create(dir.clone()).unwrap();
        assert!(Workspace::create(dir.clone()).is_err());
        assert_eq!(workspace.resolve_cwd(root.clone()).unwrap(), *root);
        assert!(workspace.resolve_cwd(root.join("missing")).is_err());
        assert!(!root.join("missing").exists());
        assert!(workspace.resolve_cwd(PathBuf::new()).unwrap().is_dir());
        drop(workspace);
        assert!(!dir.exists() && root.exists());
    }

    #[test]
    fn context_copy_drops_incomplete_tool_calls() {
        let root = crate::test_support::temp_dir("side-chat-seed");
        let source = root.join("main.json");
        let target = root.join("side.json");
        let document = TranscriptDocument::new(vec![
            json!({"type": "message", "role": "system", "content": "prompt"}),
            json!({"type": "message", "role": "user", "content": "hello"}),
            json!({"type": "function_call", "call_id": "done", "name": "shell", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "done", "output": "ok"}),
            json!({"type": "function_call", "call_id": "pending", "name": "shell", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "orphan", "output": "lost"}),
            json!({"type": "function_call", "call_id": "orphan"}),
            json!({"type": "function_call", "call_id": "done"}),
        ]);
        transcript::save(&source, &document).unwrap();
        assert!(seed_context(&source, &source).is_err());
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
        assert!(
            custom_message("Remember the release checklist.", Language::English)
                .ends_with("Write the five lines in English.")
        );
    }
}
