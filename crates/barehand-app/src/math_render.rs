//! Shared TeX math preparation and rendering for the reply view and HTML export.
//!
//! Markdown parsing happens after math delimiters are turned into the dollar forms pulldown
//! understands. Rendering is a pure PNG operation so the GUI can wrap it in cached textures while
//! the exporter embeds the same pixels as data URLs.

use pulldown_cmark::Options;
use std::borrow::Cow;
use std::cell::OnceCell;

use latex_rust::{
    Dim, EnvRow, EqNumber, MathFont, MathNode, MathStyle, PngBackground, PngOptions, layout_with_em_size_pt,
    parse as parse_tex, render_png,
};

pub(crate) const MAX_SOURCE_BYTES: usize = 16_384;
const MAX_RENDER_EDGE: f32 = 4096.0;
const MAX_RENDER_PIXELS: f32 = 4_000_000.0;
const BARE_ENVIRONMENTS: [&str; 6] = ["equation", "equation*", "align", "align*", "gather", "gather*"];

thread_local! {
    static MATH_FONT: OnceCell<Option<MathFont>> = const { OnceCell::new() };
}

/// A formula rasterized at a higher pixel density than its logical size.
pub(crate) struct RenderedFormula {
    pub(crate) png: Vec<u8>,
    /// Logical width, in points.
    pub(crate) width: f32,
    /// Logical height above the baseline, in points.
    pub(crate) height: f32,
    /// Logical depth below the baseline, in points.
    pub(crate) depth: f32,
}

pub(crate) fn markdown_options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_MATH
}

/// Turn TeX delimiter forms into Markdown dollar math before pulldown runs. Bare
/// `equation`/`align`/`gather` blocks become display math, code fences and inline code are left
/// alone, and a literal `$` inside inline code is hidden until the code event is restored.
pub(crate) fn prepare_markdown(source: &str) -> Cow<'_, str> {
    let wrapped = if source.contains("\\begin{") {
        Cow::Owned(wrap_bare_math_environments(source))
    } else {
        Cow::Borrowed(source)
    };
    if wrapped.contains("\\(") || wrapped.contains("\\[") || (wrapped.contains('`') && wrapped.contains('$')) {
        Cow::Owned(normalize_math_delimiters(&wrapped))
    } else {
        wrapped
    }
}

/// Pulldown skips escaped dollars when looking for math, but preserves backslashes in
/// code spans. Turn N backslashes before a dollar into 2N + 1 so it is always escaped
/// and we can recover N without reserving a Unicode character from the input.
fn escape_code_dollars(mut code: &str, out: &mut String) {
    while let Some((before, after)) = code.split_once('$') {
        out.push_str(before);
        out.push_str(&before[before.trim_end_matches('\\').len()..]);
        out.push_str(r"\$");
        code = after;
    }
    out.push_str(code);
}

/// Undo `escape_code_dollars` on inline code events only.
pub(crate) fn restore_code_dollars(text: &str) -> Cow<'_, str> {
    if !text.contains(r"\$") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut code = text;
    while let Some((before, after)) = code.split_once(r"\$") {
        let doubled = before.len() - before.trim_end_matches('\\').len();
        out.push_str(&before[..before.len() - doubled / 2]);
        out.push('$');
        code = after;
    }
    out.push_str(code);
    Cow::Owned(out)
}

/// Render one formula to transparent PNG bytes. `size` is the logical em size in points, `scale`
/// is the pixel density, and `max_edge` bounds the rasterized texture side. `None` means the TeX
/// was unsupported or the result would be too large.
pub(crate) fn render_formula(
    source: &str,
    display: bool,
    size: f32,
    color: [u8; 3],
    scale: f32,
    max_edge: f32,
) -> Option<RenderedFormula> {
    let source = source.trim();
    if source.is_empty()
        || source.len() > MAX_SOURCE_BYTES
        || !safe_tex_depth(source)
        || !size.is_finite()
        || size <= 0.0
        || !scale.is_finite()
        || scale <= 0.0
        || !max_edge.is_finite()
        || max_edge <= 0.0
    {
        return None;
    }
    let source = normalize_environment_names(source);
    MATH_FONT.with(|font| {
        let font = font.get_or_init(|| MathFont::stix_two_math().ok()).as_ref()?;
        let mut node = parse_tex(&source).ok()?;
        suppress_auto_numbers(&mut node);
        let style = if display { MathStyle::Display } else { MathStyle::Text };
        let em = Dim::parse(&format!("{size:.4}"));
        let tree = layout_with_em_size_pt(&node, font, style, &em).ok()?;
        let width = dim_f32(&tree.width);
        let height = dim_f32(&tree.height);
        let depth = dim_f32(&tree.depth);
        let total_height = height + depth;
        if !width.is_finite() || !height.is_finite() || !depth.is_finite() || width <= 0.0 || total_height <= 0.0 {
            return None;
        }
        // Layout dimensions are normalized em units. The raster is `em * size` logical points,
        // so the real pixel canvas is `em * size * scale`; the size contributes to the canvas,
        // not only to the logical dimensions returned below. Checking `em * scale` here would
        // let a large em size bypass both the edge and pixel budgets.
        let width_px = (width * size * scale).ceil();
        let height_px = (total_height * size * scale).ceil();
        let max_edge = max_edge.min(MAX_RENDER_EDGE);
        if !width_px.is_finite()
            || !height_px.is_finite()
            || width_px <= 0.0
            || height_px <= 0.0
            || width_px > max_edge
            || height_px > max_edge
            || width_px * height_px > MAX_RENDER_PIXELS
        {
            return None;
        }
        let options = PngOptions {
            font_size_pt: em,
            dpi: Dim::parse(&format!("{:.4}", 72.0 * scale)),
            color: latex_rust::Color::rgb(color[0], color[1], color[2]),
            background: PngBackground::Transparent,
            display,
        };
        let png = render_png(&tree, font, &options).ok()?;
        Some(RenderedFormula {
            png,
            width: width * size,
            height: height * size,
            depth: depth * size,
        })
    })
}

// latex-rust's parser/layout and our AST walk are recursive. Reject deeply nested
// groups and long script/command chains before entering them, not after parsing.
fn safe_tex_depth(source: &str) -> bool {
    let mut depth = 0usize;
    let mut commands = 0usize;
    for byte in source.bytes() {
        match byte {
            b'{' | b'[' => {
                depth += 1;
                if depth > 64 {
                    return false;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            b'\\' | b'^' | b'_' => {
                commands += 1;
                if commands > 256 {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn dim_f32(value: &Dim) -> f32 {
    f32::from_bits(value.to_ieee32_bits())
}

/// latex-rust auto-numbers equation, align and gather environments. A Markdown message is not a
/// numbered document, so keep explicit `\tag` values but suppress the automatic ones.
fn suppress_auto_numbers(node: &mut MathNode) {
    match node {
        MathNode::Matrix(_, _, rows) => {
            for row in rows {
                match row {
                    EnvRow::Cells { cells, number, .. } => {
                        if matches!(number, EqNumber::Default) {
                            *number = EqNumber::Suppress;
                        }
                        for cell in cells {
                            suppress_auto_numbers(cell);
                        }
                    }
                    EnvRow::Intertext(body) => suppress_auto_numbers(body),
                    EnvRow::Hline => {}
                }
            }
        }
        MathNode::Row(nodes) | MathNode::Substack(nodes) => {
            for child in nodes {
                suppress_auto_numbers(child);
            }
        }
        MathNode::Fraction(a, b)
        | MathNode::Superscript(a, b)
        | MathNode::Subscript(a, b)
        | MathNode::CancelTo(a, b) => {
            suppress_auto_numbers(a);
            suppress_auto_numbers(b);
        }
        MathNode::SubSup(a, b, c) => {
            suppress_auto_numbers(a);
            suppress_auto_numbers(b);
            suppress_auto_numbers(c);
        }
        MathNode::Radical(degree, radicand) => {
            if let Some(degree) = degree {
                suppress_auto_numbers(degree);
            }
            suppress_auto_numbers(radicand);
        }
        MathNode::Delimited(_, body, _)
        | MathNode::Accent(body, _)
        | MathNode::Color(_, body)
        | MathNode::TextColor(_, body)
        | MathNode::ColorBox(_, body)
        | MathNode::Phantom(_, body)
        | MathNode::Intertext(body)
        | MathNode::Tag { body, .. } => suppress_auto_numbers(body),
        MathNode::Sum(lower, upper) | MathNode::Product(lower, upper) => {
            if let Some(lower) = lower {
                suppress_auto_numbers(lower);
            }
            if let Some(upper) = upper {
                suppress_auto_numbers(upper);
            }
        }
        MathNode::Integral(_, lower, upper) => {
            if let Some(lower) = lower {
                suppress_auto_numbers(lower);
            }
            if let Some(upper) = upper {
                suppress_auto_numbers(upper);
            }
        }
        MathNode::Limit(Some(limit)) => suppress_auto_numbers(limit),
        MathNode::Limit(None) => {}
        MathNode::OverUnder(base, over, under) => {
            suppress_auto_numbers(base);
            if let Some(over) = over {
                suppress_auto_numbers(over);
            }
            if let Some(under) = under {
                suppress_auto_numbers(under);
            }
        }
        MathNode::FColorBox(_, _, body) => suppress_auto_numbers(body),
        _ => {}
    }
}

fn normalize_environment_names(source: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut start = 0;
    for (at, _) in source.match_indices("*}") {
        let before = &source[..at];
        if ["equation", "align", "gather"].iter().any(|env| {
            before
                .strip_suffix(env)
                .is_some_and(|prefix| prefix.ends_with("\\begin{") || prefix.ends_with("\\end{"))
        }) {
            out.push_str(&source[start..at]);
            start = at + 1;
        }
    }
    if start == 0 {
        return Cow::Borrowed(source);
    }
    out.push_str(&source[start..]);
    Cow::Owned(out)
}

fn normalize_math_delimiters(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut start = 0;
    let mut at = 0;
    let mut fence = CodeFence::default();
    for line in source.split_inclusive('\n') {
        if fence.scan_line(line) {
            if start < at {
                normalize_inline_math(&source[start..at], &mut out);
            }
            out.push_str(line);
            start = at + line.len();
        }
        at += line.len();
    }
    normalize_inline_math(&source[start..], &mut out);
    out
}

/// Shared by math preparation and sent-file extraction. Both fence lines are code.
#[derive(Default)]
pub(crate) struct CodeFence(Option<(char, usize)>);

impl CodeFence {
    pub(crate) fn scan_line(&mut self, line: &str) -> bool {
        if let Some((marker, count)) = self.0 {
            if is_closing_fence(line, marker, count) {
                self.0 = None;
            }
            true
        } else {
            self.0 = opening_fence(line);
            self.0.is_some()
        }
    }
}

fn opening_fence(line: &str) -> Option<(char, usize)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let spaces = line.len() - line.trim_start_matches(' ').len();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let marker = rest.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let count = rest.chars().take_while(|ch| *ch == marker).count();
    if count < 3 {
        return None;
    }
    if marker == '`' && rest[count..].contains('`') {
        return None;
    }
    Some((marker, count))
}

fn is_closing_fence(line: &str, marker: char, count: usize) -> bool {
    let line = line.trim_end_matches(['\r', '\n']);
    let spaces = line.len() - line.trim_start_matches(' ').len();
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    let run = rest.chars().take_while(|ch| *ch == marker).count();
    run >= count && rest[run..].trim().is_empty()
}

#[derive(Clone, Copy)]
enum DisplayClose {
    Dollars,
    Bracket,
}

impl DisplayClose {
    fn marker(self) -> &'static str {
        match self {
            Self::Dollars => "$$",
            Self::Bracket => "\\]",
        }
    }
}

fn wrap_bare_math_environments(source: &str) -> String {
    let lines: Vec<&str> = source.split_inclusive('\n').collect();
    let mut out = String::with_capacity(source.len() + 16);
    let mut fence = CodeFence::default();
    let mut display: Option<DisplayClose> = None;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if fence.scan_line(line) {
            out.push_str(line);
            index += 1;
            continue;
        }
        if let Some(close) = display {
            out.push_str(line);
            if line_has_display_close(line, close, 0) {
                display = None;
            }
            index += 1;
            continue;
        }
        if let Some((close, open_end)) = display_open(line) {
            out.push_str(line);
            if !line_has_display_close(line, close, open_end) {
                display = Some(close);
            }
            index += 1;
            continue;
        }
        if let Some((environment, prefix)) = bare_environment_start(line)
            && let Some(end) = bare_environment_end(&lines, index, environment)
        {
            if end == index {
                let (body, ending) = split_line_ending(line);
                out.push_str(&body[..prefix]);
                out.push_str("$$");
                out.push_str(&body[prefix..]);
                out.push_str("$$");
                out.push_str(ending);
            } else {
                let (first, first_ending) = split_line_ending(line);
                out.push_str(&first[..prefix]);
                out.push_str("$$");
                out.push_str(&first[prefix..]);
                out.push_str(first_ending);
                for middle in &lines[index + 1..end] {
                    out.push_str(middle);
                }
                let (last, last_ending) = split_line_ending(lines[end]);
                out.push_str(last);
                out.push_str("$$");
                out.push_str(last_ending);
            }
            index = end + 1;
            continue;
        }
        out.push_str(line);
        index += 1;
    }
    out
}

fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(body) = line.strip_suffix("\r\n") {
        (body, &line[body.len()..])
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, &line[body.len()..])
    } else {
        (line, "")
    }
}

fn display_open(line: &str) -> Option<(DisplayClose, usize)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let prefix = container_prefix_len(line);
    let rest = &line[prefix..];
    if let Some(after) = rest.strip_prefix("$$") {
        return Some((DisplayClose::Dollars, line.len() - after.len()));
    }
    if let Some(after) = rest.strip_prefix("\\[") {
        return Some((DisplayClose::Bracket, line.len() - after.len()));
    }
    None
}

fn line_has_display_close(line: &str, close: DisplayClose, from: usize) -> bool {
    line.get(from..).is_some_and(|rest| rest.contains(close.marker()))
}

fn bare_environment_start(line: &str) -> Option<(&str, usize)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let prefix = container_prefix_len(line);
    let rest = line[prefix..].strip_prefix("\\begin{")?;
    let end = rest.find('}')?;
    let environment = &rest[..end];
    BARE_ENVIRONMENTS
        .contains(&environment)
        .then_some((environment, prefix))
}

fn container_prefix_len(line: &str) -> usize {
    let bytes = line.as_bytes();
    let mut index = 0;
    loop {
        while bytes.get(index) == Some(&b' ') {
            index += 1;
        }
        if bytes.get(index) == Some(&b'>') {
            index += 1;
            continue;
        }
        return index;
    }
}

fn bare_environment_end(lines: &[&str], start: usize, environment: &str) -> Option<usize> {
    let close = format!("\\end{{{environment}}}");
    for (offset, line) in lines.iter().enumerate().skip(start) {
        if let Some(position) = line.find(&close) {
            if line[position + close.len()..].trim().is_empty() {
                return Some(offset);
            }
            return None;
        }
    }
    None
}

fn normalize_inline_math(text: &str, out: &mut String) {
    let bytes = text.as_bytes();
    let mut missing_close = [false; 2];
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let run = bytes[index..].iter().take_while(|byte| **byte == b'`').count();
            if let Some(close) = find_backtick_run(bytes, index + run, run) {
                escape_code_dollars(&text[index..close + run], out);
                index = close + run;
            } else {
                out.push_str(&text[index..index + run]);
                index += run;
            }
            continue;
        }
        if bytes[index] == b'\\' {
            let start = index;
            let mut run = 0;
            while index + run < bytes.len() && bytes[index + run] == b'\\' {
                run += 1;
            }
            if run == 1 && index + 1 < bytes.len() && (bytes[index + 1] == b'(' || bytes[index + 1] == b'[') {
                let display = bytes[index + 1] == b'[';
                let close = if display { b']' } else { b')' };
                // If no matching closer exists, every subsequent opener of this kind also
                // fails. Avoid rescanning the suffix quadratically on unfinished input.
                let missing = &mut missing_close[usize::from(display)];
                if !*missing && let Some(end) = find_math_close(bytes, index + 2, close) {
                    let content = text[index + 2..end].trim();
                    if !content.is_empty() {
                        let delimiter = if display { "$$" } else { "$" };
                        out.push_str(delimiter);
                        out.push_str(content);
                        out.push_str(delimiter);
                        index = end + 2;
                        continue;
                    }
                } else {
                    *missing = true;
                }
            }
            // An escaped backtick cannot open a span. Only the first tick of the run
            // is escaped; the remaining ticks can still open one.
            if run % 2 == 1 && bytes.get(index + run) == Some(&b'`') {
                run += 1;
            }
            out.push_str(&text[start..index + run]);
            index += run;
            continue;
        }
        let rest = &text[index..];
        let len = rest.find(['`', '\\']).unwrap_or(rest.len());
        out.push_str(&rest[..len]);
        index += len;
    }
}

fn find_backtick_run(bytes: &[u8], start: usize, count: usize) -> Option<usize> {
    let mut index = start;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let run = bytes[index..].iter().take_while(|byte| **byte == b'`').count();
            if run == count {
                return Some(index);
            }
            index += run;
        } else if bytes[index] == b'\n' {
            // A code span can cross a soft break, but not a paragraph boundary.
            index += 1;
            while matches!(bytes.get(index), Some(b' ' | b'\t' | b'\r')) {
                index += 1;
            }
            if bytes.get(index) == Some(&b'\n') {
                return None;
            }
        } else {
            index += 1;
        }
    }
    None
}

fn find_math_close(bytes: &[u8], start: usize, close: u8) -> Option<usize> {
    let mut index = start;
    while index + 1 < bytes.len() {
        if bytes[index] == b'\\' {
            let mut run = 0;
            while index + run < bytes.len() && bytes[index + run] == b'\\' {
                run += 1;
            }
            if run == 1 && bytes[index + 1] == close {
                return Some(index);
            }
            index += run;
        } else {
            index += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulldown_cmark::{Event, Parser};

    #[test]
    fn inline_code_round_trips_private_use_dollars_and_backslashes() {
        let private = "\u{e010}\u{e010}\u{f0000}";
        assert!(matches!(prepare_markdown("`\u{e010}`"), Cow::Borrowed(_)));
        assert!(matches!(restore_code_dollars(private), Cow::Borrowed(text) if text == private));
        for n in 0..=8 {
            let literal = format!("{private}{}$x$$`中\u{e010}$", "\\".repeat(n));
            let source = format!("Cost $5 and $10; ``{literal}``.\n\n\\(y\\)");
            let prepared = prepare_markdown(&source);
            let mut code = Vec::new();
            let mut math = Vec::new();
            for event in Parser::new_ext(&prepared, markdown_options()) {
                match event {
                    Event::Code(text) => code.push(restore_code_dollars(&text).into_owned()),
                    Event::InlineMath(text) | Event::DisplayMath(text) => math.push(text.into_string()),
                    _ => {}
                }
            }
            assert_eq!(code, [literal]);
            assert_eq!(math, ["y"]);
        }
    }

    #[test]
    fn escaped_and_unmatched_backticks_do_not_steal_later_code_spans() {
        for prefix in ["\\`literal ", "`unclosed\r\n \t\r\n"] {
            let source = format!("{prefix}`C:\\$data\n$var`");
            let prepared = prepare_markdown(&source);
            let code = Parser::new_ext(&prepared, markdown_options()).find_map(|event| match event {
                Event::Code(text) => Some(restore_code_dollars(&text).into_owned()),
                _ => None,
            });
            assert_eq!(code.as_deref(), Some(r"C:\$data $var"));
        }
    }

    #[test]
    fn math_preparation_respects_fence_width_marker_info_and_crlf() {
        let fenced = "   ~~~~lang`x\r\n`$u$`\r\n~~~\r\n```\r\n~~~~ tail\r\n\\(f\\)\r\n\\begin{equation}x\\end{equation}\r\n  ~~~~~ \r\n";
        let source = format!("{fenced}\\(y\\)");
        assert_eq!(prepare_markdown(&source), format!("{fenced}$y$"));
        assert_eq!(prepare_markdown("```bad`info\n\\(x\\)"), "```bad`info\n$x$");
    }

    #[test]
    fn raster_pixels_scale_with_density_only() {
        // Doubling the pixel density doubles the raster; the em size is applied exactly once.
        let one = render_formula("x^2", false, 20.0, [255; 3], 1.0, 4096.0).expect("1x");
        let two = render_formula("x^2", false, 20.0, [255; 3], 2.0, 4096.0).expect("2x");
        let size = |formula: &RenderedFormula| {
            let png = image::load_from_memory(&formula.png).expect("png");
            (png.width(), png.height())
        };
        let (w1, h1) = size(&one);
        let (w2, h2) = size(&two);
        assert!(w2.abs_diff(w1 * 2) <= 1, "{w1} -> {w2}");
        assert!(h2.abs_diff(h1 * 2) <= 1, "{h1} -> {h2}");
    }

    #[test]
    fn raster_limits_compare_the_real_em_scaled_pixels() {
        // The em size scales the raster too, not just the pixel density. A formula that fits the
        // normalized em box but not its real canvas must be rejected before allocating it.
        let sample = "x+x+x+x";
        let rendered = render_formula(sample, false, 100.0, [255; 3], 1.0, 4096.0).expect("sample");
        let png = image::load_from_memory(&rendered.png).expect("sample png");
        let width = png.width();
        assert!(width > 40, "expected a real raster wider than 40 px, got {width}");
        assert!(render_formula(sample, false, 100.0, [255; 3], 1.0, 40.0).is_none());
        // The pixel budget uses that same real canvas; the normalized area here is tiny.
        assert!(render_formula("x", false, 5000.0, [255; 3], 1.0, 4096.0).is_none());
    }

    #[test]
    fn render_rejects_deep_tex_and_nonfinite_or_oversized_inputs() {
        let deep = format!("{}x{}", "{".repeat(65), "}".repeat(65));
        let commands = r"\sqrt x ".repeat(257);
        for source in [deep, commands, "x".repeat(MAX_SOURCE_BYTES + 1)] {
            assert!(render_formula(&source, false, 16.0, [255; 3], 2.0, 4096.0).is_none());
        }
        assert!(safe_tex_depth(r"\frac{a_{1}}{b^{2}}"));
        // A canvas must hold at least one pixel of the formula, or the raster is meaningless.
        for (size, scale, max_edge) in [
            (f32::NAN, 1.0, 4096.0),
            (16.0, f32::INFINITY, 4096.0),
            (16.0, 1.0, 0.0),
            (16.0, 1.0, 0.5),
            (f32::MAX, f32::MAX, 4096.0),
        ] {
            assert!(render_formula("x", false, size, [255; 3], scale, max_edge).is_none());
        }
    }

    #[test]
    fn formulas_render_to_png_and_bad_input_falls_back() {
        let first = render_formula("x^2", false, 16.0, [255, 255, 255], 2.0, 4096.0).expect("x^2");
        assert!(first.png.starts_with(b"\x89PNG"));
        assert!(first.width > 0.0);
        assert!(first.height > 0.0);
        assert!(render_formula(r"\frac{", false, 16.0, [255, 255, 255], 2.0, 4096.0).is_none());
    }

    #[test]
    fn unnumbered_and_starred_environments_render() {
        assert!(
            render_formula(
                "\\begin{equation}\nx=1\n\\end{equation}",
                true,
                16.0,
                [255, 255, 255],
                2.0,
                4096.0,
            )
            .is_some()
        );
        assert!(
            render_formula(
                "\\begin{align*}a&=b\\\\c&=d\\end{align*}",
                true,
                16.0,
                [255, 255, 255],
                2.0,
                4096.0,
            )
            .is_some()
        );
    }

    #[test]
    fn automatic_environment_numbers_do_not_widen_the_formula() {
        let plain = render_formula("E=mc^2", true, 16.0, [255, 255, 255], 2.0, 4096.0).expect("plain");
        let equation = render_formula(
            "\\begin{equation}\nE = mc^2\n\\end{equation}",
            true,
            16.0,
            [255, 255, 255],
            2.0,
            4096.0,
        )
        .expect("equation");
        assert!((plain.width - equation.width).abs() < 0.01);
        let align = render_formula(
            "\\begin{align*}\na + b &= c \\\\\nd &= e\n\\end{align*}",
            true,
            16.0,
            [255, 255, 255],
            2.0,
            4096.0,
        );
        assert!(align.is_some());
    }

    #[test]
    fn bare_math_environments_wrap_only_as_display_math() {
        let wrapped = prepare_markdown("\\begin{equation}\nx=1\n\\end{equation}");
        assert!(wrapped.starts_with("$$\\begin{equation}"));
        assert!(wrapped.contains("\\end{equation}$$"));

        let same_line = prepare_markdown("\\begin{align*}a&=b\\end{align*}");
        assert_eq!(same_line, "$$\\begin{align*}a&=b\\end{align*}$$");

        let inside_display = prepare_markdown("$$\n\\begin{equation}\nx\n\\end{equation}\n$$");
        assert_eq!(inside_display, "$$\n\\begin{equation}\nx\n\\end{equation}\n$$");

        let fenced = prepare_markdown("```\n\\begin{equation}\nx\n\\end{equation}\n```");
        assert!(!fenced.contains("$$"));

        let trailing = prepare_markdown("\\begin{equation}x\\end{equation} tail");
        assert!(!trailing.contains("$$"));

        let quoted = prepare_markdown("> \\begin{equation}\n> x=1\n> \\end{equation}");
        assert_eq!(quoted, "> $$\\begin{equation}\n> x=1\n> \\end{equation}$$");
    }

    #[test]
    fn environment_numbers_are_suppressed_but_tags_survive() {
        let mut node = parse_tex(r"\begin{equation}x\end{equation}").expect("equation");
        suppress_auto_numbers(&mut node);
        let MathNode::Matrix(_, _, rows) = &node else {
            panic!("expected an equation environment");
        };
        assert!(rows.iter().all(|row| matches!(
            row,
            EnvRow::Cells {
                number: EqNumber::Suppress,
                ..
            }
        )));

        let mut tagged = parse_tex(r"\begin{equation}x\tag{7}\end{equation}").expect("tag");
        suppress_auto_numbers(&mut tagged);
        let MathNode::Matrix(_, _, rows) = &tagged else {
            panic!("expected an equation environment");
        };
        assert!(matches!(
            &rows[0],
            EnvRow::Cells {
                number: EqNumber::Tag { .. },
                ..
            }
        ));
    }
}
