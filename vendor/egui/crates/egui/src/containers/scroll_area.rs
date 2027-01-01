//! See [`ScrollArea`] for docs.

#![expect(clippy::needless_range_loop)]

use core::ops::{Add, AddAssign, BitOr, BitOrAssign};

use emath::GuiRounding as _;
use epaint::{Color32, Direction, Margin, Shape};

use crate::{
    AsIdSalt, Context, CursorIcon, Id, IdSalt, MouseWheelSource, NumExt as _, Pos2, Rangef, Rect,
    Response, Role, Sense, Ui, UiBuilder, UiKind, UiStackInfo, Vec2, Vec2b, WidgetInfo, emath,
    epaint, lerp, pass_state, pos2, remap, remap_clamp, style::KineticScrollStyle,
};

use super::scroll_physics::{AxisPhysics, WheelScroll, scroll_bounds};

#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
struct ScrollingToTarget {
    animation_time_span: (f64, f64),
    target_offset: f32,
}

/// After the fade-in completes, an auto-hiding bar stays fully present for this long without a
/// user scroll operation before its fade-out starts. Slow, intermittent wheel notches extend it.
const SCROLL_BAR_IDLE_SECONDS: f64 = 1.02;
/// One unhurried, symmetric fade for both directions. The idle hold above is what separates the
/// in and out phases; the fade itself should not feel abrupt.
const SCROLL_BAR_FADE_SECONDS: f32 = 0.34;

/// Extend an auto-hiding bar's visible interval for an operation at `now`.
///
/// A fresh reveal (the previous interval has already ended) waits for its fade-in to finish and
/// then the full idle delay. An operation while the bar is still in its visible interval resets
/// the idle clock from the operation, but never shortens a fade-in that is still in progress.
pub fn scroll_bar_hold_until(previous_until: f64, now: f64) -> f64 {
    let idle_until = now + SCROLL_BAR_IDLE_SECONDS;
    if previous_until <= now {
        now + f64::from(SCROLL_BAR_FADE_SECONDS) + SCROLL_BAR_IDLE_SECONDS
    } else {
        previous_until.max(idle_until)
    }
}

/// The auto-hiding bar's opacity for `show`, on the one fade every scroll bar shares. A caller
/// that paints its own bar (a hand-scrolled list) pairs this with [`scroll_bar_hold_until`], so
/// one affordance has one visible interval and one fade.
pub fn scroll_bar_fade(ctx: &Context, id: Id, show: bool) -> f32 {
    ctx.animate_bool_with_time_and_easing(id, show, SCROLL_BAR_FADE_SECONDS, emath::easing::ui_standard)
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct State {
    /// Positive offset means scrolling down/right.
    ///
    /// This can be outside of the valid range while the user is
    /// rubber-banding past the edge of the content (see [`crate::style::KineticScrollStyle::rubber_band`]).
    /// See [`Self::clamped_offset`] and [`Self::unclamped_offset`].
    offset: Vec2,

    /// Fraction lost when adding a local displacement to a large document offset.
    #[cfg_attr(feature = "serde", serde(skip))]
    offset_remainder: Vec2,

    /// The largest valid offset, as of last frame: `content_size - viewport_size`.
    ///
    /// Can be negative if the content is smaller than the viewport.
    max_offset: Vec2,

    /// If set, quickly but smoothly scroll to this target offset.
    offset_target: [Option<ScrollingToTarget>; 2],

    /// Were the scroll bars visible last frame?
    show_scroll: Vec2b,

    /// The content were to large to fit large frame.
    content_is_too_large: Vec2b,

    /// Did the user interact (hover or drag) the scroll bars last frame?
    scroll_bar_interaction: Vec2b,

    /// Velocity of the offset, used for kinetic scrolling and rubber-banding.
    ///
    /// Positive means the offset is increasing, i.e. the content is scrolling down/right.
    #[cfg_attr(feature = "serde", serde(skip))]
    vel: Vec2,

    /// Mouse offset relative to the top of the handle when started moving the handle.
    scroll_start_offset_from_top_left: [Option<f32>; 2],

    /// Is the scroll sticky. This is true while scroll handle is in the end position
    /// and remains that way until the user moves the `scroll_handle`. Once unstuck (false)
    /// it remains false until the scroll touches the end position, which reenables stickiness.
    scroll_stuck_to_end: Vec2b,

    /// Area that can be dragged. This is the size of the content from the last frame.
    interact_rect: Option<Rect>,

    /// If a nested wheel area was here, give it first refusal. Never a delivery target.
    #[cfg_attr(feature = "serde", serde(skip))]
    nested_wheel_rect: Option<Rect>,

    /// The last movement belonged to an edge, not a free pan. Inertia must
    /// not amplify the distance spent unwinding rubber into document travel.
    #[cfg_attr(feature = "serde", serde(skip))]
    edge_owned: Vec2b,

    /// Did the user move this area during the last frame (wheel, trackpad, drag or scroll bar)?
    /// Not persisted: it only describes the last frame.
    #[cfg_attr(feature = "serde", serde(skip))]
    user_scrolled: Vec2b,

    /// After an explicit application re-arm, the smoothed tail of a scroll gesture that was
    /// already in progress is not new user input. Ignore it (without events) until the gesture
    /// finishes, or until the user sends another wheel event.
    #[cfg_attr(feature = "serde", serde(skip))]
    ignore_wheel_tail: bool,

    /// The newest raw wheel event for this axis pointed away from the end. The smoothed tail of
    /// an earlier gesture may still point toward it; that tail must not re-arm follow behind the
    /// user's latest direction. Cleared by a wheel event toward the end, a drag, or an explicit
    /// re-arm. (Not persisted; it only describes the current gesture.)
    #[cfg_attr(feature = "serde", serde(skip))]
    wheel_away: Vec2b,

    /// Size of the viewport the content was last laid out at. A change means the content was
    /// reflowed, so a stick correction performed after layout must be painted in this same
    /// displayed frame instead of waiting for the next one.
    #[cfg_attr(feature = "serde", serde(skip))]
    last_viewport_size: Vec2,

    /// Displayed-frame number in which this area last stepped its kinetic physics / target
    /// animation. A multi-pass frame must not advance either twice.
    #[cfg_attr(feature = "serde", serde(skip))]
    frame_advanced: Option<u64>,

    /// Per-axis time until which an auto-hiding bar stays visible. A fresh reveal reserves
    /// fade-in plus the idle hold; later operations extend the idle hold from the operation.
    /// Smoothing tails and kinetic coasting do not extend it by themselves.
    #[cfg_attr(feature = "serde", serde(skip))]
    scroll_bar_hold_until: [f64; 2],

    /// Avoid replaying every frame of a continuous resize or animated collapse.
    #[cfg_attr(feature = "serde", serde(skip))]
    last_reflow_frame: Option<u64>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            offset: Vec2::ZERO,
            offset_remainder: Vec2::ZERO,
            max_offset: Vec2::ZERO,
            offset_target: Default::default(),
            show_scroll: Vec2b::FALSE,
            content_is_too_large: Vec2b::FALSE,
            scroll_bar_interaction: Vec2b::FALSE,
            vel: Vec2::ZERO,
            scroll_start_offset_from_top_left: [None; 2],
            scroll_stuck_to_end: Vec2b::TRUE,
            interact_rect: None,
            nested_wheel_rect: None,
            edge_owned: Vec2b::FALSE,
            user_scrolled: Vec2b::FALSE,
            ignore_wheel_tail: false,
            wheel_away: Vec2b::FALSE,
            last_viewport_size: Vec2::ZERO,
            frame_advanced: None,
            scroll_bar_hold_until: [f64::NEG_INFINITY; 2],
            last_reflow_frame: None,
        }
    }
}

impl State {
    /// An absolute position replaces, rather than adds to, physical motion.
    fn position_axis(&mut self, d: usize, offset: f32) {
        self.offset[d] = offset;
        self.offset_remainder[d] = 0.0;
        self.vel[d] = 0.0;
        self.offset_target[d] = None;
    }

    fn clamp_axis(&mut self, d: usize, max: f32) {
        let clamped = scroll_bounds(max).clamp(self.offset[d]);
        if clamped != self.offset[d] {
            self.offset[d] = clamped;
            self.offset_remainder[d] = 0.0;
            self.vel[d] = 0.0;
        }
    }

    /// Integrate in the viewport's local coordinate space, rounding to the
    /// document's f32 grid only once. This matters both for spring settlement
    /// and for subpixel finger packets in a multi-million-point document.
    fn move_axis<R>(
        &mut self,
        d: usize,
        mut physics: AxisPhysics,
        apply: impl FnOnce(&AxisPhysics, &mut f32, &mut f32, &mut bool) -> R,
    ) -> R {
        let base = self.offset[d];
        physics.bounds.min -= base;
        physics.bounds.max -= base;
        let mut local = self.offset_remainder[d];
        let result = apply(&physics, &mut local, &mut self.vel[d], &mut self.edge_owned[d]);
        let edge = physics.clamp(local);
        self.offset[d] = base + local;
        self.offset_remainder[d] = local - (self.offset[d] - base);
        if local != edge && self.offset[d] == base + edge {
            // A rounded-off stretch has no visible spring. Never let its
            // residual speed reappear as a free kinetic coast.
            self.vel[d] = 0.0;
        }
        result
    }

    pub fn load(ctx: &Context, id: Id) -> Option<Self> {
        ctx.data_mut(|d| d.get_persisted(id))
    }

    pub fn store(self, ctx: &Context, id: Id) {
        ctx.data_mut(|d| d.insert_persisted(id, self));
    }

    /// The current kinetic scrolling velocity of the offset, in ui points per second.
    ///
    /// Positive means the offset is increasing, i.e. the content is scrolling down/right.
    pub fn velocity(&self) -> Vec2 {
        self.vel
    }

    /// Whether this area is currently following content growth at the end of each axis.
    ///
    /// This is the follow state behind [`ScrollArea::stick_to_bottom`]: it is armed by default,
    /// is disarmed by a user scroll or a programmatic move that leaves the end, and is re-armed
    /// by a user scroll (wheel, trackpad, drag or scroll-bar drag) that reaches the end, by
    /// [`ScrollArea::rearm_stick_to_end`], or by a `ui.scroll_to_*` that the application marked
    /// as a follow-to-end action. Content growing or shrinking never changes it.
    pub fn is_stuck_to_end(&self) -> Vec2b {
        self.scroll_stuck_to_end
    }

    /// Did the user move this area during the last frame (wheel, trackpad, drag, scroll-bar drag
    /// or the kinetic tail of one of those)? Programmatic scrolls do not count.
    pub fn user_scrolled(&self) -> bool {
        self.user_scrolled.any() || self.vel != Vec2::ZERO
    }

    /// The scroll offset, clamped to the valid range `0..=max_offset`.
    ///
    /// Positive means scrolled down/right.
    ///
    /// This differs from [`Self::unclamped_offset`] only while the user is rubber-banding
    /// past the edge of the content.
    pub fn clamped_offset(&self) -> Vec2 {
        Vec2::new(
            scroll_bounds(self.max_offset.x).clamp(self.offset.x),
            scroll_bounds(self.max_offset.y).clamp(self.offset.y),
        )
    }

    /// The scroll offset, which can be outside of the valid range while the user is
    /// rubber-banding past the edge of the content
    /// (see [`crate::style::KineticScrollStyle::rubber_band`]).
    ///
    /// Positive means scrolled down/right.
    /// This is where the content is actually drawn.
    pub fn unclamped_offset(&self) -> Vec2 {
        self.offset
    }

    /// How far past the edge of the content we are, in ui points.
    ///
    /// Negative means past the start (top/left), positive means past the end (bottom/right).
    /// Zero when not rubber-banding.
    pub fn overscroll(&self) -> Vec2 {
        self.offset - self.clamped_offset()
    }

    #[deprecated = "Use `clamped_offset()` or `unclamped_offset()`"]
    pub fn offset(&self) -> Vec2 {
        self.clamped_offset()
    }
}

/// Wall-clock seconds since the previous frame, bounded for stability.
///
/// `stable_dt` falls back to `predicted_dt` after a frame that did not request an immediate
/// repaint, which would step springs and bounces with the wrong clock.
fn physics_dt(ui: &Ui) -> f32 {
    ui.input(|i| {
        if i.unstable_dt.is_finite() && i.unstable_dt > 0.0 {
            i.unstable_dt
        } else {
            i.stable_dt
        }
    })
    .clamp(0.0, 0.1)
}

/// Children contribute clipped bounds during layout. Their parent drains the union in `end`.
#[derive(Clone, Copy, Default)]
struct NestedWheelBounds(Option<Rect>);

#[derive(Clone, Copy, Default)]
struct AppliedWheel {
    activity: Vec2b,
    toward_end: Vec2b,
    reached_end: Vec2b,
    offset_before: Vec2,
}

struct WheelPolicy {
    direction: Vec2b,
    multiplier: Vec2,
    chain: bool,
}

impl WheelPolicy {
    /// Only the live area under the pointer may consume input. A nested area uses
    /// this same path before its parent tries the remaining axes in `end`.
    fn apply(&self, ui: &Ui, state: &mut State, extent: Vec2, max: Vec2) -> AppliedWheel {
        let mut applied = AppliedWheel {
            offset_before: state.offset,
            ..Default::default()
        };
        let single =
            ui.style().always_scroll_the_only_direction && self.direction.x != self.direction.y;
        let dt = physics_dt(ui);
        let kinetic = ui.spacing().scroll.kinetic;
        let mut repaint = false;
        ui.input_mut(|input| {
            let intent = input.wheel_intent_delta();
            let source = input.scroll_source();
            let momentum = source == Some(MouseWheelSource::Momentum);
            for d in 0..2 {
                if !self.direction[d] {
                    continue;
                }
                let axis = |v: Vec2| (if single { v.x + v.y } else { v[d] }) * self.multiplier[d];
                let movement = axis(input.smooth_scroll_delta());
                if movement == 0.0 && !input.has_cancelled_path(d, single) { continue; }
                if state.ignore_wheel_tail {
                    if momentum { input.absorb_coast(d, single); }
                    input.consume_wheel(d, single);
                    continue;
                }
                let physics = AxisPhysics {
                    bounds: scroll_bounds(max[d]),
                    viewport_extent: extent[d],
                    style: KineticScrollStyle {
                        rubber_band: kinetic.rubber_band && max[d] > 0.0,
                        ..kinetic
                    },
                };
                if momentum && (state.edge_owned[d] || physics.is_rubber_banding(state.offset[d])) {
                    input.absorb_coast(d, single);
                    input.consume_wheel(d, single);
                    continue;
                }
                let steps = input.wheel_steps();
                let raw = steps.iter().rev().map(|&step| axis(step)).find(|v| *v != 0.0);
                let mut touched_edge = false;
                let consumed = state.move_axis(d, physics, |p, offset, vel, edge_owned| {
                    let mut apply = |motion: f32| {
                        let returning = p.is_rubber_banding(*offset);
                        let used = p.wheel(
                            offset,
                            vel,
                            WheelScroll {
                                delta: -motion,
                                source,
                                can_chain_to_parent: self.chain,
                                dt,
                            },
                            edge_owned,
                        );
                        if used && source == Some(MouseWheelSource::Trackpad) {
                            // Keep the 1:1 direct reversal, including any remainder
                            // inside the bounds. Only the next free sample can flick.
                            *edge_owned = returning || p.is_rubber_banding(*offset);
                            touched_edge |= *edge_owned;
                        }
                        used
                    };
                    if source != Some(MouseWheelSource::Trackpad) || steps.len() <= 1 {
                        return apply(movement);
                    }
                    // Non-linear resistance is path dependent. Replaying the
                    // sum as one step loses a reversal inside the OS batch.
                    let mut used = false;
                    for &step in steps {
                        let motion = axis(step);
                        if motion != 0.0 {
                            used |= apply(motion);
                        }
                    }
                    used
                });
                // A wheel pointing into a hard edge still expresses intent to follow.
                // In a nested child that cannot move the parent owns that intent.
                if !consumed && self.chain {
                    continue;
                }
                if touched_edge {
                    input.forget_edge_velocity(d, single);
                }
                state.offset_target[d] = None;
                if let Some(raw) = raw {
                    state.wheel_away[d] = raw > 0.0;
                }
                let movement = if source == Some(MouseWheelSource::Trackpad) { raw.unwrap_or(movement) } else { movement };
                if state.wheel_away[d] || (movement > 0.0 && max[d] > 0.01) {
                    state.scroll_stuck_to_end[d] = false;
                }
                applied.activity[d] = true;
                applied.toward_end[d] = movement < 0.0 && !state.wheel_away[d];
                applied.reached_end[d] = applied.toward_end[d]
                    && applied.offset_before[d] - axis(intent)
                        >= state.max_offset[d] - 0.01;
                if !consumed {
                    continue;
                }
                if momentum && state.edge_owned[d] {
                    input.absorb_coast(d, single);
                }
                input.consume_wheel(d, single);
                repaint |= physics.is_rubber_banding(state.offset[d]) && source != Some(MouseWheelSource::Trackpad);
            }
        });
        if repaint {
            ui.request_repaint();
        }
        applied
    }
}

pub struct ScrollAreaOutput<R> {
    /// What the user closure returned.
    pub inner: R,

    /// [`Id`] of the [`ScrollArea`].
    pub id: Id,

    /// The current state of the scroll area.
    pub state: State,

    /// The size of the content. If this is larger than [`Self::inner_rect`],
    /// then there was need for scrolling.
    pub content_size: Vec2,

    /// Where on the screen the content is (excludes scroll bars).
    pub inner_rect: Rect,

    /// Offset used for layout, clipping and hit-testing in this pass.
    pub layout_offset: Vec2,
}

/// Indicate whether the horizontal and vertical scroll bars must be always visible, hidden or visible when needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum ScrollBarVisibility {
    /// Hide scroll bar even if they are needed.
    ///
    /// You can still scroll, with the scroll-wheel
    /// and by dragging the contents, but there is no
    /// visual indication of how far you have scrolled.
    AlwaysHidden,

    /// Show scroll bars only when the content size exceeds the container,
    /// i.e. when there is any need to scroll.
    ///
    /// This is the default.
    VisibleWhenNeeded,

    /// Show scroll bars only while this scroll area is being scrolled (wheel, touch/kinetic
    /// movement, scroll-bar drag, or an animated scroll). Used by hosts that follow the system
    /// "always show scroll bars" accessibility preference.
    WhenScrolling,

    /// Always show the scroll bar, even if the contents fit in the container
    /// and there is no need to scroll.
    AlwaysVisible,
}

impl Default for ScrollBarVisibility {
    #[inline]
    fn default() -> Self {
        Self::VisibleWhenNeeded
    }
}

impl ScrollBarVisibility {
    pub const ALL: [Self; 4] = [
        Self::AlwaysHidden,
        Self::VisibleWhenNeeded,
        Self::WhenScrolling,
        Self::AlwaysVisible,
    ];
}

/// When [`ScrollArea`] should let the user scroll by dragging the content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum DragScroll {
    /// Never scroll on pointer drag.
    Never,

    /// Only allow drag-to-scroll for direct touch. The recommended default.
    #[default]
    OnTouch,

    /// Always allow drag-to-scroll, even with a mouse.
    Always,
}

impl DragScroll {
    /// Whether drag-to-scroll is currently active.
    ///
    /// Checks for active contacts (via [`crate::InputState::any_touches`])
    /// when `self` is [`Self::OnTouch`].
    pub fn enabled(self, ctx: &Context) -> bool {
        match self {
            Self::Never => false,
            Self::OnTouch => ctx.input(|i| i.any_touches()),
            Self::Always => true,
        }
    }
}

impl BitOr for DragScroll {
    type Output = Self;

    /// Combine two settings, picking the more permissive one.
    /// `Always > OnTouch > Never`.
    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        match (self, rhs) {
            (Self::Always, _) | (_, Self::Always) => Self::Always,
            (Self::OnTouch, _) | (_, Self::OnTouch) => Self::OnTouch,
            (Self::Never, Self::Never) => Self::Never,
        }
    }
}

/// What is the source of scrolling for a [`ScrollArea`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct ScrollSource {
    /// Scroll the area by dragging a scroll bar.
    ///
    /// By default the scroll bars remain visible to show current position.
    /// To hide them use [`ScrollArea::scroll_bar_visibility()`].
    pub scroll_bar: bool,

    /// Scroll the area by dragging the contents.
    ///
    /// Defaults to [`DragScroll::OnTouch`]: only active when a touch screen is
    /// detected. Set to [`DragScroll::Always`] to force it on, or
    /// [`DragScroll::Never`] to disable.
    pub drag: DragScroll,

    /// Scroll the area by scrolling (or shift scrolling) the mouse wheel with
    /// the mouse cursor over the [`ScrollArea`].
    pub mouse_wheel: bool,
}

impl Default for ScrollSource {
    /// `scroll_bar` and `mouse_wheel` enabled; `drag` set to [`DragScroll::OnTouch`].
    fn default() -> Self {
        Self {
            scroll_bar: true,
            drag: DragScroll::OnTouch,
            mouse_wheel: true,
        }
    }
}

impl ScrollSource {
    pub const NONE: Self = Self {
        scroll_bar: false,
        drag: DragScroll::Never,
        mouse_wheel: false,
    };
    pub const ALL: Self = Self {
        scroll_bar: true,
        drag: DragScroll::Always,
        mouse_wheel: true,
    };
    pub const SCROLL_BAR: Self = Self {
        scroll_bar: true,
        drag: DragScroll::Never,
        mouse_wheel: false,
    };
    pub const DRAG: Self = Self {
        scroll_bar: false,
        drag: DragScroll::Always,
        mouse_wheel: false,
    };
    pub const MOUSE_WHEEL: Self = Self {
        scroll_bar: false,
        drag: DragScroll::Never,
        mouse_wheel: true,
    };

    /// Is everything disabled?
    #[inline]
    pub fn is_none(&self) -> bool {
        self == &Self::NONE
    }

    /// Is anything enabled?
    #[inline]
    pub fn any(&self) -> bool {
        self.scroll_bar || self.drag != DragScroll::Never || self.mouse_wheel
    }

    /// Is everything enabled?
    #[inline]
    pub fn is_all(&self) -> bool {
        self.scroll_bar && self.drag == DragScroll::Always && self.mouse_wheel
    }
}

impl BitOr for ScrollSource {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self {
            scroll_bar: self.scroll_bar | rhs.scroll_bar,
            drag: self.drag | rhs.drag,
            mouse_wheel: self.mouse_wheel | rhs.mouse_wheel,
        }
    }
}

#[expect(clippy::suspicious_arithmetic_impl)]
impl Add for ScrollSource {
    type Output = Self;

    #[inline]
    fn add(self, rhs: Self) -> Self::Output {
        self | rhs
    }
}

impl BitOrAssign for ScrollSource {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        *self = *self | rhs;
    }
}

impl AddAssign for ScrollSource {
    #[inline]
    fn add_assign(&mut self, rhs: Self) {
        *self = *self + rhs;
    }
}

/// Add vertical and/or horizontal scrolling to a contained [`Ui`].
///
/// By default, scroll bars only show up when needed, i.e. when the contents
/// is larger than the container.
/// This is controlled by [`Self::scroll_bar_visibility`].
///
/// There are two flavors of scroll areas: solid and floating.
/// Solid scroll bars use up space, reducing the amount of space available
/// to the contents. Floating scroll bars float on top of the contents, covering it.
/// You can change the scroll style by changing the [`crate::style::Spacing::scroll`].
///
/// ### Coordinate system
/// * content: size of contents (generally large; that's why we want scroll bars)
/// * outer: size of scroll area including scroll bar(s)
/// * inner: excluding scroll bar(s). The area we clip the contents to. Includes `content_margin`.
///
/// If the floating scroll bars settings is turned on then `inner == outer`.
///
/// ## Example
/// ```
/// # egui::__run_test_ui(|ui| {
/// egui::ScrollArea::vertical().show(ui, |ui| {
///     // Add a lot of widgets here.
/// });
/// # });
/// ```
///
/// You can scroll to an element using [`crate::Response::scroll_to_me`], [`Ui::scroll_to_cursor`] and [`Ui::scroll_to_rect`].
///
/// ## See also
/// If you want to allow zooming, use [`crate::Scene`].
#[derive(Clone, Debug)]
#[must_use = "You should call .show()"]
pub struct ScrollArea {
    /// Do we have horizontal/vertical scrolling enabled?
    direction_enabled: Vec2b,

    auto_shrink: Vec2b,
    max_size: Vec2,
    min_scrolled_size: Vec2,
    scroll_bar_visibility: ScrollBarVisibility,
    scroll_bar_rect: Option<Rect>,
    id_salt: Option<IdSalt>,
    offset_x: Option<f32>,
    offset_y: Option<f32>,
    on_hover_cursor: Option<CursorIcon>,
    on_drag_cursor: Option<CursorIcon>,
    scroll_source: ScrollSource,
    wheel_scroll_multiplier: Vec2,

    content_margin: Option<Margin>,

    /// If true for vertical or horizontal the scroll wheel will stick to the
    /// end position until user manually changes position. It will become true
    /// again once a user scroll (wheel, trackpad, drag or scroll-bar drag) reaches the end,
    /// or [`Self::rearm_stick_to_end`] is called. Content growth/shrinkage alone never
    /// re-arms it.
    stick_to_end: Vec2b,

    /// Re-arm the follow state before this frame's content is laid out.
    rearm_stick_to_end: bool,

    /// If false, `scroll_to_*` functions will not be animated
    animated: bool,
}

impl ScrollArea {
    /// Create a horizontal scroll area.
    #[inline]
    pub fn horizontal() -> Self {
        Self::new([true, false])
    }

    /// Create a vertical scroll area.
    #[inline]
    pub fn vertical() -> Self {
        Self::new([false, true])
    }

    /// Create a bi-directional (horizontal and vertical) scroll area.
    #[inline]
    pub fn both() -> Self {
        Self::new([true, true])
    }

    /// Create a scroll area where both direction of scrolling is disabled.
    /// It's unclear why you would want to do this.
    #[inline]
    pub fn neither() -> Self {
        Self::new([false, false])
    }

    /// Create a scroll area where you decide which axis has scrolling enabled.
    /// For instance, `ScrollArea::new([true, false])` enables horizontal scrolling.
    pub fn new(direction_enabled: impl Into<Vec2b>) -> Self {
        Self {
            direction_enabled: direction_enabled.into(),
            auto_shrink: Vec2b::TRUE,
            max_size: Vec2::INFINITY,
            min_scrolled_size: Vec2::splat(64.0),
            scroll_bar_visibility: Default::default(),
            scroll_bar_rect: None,
            id_salt: None,
            offset_x: None,
            offset_y: None,
            on_hover_cursor: None,
            on_drag_cursor: None,
            scroll_source: ScrollSource::default(),
            wheel_scroll_multiplier: Vec2::splat(1.0),
            content_margin: None,
            stick_to_end: Vec2b::FALSE,
            rearm_stick_to_end: false,
            animated: true,
        }
    }

    /// The maximum width of the outer frame of the scroll area.
    ///
    /// Use `f32::INFINITY` if you want the scroll area to expand to fit the surrounding [`Ui`] (default).
    ///
    /// See also [`Self::auto_shrink`].
    #[inline]
    pub fn max_width(mut self, max_width: f32) -> Self {
        self.max_size.x = max_width;
        self
    }

    /// The maximum height of the outer frame of the scroll area.
    ///
    /// Use `f32::INFINITY` if you want the scroll area to expand to fit the surrounding [`Ui`] (default).
    ///
    /// See also [`Self::auto_shrink`].
    #[inline]
    pub fn max_height(mut self, max_height: f32) -> Self {
        self.max_size.y = max_height;
        self
    }

    /// The minimum width of a horizontal scroll area which requires scroll bars.
    ///
    /// The [`ScrollArea`] will only become smaller than this if the content is smaller than this
    /// (and so we don't require scroll bars).
    ///
    /// Default: `64.0`.
    #[inline]
    pub fn min_scrolled_width(mut self, min_scrolled_width: f32) -> Self {
        self.min_scrolled_size.x = min_scrolled_width;
        self
    }

    /// The minimum height of a vertical scroll area which requires scroll bars.
    ///
    /// The [`ScrollArea`] will only become smaller than this if the content is smaller than this
    /// (and so we don't require scroll bars).
    ///
    /// Default: `64.0`.
    #[inline]
    pub fn min_scrolled_height(mut self, min_scrolled_height: f32) -> Self {
        self.min_scrolled_size.y = min_scrolled_height;
        self
    }

    /// Set the visibility of both horizontal and vertical scroll bars.
    ///
    /// With `ScrollBarVisibility::VisibleWhenNeeded` (default), the scroll bar will be visible only when needed.
    #[inline]
    pub fn scroll_bar_visibility(mut self, scroll_bar_visibility: ScrollBarVisibility) -> Self {
        self.scroll_bar_visibility = scroll_bar_visibility;
        self
    }

    /// Specify within which screen-space rectangle to show the scroll bars.
    ///
    /// This can be used to move the scroll bars to a smaller region of the `ScrollArea`,
    /// for instance if you are painting a sticky header on top of it.
    #[inline]
    pub fn scroll_bar_rect(mut self, scroll_bar_rect: Rect) -> Self {
        self.scroll_bar_rect = Some(scroll_bar_rect);
        self
    }

    /// A source for the unique [`Id`], e.g. `.id_salt("second_scroll_area")` or `.id_salt(loop_index)`.
    #[inline]
    pub fn id_salt(mut self, id_salt: impl AsIdSalt) -> Self {
        self.id_salt = Some(IdSalt::new(id_salt));
        self
    }

    /// Set the horizontal and vertical scroll offset position.
    ///
    /// Positive offset means scrolling down/right.
    ///
    /// See also: [`Self::vertical_scroll_offset`], [`Self::horizontal_scroll_offset`],
    /// [`Ui::scroll_to_cursor`](crate::ui::Ui::scroll_to_cursor) and
    /// [`Response::scroll_to_me`](crate::Response::scroll_to_me)
    #[inline]
    pub fn scroll_offset(mut self, offset: Vec2) -> Self {
        self.offset_x = Some(offset.x);
        self.offset_y = Some(offset.y);
        self
    }

    /// Set the vertical scroll offset position.
    ///
    /// Positive offset means scrolling down.
    ///
    /// See also: [`Self::scroll_offset`], [`Ui::scroll_to_cursor`](crate::ui::Ui::scroll_to_cursor) and
    /// [`Response::scroll_to_me`](crate::Response::scroll_to_me)
    #[inline]
    pub fn vertical_scroll_offset(mut self, offset: f32) -> Self {
        self.offset_y = Some(offset);
        self
    }

    /// Set the horizontal scroll offset position.
    ///
    /// Positive offset means scrolling right.
    ///
    /// See also: [`Self::scroll_offset`], [`Ui::scroll_to_cursor`](crate::ui::Ui::scroll_to_cursor) and
    /// [`Response::scroll_to_me`](crate::Response::scroll_to_me)
    #[inline]
    pub fn horizontal_scroll_offset(mut self, offset: f32) -> Self {
        self.offset_x = Some(offset);
        self
    }

    /// Set the cursor used when the mouse pointer is hovering over the [`ScrollArea`].
    ///
    /// Only applies if [`Self::scroll_source()`] has set [`ScrollSource::drag`] to `true`.
    ///
    /// Any changes to the mouse cursor made within the contents of the [`ScrollArea`] will
    /// override this setting.
    #[inline]
    pub fn on_hover_cursor(mut self, cursor: CursorIcon) -> Self {
        self.on_hover_cursor = Some(cursor);
        self
    }

    /// Set the cursor used when the [`ScrollArea`] is being dragged.
    ///
    /// Only applies if [`Self::scroll_source()`] has set [`ScrollSource::drag`] to `true`.
    ///
    /// Any changes to the mouse cursor made within the contents of the [`ScrollArea`] will
    /// override this setting.
    #[inline]
    pub fn on_drag_cursor(mut self, cursor: CursorIcon) -> Self {
        self.on_drag_cursor = Some(cursor);
        self
    }

    /// Turn on/off scrolling on the horizontal axis.
    #[inline]
    pub fn hscroll(mut self, hscroll: bool) -> Self {
        self.direction_enabled[0] = hscroll;
        self
    }

    /// Turn on/off scrolling on the vertical axis.
    #[inline]
    pub fn vscroll(mut self, vscroll: bool) -> Self {
        self.direction_enabled[1] = vscroll;
        self
    }

    /// Turn on/off scrolling on the horizontal/vertical axes.
    ///
    /// You can pass in `false`, `true`, `[false, true]` etc.
    #[inline]
    pub fn scroll(mut self, direction_enabled: impl Into<Vec2b>) -> Self {
        self.direction_enabled = direction_enabled.into();
        self
    }

    /// Control the scrolling behavior.
    ///
    /// * If `true` (default), the scroll area will respond to user scrolling.
    /// * If `false`, the scroll area will not respond to user scrolling.
    ///
    /// This can be used, for example, to optionally freeze scrolling while the user
    /// is typing text in a [`crate::TextEdit`] widget contained within the scroll area.
    ///
    /// What sources does the [`ScrollArea`] use for scrolling the contents.
    #[inline]
    pub fn scroll_source(mut self, scroll_source: ScrollSource) -> Self {
        self.scroll_source = scroll_source;
        self
    }

    /// The scroll amount caused by a mouse wheel scroll is multiplied by this amount.
    ///
    /// Independent for each scroll direction. Defaults to `Vec2{x: 1.0, y: 1.0}`.
    ///
    /// This can invert or effectively disable mouse scrolling.
    #[inline]
    pub fn wheel_scroll_multiplier(mut self, multiplier: Vec2) -> Self {
        self.wheel_scroll_multiplier = multiplier;
        self
    }

    /// For each axis, should the containing area shrink if the content is small?
    ///
    /// * If `true`, egui will add blank space outside the scroll area.
    /// * If `false`, egui will add blank space inside the scroll area.
    ///
    /// Default: `true`.
    #[inline]
    pub fn auto_shrink(mut self, auto_shrink: impl Into<Vec2b>) -> Self {
        self.auto_shrink = auto_shrink.into();
        self
    }

    /// Should the scroll area animate `scroll_to_*` functions?
    ///
    /// Default: `true`.
    #[inline]
    pub fn animated(mut self, animated: bool) -> Self {
        self.animated = animated;
        self
    }

    /// Is any scrolling enabled?
    pub(crate) fn is_any_scroll_enabled(&self) -> bool {
        self.direction_enabled[0] || self.direction_enabled[1]
    }

    /// Extra margin added around the contents.
    ///
    /// The scroll bars will be either on top of this margin, or outside of it,
    /// depending on the value of [`crate::style::ScrollStyle::floating`].
    ///
    /// Default: [`crate::style::ScrollStyle::content_margin`].
    #[inline]
    pub fn content_margin(mut self, margin: impl Into<Margin>) -> Self {
        self.content_margin = Some(margin.into());
        self
    }

    /// The scroll handle will stick to the rightmost position even while the content size
    /// changes dynamically. This can be useful to simulate text scrollers coming in from right
    /// hand side. The scroll handle remains stuck until user manually changes position. Once "unstuck"
    /// it will remain focused on whatever content viewport the user left it on. If the scroll
    /// handle is dragged all the way to the right it will again become stuck and remain there
    /// until manually pulled from the end position.
    #[inline]
    pub fn stick_to_right(mut self, stick: bool) -> Self {
        self.stick_to_end[0] = stick;
        self
    }

    /// The scroll handle will stick to the bottom position even while the content size
    /// changes dynamically. This can be useful to simulate terminal UIs or log/info scrollers.
    /// The scroll handle remains stuck until user manually changes position. Once "unstuck"
    /// it will remain focused on whatever content viewport the user left it on. If the scroll
    /// handle is dragged to the bottom it will again become stuck and remain there until manually
    /// pulled from the end position.
    #[inline]
    pub fn stick_to_bottom(mut self, stick: bool) -> Self {
        self.stick_to_end[1] = stick;
        self
    }

    /// Re-arm [`Self::stick_to_bottom`] / [`Self::stick_to_right`] for this frame.
    ///
    /// Manual scrolling is authoritative: a wheel, trackpad, drag or scroll-bar movement that
    /// leaves the end disarms follow until a later user scroll reaches the end. Content growth
    /// and programmatic scrolls that land at the end must not be mistaken for that gesture, so an
    /// application that deliberately brings the viewport to the latest content and wants later
    /// growth to keep following calls this on the frame of that jump.
    #[inline]
    pub fn rearm_stick_to_end(mut self) -> Self {
        self.rearm_stick_to_end = true;
        self
    }
}

struct Prepared {
    id: Id,
    state: State,

    auto_shrink: Vec2b,

    /// Does this `ScrollArea` have horizontal/vertical scrolling enabled?
    direction_enabled: Vec2b,

    /// Smoothly interpolated boolean of whether or not to show the scroll bars.
    show_bars_factor: Vec2,

    /// Per axis, is the scroll bar's column reserved this frame? For solid bars this is a
    /// presence decision (content overflow / fade still running), not the animated fade itself.
    bar_reserved: Vec2b,

    /// How much horizontal and vertical space are used up by the
    /// width of the vertical bar, and the height of the horizontal bar?
    ///
    /// This is always zero for floating scroll bars.
    ///
    /// For solid bars this is the bar presence (`bar_reserved`) times the allocated width, so a
    /// fade never changes the content width. That's because horizontal scroll uses up vertical
    /// space, and vice versa.
    current_bar_use: Vec2,

    scroll_bar_visibility: ScrollBarVisibility,
    /// Was this area scrolling when the frame began? Captured before wheel deltas are consumed.
    scroll_activity: bool,
    /// The auto-hide hold and hover state, carried to the post-layout visibility update.
    auto_hide_extra: Vec2b,
    scroll_bar_rect: Option<Rect>,

    /// Where on the screen the content is (excludes scroll bars; includes `content_margin`).
    inner_rect: Rect,

    content_ui: Ui,

    layout_offset: Vec2,
    applied_wheel: AppliedWheel,
    deferred_wheel: Option<WheelPolicy>,

    /// Relative coordinates: the offset and size of the view of the inner UI.
    /// `viewport.min == ZERO` means we scrolled to the top.
    viewport: Rect,

    scroll_source: ScrollSource,
    stick_to_end: Vec2b,

    /// Did the caller supply an explicit offset for this frame?
    explicit_offset: Vec2b,

    /// If there was a scroll target before the [`ScrollArea`] was added this frame, it's
    /// not for us to handle so we save it and restore it after this [`ScrollArea`] is done.
    saved_scroll_target: [Option<pass_state::ScrollTarget>; 2],

    /// The response from dragging the background (if enabled)
    background_drag_response: Option<Response>,

    animated: bool,

    /// Along which axes the offset is deliberately outside the valid range this frame
    /// (rubber-banding), and so should not be clamped.
    rubber_banding: Vec2b,
}

impl ScrollArea {
    fn begin(self, ui: &mut Ui) -> Prepared {
        let Self {
            direction_enabled,
            auto_shrink,
            max_size,
            min_scrolled_size,
            scroll_bar_visibility,
            scroll_bar_rect,
            id_salt,
            offset_x,
            offset_y,
            on_hover_cursor,
            on_drag_cursor,
            scroll_source,
            wheel_scroll_multiplier,
            content_margin: _, // Used elsewhere
            stick_to_end,
            rearm_stick_to_end,
            animated,
        } = self;

        let ctx = ui.ctx().clone();

        let id_salt = id_salt.unwrap_or_else(|| IdSalt::new("scroll_area"));
        let id = ui.make_persistent_id(id_salt);
        ctx.check_for_id_clash(
            id,
            Rect::from_min_size(ui.available_rect_before_wrap().min, Vec2::ZERO),
            "ScrollArea",
        );
        let mut state = State::load(&ctx, id).unwrap_or_default();

        // Hosts can hand the default policy to the system accessibility preference. Barehand puts
        // its mirrored "always show scroll bars" flag in context data and every explicit call site
        // also passes the variant; mapping the default here covers egui-owned lists (combo boxes,
        // menus) that do not know the host policy.
        let scroll_bar_visibility =
            if scroll_bar_visibility == ScrollBarVisibility::VisibleWhenNeeded {
                if ctx.data(|data| {
                    data.get_temp::<bool>(Id::unique("barehand-system-scrollbars-always-visible"))
                        .unwrap_or(false)
                }) {
                    ScrollBarVisibility::AlwaysVisible
                } else {
                    ScrollBarVisibility::WhenScrolling
                }
            } else {
                scroll_bar_visibility
            };

        let explicit_offset = Vec2b::new(offset_x.is_some(), offset_y.is_some());
        for (d, offset) in [offset_x, offset_y].into_iter().enumerate() {
            if offset.is_some() || rearm_stick_to_end {
                state.position_axis(d, offset.unwrap_or(state.offset[d]));
            }
        }
        // An application-driven jump to the latest content is the one programmatic move that
        // re-arms follow. User gestures and programmatic moves away are the only other writers.
        let wheel_scrolling = ui.input(|input| input.scroll_source()).is_some();
        let new_wheel_events = ui.input(|input| {
            input.events.iter().any(|event| {
                matches!(
                    event,
                    crate::Event::MouseWheel {
                        source,
                        phase,
                        delta,
                        ..
                    } if *source != MouseWheelSource::Momentum
                        && !matches!(phase, crate::TouchPhase::End | crate::TouchPhase::Cancel)
                        && *delta != Vec2::ZERO
                )
            })
        });
        if state.ignore_wheel_tail && (new_wheel_events || !wheel_scrolling) {
            // The gesture finished, or the user started a new one: normal wheel handling resumes.
            state.ignore_wheel_tail = false;
        }
        if rearm_stick_to_end {
            // The application's explicit action supersedes the kinetic tail of an earlier user
            // scroll; a wheel event in this same frame still wins (it is handled below and can
            // disarm again).
            state.edge_owned = Vec2b::FALSE;
            state.scroll_stuck_to_end = Vec2b::TRUE;
            state.wheel_away = Vec2b::FALSE;
            // A wheel notch is smoothed over several frames and a click can land while that tail
            // is still playing. Those eventless frames are not new input; the explicit jump wins.
            if !new_wheel_events {
                state.ignore_wheel_tail = true;
            }
        }

        // `WhenScrolling` follows the host's auto-hide mode. An auto-hide bar is visible while
        // the user is operating this area, then for a fixed hold after its fade-in completes.
        // Smoothing tails and kinetic coasting are scrolling motion, not new user operations;
        // they must not keep the bar alive indefinitely after the input has stopped.
        let overlay_area = ui.available_rect_before_wrap();
        let pointer_here = ui.rect_contains_pointer(overlay_area);
        // Stop the previous gesture at the displayed offset before laying out
        // the first mouse press. Otherwise touch inertia moves the pressed word
        // out from under a stationary mouse between down and up.
        if ui.is_enabled()
            && let Some((pos, _)) = ui.input(|i| i.pointer_button_event(crate::PointerButton::Primary, true))
            && state.interact_rect.is_some_and(|rect| rect.contains(pos))
            && ui.ctx().layer_id_at(pos) == Some(ui.layer_id())
        {
            state.vel = Vec2::ZERO;
            state.ignore_wheel_tail = !new_wheel_events && wheel_scrolling;
        }
        let raw_wheel_here = pointer_here
            && scroll_source.mouse_wheel
            && ui.is_enabled()
            && ui.input(|input| {
                input.events.iter().any(|event| match event {
                    crate::Event::MouseWheel { phase, source, .. } => {
                        *source != MouseWheelSource::Momentum
                            && !matches!(phase, crate::TouchPhase::End | crate::TouchPhase::Cancel)
                            && input.zoom_delta() == 1.0
                    }
                    _ => false,
                })
            });
        let raw_scroll_activity = raw_wheel_here
            || state.offset_target.iter().any(|target| target.is_some())
            || state.scroll_bar_interaction.any()
            || state
                .scroll_start_offset_from_top_left
                .iter()
                .any(|offset| offset.is_some());
        let scroll_style = ui.spacing().scroll;
        let now = ctx.input(|input| input.time);
        let bar_area = scroll_bar_rect.unwrap_or(overlay_area);
        // A hidden bar still needs a hover target: the strip where it will appear, at the
        // trailing edge(s) of the area. Only the top layer may reveal it, so a Settings sheet
        // or another foreground surface cannot make the log's bar flash underneath it.
        let bar_hint = (scroll_style.bar_width
            + scroll_style.bar_inner_margin
            + scroll_style.bar_outer_margin)
            .max(scroll_style.floating_width)
            + 4.0;
        let pointer_pos = ctx.input(|input| input.pointer.hover_pos());
        let pointer_on_this_layer = pointer_pos
            .and_then(|position| ctx.layer_id_at(position))
            .is_none_or(|layer| layer == ui.layer_id());
        let hover_v = state.content_is_too_large.y
            && pointer_pos.is_some_and(|position| {
                pointer_on_this_layer
                    && bar_area.contains(position)
                    && position.x >= bar_area.right() - bar_hint
            });
        let hover_h = state.content_is_too_large.x
            && pointer_pos.is_some_and(|position| {
                pointer_on_this_layer
                    && bar_area.contains(position)
                    && position.y >= bar_area.bottom() - bar_hint
            });
        let hover_bars = Vec2b::new(hover_h, hover_v);
        let bar_reveal = Vec2b::new(
            raw_scroll_activity || hover_bars.x,
            raw_scroll_activity || hover_bars.y,
        );
        if matches!(scroll_bar_visibility, ScrollBarVisibility::WhenScrolling) {
            for d in 0..2 {
                if bar_reveal[d] {
                    state.scroll_bar_hold_until[d] =
                        scroll_bar_hold_until(state.scroll_bar_hold_until[d], now);
                }
            }
        }
        let holding = Vec2b::new(
            state.scroll_bar_hold_until[0] > now,
            state.scroll_bar_hold_until[1] > now,
        );
        let show_bars: Vec2b = match scroll_bar_visibility {
            ScrollBarVisibility::AlwaysHidden => Vec2b::FALSE,
            ScrollBarVisibility::VisibleWhenNeeded => state.show_scroll,
            ScrollBarVisibility::WhenScrolling => Vec2b::new(
                state.content_is_too_large.x && (bar_reveal.x || holding.x),
                state.content_is_too_large.y && (bar_reveal.y || holding.y),
            ),
            ScrollBarVisibility::AlwaysVisible => direction_enabled,
        };

        // A gentler, symmetric fade than the global widget animation. The hold above starts
        // only after this fade-in has completed, so the bar never begins disappearing while it
        // is still arriving.
        let show_bars_factor = Vec2::new(
            ctx.animate_bool_with_time_and_easing(
                id.with("h"),
                show_bars[0],
                SCROLL_BAR_FADE_SECONDS,
                emath::easing::ui_standard,
            ),
            ctx.animate_bool_with_time_and_easing(
                id.with("v"),
                show_bars[1],
                SCROLL_BAR_FADE_SECONDS,
                emath::easing::ui_standard,
            ),
        );
        if matches!(scroll_bar_visibility, ScrollBarVisibility::WhenScrolling)
            && !bar_reveal.any()
            && state.content_is_too_large.any()
        {
            let mut remaining = f64::INFINITY;
            for d in 0..2 {
                if holding[d] {
                    remaining = remaining.min(state.scroll_bar_hold_until[d] - now);
                }
            }
            if remaining > 0.01 && remaining.is_finite() {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(remaining));
            }
        }
        // Solid bars reserve their column by presence, not in proportion to the fade factor.
        // Animating that reserved width reflows the content on every fade frame (a Settings page
        // visibly jumps when its bar appears or leaves); the fade belongs in the bar's opacity.
        // Reserve while the content overflows or the bar is still fading, so the fade never
        // changes the content width and a page does not reflow each time a scroll begins.
        let bar_reserved = if scroll_style.floating {
            show_bars
        } else {
            match scroll_bar_visibility {
                ScrollBarVisibility::AlwaysHidden => Vec2b::FALSE,
                ScrollBarVisibility::AlwaysVisible => direction_enabled,
                ScrollBarVisibility::VisibleWhenNeeded | ScrollBarVisibility::WhenScrolling => {
                    Vec2b::new(
                        state.content_is_too_large.x || show_bars[0] || show_bars_factor.x > 0.0,
                        state.content_is_too_large.y || show_bars[1] || show_bars_factor.y > 0.0,
                    )
                }
            }
        };
        let current_bar_use = if scroll_style.floating {
            show_bars.to_vec2().yx() * scroll_style.allocated_width()
        } else {
            bar_reserved.to_vec2().yx() * scroll_style.allocated_width()
        };

        let available_outer = ui.available_rect_before_wrap();

        let outer_size = available_outer.size().at_most(max_size);

        let inner_size = {
            let mut inner_size = outer_size - current_bar_use;

            // Don't go so far that we shrink to zero.
            // In particular, if we put a [`ScrollArea`] inside of a [`ScrollArea`], the inner
            // one shouldn't collapse into nothingness.
            // See https://github.com/emilk/egui/issues/1097
            for d in 0..2 {
                if direction_enabled[d] {
                    inner_size[d] = inner_size[d].max(min_scrolled_size[d]);
                }
            }
            inner_size
        };

        let inner_rect = Rect::from_min_size(available_outer.min, inner_size);

        let mut content_max_size = inner_size;

        if true {
            // Tell the inner Ui to *try* to fit the content without needing to scroll,
            // i.e. better to wrap text and shrink images than showing a horizontal scrollbar!
        } else {
            // Tell the inner Ui to use as much space as possible, we can scroll to see it!
            for d in 0..2 {
                if direction_enabled[d] {
                    content_max_size[d] = f32::INFINITY;
                }
            }
        }

        let dt = physics_dt(ui);

        let kinetic_style = ui.spacing().scroll.kinetic;
        let mut rubber_banding = Vec2b::FALSE;

        let axis_physics: [AxisPhysics; 2] = core::array::from_fn(|d| AxisPhysics {
            bounds: scroll_bounds(state.max_offset[d]),
            viewport_extent: inner_size[d],
            style: KineticScrollStyle {
                // Only rubber-band along axes that actually have something to scroll:
                rubber_band: kinetic_style.rubber_band
                    && direction_enabled[d]
                    && state.content_is_too_large[d],
                ..kinetic_style
            },
        });

        let background_drag_response = if scroll_source.drag != DragScroll::Never
            && ui.is_enabled()
            && state.content_is_too_large.any()
        {
            // Drag contents to scroll (for touch screens mostly).
            // We must do this BEFORE adding content to the `ScrollArea`,
            // or we will steal input from the widgets we contain.
            // Register even before the very first touch. Hit testing selects
            // the correct device on press and retains the capture until up.
            let sense = match scroll_source.drag {
                DragScroll::OnTouch => Sense::DRAG | Sense::TOUCH_DRAG_ONLY,
                _ => Sense::DRAG,
            };
            let content_response_option = state
                .interact_rect
                .map(|rect| ui.interact(rect, id.with("area"), sense));

            // Set the desired mouse cursors.
            if let Some(response) = &content_response_option {
                if response.dragged()
                    && let Some(cursor) = on_drag_cursor
                {
                    ui.set_cursor_icon(cursor);
                } else if response.hovered()
                    && let Some(cursor) = on_hover_cursor
                {
                    ui.set_cursor_icon(cursor);
                }
            }

            content_response_option
        } else {
            None
        };

        // A multi-pass frame replays the same input; kinetic physics and the target animation
        // must advance only once per displayed frame.
        let frame_nr = ctx.cumulative_frame_nr();
        let frame_replay = state.frame_advanced == Some(frame_nr);
        if !frame_replay {
            state.user_scrolled = Vec2b::FALSE;
        }

        let dragging = background_drag_response
            .as_ref()
            .is_some_and(|r| r.dragged());
        let release = background_drag_response
            .as_ref()
            .filter(|r| r.drag_stopped())
            .and_then(|_| ui.input(|input| input.pointer.scroll_release));
        if dragging || release.is_some() {
            // Include the final finger displacement exactly once. Only the *next*
            // frame belongs to inertia; dt so far still belonged to the drag.
            let (delta, velocity) =
                release.unwrap_or_else(|| (ui.input(|input| input.pointer.delta()), Vec2::ZERO));
            for d in 0..2 {
                if direction_enabled[d] {
                    let physics = axis_physics[d];
                    if !frame_replay && (dragging || delta[d] != 0.0 || velocity[d] != 0.0) {
                        state.move_axis(d, physics, |p, offset, vel, _| {
                            *offset = p.drag(*offset, -delta[d]);
                            // A stretched edge is already storing the finger's
                            // energy. Do not give it an additional outward kick.
                            *vel = if p.is_overscrolled(*offset) {
                                0.0
                            } else {
                                -velocity[d]
                            };
                        });
                        state.scroll_stuck_to_end[d] = false;
                        state.wheel_away[d] = false;
                        state.offset_target[d] = None;
                    }
                    rubber_banding[d] = physics.is_rubber_banding(state.offset[d]);
                    if release.is_some() && (rubber_banding[d] || state.vel[d] != 0.0) {
                        ctx.request_repaint();
                    }
                }
            }
        } else {
            // While the fingers are still on the trackpad,
            // hold the overscroll instead of springing back, like macOS does.
            // Advance the existing spring before the wheel can kick off a new bounce.
            let fingers_on_trackpad =
                ui.input(|i| i.scroll_source()) == Some(MouseWheelSource::Trackpad);
            let hold_overscroll = fingers_on_trackpad && ui.rect_contains_pointer(inner_rect);

            for d in 0..2 {
                let physics = &axis_physics[d];
                if !frame_replay && (state.vel[d] != 0.0 || physics.is_rubber_banding(state.offset[d])
                    || state.offset_remainder[d] != 0.0 && state.offset[d] == physics.bounds.max) {
                    let moving = state.move_axis(d, *physics, |p, offset, vel, _| {
                        p.step(offset, vel, dt, hold_overscroll)
                    });
                    if moving {
                        ctx.request_repaint();
                    }
                }
                rubber_banding[d] = physics.is_rubber_banding(state.offset[d]);
            }
        }

        let mut applied_wheel = AppliedWheel {
            offset_before: state.offset,
            ..Default::default()
        };
        let mut deferred_wheel = None;
        if scroll_source.mouse_wheel
            && ui.is_enabled()
            && !frame_replay
            && ui.input(|input| input.has_wheel_motion())
        {
            let policy = WheelPolicy {
                direction: direction_enabled,
                multiplier: wheel_scroll_multiplier,
                chain: ui.stack().contained_in(UiKind::ScrollArea),
            };
            let mut hit = Rect::from_min_size(available_outer.min, outer_size);
            if let Some(previous) = state.interact_rect {
                for d in 0..2 {
                    if auto_shrink[d] {
                        hit.max[d] = hit.max[d].min(hit.min[d] + previous.size()[d]);
                    }
                }
            }
            if state.interact_rect.is_none()
                || state
                    .nested_wheel_rect
                    .is_some_and(|rect| ui.rect_contains_pointer(rect))
            {
                // Unknown geometry or a nested candidate: let the actual child consume first.
                deferred_wheel = Some(policy);
            } else if ui.rect_contains_pointer(hit) {
                let max = state.max_offset;
                applied_wheel = policy.apply(ui, &mut state, inner_size, max);
                for d in 0..2 {
                    if applied_wheel.activity[d] {
                        rubber_banding[d] = axis_physics[d].is_rubber_banding(state.offset[d]);
                    }
                }
            }
        }

        // Scroll with an animation if we have a target offset (that hasn't been cleared by the code
        // above).
        if !frame_replay {
            for d in 0..2 {
                if let Some(scroll_target) = state.offset_target[d] {
                    state.vel[d] = 0.0;
                    state.offset_remainder[d] = 0.0;

                    if (state.offset[d] - scroll_target.target_offset).abs() < 1.0 {
                        // Arrived
                        state.offset[d] = scroll_target.target_offset;
                        state.offset_target[d] = None;
                    } else {
                        // Move towards target
                        let t = emath::interpolation_factor(
                            scroll_target.animation_time_span,
                            ui.input(|i| i.time),
                            dt,
                            emath::easing::ui_standard,
                        );
                        if t < 1.0 {
                            state.offset[d] =
                                emath::lerp(state.offset[d]..=scroll_target.target_offset, t);
                            ctx.request_repaint();
                        } else {
                            // Arrived
                            state.offset[d] = scroll_target.target_offset;
                            state.offset_target[d] = None;
                        }
                    }
                }
            }
        }
        state.frame_advanced = Some(frame_nr);

        // Keep input, inertia and springs continuous. Move the whole viewport in device
        // pixels so text and geometry cannot cross different rounding thresholds as we scroll.
        let layout_offset = state.offset.round_to_pixels(ui.pixels_per_point());
        let content_max_rect =
            Rect::from_min_size(inner_rect.min - layout_offset, content_max_size);

        let mut content_ui = ui.new_child(
            UiBuilder::new()
                .ui_stack_info(UiStackInfo::new(UiKind::ScrollArea))
                .max_rect(content_max_rect),
        );

        {
            // Clip the content, but only when we really need to:
            let mut content_clip_rect = ui.clip_rect();
            for d in 0..2 {
                if direction_enabled[d] {
                    content_clip_rect.min[d] = inner_rect.min[d];
                    content_clip_rect.max[d] = inner_rect.max[d];
                } else {
                    // Nice handling of forced resizing beyond the possible:
                    content_clip_rect.max[d] = ui.clip_rect().max[d] - current_bar_use[d];
                }
            }
            // Make sure we didn't accidentally expand the clip rect
            content_clip_rect = content_clip_rect.intersect(ui.clip_rect());
            content_ui.set_clip_rect(content_clip_rect);
        }

        let viewport = Rect::from_min_size(Pos2::ZERO + layout_offset, inner_size);

        let saved_scroll_target = content_ui
            .ctx()
            .pass_state_mut(|state| core::mem::take(&mut state.scroll_target));

        Prepared {
            id,
            state,
            auto_shrink,
            direction_enabled,
            show_bars_factor,
            bar_reserved,
            current_bar_use,
            scroll_bar_visibility,
            scroll_activity: raw_scroll_activity,
            auto_hide_extra: Vec2b::new(holding.x || hover_h, holding.y || hover_v),
            scroll_bar_rect,
            inner_rect,
            content_ui,
            layout_offset,
            applied_wheel,
            deferred_wheel,
            viewport,
            scroll_source,
            stick_to_end,
            explicit_offset,
            saved_scroll_target,
            background_drag_response,
            animated,
            rubber_banding,
        }
    }

    /// Show the [`ScrollArea`], and add the contents to the viewport.
    ///
    /// If the inner area can be very long, consider using [`Self::show_rows`] instead.
    pub fn show<R>(
        self,
        ui: &mut Ui,
        add_contents: impl FnOnce(&mut Ui) -> R,
    ) -> ScrollAreaOutput<R> {
        self.show_viewport_dyn(ui, Box::new(|ui, _viewport| add_contents(ui)))
    }

    /// Efficiently show only the visible part of a large number of rows.
    ///
    /// ```
    /// # egui::__run_test_ui(|ui| {
    /// let text_style = egui::TextStyle::Body;
    /// let row_height = ui.text_style_height(&text_style);
    /// // let row_height = ui.spacing().interact_size.y; // if you are adding buttons instead of labels.
    /// let total_rows = 10_000;
    /// egui::ScrollArea::vertical().show_rows(ui, row_height, total_rows, |ui, row_range| {
    ///     for row in row_range {
    ///         let text = format!("Row {}/{}", row + 1, total_rows);
    ///         ui.label(text);
    ///     }
    /// });
    /// # });
    /// ```
    pub fn show_rows<R>(
        self,
        ui: &mut Ui,
        row_height_sans_spacing: f32,
        total_rows: usize,
        add_contents: impl FnOnce(&mut Ui, core::ops::Range<usize>) -> R,
    ) -> ScrollAreaOutput<R> {
        let spacing = ui.spacing().item_spacing;
        let row_height_with_spacing = row_height_sans_spacing + spacing.y;
        self.show_viewport(ui, |ui, viewport| {
            ui.set_height((row_height_with_spacing * total_rows as f32 - spacing.y).at_least(0.0));

            let mut min_row = (viewport.min.y / row_height_with_spacing).floor() as usize;
            let mut max_row = (viewport.max.y / row_height_with_spacing).ceil() as usize + 1;
            if max_row > total_rows {
                let diff = max_row.saturating_sub(min_row);
                max_row = total_rows;
                min_row = total_rows.saturating_sub(diff);
            }

            let y_min = ui.max_rect().top() + min_row as f32 * row_height_with_spacing;
            let y_max = ui.max_rect().top() + max_row as f32 * row_height_with_spacing;

            let rect = Rect::from_x_y_ranges(ui.max_rect().x_range(), y_min..=y_max);

            ui.scope_builder(UiBuilder::new().max_rect(rect), |viewport_ui| {
                viewport_ui.skip_ahead_auto_ids(min_row); // Make sure we get consistent IDs.
                add_contents(viewport_ui, min_row..max_row)
            })
            .inner
        })
    }

    /// This can be used to only paint the visible part of the contents.
    ///
    /// `add_contents` is given the viewport rectangle, which is the relative view of the content.
    /// So if the passed rect has min = zero, then show the top left content (the user has not scrolled).
    pub fn show_viewport<R>(
        self,
        ui: &mut Ui,
        add_contents: impl FnOnce(&mut Ui, Rect) -> R,
    ) -> ScrollAreaOutput<R> {
        self.show_viewport_dyn(ui, Box::new(add_contents))
    }

    fn show_viewport_dyn<'c, R>(
        self,
        ui: &mut Ui,
        add_contents: Box<dyn FnOnce(&mut Ui, Rect) -> R + 'c>,
    ) -> ScrollAreaOutput<R> {
        let margin = self
            .content_margin
            .unwrap_or_else(|| ui.spacing().scroll.content_margin);

        let mut prepared = self.begin(ui);
        let id = prepared.id;
        let inner_rect = prepared.inner_rect;
        let inner = crate::Frame::NONE
            .inner_margin(margin)
            .show(&mut prepared.content_ui, |ui| {
                add_contents(ui, prepared.viewport)
            })
            .inner;

        let layout_offset = prepared.layout_offset;
        let (content_size, state) = prepared.end(ui);
        ScrollAreaOutput {
            inner,
            id,
            state,
            content_size,
            inner_rect,
            layout_offset,
        }
    }
}

impl Prepared {
    /// Returns content size and state
    fn end(self, ui: &mut Ui) -> (Vec2, State) {
        let Self {
            id,
            mut state,
            inner_rect,
            auto_shrink,
            direction_enabled,
            show_bars_factor,
            bar_reserved,
            current_bar_use,
            scroll_bar_visibility,
            scroll_activity,
            auto_hide_extra,
            scroll_bar_rect,
            content_ui,
            layout_offset,
            mut applied_wheel,
            deferred_wheel,
            viewport: _,
            scroll_source,
            stick_to_end,
            explicit_offset,
            saved_scroll_target,
            background_drag_response,
            animated,
            mut rubber_banding,
        } = self;

        let content_size = content_ui.min_size();

        // The valid range the reader last saw, and where they were, before this frame's content
        // measurement is known. A shorter reflow must not make the user's gesture look like it
        // reached the end: the clamp would do that on its own.
        let previous_max_offset = state.max_offset;

        // An explicit offset (for instance a reading pin) is authoritative for this frame: the
        // stick correction must not consume it and snap the viewport back to the end.
        let mut had_explicit_scroll_adjustment = explicit_offset;
        // Which axes did the user move this frame, and which did the application move without a
        // user gesture? Only these decide the follow state; content-size changes do not.
        let drag_motion = background_drag_response.as_ref().and_then(|response| {
            if response.dragged() {
                Some(ui.input(|input| input.pointer.delta()))
            } else if response.drag_stopped() {
                ui.input(|i| i.pointer.scroll_release.map(|(delta, _)| delta))
                    .filter(|d| *d != Vec2::ZERO)
            } else {
                None
            }
        });
        let dragging_background = drag_motion.is_some();
        let mut user_activity = Vec2b::new(dragging_background, dragging_background);
        // Which way a user gesture moved the offset: toward the end (increasing) or away from it?
        // A gesture that points away must not re-arm follow just because a shorter reflow clamped
        // the offset onto the new end in the same frame.
        let mut user_toward_end;
        // Did the gesture itself ask for the end of the content as it stood before this frame's
        // reflow? Only then may a downward gesture re-arm follow when the content also shrank.
        let mut user_reached_end;
        let mut programmatic_away = Vec2b::FALSE;

        for d in 0..2 {
            // We always take both scroll targets regardless of which scroll axes are enabled. This
            // is to avoid them leaking to other scroll areas.
            let scroll_target = content_ui
                .ctx()
                .pass_state_mut(|state| state.scroll_target[d].take());

            if direction_enabled[d] {
                let (scroll_delta, scroll_animation) = content_ui.ctx().pass_state_mut(|state| {
                    (
                        core::mem::take(&mut state.scroll_delta.0[d]),
                        state.scroll_delta.1,
                    )
                });

                // PassState::scroll_delta is inverted from the way we apply the delta, so we need to negate it.
                let mut delta = -scroll_delta;
                let mut animation = scroll_animation;

                if let Some(target) = scroll_target {
                    let pass_state::ScrollTarget {
                        range,
                        align,
                        animation: animation_update,
                    } = target;
                    let min = content_ui.min_rect().min[d];
                    let clip_rect = content_ui.clip_rect();
                    let visible_range = min..=min + clip_rect.size()[d];
                    let (start, end) = (range.min, range.max);
                    let clip_start = clip_rect.min[d];
                    let clip_end = clip_rect.max[d];
                    let mut spacing = content_ui.spacing().item_spacing[d];

                    let delta_update = if let Some(align) = align {
                        let center_factor = align.to_factor();

                        let offset =
                            lerp(range, center_factor) - lerp(visible_range, center_factor);

                        // Depending on the alignment we need to add or subtract the spacing
                        spacing *= remap(center_factor, 0.0..=1.0, -1.0..=1.0);

                        offset + spacing - state.offset[d]
                    } else if start < clip_start && end < clip_end {
                        -(clip_start - start + spacing).min(clip_end - end - spacing)
                    } else if end > clip_end && start > clip_start {
                        (end - clip_end + spacing).min(start - clip_start - spacing)
                    } else {
                        // Ui is already in view, no need to adjust scroll.
                        0.0
                    };

                    animation = animation_update;
                    delta += delta_update;
                }

                // The target was emitted during layout, possibly again by a
                // discard pass. It cannot recapture an axis the reader just took.
                if delta != 0.0 && !(dragging_background || applied_wheel.activity[d] || state.user_scrolled[d]) {
                    had_explicit_scroll_adjustment[d] = true;
                    let target_offset = state.offset[d] + delta;
                    if target_offset < content_size[d] - inner_rect.size()[d] - 0.5 {
                        // A find/timeline/offset jump may be animated; decide from its destination
                        // now, because the offset itself only moves in a later frame.
                        programmatic_away[d] = true;
                    }

                    if !animated || animation.duration.max <= 0.0 {
                        // `ScrollAnimation::none()` means now, not on next frame's target step.
                        state.position_axis(d, target_offset);
                        rubber_banding[d] = false;
                    } else if state.offset_target[d].is_none_or(|old| (old.target_offset - target_offset).abs() > 0.01) {
                        // Retarget from what is on screen now. Identical targets
                        // must not restart the clock on each layout pass.
                        let now = ui.input(|i| i.time);
                        let animation_duration = (delta.abs() / animation.points_per_second)
                            .clamp(animation.duration.min, animation.duration.max);
                        state.offset_target[d] = Some(ScrollingToTarget {
                            animation_time_span: (now, now + animation_duration as f64),
                            target_offset,
                        });
                    }
                    ui.request_repaint();
                }

                had_explicit_scroll_adjustment[d] |= state.offset_target[d].is_some();
            }
        }

        // Restore scroll target meant for ScrollAreas up the stack (if any)
        ui.ctx().pass_state_mut(|state| {
            for d in 0..2 {
                if saved_scroll_target[d].is_some() {
                    state.scroll_target[d] = saved_scroll_target[d].clone();
                }
            }
        });

        let inner_rect = {
            // At this point this is the available size for the inner rect.
            let mut inner_size = inner_rect.size();

            for d in 0..2 {
                inner_size[d] = match (direction_enabled[d], auto_shrink[d]) {
                    (true, true) => inner_size[d].min(content_size[d]), // shrink scroll area if content is small
                    (true, false) => inner_size[d], // let scroll area be larger than content; fill with blank space
                    (false, true) => content_size[d], // Follow the content (expand/contract to fit it).
                    (false, false) => inner_size[d].max(content_size[d]), // Expand to fit content
                };
            }

            Rect::from_min_size(inner_rect.min, inner_size)
        };

        let outer_rect = Rect::from_min_size(inner_rect.min, inner_rect.size() + current_bar_use);

        let limit_rect = if ui.spacing().scroll.floating {
            outer_rect
        } else {
            inner_rect
        };

        let content_is_too_large = Vec2b::new(
            direction_enabled[0] && (limit_rect.width().ceil() < content_size.x),
            direction_enabled[1] && (limit_rect.height().ceil() < content_size.y),
        );

        let max_offset = content_size - inner_rect.size();

        let is_hovering_outer_rect = ui.rect_contains_pointer(outer_rect)
            && ui.ctx().dragged_id().is_none()
            || dragging_background;

        // Keep a bottom spring in edge-relative coordinates if a streaming row grows
        // or the viewport changes size. Otherwise the next step sees an in-bounds offset
        // and mistakes the spring's return velocity for a free coast.
        for d in 0..2 {
            let old_end = previous_max_offset[d].max(0.0);
            let new_end = max_offset[d].max(0.0);
            if rubber_banding[d]
                && state.offset[d] > old_end
                && !had_explicit_scroll_adjustment[d]
                && new_end != old_end
            {
                if new_end > 0.0 {
                    state.offset[d] = new_end + (state.offset[d] - old_end);
                } else {
                    state.position_axis(d, 0.0);
                    rubber_banding[d] = false;
                }
                ui.request_repaint();
            }
        }

        // A previously visible child may have closed, moved or reached its edge. Never
        // deliver to a stale id; only offer leftover axes to this live parent.
        if let Some(policy) = deferred_wheel
            && ui.rect_contains_pointer(outer_rect)
            && ui.input(|input| input.has_wheel_motion())
        {
            applied_wheel = policy.apply(ui, &mut state, inner_rect.size(), max_offset);
            for d in 0..2 {
                if applied_wheel.activity[d] {
                    rubber_banding[d] = !scroll_bounds(max_offset[d]).contains(state.offset[d]);
                }
            }
            if state.offset != applied_wheel.offset_before {
                ui.ctx()
                    .request_discard("ScrollArea: lay out chained wheel at its destination");
                ui.request_repaint();
            }
        }
        let offset_before_gesture = applied_wheel.offset_before;
        user_toward_end = applied_wheel.toward_end;
        user_reached_end = applied_wheel.reached_end;
        for d in 0..2 {
            user_activity[d] |= applied_wheel.activity[d];
        }

        let show_scroll_this_frame = match scroll_bar_visibility {
            ScrollBarVisibility::AlwaysHidden => Vec2b::FALSE,
            ScrollBarVisibility::VisibleWhenNeeded => content_is_too_large,
            ScrollBarVisibility::WhenScrolling => Vec2b::new(
                content_is_too_large.x && (scroll_activity || auto_hide_extra.x),
                content_is_too_large.y && (scroll_activity || auto_hide_extra.y),
            ),
            ScrollBarVisibility::AlwaysVisible => direction_enabled,
        };

        let scroll_style = ui.spacing().scroll;

        // Reserve the scroll area before painting fades, because fade painting uses ui.min_rect().
        ui.advance_cursor_after_rect(outer_rect);

        paint_fade_areas_impl(ui, inner_rect, content_size, state.offset);

        // Paint the bars:
        let scroll_bar_rect = scroll_bar_rect.unwrap_or(inner_rect);
        let force_scroll_bar_visible = match scroll_bar_visibility {
            ScrollBarVisibility::AlwaysVisible => true,
            ScrollBarVisibility::WhenScrolling => scroll_activity,
            ScrollBarVisibility::VisibleWhenNeeded | ScrollBarVisibility::AlwaysHidden => false,
        };
        // An auto-hide bar is still fading for a few frames after its activity ends. Keep it at
        // the full activity width and fade its opacity; only then let it return to the floating
        // hover geometry. Shrinking the width (especially to the 2 px dormant width) while the
        // fade was still visible read as a snap exactly at scroll stop.
        let hold_auto_hide = matches!(scroll_bar_visibility, ScrollBarVisibility::WhenScrolling);
        // A width change means every row may have been re-wrapped and the content height moved.
        // A stick correction computed below would otherwise only be painted on the next frame,
        // making the bottom lag behind a window resize or drawer toggle.
        let viewport_width_changed = state.last_viewport_size.x > 0.0
            && (state.last_viewport_size.x - inner_rect.width()).abs() > 0.01;
        // A shrinking list can be laid out beyond its new end. Clamping the saved
        // offset alone would leave an empty strip (or the entire viewport blank)
        // until the next input event. Do not interfere with deliberate overscroll.
        let past_end = (0..2).any(|d| {
            !rubber_banding[d]
                && max_offset[d] < previous_max_offset[d]
                && layout_offset[d] > max_offset[d].max(0.0).round_to_pixels(ui.pixels_per_point())
        });
        let frame = ui.ctx().cumulative_frame_nr();
        let replay = state.last_reflow_frame.is_none_or(|last| frame.saturating_sub(last) > 1);
        if viewport_width_changed || past_end {
            state.last_reflow_frame = Some(frame);
        }
        if past_end {
            if replay {
                ui.ctx().request_discard("ScrollArea: clamp after shrink");
            }
            ui.request_repaint();
        }
        for d in 0..2 {
            // maybe force increase in offset to keep scroll stuck to end position,
            // unless this axis had an explicit scroll adjustment.
            let target = content_size[d] - inner_rect.size()[d];
            // Rubber-banding past either edge is deliberate. Correcting the offset here while the
            // reader is outside the valid range is not just a swallowed bounce: a pull below the
            // start has a correction target at the *far* end of the content, so following would
            // teleport the viewport across the whole transcript for one frame and leave it there
            // (the visible "the other end flashes in" while bouncing at an edge). Let the spring
            // bring the offset back instead.
            let outside_bounds = state.offset[d] < -0.01 || state.offset[d] > target + 0.01;
            if stick_to_end[d]
                && state.scroll_stuck_to_end[d]
                && !had_explicit_scroll_adjustment[d]
                && !outside_bounds
                && !rubber_banding[d]
            {
                if (state.offset[d] - target).abs() > 0.01 {
                    state.position_axis(d, target);
                    // The content was laid out at the pre-growth offset. Without another frame the
                    // corrected offset would wait for an unrelated event, leaving the viewport
                    // visibly short of the end.
                    if viewport_width_changed && replay {
                        // Do not show the half-reflowed frame at all; re-run it at the new offset.
                        ui.ctx()
                            .request_discard("ScrollArea: stick after width reflow");
                    }
                    // Still request a normal repaint: if the host disabled multi-pass (or the
                    // discard limit was reached), the next frame must show the corrected offset.
                    ui.ctx().request_repaint();
                }
            }

            let show_factor = show_bars_factor[d];
            if show_factor == 0.0 || (!scroll_style.floating && !bar_reserved[d]) {
                state.scroll_bar_interaction[d] = false;
                continue;
            }

            let interact_id = id.with(d);

            // Margin on either side of the scroll bar. A solid bar's column is reserved by
            // presence, so its geometry must not slide while only the opacity is fading.
            let (inner_margin, outer_margin) = if scroll_style.floating {
                (
                    show_factor * scroll_style.bar_inner_margin,
                    show_factor * scroll_style.bar_outer_margin,
                )
            } else {
                (scroll_style.bar_inner_margin, scroll_style.bar_outer_margin)
            };

            // bottom of a horizontal scroll (d==0).
            // right of a vertical scroll (d==1).
            let mut max_cross = outer_rect.max[1 - d] - outer_margin;

            if ui.clip_rect().max[1 - d] - outer_margin < max_cross {
                // Move the scrollbar so it is visible. This is needed in some cases.
                // For instance:
                // * When we have a vertical-only scroll area in a top level panel,
                //   and that panel is not wide enough for the contents.
                // * When one ScrollArea is nested inside another, and the outer
                //   is scrolled so that the scroll-bars of the inner ScrollArea (us)
                //   is outside the clip rectangle.
                max_cross = ui.clip_rect().max[1 - d] - outer_margin;
            }

            let full_width = scroll_style.bar_width;

            // The bounding rect of a fully visible bar.
            // When we hover this area, we should show the full bar.
            // The interaction rect must match where the scroll bar is drawn (outer_scroll_bar_rect),
            // i.e. use `scroll_bar_rect` along the scrolling axis. Otherwise a press in a region
            // where no scrollbar is drawn is sensed as a scrollbar press, creating a dead zone
            // and snapping the offset to the minimum (see issue #8495).
            let max_bar_rect = if d == 0 {
                Rect::from_x_y_ranges(
                    scroll_bar_rect.x_range(),
                    Rangef::new(max_cross - full_width, max_cross),
                )
            } else {
                Rect::from_x_y_ranges(
                    Rangef::new(max_cross - full_width, max_cross),
                    scroll_bar_rect.y_range(),
                )
            };

            let sense = if scroll_source.scroll_bar && ui.is_enabled() {
                Sense::CLICK | Sense::DRAG
            } else {
                Sense::hover()
            };

            // We always sense interaction with the full width, even if we antimate it growing/shrinking.
            // This is to present a more consistent target for our hit test code,
            // and to avoid producing jitter in "thin widget" heuristics there.
            // Also: it make sense to detect any hover where the scroll bar _will_ be.
            let response = ui.interact(max_bar_rect, interact_id, sense);

            response.widget_info(|| WidgetInfo::new(Role::ScrollBar));

            // top/bottom of a horizontal scroll (d==0).
            // left/rigth of a vertical scroll (d==1).
            let cross = if scroll_style.floating {
                let is_hovering_bar_area = response.hovered() || state.scroll_bar_interaction[d];

                let is_hovering_bar_area_t = ui
                    .ctx()
                    .animate_bool_responsive(id.with((d, "bar_hover")), is_hovering_bar_area);

                let width = if hold_auto_hide && show_factor > 0.0 {
                    full_width
                } else {
                    show_factor
                        * if force_scroll_bar_visible {
                            full_width
                        } else {
                            lerp(
                                scroll_style.floating_width..=full_width,
                                is_hovering_bar_area_t,
                            )
                        }
                };

                let min_cross = max_cross - width;
                Rangef::new(min_cross, max_cross)
            } else {
                let min_cross = inner_rect.max[1 - d] + inner_margin;
                Rangef::new(min_cross, max_cross)
            };

            let outer_scroll_bar_rect = if d == 0 {
                Rect::from_x_y_ranges(scroll_bar_rect.x_range(), cross)
            } else {
                Rect::from_x_y_ranges(cross, scroll_bar_rect.y_range())
            };

            let from_content = |content| {
                remap_clamp(
                    content,
                    0.0..=content_size[d],
                    scroll_bar_rect.min[d]..=scroll_bar_rect.max[d],
                )
            };

            let calculate_handle_rect = |d, offset: &Vec2| {
                let handle_size = if d == 0 {
                    from_content(offset.x + inner_rect.width()) - from_content(offset.x)
                } else {
                    from_content(offset.y + inner_rect.height()) - from_content(offset.y)
                }
                .max(scroll_style.handle_min_length);

                let handle_start_point = remap_clamp(
                    offset[d],
                    0.0..=max_offset[d],
                    scroll_bar_rect.min[d]..=(scroll_bar_rect.max[d] - handle_size),
                );

                if d == 0 {
                    Rect::from_min_max(
                        pos2(handle_start_point, cross.min),
                        pos2(handle_start_point + handle_size, cross.max),
                    )
                } else {
                    Rect::from_min_max(
                        pos2(cross.min, handle_start_point),
                        pos2(cross.max, handle_start_point + handle_size),
                    )
                }
            };

            let handle_rect = calculate_handle_rect(d, &state.offset);

            state.scroll_bar_interaction[d] = response.hovered() || response.dragged();

            if let Some(pointer_pos) = response.interact_pointer_pos() {
                let scroll_start_offset_from_top_left = state.scroll_start_offset_from_top_left[d]
                    .get_or_insert_with(|| {
                        if handle_rect.contains(pointer_pos) {
                            pointer_pos[d] - handle_rect.min[d]
                        } else {
                            let handle_top_pos_at_bottom =
                                scroll_bar_rect.max[d] - handle_rect.size()[d];
                            // Calculate the new handle top position, centering the handle on the mouse.
                            let new_handle_top_pos = (pointer_pos[d] - handle_rect.size()[d] * 0.5)
                                .clamp(scroll_bar_rect.min[d], handle_top_pos_at_bottom);
                            pointer_pos[d] - new_handle_top_pos
                        }
                    });

                let new_handle_top = pointer_pos[d] - *scroll_start_offset_from_top_left;
                let handle_travel =
                    scroll_bar_rect.min[d]..=(scroll_bar_rect.max[d] - handle_rect.size()[d]);
                let old_offset = state.offset[d];
                let offset = if handle_travel.start() == handle_travel.end() {
                    0.0
                } else {
                    remap(new_handle_top, handle_travel, 0.0..=max_offset[d])
                };

                state.position_axis(d, offset);
                rubber_banding[d] = false;
                if state.offset[d] != old_offset {
                    user_activity[d] = true;
                    state.wheel_away[d] = false;
                    if state.offset[d] > old_offset {
                        user_toward_end[d] = true;
                        user_reached_end[d] = state.offset[d] >= previous_max_offset[d] - 0.01
                            || old_offset >= previous_max_offset[d] - 0.01;
                    }
                }
            } else {
                state.scroll_start_offset_from_top_left[d] = None;
            }

            if !rubber_banding[d] {
                state.clamp_axis(d, max_offset[d]);
            }

            if ui.is_rect_visible(outer_scroll_bar_rect) {
                // Avoid frame-delay by calculating a new handle rect:
                let handle_rect = calculate_handle_rect(d, &state.offset);

                let visuals = if scroll_source.scroll_bar && ui.is_enabled() {
                    // Pick visuals based on interaction with the handle.
                    // Remember that the response is for the whole scroll bar!
                    let is_hovering_handle = response.hovered()
                        && ui.input(|i| {
                            i.pointer
                                .latest_pos()
                                .is_some_and(|p| handle_rect.contains(p))
                        });
                    let visuals = ui.visuals();
                    if response.is_pointer_button_down_on() {
                        &visuals.widgets.active
                    } else if is_hovering_handle {
                        &visuals.widgets.hovered
                    } else {
                        &visuals.widgets.inactive
                    }
                } else {
                    &ui.visuals().widgets.inactive
                };

                let handle_opacity = if scroll_style.floating {
                    if let Some(opacity) = floating_presence_opacity(
                        scroll_style.active_handle_opacity,
                        show_factor,
                        hold_auto_hide,
                        force_scroll_bar_visible,
                    ) {
                        // Auto-hide floats in and out through the same presence factor. Jumping
                        // straight to the active opacity on the first scrolling frame was a
                        // visible pop; the bar now fades in while it widens.
                        opacity
                    } else if response.hovered() || response.dragged() {
                        scroll_style.interact_handle_opacity
                    } else {
                        let is_hovering_outer_rect_t = ui.ctx().animate_bool_responsive(
                            id.with((d, "is_hovering_outer_rect")),
                            is_hovering_outer_rect,
                        );
                        lerp(
                            scroll_style.dormant_handle_opacity
                                ..=scroll_style.active_handle_opacity,
                            is_hovering_outer_rect_t,
                        )
                    }
                } else {
                    // Solid bars keep their reserved column; only their opacity follows presence.
                    show_factor
                };

                let background_opacity = if scroll_style.floating {
                    if let Some(opacity) = floating_presence_opacity(
                        scroll_style.active_background_opacity,
                        show_factor,
                        hold_auto_hide,
                        force_scroll_bar_visible,
                    ) {
                        opacity
                    } else if response.hovered() || response.dragged() {
                        scroll_style.interact_background_opacity
                    } else if is_hovering_outer_rect {
                        scroll_style.active_background_opacity
                    } else {
                        scroll_style.dormant_background_opacity
                    }
                } else {
                    show_factor
                };

                let handle_color = if scroll_style.foreground_color {
                    visuals.fg_stroke.color
                } else {
                    visuals.bg_fill
                };

                // Background:
                ui.painter().add(epaint::Shape::rect_filled(
                    outer_scroll_bar_rect,
                    visuals.corner_radius,
                    ui.visuals()
                        .extreme_bg_color
                        .gamma_multiply(background_opacity),
                ));

                // Handle:
                ui.painter().add(epaint::Shape::rect_filled(
                    handle_rect,
                    visuals.corner_radius,
                    handle_color.gamma_multiply(handle_opacity),
                ));
            }
        }

        if show_scroll_this_frame != state.show_scroll {
            ui.request_repaint();
        }

        let available_offset = content_size - inner_rect.size();
        for d in 0..2 {
            if !rubber_banding[d] {
                state.clamp_axis(d, available_offset[d]);
            }
        }
        state.max_offset = available_offset;

        // Follow-the-end is a user-intent state, not a geometric fact. Content growing, shrinking
        // or being clamped to a shorter end must not change it: otherwise a reader who scrolled
        // away is silently pulled back to the bottom after the next reflow, and a clamp after a
        // width change re-arms following. Only a user gesture this frame re-arms (when it ends at
        // the end) or disarms (when it moves away). A programmatic move away disarms; a
        // programmatic move that lands at the end leaves the state alone, so find/timeline jumps
        // cannot be mistaken for the user asking to follow. The application arms follow explicitly
        // with [`ScrollArea::rearm_stick_to_end`].
        let drag_direction = drag_motion.unwrap_or_default();
        for d in 0..2 {
            let at_end = state.offset[d] >= available_offset[d] - 0.01;
            // A gesture toward the end only arms follow when the gesture itself reaches the end.
            // When the content shrank this frame, the final clamp to the shorter end would
            // otherwise make every downward scroll look like the reader had reached the latest
            // row, and the next streaming growth would pull them away from what they were
            // reading. Measure against the end that existed before this frame's reflow; if the
            // reader was already there, or the gesture asked for it, following is still armed.
            let content_shrank = available_offset[d] < previous_max_offset[d] - 0.01;
            let reached_end = if content_shrank {
                user_reached_end[d] || offset_before_gesture[d] >= previous_max_offset[d] - 0.01
            } else {
                at_end
            };
            // The fade-out tail of a gesture the user already reversed must not pull follow back
            // on. A new wheel toward the end, a drag, or an explicit re-arm clears `wheel_away`.
            let toward_end = !state.wheel_away[d]
                && (user_toward_end[d]
                    || state.vel[d] > 0.0
                    || (dragging_background && drag_direction[d] < 0.0));
            // The return spring is not a gesture away from the bottom. It must neither
            // cancel follow nor arm it as it travels inward from the opposite edge.
            if user_activity[d] || (state.vel[d] != 0.0 && !rubber_banding[d]) {
                if toward_end {
                    if reached_end {
                        state.scroll_stuck_to_end[d] = true;
                    }
                } else {
                    // Away from the end, including a gesture that only looks "at the end" because
                    // a shorter reflow clamped it there this frame. Short content must not keep
                    // follow armed against the reader's explicit upward gesture either.
                    state.scroll_stuck_to_end[d] = false;
                }
            } else if programmatic_away[d] || (explicit_offset[d] && !at_end) {
                state.scroll_stuck_to_end[d] = false;
            }
            state.user_scrolled[d] |= user_activity[d];
        }

        state.show_scroll = show_scroll_this_frame;
        state.content_is_too_large = content_is_too_large;
        state.interact_rect = Some(inner_rect);
        state.last_viewport_size = inner_rect.size();

        let parent = ui
            .stack()
            .iter()
            .find(|node| node.kind() == Some(UiKind::ScrollArea));
        let clipped = ui.clip_rect().intersect(outer_rect);
        state.nested_wheel_rect = ui.ctx().data_mut(|data| {
            let nested = data
                .remove_temp::<NestedWheelBounds>(content_ui.unique_id())
                .and_then(|b| b.0);
            if let Some(parent) = parent
                && (nested.is_some() || (scroll_source.mouse_wheel && ui.is_enabled()))
                && clipped.is_positive()
            {
                let bounds = data.get_temp_mut_or_default::<NestedWheelBounds>(parent.unique_id);
                bounds.0 = Some(bounds.0.map_or(clipped, |rect| rect.union(clipped)));
            }
            nested
        });
        state.store(ui.ctx(), id);

        (content_size, state)
    }
}

/// Paint fade-out gradients at the top and/or bottom of a scroll area to
/// indicate that more content is available beyond the visible region.
fn paint_fade_areas_impl(ui: &Ui, inner_rect: Rect, content_size: Vec2, offset: Vec2) {
    let crate::style::ScrollFadeStyle {
        strength,
        size: fade_size,
    } = ui.spacing().scroll.fade;

    if strength <= 0.0 {
        return;
    }

    let bg = ui.stack().bg_color();

    let overflow = content_size - inner_rect.size();

    let paint_rect = inner_rect.intersect(ui.min_rect());

    // Top fade: animate opacity based on how far we've scrolled down.
    if 0.0 < offset.y {
        let t = (offset.y / fade_size).clamp(0.0, 1.0) * strength;
        let bg_faded = bg.gamma_multiply(t);
        let rect = Rect::from_min_max(
            paint_rect.left_top(),
            pos2(paint_rect.right(), paint_rect.top() + fade_size),
        );
        ui.painter().add(Shape::gradient_rect(
            rect,
            Direction::TopDown,
            [bg_faded, Color32::TRANSPARENT],
        ));
    }

    // Bottom fade: animate opacity based on distance from the bottom.
    let distance_from_bottom = overflow.y - offset.y;
    if 0.0 < distance_from_bottom {
        let t = (distance_from_bottom / fade_size).clamp(0.0, 1.0) * strength;
        let bg_faded = bg.gamma_multiply(t);
        let rect = Rect::from_min_max(
            pos2(paint_rect.left(), paint_rect.bottom() - fade_size),
            paint_rect.right_bottom(),
        );
        ui.painter().add(Shape::gradient_rect(
            rect,
            Direction::BottomUp,
            [bg_faded, Color32::TRANSPARENT],
        ));
    }

    // Left fade: animate opacity based on how far we've scrolled right.
    if 0.0 < offset.x {
        let t = (offset.x / fade_size).clamp(0.0, 1.0) * strength;
        let bg_faded = bg.gamma_multiply(t);
        let rect = Rect::from_min_max(
            paint_rect.left_top(),
            pos2(paint_rect.left() + fade_size, paint_rect.bottom()),
        );
        ui.painter().add(Shape::gradient_rect(
            rect,
            Direction::LeftToRight,
            [bg_faded, Color32::TRANSPARENT],
        ));
    }

    // Right fade: animate opacity based on distance from the right edge.
    let distance_from_right = overflow.x - offset.x;
    if 0.0 < distance_from_right {
        let t = (distance_from_right / fade_size).clamp(0.0, 1.0) * strength;
        let bg_faded = bg.gamma_multiply(t);
        let rect = Rect::from_min_max(
            pos2(paint_rect.right() - fade_size, paint_rect.top()),
            paint_rect.right_bottom(),
        );
        ui.painter().add(Shape::gradient_rect(
            rect,
            Direction::RightToLeft,
            [bg_faded, Color32::TRANSPARENT],
        ));
    }
}

/// Opacity of a floating scroll bar while its visibility is driven by presence.
///
/// Auto-hide bars use the same animated presence factor for entering and leaving, so the bar
/// fades in while it widens instead of popping to its active opacity on the first scrolling
/// frame. Forced-visible bars (Windows' always-show setting) stay at the active opacity. `None`
/// means the caller should choose the hover/dormant geometry instead.
fn floating_presence_opacity(
    active_opacity: f32,
    show_factor: f32,
    hold_auto_hide: bool,
    force_scroll_bar_visible: bool,
) -> Option<f32> {
    if hold_auto_hide && show_factor > 0.0 {
        Some(active_opacity * show_factor)
    } else if force_scroll_bar_visible {
        Some(active_opacity)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamped_offset() {
        let state = State {
            offset: Vec2::new(-10.0, 150.0),
            max_offset: Vec2::new(-20.0, 100.0),
            ..Default::default()
        };
        assert_eq!(state.clamped_offset(), Vec2::new(0.0, 100.0));
        assert_eq!(state.overscroll(), Vec2::new(-10.0, 50.0));
    }

    #[derive(Debug, Default, Clone, Copy)]
    struct Probe {
        layout_offset: f32,
        offset: f32,
        raw_offset: f32,
        max: f32,
        stuck: bool,
        user_scrolled: bool,
        passes: usize,
    }

    enum Follow {
        Off,
        On,
        Rearm,
    }

    /// Drive one frame of a vertical log with optional wheel input and optional programmatic
    /// scrolling to `target` (content coordinates, instant).
    fn scroll_frame(
        ctx: &Context,
        time: f64,
        events: Vec<crate::Event>,
        content: f32,
        follow: Follow,
        target: Option<f32>,
        discard: bool,
    ) -> Probe {
        let mut probe = Probe::default();
        let mut output = ctx.run_ui(
            crate::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
                events,
                ..Default::default()
            },
            |ui| {
                ui.scope_builder(
                    UiBuilder::new()
                        .max_rect(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 300.0))),
                    |ui| {
                        let mut area = ScrollArea::vertical()
                            .id_salt("log")
                            .auto_shrink([false, false])
                            .stick_to_bottom(!matches!(follow, Follow::Off));
                        if matches!(follow, Follow::Rearm) {
                            area = area.rearm_stick_to_end();
                        }
                        let out = area.show(ui, |ui| {
                            if let Some(target) = target {
                                ui.add_space(target);
                                ui.scroll_to_rect_animation(
                                    Rect::from_min_size(ui.cursor().min, Vec2::new(100.0, 1.0)),
                                    Some(crate::Align::TOP),
                                    crate::style::ScrollAnimation::none(),
                                );
                                ui.add_space((content - target).max(0.0));
                            } else {
                                ui.add_space(content);
                            }
                            if discard {
                                ui.ctx().request_discard("scroll_area test forced replay");
                            }
                        });
                        probe = Probe {
                            layout_offset: out.layout_offset.y,
                            offset: out.state.clamped_offset().y,
                            raw_offset: out.state.unclamped_offset().y,
                            max: (content - out.inner_rect.height()).max(0.0),
                            stuck: out.state.is_stuck_to_end().y,
                            user_scrolled: out.state.user_scrolled(),
                            passes: 0,
                        };
                    },
                );
            },
        );
        output.textures_delta.clear();
        probe.passes = output.platform_output.num_completed_passes;
        probe
    }

    fn wheel(delta_y: f32) -> crate::Event {
        wheel_from(crate::MouseWheelSource::Wheel, delta_y)
    }

    fn wheel_from(source: crate::MouseWheelSource, delta_y: f32) -> crate::Event {
        wheel_phase_from(source, crate::TouchPhase::Move, delta_y)
    }

    fn wheel_phase_from(
        source: crate::MouseWheelSource,
        phase: crate::TouchPhase,
        delta_y: f32,
    ) -> crate::Event {
        crate::Event::MouseWheel {
            time: None,
            unit: crate::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, delta_y),
            phase,
            source,
            modifiers: Default::default(),
        }
    }

    fn pointer() -> crate::Event {
        crate::Event::PointerMoved(Pos2::new(100.0, 100.0))
    }

    #[test]
    fn a_touch_release_applies_the_final_segment_once_and_cancel_never_flings() {
        use crate::{Event, PointerButton, TouchPhase};
        for cancel in [false, true] {
            let ctx = Context::default();
            let frame =
                |t, events| scroll_frame(&ctx, t, events, 1500.0, Follow::Off, None, false);
            let touch = |phase, y| {
                let pos = Pos2::new(100.0, y);
                let mut events = vec![Event::Touch {
                    device_id: crate::TouchDeviceId(1),
                    id: crate::TouchId(1),
                    phase,
                    pos,
                    force: None,
                }];
                if phase != TouchPhase::Cancel {
                    events.push(Event::PointerMoved(pos));
                }
                if matches!(phase, TouchPhase::Start | TouchPhase::End) {
                    events.push(Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: phase == TouchPhase::Start,
                        modifiers: Default::default(),
                    });
                }
                if phase == TouchPhase::Cancel {
                    events.push(Event::PointerCancelled(PointerButton::Primary));
                }
                if matches!(phase, TouchPhase::Cancel | TouchPhase::End) {
                    events.push(Event::PointerGone);
                }
                events
            };
            frame(0.0, vec![]);
            frame(0.01, vec![]);
            frame(0.02, touch(TouchPhase::Start, 200.0));
            frame(0.04, touch(TouchPhase::Move, 180.0));
            let drag = frame(0.06, touch(TouchPhase::Move, 160.0));
            assert!(drag.offset > 0.0);
            let release = frame(
                0.08,
                touch(
                    if cancel {
                        TouchPhase::Cancel
                    } else {
                        TouchPhase::End
                    },
                    140.0,
                ),
            );
            assert!(!ctx.input(|i| i.pointer.any_down() || i.pointer.any_click()));
            let next = frame(0.10, vec![]);
            if cancel {
                assert_eq!(drag.offset, release.offset);
                assert_eq!(drag.offset, next.offset);
            } else {
                assert_eq!(release.offset, drag.offset + 20.0);
                assert!(release.user_scrolled);
                assert!((release.offset + 18.0..release.offset + 20.0).contains(&next.offset));
            }
        }
    }

    #[test]
    fn a_pull_and_reversal_take_the_same_path_across_paint_boundaries() {
        use crate::MouseWheelSource::NativeTrackpad;
        use crate::TouchPhase::{End, Start};
        for sign in [-1.0, 1.0] {
            for back in [15.0, 15.125, 100.0] {
                let run = |split: bool| {
                    let ctx = Context::default();
                    let frame = |t, events| {
                        let follow = if sign < 0.0 { Follow::On } else { Follow::Off };
                        scroll_frame(&ctx, t, events, 550.0, follow, None, false)
                    };
                    frame(0.0, vec![pointer()]);
                    let mut events = vec![wheel_phase_from(NativeTrackpad, Start, 0.0), wheel_from(NativeTrackpad, sign * 100.0)];
                    if split { frame(0.01, core::mem::take(&mut events)); }
                    events.push(wheel_from(NativeTrackpad, -sign * back));
                    events.push(wheel_phase_from(NativeTrackpad, End, 0.0));
                    let result = frame(0.02, events);
                    let idle = frame(0.04, vec![]);
                    assert!((result.raw_offset - idle.raw_offset).abs() < 0.0001, "{result:?} -> {idle:?}");
                    result.raw_offset
                };
                assert_eq!(run(true), run(false), "sign={sign}, back={back}");
            }
        }
    }

    #[test]
    fn fractional_pan_packets_survive_a_multi_million_point_offset() {
        let ctx = Context::default();
        let frame = |t, events| scroll_frame(&ctx, t, events, 4_000_300.0, Follow::On, None, false);
        let bottom = frame(0.0, vec![pointer()]);
        let mut position = bottom.offset;
        for i in 1..=160 {
            let next = frame(i as f64 * 0.008, vec![wheel_from(MouseWheelSource::NativeTrackpad, 0.0625)]);
            assert!(next.offset <= position);
            position = next.offset;
        }
        assert_eq!(bottom.offset - position, 10.0);
    }

    #[test]
    fn unwinding_a_stretch_is_not_a_flick_through_the_document() {
        use crate::MouseWheelSource::{Momentum, Trackpad};
        use crate::TouchPhase::{End, Start};
        for sign in [-1.0, 1.0] {
            for excess in [0.0, 0.125, -0.125] {
                for external in [false, true] {
                    let ctx = Context::default();
                    let frame = |t, events| {
                        let follow = if sign < 0.0 { Follow::On } else { Follow::Off };
                        scroll_frame(&ctx, t, events, 550.0, follow, None, false)
                    };
                    let edge = frame(0.0, vec![pointer()]).offset;
                    let pull = frame(0.016, vec![wheel_phase_from(Trackpad, Start, 0.0), wheel_from(Trackpad, sign * 100.0)]);
                    let stretch = (pull.raw_offset - edge).abs();
                    assert!(stretch > 8.0);
                    let released = frame(0.032, vec![wheel_from(Trackpad, -sign * (stretch + excess)),
                        wheel_phase_from(Trackpad, End, 0.0)]);
                    assert!((released.raw_offset - edge - sign * excess).abs() < 0.01, "{released:?}");
                    let mut furthest = 0.0_f32;
                    for i in 1..=180 {
                        let events = if external && i <= 20 { vec![wheel_from(Momentum, -sign * 16.0)] } else { vec![] };
                        let p = frame(0.032 + f64::from(i) * 0.016, events);
                        furthest = furthest.max((p.offset - edge).abs());
                    }
                    assert!(furthest < 4.0, "edge={edge}, excess={excess}, OS={external}, travelled {furthest}");
                    let reverse = frame(3.0, vec![wheel_phase_from(Trackpad, Start, 0.0), wheel_from(Trackpad, -sign * 40.0)]);
                    assert!((reverse.offset - edge).abs() >= 39.9, "{reverse:?}");
                }
            }
        }
    }

    #[test]
    fn a_discarded_pass_cannot_hand_a_finger_scroll_back_to_find() {
        let ctx = Context::default();
        let frame = |t, events, target, discard| {
            scroll_frame(&ctx, t, events, 3000.0, Follow::On, target, discard)
        };
        let old = frame(0.0, vec![pointer()], None, false);
        let pan = frame(0.016, vec![wheel_from(MouseWheelSource::NativeTrackpad, 27.0)], Some(5.0), true);
        assert!(pan.passes >= 2 && pan.user_scrolled && !pan.stuck, "{pan:?}");
        assert_eq!(pan.offset, old.offset - 27.0);
        assert_eq!(frame(0.032, vec![], None, false).offset, pan.offset);
    }

    #[test]
    fn a_small_free_step_does_not_inherit_the_unwind_velocity() {
        use crate::MouseWheelSource::Trackpad;
        use crate::TouchPhase::{End, Start};
        for split in [false, true] {
            let ctx = Context::default();
            let frame = |t, events| scroll_frame(&ctx, t, events, 550.0, Follow::On, None, false);
            let edge = frame(0.0, vec![pointer()]).offset;
            let pull = frame(0.016, vec![wheel_phase_from(Trackpad, Start, 0.0), wheel_from(Trackpad, -100.0)]);
            let mut events = vec![wheel_from(Trackpad, pull.raw_offset - edge + 0.125)];
            if split { frame(0.032, std::mem::take(&mut events)); }
            events.extend([wheel_from(Trackpad, 0.125), wheel_phase_from(Trackpad, End, 0.0)]);
            frame(0.048, events);
            for i in 4..120 {
                let p = frame(i as f64 * 0.016, vec![]);
                assert!((p.offset - edge).abs() < 4.0, "{split}: {p:?}");
            }
        }
    }

    #[test]
    fn a_momentum_stream_cannot_turn_around_after_its_first_packet() {
        use crate::MouseWheelSource::{Momentum, Trackpad};
        use crate::TouchPhase::{End, Start};
        let ctx = Context::default();
        let frame = |t, events| scroll_frame(&ctx, t, events, 550.0, Follow::On, None, false);
        frame(0.0, vec![pointer()]);
        frame(0.016, vec![wheel_phase_from(Trackpad, Start, 0.0), wheel_from(Trackpad, 80.0),
            wheel_phase_from(Trackpad, End, 0.0), wheel_from(Momentum, 1.0)]);
        let p = frame(0.032, vec![wheel_from(Momentum, -40.0)]);
        assert_eq!(p.offset, 169.0, "mixed old and current inertia: {p:?}");
        for i in 3..12 {
            let p = frame(i as f64 * 0.016, vec![wheel_from(Momentum, -40.0)]);
            assert_eq!(p.offset, 169.0, "{p:?}");
        }
    }

    #[test]
    fn repeated_edge_pulls_do_not_flash_the_other_end_on_a_coalesced_release() {
        use crate::MouseWheelSource::{Momentum, Trackpad};
        use crate::TouchPhase::{End, Start};
        for sign in [-1.0, 1.0] {
            let ctx = Context::default();
            let frame = |time, events| {
                let follow = if sign < 0.0 { Follow::On } else { Follow::Off };
                scroll_frame(&ctx, time, events, 550.0, follow, None, false)
            };
            let max = frame(0.0, vec![pointer()]).max;
            let edge = if sign > 0.0 { 0.0 } else { max };
            for i in 1..=12 {
                let t = f64::from(i) / 30.0;
                let result = frame(t, vec![
                    pointer(),
                    wheel_phase_from(Trackpad, Start, 0.0),
                    wheel_from(Trackpad, sign * 40.0),
                    wheel_phase_from(Trackpad, End, 0.0),
                    wheel_from(Momentum, -sign * 420.0),
                ]);
                let stretch = (edge - result.raw_offset) * sign;
                assert!(stretch > 0.0 && stretch <= 50.0, "cycle {i}: {result:?}");
                let next = frame(t + 0.016, vec![pointer()]);
                assert!((0.0..=stretch).contains(&((edge - next.raw_offset) * sign)), "{next:?}");
            }
        }
    }

    #[test]
    fn edge_impact_retires_the_generated_coast_but_keeps_the_return_spring() {
        let ctx = Context::default();
        let finger = MouseWheelSource::Trackpad;
        let frame = |time, events| scroll_frame(&ctx, time, events, 3000.0, Follow::On, None, false);
        frame(0.0, vec![pointer()]);
        let pull = frame(
            0.016,
            vec![
                pointer(),
                wheel_phase_from(finger, crate::TouchPhase::Start, 0.0),
                wheel_from(finger, -220.0),
                wheel_phase_from(finger, crate::TouchPhase::End, 0.0),
            ],
        );
        assert!(pull.raw_offset > pull.max);
        // The final direct packet is still observable, but the edge has
        // already retired the synthetic coast, before its first frame.
        assert_eq!(ctx.input(|i| i.scroll_source()), Some(finger));
        assert!(!ctx.input(|i| i.is_scrolling()));
        let impact = frame(0.032, vec![pointer()]);
        assert!(
            !ctx.input(|i| i.is_scrolling()),
            "discarded inertia kept scheduling frames"
        );
        let returning = frame(0.048, vec![pointer()]);
        assert!(returning.raw_offset < impact.raw_offset && returning.raw_offset > returning.max);
        assert!(returning.stuck);
    }

    #[test]
    fn only_live_uncovered_areas_can_consume_input() {
        let ctx = Context::default();
        let fingers = MouseWheelSource::Trackpad;
        let tick = |frame: u32, name, covered| {
            let mut observed = (0.0, 0.0, 0.0);
            let mut events = vec![pointer()];
            if frame > 0 {
                events.push(wheel_from(fingers, -40.0));
            }
            let out = ctx.run_ui(
                crate::RawInput {
                    time: Some(f64::from(frame) * 0.016),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::splat(600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    // A non-target painted first cannot consume another area's delta.
                    ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .id_salt("first")
                        .max_height(30.0)
                        .show(ui, |ui| ui.add_space(500.0));
                    observed.0 = ui.input(|input| input.smooth_scroll_delta().y);
                    if covered {
                        ui.set_clip_rect(Rect::from_min_size(Pos2::ZERO, Vec2::splat(50.0)));
                    }
                    let live = ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .id_salt(name)
                        .max_height(300.0)
                        .show(ui, |ui| ui.add_space(1000.0));
                    observed.1 = live.layout_offset.y;
                    observed.2 = ui.input(|input| input.smooth_scroll_delta().y);
                },
            );
            out.drop_without_applying_deltas();
            observed
        };
        tick(0, "old", false);
        assert_eq!(tick(1, "old", false), (-40.0, 40.0, 0.0));
        assert_eq!(tick(2, "old", true), (-40.0, 40.0, -40.0));
        assert_eq!(tick(3, "new", false).1, 40.0);
        assert_eq!(tick(4, "old", false).1, 80.0);
    }

    #[test]
    fn child_has_priority_but_removed_child_cannot_steal_parent_wheel() {
        let ctx = Context::default();
        let tick = |frame: u32, child: bool| {
            let mut observed = (0.0, 0.0);
            let mut events = vec![pointer()];
            if frame > 0 {
                events.push(wheel_from(MouseWheelSource::Trackpad, -40.0));
            }
            let out = ctx.run_ui(
                crate::RawInput {
                    time: Some(f64::from(frame) * 0.016),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::splat(600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let outer = ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .id_salt("parent")
                        .max_height(400.0)
                        .show(ui, |ui| {
                            if child {
                                let inner = ScrollArea::vertical()
                                    .auto_shrink([false, false])
                                    .id_salt("child")
                                    .max_height(200.0)
                                    .show(ui, |ui| ui.add_space(1000.0));
                                observed.1 = inner.layout_offset.y;
                            }
                            ui.add_space(1000.0);
                        });
                    observed.0 = outer.layout_offset.y;
                },
            );
            out.drop_without_applying_deltas();
            observed
        };
        tick(0, true);
        assert_eq!(tick(1, true), (0.0, 40.0));
        assert_eq!(tick(2, false), (40.0, 0.0));
        assert_eq!(tick(3, false), (80.0, 0.0));
    }

    #[test]
    fn bottom_stretch_survives_growth_during_a_held_pull() {
        let ctx = Context::default();
        let fingers = MouseWheelSource::Trackpad;
        let mut t = 0.0;
        let mut tick = |events, height| {
            t += 0.016;
            scroll_frame(&ctx, t, events, height, Follow::On, None, false)
        };
        tick(vec![pointer()], 1000.0);
        let pull = tick(
            vec![
                pointer(),
                wheel_phase_from(fingers, crate::TouchPhase::Start, 0.0),
                wheel_from(fingers, -120.0),
            ],
            1000.0,
        );
        let stretch = pull.raw_offset - pull.max;
        assert!(stretch > 1.0);
        for height in [1200.0, 1250.0, 1120.0] {
            let held = tick(vec![pointer()], height);
            assert!(
                (held.raw_offset - held.max - stretch).abs() < 0.01,
                "{held:?}"
            );
            assert!(held.stuck);
        }
    }

    #[test]
    fn long_log_bottom_spring_settles_at_high_refresh_rates() {
        for hz in [60.0, 120.0, 240.0] {
            let ctx = Context::default();
            let mut t = 0.0;
            let mut tick = |events| {
                t += 1.0 / hz;
                scroll_frame(&ctx, t, events, 4_000_000.0, Follow::On, None, false)
            };
            let fingers = MouseWheelSource::Trackpad;
            tick(vec![pointer()]);
            let mut p = tick(vec![pointer(), wheel_phase_from(fingers, crate::TouchPhase::Start, 0.0),
                wheel_from(fingers, -120.0), wheel_phase_from(fingers, crate::TouchPhase::End, 0.0)]);
            assert!(p.raw_offset > p.max);
            for _ in 0..(hz as usize * 2) {
                let next = tick(vec![pointer()]);
                assert!(next.raw_offset >= next.max && next.raw_offset <= p.raw_offset);
                p = next;
            }
            assert_eq!(p.raw_offset, p.max, "{hz} Hz");
        }
    }

    #[test]
    fn repeated_bottom_returns_do_not_disarm_follow_or_snap_the_spring() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick = |events| {
            t += 0.016;
            scroll_frame(&ctx, t, events, 1200.0, Follow::On, None, false)
        };
        let fingers = MouseWheelSource::Trackpad;
        tick(vec![pointer()]);
        for _ in 0..10 {
            let pull = tick(vec![
                pointer(),
                wheel_phase_from(fingers, crate::TouchPhase::Start, 0.0),
                wheel_from(fingers, -120.0),
            ]);
            let mut last = pull.raw_offset;
            assert!(last > pull.max + 1.0);
            for step in 0..4 {
                let mut events = vec![pointer()];
                if step == 0 {
                    events.push(wheel_phase_from(fingers, crate::TouchPhase::End, 0.0));
                }
                let p = tick(events);
                assert!(
                    p.stuck && p.raw_offset > p.max && p.raw_offset <= last,
                    "{p:?}"
                );
                last = p.raw_offset;
            }
        }
    }

    #[test]
    fn wheel_up_during_streaming_disarms_follow_until_the_user_returns_to_the_end() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick = |events: Vec<crate::Event>, content: f32| {
            t += 0.016;
            scroll_frame(&ctx, t, events, content, Follow::On, None, false)
        };
        let at_end = tick(vec![pointer()], 1000.0);
        assert!(at_end.stuck && at_end.offset == at_end.max);

        // Streaming growth while following keeps the end in view.
        let grown = tick(vec![pointer()], 1100.0);
        assert!(grown.stuck);
        assert_eq!(grown.offset, grown.max);

        // The user scrolls up: follow is disarmed immediately.
        let up = tick(vec![pointer(), wheel(120.0)], 1100.0);
        assert!(!up.stuck);
        assert!(up.offset < up.max - 10.0);
        assert!(up.user_scrolled);

        // Let the wheel/trackpad kinetic tail finish (it may carry the reader further up, never
        // back to the end).
        let mut parked = up.offset;
        for _ in 0..200 {
            let frame = tick(vec![pointer()], 1100.0);
            assert!(!frame.stuck, "the kinetic tail re-armed follow");
            if (frame.offset - parked).abs() < 0.001 {
                parked = frame.offset;
                break;
            }
            parked = frame.offset;
        }
        assert!(parked < up.max - 10.0);

        // New rows arrive; the viewport must stay where the user left it.
        let settled = tick(vec![pointer()], 1400.0);
        assert!(!settled.stuck);
        assert_eq!(settled.offset, parked);

        // More streaming frames do not pull it either.
        let settled = tick(vec![pointer()], 1500.0);
        assert!(!settled.stuck);
        assert_eq!(settled.offset, parked);

        // Scrolling back down to the end re-arms follow.
        let _ = tick(vec![pointer(), wheel(-4000.0)], 1500.0);
        let mut down = tick(vec![pointer()], 1500.0);
        for _ in 0..200 {
            if down.offset == down.max {
                break;
            }
            down = tick(vec![pointer()], 1500.0);
        }
        assert_eq!(down.offset, down.max);
        assert!(down.stuck);

        let regrown = tick(vec![pointer()], 1600.0);
        assert!(regrown.stuck);
        assert_eq!(regrown.offset, regrown.max);
    }

    #[test]
    fn an_upward_wheel_while_the_content_fits_disarms_follow_for_future_growth() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick = |events: Vec<crate::Event>, content: f32| {
            t += 0.016;
            scroll_frame(&ctx, t, events, content, Follow::On, None, false)
        };

        // A new reply starts with less content than the viewport. There is nothing to scroll
        // yet, but an upward wheel is still an explicit request to leave the end.
        let short = tick(vec![pointer()], 100.0);
        assert!(short.stuck && short.max == 0.0);
        let up = tick(vec![pointer(), wheel(120.0)], 100.0);
        assert!(
            !up.stuck,
            "an upward gesture must disarm follow even while the content is too short to move"
        );

        // Let the wheel's smoothed tail finish while the log is still short, then let the
        // streamed reply overflow the viewport.
        for _ in 0..30 {
            let frame = tick(vec![pointer()], 100.0);
            assert!(!frame.stuck);
        }
        let grown = tick(vec![pointer()], 1000.0);
        assert!(
            !grown.stuck,
            "content growth re-armed follow after a short-log scroll-up"
        );
        assert_eq!(
            grown.offset, 0.0,
            "the viewport must not snap to the new end"
        );
        assert!(grown.max > 0.0);
    }

    #[test]
    fn kinetic_tail_and_content_growth_never_rearm_a_reader() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick = |events: Vec<crate::Event>, content: f32| {
            t += 0.016;
            scroll_frame(&ctx, t, events, content, Follow::On, None, false)
        };
        let start = tick(vec![pointer()], 1000.0);
        assert!(start.stuck);
        let up = tick(vec![pointer(), wheel(120.0)], 1000.0);
        assert!(!up.stuck);
        // Trackpad-style decaying tail: several small deltas arrive while content grows.
        let mut offset = up.offset;
        for (step, delta) in [90.0, 60.0, 35.0, 20.0, 10.0].into_iter().enumerate() {
            let frame = tick(vec![pointer(), wheel(delta)], 1000.0 + step as f32 * 40.0);
            assert!(!frame.stuck, "tail frame {step} re-armed follow");
            assert!(
                frame.offset <= offset + 0.01,
                "tail frame {step} snapped down"
            );
            offset = frame.offset;
        }
        let grow = tick(vec![pointer()], 2000.0);
        assert!(!grow.stuck);
        assert!(grow.offset <= offset + 0.01);
    }

    #[test]
    fn content_shrinking_or_clamping_does_not_rearm_follow() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick = |events: Vec<crate::Event>, content: f32| {
            t += 0.016;
            scroll_frame(&ctx, t, events, content, Follow::On, None, false)
        };
        let start = tick(vec![pointer()], 1000.0);
        assert!(start.stuck);
        let up = tick(vec![pointer(), wheel(100.0)], 1000.0);
        assert!(!up.stuck);

        // A reflow shrinks the content below the reader's offset: the scroll area clamps it to
        // the new end. That is geometry, not a request to follow.
        let shrunk = tick(vec![pointer()], 700.0);
        assert_eq!(shrunk.offset, shrunk.max);
        assert_eq!(shrunk.layout_offset, shrunk.max);
        assert!(!shrunk.stuck, "clamping to the end re-armed follow");

        // When content grows again the reader must not be dragged to the new end.
        let regrown = tick(vec![pointer()], 1200.0);
        assert!(!regrown.stuck);
        assert!(regrown.offset < regrown.max - 10.0);
    }

    #[test]
    fn a_reversed_wheel_gesture_does_not_rearm_follow_from_its_remaining_tail() {
        let ctx = Context::default();
        let mut t = 0.0;
        macro_rules! tick {
            ($events:expr, $content:expr) => {{
                t += 0.016;
                scroll_frame(&ctx, t, $events, $content, Follow::On, None, false)
            }};
        }
        let start = tick!(vec![pointer()], 1000.0);
        assert!(start.stuck);

        // Scroll up once (disarms; the latest raw direction is away from the end), then let the
        // smoothed gesture finish.
        let _ = tick!(vec![pointer(), wheel(100.0)], 1000.0);
        let mut probe = tick!(vec![pointer()], 1000.0);
        for _ in 0..200 {
            let next = tick!(vec![pointer()], 1000.0);
            let settled = (next.offset - probe.offset).abs() < 0.001;
            probe = next;
            if settled {
                break;
            }
        }
        assert!(!probe.stuck);

        // A strong downward gesture starts a smoothed tail, then the user immediately scrolls up
        // again. The remaining downward tail must not reach the end and re-arm follow.
        let _ = tick!(vec![pointer(), wheel(-400.0)], 1000.0);
        let reversed = tick!(vec![pointer(), wheel(5.0)], 1000.0);
        assert!(!reversed.stuck);
        let mut settled = reversed;
        for _ in 0..200 {
            let next = tick!(vec![pointer()], 1000.0);
            assert!(
                !next.stuck,
                "the reversed gesture's remaining tail re-armed follow"
            );
            let done =
                (next.offset - settled.offset).abs() < 0.001 && next.offset >= next.max - 0.01;
            settled = next;
            if done {
                break;
            }
        }
        assert_eq!(
            settled.offset, settled.max,
            "the tail still carried the reader to the end"
        );

        // A fresh wheel toward the end is a new intent and may arm follow again.
        let fresh = tick!(vec![pointer(), wheel(-1.0)], 1000.0);
        assert!(
            fresh.stuck,
            "a fresh downward wheel at the end should arm follow"
        );
        let grown = tick!(vec![pointer()], 1200.0);
        assert!(grown.stuck);
        assert_eq!(grown.offset, grown.max);
    }

    #[test]
    fn wheel_down_into_a_shrinking_content_does_not_fake_reaching_the_end() {
        let ctx = Context::default();
        let mut t = 0.0;
        macro_rules! tick {
            ($events:expr, $content:expr) => {{
                t += 0.016;
                scroll_frame(&ctx, t, $events, $content, Follow::On, None, false)
            }};
        }
        let start = tick!(vec![pointer()], 1000.0);
        assert_eq!(start.offset, 700.0);
        assert!(start.stuck);
        let up = tick!(vec![pointer(), wheel(100.0)], 1000.0);
        assert!(up.offset < 700.0);
        assert!(!up.stuck);
        // Let the wheel smoothing tail finish so the next scenario measures only its own gesture.
        let mut parked = up.offset;
        for _ in 0..200 {
            let frame = tick!(vec![pointer()], 1000.0);
            assert!(!frame.stuck);
            let settled = (frame.offset - parked).abs() < 0.001;
            parked = frame.offset;
            if settled {
                break;
            }
        }
        assert!(
            parked > 500.0,
            "the wheel-up parked the reader near 600: {parked}"
        );

        // The user scrolls down a little (from about 600 toward the old end at 700) while a reflow
        // shortens the content so its new end is 200. The clamp puts the viewport at the new
        // end, but the gesture never reached the end the reader saw; follow must stay off, or
        // the next streaming growth would drag the reader to the bottom.
        let shrunk = tick!(vec![pointer(), wheel(-5.0)], 500.0);
        assert_eq!(shrunk.offset, 200.0);
        assert_eq!(shrunk.offset, shrunk.max);
        assert!(
            !shrunk.stuck,
            "a shrink-clamp re-armed follow from a downward wheel"
        );

        let regrown = tick!(vec![pointer()], 1000.0);
        assert!(!regrown.stuck);
        assert!(
            regrown.offset < 202.0,
            "the reader must stay near where the gesture left them, not jump to the new end: {}",
            regrown.offset
        );
        // Let the wheel low-pass tail settle before the explicit park below; otherwise its
        // residual scroll is still competing with the programmatic target.
        let mut settled = regrown.offset;
        for _ in 0..200 {
            let frame = tick!(vec![pointer()], 1000.0);
            let next = frame.offset;
            if (next - settled).abs() < 0.001 {
                settled = next;
                break;
            }
            settled = next;
        }
        assert!(
            settled < 210.0,
            "the low-pass tail should settle near the shrunk end, got {settled}"
        );

        // A gesture that really does ask for the end the reader saw still arms follow, even
        // though the content shrank to 500 in the same frame. Park at 695 (old end 700) and
        // wheel down 5 px while the content shrinks.
        let _request = {
            t += 0.016;
            scroll_frame(
                &ctx,
                t,
                vec![pointer()],
                1000.0,
                Follow::On,
                Some(699.0),
                false,
            )
        };
        let mut parked_at_end = tick!(vec![pointer()], 1000.0);
        for _ in 0..20 {
            if parked_at_end.offset > 698.5 {
                break;
            }
            parked_at_end = tick!(vec![pointer()], 1000.0);
        }
        assert!(!parked_at_end.stuck);
        assert!(parked_at_end.offset > 694.0, "{parked_at_end:?}");
        let reached = tick!(vec![pointer(), wheel(-5.0)], 500.0);
        assert_eq!(reached.offset, 200.0);
        assert!(
            reached.stuck,
            "a gesture that reached the old end should arm follow: parked={parked_at_end:?} reached={reached:?}"
        );
        let followed = tick!(vec![pointer()], 1000.0);
        assert!(followed.stuck);
        assert_eq!(followed.offset, followed.max);
    }

    #[test]
    fn programmatic_jumps_do_not_arm_follow_but_rearm_does() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick =
            |events: Vec<crate::Event>, content: f32, rearm: bool, target: Option<f32>| {
                t += 0.016;
                let follow = if rearm { Follow::Rearm } else { Follow::On };
                scroll_frame(&ctx, t, events, content, follow, target, false)
            };
        let start = tick(vec![pointer()], 1000.0, false, None);
        assert!(start.stuck);

        // A find/timeline-style jump into the middle disarms, even from the end.
        let request = tick(vec![pointer()], 1000.0, false, Some(300.0));
        assert!(!request.stuck, "a programmatic jump away left follow armed");
        let middle = tick(vec![pointer()], 1000.0, false, None);
        assert!((middle.offset - 300.0).abs() < 10.0, "{middle:?}");
        let grown = tick(vec![pointer()], 1400.0, false, None);
        assert!(!grown.stuck);
        assert_eq!(grown.offset, middle.offset);

        // A programmatic jump that lands at the end does not count as the user asking to follow.
        let _ = tick(vec![pointer()], 1400.0, false, Some(1400.0));
        let end_jump = tick(vec![pointer()], 1400.0, false, None);
        assert_eq!(end_jump.offset, end_jump.max);
        assert!(!end_jump.stuck, "a programmatic end jump armed follow");
        let grown = tick(vec![pointer()], 1600.0, false, None);
        assert!(!grown.stuck);
        assert!(grown.offset < grown.max - 10.0);

        // The application's explicit "go to latest" jump re-arms it.
        let _ = tick(vec![pointer()], 1600.0, true, Some(1600.0));
        let latest = tick(vec![pointer()], 1600.0, false, None);
        assert_eq!(latest.offset, latest.max);
        assert!(latest.stuck);
        let grown = tick(vec![pointer()], 1700.0, false, None);
        assert!(grown.stuck);
        assert_eq!(grown.offset, grown.max);
    }

    #[test]
    fn rearm_is_only_a_one_frame_request() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick = |events: Vec<crate::Event>, content: f32, rearm: bool| {
            t += 0.016;
            let follow = if rearm { Follow::Rearm } else { Follow::On };
            scroll_frame(&ctx, t, events, content, follow, None, false)
        };
        let start = tick(vec![pointer()], 1000.0, false);
        assert!(start.stuck);
        let up = tick(vec![pointer(), wheel(100.0)], 1000.0, false);
        assert!(!up.stuck);
        // Without any jump, the rearm flag itself arms follow, and it survives the next frames.
        // An OS momentum event that was already in flight is not new user input.
        let armed = tick(
            vec![
                pointer(),
                wheel_from(crate::MouseWheelSource::Momentum, 80.0),
            ],
            1000.0,
            true,
        );
        assert!(armed.stuck);
        let grown = tick(vec![pointer()], 1200.0, false);
        assert!(grown.stuck);
        assert_eq!(grown.offset, grown.max);
        // ...until the user scrolls away again.
        let up = tick(vec![pointer(), wheel(100.0)], 1200.0, false);
        assert!(!up.stuck);
        let grown = tick(vec![pointer()], 1400.0, false);
        assert!(!grown.stuck);
        // The wheel's own tail may carry the reader further up, but never back to the end.
        assert!(grown.offset < grown.max - 10.0);
    }

    #[test]
    fn a_sticky_log_still_rubber_bands_past_its_bottom_edge() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick = |events: Vec<crate::Event>, content: f32| {
            t += 0.016;
            scroll_frame(&ctx, t, events, content, Follow::On, None, false)
        };
        let start = tick(vec![pointer()], 1000.0);
        assert!(start.stuck);
        assert_eq!(start.raw_offset, start.max);

        let fingers = crate::MouseWheelSource::Trackpad;
        let pushed = tick(
            vec![
                pointer(),
                wheel_phase_from(fingers, crate::TouchPhase::Start, 0.0),
                wheel_from(fingers, -80.0),
            ],
            1000.0,
        );
        assert!(
            pushed.raw_offset > pushed.max + 1.0,
            "follow-armed stick correction swallowed the bottom overscroll: {pushed:?}"
        );
        assert!(pushed.stuck, "pushing past the end must not disarm follow");

        let _ = tick(
            vec![
                pointer(),
                wheel_phase_from(fingers, crate::TouchPhase::End, 0.0),
            ],
            1000.0,
        );
        let mut settled = pushed;
        for _ in 0..400 {
            settled = tick(vec![pointer()], 1000.0);
            if (settled.raw_offset - settled.max).abs() < 0.01 {
                break;
            }
        }
        assert!(
            (settled.raw_offset - settled.max).abs() < 0.01,
            "the bottom bounce must spring back to the end: {settled:?}"
        );
        assert!(settled.stuck, "follow must still be armed after the bounce");
    }

    #[test]
    fn trackpad_rubber_band_is_symmetric_at_the_top() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick = |events: Vec<crate::Event>, content: f32| {
            t += 0.016;
            scroll_frame(&ctx, t, events, content, Follow::Off, None, false)
        };
        let start = tick(vec![pointer()], 1000.0);
        assert_eq!(start.raw_offset, 0.0);

        let fingers = crate::MouseWheelSource::Trackpad;
        let pushed = tick(
            vec![
                pointer(),
                wheel_phase_from(fingers, crate::TouchPhase::Start, 0.0),
                wheel_from(fingers, 80.0),
            ],
            1000.0,
        );
        assert!(
            pushed.raw_offset < -1.0,
            "the top edge did not rubber-band: {pushed:?}"
        );

        let _ = tick(
            vec![
                pointer(),
                wheel_phase_from(fingers, crate::TouchPhase::End, 0.0),
            ],
            1000.0,
        );
        let mut settled = pushed;
        for _ in 0..400 {
            settled = tick(vec![pointer()], 1000.0);
            if settled.raw_offset.abs() < 0.01 {
                break;
            }
        }
        assert!(
            settled.raw_offset.abs() < 0.01,
            "the top bounce must spring back to the start: {settled:?}"
        );
    }

    /// Re-arming follow during a top bounce must not jump the viewport to the far end.
    ///
    /// The application re-arms follow whenever it jumps to the latest content, and a new message
    /// arriving mid-gesture does exactly that while the top rubber band is still on screen. The
    /// stick-to-end correction then saw an offset above the *start* of the content, treated it as
    /// "not at the end" and moved it to the bottom: one frame of the newest rows, then the spring
    /// pulled the view back to the top. That is the "the lower content flashes in" seen when
    /// pulling down at the very top of the Session Log while a reply is streaming.
    #[test]
    fn rearming_follow_during_a_top_bounce_does_not_flash_the_end() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick = |events: Vec<crate::Event>, content: f32, rearm: bool| {
            t += 0.016;
            let follow = if rearm { Follow::Rearm } else { Follow::On };
            scroll_frame(&ctx, t, events, content, follow, None, false)
        };
        let start = tick(vec![pointer()], 1000.0, false);
        assert!(start.stuck);
        assert_eq!(start.raw_offset, start.max);

        // Pull past the very top with a trackpad, then let go: the spring is on its way back.
        let fingers = crate::MouseWheelSource::Trackpad;
        let pulled = tick(
            vec![
                pointer(),
                wheel_phase_from(fingers, crate::TouchPhase::Start, 0.0),
                wheel_from(fingers, 400.0),
                wheel_from(fingers, 400.0),
                wheel_from(fingers, 400.0),
                wheel_from(fingers, 400.0),
                wheel_from(fingers, 4000.0),
            ],
            1000.0,
            false,
        );
        assert!(
            pulled.raw_offset < -1.0,
            "the top edge did not rubber-band: {pulled:?}"
        );
        let released = tick(
            vec![
                pointer(),
                wheel_phase_from(fingers, crate::TouchPhase::End, 0.0),
            ],
            1000.0,
            false,
        );
        assert!(released.raw_offset < -1.0, "the spring already finished");

        // A new message arrives now: the application jumps to the latest content.
        let rearmed = tick(vec![pointer()], 1000.0, true);
        assert!(rearmed.stuck, "the re-arm did not take effect");
        assert!(
            rearmed.raw_offset < rearmed.max - 1.0,
            "re-arming follow snapped the viewport from the top bounce to the end: {rearmed:?}"
        );

        // Once the bounce has finished, following is honoured: the explicit re-arm still ends at
        // the latest content. Only the jump *during* the bounce was the bug.
        let mut settled = rearmed;
        for _ in 0..400 {
            settled = tick(vec![pointer()], 1000.0, false);
            if (settled.raw_offset - settled.max).abs() < 0.01 {
                break;
            }
        }
        assert!(
            (settled.raw_offset - settled.max).abs() < 0.01,
            "follow must still reach the end after the bounce: {settled:?}"
        );
    }

    /// Wheel and spring physics must feed this frame's pixel-aligned layout, not the next.
    #[test]
    fn painted_content_tracks_pixel_aligned_offset_during_wheel_and_bounce() {
        let ctx = Context::default();
        let mut t = 0.0;
        let fingers = crate::MouseWheelSource::Trackpad;

        let mut run = |events: Vec<crate::Event>| -> (f32, f32, f32) {
            t += 0.016;
            let mut layout_offset = 0.0;
            let mut inner_top = 0.0;
            let output = ctx.run_ui(
                crate::RawInput {
                    time: Some(t),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.scope_builder(
                        UiBuilder::new()
                            .max_rect(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 300.0))),
                        |ui| {
                            let out = ScrollArea::vertical()
                                .id_salt("paint-consistency")
                                .auto_shrink([false, false])
                                .stick_to_bottom(false)
                                .show(ui, |ui| {
                                    let rect = ui.allocate_space(Vec2::new(100.0, 100.0)).1;
                                    ui.painter().rect_filled(
                                        Rect::from_min_size(rect.min, Vec2::new(10.0, 5.0)),
                                        0.0,
                                        Color32::RED,
                                    );
                                    ui.add_space(4000.0);
                                });
                            let continuous = out.state.unclamped_offset().y;
                            let scale = ui.pixels_per_point();
                            assert_eq!(out.layout_offset.y, (continuous * scale).round() / scale);
                            layout_offset = out.layout_offset.y;
                            inner_top = out.inner_rect.top();
                        },
                    );
                },
            );
            // Find the marker rect among painted shapes (red fill).
            let marker_screen_top = output
                .shapes
                .iter()
                .find_map(|cs| match &cs.shape {
                    crate::Shape::Rect(r) if r.fill == Color32::RED => Some(r.rect.top()),
                    _ => None,
                })
                .expect("marker rect painted");
            output.drop_without_applying_deltas();
            (marker_screen_top, layout_offset, inner_top)
        };

        // Warm up.
        let (top, _, _) = run(vec![pointer()]);
        let marker_at_zero = top;
        assert_eq!(marker_at_zero, 0.0);

        // A pull at the top, then lift with batched End+Start of next pull in ONE frame, repeated.
        for cycle in 0..8 {
            let events = if cycle == 0 {
                vec![
                    pointer(),
                    wheel_phase_from(fingers, crate::TouchPhase::Start, 0.0),
                    wheel_from(fingers, 220.0),
                ]
            } else {
                vec![
                    pointer(),
                    wheel_phase_from(fingers, crate::TouchPhase::End, 0.0),
                    wheel_phase_from(fingers, crate::TouchPhase::Start, 0.0),
                    wheel_from(fingers, 260.0),
                ]
            };
            for (label, ev) in [
                ("pull", events),
                (
                    "release",
                    vec![
                        pointer(),
                        wheel_phase_from(fingers, crate::TouchPhase::End, 0.0),
                    ],
                ),
            ] {
                let (top, offset, inner_top) = run(ev);
                let painted_offset = inner_top - top;
                assert!(
                    (painted_offset - offset).abs() < 0.05,
                    "cycle {cycle} {label}: content painted at offset {painted_offset}, but layout reports {offset}"
                );
            }
        }
    }

    /// After the fingers lift from a pull at the top, the offset must move back toward the edge on
    /// every frame.
    #[test]
    fn a_released_top_pull_returns_toward_the_edge_every_frame() {
        let ctx = Context::default();
        let mut t = 0.0;
        let mut tick = |events: Vec<crate::Event>, content: f32| {
            t += 0.016;
            scroll_frame(&ctx, t, events, content, Follow::On, None, false)
        };
        let start = tick(vec![pointer()], 1000.0);
        assert!(start.stuck);
        let fingers = crate::MouseWheelSource::Trackpad;

        // Wheel-up parks the reader at the very top and disarms follow.
        let mut top = tick(vec![pointer(), wheel(9000.0)], 1000.0);
        for _ in 0..600 {
            let next = tick(vec![pointer()], 1000.0);
            if next.offset.abs() < 0.01 {
                top = next;
                break;
            }
            top = next;
        }
        assert!(top.offset.abs() < 0.01, "not parked at the top: {top:?}");

        let pulled = tick(
            vec![
                pointer(),
                wheel_phase_from(fingers, crate::TouchPhase::Start, 0.0),
                wheel_from(fingers, 120.0),
            ],
            1000.0,
        );
        eprintln!("pulled raw={}", pulled.raw_offset);
        let released = tick(
            vec![
                pointer(),
                wheel_phase_from(fingers, crate::TouchPhase::End, 0.0),
            ],
            1000.0,
        );
        eprintln!("released raw={}", released.raw_offset);
        let mut prev = released.raw_offset;
        let mut deepest = prev;
        let mut went_out = 0;
        for frame in 0..80 {
            let next = tick(vec![pointer()], 1000.0);
            eprintln!("frame {frame}: raw={}", next.raw_offset);
            if next.raw_offset < prev - 0.01 {
                went_out += 1;
            }
            deepest = deepest.min(next.raw_offset);
            prev = next.raw_offset;
            if prev.abs() < 0.01 {
                break;
            }
        }
        assert_eq!(
            went_out, 0,
            "the offset moved further out on {went_out} frames after release (deepest {deepest})"
        );
        assert!(
            prev.abs() < 0.01,
            "the pull did not return to the edge: {prev}"
        );
    }

    #[test]
    fn retargeting_an_animated_scroll_continues_from_the_current_offset() {
        let ctx = Context::default();
        let animation = crate::style::ScrollAnimation::duration(0.2);
        let mut time = 0.0;
        let mut offsets = Vec::new();
        for frame in 0..30 {
            time += 0.016;
            let mut marker_a = None;
            let mut marker_b = None;
            let mut offset = 0.0;
            let output = ctx.run_ui(
                crate::RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0))),
                    ..Default::default()
                },
                |ui| {
                    let out = ScrollArea::vertical()
                        .id_salt("animated-retarget")
                        .max_height(300.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width(200.0);
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.add_space(400.0);
                            let (b, _) =
                                ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
                            marker_b = Some(b);
                            ui.add_space(190.0);
                            let (a, _) =
                                ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
                            marker_a = Some(a);
                            ui.add_space(1000.0);
                            let target = if frame >= 12 {
                                marker_b.unwrap()
                            } else {
                                marker_a.unwrap()
                            };
                            ui.scroll_to_rect_animation(target, Some(crate::Align::TOP), animation);
                        });
                    offset = out.state.unclamped_offset().y;
                },
            );
            output.drop_without_applying_deltas();
            offsets.push(offset);
        }

        // The first target is the lower marker (content y=600); the retarget at frame 12 is the
        // upper one (content y=400) while the first 0.2 s animation is still running.
        assert!(
            offsets[11] > 500.0,
            "the first scroll should have nearly reached the lower marker: {offsets:?}"
        );
        assert!(
            offsets[13] > 500.0,
            "retargeting must continue from near the current position, not jump to the new target: {offsets:?}"
        );
        assert!(
            offsets[29] < 450.0,
            "the retargeted animation must still reach the upper marker: {offsets:?}"
        );
    }

    #[test]
    fn a_multipass_frame_applies_each_wheel_delta_only_once() {
        // Any widget may request a discard, re-running the frame with the same input. The wheel
        // delta must not be doubled by that replay.
        let control = Context::default();
        let replay = Context::default();
        for ctx in [&control, &replay] {
            let _ = scroll_frame(
                ctx,
                0.016,
                vec![pointer()],
                1000.0,
                Follow::On,
                None,
                false,
            );
        }
        let once = scroll_frame(
            &control,
            0.032,
            vec![pointer(), wheel(120.0)],
            1000.0,
            Follow::On,
            None,
            false,
        );
        let replayed = scroll_frame(
            &replay,
            0.032,
            vec![pointer(), wheel(120.0)],
            1000.0,
            Follow::On,
            None,
            true,
        );
        assert!(
            replayed.passes >= 2,
            "the forced discard must run more than one pass"
        );
        assert!(
            (once.offset - replayed.offset).abs() < 0.01,
            "the replay applied the wheel twice: {} vs {}",
            once.offset,
            replayed.offset
        );
        assert!(
            replayed.offset < 700.0 - 1.0,
            "the wheel moved the viewport"
        );

        // The guard is per displayed frame: the next frame's wheel is applied normally.
        let next = scroll_frame(
            &replay,
            0.048,
            vec![pointer(), wheel(120.0)],
            1000.0,
            Follow::On,
            None,
            false,
        );
        assert!(
            next.offset < replayed.offset - 1.0,
            "the wheel frame guard swallowed the next frame's input"
        );
    }

    #[test]
    fn solid_auto_hide_bar_reserves_its_column_by_presence_not_by_fade() {
        let ctx = Context::default();
        let mut widths = Vec::new();
        let mut time = 0.0;
        for step in 0..30 {
            time += 0.016;
            let mut events = vec![pointer()];
            if (3..6).contains(&step) {
                events.push(wheel(-60.0));
            }
            let mut output = ctx.run_ui(
                crate::RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.scope_builder(
                        UiBuilder::new()
                            .max_rect(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 300.0))),
                        |ui| {
                            ui.spacing_mut().scroll = crate::style::ScrollStyle::solid();
                            let _ = ScrollArea::vertical()
                                .id_salt("solid-auto-hide-width")
                                .auto_shrink([false, false])
                                .scroll_bar_visibility(ScrollBarVisibility::WhenScrolling)
                                .show(ui, |ui| {
                                    widths.push(ui.available_width());
                                    ui.add_space(3000.0);
                                });
                        },
                    );
                },
            );
            output.textures_delta.clear();
        }
        assert_eq!(widths.len(), 30);
        let reserved = widths[1];
        assert!(
            widths[1..]
                .iter()
                .all(|width| (*width - reserved).abs() < 0.001),
            "a solid auto-hide bar changed the content width while its opacity faded: {widths:?}"
        );
        assert!(
            reserved < widths[0] - 1.0,
            "the solid bar never reserved its column: {widths:?}"
        );
    }

    #[test]
    fn floating_auto_hide_bar_fades_in_and_out_through_its_presence_factor() {
        let style = crate::style::ScrollStyle::floating();
        let active = style.active_handle_opacity;
        // First scrolling frame: the bar is forced active, but the presence factor is still
        // small. It must fade in rather than pop to the active opacity.
        assert_eq!(
            floating_presence_opacity(active, 0.25, true, true),
            Some(active * 0.25)
        );
        // Fade-out after activity ends uses the same factor.
        assert_eq!(
            floating_presence_opacity(active, 0.5, true, false),
            Some(active * 0.5)
        );
        // Always-visible bars are not auto-hidden and stay fully opaque.
        assert_eq!(
            floating_presence_opacity(active, 1.0, false, true),
            Some(active)
        );
        // Once the presence factor is zero, hover/dormant geometry decides the opacity.
        assert_eq!(floating_presence_opacity(active, 0.0, true, false), None);
    }

    #[test]
    fn auto_hide_hold_starts_after_the_fade_in_and_restarts_on_operations() {
        assert_eq!(SCROLL_BAR_IDLE_SECONDS, 1.02);
        let start = 10.0;
        let fresh = scroll_bar_hold_until(f64::NEG_INFINITY, start);
        assert_eq!(
            fresh,
            start + f64::from(SCROLL_BAR_FADE_SECONDS) + SCROLL_BAR_IDLE_SECONDS
        );

        // Another notch while the first fade-in is still running must not shorten the
        // fade-in-plus-idle window.
        assert_eq!(scroll_bar_hold_until(fresh, start + 0.1), fresh);

        // Once the bar is fully shown, a later notch restarts the full idle hold from that
        // operation.
        let later = start + 1.0;
        assert_eq!(
            scroll_bar_hold_until(fresh, later),
            later + SCROLL_BAR_IDLE_SECONDS
        );

        // After the hold has elapsed, the next operation starts a completely fresh reveal.
        let next = later + SCROLL_BAR_IDLE_SECONDS + 0.5;
        assert_eq!(
            scroll_bar_hold_until(later + SCROLL_BAR_IDLE_SECONDS, next),
            next + f64::from(SCROLL_BAR_FADE_SECONDS) + SCROLL_BAR_IDLE_SECONDS
        );
    }

    #[test]
    fn a_continuous_width_change_replays_only_the_first_stick_correction() {
        let ctx = Context::default();
        let text = "the quick brown fox jumps over the lazy dog ".repeat(120);
        let widths = [500.0_f32, 480.0, 460.0];
        let mut passes = Vec::new();
        for width in widths {
            let mut output = ctx.run_ui(
                crate::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
                    ..Default::default()
                },
                |ui| {
                    ui.scope_builder(
                        UiBuilder::new()
                            .max_rect(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 300.0))),
                        |ui| {
                            let _ = ScrollArea::vertical()
                                .id_salt("width-reflow")
                                .auto_shrink([false, false])
                                .stick_to_bottom(true)
                                .show(ui, |ui| {
                                    ui.label(text.as_str());
                                });
                        },
                    );
                },
            );
            passes.push(output.platform_output.num_completed_passes);
            output.textures_delta.clear();
        }
        assert_eq!(
            passes,
            vec![1, 2, 1],
            "only the first frame of a width-change run may request a replay"
        );
    }
}
