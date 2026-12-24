//! A galley that participates in egui's cross-widget label selection.
//!
//! Markdown and the transcript lay out their own galleys. Painting them with
//! `Painter::galley` makes them look right but leaves them unselectable, so both
//! places route text through this helper instead. It deliberately does not
//! reuse `Label::new(text)`: passing the finished galley keeps the exact layout,
//! syntax colours and math placeholders.

use std::sync::Arc;

use egui::{CursorIcon, Galley, Label, Pos2, Rect, Response, Ui, UiBuilder};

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
    rows: &mut Vec<WrappedLine>, text: &str, count: usize, mut height: impl FnMut(usize, &str) -> f32,
) {
    if rows.len() == count { return; }
    // Retain the settled prefix. Restart one row back at a known byte boundary.
    let mut start = rows.pop().map_or(0, |last| last.start);
    let mut bottom = rows.last().map_or(0.0, |row| row.bottom);
    rows.reserve(count - rows.len());
    for line in text[start..].split('\n').take(count - rows.len()) {
        bottom += height(rows.len(), line.strip_suffix('\r').unwrap_or(line));
        rows.push(WrappedLine { start, bottom });
        start += line.len() + 1;
    }
}

fn visible_lines(rows: &[WrappedLine], origin: f32, clip: Rect) -> std::ops::Range<usize> {
    if !clip.is_positive() { return 0..0; }
    // Include wrapped lines crossing either edge even if their first glyph is offscreen.
    let first = rows.partition_point(|row| origin + row.bottom < clip.top());
    let last = rows.partition_point(|row| origin + row.bottom <= clip.bottom());
    first..(last + 1).min(rows.len())
}

pub(super) fn line_top(rows: &[WrappedLine], index: usize) -> f32 {
    if index == 0 { 0.0 } else { rows[index - 1].bottom }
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

fn pointer_is_over_glyphs(rect: Rect, galley: &Galley, pointer: Pos2) -> bool {
    char_at_pointer(galley, pointer - rect.min).is_some()
}

/// Paint `galley` at `rect` and return its selectable response.
pub fn galley(ui: &mut Ui, rect: Rect, galley: Arc<Galley>) -> Response {
    let max_rect = Rect::from_min_size(rect.min, rect.size().max(galley.size()));
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(max_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            let galley_for_pointer = galley.clone();
            let response = ui.add(Label::new(galley).selectable(true).min_width(rect.width()));
            if response.hovered()
                && let Some(pointer) = ui.ctx().pointer_latest_pos()
                && !pointer_is_over_glyphs(rect, galley_for_pointer.as_ref(), pointer)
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
            let rect = Rect::from_min_size(Pos2::new(100.0, 50.0), egui::vec2(300.0, text.size().y));
            assert!(pointer_is_over_glyphs(rect, &text, rect.min + text.size() * 0.5));
            assert!(!pointer_is_over_glyphs(
                rect,
                &text,
                rect.min + egui::vec2(200.0, text.size().y * 0.5)
            ));
        });
    }
}
