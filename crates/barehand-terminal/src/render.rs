//! The egui render pass: a screen to pixels, one text layout per **row**.
//!
//! # Why runs, not cells
//!
//! The naive terminal renderer draws a `Label` per cell: on a 120×30 pane that is 3 600 galleys a frame,
//! each with its own layout, each re-measuring the font. `@xterm/xterm` does not do that either — it
//! rasterises a glyph atlas by cell — and neither does this: [`crate::screen::Line::row_runs`] collapses each row into the
//! maximal stretches of identical rendition (typically 2–5 on a shell prompt: colour, path, text), and each
//! row becomes exactly **one** `LayoutJob` with one section per run. The job's sections are byte ranges of
//! the row's own string, which is what `epaint` wants and what makes the whole pass allocation-light:
//! one reusable run buffer and one galley per row.
//!
//! # Colours come in, they are not invented here
//!
//! Every colour this module can produce arrives through [`Style`], and [`Style::from_tokens`] builds that
//! struct from `crate::theme::TERM_*` — the measured values behind FreeHand's `--term-bg` and
//! `--term-fg` (`panels.css:34`). No hex literal appears in this file. The one
//! exception is stated where it happens: the six *hue* slots of the base ANSI palette (red, green, yellow,
//! blue, magenta, cyan and their brights) are part of the colour protocol a program addresses by number,
//! not of FreeHand's theme, so they are computed from the xterm slot values in [`Style::ansi16`]. The four neutral
//! slots (0, 7, 8, 15) *are* theme colours and are read from the tokens.
//!
//! # What is drawn as data, not as a widget
//!
//! Selection is [`Screen::selected_text`] plus [`Grid::cell_at`] — the dock owns the pointer, the drag and
//! the double-click-to-word rule, because it also owns scrollback, focus and the context menu. Same for
//! hyperlinks: [`Rendered::links`] reports rectangles and targets, and only the shell decides whether a
//! click opens a browser, and with what confirmation. Underlining a URL is a *promise* that clicking does
//! something, and this crate cannot keep that promise by itself.

use egui::text::{ByteIndex, LayoutJob, LayoutSection, TextFormat};
use egui::{Align, Color32, FontId, Pos2, Rect, Response, Sense, Shape, Stroke, Ui, Vec2};

use crate::cell::{Attrs, ColorWord, NO_LINK, Run, char_width, flag};
use crate::screen::{CursorShape, FlatCell, Screen, Selection};

/// The default cell box, `(width, height)` in points: `12.5px` monospace at the dock's measured `1.35`
/// line height (`.termdock .terminal-screen { font: 12.5px/1.35 }`), with
/// 0.6 em as the advance a terminal mono face averages. Overridden by [`measure`], which asks the
/// real font; these values exist for two things that must not need a UI: the `CSI 14 t` / `CSI 15 t`
/// pixel-size answers, and a headless test that checks cell arithmetic.
pub const DEFAULT_CELL: (f32, f32) = (7.5, 16.875);

/// The dock's font size, from the same measured rule.
pub const FONT_SIZE: f32 = 12.5;

/// The dock's line-height multiple, from the same measured rule.
pub const LINE_HEIGHT: f32 = 1.35;

/// Everything the renderer needs that is not on the screen: colours, font and cell metrics.
///
/// Injected rather than read from `egui`'s style because the terminal's ground and ink are *fixed* by
/// measurement in both themes (`unthemed::TERM_BG` is `both(…)`), so they must not follow `Visuals`' panel
/// colour, and because a transcript block that reuses the renderer needs the same struct with different
/// tokens.
#[derive(Clone, Debug)]
pub struct Style {
    /// `--term-bg`.
    pub bg: Color32,
    /// `--term-fg`.
    pub fg: Color32,
    /// The caret's fill.
    pub cursor: Color32,
    /// The glyph colour *under* a block caret: the inverse, so text stays legible at the caret.
    pub cursor_text: Color32,
    /// The selection highlight.
    pub selection: Color32,
    /// The ink for a hyperlink region, and its underline.
    pub link: Color32,
    /// The rule under an `SGR 4` run when the program did not pick an underline colour.
    pub underline: Color32,
    /// The base ANSI palette: slots 0..=15, theme-derived for the neutrals.
    pub ansi16: [Color32; 16],
    /// The monospace face.
    pub font_id: FontId,
    /// Cell box in points. `Vec2::ZERO` means "ask the font", which [`measure`] does.
    pub cell: Vec2,
    /// How much `SGR 2` (faint) darkens, as a multiplier toward the ground.
    pub dim: f32,
}

impl Default for Style {
    fn default() -> Self {
        // The terminal dock's colours are the same in both themes (`#111113` / `#e4e4e7`, panels.css:34).
        Self::from_tokens(true)
    }
}

impl Style {
    /// Build the renderer's style from the theme's own terminal tokens.
    ///
    /// The four neutral ANSI slots are theme colours, and this is the only place they are chosen:
    /// black is `TERM_BG` (a `SGR 40m` block on the dock reads as the dock), bright-black is `TERM_BORDER`
    /// (the `#26262b` rule colour, which is exactly what a terminal calls "grey"), white is `TERM_INK`
    /// (`#a1a1aa`, the `.term-bar` text) and bright-white is `TERM_FG`. `TERM_FOCUS` supplies the caret,
    /// because the dock's focus ring is already that hue and a caret is a focus indicator.
    #[must_use]
    pub fn from_tokens(dark: bool) -> Self {
        let bg = crate::theme::TERM_BG.color(dark);
        let fg = crate::theme::TERM_FG.color(dark);
        let border = crate::theme::TERM_BORDER.color(dark);
        let ink = crate::theme::TERM_INK.color(dark);
        let focus = crate::theme::TERM_FOCUS.color(dark);
        let mut ansi16 = xterm_base16();
        ansi16[0] = bg;
        ansi16[7] = ink;
        ansi16[8] = border;
        ansi16[15] = fg;
        Style {
            bg,
            fg,
            cursor: focus,
            cursor_text: bg,
            // A ~28%-alpha wash of the focus hue: visible over both the ground and a coloured run, and it
            // never hides the ink the way an opaque highlight would.
            selection: focus.gamma_multiply(0.28),
            link: focus,
            underline: fg,
            ansi16,
            font_id: FontId::monospace(FONT_SIZE),
            cell: Vec2::ZERO,
            dim: 0.55,
        }
    }

    /// Set the cell box explicitly, e.g. from a host that already measured the font.
    #[must_use]
    pub fn with_cell(mut self, cell: Vec2) -> Self {
        self.cell = cell;
        self
    }

    /// Resolve a colour word to what it should paint, given the pen's bold state and the role's default.
    ///
    /// `bold` brightens slots 0..=7 to 8..=15, which is the classic xterm reading and the only visible
    /// effect `SGR 1` can have when the host has registered one mono face rather than a bold cut.
    #[must_use]
    pub fn color(&self, w: ColorWord, default: Color32, bold: bool) -> Color32 {
        if let Some((r, g, b)) = w.as_rgb() {
            return Color32::from_rgb(r, g, b);
        }
        if let Some(i) = w.as_indexed() {
            return self.palette(i, bold);
        }
        default
    }

    /// The 256-slot palette: `0..=15` from [`Style::ansi16`] (with the bold lift), `16..=231` the standard
    /// 6×6×6 cube, `232..=255` the grey ramp. The cube and ramp are *computed*, so 240 hex literals are not
    /// in this binary.
    #[must_use]
    pub fn palette(&self, i: u8, bold: bool) -> Color32 {
        if i < 16 {
            let slot = if bold && i < 8 { i + 8 } else { i };
            return self.ansi16.get(usize::from(slot)).copied().unwrap_or(self.fg);
        }
        xterm_256(i)
    }
}

/// Ask the running font what a cell really is: the advance of `M` for the width, and the measured line box
/// for the height. Called once per frame, not per glyph.
#[must_use]
pub fn measure(ui: &Ui, style: &Style) -> Vec2 {
    if style.cell.x > 0.0 && style.cell.y > 0.0 {
        return style.cell;
    }
    let id = style.font_id.clone();
    let (w, h) = ui.ctx().fonts_mut(|f| {
        // `glyph_width` caches per (font, glyph) inside the atlas, so this is a table hit after the first
        // frame. `'M'` rather than `'0'`: digits are sometimes narrower in a proportional fallback.
        let advance = f.glyph_width(&id, 'M');
        let height = f.row_height(&id).max(0.0);
        (advance, height)
    });
    let cell_w = if w.is_finite() && w > 0.0 { w } else { DEFAULT_CELL.0 };
    let cell_h = if h.is_finite() && h > 0.0 {
        h.max(style.font_id.size)
    } else {
        DEFAULT_CELL.1
    };
    Vec2::new(cell_w, style.cell.y.max(cell_h))
}

/// The grid geometry, as data. Constructed by [`render`], usable by a shell that has a pointer position and
/// wants to know which cell it is over — the whole selection contract, without a widget.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    /// Top-left of the pane, in points.
    pub origin: Pos2,
    /// Cell box.
    pub cell: Vec2,
    /// Columns in the pane.
    pub cols: u16,
    /// Rows in the pane.
    pub rows: u16,
    /// Flat row index of the pane's top row, so a click resolves to a selection row that survives scrolling.
    pub top_row: usize,
}

impl Grid {
    /// The cell under a point, or `None` outside the grid.
    #[must_use]
    pub fn cell_at(&self, pos: Pos2) -> Option<FlatCell> {
        let rect = self.rect();
        if !rect.contains(pos) || pos.x >= rect.max.x || pos.y >= rect.max.y {
            return None;
        }
        self.nearest_cell(pos)
    }

    /// Once a drag owns the pointer, its endpoints stick to the grid edges.
    pub(crate) fn nearest_cell(&self, pos: Pos2) -> Option<FlatCell> {
        let dx = pos.x - self.origin.x;
        let dy = pos.y - self.origin.y;
        let col = (dx / self.cell.x.max(f32::EPSILON)).floor();
        let row = (dy / self.cell.y.max(f32::EPSILON)).floor();
        let col = col.max(0.0).min(f32::from(self.cols.saturating_sub(1)));
        let row = row.max(0.0).min(f32::from(self.rows.saturating_sub(1)));
        Some(FlatCell {
            row: self.top_row.checked_add(row as usize)?,
            col: col as u16,
        })
    }

    /// The rect of `span` columns starting at `(row, col)`, `row` being a pane-relative index.
    #[must_use]
    pub fn rect_of(&self, row: usize, col: u16, span: u16) -> Rect {
        let x0 = self.origin.x + self.cell.x * f32::from(col);
        let y0 = self.origin.y + self.cell.y * row as f32;
        let x1 = (self.origin.x + self.cell.x * f32::from(col.saturating_add(span))).min(self.rect().max.x);
        Rect::from_min_max(Pos2::new(x0, y0), Pos2::new(x1.max(x0), y0 + self.cell.y))
    }

    /// The whole pane.
    #[must_use]
    pub fn rect(&self) -> Rect {
        Rect::from_min_size(
            self.origin,
            Vec2::new(self.cell.x * f32::from(self.cols), self.cell.y * f32::from(self.rows)),
        )
    }
}

/// Where a clickable URL is, and what it points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkRegion {
    /// The rectangle, in points.
    pub rect: Rect,
    /// The target.
    pub url: String,
    /// The OSC-8 `id=`, when the sender provided one: it is how a shell groups the separated regions of one
    /// link (`man` emits the same id on several lines).
    pub id: Option<String>,
    /// Whether the link came from the stream or from this crate noticing `https://…` in plain text.
    pub source: LinkSource,
}

/// How a link region was found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LinkSource {
    /// `OSC 8` — the program declared it.
    Osc8,
    /// A bare URL in the row's text.
    Recognized,
}

/// What one frame of a terminal cost and produced.
#[derive(Clone, Debug)]
pub struct Rendered {
    /// The grid geometry, for hit-testing and for a selection the shell is dragging.
    pub grid: Grid,
    /// The area claimed from `egui`'s layout. Equals [`Grid::rect`] unless the pane was smaller than the
    /// grid, in which case the grid was clipped to it.
    pub rect: Rect,
    /// The caret's block, or `None` when the pane is scrolled back (a caret in history is a lie: the next
    /// keystroke returns to the live prompt) or `DECTCEM` turned it off.
    pub cursor_rect: Option<Rect>,
    /// Every clickable region, in paint order.
    pub links: Vec<LinkRegion>,
    /// Rows whose text was laid out this frame.
    pub rows_painted: u16,
    /// `LayoutJob`s built — one per painted row, which is the number the whole design is about. Asserted in
    /// the tests.
    pub jobs: u16,
    /// The generation before any post-paint input was applied.
    pub generation: u64,
    /// The response for the pane: click, drag, hover. Reported so the shell does not have to allocate its
    /// own interaction rect and fight this one for the pointer.
    pub response: Response,
}

impl Rendered {
    /// The cell under a point.
    #[must_use]
    pub fn cell_at(&self, pos: Pos2) -> Option<FlatCell> {
        if !self.rect.contains(pos) {
            return None;
        }
        self.grid.cell_at(pos)
    }

    /// The link under a point, if any.
    #[must_use]
    pub fn link_at(&self, pos: Pos2) -> Option<&LinkRegion> {
        if !self.rect.contains(pos) {
            return None;
        }
        // Reverse order: a later region that overlaps an earlier one is the one that was painted on top.
        self.links.iter().rev().find(|r| r.rect.contains(pos))
    }

    /// The text a selection covers. Thin wrapper over [`Screen::selected_text`], so a caller holding only a
    /// `Rendered` can still copy.
    #[must_use]
    pub fn selected_text(&self, screen: &Screen, sel: &Selection) -> String {
        screen.selected_text(sel)
    }
}

/// Whether the caret should be drawn at all, as a pure function of the screen.
///
/// Two conditions, both real: `DECTCEM` can switch it off, and a pane scrolled back into history must not
/// show a caret that the next keystroke will teleport. [`render`] uses this, the tests use it, and a shell
/// that draws its own caret can ask the same question instead of duplicating the rule.
#[must_use]
pub fn caret_visible(screen: &Screen) -> bool {
    screen.cursor().visible && screen.scroll_top() == 0 && !screen.syncing()
}

/// Paint a screen into `ui` and report the geometry as data.
///
/// The job owns its row text directly; a single scratch vector holds the runs for every row.
#[must_use = "a screen that is never painted is a buffer with no pixels"]
pub fn render(ui: &mut Ui, screen: &Screen, style: &Style) -> Rendered {
    let area = Rect::from_min_size(ui.cursor().min, Vec2::new(ui.available_width(), f32::INFINITY));
    render_in(ui, screen, style, area)
}

/// The same frame for a pane whose box the host placed itself, such as one inset by its padding.
#[must_use = "a screen that is never painted is a buffer with no pixels"]
pub fn render_in(ui: &mut Ui, screen: &Screen, style: &Style, area: Rect) -> Rendered {
    let cell = measure(ui, style);
    render_measured(ui, screen, style, area, cell, true, true)
}

pub(crate) fn render_measured(
    ui: &mut Ui,
    screen: &Screen,
    style: &Style,
    area: Rect,
    cell: Vec2,
    blink_on: bool,
    collect_targets: bool,
) -> Rendered {
    let cols = screen.cols();
    let rows = screen.rows();
    let want = Vec2::new(cell.x * f32::from(cols), cell.y * f32::from(rows));

    // Claim the pane's box. `click_and_drag` because selection dragging is the shell's job and a terminal
    // pane that swallows the drag leaves the pointer unable to do anything at all.
    let size = want.min(area.size()).max(Vec2::ZERO);
    let response = ui.allocate_rect(Rect::from_min_size(area.min, size), Sense::click_and_drag());
    // The allocator snaps to the pixel grid; the grid and the painting follow the rect it granted.
    let rect = response.rect;
    let grid = Grid {
        origin: rect.min,
        cell,
        cols,
        rows,
        top_row: screen.view_base(),
    };

    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, style.bg);

    let mut runs: Vec<Run> = Vec::with_capacity(8);
    let mut links: Vec<LinkRegion> = Vec::new();
    let mut jobs = 0u16;
    let cursor = screen.cursor();
    let cursor_row = usize::from(cursor.row);

    for i in 0..usize::from(rows) {
        let Some(line) = screen.view_line(i) else {
            continue;
        };
        if line.is_empty() {
            continue;
        }
        let mut text = String::new();
        runs.clear();
        line.row_runs(0, &mut text, &mut runs);

        // Pass 1: grounds. A coloured background is a rectangle, not text, and painting it first keeps the
        // glyph pass free of per-section `background` fields.
        for r in &runs {
            if r.attrs.bg == ColorWord::DEFAULT && !r.attrs.has(flag::REVERSE) {
                continue;
            }
            let ground = ground_of(style, &r.attrs);
            if ground != style.bg {
                painter.rect_filled(grid.rect_of(i, r.col, r.columns), 0.0, ground);
            }
        }

        if collect_targets {
            collect_links(screen, &grid, i, &text, &runs, &mut links);
        }
        let Some(job) = row_job(style, text, &runs) else {
            continue;
        };
        let at = Pos2::new(grid.origin.x, grid.origin.y + grid.cell.y * i as f32);
        let galley = painter.layout_job(job);
        jobs = jobs.saturating_add(1);
        painter.add(Shape::galley(at, galley, style.fg));
    }

    let focused = response.has_focus();
    let cursor_rect = if caret_visible(screen) && (blink_on || !focused) {
        // A pending wrap parks the cursor on the spacer of a rightmost wide glyph.
        let mut col = cursor.col;
        let mut span = 1;
        if let Some(line) = screen.visible_line(cursor_row) {
            if line.cell(usize::from(col)).is_spacer() {
                col = col.saturating_sub(1);
            }
            span = line.cell(usize::from(col)).columns();
        }
        let r = grid.rect_of(cursor_row, col, span);
        match cursor.shape {
            _ if !focused => {
                painter.rect_stroke(r, 0.0, Stroke::new(1.0, style.cursor), egui::StrokeKind::Inside);
            }
            CursorShape::Bar | CursorShape::BlinkBar => {
                let w = (grid.cell.x * 0.14).max(1.0);
                painter.rect_filled(
                    Rect::from_min_max(r.min, Pos2::new(r.min.x + w, r.max.y)),
                    0.0,
                    style.cursor,
                );
            }
            CursorShape::Underline | CursorShape::BlinkUnderline => {
                painter.line_segment(
                    [Pos2::new(r.min.x, r.max.y - 1.0), Pos2::new(r.max.x, r.max.y - 1.0)],
                    Stroke::new(1.0, style.cursor),
                );
            }
            CursorShape::Block | CursorShape::BlinkBlock => {
                painter.rect_filled(r, 0.0, style.cursor);
                if let Some(txt) = caret_text(screen, cursor_row, col) {
                    // The glyph under the block is drawn again in the ground colour, so the caret reads as
                    // an inverse cell rather than a cover. Redrawing the base with its retained marks
                    // keeps an accented character from losing its accent under a block caret.
                    let mut f = TextFormat::simple(style.font_id.clone(), style.cursor_text);
                    f.valign = Align::Min;
                    let mut j = LayoutJob {
                        break_on_newline: false,
                        ..LayoutJob::default()
                    };
                    j.wrap.max_width = f32::INFINITY;
                    j.append(&txt, 0.0, f);
                    let g = painter.layout_job(j);
                    painter.galley(r.min, g, style.cursor_text);
                    jobs = jobs.saturating_add(1);
                }
            }
        }
        Some(r)
    } else {
        None
    };

    Rendered {
        grid,
        rect,
        cursor_rect,
        links,
        rows_painted: rows,
        jobs,
        generation: screen.generation(),
        response,
    }
}

/// Trim only the row's end. The space before a colour change (e.g. the one in a green `$ `)
/// occupies a real column. Trimming each style run shifts every subsequent glyph to the left.
fn row_job(style: &Style, mut text: String, runs: &[Run]) -> Option<LayoutJob> {
    let used = text.trim_end_matches(' ').len();
    if used == 0 {
        return None;
    }
    text.truncate(used);
    let mut job = LayoutJob {
        text,
        break_on_newline: false,
        ..LayoutJob::default()
    };
    job.wrap.max_width = f32::INFINITY;
    job.sections.reserve(runs.len());
    for run in runs.iter().take_while(|r| r.bytes.start < used) {
        job.sections.push(LayoutSection {
            leading_space: 0.0,
            byte_range: ByteIndex(run.bytes.start)..ByteIndex(run.bytes.end.min(used)),
            format: format_of(style, &run.attrs),
        });
    }
    Some(job)
}

/// Rendition changes need not break a URL. Merge adjacent runs by link identity, not colour,
/// and advance over intervening text only once even when a row contains many URLs.
fn collect_links(screen: &Screen, grid: &Grid, row: usize, text: &str, runs: &[Run], links: &mut Vec<LinkRegion>) {
    if screen.link_count() == 0 && !text.contains("://") {
        return;
    }
    for chunk in runs.chunk_by(|a, b| a.attrs.link == b.attrs.link) {
        let (Some(first), Some(last)) = (chunk.first(), chunk.last()) else {
            continue;
        };
        let mut col = first.col;
        if let Some(link) = screen.link(first.attrs.link) {
            links.push(LinkRegion {
                rect: grid.rect_of(row, col, last.end_col().saturating_sub(col)),
                url: link.url.clone(),
                id: link.id.clone(),
                source: LinkSource::Osc8,
            });
        } else if first.attrs.link == NO_LINK {
            let slice = text.get(first.bytes.start..last.bytes.end).unwrap_or_default();
            if !slice.contains("://") {
                continue;
            }
            let mut prev = 0;
            for (start, end, url) in url_ranges(slice) {
                let gap = slice.get(prev..start).unwrap_or_default();
                col = col.saturating_add(columns_before(gap, gap.len()));
                let width = columns_before(&url, url.len());
                links.push(LinkRegion {
                    rect: grid.rect_of(row, col, width),
                    url,
                    id: None,
                    source: LinkSource::Recognized,
                });
                prev = end;
                col = col.saturating_add(width);
            }
        }
    }
}

/// Paint a selection highlight under the text of an already-rendered pane.
///
/// Separate from [`render`] because a drag changes the selection without changing the screen: keeping it out
/// of the main pass means a caller can skip repainting text on a generation match and still show the drag.
pub fn paint_selection(ui: &Ui, screen: &Screen, style: &Style, grid: &Grid, sel: &Selection) {
    let (r0, c0, r1, c1) = sel.bounds();
    let top = grid.top_row;
    let painter = ui.painter();
    for flat in r0.max(top)..=r1 {
        let row = flat - top;
        if row >= usize::from(grid.rows) {
            break;
        }
        let mut from = if flat == r0 { c0 } else { 0 };
        let mut to = if flat == r1 { c1.saturating_add(1) } else { grid.cols };
        if let Some(line) = screen.flat_line(flat) {
            // Selecting either half copies the glyph, so highlight both physical columns too.
            if line.cell(usize::from(from)).is_spacer() {
                from = from.saturating_sub(1);
            }
            if line.cell(usize::from(to)).is_spacer() {
                to = to.saturating_add(1);
            }
        }
        let span = to.min(grid.cols).saturating_sub(from);
        if span > 0 {
            painter.rect_filled(grid.rect_of(row, from, span), 0.0, style.selection);
        }
    }
}

/// The glyph sitting under the caret (base plus retained marks), if any.
fn caret_text(screen: &Screen, row: usize, col: u16) -> Option<String> {
    // Only the live pane's cursor is drawn, so the row index is screen-relative.
    let line = screen.visible_line(row)?;
    let cell = line.cells().get(usize::from(col))?;
    if cell.is_blank() || cell.attrs.has(flag::INVISIBLE) {
        return None;
    }
    let mut text = String::with_capacity(cell.text_len());
    cell.push_text(&mut text);
    Some(text)
}

/// The ground colour a run paints, after `SGR 7` (swap) and `SGR 8` (invisible) are applied.
#[must_use]
fn ground_of(style: &Style, attrs: &Attrs) -> Color32 {
    let bold = attrs.has(flag::BOLD);
    let ground = style.color(attrs.bg, style.bg, bold);
    if attrs.has(flag::REVERSE) {
        style.color(attrs.fg, style.fg, bold)
    } else {
        ground
    }
}

/// The `TextFormat` for one run: ink, italics, underline, strike, dim, faint.
#[must_use]
fn format_of(style: &Style, attrs: &Attrs) -> TextFormat {
    let bold = attrs.has(flag::BOLD);
    let mut ink = if attrs.has(flag::REVERSE) {
        style.color(attrs.bg, style.bg, bold)
    } else {
        style.color(attrs.fg, style.fg, bold)
    };
    if attrs.has(flag::INVISIBLE) {
        // The glyph is not drawn, but the cell keeps its ground and its column: that is what `SGR 8` means,
        // and blanking the column would reflow the row.
        ink = ground_of(style, attrs);
    } else if attrs.has(flag::DIM) {
        ink = mix(ink, style.bg, style.dim);
    }
    let mut f = TextFormat::simple(style.font_id.clone(), ink);
    f.valign = Align::Min;
    f.italics = attrs.has(flag::ITALIC);
    if attrs.has(flag::UNDERLINE) {
        let u = style.color(attrs.ul, style.underline, bold);
        f.underline = Stroke::new(1.0, u);
    }
    if attrs.has(flag::STRIKE) {
        f.strikethrough = Stroke::new(1.0, ink);
    }
    f
}

/// Linear blend of two colours, used for `SGR 2`.
#[must_use]
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| (f32::from(x) * (1.0 - t) + f32::from(y) * t).round() as u8;
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

/// The base ANSI palette as the xterm specification numbers it: the eight hues at the 205/255 intensity
/// steps and their brights. These are protocol constants a program addresses by number — `SGR 31` is red in
/// every terminal on earth — so they are not theme colours, and they are the only colour literals in this
/// crate. The four neutral slots (0, 7, 8, 15) are replaced by tokens in [`Style::from_tokens`].
#[must_use]
fn xterm_base16() -> [Color32; 16] {
    const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
        Color32::from_rgb(r, g, b)
    }
    [
        rgb(0, 0, 0),
        rgb(205, 0, 0),
        rgb(0, 205, 0),
        rgb(205, 205, 0),
        rgb(0, 0, 238),
        rgb(205, 0, 205),
        rgb(0, 205, 205),
        rgb(229, 229, 229),
        rgb(127, 127, 127),
        rgb(255, 0, 0),
        rgb(0, 255, 0),
        rgb(255, 255, 0),
        rgb(92, 92, 255),
        rgb(255, 0, 255),
        rgb(0, 255, 255),
        rgb(255, 255, 255),
    ]
}

/// Slots 16..=255: the 6×6×6 cube then the 24-step grey ramp, computed from the level tables xterm defines.
#[must_use]
pub fn xterm_256(i: u8) -> Color32 {
    if i < 16 {
        return xterm_base16()[usize::from(i)];
    }
    if (16..=231).contains(&i) {
        let v = usize::from(i) - 16;
        let r = (v / 36) % 6;
        let g = (v / 6) % 6;
        let b = v % 6;
        const LEVEL: [u8; 6] = [0, 95, 135, 175, 215, 255];
        return Color32::from_rgb(
            *LEVEL.get(r).unwrap_or(&0),
            *LEVEL.get(g).unwrap_or(&0),
            *LEVEL.get(b).unwrap_or(&0),
        );
    }
    // 232..=255: grey from 8 to 238 in steps of 10.
    let v = usize::from(i).saturating_sub(232);
    let c = (8 + v * 10).min(255) as u8;
    Color32::from_rgb(c, c, c)
}

/// Find bare URLs in a slice of row text: `(byte_start, byte_end, url)`.
///
/// Deliberately conservative: only `http://` and `https://`, terminated at whitespace, at a quote or angle
/// bracket, and with trailing punctuation trimmed — because a recognised link is *underlined and clickable*,
/// and underlining half of a file path that happens to contain `http://` inside a string is worse than
/// missing one. A program that means a link sends `OSC 8`.
#[must_use]
pub fn url_ranges(text: &str) -> Vec<(usize, usize, String)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let hit = rest.starts_with(b"http://") || rest.starts_with(b"https://");
        if !hit {
            i += 1;
            continue;
        }
        let host_start = i + if rest.starts_with(b"https://") { 8 } else { 7 };
        let end = bytes[i..]
            .iter()
            .position(|&b| b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'\\' | b'|' | 0x7F))
            .map_or(bytes.len(), |offset| i + offset);
        let mut cut = end;
        while cut > host_start
            && matches!(
                bytes.get(cut - 1).copied(),
                Some(b'.' | b',' | b';' | b':' | b')' | b']' | b'}' | b'!' | b'?')
            )
        {
            cut -= 1;
        }
        if cut > host_start
            && let Some(s) = text.get(i..cut)
        {
            out.push((i, cut, s.to_owned()));
        }
        i = end;
    }
    out
}

/// Columns occupied by the text before byte offset `at`, counting a wide glyph as two and an attached
/// zero-width mark as none.
#[must_use]
fn columns_before(text: &str, at: usize) -> u16 {
    let Some(s) = text.get(..at) else {
        return 0;
    };
    let mut c = 0u16;
    for ch in s.chars() {
        c = c.saturating_add(char_width(ch));
    }
    c
}

/// Hand a link target to `egui`'s command queue: `barehand-app`'s existing `OutputCommand::OpenUrl` handler is the
/// one place that decides whether a URL reaches the browser.
///
/// Kept here rather than called from [`render`] so that clicking a link stays the shell's decision. The
/// vendored fork has no built-in link handling in `LayoutJob` (no `TextFormat::link` field), which is why
/// [`Rendered::links`] reports rectangles at all.
pub fn open_link(ui: &Ui, url: &str) {
    // A new tab: the terminal pane is the user's working context, and navigating it away from their shell
    // because a build log printed a URL would be the worst possible default.
    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Terminal;

    /// Run one headless frame and hand back what the renderer reported.
    ///
    /// `egui::Context::run_ui` needs no GPU, no window and no winit: it produces shapes and a `FullOutput`
    /// and stops. That is what makes the render pass testable at all, and it is the only honest way to check
    /// the crate's central performance claim — *one text layout per row, not per cell* — instead of asserting
    /// it in a comment.
    fn one_frame(term: &Terminal, style: &Style) -> Rendered {
        let ctx = egui::Context::default();
        let mut out: Option<Rendered> = None;
        let full = ctx.run_ui(egui::RawInput::default(), |ui| {
            out = Some(render(ui, term.screen(), style));
        });
        // The glyph atlas produces texture deltas that a real host uploads. There is no host here, and
        // `FullOutput` *panics* when one is dropped unapplied, so the deltas are cleared explicitly — the
        // documented way to say "nothing will render these".
        full.drop_without_applying_deltas();
        out.expect("the frame must have run at least once")
    }

    fn styled() -> Style {
        Style::from_tokens(true).with_cell(Vec2::new(8.0, 16.0))
    }

    #[test]
    fn only_the_whole_rows_trailing_spaces_are_trimmed() {
        let mut t = Terminal::new(40, 3);
        t.feed("\x1b[32m$ \x1b[31m  \x1b[0m漢e\u{301}  ".as_bytes());
        let (mut text, mut runs) = (String::new(), Vec::new());
        t.screen().visible_line(0).unwrap().row_runs(0, &mut text, &mut runs);
        let job = row_job(&styled(), text, &runs).unwrap();
        assert_eq!(job.text, "$   漢e\u{301}");
        assert_eq!(job.sections.len(), 3);
        let pieces: Vec<_> = job
            .sections
            .iter()
            .map(|s| &job.text[s.byte_range.start.0..s.byte_range.end.0])
            .collect();
        assert_eq!(pieces, ["$ ", "  ", "漢e\u{301}"]);
    }

    #[test]
    fn link_regions_follow_columns_and_not_colour_changes() {
        let mut t = Terminal::new(100, 3);
        t.feed("漢e\u{301} https://ex\x1b[31mample.test\x1b[0m http://b.test".as_bytes());
        t.feed(b"\r\n\x1b]8;;https://a.test\x07one\x1b[1mtwo\x1b]8;;\x07");
        let frame = one_frame(&t, &styled());
        assert_eq!(frame.links.len(), 3);
        assert_eq!(frame.links[0].url, "https://example.test");
        assert_eq!(frame.links[0].rect, frame.grid.rect_of(0, 4, 20));
        assert_eq!(frame.links[1].rect, frame.grid.rect_of(0, 25, 13));
        assert_eq!(frame.links[2].rect, frame.grid.rect_of(1, 0, 6));
        assert_eq!(frame.links[2].source, LinkSource::Osc8);
        t.feed(b"\r\n\x1b[8mhidden\r");
        assert!(caret_text(t.screen(), 2, 0).is_none());
    }

    #[test]
    fn a_frame_builds_one_layout_job_per_row_not_one_per_cell() {
        // The performance requirement, measured: 80x24 is 1 920 cells. A cell-at-a-time renderer emits 1 920
        // galleys; this must emit at most one per row. The margin is enormous on purpose — the number that
        // matters is that it scales with rows, not with rows x columns.
        let mut t = Terminal::new(80, 24);
        for i in 0..24 {
            // A blend of renditions per row, so several runs exist and the count is not trivially one.
            t.feed(format!("\x1b[32m$ \x1b[0mcommand {i} \x1b[1;31mwith\x1b[0m output\r\n").as_bytes());
        }
        let r = one_frame(&t, &styled());
        let cells = usize::from(t.screen().cols()) * usize::from(t.screen().rows());
        assert!(cells >= 1_920);
        assert!(
            r.jobs <= t.screen().rows(),
            "{} layout jobs for {} rows — the per-cell path came back",
            r.jobs,
            t.screen().rows()
        );
        assert!(
            r.jobs * 10 < cells as u16,
            "{} jobs against {cells} cells is not a run-based renderer",
            r.jobs
        );
        assert_eq!(r.generation, t.generation());
        assert_eq!(r.rows_painted, t.screen().rows());
    }

    #[test]
    fn an_idle_frame_after_an_unchanged_screen_costs_the_same_as_the_first() {
        // egui's galley cache is what makes a repeated frame cheap; this pins that the pass itself does not
        // retain work per row, so a second frame of an unchanged screen cannot be slower than the first.
        let mut t = Terminal::new(120, 30);
        for i in 0..30 {
            t.feed(format!("$ cargo build --manifest-path crate-{i}/Cargo.toml  ok in 0.{i}s\r\n").as_bytes());
        }
        let style = styled();
        let ctx = egui::Context::default();
        let mut jobs = [0usize; 2];
        for count in &mut jobs {
            let full = ctx.run_ui(egui::RawInput::default(), |ui| {
                *count = usize::from(render(ui, t.screen(), &style).jobs);
            });
            full.drop_without_applying_deltas();
        }
        assert!(
            jobs[0] >= 20,
            "one job per non-blank row, not one per cell: {}",
            jobs[0]
        );
        assert_eq!(jobs[0], jobs[1], "the job count must not depend on the frame number");
    }

    #[test]
    fn an_empty_screen_builds_no_jobs_at_all() {
        // A blank pane must cost *nothing*: no text means no galley at all, and the caret over an empty cell
        // has no glyph to redraw, so the frame is one background rect and one caret outline. This is the case
        // the dock is in almost all the time, which is why it is worth an exact number rather than a bound.
        let t = Terminal::new(40, 10);
        let r = one_frame(&t, &styled());
        assert_eq!(r.jobs, 0, "an empty screen must build no text layouts");
        assert!(r.cursor_rect.is_some(), "but the caret is still reported");
        assert!(r.links.is_empty());
    }

    #[test]
    fn inactive_cursor_outlines_the_whole_cell_even_in_the_off_phase() {
        let ctx = egui::Context::default();
        let style = styled();
        let mut t = Terminal::new(8, 2);
        for shape in [1, 3, 5] {
            t.feed(format!("\x1b[{shape} q\r漢\r").as_bytes());
            let mut cell = Rect::NOTHING;
            let out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let frame = render_measured(
                    ui,
                    t.screen(),
                    &style,
                    ui.available_rect_before_wrap(),
                    Vec2::new(8.0, 16.0),
                    false,
                    false,
                );
                cell = frame.grid.rect_of(0, 0, 2);
                assert_eq!(frame.cursor_rect, Some(cell));
                assert_eq!(frame.jobs, 1);
            });
            let outline = out.shapes.iter().any(|s| matches!(&s.shape, Shape::Rect(r) if r.rect == cell && r.stroke.color == style.cursor && r.fill == Color32::TRANSPARENT));
            out.drop_without_applying_deltas();
            assert!(outline);
        }
    }

    #[test]
    fn the_caret_is_reported_and_placed_on_the_right_cell() {
        let mut t = Terminal::new(20, 4);
        t.feed(b"abc\r\nde");
        let r = one_frame(&t, &styled());
        let c = t.screen().cursor();
        let want = r.grid.rect_of(usize::from(c.row), c.col, 1);
        assert_eq!(r.cursor_rect, Some(want), "the caret block must sit on the caret cell");
        // A frame with no cursor (DECTCEM off) reports no caret, and the shell can draw nothing.
        t.feed(b"\x1b[?25l");
        let r2 = one_frame(&t, &styled());
        assert_eq!(r2.cursor_rect, None, "DECTCEM must reach the renderer");
    }

    #[test]
    fn block_caret_covers_the_whole_glyph_until_either_half_is_overwritten() {
        let mut t = Terminal::new(4, 2);
        t.feed("ab漢".as_bytes());
        let frame = one_frame(&t, &styled());
        assert_eq!(frame.cursor_rect, Some(frame.grid.rect_of(0, 2, 2)));
        t.feed(b"\r\x1b[3G\x1b[44mN");
        let frame = one_frame(&t, &styled());
        assert_eq!(frame.cursor_rect, Some(frame.grid.rect_of(0, 3, 1)));
        assert_eq!(
            t.screen().visible_line(0).unwrap().cell(3).attrs.bg,
            ColorWord::indexed(4)
        );
    }

    #[test]
    fn cell_at_round_trips_a_point_to_the_cell_it_is_over() {
        // The whole selection contract: the shell has a pointer, the renderer has the grid. If these two
        // disagree by a row or a column, every drag selects the wrong text.
        let mut t = Terminal::new(10, 5);
        t.feed(b"hello\r\nworld");
        let r = one_frame(&t, &styled());
        for (row, col) in [(0usize, 0u16), (0, 4), (1, 0), (1, 4), (4, 9)] {
            let rect = r.grid.rect_of(row, col, 1);
            let mid = rect.center();
            assert_eq!(
                r.cell_at(mid),
                Some(FlatCell { row, col }),
                "point in the middle of ({row},{col}) resolved elsewhere"
            );
        }
        // Outside the pane there is no cell, which is how the shell knows a click missed.
        assert_eq!(r.cell_at(r.rect.min - Vec2::new(4.0, 4.0)), None);
    }

    #[test]
    fn an_osc8_link_becomes_a_hit_region_covering_exactly_its_cells() {
        let mut t = Terminal::new(30, 4);
        // Six columns of link, then three of plain text.
        t.feed(b"\x1b]8;;https://a.test/x\x07LINKED\x1b]8;;\x07 tail");
        let r = one_frame(&t, &styled());
        let osc: Vec<&LinkRegion> = r.links.iter().filter(|l| l.source == LinkSource::Osc8).collect();
        assert_eq!(osc.len(), 1, "one region for one contiguous link: {:?}", r.links);
        assert_eq!(osc[0].url, "https://a.test/x");
        // Six cells wide, so the region must be six cells wide — not the whole row.
        let six = r.grid.cell.x * 6.0;
        assert!(
            (osc[0].rect.width() - six).abs() < 0.51,
            "region width {} vs six cells {six}",
            osc[0].rect.width()
        );
        // And `link_at` agrees with the rectangle it reports.
        assert_eq!(
            r.link_at(osc[0].rect.center()).map(|l| l.url.as_str()),
            Some("https://a.test/x")
        );
        // The nine columns after `LINKED` are plain text, and a click there must resolve to no link at all —
        // otherwise a link region that ran to the end of the row would open a URL from anywhere on it.
        assert!(
            r.link_at(r.grid.rect_of(0, 8, 1).center()).is_none(),
            "a region swallowed the plain text after the link: {:?}",
            r.links
        );
    }

    #[test]
    fn a_bare_url_is_recognised_but_a_quoted_one_is_not_mangled() {
        // A recognised link is *underlined and clickable*, so the rule is deliberately conservative: only
        // http(s), terminated at whitespace and quotes, trailing punctuation trimmed.
        let urls = url_ranges("see https://example.test/a, and http://b.test/x?q=1.");
        assert_eq!(
            urls.iter().map(|(_, _, u)| u.as_str()).collect::<Vec<_>>(),
            vec!["https://example.test/a", "http://b.test/x?q=1"]
        );
        // A `file://` path in the middle of text is not a link: `barehand-terminal` logs carry plenty of them and
        // underlining them invites a click that opens nothing useful.
        assert!(url_ranges("no link: file:///c:/tmp and ftp://x.test").is_empty());
        assert!(url_ranges("notaurl.test").is_empty());
        // Columns count a wide glyph as two, so a link after CJK does not sit one cell left of its text.
        assert_eq!(columns_before("漢字", "漢字".len()), 4);
    }

    #[test]
    fn an_sgr_run_paints_its_own_ground_and_ink() {
        // The colours must actually reach `TextFormat`: a green foreground on a red ground, and the ground
        // rectangle must be drawn for the same span. This catches a run that collapses two renditions into
        // one, which would paint the whole row in whichever came last.
        let style = styled();
        let mut t = Terminal::new(20, 3);
        t.feed(b"\x1b[31;42mRED\x1b[0m plain");
        let line = t.screen().visible_line(0).expect("row");
        let mut text = String::new();
        let mut runs = Vec::new();
        line.row_runs(0, &mut text, &mut runs);
        assert_eq!(text, "RED plain");
        assert_eq!(runs.len(), 2, "two renditions, two runs: {runs:?}");
        assert_eq!(runs[0].attrs.fg, ColorWord::indexed(1));
        assert_eq!(runs[0].attrs.bg, ColorWord::indexed(2));
        assert_eq!(runs[0].columns, 3);
        assert_eq!(runs[1].attrs, Attrs::DEFAULT);
        // The rendered ground is the palette's green and the ink the palette's red, not the theme defaults.
        assert_eq!(ground_of(&style, &runs[0].attrs), style.ansi16[2]);
        assert_eq!(format_of(&style, &runs[0].attrs).color, style.ansi16[1]);
        // A wide glyph occupies two columns in the run, which is what keeps the pixels aligned.
        let mut t2 = Terminal::new(10, 2);
        t2.feed("\x1b[36m漢\x1b[0m".as_bytes());
        let mut text2 = String::new();
        let mut runs2 = Vec::new();
        t2.screen()
            .visible_line(0)
            .expect("row")
            .row_runs(0, &mut text2, &mut runs2);
        assert_eq!(runs2[0].columns, 2);
        assert_eq!(text2, "漢");
    }

    #[test]
    fn caret_and_link_column_math_keep_zero_width_marks_on_their_base() {
        let mut t = Terminal::new(12, 2);
        t.feed("e\u{301}\u{20dd}x".as_bytes());
        let text = caret_text(t.screen(), 0, 0);
        assert_eq!(text.as_deref(), Some("e\u{301}\u{20dd}"));
        assert_eq!(caret_text(t.screen(), 0, 1), Some("x".to_owned()));
        assert_eq!(columns_before("e\u{301}\u{20dd}x", "e\u{301}\u{20dd}".len()), 1);
        assert_eq!(columns_before("漢\u{301}x", "漢\u{301}".len()), 2);
    }

    #[test]
    fn the_palette_resolves_sixteen_256_and_truecolor_from_the_injected_tokens() {
        let style = styled();
        // Slot 1 is the theme's own red (its four neutral neighbours are tokens, the hues are protocol).
        assert_eq!(style.palette(1, false), style.ansi16[1]);
        // `SGR 1` lifts 0..=7 to their bright twins, which is the only visible effect bold can have on a
        // host with one mono face.
        assert_eq!(style.palette(1, true), style.ansi16[9]);
        assert_ne!(style.palette(9, false), style.ansi16[1]);
        // The 6x6x6 cube and the grey ramp are computed, not tabled.
        assert_eq!(xterm_256(16), Color32::from_rgb(0, 0, 0));
        assert_eq!(xterm_256(231), Color32::from_rgb(255, 255, 255));
        assert_eq!(xterm_256(232), Color32::from_rgb(8, 8, 8));
        assert_eq!(xterm_256(255), Color32::from_rgb(238, 238, 238));
        // Truecolor bypasses the palette entirely, and each channel is independent.
        assert_eq!(
            style.color(ColorWord::rgb(1, 2, 3), style.fg, true),
            Color32::from_rgb(1, 2, 3)
        );
        // A default word answers the role's default, which is how `SGR 39`/`49` paint.
        assert_eq!(style.color(ColorWord::DEFAULT, style.fg, false), style.fg);
        assert_eq!(style.color(ColorWord::DEFAULT, style.bg, false), style.bg);
    }

    #[test]
    fn the_style_reads_its_colours_from_the_theme_tokens() {
        // No hardcoded hex is allowed here, so the assertion is against the theme module itself: if somebody
        // pastes a literal into `from_tokens`, this fails.
        let s = Style::from_tokens(true);
        assert_eq!(s.bg, crate::theme::TERM_BG.color(true));
        assert_eq!(s.fg, crate::theme::TERM_FG.color(true));
        assert_eq!(s.ansi16[0], crate::theme::TERM_BG.color(true));
        assert_eq!(s.ansi16[15], crate::theme::TERM_FG.color(true));
        assert_eq!(s.ansi16[7], crate::theme::TERM_INK.color(true));
        assert_eq!(s.ansi16[8], crate::theme::TERM_BORDER.color(true));
        assert_eq!(s.cursor, crate::theme::TERM_FOCUS.color(true));
        // The terminal ground is the same in both themes by measurement, so the switch must not move it.
        assert_eq!(s.bg, Style::from_tokens(false).bg);
        assert_eq!(s.fg, Style::from_tokens(false).fg);
    }

    #[test]
    fn a_frame_after_scrolling_back_hides_the_caret_and_reports_the_older_rows() {
        let mut t = Terminal::new(20, 3);
        for i in 0..8 {
            t.feed(format!("line{i}\r\n").as_bytes());
        }
        t.screen_mut().set_scroll_top(2);
        let r = one_frame(&t, &styled());
        assert_eq!(r.cursor_rect, None, "a scrolled-back pane must not claim a caret");
        assert_eq!(r.grid.top_row, t.screen().view_base());
        assert_eq!(
            r.grid.top_row,
            t.screen().max_scroll() - 2,
            "the grid must map points against the scrolled view, not the live buffer"
        );
        // And the rows it reports are the ones a click will select.
        assert_eq!(
            r.cell_at(r.grid.rect_of(0, 0, 1).center()).map(|c| c.row),
            Some(t.screen().view_base())
        );
    }

    #[test]
    fn a_selected_rectangle_copies_the_text_the_grid_drew() {
        let mut t = Terminal::new(12, 3);
        t.feed(b"alpha\r\nbeta\r\ngamma");
        let r = one_frame(&t, &styled());
        let sel = Selection {
            anchor: FlatCell { row: 0, col: 1 },
            head: FlatCell { row: 2, col: 3 },
        };
        assert_eq!(r.selected_text(t.screen(), &sel), "lpha\nbeta\ngamm");
        // The highlight is painted from data alone — no pointer, no widget — so a frame with a selection must
        // emit strictly more shapes than the same frame without one. Counting the shapes is the only honest
        // way to assert "it drew something" without an image to compare against.
        let style = styled();
        let bare = shapes_of(&t, &style, None);
        let lit = shapes_of(&t, &style, Some(&sel));
        assert!(
            lit > bare,
            "paint_selection emitted nothing: {bare} shapes with no selection, {lit} with one"
        );
    }

    /// The number of shapes one frame emits, optionally with a selection highlighted.
    fn shapes_of(term: &Terminal, style: &Style, sel: Option<&Selection>) -> usize {
        let ctx = egui::Context::default();
        let out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let r = render(ui, term.screen(), style);
            if let Some(s) = sel {
                paint_selection(ui, term.screen(), style, &r.grid, s);
            }
        });
        let n = out.shapes.len();
        out.drop_without_applying_deltas();
        n
    }
}
