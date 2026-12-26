//! Shared TeX math preparation and rendering for the reply view and HTML export.
//!
//! Markdown parsing happens after math delimiters are turned into the dollar forms pulldown
//! understands. Rendering is a pure PNG operation so the GUI can wrap it in cached textures while
//! the exporter embeds the same pixels as data URLs.

use std::cell::OnceCell;

use latex_rust::{
    Dim, EnvRow, EqNumber, MathFont, MathNode, MathStyle, PngBackground, PngOptions, layout_with_em_size_pt,
    parse as parse_tex, render_png,
};

pub(crate) const MAX_SOURCE_BYTES: usize = 16_384;
const MAX_RENDER_EDGE: f32 = 4096.0;
const MAX_RENDER_PIXELS: f32 = 4_000_000.0;
const CODE_DOLLAR: char = '\u{E010}';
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

/// Turn TeX delimiter forms into Markdown dollar math before pulldown runs. Bare
/// `equation`/`align`/`gather` blocks become display math, code fences and inline code are left
/// alone, and a literal `$` inside inline code is hidden until the code event is restored.
pub(crate) fn prepare_markdown(source: &str) -> String {
    let wrapped = wrap_bare_math_environments(source);
    normalize_math_delimiters(&wrapped)
}

/// Put literal dollars in inline code back after pulldown's math pass.
pub(crate) fn restore_code_dollars(text: &str) -> String {
    text.replace(CODE_DOLLAR, "$")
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

fn normalize_environment_names(source: &str) -> String {
    if !source.contains('*') {
        return source.to_owned();
    }
    let mut out = source.to_owned();
    for env in ["equation", "align", "gather"] {
        out = out.replace(&format!("\\begin{{{env}*}}"), &format!("\\begin{{{env}}}"));
        out = out.replace(&format!("\\end{{{env}*}}"), &format!("\\end{{{env}}}"));
    }
    out
}

fn normalize_math_delimiters(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut text = String::new();
    let mut fence: Option<(char, usize)> = None;
    for line in source.split_inclusive('\n') {
        if let Some((marker, count)) = fence {
            out.push_str(line);
            if is_closing_fence(line, marker, count) {
                fence = None;
            }
        } else if let Some((marker, count)) = opening_fence(line) {
            normalize_math_chunk(&mut text, &mut out);
            out.push_str(line);
            fence = Some((marker, count));
        } else {
            text.push_str(line);
        }
    }
    normalize_math_chunk(&mut text, &mut out);
    out
}

fn normalize_math_chunk(text: &mut String, out: &mut String) {
    if text.is_empty() {
        return;
    }
    out.push_str(&normalize_inline_math(text));
    text.clear();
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
    let mut fence: Option<(char, usize)> = None;
    let mut display: Option<DisplayClose> = None;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if let Some((marker, count)) = fence {
            out.push_str(line);
            if is_closing_fence(line, marker, count) {
                fence = None;
            }
            index += 1;
            continue;
        }
        if let Some((marker, count)) = opening_fence(line) {
            out.push_str(line);
            fence = Some((marker, count));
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

fn normalize_inline_math(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let run = bytes[index..].iter().take_while(|byte| **byte == b'`').count();
            if let Some(close) = find_backtick_run(bytes, index + run, run) {
                out.push_str(&text[index..close + run].replace('$', "\u{E010}"));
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
                if let Some(end) = find_math_close(bytes, index + 2, close) {
                    let content = text[index + 2..end].trim();
                    if !content.is_empty() {
                        if display {
                            out.push_str("$$");
                        } else {
                            out.push('$');
                        }
                        out.push_str(content);
                        if display {
                            out.push_str("$$");
                        } else {
                            out.push('$');
                        }
                        index = end + 2;
                        continue;
                    }
                }
            }
            out.push_str(&text[start..index + run]);
            index += run;
            continue;
        }
        let ch = text[index..].chars().next().expect("valid UTF-8");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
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
