//! Compact sidebar only. Reordering never writes session metadata or changes history pagination.

use super::*;
use barehand_core::config::SidebarLimits;

pub(super) const PINNED: &str = "pinned";
pub(super) const LOOSE: &str = "conversations";

#[derive(Default)]
pub(super) struct Compact {
    limits: Option<SidebarLimits>,
    pub(super) pinned: Vec<usize>,
    pub(super) loose: Vec<usize>,
    pub(super) projects: Vec<usize>,
    pub(super) sessions: Vec<Vec<usize>>,
}

impl Compact {
    pub(super) fn invalidate(&mut self) {
        self.limits = None;
    }
}

impl SidebarRows {
    /// Reuse the preview until membership, badges, selection or limits change. User recency
    /// decides *which* rows get a slot. New arrivals keep their natural slots, and only the
    /// surviving members of a manually arranged group trade places.
    pub(super) fn prepare_compact(&mut self, limits: SidebarLimits, state: &crate::ui_state::UiState) {
        if self.compact.limits == Some(limits) {
            return;
        }
        let fill = |out: &mut Vec<usize>, key: &str, group: &[SidebarSession], limit, selected| {
            out.clear();
            out.extend(sidebar_history::recent_indices(group.len(), limit, selected));
            let Some(order) = state.sidebar_order.get(key) else {
                return;
            };
            let rank: HashMap<_, _> = order.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
            let mut known: Vec<_> = out
                .iter()
                .filter_map(|&i| Some((*rank.get(group[i].id.as_str())?, i)))
                .collect();
            known.sort_unstable();
            let mut sorted = known.into_iter();
            for i in out.iter_mut() {
                if rank.contains_key(group[*i].id.as_str()) {
                    *i = sorted.next().unwrap().1;
                }
            }
        };
        let compact = &mut self.compact;
        fill(&mut compact.pinned, PINNED, &self.pinned, self.pinned.len(), None);
        fill(
            &mut compact.loose,
            LOOSE,
            &self.loose,
            limits.conversations as usize,
            self.selected_row.filter(|_| self.selected_project.is_none()),
        );
        compact.projects.clear();
        compact.projects.extend(sidebar_history::recent_indices(
            self.projects.len(),
            limits.projects.min(barehand_core::config::SIDEBAR_LIMIT_MAX) as usize,
            self.selected_project,
        ));
        compact.sessions.resize_with(compact.projects.len(), Vec::new);
        for (&i, out) in compact.projects.iter().zip(&mut compact.sessions) {
            fill(
                out,
                &self.projects[i].path,
                &self.project_rows[i],
                limits.sessions as usize,
                self.selected_row.filter(|_| self.selected_project == Some(i)),
            );
        }
        compact.limits = Some(limits);
    }
}

/// A single pointer capture. Slot positions are relative to the group, so scrolling and folding
/// an earlier section cannot fight the easing. No per-row animation entries on idle frames.
pub(super) struct Drag {
    id: Id,
    clock: Id,
    grip: f32,
    pointer: Pos2,
    released: Option<f64>,
    drop: bool,
    seen: bool,
    slots: Vec<(Id, f32, f32)>, // widget, top, extent (including children)
    offsets: Vec<f32>,
}

impl Drag {
    pub(super) fn begin(ctx: &Context, previous: Option<Self>) -> Option<Self> {
        let started = ctx.drag_started_id();
        if previous.is_none() && started.is_none() {
            return None;
        }
        let (pointer, start, down, up, now, focused) = ctx.input(|i| {
            (
                i.pointer.interact_pos(),
                i.pointer.press_origin(),
                i.pointer.primary_down(),
                i.pointer.primary_released(),
                i.time,
                i.focused,
            )
        });
        if !focused {
            return None;
        }
        if let Some(id) = started.filter(|_| down) {
            let rect = ctx.read_response(id)?.rect;
            let press = start?;
            return Some(Self {
                id,
                clock: id.with(("reorder", ctx.cumulative_frame_nr())),
                grip: press.y - rect.top(),
                pointer: pointer?,
                released: None,
                drop: false,
                seen: false,
                slots: Vec::new(),
                offsets: Vec::new(),
            });
        }
        let mut drag = previous?;
        drag.seen = false;
        drag.drop = false;
        if let Some(end) = drag.released {
            return (now - end <= f64::from(motion::SLIDE_SECONDS) && motion::enabled(ctx)).then_some(drag);
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            ctx.stop_dragging();
            drag.released = Some(now);
        } else if up && ctx.drag_stopped_id() == Some(drag.id) {
            drag.pointer = pointer?;
            drag.drop = true;
            drag.released = Some(now);
        } else if down && ctx.dragged_id() == Some(drag.id) {
            drag.pointer = pointer?;
        } else {
            return None;
        }
        Some(drag)
    }

    pub(super) fn finish(self, ctx: &Context, clip: Rect, app: &mut App) {
        if !self.seen {
            return;
        }
        if self.released.is_none() {
            ctx.set_cursor_icon(CursorIcon::Grabbing);
            // Edge scrolling is time-based, not tied to frame rate.
            let y = self.pointer.y;
            let edge = ((y - clip.bottom() + 28.0).max(0.0) - (clip.top() + 28.0 - y).max(0.0)) / 28.0;
            if edge != 0.0 && clip.x_range().contains(self.pointer.x) {
                let dt = ctx.input(|i| i.stable_dt.min(0.05));
                let scroll =
                    (app.sidebar_scroll + edge.clamp(-1.0, 1.0) * dt * 480.0).clamp(0.0, app.sidebar_scroll_max);
                if app.sidebar_scroll != scroll {
                    app.sidebar_scroll = scroll;
                    ctx.request_repaint();
                }
            }
        } else {
            // Keep sampling to remove the lifted plate exactly once at rest, even for a drop on center.
            ctx.request_repaint();
        }
        app.sidebar_drag = Some(self);
    }
}

/// Index and animated offset of the lifted item and its neighbours. Paint the lifted one last
/// on the sidebar's own layer so that it obeys the same clip, drawer transform and opacity.
#[derive(Default)]
pub(super) struct Placement {
    lifted: Option<usize>,
    pub(super) commit: Option<(usize, usize)>,
    offsets: Vec<f32>,
}

impl Placement {
    pub(super) fn new(
        ctx: &Context,
        drag: &mut Option<Drag>,
        top: f32,
        width: std::ops::RangeInclusive<f32>,
        items: impl ExactSizeIterator<Item = (Id, f32)>,
    ) -> Self {
        let Some(drag) = drag.as_mut().filter(|d| !d.seen && items.len() > 1) else {
            return Self::default();
        };
        let mut height = 0.0;
        drag.slots.clear();
        for (id, size) in items {
            drag.slots.push((id, height, size));
            height += size;
        }
        let slots = &drag.slots;
        let Some(from) = slots.iter().position(|&(id, ..)| id == drag.id) else {
            return Self::default();
        };
        drag.seen = true;
        let (_, origin, extent) = slots[from];
        let lifted = (drag.pointer.y - drag.grip - top).clamp(0.0, (height - extent).max(0.0));
        let moving = (drag.released.is_none() || drag.drop) && width.contains(&drag.pointer.x);
        // Remove the source before comparing midpoints. An expanded project can be far taller
        // than the adjacent project header; it must still be possible to move it down one slot.
        let aim = if moving { lifted } else { origin };
        let mut destination = 0.0;
        let mut to = 0;
        for &(id, _, size) in slots {
            if id != drag.id {
                if aim < destination + size * 0.5 {
                    break;
                }
                destination += size;
                to += 1;
            }
        }
        let mut offsets = std::mem::take(&mut drag.offsets);
        offsets.clear();
        for (i, &(id, y, _)) in slots.iter().enumerate() {
            let target = if i == from {
                destination
            } else if from < i && i <= to {
                y - extent
            } else if to <= i && i < from {
                y + extent
            } else {
                y
            };
            let position = if i == from && drag.released.is_none() {
                lifted
            } else {
                motion::travel(
                    ctx,
                    drag.clock.with(id),
                    if i == from { lifted } else { y },
                    target,
                    motion::SLIDE_SECONDS,
                )
            };
            offsets.push(position - y);
        }
        Self {
            lifted: Some(from),
            commit: (drag.drop && from != to).then_some((from, to)),
            offsets,
        }
    }

    pub(super) fn finish(self, drag: &mut Option<Drag>) {
        if let Some(drag) = drag
            && self.lifted.is_some()
        {
            drag.offsets = self.offsets;
        }
    }

    pub(super) fn rows(&self, count: usize) -> impl Iterator<Item = (usize, f32, bool)> + '_ {
        (0..count)
            .filter(|i| Some(*i) != self.lifted)
            .chain(self.lifted)
            .map(|i| {
                (
                    i,
                    self.offsets.get(i).copied().unwrap_or_default(),
                    Some(i) == self.lifted,
                )
            })
    }
}
