//! Markdown and HTML exports of a conversation from its journal.
//!
//! The journal is the display source, so the export includes commands, outputs, context edits and
//! failures even when the model later removed them from its own transcript. The HTML companion is a
//! self-contained file: assistant Markdown is rendered with pulldown-cmark, user text and raw HTML
//! are escaped, stored images are embedded as data URLs, fenced code is highlighted with the GUI
//! lexer and the colors come from the GUI palettes. Each turn's work folds into a disclosure above
//! its final reply.

use std::path::{Component, Path};
use std::str::Lines;

use barehand_core::paths::is_safe_component;
use barehand_core::session::{JournalEvent, RunState, SessionFiles, SessionMeta, load_run_state, visit_journal};
use barehand_core::time::now_unix;
use barehand_ui::theme::Palette;
use egui::Color32;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use serde_json::Value;

use crate::gui::syntax::{self, SyntaxKind};
use crate::math_render::{prepare_markdown, render_formula, restore_code_dollars};
use crate::sent_files::split_message_files;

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
pub fn render_session(meta: &SessionMeta, files: &SessionFiles, format: Format) -> Result<String, String> {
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
        console: None,
        tool_calls: 0,
        edits: 0,
        work: None,
        reply: None,
    };
    visit_journal(files, |event| writer.event(event));
    Ok(writer.finish())
}

/// The user's own message without the one-time environment block.
fn user_text(text: &str) -> &str {
    let text = match text.strip_prefix("<context>") {
        Some(rest) => rest.split_once("</context>").map_or("", |(_, after)| after),
        None => text,
    };
    text.trim()
}

/// The shell command of a tool call, or an empty string.
fn tool_command(args: &Value) -> &str {
    args.get("command").and_then(Value::as_str).unwrap_or("")
}

/// The person's own words of a tool call: the `description` argument when the model supplied one,
/// otherwise the shell command (or another tool's JSON). This is the GUI tool header's summary.
fn tool_summary(args: &Value, shell: bool) -> String {
    if let Some(description) = args.get("description").and_then(Value::as_str) {
        let text = description.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            return text;
        }
    }
    let command = tool_command(args);
    if !command.is_empty() {
        return command.to_owned();
    }
    if shell {
        String::new()
    } else {
        serde_json::to_string(args).unwrap_or_default()
    }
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

/// The fence around one Markdown console block: four backticks, or one more than the longest run
/// of backticks in the block's command or output. A line of backticks as long as the fence would
/// close the block early, and the rest of the output would then be read as document Markdown.
fn console_fence(command: Option<&str>, output: &str) -> String {
    let longest = |text: &str| {
        let mut longest = 0usize;
        let mut run = 0usize;
        for ch in text.chars() {
            if ch == '`' {
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
        }
        longest
    };
    let needed = longest(command.unwrap_or_default()).max(longest(output)) + 1;
    "`".repeat(needed.max(4))
}

/// A tool's arguments and metadata: the shell command, or another tool's JSON.
fn tool_label(args: &Value, shell: bool) -> String {
    match (shell, tool_command(args)) {
        (true, command) if !command.is_empty() => command.to_owned(),
        _ => serde_json::to_string(args).unwrap_or_default(),
    }
}

/// One line of a tool summary for the HTML header; other lines join with a visible marker so
/// none is dropped silently.
fn single_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ⏎ ")
}

/// Write one HTML tool entry; its body is produced while writing and never retained.
fn write_tool(out: &mut String, pending: &PendingTool, outcome: Option<&ToolOutcome>, files: &SessionFiles) {
    let shell = pending.tool == "shell";
    let command = tool_command(&pending.args);
    let arg = single_line(&tool_summary(&pending.args, shell));
    let (side, bad) = tool_side(outcome);
    out.push_str(if bad {
        "<div class=\"entry\"><details class=\"tool bad\"><summary><span class=\"dot\">●</span><span class=\"name\">"
    } else {
        "<div class=\"entry\"><details class=\"tool\"><summary><span class=\"dot\">●</span><span class=\"name\">"
    });
    out.push_str(&esc(if shell { "Shell" } else { pending.tool.as_str() }));
    out.push_str("</span><span class=\"arg\">");
    esc_into(out, &arg);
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

/// Whether a link destination may stay a clickable anchor in the standalone export. Only web and
/// mail links do; relative paths, `file://` URLs and anchors keep their text but lose the anchor,
/// because a standalone page cannot open the reader's editor.
fn external_link(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

fn markdown_options() -> Options {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_MATH);
    options
}

/// Render Markdown as HTML for the standalone export.
///
/// Raw HTML is shown as text, images are dropped (the exporter embeds the session's own images
/// itself), external links keep a clickable anchor with `rel="noreferrer"`, local links keep only
/// their text, math becomes light/dark images and fenced code is highlighted by the GUI lexer.
fn markdown_html(text: &str) -> String {
    let source = prepare_markdown(text);
    let mut html = HtmlOut::default();
    html.run(Parser::new_ext(&source, markdown_options()));
    html.out
}

/// The Markdown renderer: a small event writer instead of `pulldown_cmark::html::push_html`, so
/// links, code blocks and raw HTML can be changed before they reach the page.
#[derive(Default)]
struct HtmlOut {
    out: String,
    /// The last byte written was a newline, so a block tag does not need a separating one.
    newline: bool,
    /// One entry per open link: whether it emitted an anchor.
    links: Vec<bool>,
    /// Image depth; text inside an image's alt description is not emitted.
    images: usize,
    /// Whether the current table is in its header row.
    head: bool,
    /// Skip the events of an image's alt description, whose start was not emitted.
    skipping: Option<Skipped>,
}

/// An element whose start was not emitted and whose end must not be emitted either.
enum Skipped {
    Image,
}

impl HtmlOut {
    fn run<'a>(&mut self, events: impl Iterator<Item = Event<'a>>) {
        let mut events = events.peekable();
        while let Some(event) = events.next() {
            if self.skipping.is_some() {
                self.skip_event(event);
                continue;
            }
            if let Event::Start(Tag::CodeBlock(kind)) = &event {
                let lang = match kind {
                    CodeBlockKind::Indented => String::new(),
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or_default().to_owned(),
                };
                let mut code = String::new();
                for inner in events.by_ref() {
                    match inner {
                        Event::Text(text) => code.push_str(&text),
                        Event::End(TagEnd::CodeBlock) => break,
                        _ => {}
                    }
                }
                self.code_block(&lang, &code);
                continue;
            }
            match event {
                Event::Start(tag) => self.start(tag),
                Event::End(tag) => self.end(tag),
                Event::Text(text) => self.text(&text),
                Event::Code(code) => {
                    self.push("<code>");
                    self.text(&restore_code_dollars(&code));
                    self.push("</code>");
                }
                Event::InlineMath(formula) => {
                    let html = math_html(&formula, false);
                    self.push(&html);
                }
                Event::DisplayMath(formula) => {
                    let html = math_html(&formula, true);
                    self.push(&html);
                }
                Event::Html(raw) | Event::InlineHtml(raw) => self.text(&raw),
                Event::FootnoteReference(name) => {
                    self.push("<sup>");
                    self.text(&name);
                    self.push("</sup>");
                }
                Event::SoftBreak => {
                    if self.images == 0 {
                        self.out.push('\n');
                        self.newline = true;
                    }
                }
                Event::HardBreak => {
                    if self.images == 0 {
                        self.raw("<br>\n");
                    }
                }
                Event::Rule => self.block("<hr>"),
                Event::TaskListMarker(checked) => {
                    if self.images == 0 {
                        self.raw(if checked {
                            "<input type=\"checkbox\" disabled checked> "
                        } else {
                            "<input type=\"checkbox\" disabled> "
                        });
                    }
                }
            }
        }
    }

    /// A fenced or indented code block, highlighted by the GUI lexer when it knows the language.
    fn code_block(&mut self, lang: &str, code: &str) {
        if !self.newline {
            self.out.push('\n');
        }
        let code = code.strip_suffix('\n').unwrap_or(code);
        if lang.is_empty() {
            self.out.push_str("<pre><code>");
        } else {
            self.out.push_str("<pre><code class=\"language-");
            esc_into(&mut self.out, lang);
            self.out.push_str("\">");
        }
        for (line, spans) in syntax::highlight_lines(code, lang).into_iter().enumerate() {
            if line > 0 {
                self.out.push('\n');
            }
            for (text, kind) in spans {
                let class = match kind {
                    SyntaxKind::Keyword => "t-k",
                    SyntaxKind::String => "t-s",
                    SyntaxKind::Number => "t-n",
                    SyntaxKind::Function => "t-f",
                    SyntaxKind::Type => "t-t",
                    SyntaxKind::Comment => "t-c",
                    SyntaxKind::Plain | SyntaxKind::Punctuation => "",
                };
                if class.is_empty() {
                    esc_into(&mut self.out, &text);
                } else {
                    self.out.push_str("<span class=\"");
                    self.out.push_str(class);
                    self.out.push_str("\">");
                    esc_into(&mut self.out, &text);
                    self.out.push_str("</span>");
                }
            }
        }
        self.out.push_str("</code></pre>\n");
        self.newline = true;
    }

    fn skip_event(&mut self, event: Event<'_>) {
        if matches!(&self.skipping, Some(Skipped::Image)) && matches!(event, Event::End(TagEnd::Image)) {
            self.images = self.images.saturating_sub(1);
            self.skipping = None;
        }
    }

    /// Inline HTML: written directly, without a separating newline.
    fn raw(&mut self, html: &str) {
        if self.images > 0 {
            return;
        }
        self.out.push_str(html);
        self.newline = html.ends_with('\n');
    }

    /// Inline text: escaped, and dropped inside an image description.
    fn text(&mut self, text: &str) {
        if self.images > 0 || text.is_empty() {
            return;
        }
        esc_into(&mut self.out, text);
        self.newline = text.ends_with('\n');
    }

    fn push(&mut self, html: &str) {
        self.raw(html);
    }

    /// A block-level element on its own line.
    fn block(&mut self, html: &str) {
        if !self.newline {
            self.out.push('\n');
        }
        self.out.push_str(html);
        self.out.push('\n');
        self.newline = true;
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.open("<p>"),
            Tag::Heading { level, .. } => {
                self.open(&format!("<h{level}>"));
            }
            Tag::BlockQuote(kind) => {
                let class = match kind {
                    Some(kind) => {
                        let name = format!("{kind:?}").to_ascii_lowercase();
                        format!(" class=\"{name}\"")
                    }
                    None => String::new(),
                };
                self.block(&format!("<blockquote{class}>"));
            }
            Tag::CodeBlock(_) => {}
            Tag::List(start) => match start {
                Some(1) | None => self.block(if start.is_some() { "<ol>" } else { "<ul>" }),
                Some(start) => self.block(&format!("<ol start=\"{start}\">")),
            },
            Tag::Item => self.open("<li>"),
            Tag::FootnoteDefinition(label) => {
                self.open(&format!(
                    "<div class=\"footnote-definition\" id=\"fn-{}\">",
                    esc(&label)
                ));
            }
            Tag::Table(_) => self.open("<table>"),
            Tag::TableHead => {
                self.head = true;
                self.open("<thead><tr>");
            }
            Tag::TableRow => {
                self.head = false;
                self.open("<tr>");
            }
            Tag::TableCell => {
                let cell = if self.head { "th" } else { "td" };
                self.push(&format!("<{cell}>"));
            }
            Tag::Emphasis => self.push("<em>"),
            Tag::Strong => self.push("<strong>"),
            Tag::Strikethrough => self.push("<del>"),
            Tag::Link { dest_url, title, .. } => {
                if self.images > 0 {
                    return;
                }
                // Only external links keep an anchor. A local link leaves its text in the page;
                // the matching end knows nothing was opened because the stack tracks the kind.
                if external_link(&dest_url) {
                    self.push("<a href=\"");
                    self.push(&esc_href(&dest_url));
                    if !title.is_empty() {
                        self.push("\" title=\"");
                        self.push(&esc(&title));
                    }
                    self.push("\" rel=\"noreferrer\">");
                    self.links.push(true);
                } else {
                    self.links.push(false);
                }
            }
            Tag::Image { .. } => {
                self.images += 1;
                self.skipping = Some(Skipped::Image);
            }
            Tag::HtmlBlock => self.open("<div class=\"raw\">"),
            tag => {
                // Other tags (definition lists, metadata) are not enabled for the export.
                let _ = tag;
                self.block("<div>");
            }
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.close("</p>"),
            TagEnd::Heading(level) => self.close(&format!("</{level}>")),
            TagEnd::BlockQuote(_) => self.close("</blockquote>"),
            TagEnd::CodeBlock => {}
            TagEnd::List(start) => self.close(if start { "</ol>" } else { "</ul>" }),
            TagEnd::Item => self.close("</li>"),
            TagEnd::FootnoteDefinition => self.close("</div>"),
            TagEnd::Table => self.close("</table>"),
            TagEnd::TableHead => self.close("</tr></thead>"),
            TagEnd::TableRow => self.close("</tr>"),
            TagEnd::TableCell => {
                let cell = if self.head { "th" } else { "td" };
                self.push(&format!("</{cell}>"));
            }
            TagEnd::Emphasis => self.push("</em>"),
            TagEnd::Strong => self.push("</strong>"),
            TagEnd::Strikethrough => self.push("</del>"),
            TagEnd::Link => {
                if self.links.pop().unwrap_or(false) {
                    self.push("</a>");
                }
            }
            TagEnd::Image => {
                self.images = self.images.saturating_sub(1);
                if self.skipping.is_some() {
                    self.skipping = None;
                }
            }
            TagEnd::HtmlBlock => self.close("</div>"),

            _ => {}
        }
    }

    fn open(&mut self, html: &str) {
        if !self.newline {
            self.out.push('\n');
        }
        self.out.push_str(html);
        self.newline = html.ends_with('\n');
    }

    fn close(&mut self, html: &str) {
        self.out.push_str(html);
        self.out.push('\n');
        self.newline = true;
    }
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
        barehand_core::base64::encode_into(&mut out, png);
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

fn image_mime(name: &str) -> &'static str {
    match Path::new(name).extension().and_then(|extension| extension.to_str()) {
        Some(tag) if tag.eq_ignore_ascii_case("jpg") || tag.eq_ignore_ascii_case("jpeg") => "image/jpeg",
        Some(tag) if tag.eq_ignore_ascii_case("gif") => "image/gif",
        Some(tag) if tag.eq_ignore_ascii_case("webp") => "image/webp",
        _ => "image/png",
    }
}

fn push_image_tag(out: &mut String, files: &SessionFiles, name: &str) -> bool {
    if !is_safe_component(name) {
        return false;
    }
    let Ok(data) = crate::read_bounded(&files.images().join(name), MAX_EMBEDDED_IMAGE) else {
        return false;
    };
    out.push_str("<img class=\"att\" alt=\"");
    esc_into(out, name);
    out.push_str("\" src=\"data:");
    out.push_str(image_mime(name));
    out.push_str(";base64,");
    barehand_core::base64::encode_into(out, &data);
    out.push_str("\">");
    true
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
    /// The Markdown export's open shell block: the command it will show, held until the block
    /// closes so the fence can outlast any run of backticks in the output still to come.
    console: Option<String>,
    tool_calls: u64,
    edits: u64,
    /// The HTML turn whose work is folded into one disclosure, and when it started.
    work: Option<Work>,
    /// The most recent model text: inside the work block unless the turn ends with a reply.
    reply: Option<(String, f64)>,
}

/// The open `<details class="work">` of the HTML export.
struct Work {
    /// Timestamp of the user message that opened the work block.
    started: f64,
    /// Timestamp of the last work item written, so the summary reads "Worked for Ns".
    ended: f64,
    /// Whether the disclosure has been closed into the page.
    closed: bool,
    /// The body of the upcoming disclosure, written only once the turn is finished so its
    /// summary can carry the whole duration.
    body: String,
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
        if self.console.is_some()
            && matches!(
                event,
                JournalEvent::User { .. }
                    | JournalEvent::Steer { .. }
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
            self.close_console();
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
            JournalEvent::Steer {
                text,
                images,
                audio,
                files,
                ..
            } => {
                self.out.push_str("### Steer (sent while the model worked)");
                self.nl();
                self.nl();
                self.out.push_str(text);
                self.nl();
                for name in images.iter().chain(audio).chain(files) {
                    self.nl();
                    self.out.push_str("- ");
                    self.out.push_str(name);
                }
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
                    self.console = Some(tool_label(args, true));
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
                let command = self.console.take();
                let file = output_file(self.files, output_path.as_deref());
                let output = strip_command_prefix(file.as_deref().unwrap_or(result));
                let fence = console_fence(command.as_deref(), output);
                self.out.push_str(&fence);
                self.out.push_str("console\n");
                if let Some(command) = &command {
                    self.out.push_str("$ ");
                    self.out.push_str(command);
                    self.nl();
                }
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
                self.out.push_str(&fence);
                self.nl();
                self.nl();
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
                    self.out
                        .push_str("> The conversation no longer fits the model's context window.");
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
                self.flush_reply(false);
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
                ts,
                ..
            } => {
                self.flush_reply(false);
                let outcome = ToolOutcome {
                    exit_code,
                    killed,
                    duration: duration_s,
                    output_path,
                    result,
                };
                let answered = matches!(&self.pending, Some(pending) if pending.id == id);
                let files = self.files;
                if let Some(pending) = self.pending.take() {
                    self.write_work(|out| write_tool(out, &pending, answered.then_some(&outcome), files));
                }
                if !answered {
                    let pending = PendingTool {
                        id,
                        tool,
                        args: Value::Null,
                    };
                    self.write_work(|out| write_tool(out, &pending, Some(&outcome), files));
                }
                self.touch_work(ts);
                self.nl();
            }
            other => {
                self.flush_pending();
                self.html_message(other);
            }
        }
    }

    /// Write a work item into the turn's disclosure body, or straight to the page without one.
    fn write_work(&mut self, write: impl FnOnce(&mut String)) {
        let mut body = match &mut self.work {
            Some(work) if !work.closed => std::mem::take(&mut work.body),
            _ => return write(&mut self.out),
        };
        write(&mut body);
        if let Some(work) = &mut self.work {
            work.body = body;
        }
    }

    /// Extend the turn's duration to a work item's timestamp.
    fn touch_work(&mut self, ts: f64) {
        if let Some(work) = &mut self.work {
            work.ended = work.ended.max(ts);
        }
    }

    /// Write buffered model text: the turn's final reply outside the work disclosure, or an
    /// intermediate step inside it.
    fn flush_reply(&mut self, final_reply: bool) {
        let Some((text, ts)) = self.reply.take() else {
            return;
        };
        let rendered = markdown_html(&text);
        if rendered.trim().is_empty() {
            return;
        }
        if final_reply {
            // The folded work comes before its answer.
            self.touch_work(ts);
            self.close_work(true);
            self.write_out("<div class=\"entry reply\">");
            self.write_out(&rendered);
            self.write_out("</div>\n");
        } else {
            self.write_work(|out| {
                out.push_str("<div class=\"entry reply\">");
                out.push_str(&rendered);
                out.push_str("</div>\n");
            });
            self.touch_work(ts);
        }
    }

    /// Write finished page HTML, outside the folded work.
    fn write_out(&mut self, html: &str) {
        self.out.push_str(html);
    }

    fn flush_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            let files = self.files;
            self.write_work(|out| write_tool(out, &pending, None, files));
            self.nl();
        }
    }

    /// Close the turn's work disclosure: collapsed to its "Worked for Ns" summary after a final
    /// reply, or left open when the turn ended without one so nothing is hidden.
    fn close_work(&mut self, has_final_reply: bool) {
        let Some(work) = self.work.take() else {
            return;
        };
        if work.closed || work.body.trim().is_empty() {
            return;
        }
        let elapsed = (work.ended - work.started).max(0.0);
        self.out.push_str("<details class=\"work\"");
        if !has_final_reply {
            self.out.push_str(" open");
        }
        self.out.push_str("><summary>");
        esc_into(&mut self.out, &worked_label(elapsed));
        self.out.push_str("</summary><div class=\"wbody\">");
        self.out.push_str(&work.body);
        self.out.push_str("</div></details>\n");
    }

    fn write_user(&mut self, text: &str, images: &[String], audio: &[String], queued: bool) {
        let (display_text, files) = split_message_files(user_text(text));
        self.out.push_str("<div class=\"entry\"><div class=\"label\">");
        self.out.push_str(if queued {
            "You · sent while the model worked"
        } else {
            "You"
        });
        self.out.push_str("</div><div class=\"you\">");
        if !display_text.is_empty() {
            esc_into(&mut self.out, &display_text);
        }
        for file in &files {
            self.out.push_str("<span class=\"file\">");
            esc_into(&mut self.out, &file.name);
            self.out.push_str("</span>");
        }
        self.out.push_str("</div>");
        for name in images {
            push_image_tag(&mut self.out, self.files, name);
        }
        for name in audio {
            self.out.push_str("<div class=\"chip\">Audio · ");
            esc_into(&mut self.out, name);
            self.out.push_str("</div>");
        }
        self.out.push_str("</div>\n");
    }

    fn write_steer(&mut self, text: &str, images: &[String], audio: &[String], files: &[String]) {
        self.out
            .push_str("<div class=\"entry steer\"><div class=\"label\">Steer · sent while the model worked</div>");
        self.out.push_str("<div class=\"steer-body\">");
        esc_into(&mut self.out, text);
        self.out.push_str("</div>");
        if !images.is_empty() || !audio.is_empty() || !files.is_empty() {
            self.out.push_str("<ul class=\"att-list\">");
            for (index, _) in images.iter().enumerate() {
                self.out.push_str(&format!("<li>Image {}</li>", index + 1));
            }
            for (index, _) in audio.iter().enumerate() {
                self.out.push_str(&format!("<li>Audio Clip {}</li>", index + 1));
            }
            for name in files {
                // The GUI shows a file's base name, never its full path.
                let display = Path::new(name)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| name.clone());
                self.out.push_str("<li>");
                esc_into(&mut self.out, &display);
                self.out.push_str("</li>");
            }
            self.out.push_str("</ul>");
        }
        self.out.push_str("</div>\n");
    }

    /// Model replies, reasoning and notes; tool events never reach it.
    fn html_message(&mut self, event: JournalEvent) {
        match event {
            JournalEvent::User {
                text,
                images,
                audio,
                queued,
                ts,
            } => {
                // A turn that never produced a final reply keeps its work disclosure open.
                self.flush_reply(false);
                self.close_work(false);
                self.write_user(&text, &images, &audio, queued);
                self.work = Some(Work {
                    started: ts,
                    ended: ts,
                    closed: false,
                    body: String::new(),
                });
            }
            JournalEvent::Steer {
                text,
                images,
                audio,
                files,
                ts,
            } => {
                // Steering is the person's own input, so it stays outside the folded work. It
                // arrives during a turn that will end with a reply, so the work before it folds.
                self.flush_reply(false);
                self.close_work(true);
                self.write_steer(&text, &images, &audio, &files);
                self.work = Some(Work {
                    started: ts,
                    ended: ts,
                    closed: false,
                    body: String::new(),
                });
            }
            JournalEvent::Assistant { text, ts } => {
                if text.trim().is_empty() {
                    return;
                }
                // Another assistant message follows this one, so it was an intermediate step.
                self.flush_reply(false);
                self.reply = Some((text, ts));
            }
            JournalEvent::Reasoning { text, ts, .. } => {
                self.flush_reply(false);
                if text.trim().is_empty() {
                    return;
                }
                self.write_work(|out| {
                    out.push_str("<details class=\"think\"><summary>Thinking</summary><div class=\"body\">");
                    esc_into(out, text.trim_end());
                    out.push_str("</div></details>\n");
                });
                self.touch_work(ts);
            }
            JournalEvent::Note { text, ts } => {
                self.flush_reply(false);
                if text.trim().is_empty() {
                    return;
                }
                let note = format!("<div class=\"note\">{}</div>\n", esc(text.trim()));
                self.write_work(|out| out.push_str(&note));
                self.touch_work(ts);
            }
            JournalEvent::Edit {
                items_before,
                items_after,
                tokens_before,
                tokens_after,
                ts,
            } => {
                self.flush_reply(false);
                let note = format!(
                    "<div class=\"note\">✂ The model edited its context: {items_before} → {items_after} items ({tokens_before} → {tokens_after} tokens)</div>\n"
                );
                self.write_work(|out| out.push_str(&note));
                self.touch_work(ts);
            }
            JournalEvent::Interrupt { ts } => {
                self.flush_reply(false);
                self.write_work(|out| out.push_str("<div class=\"note\">Interrupted</div>\n"));
                self.touch_work(ts);
            }
            JournalEvent::Refusal { details, ts } => {
                self.flush_reply(false);
                let mut note = String::from("<div class=\"note\">The model declined to continue");
                if !details.trim().is_empty() {
                    note.push_str(": ");
                    esc_into(&mut note, details.trim());
                }
                note.push_str("</div>\n");
                self.write_work(|out| out.push_str(&note));
                self.touch_work(ts);
            }
            JournalEvent::TurnEnd { status, summary, ts } => {
                let replied = status == "replied";
                self.flush_reply(replied);
                let note = if status == "error" {
                    let mut note = String::from("<div class=\"note bad\">The turn failed");
                    if summary.trim().is_empty() {
                        note.push('.');
                    } else {
                        note.push_str(": ");
                        esc_into(&mut note, summary.trim());
                    }
                    note.push_str("</div>\n");
                    note
                } else if status == "context_full" {
                    "<div class=\"note\">The conversation no longer fits the model's context window.</div>\n".to_owned()
                } else {
                    String::new()
                };
                if !note.is_empty() {
                    self.write_work(|out| out.push_str(&note));
                }
                self.touch_work(ts);
                self.close_work(replied);
            }
            _ => {}
        }
    }

    /// Write the open console block and close it: the command alone, for a call whose result
    /// never arrived.
    fn close_console(&mut self) {
        let Some(command) = self.console.take() else {
            return;
        };
        let fence = console_fence(Some(&command), "");
        self.out.push_str(&fence);
        self.out.push_str("console\n$ ");
        self.out.push_str(&command);
        self.nl();
        self.out.push_str(&fence);
        self.nl();
        self.nl();
    }

    fn finish(mut self) -> String {
        self.flush_reply(false);
        self.close_work(false);
        match self.kind {
            Kind::Markdown => {
                self.close_console();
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
        let mut head = format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{title} · Barehand</title><style>{}</style></head><body><main><header><h1>{title}</h1><div class=\"meta\">",
            stylesheet(),
        );
        esc_into(&mut head, &model_line(self.meta));
        head.push_str("<span>·</span>");
        esc_into(&mut head, &self.meta.cwd);
        head.push_str("<span>·</span>started ");
        esc_into(&mut head, &self.meta.created);
        head.push_str("</div><div class=\"meta stats\">");
        let stats = [
            self.run.turns.to_string() + " model calls",
            self.tool_calls.to_string() + " tool calls",
            format_count(self.run.input_tokens)
                + " input tokens ("
                + &percent(self.run.cached_tokens, self.run.input_tokens, "–")
                + " cached)",
            format_count(self.run.output_tokens) + " output tokens",
            self.edits.to_string() + " context edits",
        ];
        for (index, item) in stats.iter().enumerate() {
            if index > 0 {
                head.push_str("<span>·</span>");
            }
            esc_into(&mut head, item);
        }
        head.push_str("</div></header>\n");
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

/// Escape a URL for an `href` attribute: HTML-escape the characters that would end the attribute
/// and leave the URL itself otherwise intact, so a local-file URL can never be minted into a
/// link here (only external links reach this function). A `&` is written as `&amp;`, which the
/// HTML parser reads back as the URL's own `&`; left bare it starts a character reference
/// (`&copy` reads as `©`) and the link would point somewhere else.
fn esc_href(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for ch in url.chars() {
        match ch {
            ' ' => out.push_str("%20"),
            '"' => out.push_str("%22"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '&' => out.push_str("&amp;"),
            _ => out.push(ch),
        }
    }
    out
}
fn hex(color: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b())
}

/// CSS variables for one GUI palette, so the exported page matches the app's own colors.
fn palette_vars(p: &Palette) -> String {
    format!(
        "--bg:{};--fg:{};--dim:{};--card:{};--line:{};--hair:{};--accent:{};--link:{};--ok:{};--err:{};--amber:{};--code:{};--you:{};--t-k:{};--t-s:{};--t-n:{};--t-f:{};--t-t:{};--t-c:{};",
        hex(p.bg),
        hex(p.ink),
        hex(p.faint),
        hex(p.raised),
        hex(p.edge),
        hex(p.hair),
        hex(p.accent),
        hex(p.link),
        hex(p.ok),
        hex(p.red),
        hex(p.amber),
        hex(p.codebg),
        hex(p.side),
        hex(p.syntax_keyword),
        hex(p.syntax_string),
        hex(p.syntax_number),
        hex(p.syntax_function),
        hex(p.syntax_type),
        hex(p.muted),
    )
}
/// "Worked for 12s", "Worked for 2m 5s" or "Worked" for a sub-second turn.
fn worked_label(elapsed: f64) -> String {
    if elapsed >= 1.0 {
        let seconds = elapsed.round().max(0.0) as u64;
        if seconds >= 3600 {
            format!("Worked for {}h {}m", seconds / 3600, (seconds % 3600) / 60)
        } else if seconds >= 60 {
            format!("Worked for {}m {}s", seconds / 60, seconds % 60)
        } else {
            format!("Worked for {seconds}s")
        }
    } else {
        "Worked".to_owned()
    }
}
/// Build the page stylesheet from the two GUI palettes, so the exported page matches the app's own
/// colors in both themes.
fn stylesheet() -> String {
    format!(
        r#":root {{{}}}
@media (prefers-color-scheme: dark) {{ :root {{{}}} }}
* {{ box-sizing:border-box; }}
body {{ margin:0; background:var(--bg); color:var(--fg); font:15px/1.6 -apple-system,BlinkMacSystemFont,"Segoe UI",Helvetica,Arial,sans-serif; }}
main {{ max-width:760px; margin:0 auto; padding:40px 20px 80px; }}
header h1 {{ font-size:24px; line-height:1.3; margin:0 0 8px; font-weight:600; }}
.meta {{ color:var(--dim); font-size:13px; line-height:1.7; }}
.meta span {{ margin:0 6px; opacity:.6; }}
.stats {{ margin:2px 0 28px; }}
.entry {{ margin:18px 0; }}
.label {{ font-size:12px; color:var(--dim); text-transform:uppercase; letter-spacing:.04em; margin-bottom:4px; }}
.you {{ background:var(--you); border:1px solid var(--hair); border-radius:12px; padding:10px 14px;
  white-space:pre-wrap; overflow-wrap:anywhere; }}
.file {{ display:inline-block; background:var(--card); border:1px solid var(--line); border-radius:8px;
  padding:1px 8px; margin:2px 4px 2px 0; font-size:13px; }}
.chip {{ display:inline-block; background:var(--card); border:1px solid var(--hair); border-radius:8px;
  padding:2px 10px; margin:8px 6px 0 0; font-size:12px; color:var(--dim); }}
.reply > :first-child {{ margin-top:0; }} .reply > :last-child {{ margin-bottom:0; }}
.reply pre, pre.out {{ background:var(--code); border-radius:10px; padding:10px 12px; overflow-x:auto; font-size:13px;
  line-height:1.5; }}
.reply pre code {{ font-size:13px; }}
code {{ font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace; font-size:.92em; }}
.reply :not(pre) > code {{ background:var(--code); padding:1px 5px; border-radius:4px; }}
.reply table {{ border-collapse:collapse; }} .reply td, .reply th {{ border:1px solid var(--line); padding:4px 10px; }}
.reply blockquote {{ border-left:3px solid var(--line); margin:12px 0; padding-left:14px; color:var(--dim); }}
a {{ color:var(--link); text-decoration:underline; text-underline-offset:2px; }}
.t-k {{ color:var(--t-k); }} .t-s {{ color:var(--t-s); }} .t-n {{ color:var(--t-n); }}
.t-f {{ color:var(--t-f); }} .t-t {{ color:var(--t-t); }} .t-c {{ color:var(--t-c); font-style:italic; }}
.math .math-dark {{ display:none; }}
.math-inline img {{ display:inline-block; }}
.math-display {{ display:block; text-align:center; margin:16px 0; }}
.math-display img {{ display:inline-block; max-width:100%; height:auto; }}
@media (prefers-color-scheme: dark) {{ .math .math-light {{ display:none; }} .math .math-dark {{ display:inline-block; }} }}
details.work {{ margin:14px 0; border:1px solid var(--hair); border-radius:12px; padding:6px 14px; }}
details.work > summary {{ cursor:pointer; color:var(--dim); font-size:13px; padding:4px 0; }}
details.work > summary::before {{ content:"▸"; margin-right:8px; display:inline-block; }}
details.work[open] > summary::before {{ content:"▾"; }}
details.work > summary::-webkit-details-marker {{ display:none; }}
details.think {{ border:1px solid var(--line); border-radius:10px; background:var(--card); margin:12px 0; }}
details.think > summary {{ cursor:pointer; padding:6px 12px; font-size:13px; color:var(--dim); }}
details.think .body {{ padding:4px 12px 12px; white-space:pre-wrap; font-size:14px; color:var(--dim);
  border-top:1px solid var(--line); }}
details.tool {{ border:1px solid var(--line); border-radius:10px; background:var(--card); margin:10px 0; }}
details.tool > summary {{ cursor:pointer; padding:8px 12px; list-style:none; display:flex; gap:8px; align-items:baseline;
  font-size:14px; }}
details.tool > summary::-webkit-details-marker {{ display:none; }}
details.tool[open] > summary {{ border-bottom:1px solid var(--line); }}
.dot {{ color:var(--ok); }} .bad .dot {{ color:var(--err); }}
.name {{ font-weight:600; }} .arg {{ font-family:ui-monospace,Menlo,monospace; font-size:13px; overflow:hidden;
  text-overflow:ellipsis; white-space:nowrap; flex:1; min-width:0; }} .side {{ color:var(--dim); font-size:12px; white-space:nowrap; }}
details.tool .body {{ padding:4px 12px 12px; }}
pre.out {{ margin:8px 0 0; white-space:pre-wrap; overflow-wrap:anywhere; }}
.note {{ color:var(--dim); font-size:13px; text-align:center; margin:18px 0; }}
.note::before, .note::after {{ content:"—"; margin:0 8px; color:var(--line); }}
.note.bad {{ color:var(--err); }}
.entry.steer {{ border:1px solid var(--amber); border-left-width:3px; border-radius:12px; background:color-mix(in srgb, var(--amber) 8%, transparent); padding:10px 14px; }}
.entry.steer .label {{ color:var(--amber); }}
.steer-body {{ white-space:pre-wrap; overflow-wrap:anywhere; }}
.att-list {{ margin:8px 0 0; padding-left:18px; font-size:13px; color:var(--dim); }}
img.att {{ max-width:100%; border-radius:8px; border:1px solid var(--line); margin-top:8px; display:block; }}
footer {{ color:var(--dim); font-size:12px; margin-top:48px; text-align:center; }}
"#,
        palette_vars(&Palette::light()),
        palette_vars(&Palette::dark()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempSession;
    use barehand_core::session::append_journal;
    use barehand_core::session::save_run_state;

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
        std::fs::write(files.outputs().join("t001_c01.txt"), "$ echo hi\nhi from file\n").unwrap();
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
            append_journal(
                files,
                &JournalEvent::User {
                    text: format!("round {round} question"),
                    images: Vec::new(),
                    audio: Vec::new(),
                    queued: false,
                    ts: round as f64,
                },
            )
            .unwrap();
            append_journal(
                files,
                &JournalEvent::Assistant {
                    text: format!("round {round} answer"),
                    ts: round as f64,
                },
            )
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
            assert!(text.starts_with(if format == Format::Markdown {
                "# Long"
            } else {
                "<!doctype html>"
            }));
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

    #[test]
    fn a_console_block_outlives_backtick_fences_in_its_output() {
        let session = TempSession::new();
        let files = &session.files;
        for event in [
            JournalEvent::ToolCall {
                id: "c1".into(),
                tool: "shell".into(),
                args: serde_json::json!({"command": "Get-Content README.md"}),
                ts: 1.0,
            },
            JournalEvent::ToolResult {
                id: "c1".into(),
                tool: "shell".into(),
                exit_code: Some(0),
                killed: false,
                duration_s: 0.1,
                chars: 0,
                output_path: None,
                result: "````markdown\n# not a heading\n````\n".into(),
                ts: 2.0,
            },
        ] {
            append_journal(files, &event).unwrap();
        }
        let text = render_session(&SessionMeta::default(), files, Format::Markdown).unwrap();
        // The block's fence is longer than the output's own four backticks, so the output stays
        // inside it: the only five-backtick lines are the block's opening and closing fences.
        assert!(text.contains("`````console\n$ Get-Content README.md\n"), "{text}");
        assert_eq!(
            text.lines().filter(|line| line.starts_with("`````")).count(),
            2,
            "{text}"
        );
        assert!(text.contains("[exit 0, 0.1s]"), "{text}");
    }

    #[test]
    fn an_unfinished_console_block_still_closes_before_the_next_message() {
        let session = TempSession::new();
        let files = &session.files;
        for event in [
            JournalEvent::ToolCall {
                id: "c1".into(),
                tool: "shell".into(),
                args: serde_json::json!({"command": "sleep 9"}),
                ts: 1.0,
            },
            JournalEvent::Assistant {
                text: "stopped".into(),
                ts: 2.0,
            },
        ] {
            append_journal(files, &event).unwrap();
        }
        let text = render_session(&SessionMeta::default(), files, Format::Markdown).unwrap();
        assert!(text.contains("````console\n$ sleep 9\n````\n\n## Model"), "{text}");
    }

    #[test]
    fn local_links_keep_their_text_without_an_anchor_and_external_links_keep_noreferrer() {
        let html = markdown_html(
            "See [src/main.rs](src/main.rs), [the anchor](#section), [file](file:///C:/work/a.rs), [bad](javascript:alert(1)) and [docs](https://example.com/docs \"Title\") and [mail](mailto:a@b.c).",
        );
        assert!(html.contains("href=\"https://example.com/docs\" title=\"Title\" rel=\"noreferrer\""));
        assert!(html.contains("href=\"mailto:a@b.c\" rel=\"noreferrer\""));
        assert!(html.contains("See src/main.rs, the anchor, file, bad and"));
        assert!(!html.contains("file:///C:/work/a.rs"));
        assert!(!html.contains("javascript:"));
        assert!(!html.contains("href=\"src/main.rs\""));
        assert!(!html.contains("href=\"#section\""));
        // Only the two external links became anchors.
        assert_eq!(html.matches("<a ").count(), 2);
    }

    #[test]
    fn an_external_link_keeps_its_own_ampersands() {
        // A bare `&` in an attribute value starts a character reference to the HTML parser, so
        // `&copy` would be read back as `©` and the link would point somewhere else.
        assert_eq!(
            esc_href("https://example.com/s?a=1&copy=2"),
            "https://example.com/s?a=1&amp;copy=2"
        );
        let html = markdown_html("[q](https://example.com/s?a=1&b=2)");
        assert!(html.contains("href=\"https://example.com/s?a=1&amp;b=2\""), "{html}");
    }

    #[test]
    fn a_table_head_row_is_closed_before_the_body() {
        let html = markdown_html("| A | B |\n|---|---|\n| 1 | 2 |\n");
        assert!(html.contains("<thead><tr><th>A</th><th>B</th></tr></thead>"), "{html}");
        assert_eq!(html.matches("<tr>").count(), html.matches("</tr>").count(), "{html}");
    }

    #[test]
    fn raw_html_inside_links_and_linkless_text_is_escaped() {
        let html = markdown_html("<a href=\"x\">raw</a> [local](C:\\work\\a.rs)");
        assert!(html.contains("&lt;a href=&quot;x&quot;&gt;raw&lt;/a&gt;"));
        assert!(html.contains("local"));
        assert!(!html.contains("href=\"C:"));
    }

    #[test]
    fn fenced_code_is_highlighted_with_theme_classes_and_escaped() {
        let html = markdown_html("```rust\nfn main() {\n    let x = 1; // <tag>\n}\n```\n");
        assert!(html.contains("<pre><code class=\"language-rust\">"));
        assert!(html.contains("<span class=\"t-k\">fn</span>"));
        assert!(html.contains("<span class=\"t-n\">1</span>"));
        assert!(html.contains("<span class=\"t-c\">// &lt;tag&gt;</span>"));
        assert!(html.contains("</code></pre>"));
        assert!(!html.contains("<tag>"));
        // An unknown language stays plain text, still escaped.
        let plain = markdown_html("```unknown\n<b>x</b>\n```\n");
        assert!(plain.contains("&lt;b&gt;x&lt;/b&gt;"));
        assert!(!plain.contains("<span class="));
    }

    #[test]
    fn tool_summary_uses_the_description_argument_with_a_command_fallback() {
        let mut out = String::new();
        let with_description = PendingTool {
            id: "c1".into(),
            tool: "shell".into(),
            args: serde_json::json!({"command": "cargo test", "description": "Run   the tests\nnow"}),
        };
        write_tool(&mut out, &with_description, None, &SessionFiles::new("x"));
        assert!(out.contains("<span class=\"arg\">Run the tests now</span>"));
        let mut out = String::new();
        let with_command = PendingTool {
            id: "c2".into(),
            tool: "shell".into(),
            args: serde_json::json!({"command": "echo hi"}),
        };
        write_tool(&mut out, &with_command, None, &SessionFiles::new("x"));
        assert!(out.contains("<span class=\"arg\">echo hi</span>"));
    }

    #[test]
    fn html_turn_folds_work_into_details_and_leaves_the_final_reply_outside() {
        let session = TempSession::new();
        let files = &session.files;
        for event in [
            JournalEvent::User {
                text: "do it".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: 10.0,
            },
            JournalEvent::Reasoning {
                text: "thinking...".into(),
                summary: false,
                ts: 11.0,
            },
            JournalEvent::Assistant {
                text: "working on it".into(),
                ts: 12.0,
            },
            JournalEvent::ToolCall {
                id: "c1".into(),
                tool: "shell".into(),
                args: serde_json::json!({"command": "echo hi"}),
                ts: 13.0,
            },
            JournalEvent::ToolResult {
                id: "c1".into(),
                tool: "shell".into(),
                exit_code: Some(0),
                killed: false,
                duration_s: 0.5,
                chars: 3,
                output_path: None,
                result: "hi\n".into(),
                ts: 14.0,
            },
            JournalEvent::Assistant {
                text: "The **answer**".into(),
                ts: 22.0,
            },
            JournalEvent::TurnEnd {
                status: "replied".into(),
                summary: String::new(),
                ts: 22.0,
            },
        ] {
            append_journal(files, &event).unwrap();
        }
        let html = render_session(&SessionMeta::default(), files, Format::Html).unwrap();
        let work_start = html.find("<details class=\"work\">").expect("work disclosure");
        let summary_end = html[work_start..].find("</summary>").unwrap() + work_start;
        let summary = &html[work_start..summary_end];
        assert!(summary.contains("Worked for 12s"), "{summary}");
        // Intermediate text and tool output are inside the folded work. The reasoning's own
        // nested disclosure ends with the same closing tag, so the work block ends at the last
        // one before the final reply.
        let work_body_start = html.find("<div class=\"wbody\">").unwrap();
        let final_reply = html.find("<strong>answer</strong>").unwrap();
        let work_body_end = html[work_body_start..final_reply].rfind("</div></details>").unwrap() + work_body_start;
        let body = &html[work_body_start..work_body_end];
        assert!(body.contains("thinking..."));
        assert!(body.contains("working on it"));
        assert!(body.contains("echo hi"));
        // The final reply sits after the disclosure, in its own reply entry.
        let reply_wrapper = html[..final_reply].rfind("<div class=\"entry reply\">").unwrap();
        assert!(reply_wrapper > work_body_end);
        assert!(html[final_reply..].starts_with("<strong>answer</strong></p>"));
        // The six stat boxes are gone, replaced by compact meta lines.
        assert!(!html.contains("class=\"stat\""));
    }

    #[test]
    fn an_unfinished_turn_keeps_its_work_disclosure_open() {
        let session = TempSession::new();
        let files = &session.files;
        for event in [
            JournalEvent::User {
                text: "do it".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: 10.0,
            },
            JournalEvent::ToolCall {
                id: "c1".into(),
                tool: "shell".into(),
                args: serde_json::json!({"command": "sleep 9"}),
                ts: 11.0,
            },
            JournalEvent::ToolResult {
                id: "c1".into(),
                tool: "shell".into(),
                exit_code: None,
                killed: true,
                duration_s: 9.0,
                chars: 0,
                output_path: None,
                result: String::new(),
                ts: 20.0,
            },
            JournalEvent::TurnEnd {
                status: "error".into(),
                summary: "Stopped.".into(),
                ts: 20.0,
            },
        ] {
            append_journal(files, &event).unwrap();
        }
        let html = render_session(&SessionMeta::default(), files, Format::Html).unwrap();
        assert!(html.contains("<details class=\"work\" open>"), "{html}");
        assert!(html.contains("The turn failed: Stopped."));
    }

    #[test]
    fn steer_is_an_amber_card_outside_the_folded_work() {
        let session = TempSession::new();
        let files = &session.files;
        for event in [
            JournalEvent::User {
                text: "start".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: 1.0,
            },
            JournalEvent::ToolCall {
                id: "c1".into(),
                tool: "shell".into(),
                args: serde_json::json!({"command": "sleep"}),
                ts: 2.0,
            },
            JournalEvent::Steer {
                text: "actually stop".into(),
                images: vec!["0001.png".into()],
                audio: vec!["clip.wav".into()],
                files: vec!["report.pdf".into()],
                ts: 3.0,
            },
            JournalEvent::ToolResult {
                id: "c1".into(),
                tool: "shell".into(),
                exit_code: Some(0),
                killed: false,
                duration_s: 1.0,
                chars: 0,
                output_path: None,
                result: String::new(),
                ts: 4.0,
            },
            JournalEvent::Assistant {
                text: "done".into(),
                ts: 5.0,
            },
            JournalEvent::TurnEnd {
                status: "replied".into(),
                summary: String::new(),
                ts: 5.0,
            },
        ] {
            append_journal(files, &event).unwrap();
        }
        let html = render_session(&SessionMeta::default(), files, Format::Html).unwrap();
        assert!(html.contains("entry steer"));
        assert!(html.contains("Steer · sent while the model worked"));
        assert!(html.contains("actually stop"));
        assert!(html.contains("<li>Image 1</li>"));
        assert!(html.contains("<li>Audio Clip 1</li>"));
        assert!(html.contains("<li>report.pdf</li>"));
        // The steer card sits between two separate work disclosures, never inside one.
        let steer = html.find("entry steer").unwrap();
        assert_eq!(html[..steer].matches("<details class=\"work\">").count(), 1);
        assert!(html[..steer].contains("</details>"));
        let markdown = render_session(&SessionMeta::default(), files, Format::Markdown).unwrap();
        assert!(markdown.contains("### Steer (sent while the model worked)"));
        assert!(markdown.contains("- report.pdf"));
    }

    #[test]
    fn palette_variables_cover_both_themes() {
        let css = stylesheet();
        assert!(css.contains(":root {--bg:#ffffff"), "light bg");
        assert!(css.contains("--link:#007387"), "light link");
        assert!(css.contains("@media (prefers-color-scheme: dark)"));
        assert!(css.contains("--link:#0096af"), "dark link");
        assert!(css.contains("--t-k:#a33b75"), "light keyword");
        assert!(css.contains("--t-k:#e5a0cb"), "dark keyword");
        assert!(css.contains("a { color:var(--link)"));
    }
}
