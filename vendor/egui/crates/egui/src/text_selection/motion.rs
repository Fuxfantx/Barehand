//! Interruptible motion for text carets and selection highlights.
//!
//! The host opts in by installing [`TextMotion`]; without it nothing animates and no state is
//! retained. Geometry is interpolated here, but hit tests, copying and accessibility keep using
//! the exact target range in the callers.
//!
//! Once a widget has painted a caret or selection, every later target (typing, IME, dragging,
//! wrapping, row-count and origin changes) is reached by interpolating from the geometry that was
//! actually painted last. Only a first appearance with no remembered geometry snaps.

use alloc::borrow::Cow;
use alloc::vec::Vec;

use std::collections::HashMap;

use epaint::text::cursor::CCursor;

use crate::{
    Context, Event, Galley, Id, Key, PointerButton, Pos2, Rect,
    text_selection::visuals::{SelectionBand, collapsed_band, row_edge_positions},
};

const MAX_ENTRIES_PER_KIND: usize = 64;

/// How long the host wants text motion to last. Installed through [`set_text_motion`].
#[derive(Clone, Copy, Debug)]
pub struct TextMotion {
    /// A caret move (including cross-row and long jumps).
    pub caret_seconds: f32,
    /// A selection highlight changing its edges or collapsing.
    pub selection_seconds: f32,
    /// The host's arrival curve, e.g. `barehand_ui::motion::ease`.
    pub ease: fn(f32) -> f32,
}

fn config_id() -> Id {
    Id::unique("barehand-text-motion")
}

fn cache_id() -> Id {
    Id::unique("barehand-text-motion-cache")
}

/// Install or remove the host's text motion. Removing it also drops every pending transition so
/// switching reduced motion off and on again never resumes an old animation.
pub fn set_text_motion(ctx: &Context, motion: Option<TextMotion>) {
    ctx.data_mut(|data| {
        if let Some(motion) = motion {
            data.insert_temp(config_id(), motion);
        } else {
            data.remove::<TextMotion>(config_id());
            data.remove::<MotionCache>(cache_id());
        }
    });
}

pub fn text_motion(ctx: &Context) -> Option<TextMotion> {
    ctx.data(|data| data.get_temp(config_id()))
}

/// Which widget currently owns the one text selection in a viewport.
///
/// Labels share one claim id per viewport (a selection can span several labels); a `TextEdit`
/// claims with its own widget id. The state lives in the context, so a `Label` and a `TextEdit`
/// can both ask without knowing about each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionClaim {
    /// The widget is creating or extending a selection right now.
    Active,
    /// The widget still carries the selection it already owns.
    Passive,
}

#[derive(Clone, Copy, Debug, Default)]
struct SelectionOwnership {
    frame: u64,
    owner: Option<Id>,
    last_owner: Option<Id>,
    generation: u64,
    /// Global pointer position of this frame's primary press (if any).
    press_origin: Option<Pos2>,
    /// Global pointer position of the most recent left click, kept for a label pass that learns
    /// about the deselection only at the end of the click's own pass.
    collapse_origin: Option<Pos2>,
}

fn ownership_id(ctx: &Context) -> Id {
    Id::unique("barehand-text-selection-owner").with(ctx.viewport_id())
}

/// A key that is about to change a focused text edit's selection or replace it with new text.
/// Only then may the selection owner be dropped wholesale; ordinary shortcuts and clicks on a
/// caret must leave the current selection alone.
fn keyboard_selection_gesture(ctx: &Context) -> bool {
    if ctx.memory(|memory| memory.focused().is_none()) {
        return false;
    }
    ctx.input(|input| {
        input.events.iter().any(|event| match event {
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => match key {
                Key::A => modifiers.command,
                Key::ArrowLeft
                | Key::ArrowRight
                | Key::ArrowUp
                | Key::ArrowDown
                | Key::Home
                | Key::End
                | Key::PageUp
                | Key::PageDown => modifiers.shift,
                Key::Backspace | Key::Delete => true,
                _ => false,
            },
            Event::Text(_) | Event::Paste(_) | Event::Cut => true,
            _ => false,
        })
    })
}

/// Refresh the selection ownership for this frame and return it. A primary press records the
/// global press position for the frame's collapse animation, but does not by itself move the
/// owner: a click that only leaves a caret must let the departing highlight collapse toward it.
/// A keyboard selection gesture in a focused text edit does invalidate the old owner immediately.
fn prepare_ownership(ctx: &Context) -> SelectionOwnership {
    let frame = ctx.cumulative_frame_nr();
    let press_origin = ctx.input(|input| {
        input.pointer_button_event(PointerButton::Primary, true).map(|(pos, _)| pos)
    });
    let keyboard = keyboard_selection_gesture(ctx);
    let state_id = ownership_id(ctx);
    ctx.data_mut(|data| {
        let state =
            data.get_temp_mut_or_default::<SelectionOwnership>(state_id);
        if state.frame != frame {
            state.frame = frame;
            state.press_origin = press_origin;
            if let Some(press_origin) = press_origin {
                state.collapse_origin = Some(press_origin);
            }
            if keyboard {
                state.owner = None;
                state.last_owner = None;
                state.generation = state.generation.wrapping_add(1);
                state.collapse_origin = None;
            }
        }
        *state
    })
}

/// Claim the viewport's text selection for `claimant`. An active claim always wins (and makes
/// every previous owner a non-owner); a passive claim only succeeds while the claimant is the
/// owner, or when no one owns the selection and the claimant is the most recent owner. The latter
/// rule stops a widget that was displaced while off-screen from resurrecting its old selection.
pub(crate) fn claim_text_selection(
    ctx: &Context,
    claimant: Id,
    claim: SelectionClaim,
) -> bool {
    let _ = prepare_ownership(ctx);
    let state_id = ownership_id(ctx);
    ctx.data_mut(|data| {
        let state = data.get_temp_mut_or_default::<SelectionOwnership>(state_id);
        match claim {
            SelectionClaim::Active => {
                if state.owner != Some(claimant) {
                    state.generation = state.generation.wrapping_add(1);
                }
                state.owner = Some(claimant);
                state.last_owner = Some(claimant);
                true
            }
            SelectionClaim::Passive => {
                if state.owner == Some(claimant) {
                    true
                } else if state.owner.is_none() && state.last_owner == Some(claimant) {
                    state.owner = Some(claimant);
                    true
                } else {
                    false
                }
            }
        }
    })
}

/// Give up ownership if `claimant` currently holds it. The claimant stays `last_owner`, so its
/// own departing collapse can continue, while a displaced widget cannot claim it back.
pub(crate) fn release_text_selection(ctx: &Context, claimant: Id) {
    let _ = prepare_ownership(ctx);
    let state_id = ownership_id(ctx);
    ctx.data_mut(|data| {
        let state = data.get_temp_mut_or_default::<SelectionOwnership>(state_id);
        if state.owner == Some(claimant) {
            state.owner = None;
        }
    });
}

/// The widget that currently owns the viewport's text selection, if any.
pub(crate) fn text_selection_owner(ctx: &Context) -> Option<Id> {
    prepare_ownership(ctx).owner
}

/// The global pointer position of this frame's primary press, if there was one. This is the
/// left click whose deselection a departing highlight collapses toward, even when the press
/// landed in a different widget.
pub(crate) fn selection_press_origin(ctx: &Context) -> Option<Pos2> {
    prepare_ownership(ctx).press_origin
}

/// The global left click that may still be collapsing a departing selection, including a click
/// whose deselection a label only handled at the end of its pass.
pub(crate) fn selection_collapse_origin(ctx: &Context) -> Option<Pos2> {
    prepare_ownership(ctx).collapse_origin
}

/// A live non-empty selection or Escape supersedes the last left click's collapse direction.
pub(crate) fn forget_selection_collapse_origin(ctx: &Context) {
    let _ = prepare_ownership(ctx);
    let state_id = ownership_id(ctx);
    ctx.data_mut(|data| {
        let state = data.get_temp_mut_or_default::<SelectionOwnership>(state_id);
        state.collapse_origin = None;
    });
}

/// The claim id shared by every label in the current viewport.
pub(crate) fn label_selection_claim_id(ctx: &Context) -> Id {
    Id::unique("barehand-label-text-selection").with(ctx.viewport_id())
}

#[derive(Clone)]
struct SelectionState {
    from: Vec<SelectionBand>,
    to: Vec<SelectionBand>,
    started: f64,
    last_frame: u64,
    exiting: bool,
    /// Galley-space point the departing highlight collapses toward (a left click elsewhere).
    collapse_to: Option<Pos2>,
}

impl SelectionState {
    fn progress(&self, now: f64, motion: TextMotion) -> Option<f32> {
        if self.from == self.to {
            return None;
        }
        let elapsed = (now - self.started).max(0.0) as f32;
        if elapsed >= motion.selection_seconds {
            return None;
        }
        Some((motion.ease)(
            elapsed / motion.selection_seconds.max(f32::EPSILON),
        ))
    }
}

/// Shared clock for caret travel and the single-line window following it.
#[derive(Clone, Copy, Default)]
pub(crate) struct Travel<T> {
    from: T,
    pub(crate) to: T,
    started: f64,
}

impl<T: Copy + PartialEq> Travel<T> {
    pub(crate) fn settled(value: T) -> Self {
        Self {
            from: value,
            to: value,
            started: 0.0,
        }
    }

    fn advance(
        &mut self,
        target: T,
        now: f64,
        motion: TextMotion,
        lerp: impl FnOnce(T, T, f32) -> T,
    ) -> (T, bool) {
        let elapsed = (now - self.started).max(0.0) as f32;
        let current = if self.from != self.to && elapsed < motion.caret_seconds {
            lerp(
                self.from,
                self.to,
                (motion.ease)(elapsed / motion.caret_seconds),
            )
        } else {
            self.from = self.to;
            self.to
        };
        if self.to != target {
            self.from = current;
            self.to = target;
            self.started = now;
        }
        (current, self.from != self.to)
    }
}

impl Travel<f32> {
    pub(crate) fn scroll(&mut self, ctx: &Context, target: f32) -> f32 {
        if self.from == target && self.to == target {
            return target;
        }
        let Some(motion) = text_motion(ctx).filter(|m| m.caret_seconds > 0.0) else {
            *self = Self::settled(target);
            return target;
        };
        let (position, moving) = self.advance(target, ctx.input(|i| i.time), motion, |a, b, t| {
            a + (b - a) * t
        });
        if moving {
            ctx.request_repaint();
        }
        position
    }
}

#[derive(Clone, Copy)]
struct CaretState {
    travel: Travel<Rect>,
    last_frame: u64,
}

#[derive(Clone, Default)]
struct MotionCache {
    selections: HashMap<Id, SelectionState>,
    carets: HashMap<Id, CaretState>,
}

impl MotionCache {
    fn key() -> crate::util::id_type_map::RawKey {
        crate::util::id_type_map::RawKey::new::<Self>(cache_id())
    }

    fn remove(ctx: &Context, remove: impl FnOnce(&mut Self)) {
        ctx.data_mut(|data| {
            let Some(cache) = data
                .get_temp_raw_mut(Self::key())
                .and_then(|v| v.downcast_mut::<Self>())
            else {
                return;
            };
            remove(cache);
            if cache.selections.is_empty() && cache.carets.is_empty() {
                data.remove::<Self>(cache_id());
            }
        });
    }

    fn trim_selections(map: &mut HashMap<Id, SelectionState>) {
        if map.len() >= MAX_ENTRIES_PER_KIND
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, state)| state.last_frame)
                .map(|(id, _)| *id)
        {
            map.remove(&oldest);
        }
    }

    fn trim_carets(map: &mut HashMap<Id, CaretState>) {
        if map.len() >= MAX_ENTRIES_PER_KIND
            && let Some(oldest) = map.iter().min_by_key(|(_, state)| state.last_frame).map(|(id, _)| *id)
        {
            map.remove(&oldest);
        }
    }
}

fn visible(band: &SelectionBand) -> bool {
    band.right - band.left > 0.01 && band.bottom - band.top > 0.5
}

/// Interpolate two row-sorted selection band lists. Rows present on both sides move their edges;
/// a row only the new selection has grows from its left edge; a row only the old selection has
/// shrinks toward its left edge. This also handles changing row counts (wrap changes) and large
/// multi-row selections in one pass.
#[cfg(test)]
pub(crate) fn interpolate_bands(from: &[SelectionBand], to: &[SelectionBand], t: f32) -> Vec<SelectionBand> {
    if from == to {
        return to.to_vec();
    }
    if t <= 0.0 {
        return from.iter().copied().filter(visible).collect();
    }
    if t >= 1.0 {
        return to.iter().copied().filter(visible).collect();
    }
    let mut out = Vec::with_capacity(from.len().max(to.len()));
    let (mut i, mut j) = (0, 0);
    while i < from.len() || j < to.len() {
        let (row, old, new) = match (from.get(i), to.get(j)) {
            (Some(old), Some(new)) if old.row == new.row => {
                i += 1;
                j += 1;
                (old.row, Some(*old), Some(*new))
            }
            (Some(old), Some(new)) if old.row < new.row => {
                i += 1;
                (old.row, Some(*old), None)
            }
            (Some(_), Some(new)) => {
                j += 1;
                (new.row, None, Some(*new))
            }
            (Some(old), None) => {
                i += 1;
                (old.row, Some(*old), None)
            }
            (None, Some(new)) => {
                j += 1;
                (new.row, None, Some(*new))
            }
            (None, None) => break,
        };
        let band = match (old, new) {
            (Some(old), Some(new)) => SelectionBand {
                row,
                left: old.left + (new.left - old.left) * t,
                right: old.right + (new.right - old.right) * t,
                top: old.top + (new.top - old.top) * t,
                bottom: old.bottom + (new.bottom - old.bottom) * t,
            },
            (None, Some(new)) => SelectionBand {
                row,
                left: new.left,
                right: new.left + (new.right - new.left) * t,
                top: new.top,
                bottom: new.bottom,
            },
            (Some(old), None) => SelectionBand {
                row,
                left: old.left,
                right: old.left + (old.right - old.left) * (1.0 - t),
                top: old.top,
                bottom: old.bottom,
            },
            (None, None) => unreachable!("row came from one of the two band lists"),
        };
        if visible(&band) {
            out.push(band);
        }
    }
    out
}

/// The most character boundaries one edge passes through during a single transition. Short
/// per-character drags use every boundary; long jumps and shift selections keep animating over
/// the whole clock instead of snapping or walking dozens of cells in one frame.
const MAX_SELECTION_STEPS: usize = 8;
/// The last fraction of each cell's time is spent resting on its boundary (the "settle").
const CELL_SETTLE_FRACTION: f32 = 0.32;

/// Build the path an edge takes from `from` to `to`, resting on each character boundary between
/// them. Boundaries are sorted in the direction of travel and sampled when there are too many.
fn edge_path(from: f32, to: f32, boundaries: &[f32]) -> Vec<f32> {
    if (to - from).abs() <= 0.01 {
        return alloc::vec![from, to];
    }
    let low = from.min(to);
    let high = from.max(to);
    let mut inner: Vec<f32> = boundaries
        .iter()
        .copied()
        .filter(|x| *x > low + 0.01 && *x < high - 0.01)
        .collect();
    inner.sort_by(f32::total_cmp);
    inner.dedup_by(|a, b| (*a - *b).abs() < 0.01);
    if from > to {
        inner.reverse();
    }
    let max_inner = MAX_SELECTION_STEPS.saturating_sub(1).max(1);
    if inner.len() > max_inner {
        let total = inner.len();
        inner = (1..=max_inner)
            .map(|step| inner[step * total / (max_inner + 1)])
            .collect();
    }
    let mut path = Vec::with_capacity(inner.len() + 2);
    path.push(from);
    path.extend(inner);
    path.push(to);
    path
}

/// Progress along a stepped edge path. Each interval moves quickly and then rests on the next
/// glyph boundary for the last [`CELL_SETTLE_FRACTION`] of its time, so a highlight settles at
/// character cells instead of gliding through them. The movement uses cubic smoothstep, so each
/// cell accelerates and decelerates into its boundary before the dwell.
fn stepped_edge(path: &[f32], t: f32) -> f32 {
    let Some(&first) = path.first() else {
        return 0.0;
    };
    if path.len() < 2 {
        return first;
    }
    let intervals = (path.len() - 1) as f32;
    let scaled = t.clamp(0.0, 1.0) * intervals;
    let index = scaled.floor().min(intervals - 1.0) as usize;
    let local = (scaled - index as f32).clamp(0.0, 1.0);
    let moving = (local / (1.0 - CELL_SETTLE_FRACTION)).clamp(0.0, 1.0);
    let eased = moving * moving * (3.0 - 2.0 * moving);
    path[index] + (path[index + 1] - path[index]) * eased
}

fn stepped_edge_for(
    galley: &Galley,
    row: usize,
    from: f32,
    to: f32,
    left_edge: bool,
    t: f32,
) -> f32 {
    let boundaries = row_edge_positions(galley, row, left_edge);
    let path = edge_path(from, to, &boundaries);
    stepped_edge(&path, t)
}

/// Retracting deselection: every band edge moves directly toward the recorded left-click point,
/// so the departing highlight shrinks straight into the pointer without bending to one side.
fn collapse_bands(from: &[SelectionBand], point: Pos2, t: f32) -> Vec<SelectionBand> {
    let t = t.clamp(0.0, 1.0);
    from.iter()
        .filter_map(|band| {
            let left = band.left + (point.x - band.left) * t;
            let right = band.right + (point.x - band.right) * t;
            let top = band.top + (point.y - band.top) * t;
            let bottom = band.bottom + (point.y - band.bottom) * t;
            let (left, right) = if left <= right {
                (left, right)
            } else {
                (right, left)
            };
            let (top, bottom) = if top <= bottom {
                (top, bottom)
            } else {
                (bottom, top)
            };
            let collapsed = SelectionBand {
                row: band.row,
                left,
                right,
                top,
                bottom,
            };
            visible(&collapsed).then_some(collapsed)
        })
        .collect()
}

/// The animated counterpart of [`interpolate_bands`]: edges step to character boundaries in the
/// current galley and rest briefly on each one, while row appear/disappear rules and vertical
/// travel stay continuous. A collapse with an explicit `collapse_to` point retracts straight
/// toward that point.
pub(crate) fn interpolate_bands_stepped(
    galley: &Galley,
    from: &[SelectionBand],
    to: &[SelectionBand],
    t: f32,
    collapse_to: Option<Pos2>,
) -> Vec<SelectionBand> {
    if from == to {
        return to.to_vec();
    }
    if t <= 0.0 {
        return from.iter().copied().filter(visible).collect();
    }
    if t >= 1.0 {
        return to.iter().copied().filter(visible).collect();
    }
    if to.is_empty()
        && let Some(point) = collapse_to
    {
        return collapse_bands(from, point, t);
    }
    let mut out = Vec::with_capacity(from.len().max(to.len()));
    let (mut i, mut j) = (0, 0);
    while i < from.len() || j < to.len() {
        let (row, old, new) = match (from.get(i), to.get(j)) {
            (Some(old), Some(new)) if old.row == new.row => {
                i += 1;
                j += 1;
                (old.row, Some(*old), Some(*new))
            }
            (Some(old), Some(new)) if old.row < new.row => {
                i += 1;
                (old.row, Some(*old), None)
            }
            (Some(_), Some(new)) => {
                j += 1;
                (new.row, None, Some(*new))
            }
            (Some(old), None) => {
                i += 1;
                (old.row, Some(*old), None)
            }
            (None, Some(new)) => {
                j += 1;
                (new.row, None, Some(*new))
            }
            (None, None) => break,
        };
        let band = match (old, new) {
            (Some(old), Some(new)) => SelectionBand {
                row,
                left: stepped_edge_for(galley, row, old.left, new.left, true, t),
                right: stepped_edge_for(galley, row, old.right, new.right, false, t),
                top: old.top + (new.top - old.top) * t,
                bottom: old.bottom + (new.bottom - old.bottom) * t,
            },
            (None, Some(new)) => SelectionBand {
                row,
                left: new.left,
                right: stepped_edge_for(galley, row, new.left, new.right, false, t),
                top: new.top,
                bottom: new.bottom,
            },
            (Some(old), None) => SelectionBand {
                row,
                left: old.left,
                right: stepped_edge_for(galley, row, old.right, old.left, false, t),
                top: old.top,
                bottom: old.bottom,
            },
            (None, None) => unreachable!("row came from one of the two band lists"),
        };
        if visible(&band) {
            out.push(band);
        }
    }
    out
}

fn lerp_rect(from: Rect, to: Rect, t: f32) -> Rect {
    Rect::from_min_max(from.min.lerp(to.min, t), from.max.lerp(to.max, t))
}

/// Drop a widget's selection motion state and let a fresh appearance animate from its anchor.
pub(crate) fn clear_selection(ctx: &Context, id: Id) {
    let id = id.with(ctx.viewport_id());
    MotionCache::remove(ctx, |cache| {
        cache.selections.remove(&id);
    });
}

/// Drop a widget's caret motion state. Call when the caret truly leaves (focus loss, a selection
/// taking over, or the widget leaving the viewport), not while typing or composing.
pub(crate) fn clear_caret(ctx: &Context, id: Id) {
    let id = id.with(ctx.viewport_id());
    MotionCache::remove(ctx, |cache| {
        cache.carets.remove(&id);
    });
}

/// Return the selection bands to paint. `target` is the exact current selection (empty while the
/// selection collapses); hit tests, copy and context menus continue to use it. Whenever this
/// widget has painted a selection before, the returned geometry interpolates from the last
/// painted bands, whatever changed the target (dragging, typing, IME, wrapping or row count).
/// `collapse_to` is the galley-space point a collapse should converge on (the global position of
/// this frame's left click, converted by the caller); it only applies while `target` is empty.
pub(crate) fn animate_selection<'a>(
    ctx: &Context,
    id: Id,
    galley: &Galley,
    anchor: Option<CCursor>,
    target: &'a [SelectionBand],
    collapse_to: Option<Pos2>,
) -> Cow<'a, [SelectionBand]> {
    let raw_id = id;
    let id = id.with(ctx.viewport_id());
    let Some(motion) = text_motion(ctx).filter(|motion| motion.selection_seconds > 0.0) else {
        clear_selection(ctx, raw_id);
        return Cow::Borrowed(target);
    };
    if target.is_empty() && ctx.data(|data| data.get_temp_raw(MotionCache::key()).is_none()) {
        return Cow::Borrowed(target);
    }
    let now = ctx.input(|input| input.time);
    let frame = ctx.cumulative_frame_nr();
    let bands = ctx.data_mut(|data| -> Option<Vec<SelectionBand>> {
        let cache = data.get_temp_mut_or_default::<MotionCache>(cache_id());
        if !cache.selections.contains_key(&id) {
            // First appearance: a selection may enter from its anchor, but there is no earlier
            // painted geometry to interpolate from.
            if target.is_empty() {
                return None;
            }
            let from = anchor
                .and_then(|cursor| collapsed_band(galley, cursor))
                .map(|band| alloc::vec![band])
                .unwrap_or_else(|| target.to_vec());
            let state = SelectionState {
                from,
                to: target.to_vec(),
                started: now,
                last_frame: frame,
                exiting: false,
                collapse_to: None,
            };
            let result = state.progress(now, motion).map(|t| {
                interpolate_bands_stepped(galley, &state.from, &state.to, t, state.collapse_to)
            });
            MotionCache::trim_selections(&mut cache.selections);
            cache.selections.insert(id, state);
            return result;
        }

        let mut remove = false;
        let result = {
            let state = cache.selections.get_mut(&id).expect("selection state was just checked");
            if state.to.as_slice() == target {
                if state.exiting {
                    match state.progress(now, motion) {
                        Some(t) => Some(interpolate_bands_stepped(
                            galley,
                            &state.from,
                            &state.to,
                            t,
                            state.collapse_to,
                        )),
                        None => {
                            remove = true;
                            None
                        }
                    }
                } else {
                    match state.progress(now, motion) {
                        Some(t) => Some(interpolate_bands_stepped(
                            galley,
                            &state.from,
                            &state.to,
                            t,
                            state.collapse_to,
                        )),
                        None => {
                            state.from.clear();
                            None
                        }
                    }
                }
            } else {
                let current = match state.progress(now, motion) {
                    Some(t) => interpolate_bands_stepped(
                        galley,
                        &state.from,
                        &state.to,
                        t,
                        state.collapse_to,
                    ),
                    None => state.to.clone(),
                };
                state.from = current;
                state.to = target.to_vec();
                state.started = now;
                state.exiting = target.is_empty();
                state.collapse_to = target.is_empty().then_some(collapse_to).flatten();
                if state.from.is_empty() && state.to.is_empty() {
                    remove = true;
                    None
                } else {
                    match state.progress(now, motion) {
                        Some(t) => Some(interpolate_bands_stepped(
                            galley,
                            &state.from,
                            &state.to,
                            t,
                            state.collapse_to,
                        )),
                        None => {
                            remove |= state.exiting;
                            None
                        }
                    }
                }
            }
        };
        if remove {
            cache.selections.remove(&id);
        }
        result
    });
    if let Some(bands) = bands {
        ctx.request_repaint();
        Cow::Owned(bands)
    } else {
        Cow::Borrowed(target)
    }
}

/// Return the caret rectangle to paint and whether it is still moving. The first appearance
/// snaps; after that every target change (typing, IME, cross-row or long jumps, reflow and
/// origin changes) interpolates from the rectangle painted last. While moving, callers paint a
/// solid caret; after it settles the normal blink path resumes.
pub(crate) fn animate_caret(ctx: &Context, id: Id, target: Rect) -> (Rect, bool) {
    let raw_id = id;
    let id = id.with(ctx.viewport_id());
    let Some(motion) = text_motion(ctx).filter(|motion| motion.caret_seconds > 0.0) else {
        clear_caret(ctx, raw_id);
        return (target, false);
    };
    let now = ctx.input(|input| input.time);
    let frame = ctx.cumulative_frame_nr();
    let (rect, moving) = ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<MotionCache>(cache_id());
        let Some(state) = cache.carets.get_mut(&id) else {
            MotionCache::trim_carets(&mut cache.carets);
            cache.carets.insert(
                id,
                CaretState {
                    travel: Travel::settled(target),
                    last_frame: frame,
                },
            );
            return (target, false);
        };
        state.last_frame = frame;
        state.travel.advance(target, now, motion, lerp_rect)
    });
    if moving {
        ctx.request_repaint();
    }
    (rect, moving)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_selection::{CCursorRange, visuals::selection_bands};
    use crate::{
        Color32, Event, FontId, Frame, FullOutput, Label, Modifiers, PointerButton, Pos2, RawInput,
        RichText, Shape, TextEdit, TextWrapMode, Ui, Vec2, ViewportId, epaint::TextShape, pos2, vec2,
    };
    use alloc::sync::Arc;
    use epaint::text::cursor::CCursor;
    use std::time::Duration;

    fn linear(t: f32) -> f32 {
        t.clamp(0.0, 1.0)
    }

    const MOTION: TextMotion = TextMotion {
        caret_seconds: 0.12,
        selection_seconds: 0.18,
        ease: linear,
    };
    const TEXT: &str = "hello world, wrapped selection";

    fn frame<T>(ctx: &Context, time: f64, mut run: impl FnMut(&mut Ui) -> T) -> (T, Duration) {
        let mut value = None;
        let mut output = ctx.run_ui(
            RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                ..Default::default()
            },
            |ui| {
                value = Some(run(ui));
            },
        );
        output.textures_delta.clear();
        let delay = output.viewport_output[&ViewportId::ROOT].repaint_delay;
        (value.unwrap(), delay)
    }

    fn galley(ui: &mut Ui, text: &str) -> Arc<Galley> {
        ui.painter()
            .layout_no_wrap(text.to_owned(), FontId::monospace(14.0), Color32::WHITE)
    }

    fn wrapped_galley(ui: &mut Ui, text: &str, width: f32) -> Arc<Galley> {
        ui.painter()
            .layout(text.to_owned(), FontId::monospace(14.0), Color32::WHITE, width)
    }

    fn targets(text: &str, range: CCursorRange) -> Vec<SelectionBand> {
        let ctx = Context::default();
        let mut value = None;
        let mut output = ctx.run_ui(RawInput::default(), |ui| {
            let galley = galley(ui, text);
            value = Some(selection_bands(&galley, &range));
        });
        output.textures_delta.clear();
        value.unwrap()
    }

    /// The first two passes of a fresh egui context request another frame regardless of the app.
    fn warm_up(ctx: &Context) {
        let _ = frame(ctx, 0.0, |_| {});
        let _ = frame(ctx, 0.01, |_| {});
    }

    fn text_shape<'a>(output: &'a FullOutput, prefix: &str) -> &'a TextShape {
        output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                Shape::Text(text) if text.galley.text().starts_with(prefix) => Some(text),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no text shape starting with {prefix:?}"))
    }

    fn row_point(shape: &TextShape, row: usize, x: f32) -> Pos2 {
        let placed = &shape.galley.rows[row];
        shape.pos + placed.pos.to_vec2() + vec2(x, placed.row.size.y * 0.5)
    }

    fn paints_color(shape: &Shape, color: Color32) -> bool {
        match shape {
            Shape::Text(text) => text.galley.rows.iter().any(|row| {
                row.row
                    .visuals
                    .mesh
                    .vertices
                    .iter()
                    .any(|vertex| vertex.color == color)
            }),
            _ => false,
        }
    }

    fn shape_paints(output: &FullOutput, prefix: &str, color: Color32) -> bool {
        output.shapes.iter().any(|clipped| {
            matches!(&clipped.shape, Shape::Text(text) if text.galley.text().starts_with(prefix))
                && paints_color(&clipped.shape, color)
        })
    }

    fn selection_bounds(output: &FullOutput, prefix: &str, color: Color32) -> Option<Rect> {
        let mut bounds = Rect::NOTHING;
        let mut found = false;
        for clipped in &output.shapes {
            let Shape::Text(text) = &clipped.shape else {
                continue;
            };
            if !text.galley.text().starts_with(prefix) {
                continue;
            }
            let origin =
                text.pos + text.galley.rows.last().map_or(Vec2::ZERO, |row| row.pos.to_vec2());
            for row in &text.galley.rows {
                for vertex in &row.row.visuals.mesh.vertices {
                    if vertex.color == color {
                        bounds.extend_with(origin + vertex.pos.to_vec2());
                        found = true;
                    }
                }
            }
        }
        found.then_some(bounds)
    }

    fn selection_at(
        ctx: &Context,
        id: Id,
        time: f64,
        text: &str,
        range: CCursorRange,
    ) -> (Vec<SelectionBand>, Duration) {
        frame(ctx, time, |ui| {
            let galley = galley(ui, text);
            let target = selection_bands(&galley, &range);
            let anchor = (!range.is_empty()).then_some(range.secondary);
            animate_selection(ui.ctx(), id, &galley, anchor, &target, None).into_owned()
        })
    }

    fn selection_collapse_at(
        ctx: &Context,
        id: Id,
        time: f64,
        text: &str,
        collapse_to: Pos2,
    ) -> (Vec<SelectionBand>, Duration) {
        frame(ctx, time, |ui| {
            let galley = galley(ui, text);
            let empty: &[SelectionBand] = &[];
            animate_selection(
                ui.ctx(),
                id,
                &galley,
                None,
                empty,
                Some(collapse_to),
            )
            .into_owned()
        })
    }

    #[test]
    fn selection_edges_slide_and_settle_exactly() {
        let ctx = Context::default();
        warm_up(&ctx);
        set_text_motion(&ctx, Some(MOTION));
        let id = Id::unique("selection-slide");
        let a = CCursorRange::two(CCursor::new(0), CCursor::new(3));
        let b = CCursorRange::two(CCursor::new(0), CCursor::new(8));
        let target_a = targets(TEXT, a);
        let target_b = targets(TEXT, b);

        let (_, delay) = selection_at(&ctx, id, 0.10, TEXT, a);
        assert_eq!(delay, Duration::ZERO, "appearance must request frames");
        let (painted_a, _) = selection_at(&ctx, id, 0.30, TEXT, a);
        assert_eq!(painted_a, target_a, "the settled highlight is exactly the target");
        let (_, delay) = selection_at(&ctx, id, 0.31, TEXT, a);
        assert!(delay > Duration::from_millis(100), "a settled selection is idle");

        let (painted, delay) = selection_at(&ctx, id, 0.32, TEXT, b);
        assert_eq!(painted, target_a, "a retarget starts from the painted geometry");
        assert_eq!(delay, Duration::ZERO);

        let (middle, delay) = selection_at(&ctx, id, 0.41, TEXT, b);
        assert_eq!(delay, Duration::ZERO);
        assert_eq!(middle.len(), target_a.len());
        assert!((middle[0].left - target_a[0].left).abs() < 0.01);
        assert!(middle[0].right > target_a[0].right && middle[0].right < target_b[0].right);

        let (settled, _) = selection_at(&ctx, id, 0.51, TEXT, b);
        assert_eq!(settled, target_b);
        let (_, delay) = selection_at(&ctx, id, 0.52, TEXT, b);
        assert!(
            delay > Duration::from_millis(100),
            "the settled selection stops repainting"
        );
    }

    #[test]
    fn drag_selection_eases_toward_the_live_target_without_snapping() {
        let ctx = Context::default();
        warm_up(&ctx);
        set_text_motion(&ctx, Some(MOTION));
        let id = Id::unique("selection-drag");
        let a = CCursorRange::two(CCursor::new(0), CCursor::new(2));
        let b = CCursorRange::two(CCursor::new(0), CCursor::new(5));
        let c = CCursorRange::two(CCursor::new(0), CCursor::new(9));
        let target_a = targets(TEXT, a);
        let target_c = targets(TEXT, c);

        selection_at(&ctx, id, 0.10, TEXT, a);
        selection_at(&ctx, id, 0.30, TEXT, a);
        let (_, delay) = selection_at(&ctx, id, 0.31, TEXT, a);
        assert!(delay > Duration::from_millis(100));

        // Each drag frame moves the target; the painted bands trail the pointer instead of
        // jumping to it.
        let (first, delay) = selection_at(&ctx, id, 0.32, TEXT, b);
        assert_eq!(delay, Duration::ZERO, "a drag frame must request the next frame");
        assert_eq!(first, target_a, "the drag starts from the previously painted highlight");
        let (second, delay) = selection_at(&ctx, id, 0.34, TEXT, c);
        assert_eq!(delay, Duration::ZERO);
        assert_ne!(second, target_c, "a drag target is eased into, not snapped");
        assert!(second[0].right > first[0].right && second[0].right < target_c[0].right);
        let (third, _) = selection_at(&ctx, id, 0.36, TEXT, c);
        assert!(
            third[0].right > second[0].right,
            "the highlight keeps closing on the target"
        );

        selection_at(&ctx, id, 0.54, TEXT, c);
        let (settled, _) = selection_at(&ctx, id, 0.55, TEXT, c);
        assert_eq!(settled, target_c);
        let (_, delay) = selection_at(&ctx, id, 0.56, TEXT, c);
        assert!(delay > Duration::from_millis(100), "dragging settles quietly");
    }

    #[test]
    fn selection_reanchors_after_gaps_layout_changes_and_large_spans() {
        let ctx = Context::default();
        warm_up(&ctx);
        set_text_motion(&ctx, Some(MOTION));
        let id = Id::unique("selection-reflow");
        let a = CCursorRange::two(CCursor::new(0), CCursor::new(3));
        let b = CCursorRange::two(CCursor::new(2), CCursor::new(8));
        let target_a = targets(TEXT, a);
        let target_b = targets(TEXT, b);

        selection_at(&ctx, id, 0.10, TEXT, a);
        selection_at(&ctx, id, 0.30, TEXT, a);

        // A frame that does not paint the widget is not a remount: the remembered bands still
        // anchor the next change.
        let _ = frame(&ctx, 0.32, |_| {});
        let (after_gap, delay) = selection_at(&ctx, id, 0.34, TEXT, b);
        assert_eq!(after_gap, target_a, "a gap must not jump to the new target");
        assert_eq!(delay, Duration::ZERO);
        let (later, _) = selection_at(&ctx, id, 0.43, TEXT, b);
        assert_ne!(later, target_b);
        let (settled, _) = selection_at(&ctx, id, 0.55, TEXT, b);
        assert_eq!(settled, target_b);

        // A wrap change changes every row band; the painted highlight still moves from the
        // previously painted geometry to the new wrapped geometry.
        let ctx2 = Context::default();
        warm_up(&ctx2);
        set_text_motion(&ctx2, Some(MOTION));
        let wrap_id = Id::unique("selection-wrap");
        let text = "a long line that wraps differently when the column gets narrower";
        let all = CCursorRange::two(CCursor::new(0), CCursor::new(text.chars().count()));
        let wide_target = {
            let mut value = None;
            let mut output = ctx2.run_ui(RawInput::default(), |ui| {
                let galley = wrapped_galley(ui, text, 260.0);
                value = Some(selection_bands(&galley, &all));
            });
            output.textures_delta.clear();
            value.unwrap()
        };
        frame(&ctx2, 0.10, |ui| {
            let galley = wrapped_galley(ui, text, 260.0);
            let target = selection_bands(&galley, &all);
            animate_selection(ui.ctx(), wrap_id, &galley, Some(all.secondary), &target, None).into_owned()
        });
        let (wrapped_old, _) = frame(&ctx2, 0.30, |ui| {
            let galley = wrapped_galley(ui, text, 260.0);
            let target = selection_bands(&galley, &all);
            animate_selection(ui.ctx(), wrap_id, &galley, Some(all.secondary), &target, None).into_owned()
        });
        assert_eq!(wrapped_old, wide_target);
        let (wrapped_change, wrap_delay) = frame(&ctx2, 0.31, |ui| {
            let galley = wrapped_galley(ui, text, 120.0);
            let target = selection_bands(&galley, &all);
            animate_selection(ui.ctx(), wrap_id, &galley, Some(all.secondary), &target, None).into_owned()
        });
        let narrow_target = {
            let mut value = None;
            let mut output = ctx2.run_ui(RawInput::default(), |ui| {
                let galley = wrapped_galley(ui, text, 120.0);
                value = Some(selection_bands(&galley, &all));
            });
            output.textures_delta.clear();
            value.unwrap()
        };
        assert_eq!(wrap_delay, Duration::ZERO);
        assert_eq!(
            wrapped_change, wide_target,
            "a wrap change starts at the last painted rows"
        );
        let (wrapped_middle, _) = frame(&ctx2, 0.36, |ui| {
            let galley = wrapped_galley(ui, text, 120.0);
            let target = selection_bands(&galley, &all);
            animate_selection(ui.ctx(), wrap_id, &galley, Some(all.secondary), &target, None).into_owned()
        });
        assert_ne!(wrapped_middle, narrow_target);
        assert_ne!(wrapped_middle, wide_target);
        let (wrapped_settled, _) = frame(&ctx2, 0.55, |ui| {
            let galley = wrapped_galley(ui, text, 120.0);
            let target = selection_bands(&galley, &all);
            animate_selection(ui.ctx(), wrap_id, &galley, Some(all.secondary), &target, None).into_owned()
        });
        assert_eq!(wrapped_settled, narrow_target);

        // A ten-row selection is animated too; only the first appearance may start from its
        // anchor, and it still ends exactly on the target.
        let long = "0\n1\n2\n3\n4\n5\n6\n7\n8\n9";
        let all_long = CCursorRange::two(CCursor::new(0), CCursor::new(long.chars().count()));
        let long_target = targets(long, all_long);
        assert!(long_target.len() > 8);
        let long_id = Id::unique("selection-long");
        let ctx3 = Context::default();
        warm_up(&ctx3);
        set_text_motion(&ctx3, Some(MOTION));
        let mut painted = Vec::new();
        for (time, expected_active) in [(0.10, true), (0.19, true), (0.29, false)] {
            let (bands, this_delay) = frame(&ctx3, time, |ui| {
                let galley = galley(ui, long);
                let target = selection_bands(&galley, &all_long);
                animate_selection(ui.ctx(), long_id, &galley, Some(all_long.secondary), &target, None).into_owned()
            });
            painted = bands;
            if expected_active {
                assert_eq!(this_delay, Duration::ZERO, "large selections still request frames");
            }
        }
        assert_eq!(painted, long_target);
        let (_, idle_delay) = frame(&ctx3, 0.30, |ui| {
            let galley = galley(ui, long);
            let target = selection_bands(&galley, &all_long);
            animate_selection(ui.ctx(), long_id, &galley, Some(all_long.secondary), &target, None).into_owned()
        });
        assert!(idle_delay > Duration::from_millis(100), "the large selection settles");
    }

    #[test]
    fn selection_collapse_eases_out_and_then_stops() {
        let ctx = Context::default();
        warm_up(&ctx);
        set_text_motion(&ctx, Some(MOTION));
        let id = Id::unique("selection-collapse");
        let a = CCursorRange::two(CCursor::new(0), CCursor::new(8));
        let target_a = targets(TEXT, a);
        let empty = CCursorRange::one(CCursor::new(0));

        selection_at(&ctx, id, 0.10, TEXT, a);
        selection_at(&ctx, id, 0.30, TEXT, a);
        let (first, delay) = selection_at(&ctx, id, 0.32, TEXT, empty);
        assert_eq!(first, target_a, "collapse starts from the painted highlight");
        assert_eq!(delay, Duration::ZERO);
        let (middle, delay) = selection_at(&ctx, id, 0.41, TEXT, empty);
        assert_eq!(delay, Duration::ZERO);
        assert!(!middle.is_empty());
        assert!(middle[0].right < target_a[0].right, "the band shrinks while collapsing");
        let (done, _) = selection_at(&ctx, id, 0.51, TEXT, empty);
        assert!(done.is_empty(), "the collapsed highlight is released");
        let (_, delay) = selection_at(&ctx, id, 0.52, TEXT, empty);
        assert!(
            delay > Duration::from_millis(100),
            "collapse finishes without idle repaints"
        );
    }

    #[test]
    fn selection_motion_is_immediate_without_config_or_after_disabling() {
        let ctx = Context::default();
        warm_up(&ctx);
        let id = Id::unique("selection-reduced");
        let a = CCursorRange::two(CCursor::new(0), CCursor::new(3));
        let b = CCursorRange::two(CCursor::new(0), CCursor::new(7));
        let target_a = targets(TEXT, a);
        let target_b = targets(TEXT, b);

        let (painted, delay) = selection_at(&ctx, id, 0.10, TEXT, a);
        assert_eq!(painted, target_a, "without config nothing animates");
        assert!(delay > Duration::from_millis(100));

        set_text_motion(&ctx, Some(MOTION));
        selection_at(&ctx, id, 0.20, TEXT, a);
        assert!(ctx.data(|data| {
            data.get_temp::<MotionCache>(cache_id())
                .is_some_and(|cache| !cache.selections.is_empty())
        }));
        set_text_motion(&ctx, None);
        assert!(ctx.data(|data| data.get_temp::<MotionCache>(cache_id()).is_none()));
        let (painted, delay) = selection_at(&ctx, id, 0.22, TEXT, b);
        assert_eq!(painted, target_b, "disabling motion snaps and clears pending state");
        let _ = delay;
        let (_, delay) = selection_at(&ctx, id, 0.23, TEXT, b);
        assert!(delay > Duration::from_millis(100));
    }

    #[test]
    fn caret_animates_cross_row_long_and_typing_moves() {
        let ctx = Context::default();
        warm_up(&ctx);
        set_text_motion(&ctx, Some(MOTION));
        let id = Id::unique("caret-moves");
        let a = Rect::from_min_size(pos2(10.0, 20.0), vec2(1.0, 20.0));
        let b = a.translate(vec2(20.0, 0.0));
        let c = b.translate(vec2(0.0, 24.0));
        let far = c.translate(vec2(300.0, 0.0));

        let (rect, delay) = frame(&ctx, 0.10, |ui| animate_caret(ui.ctx(), id, a));
        assert_eq!(rect, (a, false));
        assert!(
            delay > Duration::from_millis(100),
            "first appearance snaps without extra frames"
        );

        // Same-row short move.
        let (moved, delay) = frame(&ctx, 0.20, |ui| animate_caret(ui.ctx(), id, b));
        assert!(moved.1);
        assert_eq!(moved.0, a);
        assert_eq!(delay, Duration::ZERO);
        let (middle, _) = frame(&ctx, 0.26, |ui| animate_caret(ui.ctx(), id, b));
        assert!((middle.0.center().x - (a.center().x + 10.0)).abs() < 0.01);
        let (settled, _) = frame(&ctx, 0.33, |ui| animate_caret(ui.ctx(), id, b));
        assert_eq!(settled, (b, false));

        // Cross-row move: both x and y travel.
        let (crossing, delay) = frame(&ctx, 0.40, |ui| animate_caret(ui.ctx(), id, c));
        assert!(crossing.1, "a cross-row move must animate");
        assert_eq!(crossing.0, b);
        assert_eq!(delay, Duration::ZERO);
        let (cross_mid, _) = frame(&ctx, 0.46, |ui| animate_caret(ui.ctx(), id, c));
        assert!(cross_mid.0.center().y > b.center().y && cross_mid.0.center().y < c.center().y);
        let (cross_settled, _) = frame(&ctx, 0.53, |ui| animate_caret(ui.ctx(), id, c));
        assert_eq!(cross_settled, (c, false));

        // Long horizontal jump snaps nowhere: it slides for the same short clock.
        let (jumping, delay) = frame(&ctx, 0.60, |ui| animate_caret(ui.ctx(), id, far));
        assert!(jumping.1);
        assert_eq!(jumping.0, c);
        assert_eq!(delay, Duration::ZERO);
        let (jump_mid, _) = frame(&ctx, 0.66, |ui| animate_caret(ui.ctx(), id, far));
        assert!(jump_mid.0.center().x > c.center().x && jump_mid.0.center().x < far.center().x);
        let (jump_settled, _) = frame(&ctx, 0.73, |ui| animate_caret(ui.ctx(), id, far));
        assert_eq!(jump_settled, (far, false));

        // Typing retargets mid-flight from the currently painted rectangle without a jump.
        let typed = far.translate(vec2(40.0, 0.0));
        let (typing, _) = frame(&ctx, 0.80, |ui| {
            animate_caret(ui.ctx(), id, far.translate(vec2(5.0, 0.0)))
        });
        assert!(typing.1);
        let (typed_frame, _) = frame(&ctx, 0.83, |ui| animate_caret(ui.ctx(), id, typed));
        assert!(typed_frame.1);
        let expected_x = far.center().x + 5.0 * 0.25;
        assert!(
            (typed_frame.0.center().x - expected_x).abs() < 0.01,
            "typing must not jump"
        );
        let (typed_settled, _) = frame(&ctx, 0.96, |ui| animate_caret(ui.ctx(), id, typed));
        assert_eq!(typed_settled, (typed, false));
    }

    #[test]
    fn caret_snaps_on_first_appearance_and_reduced_motion_only() {
        let ctx = Context::default();
        warm_up(&ctx);
        let id = Id::unique("caret-reduced");
        let a = Rect::from_min_size(pos2(10.0, 20.0), vec2(1.0, 20.0));
        let b = a.translate(vec2(300.0, 60.0));

        let (rect, delay) = frame(&ctx, 0.10, |ui| animate_caret(ui.ctx(), id, a));
        assert_eq!(rect, (a, false), "without config the caret never animates");
        assert!(delay > Duration::from_millis(100));

        set_text_motion(&ctx, Some(MOTION));
        let (first, _) = frame(&ctx, 0.20, |ui| animate_caret(ui.ctx(), id, a));
        assert_eq!(first, (a, false), "a first appearance with no painted caret snaps");
        let (moving, _) = frame(&ctx, 0.30, |ui| animate_caret(ui.ctx(), id, b));
        assert!(moving.1, "once painted, even a long cross-row move animates");

        set_text_motion(&ctx, None);
        assert!(ctx.data(|data| data.get_temp::<MotionCache>(cache_id()).is_none()));
        let (snapped, _) = frame(&ctx, 0.32, |ui| animate_caret(ui.ctx(), id, a));
        assert_eq!(snapped, (a, false), "disabling motion snaps and clears pending state");
    }

    #[test]
    fn interpolated_rows_grow_and_shrink_between_their_edges() {
        let band = |row, left, right| SelectionBand {
            row,
            left,
            right,
            top: row as f32 * 20.0,
            bottom: row as f32 * 20.0 + 20.0,
        };
        let from = vec![band(0, 10.0, 40.0)];
        let to = vec![band(0, 20.0, 80.0), band(1, 30.0, 60.0)];
        let start = interpolate_bands(&from, &to, 0.0);
        assert_eq!(start, from, "a new row starts collapsed and is omitted");
        let middle = interpolate_bands(&from, &to, 0.5);
        assert!((middle[0].left - 15.0).abs() < 0.01);
        assert!((middle[0].right - 60.0).abs() < 0.01);
        assert!((middle[1].right - 45.0).abs() < 0.01);
        let end = interpolate_bands(&from, &to, 1.0);
        assert_eq!(end, to);
        let shrinking = interpolate_bands(&to, &from, 1.0);
        assert_eq!(shrinking, from);
    }

    #[test]
    fn typing_animates_the_real_text_edit_caret() {
        use crate::text_edit::TextEditState;
        use crate::{Event, Frame, Shape, Stroke, TextEdit};

        let ctx = Context::default();
        let caret_color = Color32::from_rgb(11, 22, 33);
        ctx.all_styles_mut(|style| {
            style.visuals.text_cursor.stroke = Stroke::new(2.0, caret_color);
            style.visuals.text_cursor.blink = false;
        });
        set_text_motion(&ctx, Some(MOTION));
        let id = Id::unique("typing-caret-widget");
        let mut text = "hello".to_owned();
        let mut state = TextEditState::default();
        state
            .cursor
            .set_char_range(Some(CCursorRange::one(CCursor::new(text.chars().count()))));
        state.store(&ctx, id);
        ctx.memory_mut(|memory| memory.request_focus(id));

        let frame = |time: f64, events: Vec<Event>, text: &mut String| -> (f32, Duration) {
            let mut output = ctx.run_ui(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.add(
                        TextEdit::singleline(text)
                            .id(id)
                            .frame(Frame::NONE)
                            .desired_width(240.0),
                    );
                },
            );
            output.textures_delta.clear();
            let delay = output.viewport_output[&ViewportId::ROOT].repaint_delay;
            let x = output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    Shape::Rect(rect) if rect.fill == caret_color => Some(rect.rect.center().x),
                    _ => None,
                })
                .expect("the focused text edit must paint a caret");
            (x, delay)
        };

        let (before, _) = frame(0.10, Vec::new(), &mut text);
        let (typing, delay) = frame(0.20, vec![Event::Text("a".to_owned())], &mut text);
        assert_eq!(text, "helloa");
        assert_eq!(delay, Duration::ZERO, "typing requests the next animation frame");
        assert_eq!(typing, before, "typing starts from the previously painted caret");
        let (middle, _) = frame(0.26, Vec::new(), &mut text);
        assert!(middle > before, "the caret has moved toward its new target");
        let (settled, _) = frame(0.40, Vec::new(), &mut text);
        assert!(settled > middle, "the caret settles on the new target");
        let (rest, delay) = frame(0.50, Vec::new(), &mut text);
        assert_eq!(rest, settled, "the settled caret stops moving");
        assert!(delay > Duration::from_millis(100));
    }

    #[test]
    fn selection_edge_snaps_to_each_character_cell_and_rests() {
        let ctx = Context::default();
        warm_up(&ctx);
        set_text_motion(&ctx, Some(MOTION));
        let id = Id::unique("selection-cell-steps");
        let one = CCursorRange::two(CCursor::new(0), CCursor::new(1));
        let five = CCursorRange::two(CCursor::new(0), CCursor::new(5));
        let target_one = targets(TEXT, one);
        let target_two = targets(TEXT, CCursorRange::two(CCursor::new(0), CCursor::new(2)));
        let target_three = targets(TEXT, CCursorRange::two(CCursor::new(0), CCursor::new(3)));
        let target_five = targets(TEXT, five);

        selection_at(&ctx, id, 0.10, TEXT, one);
        let (settled, _) = selection_at(&ctx, id, 0.30, TEXT, one);
        assert_eq!(settled, target_one);

        // Five characters from one: four cells, each 0.045 s, the last 32 % of each resting on
        // the boundary. The edge must land on the glyph boundary and pause there rather than
        // gliding through it.
        let (start, _) = selection_at(&ctx, id, 0.40, TEXT, five);
        assert_eq!(start, target_one);
        let (rest_a, _) = selection_at(&ctx, id, 0.434, TEXT, five);
        let (rest_b, _) = selection_at(&ctx, id, 0.442, TEXT, five);
        assert_eq!(rest_a[0].right, target_two[0].right, "the edge rests on cell two");
        assert_eq!(rest_a, rest_b, "the edge holds briefly on the glyph boundary");
        assert_ne!(rest_a, target_five, "the pause is not the final snap");

        let (moving, _) = selection_at(&ctx, id, 0.450, TEXT, five);
        assert!(
            moving[0].right > target_two[0].right && moving[0].right < target_three[0].right,
            "the next cell is entered from the boundary"
        );
        let (rest_c, _) = selection_at(&ctx, id, 0.486, TEXT, five);
        assert_eq!(rest_c[0].right, target_three[0].right);

        let (done, _) = selection_at(&ctx, id, 0.59, TEXT, five);
        assert_eq!(done, target_five, "the stepped motion still ends exactly on the target");
    }

    #[test]
    fn a_cell_rests_for_the_last_32_percent_with_smoothstep() {
        // One cell over the unit clock: the edge moves during the first 68 % and rests for 32 %.
        let path = [0.0, 100.0];

        // At a quarter of the moving part the edge follows cubic smoothstep.
        let quarter = stepped_edge(&path, 0.17);
        let smoothstep_quarter = 100.0 * 0.25 * 0.25 * (3.0 - 2.0 * 0.25);
        assert!(quarter > 0.0);
        assert!(
            (quarter - smoothstep_quarter).abs() < 0.001,
            "the cell must follow cubic smoothstep: {quarter} vs {smoothstep_quarter}"
        );
        assert!((stepped_edge(&path, 0.34) - 50.0).abs() < 0.001);
        assert_eq!(stepped_edge(&path, 0.0), 0.0);

        // The last 32 % holds exactly on the glyph boundary.
        assert!(stepped_edge(&path, 0.679) < 100.0);
        assert_eq!(stepped_edge(&path, 0.68), 100.0);
        assert_eq!(stepped_edge(&path, 0.90), 100.0);
    }

    #[test]
    fn deselection_retracts_straight_toward_the_click_with_coherent_rows() {
        let band = |row, left, right, top| SelectionBand {
            row,
            left,
            right,
            top,
            bottom: top + 20.0,
        };
        let from = vec![band(0, 10.0, 90.0, 0.0), band(1, 10.0, 70.0, 20.0)];
        let click = pos2(220.0, 160.0);
        let center = |bands: &[SelectionBand]| -> Option<Pos2> {
            let mut bounds = Rect::NOTHING;
            for band in bands {
                bounds.extend_with(Pos2::new(band.left, band.top));
                bounds.extend_with(Pos2::new(band.right, band.bottom));
            }
            (bounds.min.x.is_finite() && bounds.min.y.is_finite()).then(|| bounds.center())
        };

        assert_eq!(
            collapse_bands(&from, click, 0.0),
            from,
            "the collapse begins on the painted geometry"
        );
        let start = center(&from).expect("painted geometry has a centre");

        // Every band shrinks straight toward the click, so the painted union's centre stays on
        // the straight chord and all rows retract coherently, keeping their order.
        let middle = collapse_bands(&from, click, 0.5);
        assert_eq!(middle.len(), 2, "both rows are still present mid-collapse");
        let middle_center = center(&middle).expect("the departing highlight has a centre");
        assert!(
            middle_center.distance(start + (click - start) * 0.5) < 0.01,
            "the retraction must move straight toward the click: {middle_center:?}"
        );
        assert!(
            middle[0].bottom <= middle[1].top + 0.01,
            "rows must stay ordered and coherent while they retract"
        );
        assert!(middle[0].right - middle[0].left < from[0].right - from[0].left);
        assert!(
            collapse_bands(&from, click, 1.0).is_empty(),
            "the collapse ends exactly on the click point and releases every row"
        );
    }

    #[test]
    fn long_edges_sample_at_most_eight_glyph_boundaries() {
        let boundaries: Vec<f32> = (1..=40).map(|step| step as f32 * 10.0).collect();

        let path = edge_path(0.0, 500.0, &boundaries);
        assert_eq!(path.first(), Some(&0.0));
        assert_eq!(path.last(), Some(&500.0));
        assert_eq!(
            path.len(),
            MAX_SELECTION_STEPS + 1,
            "a long edge samples at most {MAX_SELECTION_STEPS} boundaries: {path:?}"
        );
        assert!(
            path.windows(2).all(|pair| pair[0] < pair[1]),
            "sampled boundaries must stay sorted in the direction of travel: {path:?}"
        );

        // Reverse travel uses the same cap and the reverse order.
        let reverse = edge_path(500.0, 0.0, &boundaries);
        assert_eq!(reverse.len(), MAX_SELECTION_STEPS + 1);
        assert!(reverse.windows(2).all(|pair| pair[0] > pair[1]));

        // A short edge keeps every real boundary it crosses.
        let short = edge_path(0.0, 50.0, &boundaries);
        assert_eq!(short, vec![0.0, 10.0, 20.0, 30.0, 40.0, 50.0]);
    }

    #[test]
    fn long_and_cross_row_shifts_still_animate_instead_of_snapping() {
        let ctx = Context::default();
        warm_up(&ctx);
        set_text_motion(&ctx, Some(MOTION));
        let text = "first row\nsecond row\nthird row\nfourth row";
        let id = Id::unique("selection-long-shift");
        let short = CCursorRange::two(CCursor::new(0), CCursor::new(2));
        let long = CCursorRange::two(CCursor::new(0), CCursor::new(text.chars().count()));
        let target_short = targets(text, short);
        let target_long = targets(text, long);

        selection_at(&ctx, id, 0.10, text, short);
        selection_at(&ctx, id, 0.30, text, short);
        // A long cross-row shift starts at the painted bands and is still in flight one frame
        // later; it does not jump to the full target or step through all 35 characters.
        let (start, delay) = selection_at(&ctx, id, 0.31, text, long);
        assert_eq!(start, target_short);
        assert_eq!(delay, Duration::ZERO);
        let (early, delay) = selection_at(&ctx, id, 0.32, text, long);
        assert_eq!(delay, Duration::ZERO);
        assert_ne!(early, target_long, "a long shift must not snap");
        assert!(
            early[0].right - early[0].left < target_long[0].right - target_long[0].left,
            "the old row is still growing into the long target"
        );
        assert!(
            early.len() > 1
                && early[1].right - early[1].left < target_long[1].right - target_long[1].left,
            "new rows grow in instead of appearing at full width"
        );
        let (settled, _) = selection_at(&ctx, id, 0.51, text, long);
        assert_eq!(settled, target_long);
    }

    #[test]
    fn a_cleared_selection_collapses_toward_the_click_pointer() {
        let ctx = Context::default();
        warm_up(&ctx);
        set_text_motion(&ctx, Some(MOTION));
        let id = Id::unique("selection-collapse-pointer");
        let selected = CCursorRange::two(CCursor::new(0), CCursor::new(8));
        let target = targets(TEXT, selected);
        let click = pos2(target[0].right + 48.0, target[0].bottom + 26.0);

        selection_at(&ctx, id, 0.10, TEXT, selected);
        let (painted, _) = selection_at(&ctx, id, 0.30, TEXT, selected);
        assert_eq!(painted, target);

        let (start, delay) = selection_collapse_at(&ctx, id, 0.32, TEXT, click);
        assert_eq!(start, target, "the collapse starts from the painted highlight");
        assert_eq!(delay, Duration::ZERO);
        let (middle, _) = selection_collapse_at(&ctx, id, 0.41, TEXT, click);
        assert!(!middle.is_empty());
        let center = |band: SelectionBand| {
            pos2(
                (band.left + band.right) * 0.5,
                (band.top + band.bottom) * 0.5,
            )
        };
        let old_center = center(target[0]);
        let middle_center = center(middle[0]);
        assert!(
            (middle_center.x - click.x).abs() < (old_center.x - click.x).abs(),
            "the highlight centre moves toward the click's x"
        );
        assert!(
            (middle_center.y - click.y).abs() < (old_center.y - click.y).abs(),
            "the highlight centre moves toward the click's y"
        );
        assert!(middle[0].right - middle[0].left < target[0].right - target[0].left);
        assert!(middle[0].bottom - middle[0].top < target[0].bottom - target[0].top);
        // The collapse travels straight toward the click: its centre stays on the straight chord
        // from the old selection to the click.
        let start_center = center(target[0]);
        let chord = click - start_center;
        let along = (middle_center - start_center).dot(chord) / chord.length_sq();
        assert!(
            (start_center + chord * along).distance(middle_center) < 0.01,
            "the departing highlight must move straight toward the click"
        );
        let (done, _) = selection_collapse_at(&ctx, id, 0.51, TEXT, click);
        assert!(done.is_empty());
    }

    #[test]
    fn label_and_text_edit_selections_are_mutually_exclusive() {
        let ctx = Context::default();
        let label_text = "first label row text\nsecond label row text\nthird label row text";
        let composer_text = "composer selection text";
        let mut composer = composer_text.to_owned();
        let edit_id = Id::unique("exclusive-composer");
        let wash = Color32::from_rgb(7, 77, 177);
        ctx.all_styles_mut(|style| {
            style.visuals.selection.bg_fill = wash;
        });
        let run = |time: f64, events: Vec<Event>, composer: &mut String| -> FullOutput {
            let mut output = ctx.run_ui(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.put(
                        Rect::from_min_size(pos2(20.0, 20.0), vec2(500.0, 90.0)),
                        Label::new(RichText::new(label_text).monospace())
                            .selectable(true)
                            .wrap_mode(TextWrapMode::Extend),
                    );
                    ui.put(
                        Rect::from_min_size(pos2(20.0, 160.0), vec2(500.0, 120.0)),
                        TextEdit::multiline(composer)
                            .id(edit_id)
                            .frame(Frame::NONE)
                            .desired_width(460.0),
                    );
                },
            );
            output.textures_delta.clear();
            output
        };

        let output = run(0.10, Vec::new(), &mut composer);
        let label = text_shape(&output, "first label");
        let label_start = row_point(label, 0, 3.0);
        let label_end = row_point(label, 1, 140.0);
        let edit = text_shape(&output, composer_text);
        let edit_start = row_point(edit, 0, 3.0);
        let edit_end = row_point(edit, 0, 160.0);
        drop(output);

        let move_to = |pos| Event::PointerMoved(pos);
        let press = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        };
        let release = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        };

        // Select across two label rows.
        let _ = run(0.11, vec![move_to(label_start)], &mut composer);
        let _ = run(0.12, vec![press(label_start)], &mut composer);
        let _ = run(0.13, vec![move_to(label_end)], &mut composer);
        let output = run(0.14, vec![release(label_end)], &mut composer);
        assert!(
            shape_paints(&output, "first label", wash),
            "the label drag must paint a label selection"
        );
        assert!(
            !shape_paints(&output, composer_text, wash),
            "the composer must not paint while labels own the selection"
        );

        // Click and drag inside the composer. Its selection must replace the label one, both in
        // state and on screen.
        let _ = run(0.20, vec![move_to(edit_start)], &mut composer);
        let _ = run(0.21, vec![press(edit_start)], &mut composer);
        let _ = run(0.22, vec![move_to(edit_end)], &mut composer);
        let output = run(0.23, vec![release(edit_end)], &mut composer);
        assert!(
            shape_paints(&output, composer_text, wash),
            "the composer drag must paint a composer selection"
        );
        assert!(
            !shape_paints(&output, "first label", wash),
            "the label highlight must stop painting once the composer owns the selection"
        );
        assert!(
            !ctx.plugin::<crate::text_selection::LabelSelectionState>()
                .lock()
                .has_selection(),
            "the label selection state must be cleared, not merely hidden"
        );

        // And back again: starting a label selection clears the composer highlight.
        let _ = run(0.30, vec![move_to(label_start)], &mut composer);
        let _ = run(0.31, vec![press(label_start)], &mut composer);
        let _ = run(0.32, vec![move_to(label_end)], &mut composer);
        let output = run(0.33, vec![release(label_end)], &mut composer);
        assert!(
            shape_paints(&output, "first label", wash),
            "a new label drag must paint its selection again"
        );
        assert!(
            !shape_paints(&output, composer_text, wash),
            "the composer highlight must stop painting once labels own the selection"
        );
    }

    #[test]
    fn the_pointer_row_is_emphasised_through_the_drag_and_drops_on_release() {
        use crate::text_selection::visuals::pointer_row_fill;

        let ctx = Context::default();
        let label_text = "first label row text\nsecond label row text\nthird label row text";
        let composer_text = "composer row one\ncomposer row two";
        let mut composer = composer_text.to_owned();
        let edit_id = Id::unique("pointer-row-composer");
        let wash = Color32::from_rgba_unmultiplied(20, 80, 200, 60);
        ctx.all_styles_mut(|style| {
            style.visuals.selection.bg_fill = wash;
        });
        let emphasis = pointer_row_fill(&ctx.style_of(crate::Theme::Dark).visuals);
        let run = |time: f64, events: Vec<Event>, composer: &mut String| -> FullOutput {
            let mut output = ctx.run_ui(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.put(
                        Rect::from_min_size(pos2(20.0, 20.0), vec2(500.0, 90.0)),
                        Label::new(RichText::new(label_text).monospace())
                            .selectable(true)
                            .wrap_mode(TextWrapMode::Extend),
                    );
                    ui.put(
                        Rect::from_min_size(pos2(20.0, 160.0), vec2(500.0, 120.0)),
                        TextEdit::multiline(composer)
                            .id(edit_id)
                            .frame(Frame::NONE)
                            .desired_width(460.0),
                    );
                },
            );
            output.textures_delta.clear();
            output
        };

        let output = run(0.10, Vec::new(), &mut composer);
        let label = text_shape(&output, "first label");
        let label_start = row_point(label, 0, 3.0);
        let label_row_one = row_point(label, 1, 140.0);
        let edit = text_shape(&output, composer_text);
        let edit_start = row_point(edit, 0, 3.0);
        let edit_row_one = row_point(edit, 1, 140.0);
        drop(output);

        let move_to = |pos| Event::PointerMoved(pos);
        let press = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        };
        let release = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        };

        // Label drag: the row under the pointer is emphasised and stays emphasised while the
        // button is held, even on a frame with no pointer movement at all.
        let _ = run(0.11, vec![move_to(label_start)], &mut composer);
        let _ = run(0.12, vec![press(label_start)], &mut composer);
        let output = run(0.13, vec![move_to(label_row_one)], &mut composer);
        assert!(
            shape_paints(&output, "first label", emphasis),
            "the label row under the pointer must be emphasised during the drag"
        );
        assert!(
            shape_paints(&output, "first label", wash),
            "the other label rows keep the normal wash"
        );
        let output = run(0.14, Vec::new(), &mut composer);
        assert!(
            shape_paints(&output, "first label", emphasis),
            "the pointer-row emphasis must persist until the button is released"
        );
        let output = run(0.15, vec![release(label_row_one)], &mut composer);
        assert!(
            !shape_paints(&output, "first label", emphasis),
            "the pointer-row emphasis must disappear on release"
        );
        assert!(
            shape_paints(&output, "first label", wash),
            "the settled label selection keeps the normal wash"
        );

        // Same drag in the composer TextEdit.
        let _ = run(0.20, vec![move_to(edit_start)], &mut composer);
        let _ = run(0.21, vec![press(edit_start)], &mut composer);
        let output = run(0.22, vec![move_to(edit_row_one)], &mut composer);
        assert!(
            shape_paints(&output, composer_text, emphasis),
            "the composer row under the pointer must be emphasised during the drag"
        );
        assert!(
            shape_paints(&output, composer_text, wash),
            "the other composer rows keep the normal wash"
        );
        let output = run(0.23, Vec::new(), &mut composer);
        assert!(
            shape_paints(&output, composer_text, emphasis),
            "the composer pointer-row emphasis must persist until release"
        );
        let output = run(0.24, vec![release(edit_row_one)], &mut composer);
        assert!(
            !shape_paints(&output, composer_text, emphasis),
            "the composer pointer-row emphasis must disappear on release"
        );
        assert!(
            shape_paints(&output, composer_text, wash),
            "the settled composer selection keeps the normal wash"
        );
    }

    #[test]
    fn a_left_click_elsewhere_collapses_a_label_selection_toward_the_pointer() {
        let ctx = Context::default();
        let label_text = "first label row text\nsecond label row text\nthird label row text";
        let mut composer = "composer row".to_owned();
        let edit_id = Id::unique("collapse-pointer-composer");
        let wash = Color32::from_rgb(7, 77, 177);
        ctx.all_styles_mut(|style| {
            style.visuals.selection.bg_fill = wash;
        });
        set_text_motion(
            &ctx,
            Some(TextMotion {
                caret_seconds: 0.12,
                selection_seconds: 0.40,
                ease: linear,
            }),
        );
        let run = |time: f64, events: Vec<Event>, composer: &mut String| -> FullOutput {
            let mut output = ctx.run_ui(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.put(
                        Rect::from_min_size(pos2(20.0, 20.0), vec2(500.0, 90.0)),
                        Label::new(RichText::new(label_text).monospace())
                            .selectable(true)
                            .wrap_mode(TextWrapMode::Extend),
                    );
                    ui.put(
                        Rect::from_min_size(pos2(20.0, 160.0), vec2(500.0, 120.0)),
                        TextEdit::multiline(composer)
                            .id(edit_id)
                            .frame(Frame::NONE)
                            .desired_width(460.0),
                    );
                },
            );
            output.textures_delta.clear();
            output
        };

        let output = run(0.10, Vec::new(), &mut composer);
        let label = text_shape(&output, "first label");
        let label_start = row_point(label, 0, 3.0);
        let label_end = row_point(label, 1, 140.0);
        drop(output);

        let move_to = |pos| Event::PointerMoved(pos);
        let press = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        };
        let release = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        };

        // Make a settled label selection.
        let _ = run(0.11, vec![move_to(label_start)], &mut composer);
        let _ = run(0.12, vec![press(label_start)], &mut composer);
        let _ = run(0.13, vec![move_to(label_end)], &mut composer);
        let _ = run(0.14, vec![release(label_end)], &mut composer);
        let output = run(0.60, Vec::new(), &mut composer);
        let before = selection_bounds(&output, "first label", wash)
            .expect("the settled label selection must be painted");

        // Left-click well below and to the right of the label selection, on empty space.
        let click = pos2(430.0, 300.0);
        let _ = run(0.61, vec![press(click)], &mut composer);
        // The click is handled at the end of its pass; the departure starts on the next frame
        // and is half-way through its 0.40 s clock 0.20 s later.
        let _ = run(0.62, Vec::new(), &mut composer);
        let output = run(0.82, Vec::new(), &mut composer);
        let middle = selection_bounds(&output, "first label", wash)
            .expect("the departing highlight must still be visible mid-collapse");
        let before_center = before.center();
        let middle_center = middle.center();
        assert!(
            (middle_center.x - click.x).abs() < (before_center.x - click.x).abs(),
            "the departing highlight must move toward the click's x"
        );
        assert!(
            (middle_center.y - click.y).abs() < (before_center.y - click.y).abs(),
            "the departing highlight must move toward the click's y"
        );
        assert!(middle.width() < before.width());
        assert!(middle.height() < before.height());

        let output = run(1.07, Vec::new(), &mut composer);
        assert!(
            selection_bounds(&output, "first label", wash).is_none(),
            "the departing highlight is released when the collapse finishes"
        );
    }

    #[test]
    fn shrinking_a_live_label_selection_retracts_departing_labels_locally() {
        let ctx = Context::default();
        let wash = Color32::from_rgb(7, 77, 177);
        ctx.all_styles_mut(|style| {
            style.visuals.selection.bg_fill = wash;
            style.interaction.multi_widget_text_select = true;
        });
        set_text_motion(
            &ctx,
            Some(TextMotion {
                caret_seconds: 0.12,
                selection_seconds: 0.40,
                ease: linear,
            }),
        );
        let pointer_fill =
            crate::text_selection::visuals::pointer_row_fill(&ctx.style_of(crate::Theme::Dark).visuals);
        let run = |time: f64, events: Vec<Event>| -> FullOutput {
            let mut output = ctx.run_ui(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    for (top, text) in [
                        (20.0, "first label row text"),
                        (80.0, "second label row text"),
                    ] {
                        let rect = Rect::from_min_size(pos2(20.0, top), vec2(400.0, 40.0));
                        ui.scope_builder(
                            crate::UiBuilder::new()
                                .max_rect(rect)
                                .layout(crate::Layout::top_down(crate::Align::Min)),
                            |ui| {
                                ui.add(
                                    Label::new(RichText::new(text).monospace())
                                        .selectable(true)
                                        .min_width(rect.width())
                                        .wrap_mode(TextWrapMode::Extend),
                                );
                            },
                        );
                    }
                },
            );
            output.textures_delta.clear();
            output
        };

        let output = run(0.10, Vec::new());
        let first = text_shape(&output, "first label");
        let second = text_shape(&output, "second label");
        let first_start = row_point(first, 0, 3.0);
        let first_inside = row_point(first, 0, 120.0);
        let second_end = row_point(second, 0, 140.0);
        let second_top = second.pos.y;
        let second_height = second.galley.size().y;
        drop(output);

        let move_to = |pos| Event::PointerMoved(pos);
        let press = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        };

        let _ = run(0.11, vec![move_to(first_start)]);
        let _ = run(0.12, vec![press(first_start)]);
        let _ = run(0.125, Vec::new());
        let _ = run(0.126, vec![move_to(first_inside)]);
        let _ = run(0.13, vec![move_to(second_end)]);
        let output = run(0.60, Vec::new());
        let before = selection_bounds(&output, "second label", pointer_fill)
            .or_else(|| selection_bounds(&output, "second label", wash))
            .expect("the second label must be part of the live selection");

        // Shrink the selection back into the first label while the primary button stays down.
        let _ = run(0.61, vec![move_to(first_inside)]);
        let output = run(0.75, Vec::new());
        let middle = selection_bounds(&output, "second label", wash)
            .expect("the departing second label must still be painted mid-shrink");
        assert!(
            middle.width() < before.width(),
            "the departing label must retract horizontally"
        );
        assert!(
            middle.top() >= second_top - 2.0
                && middle.bottom() <= second_top + second_height + 2.0,
            "the departing label must retract locally, not fly toward the old press: {middle:?}"
        );
    }

    #[test]
    fn a_shrunk_label_selection_does_not_restore_dropped_labels_for_its_menu() {
        let ctx = Context::default();
        let wash = Color32::from_rgb(7, 77, 177);
        ctx.all_styles_mut(|style| {
            style.visuals.selection.bg_fill = wash;
            style.interaction.multi_widget_text_select = true;
        });
        set_text_motion(
            &ctx,
            Some(TextMotion {
                caret_seconds: 0.12,
                selection_seconds: 0.20,
                ease: linear,
            }),
        );
        let run = |time: f64, events: Vec<Event>| -> FullOutput {
            let mut output = ctx.run_ui(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    for (top, text) in [
                        (20.0, "first label row text"),
                        (80.0, "second label row text"),
                    ] {
                        let rect = Rect::from_min_size(pos2(20.0, top), vec2(400.0, 40.0));
                        ui.scope_builder(
                            crate::UiBuilder::new()
                                .max_rect(rect)
                                .layout(crate::Layout::top_down(crate::Align::Min)),
                            |ui| {
                                ui.add(
                                    Label::new(RichText::new(text).monospace())
                                        .selectable(true)
                                        .min_width(rect.width())
                                        .wrap_mode(TextWrapMode::Extend),
                                );
                            },
                        );
                    }
                },
            );
            output.textures_delta.clear();
            output
        };

        let output = run(0.10, Vec::new());
        let first = text_shape(&output, "first label");
        let second = text_shape(&output, "second label");
        let first_start = row_point(first, 0, 3.0);
        let first_inside = row_point(first, 0, 80.0);
        let second_end = row_point(second, 0, 140.0);
        drop(output);

        let move_to = |pos| Event::PointerMoved(pos);
        let press = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        };
        let release = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        };

        // Forward drag across both labels, then back to a selection wholly in the first label.
        let _ = run(0.11, vec![move_to(first_start)]);
        let _ = run(0.12, vec![press(first_start)]);
        let _ = run(0.125, vec![move_to(first_inside)]);
        let _ = run(0.13, vec![move_to(second_end)]);
        let output = run(0.20, Vec::new());
        let pointer_fill = crate::text_selection::visuals::pointer_row_fill(
            &ctx.style_of(crate::Theme::Dark).visuals,
        );
        assert!(
            shape_paints(&output, "second label", wash)
                || shape_paints(&output, "second label", pointer_fill),
            "the forward drag must reach the second label"
        );
        let _ = run(0.21, vec![move_to(first_inside)]);
        let _ = run(0.22, vec![release(first_inside)]);
        let output = run(0.60, Vec::new());
        assert!(
            shape_paints(&output, "first label", wash),
            "the shrunken selection must stay in the first label"
        );
        assert!(
            !shape_paints(&output, "second label", wash),
            "the second label was dropped by the shrink and must not paint"
        );

        // Opening the selection's context menu asks the labels for a copy pass while preserving
        // the highlight, every frame the menu stays open. That fallback must not resurrect the
        // dropped second label's old range, not even after its motion has had time to play.
        for time in [0.61, 0.70, 0.80, 0.90] {
            ctx.plugin::<crate::text_selection::LabelSelectionState>()
                .lock()
                .request_copy();
            let output = run(time, Vec::new());
            assert!(
                shape_paints(&output, "first label", wash),
                "the kept selection must still paint for its menu at {time}"
            );
            assert!(
                !shape_paints(&output, "second label", wash),
                "the context menu must not restore a label the shrink already dropped (frame {time})"
            );
        }
        let output = run(1.0, Vec::new());
        assert!(
            shape_paints(&output, "first label", wash),
            "the kept selection must still paint for its menu"
        );
        assert!(
            !shape_paints(&output, "second label", wash),
            "the context menu must not restore a label the shrink already dropped"
        );
    }

    #[test]
    fn clicking_inside_a_label_selection_collapses_toward_the_click_like_an_outside_click() {
        let ctx = Context::default();
        let wash = Color32::from_rgb(7, 77, 177);
        ctx.all_styles_mut(|style| {
            style.visuals.selection.bg_fill = wash;
        });
        set_text_motion(
            &ctx,
            Some(TextMotion {
                caret_seconds: 0.12,
                selection_seconds: 0.40,
                ease: linear,
            }),
        );
        let label_text = "inside click selection target";
        let run = |time: f64, events: Vec<Event>| -> FullOutput {
            let mut output = ctx.run_ui(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let rect = Rect::from_min_size(pos2(20.0, 20.0), vec2(500.0, 40.0));
                    ui.scope_builder(
                        crate::UiBuilder::new()
                            .max_rect(rect)
                            .layout(crate::Layout::top_down(crate::Align::Min)),
                        |ui| {
                            ui.add(
                                Label::new(RichText::new(label_text).monospace())
                                    .selectable(true)
                                    .min_width(rect.width()),
                            );
                        },
                    );
                },
            );
            output.textures_delta.clear();
            output
        };

        let output = run(0.10, Vec::new());
        let label = text_shape(&output, "inside click");
        let start = row_point(label, 0, 3.0);
        let end = label.pos
            + label.galley.rows[0].pos.to_vec2()
            + vec2(label.galley.rows[0].row.size.x - 3.0, label.galley.rows[0].row.size.y * 0.5);
        drop(output);

        let move_to = |pos| Event::PointerMoved(pos);
        let press = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        };
        let release = |pos| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        };

        let _ = run(0.11, vec![move_to(start)]);
        let _ = run(0.12, vec![press(start)]);
        let _ = run(0.13, vec![move_to(end)]);
        let _ = run(0.14, vec![release(end)]);
        let output = run(0.60, Vec::new());
        let before = selection_bounds(&output, "inside click", wash)
            .expect("the settled label selection must be painted");
        let click = pos2(before.right() - 4.0, before.top() + 2.0);

        // The app holds an inside press open until release, then clears the selection on a
        // click. The press remains inside the highlight throughout.
        ctx.plugin::<crate::text_selection::LabelSelectionState>()
            .lock()
            .hold_selection(true);
        let _ = run(0.61, vec![move_to(click), press(click)]);
        for time in [0.62, 0.63] {
            ctx.plugin::<crate::text_selection::LabelSelectionState>()
                .lock()
                .hold_selection(true);
            let _ = run(time, Vec::new());
        }
        {
            let plugin = ctx.plugin::<crate::text_selection::LabelSelectionState>();
            let mut guard = plugin.lock();
            guard.clear_selection();
            guard.hold_selection(false);
        }
        let _ = run(0.64, vec![release(click)]);
        let output = run(0.84, Vec::new());
        let middle = selection_bounds(&output, "inside click", wash)
            .expect("the inside-click collapse must still be visible mid-way");
        let before_center = before.center();
        let middle_center = middle.center();
        assert!(
            (middle_center.x - click.x).abs() < (before_center.x - click.x).abs(),
            "the inside-click collapse must move toward the click's x"
        );
        assert!(
            (middle_center.y - click.y).abs() < (before_center.y - click.y).abs(),
            "the inside-click collapse must move toward the click's y"
        );
        assert!(middle.width() < before.width());
        assert!(middle.height() < before.height());

        let output = run(1.10, Vec::new());
        assert!(selection_bounds(&output, "inside click", wash).is_none());
    }

}
