//! Short, interruptible transitions. Idle controls never schedule repaint work.
//!
//! One clock and one curve for everything that moves: things arrive decelerating and leave faster
//! than they came. Controls answer on the quick clock, rows and sheets on the swift clock, and
//! surfaces that travel on the calm clock. Entrances fade and move on the same clock, so a panel
//! never scales while its opacity is already settled.
//!
//! The four clocks below are the interface's primitives. A few one-off surface classes (a settled
//! reply, a toast, and the usage chart's staggered bars) keep their own named durations here so no
//! screen invents a speed in points or seconds. The opening splash film is the one surface whose
//! schedule stays with its renderer (`brand_motion`): its phase table mirrors upstream FreeHand's
//! opening film verbatim, and it borrows this module's curve and the host's input time.

/// One turn of a working indicator (the composer's attachment ring). A cadence, not a transition
/// clock: the ring is an indefinite wait, and a turn a second is what the eye reads as "working".
pub const WORKING_RING_SECONDS: f32 = 1.0;

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use egui::emath::TSTransform;
use egui::epaint::ClippedShape;
use egui::layers::{LayerId, ShapeIdx};
use egui::{Color32, Context, Id, Pos2, Rect, Shape, Vec2};

/// Controls: a hover, a press, a switch.
pub const CONTROL_SECONDS: f32 = 0.12;
/// Rows, plates and sheets.
pub const SLIDE_SECONDS: f32 = 0.18;
/// A surface appearing in place.
pub const ENTER_SECONDS: f32 = 0.18;
/// Surfaces that travel: the drawer, the overlay sidebar, a fresh message.
pub const CALM_SECONDS: f32 = 0.26;
/// The docked sidebar leaves on a slower clock (about 60 % of its arrival speed) so the title
/// bar, log and composer can follow its edge without feeling like a snap.
pub const SIDEBAR_EXIT_SECONDS: f32 = CALM_SECONDS / 0.6;
/// A finished reply settling into the log, from 55% opacity.
pub const SETTLE_SECONDS: f32 = 0.22;
/// A toast's arrival; its curve overshoots and its exit uses `ENTER_SECONDS`.
pub const TOAST_SECONDS: f32 = 0.30;
/// A copy confirmation dwells this long before returning to the copy glyph.
pub const COPY_FEEDBACK_SECONDS: f64 = 1.2;
/// The sidebar search debounce. A text-entry dwell, not a transition clock.
pub const SEARCH_TYPING_SECONDS: f32 = 0.18;
/// The usage chart's bars rise on this clock, one after another.
pub const CHART_SECONDS: f32 = 0.5;
/// A jump across a long surface (a timeline tick, a find match): the distance sets the clock,
/// between a row's slide and a little longer than a surface's travel.
pub const JUMP_SECONDS_MIN: f32 = SLIDE_SECONDS;
pub const JUMP_SECONDS_MAX: f32 = 0.42;
pub const JUMP_POINTS_PER_SECOND: f32 = 2600.0;
/// The gap between consecutive chart bars, capped at `STAGGER_MAX_SECONDS`.
pub const STAGGER_SECONDS: f32 = 0.012;
pub const STAGGER_MAX_SECONDS: f32 = 0.3;
/// How far a popover starts from its resting size, as a fraction of it.
pub const POP_FROM: f32 = 0.96;
/// How far a sheet starts from its resting size, and how far below it.
pub const DIALOG_FROM_SCALE: f32 = 0.98;
pub const DIALOG_FROM_Y: f32 = 8.0;
/// How far rising content starts below its resting place, in points.
pub const RISE_FROM: f32 = 6.0;
/// How far the outgoing viewport sinks while it fades out, in points.
pub const SINK_TO: f32 = RISE_FROM * 2.0;
/// How long the outgoing viewport sinks and fades before the replacement is revealed.
pub const DEPARTURE_EXIT_SECONDS: f32 = SLIDE_SECONDS;
/// How long the replacement rises and fades in after the outgoing viewport is gone.
pub const DEPARTURE_ENTER_SECONDS: f32 = CALM_SECONDS;
/// How far a drawer or the overlay sidebar starts from its edge, in points.
pub const DRAWER_FROM: f32 = 18.0;
/// How far a closing popover returns toward its anchor, as a fraction of its resting size.
pub const POP_TO: f32 = 0.96;
/// How far a closing sheet steps back before it is gone.
pub const DIALOG_TO_SCALE: f32 = 0.98;
pub const DIALOG_TO_Y: f32 = 8.0;

const MAX_EXIT_LAYERS: usize = 32;
const MAX_EXIT_SHAPES: usize = 4096;

fn policy_id() -> Id {
    Id::unique("barehand-motion-enabled")
}

/// The host supplies the OS accessibility preference; tests may force deterministic motion.
pub fn set_enabled(ctx: &Context, enabled: bool) {
    let changed = ctx.data_mut(|data| {
        if data.get_temp::<bool>(policy_id()) == Some(enabled) {
            return false;
        }
        data.insert_temp(policy_id(), enabled);
        if !enabled {
            data.remove::<MotionCache>(cache_id());
            data.remove::<DepartureCache>(departure_cache_id());
            // Shape mirrors hold cloned painted shapes with their galleys and meshes. They are
            // only useful while motion is enabled; release them with the transition caches.
            data.remove::<PresenceCache>(presence_id());
        }
        true
    });
    if changed {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.style_mut_of(theme, |style| {
                style.animation_time = if enabled { CONTROL_SECONDS } else { 0.0 };
            });
        }
    }
    egui::text_selection::set_text_motion(
        ctx,
        enabled.then_some(egui::text_selection::TextMotion {
            caret_seconds: CONTROL_SECONDS,
            selection_seconds: SLIDE_SECONDS,
            ease,
        }),
    );
}

pub fn enabled(ctx: &Context) -> bool {
    ctx.data(|data| data.get_temp::<bool>(policy_id()).unwrap_or(true))
}

/// Symmetric easing stays continuous when a hover or toggle reverses mid-flight.
pub fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Evaluate a CSS-style cubic-bezier(x1, y1, x2, y2) timing curve at progress `t`.
pub fn bezier(t: f32, (x1, y1): (f32, f32), (x2, y2): (f32, f32)) -> f32 {
    // The ends are exact, so a settled transition is exactly its target and never repaints again.
    if t <= 0.0 {
        return 0.0;
    }
    if t >= 1.0 {
        return 1.0;
    }
    // x is monotone in the parameter, so a fixed bisection is exact enough and branch-free.
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..24 {
        let s = (low + high) * 0.5;
        let x = 3.0 * (1.0 - s) * (1.0 - s) * s * x1 + 3.0 * (1.0 - s) * s * s * x2 + s * s * s;
        if x < t {
            low = s;
        } else {
            high = s;
        }
    }
    let s = (low + high) * 0.5;
    (3.0 * (1.0 - s) * (1.0 - s) * s * y1 + 3.0 * (1.0 - s) * s * s * y2 + s * s * s).clamp(0.0, 1.5)
}

/// The reference's one curve for things that arrive: `cubic-bezier(.2, .8, .2, 1)`.
pub fn ease(t: f32) -> f32 {
    bezier(t, (0.2, 0.8), (0.2, 1.0))
}

/// A toast's arrival, which overshoots its resting place by a hair: `cubic-bezier(.2, .9, .25, 1.08)`.
pub fn toast_ease(t: f32) -> f32 {
    bezier(t, (0.2, 0.9), (0.25, 1.08))
}

/// The composer model chip's opening is one named surface class: the chip rises on this clock and
/// its icon and name leave the pill in a staggered drop. The outer progress is eased by
/// [`fraction_with`]; these helpers shape the staged drop inside it.
pub const MODEL_CHIP_SECONDS: f32 = 0.44;
pub const MODEL_CHIP_ICON_START: f32 = 0.0;
pub const MODEL_CHIP_NAME_START: f32 = 0.14;
const MODEL_CHIP_FALL_SPAN: f32 = 0.62;

/// One element's normalized progress in the model chip's choreography.
fn model_chip_stage(progress: f32, start: f32) -> f32 {
    ((progress.clamp(0.0, 1.0) - start) / MODEL_CHIP_FALL_SPAN).clamp(0.0, 1.0)
}

/// The downward travel of an icon or name while the model chip opens.
pub fn model_chip_drop(progress: f32, start: f32, power: f32) -> f32 {
    model_chip_stage(progress, start).powf(power)
}

/// A small sideways bow while an element falls, returning to its column when it reaches the edge.
pub fn model_chip_swing(progress: f32, start: f32, amount: f32) -> f32 {
    amount * (std::f32::consts::PI * model_chip_stage(progress, start)).sin()
}

/// Closed is `up`; opening turns the icon half a rotation counter-clockwise until it is `down`.
pub fn model_chip_chevron(progress: f32) -> f32 {
    -std::f32::consts::PI * progress.clamp(0.0, 1.0)
}

const MAX_TRANSITIONS: usize = 512;

/// The frame clock a transition is evaluated at.
#[derive(Clone, Copy)]
struct Clock {
    now: f64,
    dt: f32,
    frame: u64,
}

impl Clock {
    fn new(now: f64, dt: f32, frame: u64) -> Self {
        Self { now, dt, frame }
    }
}

fn input_clock(ctx: &Context) -> Clock {
    let (now, dt) = ctx.input(|input| (input.time, input.stable_dt));
    Clock::new(now, dt, ctx.cumulative_frame_nr())
}

#[derive(Clone, Copy)]
struct Tracked<T> {
    state: T,
    last_seen: f64,
    last_frame: u64,
}

/// One bound and visibility policy for every transition kind. A surface returning after an
/// absent frame must not interpolate from geometry/state belonging to its previous layout.
fn track<T: Copy>(entries: &mut HashMap<Id, Tracked<T>>, id: Id, clock: Clock, initial: T) -> &mut Tracked<T> {
    let (now, frame) = (clock.now, clock.frame);
    if entries.len() >= MAX_TRANSITIONS
        && !entries.contains_key(&id)
        && let Some(oldest) = entries
            .iter()
            .min_by(|a, b| a.1.last_seen.total_cmp(&b.1.last_seen))
            .map(|(id, _)| *id)
    {
        entries.remove(&oldest);
    }
    let entry = entries.entry(id).or_insert(Tracked {
        state: initial,
        last_seen: now,
        last_frame: frame,
    });
    if frame > entry.last_frame.saturating_add(1) || now < entry.last_seen {
        *entry = Tracked {
            state: initial,
            last_seen: now,
            last_frame: frame,
        };
    }
    entry
}

#[derive(Clone, Copy)]
struct Toggle {
    from: f32,
    progress: f32,
    on: bool,
}

impl Toggle {
    fn value(self) -> f32 {
        let target = f32::from(self.on);
        if self.progress >= 1.0 {
            target
        } else {
            self.from + (target - self.from) * ease(self.progress)
        }
    }
}

#[derive(Default, Clone)]
struct MotionCache {
    toggles: HashMap<Id, Tracked<Toggle>>,
    rectangles: HashMap<Id, Tracked<RectTransition>>,
    fractions: HashMap<Id, Tracked<FractionTransition>>,
    scalars: HashMap<Id, Tracked<ScalarTransition>>,
    appearances: HashMap<Id, Tracked<f64>>,
}

#[derive(Clone, Copy)]
enum ToggleKind {
    Control,
    Hover,
    SlideHover,
    RowHover,
    RowSelection,
}

impl MotionCache {
    /// A row lights up at once and fades out behind the pointer; a control eases both ways.
    fn boolean(&mut self, id: Id, on: bool, clock: Clock, kind: ToggleKind) -> f32 {
        use ToggleKind::*;
        let hover = matches!(kind, Hover | SlideHover | RowHover);
        let row = matches!(kind, RowHover | RowSelection);
        let (now, dt, frame) = (clock.now, clock.dt, clock.frame);
        // Rows enter instantly: an untouched, unselected row has no state to remember.
        let transient = hover || row;
        if transient && !on && !self.toggles.contains_key(&id) {
            return 0.0;
        }
        let target = if on { 1.0 } else { 0.0 };
        let fresh = self
            .toggles
            .get(&id)
            .is_none_or(|entry| frame > entry.last_frame.saturating_add(1) || now < entry.last_seen);
        let entry = track(
            &mut self.toggles,
            id,
            clock,
            Toggle {
                from: if hover { 0.0 } else { target },
                progress: if hover { 0.0 } else { 1.0 },
                on,
            },
        );
        let elapsed = ((now - entry.last_seen) as f32).max(0.0).min(dt.max(0.0));
        // Start a fresh hover gently, but never advance twice for the same timestamp/pass.
        let elapsed = if hover && on && fresh { dt.max(0.0) } else { elapsed };
        // Retarget from the displayed value. Mirroring an unfinished easing
        // parameter changes luminance even when no time has elapsed.
        if entry.state.on != on {
            entry.state = Toggle {
                from: entry.state.value(),
                progress: 0.0,
                on,
            };
        }
        if row && on {
            entry.state.progress = 1.0;
        } else {
            let seconds = match kind {
                Control | Hover => CONTROL_SECONDS,
                SlideHover | RowHover | RowSelection => SLIDE_SECONDS,
            };
            entry.state.progress = (entry.state.progress + elapsed / seconds).min(1.0);
        }
        entry.last_seen = now;
        entry.last_frame = frame;
        let value = entry.state.value();
        if transient && !on && value == 0.0 {
            self.toggles.remove(&id);
        }
        value
    }
}

fn cache_id() -> Id {
    Id::unique("barehand-motion-cache")
}

fn boolean(ctx: &Context, id: Id, on: bool, kind: ToggleKind) -> f32 {
    if !enabled(ctx) {
        return if on { 1.0 } else { 0.0 };
    }
    let clock = input_clock(ctx);
    let value = ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<MotionCache>(cache_id())
            .boolean(id, on, clock, kind)
    });
    if value != if on { 1.0 } else { 0.0 } {
        ctx.request_repaint();
    }
    value
}

/// A control's state: eased in and out on the quick clock.
pub fn toggle(ctx: &Context, id: Id, on: bool) -> f32 {
    boolean(ctx, id, on, ToggleKind::Control)
}

/// Quiet controls do not reserve cache entries until first interaction; first hover still eases in.
pub fn hover(ctx: &Context, id: Id, on: bool) -> f32 {
    boolean(ctx, id, on, ToggleKind::Hover)
}

/// Contents that travel within a row ease in both directions on the slide clock.
pub fn slide_hover(ctx: &Context, id: Id, on: bool) -> f32 {
    boolean(ctx, id, on, ToggleKind::SlideHover)
}

/// A list row's hover: it lights up at once under the pointer and fades out behind it.
pub fn row_hover(ctx: &Context, id: Id, on: bool) -> f32 {
    boolean(ctx, id, on, ToggleKind::RowHover)
}

/// A list row's selection: it appears at once and leaves on the row clock.
pub fn row_selected(ctx: &Context, id: Id, on: bool) -> f32 {
    boolean(ctx, id, on, ToggleKind::RowSelection)
}

#[derive(Clone, Copy)]
struct FractionTransition {
    from: f32,
    target: f32,
    seconds: f32,
    started: f64,
}

impl FractionTransition {
    fn sample(self, now: f64) -> f32 {
        if now - self.started >= f64::from(self.seconds) {
            return self.target;
        }
        self.from + (self.target - self.from) * ease(((now - self.started) / f64::from(self.seconds)) as f32)
    }
}

/// A reversible eased fraction for bounded disclosures. Hit targets/layout remain the caller's
/// responsibility; first use and reappearance start at the target. Stable ids are required.
pub fn fraction(ctx: &Context, id: Id, target: f32) -> f32 {
    fraction_with(ctx, id, target, SLIDE_SECONDS)
}

/// [`fraction`] with an explicit clock, for larger surfaces that arrive on the calm clock.
pub fn fraction_with(ctx: &Context, id: Id, target: f32, seconds: f32) -> f32 {
    let target = if target.is_finite() {
        target.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if !enabled(ctx) {
        return target;
    }
    let clock = input_clock(ctx);
    let now = clock.now;
    let value = ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<MotionCache>(cache_id());
        let entry = track(
            &mut cache.fractions,
            id,
            clock,
            FractionTransition {
                from: target,
                target,
                seconds,
                started: now,
            },
        );
        let state = &mut entry.state;
        let current = state.sample(now);
        if state.target != target || state.seconds != seconds {
            *state = FractionTransition {
                from: current,
                target,
                seconds,
                started: now,
            };
        }
        entry.last_seen = clock.now;
        entry.last_frame = clock.frame;
        state.sample(now)
    });
    if value != target {
        ctx.request_repaint();
    }
    value
}

/// Whether a fraction transition has reached `target`, without starting or retaining one.
///
/// A viewport can skip an off-screen node whose disclosure is closed by checking this without
/// registering one cache entry per skipped node. An unregistered transition is at its target on
/// first use, so `true` is also the correct answer for an unknown id.
pub fn fraction_at_rest(ctx: &Context, id: Id, target: f32) -> bool {
    if !enabled(ctx) {
        return true;
    }
    let clock = input_clock(ctx);
    ctx.data(|data| {
        // get_temp clones the entire cache, including every row transition.
        let key = egui::util::id_type_map::RawKey::new::<MotionCache>(cache_id());
        let Some(cache) = data
            .get_temp_raw(key)
            .and_then(|value| value.downcast_ref::<MotionCache>())
        else {
            return true;
        };
        cache
            .fractions
            .get(&id)
            .is_none_or(|entry| (entry.state.sample(clock.now) - target).abs() <= 1e-4)
    })
}

#[derive(Clone, Copy)]
struct ScalarTransition {
    from: f32,
    target: f32,
    seconds: f32,
    started: f64,
}

impl ScalarTransition {
    fn sample(self, now: f64) -> f32 {
        if now - self.started >= f64::from(self.seconds) {
            return self.target;
        }
        self.from + (self.target - self.from) * ease(((now - self.started) / f64::from(self.seconds)) as f32)
    }
}

/// A reversible eased scalar for layout measurements (a composer's height, a section's measured
/// extent). Call it every frame so a closed value can start from zero when it is reopened.
pub fn scalar(ctx: &Context, id: Id, target: f32) -> f32 {
    scalar_with(ctx, id, target, SLIDE_SECONDS)
}

/// [`scalar`] with an explicit clock.
pub fn scalar_with(ctx: &Context, id: Id, target: f32, seconds: f32) -> f32 {
    let target = if target.is_finite() { target.max(0.0) } else { 0.0 };
    if !enabled(ctx) {
        return target;
    }
    let clock = input_clock(ctx);
    let now = clock.now;
    let value = ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<MotionCache>(cache_id());
        let entry = track(
            &mut cache.scalars,
            id,
            clock,
            ScalarTransition {
                from: target,
                target,
                seconds,
                started: now,
            },
        );
        let state = &mut entry.state;
        let current = state.sample(now);
        if state.target != target || state.seconds != seconds {
            *state = ScalarTransition {
                from: current,
                target,
                seconds,
                started: now,
            };
        }
        entry.last_seen = now;
        entry.last_frame = clock.frame;
        state.sample(now)
    });
    if value != target {
        ctx.request_repaint();
    }
    value
}

/// A reversible eased scalar whose first sample starts at `origin` rather than at its target.
///
/// [`scalar`] starts at the target the first time an id is used, which is right for a measurement
/// that is already where it should be. A travel starts where the reader is: pass the current value
/// as `origin` on every call and the destination as it is known now. Later calls retarget from
/// whatever is on screen, exactly like [`scalar`], and an id that was absent for a frame starts
/// again from `origin`. Give every travel its own id, so a new one never inherits the last one's
/// resting place.
pub fn travel(ctx: &Context, id: Id, origin: f32, target: f32, seconds: f32) -> f32 {
    let target = if target.is_finite() { target } else { origin };
    let origin = if origin.is_finite() { origin } else { target };
    if !enabled(ctx) {
        return target;
    }
    let clock = input_clock(ctx);
    let now = clock.now;
    let value = ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<MotionCache>(cache_id());
        let entry = track(
            &mut cache.scalars,
            id,
            clock,
            ScalarTransition {
                from: origin,
                target: origin,
                seconds,
                started: now,
            },
        );
        let state = &mut entry.state;
        let current = state.sample(now);
        if state.target != target || state.seconds != seconds {
            *state = ScalarTransition {
                from: current,
                target,
                seconds,
                started: now,
            };
        }
        entry.last_seen = now;
        entry.last_frame = clock.frame;
        state.sample(now)
    });
    if value != target {
        ctx.request_repaint();
    }
    value
}

/// 0 to 1 on a surface's clock when it reappears after an absent frame; resizing and reflow never
/// restart it.
fn entrance(ctx: &Context, id: Id, seconds: f32, delay: f32) -> f32 {
    if !enabled(ctx) {
        return 1.0;
    }
    let clock = input_clock(ctx);
    let now = clock.now;
    let value = ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<MotionCache>(cache_id());
        let entry = track(&mut cache.appearances, id, clock, now);
        entry.last_seen = now;
        entry.last_frame = clock.frame;
        ease(((now - entry.state - f64::from(delay)) / f64::from(seconds)) as f32)
    });
    if value < 1.0 {
        ctx.request_repaint();
    }
    value
}

/// The same clock as an entrance, started `delay` seconds after the surface first appears: one
/// staggered group (a chart's bars) shares a frame and arrives one after another.
pub fn delayed(ctx: &Context, id: Id, seconds: f32, delay: f32) -> f32 {
    entrance(ctx, id, seconds, delay)
}

/// What one surface does when it arrives: the clock its fade and its movement share.
#[derive(Clone, Copy)]
pub struct Entrance {
    id: Id,
    seconds: f32,
}

impl Entrance {
    /// A popover, a menu or a sheet appearing in place.
    pub fn swift(id: Id) -> Self {
        Self {
            id,
            seconds: ENTER_SECONDS,
        }
    }

    /// A surface that travels: the drawer, the overlay sidebar, a fresh message.
    pub fn calm(id: Id) -> Self {
        Self {
            id,
            seconds: CALM_SECONDS,
        }
    }

    /// The opacity to multiply the surface by. Call it once per frame, before the others.
    pub fn opacity(self, ctx: &Context) -> f32 {
        entrance(ctx, self.id, self.seconds, 0.0)
    }

    /// Scale what was painted since `mark` from `POP_FROM` to its resting size around `anchor`.
    pub fn pop(self, ctx: &Context, layer: LayerId, mark: usize, anchor: Pos2) {
        let t = self.opacity(ctx);
        if t < 1.0 {
            transform_since(ctx, layer, mark, scale_around(t, anchor, POP_FROM));
        }
    }

    /// The same arrival for a popup that owns its layer, frame and shadow included.
    pub fn pop_layer(self, ctx: &Context, layer: LayerId, anchor: Pos2) {
        let t = self.opacity(ctx);
        if t < 1.0 {
            ctx.transform_layer_shapes_after_rounding(layer, scale_around(t, anchor, POP_FROM));
        }
    }

    /// A sheet comes forward: `DIALOG_FROM_Y` low and at `DIALOG_FROM_SCALE`, about its centre.
    pub fn dialog(self, ctx: &Context, layer: LayerId, mark: usize, center: Pos2) {
        let t = self.opacity(ctx);
        if t < 1.0 {
            transform_since(ctx, layer, mark, dialog_transform(t, center));
        }
    }

    /// The same arrival for a sheet that owns its layer.
    pub fn dialog_layer(self, ctx: &Context, layer: LayerId, center: Pos2) {
        let t = self.opacity(ctx);
        if t < 1.0 {
            ctx.transform_layer_shapes_after_rounding(layer, dialog_transform(t, center));
        }
    }

    /// Start what was painted since `mark` `offset` points away from its resting place.
    pub fn settle(self, ctx: &Context, layer: LayerId, mark: usize, offset: Vec2) {
        let t = self.opacity(ctx);
        if t < 1.0 {
            transform_since(ctx, layer, mark, TSTransform::from_translation(offset * (1.0 - t)));
        }
    }

    /// The same arrival for a surface that owns its layer.
    pub fn settle_layer(self, ctx: &Context, layer: LayerId, offset: Vec2) {
        let t = self.opacity(ctx);
        if t < 1.0 {
            ctx.transform_layer_shapes_after_rounding(layer, TSTransform::from_translation(offset * (1.0 - t)));
        }
    }
}

fn scale_around(t: f32, anchor: Pos2, from: f32) -> TSTransform {
    let scale = from + (1.0 - from) * t;
    TSTransform {
        scaling: scale,
        translation: anchor.to_vec2() * (1.0 - scale),
    }
}

fn dialog_transform(t: f32, center: Pos2) -> TSTransform {
    let scale = scale_around(t, center, DIALOG_FROM_SCALE);
    TSTransform {
        scaling: scale.scaling,
        translation: scale.translation + Vec2::new(0.0, DIALOG_FROM_Y * (1.0 - t)),
    }
}

/// Fade only when a surface reappears after an absent frame.
pub fn appear(ctx: &Context, id: Id) -> f32 {
    Entrance::swift(id).opacity(ctx)
}

/// The number of shapes `layer` holds right now. Paint a panel after a mark and
/// [`transform_since`] can move exactly that panel and nothing else on the layer.
pub fn mark(ctx: &Context, layer: LayerId) -> usize {
    ctx.graphics_mut(|graphics| graphics.entry(layer).next_idx().0)
}

/// Move, scale or rotate every shape painted on `layer` since `mark`, after tessellation and
/// pixel snapping. Hit rectangles and layout are untouched, and the rendering converges on the
/// untransformed one as the transform approaches identity, so a panel can arrive from a slightly
/// different place or size without its last frame jumping by a pixel.
pub fn transform_since(ctx: &Context, layer: LayerId, mark: usize, transform: TSTransform) {
    if transform == TSTransform::IDENTITY {
        return;
    }
    ctx.graphics_mut(|graphics| {
        let list = graphics.entry(layer);
        let end = list.next_idx();
        list.transform_after_rounding_range(ShapeIdx(mark), end, transform);
    });
}

/// Transform only the shapes painted between two marks. Used by the foreground presence layer to
/// move a closing panel while leaving its backdrop still.
fn transform_range(ctx: &Context, layer: LayerId, start: usize, end: usize, transform: TSTransform) {
    if end <= start
        || !transform.scaling.is_finite()
        || !transform.translation.x.is_finite()
        || !transform.translation.y.is_finite()
        || transform == TSTransform::IDENTITY
    {
        return;
    }
    ctx.graphics_mut(|graphics| {
        let list = graphics.entry(layer);
        list.transform_after_rounding_range(ShapeIdx(start), ShapeIdx(end), transform);
    });
}

#[derive(Clone)]
struct SurfaceShapes {
    /// How many leading source shapes form the full-window backdrop. They fade in place.
    backdrop: usize,
    body_rect: Rect,
    full_screen: bool,
}

#[derive(Clone)]
struct SurfaceEntry {
    /// The layer-local shapes exactly as painted, with `Shape::Noop` entries removed.
    source: Arc<Vec<ClippedShape>>,
    /// The layer's local-to-screen transform when `source` was captured.
    to_global: TSTransform,
    /// The screen the backdrop/body split and anchor were computed for.
    screen: Rect,
    shapes: SurfaceShapes,
    last_seen: u64,
    exit_started: Option<f64>,
    anchor: Pos2,
    dialog: bool,
}

/// Foreground surfaces (menus, popovers, sheets and dialogs) live in egui `Area` layers. The
/// entering transitions are owned by each surface; this mirror supplies the matching exit
/// transition without asking every screen to retain its closed state for another frame.
///
/// At the end of every pass each foreground area's shapes are compared by reference with the
/// mirror. Only an area whose shapes (or layer transform) changed is copied into the mirror, so a
/// settled menu, dialog or settings sheet costs a comparison rather than a clone every frame. A
/// layer that was present on an earlier pass and is missing now has its last painted shapes
/// replayed in a private layer, fading and stepping toward its anchor (or centre for a sheet) on
/// the same curve as the entrance. The replay is paint-only: closed controls never take input
/// again.
fn presence_id() -> Id {
    Id::unique("barehand-foreground-presence")
}

#[derive(Clone, Default)]
struct PresenceCache {
    surfaces: HashMap<LayerId, SurfaceEntry>,
    slides: HashMap<Id, SlideEntry>,
    /// Shape lists copied into the mirror because they were new or had changed.
    captured: u64,
    /// Passes in which a foreground area matched the mirror and was not copied.
    reused: u64,
    /// Individual shapes copied into the mirror (the cost the comparison avoids).
    cloned_shapes: u64,
    /// Slide shape lists copied into the mirror because they were new or had changed.
    slide_captured: u64,
    /// Passes in which a remembered slide matched the mirror and was not copied.
    slide_reused: u64,
    /// Individual shapes copied for slide exits.
    slide_cloned_shapes: u64,
}

#[derive(Clone)]
struct SlideEntry {
    /// Layer-local shapes exactly as painted.
    source: Arc<Vec<ClippedShape>>,
    /// The layer's local-to-screen transform when `source` was captured.
    to_global: TSTransform,
    last_seen: u64,
    exit_started: Option<f64>,
    offset: Vec2,
    seconds: f32,
    /// Slides that belong to one container can be cancelled together when that container leaves
    /// as a whole (a sidebar collapsing), rather than replaying its last content as an exit.
    group: Id,
}

fn foreground_layers(ctx: &Context) -> Vec<LayerId> {
    ctx.memory(|memory| memory.areas().visible_layer_ids().into_iter().collect())
}

/// The bounds a source shape paints at after the capture-time layer transform.
///
/// `ClippedShape::transform` moves the geometry when there is no tessellation transform, and
/// otherwise folds the layer transform into `transform_after_tessellation` and leaves the geometry
/// alone. Reproducing that here keeps the backdrop/body split identical without cloning the list.
fn captured_bounds(clipped: &ClippedShape, to_global: TSTransform) -> Rect {
    let bounds = clipped.shape.visual_bounding_rect();
    if clipped.transform_after_tessellation == TSTransform::IDENTITY {
        to_global.mul_rect(bounds)
    } else {
        bounds
    }
}

fn captured_rect(clipped: &ClippedShape, to_global: TSTransform) -> Option<Rect> {
    let rect = shape_rect(&clipped.shape)?;
    Some(if clipped.transform_after_tessellation == TSTransform::IDENTITY {
        to_global.mul_rect(rect)
    } else {
        rect
    })
}

/// Whether two painted shape lists are interchangeable for an exit replay.
///
/// Text galleys and meshes are behind `Arc`s that egui treats as immutable. Comparing their
/// pointers is therefore both exact and cheap: while the mirror holds its own clone the
/// allocation cannot be mutated in place, so a new pointer always means new content. Shapes that
/// can carry opaque, mutable callback state refuse to compare equal, so they are recaptured.
fn shape_eq(a: &Shape, b: &Shape) -> bool {
    match (a, b) {
        (Shape::Noop, Shape::Noop) => true,
        (Shape::Vec(a), Shape::Vec(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| shape_eq(a, b)),
        (Shape::Circle(a), Shape::Circle(b)) => a == b,
        (Shape::Ellipse(a), Shape::Ellipse(b)) => a == b,
        (
            Shape::LineSegment {
                points: a_points,
                stroke: a_stroke,
            },
            Shape::LineSegment {
                points: b_points,
                stroke: b_stroke,
            },
        ) => a_points == b_points && a_stroke == b_stroke,
        (Shape::Path(a), Shape::Path(b)) => a == b,
        (Shape::Band(a), Shape::Band(b)) => a == b,
        (Shape::Rect(a), Shape::Rect(b)) => a == b,
        (Shape::Text(a), Shape::Text(b)) => {
            a.pos == b.pos
                && Arc::ptr_eq(&a.galley, &b.galley)
                && a.underline == b.underline
                && a.fallback_color == b.fallback_color
                && a.override_text_color == b.override_text_color
                && a.opacity_factor == b.opacity_factor
                && a.angle == b.angle
        }
        (Shape::Mesh(a), Shape::Mesh(b)) => Arc::ptr_eq(a, b),
        (Shape::QuadraticBezier(a), Shape::QuadraticBezier(b)) => a == b,
        (Shape::CubicBezier(a), Shape::CubicBezier(b)) => a == b,
        (Shape::Callback(_), _) | (_, Shape::Callback(_)) => false,
        _ => false,
    }
}

fn clipped_shape_eq(a: &ClippedShape, b: &ClippedShape) -> bool {
    a.clip_rect == b.clip_rect
        && a.transform_after_tessellation == b.transform_after_tessellation
        && shape_eq(&a.shape, &b.shape)
}

/// Match a retained paint snapshot without cloning the current shapes. An
/// opaque callback always forces a new snapshot, even at the same position.
pub fn same_shapes<'a>(cached: &[ClippedShape], live: impl IntoIterator<Item = &'a ClippedShape>) -> bool {
    let mut index = 0;
    for shape in live {
        let Some(cached) = cached.get(index) else {
            return false;
        };
        if !clipped_shape_eq(cached, shape) {
            return false;
        }
        index += 1;
    }
    index == cached.len()
}

fn capture_surface(source: &[ClippedShape], to_global: TSTransform, screen: Rect) -> SurfaceShapes {
    // A sheet dims the window with one full-window rectangle painted before its panel. Keep that
    // rectangle out of the scaling body so the backdrop fades in place.
    let mut split = 0;
    while split < source.len() {
        let Some(rect) = captured_rect(&source[split], to_global) else {
            break;
        };
        if rect.expand(0.5).contains_rect(screen) && split < 2 {
            split += 1;
        } else {
            break;
        }
    }
    let mut body_rect = Rect::NOTHING;
    for clipped in &source[split..] {
        body_rect = body_rect.union(captured_bounds(clipped, to_global));
    }
    let full_screen = split > 0
        || (body_rect.is_positive()
            && body_rect.width() >= screen.width() * 0.72
            && body_rect.height() >= screen.height() * 0.72);
    SurfaceShapes {
        backdrop: split,
        body_rect,
        full_screen,
    }
}

fn shape_rect(shape: &Shape) -> Option<Rect> {
    match shape {
        Shape::Rect(rect) => Some(rect.rect),
        _ => None,
    }
}

/// Remember a just-painted range of shapes for a paired exit transition. This is for surfaces
/// that paint into the page's own layer (the Workbench drawer, for example) and therefore cannot be
/// discovered as a foreground `Area`. Call it every pass the surface is visible.
pub fn remember_slide(ctx: &Context, key: Id, layer: LayerId, range: Range<usize>, offset: Vec2, seconds: f32) {
    remember_slide_in(ctx, key, key, layer, range, offset, seconds);
}

/// [`remember_slide`] for content owned by a container. All slides in a `group` can be dropped
/// together with [`cancel_slides`] when their container leaves as a whole, so the container's
/// departure does not spawn an independent ghost for the content it was showing.
pub fn remember_slide_in(
    ctx: &Context,
    group: Id,
    key: Id,
    layer: LayerId,
    range: Range<usize>,
    offset: Vec2,
    seconds: f32,
) {
    if !enabled(ctx) || range.is_empty() {
        return;
    }
    let pass = ctx.cumulative_pass_nr();
    let to_global = ctx.layer_transform_to_global(layer).unwrap_or(TSTransform::IDENTITY);
    // Move the mirror out while the graphics store is read: both stores sit behind the
    // context's lock. Compare the live range with the retained one and only clone when it
    // changed, so a settled sidebar or drawer does not copy its shapes every pass.
    let mut cache = take_presence(ctx);
    let mut captured = None;
    let mut reused = false;
    ctx.graphics(|graphics| {
        let Some(list) = graphics.get(layer) else {
            return;
        };
        let live = || {
            list.all_entries()
                .skip(range.start)
                .take(range.end.saturating_sub(range.start).min(MAX_EXIT_SHAPES))
        };
        if let Some(entry) = cache.slides.get(&key)
            && entry.to_global == to_global
            && same_shapes(&entry.source, live())
        {
            reused = true;
            return;
        }
        let shapes = live().cloned().collect::<Vec<_>>();
        if !shapes.is_empty() {
            captured = Some(shapes);
        }
    });
    if let Some(shapes) = captured {
        if cache.slides.len() >= MAX_EXIT_LAYERS
            && !cache.slides.contains_key(&key)
            && let Some(oldest) = cache
                .slides
                .iter()
                .min_by_key(|(_, entry)| entry.last_seen)
                .map(|(key, _)| *key)
        {
            cache.slides.remove(&oldest);
        }
        cache.slide_captured += 1;
        cache.slide_cloned_shapes += shapes.len() as u64;
        cache.slides.insert(
            key,
            SlideEntry {
                source: Arc::new(shapes),
                to_global,
                last_seen: pass,
                exit_started: None,
                offset,
                seconds: seconds.max(f32::EPSILON),
                group,
            },
        );
    } else if reused {
        if let Some(entry) = cache.slides.get_mut(&key) {
            entry.last_seen = pass;
            entry.exit_started = None;
            entry.offset = offset;
            entry.seconds = seconds.max(f32::EPSILON);
            entry.group = group;
        }
        cache.slide_reused += 1;
    }
    restore_presence(ctx, cache);
}

// The cache and the graphics store share the context lock. Leave the box in
// egui's type map while comparing shapes; empty HashMaps need no storage.
fn take_presence(ctx: &Context) -> PresenceCache {
    ctx.data_mut(|data| std::mem::take(data.get_temp_mut_or_default::<PresenceCache>(presence_id())))
}

fn restore_presence(ctx: &Context, cache: PresenceCache) {
    ctx.data_mut(|data| *data.get_temp_mut_or_default::<PresenceCache>(presence_id()) = cache);
}

/// Drop every remembered slide in `group` so its content does not replay as an exit ghost when it
/// is next absent. Use this when the container those slides belong to is itself leaving.
pub fn cancel_slides(ctx: &Context, group: Id) {
    ctx.data_mut(|data| {
        let key = egui::util::id_type_map::RawKey::new::<PresenceCache>(presence_id());
        if let Some(cache) = data
            .get_temp_raw_mut(key)
            .and_then(|value| value.downcast_mut::<PresenceCache>())
        {
            cache.slides.retain(|_, entry| entry.group != group);
        }
    });
}

/// A one-shot transition for a viewport that is being replaced by a jump rather than a slide.
///
/// `remember_slide` assumes the source surface is refreshed every pass and starts its exit only
/// after it disappears. A viewport jump needs the opposite: capture the old view this pass, paint
/// it *over* the hidden new view next pass, and fade it away there. Only after the old view is
/// gone does the replacement rise in. The capture may also carry an opaque backdrop so the
/// replacement is hidden while the old view is still whole.
#[derive(Clone)]
struct DepartureEntry {
    shapes: Arc<Vec<ClippedShape>>,
    viewport: Rect,
    backdrop: Color32,
    offset: Vec2,
    /// Set on the first frame the departure is visible. The jump happens in that same frame, so
    /// the two stages share one clock.
    started: Option<f64>,
    created_at: f64,
}

/// The two clocks of a departure. `arriving` is zero until `leaving` reaches one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DepartureStage {
    /// Eased progress of the outgoing view sinking and fading out (0..=1).
    pub leaving: f32,
    /// Eased progress of the replacement rising and fading in (0..=1).
    pub arriving: f32,
}

#[derive(Clone, Default)]
struct DepartureCache {
    entries: HashMap<Id, DepartureEntry>,
}

fn departure_cache_id() -> Id {
    Id::unique("barehand-departures")
}

const MAX_DEPARTURES: usize = 8;

fn departure_ease(entry: &mut DepartureEntry, now: f64) -> Option<DepartureStage> {
    let started = *entry.started.get_or_insert(now);
    let elapsed = (now - started).max(0.0) as f32;
    let total = DEPARTURE_EXIT_SECONDS + DEPARTURE_ENTER_SECONDS;
    if elapsed >= total {
        return None;
    }
    if elapsed < DEPARTURE_EXIT_SECONDS {
        Some(DepartureStage {
            leaving: ease(elapsed / DEPARTURE_EXIT_SECONDS),
            arriving: 0.0,
        })
    } else {
        Some(DepartureStage {
            leaving: 1.0,
            arriving: ease((elapsed - DEPARTURE_EXIT_SECONDS) / DEPARTURE_ENTER_SECONDS),
        })
    }
}

/// Remember the view being replaced by a jump, together with the page-coloured cover that hides
/// the jump. Call this in the frame that still paints the old view, after the jump has been
/// scheduled. [`paint_departure`] replays it over the hidden replacement from the next frame on,
/// then [`departure_progress`] drives the replacement's own rise after the old view is gone.
///
/// `range` is in the local coordinates of `layer`; `viewport` is the rectangle the old view
/// occupied on that layer. Shapes are clipped to `viewport`, and the backdrop fills it.
pub fn remember_departure(
    ctx: &Context,
    key: Id,
    layer: LayerId,
    range: Range<usize>,
    viewport: Rect,
    backdrop: Color32,
    offset: Vec2,
) -> bool {
    if !enabled(ctx) {
        cancel_departure(ctx, key);
        return false;
    }
    if range.is_empty() || !viewport.is_positive() {
        return false;
    }
    let shapes = ctx.graphics(|graphics| {
        graphics.get(layer).map(|list| {
            list.all_entries()
                .skip(range.start)
                .take(range.end.saturating_sub(range.start).min(MAX_EXIT_SHAPES))
                .filter(|clipped| !matches!(clipped.shape, Shape::Noop))
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let Some(shapes) = shapes.filter(|shapes| !shapes.is_empty()) else {
        return false;
    };
    let now = ctx.input(|input| input.time);
    ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<DepartureCache>(departure_cache_id());
        if cache.entries.len() >= MAX_DEPARTURES
            && !cache.entries.contains_key(&key)
            && let Some(oldest) = cache
                .entries
                .iter()
                .min_by(|a, b| a.1.created_at.total_cmp(&b.1.created_at))
                .map(|(candidate, _)| *candidate)
        {
            cache.entries.remove(&oldest);
        }
        cache.entries.insert(
            key,
            DepartureEntry {
                shapes: Arc::new(shapes),
                viewport,
                backdrop,
                offset,
                started: None,
                created_at: now,
            },
        );
    });
    true
}

/// Eased progress of a pending departure, starting its clock on first use.
///
/// Call before painting the replacement, then [`paint_departure`] after painting it. While
/// `leaving < 1` the old view is still covering the viewport and the replacement should stay
/// hidden; only once `leaving == 1` does `arriving` drive its rise and fade-in. Returns `None`
/// when both stages are over.
pub fn departure_progress(ctx: &Context, key: Id) -> Option<DepartureStage> {
    if !enabled(ctx) {
        cancel_departure(ctx, key);
        return None;
    }
    let now = ctx.input(|input| input.time);
    let progress = ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<DepartureCache>(departure_cache_id());
        let entry = cache.entries.get_mut(&key)?;
        match departure_ease(entry, now) {
            Some(progress) => Some(progress),
            None => {
                cache.entries.remove(&key);
                None
            }
        }
    });
    if progress.is_some() {
        ctx.request_repaint();
    }
    progress
}

/// Paint a pending departure on top of what has already been painted in `layer`.
///
/// The call belongs after the arriving view and before later chrome, so the composer, header
/// treatment and menus are painted above the transition. Returns `true` while something was
/// painted; during the replacement's rise the entry is still cached but nothing is painted here.
pub fn paint_departure(ctx: &Context, key: Id, layer: LayerId) -> bool {
    if !enabled(ctx) {
        cancel_departure(ctx, key);
        return false;
    }
    let now = ctx.input(|input| input.time);
    let pending = ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<DepartureCache>(departure_cache_id());
        let entry = cache.entries.get_mut(&key)?;
        match departure_ease(entry, now) {
            Some(stage) if stage.leaving < 1.0 => Some((
                stage,
                Arc::clone(&entry.shapes),
                entry.viewport,
                entry.backdrop,
                entry.offset,
            )),
            Some(_) => None,
            None => {
                cache.entries.remove(&key);
                None
            }
        }
    });
    let Some((stage, shapes, viewport, backdrop, offset)) = pending else {
        return false;
    };
    let progress = stage.leaving;
    let start = mark(ctx, layer);
    let mut painter = ctx.layer_painter(layer);
    // The replacement stays hidden during this stage; the opaque page cover also guarantees the
    // old glyphs never mix with whatever is underneath while they sink through the viewport.
    painter.set_opacity(1.0);
    painter.set_clip_rect(viewport);
    painter.rect_filled(viewport, 0.0, backdrop);
    painter.set_opacity(1.0 - progress);
    for clipped in shapes.iter() {
        let clip = clipped.clip_rect.intersect(viewport);
        if !clip.is_positive() {
            continue;
        }
        painter.set_clip_rect(clip);
        painter.add(clipped.shape.clone());
    }
    let end = mark(ctx, layer);
    transform_range(ctx, layer, start, end, TSTransform::from_translation(offset * progress));
    ctx.request_repaint();
    true
}

/// Drop a pending departure without painting it (for example when its screen is left).
pub fn cancel_departure(ctx: &Context, key: Id) {
    ctx.data_mut(|data| {
        let raw = egui::util::id_type_map::RawKey::new::<DepartureCache>(departure_cache_id());
        if let Some(cache) = data
            .get_temp_raw_mut(raw)
            .and_then(|value| value.downcast_mut::<DepartureCache>())
        {
            cache.entries.remove(&key);
        }
    });
}

/// Remember every visible foreground area's shapes and advance the exit transitions of areas that
/// have just closed. Call on every pass, after all overlay screens have painted and before the pass
/// is drained. egui may run several passes for one displayed frame (when a layout requests a
/// discard); presence is tracked per pass so a surface that disappears during the last pass still
/// starts its exit in that same displayed frame.
pub fn sweep_foreground(ctx: &Context, screen: Rect) {
    if !enabled(ctx) {
        ctx.data_mut(|data| data.remove::<PresenceCache>(presence_id()));
        return;
    }
    let pass = ctx.cumulative_pass_nr();
    let now = ctx.input(|input| input.time);
    // Both the graphics and the data store sit behind the context's lock, so resolve the layer
    // transforms first and then read the shape lists with the mirror moved out of the context.
    // That lets the pass compare each live list with the retained one by reference and clone only
    // the areas whose content (or layer transform) actually changed.
    let targets: Vec<(LayerId, TSTransform)> = foreground_layers(ctx)
        .into_iter()
        .filter(|layer| layer.order == egui::Order::Foreground)
        .map(|layer| {
            (
                layer,
                ctx.layer_transform_to_global(layer).unwrap_or(TSTransform::IDENTITY),
            )
        })
        .collect();

    let mut cache = take_presence(ctx);
    // A layer listed by the area memory may have disappeared this frame (the visible set spans two
    // frames); only a layer with shapes this frame is alive.
    ctx.graphics(|graphics| {
        for (layer, to_global) in &targets {
            let Some(list) = graphics.get(*layer) else {
                continue;
            };
            let live = || {
                list.all_entries()
                    .take(MAX_EXIT_SHAPES)
                    .filter(|clipped| !matches!(clipped.shape, Shape::Noop))
            };
            let unchanged = cache.surfaces.get(layer).is_some_and(|entry| {
                entry.to_global == *to_global && entry.screen == screen && same_shapes(&entry.source, live())
            });
            if unchanged {
                if let Some(entry) = cache.surfaces.get_mut(layer) {
                    entry.last_seen = pass;
                    entry.exit_started = None;
                }
                cache.reused += 1;
                continue;
            }
            let source = live().cloned().collect::<Vec<_>>();
            if source.is_empty() {
                continue;
            }
            // Area layers keep local coordinates until the frame is drained. Retain the source in
            // that space and apply the layer transform when replaying, so the same list can also
            // be compared with next frame's paint without transforming (and cloning) it.
            let shapes = capture_surface(&source, *to_global, screen);
            let dialog = shapes.full_screen;
            let anchor = if dialog {
                shapes.body_rect.center()
            } else {
                popup_anchor(shapes.body_rect, screen)
            };
            let anchor = if anchor.x.is_finite() && anchor.y.is_finite() {
                anchor
            } else {
                screen.center()
            };
            cache.cloned_shapes += source.len() as u64;
            cache.surfaces.insert(
                *layer,
                SurfaceEntry {
                    source: Arc::new(source),
                    to_global: *to_global,
                    screen,
                    shapes,
                    last_seen: pass,
                    exit_started: None,
                    anchor,
                    dialog,
                },
            );
            cache.captured += 1;
        }
    });

    let mut exits: Vec<(LayerId, SurfaceEntry)> = Vec::new();
    let mut slide_exits: Vec<(Id, SlideEntry)> = Vec::new();
    cache.surfaces.retain(|layer, entry| {
        if entry.last_seen < pass {
            let started = *entry.exit_started.get_or_insert(now);
            if now - started >= f64::from(ENTER_SECONDS) {
                return false;
            }
            exits.push((*layer, entry.clone()));
        }
        true
    });
    cache.slides.retain(|key, entry| {
        if entry.last_seen < pass {
            let started = *entry.exit_started.get_or_insert(now);
            if now - started >= f64::from(entry.seconds) {
                return false;
            }
            slide_exits.push((*key, entry.clone()));
        }
        true
    });
    restore_presence(ctx, cache);
    // Sort the actual replay lists, not the keys used to set identical timestamps.
    exits.sort_unstable_by_key(|(layer, _)| layer.id.value());
    slide_exits.sort_unstable_by_key(|(key, _)| key.value());

    let mut still_animating = false;
    for (layer, entry) in exits {
        let Some(started) = entry.exit_started else {
            continue;
        };
        let elapsed = (now - started).max(0.0) as f32;
        let progress = ease((elapsed / ENTER_SECONDS).min(1.0));
        if elapsed >= ENTER_SECONDS {
            continue;
        }
        still_animating = true;
        let ghost = LayerId::new(egui::Order::Foreground, Id::unique(("exit-ghost", layer.id)));
        let mut painter = ctx.layer_painter(ghost);
        painter.set_opacity(1.0 - progress);
        let replay = |clipped: &ClippedShape| {
            let mut shape = clipped.clone();
            if entry.to_global != TSTransform::IDENTITY {
                shape.transform(entry.to_global);
            }
            shape
        };
        let split = entry.shapes.backdrop.min(entry.source.len());
        for clipped in &entry.source[..split] {
            let clipped = replay(clipped);
            painter.set_clip_rect(clipped.clip_rect);
            painter.add(clipped.shape);
        }
        let body_start = mark(ctx, ghost);
        for clipped in &entry.source[split..] {
            let clipped = replay(clipped);
            painter.set_clip_rect(clipped.clip_rect);
            painter.add(clipped.shape);
        }
        let body_end = mark(ctx, ghost);
        let transform = if entry.dialog {
            let around = scale_around(1.0 - progress, entry.anchor, DIALOG_TO_SCALE);
            TSTransform {
                scaling: around.scaling,
                translation: around.translation + Vec2::new(0.0, DIALOG_TO_Y * progress),
            }
        } else {
            scale_around(1.0 - progress, entry.anchor, POP_TO)
        };
        transform_range(ctx, ghost, body_start, body_end, transform);
    }
    for (key, entry) in slide_exits {
        let Some(started) = entry.exit_started else {
            continue;
        };
        let elapsed = (now - started).max(0.0) as f32;
        let progress = ease((elapsed / entry.seconds).min(1.0));
        if elapsed >= entry.seconds {
            continue;
        }
        still_animating = true;
        let ghost = LayerId::new(egui::Order::Foreground, Id::unique(("slide-ghost", key)));
        let mut painter = ctx.layer_painter(ghost);
        painter.set_opacity(1.0 - progress);
        for clipped in entry.source.iter() {
            let mut shape = clipped.clone();
            if entry.to_global != TSTransform::IDENTITY {
                shape.transform(entry.to_global);
            }
            painter.set_clip_rect(shape.clip_rect);
            painter.add(shape.shape);
        }
        let end = mark(ctx, ghost);
        transform_range(
            ctx,
            ghost,
            0,
            end,
            TSTransform::from_translation(entry.offset * progress),
        );
    }
    if still_animating {
        ctx.request_repaint();
    }
}

/// The body corner nearest the opening edge: a popover's transform origin is where it grows from.
fn popup_anchor(rect: Rect, screen: Rect) -> Pos2 {
    if rect.is_negative() {
        return screen.center();
    }
    Pos2::new(
        if rect.center().x < screen.center().x {
            rect.left()
        } else {
            rect.right()
        },
        if rect.center().y < screen.center().y {
            rect.top()
        } else {
            rect.bottom()
        },
    )
}

#[derive(Clone, Copy)]
struct RectTransition {
    from: Rect,
    target: Rect,
    started: f64,
}

impl RectTransition {
    fn sample(&self, now: f64) -> Rect {
        if now - self.started >= f64::from(SLIDE_SECONDS) {
            return self.target;
        }
        let t = ease(((now - self.started) / f64::from(SLIDE_SECONDS)) as f32);
        Rect::from_min_max(
            self.from.min.lerp(self.target.min, t),
            self.from.max.lerp(self.target.max, t),
        )
    }
}

/// Move a selection plate without moving its hit targets. Retarget from the current interpolated
/// position; a returning surface snaps to its new layout instead of flying from a stale position.
pub fn selection_rect(ctx: &Context, id: Id, target: Rect) -> Rect {
    if !enabled(ctx) {
        return target;
    }
    let clock = input_clock(ctx);
    let now = clock.now;
    let result = ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<MotionCache>(cache_id());
        let entry = track(
            &mut cache.rectangles,
            id,
            clock,
            RectTransition {
                from: target,
                target,
                started: now,
            },
        );
        let transition = &mut entry.state;
        let current = transition.sample(now);
        if transition.target != target {
            *transition = RectTransition {
                from: current,
                target,
                started: now,
            };
        }
        entry.last_seen = now;
        entry.last_frame = clock.frame;
        transition.sample(now)
    });
    if result != target {
        ctx.request_repaint();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, pos2, vec2};

    #[test]
    fn easing_is_bounded_monotone_and_shares_one_curve() {
        for curve in [smoothstep, ease_out, ease] {
            assert_eq!(curve(-1.0), 0.0);
            assert_eq!(curve(2.0), 1.0);
            let mut previous = 0.0;
            for step in 0..=100 {
                let value = curve(step as f32 / 100.0);
                assert!((previous..=1.0).contains(&value));
                previous = value;
            }
        }
        // Smoothstep keeps exact mirror symmetry for callers that use it directly.
        for step in 0..=100 {
            let t = step as f32 / 100.0;
            assert!((smoothstep(t) - (1.0 - smoothstep(1.0 - t))).abs() < 0.00001);
        }
        // Control hover/toggle, bounded fractions, entrances and target scrolls all sample `ease`.
        assert!((ease(0.5) - emath_curve(0.5)).abs() < 1e-4);
    }

    fn emath_curve(t: f32) -> f32 {
        egui::emath::easing::ui_standard(t)
    }

    #[test]
    fn rectangle_settles_exactly_and_can_reverse_continuously() {
        let left = Rect::from_min_size(pos2(10.0, 10.0), vec2(40.0, 30.0));
        let right = left.translate(vec2(80.0, 0.0));
        let first = RectTransition {
            from: left,
            target: right,
            started: 0.0,
        };
        assert_eq!(first.sample(0.0), left);
        assert_eq!(first.sample(1.0), right);
        let middle = first.sample(0.06);
        let reversed = RectTransition {
            from: middle,
            target: left,
            started: 0.06,
        };
        assert_eq!(reversed.sample(0.06), middle);
        assert_eq!(reversed.sample(1.0), left);
    }

    #[test]
    fn reduced_motion_is_immediate_and_context_local() {
        let ctx = Context::default();
        set_enabled(&ctx, false);
        assert!(!enabled(&ctx));
        assert!(enabled(&Context::default()));
        let id = Id::unique("toggle");
        assert_eq!(toggle(&ctx, id, false), 0.0);
        assert_eq!(toggle(&ctx, id, true), 1.0);
        assert_eq!(row_hover(&ctx, id, true), 1.0);
        assert_eq!(ctx.style_of(egui::Theme::Dark).animation_time, 0.0);
    }

    #[test]
    fn twenty_thousand_control_ids_do_not_grow_animation_memory() {
        let mut cache = MotionCache::default();
        for index in 0..20_000 {
            assert_eq!(
                cache.boolean(
                    Id::unique(index),
                    false,
                    Clock::new(index as f64, 0.016, index as u64),
                    ToggleKind::SlideHover
                ),
                0.0
            );
            assert!(cache.toggles.len() <= MAX_TRANSITIONS);
        }
        assert!(cache.toggles.is_empty(), "untouched controls are not retained");
        for index in 0..20_000 {
            cache.boolean(
                Id::unique(index),
                true,
                Clock::new(index as f64, 0.016, index as u64),
                ToggleKind::Control,
            );
        }
        assert_eq!(cache.toggles.len(), MAX_TRANSITIONS);
        let id = Id::unique("active");
        assert_eq!(
            cache.boolean(id, false, Clock::new(20_000.0, 0.016, 20_000), ToggleKind::Control),
            0.0
        );
        let first = cache.boolean(id, true, Clock::new(20_000.016, 0.016, 20_001), ToggleKind::Control);
        assert!(first > 0.0 && first < 1.0);
        let reverse = cache.boolean(id, false, Clock::new(20_000.020, 0.004, 20_002), ToggleKind::Control);
        assert!(reverse >= 0.0 && reverse < first);
    }

    #[test]
    fn rows_light_up_at_once_and_release_on_the_row_clock() {
        let mut cache = MotionCache::default();
        let id = Id::unique("row");
        assert_eq!(
            cache.boolean(id, false, Clock::new(0.0, 0.016, 0), ToggleKind::RowHover),
            0.0
        );
        assert_eq!(
            cache.boolean(id, true, Clock::new(0.016, 0.016, 1), ToggleKind::RowHover),
            1.0
        );
        let released = cache.boolean(id, false, Clock::new(0.032, 0.016, 2), ToggleKind::RowHover);
        assert!(released > 0.0 && released < 1.0);
        for step in 3..20 {
            cache.boolean(
                id,
                false,
                Clock::new(step as f64 * 0.016, 0.016, step as u64),
                ToggleKind::RowHover,
            );
        }
        assert!(cache.toggles.is_empty());
        let control = Id::unique("control");
        let eased_in = cache.boolean(control, true, Clock::new(0.016, 0.016, 1), ToggleKind::Hover);
        assert!(eased_in > 0.0 && eased_in < 1.0);
    }

    #[test]
    fn scalar_easing_retargets_continuously_and_settles_exactly() {
        let first = FractionTransition {
            from: 0.0,
            target: 1.0,
            seconds: SLIDE_SECONDS,
            started: 1.0,
        };
        let middle = first.sample(1.05);
        assert!(middle > 0.0 && middle < 1.0);
        let reversed = FractionTransition {
            from: middle,
            target: 0.0,
            seconds: SLIDE_SECONDS,
            started: 1.05,
        };
        assert_eq!(reversed.sample(1.05), middle);
        assert_eq!(reversed.sample(2.0), 0.0);
    }

    #[test]
    fn scalar_eases_layout_measures_and_reverses_without_a_jump() {
        let forward = ScalarTransition {
            from: 34.0,
            target: 88.0,
            seconds: SLIDE_SECONDS,
            started: 1.0,
        };
        assert_eq!(forward.sample(1.0), 34.0);
        assert_eq!(forward.sample(2.0), 88.0);
        let middle = forward.sample(1.05);
        assert!(middle > 34.0 && middle < 88.0);
        let reversed = ScalarTransition {
            from: middle,
            target: 34.0,
            seconds: SLIDE_SECONDS,
            started: 1.05,
        };
        assert_eq!(reversed.sample(1.05), middle);
        assert_eq!(reversed.sample(2.0), 34.0);
    }

    #[test]
    fn completed_quiet_transitions_release_their_state() {
        let mut cache = MotionCache::default();
        let id = Id::unique("hover");
        let first = cache.boolean(id, true, Clock::new(0.0, 0.016, 0), ToggleKind::Hover);
        assert!(first > 0.0 && first < 1.0);
        for step in 1..=20 {
            cache.boolean(id, false, Clock::new(step as f64 * 0.016, 0.016, 1), ToggleKind::Hover);
        }
        assert!(cache.toggles.is_empty());
    }

    #[test]
    fn disabling_motion_clears_pending_transitions_and_does_not_resume_them() {
        let ctx = Context::default();
        ctx.data_mut(|data| {
            let cache = data.get_temp_mut_or_default::<MotionCache>(cache_id());
            cache.boolean(
                Id::unique("open"),
                false,
                Clock::new(0.0, 0.016, 0),
                ToggleKind::Control,
            );
            cache.boolean(
                Id::unique("open"),
                true,
                Clock::new(0.016, 0.016, 1),
                ToggleKind::Control,
            );
            data.insert_temp(presence_id(), PresenceCache::default());
        });
        set_enabled(&ctx, false);
        assert!(ctx.data(|data| data.get_temp::<MotionCache>(cache_id()).is_none()));
        assert!(ctx.data(|data| data.get_temp::<PresenceCache>(presence_id()).is_none()));
        set_enabled(&ctx, true);
        assert_eq!(toggle(&ctx, Id::unique("open"), true), 1.0);
    }

    #[test]
    fn frame_driven_transitions_reverse_reappear_disable_and_idle() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let left = Rect::from_min_size(pos2(10.0, 10.0), vec2(40.0, 30.0));
        let right = left.translate(vec2(80.0, 0.0));
        let frame = |time, visible, on, target| {
            let mut values = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    if visible {
                        let id = Id::unique("frame-driven");
                        values = Some((
                            toggle(ui.ctx(), id, on),
                            fraction(ui.ctx(), id, f32::from(on)),
                            selection_rect(ui.ctx(), id, target),
                            appear(ui.ctx(), id),
                        ));
                    }
                },
            );
            output.textures_delta.clear();
            (values, output.viewport_output[&egui::ViewportId::ROOT].repaint_delay)
        };
        assert_eq!(frame(0.0, true, false, left).0.unwrap(), (0.0, 0.0, left, 0.0));
        frame(0.02, true, true, right);
        let mid = frame(0.06, true, true, right).0.unwrap();
        assert!(mid.0 > 0.0 && mid.0 < 1.0);
        assert!(mid.1 > 0.0 && mid.1 < 1.0);
        assert!(mid.2.left() > left.left() && mid.2.left() < right.left());
        let reversed = frame(0.06, true, false, left).0.unwrap();
        assert_eq!(reversed.0, mid.0, "control jumped on reversal");
        assert_eq!(reversed.1, mid.1, "fraction jumped on reversal");
        assert_eq!(reversed.2, mid.2, "plate jumped on reversal");
        frame(0.08, false, false, left);
        let returned = frame(0.10, true, true, right).0.unwrap();
        assert_eq!(returned, (1.0, 1.0, right, 0.0), "resumed hidden geometry");
        for step in 1..=25 {
            frame(0.10 + step as f64 * 0.02, true, true, right);
        }
        let settled = frame(1.0, true, true, right);
        assert_eq!(settled.0.unwrap(), (1.0, 1.0, right, 1.0));
        assert!(settled.1 > std::time::Duration::from_millis(100));
        set_enabled(&ctx, false);
        assert_eq!(frame(1.02, true, false, left).0.unwrap(), (0.0, 0.0, left, 1.0));
        assert!(ctx.data(|data| data.get_temp::<MotionCache>(cache_id()).is_none()));
        set_enabled(&ctx, true);
        let fresh = frame(1.04, true, false, left).0.unwrap();
        assert_eq!((fresh.0, fresh.1, fresh.2), (0.0, 0.0, left));
    }

    #[test]
    fn every_transition_kind_has_a_bound_and_repeated_hover_does_not_advance() {
        let ctx = Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            for index in 0..(MAX_TRANSITIONS + 20) {
                let id = Id::unique(index);
                let rect = Rect::from_min_size(pos2(index as f32, 0.0), vec2(10.0, 10.0));
                toggle(ui.ctx(), id, true);
                fraction(ui.ctx(), id, 0.5);
                scalar(ui.ctx(), id, 12.0);
                selection_rect(ui.ctx(), id, rect);
                appear(ui.ctx(), id);
            }
            let id = Id::unique("repeat-hover");
            let first = hover(ui.ctx(), id, true);
            assert!(first > 0.0 && first < 1.0);
            assert_eq!(hover(ui.ctx(), id, true), first);
        });
        output.textures_delta.clear();
        ctx.data(|data| {
            let cache = data.get_temp::<MotionCache>(cache_id()).unwrap();
            assert_eq!(cache.toggles.len(), MAX_TRANSITIONS);
            assert_eq!(cache.rectangles.len(), MAX_TRANSITIONS);
            assert_eq!(cache.fractions.len(), MAX_TRANSITIONS);
            assert_eq!(cache.scalars.len(), MAX_TRANSITIONS);
            assert_eq!(cache.appearances.len(), MAX_TRANSITIONS);
        });
    }

    #[test]
    fn an_entrance_moves_only_what_was_painted_since_the_mark_and_settles() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let layer = egui::LayerId::new(egui::Order::Foreground, Id::unique("sheet"));
        let entrance = Entrance::swift(Id::unique("sheet-enter"));
        let mut frames = Vec::new();
        for step in 0..20 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(step as f64 * 0.02),
                    ..Default::default()
                },
                |ui| {
                    let painter = ui.painter().clone().with_layer_id(layer);
                    painter.rect_filled(
                        Rect::from_min_size(pos2(0.0, 0.0), vec2(10.0, 10.0)),
                        0.0,
                        Color32::WHITE,
                    );
                    let start = mark(ui.ctx(), layer);
                    painter.rect_filled(
                        Rect::from_min_size(pos2(100.0, 100.0), vec2(200.0, 100.0)),
                        8.0,
                        Color32::WHITE,
                    );
                    entrance.dialog(ui.ctx(), layer, start, pos2(200.0, 150.0));
                },
            );
            frames.push(
                output
                    .shapes
                    .iter()
                    .map(|shape| shape.transform_after_tessellation)
                    .collect::<Vec<_>>(),
            );
            output.textures_delta.clear();
        }
        assert_eq!(frames[0].len(), 2);
        assert_eq!(frames[0][0], TSTransform::IDENTITY, "the backdrop must not move");
        let arriving = frames[0][1];
        assert!(arriving.scaling < 1.0 && arriving.translation.y > 0.0, "{arriving:?}");
        assert!(
            frames[5][1].translation.y < arriving.translation.y,
            "it eases toward rest"
        );
        assert!(
            frames
                .last()
                .unwrap()
                .iter()
                .all(|transform| *transform == TSTransform::IDENTITY),
            "a settled surface is drawn exactly where it was laid out"
        );
        set_enabled(&ctx, false);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter().clone().with_layer_id(layer);
            let start = mark(ui.ctx(), layer);
            painter.rect_filled(
                Rect::from_min_size(pos2(0.0, 0.0), vec2(10.0, 10.0)),
                0.0,
                Color32::WHITE,
            );
            Entrance::swift(Id::unique("reduced")).dialog(ui.ctx(), layer, start, pos2(5.0, 5.0));
        });
        output.textures_delta.clear();
        assert_eq!(output.shapes[0].transform_after_tessellation, TSTransform::IDENTITY);
    }

    #[test]
    fn a_closed_foreground_area_replays_its_last_frame_as_an_exit() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 200.0));
        let area = Id::unique("presence-test-area");
        let panel = Rect::from_min_size(Pos2::new(60.0, 40.0), Vec2::new(140.0, 60.0));
        let frame = |time: f64, open: bool| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    if open {
                        egui::Area::new(area)
                            .order(egui::Order::Foreground)
                            .fixed_pos(panel.min)
                            .show(ui.ctx(), |ui| {
                                ui.painter().rect_filled(panel, 0.0, Color32::WHITE);
                            });
                    }
                    sweep_foreground(ui.ctx(), screen);
                },
            );
            let shapes = output.shapes.clone();
            output.textures_delta.clear();
            shapes
        };
        // The first area pass is a sizing pass; the panel exists on the next frame.
        let _ = frame(0.0, true);
        let opened = frame(0.02, true);
        assert!(
            opened
                .iter()
                .any(|shape| { matches!(&shape.shape, Shape::Rect(rect) if rect.rect == panel) })
        );
        // Closing starts the exit in the same frame; the painted copy keeps the field on screen.
        let first = frame(0.04, false);
        assert!(
            first
                .iter()
                .any(|shape| { matches!(&shape.shape, Shape::Rect(rect) if rect.rect == panel) })
        );
        let mid = frame(0.13, false);
        let exiting = mid
            .iter()
            .find(|shape| matches!(&shape.shape, Shape::Rect(rect) if rect.rect == panel))
            .expect("the closing panel is replayed");
        assert_ne!(
            exiting.transform_after_tessellation,
            TSTransform::IDENTITY,
            "the closing panel moves"
        );
        let colour = match &exiting.shape {
            Shape::Rect(rect) => rect.fill,
            _ => unreachable!(),
        };
        assert!(colour.a() < 255, "the closing panel fades");
        let done = frame(0.32, false);
        assert!(
            !done
                .iter()
                .any(|shape| matches!(&shape.shape, Shape::Rect(rect) if rect.rect == panel)),
            "the replay is released when the clock ends"
        );
    }

    #[test]
    fn a_backdrop_only_foreground_exit_never_uses_a_nan_anchor() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 200.0));
        let area = Id::unique("backdrop-only-presence-test");
        let frame = |time: f64, open: bool| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    if open {
                        egui::Area::new(area)
                            .order(egui::Order::Foreground)
                            .fixed_pos(screen.min)
                            .interactable(true)
                            .show(ui.ctx(), |ui| {
                                let _ = ui.allocate_exact_size(screen.size(), egui::Sense::click());
                                ui.painter().rect_filled(screen, 0.0, Color32::from_black_alpha(20));
                            });
                    }
                    sweep_foreground(ui.ctx(), screen);
                },
            );
            output.textures_delta.clear();
            output
        };
        let _ = frame(0.0, true);
        let _ = frame(0.02, true);
        // A full-screen backdrop has no body shapes. Its exit must not form a NaN anchor and
        // panic while comparing the transform to the identity.
        let _ = frame(0.04, false);
        let _ = frame(0.13, false);
        let _ = frame(0.32, false);
    }

    fn presence(ctx: &Context) -> PresenceCache {
        ctx.data(|data| data.get_temp::<PresenceCache>(presence_id()))
            .expect("the presence mirror is installed")
    }

    #[test]
    fn a_foreground_area_that_closes_between_passes_still_exits_this_frame() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 200.0));
        let area = Id::unique("multipass-presence");
        let panel = Rect::from_min_size(Pos2::new(60.0, 40.0), Vec2::new(140.0, 60.0));
        let calls = std::cell::Cell::new(0u32);
        let run = |time: f64, multi_pass: bool| {
            calls.set(0);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let call = calls.get();
                    calls.set(call + 1);
                    if call == 0 {
                        egui::Area::new(area)
                            .order(egui::Order::Foreground)
                            .fixed_pos(panel.min)
                            .fade_in(false)
                            .show(ui.ctx(), |ui| {
                                ui.painter().rect_filled(panel, 0.0, Color32::WHITE);
                            });
                        if multi_pass {
                            // A layout correction (a new Grid, an Aligned size change, a Resize
                            // sizing pass) asks egui to run this displayed frame again.
                            ui.ctx().request_discard("presence multipass regression");
                        }
                    }
                    // Runs in both passes, as the app's draw does.
                    sweep_foreground(ui.ctx(), screen);
                },
            );
            output.textures_delta.clear();
            output
        };
        let _ = run(0.0, false);
        let _ = run(0.02, false);
        assert_eq!(presence(&ctx).surfaces.len(), 1);

        // The area is painted in the first pass and gone in the pass that is actually displayed.
        // Its exit must start in that final pass; otherwise the dropdown is blank for a displayed
        // frame (the reported ComboBox "flash") and only then begins fading.
        let closed = run(0.04, true);
        assert!(
            closed.platform_output.num_completed_passes >= 2,
            "the closing frame must have run a discarded pass"
        );
        assert!(
            closed
                .shapes
                .iter()
                .any(|clipped| { matches!(&clipped.shape, Shape::Rect(rect) if rect.rect == panel) }),
            "the displayed pass must already replay the closed area"
        );
    }

    #[test]
    fn unchanged_foreground_shapes_are_compared_without_copying() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 200.0));
        let area = Id::unique("presence-cache-area");
        let panel = Rect::from_min_size(Pos2::new(40.0, 30.0), Vec2::new(180.0, 80.0));
        let frame = |time: f64| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    egui::Area::new(area)
                        .order(egui::Order::Foreground)
                        .fixed_pos(panel.min)
                        .fade_in(false)
                        .show(ui.ctx(), |ui| {
                            ui.painter().rect_filled(panel, 0.0, Color32::WHITE);
                            ui.painter().text(
                                panel.center(),
                                egui::Align2::CENTER_CENTER,
                                "Settled menu",
                                egui::FontId::proportional(14.0),
                                Color32::BLACK,
                            );
                        });
                    sweep_foreground(ui.ctx(), screen);
                },
            );
            output.textures_delta.clear();
            output
        };
        // One sizing pass and one paint settle the area; text and rectangles are then stable.
        let _ = frame(0.0);
        let _ = frame(0.02);
        let before = presence(&ctx);
        assert_eq!(before.surfaces.len(), 1, "the foreground area is mirrored");
        assert!(before.captured > 0 && before.cloned_shapes > 0);

        for step in 1..=4 {
            let _ = frame(0.02 + step as f64 * 0.02);
            let after = presence(&ctx);
            assert_eq!(
                after.captured, before.captured,
                "an unchanged area must not be copied again"
            );
            assert_eq!(
                after.cloned_shapes, before.cloned_shapes,
                "no shape clones for unchanged text or rectangles"
            );
            assert!(
                after.reused >= before.reused + step,
                "the mirror was compared and reused each frame"
            );
        }
    }

    #[test]
    fn a_combo_box_popup_that_closes_on_a_discarded_pass_still_exits_this_frame() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0));
        let area = Id::unique("combo-multipass-area");
        let popup_id = std::cell::Cell::new(None);
        let first_pass = std::cell::Cell::new(false);
        let run = |time: f64, discard_and_close: bool| {
            first_pass.set(true);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let is_first_pass = first_pass.replace(false);
                    egui::Area::new(area)
                        .order(egui::Order::Foreground)
                        .fixed_pos(Pos2::new(20.0, 20.0))
                        .fade_in(false)
                        .show(ui.ctx(), |ui| {
                            let combo = egui::ComboBox::from_id_salt("combo")
                                .selected_text("Alpha")
                                .width(160.0)
                                .show_ui(ui, |ui| {
                                    for option in ["Alpha", "Beta", "Gamma"] {
                                        let _ = ui.selectable_label(option == "Alpha", option);
                                    }
                                });
                            popup_id.set(Some(combo.response.id.with("popup")));
                        });
                    if is_first_pass && discard_and_close {
                        // The Settings page keeps lay out while a selector closes; reproduce the
                        // layout correction (and the close) that happen between the two passes.
                        ui.ctx().request_discard("combo presence multipass regression");
                        egui::Popup::close_id(ui.ctx(), popup_id.get().expect("a popup id"));
                    }
                    sweep_foreground(ui.ctx(), screen);
                },
            );
            output.textures_delta.clear();
            output
        };
        let _ = run(0.0, false);
        let popup = popup_id.get().expect("the combo computed a popup id");
        egui::Popup::open_id(&ctx, popup);
        let _ = run(0.02, false);
        let _ = run(0.04, false);

        let closed = run(0.06, true);
        assert!(
            closed.platform_output.num_completed_passes >= 2,
            "the closing frame must have run a discarded pass"
        );
        fn texts(shape: &Shape, out: &mut Vec<String>) {
            match shape {
                Shape::Text(text) => out.push(text.galley.text().to_owned()),
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        texts(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut rendered = Vec::new();
        for clipped in &closed.shapes {
            texts(&clipped.shape, &mut rendered);
        }
        assert!(
            rendered.iter().any(|text| text.contains("Beta")),
            "the displayed pass must already replay the closed ComboBox popup, got {rendered:?}"
        );
    }

    #[test]
    fn changed_foreground_content_exits_with_the_latest_frame_and_no_flash() {
        #[derive(Clone, Copy)]
        enum Change {
            Fill,
            Layout,
            Text,
        }
        for change in [Change::Fill, Change::Layout, Change::Text] {
            let ctx = Context::default();
            set_enabled(&ctx, true);
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 200.0));
            let area = Id::unique("presence-change-area");
            let old_panel = Rect::from_min_size(Pos2::new(40.0, 30.0), Vec2::new(180.0, 80.0));
            let new_panel = old_panel.translate(Vec2::new(24.0, 0.0));
            let frame = |time: f64, changed: bool, open: bool| {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        time: Some(time),
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ui| {
                        if open {
                            egui::Area::new(area)
                                .order(egui::Order::Foreground)
                                .fixed_pos(old_panel.min)
                                .fade_in(false)
                                .show(ui.ctx(), |ui| {
                                    let (panel, fill, text) = match change {
                                        Change::Fill => {
                                            (old_panel, if changed { Color32::BLUE } else { Color32::RED }, "stable")
                                        }
                                        Change::Layout => {
                                            (if changed { new_panel } else { old_panel }, Color32::RED, "stable")
                                        }
                                        Change::Text => (
                                            old_panel,
                                            Color32::RED,
                                            if changed { "after edit" } else { "before edit" },
                                        ),
                                    };
                                    ui.painter().rect_filled(panel, 0.0, fill);
                                    ui.painter().text(
                                        panel.center(),
                                        egui::Align2::CENTER_CENTER,
                                        text,
                                        egui::FontId::proportional(14.0),
                                        Color32::WHITE,
                                    );
                                });
                        }
                        sweep_foreground(ui.ctx(), screen);
                    },
                );
                output.textures_delta.clear();
                output
            };
            let _ = frame(0.0, false, true);
            let _ = frame(0.02, false, true);
            let _ = frame(0.04, true, true);
            // The first closing frame replays the last painted shapes at full opacity and at
            // their resting transform: an exit must not flash a stale or faded-in surface.
            let close = frame(0.06, true, false);
            match change {
                Change::Fill => {
                    assert!(
                        close.shapes.iter().any(|clipped| {
                            matches!(
                                &clipped.shape,
                                Shape::Rect(rect)
                                    if rect.rect == old_panel
                                        && rect.fill == Color32::BLUE
                                        && rect.fill.a() == 255
                            ) && clipped.transform_after_tessellation == TSTransform::IDENTITY
                        }),
                        "the ghost must use the changed fill at full opacity"
                    );
                    assert!(
                        !close.shapes.iter().any(|clipped| {
                            matches!(&clipped.shape, Shape::Rect(rect) if rect.fill == Color32::RED)
                        }),
                        "the pre-change fill must not be replayed"
                    );
                }
                Change::Layout => {
                    assert!(
                        close
                            .shapes
                            .iter()
                            .any(|clipped| { matches!(&clipped.shape, Shape::Rect(rect) if rect.rect == new_panel) }),
                        "the ghost must follow the moved layout"
                    );
                    assert!(
                        !close
                            .shapes
                            .iter()
                            .any(|clipped| { matches!(&clipped.shape, Shape::Rect(rect) if rect.rect == old_panel) }),
                        "the pre-change layout must not be replayed"
                    );
                }
                Change::Text => {
                    fn texts(shape: &Shape, out: &mut Vec<String>) {
                        match shape {
                            Shape::Text(text) => out.push(text.galley.text().to_owned()),
                            Shape::Vec(shapes) => {
                                for shape in shapes {
                                    texts(shape, out);
                                }
                            }
                            _ => {}
                        }
                    }
                    let mut rendered = Vec::new();
                    for clipped in &close.shapes {
                        texts(&clipped.shape, &mut rendered);
                    }
                    assert!(
                        rendered.iter().any(|text| text.contains("after edit")),
                        "the ghost must replay the changed text, got {rendered:?}"
                    );
                    assert!(
                        !rendered.iter().any(|text| text.contains("before edit")),
                        "the pre-change text must not be replayed, got {rendered:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_departure_starts_when_first_seen_and_times_out() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let layer = LayerId::new(egui::Order::Foreground, Id::unique("departure-layer"));
        let key = Id::unique("departure");
        let viewport = Rect::from_min_size(pos2(10.0, 20.0), vec2(100.0, 80.0));

        let output = ctx.run_ui(
            egui::RawInput {
                time: Some(0.0),
                ..Default::default()
            },
            |ui| {
                let painter = ui.painter().clone().with_layer_id(layer);
                let start = mark(ui.ctx(), layer);
                painter.rect_filled(
                    Rect::from_min_size(pos2(0.0, 0.0), vec2(60.0, 60.0)),
                    0.0,
                    Color32::WHITE,
                );
                let end = mark(ui.ctx(), layer);
                remember_departure(
                    ui.ctx(),
                    key,
                    layer,
                    start..end,
                    viewport,
                    Color32::BLACK,
                    vec2(0.0, 8.0),
                );
            },
        );
        output.drop_without_applying_deltas();

        let mut painted = false;
        let output = ctx.run_ui(
            egui::RawInput {
                time: Some(0.05),
                ..Default::default()
            },
            |ui| {
                let first = departure_progress(ui.ctx(), key);
                assert_eq!(
                    first,
                    Some(DepartureStage {
                        leaving: 0.0,
                        arriving: 0.0
                    }),
                    "the clock starts on first use"
                );
                assert_eq!(
                    departure_progress(ui.ctx(), key),
                    first,
                    "several calls in one frame do not advance the clock"
                );
                painted = paint_departure(ui.ctx(), key, layer);
            },
        );
        output.drop_without_applying_deltas();
        assert!(painted, "the old viewport must be painted over the jump");

        let output = ctx.run_ui(
            egui::RawInput {
                time: Some(0.05 + 0.5 * DEPARTURE_EXIT_SECONDS as f64),
                ..Default::default()
            },
            |ui| {
                let stage = departure_progress(ui.ctx(), key).expect("mid-exit");
                assert!(stage.leaving > 0.0 && stage.leaving < 1.0, "{stage:?}");
                assert_eq!(stage.arriving, 0.0, "the replacement waits for the exit to finish");
                assert!(paint_departure(ui.ctx(), key, layer));
            },
        );
        output.drop_without_applying_deltas();

        let output = ctx.run_ui(
            egui::RawInput {
                time: Some(0.05 + DEPARTURE_EXIT_SECONDS as f64 + 0.3 * DEPARTURE_ENTER_SECONDS as f64),
                ..Default::default()
            },
            |ui| {
                let stage = departure_progress(ui.ctx(), key).expect("mid-enter");
                assert_eq!(stage.leaving, 1.0, "the old view is gone before the new one rises");
                assert!(stage.arriving > 0.0 && stage.arriving < 1.0, "{stage:?}");
                assert!(!paint_departure(ui.ctx(), key, layer));
            },
        );
        output.drop_without_applying_deltas();

        let output = ctx.run_ui(
            egui::RawInput {
                time: Some(0.05 + DEPARTURE_EXIT_SECONDS as f64 + DEPARTURE_ENTER_SECONDS as f64 + 0.01),
                ..Default::default()
            },
            |ui| {
                assert_eq!(departure_progress(ui.ctx(), key), None);
                assert!(!paint_departure(ui.ctx(), key, layer));
            },
        );
        output.drop_without_applying_deltas();
    }

    #[test]
    fn cancelling_a_sidebar_group_drops_only_its_remembered_slides() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 200.0));
        let layer = egui::LayerId::new(egui::Order::Background, Id::unique("sidebar-layer"));
        let group = Id::unique("sidebar-slide-group");
        let compact_key = Id::unique("sidebar-compact-slide");
        let other_key = Id::unique("other-slide");
        let panel = Rect::from_min_size(pos2(20.0, 30.0), vec2(180.0, 50.0));
        let frame = |time: f64, draw: bool, cancel: bool| {
            let output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    if draw {
                        let painter = ui.painter().clone().with_layer_id(layer);
                        let start = mark(ui.ctx(), layer);
                        painter.rect_filled(panel, 0.0, Color32::WHITE);
                        let end = mark(ui.ctx(), layer);
                        remember_slide_in(
                            ui.ctx(),
                            group,
                            compact_key,
                            layer,
                            start..end,
                            vec2(0.0, -6.0),
                            SLIDE_SECONDS,
                        );
                        remember_slide(ui.ctx(), other_key, layer, start..end, vec2(0.0, -6.0), SLIDE_SECONDS);
                    }
                    if cancel {
                        cancel_slides(ui.ctx(), group);
                    }
                    sweep_foreground(ui.ctx(), screen);
                },
            );
            output.drop_without_applying_deltas();
        };
        frame(0.0, true, false);
        assert_eq!(presence(&ctx).slides.len(), 2);
        frame(0.02, false, true);
        let cache = presence(&ctx);
        assert!(!cache.slides.contains_key(&compact_key));
        assert!(
            cache.slides.contains_key(&other_key),
            "other containers keep their exits"
        );
        assert!(
            cache.slides.get(&other_key).unwrap().exit_started.is_some(),
            "the uncancelled slide starts its exit replay"
        );
    }

    #[test]
    fn unchanged_slide_content_is_compared_without_copying() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 200.0));
        let layer = egui::LayerId::new(egui::Order::Background, Id::unique("slide-cache-layer"));
        let key = Id::unique("slide-cache");
        let panel = Rect::from_min_size(pos2(20.0, 30.0), vec2(180.0, 50.0));
        let frame = |time: f64| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    let painter = ui.painter().clone().with_layer_id(layer);
                    let start = mark(ui.ctx(), layer);
                    painter.rect_filled(panel, 0.0, Color32::WHITE);
                    painter.text(
                        panel.center(),
                        egui::Align2::CENTER_CENTER,
                        "Settled slide",
                        egui::FontId::proportional(14.0),
                        Color32::BLACK,
                    );
                    let end = mark(ui.ctx(), layer);
                    remember_slide(ui.ctx(), key, layer, start..end, vec2(0.0, -6.0), SLIDE_SECONDS);
                    sweep_foreground(ui.ctx(), screen);
                },
            );
            output.textures_delta.clear();
        };
        frame(0.0);
        frame(0.02);
        let before = presence(&ctx);
        assert_eq!(before.slides.len(), 1);
        assert_eq!(before.slide_captured, 1, "the first slide is copied");
        assert!(before.slide_cloned_shapes > 0);
        for step in 1..=4 {
            frame(0.02 + step as f64 * 0.02);
            let after = presence(&ctx);
            assert_eq!(
                after.slide_captured, before.slide_captured,
                "an unchanged slide must not be copied again"
            );
            assert_eq!(
                after.slide_cloned_shapes, before.slide_cloned_shapes,
                "no shape clones for unchanged slide rectangles or text"
            );
            assert!(
                after.slide_reused >= before.slide_reused + step,
                "the remembered slide was compared and reused each pass"
            );
        }
    }

    #[test]
    fn changed_slide_content_replays_the_latest_shapes_at_the_layer_transform() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 200.0));
        let layer = egui::LayerId::new(egui::Order::Background, Id::unique("slide-transform-layer"));
        let key = Id::unique("slide-transform");
        let old = Rect::from_min_size(pos2(20.0, 30.0), vec2(120.0, 40.0));
        let new = old.translate(vec2(40.0, 0.0));
        let layer_transform = TSTransform::from_translation(vec2(10.0, 5.0));
        let frame = |time: f64, draw: bool, panel: Rect| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    ui.ctx().set_transform_layer(layer, layer_transform);
                    if draw {
                        let painter = ui.painter().clone().with_layer_id(layer);
                        let start = mark(ui.ctx(), layer);
                        painter.rect_filled(panel, 0.0, Color32::WHITE);
                        let end = mark(ui.ctx(), layer);
                        remember_slide(ui.ctx(), key, layer, start..end, vec2(0.0, -6.0), SLIDE_SECONDS);
                    }
                    sweep_foreground(ui.ctx(), screen);
                },
            );
            let shapes = output.shapes.clone();
            output.textures_delta.clear();
            shapes
        };
        let _ = frame(0.0, true, old);
        let _ = frame(0.02, true, old);
        let cached = presence(&ctx);
        let entry = cached.slides.get(&key).expect("the slide is mirrored");
        assert_eq!(entry.to_global, layer_transform);
        assert!(
            entry
                .source
                .iter()
                .any(|clipped| { matches!(&clipped.shape, Shape::Rect(rect) if rect.rect == old) })
        );

        // A changed range replaces the mirror with the new local shapes.
        let _ = frame(0.04, true, new);
        let cached = presence(&ctx);
        assert_eq!(cached.slide_captured, 2);
        let entry = cached.slides.get(&key).expect("the changed slide is mirrored");
        assert!(
            entry
                .source
                .iter()
                .any(|clipped| { matches!(&clipped.shape, Shape::Rect(rect) if rect.rect == new) })
        );

        // The exit ghost is replayed in screen coordinates, not the layer's local space.
        let closed = frame(0.06, false, new);
        let expected = new.translate(layer_transform.translation);
        assert!(
            closed
                .iter()
                .any(|clipped| matches!(&clipped.shape, Shape::Rect(rect) if rect.rect == expected)),
            "the closing slide must apply its capture-time layer transform"
        );
    }

    #[test]
    fn exit_replays_share_shape_lists_and_departure_arriving_stage_never_paints() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 200.0));
        let layer = LayerId::new(egui::Order::Background, Id::unique("shared-exit-layer"));
        let key = Id::unique("shared-exit-slide");
        let panel = Rect::from_min_size(pos2(20.0, 30.0), vec2(120.0, 40.0));
        let frame = |time: f64, draw: bool| {
            let mut painted_rect = false;
            let output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    if draw {
                        let painter = ui.painter().clone().with_layer_id(layer);
                        let start = mark(ui.ctx(), layer);
                        painter.rect_filled(panel, 0.0, Color32::WHITE);
                        let end = mark(ui.ctx(), layer);
                        remember_slide(ui.ctx(), key, layer, start..end, vec2(0.0, -6.0), SLIDE_SECONDS);
                    }
                    sweep_foreground(ui.ctx(), screen);
                    painted_rect = departure_progress(ui.ctx(), Id::unique("absent-departure")).is_some();
                },
            );
            assert!(!painted_rect);
            let shared = ctx.data(|data| {
                data.get_temp::<PresenceCache>(presence_id())
                    .and_then(|cache| cache.slides.get(&key).map(|entry| Arc::clone(&entry.source)))
            });
            output.drop_without_applying_deltas();
            shared
        };
        frame(0.0, true);
        let captured = frame(0.02, true).expect("slide mirrored");
        // An absent pass starts the exit; while it replays, the retained Arc must stay shared
        // between the cache and every in-flight exit vector rather than deep-cloned per frame.
        frame(0.04, false);
        let during_exit = frame(0.06, false).expect("slide still cached during exit");
        assert!(Arc::ptr_eq(&captured, &during_exit));

        let dep_key = Id::unique("shared-departure");
        let t_dep = 20.0;
        let out = ctx.run_ui(
            egui::RawInput {
                time: Some(t_dep),
                ..Default::default()
            },
            |ui| {
                ui.painter().rect_filled(panel, 0.0, Color32::WHITE);
                assert!(remember_departure(
                    ui.ctx(),
                    dep_key,
                    ui.layer_id(),
                    0..64,
                    panel,
                    Color32::BLACK,
                    vec2(0.0, 8.0),
                ));
            },
        );
        out.drop_without_applying_deltas();
        let start_out = ctx.run_ui(
            egui::RawInput {
                time: Some(t_dep + 0.01),
                ..Default::default()
            },
            |ui| {
                assert!(departure_progress(ui.ctx(), dep_key).is_some());
                assert!(paint_departure(ui.ctx(), dep_key, ui.layer_id()));
            },
        );
        start_out.drop_without_applying_deltas();
        let shapes_ptr = ctx.data(|data| {
            data.get_temp::<DepartureCache>(departure_cache_id())
                .and_then(|cache| cache.entries.get(&dep_key).map(|entry| Arc::clone(&entry.shapes)))
        });
        let out = ctx.run_ui(
            egui::RawInput {
                time: Some(t_dep + 0.01 + DEPARTURE_EXIT_SECONDS as f64 + 0.05),
                ..Default::default()
            },
            |ui| {
                let stage = departure_progress(ui.ctx(), dep_key).expect("arriving stage active");
                assert_eq!(stage.leaving, 1.0);
                assert!(!paint_departure(ui.ctx(), dep_key, ui.layer_id()));
            },
        );
        let after_ptr = ctx.data(|data| {
            data.get_temp::<DepartureCache>(departure_cache_id())
                .and_then(|cache| cache.entries.get(&dep_key).map(|entry| Arc::clone(&entry.shapes)))
        });
        assert!(shapes_ptr.is_some() && Arc::ptr_eq(&shapes_ptr.unwrap(), &after_ptr.unwrap()));
        out.drop_without_applying_deltas();
    }

    #[test]
    fn fraction_at_rest_does_not_create_a_motion_cache_for_untracked_ids() {
        let ctx = Context::default();
        set_enabled(&ctx, true);
        assert!(fraction_at_rest(&ctx, Id::unique("never-animated"), 0.0));
        assert!(
            ctx.data(|data| data.get_temp::<MotionCache>(cache_id()).is_none()),
            "a read-only rest check must not allocate an empty MotionCache"
        );
    }
}
