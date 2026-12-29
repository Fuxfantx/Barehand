//! How one axis of a [`crate::ScrollArea`] moves: kinetic coasting, and rubber-banding
//! past the edge of the content.
//!
//! This is pure math with no egui state, so that it is easy to test.
//!
//! Everything is in "offset space": a positive offset means the content is scrolled down/right,
//! and a positive velocity means the offset is increasing.
//! Distances are in ui points, times in seconds.

use emath::Rangef;

use crate::{
    MouseWheelSource,
    scroll_kinematics::{
        coast_is_finished, critically_damped_spring_step, integrate_exponential_decay,
    },
    style::KineticScrollStyle,
};

/// Barehand shows half of the reference iOS/trackpad overscroll for the same raw input.
///
/// Scaling both the initial slope `s` and the maximum stretch `D` by the same factor leaves the
/// denominator `1 + s·d/D` of the rubber-band curve unchanged, so every bounded overscroll for
/// the same raw input is scaled by that factor.
const RUBBER_BAND_AMPLITUDE: f32 = 0.5;

/// How closely the content follows the finger when first dragged past the edge on a touch screen.
///
/// `1.0` would be exactly, `0.0` not at all. The resistance then grows the further out you go.
/// Reference value is the one iOS uses, scaled by [`RUBBER_BAND_AMPLITUDE`].
const TOUCH_RUBBER_BAND_SLOPE: f32 = 0.55 * RUBBER_BAND_AMPLITUDE;

/// How far past the edge a touch drag can stretch, as a fraction of the viewport.
///
/// Reference value is the one iOS uses, scaled by [`RUBBER_BAND_AMPLITUDE`].
const TOUCH_MAX_STRETCH: f32 = 1.0 * RUBBER_BAND_AMPLITUDE;

/// Like [`TOUCH_RUBBER_BAND_SLOPE`], but for trackpads.
///
/// Trackpad scroll deltas are accelerated by the OS, so the fingers move much less
/// than the deltas suggest. We also want to match the tight feel of native macOS,
/// so the content follows the fingers a lot less than on a touch screen.
const TRACKPAD_RUBBER_BAND_SLOPE: f32 = 0.3 * RUBBER_BAND_AMPLITUDE;

/// How far past the edge a trackpad scroll can stretch, as a fraction of the viewport.
const TRACKPAD_MAX_STRETCH: f32 = (1.0 / 3.0) * RUBBER_BAND_AMPLITUDE;

/// Time constant of the critically damped spring that pulls the content back to the edge,
/// in seconds. It settles in roughly five time constants.
const RUBBER_BAND_TIME: f32 = 0.080;

/// The valid range of scroll offsets along one axis.
///
/// `max_offset` is `content_size - viewport_size`, which is negative if the content fits.
pub fn scroll_bounds(max_offset: f32) -> Rangef {
    Rangef::new(0.0, max_offset.max(0.0))
}

/// A scroll-wheel (or trackpad) delta, for [`AxisPhysics::wheel`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelScroll {
    /// How far to move the offset.
    pub delta: f32,

    /// What is driving the scrolling? See [`crate::InputState::scroll_source`].
    pub source: Option<MouseWheelSource>,

    /// Is there an enclosing scroll area that could take the delta if we can't use it?
    pub can_chain_to_parent: bool,

    /// Duration of this frame, in seconds. Used to turn `delta` into a speed when we bounce.
    pub dt: f32,
}

/// How one axis of a scroll area moves when coasting, and when pulled past the edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AxisPhysics {
    /// The valid offsets. Anything outside is overscroll.
    pub bounds: Rangef,

    /// Size of the viewport along this axis.
    ///
    /// The rubber band can never stretch further than this.
    pub viewport_extent: f32,

    /// Set [`KineticScrollStyle::rubber_band`] to `false` to never move past the edge:
    /// no resistance, no spring.
    pub style: KineticScrollStyle,
}

impl AxisPhysics {
    pub fn clamp(&self, offset: f32) -> f32 {
        self.bounds.clamp(offset)
    }

    /// How far past the edge `offset` is. Negative means before the start.
    pub fn overscroll(&self, offset: f32) -> f32 {
        offset - self.clamp(offset)
    }

    pub fn is_overscrolled(&self, offset: f32) -> bool {
        self.overscroll(offset) != 0.0
    }

    /// Are we deliberately past the edge, i.e. should the offset be left unclamped this frame?
    pub fn is_rubber_banding(&self, offset: f32) -> bool {
        self.style.rubber_band && self.is_overscrolled(offset)
    }

    /// A finger on a touch screen moved the content by `delta`.
    ///
    /// Inside the bounds the content follows the finger exactly.
    /// Past the edge it follows with increasing resistance, if rubber-banding is enabled.
    /// If it isn't, the content still follows the finger exactly,
    /// and the caller is expected to clamp the offset at the end of the frame.
    pub fn drag(&self, offset: f32, delta: f32) -> f32 {
        if self.style.rubber_band {
            rubber_band_drag(
                offset,
                delta,
                self.bounds,
                self.viewport_extent * TOUCH_MAX_STRETCH,
                TOUCH_RUBBER_BAND_SLOPE,
            )
        } else {
            offset + delta
        }
    }

    /// Nothing is touching the content; let `dt` seconds pass.
    ///
    /// If we are past the edge (and rubber-banding is enabled) we spring back to it,
    /// unless `hold` is set (the fingers are resting on the trackpad, like on macOS).
    /// Otherwise we coast with decaying velocity.
    ///
    /// Returns `true` if we are still moving and need another frame.
    pub fn step(&self, offset: &mut f32, vel: &mut f32, dt: f32, hold: bool) -> bool {
        let KineticScrollStyle {
            decay_time,
            stop_distance,
            rubber_band,
        } = self.style;

        let edge = self.clamp(*offset);
        let overscroll = *offset - edge;

        if rubber_band && overscroll != 0.0 {
            if hold {
                return false;
            }

            let (new_overscroll, new_vel) =
                critically_damped_spring_step(overscroll, *vel, dt, RUBBER_BAND_TIME);

            // Rounding at a large bottom offset can also land exactly on the edge. Never
            // hand residual spring velocity to kinetic coasting on the next frame.
            let crossed_edge = edge + new_overscroll == edge
                || new_overscroll.signum() != overscroll.signum();
            let settled = crossed_edge
                || (new_overscroll.abs() < stop_distance
                    && (new_vel * RUBBER_BAND_TIME).abs() < stop_distance);
            if settled {
                *offset = edge;
                *vel = 0.0;
                false
            } else {
                // Enforce the trackpad stretch ceiling on spring overshoot too, not only on finger
                // drag: a spring carrying outward speed from a hard flick must never fly out past
                // the ceiling, and on return must stop at `edge` (handled above) rather than
                // crossing into the content with coasting velocity.
                // A touch drag may legitimately stretch farther than a pad.
                // Never snap it down to the pad ceiling on the first return frame.
                let max_stretch =
                    (self.viewport_extent * TRACKPAD_MAX_STRETCH).max(overscroll.abs());
                let clamped = new_overscroll.clamp(-max_stretch, max_stretch);
                *offset = edge + clamped;
                *vel = if clamped == new_overscroll { new_vel } else { 0.0 };
                true
            }
        } else {
            // Kinetic scrolling, modeled after `UIScrollView` on iOS/macOS:
            // the velocity decays exponentially, `v(t) = v₀ · exp(-t / decay_time)`,
            // so the total coast distance is `v₀ · decay_time`.
            if coast_is_finished(*vel, decay_time, stop_distance) {
                *vel = 0.0;
                false
            } else {
                // The exact integral of the velocity over this frame is
                // `decay_time * (old_vel - new_vel)`, which makes the
                // coast distance independent of frame rate.
                *offset += integrate_exponential_decay(vel, dt, decay_time);
                true
            }
        }
    }

    /// A scroll-wheel or trackpad delta arrived while the pointer is over us.
    ///
    /// * If there is room, we scroll.
    /// * While fingers are on a trackpad we rubber-band past the edge (if enabled), unless we
    ///   were already at the edge when the gesture started and there is an enclosing scroll
    ///   area that can take the delta instead. Mouse wheels, and sources we can't tell,
    ///   stop hard at the edge, as they do on macOS.
    /// * During the OS-driven momentum phase we bounce off the edge once and then ignore the
    ///   rest of it, so that the decaying deltas don't keep pushing us out.
    ///   `bounced_this_momentum` remembers that between calls.
    /// * Past the edge, a delta back towards the content moves us 1:1, without resistance,
    ///   so that scrolling the other way during a bounce doesn't feel stuck.
    ///
    /// Returns `true` if the delta was consumed, i.e. no enclosing scroll area should get it.
    pub fn wheel(
        &self,
        offset: &mut f32,
        vel: &mut f32,
        scroll: WheelScroll,
        bounced_this_momentum: &mut bool,
    ) -> bool {
        let WheelScroll {
            delta,
            source,
            can_chain_to_parent,
            dt,
        } = scroll;

        let is_momentum = source == Some(MouseWheelSource::Momentum);
        let is_trackpad = matches!(
            source,
            Some(MouseWheelSource::Trackpad | MouseWheelSource::Momentum)
        );
        if !is_momentum {
            *bounced_this_momentum = false;
        }
        if delta == 0.0 {
            return false;
        }

        let can_scroll = (delta < 0.0 && self.bounds.min < *offset)
            || (0.0 < delta && *offset < self.bounds.max);

        let rubber_band = self.style.rubber_band
            && is_trackpad
            && (can_scroll
                || self.is_overscrolled(*offset)
                || !can_chain_to_parent
                || *bounced_this_momentum);

        if !(rubber_band || can_scroll) {
            return false;
        }

        if rubber_band && is_momentum {
            let unclamped = *offset + delta;
            if *bounced_this_momentum {
                // Ignore the rest of the momentum phase.
            } else if self.is_overscrolled(*offset) {
                // Only the finger can reverse a stretch. A late tail of either sign must
                // neither drive it further out nor cancel the spring by crossing the edge.
                let inward = *vel != 0.0 && *vel * self.overscroll(*offset) < 0.0;
                if !inward {
                    *vel = 0.0;
                }
                *bounced_this_momentum = true;
            } else if self.bounds.contains(unclamped) {
                *offset = unclamped;
            } else {
                // We hit the edge while still inside it. Keep going out at the speed of the
                // momentum and let `step` bounce us back, so the bounce doesn't depend on when the
                // fingers lifted.
                *offset = self.clamp(unclamped);
                *vel = self.bounce_velocity(*offset, delta, dt);
                // Apply the first spring step now. Painting the edge for one frame and only then
                // stretching outward read as a flash at very high initial velocities.
                //
                // The forward step can carry the offset past the stretch ceiling. Clamping only the
                // position would leave a velocity that still belongs to the unclamped stretch, so
                // the spring would keep travelling outward for several frames; a clamped position
                // starts from rest instead.
                let edge = self.clamp(*offset);
                let overscroll = *offset - edge;
                let (next_overscroll, next_velocity) =
                    critically_damped_spring_step(overscroll, *vel, dt, RUBBER_BAND_TIME);
                let max_stretch = self.viewport_extent * TRACKPAD_MAX_STRETCH;
                let clamped = next_overscroll.clamp(-max_stretch, max_stretch);
                *offset = edge + clamped;
                *vel = if clamped == next_overscroll {
                    next_velocity
                } else {
                    0.0
                };
                *bounced_this_momentum = true;
            }
        } else if rubber_band {
            *offset = self.trackpad_drag(*offset, delta);
            *vel = 0.0;
        } else if self.style.rubber_band
            && self.is_overscrolled(*offset)
            && self.overscroll(*offset) * delta < 0.0
        {
            // A discrete wheel or unknown-source notch that interrupts an in-flight bounce
            // continues from the stretched position instead of snapping to the edge. Keep the
            // remaining overscroll for the spring; once the input crosses the edge, clamp the
            // rest like a normal wheel delta.
            let before = self.overscroll(*offset);
            let raw = *offset + delta;
            let after = self.overscroll(raw);
            *offset = if after != 0.0 && after.signum() == before.signum() {
                let max_stretch = self.viewport_extent * TRACKPAD_MAX_STRETCH;
                let edge = self.clamp(raw);
                edge + after.clamp(-max_stretch, max_stretch)
            } else {
                self.clamp(raw)
            };
            *vel = 0.0;
        } else {
            *offset = self.clamp(*offset + delta);
        }

        true
    }

    /// Pay the distance to the *new* edge one-to-one, even when reversing
    /// from a stretch at the other end. Only the excess is resisted.
    fn trackpad_drag(&self, offset: f32, delta: f32) -> f32 {
        let sign = delta.signum();
        let edge = if delta < 0.0 { self.bounds.min } else { self.bounds.max };
        let distance = (offset - edge) * sign;
        let excess = delta.abs() + distance.min(0.0);
        if excess <= 0.0 { return offset + delta; }
        let limit = self.viewport_extent * TRACKPAD_MAX_STRETCH;
        if limit <= 0.0 { return edge; }

        // Exact increment of D*s*x/(D+s*x). Integrating just the tangent
        // over each packet made one coalesced pull stretch much more than
        // the same displacement split over several frames. This form also
        // avoids reconstructing an unbounded raw x near the asymptote.
        let stretch = distance.clamp(0.0, limit);
        let remaining = 1.0 - stretch / limit;
        let step = TRACKPAD_RUBBER_BAND_SLOPE * excess * remaining;
        edge + sign * (stretch + remaining * step / (1.0 + step / limit))
    }

    /// The velocity of a bounce from `offset` when scrolling `delta` in `dt` seconds,
    /// limited so that we don't stretch past [`TRACKPAD_MAX_STRETCH`].
    fn bounce_velocity(&self, offset: f32, delta: f32, dt: f32) -> f32 {
        // A critically damped spring kicked with velocity `v` from rest peaks at `v · τ / e`:
        let room =
            (self.viewport_extent * TRACKPAD_MAX_STRETCH - self.overscroll(offset).abs()).max(0.0);
        let max_speed = room * core::f32::consts::E / RUBBER_BAND_TIME;
        let speed = if 0.0 < dt { delta.abs() / dt } else { 0.0 };
        speed.min(max_speed).copysign(delta)
    }
}

/// Apply a drag `delta` to `offset`, with rubber-band resistance outside of `bounds`.
///
/// Modeled after iOS: the content follows the finger with the given `slope` at the edge,
/// and the resistance grows as we get further out,
/// asymptotically approaching an overscroll of `viewport_extent`.
fn rubber_band_drag(
    mut offset: f32,
    mut delta: f32,
    bounds: Rangef,
    viewport_extent: f32,
    slope: f32,
) -> f32 {
    // Move freely while inside the bounds:
    if bounds.contains(offset) {
        let unclamped = offset + delta;
        offset = bounds.clamp(unclamped);
        delta = unclamped - offset;
    }
    if delta == 0.0 {
        return offset;
    }

    let edge = bounds.clamp(offset);
    let overscroll = offset - edge;

    // iOS: `overscroll(raw) = d · (1 − 1 / (slope · raw / d + 1))`, with `d = viewport_extent`.
    // Differentiating gives `d overscroll / d raw = slope · (1 − overscroll / d)²`,
    // which we integrate incrementally so we don't need to track the raw finger distance.
    let fraction = if 0.0 < viewport_extent {
        (overscroll.abs() / viewport_extent).min(1.0)
    } else {
        1.0
    };
    let factor = slope * (1.0 - fraction).powi(2);

    let new_overscroll = overscroll + delta * factor;

    if overscroll != 0.0 && new_overscroll.signum() != overscroll.signum() {
        // We dragged back past the edge into the valid range.
        // Spend the rest of the delta moving freely inside the bounds:
        let delta_to_reach_edge = -overscroll / factor;
        let remaining = delta - delta_to_reach_edge;
        bounds.clamp(edge + remaining)
    } else {
        edge + new_overscroll
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DT: f32 = 1.0 / 60.0;

    fn physics(rubber_band: bool) -> AxisPhysics {
        AxisPhysics {
            bounds: Rangef::new(0.0, 100.0),
            viewport_extent: 200.0,
            style: KineticScrollStyle {
                rubber_band,
                ..Default::default()
            },
        }
    }

    fn wheel(
        delta: f32,
        source: Option<MouseWheelSource>,
        can_chain_to_parent: bool,
    ) -> WheelScroll {
        WheelScroll {
            delta,
            source,
            can_chain_to_parent,
            dt: DT,
        }
    }

    /// Run `step` until it stops, returning the lowest offset seen.
    fn settle(p: &AxisPhysics, offset: &mut f32, vel: &mut f32) -> f32 {
        let mut min_offset = *offset;
        for _ in 0..1000 {
            if !p.step(offset, vel, DT, false) {
                return min_offset;
            }
            min_offset = min_offset.min(*offset);
        }
        panic!("Should settle eventually");
    }

    #[test]
    fn drag_resists_past_the_edge() {
        let p = physics(true);

        // At the edge, the content follows the finger with the given slope:
        let offset = p.drag(0.0, -10.0);
        assert!(
            (offset - -10.0 * TOUCH_RUBBER_BAND_SLOPE).abs() < 1e-4,
            "{offset}"
        );
        assert!(p.is_rubber_banding(offset));

        // Resistance grows the further out we go, and we never exceed the viewport:
        let mut offset = 0.0;
        let mut prev_step = f32::INFINITY;
        for _ in 0..1000 {
            let new_offset = p.drag(offset, -10.0);
            let step = offset - new_offset;
            assert!(0.0 <= step && step <= prev_step, "{step} > {prev_step}");
            prev_step = step;
            offset = new_offset;
        }
        assert!(
            -p.viewport_extent * TOUCH_MAX_STRETCH < offset
                && offset < -p.viewport_extent * TOUCH_MAX_STRETCH * 0.9,
            "{offset}"
        );

        // A delta that is partially inside is split: free up to the edge, resisted after.
        let offset = p.drag(5.0, -15.0);
        assert!(
            (offset - -10.0 * TOUCH_RUBBER_BAND_SLOPE).abs() < 1e-4,
            "{offset}"
        );
    }

    #[test]
    fn drag_back_into_bounds() {
        let p = physics(true);
        // Pull past the edge by 10 raw, then drag +20 raw back: the resistance eases us back
        // through the edge and the remainder moves freely inside the bounds.
        let overscrolled = p.drag(0.0, -10.0);
        let offset = p.drag(overscrolled, 20.0);
        assert!(offset > 0.0 && offset < 20.0, "{offset}");
    }

    #[test]
    fn step_coasts_and_stops() {
        let p = physics(true);
        let (mut offset, mut vel) = (10.0, 100.0);
        settle(&p, &mut offset, &mut vel);
        // Coast distance is `v₀ · decay_time`:
        let expected = 10.0 + 100.0 * p.style.decay_time;
        assert!((offset - expected).abs() < 1.0, "{offset}");
        assert_eq!(vel, 0.0);
    }

    #[test]
    fn a_deep_touch_pull_returns_without_snapping_to_the_trackpad_limit() {
        let p = physics(true);
        let mut x = p.drag(0.0, -p.viewport_extent * 3.0);
        let mut v = 0.0;
        let before = x;
        assert!(p.step(&mut x, &mut v, 1.0 / 120.0, false));
        assert!(before < x && x < before * 0.98);
        settle(&p, &mut x, &mut v);
        assert_eq!((x, v), (0.0, 0.0));
    }

    #[test]
    fn step_springs_back_without_overshoot() {
        let p = physics(true);
        let (mut offset, mut vel) = (-50.0, 0.0);
        let mut prev = offset;
        while p.step(&mut offset, &mut vel, DT, false) {
            assert!(prev <= offset && offset <= 0.0, "{prev} -> {offset}");
            prev = offset;
        }
        assert_eq!((offset, vel), (0.0, 0.0));
    }

    #[test]
    fn spring_is_frame_rate_independent() {
        let tau = 0.1;
        let (x0, v0) = (50.0, -200.0);

        let (mut x, mut v) = (x0, v0);
        for _ in 0..60 {
            (x, v) = critically_damped_spring_step(x, v, DT, tau);
        }
        let (x_coarse, v_coarse) = critically_damped_spring_step(x0, v0, 1.0, tau);

        assert!((x - x_coarse).abs() < 1e-3, "{x} vs {x_coarse}");
        assert!((v - v_coarse).abs() < 1e-2, "{v} vs {v_coarse}");
    }

    #[test]
    fn trackpad_chains_to_parent_when_at_the_edge_at_gesture_start() {
        let p = physics(true);
        let (mut offset, mut vel) = (0.0, 0.0);
        let mut bounced = false;
        let fingers = Some(MouseWheelSource::Trackpad);

        // At the edge with a parent: let the parent have it.
        assert!(!p.wheel(
            &mut offset,
            &mut vel,
            wheel(-10.0, fingers, true),
            &mut bounced
        ));
        assert_eq!(offset, 0.0);

        // But once we have scrolled, we own the gesture, and rubber-band past the edge:
        offset = 5.0;
        assert!(p.wheel(
            &mut offset,
            &mut vel,
            wheel(-10.0, fingers, true),
            &mut bounced
        ));
        assert!(offset < 0.0, "{offset}");
        assert!(p.wheel(
            &mut offset,
            &mut vel,
            wheel(-10.0, fingers, true),
            &mut bounced
        ));
    }

    #[test]
    fn momentum_bounces_once_then_is_ignored() {
        let p = physics(true);
        let (mut offset, mut vel) = (30.0, 0.0);
        let mut bounced = false;
        let momentum = Some(MouseWheelSource::Momentum);

        // Scrolls normally until the edge, where the excess becomes velocity:
        for _ in 0..3 {
            assert!(p.wheel(
                &mut offset,
                &mut vel,
                wheel(-10.0, momentum, false),
                &mut bounced
            ));
        }
        assert_eq!((offset, vel, bounced), (0.0, 0.0, false));
        assert!(p.wheel(
            &mut offset,
            &mut vel,
            wheel(-10.0, momentum, false),
            &mut bounced
        ));
        assert!(bounced);
        assert!(vel < 0.0, "{vel}");

        // Further momentum is swallowed without effect:
        let before = (offset, vel);
        assert!(p.wheel(
            &mut offset,
            &mut vel,
            wheel(-10.0, momentum, false),
            &mut bounced
        ));
        assert_eq!((offset, vel), before);

        // The spring bounces us out and back:
        let min_offset = settle(&p, &mut offset, &mut vel);
        assert!(min_offset < -5.0, "{min_offset}");
        assert_eq!((offset, vel), (0.0, 0.0));

        // A new finger gesture resets the bounce:
        assert!(p.wheel(
            &mut offset,
            &mut vel,
            wheel(-1.0, Some(MouseWheelSource::Trackpad), false),
            &mut bounced
        ));
        assert!(!bounced);
    }

    /// A momentum phase that follows a finger-driven overscroll hands over to the return spring.
    ///
    /// It must not kick the spring further out: the drag that produced the overscroll already
    /// expressed that finger motion, so counting the release too stretched the content away from
    /// the finger after it had stopped. The phase is still consumed exactly once, so the rest of
    /// the decaying tail cannot chain into the spring either.
    #[test]
    fn momentum_after_rubber_banding_hands_over_to_the_return_spring() {
        let p = physics(true);
        let mut bounced = false;

        // The fingers pulled us past the edge:
        let (mut offset, mut vel) = (-15.0, 0.0);

        let momentum = wheel(-30.0, Some(MouseWheelSource::Momentum), false);
        assert!(p.wheel(&mut offset, &mut vel, momentum, &mut bounced));
        assert!(bounced);
        assert_eq!(offset, -15.0, "the release stretched the content further out: {offset}");
        assert_eq!(vel, 0.0, "the release left an outward velocity: {vel}");

        // The rest of the momentum phase is swallowed.
        for _ in 0..5 {
            assert!(p.wheel(&mut offset, &mut vel, momentum, &mut bounced));
            assert_eq!((offset, vel), (-15.0, 0.0));
        }

        // The spring returns to the edge from exactly where the fingers left it.
        let mut prev = offset;
        while p.step(&mut offset, &mut vel, DT, false) {
            assert!(prev <= offset, "the return moved further out: {prev} -> {offset}");
            prev = offset;
        }
        assert_eq!((offset, vel), (0.0, 0.0));
    }

    /// A momentum tail arriving while the return spring is already moving inward must not reset
    /// that spring velocity to zero on every tail frame (which turned return into a slow crawl).
    #[test]
    fn momentum_tail_does_not_erase_inward_spring_velocity() {
        let p = physics(true);
        let (mut offset, mut vel) = (-30.0, 0.0);
        let mut bounced = false;

        // Run two spring steps to give the return spring an inward velocity.
        p.step(&mut offset, &mut vel, DT, false);
        p.step(&mut offset, &mut vel, DT, false);
        assert!(vel > 1.0, "expected inward spring velocity, got {vel}");
        let spring_vel = vel;
        let spring_offset = offset;

        // Outward momentum tail arrives while offset is still overscrolled.
        p.wheel(
            &mut offset,
            &mut vel,
            wheel(-20.0, Some(MouseWheelSource::Momentum), false),
            &mut bounced,
        );
        assert_eq!(offset, spring_offset);
        assert_eq!(vel, spring_vel, "momentum tail wiped out the return spring velocity");
        assert!(bounced);
    }

    #[test]
    fn spring_return_settles_on_the_edge_and_never_coasts_into_the_far_end() {
        for max_offset in [0.0, 250.0, 600.0, 20_000.0] {
            for initial_overscroll in [-95.0, -20.0, -2.0, 2.0, 40.0, 110.0] {
                for initial_vel in [-3000.0, -500.0, 0.0, 500.0, 3000.0] {
                    let p = AxisPhysics {
                        bounds: Rangef::new(0.0, max_offset),
                        viewport_extent: 700.0,
                        style: KineticScrollStyle::default(),
                    };
                    let expected_edge = if initial_overscroll < 0.0 { 0.0 } else { max_offset };
                    let mut offset = expected_edge + initial_overscroll;
                    let mut vel = initial_vel;
                    let ceiling = p.viewport_extent * TRACKPAD_MAX_STRETCH;
                    for _ in 0..240 {
                        p.step(&mut offset, &mut vel, DT, false);
                        assert!(
                            offset >= -ceiling - 0.01 && offset <= max_offset + ceiling + 0.01,
                            "return left stretch ceiling: offset={offset} in 0..={max_offset}"
                        );
                        if offset >= 0.0 && offset <= max_offset {
                            // Inside the valid range, a rubber-band return must not keep coasting.
                            assert_eq!(vel, 0.0, "coasting velocity inside bounds during return");
                        }
                    }
                    assert_eq!((offset, vel), (expected_edge, 0.0), "return must settle on its own edge");
                }
            }
        }
    }

    #[test]
    fn a_spring_rounding_onto_a_distant_edge_cannot_coast_back_into_the_log() {
        let end = 1_000_000.0;
        let p = AxisPhysics { bounds: Rangef::new(0.0, end), ..physics(true) };
        // The next step still has a tiny positive displacement in spring space, but
        // adding the large document offset rounds it away while velocity is nonzero.
        // Choose v0 from x(t) = (1 + (v0 + w)t) exp(-wt), not a particular
        // tuning of the spring. The residual must be positive but sub-ULP.
        let mut offset = end + 1.0;
        let mut vel = 1.0 - DT.recip() - RUBBER_BAND_TIME.recip();
        let (residual, _) = critically_damped_spring_step(1.0, vel, DT, RUBBER_BAND_TIME);
        assert!(residual > 0.0 && end + residual == end);
        for _ in 0..2 {
            assert!(!p.step(&mut offset, &mut vel, DT, false));
            assert_eq!((offset, vel), (end, 0.0));
        }
    }

    #[test]
    fn trackpad_stretch_does_not_depend_on_os_packet_grouping() {
        let p = physics(true);
        for sign in [-1.0, 1.0] {
            let edge = if sign < 0.0 { p.bounds.min } else { p.bounds.max };
            for distance in [15.0, 100.0, 600.0, 3000.0] {
                let run = |steps: u32| {
                    let (mut offset, mut vel, mut bounced) = (edge - sign * 8.0, 0.0, false);
                    for _ in 0..steps {
                        p.wheel(&mut offset, &mut vel, wheel(sign * (8.0 + distance) / steps as f32,
                            Some(MouseWheelSource::Trackpad), false), &mut bounced);
                    }
                    offset
                };
                let whole = run(1);
                for steps in [2, 4, 8, 16, 32, 64] {
                    let split = run(steps);
                    assert!((split - whole).abs() < 0.001, "{distance} / {steps}: {split} vs {whole}");
                }
            }
        }
    }

    #[test]
    fn trackpad_batches_cannot_punch_through_either_stretch_limit() {
        let p = physics(true);
        let limit = p.viewport_extent * TRACKPAD_MAX_STRETCH;
        for sign in [-1.0, 1.0] {
            let mut offset = if sign < 0.0 { p.bounds.min } else { p.bounds.max };
            let (mut vel, mut bounced) = (0.0, false);
            for delta in [sign * 100_000.0, -sign * 100_000.0] {
                p.wheel(&mut offset, &mut vel, wheel(delta, Some(MouseWheelSource::Trackpad), false), &mut bounced);
                assert!(p.overscroll(offset).abs() <= limit + 0.001, "{offset}");
            }
        }
    }

    #[test]
    fn trackpad_bounce_ignores_reversed_tail_but_not_fingers() {
        let p = physics(true);
        for (edge, sign) in [(p.bounds.min, -1.0), (p.bounds.max, 1.0)] {
            let (mut offset, mut vel, mut bounced) = (edge + sign * 20.0, -sign * 10.0, false);
            for delta in [-sign * 25.0, -sign * 1_000.0] {
                assert!(p.wheel(&mut offset, &mut vel, wheel(delta, Some(MouseWheelSource::Momentum), false), &mut bounced));
                assert_eq!((offset, vel), (edge + sign * 20.0, -sign * 10.0));
            }
            p.wheel(&mut offset, &mut vel, wheel(-sign * 25.0, Some(MouseWheelSource::Trackpad), false), &mut bounced);
            assert_eq!((offset, vel, bounced), (edge - sign * 5.0, 0.0, false));
        }
    }

    #[test]
    fn rubber_band_amplitude_is_half_the_reference() {
        let p = physics(true);
        assert!((TOUCH_RUBBER_BAND_SLOPE - 0.275).abs() < 1e-6);
        assert!((TOUCH_MAX_STRETCH - 0.5).abs() < 1e-6);
        assert!((TRACKPAD_RUBBER_BAND_SLOPE - 0.15).abs() < 1e-6);
        assert!((TRACKPAD_MAX_STRETCH - 1.0 / 6.0).abs() < 1e-6);

        let touch = p.drag(0.0, -10.0);
        assert!((touch + 10.0 * 0.275).abs() < 1e-4, "{touch}");

        let (mut offset, mut vel) = (0.0, 0.0);
        let mut bounced = false;
        assert!(p.wheel(
            &mut offset,
            &mut vel,
            wheel(-10.0, Some(MouseWheelSource::Trackpad), false),
            &mut bounced
        ));
        let reference_limit = p.viewport_extent / 3.0;
        let reference = 10.0 * 0.3 / (1.0 + 10.0 * 0.3 / reference_limit);
        assert!((offset + reference * 0.5).abs() < 1e-4, "{offset}");
        for _ in 0..4000 {
            p.wheel(
                &mut offset,
                &mut vel,
                wheel(-100.0, Some(MouseWheelSource::Trackpad), false),
                &mut bounced,
            );
        }
        let limit = p.viewport_extent * TRACKPAD_MAX_STRETCH;
        assert!(
            offset > -limit - 1e-3 && offset < -limit * 0.9,
            "the trackpad pull must approach the halved ceiling {limit}: {offset}"
        );
    }

    #[test]
    fn a_wheel_notch_during_a_bounce_continues_from_the_stretched_offset() {
        let p = physics(true);
        let (mut offset, mut vel) = (130.0, 60.0);
        let mut bounced = false;
        assert!(p.wheel(
            &mut offset,
            &mut vel,
            wheel(-10.0, Some(MouseWheelSource::Wheel), false),
            &mut bounced
        ));
        assert_eq!(offset, 120.0, "the notch continues from the overscroll instead of snapping");
        assert_eq!(vel, 0.0);
        assert!(p.is_rubber_banding(offset));

        assert!(p.wheel(
            &mut offset,
            &mut vel,
            wheel(-30.0, Some(MouseWheelSource::Wheel), false),
            &mut bounced
        ));
        assert_eq!(offset, 90.0);
        assert!(!p.is_rubber_banding(offset));

        offset = 130.0;
        assert!(p.wheel(
            &mut offset,
            &mut vel,
            wheel(-1000.0, Some(MouseWheelSource::Wheel), false),
            &mut bounced
        ));
        assert_eq!(offset, 0.0, "a big notch still clamps at the opposite bound");
    }

    #[test]
    fn a_very_fast_momentum_bounce_does_not_paint_the_edge_first() {
        let p = physics(true);
        let (mut offset, mut vel) = (40.0, 0.0);
        let mut bounced = false;
        assert!(p.wheel(
            &mut offset,
            &mut vel,
            wheel(-100_000.0, Some(MouseWheelSource::Momentum), false),
            &mut bounced,
        ));
        assert!(bounced);
        assert!(
            offset < 0.0,
            "the first frame must already show the stretch, not the edge: {offset}"
        );
        let limit = p.viewport_extent * TRACKPAD_MAX_STRETCH;
        assert!(offset >= -limit - 1e-3, "overscroll exceeded the ceiling: {offset}");
        assert!(vel < 0.0);
        let deepest = settle(&p, &mut offset, &mut vel);
        assert!(deepest < -5.0, "the fast flick still bounces: {deepest}");
        assert_eq!((offset, vel), (0.0, 0.0));
    }

    /// The coast that follows a release must not push the content further past an edge the
    /// fingers already reached.
    ///
    /// A pull past the top leaves the offset stretched; when the fingers lift, the gesture's
    /// release velocity used to be fed into the spring as an outward kick, so the content kept
    /// travelling away from the finger after it stopped and settled about twice as far out. A
    /// burst of quick pulls therefore pumped the offset further out each time and shivered around
    /// it instead of returning to the edge.
    #[test]
    fn a_release_past_the_edge_does_not_push_further_out() {
        let p = physics(true);
        let fingers = Some(MouseWheelSource::Trackpad);
        let coast = Some(MouseWheelSource::Momentum);
        let (mut offset, mut vel) = (0.0, 0.0);
        let mut bounced = false;

        // The fingers drag past the top, well short of the ceiling, so there is room for a release
        // kick to show up if one is applied. The slope is initial, not constant.
        p.wheel(&mut offset, &mut vel, wheel(-100.0, fingers, false), &mut bounced);
        let dragged = offset;
        assert!(
            (dragged + 15.0 / (1.0 + 15.0 / (p.viewport_extent / 6.0))).abs() < 0.01,
            "unexpected drag depth: {dragged}"
        );

        // Release: the gesture's coast keeps arriving for a while. None of it may move the offset
        // further out, because the drag already expressed that finger motion; between the release
        // frames the return spring is free to pull it back in.
        let mut deepest = dragged;
        for _ in 0..40 {
            let before = offset;
            p.wheel(&mut offset, &mut vel, wheel(-40.0, coast, false), &mut bounced);
            assert!(
                offset >= before - 0.01,
                "a release frame pushed the offset from {before} further out to {offset}"
            );
            // A negative velocity at the top edge is motion further out. The release must not
            // leave one; any velocity present belongs to the return spring pulling inward.
            assert!(
                vel >= -0.01,
                "a release frame left an outward velocity: {vel}"
            );
            deepest = deepest.min(offset);
            if !p.step(&mut offset, &mut vel, DT, false) {
                break;
            }
            deepest = deepest.min(offset);
        }
        assert!(
            deepest >= dragged - 1.0,
            "the release coast stretched the content from {dragged} out to {deepest}"
        );
        assert_eq!((offset, vel), (0.0, 0.0), "the spring did not return to the edge");
    }

    #[test]
    fn an_outward_wheel_notch_does_not_snap_a_bounced_offset_back() {
        let p = physics(true);
        let (mut offset, mut vel) = (-15.0, -80.0);
        let mut bounced = false;
        assert!(!p.wheel(
            &mut offset,
            &mut vel,
            wheel(-100.0, Some(MouseWheelSource::Wheel), false),
            &mut bounced,
        ));
        assert_eq!(offset, -15.0);
        assert_eq!(vel, -80.0);
    }

    /// A flick into the top edge must never stretch further than the rubber-band ceiling, and once
    /// the input stops the offset must move monotonically back to the edge.
    ///
    /// This reproduces the reported twitch: rapid pulls at the top pushed the offset roughly twice
    /// as far as the ceiling and the direction alternated every frame, which reads as a shiver and
    /// leaves the viewport parked off-edge.
    #[test]
    fn a_flick_into_the_edge_never_exceeds_the_ceiling_and_returns_monotonically() {
        let p = physics(true);
        let ceiling = p.viewport_extent * TRACKPAD_MAX_STRETCH;
        let (mut offset, mut vel) = (0.0, 0.0);
        let mut bounced = false;

        // One coalesced frame delta, like a fast flick: the whole gesture in a single event.
        let mut worst = 0.0_f32;
        for _ in 0..6 {
            p.wheel(
                &mut offset,
                &mut vel,
                wheel(-120.0, Some(MouseWheelSource::Trackpad), false),
                &mut bounced,
            );
            let deepest = {
                let mut probe = offset;
                let mut probe_vel = vel;
                for _ in 0..200 {
                    if !p.step(&mut probe, &mut probe_vel, DT, false) {
                        break;
                    }
                    worst = worst.max(-probe);
                }
                worst = worst.max(-offset);
                offset
            };
            assert!(
                -deepest <= ceiling + 0.5,
                "the flick stretched {deepest} past the {ceiling} ceiling"
            );
            // Let the spring settle before the next flick, as a real burst does between pulls.
            for _ in 0..200 {
                if p.step(&mut offset, &mut vel, DT, false) {
                    assert!(-offset <= ceiling + 0.5, "settling exceeded the ceiling: {offset}");
                } else {
                    break;
                }
            }
        }
        assert!(worst <= ceiling + 0.5, "worst stretch {worst} > ceiling {ceiling}");
        assert_eq!((offset, vel), (0.0, 0.0));
    }
}
