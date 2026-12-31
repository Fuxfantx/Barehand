//! A galley that participates in egui's cross-widget label selection.
//!
//! Markdown and the transcript lay out their own galleys. Painting them with
//! `Painter::galley` makes them look right but leaves them unselectable, so both
//! places route text through this helper instead. It deliberately does not
//! reuse `Label::new(text)`: passing the finished galley keeps the exact layout,
//! syntax colours and math placeholders.

use std::ops::Range;
use std::sync::Arc;

use egui::{Context, CursorIcon, Galley, Id, Label, LayerId, Pos2, Rect, Response, Ui, UiBuilder};

/// The viewport and the selection can be thousands of pages apart. Never
/// visit the intervening history just to keep a settled selection copyable.
#[derive(Clone, Copy)]
pub(super) struct LayoutBands(pub Rect, pub Rect);

impl LayoutBands {
    pub fn new(ui: &Ui) -> Self {
        let clip = ui.clip_rect().expand(128.0);
        let selected = ui.selection_rect().expand(128.0);
        if !selected.is_positive() || selected.intersects(clip) {
            Self(clip.union(selected), Rect::NOTHING)
        } else if selected.top() < clip.top() {
            Self(selected, clip)
        } else {
            Self(clip, selected)
        }
    }

    pub fn overlaps(self, top: f32, height: f32) -> bool {
        let inside = |r: Rect| top <= r.bottom() && top + height >= r.top();
        inside(self.0) || inside(self.1)
    }

    pub fn lines(self, rows: &[WrappedLine], origin: f32) -> impl Iterator<Item = usize> + use<> {
        let first = visible_lines(rows, origin, self.0);
        let second = visible_lines(rows, origin, self.1);
        let start = second.start.max(first.end);
        first.chain(start..second.end)
    }
}

/// Geometry shared by command output and Markdown fences. Retain byte
/// offsets and cumulative bottoms, never a mesh for each off-screen line.
pub(super) struct WrappedLine {
    pub start: usize,
    pub bottom: f32,
}

pub(super) fn measure_lines(
    rows: &mut Vec<WrappedLine>,
    text: &str,
    count: usize,
    mut height: impl FnMut(usize, &str) -> f32,
) {
    if rows.len() > count {
        // A shorter replacement need not be a prefix. Truncation alone would
        // leave byte offsets and heights from the old text in every retained row.
        rows.clear();
    }
    if rows.len() == count {
        return;
    }
    // Retain the settled prefix. Restart one row back at a known byte boundary.
    let mut start = rows.pop().map_or(0, |last| last.start);
    let mut bottom = rows.last().map_or(0.0, |row| row.bottom);
    if start > text.len() || !text.is_char_boundary(start) {
        rows.clear();
        start = 0;
        bottom = 0.0;
    }
    rows.reserve(count - rows.len());
    for line in text[start..].split('\n').take(count - rows.len()) {
        bottom += height(rows.len(), line.strip_suffix('\r').unwrap_or(line));
        rows.push(WrappedLine { start, bottom });
        start += line.len() + 1;
    }
}

fn visible_lines(rows: &[WrappedLine], origin: f32, clip: Rect) -> std::ops::Range<usize> {
    if !clip.is_positive() {
        return 0..0;
    }
    // Every row starts at or below `origin`. A band entirely above the first row has no visible
    // row; without this guard the "row crossing the bottom edge" would include row 0.
    if clip.bottom() <= origin {
        return 0..0;
    }
    // Include wrapped lines crossing either edge even if their first glyph is offscreen.
    let first = rows.partition_point(|row| origin + row.bottom < clip.top());
    let last = rows.partition_point(|row| origin + row.bottom <= clip.bottom());
    first..(last + 1).min(rows.len())
}

pub(super) fn line_top(rows: &[WrappedLine], index: usize) -> f32 {
    if index == 0 { 0.0 } else { rows[index - 1].bottom }
}

/// Include the gutter, trailing space and outside padding in the nearest line's
/// hit box. The galley keeps its own origin for caret mapping and copying.
pub(super) fn line_cell(body: Rect, rows: &[WrappedLine], origin: f32, index: usize) -> Rect {
    let top = if index == 0 {
        body.top()
    } else {
        origin + rows[index - 1].bottom
    };
    let bottom = if index + 1 == rows.len() {
        body.bottom()
    } else {
        origin + rows[index].bottom
    };
    body.with_min_y(top).with_max_y(bottom)
}

/// The label's hit box intentionally spans the whole text column so a drag can start in the
/// whitespace beside a line. Only the glyphs themselves should show the text-selection pointer,
/// though: over the blank part of that box the normal arrow is the correct affordance.
pub(super) fn char_at_pointer(galley: &Galley, relative: egui::Vec2) -> Option<usize> {
    let mut index = 0;
    for row in &galley.rows {
        let local = relative - row.pos.to_vec2();
        if (0.0..=row.size.y).contains(&local.y) {
            for (column, glyph) in row.glyphs.iter().enumerate() {
                // Test actual advances, not the nearest caret. Leading section space and the
                // blank remainder of a wrapped row must not activate an adjacent link.
                if glyph.advance_width > 0.0 && (glyph.pos.x..=glyph.max_x()).contains(&local.x) {
                    return Some(index + column);
                }
            }
        }
        index += row.char_count_including_newline().0;
    }
    None
}

/// Paint `galley` at `rect` and return its selectable response.
pub fn galley(ui: &mut Ui, rect: Rect, galley: Arc<Galley>) -> Response {
    let cell = Rect::from_min_size(rect.min, rect.size().max(galley.size()));
    galley_in_cell(ui, cell, rect.min, galley)
}

pub(super) fn galley_in_cell(ui: &mut Ui, cell: Rect, pos: Pos2, galley: Arc<Galley>) -> Response {
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(cell)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            let galley_for_pointer = galley.clone();
            let response = ui.add(Label::new(galley).selectable(true).galley_cell(cell, pos));
            if response.hovered()
                && let Some(pointer) = ui.ctx().pointer_latest_pos()
                && char_at_pointer(&galley_for_pointer, pointer - pos).is_none()
            {
                ui.ctx().set_cursor_icon(CursorIcon::Default);
            }
            response
        },
    )
    .inner
}

/// Paint `galley` at `pos` with its own laid-out size.
pub fn galley_at(ui: &mut Ui, pos: egui::Pos2, text: Arc<Galley>) -> Response {
    let rect = Rect::from_min_size(pos, text.size());
    galley(ui, rect, text)
}

/// Text that is painted around the content (line numbers, timestamps, fold headers) is not part
/// of what find searches. The find overlay otherwise reads every text shape of the target item
/// and would count those matches, shifting the current occurrence and highlighting the wrong
/// text. The conversation records the chrome shapes of each render here while find is open.
#[derive(Clone, Default)]
struct ChromeText {
    active: bool,
    /// Disjoint, ascending `[start, end)` shape ranges per mark on one layer, merged as they
    /// arrive instead of storing one hash entry per chrome shape.
    spans: Vec<(LayerId, Range<usize>)>,
}

fn chrome_id() -> Id {
    Id::unique("barehand-find-chrome-text")
}

/// Start a render's chrome-shape record. Clears the previous frame even when find is closed.
pub(super) fn begin_chrome_frame(ctx: &Context, active: bool) {
    ctx.data_mut(|data| {
        let state = data.get_temp_mut_or_default::<ChromeText>(chrome_id());
        state.active = active;
        state.spans.clear();
    });
}

/// Shape index just before painting a piece of chrome text, or `None` when find is closed.
pub(super) fn chrome_cursor(ui: &Ui) -> Option<usize> {
    let active = ui
        .ctx()
        .data_mut(|data| data.get_temp_mut_or_default::<ChromeText>(chrome_id()).active);
    if !active {
        return None;
    }
    let layer = ui.layer_id();
    Some(
        ui.ctx()
            .graphics_mut(|graphics| graphics.get(layer).map_or(0, |list| list.next_idx().0)),
    )
}

/// Mark every shape added since `from` as chrome text.
pub(super) fn mark_chrome(ui: &Ui, from: Option<usize>) {
    let Some(from) = from else {
        return;
    };
    let layer = ui.layer_id();
    let to = ui
        .ctx()
        .graphics_mut(|graphics| graphics.get(layer).map_or(0, |list| list.next_idx().0));
    if from >= to {
        return;
    }
    ui.ctx().data_mut(|data| {
        let state = data.get_temp_mut_or_default::<ChromeText>(chrome_id());
        if !state.active {
            return;
        }
        let mut span = from..to;
        while let Some((last_layer, last)) = state.spans.last()
            && *last_layer == layer
            && span.start <= last.end
        {
            span.start = span.start.min(last.start);
            span.end = span.end.max(last.end);
            state.spans.pop();
        }
        state.spans.push((layer, span));
    });
}

/// Ascending chrome ranges on `layer` for the current render's frame.
pub(super) fn chrome_ranges(ctx: &Context, layer: LayerId) -> Vec<Range<usize>> {
    ctx.data(|data| {
        data.get_temp_raw(egui::util::id_type_map::RawKey::new::<ChromeText>(chrome_id()))
            .and_then(|value| value.downcast_ref::<ChromeText>())
            .filter(|state| state.active)
            .map(|state| {
                state
                    .spans
                    .iter()
                    .filter(|(span_layer, _)| *span_layer == layer)
                    .map(|(_, range)| range.clone())
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// Whether shape `index` falls in any of the ascending disjoint chrome `ranges`.
pub(super) fn in_chrome_ranges(ranges: &[Range<usize>], index: usize) -> bool {
    let at = ranges.partition_point(|range| range.end <= index);
    ranges
        .get(at)
        .is_some_and(|range| range.start <= index && index < range.end)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clipped_galleys_keep_column_drag_space_without_hitting_neighbours() {
        let ctx = egui::Context::default();
        let column = Rect::from_min_size(Pos2::new(20.0, 30.0), egui::vec2(36.0, 24.0));
        let mut label_id = None;
        for pointer in [column.center(), Pos2::new(column.right() + 12.0, column.center().y)] {
            // Hover is resolved against the previous frame's widget registry.
            for pass in 0..2 {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        events: vec![egui::Event::PointerMoved(pointer)],
                        ..Default::default()
                    },
                    |ui| {
                        let mut child = ui.new_child(UiBuilder::new().max_rect(column));
                        child.set_clip_rect(column);
                        let text = child.painter().layout_no_wrap(
                            "a long unbroken label".into(),
                            egui::FontId::monospace(14.0),
                            egui::Color32::WHITE,
                        );
                        let response = galley(&mut child, column, text);
                        assert_eq!(response.interact_rect, response.rect.intersect(column));
                        if pass == 1 {
                            assert_eq!(response.hovered(), column.contains(pointer));
                        }
                        if let Some(id) = label_id {
                            assert_eq!(response.id, id);
                        }
                        label_id = Some(response.id);
                    },
                );
                output.textures_delta.clear();
            }
        }
        egui::__run_test_ui(|ui| {
            let text = ui
                .painter()
                .layout_no_wrap("short".into(), egui::FontId::monospace(14.0), egui::Color32::WHITE);
            let rect = Rect::from_min_size(Pos2::new(20.0, 30.0), egui::vec2(280.0, text.size().y));
            let response = galley(ui, rect, text);
            assert_eq!(
                response.rect.width(),
                280.0,
                "blank column remains available to start selection"
            );
        });
    }

    #[test]
    fn a_band_above_the_first_row_does_not_include_it() {
        let rows = [
            WrappedLine { start: 0, bottom: 20.0 },
            WrappedLine { start: 4, bottom: 40.0 },
            WrappedLine { start: 8, bottom: 60.0 },
        ];
        let above = LayoutBands(
            Rect::from_min_max(Pos2::new(0.0, -100.0), Pos2::new(100.0, -50.0)),
            Rect::NOTHING,
        );
        assert_eq!(
            above.lines(&rows, 100.0).count(),
            0,
            "no row intersects a band above the code"
        );
        let below = LayoutBands(
            Rect::from_min_max(Pos2::new(0.0, 300.0), Pos2::new(100.0, 400.0)),
            Rect::NOTHING,
        );
        assert_eq!(
            below.lines(&rows, 100.0).count(),
            0,
            "no row intersects a band below the code"
        );
        let crossing = LayoutBands(
            Rect::from_min_max(Pos2::new(0.0, 110.0), Pos2::new(100.0, 130.0)),
            Rect::NOTHING,
        );
        assert_eq!(
            crossing.lines(&rows, 100.0).collect::<Vec<_>>(),
            vec![0, 1],
            "both rows crossing the band edges are included"
        );
    }

    #[test]
    fn chrome_text_is_recorded_only_while_find_is_open() {
        let ctx = egui::Context::default();
        begin_chrome_frame(&ctx, false);
        assert!(
            chrome_ranges(&ctx, LayerId::background()).is_empty(),
            "a closed find must not retain chrome text"
        );
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            begin_chrome_frame(ui.ctx(), true);
            let layer = ui.layer_id();
            ui.painter().add(egui::Shape::Noop);
            let from = chrome_cursor(ui).expect("find is open");
            let text = ui
                .painter()
                .layout_no_wrap("1".to_owned(), egui::FontId::monospace(14.0), egui::Color32::WHITE);
            ui.painter().galley(ui.cursor().min, text, egui::Color32::WHITE);
            mark_chrome(ui, Some(from));
            let ranges = chrome_ranges(ui.ctx(), layer);
            assert!(in_chrome_ranges(&ranges, from));
            assert!(!in_chrome_ranges(&ranges, from - 1));
            assert!(!in_chrome_ranges(&ranges, from + 1));
            mark_chrome(ui, Some(from - 1));
            assert!(in_chrome_ranges(&chrome_ranges(ui.ctx(), layer), from - 1));
            begin_chrome_frame(ui.ctx(), false);
            assert!(chrome_cursor(ui).is_none());
            assert!(
                chrome_ranges(ui.ctx(), layer).is_empty(),
                "a closed find drops the record"
            );
        });
        output.textures_delta.clear();
    }

    #[test]
    fn measure_lines_shrinks_and_recovers_when_a_row_boundary_leaves_the_text() {
        let mut rows = Vec::new();
        measure_lines(
            &mut rows,
            "alpha beta gamma delta\nsecond line\nthird line\nfourth",
            4,
            |_, _| 10.0,
        );
        assert_eq!(rows.len(), 4);
        // Replacement text needs new offsets, not just a shorter row list.
        measure_lines(&mut rows, "one\ntwo", 2, |_, _| 10.0);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].start, 4);
        // A retained row whose byte start fell outside shorter replacement text restarts cleanly.
        rows[1].start = 500;
        measure_lines(&mut rows, "x\ny\nz", 3, |_, _| 10.0);
        assert_eq!(rows.len(), 3);
        assert_eq!((rows[0].start, rows[1].start, rows[2].start), (0, 2, 4));
        assert_eq!(rows[2].bottom, 30.0);
    }

    #[test]
    fn blank_column_is_not_a_text_hit() {
        egui::__run_test_ui(|ui| {
            let text =
                ui.painter()
                    .layout_no_wrap("short".to_owned(), egui::FontId::monospace(14.0), egui::Color32::WHITE);
            let mut job = egui::epaint::text::LayoutJob::default();
            let format = egui::epaint::text::TextFormat::default();
            job.append("left", 0.0, format.clone());
            job.append("right", 18.0, format);
            let gap_text = ui.painter().layout_job(job);
            let row = &gap_text.rows[0];
            let x = (row.glyphs[3].max_x() + row.glyphs[4].pos.x) * 0.5;
            assert_eq!(
                char_at_pointer(&gap_text, row.pos.to_vec2() + egui::vec2(x, row.size.y * 0.5)),
                None
            );
            assert!(char_at_pointer(&text, text.size() * 0.5).is_some());
            assert_eq!(char_at_pointer(&text, egui::vec2(200.0, text.size().y * 0.5)), None);
        });
    }
}
