//! A small CommonMark/GFM reader dressed in FreeHand's reply typography.
//!
//! Parsing is delegated to pulldown-cmark; every visible block is measured and painted here so
//! replies keep the same fonts, line boxes, margins and full-bleed code blocks as the rest of the
//! window. Code is always line-numbered and wrapped, by product decision.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use barehand_core::config::FontChoice;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets;
use egui::epaint::text::{LayoutJob, TextFormat};
use egui::{
    Align, Color32, Context, CursorIcon, FontFamily, FontId, Galley, Id, Pos2, Rect, Response, Sense, Stroke,
    StrokeKind, Ui, Vec2,
};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Parser, Tag, TagEnd};

use crate::math_render::{markdown_options, prepare_markdown, restore_code_dollars};

use super::attachments::AttachmentImages;
use super::reply_images::{ReplyImage, thumbnail_path};
use super::selectable::{LayoutBands, WrappedLine, line_cell, line_top, measure_lines};
use super::syntax::{Highlighter, LexState, SyntaxKind};
#[cfg(test)]
use crate::media::is_local_link_syntax;
use crate::media::{collect_image_alt, local_link_source};

#[path = "math.rs"]
mod math;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffClass {
    Added,
    Removed,
    Hunk,
    Meta,
    Context,
}

impl DiffClass {
    fn of(line: &str) -> Self {
        const META: [&str; 17] = [
            "diff --",
            "index ",
            "new file",
            "deleted file",
            "old mode ",
            "new mode ",
            "similarity index ",
            "dissimilarity index ",
            "rename from ",
            "rename to ",
            "copy from ",
            "copy to ",
            "Binary files ",
            "GIT binary patch",
            "--- ",
            "+++ ",
            "\\ No newline",
        ];
        if line.starts_with("@@") {
            Self::Hunk
        } else if META.iter().any(|prefix| line.starts_with(prefix)) {
            Self::Meta
        } else if line.starts_with('+') {
            Self::Added
        } else if line.starts_with('-') {
            Self::Removed
        } else {
            Self::Context
        }
    }

    fn background(self, palette: &Palette) -> Option<Color32> {
        match self {
            Self::Added => Some(palette.add),
            Self::Removed => Some(palette.del),
            Self::Hunk | Self::Meta => Some(palette.side),
            Self::Context => None,
        }
    }
}

const SAY_LINE: f32 = 1.68;

// The reading faces place the text body slightly below the line-box centre.
// Apply this once to the entire inline section, never to individual bitmaps.
fn inline_center_offset(size: f32) -> f32 {
    size * 0.125
}

fn is_inline_code(format: &TextFormat) -> bool {
    matches!(&format.font_id.family, FontFamily::Name(name) if matches!(name.as_ref(), fonts::INLINE_MONO | fonts::INLINE_MONO_BOLD))
}

/// Character-indexed code fragments, including continuation glyphs for emoji clusters.
#[derive(Clone)]
struct InlineCodeRun {
    row: usize,
    glyphs: std::ops::Range<usize>,
    size: f32,
    /// Row-local chip bounds. The glyphs keep the font engine's shared baseline.
    rect: Rect,
}

fn inline_code_runs(galley: &Galley) -> Vec<InlineCodeRun> {
    let mut sections = galley.job.sections.iter().map(|section| {
        let length = galley.job.text[section.byte_range.start.0..section.byte_range.end.0]
            .chars()
            .count();
        (length, is_inline_code(&section.format), section.format.font_id.size)
    });
    let mut section = sections.next();
    let mut runs: Vec<InlineCodeRun> = Vec::new();
    for (row_index, row) in galley.rows.iter().enumerate() {
        for column in 0..row.glyphs.len() + usize::from(row.ends_with_newline) {
            while section.is_some_and(|(remaining, _, _)| remaining == 0) {
                section = sections.next();
            }
            let Some((remaining, code, size)) = section.as_mut() else {
                break;
            };
            if *code && column < row.glyphs.len() {
                if let Some(run) = runs.last_mut()
                    && run.row == row_index
                    && run.glyphs.end == column
                {
                    run.glyphs.end += 1;
                    run.size = run.size.max(*size);
                } else {
                    runs.push(InlineCodeRun {
                        row: row_index,
                        glyphs: column..column + 1,
                        size: *size,
                        rect: Rect::NOTHING,
                    });
                }
            }
            *remaining -= 1;
        }
    }
    runs
}

/// Use the rendered quad rather than the advance (important for italic overhang).
fn glyph_ink_bounds(row: &egui::epaint::text::PlacedRow, range: std::ops::Range<usize>) -> Rect {
    let mut bounds = Rect::NOTHING;
    for glyph in &row.glyphs[range] {
        if !glyph.uv_rect.is_nothing() {
            let first = glyph.first_vertex as usize;
            for vertex in &row.visuals.mesh.vertices[first..first + 4] {
                bounds.extend_with(vertex.pos);
            }
        }
    }
    bounds
}

fn chip_bounds(row: &egui::epaint::text::PlacedRow, run: &InlineCodeRun, center: f32) -> Rect {
    let glyphs = &row.glyphs[run.glyphs.clone()];
    let ink = glyph_ink_bounds(row, run.glyphs.clone());
    let left = glyphs.first().map_or(0.0, |glyph| glyph.pos.x).min(ink.left());
    let right = glyphs.last().map_or(left, |glyph| glyph.max_x()).max(ink.right());
    let font_height = glyphs[0].font_height;
    let height = font_height.max(ink.height()) + (run.size * widgets::INLINE_CODE_PAD_Y_RATIO).max(1.0) * 2.0;
    Rect::from_center_size(Pos2::new((left + right) * 0.5, center), Vec2::new(right - left, height))
        .expand2(Vec2::new(widgets::inline_code_metrics(run.size).0, 0.0))
}

fn inline_chip_rect(galley: &Galley, run: &InlineCodeRun) -> Rect {
    run.rect.translate(galley.rows[run.row].pos.to_vec2())
}

// Cache only placement and backgrounds, not a second set of meshes. Key by the font cache's
// Arc identity (not just text/hash): font reloads, DPI, width and colour produce a new source.
// Retaining the source prevents pointer reuse; the byte/entry budget bounds both copies.
//
// Sized so a log that is being scrolled keeps the rows just outside the viewport: an entry that
// is dropped here has to be rebuilt (a galley plus its inline-chip alignment) the moment the row
// scrolls back in, which is the per-row hitch a fast scroll shows.
const INLINE_CACHE_ENTRIES: usize = 512;
const INLINE_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default, Clone)]
struct InlineCache {
    entries: HashMap<usize, InlineEntry>,
    bytes: usize,
    clock: u64,
}
#[derive(Clone)]
struct InlineEntry {
    source: Arc<Galley>,
    aligned: Arc<InlineLayout>,
    bytes: usize,
    used: u64,
}

impl InlineCache {
    fn get(&mut self, source: Arc<Galley>, gutter: f32) -> Arc<InlineLayout> {
        self.clock = self.clock.wrapping_add(1);
        let key = Arc::as_ptr(&source) as usize;
        if let Some(entry) = self.entries.get_mut(&key) {
            debug_assert!(Arc::ptr_eq(&source, &entry.source));
            entry.used = self.clock;
            return entry.aligned.clone();
        }
        let layout = Arc::new(align_inline(source.clone(), gutter));
        let bytes = galley_bytes(&source)
            .saturating_add(layout.galley.rows.capacity() * size_of::<egui::epaint::text::PlacedRow>())
            .saturating_add(layout.runs.capacity() * std::mem::size_of::<InlineCodeRun>());
        if bytes <= INLINE_CACHE_BYTES {
            while self.entries.len() >= INLINE_CACHE_ENTRIES || self.bytes + bytes > INLINE_CACHE_BYTES {
                let Some(old) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.used)
                    .map(|(id, _)| *id)
                else {
                    break;
                };
                self.bytes -= self.entries.remove(&old).unwrap().bytes;
            }
            self.entries.insert(
                key,
                InlineEntry {
                    source,
                    aligned: layout.clone(),
                    bytes,
                    used: self.clock,
                },
            );
            self.bytes += bytes;
        }
        layout
    }
}

fn galley_bytes(galley: &Galley) -> usize {
    use std::mem::size_of;
    size_of::<Galley>()
        + galley.job.text.capacity()
        + galley.job.sections.capacity() * size_of::<egui::epaint::text::LayoutSection>()
        + galley.rows.capacity() * size_of::<egui::epaint::text::PlacedRow>()
        + galley
            .rows
            .iter()
            .map(|row| {
                size_of::<egui::epaint::text::Row>()
                    + row.glyphs.capacity() * size_of::<egui::epaint::text::Glyph>()
                    + row.visuals.mesh.vertices.capacity() * size_of::<egui::epaint::Vertex>()
                    + row.visuals.mesh.indices.capacity() * size_of::<u32>()
            })
            .sum::<usize>()
}

/// An inline-laid galley together with the code-chip runs of that same galley. The runs are a
/// pure function of the galley, so they are derived once at layout and never recomputed per paint.
struct InlineLayout {
    galley: Arc<Galley>,
    runs: Vec<InlineCodeRun>,
}

/// Reserve room for custom backgrounds without adding marker quads to the glyph mesh.
fn layout_inline(ui: &Ui, mut job: LayoutJob) -> Arc<InlineLayout> {
    let mut code_size = 0.0_f32;
    for section in &mut job.sections {
        if is_inline_code(&section.format) {
            let size = section.format.font_id.size;
            section.format.baseline_from_center = Some(inline_center_offset(size) + fonts::code_baseline(size));
            code_size = code_size.max(size);
        }
    }
    if code_size == 0.0 {
        return Arc::new(InlineLayout {
            galley: ui.painter().layout_job(job),
            runs: Vec::new(),
        });
    }
    let gutter = widgets::inline_code_metrics(code_size).0 + code_size * 0.25;
    job.wrap.max_width = (job.wrap.max_width - gutter * 2.0).max(1.0);
    let source = ui.painter().layout_job(job);
    ui.ctx().data_mut(|data| {
        data.get_temp_mut_or_default::<InlineCache>(Id::unique("inline-layout-cache"))
            .get(source, gutter)
    })
}

fn align_inline(mut galley: Arc<Galley>, gutter: f32) -> InlineLayout {
    let mut runs = inline_code_runs(&galley);
    let output = Arc::make_mut(&mut galley);
    let pixels_per_point = output.pixels_per_point.max(f32::EPSILON);
    let snap = |value: f32| (value * pixels_per_point).round() / pixels_per_point;
    let snap_up = |value: f32| (value * pixels_per_point).ceil() / pixels_per_point;
    let mut y = 0.0;
    let mut all_bounds = Rect::NOTHING;
    let mut run_index = 0;
    for row_index in 0..output.rows.len() {
        let start = run_index;
        while run_index < runs.len() && runs[run_index].row == row_index {
            run_index += 1;
        }
        let row_runs = &mut runs[start..run_index];
        let placed = &mut output.rows[row_index];
        if row_runs.is_empty() {
            placed.pos.y = y;
            y = snap(y + placed.size.y);
            all_bounds = all_bounds.union(placed.visuals.mesh_bounds.translate(placed.pos.to_vec2()));
            continue; // Prose-only wrapped lines share their original row meshes.
        }
        // A run's ink depends on its letters (e.g. `i`, `g` and `_`). Centre
        // the backgrounds, never the letters. This keeps the glyphs, caret,
        // fallback faces and decorations on the same grid as the source row.
        let center = placed.size.y * 0.5 + inline_center_offset(row_runs[0].size);
        let mut occupied = Rect::from_min_size(Pos2::ZERO, placed.size);
        for run in row_runs.iter_mut() {
            run.rect = chip_bounds(placed, run, center);
            occupied = occupied.union(run.rect);
        }
        // Reserve an outer gutter only when this row actually starts with a chip. Prose
        // must keep the same left edge as headings and ordinary paragraphs.
        if row_runs.first().is_some_and(|run| {
            placed.glyphs[..run.glyphs.start]
                .iter()
                .all(|glyph| glyph.chr.is_whitespace())
        }) {
            placed.pos.x += gutter;
        }
        placed.pos.y = y + snap_up(-occupied.top());
        y = placed.pos.y + snap(placed.size.y) + snap_up(occupied.bottom() - placed.size.y);
        all_bounds = all_bounds.union(placed.visuals.mesh_bounds.translate(placed.pos.to_vec2()));
    }
    output.rect.max.x += gutter * 2.0;
    output.rect.max.y = y;
    output.mesh_bounds = all_bounds;
    InlineLayout { galley, runs }
}

fn with_alpha(color: Color32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (color.a() as f32 * alpha.clamp(0.0, 1.0)).round() as u8,
    )
}

/// How long a copy button holds its check mark before easing back to the copy glyph.
#[derive(Clone, Default)]
struct CopyFeedback {
    copied_at: Option<f64>,
    /// Set while the check is on screen. A repeat click then only resets the dwell; with motion on,
    /// a fresh check waits one frame before easing in so it never snaps in on its first frame.
    showing: bool,
}

/// A copy button's check-mark progress for this frame: 0 is the copy glyph, 1 the check.
/// Clicking starts (or restarts) a `COPY_FEEDBACK_SECONDS` dwell; the crossfade eases both ways,
/// and reduced motion snaps between the two states. Call it every frame the control is visible.
pub(super) fn copy_feedback(ctx: &egui::Context, id: Id, clicked: bool) -> f32 {
    let now = ctx.input(|input| input.time);
    let key = id.with("copy-feedback");
    let motion = barehand_ui::motion::enabled(ctx);
    let (target, remaining) = ctx.data_mut(|data| {
        let state = data.get_temp_mut_or_default::<CopyFeedback>(key);
        if clicked {
            state.copied_at = Some(now);
        }
        let remaining = state
            .copied_at
            .map(|at| barehand_ui::motion::COPY_FEEDBACK_SECONDS - (now - at));
        let within_dwell = remaining.is_some_and(|left| left > 0.0);
        let target = if within_dwell && (state.showing || !motion) {
            1.0
        } else {
            0.0
        };
        state.showing = within_dwell;
        (target, remaining)
    });
    let progress = barehand_ui::motion::fraction(ctx, key.with("transition"), target);
    if target > 0.0
        && let Some(left) = remaining
        && left > 0.0
    {
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(left));
    }
    progress
}

/// Paint a copy control's glyphs at `progress`: the copy glyph turns out and shrinks while a
/// bordered halo expands, then the check springs in with a slight overshoot. The resting frames
/// (`0` and `1`) are the ordinary copy/check icons at their normal sizes and optical centres.
pub(super) fn paint_copy_glyph(
    ctx: &egui::Context,
    painter: &egui::Painter,
    icons: &mut IconCache,
    center: Pos2,
    size: f32,
    color: Color32,
    progress: f32,
) {
    let progress = progress.clamp(0.0, 1.0);
    if progress > 0.0 && progress < 1.0 {
        let fade = (1.0 - progress).powi(2);
        painter.circle_stroke(
            center,
            size * (0.28 + 0.46 * progress),
            Stroke::new(1.3, with_alpha(color, 0.42 * fade)),
        );
        painter.circle_stroke(
            center,
            size * (0.18 + 0.22 * progress),
            Stroke::new(1.0, with_alpha(color, 0.20 * fade)),
        );
    }
    if progress < 1.0 {
        let remaining = 1.0 - progress;
        let rect = Rect::from_center_size(center, Vec2::splat(size * (0.55 + 0.45 * remaining)));
        icons.paint_rotated(
            ctx,
            painter,
            "copy",
            rect,
            with_alpha(color, remaining.powf(1.6)),
            0.75 * progress,
        );
    }
    if progress > 0.0 {
        // A small bump gives the tick its "stamp" overshoot before it settles exactly at size 1.
        let bump = (std::f32::consts::PI * progress).sin();
        let rect = Rect::from_center_size(center, Vec2::splat(size * (0.50 + 0.50 * progress + 0.34 * bump)));
        icons.paint_rotated(
            ctx,
            painter,
            "check",
            rect,
            with_alpha(color, progress),
            -0.60 * (1.0 - progress),
        );
    }
}

/// Which face of the reading typewriter a span asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadingFace {
    Regular,
    Bold,
    Italic,
    Heading,
}

/// The base typography shared by text runs, formula markers and row measurement.
#[derive(Clone, Copy)]
struct ParagraphStyle {
    size: f32,
    face: ReadingFace,
    color: Color32,
    line_height: f32,
}

impl ParagraphStyle {
    fn body(size: f32, color: Color32) -> Self {
        Self {
            size,
            face: ReadingFace::Regular,
            color,
            line_height: size * SAY_LINE,
        }
    }
}

/// Resolve the reading typewriter's face. The serif and monospace families have no true italic
/// face in the fonts Barehand installs, so emphasis is synthesized by egui's text tessellator.
pub(crate) fn reading_font(choice: FontChoice, face: ReadingFace) -> (FontFamily, bool) {
    match choice {
        FontChoice::System => match face {
            ReadingFace::Regular => (fonts::named(fonts::READING), false),
            ReadingFace::Bold => (fonts::named(fonts::BOLD), false),
            ReadingFace::Italic => (fonts::named(fonts::ITALIC), false),
            ReadingFace::Heading => (fonts::named(fonts::READING_HEADING), false),
        },
        FontChoice::Serif => match face {
            ReadingFace::Regular => (fonts::named(fonts::SERIF), false),
            ReadingFace::Bold => (fonts::named(fonts::SERIF_BOLD), false),
            ReadingFace::Italic => (fonts::named(fonts::SERIF), true),
            ReadingFace::Heading => (fonts::named(fonts::SERIF_BOLD), false),
        },
        FontChoice::Mono => match face {
            ReadingFace::Regular => (fonts::named(fonts::MONO), false),
            ReadingFace::Bold => (fonts::named(fonts::MONO_BOLD), false),
            ReadingFace::Italic => (fonts::named(fonts::MONO), true),
            ReadingFace::Heading => (fonts::named(fonts::MONO_BOLD), false),
        },
    }
}

#[derive(Clone, Debug)]
enum Block {
    Paragraph(Vec<Span>),
    Heading {
        level: u8,
        spans: Vec<Span>,
    },
    Image {
        alt: String,
        src: String,
        link_url: Option<String>,
    },
    Math {
        source: String,
    },
    Code {
        lang: String,
        code: String,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    Quote(Vec<Block>),
    Table {
        header: Vec<Vec<Span>>,
        rows: Vec<Vec<Vec<Span>>>,
    },
    Rule,
}

#[derive(Clone, Debug)]
struct ListItem {
    task: Option<bool>,
    blocks: Vec<Block>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct InlineStyle {
    strong: bool,
    emphasis: bool,
    strike: bool,
    link_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ImageRef {
    alt: String,
    src: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Span {
    text: String,
    code: bool,
    strong: bool,
    emphasis: bool,
    strike: bool,
    link_url: Option<String>,
    image: Option<ImageRef>,
    math: Option<MathSpan>,
}

impl Span {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            code: false,
            strong: false,
            emphasis: false,
            strike: false,
            link_url: None,
            image: None,
            math: None,
        }
    }

    fn image(alt: String, src: String, style: &InlineStyle) -> Self {
        let mut span = Self::plain("");
        span.image = Some(ImageRef { alt, src });
        span.link_url = style.link_url.clone();
        span
    }

    fn math(source: &str, display: bool) -> Self {
        let mut span = Self::plain(source.trim());
        span.math = Some(MathSpan { display });
        span
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MathSpan {
    display: bool,
}

/// One selectable note with a paragraph break between parts. Only Strong delimiters
/// have markup semantics here; code, links, fences and list markers stay literal.
#[derive(Default)]
pub(super) struct SummaryText {
    pub text: String,
    bold: Vec<std::ops::Range<usize>>,
}

impl SummaryText {
    pub fn parse(raw: &str) -> Self {
        let mut out = Self {
            text: String::with_capacity(raw.len()),
            bold: Vec::new(),
        };
        let mut paragraph = false;
        for line in raw.lines().map(str::trim) {
            if line.is_empty() {
                paragraph = true;
                continue;
            }
            if !out.text.is_empty() {
                out.text.push_str(if paragraph { "\n\n" } else { "\n" });
            }
            paragraph = false;
            if !line.contains("**") && !line.contains("__") {
                out.text.push_str(line);
                continue;
            }
            let mut last = 0;
            for (event, span) in Parser::new(line).into_offset_iter() {
                if !matches!(event, Event::Start(Tag::Strong)) || span.start < last || span.len() < 4 {
                    continue;
                }
                out.text.push_str(&line[last..span.start]);
                let from = out.text.len();
                out.text.push_str(&line[span.start + 2..span.end - 2]);
                out.bold.push(from..out.text.len());
                last = span.end;
            }
            out.text.push_str(&line[last..]);
        }
        out
    }

    fn job(raw: &str, size: f32, color: Color32, line: f32) -> LayoutJob {
        let body = Self::parse(raw);
        let mut regular = TextFormat::simple(fonts::font_named(size, fonts::READING), color);
        regular.line_height = Some(line);
        let strong = TextFormat {
            font_id: fonts::font_named(size, fonts::BOLD),
            ..regular.clone()
        };
        // Preserve both newlines for selection, copy and find, but use the same
        // compact paragraph leading as other notes on the timeline.
        let append_plain = |job: &mut LayoutJob, mut text: &str| {
            while let Some((before, after)) = text.split_once("\n\n") {
                if !before.is_empty() {
                    job.append(before, 0.0, regular.clone());
                }
                let gap = TextFormat {
                    line_height: Some(6.0),
                    ..regular.clone()
                };
                job.append("\n\n", 0.0, gap);
                text = after;
            }
            if !text.is_empty() {
                job.append(text, 0.0, regular.clone());
            }
        };
        let mut job = LayoutJob::default();
        let mut last = 0;
        for bold in body.bold {
            append_plain(&mut job, &body.text[last..bold.start]);
            last = bold.end;
            job.append(&body.text[bold], 0.0, strong.clone());
        }
        append_plain(&mut job, &body.text[last..]);
        job
    }
}

#[derive(Default)]
struct SummaryLayout;
impl egui::cache::ComputerMut<(&str, u32, Color32, u32), LayoutJob> for SummaryLayout {
    fn compute(&mut self, (raw, size, color, line): (&str, u32, Color32, u32)) -> LayoutJob {
        SummaryText::job(raw, f32::from_bits(size), color, f32::from_bits(line))
    }
}

pub(super) fn reasoning_galley(ctx: &Context, text: &str, summary: bool, width: f32, color: Color32) -> Arc<Galley> {
    let size = 13.5;
    let line = size * 1.55;
    if !summary || !text.contains(['*', '_', '\n', '\r']) {
        return widgets::layout_text(
            ctx,
            text,
            fonts::font_named(size, fonts::READING),
            color,
            width,
            Some(line),
        );
    }
    let mut job = ctx.memory_mut(|mem| {
        mem.caches
            .cache::<egui::cache::FrameCache<LayoutJob, SummaryLayout>>()
            .get((text, size.to_bits(), color, line.to_bits()))
            .clone()
    });
    job.wrap.max_width = width;
    ctx.fonts_mut(|fonts| fonts.layout_job(job))
}

// Parsing is independent of width, fonts and palette. Streaming replaces a widget's prefix.
// Bound both entries and owned tree/string storage; oversized replies are rendered but not kept.
const PARSE_CACHE_ENTRIES: usize = 128;
const PARSE_CACHE_BYTES: usize = 8 * 1024 * 1024;
thread_local! {
    static PARSED_MARKDOWN: RefCell<ParseCache> = RefCell::new(ParseCache::default());
}
#[derive(Default)]
struct ParseCache {
    entries: HashMap<Id, ParsedEntry>,
    bytes: usize,
    clock: u64,
}
#[derive(Clone, Copy, Default)]
struct BlockMeasure {
    advance: f32,
    code_blocks: u32,
}

struct BlockMetrics {
    style: (f32, FontChoice, f32, f32, Vec2, bool),
    measured: Vec<BlockMeasure>,
}

struct ParsedEntry {
    source: String,
    blocks: Arc<[Block]>,
    metrics: Option<BlockMetrics>,
    bytes: usize,
    used: u64,
}
impl ParseCache {
    fn get(&mut self, id: Id, text: &str) -> Arc<[Block]> {
        self.clock = self.clock.wrapping_add(1);
        if let Some(entry) = self.entries.get_mut(&id)
            && entry.source == text
        {
            entry.used = self.clock;
            return entry.blocks.clone();
        }
        if let Some(old) = self.entries.remove(&id) {
            self.bytes -= old.bytes;
        }
        let blocks: Arc<[Block]> = parse(text).into();
        let bytes = text.len()
            + blocks_bytes(&blocks)
            + std::mem::size_of::<ParsedEntry>()
            + blocks.len() * std::mem::size_of::<BlockMeasure>();
        if bytes > PARSE_CACHE_BYTES {
            return blocks;
        }
        while self.entries.len() >= PARSE_CACHE_ENTRIES || self.bytes + bytes > PARSE_CACHE_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes -= old.bytes;
            }
        }
        self.entries.insert(
            id,
            ParsedEntry {
                source: text.to_owned(),
                blocks: blocks.clone(),
                metrics: None,
                bytes,
                used: self.clock,
            },
        );
        self.bytes += bytes;
        blocks
    }
}

// Include node/vector overhead: source bytes alone badly undercount tables and tiny spans.
fn spans_bytes(spans: &Vec<Span>) -> usize {
    spans.capacity() * std::mem::size_of::<Span>()
        + spans
            .iter()
            .map(|span| {
                span.text.capacity()
                    + span.link_url.as_ref().map_or(0, String::capacity)
                    + span
                        .image
                        .as_ref()
                        .map_or(0, |image| image.alt.capacity() + image.src.capacity())
            })
            .sum::<usize>()
}
fn cells_bytes(cells: &Vec<Vec<Span>>) -> usize {
    cells.capacity() * std::mem::size_of::<Vec<Span>>() + cells.iter().map(spans_bytes).sum::<usize>()
}
fn blocks_bytes(blocks: &[Block]) -> usize {
    std::mem::size_of_val(blocks)
        + blocks
            .iter()
            .map(|block| match block {
                Block::Paragraph(spans) | Block::Heading { spans, .. } => spans_bytes(spans),
                Block::Image { alt, src, link_url } => {
                    alt.capacity() + src.capacity() + link_url.as_ref().map_or(0, String::capacity)
                }
                Block::Math { source } => source.capacity(),
                Block::Code { lang, code } => lang.capacity() + code.capacity(),
                Block::List { items, .. } => {
                    items.capacity() * std::mem::size_of::<ListItem>()
                        + items.iter().map(|item| block_vec_bytes(&item.blocks)).sum::<usize>()
                }
                Block::Quote(inner) => block_vec_bytes(inner),
                Block::Table { header, rows } => {
                    cells_bytes(header)
                        + rows.capacity() * std::mem::size_of::<Vec<Vec<Span>>>()
                        + rows.iter().map(cells_bytes).sum::<usize>()
                }
                Block::Rule => 0,
            })
            .sum::<usize>()
}
fn block_vec_bytes(blocks: &Vec<Block>) -> usize {
    blocks_bytes(blocks) + (blocks.capacity() - blocks.len()) * std::mem::size_of::<Block>()
}

/// A conservative subset that parses to one unstyled span, with no whitespace
/// normalization, entities, autolinks, list markers or math delimiters.
fn plain_paragraph(text: &str) -> bool {
    // Let the block cache handle long replies. A leading number and period
    // may introduce an ordered list, not a literal line of prose.
    if text.len() > 4096
        || !text.starts_with(char::is_alphanumeric)
        || text
            .trim_start_matches(|ch: char| ch.is_ascii_digit())
            .strip_prefix('.')
            .is_some_and(|after| after.is_empty() || after.starts_with(' '))
    {
        return false;
    }
    let mut space = true;
    for ch in text.chars() {
        if ch == ' ' {
            if space {
                return false;
            }
            space = true;
        } else {
            if !(ch.is_alphanumeric()
                || matches!(
                    ch,
                    '.' | ',' | '!' | '?' | ';' | ':' | '-' | '\'' | '，' | '。' | '？' | '！' | '、' | '：' | '；'
                ))
            {
                return false;
            }
            space = false;
        }
    }
    !space
}

pub(super) fn plain_galley(
    ctx: &Context,
    text: &str,
    width: f32,
    font: FontChoice,
    size: f32,
    color: Color32,
) -> Option<Arc<Galley>> {
    if !plain_paragraph(text) {
        return None;
    }
    let (family, _) = reading_font(font, ReadingFace::Regular);
    Some(widgets::layout_text(
        ctx,
        text,
        FontId::new(size, family),
        color,
        width,
        Some(size * SAY_LINE),
    ))
}

fn parse(text: &str) -> Vec<Block> {
    let normalized = prepare_markdown(text);
    let mut events = Parser::new_ext(&normalized, markdown_options()).peekable();
    parse_blocks(&mut events)
}

/// Match across inline styles, never across separate galleys, images or math. Reuse one
/// block buffer instead of materializing a second copy of every paragraph at once.
pub(super) fn visit_searchable(text: &str, mut visit: impl FnMut(&str)) {
    if plain_paragraph(text) {
        visit(text);
        return;
    }
    let mut block = String::new();
    let mut flush = |block: &mut String| {
        if !block.is_empty() {
            visit(block);
            block.clear();
        }
    };
    let normalized = prepare_markdown(text);
    let mut images = 0usize;
    let mut in_code = false;
    for event in Parser::new_ext(&normalized, markdown_options()) {
        match event {
            Event::Start(Tag::Image { .. }) => {
                flush(&mut block);
                images += 1;
            }
            Event::End(TagEnd::Image) => images -= 1,
            _ if images > 0 => {}
            Event::Start(tag) if is_block_start(&tag) => {
                flush(&mut block);
                in_code = matches!(tag, Tag::CodeBlock(_));
            }
            Event::End(tag) if is_block_end(&tag) => {
                flush(&mut block);
                in_code = false;
            }
            Event::Text(run) if !in_code => {
                let skip = block.is_empty() || block.ends_with(char::is_whitespace);
                block.push_str(&collapse_ws(&run, skip));
            }
            Event::Text(run) | Event::Html(run) => block.push_str(&run),
            Event::Code(code) => block.push_str(&restore_code_dollars(&code)),
            Event::SoftBreak if !block.ends_with(char::is_whitespace) => block.push(' '),
            Event::HardBreak => block.push('\n'),
            Event::Rule | Event::InlineMath(_) | Event::DisplayMath(_) => flush(&mut block),
            Event::TaskListMarker(checked) => {
                block.push_str(if checked { "☑ " } else { "☐ " });
            }
            Event::FootnoteReference(name) => {
                block.push_str("[^");
                block.push_str(&name);
                block.push(']');
            }
            _ => {}
        }
    }
    flush(&mut block);
}

fn parse_blocks<'a, I>(events: &mut Peekable<I>) -> Vec<Block>
where
    I: Iterator<Item = Event<'a>>,
{
    let mut blocks: Vec<Block> = Vec::new();
    loop {
        let block_start = match events.peek() {
            Some(Event::Start(tag)) => is_block_start(tag),
            _ => false,
        };
        if block_start {
            let Some(Event::Start(tag)) = events.next() else {
                break;
            };
            match tag {
                Tag::Paragraph => {
                    let spans = parse_inlines(events);
                    consume_end(events, |end| matches!(end, TagEnd::Paragraph));
                    push_paragraph_blocks(&mut blocks, spans);
                }
                Tag::Heading { level, .. } => {
                    let spans = parse_inlines(events);
                    consume_end(events, |end| matches!(end, TagEnd::Heading(_)));
                    if !spans.is_empty() {
                        blocks.push(Block::Heading {
                            level: heading_number(level),
                            spans,
                        });
                    }
                }
                Tag::CodeBlock(kind) => {
                    let lang = match kind {
                        CodeBlockKind::Indented => String::new(),
                        CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or_default().to_owned(),
                    };
                    let mut code = String::new();
                    for event in events.by_ref() {
                        match event {
                            Event::Text(text) => code.push_str(&text),
                            Event::End(TagEnd::CodeBlock) => break,
                            _ => {}
                        }
                    }
                    if code.ends_with('\n') {
                        code.pop();
                    }
                    blocks.push(Block::Code { lang, code });
                }
                Tag::List(start) => {
                    let mut items = Vec::new();
                    loop {
                        match events.peek() {
                            Some(Event::Start(Tag::Item)) => {
                                events.next();
                                let mut task = None;
                                if let Some(Event::TaskListMarker(checked)) = events.peek() {
                                    task = Some(*checked);
                                    events.next();
                                }
                                let inner = parse_blocks(events);
                                consume_end(events, |end| matches!(end, TagEnd::Item));
                                items.push(ListItem { task, blocks: inner });
                            }
                            Some(Event::End(TagEnd::List(_))) => {
                                events.next();
                                break;
                            }
                            Some(_) => {
                                events.next();
                            }
                            None => break,
                        }
                    }
                    blocks.push(Block::List {
                        ordered: start.is_some(),
                        start: start.unwrap_or(1),
                        items,
                    });
                }
                Tag::Item => {
                    let inner = parse_blocks(events);
                    consume_end(events, |end| matches!(end, TagEnd::Item));
                    blocks.extend(inner);
                }
                Tag::BlockQuote(_) => {
                    let inner = parse_blocks(events);
                    consume_end(events, |end| matches!(end, TagEnd::BlockQuote(_)));
                    blocks.push(Block::Quote(inner));
                }
                Tag::Table(_) => {
                    let (header, rows) = parse_table(events);
                    blocks.push(Block::Table { header, rows });
                }
                Tag::HtmlBlock => {
                    let mut html = String::new();
                    for event in events.by_ref() {
                        match event {
                            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => html.push_str(&text),
                            Event::End(TagEnd::HtmlBlock) => break,
                            _ => {}
                        }
                    }
                    if !html.trim().is_empty() {
                        blocks.push(Block::Paragraph(vec![Span::plain(html.trim())]));
                    }
                }
                Tag::FootnoteDefinition(_) => {
                    let inner = parse_blocks(events);
                    consume_end(events, |end| matches!(end, TagEnd::FootnoteDefinition));
                    blocks.extend(inner);
                }
                Tag::DefinitionList | Tag::DefinitionListTitle | Tag::DefinitionListDefinition => {
                    let inner = parse_blocks(events);
                    consume_end(events, |_| true);
                    blocks.extend(inner);
                }
                Tag::MetadataBlock(_) => {
                    for event in events.by_ref() {
                        if matches!(event, Event::End(TagEnd::MetadataBlock(_))) {
                            break;
                        }
                    }
                }
                Tag::TableHead | Tag::TableRow | Tag::TableCell => {
                    // Only reachable for malformed input; the table reader consumes these.
                    let inner = parse_blocks(events);
                    consume_end(events, |_| true);
                    blocks.extend(inner);
                }
                _ => {
                    let inner = parse_blocks(events);
                    consume_end(events, |_| true);
                    blocks.extend(inner);
                }
            }
            continue;
        }

        match events.peek() {
            None | Some(Event::End(_)) => break,
            Some(Event::Rule) => {
                events.next();
                blocks.push(Block::Rule);
            }
            Some(Event::Html(html)) => {
                let text = html.trim().to_owned();
                events.next();
                if !text.is_empty() {
                    blocks.push(Block::Paragraph(vec![Span::plain(text)]));
                }
            }
            Some(_) => {
                let spans = parse_inlines(events);
                push_paragraph_blocks(&mut blocks, spans);
            }
        }
    }
    blocks
}

fn parse_table<'a, I>(events: &mut Peekable<I>) -> (Vec<Vec<Span>>, Vec<Vec<Vec<Span>>>)
where
    I: Iterator<Item = Event<'a>>,
{
    let mut header = Vec::new();
    let mut rows = Vec::new();
    if matches!(events.peek(), Some(Event::Start(Tag::TableHead))) {
        events.next();
        header = parse_row(events);
    }
    while matches!(events.peek(), Some(Event::Start(Tag::TableRow))) {
        events.next();
        rows.push(parse_row(events));
    }
    consume_end(events, |end| matches!(end, TagEnd::Table));
    (header, rows)
}

fn parse_row<'a, I>(events: &mut Peekable<I>) -> Vec<Vec<Span>>
where
    I: Iterator<Item = Event<'a>>,
{
    let mut cells = Vec::new();
    loop {
        match events.peek() {
            Some(Event::Start(Tag::TableCell)) => {
                events.next();
                let spans = parse_inlines(events);
                consume_end(events, |end| matches!(end, TagEnd::TableCell));
                cells.push(spans);
            }
            Some(Event::End(TagEnd::TableHead)) | Some(Event::End(TagEnd::TableRow)) => {
                events.next();
                break;
            }
            Some(_) => {
                events.next();
            }
            None => break,
        }
    }
    cells
}

fn parse_inlines<'a, I>(events: &mut Peekable<I>) -> Vec<Span>
where
    I: Iterator<Item = Event<'a>>,
{
    let mut spans: Vec<Span> = Vec::new();
    let base = InlineStyle::default();
    let mut stack = Vec::<InlineStyle>::new();
    loop {
        let event = events.peek();
        if event.is_none() {
            break;
        }
        if let Some(Event::End(end)) = event
            && is_block_end(end)
        {
            break;
        }
        if let Some(Event::Start(tag)) = event
            && is_block_start(tag)
        {
            break;
        }
        let Some(event) = events.next() else {
            break;
        };
        let style = stack.last().unwrap_or(&base);
        match event {
            Event::Start(tag) => match tag {
                Tag::Strong => push_style(&mut stack, |style| style.strong = true),
                Tag::Emphasis => push_style(&mut stack, |style| style.emphasis = true),
                Tag::Strikethrough => push_style(&mut stack, |style| style.strike = true),
                Tag::Link { dest_url, .. } => push_style(&mut stack, |style| {
                    style.link_url = Some(dest_url.to_string());
                }),
                Tag::Image { dest_url, .. } => {
                    let alt = collect_image_alt(events);
                    spans.push(Span::image(alt, dest_url.to_string(), style));
                }
                _ => stack.push(stack.last().cloned().unwrap_or_default()),
            },
            Event::End(end) => {
                if !is_block_end(&end) {
                    stack.pop();
                }
            }
            Event::Text(text) => {
                let drop_leading = spans.last().is_none_or(|span| span.text.ends_with(char::is_whitespace));
                append_text(&mut spans, &collapse_ws(&text, drop_leading), style, false);
            }
            Event::Code(code) => {
                append_text(&mut spans, &restore_code_dollars(&code), style, true);
            }
            Event::SoftBreak => {
                if !spans
                    .last()
                    .is_some_and(|span| span.text.ends_with(char::is_whitespace))
                {
                    append_text(&mut spans, " ", style, false);
                }
            }
            Event::HardBreak => append_text(&mut spans, "\n", style, false),
            Event::TaskListMarker(checked) => {
                append_text(&mut spans, if checked { "☑ " } else { "☐ " }, style, false);
            }
            Event::FootnoteReference(name) => {
                append_text(&mut spans, &format!("[^{name}]"), style, false);
            }
            Event::InlineMath(text) => {
                let mut span = Span::math(&text, false);
                if !span.text.is_empty() {
                    span.link_url = style.link_url.clone();
                    spans.push(span);
                }
            }
            Event::DisplayMath(text) => {
                let mut span = Span::math(&text, true);
                if !span.text.is_empty() {
                    span.link_url = style.link_url.clone();
                    spans.push(span);
                }
            }
            _ => {}
        }
    }
    spans
}

fn push_style(stack: &mut Vec<InlineStyle>, change: impl FnOnce(&mut InlineStyle)) {
    let mut next = stack.last().cloned().unwrap_or_default();
    change(&mut next);
    stack.push(next);
}

fn append_text(spans: &mut Vec<Span>, text: &str, style: &InlineStyle, code: bool) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.code == code
        && last.image.is_none()
        && last.math.is_none()
        && last.strong == style.strong
        && last.emphasis == style.emphasis
        && last.strike == style.strike
        && last.link_url == style.link_url
    {
        last.text.push_str(text);
        return;
    }
    spans.push(Span {
        text: text.to_owned(),
        code,
        strong: style.strong,
        emphasis: style.emphasis,
        strike: style.strike,
        link_url: style.link_url.clone(),
        image: None,
        math: None,
    });
}

fn collapse_ws(text: &str, mut gap: bool) -> Cow<'_, str> {
    let mut out = String::new();
    let mut start = 0;
    for (at, ch) in text.char_indices() {
        let space = ch.is_whitespace();
        if space && (gap || ch != ' ') {
            out.push_str(&text[start..at]);
            if !gap {
                out.push(' ');
            }
            start = at + ch.len_utf8();
        }
        gap = space;
    }
    if start == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[start..]);
    Cow::Owned(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LinkTarget {
    Web(String),
    Local {
        path: PathBuf,
        /// The Markdown itself named an absolute path (not a relative path joined to `base`
        /// and not `~`). Only such links may offer Explorer reveal outside workspace roots.
        explicit: bool,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct LinkMenuRequest {
    pub target: LinkTarget,
    pub anchor: Pos2,
}

fn link_menu_id() -> Id {
    Id::unique("barehand-link-menu-request")
}

impl Default for LinkMenuRequest {
    fn default() -> Self {
        Self {
            target: LinkTarget::Web(String::new()),
            anchor: Pos2::ZERO,
        }
    }
}

/// Take the pending link click for this frame, if any.
pub(crate) fn take_link_menu_request(ctx: &Context) -> Option<LinkMenuRequest> {
    ctx.data_mut(|data| data.remove_temp(link_menu_id()))
}

fn web_link(url: &str) -> Option<&str> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty() && url.len() <= 2048 && !url.chars().any(|c| c.is_control() || c.is_whitespace())).then_some(url)
}

/// Resolve a Markdown link against `base` and report whether it explicitly named an absolute
/// location. Pure lexical work: never touches the filesystem.
fn local_link_target(url: &str, base: &Path) -> Option<(PathBuf, bool)> {
    let path = local_link_source(url)?;
    let explicit = path.is_absolute();
    Some((base.join(path), explicit))
}

const REPLY_IMAGE_HEIGHT: f32 = 200.0;

fn fit_image(size: Vec2, width: f32) -> Vec2 {
    if size.x <= 0.0 || size.y <= 0.0 {
        return Vec2::ZERO;
    }
    let max_width = width.clamp(1.0, 400.0);
    let scale = (max_width / size.x).min(REPLY_IMAGE_HEIGHT / size.y).min(1.0);
    Vec2::new((size.x * scale).max(1.0), (size.y * scale).max(1.0))
}

fn link_at_char<'a>(spans: &'a [Span], math: Option<&PreparedMath>, index: usize) -> Option<&'a str> {
    let mut start = 0;
    for (span_index, span) in spans.iter().enumerate() {
        let formula = span.math.is_some()
            && math
                .and_then(|prepared| prepared.formulas.get(span_index))
                .and_then(Option::as_ref)
                .is_some();
        let rendered = if formula { 2 } else { span.text.chars().count() };
        if rendered == 0 {
            continue;
        }
        let end = start + rendered;
        if index >= start && index < end {
            return if formula { None } else { span.link_url.as_deref() };
        }
        start = end;
    }
    None
}

fn push_paragraph_blocks(blocks: &mut Vec<Block>, spans: Vec<Span>) {
    if !spans
        .iter()
        .any(|span| span.image.is_some() || span.math.as_ref().is_some_and(|math| math.display))
    {
        if !spans.is_empty() {
            blocks.push(Block::Paragraph(spans));
        }
        return;
    }
    let mut run: Vec<Span> = Vec::new();
    let flush_run = |blocks: &mut Vec<Block>, run: &mut Vec<Span>| {
        if run.iter().any(|span| !span.text.trim().is_empty()) {
            blocks.push(Block::Paragraph(std::mem::take(run)));
        } else {
            run.clear();
        }
    };
    for mut span in spans {
        if let Some(image) = span.image.take() {
            flush_run(blocks, &mut run);
            blocks.push(Block::Image {
                alt: image.alt,
                src: image.src,
                link_url: span.link_url,
            });
        } else if span.math.as_ref().is_some_and(|math| math.display) {
            flush_run(blocks, &mut run);
            let source = span.text.trim().to_owned();
            if !source.is_empty() {
                blocks.push(Block::Math { source });
            }
        } else {
            run.push(span);
        }
    }
    if run.iter().any(|span| !span.text.trim().is_empty()) {
        blocks.push(Block::Paragraph(run));
    }
}

fn consume_end<'a, I>(events: &mut Peekable<I>, accepts: impl FnOnce(&TagEnd) -> bool)
where
    I: Iterator<Item = Event<'a>>,
{
    if let Some(Event::End(end)) = events.peek()
        && accepts(end)
    {
        events.next();
    }
}

fn heading_number(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn is_block_start(tag: &Tag) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::BlockQuote(_)
            | Tag::CodeBlock(_)
            | Tag::HtmlBlock
            | Tag::List(_)
            | Tag::Item
            | Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Table(_)
            | Tag::TableHead
            | Tag::TableRow
            | Tag::TableCell
            | Tag::MetadataBlock(_)
    )
}

fn is_block_end(end: &TagEnd) -> bool {
    matches!(
        end,
        TagEnd::Paragraph
            | TagEnd::Heading(_)
            | TagEnd::BlockQuote(_)
            | TagEnd::CodeBlock
            | TagEnd::HtmlBlock
            | TagEnd::List(_)
            | TagEnd::Item
            | TagEnd::FootnoteDefinition
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::Table
            | TagEnd::TableHead
            | TagEnd::TableRow
            | TagEnd::TableCell
            | TagEnd::MetadataBlock(_)
    )
}

struct InlineFormula {
    image: math::MathImage,
    row_height: f32,
}

struct PreparedMath {
    formulas: Vec<Option<InlineFormula>>,
    marker_font: FontId,
    nbsp_advance: f32,
}

/// Keep a galley with the exact spans and formula positions used to lay it out.
struct LaidOutText<'a> {
    spans: &'a [Span],
    math: Option<PreparedMath>,
    layout: Arc<InlineLayout>,
}

fn inline_math_metrics(ui: &Ui, font_id: &FontId) -> (f32, f32) {
    let mut probe = LayoutJob::default();
    probe.wrap.max_width = f32::INFINITY;
    probe.append(
        "M\u{00A0}",
        0.0,
        TextFormat {
            font_id: font_id.clone(),
            color: Color32::WHITE,
            ..Default::default()
        },
    );
    let galley = ui.painter().layout_job(probe);
    let mut glyphs = galley.rows.iter().flat_map(|row| row.row.glyphs.iter());
    let first = glyphs.next();
    let space = glyphs.find(|glyph| glyph.chr == '\u{00A0}');
    let constant = first
        .map(|glyph| glyph.font_face_ascent - 0.5 * glyph.font_face_height)
        .filter(|value| value.is_finite())
        .unwrap_or(font_id.size * 0.4);
    let advance = space
        .map(|glyph| glyph.advance_width)
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(font_id.size * 0.28);
    (constant, advance)
}

fn paint_math_images(painter: &egui::Painter, rect: Rect, galley: &Galley, spans: &[Span], prepared: &PreparedMath) {
    // Placeholder text is not an identity: code/prose can contain WORD JOINER + NBSP.
    // Use the same rendered character offsets as link hit testing, without collecting a
    // second vector of formula references on every paint.
    let mut offset = 0;
    let mut formulas = spans
        .iter()
        .enumerate()
        .filter_map(|(index, span)| {
            let formula = prepared.formulas.get(index).and_then(Option::as_ref);
            let start = offset;
            offset += if formula.is_some() {
                2
            } else {
                span.text.chars().count()
            };
            formula.map(|formula| (start, formula))
        })
        .peekable();
    let mut index = 0;
    for row in &galley.rows {
        for glyph in &row.glyphs {
            if let Some(&(start, formula)) = formulas.peek()
                && start == index
            {
                let left = rect.min.x + row.pos.x + glyph.pos.x;
                let baseline = rect.min.y + row.pos.y + glyph.pos.y;
                let image_rect = Rect::from_min_size(
                    Pos2::new(left, baseline - formula.image.height),
                    Vec2::new(formula.image.width, formula.image.height + formula.image.depth),
                );
                painter.image(
                    formula.image.texture.id(),
                    image_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
                formulas.next();
            }
            index += 1;
        }
        index += usize::from(row.ends_with_newline);
    }
}

// Bounded token cache for the code blocks this thread recently painted. Tokens are a pure
// function of the fence language and source, so a static block costs its first frame only.
//
// A fence's stable ID names its previous revision, not the unrelated fence
// drawn immediately before it. Charge both plain and highlighted lines.
const TOKEN_CACHE_BLOCKS: usize = 16;
const TOKEN_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
struct TokenCache {
    entries: HashMap<Id, CachedTokens>,
    bytes: usize,
    clock: u64,
    #[cfg(test)]
    misses: u64,
}

struct CachedTokens {
    source: String,
    lang: String,
    used: u64,
    bytes: usize,
    tokens: Rc<BlockTokens>,
}

thread_local! {
    static TOKEN_CACHE: RefCell<TokenCache> = RefCell::new(TokenCache::default());
}

#[derive(Default)]
struct CodeMetrics {
    width: f32,
    scale: f32,
    rows: Vec<WrappedLine>,
}

// Tokens of one code block, indexed by line: `lines[i]..lines[i + 1]` is line `i`.
struct BlockTokens {
    lines: Vec<u32>,
    tokens: Vec<(u32, SyntaxKind)>,
    // `false` for a block that stays plain; its painter takes the source line itself.
    highlighted: bool,
    // Only the last line of a growing prefix can still change.
    last_start: usize,
    before_last: LexState,
    metrics: RefCell<CodeMetrics>,
}

impl BlockTokens {
    fn line(&self, index: usize) -> &[(u32, SyntaxKind)] {
        &self.tokens[self.lines[index] as usize..self.lines[index + 1] as usize]
    }

    fn extend(&mut self, code: &str, highlighter: Option<Highlighter>) {
        self.lines.pop();
        self.tokens.truncate(*self.lines.last().unwrap_or(&0) as usize);
        let mut state = self.before_last;
        let mut start = self.last_start;
        for line in code[start..].split('\n') {
            self.last_start = start;
            self.before_last = state;
            if let Some(lexer) = highlighter {
                lexer.spans(line.strip_suffix('\r').unwrap_or(line), &mut state, |text, kind| {
                    self.tokens.push((text.len() as u32, kind));
                });
            }
            self.lines.push(self.tokens.len() as u32);
            start += line.len() + 1;
        }
    }
}

impl TokenCache {
    fn get(&mut self, lang: &str, code: &str, id: Id) -> Rc<BlockTokens> {
        self.clock = self.clock.wrapping_add(1);
        if let Some(entry) = self.entries.get_mut(&id)
            && entry.lang == lang
            && entry.source == code
        {
            entry.used = self.clock;
            return entry.tokens.clone();
        }
        #[cfg(test)]
        {
            self.misses += 1;
        }
        let highlighter = Highlighter::new(lang, code);
        let previous = self.entries.remove(&id).and_then(|old| {
            self.bytes -= old.bytes;
            if old.lang != lang || old.tokens.highlighted != highlighter.is_some() || !code.starts_with(&old.source) {
                return None;
            }
            Some((Rc::into_inner(old.tokens)?, old.source))
        });
        let (mut block, mut source) = previous.unwrap_or_else(|| {
            (
                BlockTokens {
                    lines: vec![0, 0],
                    tokens: Vec::new(),
                    highlighted: highlighter.is_some(),
                    last_start: 0,
                    before_last: LexState::default(),
                    metrics: RefCell::default(),
                },
                String::new(),
            )
        });
        // The old last line may have gained tokens or started wrapping.
        block.metrics.get_mut().rows.truncate(block.lines.len() - 2);
        block.extend(code, highlighter);
        let metrics = block.metrics.get_mut();
        metrics.rows.reserve(block.lines.len() - 1 - metrics.rows.len());
        let bytes = lang.len()
            + block.lines.capacity() * size_of::<u32>()
            + block.tokens.capacity() * size_of::<(u32, SyntaxKind)>()
            + metrics.rows.capacity() * size_of::<WrappedLine>();
        let tokens = Rc::new(block);
        if bytes + code.len() <= TOKEN_CACHE_BYTES {
            source.push_str(&code[source.len()..]);
            if bytes + source.capacity() > TOKEN_CACHE_BYTES {
                source.shrink_to_fit();
            }
            let bytes = bytes + source.capacity();
            while self.entries.len() >= TOKEN_CACHE_BLOCKS || self.bytes + bytes > TOKEN_CACHE_BYTES {
                let Some(&key) = self.entries.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k) else {
                    break;
                };
                self.bytes -= self.entries.remove(&key).unwrap().bytes;
            }
            self.entries.insert(
                id,
                CachedTokens {
                    lang: lang.into(),
                    source,
                    used: self.clock,
                    bytes,
                    tokens: tokens.clone(),
                },
            );
            self.bytes += bytes;
        }
        tokens
    }
}

pub(super) struct ReplyImages<'a> {
    pub session: &'a Path,
    pub number: usize,
    pub user_stamp: u64,
    pub cache: &'a mut AttachmentImages,
}

pub(super) enum ImageEvent {
    Open(ReplyImage),
    Menu(ReplyImage, Pos2),
}

pub(super) struct Renderer<'a> {
    palette: Palette,
    font: FontChoice,
    size: f32,
    base_id: Id,
    code_blocks: u32,
    dynamic_height: bool,
    icons: &'a mut IconCache,
    link_base: Option<&'a Path>,
    images: Option<ReplyImages<'a>>,
    text_override: Option<Color32>,
    menu_anchor: Option<Pos2>,
    local_open: Option<ImageEvent>,
}

impl<'resources> Renderer<'resources> {
    pub(super) fn new(
        palette: Palette,
        font: FontChoice,
        size: f32,
        base_id: Id,
        icons: &'resources mut IconCache,
    ) -> Self {
        Self {
            palette,
            font,
            size,
            base_id,
            code_blocks: 0,
            dynamic_height: false,
            icons,
            link_base: None,
            images: None,
            text_override: None,
            menu_anchor: None,
            local_open: None,
        }
    }

    pub(super) fn in_log(mut self, menu_anchor: Option<Pos2>, reasoning: bool) -> Self {
        self.menu_anchor = menu_anchor;
        if reasoning {
            self.text_override = Some(self.palette.muted);
            self.size = 13.5;
        }
        self
    }

    /// Paint one reply at the cursor. The host owns the media cache and opens any clicked path.
    pub(super) fn reply(
        mut self,
        ui: &mut Ui,
        text: &str,
        width: f32,
        link_base: Option<&'resources Path>,
        images: Option<ReplyImages<'resources>>,
    ) -> Option<ImageEvent> {
        self.link_base = link_base;
        self.images = images;
        self.top_blocks(ui, text, width);
        self.local_open
    }

    fn text_color(&self) -> Color32 {
        self.text_override.unwrap_or(self.palette.ink)
    }

    fn top_blocks(&mut self, ui: &mut Ui, text: &str, width: f32) {
        if let Some(galley) = plain_galley(ui.ctx(), text, width, self.font, self.size, self.text_color()) {
            ui.with_auto_id_scope(self.base_id.with(("block", 0usize)), |ui| {
                let height = galley.size().y.max(self.size * SAY_LINE * 0.5);
                let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
                if ui.is_rect_visible(rect.expand(4.0)) || ui.selection_rect().intersects(rect) {
                    super::selectable::galley(ui, rect, galley);
                } else {
                    ui.skip_ahead_auto_ids(1);
                }
            });
            return;
        }
        let blocks = PARSED_MARKDOWN.with(|cache| cache.borrow_mut().get(self.base_id, text));
        // Bind measurements to the exact parsed revision. A streaming edit or a cache eviction
        // drops its heights too. Image dimensions may change independently of the source.
        let style = (
            width,
            self.font,
            self.size,
            ui.ctx().pixels_per_point(),
            ui.spacing().item_spacing,
            self.text_override.is_some(),
        );
        let mut first = true;
        let mut metrics = PARSED_MARKDOWN.with(|cache| {
            let mut cache = cache.borrow_mut();
            let entry = cache.entries.get_mut(&self.base_id)?;
            Some(
                entry
                    .metrics
                    .take()
                    .filter(|m| m.style == style)
                    .unwrap_or_else(|| BlockMetrics {
                        style,
                        measured: vec![BlockMeasure::default(); blocks.len()],
                    }),
            )
        });
        let bands = LayoutBands::new(ui);
        for (index, block) in blocks.iter().enumerate() {
            let measure = metrics.as_mut().and_then(|m| m.measured.get_mut(index));
            let start = ui.cursor().top();
            if let Some(&BlockMeasure { advance, code_blocks }) = measure.as_deref()
                && advance > 0.0
                && !bands.overlaps(start, advance)
            {
                // Preserve the distinction between the last widget's bottom and the cursor
                // (which includes trailing spacing). add_space alone inflates a fold's min_rect.
                ui.allocate_space(Vec2::new(width, (advance - ui.spacing().item_spacing.y).max(0.0)));
                first = false;
                self.code_blocks += code_blocks;
            } else {
                let before = self.code_blocks;
                self.dynamic_height = false;
                ui.with_auto_id_scope(self.base_id.with(("block", index)), |ui| {
                    self.blocks(ui, std::slice::from_ref(block), width, &mut first);
                });
                if let Some(measure) = measure
                    && !self.dynamic_height
                {
                    measure.advance = ui.cursor().top() - start;
                    measure.code_blocks = self.code_blocks - before;
                }
            }
        }
        if let Some(metrics) = metrics {
            PARSED_MARKDOWN.with(|cache| {
                if let Some(entry) = cache.borrow_mut().entries.get_mut(&self.base_id) {
                    entry.metrics = Some(metrics);
                }
            });
        }
    }

    fn blocks(&mut self, ui: &mut Ui, blocks: &[Block], width: f32, first: &mut bool) {
        for block in blocks {
            let top = match block {
                Block::Heading { .. } => 20.0,
                Block::Code { .. } | Block::Table { .. } => 12.0,
                Block::Math { .. } => 14.0,
                Block::List { .. } | Block::Quote(_) | Block::Paragraph(_) | Block::Image { .. } => 10.0,
                Block::Rule => 18.0,
            };
            if !*first {
                ui.add_space(if self.text_override.is_some() { top * 0.65 } else { top });
            }
            *first = false;
            match block {
                Block::Paragraph(spans) => {
                    self.paragraph(ui, spans, width, ParagraphStyle::body(self.size, self.text_color()));
                }
                Block::Image { alt, src, link_url } => self.image(ui, alt, src, link_url.as_deref(), width),
                Block::Math { source } => self.math(ui, source, width),
                Block::Heading { level, spans } => {
                    let size: f32 = match *level {
                        1 => 19.0,
                        2 => 17.0,
                        3 => 15.5,
                        _ => 14.5,
                    };
                    let size = if self.text_override.is_some() {
                        size.min(self.size + 1.0)
                    } else {
                        size
                    };
                    let style = ParagraphStyle {
                        size,
                        face: ReadingFace::Heading,
                        color: self.text_color(),
                        line_height: size * 1.35,
                    };
                    self.rich_cell(ui, spans, width, style);
                }
                Block::Code { lang, code } => self.code(ui, lang, code, width),
                Block::List { ordered, start, items } => self.list(ui, *ordered, *start, items, width),
                Block::Quote(inner) => self.quote(ui, inner, width),
                Block::Table { header, rows } => self.table(ui, header, rows, width),
                Block::Rule => {
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
                    ui.painter().rect_filled(rect, 0.0, self.palette.hair);
                }
            }
        }
    }

    /// A paragraph whose text is a fallback for something find does not search (an image's alt
    /// source, unsupported math). It stays selectable and painted, but not counted by find.
    fn chrome_paragraph(&self, ui: &mut Ui, span: Span, width: f32, style: ParagraphStyle) {
        let chrome = super::selectable::chrome_cursor(ui);
        self.paragraph(ui, &[span], width, style);
        super::selectable::mark_chrome(ui, chrome);
    }

    fn image(&mut self, ui: &mut Ui, alt: &str, src: &str, link: Option<&str>, width: f32) {
        if let Some(url) = web_link(src) {
            self.image_text(ui, alt, src, width, link.or(Some(url)));
            return;
        }
        // Even a nested image can resize its top-level container, but not its siblings.
        self.dynamic_height = true;
        let Some(base) = self
            .link_base
            .or_else(|| self.images.as_ref().map(|media| media.session))
        else {
            self.image_text(ui, alt, src, width, link);
            return;
        };
        let Some(path) = local_link_source(src) else {
            self.image_text(ui, alt, src, width, link);
            return;
        };
        // The bounded attachment worker validates file type, byte size and decoded dimensions.
        // A metadata probe here would block the UI on every frame for a congested UNC path.
        let Some(images) = &mut self.images else {
            self.image_text(ui, alt, src, width, link);
            return;
        };
        let thumbnail = thumbnail_path(images.session, images.number, images.user_stamp, src);
        // Measurement traverses the history too. Do not read or retain an image just because
        // its Markdown was measured, or let old off-screen rows pin the entire texture cache.
        let visible = !ui.is_sizing_pass()
            && ui.is_rect_visible(Rect::from_min_size(
                ui.cursor().min,
                Vec2::new(width, REPLY_IMAGE_HEIGHT),
            ));
        let Some((texture, size)) = images
            .cache
            .reply_texture(ui.ctx(), &thumbnail, &path, base, visible)
            .filter(|(_, size)| size.x > 0.0 && size.y > 0.0)
        else {
            self.image_text(ui, alt, src, width, link);
            return;
        };
        let draw_size = fit_image(size, width);
        let (rect, allocation) = ui.allocate_exact_size(Vec2::new(width, draw_size.y), Sense::hover());
        let image_rect = Rect::from_min_size(rect.min, draw_size);
        if !visible || !ui.is_rect_visible(image_rect) {
            return;
        }
        ui.painter().image(
            texture,
            image_rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        // The allocated widget identifies this occurrence, not its screen coordinates.
        // Scrolling/resizing between press and release must not replace its click identity.
        let id = allocation.id.with("md-image");
        let response = ui.interact(image_rect, id, Sense::click());
        if let Some(pos) = self
            .menu_anchor
            .filter(|&p| image_rect.intersect(ui.clip_rect()).contains(p))
        {
            self.local_open = Some(ImageEvent::Menu(ReplyImage::new(thumbnail, path, base), pos));
            return;
        }
        // The current Markdown revision owns the action, not the cached thumbnail. A
        // streaming reply can finish an enclosing link after the picture is already visible.
        if let Some(url) = link {
            Self::interact_link(ui, &response, |_| self.link_target(url));
            return;
        }
        let response = response.on_hover_cursor(CursorIcon::PointingHand);
        if response.hovered() {
            response.clone().on_hover_text(src);
        }
        if response.clicked() {
            self.local_open = Some(ImageEvent::Open(ReplyImage::new(thumbnail, path, base)));
        }
    }

    fn image_text(&self, ui: &mut Ui, alt: &str, src: &str, width: f32, url: Option<&str>) {
        let mut span = Span::plain(if alt.trim().is_empty() { src } else { alt });
        span.link_url = url.map(str::to_owned);
        self.chrome_paragraph(ui, span, width, ParagraphStyle::body(self.size, self.palette.ink));
    }

    fn math(&self, ui: &mut Ui, source: &str, width: f32) {
        let size = self.size * 1.15;
        if let Some(image) = math::formula(ui.ctx(), source, true, size, self.palette.ink) {
            let total_height = image.height + image.depth;
            let fit = if image.width > 0.0 {
                (width / image.width).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let draw = Vec2::new(image.width * fit, total_height * fit);
            if draw.x > 0.0 && draw.y > 0.0 {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(width, draw.y), Sense::hover());
                let image_rect = Rect::from_min_size(Pos2::new(rect.center().x - draw.x * 0.5, rect.top()), draw);
                ui.painter().image(
                    image.texture.id(),
                    image_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
                return;
            }
        }
        let mut span = Span::plain(source.trim());
        span.code = true;
        let style = ParagraphStyle {
            size: self.size * 0.88,
            ..ParagraphStyle::body(self.size, self.palette.muted)
        };
        self.chrome_paragraph(ui, span, width, style);
    }

    fn paragraph(&self, ui: &mut Ui, spans: &[Span], width: f32, style: ParagraphStyle) {
        if spans.is_empty() {
            return;
        }
        let text = self.layout_text(ui, spans, width, style);
        let height = text.layout.galley.size().y.max(style.line_height * 0.5);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
        if !ui.is_rect_visible(rect.expand(4.0)) && !ui.selection_rect().intersects(rect) {
            ui.skip_ahead_auto_ids(1); // the selectable galley's scope
            return;
        }
        self.paint_text(ui, rect, rect.min, &text);
    }

    fn layout_text<'a>(&self, ui: &Ui, spans: &'a [Span], width: f32, style: ParagraphStyle) -> LaidOutText<'a> {
        let math = self.prepare_math(ui, spans, style);
        let job = self.inline_job(spans, math.as_ref(), style, width);
        LaidOutText {
            spans,
            math,
            layout: layout_inline(ui, job),
        }
    }

    fn paint_text(&self, ui: &mut Ui, cell: Rect, pos: Pos2, text: &LaidOutText<'_>) {
        let galley = &text.layout.galley;
        let rect = Rect::from_min_size(pos, galley.size());
        for run in &text.layout.runs {
            let chip = inline_chip_rect(galley, run).translate(rect.min.to_vec2());
            ui.painter()
                .rect_filled(chip, widgets::inline_code_metrics(run.size).1, self.palette.fill_strong);
        }
        let response = super::selectable::galley_in_cell(ui, cell, pos, galley.clone());
        if let Some(math) = &text.math {
            paint_math_images(ui.painter(), rect, galley, text.spans, math);
        }
        if (response.hovered() || response.clicked()) && text.spans.iter().any(|span| span.link_url.is_some()) {
            Self::interact_link(ui, &response, |pointer| {
                Self::link_at_pointer(text.spans, text.math.as_ref(), galley, pointer? - rect.min)
                    .and_then(|url| self.link_target(url))
            });
        }
    }

    fn prepare_math(&self, ui: &Ui, spans: &[Span], style: ParagraphStyle) -> Option<PreparedMath> {
        if !spans.iter().any(|span| span.math.is_some()) {
            return None;
        }
        let (family, _) = reading_font(self.font, style.face);
        let marker_font = FontId::new(style.size, family);
        let (baseline_constant, nbsp_advance) = inline_math_metrics(ui, &marker_font);
        let formulas: Vec<Option<InlineFormula>> = spans
            .iter()
            .map(|span| {
                let math = span.math.as_ref()?;
                let math_size = style.size * if math.display { 1.15 } else { 1.06 };
                let color = if span.link_url.is_some() {
                    self.palette.link
                } else {
                    style.color
                };
                let image = math::formula(ui.ctx(), &span.text, math.display, math_size, color)?;
                if image.width <= 0.0 || image.height + image.depth <= 0.0 {
                    return None;
                }
                let row_height = style
                    .line_height
                    .max(2.0 * (image.height - baseline_constant))
                    .max(2.0 * (image.depth + baseline_constant))
                    .ceil()
                    + 1.0;
                Some(InlineFormula { image, row_height })
            })
            .collect();
        Some(PreparedMath {
            formulas,
            marker_font,
            nbsp_advance,
        })
    }

    // A focused picture has one destination even when activated by keyboard. A paragraph
    // may contain several links, so it must hit a particular glyph before choosing one.
    fn interact_link(ui: &Ui, response: &Response, target_at: impl Fn(Option<Pos2>) -> Option<LinkTarget>) {
        if let Some(pointer) = response.hover_pos()
            && let Some(target) = target_at(Some(pointer))
        {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            match target {
                LinkTarget::Web(url) => {
                    response.clone().on_hover_text(url.as_str());
                }
                LinkTarget::Local { path, .. } => {
                    response.clone().on_hover_text(path.display().to_string());
                }
            }
        }
        if response.clicked()
            && let Some(target) = target_at(response.interact_pointer_pos())
        {
            ui.ctx().data_mut(|data| {
                data.insert_temp(
                    link_menu_id(),
                    LinkMenuRequest {
                        target,
                        anchor: response
                            .interact_pointer_pos()
                            .unwrap_or_else(|| response.rect.center()),
                    },
                );
            });
            ui.ctx().request_repaint();
        }
    }

    fn link_target(&self, url: &str) -> Option<LinkTarget> {
        if let Some(web) = web_link(url) {
            return Some(LinkTarget::Web(web.to_owned()));
        }
        local_link_target(url, self.link_base?).map(|(path, explicit)| LinkTarget::Local { path, explicit })
    }

    fn link_at_pointer<'a>(
        spans: &'a [Span],
        math: Option<&PreparedMath>,
        galley: &Galley,
        relative: Vec2,
    ) -> Option<&'a str> {
        let index = super::selectable::char_at_pointer(galley, relative)?;
        link_at_char(spans, math, index)
    }

    fn inline_job(
        &self,
        spans: &[Span],
        math: Option<&PreparedMath>,
        style: ParagraphStyle,
        wrap_width: f32,
    ) -> LayoutJob {
        let mut job = LayoutJob::default();
        job.wrap.max_width = wrap_width;
        let code_size = style.size * 0.88;
        let valign = if math.is_some() { Align::Center } else { Align::BOTTOM };
        let mut previous_code = None;
        for (index, span) in spans.iter().enumerate() {
            if span.text.is_empty() && span.math.is_none() {
                continue;
            }
            // Formula placeholders reserve the same chip boundary space as prose.
            // Put it on the first marker, never between the marker and its width placeholder.
            let leading = if previous_code.is_some_and(|code| code != span.code) {
                // Reserve one outer chip padding; glyph sidebearings supply the optical margin.
                widgets::inline_code_metrics(code_size).0 + code_size * 0.12
            } else {
                0.0
            };
            let color = if span.link_url.is_some() {
                self.palette.link
            } else {
                style.color
            };
            if span.math.is_some() {
                previous_code = Some(false);
                if let Some(prepared) = math
                    && let Some(formula) = prepared.formulas.get(index).and_then(Option::as_ref)
                {
                    let width_size = style.size * (formula.image.width / prepared.nbsp_advance);
                    if width_size.is_finite() && width_size > 0.0 {
                        job.append(
                            "\u{2060}",
                            leading,
                            TextFormat {
                                font_id: prepared.marker_font.clone(),
                                color: Color32::TRANSPARENT,
                                line_height: Some(formula.row_height),
                                valign: Align::Center,
                                ..Default::default()
                            },
                        );
                        job.append(
                            "\u{00A0}",
                            0.0,
                            TextFormat {
                                font_id: FontId::new(width_size, prepared.marker_font.family.clone()),
                                color: Color32::TRANSPARENT,
                                line_height: Some(formula.row_height),
                                valign: Align::Center,
                                ..Default::default()
                            },
                        );
                        continue;
                    }
                }
                if !span.text.is_empty() {
                    job.append(
                        &span.text,
                        leading,
                        TextFormat {
                            font_id: FontId::new(code_size, fonts::named(fonts::MONO)),
                            color,
                            line_height: Some(style.line_height),
                            valign,
                            background: self.palette.fill_strong,
                            expand_bg: 1.5,
                            ..Default::default()
                        },
                    );
                }
                continue;
            }
            let (family, size, italic) = if span.code {
                (
                    if span.strong {
                        fonts::named(fonts::INLINE_MONO_BOLD)
                    } else {
                        fonts::named(fonts::INLINE_MONO)
                    },
                    code_size,
                    span.emphasis,
                )
            } else {
                let face = if span.strong {
                    ReadingFace::Bold
                } else if span.emphasis {
                    ReadingFace::Italic
                } else {
                    style.face
                };
                let (family, synthesized) = reading_font(self.font, face);
                let italic = synthesized || (span.emphasis && span.strong);
                (family, style.size, italic)
            };
            let mut format = TextFormat {
                font_id: FontId::new(size, family),
                color,
                line_height: Some(style.line_height),
                italics: italic,
                valign: if span.code { Align::Center } else { valign },
                ..Default::default()
            };
            if span.strike {
                format.strikethrough = Stroke::new(1.0, color);
            }
            // LayoutSection::leading_space reserves real width without inserting invisible
            // characters into copied text or shifting link/cursor character offsets.
            previous_code = Some(span.code);
            job.append(&span.text, leading, format);
        }
        job
    }

    fn code(&mut self, ui: &mut Ui, lang: &str, code: &str, width: f32) {
        let painter = ui.painter().clone();
        let mono = FontId::new(12.5, fonts::named(fonts::MONO));
        let line_height = 20.0;
        let border = 1.0;
        let bar_height = 32.0;
        let pre_top = 4.0;
        let pre_bottom = 12.0;
        let pre_left = 14.0;
        let pre_right = 14.0;
        let bar_pad_left = 14.0;
        let bar_pad_right = 8.0;
        let label = lang.trim();
        let is_diff = label.eq_ignore_ascii_case("diff") || label.eq_ignore_ascii_case("patch");
        let copy_id = Id::unique((self.base_id, "md-code-copy", self.code_blocks));
        self.code_blocks += 1;
        let tokens = TOKEN_CACHE.with(|cache| cache.borrow_mut().get(lang, code, copy_id));
        let line_count = tokens.lines.len() - 1;
        let digits = (line_count.max(1).ilog10() + 1) as f32;
        let gutter = 10.0 + digits * 7.5;
        let code_width = (width - border * 2.0 - pre_left - pre_right - gutter - 10.0).max(40.0);

        let layout = |index: usize, line: &str| {
            if line.is_empty() {
                return (None, None);
            }
            let mut job = LayoutJob::default();
            job.wrap.max_width = code_width;
            let mut append = |text: &str, color, italics| {
                job.append(
                    text,
                    0.0,
                    TextFormat {
                        font_id: mono.clone(),
                        color,
                        line_height: Some(line_height),
                        baseline_from_center: Some(fonts::code_baseline(mono.size)),
                        italics,
                        ..Default::default()
                    },
                );
            };
            let diff = is_diff.then(|| DiffClass::of(line));
            if let Some(class) = diff {
                match class {
                    DiffClass::Added | DiffClass::Removed => {
                        let (sign, rest) = line.split_at(1);
                        let color = if class == DiffClass::Added {
                            self.palette.ok
                        } else {
                            self.palette.red
                        };
                        append(sign, color, false);
                        if !rest.is_empty() {
                            append(rest, self.palette.ink, false);
                        }
                    }
                    DiffClass::Hunk | DiffClass::Meta => append(line, self.palette.muted, false),
                    DiffClass::Context => append(line, self.palette.ink, false),
                }
            } else if tokens.highlighted {
                let mut remaining = line;
                for &(len, kind) in tokens.line(index) {
                    let (text, rest) = remaining.split_at(len as usize);
                    remaining = rest;
                    let color = match kind {
                        SyntaxKind::Plain => self.palette.ink,
                        SyntaxKind::Comment | SyntaxKind::Punctuation => self.palette.muted,
                        SyntaxKind::String => self.palette.syntax_string,
                        SyntaxKind::Number => self.palette.syntax_number,
                        SyntaxKind::Keyword => self.palette.syntax_keyword,
                        SyntaxKind::Function => self.palette.syntax_function,
                        SyntaxKind::Type => self.palette.syntax_type,
                    };
                    append(text, color, kind == SyntaxKind::Comment);
                }
            } else {
                append(line, self.palette.ink, false);
            }
            (Some(painter.layout_job(job)), diff)
        };
        let mut metrics = tokens.metrics.borrow_mut();
        let scale = ui.ctx().pixels_per_point();
        if metrics.width != code_width || metrics.scale != scale {
            metrics.rows.clear();
            metrics.width = code_width;
            metrics.scale = scale;
        }
        let rows = &mut metrics.rows;
        measure_lines(rows, code, line_count, |index, line| {
            let (galley, _) = layout(index, line);
            galley.map_or(line_height, |g| g.size().y.max(line_height))
        });
        let code_height = pre_top + rows.last().map_or(0.0, |row| row.bottom) + pre_bottom;
        let total_height = border * 2.0 + bar_height + code_height;
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, total_height), Sense::hover());
        painter.rect_filled(rect, 10.0, self.palette.codebg);
        painter.rect_stroke(rect, 10.0, Stroke::new(1.0, self.palette.hair), StrokeKind::Inside);
        // Pin the controls below the log's top fade, but keep row geometry in document space.
        let origin = rect.top() + border + bar_height + pre_top;
        let bar_top =
            (ui.clip_rect().top() + widgets::EDGE_FADE).clamp(rect.top() + border, rect.bottom() - border - bar_height);
        let text = egui::WidgetText::from(
            egui::RichText::new(if label.is_empty() { "Code" } else { label })
                .font(FontId::new(11.5, fonts::regular()))
                .color(self.palette.faint),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Body,
        );
        // The fence language label is chrome; only the code lines are reply text for find.
        let chrome = super::selectable::chrome_cursor(ui);
        painter.galley(
            Pos2::new(
                rect.left() + border + bar_pad_left,
                bar_top + (bar_height - text.size().y) * 0.5,
            ),
            text,
            Color32::PLACEHOLDER,
        );
        super::selectable::mark_chrome(ui, chrome);

        let copy_rect = Rect::from_min_size(
            Pos2::new(
                rect.right() - border - bar_pad_right - 28.0,
                bar_top + (bar_height - 28.0) * 0.5,
            ),
            Vec2::new(28.0, 28.0),
        );
        let copy = ui.interact(copy_rect, copy_id, Sense::click());
        let hover = barehand_ui::motion::hover(ui.ctx(), copy_id.with("hover"), copy.hovered() || copy.has_focus());
        if hover > 0.0 {
            painter.rect_filled(copy_rect, 6.6, self.palette.hover.gamma_multiply(hover));
        }
        let clicked = copy.clicked();
        let feedback = copy_feedback(ui.ctx(), copy_id, clicked);
        let color = with_alpha(self.palette.faint, 0.7).lerp_to_gamma(self.palette.ink, hover);
        paint_copy_glyph(
            ui.ctx(),
            &painter,
            self.icons,
            copy_rect.center(),
            16.0,
            color,
            feedback,
        );
        if clicked {
            ui.ctx().copy_text(code.to_owned());
        }
        copy.on_hover_cursor(CursorIcon::PointingHand);

        let painter = painter.with_clip_rect(rect.with_min_y(bar_top + bar_height));
        let body = rect.with_min_y(origin - pre_top).with_max_y(rect.bottom() - border);
        let mut lines = ui.new_child(egui::UiBuilder::new().max_rect(body));
        lines.set_clip_rect(painter.clip_rect());
        let ui = &mut lines;
        let mut next = 0;
        for index in LayoutBands::new(ui).lines(rows, origin) {
            ui.skip_ahead_auto_ids(index - next);
            next = index + 1;
            let top = line_top(rows, index);
            let height = rows[index].bottom - top;
            let y = origin + top;
            let line = code[rows[index].start..].lines().next().unwrap_or_default();
            let (galley, diff) = layout(index, line);
            if let Some(fill) = diff.and_then(|class| class.background(&self.palette)) {
                painter.rect_filled(
                    Rect::from_min_size(
                        Pos2::new(rect.left() + border, y),
                        Vec2::new(rect.width() - border * 2.0, height),
                    ),
                    0.0,
                    fill,
                );
            }
            let number_galley = painter.layout_no_wrap((index + 1).to_string(), mono.clone(), self.palette.faint);
            // Line numbers share the first visual row's baseline, including wrapped code.
            let number_top = widgets::gutter_number_top(galley.as_deref(), &number_galley, y, line_height);
            let chrome = super::selectable::chrome_cursor(ui);
            painter.galley(
                Pos2::new(
                    rect.left() + border + pre_left + gutter - number_galley.size().x,
                    number_top,
                ),
                number_galley,
                Color32::PLACEHOLDER,
            );
            super::selectable::mark_chrome(ui, chrome);
            let line_pos = Pos2::new(rect.left() + border + pre_left + gutter + 10.0, y);
            let cell = line_cell(body, rows, origin, index);
            let galley =
                galley.unwrap_or_else(|| painter.layout_no_wrap(String::new(), mono.clone(), self.palette.ink));
            super::selectable::galley_in_cell(ui, cell, line_pos, galley);
        }
    }

    fn list(&mut self, ui: &mut Ui, ordered: bool, start: u64, items: &[ListItem], width: f32) {
        if items.is_empty() {
            return;
        }
        let line_height = self.size * SAY_LINE;
        let task_size = self.size.max(14.0);
        let marker_width = if items.iter().any(|item| item.task.is_some()) {
            task_size + 6.0
        } else {
            24.0
        };
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                ui.add_space(4.0);
            }
            let mut inner_first = true;
            ui.horizontal_top(|ui| {
                let (marker_rect, _) = ui.allocate_exact_size(Vec2::new(marker_width, line_height), Sense::hover());
                let palette = self.palette;
                if let Some(checked) = item.task {
                    let box_rect = Rect::from_center_size(marker_rect.center(), Vec2::splat(task_size));
                    let radius = task_size * 0.26;
                    if checked {
                        ui.painter().rect_filled(box_rect, radius, palette.ink);
                        self.icons.paint_styled(
                            ui.ctx(),
                            ui.painter(),
                            "penCheck",
                            box_rect,
                            palette.bg,
                            barehand_ui::icons::GlyphStyle {
                                weight: Some(0.5),
                                fill: true,
                            },
                        );
                    } else {
                        ui.painter()
                            .rect_stroke(box_rect, radius, Stroke::new(1.5, palette.muted), StrokeKind::Inside);
                    }
                } else if ordered {
                    let label = format!("{}.", start + index as u64);
                    let (family, _) = reading_font(self.font, ReadingFace::Regular);
                    let galley = ui
                        .painter()
                        .layout_no_wrap(label, FontId::new(self.size, family), self.text_color());
                    // Ordered markers are generated from the list position, not reply text.
                    let chrome = super::selectable::chrome_cursor(ui);
                    ui.painter().galley(
                        Pos2::new(
                            marker_rect.right() - 4.0 - galley.size().x,
                            marker_rect.top() + (line_height - galley.size().y) * 0.5,
                        ),
                        galley,
                        Color32::PLACEHOLDER,
                    );
                    super::selectable::mark_chrome(ui, chrome);
                } else {
                    ui.painter().circle_filled(
                        Pos2::new(marker_rect.left() + 9.0, marker_rect.top() + line_height * 0.5),
                        2.4,
                        self.text_color(),
                    );
                }
                let available = (width - marker_width - ui.spacing().item_spacing.x).max(1.0);
                ui.vertical(|ui| {
                    ui.set_width(available);
                    self.blocks(ui, &item.blocks, available, &mut inner_first);
                });
            });
        }
    }

    fn quote(&mut self, ui: &mut Ui, inner: &[Block], width: f32) {
        let start_x = ui.cursor().min.x;
        let previous_color = self.text_override;
        self.text_override = Some(self.palette.muted);
        let response = ui.horizontal_top(|ui| {
            ui.add_space(14.0);
            let available = (width - 14.0).max(1.0);
            ui.vertical(|ui| {
                ui.set_width(available);
                let mut inner_first = true;
                self.blocks(ui, inner, available, &mut inner_first);
            });
        });
        self.text_override = previous_color;
        let rect = response.response.rect;
        ui.painter().rect_filled(
            Rect::from_min_size(Pos2::new(start_x, rect.top()), Vec2::new(2.0, rect.height())),
            0.0,
            self.palette.hair,
        );
    }

    // Headings and cells retain their text style on both sides of an image.
    fn rich_cell(&mut self, ui: &mut Ui, spans: &[Span], width: f32, style: ParagraphStyle) {
        let mut start = 0;
        for (i, span) in spans.iter().enumerate() {
            if let Some(image) = &span.image {
                self.paragraph(ui, &spans[start..i], width, style);
                self.image(ui, &image.alt, &image.src, span.link_url.as_deref(), width);
                start = i + 1;
            }
        }
        self.paragraph(ui, &spans[start..], width, style);
    }

    fn table(&mut self, ui: &mut Ui, header: &[Vec<Span>], rows: &[Vec<Vec<Span>>], width: f32) {
        const PAD_X: f32 = 8.0;
        const PAD_Y: f32 = 6.0;

        enum Cell<'a> {
            Text(LaidOutText<'a>),
            Media(&'a [Span]),
        }
        struct Row<'a> {
            style: ParagraphStyle,
            cells: Vec<Option<Cell<'a>>>,
        }

        let columns = header.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
        if columns == 0 {
            return;
        }
        let header_style = ParagraphStyle {
            face: ReadingFace::Heading,
            ..ParagraphStyle::body(12.5, self.palette.muted)
        };
        let body_style = ParagraphStyle::body(13.5, self.text_color());
        let mut widths = vec![32.0_f32; columns];
        let mut table = Vec::with_capacity(rows.len() + 1);
        for (row, style) in
            std::iter::once((header, header_style)).chain(rows.iter().map(|row| (row.as_slice(), body_style)))
        {
            let cells = row
                .iter()
                .zip(&mut widths)
                .map(|(spans, width)| {
                    if spans.is_empty() {
                        return None;
                    }
                    if spans.iter().any(|span| span.image.is_some()) {
                        *width = width.max(REPLY_IMAGE_HEIGHT + 2.0 * PAD_X);
                        return Some(Cell::Media(spans));
                    }
                    let text = self.layout_text(ui, spans, f32::INFINITY, style);
                    *width = width.max(text.layout.galley.size().x + 2.0 * PAD_X);
                    Some(Cell::Text(text))
                })
                .collect();
            table.push(Row { style, cells });
        }
        let total: f32 = widths.iter().sum();
        if total > width {
            let scale = width / total;
            for width_value in &mut widths {
                *width_value *= scale;
            }
        }
        let total_width: f32 = widths.iter().sum();

        // Use the measured galley directly wherever it still fits. Only a narrowed
        // column can require reflow, and the formula images survive that reflow.
        let origin = ui.cursor().min;
        let mut y = origin.y;
        for row in table {
            let mut x = origin.x;
            let mut height = 0.0_f32;
            for (cell, &column_width) in row.cells.into_iter().zip(&widths) {
                if let Some(cell) = cell {
                    let pad = PAD_X.min(((column_width - 1.0) * 0.5).max(0.0));
                    let available = (column_width - 2.0 * pad).max(1.0);
                    let pos = Pos2::new(x + pad, y + PAD_Y);
                    // Keep indivisible glyphs and their hits inside the column. Measure and
                    // paint each cell once: an async image can change the next row's top.
                    let mut column = Rect::from_min_max(Pos2::new(x, y), Pos2::new(x + column_width, f32::INFINITY));
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(Rect::from_min_max(pos, Pos2::new(pos.x + available, column.bottom()))),
                    );
                    match cell {
                        Cell::Text(mut text) => {
                            if text.layout.galley.size().x > available {
                                let job = self.inline_job(text.spans, text.math.as_ref(), row.style, available);
                                text.layout = layout_inline(ui, job);
                            }
                            let h = text.layout.galley.size().y;
                            column.max.y = y + h + 2.0 * PAD_Y;
                            child.set_clip_rect(ui.clip_rect().intersect(column));
                            self.paint_text(&mut child, column, pos, &text);
                            height = height.max(h);
                        }
                        Cell::Media(spans) => {
                            child.set_clip_rect(ui.clip_rect().intersect(column));
                            self.rich_cell(&mut child, spans, available, row.style);
                            height = height.max(child.min_rect().height());
                        }
                    }
                }
                x += column_width;
            }
            y += height + 2.0 * PAD_Y;
            ui.painter().rect_filled(
                Rect::from_min_size(Pos2::new(origin.x, y - 1.0), Vec2::new(total_width, 1.0)),
                0.0,
                self.palette.hair,
            );
        }
        ui.allocate_space(Vec2::new(total_width, y - origin.y));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{click_at, temp_dir as temp_root};

    fn test_renderer<'a>(tag: &str, icons: &'a mut IconCache) -> Renderer<'a> {
        Renderer::new(Palette::light(), FontChoice::System, 14.0, Id::unique(tag), icons)
    }

    #[test]
    fn summary_and_reasoning_share_typography_without_block_markdown() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let ctx = ui.ctx();
            let color = Color32::LIGHT_GRAY;
            let raw = "**Checking** A\r\n\r\n **确认** B\n\n\nC";
            let summary = reasoning_galley(ctx, raw, true, 550.0, color);
            let plain = reasoning_galley(ctx, "Checking A\n\n确认 B\n\nC", false, 550.0, color);
            assert_eq!(summary.text(), plain.text());
            assert_eq!(summary.rows.len(), 5);
            assert_eq!(summary.rows[1].size.y, 6.0);
            assert_eq!(summary.rows[3].size.y, 6.0);
            assert!(summary.size().y < plain.size().y);
            let body = &plain.job.sections[0].format;
            let bold: Vec<_> = summary
                .job
                .sections
                .iter()
                .filter_map(|s| {
                    assert_eq!(s.format.color, body.color);
                    assert_eq!(s.format.font_id.size, body.font_id.size);
                    if &summary.text()[s.byte_range.start.0..s.byte_range.end.0] == "\n\n" {
                        assert_eq!(s.format.line_height, Some(6.0));
                        return None;
                    }
                    assert_eq!(s.format.line_height, body.line_height);
                    (s.format.font_id.family != body.font_id.family)
                        .then(|| &summary.text()[s.byte_range.start.0..s.byte_range.end.0])
                })
                .collect();
            assert_eq!(bold, ["Checking", "确认"]);
            assert!(Arc::ptr_eq(&summary, &reasoning_galley(ctx, raw, true, 550.0, color)));
            assert_eq!(SummaryText::parse("\nA\nB\n  \n\nC\n").text, "A\nB\n\nC");
            assert_eq!(reasoning_galley(ctx, raw, false, 550.0, color).text(), raw);
            assert!(reasoning_galley(ctx, raw, true, 39.0, color).rows.len() > 5);
        });
        output.textures_delta.clear();
        let raw = r"# A `**code**` and **unfinished";
        assert_eq!(SummaryText::parse(raw).text, raw);
    }

    #[test]
    fn plain_shortcut_is_identical_to_the_markdown_parser_and_search_projection() {
        for text in [
            "中文内容。",
            "simple prose",
            "123",
            "café 42",
            "2，3！",
            "Русский текст",
            "hello?",
            "wow!",
        ] {
            assert!(plain_paragraph(text));
            assert!(matches!(&parse(text)[..], [Block::Paragraph(spans)] if spans == &[Span::plain(text)]));
            let mut count = 0;
            visit_searchable(text, |value| {
                assert_eq!(value, text);
                count += 1;
            });
            assert_eq!(count, 1);
        }
        for text in [
            "",
            "1. list",
            "1) list",
            " a",
            "a ",
            "a  b",
            "1\t2",
            "a\nb",
            "&amp;",
            "**b**",
            "[x](a)",
            "$a$",
            "a\u{2003}b",
        ] {
            assert!(!plain_paragraph(text), "{text:?}");
        }
    }

    #[test]
    fn parse_cache_enforces_bytes_and_does_not_retain_oversized_reply() {
        let mut cache = ParseCache::default();
        let text = 8.to_string().repeat(256 * 1024);
        for index in 0..30 {
            cache.get(Id::unique(index), &text);
            assert!(cache.bytes <= PARSE_CACHE_BYTES);
        }
        assert!(cache.entries.len() < 30);
        let before = cache.bytes;
        let huge = 9.to_string().repeat(PARSE_CACHE_BYTES);
        let tree = cache.get(Id::unique(100), &huge);
        assert!(!tree.is_empty());
        assert!(!cache.entries.contains_key(&Id::unique(100)));
        assert_eq!(cache.bytes, before);
    }

    #[test]
    fn parse_cache_stays_bounded_across_twenty_thousand_replies() {
        let mut cache = ParseCache::default();
        for index in 0..20_001 {
            cache.get(Id::unique(index), &index.to_string());
            assert!(cache.entries.len() <= PARSE_CACHE_ENTRIES);
            assert!(cache.bytes <= PARSE_CACHE_BYTES);
        }
        let hot = Id::unique(20_000);
        cache.get(hot, &20_000.to_string());
        cache.get(Id::unique(30_000), &30_000.to_string());
        assert!(cache.entries.contains_key(&hot));
        assert!(!cache.entries.contains_key(&Id::unique(0)));
        assert_eq!(
            cache.bytes,
            cache.entries.values().map(|entry| entry.bytes).sum::<usize>()
        );
    }

    #[test]
    fn parse_cache_reuses_trees_and_replaces_streaming_or_rewound_text() {
        let mut cache = ParseCache::default();
        let id = Id::unique(1);
        let first = cache.get(id, &1.to_string());
        let again = cache.get(id, &1.to_string());
        assert!(Arc::ptr_eq(&first, &again));
        let changed = cache.get(id, &2.to_string());
        assert!(!Arc::ptr_eq(&first, &changed));
        for delta in 0..20_001 {
            cache.get(id, &delta.to_string());
        }
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.bytes < 1024);
    }

    #[test]
    fn only_blocks_with_local_media_need_remeasurement() {
        let ctx = Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let text =
            "```txt\n![literal](x.png)\n```\n\n> ![nested](x.png)\n\n# ![remote](https://example.org/x)\n\nafter";
        ctx.run_ui(egui::RawInput::default(), |ui| {
            test_renderer("mixed-measure", &mut icons).reply(ui, text, 400.0, None, None);
        })
        .drop_without_applying_deltas();
        PARSED_MARKDOWN.with(|cache| {
            let cache = cache.borrow();
            let metrics = cache.entries[&Id::unique("mixed-measure")].metrics.as_ref().unwrap();
            let [literal, nested, remote, after] = &metrics.measured[..] else {
                panic!("expected four blocks")
            };
            assert_eq!(literal.code_blocks, 1);
            assert_eq!(nested.advance, 0.0);
            assert!(literal.advance > 0.0 && remote.advance > 0.0 && after.advance > 0.0);
        });
    }

    #[test]
    fn production_render_reuses_code_tokens_between_frames() {
        fn reset_thread_cache() {
            TOKEN_CACHE.with(|cache| *cache.borrow_mut() = TokenCache::default());
        }
        fn thread_misses() -> u64 {
            TOKEN_CACHE.with(|cache| cache.borrow().misses)
        }

        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let code = (0..40)
            .map(|index| format!("fn line_{index}(value: usize) -> usize {{ value + {index} }}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("```rust\n{code}\n```");
        reset_thread_cache();
        // Two ordinary frames: the second pass has the same reply and must reuse the tokens the
        // first one lexed. A fresh per-call cache would lex this block again on every frame.
        for frame in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let _ = Renderer::new(
                    Palette::light(),
                    FontChoice::System,
                    14.0,
                    Id::unique("token-cache-frame"),
                    &mut icons,
                )
                .reply(ui, &text, 600.0, None, None);
            });
            output.textures_delta.clear();
            assert_eq!(
                thread_misses(),
                1,
                "frame {frame} an unchanged code block is lexed only once"
            );
        }
    }

    #[test]
    fn streaming_fences_retokenize_the_unfinished_line_across_utf8_and_comments() {
        let mut cache = TokenCache::default();
        let mut code = String::new();
        for extra in [
            "let 变量=1;\n/* 中文",
            " still",
            " open\nnext",
            " */ fn f() {}",
            "\n",
            "\n🦀",
        ] {
            code.push_str(extra);
            let incremental = cache.get("rust", &code, Id::NULL);
            let cold = TokenCache::default().get("rust", &code, Id::NULL);
            assert_eq!(incremental.tokens, cold.tokens);
            assert_eq!(incremental.lines, cold.lines);
        }
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    fn twenty_thousand_line_fence_only_submits_the_visible_band() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let code: String = (0..20_001).map(|i| format!("+row {i} 中文\n")).collect();
        let text = format!("```diff\n{code}```");
        let mut height = None;
        for offset in [0.0, 199_820.0, 387_456.0, 200_000.0, 190.0, 0.0] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    ..Default::default()
                },
                |ui| {
                    let mut column = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_size(
                        Pos2::new(0.0, -offset),
                        Vec2::new(600.0, f32::INFINITY),
                    )));
                    let _ = Renderer::new(
                        Palette::light(),
                        FontChoice::System,
                        14.0,
                        Id::unique("long-fence"),
                        &mut icons,
                    )
                    .reply(&mut column, &text, 600.0, None, None);
                    let measured = column.min_rect().height();
                    assert!(measured >= 400_000.0);
                    assert_eq!(measured, *height.get_or_insert(measured));
                },
            );
            let painted: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text().starts_with("+row ") => Some(t.galley.text()),
                    _ => None,
                })
                .collect();
            assert!((10..=46).contains(&painted.len()), "{} at {offset}", painted.len());
            if offset == 200_000.0 {
                assert!(painted.contains(&"+row 10000 中文"));
            }
            output.textures_delta.clear();
        }
        TOKEN_CACHE.with(|cache| assert!(cache.borrow().bytes <= TOKEN_CACHE_BYTES));
    }

    #[test]
    fn code_token_cache_separates_fence_languages_for_the_same_source() {
        let mut cache = TokenCache::default();
        let code = "fn main() { let value = 1; }";
        let rust = cache.get("rust", code, Id::NULL);
        assert!(rust.highlighted);
        let plain = cache.get("not-a-language", code, Id::NULL);
        assert!(!plain.highlighted, "the plain fence must not reuse the Rust tokens");
        assert_eq!(cache.misses, 2);
        let again = cache.get("not-a-language", code, Id::NULL);
        assert!(Rc::ptr_eq(&again, &plain));
        assert_eq!(cache.misses, 2);
    }

    #[test]
    #[ignore = "manual code block rendering benchmark; run with --ignored --nocapture"]
    fn perf10_code_block_render_microbenchmark() {
        use std::fmt::Write;
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        for lines in [40usize, 400] {
            let mut text = String::from("```rust\n");
            for index in 0..lines {
                writeln!(
                    text,
                    "fn line_{index}(value: usize) -> usize {{ let total = value + {index}; total }}"
                )
                .unwrap();
            }
            text.push_str("```");
            let mut frame = || {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    Renderer::new(
                        Palette::light(),
                        FontChoice::System,
                        14.0,
                        Id::unique(("code-bench", lines)),
                        &mut icons,
                    )
                    .reply(ui, &text, 640.0, None, None);
                });
                output.textures_delta.clear();
                assert!(
                    output
                        .shapes
                        .iter()
                        .any(|shape| matches!(shape.shape, egui::Shape::Text(_)))
                );
            };
            for _ in 0..3 {
                frame();
            }
            let start = std::time::Instant::now();
            for _ in 0..50 {
                frame();
            }
            let per_frame = start.elapsed().as_secs_f64() * 1000.0 / 50.0;
            eprintln!("{lines}-line code block render: {per_frame:.3} ms/frame over 50 measured frames");
        }
    }

    #[test]
    fn task_items_are_recognised_and_carry_no_fake_bullet_text() {
        let blocks = parse("- [x] done\n- [ ] todo\n");
        let Block::List { items, .. } = &blocks[0] else {
            panic!("expected a list");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].task, Some(true));
        assert_eq!(items[1].task, Some(false));
        let Block::Paragraph(spans) = &items[0].blocks[0] else {
            panic!("expected a paragraph");
        };
        assert!(!spans.iter().any(|span| span.text.contains('☑')));
    }

    #[test]
    fn fenced_code_keeps_its_language_and_drops_only_the_final_newline() {
        let blocks = parse("```rust\nlet x = 1;\nlet y = 2;\n```\n");
        let Block::Code { lang, code } = &blocks[0] else {
            panic!("expected code");
        };
        assert_eq!(lang, "rust");
        assert_eq!(code, "let x = 1;\nlet y = 2;");
    }

    #[test]
    fn plain_and_highlighted_blocks_count_their_lines_alike() {
        // A block without a language (or one too long to tokenise) has no tokens per line, but
        // it still has lines: the gutter counts them and the painter paints each source line.
        let long = "x".repeat(70_000);
        for (lang, code) in [
            ("", "first élève café\nsecond plain line"),
            ("rust", "let 日本 = \"語\";\nfn main() {}"),
            ("rust", long.as_str()),
        ] {
            let mut cache = TokenCache::default();
            let tokens = cache.get(lang, code, Id::NULL);
            assert_eq!(tokens.lines.len() - 1, code.split('\n').count(), "{lang:?}");
            assert_eq!(tokens.highlighted, !lang.is_empty() && code.len() <= 60_000, "{lang:?}");
            for index in 0..tokens.lines.len() - 1 {
                if tokens.highlighted {
                    let line = code.split('\n').nth(index).unwrap_or("");
                    let rebuilt: String = tokens
                        .line(index)
                        .iter()
                        .scan(line, |rest, &(len, _)| {
                            let (token, tail) = rest.split_at(len as usize);
                            *rest = tail;
                            Some(token)
                        })
                        .collect();
                    assert_eq!(rebuilt, line, "{lang:?} line {index}");
                }
            }
        }
    }

    #[test]
    fn code_copy_pins_to_the_viewport_and_copies_even_the_offscreen_lines() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let code = "first\n".to_owned() + &"body\n".repeat(100) + "last";
        let id = Id::unique((Id::unique("pinned"), "md-code-copy", 0u32));
        let mut frame = |top: f32, events| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.set_clip_rect(ui.clip_rect().with_min_y(top).with_max_y(top + 200.0));
                test_renderer("pinned", &mut icons).code(ui, "rust", &code, 400.0);
            });
            output.textures_delta.clear();
            (ctx.read_response(id).unwrap().rect, output)
        };
        let (button, _) = frame(400.0, vec![]);
        let (moved, output) = frame(800.0, vec![]);
        assert_eq!(moved.top() - button.top(), 400.0);
        for shape in &output.shapes {
            if let egui::Shape::Text(text) = &shape.shape
                && text.galley.job.text == "body"
            {
                assert!(shape.clip_rect.top() >= moved.bottom());
            }
        }
        let (_, clicked) = frame(800.0, click_at(moved.center()));
        assert!(
            clicked
                .platform_output
                .commands
                .iter()
                .any(|cmd| matches!(cmd, egui::OutputCommand::CopyText(text) if text == &code))
        );
        let (leaving, _) = frame(2080.0, vec![]);
        assert!(leaving.top() < 2080.0, "the toolbar must leave with its block");
    }

    #[test]
    fn code_drag_starts_in_whitespace_and_skips_chrome() {
        for (from, to, expected) in [
            ((350.0, 47.0), (6.0, 47.0), "first"),
            ((350.0, 67.0), (350.0, 87.0), "last"),
            ((8.0, 47.0), (350.0, 87.0), "first\n\nlast"),
        ] {
            let ctx = egui::Context::default();
            barehand_ui::install(&ctx, false);
            fonts::install(&ctx);
            let mut icons = IconCache::default();
            let mut frame = |events| {
                ctx.run_ui(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        test_renderer("code-drag", &mut icons).code(ui, "rs", "first\n\nlast", 360.0);
                    },
                )
                .drop_without_applying_deltas();
            };
            frame(vec![]);
            frame(click_at(Pos2::from(from))[..2].to_vec());
            frame(vec![egui::Event::PointerMoved(Pos2::from(to))]);
            frame(click_at(Pos2::from(to))[2..].to_vec());
            let selection = ctx.plugin::<egui::text_selection::LabelSelectionState>();
            assert_eq!(selection.lock().selected_text().as_deref(), Some(expected));
        }
    }

    #[test]
    fn narrow_code_blocks_clip_glyph_paint_to_the_block() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let mut renderer = test_renderer("code-clip", &mut icons);
        // A plain line, painted straight from the block source. A narrow block leaves this
        // unbreakable word wider than the code column, so its glyphs must be clipped away.
        // The galley is found by its text, not by widget identity: a widget egui has never seen
        // is culled.
        let code = "functionWithAVeryLongNameThatIsWiderThanTheCodeColumn(x)";
        let blocks = [Block::Code {
            lang: String::new(),
            code: code.to_owned(),
        }];
        for width in [120.0, 300.0] {
            for _ in 0..2 {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    renderer.blocks(ui, &blocks, width, &mut true);
                });
                for shape in &output.shapes {
                    if let egui::Shape::Text(text) = &shape.shape
                        && text.galley.job.text == code
                    {
                        assert!(
                            shape.clip_rect.width() <= width + 0.01,
                            "width {width}: code glyphs paint past the block: {:?}",
                            shape.clip_rect
                        );
                    }
                }
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn tables_keep_data_rows_with_or_without_outer_pipes() {
        let blocks = parse("| a | b |\n| - | - |\n| 1 | 2 |\n3 | 4\n");
        let Block::Table { header, rows } = &blocks[0] else {
            panic!("expected a table");
        };
        assert_eq!(header.len(), 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][1][0].text, "4");
    }

    #[test]
    fn text_after_inline_code_keeps_its_space() {
        let blocks = parse("It is 264 `px` and wide.\n");
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        let text: String = spans.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(text, "It is 264 px and wide.");
    }

    #[test]
    fn links_keep_their_destination_across_styles() {
        let blocks = parse("[docs](https://example.com) and [**more**](http://example.org)");
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert!(
            spans
                .iter()
                .any(|span| { span.text.contains("docs") && span.link_url.as_deref() == Some("https://example.com") })
        );
        assert!(spans.iter().any(|span| {
            span.text.contains("more") && span.strong && span.link_url.as_deref() == Some("http://example.org")
        }));
        let link = parse("[docs](https://example.com)");
        let Block::Paragraph(spans) = &link[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(link_at_char(spans, None, 0), Some("https://example.com"));
        assert_eq!(link_at_char(spans, None, 3), Some("https://example.com"));
        assert_eq!(link_at_char(spans, None, 4), None);
    }

    #[test]
    fn formatted_image_labels_keep_the_outer_destination_and_literal_code() {
        for dest in ["https://docs.example/_v1_/guide", "_v1_/guide.md"] {
            let blocks = parse(&format!(
                "[![Logo](icons/_dark_.png) **Build** *test* ~~old~~ `**code**`]({dest})"
            ));
            let [Block::Image { src, link_url, .. }, Block::Paragraph(spans)] = &blocks[..] else {
                panic!("expected a linked thumbnail and formatted label");
            };
            assert_eq!(src, "icons/_dark_.png");
            assert_eq!(link_url.as_deref(), Some(dest));
            assert!(spans.iter().all(|span| span.link_url.as_deref() == Some(dest)));
            assert!(spans.iter().any(|s| s.strong && s.text == "Build"));
            assert!(spans.iter().any(|s| s.emphasis && s.text == "test"));
            assert!(spans.iter().any(|s| s.strike && s.text == "old"));
            assert!(spans.iter().any(|s| s.code && s.text == "**code**"));
            let heading = parse(&format!("# [![Logo](logo.png)]({dest})"));
            assert!(matches!(&heading[0], Block::Heading { spans, .. }
                if spans[0].image.as_ref().is_some_and(|img| img.alt == "Logo") && spans[0].link_url.as_deref() == Some(dest)));
        }
    }

    #[test]
    fn web_links_are_http_or_https_only() {
        assert_eq!(web_link("https://example.com"), Some("https://example.com"));
        assert_eq!(web_link("HTTP://example.com"), Some("HTTP://example.com"));
        assert_eq!(web_link("javascript:alert(1)"), None);
        assert_eq!(web_link("README.md"), None);
        assert_eq!(web_link("mailto:someone@example.com"), None);
        assert_eq!(web_link("https://example.com/a b"), None);
        assert_eq!(web_link("https://example.com/\u{1b}"), None);
        assert_eq!(web_link(&format!("https://example.com/{}", "x".repeat(2048))), None);
        assert_eq!(web_link("https:///missing-host"), None);
        assert_eq!(web_link("https://example.com/\0hidden"), None);
        assert_eq!(web_link("HtTpS://例子.测试/文件"), Some("HtTpS://例子.测试/文件"));
    }

    #[test]
    fn local_links_resolve_files_against_the_conversation_folder() {
        let local_link_path = |url: &str, base: &Path| local_link_target(url, base).map(|(path, _)| path);
        let root = temp_root("local");
        let docs = root.join("docs");
        std::fs::create_dir_all(&docs).expect("docs folder");
        let (path, explicit) = local_link_target("docs/", &root).unwrap();
        assert_eq!(path, docs);
        assert!(!explicit);
        let page = docs.join("My File.md");
        std::fs::write(&page, "# page").expect("page");
        let absolute = page.to_string_lossy().into_owned();

        assert_eq!(local_link_path("docs/My%20File.md", &root), Some(page.clone()));
        assert_eq!(local_link_path("docs/My%20File.md#heading", &root), Some(page.clone()));
        assert_eq!(local_link_path("docs/My%20File.md?plain=1", &root), Some(page.clone()));
        assert_eq!(local_link_path("file:docs/My%20File.md", &root), Some(page.clone()));
        assert_eq!(local_link_path(&absolute, &root), Some(page));
        assert_eq!(
            local_link_path("docs/missing.md", &root),
            Some(root.join("docs").join("missing.md"))
        );
        assert_eq!(local_link_path("javascript:alert(1)", &root), None);
        assert_eq!(local_link_path("https://example.com", &root), None);
        assert_eq!(local_link_path("#heading", &root), None);
        assert_eq!(local_link_path("docs/file%00.txt", &root), None);
        assert_eq!(local_link_path("file:docs/%0D%0Atest", &root), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_absolute_link_destinations_count_as_explicit_locations() {
        let base = Path::new(r"C:\work\session");
        assert_eq!(
            local_link_target(r"C:\other\notes.md", base),
            Some((PathBuf::from(r"C:\other\notes.md"), true))
        );
        assert_eq!(
            local_link_target("file:///C:/other/notes.md", base),
            Some((PathBuf::from(r"C:\other\notes.md"), true))
        );
        // Relative links — even ones climbing out — are resolved against `base` and not explicit.
        assert_eq!(
            local_link_target(r"..\..\other\notes.md", base),
            Some((PathBuf::from(r"C:\work\session\..\..\other\notes.md"), false))
        );
        assert_eq!(
            local_link_target("file:notes.md", base),
            Some((base.join("notes.md"), false))
        );
    }

    #[test]
    fn local_link_syntax_rejects_other_schemes() {
        assert!(is_local_link_syntax("README.md"));
        assert!(is_local_link_syntax("C:/work/README.md"));
        assert!(is_local_link_syntax("file:///C:/work/README.md"));
        assert!(!is_local_link_syntax("javascript:alert(1)"));
        assert!(!is_local_link_syntax("mailto:someone@example.com"));
        assert!(!is_local_link_syntax("#section"));
        assert!(!is_local_link_syntax("//example.com/path"));
    }

    #[test]
    fn markdown_images_become_image_blocks() {
        let blocks = parse("Before\n\n![alt text](docs/pic.png)\n\nAfter");
        assert!(matches!(blocks[0], Block::Paragraph(_)));
        assert!(matches!(
            &blocks[1],
            Block::Image { alt, src, link_url: None } if alt == "alt text" && src == "docs/pic.png"
        ));
        assert!(matches!(blocks[2], Block::Paragraph(_)));
    }

    #[test]
    fn inline_images_split_their_paragraph() {
        let blocks = parse("Intro ![**alt**](pic.png) tail");
        assert!(matches!(
            &blocks[0],
            Block::Paragraph(spans) if spans.iter().any(|span| span.text.contains("Intro"))
        ));
        assert!(matches!(
            &blocks[1],
            Block::Image { alt, src, link_url: None } if alt == "alt" && src == "pic.png"
        ));
        assert!(matches!(
            &blocks[2],
            Block::Paragraph(spans) if spans.iter().any(|span| span.text.contains("tail"))
        ));
    }

    #[test]
    fn reply_images_do_not_upscale_and_fit_400_by_200() {
        assert_eq!(fit_image(Vec2::new(100.0, 50.0), 760.0), Vec2::new(100.0, 50.0));
        assert_eq!(fit_image(Vec2::new(800.0, 400.0), 760.0), Vec2::new(400.0, 200.0));
        assert_eq!(fit_image(Vec2::new(800.0, 800.0), 760.0), Vec2::new(200.0, 200.0));
        assert_eq!(fit_image(Vec2::new(800.0, 400.0), 320.0), Vec2::new(320.0, 160.0));
    }

    #[test]
    fn diff_lines_are_classified_for_added_removed_hunks_and_headers() {
        assert_eq!(DiffClass::of("+let x = 1;"), DiffClass::Added);
        assert_eq!(DiffClass::of("-let x = 1;"), DiffClass::Removed);
        assert_eq!(DiffClass::of("@@ -1,2 +1,2 @@"), DiffClass::Hunk);
        assert_eq!(DiffClass::of("+++ b/src/lib.rs"), DiffClass::Meta);
        assert_eq!(DiffClass::of("--- a/src/lib.rs"), DiffClass::Meta);
        assert_eq!(DiffClass::of("diff --git a/x b/x"), DiffClass::Meta);
        assert_eq!(DiffClass::of(" context line"), DiffClass::Context);
        assert_eq!(DiffClass::of(""), DiffClass::Context);
    }

    #[test]
    fn math_delimiters_become_math_spans_and_display_blocks() {
        let blocks = parse("Inline $x^2$ and $\\frac{1}{2}$ text.");
        assert_eq!(blocks.len(), 1);
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        let math: Vec<(&str, bool)> = spans
            .iter()
            .filter_map(|span| {
                let math = span.math.as_ref()?;
                Some((span.text.as_str(), math.display))
            })
            .collect();
        assert_eq!(math, vec![("x^2", false), ("\\frac{1}{2}", false)]);

        let blocks = parse("$$\ny^2\n$$");
        assert_eq!(blocks.len(), 1);
        assert!(matches!(&blocks[0], Block::Math { source } if source == "y^2"));

        let blocks = parse("before $$z^2$$ after");
        assert!(matches!(&blocks[0], Block::Paragraph(_)));
        assert!(matches!(&blocks[1], Block::Math { source } if source == "z^2"));
        assert!(matches!(&blocks[2], Block::Paragraph(_)));
    }

    #[test]
    fn tex_delimiters_convert_outside_code_and_currency_stays_text() {
        let blocks = parse("A \\( x^2 \\) and \\[ y-1 \\]\n`\\(z\\)`\n```\n\\[code\\]\n```");
        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, Block::Math { source } if source == "y-1"))
        );
        let mut code_text = String::new();
        for block in &blocks {
            match block {
                Block::Paragraph(spans) => {
                    for span in spans.iter().filter(|span| span.code) {
                        code_text.push_str(&span.text);
                    }
                }
                Block::Code { code, .. } => code_text.push_str(code),
                _ => {}
            }
        }
        assert!(code_text.contains("\\(z\\)"));
        assert!(code_text.contains("\\[code\\]"));

        let blocks = parse("Costs $5 and $10; `$x$`.");
        for block in &blocks {
            if let Block::Paragraph(spans) = block {
                assert!(spans.iter().all(|span| span.math.is_none()));
            }
        }

        let blocks = parse("```\n$x$\n```\n");
        assert!(matches!(
            &blocks[0],
            Block::Code { code, .. } if code == "$x$"
        ));
    }

    #[test]
    fn table_cells_keep_inline_math() {
        let blocks = parse("| Value | Comment |\n|---|---|\n| $x^2$ | \\(\\frac{1}{2}\\) |");
        let Block::Table { header, rows } = &blocks[0] else {
            panic!("expected a table");
        };
        assert!(header.iter().flatten().all(|span| span.math.is_none()));
        let cells = &rows[0];
        assert!(cells[0].iter().any(|span| span.text == "x^2" && span.math.is_some()));
        assert!(
            cells[1]
                .iter()
                .any(|span| { span.text == "\\frac{1}{2}" && span.math.as_ref().is_some_and(|math| !math.display) })
        );
    }

    #[test]
    fn links_after_inline_math_keep_their_character_offsets() {
        let ctx = egui::Context::default();
        let image = math::formula(&ctx, "x", false, 14.0, Color32::WHITE).expect("formula");
        let prepared = PreparedMath {
            formulas: vec![
                None,
                Some(InlineFormula {
                    image,
                    row_height: 20.0,
                }),
                None,
            ],
            marker_font: FontId::new(14.0, FontFamily::Proportional),
            nbsp_advance: 4.0,
        };
        let mut before = Span::plain("ab");
        before.link_url = Some("https://example.com/before".to_owned());
        let mut formula = Span::math("x", false);
        formula.link_url = Some("https://example.com/formula".to_owned());
        let mut after = Span::plain("cd");
        after.link_url = Some("https://example.com/after".to_owned());
        let spans = vec![before, formula, after];
        assert_eq!(
            link_at_char(&spans, Some(&prepared), 1),
            Some("https://example.com/before")
        );
        assert_eq!(link_at_char(&spans, Some(&prepared), 2), None);
        assert_eq!(link_at_char(&spans, Some(&prepared), 3), None);
        assert_eq!(
            link_at_char(&spans, Some(&prepared), 4),
            Some("https://example.com/after")
        );
    }

    #[test]
    fn bare_math_environments_become_display_blocks() {
        let blocks = parse("\\begin{equation}\nx=1\n\\end{equation}");
        assert_eq!(blocks.len(), 1);
        assert!(matches!(
            &blocks[0],
            Block::Math { source }
                if source.starts_with("\\begin{equation}")
                    && source.ends_with("\\end{equation}")
        ));

        let align = parse("\\begin{align*}\na&=b\\\\\nc&=d\n\\end{align*}");
        assert!(matches!(
            &align[0],
            Block::Math { source } if source.starts_with("\\begin{align*}")
        ));

        let inside_display = parse("$$\n\\begin{equation}\nx\n\\end{equation}\n$$");
        assert_eq!(inside_display.len(), 1);
        assert!(matches!(
            &inside_display[0],
            Block::Math { source } if source.starts_with("\\begin{equation}") && !source.contains("$$")
        ));

        let trailing = parse("\\begin{equation}x\\end{equation} tail");
        assert!(trailing.iter().all(|block| !matches!(block, Block::Math { .. })));

        let fenced = parse("```\n\\begin{equation}\nx\n\\end{equation}\n```\n");
        assert!(matches!(
            &fenced[0],
            Block::Code { code, .. } if code.contains("\\begin{equation}")
        ));

        let quoted = parse("> \\begin{equation}\n> x=1\n> \\end{equation}");
        let Block::Quote(inner) = &quoted[0] else {
            panic!("expected a quote");
        };
        assert!(matches!(&inner[0], Block::Math { .. }));
    }

    #[test]
    fn inline_paths_and_descenders_share_one_physical_baseline() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let renderer = test_renderer("baseline", &mut icons);
        for dpi in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
            ctx.set_pixels_per_point(dpi);
            ctx.run_ui(egui::RawInput::default(), |ui| {
                for text in [
                    "完整交付报告：`target/refine-20261220/delivery-report.md`",
                    "同目录下的 `artifacts.json`、`validation.json`、`screenshots.json`",
                    "Ag `iiii` **`gggg`** `____` `index_文件.txt` ~~`123`~~",
                    "`a`、`abc`、`abcg`、`abcgy`、`aa_bb.txt`",
                ] {
                    let blocks = parse(text);
                    let Block::Paragraph(spans) = &blocks[0] else {
                        panic!("paragraph expected")
                    };
                    let job = renderer.inline_job(spans, None, ParagraphStyle::body(14.0, Color32::WHITE), 1000.0);
                    let layout = layout_inline(ui, job);
                    let g = &layout.galley;
                    assert_eq!(g.rows.len(), 1);
                    let row = &g.rows[0];
                    let first = &layout.runs[0];
                    let baseline = (row.glyphs[first.glyphs.start].pos.y * dpi).round();
                    for run in &layout.runs {
                        assert_eq!(run.rect.center().y, first.rect.center().y);
                        for glyph in &row.glyphs[run.glyphs.clone()] {
                            assert!((glyph.pos.y * dpi - baseline).abs() < 0.01, "{dpi} {}", glyph.chr);
                            if glyph.uv_rect.is_nothing() {
                                continue;
                            }
                            // Bitmap tops must snap to the same physical baseline as glyph positions.
                            let vertex = row.visuals.mesh.vertices[glyph.first_vertex as usize];
                            let bearing = glyph.uv_rect.offset.y * dpi;
                            assert!(
                                (bearing - bearing.round()).abs() < 0.01,
                                "fractional bearing: {dpi} {} {bearing}",
                                glyph.chr
                            );
                            assert!(
                                (vertex.pos.y * dpi - bearing - baseline).abs() < 0.01,
                                "bitmap off baseline: {dpi} {}",
                                glyph.chr
                            );
                        }
                    }
                }
            })
            .drop_without_applying_deltas();
        }
    }

    #[test]
    fn punctuation_before_han_can_finish_a_line_but_openers_stay_with_the_text() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let font = FontId::new(14.0, fonts::regular());
            for mark in [":", ",", ".", ")", "-", "，", "：", "(", "《"] {
                let prefix = format!("a long_word{mark}");
                let width = ui
                    .painter()
                    .layout_no_wrap(prefix.clone(), font.clone(), Color32::WHITE)
                    .size()
                    .x;
                let text = ui
                    .painter()
                    .layout(format!("{prefix}汉字"), font.clone(), Color32::WHITE, width + 0.5);
                let first: String = text.rows[0].glyphs.iter().map(|glyph| glyph.chr).collect();
                let expected = if matches!(mark, "(" | "《") { "a " } else { &prefix };
                assert_eq!(first, expected, "{mark}");
            }
        })
        .drop_without_applying_deltas();
    }

    fn mixed_job(width: f32, size: f32) -> LayoutJob {
        let mut job = LayoutJob::default();
        job.wrap.max_width = width;
        for (text, code) in [
            ("中文 Alpha ", false),
            ("get_value()", true),
            (" aligned 中文 text ", false),
            ("第二个代码", true),
            (" tail wrapping words", false),
        ] {
            job.append(
                text,
                2.0,
                TextFormat {
                    font_id: FontId::new(
                        size,
                        if code {
                            fonts::named(fonts::INLINE_MONO)
                        } else {
                            fonts::regular()
                        },
                    ),
                    color: Color32::WHITE,
                    line_height: Some(size * 1.68),
                    ..Default::default()
                },
            );
        }
        job
    }

    fn ready_reply_image(ctx: &Context, root: &Path) -> AttachmentImages {
        let path = root.join("fixture.png");
        image::RgbaImage::from_pixel(40, 20, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .unwrap();
        let mut images = AttachmentImages::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let thumbnail = thumbnail_path(root, 1, 0, "fixture.png");
        assert!(images.reply_texture(ctx, &thumbnail, &path, root, false).is_none());
        assert!(!images.has_pending(ctx));
        while images.reply_texture(ctx, &thumbnail, &path, root, true).is_none() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        images
    }

    #[test]
    fn streamed_image_links_route_one_click_to_the_current_destination_only() {
        let root = temp_root("image-link");
        let ctx = Context::default();
        fonts::install(&ctx);
        let mut images = ready_reply_image(&ctx, &root);
        let mut icons = IconCache::default();
        let web = LinkTarget::Web("https://docs.example/guide".into());
        let local = LinkTarget::Local {
            path: root.join("guide.md"),
            explicit: false,
        };
        for (text, preview, expected) in [
            ("![Figure](fixture.png)", true, None),
            (
                "[![Figure](fixture.png)](https://docs.example/guide)",
                false,
                Some(web.clone()),
            ),
            ("[![Figure](fixture.png)](guide.md)", false, Some(local.clone())),
            ("[![Figure](fixture.png)](javascript:bad)", false, None),
            ("[![CI](https://badge.example/img.svg)](guide.md)", false, Some(local)),
            (
                "[![](https://badge.example/img.svg)](https://docs.example/guide)",
                false,
                Some(web),
            ),
            ("![Figure](fixture.png)", true, None),
        ] {
            let pos = Pos2::new(4.0, 10.0);
            let mut opened = false;
            for events in [vec![], click_at(pos)] {
                ctx.run_ui(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        let media = ReplyImages {
                            session: &root,
                            number: 1,
                            user_stamp: 0,
                            cache: &mut images,
                        };
                        opened |= test_renderer("streamed-image", &mut icons)
                            .reply(ui, text, 400.0, Some(&root), Some(media))
                            .is_some();
                    },
                )
                .drop_without_applying_deltas();
            }
            assert_eq!(opened, preview, "{text}");
            assert_eq!(
                take_link_menu_request(&ctx).map(|request| request.target),
                expected,
                "{text}"
            );
            assert!(!images.has_pending(&ctx));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unicode_file_uri_paints_a_session_image_after_async_decode() {
        let root = temp_root("file-uri-image");
        let path = root.join("屏幕截图 2027-01-01 221114.png");
        image::RgbaImage::new(40, 20).save(&path).unwrap();
        let uri = format!(
            "file:///{}",
            path.to_str().unwrap().replace('\\', "/").replace(' ', "%20")
        );
        let text = format!(" ![屏幕截图 2027-01-01 221114]({uri}) ");
        let ctx = Context::default();
        fonts::install(&ctx);
        let mut images = AttachmentImages::default();
        let mut icons = IconCache::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let frame = ctx.run_ui(egui::RawInput::default(), |ui| {
                let media = ReplyImages {
                    session: &root,
                    number: 1,
                    user_stamp: 0,
                    cache: &mut images,
                };
                test_renderer("file-uri-image", &mut icons).reply(ui, &text, 420.0, Some(&root), Some(media));
            });
            let painted = frame
                .shapes
                .iter()
                .any(|s| matches!(&s.shape, egui::Shape::Mesh(m) if m.calc_bounds().size() == Vec2::new(40.0,20.0)));
            frame.drop_without_applying_deltas();
            if painted {
                break;
            }
            assert!(images.has_pending(&ctx) && std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(thumbnail_path(&root, 1, 0, &uri).is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn headings_and_mixed_table_cells_paint_real_images() {
        let root = temp_root("rich-image");
        let ctx = Context::default();
        fonts::install(&ctx);
        let mut images = ready_reply_image(&ctx, &root);
        let mut icons = IconCache::default();
        let mut frame = ctx.run_ui(egui::RawInput::default(), |ui| {
            let media = ReplyImages {
                session: &root,
                number: 1,
                user_stamp: 0,
                cache: &mut images,
            };
            test_renderer("rich-image", &mut icons).reply(
                ui,
                "# ![logo](fixture.png) Title\n\n| A | B |\n|---|---|\n| before ![logo](fixture.png) after | x |",
                420.0,
                Some(&root),
                Some(media),
            );
        });
        frame.textures_delta.clear();
        assert_eq!(frame.shapes.iter().filter(|shape| matches!(&shape.shape, egui::Shape::Mesh(mesh) if mesh.calc_bounds().size()==Vec2::new(40.0, 20.0))).count(),2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn local_image_hit_identity_survives_layout_movement() {
        let root = temp_root("image-id");
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut images = ready_reply_image(&ctx, &root);
        let mut icons = IconCache::default();
        let mut renderer = test_renderer("image-id", &mut icons);
        renderer.link_base = Some(&root);
        renderer.images = Some(ReplyImages {
            session: &root,
            number: 1,
            user_stamp: 0,
            cache: &mut images,
        });
        let mut first_id = None;
        for top in [30.0, 90.0, 60.0] {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let mut child = ui.new_child(
                    egui::UiBuilder::new().max_rect(Rect::from_min_size(Pos2::new(20.0, top), Vec2::new(120.0, 100.0))),
                );
                let id = child.next_auto_id().with("md-image");
                renderer.image(&mut child, "fixture", "fixture.png", None, 120.0);
                let response = ctx
                    .read_response(id)
                    .expect("image occurrence uses its allocation identity");
                assert_eq!(
                    response.rect,
                    Rect::from_min_size(Pos2::new(20.0, top), Vec2::new(40.0, 20.0))
                );
                if let Some(first) = first_id {
                    assert_eq!(id, first);
                }
                first_id = Some(id);
            });
            output.textures_delta.clear();
        }
        ctx.memory_mut(|m| m.request_focus(first_id.unwrap()));
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        ctx.run_ui(
            egui::RawInput {
                events: vec![enter],
                ..Default::default()
            },
            |ui| {
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(Rect::from_min_size(Pos2::new(20.0, 60.0), Vec2::new(120.0, 100.0))),
                );
                renderer.image(&mut child, "fixture", "fixture.png", Some("guide.md"), 120.0);
            },
        )
        .drop_without_applying_deltas();
        let request = take_link_menu_request(&ctx).unwrap();
        assert_eq!(
            request.target,
            LinkTarget::Local {
                path: root.join("guide.md"),
                explicit: false
            }
        );
        assert_eq!(request.anchor, Pos2::new(40.0, 70.0));
        assert!(renderer.local_open.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn quote_blocks_stack_and_nested_insets_fit_the_reading_column() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let mut renderer = test_renderer("quote-flow", &mut icons);
        for width in [96.0, 180.0, 360.0] {
            for source in ["> first\n>\n> second", "> > nested", "- > nested", "> - nested"] {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    let left = ui.cursor().left();
                    renderer.blocks(ui, &parse(source), width, &mut true);
                    assert!(
                        ui.min_rect().right() <= left + width + 0.01,
                        "width {width}: {source}: {:?}",
                        ui.min_rect()
                    );
                });
                if source.contains("first") {
                    let texts: Vec<_> = output
                        .shapes
                        .iter()
                        .filter_map(|shape| {
                            if let egui::Shape::Text(text) = &shape.shape {
                                Some(text)
                            } else {
                                None
                            }
                        })
                        .collect();
                    let first = texts.iter().find(|text| text.galley.job.text == "first").unwrap();
                    let second = texts.iter().find(|text| text.galley.job.text == "second").unwrap();
                    assert_eq!(first.pos.x, second.pos.x, "quoted paragraphs must share an edge");
                    assert!(
                        second.pos.y >= first.pos.y + first.galley.size().y,
                        "quoted paragraphs must stack, not occupy adjacent columns"
                    );
                }
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn formula_paint_uses_span_identity_not_literal_placeholder_text() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let image = math::formula(&ctx, "x", false, 14.0, Color32::WHITE).unwrap();
        for width in [64.0, 120.0, 280.0] {
            let prepared = PreparedMath {
                formulas: vec![
                    None,
                    Some(InlineFormula {
                        image: image.clone(),
                        row_height: 24.0,
                    }),
                ],
                marker_font: FontId::proportional(14.0),
                nbsp_advance: 4.0,
            };
            // Literal markers in code survive normalization. Newlines and wrapping
            // exercise global rather than per-row character offsets.
            let spans = vec![
                Span {
                    code: true,
                    ..Span::plain("\u{2060}\u{00a0}\nfirst text ")
                },
                Span::math("x", false),
            ];
            let mut expected_x = 0.0;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let mut job = LayoutJob::default();
                job.wrap.max_width = width;
                job.append(&spans[0].text, 0.0, TextFormat::default());
                job.append("\u{2060}\u{00a0}", 0.0, TextFormat::default());
                let galley = ui.painter().layout_job(job);
                let offset = spans[0].text.chars().count();
                let mut character = egui::text::CCursor::new(offset);
                character.prefer_next_row = true;
                let cursor = galley.layout_from_cursor(character);
                let row = &galley.rows[cursor.row];
                expected_x = row.pos.x + row.glyphs[cursor.column.0].pos.x;
                paint_math_images(
                    ui.painter(),
                    Rect::from_min_size(Pos2::ZERO, galley.size()),
                    &galley,
                    &spans,
                    &prepared,
                );
            });
            let meshes: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Mesh(mesh) = &shape.shape {
                        Some(mesh)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(meshes.len(), 1);
            assert_eq!(meshes[0].texture_id, image.texture.id());
            assert!(
                (meshes[0].calc_bounds().left() - expected_x).abs() < 0.01,
                "width {width}: formula painted at a literal marker rather than its span"
            );
            output.textures_delta.clear();
        }
    }

    #[test]
    fn inline_layout_reuses_source_mesh_and_keeps_text_and_chip_axes() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        for dpi in [1.0, 1.25, 2.0] {
            ctx.set_pixels_per_point(dpi);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                for size in [11.0, 14.0, 19.0] {
                    for width in [120.0, 280.0, 720.0] {
                        let job = mixed_job(width, size);
                        let first_layout = layout_inline(ui, job.clone());
                        let first = first_layout.galley.clone();
                        let again = layout_inline(ui, job.clone()).galley.clone();
                        assert!(Arc::ptr_eq(&first, &again), "warm layout copied its mesh");
                        assert_eq!(first.job.text, job.text, "copy/selection text changed");
                        assert!(
                            first.mesh_bounds.right() <= width + 1.0,
                            "dpi {dpi} width {width} size {size}: {:?}, ink {:?}",
                            first.size(),
                            first.mesh_bounds
                        );
                        let source = ui.painter().layout_job((*first.job).clone());
                        let runs = &first_layout.runs;
                        assert!(!runs.is_empty());
                        for (row_index, row) in first.rows.iter().enumerate() {
                            assert!(Arc::ptr_eq(&source.rows[row_index].row, &row.row));
                            for run in runs.iter().filter(|run| run.row == row_index) {
                                let chip = inline_chip_rect(&first, run);
                                assert!(
                                    (chip.center().y - row.pos.y - row.size.y * 0.5 - inline_center_offset(size)).abs()
                                        < 0.01
                                );
                                let ink = glyph_ink_bounds(row, run.glyphs.clone()).translate(row.pos.to_vec2());
                                assert!(
                                    !ink.is_positive() || chip.contains_rect(ink),
                                    "{dpi} {width}: {chip:?} {ink:?}"
                                );
                                for glyph in &row.glyphs[run.glyphs.clone()] {
                                    let pixels = glyph.pos.y * dpi;
                                    assert!(
                                        (pixels - pixels.round()).abs() < 0.01,
                                        "dpi {dpi} width {width} size {size}: code glyph is not pixel-aligned: {pixels}"
                                    );
                                }
                            }
                        }
                        for pair in first.rows.windows(2) {
                            assert!(pair[0].pos.y + pair[0].size.y <= pair[1].pos.y + 0.01);
                        }
                        let changed = layout_inline(ui, mixed_job(width + 16.0, size)).galley.clone();
                        assert!(!Arc::ptr_eq(&first, &changed), "width change reused stale layout");
                    }
                }
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn inline_mesh_cache_is_bounded_and_bypasses_oversized_paragraphs() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut cache = InlineCache::default();
            for index in 0..300 {
                let mut job = mixed_job(280.0, 13.0);
                job.append(&index.to_string(), 0.0, TextFormat::default());
                cache.get(ui.painter().layout_job(job), 2.0);
                assert!(cache.entries.len() <= INLINE_CACHE_ENTRIES);
                assert!(cache.bytes <= INLINE_CACHE_BYTES);
            }
            let before = cache.entries.len();
            let source = ui
                .painter()
                .layout_no_wrap("long ".repeat(15_000), FontId::monospace(13.0), Color32::WHITE);
            assert!(galley_bytes(&source) * 2 > INLINE_CACHE_BYTES);
            cache.get(source, 2.0);
            assert_eq!(
                cache.entries.len(),
                before,
                "oversized entry evicted useful small entries"
            );
        });
        output.textures_delta.clear();
    }

    #[test]
    fn inline_code_chip_center_does_not_move_with_glyph_descenders() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        for dpi in [1.0, 1.25, 2.0] {
            ctx.set_pixels_per_point(dpi);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                for width in [160.0, 320.0] {
                    let mut centers = Vec::new();
                    for code in ["iiii", "gggg", "MMMM"] {
                        let mut job = LayoutJob::default();
                        job.wrap.max_width = width;
                        job.append(
                            "before ",
                            0.0,
                            TextFormat {
                                font_id: FontId::new(14.0, fonts::regular()),
                                color: Color32::WHITE,
                                line_height: Some(14.0 * 1.68),
                                ..Default::default()
                            },
                        );
                        job.append(
                            code,
                            2.0,
                            TextFormat {
                                font_id: FontId::new(14.0 * 0.88, fonts::named(fonts::INLINE_MONO)),
                                color: Color32::WHITE,
                                line_height: Some(14.0 * 1.68),
                                ..Default::default()
                            },
                        );
                        job.append(
                            " after",
                            2.0,
                            TextFormat {
                                font_id: FontId::new(14.0, fonts::regular()),
                                color: Color32::WHITE,
                                line_height: Some(14.0 * 1.68),
                                ..Default::default()
                            },
                        );
                        let layout = layout_inline(ui, job);
                        let run = &layout.runs[0];
                        centers.push(inline_chip_rect(&layout.galley, run).center().y);
                    }
                    assert!(
                        centers.iter().all(|center| (center - centers[0]).abs() < 0.01),
                        "dpi {dpi} width {width}: chip centers moved with glyph ink: {centers:?}"
                    );
                }
            });
            output.textures_delta.clear();
        }
    }
    #[test]
    fn inline_math_after_code_reserves_the_chip_padding() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let renderer = test_renderer("code-math-padding", &mut icons);
        for dpi in [1.0, 1.25, 2.0] {
            ctx.set_pixels_per_point(dpi);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                for size in [11.0, 14.0, 19.0] {
                    for width in [64.0, 120.0, 280.0] {
                        for source in ["`code`$x$", "before `code`$x$ after", "$x$`code`$y$", "`code`$x$`tail`"] {
                            let blocks = parse(source);
                            let Block::Paragraph(spans) = &blocks[0] else { panic!("paragraph"); };
                            let style = ParagraphStyle::body(size, Color32::BLACK);
                            let prepared = renderer.prepare_math(ui, spans, style);
                            assert!(prepared.as_ref().unwrap().formulas.iter().any(Option::is_some));
                            let job = renderer.inline_job(spans, prepared.as_ref(), style, width);
                            let original = job.text.clone();
                            let layout = layout_inline(ui, job);
                            let galley = &layout.galley;
                            assert_eq!(galley.job.text, original);
                            // The paint consumes exactly the runs the layout derived from this galley.
                            assert_eq!(layout.runs.len(), inline_code_runs(galley).len());
                            assert!(!layout.runs.is_empty());
                            let runs = &layout.runs;
                            for run in runs {
                                let row = &galley.rows[run.row];
                                let chip = inline_chip_rect(galley, run);
                                if let Some(marker) = row.glyphs.get(run.glyphs.end).filter(|glyph| glyph.chr == '\u{2060}') {
                                    assert!(row.pos.x + marker.pos.x >= chip.right(),
                                        "{source}: dpi {dpi} size {size} width {width}: formula starts at {} inside chip {chip:?}", row.pos.x + marker.pos.x);
                                }
                            }
                        }
                    }
                }
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn table_reuses_fitting_galleys_and_wraps_only_overflowing_cells() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let mut renderer = test_renderer("table-reflow", &mut icons);
        let long = "alpha beta gamma delta epsilon zeta eta theta";
        let blocks = parse(&format!("| Title |\n|---|\n| {long} |\n| `ok` |"));
        let Block::Table { header, rows } = &blocks[0] else {
            panic!("table");
        };
        for (width, wraps) in [(640.0, false), (112.0, true)] {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                renderer.table(ui, header, rows, width);
            });
            let galley = |label: &str| {
                output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text() == label => Some(&text.galley),
                        _ => None,
                    })
                    .expect("painted table cell")
            };
            // A retained natural-width layout still has its unbounded measurement job.
            assert!(galley("Title").job.wrap.max_width.is_infinite());
            assert!(galley("ok").job.wrap.max_width.is_infinite());
            assert_eq!(galley(long).rows.len() > 1, wraps);
            assert_eq!(galley(long).job.wrap.max_width.is_finite(), wraps);
            output.textures_delta.clear();
        }
    }

    #[test]
    fn narrow_table_cells_clip_paint_and_do_not_expand_the_reading_column() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let mut renderer = test_renderer("table-clip", &mut icons);
        let blocks = parse("| A | B | C | D |\n|---|---|---|---|\n| `MMMM` | `MMMM` | `MMMM` | `MMMM` |");
        let Block::Table { header, rows } = &blocks[0] else {
            panic!("table");
        };
        for width in [48.0, 96.0, 180.0, 360.0] {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let left = ui.cursor().left();
                renderer.table(ui, header, rows, width);
                assert!(
                    ui.min_rect().right() <= left + width + 0.01,
                    "width {width}: table grew to {:?}",
                    ui.min_rect()
                );
            });
            let mut code_cells = 0;
            for clipped in &output.shapes {
                if let egui::Shape::Text(text) = &clipped.shape
                    && text.galley.job.text == "MMMM"
                {
                    code_cells += 1;
                    assert!(
                        clipped.clip_rect.width() <= width / 4.0 + 0.01,
                        "width {width}: cell paint is not column-clipped: {:?}",
                        clipped.clip_rect
                    );
                }
            }
            assert_eq!(code_cells, 4);
            output.textures_delta.clear();
        }
    }

    #[test]
    fn inline_chips_wrap_inside_the_column_without_changing_text_or_hit_indices() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::default();
        let renderer = test_renderer("chip-geometry", &mut icons);
        let url = "https://example.invalid/";
        for dpi in [1.0, 1.25, 2.0] {
            ctx.set_pixels_per_point(dpi);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                for size in [11.0, 14.0, 19.0] {
                    for width in [64.0, 120.0, 280.0] {
                        for source in [
                            "[`get_value_with_a_long_name()`](https://example.invalid/) tail",
                            "prose [`alpha`](https://example.invalid/)after",
                            "`alpha` and `beta` then ordinary text",
                            "`   ` whitespace chip",
                            "before`alpha`after",
                            "a`long_identifier_without_spaces`z",
                            "**`bold`**`plain`tail",
                            "`a`[`b`](https://example.invalid/)end",
                        ] {
                            let blocks = parse(source);
                            let Block::Paragraph(spans) = &blocks[0] else {
                                panic!("expected paragraph");
                            };
                            let job = renderer.inline_job(spans, None, ParagraphStyle::body(size, Color32::BLACK), width);
                            let text = job.text.clone();
                            let layout = layout_inline(ui, job);
                            let galley = &layout.galley;
                            assert_eq!(galley.job.text, text);
                            assert_eq!(layout.runs.len(), inline_code_runs(galley).len());
                            for run in &layout.runs {
                                let chip = inline_chip_rect(galley, run);
                                assert!(chip.is_finite() && chip.is_positive(), "{source}: {chip:?}");
                                assert!(
                                    chip.left() >= -0.01 && chip.right() <= width + 1.0,
                                    "dpi {dpi} size {size} width {width}: {source}: {chip:?}"
                                );
                                assert!(chip.top() >= -0.01 && chip.bottom() <= galley.size().y + 0.01);
                                let row = &galley.rows[run.row];
                                let before = glyph_ink_bounds(row, 0..run.glyphs.start).translate(row.pos.to_vec2());
                                let after = glyph_ink_bounds(row, run.glyphs.end..row.glyphs.len()).translate(row.pos.to_vec2());
                                assert!(!before.is_positive() || before.right() <= chip.left() + 0.01,
                                    "chip overlaps preceding text: dpi {dpi} size {size} width {width}: {source}: {before:?} {chip:?}");
                                assert!(!after.is_positive() || after.left() >= chip.right() - 0.01,
                                    "chip overlaps following text: dpi {dpi} size {size} width {width}: {source}: {after:?} {chip:?}");
                                let follows_space = row
                                    .glyphs
                                    .get(run.glyphs.end)
                                    .is_some_and(|glyph| glyph.chr.is_whitespace());
                                if after.is_positive() && !follows_space {
                                    let gap = after.left() - chip.right();
                                    assert!(
                                        gap <= run.size * 0.5 + 0.01,
                                        "dpi {dpi} size {size} width {width}: {source}: chip-to-prose gap is too wide: {gap}"
                                    );
                                }
                            }
                            let mut index = 0;
                            for row in &galley.rows {
                                for glyph in &row.glyphs {
                                    if glyph.advance_width > 0.0 {
                                        let p = Vec2::new(
                                            row.pos.x + glyph.pos.x + glyph.advance_width * 0.25,
                                            row.pos.y + row.size.y * 0.5,
                                        );
                                        assert_eq!(super::super::selectable::char_at_pointer(galley, p), Some(index));
                                        let expected = link_at_char(spans, None, index);
                                        assert_eq!(
                                            Renderer::link_at_pointer(spans, None, galley, p),
                                            expected
                                        );
                                    }
                                    index += 1;
                                }
                                let blank = Vec2::new(width + 20.0, row.pos.y + row.size.y * 0.5);
                                assert_eq!(Renderer::link_at_pointer(spans, None, galley, blank), None);
                                index += usize::from(row.ends_with_newline);
                            }
                            if source.starts_with("prose") {
                                assert_eq!(galley.rows[0].pos.x, 0.0, "prose left edge moved");
                                assert!(spans.iter().any(|span| span.link_url.as_deref() == Some(url)));
                            }
                        }
                    }
                }
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn mixed_script_inline_chips_center_on_the_prose() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        ctx.set_pixels_per_point(1.0);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut job = mixed_job(760.0, 14.0);
            job.text.clear();
            job.sections.clear();
            job.append(
                "为纯文本全文，",
                0.0,
                TextFormat {
                    font_id: FontId::new(14.0, fonts::regular()),
                    color: Color32::WHITE,
                    line_height: Some(14.0 * 1.68),
                    ..Default::default()
                },
            );
            job.append(
                "extract2.txt",
                0.0,
                TextFormat {
                    font_id: FontId::new(14.0 * 0.88, fonts::named(fonts::INLINE_MONO)),
                    color: Color32::WHITE,
                    line_height: Some(14.0 * 1.68),
                    ..Default::default()
                },
            );
            job.append(
                " 是 extract.txt 为",
                0.0,
                TextFormat {
                    font_id: FontId::new(14.0, fonts::regular()),
                    color: Color32::WHITE,
                    line_height: Some(14.0 * 1.68),
                    ..Default::default()
                },
            );
            let layout = layout_inline(ui, job);
            for run in &layout.runs {
                let row = &layout.galley.rows[run.row];
                let chip = inline_chip_rect(&layout.galley, run);
                let prose_ink = glyph_ink_bounds(row, 0..run.glyphs.start)
                    .union(glyph_ink_bounds(row, run.glyphs.end..row.glyphs.len()));
                let code_ink = glyph_ink_bounds(row, run.glyphs.clone());
                assert!(
                    ((chip.center().y - row.pos.y) - prose_ink.center().y).abs() <= 1.0,
                    "mixed CJK chip centre {chip:?} does not match the prose centre {prose_ink:?}"
                );
                assert!(
                    (code_ink.center().y - prose_ink.center().y).abs() <= 1.0,
                    "mixed CJK code ink {code_ink:?} does not match the prose centre {prose_ink:?}"
                );
            }
        });
        output.textures_delta.clear();
        let mut output2 = ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut job = mixed_job(760.0, 14.0);
            job.text.clear();
            job.sections.clear();
            job.append(
                "before prose text with ",
                0.0,
                TextFormat {
                    font_id: FontId::new(14.0, fonts::regular()),
                    color: Color32::WHITE,
                    line_height: Some(14.0 * 1.68),
                    ..Default::default()
                },
            );
            job.append(
                "extract2.txt",
                0.0,
                TextFormat {
                    font_id: FontId::new(14.0 * 0.88, fonts::named(fonts::INLINE_MONO)),
                    color: Color32::WHITE,
                    line_height: Some(14.0 * 1.68),
                    ..Default::default()
                },
            );
            job.append(
                " after prose words",
                0.0,
                TextFormat {
                    font_id: FontId::new(14.0, fonts::regular()),
                    color: Color32::WHITE,
                    line_height: Some(14.0 * 1.68),
                    ..Default::default()
                },
            );
            let layout = layout_inline(ui, job);
            for run in &layout.runs {
                let row = &layout.galley.rows[run.row];
                let chip = inline_chip_rect(&layout.galley, run);
                let prose_ink = glyph_ink_bounds(row, 0..run.glyphs.start)
                    .union(glyph_ink_bounds(row, run.glyphs.end..row.glyphs.len()));
                let code_ink = glyph_ink_bounds(row, run.glyphs.clone());
                assert!(
                    ((chip.center().y - row.pos.y) - prose_ink.center().y).abs() <= 1.0,
                    "English chip centre {chip:?} does not match the prose centre {prose_ink:?}"
                );
                assert!(
                    (code_ink.center().y - prose_ink.center().y).abs() <= 1.0,
                    "English code ink {code_ink:?} does not match the prose centre {prose_ink:?}"
                );
            }
        });
        output2.textures_delta.clear();
    }

    #[test]
    fn searchable_fields_join_inline_formatting_but_not_blocks() {
        let text = "Build **release** package. Verify `module` path.\n\n\
                    See [release notes](https://example.com) today.\n\n\
                    Alpha\n\nBeta";
        let mut fields = Vec::new();
        visit_searchable(text, |field| fields.push(field.to_owned()));
        let searchable = fields.join("\n");
        assert!(searchable.contains("Build release package"));
        assert!(searchable.contains("Verify module path"));
        assert!(searchable.contains("See release notes today"));
        assert!(!searchable.contains("releasepackage"));
        assert!(!searchable.contains("Alpha Beta"));
        // Each block is a field of its own.
        assert!(fields.iter().any(|field| field == "Alpha"));
        assert!(fields.iter().any(|field| field == "Beta"));
    }

    fn copy_frame(ctx: &egui::Context, id: Id, time: f64, clicked: bool) -> (f32, std::time::Duration) {
        let mut progress = 0.0;
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                ..Default::default()
            },
            |ui| progress = copy_feedback(ui.ctx(), id, clicked),
        );
        output.textures_delta.clear();
        let delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        (progress, delay)
    }

    #[test]
    fn copy_feedback_shows_a_check_for_a_short_dwell_and_repeat_clicks_restart_it() {
        let ctx = egui::Context::default();
        barehand_ui::motion::set_enabled(&ctx, true);
        let id = Id::unique("copy-feedback-test");

        assert_eq!(copy_frame(&ctx, id, 0.0, false).0, 0.0);
        // The click frame primes the transition; the check eases in over the next frames.
        assert_eq!(copy_frame(&ctx, id, 0.1, true).0, 0.0);
        assert_eq!(copy_frame(&ctx, id, 0.12, false).0, 0.0);
        let (starting, _) = copy_frame(&ctx, id, 0.14, false);
        assert!(starting > 0.0 && starting < 1.0, "{starting}");
        assert_eq!(copy_frame(&ctx, id, 0.4, false).0, 1.0);
        let (held, delay) = copy_frame(&ctx, id, 0.5, false);
        assert_eq!(held, 1.0);
        assert!(delay <= std::time::Duration::from_millis(800), "{delay:?}");

        // A second click at 1.0 s restarts the 1.2 s dwell: the check outlives the first deadline
        // at 1.3 s, then eases out and is the copy glyph again by 2.4 s.
        assert_eq!(copy_frame(&ctx, id, 1.0, true).0, 1.0);
        assert_eq!(copy_frame(&ctx, id, 1.5, false).0, 1.0);
        let (leaving, _) = copy_frame(&ctx, id, 2.21, false);
        assert_eq!(leaving, 1.0);
        let (mid, _) = copy_frame(&ctx, id, 2.3, false);
        assert!(mid > 0.0 && mid < 1.0, "{mid}");
        assert_eq!(copy_frame(&ctx, id, 2.4, false).0, 0.0);
    }

    #[test]
    fn copy_feedback_snaps_when_motion_is_reduced() {
        let ctx = egui::Context::default();
        barehand_ui::motion::set_enabled(&ctx, false);
        let id = Id::unique("copy-feedback-reduced");

        assert_eq!(copy_frame(&ctx, id, 0.0, false).0, 0.0);
        assert_eq!(copy_frame(&ctx, id, 0.1, true).0, 1.0);
        assert_eq!(copy_frame(&ctx, id, 1.0, false).0, 1.0);
        assert_eq!(copy_frame(&ctx, id, 1.31, false).0, 0.0);
    }
}
