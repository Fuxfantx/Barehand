//! Markdown and HTML exports of a conversation from its journal.
//!
//! The journal is the display source, so the export includes commands, outputs, context edits and
//! failures even when the model later removed them from its own transcript. The HTML companion is a
//! self-contained file: assistant Markdown is rendered with pulldown-cmark, user text and raw HTML
//! are escaped, stored images are embedded as data URLs, fenced code is highlighted with the GUI
//! lexer and the colors come from the GUI palettes. Each turn's work folds into a disclosure above
//! its final reply.

use std::fmt::Write;
use std::io::{Read, Seek, SeekFrom};
use std::iter::Take;
use std::path::{Component, Path};
use std::str::Lines;
use std::sync::atomic::{AtomicBool, Ordering};

use barehand_core::paths::is_safe_component;
use barehand_core::session::{JournalEvent, RunState, SessionFiles, SessionMeta, load_run_state};
use barehand_core::time::now_unix;
use barehand_ui::theme::Palette;
use egui::Color32;
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use serde_json::Value;

use crate::format_count;
use crate::gui::syntax::{self, SyntaxKind};
use crate::math_render::{markdown_options, prepare_markdown, render_formula, restore_code_dollars};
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
    let saved = match load_run_state(files) {
        Ok(run) => run,
        Err(barehand_core::Error::Json { .. }) => RunState::default(),
        Err(error) => return Err(error.to_string()),
    };
    let mut writer = Writer {
        meta,
        files,
        run: RunState::default(),
        out: String::new(),
        kind: format,
        pending: None,
        console: None,
        tool_calls: 0,
        edits: 0,
        work: None,
        reply: None,
    };
    barehand_core::journal::try_visit(files, |event| writer.event(event)).map_err(|e| e.to_string())?;
    // As in the runtime, the journal and saved counters overlap. Steps can restore a missing or
    // stale checkpoint; saved usage also covers cache refreshes and calls predating a rewind.
    let run = &mut writer.run;
    run.turns = run.turns.max(saved.turns);
    run.input_tokens = run.input_tokens.max(saved.input_tokens);
    run.cached_tokens = run.cached_tokens.max(saved.cached_tokens).min(run.input_tokens);
    run.output_tokens = run.output_tokens.max(saved.output_tokens);
    Ok(writer.finish())
}

/// The user's own message without the one-time environment block.
fn user_text(text: &str) -> &str {
    let text = match text.strip_prefix("<context>") {
        Some(rest) => rest.split_once("</context>").map_or(text, |(_, after)| after),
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
        let text = crate::compact_text(description);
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

/// A capture is either complete, or just two bounded windows. In particular a command that
/// produced one enormous line must not make an export allocate or scan the entire file.
struct Capture {
    head: String,
    tail: Option<String>,
}

const CAPTURE_EDGE: usize = 128 * 1024;

fn output_file(files: &SessionFiles, output_path: Option<&str>, command: &str) -> Option<Capture> {
    let relative = output_path?;
    let path = Path::new(relative);
    let safe = !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if !safe {
        return None;
    }
    let mut file = std::fs::File::open(files.dir.join(path)).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let len = metadata.len();
    // Include the complete `$ command\r\n` prefix even for a multi-line command.
    let first = CAPTURE_EDGE + command.len() + 4;
    let large = len > (first + CAPTURE_EDGE) as u64;
    let mut head = vec![0; if large { first } else { len as usize }];
    file.read_exact(&mut head).ok()?;
    let tail = if large {
        file.seek(SeekFrom::Start(len - CAPTURE_EDGE as u64)).ok()?;
        let mut tail = vec![0; CAPTURE_EDGE];
        file.read_exact(&mut tail).ok()?;
        // Discard only the incomplete UTF-8 characters at our artificial cuts. Other decoding
        // failures, like I/O failures, should still use the journal's decoded preview.
        if let Err(error) = std::str::from_utf8(&head)
            && error.error_len().is_none()
        {
            head.truncate(error.valid_up_to());
        }
        let split = tail.iter().take(3).take_while(|&&b| b & 0xc0 == 0x80).count();
        tail.drain(..split);
        Some(String::from_utf8(tail).ok()?)
    } else {
        None
    };
    Some(Capture {
        head: String::from_utf8(head).ok()?,
        tail,
    })
}

/// Only the capture file has a `$ command` prefix. A journal fallback may itself start with `$ `.
fn captured_output<'a>(file: Option<&'a str>, command: &str, fallback: &'a str) -> &'a str {
    let Some(file) = file else { return fallback };
    let Some(rest) = file.strip_prefix("$ ") else {
        return file;
    };
    if let Some(after) = rest.strip_prefix(command)
        && let Some(output) = after.strip_prefix('\n').or_else(|| after.strip_prefix("\r\n"))
    {
        return output;
    }
    rest.split_once('\n').map_or("", |(_, output)| output)
}

/// Iterate only the displayed lines, without copying them into another string.
#[derive(Clone)]
struct Clipped<'a> {
    head: Take<Lines<'a>>,
    tail: Lines<'a>,
    /// There is no exact line count when we sought past the middle of a large file.
    omitted: Option<usize>,
}

impl<'a> Clipped<'a> {
    /// Locate the tail from the end, not by walking the omitted middle again for each pass
    /// (the Markdown fence needs to inspect the visible lines before writing them).
    fn last_lines(text: &'a str, count: usize) -> Lines<'a> {
        if count == 0 {
            return "".lines();
        }
        let start = text.rmatch_indices('\n').nth(count - 1).map_or(0, |(i, _)| i + 1);
        text[start..].lines()
    }

    fn new(text: &'a str, max: usize) -> Self {
        let text = text.trim_end_matches(['\r', '\n']);
        let omitted = text.lines().count().saturating_sub(max);
        let first = if omitted > 0 { max / 2 } else { max };
        Self {
            head: text.lines().take(first),
            tail: Self::last_lines(text, max - first),
            omitted: Some(omitted),
        }
    }

    fn output(file: Option<&'a Capture>, command: &str, fallback: &'a str, max: usize) -> Self {
        let head = captured_output(file.map(|f| f.head.as_str()), command, fallback);
        let Some(tail) = file.and_then(|f| f.tail.as_deref()) else {
            return Self::new(head, max);
        };
        let tail = tail.trim_end_matches(['\r', '\n']);
        let first = max / 2;
        Self {
            head: head.trim_end_matches('\r').lines().take(first),
            tail: Self::last_lines(tail, max - first),
            omitted: None,
        }
    }

    fn write_to(self, out: &mut String, append: impl Fn(&mut String, &str)) {
        let line = |out: &mut String, line: &str| {
            append(out, line);
            out.push('\n');
        };
        for text in self.head {
            line(out, text);
        }
        match self.omitted {
            Some(0) => {}
            Some(omitted) => writeln!(out, "… {omitted} lines …").unwrap(),
            None => out.push_str("… output omitted …\n"),
        }
        for text in self.tail {
            line(out, text);
        }
    }
}

impl<'a> Iterator for Clipped<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        self.head.next().or_else(|| self.tail.next())
    }
}

/// The fence around one Markdown console block: four backticks, or one more than the longest run
/// of backticks in the block's command or output. A line of backticks as long as the fence would
/// close the block early, and the rest of the output would then be read as document Markdown.
fn console_fence<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let needed = parts.into_iter().map(crate::backtick_run).max().unwrap_or_default() + 1;
    "`".repeat(needed.max(4))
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
    let summary = tool_summary(&pending.args, shell);
    let arg = crate::single_line(&summary);
    let (side, bad) = tool_side(outcome);
    out.push_str(if bad {
        "<div class=\"entry\"><details class=\"tool bad\"><summary><span class=\"dot\">●</span><span class=\"name\">"
    } else {
        "<div class=\"entry\"><details class=\"tool\"><summary><span class=\"dot\">●</span><span class=\"name\">"
    });
    esc_into(out, if shell { "Shell" } else { pending.tool.as_str() });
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
            let file = output_file(files, outcome.output_path.as_deref(), command);
            if outcome.output_path.is_some() && file.is_none() {
                out.push_str("<div class=\"note bad\">Saved output unavailable. Showing journal text.</div>");
            }
            let clipped = Clipped::output(file.as_ref(), command, &outcome.result, 400);
            if clipped.omitted != Some(0) || clipped.clone().next().is_some() {
                out.push_str("<pre class=\"out\">");
                clipped.write_to(out, esc_into);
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
        write!(side, " · {:.1}s", outcome.duration).unwrap();
    }
    let bad = outcome.killed || outcome.exit_code.is_some_and(|code| code != 0);
    (side, bad)
}

/// Whether a link destination may stay a clickable anchor in the standalone export. Only web and
/// mail links do; relative paths, `file://` URLs and anchors keep their text but lose the anchor,
/// because a standalone page cannot open the reader's editor.
fn external_link(url: &str) -> bool {
    let url = url.trim();
    ["http://", "https://", "mailto:"].iter().any(|prefix| {
        url.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    })
}

/// Render Markdown as HTML for the standalone export.
///
/// Raw HTML is shown as text, images are dropped (the exporter embeds the session's own images
/// itself), external links keep a clickable anchor with `rel="noreferrer"`, local links keep only
/// their text, math becomes light/dark images and fenced code is highlighted by the GUI lexer.
fn markdown_html(text: &str) -> String {
    let mut html = HtmlOut::default();
    html.render(text, None, |_| false);
    html.out
}

/// Render a local document on the WebView reader. Bound both the input and the
/// expanded page: a few lines of math can produce many embedded PNGs.
pub(crate) fn markdown_preview(path: &Path, workspace: Option<&Path>, cancel: &AtomicBool) -> Result<String, String> {
    const MAX_PAGE: usize = 8 * 1024 * 1024;
    let bytes = crate::read_bounded(path, barehand_platform::webview::MAX_MARKDOWN_SOURCE)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "Markdown preview requires UTF-8 text.")?;
    let title = path.file_name().unwrap_or_default().to_string_lossy();
    let mut html = HtmlOut {
        out: html_head(&esc(&title)),
        ..Default::default()
    };
    html.raw("<article class=\"reply\">\n");
    let mut images = DocumentImages::new(path, workspace);
    html.render(text.trim_start_matches('\u{feff}'), Some(&mut images), |size| {
        size > MAX_PAGE || cancel.load(Ordering::Relaxed)
    });
    html.raw("</article></main></body></html>");
    if html.out.len() - images.written > MAX_PAGE {
        return Err("This Markdown document is too large for an in-browser preview.".into());
    }
    Ok(html.out)
}

/// Preview-only. Exporting a transcript must never cause reads of Markdown destinations.
struct DocumentImages<'a> {
    folder: &'a Path,
    root: &'a Path,
    attempts: usize,
    written: usize,
    pixels_left: u64,
}

impl<'a> DocumentImages<'a> {
    fn new(path: &'a Path, workspace: Option<&'a Path>) -> Self {
        let folder = path.parent().unwrap_or(path);
        let root = workspace
            .filter(|root| root.is_absolute() && folder.starts_with(root))
            .unwrap_or(folder);
        Self {
            folder,
            root,
            attempts: 0,
            written: 0,
            pixels_left: 32_000_000,
        }
    }

    fn push(&mut self, out: &mut String, src: &str, alt: &str, linked: bool) -> Option<()> {
        use crate::{gui::file_links, media};
        // Reserve the text/math budget even if an image is missing or too large.
        let available = (8 * 1024 * 1024usize).checked_sub(self.written)?;
        if available < 1024 || self.attempts >= 48 || self.pixels_left == 0 {
            return None;
        }
        let name = media::local_link_source(src)?;
        let path = self.folder.join(name);
        self.attempts += 1;
        let path = file_links::document_image(&path, self.root)?;
        let data = crate::read_bounded(&path, media::MAX_DECODE_BYTES).ok()?;
        let format = image::guess_format(&data).ok()?;
        let decoded = media::decode_image(&data).ok()?;
        let pixels = u64::from(decoded.width()) * u64::from(decoded.height());
        if pixels > self.pixels_left {
            self.pixels_left = 0;
            return None;
        }
        self.pixels_left -= pixels;
        let id = self.attempts;
        let start = out.len();
        let tag = |out: &mut String, mime: &str, bytes: &[u8]| {
            out.push_str("<img loading=\"lazy\" decoding=\"async\" alt=\"");
            esc_into(out, alt);
            let _ = write!(out, "\" src=\"data:{mime};base64,");
            barehand_core::base64::encode_into(out, bytes);
            out.push_str("\">");
        };
        let encoded = data.len().div_ceil(3) * 4;
        let copies = if linked { 1 } else { 2 };
        // Prefer the original (also the target of Copy/Save). Only resample to fit
        // the page budget; encode once and reuse the exact URI inside the popover.
        let thumb;
        let (mime, bytes) = if (encoded + alt.len() + 256) * copies <= available {
            (format.to_mime_type(), data.as_slice())
        } else {
            thumb = media::encode_png(&media::preview_pixels(&decoded, 768))?;
            ("image/png", thumb.as_slice())
        };
        // A native popover supports keyboard activation, light dismiss and Escape under
        // the same script-free sandbox as Office previews. Keep real img menu targets.
        if linked {
            out.push_str("<span class=\"md-picture\">");
        } else {
            let _ = write!(out, "<button class=\"md-picture\" popovertarget=\"pic-{id}\">");
        }
        let img = out.len();
        tag(out, mime, bytes);
        let end = out.len();
        if linked {
            out.push_str("</span>");
        } else {
            let _ = write!(
                out,
                "</button><button class=\"md-zoom\" popover id=\"pic-{id}\" popovertarget=\"pic-{id}\" popovertargetaction=\"hide\">"
            );
            out.extend_from_within(img..end);
            out.push_str("</button>");
        }
        let used = out.len() - start;
        if used > available {
            out.truncate(start);
            return None;
        }
        self.written += used;
        Some(())
    }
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
    /// Whether the current table is in its header row.
    head: bool,
}

impl HtmlOut {
    fn render(&mut self, text: &str, mut images: Option<&mut DocumentImages>, stop: impl Fn(usize) -> bool) {
        let source = prepare_markdown(text);
        let mut events = Parser::new_ext(&source, markdown_options());
        while let Some(event) = events.next() {
            let image_bytes = images.as_ref().map_or(0, |images| images.written);
            if stop(self.out.len() - image_bytes) {
                return;
            }
            if let Event::Start(Tag::Image { dest_url, .. }) = event {
                let alt = crate::media::collect_image_alt(&mut events);
                if let Some(images) = &mut images {
                    let linked = self.links.last().copied().unwrap_or(false);
                    if images.push(&mut self.out, &dest_url, &alt, linked).is_some() {
                        self.newline = false;
                    } else {
                        self.text(&alt);
                    }
                }
                continue;
            }
            if let Event::Start(Tag::CodeBlock(kind)) = &event {
                let lang = match kind {
                    CodeBlockKind::Indented => "",
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or_default(),
                };
                let mut code = String::new();
                for inner in events.by_ref() {
                    match inner {
                        Event::Text(text) => code.push_str(&text),
                        Event::End(TagEnd::CodeBlock) => break,
                        _ => {}
                    }
                }
                self.code_block(lang, &code, &|size| stop(size - image_bytes));
                continue;
            }
            match event {
                Event::Start(tag) => self.start(tag),
                Event::End(tag) => self.end(tag),
                Event::Text(text) => self.text(&text),
                Event::Code(code) => {
                    self.raw("<code>");
                    self.text(&restore_code_dollars(&code));
                    self.raw("</code>");
                }
                Event::InlineMath(formula) => {
                    let html = math_html(&formula, false);
                    self.raw(&html);
                }
                Event::DisplayMath(formula) => {
                    let html = math_html(&formula, true);
                    self.raw(&html);
                }
                Event::Html(raw) | Event::InlineHtml(raw) => self.text(&raw),
                Event::FootnoteReference(name) => {
                    self.raw("<sup>");
                    self.text(&name);
                    self.raw("</sup>");
                }
                Event::SoftBreak => self.raw("\n"),
                Event::HardBreak => self.raw("<br>\n"),
                Event::Rule => self.block("<hr>"),
                Event::TaskListMarker(checked) => self.raw(if checked {
                    "<input type=\"checkbox\" disabled checked> "
                } else {
                    "<input type=\"checkbox\" disabled> "
                }),
            }
        }
    }

    /// A fenced or indented code block, highlighted by the GUI lexer when it knows the language.
    fn code_block(&mut self, lang: &str, code: &str, stop: &impl Fn(usize) -> bool) {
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
        if let Some(lexer) = syntax::Highlighter::new(lang, code) {
            let mut state = syntax::LexState::default();
            for (index, line) in code.split('\n').enumerate() {
                if stop(self.out.len()) {
                    return;
                }
                if index != 0 {
                    self.out.push('\n');
                }
                lexer.spans(line, &mut state, |text, kind| {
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
                        esc_into(&mut self.out, text);
                    } else {
                        self.out.push_str("<span class=\"");
                        self.out.push_str(class);
                        self.out.push_str("\">");
                        esc_into(&mut self.out, text);
                        self.out.push_str("</span>");
                    }
                });
            }
        } else {
            esc_into(&mut self.out, code);
        }
        self.out.push_str("</code></pre>\n");
        self.newline = true;
    }

    /// Inline HTML: written directly, without a separating newline.
    fn raw(&mut self, html: &str) {
        self.out.push_str(html);
        self.newline = html.ends_with('\n');
    }

    /// Escaped inline text.
    fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        esc_into(&mut self.out, text);
        self.newline = text.ends_with('\n');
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
            Tag::Heading { level, .. } => self.open(&format!("<{level}>")),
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
            Tag::CodeBlock(_) | Tag::Image { .. } => {}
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
            Tag::TableCell => self.raw(if self.head { "<th>" } else { "<td>" }),
            Tag::Emphasis => self.raw("<em>"),
            Tag::Strong => self.raw("<strong>"),
            Tag::Strikethrough => self.raw("<del>"),
            Tag::Link { dest_url, title, .. } => {
                // Only external links keep an anchor. A local link leaves its text in the page;
                // the matching end knows nothing was opened because the stack tracks the kind.
                if external_link(&dest_url) {
                    self.raw("<a href=\"");
                    esc_href(&mut self.out, &dest_url);
                    if !title.is_empty() {
                        self.raw("\" title=\"");
                        esc_into(&mut self.out, &title);
                    }
                    self.raw("\" rel=\"noreferrer\">");
                    self.links.push(true);
                } else {
                    self.links.push(false);
                }
            }
            Tag::HtmlBlock => self.open("<div class=\"raw\">"),
            _ => {}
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
            TagEnd::TableCell => self.raw(if self.head { "</th>" } else { "</td>" }),
            TagEnd::Emphasis => self.raw("</em>"),
            TagEnd::Strong => self.raw("</strong>"),
            TagEnd::Strikethrough => self.raw("</del>"),
            TagEnd::Link => {
                if self.links.pop().unwrap_or(false) {
                    self.raw("</a>");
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

/// A journal written out one event at a time into exactly one output string, as Markdown or HTML.
struct Writer<'a> {
    meta: &'a SessionMeta,
    files: &'a SessionFiles,
    run: RunState,
    out: String,
    kind: Format,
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
    /// The body of the upcoming disclosure, written only once the turn is finished so its
    /// summary can carry the whole duration.
    body: String,
}
impl<'a> Writer<'a> {
    fn event(&mut self, event: JournalEvent) {
        match &event {
            JournalEvent::Step {
                input_tokens,
                cached_tokens,
                output_tokens,
                ..
            } => {
                self.run.turns = self.run.turns.saturating_add(1);
                self.run.input_tokens = self.run.input_tokens.saturating_add(input_tokens.unwrap_or_default());
                self.run.cached_tokens = self.run.cached_tokens.saturating_add(cached_tokens.unwrap_or_default());
                self.run.output_tokens = self.run.output_tokens.saturating_add(output_tokens.unwrap_or_default());
            }
            JournalEvent::ToolCall { .. } => self.tool_calls += 1,
            JournalEvent::Edit { .. } => self.edits += 1,
            _ => {}
        }
        match self.kind {
            Format::Markdown => self.markdown_event(&event),
            Format::Html => self.html_event(event),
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
                let cmd = command.as_deref().unwrap_or_default();
                let file = output_file(self.files, output_path.as_deref(), cmd);
                let output = Clipped::output(file.as_ref(), cmd, result, 60);
                let fence = console_fence(command.as_deref().into_iter().chain(output.clone()));
                self.out.push_str(&fence);
                self.out.push_str("console\n");
                if let Some(command) = &command {
                    self.out.push_str("$ ");
                    self.out.push_str(command);
                    self.nl();
                }
                if output_path.is_some() && file.is_none() {
                    self.out.push_str("[Saved output unavailable. Showing journal text.]\n");
                }
                output.write_to(&mut self.out, String::push_str);
                let status = if *killed {
                    "killed".to_owned()
                } else if let Some(code) = exit_code {
                    format!("exit {code}")
                } else {
                    "stopped".to_owned()
                };
                // A missing file falls back to the runtime's preview, which normally includes
                // the status already. Never strip a similar-looking line from a real capture.
                let status = format!("[{status}, {duration_s:.1}s]");
                if file.is_some() || result.lines().next_back() != Some(status.as_str()) {
                    writeln!(self.out, "{status}").unwrap();
                }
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
            // Metadata between a tool call and its result must not split the pair.
            JournalEvent::Step { .. } | JournalEvent::Changes { .. } => {}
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
        write(self.work.as_mut().map_or(&mut self.out, |work| &mut work.body));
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
        self.touch_work(ts);
        if final_reply {
            // The folded work comes before its answer.
            self.close_work(true);
        }
        self.write_work(|out| {
            out.push_str("<div class=\"entry reply\">");
            out.push_str(&rendered);
            out.push_str("</div>\n");
        });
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
        if work.body.trim().is_empty() {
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
            if !push_image_tag(&mut self.out, self.files, name) {
                self.out.push_str("<div class=\"chip\">Image unavailable · ");
                esc_into(&mut self.out, name);
                self.out.push_str("</div>");
            }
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
                self.out.push_str("<li>");
                esc_into(&mut self.out, crate::file_label(name));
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
                let text = barehand_core::transcript::display_note(text.into());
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
        let fence = console_fence([command.as_str()]);
        self.out.push_str(&fence);
        self.out.push_str("console\n$ ");
        self.out.push_str(&command);
        self.nl();
        self.out.push_str(&fence);
        self.nl();
        self.nl();
    }

    fn finish(mut self) -> String {
        self.flush_pending();
        self.flush_reply(false);
        self.close_work(false);
        match self.kind {
            Format::Markdown => {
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
            Format::Html => self.html_finish(),
        }
    }

    fn html_finish(mut self) -> String {
        let title = esc(&export_title(self.meta));
        let now = now_unix();
        let mut head = html_head(&title);
        let _ = write!(head, "<header><h1>{title}</h1><div class=\"meta\">");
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
        self.out.reserve(head.len() + self.meta.id.len() + 160);
        self.out.insert_str(0, &head);
        self.out.push_str("\n<footer>Exported from Barehand ");
        esc_into(&mut self.out, env!("CARGO_PKG_VERSION"));
        self.out.push_str(" on ");
        esc_into(&mut self.out, &barehand_platform::system::local_datetime(now));
        self.out.push_str(" · session ");
        esc_into(&mut self.out, &self.meta.id);
        self.out.push_str("</footer></main></body></html>\n");
        self.out
    }
}

fn html_head(title: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{title} · Barehand</title><style>{}</style></head><body><main>",
        stylesheet(),
    )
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
        whole => format!("{}%", u128::from(part) * 100 / u128::from(whole)),
    }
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
fn esc_href(out: &mut String, url: &str) {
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
        format!("Worked for {}", crate::Elapsed(elapsed))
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
.md-picture,.md-zoom {{ border:0; padding:0; background:none; color:inherit; }}
.md-picture {{ display:inline-block; max-width:100%; margin:4px 0; vertical-align:middle; border-radius:8px; }}
button.md-picture {{ cursor:zoom-in; }}
.md-picture img {{ display:block; max-width:100%; max-height:280px; border-radius:inherit; outline:1px solid var(--line); }}
.md-zoom {{ margin:auto; overflow:visible; cursor:zoom-out; }}
.md-zoom img {{ display:block; max-width:94vw; max-height:92vh; object-fit:contain; border-radius:8px; }}
.md-zoom::backdrop {{ background:rgb(0 0 0 / 65%); }}
@media (prefers-reduced-motion:no-preference) {{
  .md-zoom:popover-open {{ animation:zoom-in .18s cubic-bezier(.2,.8,.2,1); }}
  @keyframes zoom-in {{ from {{ opacity:0; transform:scale(.96); }} }}
}}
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
    fn markdown_file_uses_the_reply_renderer_without_loading_user_html_or_remote_images() {
        let session = TempSession::new();
        let path = session.files.dir.join("A & B # 中文.md");
        let source = "# 标题\n\n**strong**\n\n```rust\nfn main() {}\n```\n\n|A|B|\n|---|---|\n|1|2|\n\n<script>bad()</script>\n\n![x](https://example.org/pixel)";
        std::fs::write(&path, format!("\u{feff}{source}")).unwrap();
        let html = markdown_preview(&path, None, &AtomicBool::new(false)).unwrap();
        assert!(html.contains("<title>A &amp; B # 中文.md · Barehand</title>"));
        assert!(html.contains("<article class=\"reply\">"));
        assert!(html.contains(&markdown_html(source.split("![").next().unwrap())));
        assert!(html.contains("<p>x</p>"));
        assert!(html.contains("<h1>标题</h1>") && html.contains("<table>"));
        assert!(html.contains("class=\"t-k\"") && html.contains("prefers-color-scheme: dark"));
        assert!(!html.contains("<script>") && !html.contains("example.org"));
        std::fs::write(&path, [0xff]).unwrap();
        assert!(markdown_preview(&path, None, &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn document_images_resolve_only_the_destination_and_keep_the_page_sandboxed() {
        let session = TempSession::new();
        let root = &session.files.dir;
        let folder = root.join("literal%20 #目录");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("doc.md");
        let image = image::RgbaImage::from_pixel(20, 10, image::Rgba([20, 30, 40, 255]));
        image.save(folder.join("a b#1.png")).unwrap();
        image.save(root.join("parent.png")).unwrap();
        std::fs::write(folder.join("bad.png"), "<svg onload='run()'>").unwrap();
        let source = r#"![*local* & "label"](a%20b%231.png?rev=3#x) ![up](../parent.png) ![bad](bad.png) ![network](https://invalid.example/a) `![example](a%20b%231.png)`"#;
        std::fs::write(&path, source).unwrap();
        let render = |root| markdown_preview(&path, root, &AtomicBool::default()).unwrap();
        let html = render(Some(root));
        assert_eq!(html.matches("<button class=\"md-picture\"").count(), 2);
        assert_eq!(html.matches("src=\"data:image/png;base64,").count(), 4);
        assert!(html.contains("popover id=\"pic-1\"") && html.contains("popovertargetaction=\"hide\""));
        assert!(html.contains("local &amp; &quot;label&quot;"));
        assert!(html.contains("bad network") && !html.contains("invalid.example") && !html.contains("<svg"));
        assert_eq!(render(None).matches("<button class=\"md-picture\"").count(), 1);
        assert!(!markdown_html(source).contains("<img"));
    }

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
                sleep_end: None,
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
    fn step_totals_recover_missing_state_without_adding_overlapping_saved_usage() {
        let session = TempSession::new();
        let files = &session.files;
        for event in [
            JournalEvent::Step {
                model: None,
                input_tokens: Some(12),
                cached_tokens: Some(5),
                output_tokens: Some(3),
                decode_s: 0.0,
            },
            JournalEvent::Step {
                model: None,
                input_tokens: Some(8),
                cached_tokens: None,
                output_tokens: Some(4),
                decode_s: 0.0,
            },
            JournalEvent::ToolCall {
                id: "1".into(),
                tool: "clock.curr_time".into(),
                args: serde_json::json!({}),
                ts: 1.0,
            },
        ] {
            append_journal(files, &event).unwrap();
        }
        let meta = SessionMeta::default();
        let md = render_session(&meta, files, Format::Markdown).unwrap();
        assert!(md.contains("2 model calls · 1 tool calls · input 20 tokens (25% cached) · output 7"));
        let mut saved = RunState {
            turns: 2,
            input_tokens: 30,
            cached_tokens: 15,
            output_tokens: 7,
            ..RunState::default()
        };
        save_run_state(files, &saved).unwrap();
        let html = render_session(&meta, files, Format::Html).unwrap();
        assert!(html.contains("2 model calls") && html.contains("1 tool calls"));
        assert!(html.contains("30 input tokens (50% cached)") && html.contains("7 output tokens"));
        saved.cached_tokens = u64::MAX;
        save_run_state(files, &saved).unwrap();
        assert!(
            render_session(&meta, files, Format::Markdown)
                .unwrap()
                .contains("30 tokens (100% cached)")
        );
        std::fs::write(files.state_meta(), b"{").unwrap();
        assert_eq!(render_session(&meta, files, Format::Markdown).unwrap(), md);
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
            append_journal(
                files,
                &JournalEvent::Step {
                    model: None,
                    input_tokens: Some(20),
                    cached_tokens: Some(5),
                    output_tokens: Some(1),
                    decode_s: 0.0,
                },
            )
            .unwrap();
        }
        save_run_state(
            files,
            &RunState {
                turns: 2,
                input_tokens: 40,
                cached_tokens: 10,
                output_tokens: 2,
                ..RunState::default()
            },
        )
        .unwrap();
        crate::rewind::truncate_conversation(files, 1).unwrap();
        for format in [Format::Markdown, Format::Html] {
            let text = render_session(&SessionMeta::default(), files, format).unwrap();
            assert!(text.contains("kept"));
            assert!(!text.contains("discard") && !text.contains("data:image/png;base64,"));
            // Rewinding display history does not undo the usage already billed to this session.
            assert!(text.contains("2 model calls") && text.contains("25% cached"));
        }
        save_run_state(files, &RunState::default()).unwrap();
        let md = render_session(&SessionMeta::default(), files, Format::Markdown).unwrap();
        assert!(md.contains("1 model calls · 0 tool calls · input 20 tokens (25% cached) · output 1"));
    }

    #[test]
    fn html_export_escapes_html_blocks_unsafe_links_and_embeds_images() {
        let session = TempSession::new();
        let files = &session.files;
        std::fs::write(files.images().join("0001.png"), b"fakepng").unwrap();
        for event in [
            JournalEvent::User {
                text: "<script>alert(1)</script>".into(),
                images: vec!["0001.png".into(), "missing&.png".into()],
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
        assert!(text.contains("Image unavailable · missing&amp;.png"));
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
    fn html_uses_matching_headings_task_markers_and_skips_entire_nested_image_descriptions() {
        let html =
            markdown_html("# Alpha\n\n### Beta\n\n- [x] checked\n- [ ] todo\n\n![*outer ![inner](a) leaked*](b) after");
        assert!(
            html.contains("<h1>Alpha</h1>") && html.contains("<h3>Beta</h3>"),
            "{html}"
        );
        assert!(
            html.contains("disabled checked> checked") && html.contains("disabled> todo"),
            "{html}"
        );
        assert!(
            html.contains("after") && !html.contains("leaked") && !html.contains("</em>"),
            "{html}"
        );
    }

    #[test]
    fn capture_prefix_and_clipping_do_not_lose_or_misplace_shell_output() {
        assert_eq!(captured_output(None, "pwd", "$ real output"), "$ real output");
        assert_eq!(captured_output(Some("$ one\ntwo\nresult"), "one\ntwo", ""), "result");
        let mut out = String::new();
        Clipped::new("<a>\r\nb\nc\nd\n<e>\n", 2).write_to(&mut out, esc_into);
        assert_eq!(out, "&lt;a&gt;\n… 3 lines …\n&lt;e&gt;\n");
        assert_eq!(Clipped::new("\r\n\n", 2).count(), 0);
        assert_eq!(
            Clipped::new("a\r\n\r\nc\nd\r\n\n", 3).collect::<Vec<_>>(),
            ["a", "c", "d"]
        );
        assert_eq!(Clipped::new("a\nb\nc\n", 3).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!(console_fence(Clipped::new("first\n``````````\n````", 2)), "`````");
        assert_eq!(percent(u64::MAX, u64::MAX, ""), "100%");
        assert_eq!(user_text("<context>is literal"), "<context>is literal");
    }

    #[test]
    fn export_reports_read_failures_and_keeps_unanswered_calls_at_eof() {
        let session = TempSession::new();
        let files = &session.files;
        let meta = SessionMeta::default();
        assert!(render_session(&meta, files, Format::Html).is_err());
        for event in [
            JournalEvent::ToolCall {
                id: "1".into(),
                tool: "shell".into(),
                args: serde_json::json!({"command":"echo one"}),
                ts: 1.0,
            },
            JournalEvent::Step {
                model: None,
                input_tokens: None,
                cached_tokens: None,
                output_tokens: None,
                decode_s: 0.0,
            },
            JournalEvent::ToolResult {
                sleep_end: None,
                id: "1".into(),
                tool: "shell".into(),
                exit_code: Some(0),
                killed: false,
                duration_s: 0.1,
                chars: 3,
                output_path: Some("log/outputs/missing.txt".into()),
                result: "$ <one>\n[exit 0, 0.1s]".into(),
                ts: 2.0,
            },
            JournalEvent::ToolCall {
                id: "2".into(),
                tool: "shell".into(),
                args: serde_json::json!({"command":"unfinished"}),
                ts: 3.0,
            },
        ] {
            append_journal(files, &event).unwrap();
        }
        let html = render_session(&meta, files, Format::Html).unwrap();
        assert_eq!(html.matches("<details class=\"tool").count(), 2);
        assert_eq!(html.matches("interrupted").count(), 1);
        assert!(html.contains("unfinished"));
        assert!(html.contains("Saved output unavailable") && html.contains("$ &lt;one&gt;"));
        let md = render_session(&meta, files, Format::Markdown).unwrap();
        assert!(md.contains("Saved output unavailable") && md.contains("$ <one>"));
        assert_eq!(md.matches("[exit 0, 0.1s]").count(), 1);
        std::fs::create_dir_all(files.state_meta()).unwrap();
        assert!(
            render_session(&meta, files, Format::Markdown)
                .unwrap_err()
                .contains("meta.json")
        );
    }

    #[test]
    fn large_capture_skips_the_middle_and_keeps_visible_edges_for_both_formats() {
        let session = TempSession::new();
        let files = &session.files;
        let command = "echo one\necho two";
        let mut bytes = format!("$ {command}\r\n").into_bytes();
        let prefix = bytes.len();
        let mut tail = String::new();
        for i in 0..250 {
            bytes.extend_from_slice(format!("first {i}\r\n").as_bytes());
            writeln!(tail, "last {i}\r").unwrap();
        }
        // Both cuts land inside a UTF-8 character. Invalid bytes in the skipped middle must
        // not cause a fallback, and neither edge should include a replacement character.
        bytes.resize(prefix + CAPTURE_EDGE - 1, b'x');
        bytes.extend_from_slice("界".as_bytes());
        bytes.push(0xff);
        bytes.extend_from_slice("界".as_bytes());
        bytes.resize(bytes.len() + CAPTURE_EDGE - 1 - tail.len(), b'\n');
        bytes.extend_from_slice(tail.as_bytes());
        let path = "log/outputs/large.txt";
        std::fs::write(files.dir.join(path), bytes).unwrap();
        let file = output_file(files, Some(path), command).unwrap();
        assert_eq!(file.head.len(), prefix + CAPTURE_EDGE - 1);
        assert_eq!(file.tail.as_ref().unwrap().len(), CAPTURE_EDGE - 1);
        for limit in [60, 400] {
            let mut shown = String::new();
            Clipped::output(Some(&file), command, "fallback", limit).write_to(&mut shown, String::push_str);
            let half = limit / 2;
            assert!(shown.starts_with("first 0\n") && shown.ends_with("last 249\n"));
            assert!(shown.contains(&format!(
                "first {}\n… output omitted …\nlast {}\n",
                half - 1,
                250 - half
            )));
            assert_eq!(shown.lines().count(), limit + 1);
        }
        // The byte limit still applies without any line breaks to use as cut points.
        let line = format!("$ {command}\n<first>{}<last>", "界".repeat(CAPTURE_EDGE));
        std::fs::write(files.dir.join(path), line).unwrap();
        let file = output_file(files, Some(path), command).unwrap();
        let mut html = String::new();
        Clipped::output(Some(&file), command, "fallback", 400).write_to(&mut html, esc_into);
        assert!(html.starts_with("&lt;first&gt;界") && html.ends_with("界&lt;last&gt;\n"));
        assert!(html.contains("… output omitted …") && !html.contains('\u{fffd}'));
    }

    #[test]
    fn long_outputs_keep_their_first_and_last_lines() {
        let text = (0..1000).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let mut clipped = Clipped::new(&text, 60);
        assert_eq!(clipped.omitted, Some(940));
        let kept: Vec<&str> = clipped.by_ref().collect();
        assert_eq!(kept.len(), 60);
        assert_eq!(kept[0], "line 0");
        assert_eq!(kept[29], "line 29");
        assert_eq!(kept[30], "line 970");
        assert_eq!(kept[59], "line 999");
        let mut short = Clipped::new("a\nb\n", 60);
        assert_eq!(short.omitted, Some(0));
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
                sleep_end: None,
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
        let mut url = String::new();
        esc_href(&mut url, "https://example.com/s?a=1&copy=2");
        assert_eq!(url, "https://example.com/s?a=1&amp;copy=2");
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
                phases: None,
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
                sleep_end: None,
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
                sleep_end: None,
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
                sleep_end: None,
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
