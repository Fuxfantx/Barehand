use alloc::sync::Arc;

use emath::TSTransform;

use crate::{
    Context, CursorIcon, Event, Galley, Id, LayerId, Plugin, PointerButton, Pos2, Rect, Response, Ui, UiKind,
    ViewportIdMap, layers::ShapeIdx, text::CCursor, text_selection::CCursorRange,
};

use super::{
    motion,
    text_cursor_state::{SelectGranularity, cursor_rect, extend_granular_select, select_unit_at},
    visuals::{
        RowVertexIndices, label_selection_bands, paint_selection_bands, row_at_y,
        selection_clips as target_clips,
    },
};

/// Input is hit-tested against the *previous* pass. Keep its visible text
/// geometry for exactly as long as egui keeps the corresponding widget rects.
/// No history or painted meshes are copied into the input index.
#[derive(Clone, Debug)]
struct LabelHit {
    id: Id,
    layer: LayerId,
    scroll: Option<Id>,
    rect: Rect,
    global_from_galley: TSTransform,
    galley: Arc<Galley>,
    multi: bool,
}

fn scroll_parent(ui: &Ui) -> Option<Id> {
    ui.stack()
        .iter()
        .find(|n| n.kind() == Some(UiKind::ScrollArea))
        .map(|n| n.unique_id)
}

impl LabelHit {
    fn at(&self, pos: Pos2) -> CCursor {
        self.galley
            .cursor_from_pos((self.global_from_galley.inverse() * pos).to_vec2())
    }

    fn cursor(&self, ccursor: CCursor) -> WidgetTextCursor {
        WidgetTextCursor {
            widget_id: self.id,
            ccursor,
            pos: self.global_from_galley * self.galley.pos_from_cursor(ccursor).center(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct WidgetTextCursor {
    widget_id: Id,
    ccursor: CCursor,
    pos: Pos2,
}

#[derive(Clone, Copy, Debug)]
struct CurrentSelection {
    layer_id: LayerId,
    scroll: Option<Id>,
    multi: bool,
    primary: WidgetTextCursor,
    secondary: WidgetTextCursor,
    // Both ends of the original word/line, or the same caret twice for a
    // character drag. The fixed end can switch when crossing the anchor.
    anchor: [WidgetTextCursor; 2],
    unit: SelectGranularity,
}

impl CurrentSelection {
    fn start(hit: &LabelHit, pos: Pos2, unit: SelectGranularity) -> Self {
        let anchor = select_unit_at(unit, hit.galley.text(), hit.at(pos))
            .sorted_cursors()
            .map(|c| hit.cursor(c));
        Self {
            layer_id: hit.layer,
            scroll: hit.scroll,
            multi: hit.multi,
            primary: anchor[1],
            secondary: anchor[0],
            anchor,
            unit,
        }
    }

    fn accepts(&self, hit: &LabelHit) -> bool {
        hit.layer == self.layer_id
            && hit.scroll == self.scroll
            && (hit.id == self.secondary.widget_id || (self.multi && hit.multi))
    }

    fn is_empty(&self) -> bool {
        self.primary.widget_id == self.secondary.widget_id && self.primary.ccursor == self.secondary.ccursor
    }

    fn extend(&mut self, hit: &LabelHit, pos: Pos2) {
        let [start, end] = self.anchor;
        let cursor = hit.at(pos);
        if hit.id == start.widget_id {
            let range = extend_granular_select(
                self.unit,
                CCursorRange::two(start.ccursor, end.ccursor),
                hit.galley.text(),
                cursor,
            );
            self.primary = hit.cursor(range.primary);
            self.secondary = hit.cursor(range.secondary);
        } else {
            let unit = select_unit_at(self.unit, hit.galley.text(), cursor).sorted_cursors();
            let after =
                hit.rect.top() > start.pos.y || (hit.rect.bottom() >= start.pos.y && hit.rect.center().x > start.pos.x);
            self.secondary = if after { start } else { end };
            self.primary = hit.cursor(unit[usize::from(after)]);
        }
    }
}

/// Handles text selection in labels (NOT in [`crate::TextEdit`]s).
/// Each viewport has its own state because viewports render in separate passes.
#[derive(Clone, Debug, Default)]
pub struct LabelSelectionState {
    states: ViewportIdMap<ViewportLabelSelectionState>,
}

#[derive(Clone, Debug, Default)]
struct ViewportLabelSelectionState {
    selection: Option<CurrentSelection>,
    labels: Vec<LabelHit>,
    prepared: bool,
    is_dragging: bool,
    has_reached_primary: bool,
    has_reached_secondary: bool,
    // Exact highlight geometry for context menus and native drag-out.
    previous_rects: Vec<(Id, Rect)>,
    rects: Vec<(Id, Rect)>,
    text_to_copy: String,
    last_copied_galley_rect: Option<Rect>,
    selection_is_dirty: bool,
    report_selection: bool,
    force_copy: bool,
    preserve_selection: bool,
    hold_selection: bool,
    painted_selections: Vec<(ShapeIdx, Vec<RowVertexIndices>)>,
}

impl Plugin for LabelSelectionState {
    fn debug_name(&self) -> &'static str {
        "LabelSelectionState"
    }

    fn on_begin_pass(&mut self, ui: &mut Ui) {
        let state = self.states.entry(ui.ctx().viewport_id()).or_default();
        let _ = motion::text_selection_owner(ui.ctx());
        std::mem::swap(&mut state.previous_rects, &mut state.rects);
        state.rects.clear();
        state.prepared = false;
        state.has_reached_primary = false;
        state.has_reached_secondary = false;
        state.text_to_copy.clear();
        state.last_copied_galley_rect = None;
        state.painted_selections.clear();
        state.report_selection = std::mem::take(&mut state.force_copy);
    }

    fn on_end_pass(&mut self, ui: &mut Ui) {
        let id = ui.ctx().viewport_id();
        let state = self.states.entry(id).or_default();
        state.on_end_pass(ui);
        if state.selection.is_none() && state.labels.is_empty() {
            self.states.remove(&id);
        }
    }
}

impl LabelSelectionState {
    /// Is there a label text selection in any viewport?
    pub fn has_selection(&self) -> bool {
        self.states.values().any(|s| s.selection.is_some())
    }

    /// Clear the selection without discarding the last frame's hit targets.
    pub fn clear_selection(&mut self) {
        for state in self.states.values_mut() {
            state.selection = None;
            state.is_dragging = false;
            state.hold_selection = false;
            state.selection_is_dirty = false;
            state.previous_rects.clear();
            state.rects.clear();
            state.text_to_copy.clear();
        }
    }

    /// Text materialized by the current label pass (before end-of-pass delivery).
    pub fn selected_text(&self) -> Option<String> {
        self.states
            .values()
            .find(|s| s.has_reached_primary && s.has_reached_secondary && !s.text_to_copy.is_empty())
            .map(|state| state.text_to_copy.clone())
    }

    /// Materialize the current text for a menu or drag, without simulating Ctrl+C.
    pub fn request_copy(&mut self) {
        for state in self.states.values_mut() {
            // A request between passes needs carrying over to the next one.
            // A request before layout is served in this pass alone.
            state.force_copy = state.prepared;
            state.report_selection = true;
            state.preserve_selection = true;
        }
    }

    /// Keep the highlight while pressing or dragging inside it.
    pub fn hold_selection(&mut self, hold: bool) {
        for state in self.states.values_mut() {
            state.hold_selection = hold;
        }
    }

    /// Union of the highlighted rows, in screen coordinates.
    pub fn selection_bbox(&self) -> Rect {
        self.states
            .values()
            .flat_map(|s| s.previous_rects.iter().chain(&s.rects))
            .fold(Rect::NOTHING, |bbox, (_, rect)| bbox.union(*rect))
    }

    /// Exact highlighted glyph runs, not the bounding box of the paragraph.
    pub fn selection_contains(&self, pos: Pos2) -> bool {
        self.states
            .values()
            .any(|s| s.previous_rects.iter().chain(&s.rects).any(|(_, r)| r.contains(pos)))
    }

    /// Is the last pass's highlighted run still the topmost clickable widget?
    pub fn selection_hit(&self, ctx: &Context, button: PointerButton, pos: Pos2) -> bool {
        let Some(state) = self.states.get(&ctx.viewport_id()) else {
            return false;
        };
        let Some(hit) = ctx.input(|i| i.pointer.press_target(button)) else {
            return false;
        };
        state.previous_rects.iter().any(|(id, r)| *id == hit && r.contains(pos))
    }

    /// The endpoint span in the previous layout, including a pressed caret.
    /// Unlike the menu hit rectangles this survives scrolling out of view.
    pub fn layout_span(&mut self, ui: &Ui) -> Rect {
        let Some(state) = self.states.get_mut(&ui.ctx().viewport_id()) else {
            return Rect::NOTHING;
        };
        state.prepare(ui);
        let Some(s) = state.selection else { return Rect::NOTHING };
        if s.layer_id != ui.layer_id() || s.scroll != scroll_parent(ui) {
            return Rect::NOTHING;
        }
        let span = Rect::from_two_pos(s.primary.pos, s.secondary.pos).expand(1.0);
        Rect::from_x_y_ranges(ui.clip_rect().x_range(), span.y_range())
    }

    /// Handle selection and paint a label or similar widget.
    pub fn label_text_selection(
        ui: &Ui,
        response: &Response,
        galley_pos: Pos2,
        mut galley: Arc<Galley>,
        fallback_color: epaint::Color32,
        underline: epaint::Stroke,
    ) {
        let plugin = ui.ctx().plugin::<Self>();
        let mut plugin = plugin.lock();
        let state = plugin.states.entry(ui.ctx().viewport_id()).or_default();
        state.prepare(ui);
        let global = ui.ctx().layer_transform_to_global(ui.layer_id()).unwrap_or_default();
        let transform = global * TSTransform::from_translation(galley_pos.to_vec2());
        let visible = ui.is_rect_visible(response.rect);
        if visible && response.enabled() {
            state.labels.push(LabelHit {
                id: response.id,
                layer: response.layer_id,
                scroll: scroll_parent(ui),
                rect: global * response.interact_rect,
                global_from_galley: transform,
                galley: galley.clone(),
                multi: ui.style().interaction.multi_widget_text_select,
            });
        }
        let range = state.range_for(ui, response, transform, &galley);
        if !visible {
            return;
        }
        if response.hovered() {
            ui.set_cursor_icon(CursorIcon::Text);
        }
        // Keep a glyph-only galley: cloning after the wash is appended would
        // composite a second translucent fill on top of the selected rows.
        let text_galley = galley.clone();
        let (indices, clips) = state.paint(ui, response, transform, &mut galley, range);
        let shape_idx = ui
            .painter()
            .add(epaint::TextShape::new(galley_pos, galley, fallback_color).with_underline(underline));
        for clip in clips {
            let painter = ui
                .painter()
                .with_clip_rect(clip.translate(galley_pos.to_vec2()).expand(1.0));
            painter
                .add(epaint::TextShape::new(galley_pos, text_galley.clone(), fallback_color).with_underline(underline));
        }
        if !indices.is_empty() {
            state.painted_selections.push((shape_idx, indices));
        }
    }
}

impl ViewportLabelSelectionState {
    /// Resolve both ends before visiting *any* label. Input may contain a
    /// press, several moves, release and post-release hover in the same pass.
    /// Defer until layout so the host can first reserve a native drag or menu.
    fn prepare(&mut self, ui: &Ui) {
        if self.prepared {
            return;
        }
        self.prepared = true;
        let ctx = ui.ctx();
        let (press, endpoint, down, touch) = ui.input(|i| {
            let down = i.pointer.primary_down();
            let endpoint = if down {
                i.pointer.interact_pos()
            } else {
                i.pointer_button_event(PointerButton::Primary, false).map(|(p, _)| p)
            };
            (
                i.pointer_button_event(PointerButton::Primary, true),
                endpoint,
                down,
                i.pointer.primary_pressed() && i.primary_press_is_touch(),
            )
        });
        if ctx.current_pass_index() == 0 && !self.hold_selection && !self.preserve_selection {
            if let Some((pos, modifiers)) = press {
                let hit = ctx
                    .input(|i| i.pointer.press_target(PointerButton::Primary))
                    .filter(|_| !touch)
                    .and_then(|id| self.labels.iter().find(|h| h.id == id));
                self.is_dragging = hit.is_some();
                self.selection = hit.map(|hit| {
                    let unit = SelectGranularity::of_press(ui);
                    if modifiers.shift
                        && let Some(mut old) = self.selection.filter(|s| s.accepts(hit))
                    {
                        old.unit = unit;
                        old.extend(hit, pos);
                        old
                    } else {
                        CurrentSelection::start(hit, pos, unit)
                    }
                });
            }
            if self.is_dragging
                && let Some(s) = &mut self.selection
                && let Some(end) = endpoint
            {
                // Once captured, let a drag travel through inter-line space or
                // beyond the column edge. Never jump into a neighboring pane.
                if let Some(hit) = self.labels.iter().rev().filter(|h| s.accepts(h)).min_by(|a, b| {
                    a.rect
                        .distance_sq_to_pos(end)
                        .total_cmp(&b.rect.distance_sq_to_pos(end))
                }) {
                    s.extend(hit, end);
                }
                self.selection_is_dirty = true;
            }
        }
        self.labels.clear();
        let claim = if self.is_dragging {
            motion::SelectionClaim::Active
        } else {
            motion::SelectionClaim::Passive
        };
        if self.selection.is_some() && !motion::claim_text_selection(ctx, motion::label_selection_claim_id(ctx), claim)
        {
            self.selection = None;
        }
        self.is_dragging &= down && self.selection.is_some();
        self.report_selection |= self.selection_is_dirty && !down;
    }

    /// Visit in document order, independently of the direction of the drag.
    /// Only the two endpoint labels need cursor-to-screen conversions.
    fn range_for(
        &mut self,
        ui: &Ui,
        response: &Response,
        transform: TSTransform,
        galley: &Galley,
    ) -> Option<CCursorRange> {
        let s = self.selection.as_mut()?;
        if s.layer_id != response.layer_id || s.scroll != scroll_parent(ui) {
            return None;
        }
        let primary = response.id == s.primary.widget_id;
        let secondary = response.id == s.secondary.widget_id;
        if !primary && !secondary && self.has_reached_primary == self.has_reached_secondary {
            return None;
        }
        let start = galley.begin();
        let end = galley.end();
        let mut range = CCursorRange {
            primary: if primary {
                s.primary.ccursor
            } else if self.has_reached_primary {
                start
            } else {
                end
            },
            secondary: if secondary {
                s.secondary.ccursor
            } else if self.has_reached_secondary {
                start
            } else {
                end
            },
            h_pos: None,
        };
        if primary && process_selection_key_events(ui.ctx(), galley, response.id, &mut range) {
            s.primary.ccursor = range.primary;
            if secondary {
                s.secondary.ccursor = range.secondary;
            }
            s.anchor = [s.secondary; 2];
            s.unit = SelectGranularity::Char;
            self.selection_is_dirty = true;
            if !ui.clip_rect().contains_rect(response.rect) {
                ui.scroll_to_rect(
                    transform * cursor_rect(galley, &range.primary, estimate_row_height(galley)),
                    None,
                );
            }
        }
        if primary {
            s.primary.pos = transform * galley.pos_from_cursor(s.primary.ccursor).center();
            self.has_reached_primary = true;
        }
        if secondary {
            s.secondary.pos = transform * galley.pos_from_cursor(s.secondary.ccursor).center();
            for anchor in &mut s.anchor {
                anchor.pos = transform * galley.pos_from_cursor(anchor.ccursor).center();
            }
            self.has_reached_secondary = true;
        }
        if !range.is_empty() && (self.report_selection || got_copy_event(ui.ctx())) {
            self.copy_text(
                transform * Rect::from_min_size(Pos2::ZERO, galley.size()),
                galley,
                &range,
            );
        }
        Some(range)
    }

    fn copy_text(&mut self, rect: Rect, galley: &Galley, range: &CCursorRange) {
        // Selecting an elided label in full also copies its hidden suffix.
        let text = if range.contains(CCursorRange::select_all(galley)) {
            galley.text()
        } else {
            range.slice_str(galley)
        };
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.last_copied_galley_rect {
            if last.bottom() <= rect.top() {
                self.text_to_copy.push('\n');
                if estimate_row_height(galley) * 0.5 < rect.top() - last.bottom() {
                    self.text_to_copy.push('\n');
                }
            } else if !self.text_to_copy.ends_with(char::is_whitespace)
                && !text.starts_with(|c: char| c.is_whitespace() || c.is_ascii_punctuation())
            {
                self.text_to_copy.push(' ');
            }
        }
        self.text_to_copy.push_str(text);
        self.last_copied_galley_rect = Some(rect);
    }

    fn paint(
        &mut self,
        ui: &Ui,
        response: &Response,
        transform: TSTransform,
        galley: &mut Arc<Galley>,
        range: Option<CCursorRange>,
    ) -> (Vec<RowVertexIndices>, Vec<Rect>) {
        let ctx = ui.ctx();
        let id = response.id;
        let mut indices = Vec::new();
        let mut clips = Vec::new();
        if motion::text_selection_owner(ctx).is_none_or(|owner| owner == motion::label_selection_claim_id(ctx)) {
            let collapse = motion::selection_press_origin(ctx)
                .or_else(|| motion::selection_collapse_origin(ctx))
                .map(|p| transform.inverse() * p);
            let pointer_row = if self.is_dragging && response.contains_pointer() {
                ui.input(|i| i.pointer.latest_pos())
                    .and_then(|p| row_at_y(galley, (transform.inverse() * p).y))
            } else {
                None
            };
            let target = range.map(|r| label_selection_bands(galley, &r)).unwrap_or_default();
            let anchor = range.filter(|r| !r.is_empty()).map(|r| r.secondary);
            let painted = motion::animate_selection(ctx, id, galley, anchor, &target, collapse);
            let settled = painted.as_ref() == target.as_slice();
            let visible = ctx.layer_transform_to_global(response.layer_id).unwrap_or_default() * ui.clip_rect();
            for clip in target_clips(&target) {
                let rect = (transform * clip).intersect(visible);
                if rect.is_positive() {
                    self.rects.push((id, rect));
                }
                if !painted.is_empty() {
                    clips.push(clip);
                }
            }
            if !painted.is_empty() {
                let animated =
                    paint_selection_bands(galley, ui.visuals(), painted.as_ref(), pointer_row, Some(&mut indices));
                if !settled {
                    clips.extend(animated);
                }
            }
        } else {
            motion::clear_selection(ctx, id);
        }
        super::accesskit_text::update_accesskit_for_text_widget(ctx, id, range, transform, galley);
        (indices, clips)
    }

    fn on_end_pass(&mut self, ui: &Ui) {
        if !self.prepared {
            self.labels.clear();
        }
        if self.is_dragging {
            ui.set_cursor_icon(CursorIcon::Text);
        }
        let preserve = std::mem::take(&mut self.preserve_selection) || self.hold_selection;
        let complete = self.has_reached_primary && self.has_reached_secondary;
        if !complete {
            // A disappearing endpoint must not turn a partial range into a copy.
            self.text_to_copy.clear();
            if !preserve && let Some(selection) = self.selection.take() {
                ui.graphics_mut(|layers| {
                    if let Some(list) = layers.get_mut(selection.layer_id) {
                        for (idx, rows) in self.painted_selections.drain(..) {
                            list.mutate_shape(idx, |shape| {
                                let epaint::Shape::Text(text) = &mut shape.shape else {
                                    return;
                                };
                                let galley = Arc::make_mut(&mut text.galley);
                                for row in rows {
                                    let Some(placed) = galley.rows.get_mut(row.row) else {
                                        continue;
                                    };
                                    let mesh = &mut Arc::make_mut(&mut placed.row).visuals.mesh;
                                    for v in row.vertex_indices {
                                        if let Some(vertex) = mesh.vertices.get_mut(v as usize) {
                                            vertex.color = epaint::Color32::TRANSPARENT;
                                        }
                                    }
                                }
                            });
                        }
                    }
                });
            }
        }
        if !preserve && ui.input(|i| i.key_pressed(crate::Key::Escape)) {
            self.selection = None;
            motion::forget_selection_collapse_origin(ui.ctx());
        }
        if self.selection.is_none() {
            self.is_dragging = false;
            self.rects.clear();
            motion::release_text_selection(ui.ctx(), motion::label_selection_claim_id(ui.ctx()));
        } else if !self.hold_selection && self.selection.is_some_and(|s| !s.is_empty()) {
            motion::forget_selection_collapse_origin(ui.ctx());
        }
        if self.report_selection {
            self.selection_is_dirty = false;
            if !self.text_to_copy.is_empty() {
                ui.ctx()
                    .send_cmd(crate::OutputCommand::TextSelectionSettled(self.text_to_copy.clone()));
            }
        }
        if !self.text_to_copy.is_empty() && got_copy_event(ui.ctx()) {
            ui.copy_text(core::mem::take(&mut self.text_to_copy));
        }
    }
}

fn got_copy_event(ctx: &Context) -> bool {
    ctx.input(|i| i.events.iter().any(|e| matches!(e, Event::Copy | Event::Cut)))
}

fn process_selection_key_events(ctx: &Context, galley: &Galley, widget_id: Id, range: &mut CCursorRange) -> bool {
    let os = ctx.os();
    ctx.input(|i| {
        let mut changed = false;
        for event in &i.events {
            changed |= range.on_event(os, event, galley, widget_id);
        }
        changed
    })
}

fn estimate_row_height(galley: &Galley) -> f32 {
    galley.rows.first().map_or(galley.size().y, |row| row.height())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RawInput, ViewportId, ViewportInfo};

    fn child_viewport_input(viewport_id: ViewportId) -> RawInput {
        let mut input = RawInput {
            viewport_id,
            ..Default::default()
        };
        input.viewports.insert(
            viewport_id,
            ViewportInfo {
                parent: Some(ViewportId::ROOT),
                ..Default::default()
            },
        );
        input
    }

    fn test_selection() -> CurrentSelection {
        let cursor = WidgetTextCursor {
            widget_id: Id::unique("selected_label"),
            ccursor: CCursor::default(),
            pos: Pos2::ZERO,
        };
        CurrentSelection {
            layer_id: LayerId::background(),
            primary: cursor,
            secondary: cursor,
            scroll: None,
            multi: true,
            anchor: [cursor; 2],
            unit: SelectGranularity::Char,
        }
    }

    #[test]
    fn viewport_passes_only_clean_up_their_own_label_selection() {
        let ctx = Context::default();
        let child_viewport_id = ViewportId::from_hash_of("child_viewport");
        let plugin = ctx.plugin::<LabelSelectionState>();
        plugin.lock().states.entry(child_viewport_id).or_default().selection = Some(test_selection());
        let output = ctx.run_ui(RawInput::default(), |_| {});
        assert!(
            plugin
                .lock()
                .states
                .get(&child_viewport_id)
                .is_some_and(|s| s.selection.is_some()),
            "a pass in another viewport must not clear the child viewport selection"
        );
        output.drop_without_applying_deltas();
        let output = ctx.run_ui(child_viewport_input(child_viewport_id), |_| {});
        assert!(
            !plugin.lock().has_selection(),
            "the selection must be cleared when its labels disappear from the same viewport"
        );
        output.drop_without_applying_deltas();
    }
}
