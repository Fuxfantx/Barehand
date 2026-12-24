//! Markdown and HTML exports of a conversation from its journal.
//!
//! The journal is the display source, so the export includes commands, outputs, context edits and
//! failures even when the model later removed them from its own transcript. The HTML companion is a
//! self-contained file: assistant Markdown is rendered with pulldown-cmark, user text and raw HTML
//! are escaped, and stored images are embedded as data URLs.

use std::path::{Component, Path};
use std::str::Lines;

use barehand_core::paths::is_safe_component;
use barehand_core::session::{
    JournalEvent, RunState, SessionFiles, SessionMeta, load_run_state, visit_journal,
};
use barehand_core::time::now_unix;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
use serde_json::Value;

use crate::math_render::{prepare_markdown, render_formula, restore_code_dollars};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Markdown,
    Html,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Self::Markdown => "Markdown",
            Self::Html => "HTML",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Html => "html",
        }
    }
}

/// Render the requested export of the journal.
///
/// The journal is read once and written into one output string as it goes, so a long conversation
/// costs one journal read and one result string rather than a journal-sized event list plus a
/// second string per entry that is joined at the end.
pub fn render_session(
    meta: &SessionMeta,
    files: &SessionFiles,
    format: Format,
) -> Result<String, String> {
    let run = load_run_state(files).unwrap_or_default();
    let mut writer = Writer {
        meta,
        files,
        run,
        out: String::new(),
        kind: match format {
            Format::Markdown => Kind::Markdown,
            Format::Html => Kind::Html,
        },
        pending: None,
        console: false,
        tool_calls: 0,
        edits: 0,
    };
    visit_journal(files, |event| writer.event(event));
    Ok(writer.finish())
}

/// The user's own message without the one-time environment block.
fn user_text(text: &str) -> &str {
    let text = match text.strip_prefix("<context>") {
        Some(rest) => rest
            .split_once("</context>")
            .map_or("", |(_, after)| after),
        None => text,
    };
    text.trim()
}

/// The shell command of a tool call, or an empty string.
fn tool_command(args: &Value) -> &str {
    args.get("command").and_then(Value::as_str).unwrap_or("")
}

/// The command output file's text, when the journal row points at a readable file in this session.
fn output_file(files: &SessionFiles, output_path: Option<&str>) -> Option<String> {
    let relative = output_path?;
    let path = Path::new(relative);
    let safe = !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if !safe {
        return None;
    }
    std::fs::read_to_string(files.dir.join(path)).ok()
}

/// The output without the `$ command` line a capture file starts with.
fn strip_command_prefix(text: &str) -> &str {
    match text.strip_prefix("$ ") {
        Some(rest) => rest.split_once('\n').map_or("", |(_, output)| output),
        None => text,
    }
}

/// Walk a block from its first line to its last, skipping the middle when it is long.
///
/// Lines are produced one at a time, so a long command output never becomes a second string.
struct Clipped<'a> {
    lines: Lines<'a>,
    /// Lines still to show: the visible head and the visible tail.
    keep: usize,
    total: usize,
    shown: usize,
}

impl<'a> Clipped<'a> {
    fn new(text: &'a str, max: usize) -> Self {
        let total = if text.is_empty() {
            0
        } else {
            text.trim_end_matches(['\r', '\n']).split('\n').count()
        };
        Self {
            lines: text.lines(),
            keep: total.min(max),
            total,
            shown: 0,
        }
    }

    fn omitted(&self) -> usize {
        self.total - self.keep
    }
}

impl<'a> Iterator for Clipped<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        if self.shown == self.keep {
            return None;
        }
        // Once the head is spent, jump over the omitted middle to the tail.
        let line = if self.shown == self.keep / 2 && self.omitted() > 0 {
            self.lines.nth(self.omitted())
        } else {
            self.lines.next()
        };
        self.shown += 1;
        line
    }
}

fn omission(omitted: usize) -> String {
    format!("… {omitted} lines …")
}

/// A tool's arguments and metadata: the shell command, or another tool's JSON.
fn tool_label(args: &Value, shell: bool) -> String {
    match (shell, tool_command(args)) {
        (true, command) if !command.is_empty() => command.to_owned(),
        _ => serde_json::to_string(args).unwrap_or_default(),
    }
}

/// Write one HTML tool entry; its body is produced while writing and never retained.
fn write_tool(out: &mut String, pending: &PendingTool, outcome: Option<&ToolOutcome>, files: &SessionFiles) {
    let shell = pending.tool == "shell";
    let command = tool_command(&pending.args);
    let arg = tool_label(&pending.args, shell);
    let (side, bad) = tool_side(outcome);
    out.push_str(if bad {
        "<div class=\"entry\"><details class=\"tool bad\"><summary><span class=\"dot\">●</span><span class=\"name\">"
    } else {
        "<div class=\"entry\"><details class=\"tool\"><summary><span class=\"dot\">●</span><span class=\"name\">"
    });
    out.push_str(&esc(if shell { "Shell" } else { pending.tool.as_str() }));
    out.push_str("</span><span class=\"arg\">");
    esc_into(out, arg.lines().next().unwrap_or(""));
    out.push_str("</span><span class=\"side\">");
    esc_into(out, &side);
    out.push_str("</span></summary><div class=\"body\">");
    if shell && !command.is_empty() {
        out.push_str("<pre class=\"out\"><code>$ ");
        esc_into(out, command);
        out.push_str("</code></pre>");
    }
    if let Some(outcome) = outcome {
        if !shell {
            let text = outcome.result.trim_end_matches(['\r', '\n']);
            if !text.is_empty() {
                out.push_str("<pre class=\"out\">");
                esc_into(out, text);
                out.push_str("</pre>");
            }
        } else {
            let file = output_file(files, outcome.output_path.as_deref());
            let output = strip_command_prefix(file.as_deref().unwrap_or(&outcome.result));
            let mut clipped = Clipped::new(output, 400);
            if clipped.total > 0 {
                out.push_str("<pre class=\"out\">");
                if clipped.omitted() > 0 {
                    esc_into(out, &omission(clipped.omitted()));
                    out.push('\n');
                }
                for line in clipped.by_ref() {
                    esc_into(out, line);
                    out.push('\n');
                }
                out.pop();
                out.push_str("</pre>");
            }
        }
    }
    out.push_str("</div></details></div>");
}

fn tool_side(outcome: Option<&ToolOutcome>) -> (String, bool) {
    let Some(outcome) = outcome else {
        return ("interrupted".to_owned(), true);
    };
    let mut side = if outcome.killed {
        "killed".to_owned()
    } else if let Some(code) = outcome.exit_code {
        format!("exit {code}")
    } else {
        "done".to_owned()
    };
    if outcome.duration > 0.0 {
        side.push_str(&format!(" · {:.1}s", outcome.duration));
    }
    let bad = outcome.killed || outcome.exit_code.is_some_and(|code| code != 0);
    (side, bad)
}

fn markdown_html(text: &str) -> String {
    let normalized = prepare_markdown(text);
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_MATH);
    let mut rendered = String::new();
    html::push_html(
        &mut rendered,
        Parser::new_ext(&normalized, options).map(|event| match event {
            Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
            Event::InlineMath(source) => Event::Html(math_html(&source, false).into()),
            Event::DisplayMath(source) => Event::Html(math_html(&source, true).into()),
            Event::Code(code) => Event::Code(restore_code_dollars(&code).into()),
            // Images come from the session's own folder, written by the exporter below.
            Event::Start(Tag::Image { .. }) | Event::End(TagEnd::Image) => Event::Text("".into()),
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) => Event::Start(Tag::Link {
                link_type,
                dest_url: if safe_link(&dest_url) {
                    dest_url
                } else {
                    "#".into()
                },
                title,
                id,
            }),
            other => other,
        }),
    );
    rendered
}

const EXPORT_MATH_FONT_PX: f32 = 15.0;
const EXPORT_MATH_SCALE: f32 = 2.0;
const EXPORT_MATH_LIGHT: [u8; 3] = [0x1f, 0x23, 0x28];
const EXPORT_MATH_DARK: [u8; 3] = [0xe6, 0xed, 0xf3];
const EXPORT_MATH_MAX_EDGE: f32 = 4096.0;
const MAX_EMBEDDED_IMAGE: usize = 8_000_000;

/// One formula as a light and a dark image, so the page follows the reader's theme without a
/// second export.
fn math_html(source: &str, display: bool) -> String {
    let source = source.trim();
    if source.is_empty() {
        return String::new();
    }
    let size = EXPORT_MATH_FONT_PX * if display { 1.15 } else { 1.06 };
    let render = |color| render_formula(source, display, size, color, EXPORT_MATH_SCALE, EXPORT_MATH_MAX_EDGE);
    let (Some(light), Some(dark)) = (render(EXPORT_MATH_LIGHT), render(EXPORT_MATH_DARK)) else {
        return math_fallback(source, display);
    };
    let style = if display {
        format!("width:{:.3}em", light.width / EXPORT_MATH_FONT_PX)
    } else {
        format!(
            "width:{:.3}em;height:{:.3}em;vertical-align:-{:.3}em",
            light.width / EXPORT_MATH_FONT_PX,
            (light.height + light.depth) / EXPORT_MATH_FONT_PX,
            light.depth / EXPORT_MATH_FONT_PX
        )
    };
    let class = if display {
        "math math-display"
    } else {
        "math math-inline"
    };
    let mut out = String::with_capacity(800 + style.len() + source.len() * 2);
    for (img_class, png) in [("math-light", &light.png), ("math-dark", &dark.png)] {
        out.push_str("<span class=\"");
        out.push_str(class);
        out.push_str("\" role=\"img\" aria-label=\"");
        esc_into(&mut out, source);
        out.push_str("\" title=\"");
        esc_into(&mut out, source);
        out.push_str("\"><img class=\"");
        out.push_str(img_class);
        out.push_str("\" src=\"data:image/png;base64,");
        base64_into(&mut out, png);
        out.push_str("\" alt=\"\" style=\"");
        out.push_str(&style);
        out.push_str("\"></span>");
    }
    out
}

fn math_fallback(source: &str, display: bool) -> String {
    let source = esc(source);
    if display {
        format!("<span class=\"math-display math-error\"><code>{source}</code></span>")
    } else {
        format!("<code class=\"math-error\">{source}</code>")
    }
}

fn base64_into(out: &mut String, data: &[u8]) {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    out.reserve(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied();
        let c = chunk.get(2).copied();
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 0x03) << 4) | (b.unwrap_or(0) >> 4)) as usize] as char);
        match b {
            Some(b) => out.push(TABLE[(((b & 0x0f) << 2) | (c.unwrap_or(0) >> 6)) as usize] as char),
            None => out.push('='),
        }
        match c {
            Some(c) => out.push(TABLE[(c & 0x3f) as usize] as char),
            None => out.push('='),
        }
    }
}

fn image_mime(name: &str) -> &'static str {
    match Path::new(name).extension().and_then(|extension| extension.to_str()) {
        Some(tag) if tag.eq_ignore_ascii_case("jpg") || tag.eq_ignore_ascii_case("jpeg") => "image/jpeg",
        Some(tag) if tag.eq_ignore_ascii_case("gif") => "image/gif",
        Some(tag) if tag.eq_ignore_ascii_case("webp") => "image/webp",
        _ => "image/png",
    }
}

fn push_image_tag(out: &mut String, files: &SessionFiles, name: &str) {
    if !is_safe_component(name) {
        return;
    }
    let Ok(data) = std::fs::read(files.images().join(name)) else {
        return;
    };
    if data.len() > MAX_EMBEDDED_IMAGE {
        return;
    }
    out.push_str("<img class=\"att\" alt=\"");
    esc_into(out, name);
    out.push_str("\" src=\"data:");
    out.push_str(image_mime(name));
    out.push_str(";base64,");
    base64_into(out, &data);
    out.push_str("\">");
}

#[derive(Clone, Debug)]
struct PendingTool {
    id: String,
    tool: String,
    args: Value,
}

#[derive(Clone, Debug)]
struct ToolOutcome {
    exit_code: Option<i32>,
    killed: bool,
    duration: f64,
    output_path: Option<String>,
    result: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Markdown,
    Html,
}

/// A journal written out one event at a time into exactly one output string, as Markdown or HTML.
struct Writer<'a> {
    meta: &'a SessionMeta,
    files: &'a SessionFiles,
    run: RunState,
    out: String,
    kind: Kind,
    pending: Option<PendingTool>,
    /// The Markdown export's open shell block.
    console: bool,
    tool_calls: u64,
    edits: u64,
}

impl<'a> Writer<'a> {
    fn event(&mut self, event: JournalEvent) {
        match &event {
            JournalEvent::ToolCall { tool, .. } if tool == "shell" => self.tool_calls += 1,
            JournalEvent::ToolCall { .. } => {}
            JournalEvent::Edit { .. } => self.edits += 1,
            _ => {}
        }
        match self.kind {
            Kind::Markdown => self.markdown_event(&event),
            Kind::Html => self.html_event(event),
        }
    }

    fn nl(&mut self) {
        self.out.push('\n');
    }

    fn markdown_event(&mut self, event: &JournalEvent) {
        const FENCE: &str = "````";
        if self.console
            && matches!(
                event,
                JournalEvent::User { .. }
                    | JournalEvent::Assistant { .. }
                    | JournalEvent::Reasoning { .. }
                    | JournalEvent::Note { .. }
                    | JournalEvent::ToolCall { .. }
                    | JournalEvent::Edit { .. }
                    | JournalEvent::Interrupt { .. }
                    | JournalEvent::Refusal { .. }
                    | JournalEvent::TurnEnd { .. }
            )
        {
            self.out.push_str(FENCE);
            self.nl();
            self.nl();
            self.console = false;
        }
        match event {
            JournalEvent::User { text, queued, .. } => {
                self.out.push_str(if *queued {
                    "## You (queued while the model worked)"
                } else {
                    "## You"
                });
                self.nl();
                self.nl();
                self.out.push_str(user_text(text));
                self.nl();
                self.nl();
            }
            JournalEvent::Assistant { text, .. } => {
                if !text.trim().is_empty() {
                    self.out.push_str("## Model");
                    self.nl();
                    self.nl();
                    self.out.push_str(text);
                    self.nl();
                    self.nl();
                }
            }
            JournalEvent::Note { .. } | JournalEvent::Reasoning { .. } => {}
            JournalEvent::ToolCall { tool, args, .. } => {
                if tool == "shell" {
                    self.out.push_str(FENCE);
                    self.out.push_str("console\n$ ");
                    self.out.push_str(&tool_label(args, true));
                    self.nl();
                    self.console = true;
                } else {
                    self.out.push('`');
                    self.out.push_str(tool);
                    self.out.push_str("` ");
                    self.out.push_str(&tool_label(args, false));
                    self.nl();
                    self.nl();
                }
            }
            JournalEvent::ToolResult {
                tool,
                exit_code,
                killed,
                duration_s,
                output_path,
                result,
                ..
            } => {
                if tool != "shell" {
                    return;
                }
                if !self.console {
                    self.out.push_str(FENCE);
                    self.out.push_str("console\n");
                }
                let file = output_file(self.files, output_path.as_deref());
                let output = strip_command_prefix(file.as_deref().unwrap_or(result));
                let mut clipped = Clipped::new(output, 60);
                if clipped.omitted() > 0 {
                    self.out.push_str(&omission(clipped.omitted()));
                    self.nl();
                }
                for line in clipped.by_ref() {
                    self.out.push_str(line);
                    self.nl();
                }
                let status = if *killed {
                    "killed".to_owned()
                } else if let Some(code) = exit_code {
                    format!("exit {code}")
                } else {
                    "stopped".to_owned()
                };
                self.out.push_str(&format!("[{status}, {duration_s:.1}s]\n"));
                self.out.push_str(FENCE);
                self.nl();
                self.nl();
                self.console = false;
            }
            JournalEvent::Edit {
                items_before,
                items_after,
                tokens_before,
                tokens_after,
                ..
            } => {
                self.out.push_str(&format!(
                    "> ↺ The model edited the context: {items_before} → {items_after} items ({tokens_before} → {tokens_after} tokens)"
                ));
                self.nl();
                self.nl();
            }
            JournalEvent::Interrupt { .. } => {
                self.out.push_str("> ⏹ interrupted");
                self.nl();
                self.nl();
            }
            JournalEvent::Refusal { details, .. } => {
                self.out.push_str("> The model declined to continue");
                if !details.trim().is_empty() {
                    self.out.push_str(": ");
                    self.out.push_str(details);
                }
                self.nl();
                self.nl();
            }
            JournalEvent::TurnEnd { status, summary, .. } => {
                if status == "error" {
                    self.out.push_str("> Turn failed: ");
                    self.out.push_str(if summary.trim().is_empty() {
                        "The turn failed."
                    } else {
                        summary.trim()
                    });
                    self.nl();
                    self.nl();
                } else if status == "context_full" {
                    self.out.push_str("> The conversation no longer fits the model's context window.");
                    self.nl();
                    self.nl();
                }
            }
            JournalEvent::Step { .. } | JournalEvent::Changes { .. } => {}
        }
    }

    fn html_event(&mut self, event: JournalEvent) {
        match event {
            JournalEvent::ToolCall { id, tool, args, .. } => {
                self.flush_pending();
                self.pending = Some(PendingTool { id, tool, args });
            }
            JournalEvent::ToolResult {
                id,
                tool,
                exit_code,
                killed,
                duration_s,
                output_path,
                result,
                ..
            } => {
                let outcome = ToolOutcome {
                    exit_code,
                    killed,
                    duration: duration_s,
                    output_path,
                    result,
                };
                let answered = matches!(&self.pending, Some(pending) if pending.id == id);
                if let Some(pending) = self.pending.take() {
                    write_tool(&mut self.out, &pending, answered.then_some(&outcome), self.files);
                }
                if !answered {
                    let pending = PendingTool {
                        id,
                        tool,
                        args: Value::Null,
                    };
                    write_tool(&mut self.out, &pending, Some(&outcome), self.files);
                }
                self.nl();
            }
            other => {
                self.flush_pending();
                self.html_message(other);
            }
        }
    }

    fn flush_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            write_tool(&mut self.out, &pending, None, self.files);
            self.nl();
        }
    }

    /// User messages, model replies and notes; tool events never reach it.
    fn html_message(&mut self, event: JournalEvent) {
        match event {
            JournalEvent::User { text, images, queued, .. } => {
                let label = if queued {
                    "You · sent while the model worked"
                } else {
                    "You"
                };
                self.out.push_str("<div class=\"entry\"><div class=\"label\">");
                self.out.push_str(label);
                self.out.push_str("</div><div class=\"you\">");
                esc_into(&mut self.out, user_text(&text));
                self.out.push_str("</div>");
                for name in &images {
                    push_image_tag(&mut self.out, self.files, name);
                }
                self.out.push_str("</div>");
            }
            JournalEvent::Assistant { text, .. } => {
                let rendered = markdown_html(&text);
                if !rendered.trim().is_empty() {
                    self.out.push_str("<div class=\"entry reply\">");
                    self.out.push_str(&rendered);
                    self.out.push_str("</div>");
                }
            }
            JournalEvent::Edit {
                items_before,
                items_after,
                tokens_before,
                tokens_after,
                ..
            } => {
                self.out.push_str(&format!(
                    "<div class=\"note\">✂ The model edited its context: {items_before} → {items_after} items ({tokens_before} → {tokens_after} tokens)</div>"
                ));
            }
            JournalEvent::Interrupt { .. } => {
                self.out.push_str("<div class=\"note\">Interrupted</div>");
            }
            JournalEvent::Refusal { details, .. } => {
                self.out.push_str("<div class=\"note\">The model declined to continue");
                if !details.trim().is_empty() {
                    self.out.push_str(": ");
                    esc_into(&mut self.out, details.trim());
                }
                self.out.push_str("</div>");
            }
            JournalEvent::TurnEnd { status, summary, .. } => {
                if status == "error" {
                    self.out.push_str("<div class=\"note\">The turn failed");
                    if summary.trim().is_empty() {
                        self.out.push('.');
                    } else {
                        self.out.push_str(": ");
                        esc_into(&mut self.out, summary.trim());
                    }
                } else if status == "context_full" {
                    self.out.push_str("<div class=\"note\">The conversation no longer fits the model's context window.");
                } else {
                    return;
                }
                self.out.push_str("</div>");
            }
            _ => return,
        }
        self.nl();
    }

    fn finish(mut self) -> String {
        match self.kind {
            Kind::Markdown => {
                if self.console {
                    self.out.push_str("````");
                    self.nl();
                    self.nl();
                }
                self.out.push_str("---");
                self.nl();
                self.nl();
                let footer = format!(
                    "{} model calls · {} tool calls · input {} tokens ({} cached) · output {}",
                    self.run.turns,
                    self.tool_calls,
                    format_count(self.run.input_tokens),
                    percent(self.run.cached_tokens, self.run.input_tokens, "0%"),
                    format_count(self.run.output_tokens),
                );
                self.out.push_str(&footer);
                self.nl();
                let header = format!(
                    "# {}\n\nBarehand session `{}` · {} · {} · started {}\n\n",
                    export_title(self.meta),
                    self.meta.id,
                    self.meta.cwd,
                    model_line(self.meta),
                    self.meta.created
                );
                self.out.insert_str(0, &header);
                self.out
            }
            Kind::Html => self.html_finish(),
        }
    }

    fn html_finish(self) -> String {
        let title = esc(&export_title(self.meta));
        let now = now_unix();
        let stats = [
            ("Model calls", self.run.turns.to_string()),
            ("Tool calls", self.tool_calls.to_string()),
            ("Input tokens", format_count(self.run.input_tokens)),
            ("Cached", percent(self.run.cached_tokens, self.run.input_tokens, "–")),
            ("Output tokens", format_count(self.run.output_tokens)),
            ("Context edits", self.edits.to_string()),
        ];
        let mut head = format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{title} · Barehand</title><style>{CSS}</style></head><body><main><header><h1>{title}</h1><div class=\"meta\">",
        );
        esc_into(&mut head, &model_line(self.meta));
        head.push_str(" · ");
        esc_into(&mut head, &self.meta.cwd);
        head.push_str(" · started ");
        esc_into(&mut head, &self.meta.created);
        head.push_str("</div></header><div class=\"stats\">");
        for (label, value) in stats {
            head.push_str("<div class=\"stat\"><b>");
            esc_into(&mut head, &value);
            head.push_str("</b>");
            esc_into(&mut head, label);
            head.push_str("</div>");
        }
        head.push_str("</div>\n");
        // The finished entries are moved into the head instead of copied into a new string.
        head.push_str(&self.out);
        head.push_str("\n<footer>Exported from Barehand ");
        esc_into(&mut head, env!("CARGO_PKG_VERSION"));
        head.push_str(" on ");
        esc_into(&mut head, &barehand_platform::system::local_datetime(now));
        head.push_str(" · session ");
        esc_into(&mut head, &self.meta.id);
        head.push_str("</footer></main></body></html>\n");
        head
    }
}

fn model_line(meta: &SessionMeta) -> String {
    match (meta.provider.as_deref(), meta.model.as_deref()) {
        (Some(provider), Some(model)) => format!("{provider} {model}"),
        (Some(provider), None) => provider.to_owned(),
        (None, Some(model)) => model.to_owned(),
        (None, None) => "model".to_owned(),
    }
}

fn export_title(meta: &SessionMeta) -> String {
    if meta.title.trim().is_empty() {
        meta.id.clone()
    } else {
        meta.title.clone()
    }
}

fn percent(part: u64, whole: u64, empty: &str) -> String {
    match whole {
        0 => empty.to_owned(),
        whole => format!("{}%", part * 100 / whole),
    }
}

fn format_count(value: u64) -> String {
    let text = value.to_string();
    let mut out = String::with_capacity(text.len() + text.len() / 3);
    for (index, ch) in text.chars().enumerate() {
        if index > 0 && (text.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Write escaped HTML text into `out`, so a long block never becomes an intermediate string.
fn esc_into(out: &mut String, text: &str) {
    let mut last = 0;
    for (index, byte) in text.bytes().enumerate() {
        let replacement = match byte {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#39;",
            _ => continue,
        };
        out.push_str(&text[last..index]);
        out.push_str(replacement);
        last = index + 1;
    }
    out.push_str(&text[last..]);
}

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    esc_into(&mut out, text);
    out
}

fn safe_link(url: &str) -> bool {
    let url = url.trim();
    if url.starts_with(['#', '/']) || url.starts_with("./") || url.starts_with("../") {
        return true;
    }
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || !lower.contains(':')
}

const CSS: &str = r#"
:root { --bg:#ffffff; --fg:#1f2328; --dim:#6e7781; --card:#f6f8fa; --line:#d8dee4; --accent:#0e8a7e; --ok:#1a7f37;
  --err:#cf222e; --add:#dafbe1; --del:#ffebe9; --code:#eff1f3; --you:#eef6f5; }
@media (prefers-color-scheme: dark) { :root { --bg:#0d1117; --fg:#e6edf3; --dim:#8b949e; --card:#161b22; --line:#30363d;
  --accent:#4fd1c5; --ok:#4eba65; --err:#ff6b6b; --add:#12301d; --del:#3d1a20; --code:#1f242c; --you:#122624; } }
* { box-sizing:border-box; }
body { margin:0; background:var(--bg); color:var(--fg); font:15px/1.6 -apple-system,BlinkMacSystemFont,"Segoe UI",
  Helvetica,Arial,sans-serif; }
main { max-width:880px; margin:0 auto; padding:40px 20px 80px; }
header h1 { font-size:24px; line-height:1.3; margin:0 0 8px; }
.meta { color:var(--dim); font-size:13px; }
.stats { display:flex; flex-wrap:wrap; gap:8px; margin:16px 0 32px; }
.stat { background:var(--card); border:1px solid var(--line); border-radius:8px; padding:6px 12px; font-size:13px; }
.stat b { display:block; font-size:16px; }
.entry { margin:18px 0; }
.you { background:var(--you); border-left:3px solid var(--accent); border-radius:6px; padding:10px 14px;
  white-space:pre-wrap; overflow-wrap:anywhere; }
.label { font-size:12px; color:var(--dim); text-transform:uppercase; letter-spacing:.04em; margin-bottom:4px; }
.reply > :first-child { margin-top:0; } .reply > :last-child { margin-bottom:0; }
.reply pre, pre.out { background:var(--code); border-radius:6px; padding:10px 12px; overflow-x:auto; font-size:13px;
  line-height:1.45; }
code { font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace; font-size:.92em; }
.reply :not(pre) > code { background:var(--code); padding:1px 5px; border-radius:4px; }
.reply table { border-collapse:collapse; } .reply td, .reply th { border:1px solid var(--line); padding:4px 10px; }
.math .math-dark { display:none; }
.math-inline img { display:inline-block; }
.math-display { display:block; text-align:center; margin:16px 0; }
.math-display img { display:inline-block; max-width:100%; height:auto; }
@media (prefers-color-scheme: dark) { .math .math-light { display:none; } .math .math-dark { display:inline-block; } }
details.tool { border:1px solid var(--line); border-radius:8px; background:var(--card); }
details.tool > summary { cursor:pointer; padding:8px 12px; list-style:none; display:flex; gap:8px; align-items:baseline;
  font-size:14px; }
details.tool > summary::-webkit-details-marker { display:none; }
details.tool[open] > summary { border-bottom:1px solid var(--line); }
.dot { color:var(--ok); } .bad .dot { color:var(--err); }
.name { font-weight:600; } .arg { font-family:ui-monospace,Menlo,monospace; font-size:13px; overflow:hidden;
  text-overflow:ellipsis; white-space:nowrap; flex:1; min-width:0; } .side { color:var(--dim); font-size:12px; white-space:nowrap; }
details.tool .body { padding:4px 12px 12px; }
pre.out { margin:8px 0 0; white-space:pre-wrap; overflow-wrap:anywhere; }
.note { color:var(--dim); font-size:13px; text-align:center; margin:22px 0; }
.note::before, .note::after { content:"—"; margin:0 8px; color:var(--line); }
img.att { max-width:100%; border-radius:6px; border:1px solid var(--line); margin-top:8px; display:block; }
footer { color:var(--dim); font-size:12px; margin-top:48px; text-align:center; }
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::session::append_journal;
    use barehand_core::session::save_run_state;
    use crate::test_support::TempSession;

    #[test]
    fn markdown_export_includes_messages_commands_outputs_and_stats() {
        let session = TempSession::new();
        let files = &session.files;
        for event in [
            JournalEvent::User {
                text: "<context>\nignored\n</context>\nhello".into(),
                images: vec!["0001.png".into()],
                audio: Vec::new(),
                queued: false,
                ts: 1.0,
            },
            JournalEvent::Assistant {
                text: "Hi **there**".into(),
                ts: 2.0,
            },
            JournalEvent::ToolCall {
                id: "call_1".into(),
                tool: "shell".into(),
                args: serde_json::json!({"command": "echo hi"}),
                ts: 3.0,
            },
            JournalEvent::ToolResult {
                id: "call_1".into(),
                tool: "shell".into(),
                exit_code: Some(0),
                killed: false,
                duration_s: 0.2,
                chars: 3,
                output_path: Some("log/outputs/t001_c01.txt".into()),
                result: "hi\n".into(),
                ts: 4.0,
            },
            JournalEvent::TurnEnd {
                status: "replied".into(),
                summary: String::new(),
                ts: 5.0,
            },
        ] {
            append_journal(files, &event).unwrap();
        }
        std::fs::write(
            files.outputs().join("t001_c01.txt"),
            "$ echo hi\nhi from file\n",
        )
        .unwrap();
        save_run_state(
            files,
            &RunState {
                turns: 2,
                turn_number: 1,
                input_tokens: 1234,
                cached_tokens: 617,
                output_tokens: 99,
                ..RunState::default()
            },
        )
        .unwrap();
        let meta = SessionMeta {
            id: "s_test".into(),
            title: "Export test".into(),
            cwd: "C:\\work".into(),
            provider: Some("provider".into()),
            model: Some("model".into()),
            ..SessionMeta::default()
        };
        let text = render_session(&meta, files, Format::Markdown).unwrap();
        assert!(text.starts_with("# Export test"));
        assert!(text.contains("Barehand session `s_test` · C:\\work · provider model"));
        assert!(text.contains("## You\n\nhello"));
        assert!(!text.contains("ignored"));
        assert!(text.contains("## Model\n\nHi **there**"));
        assert!(text.contains("````console\n$ echo hi"));
        assert!(text.contains("hi from file"));
        assert!(text.contains("[exit 0, 0.2s]"));
        assert!(text.contains("2 model calls · 1 tool calls · input 1,234 tokens (50% cached) · output 99"));
    }

    #[test]
    fn rewind_excludes_discarded_text_and_image_data_from_both_exports() {
        use barehand_core::transcript::{self, TranscriptDocument, user_message};
        let session = TempSession::new();
        let files = &session.files;
        std::fs::write(files.images().join("discard.png"), b"fakepng").unwrap();
        let doc = TranscriptDocument::new(vec![user_message("kept", &[]), user_message("discarded", &[])]);
        transcript::save(&files.transcript(), &doc).unwrap();
        for (text, images) in [("kept", vec![]), ("discarded", vec!["discard.png".into()])] {
            append_journal(
                files,
                &JournalEvent::User {
                    text: text.into(),
                    images,
                    audio: vec![],
                    queued: false,
                    ts: 1.0,
                },
            )
            .unwrap();
        }
        crate::rewind::truncate_conversation(files, 1).unwrap();
        for format in [Format::Markdown, Format::Html] {
            let text = render_session(&SessionMeta::default(), files, format).unwrap();
            assert!(text.contains("kept"));
            assert!(!text.contains("discard") && !text.contains("data:image/png;base64,"));
        }
    }

    #[test]
    fn html_export_escapes_html_blocks_unsafe_links_and_embeds_images() {
        let session = TempSession::new();
        let files = &session.files;
        std::fs::write(files.images().join("0001.png"), b"fakepng").unwrap();
        for event in [
            JournalEvent::User {
                text: "<script>alert(1)</script>".into(),
                images: vec!["0001.png".into()],
                audio: Vec::new(),
                queued: false,
                ts: 1.0,
            },
            JournalEvent::Assistant {
                text: "Safe <b>raw</b> [bad](javascript:alert(1)) [good](https://example.com)".into(),
                ts: 2.0,
            },
        ] {
            append_journal(files, &event).unwrap();
        }
        let meta = SessionMeta {
            id: "s_test".into(),
            title: "<Title>".into(),
            ..SessionMeta::default()
        };
        let text = render_session(&meta, files, Format::Html).unwrap();
        assert!(text.contains("<title>&lt;Title&gt; · Barehand</title>"));
        assert!(text.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!text.contains("<script>alert(1)</script>"));
        assert!(text.contains("&lt;b&gt;raw&lt;/b&gt;"));
        assert!(!text.contains("javascript:"));
        assert!(text.contains("href=\"https://example.com\""));
        assert!(text.contains("src=\"data:image/png;base64,"));
        assert!(text.contains("Exported from Barehand"));
    }

    #[test]
    fn html_export_renders_math_and_keeps_code_literal() {
        let html = markdown_html(
            "Inline $x^2$ and \\(a+b\\), plus $\\begin{unknown}x\\end{unknown}$.\n\n\\[\n\\int_0^1 x^2 dx\n\\]\n\n\\begin{equation}\na=b\n\\end{equation}\n\n| A | B |\n|---|---|\n| $u$ | `$code$` |\n",
        );
        // One light image and one dark image per rendered formula, so the page follows the theme.
        let light = html.matches("<img class=\"math-light\"").count();
        let dark = html.matches("<img class=\"math-dark\"").count();
        assert_eq!((light, dark), (5, 5));
        // Inline formulas stay inline; display formulas stand alone.
        assert_eq!(html.matches("math-inline\" role=\"img\" aria-label=\"").count(), 6);
        assert_eq!(html.matches("math-display\" role=\"img\" aria-label=\"").count(), 4);
        assert!(html.contains("src=\"data:image/png;base64,"));
        assert!(html.contains("<code class=\"math-error\">"));
        assert!(html.contains("\\begin{unknown}"));
        assert!(html.contains("<code>$code$</code>"));
    }

    #[test]
    fn a_twenty_thousand_round_export_is_linear_and_streamed() {
        let session = TempSession::new();
        let files = &session.files;
        for round in 0..20_000u32 {
            append_journal(files, &JournalEvent::User {
                text: format!("round {round} question"),
                images: Vec::new(),
                audio: Vec::new(),
                queued: false,
                ts: round as f64,
            })
            .unwrap();
            append_journal(files, &JournalEvent::Assistant {
                text: format!("round {round} answer"),
                ts: round as f64,
            })
            .unwrap();
        }
        let meta = SessionMeta {
            id: "s_long".into(),
            title: "Long".into(),
            ..SessionMeta::default()
        };
        for format in [Format::Markdown, Format::Html] {
            let text = render_session(&meta, files, format).unwrap();
            assert_eq!(text.matches("round 0 question").count(), 1);
            assert_eq!(text.matches("round 19999 answer").count(), 1);
            assert!(text.starts_with(if format == Format::Markdown { "# Long" } else { "<!doctype html>" }));
        }
    }

    #[test]
    fn long_outputs_keep_their_first_and_last_lines() {
        let text = (0..1000).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let mut clipped = Clipped::new(&text, 60);
        assert_eq!(clipped.omitted(), 940);
        let kept: Vec<&str> = clipped.by_ref().collect();
        assert_eq!(kept.len(), 60);
        assert_eq!(kept[0], "line 0");
        assert_eq!(kept[29], "line 29");
        assert_eq!(kept[30], "line 970");
        assert_eq!(kept[59], "line 999");
        let mut short = Clipped::new("a\nb\n", 60);
        assert_eq!(short.omitted(), 0);
        assert_eq!(short.by_ref().collect::<Vec<_>>(), ["a", "b"]);
    }
}
