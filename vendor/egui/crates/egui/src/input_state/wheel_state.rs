use std::collections::VecDeque;

use emath::{Rect, Vec2, vec2};

use crate::{
    Event, InputOptions, Modifiers, MouseWheelSource, MouseWheelUnit, TouchPhase,
    scroll_kinematics::{coast_is_finished, integrate_exponential_decay, remaining_coast_distance},
    style::KineticScrollStyle,
};

/// If there has been no scroll event for this many seconds, a scroll *gesture* is over.
///
/// Only used for a phase-less gesture that already had a [`TouchPhase::Start`]: its phases are
/// missing, so a timer is the safety net. Phase-less point streams infer their release sooner
/// (see [`RELEASE_IDLE_SECONDS`]).
const SCROLL_ACTION_TIMEOUT: f64 = 0.150;

/// Like [`SCROLL_ACTION_TIMEOUT`], but for fingers resting on a trackpad mid-gesture, which can
/// produce no events at all. Where phases are reliable, [`TouchPhase::End`] ends the action.
const RESTING_FINGER_TIMEOUT: f64 = 1.0;

/// How long a continuous point stream with no phases must be quiet before it is considered
/// released.
///
/// Windows precision-touchpad pan gestures are converted by `DefWindowProc` into plain
/// `WM_MOUSEWHEEL` messages, so without a chronicle from the backend there is no End phase to
/// wait for. The value is a little above one 30 Hz period: lower than that would turn every
/// frame-shaped pause into inertia; higher would visibly postpone a real flick's coast. When
/// phases *are* available (the winit touchpad path now supplies them), this timer is not used.
const RELEASE_IDLE_SECONDS: f64 = 0.040;

/// Upper bound on the tiny sample ring. The time window normally evicts entries much sooner.
const MAX_VELOCITY_SAMPLES: usize = 32;

/// The release rate of discrete wheel notches: 90 % of a notch is released in 0.1 s.
///
/// A detent has no finger velocity, so it is deliberately animated with this fixed curve instead
/// of entering the inertial model. Continuous point gestures never use it.
const WHEEL_NOTCH_SETTLE: f32 = 0.90;
const WHEEL_NOTCH_SECONDS: f32 = 0.1;

/// The current state of scrolling.
///
/// There are two important types of scroll input devices:
/// * Discrete scroll wheels, whose notches are smoothed out over time.
/// * Smooth scroll input from a trackpad, whose point deltas are continuous motion. A trackpad
///   gesture can coast after its release, either because the OS supplies a momentum phase or
///   because we continue it with the same kinetic law the touch-screen drag uses.
///
/// In every case we are "scrolling" until no more motion is expected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not scrolling.
    Static,

    /// Discrete wheel notches are being released over the following frames.
    Smoothing,

    /// A continuous gesture is active: fingers on a trackpad, or the OS continuing one.
    InTouch,

    /// An inertial tail we generated is still moving the content.
    Coasting,
}

/// A finger/OS gesture that may still deliver continuous motion.
#[derive(Clone, Debug)]
struct Gesture {
    /// What is driving the gesture. Used to decide whether a release should coast.
    source: MouseWheelSource,

    /// A [`TouchPhase::Start`] was seen. The gesture ends on [`TouchPhase::End`], not on a timer,
    /// unless the safety timeout fires.
    has_phases: bool,

    /// A [`TouchPhase::End`] was seen. The gesture is closed at the end of this displayed frame so
    /// that this frame's deltas can contribute to the release velocity.
    ended: bool,

    /// Modifiers latched a zoom gesture. Zooming never turns into scrolling inertia.
    zoom: bool,
}

impl Gesture {
    fn fingers(&self) -> bool {
        matches!(self.source, MouseWheelSource::Trackpad | MouseWheelSource::NativeTrackpad)
    }

    fn timeout(&self) -> f64 {
        if !self.has_phases {
            RELEASE_IDLE_SECONDS
        } else if self.fingers() {
            RESTING_FINGER_TIMEOUT
        } else {
            SCROLL_ACTION_TIMEOUT
        }
    }
}

/// One finger packet. Never average across a reversal, even within one paint.
#[derive(Clone, Debug)]
struct VelocitySample {
    time: f64,
    delta: Vec2,
}

/// Keeps track of wheel (scroll) input.
#[derive(Clone, Debug)]
pub struct WheelState {
    /// What drove the latest scroll event: a wheel, fingers on a trackpad, OS momentum…
    pub source: MouseWheelSource,

    /// The modifiers at the start of the scroll.
    pub modifiers: Modifiers,

    /// Time of the last scroll event.
    pub last_wheel_event: f64,

    /// Time of the last update. Egui may run several UI passes for one displayed frame;
    /// the smoothing tail and kinetic clock must advance only once for that displayed frame.
    last_update_time: f64,

    /// Detents received since the last paint have not aged with the previous tail.
    fresh_notches: Vec2,

    /// Discrete wheel notches still to be released.
    pub unprocessed_wheel_delta: Vec2,

    /// How many points the content should move this frame.
    ///
    /// A positive X-value indicates the content is being moved right,
    /// as when swiping right on a touch-screen or track-pad with natural scrolling.
    ///
    /// A positive Y-value indicates the content is being moved down,
    /// as when swiping down on a touch-screen or track-pad with natural scrolling.
    ///
    /// [`crate::ScrollArea`] will both read and write to this field, so that
    /// at the end of the frame this will be zero if a scroll-area consumed the delta.
    pub smooth_wheel_delta: Vec2,

    /// The continuous gesture currently being followed, if any.
    gesture: Option<Gesture>,

    /// The current velocity of an inertial tail we own, in content points per second.
    coast_velocity: Vec2,

    /// True when that tail was started by an explicit `End` rather than by an inferred release.
    ///
    /// Movement that follows such an End is treated as OS momentum; it replaces our tail instead
    /// of being fed into a second one.
    coast_from_end: bool,

    /// OS motion that shared a batch with the final finger packet. It belongs
    /// to the next frame, with momentum physics, not to this frame's drag.
    pending_momentum: Vec2,
    /// Last physical direction on each axis. Inertia can continue it, not reverse it.
    direction: Option<Vec2>,
    /// Direct path for non-linear edge physics. Net displacement alone is
    /// insufficient when the finger crossed an edge and reversed in one paint.
    pub(super) steps: Vec<Vec2>,
    pub(super) absorbed: bool,
    /// The last finger movement shared its displayed frame with End. Its coast starts next frame.
    released_trackpad_delta: bool,

    /// Recent continuous motion, used to estimate the velocity at release.
    velocity_samples: VecDeque<VelocitySample>,
}

impl Default for WheelState {
    fn default() -> Self {
        Self {
            source: MouseWheelSource::Unknown,
            modifiers: Default::default(),
            last_wheel_event: f64::NEG_INFINITY,
            last_update_time: f64::NEG_INFINITY,
            fresh_notches: Vec2::ZERO,
            unprocessed_wheel_delta: Vec2::ZERO,
            smooth_wheel_delta: Vec2::ZERO,
            gesture: None,
            coast_velocity: Vec2::ZERO,
            coast_from_end: false,
            pending_momentum: Vec2::ZERO,
            direction: None,
            steps: Vec::new(),
            absorbed: false,
            released_trackpad_delta: false,
            velocity_samples: VecDeque::new(),
        }
    }
}

impl WheelState {
    pub(super) fn begin_frame(&mut self, time: f64) {
        self.steps.clear();
        self.absorbed = false;
        self.released_trackpad_delta = false;
        self.smooth_wheel_delta = Vec2::ZERO;
        if time > self.last_update_time {
            let pending = std::mem::take(&mut self.pending_momentum);
            if time - self.last_wheel_event < RELEASE_IDLE_SECONDS {
                self.smooth_wheel_delta = pending;
            }
        }
    }

    pub(super) fn cancel(&mut self) {
        self.gesture = None;
        self.cancel_coast();
        self.direction = Some(Vec2::ZERO);
        self.modifiers = Modifiers::NONE;
        self.steps.clear();
        self.velocity_samples.clear();
        self.smooth_wheel_delta = Vec2::ZERO;
        self.released_trackpad_delta = false;
        self.fresh_notches = Vec2::ZERO;
        self.unprocessed_wheel_delta = Vec2::ZERO;
        self.pending_momentum = Vec2::ZERO;
    }

    fn start_gesture(&mut self, source: MouseWheelSource, modifiers: Modifiers, has_phases: bool) {
        if source == MouseWheelSource::Momentum {
            self.cancel_coast();
            self.velocity_samples.clear();
            self.smooth_wheel_delta = Vec2::ZERO;
        } else {
            self.cancel();
        }
        self.gesture = Some(Gesture { source, has_phases, ended: false, zoom: false });
        self.modifiers = modifiers;
    }

    pub(super) fn on_wheel_event(
        &mut self,
        viewport_rect: Rect,
        options: &InputOptions,
        now: f64,
        event: &Event,
    ) {
        let Event::MouseWheel { time, unit, delta, phase, source, modifiers: latest_modifiers } = *event else {
            return;
        };
        if !delta.is_finite() {
            return;
        }
        let time = time.filter(|t| t.is_finite() && *t <= now).unwrap_or(now);
        self.finish_stale_gesture(time);
        if phase == TouchPhase::Move && source == MouseWheelSource::Momentum {
            let contact = self.gesture.as_ref().filter(|g| g.source != MouseWheelSource::Momentum);
            if contact.is_some_and(|g| !g.ended || g.zoom) {
                return;
            }
            let mut motion = self.map_delta(options, viewport_rect, unit, delta);
            if let Some(direction) = self.direction {
                for d in 0..2 {
                    if motion[d] * direction[d] <= 0.0 {
                        motion[d] = 0.0;
                    }
                }
            }
            if motion == Vec2::ZERO {
                return;
            }
            if contact.is_some() {
                self.pending_momentum += motion;
                return;
            }
            if self.gesture.is_none() {
                self.start_gesture(source, self.modifiers, false);
            }
            self.last_wheel_event = time;
            self.source = source;
            self.smooth_wheel_delta += motion;
            return;
        }
        if phase == TouchPhase::End && self.gesture.as_ref().is_none_or(|g| g.source != source) {
            return;
        }
        self.last_wheel_event = time;
        self.source = source;

        match phase {
            TouchPhase::Start => self.start_gesture(source, latest_modifiers, true),
            TouchPhase::Move => {
                let point = matches!(unit, MouseWheelUnit::Point);
                let continuing = self.gesture.as_ref().is_some_and(|g| !g.ended && g.source == source);
                if continuing {
                    self.modifiers |= latest_modifiers;
                } else if point && matches!(source, MouseWheelSource::Trackpad | MouseWheelSource::NativeTrackpad) {
                    // An untagged continuation in the direction of a released coast is OS momentum.
                    let tail = source == MouseWheelSource::Trackpad
                        && self.coast_from_end && self.coast_velocity.dot(delta) > 0.0;
                    if tail {
                        self.start_gesture(MouseWheelSource::Momentum, self.modifiers, false);
                    } else {
                        self.start_gesture(source, latest_modifiers, false);
                    }
                } else {
                    // A detent takes ownership from a touch or glide. A modifier change
                    // must not reinterpret an old scroll tail as zoom (or vice versa).
                    if self.gesture.is_some() || self.coast_velocity != Vec2::ZERO
                        || self.modifiers != latest_modifiers
                    {
                        self.cancel();
                    }
                    self.direction = Some(Vec2::ZERO);
                    self.modifiers = latest_modifiers;
                }

                let delta = self.map_delta(options, viewport_rect, unit, delta);
                if let Some(gesture) = self.gesture.as_mut()
                    && (point || gesture.fingers() || gesture.source == MouseWheelSource::Unknown)
                {
                    self.smooth_wheel_delta += delta;
                    gesture.zoom = self.modifiers.matches_any(options.zoom_modifier);
                    if gesture.fingers() && !gesture.zoom && delta != Vec2::ZERO {
                        let direction = self.direction.get_or_insert(Vec2::ZERO);
                        for d in 0..2 {
                            if delta[d] != 0.0 {
                                direction[d] = delta[d];
                            }
                        }
                        self.steps.push(delta);
                    }
                    if matches!(gesture.source, MouseWheelSource::Trackpad | MouseWheelSource::Unknown) && delta != Vec2::ZERO {
                        if self.velocity_samples.len() == MAX_VELOCITY_SAMPLES {
                            self.velocity_samples.pop_front();
                        }
                        self.velocity_samples.push_back(VelocitySample { time, delta });
                    }
                } else {
                    // A detent has no finger velocity. Release it over a few frames; it never
                    // enters the inertial tail.
                    self.steps.push(delta);
                    self.fresh_notches += delta;
                }
            }

            TouchPhase::End => {
                if let Some(gesture) = &mut self.gesture {
                    gesture.ended = true;
                }
            }
            TouchPhase::Cancel => self.cancel(),
        }
    }

    fn map_delta(&self, options: &InputOptions, viewport: Rect, unit: MouseWheelUnit, delta: Vec2) -> Vec2 {
        let delta = match unit {
            MouseWheelUnit::Point => delta,
            MouseWheelUnit::Line => options.line_scroll_speed * delta,
            MouseWheelUnit::Page => viewport.height() * delta,
        };
        match (
            self.modifiers.matches_any(options.horizontal_scroll_modifier),
            self.modifiers.matches_any(options.vertical_scroll_modifier),
        ) {
            (true, false) => vec2(delta.x + delta.y, 0.0),
            (false, true) => vec2(0.0, delta.x + delta.y),
            _ => delta,
        }
    }

    /// Close a gesture whose End never arrived before a new input arrives.
    ///
    /// This deliberately does not start a coast: a gesture that was left behind while the app was
    /// idle has already lost its timing, and the new input is taking over.
    fn finish_stale_gesture(&mut self, time: f64) {
        let Some(gesture) = self.gesture.as_ref() else {
            return;
        };
        if time - self.last_wheel_event > gesture.timeout() {
            self.gesture = None;
            self.velocity_samples.clear();
        }
    }

    /// Decide, at the end of a displayed frame, whether an active gesture has been released.
    ///
    /// Returns `true` if a coast was started, so this frame must not advance it yet.
    fn release_gesture(&mut self, time: f64, allow_coast: bool, period: f32) -> bool {
        let Some(gesture) = self.gesture.take() else {
            return false;
        };

        let style = KineticScrollStyle::default();
        let mut started = false;
        if allow_coast
            && !gesture.zoom
            && matches!(
                gesture.source,
                MouseWheelSource::Trackpad | MouseWheelSource::Unknown
            )
        {
            let velocity = self.release_velocity(time, period);
            if !coast_is_finished(velocity.x, style.decay_time, style.stop_distance)
                || !coast_is_finished(velocity.y, style.decay_time, style.stop_distance)
            {
                self.coast_velocity = velocity;
                self.coast_from_end = gesture.ended;
                started = velocity != Vec2::ZERO;
            }
        }

        if gesture.zoom {
            self.direction = Some(Vec2::ZERO);
        }
        // Momentum inherits the finger's axis. A new gesture or wheel takes fresh modifiers.
        self.velocity_samples.clear();
        started
    }

    fn release_velocity(&self, time: f64, period: f32) -> Vec2 {
        // Backends may deliver a batch stamped with one instant. Count the
        // nominal interval once, never use time since an idle repaint.
        let mut previous = None;
        let packets = self.velocity_samples.iter().map(|sample| {
            let start = previous
                .replace(sample.time)
                .filter(|t| sample.time - t >= 1.0 / 240.0)
                .unwrap_or(sample.time - f64::from(period));
            (start, sample.time, sample.delta)
        });
        crate::scroll_kinematics::fling_velocity(time, packets)
    }

    // Only free motion after leaving the rubber band can contribute to a
    // *synthetic* flick. A release in this batch may already have sampled it.
    pub(super) fn forget_edge_velocity(&mut self, axis: usize, both: bool) {
        if both {
            self.velocity_samples.clear();
        } else {
            for sample in &mut self.velocity_samples {
                sample.delta[axis] = 0.0;
            }
        }
        self.stop_axis(axis, both);
    }

    // After an edge impact the area's spring owns the movement. Don't schedule
    // frames for a discarded tail or let it migrate to another hovered area.
    pub(super) fn absorb_coast(&mut self, axis: usize, both: bool) {
        self.absorbed |= both || self.smooth_wheel_delta[1 - axis] == 0.0;
        self.stop_axis(axis, both);
    }

    pub(super) fn stop_at_limit(&mut self, axis: usize) {
        self.unprocessed_wheel_delta[axis] = 0.0;
        if self.scroll_source() == Some(MouseWheelSource::Momentum) {
            self.absorb_coast(axis, false);
        } else {
            self.forget_edge_velocity(axis, false);
        }
    }

    fn stop_axis(&mut self, axis: usize, both: bool) {
        self.coast_velocity[axis] = 0.0;
        if both || self.coast_velocity == Vec2::ZERO {
            self.cancel_coast();
        }
    }

    fn cancel_coast(&mut self) {
        self.coast_velocity = Vec2::ZERO;
        self.coast_from_end = false;
    }

    pub fn after_events(&mut self, time: f64, dt: f32) {
        if time <= self.last_update_time {
            // A replay pass of the same displayed frame. The queue, velocity and coast clocks
            // belong to the displayed frame, not to the number of times egui laid the UI out.
            return;
        }
        // Physics time must be real elapsed wall time. `stable_dt` falls back to `predicted_dt`
        // after any frame that did not request an immediate repaint (hold frames, idle gaps, VRR),
        // which would make coast/notch integration run slower or faster than real time.
        let elapsed_dt = if self.last_update_time.is_finite() {
            ((time - self.last_update_time) as f32).clamp(0.0, 0.1)
        } else {
            dt.clamp(0.0, 0.1)
        };
        self.last_update_time = time;

        self.released_trackpad_delta = !self.steps.is_empty()
            && self.gesture.as_ref().is_some_and(|g| g.ended && !g.zoom && g.fingers());

        let style = KineticScrollStyle::default();
        let mut started_coast = false;
        if self.pending_momentum != Vec2::ZERO {
            // The OS has taken over. Keep this pass direct and deliver the tail
            // once next frame, unless a fresh contact cancels it first.
            let motion = std::mem::take(&mut self.pending_momentum);
            let direct = self.smooth_wheel_delta;
            self.start_gesture(MouseWheelSource::Momentum, self.modifiers, false);
            if self.released_trackpad_delta {
                self.smooth_wheel_delta = direct;
                self.pending_momentum = motion;
            } else {
                self.smooth_wheel_delta = motion;
            }
        } else if let Some(gesture) = self.gesture.as_ref() {
            let elapsed = time - self.last_wheel_event;
            if gesture.ended || elapsed >= gesture.timeout() {
                let release = gesture.ended || !gesture.has_phases;
                started_coast = self.release_gesture(time, release, dt);
            }
        }

        if self.fresh_notches != Vec2::ZERO || self.unprocessed_wheel_delta != Vec2::ZERO {
            let fraction = |dt| crate::emath::exponential_smooth_factor(WHEEL_NOTCH_SETTLE, WHEEL_NOTCH_SECONDS, dt);
            let fresh = std::mem::take(&mut self.fresh_notches);
            let mut applied = Vec2::ZERO;
            if fresh != Vec2::ZERO {
                applied += fresh * fraction(dt);
            }
            if self.unprocessed_wheel_delta != Vec2::ZERO {
                applied += self.unprocessed_wheel_delta * fraction(elapsed_dt);
            }
            self.smooth_wheel_delta += applied;
            self.unprocessed_wheel_delta += fresh - applied;
            for d in 0..2 {
                if self.unprocessed_wheel_delta[d].abs() < 0.02 {
                    self.unprocessed_wheel_delta[d] = 0.0;
                }
            }
        }

        if self.coast_velocity != Vec2::ZERO && !started_coast {
            for d in 0..2 {
                if coast_is_finished(self.coast_velocity[d], style.decay_time, style.stop_distance)
                {
                    self.coast_velocity[d] = 0.0;
                } else {
                    self.smooth_wheel_delta[d] += integrate_exponential_decay(
                        &mut self.coast_velocity[d],
                        elapsed_dt,
                        style.decay_time,
                    );
                }
            }
            if self.coast_velocity == Vec2::ZERO {
                self.coast_from_end = false;
            }
        }
    }

    fn status(&self) -> Status {
        if self.gesture.is_some() {
            Status::InTouch
        } else if self.coast_velocity != Vec2::ZERO {
            Status::Coasting
        } else if self.fresh_notches != Vec2::ZERO || self.unprocessed_wheel_delta != Vec2::ZERO {
            Status::Smoothing
        } else {
            Status::Static
        }
    }

    /// True if there is an active scroll action that might scroll more when using [`Self::smooth_wheel_delta`].
    pub fn is_scrolling(&self) -> bool {
        self.status() != Status::Static
    }

    /// What is driving the current scroll.
    ///
    /// While our own inertial tail is moving the content, this reports
    /// [`MouseWheelSource::Momentum`] so scroll areas use their momentum behaviour (for example,
    /// bouncing off an edge once). That is the same role the OS momentum phase plays on platforms
    /// that provide one.
    pub fn scroll_source(&self) -> Option<MouseWheelSource> {
        // `status` already describes the next frame's motion, not the last direct delta.
        if self.released_trackpad_delta {
            return Some(MouseWheelSource::Trackpad);
        }
        match self.status() {
            Status::Static => None,
            Status::Smoothing => Some(self.source),
            Status::Coasting => Some(MouseWheelSource::Momentum),
            Status::InTouch => self.gesture.as_ref().map(|g| {
                if g.fingers() { MouseWheelSource::Trackpad } else { g.source }
            }),
        }
    }

    /// The complete delta the current gesture will still deliver, including detent tails and the
    /// distance of an inertial tail that is already underway.
    pub fn wheel_intent_delta(&self) -> Vec2 {
        let style = KineticScrollStyle::default();
        self.smooth_wheel_delta
            + self.fresh_notches
            + self.unprocessed_wheel_delta
            + vec2(
                remaining_coast_distance(self.coast_velocity.x, style.decay_time),
                remaining_coast_distance(self.coast_velocity.y, style.decay_time),
            )
    }

    /// Does the next frame need to happen immediately to keep moving?
    pub fn wants_immediate_repaint(&self) -> bool {
        // Let the spring take over even when the final finger delta was too small to coast.
        self.released_trackpad_delta
            || self.fresh_notches != Vec2::ZERO
            || self.unprocessed_wheel_delta != Vec2::ZERO
            || self.coast_velocity != Vec2::ZERO
    }

    /// When must the next frame run for an idle gesture even if no more input arrives? For a
    /// phase-less gesture, its quiet-time release; for a phased gesture, its resting-finger
    /// safety timeout so a lost `TouchPhase::End` can never pin `InTouch` (and overscroll hold)
    /// forever in a reactive `ControlFlow::Wait` loop.
    pub fn next_wake_after(&self, time: f64) -> Option<std::time::Duration> {
        let gesture = self.gesture.as_ref()?;
        let remaining = (self.last_wheel_event + gesture.timeout() - time).max(0.0) as f32;
        Some(std::time::Duration::from_secs_f32(remaining))
    }

    pub fn ui(&self, ui: &mut crate::Ui) {
        let Self {
            source,
            modifiers,
            last_wheel_event,
            unprocessed_wheel_delta,
            smooth_wheel_delta,
            ..
        } = self;

        let time = ui.input(|i| i.time);
        let status = self.status();

        crate::Grid::new("ScrollState")
            .num_columns(2)
            .show(ui, |ui| {
                ui.label("status");
                ui.monospace(format!("{status:?}"));
                ui.end_row();

                ui.label("source");
                ui.monospace(format!("{source:?}"));
                ui.end_row();

                ui.label("modifiers");
                ui.monospace(format!("{modifiers:?}"));
                ui.end_row();

                ui.label("last_wheel_event");
                ui.monospace(format!("{:.1}s ago", time - *last_wheel_event));
                ui.end_row();

                ui.label("unprocessed_wheel_delta");
                ui.monospace(unprocessed_wheel_delta.to_string());
                ui.end_row();

                ui.label("smooth_wheel_delta");
                ui.monospace(smooth_wheel_delta.to_string());
                ui.end_row();
            });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use emath::{Vec2, vec2};

    use crate::{
        Context, Event, Modifiers, MouseWheelSource, MouseWheelUnit, RawInput, TouchPhase,
    };

    const FRAME: f64 = 1.0 / 60.0;
    const POINT: MouseWheelUnit = MouseWheelUnit::Point;
    const LINE: MouseWheelUnit = MouseWheelUnit::Line;

    #[derive(Debug)]
    struct Frame {
        scroll: Vec2,
        zoom: f32,
        scrolling: bool,
        source: Option<MouseWheelSource>,
        intent: Vec2,
        wake: Option<Duration>,
    }

    fn wheel_event(
        phase: TouchPhase,
        unit: MouseWheelUnit,
        delta: Vec2,
        source: MouseWheelSource,
        modifiers: Modifiers,
    ) -> Event {
        Event::MouseWheel {
            time: None,
            unit,
            delta,
            phase,
            source,
            modifiers,
        }
    }

    fn point(phase: TouchPhase, source: MouseWheelSource, delta: Vec2) -> Event {
        wheel_event(phase, POINT, delta, source, Modifiers::NONE)
    }

    fn line(delta: Vec2) -> Event {
        wheel_event(
            TouchPhase::Move,
            LINE,
            delta,
            MouseWheelSource::Wheel,
            Modifiers::NONE,
        )
    }

    fn begin(source: MouseWheelSource) -> Event {
        point(TouchPhase::Start, source, Vec2::ZERO)
    }

    fn end(source: MouseWheelSource) -> Event {
        point(TouchPhase::End, source, Vec2::ZERO)
    }

    /// Runs one frame and returns the wheel-visible outcome plus the next wake-up request.
    fn run_frame(ctx: &Context, time: f64, events: Vec<Event>) -> Frame {
        let input = RawInput {
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut result = None;
        let output = ctx.run_ui(input, |ui| {
            if result.is_none() {
                result = Some(ui.input(|i| Frame {
                    scroll: i.smooth_scroll_delta(),
                    zoom: i.zoom_delta(),
                    scrolling: i.is_scrolling(),
                    source: i.scroll_source(),
                    intent: i.wheel_intent_delta(),
                    wake: i.wants_repaint_after(),
                }));
            }
        });
        output.drop_without_applying_deltas();
        result.expect("one pass")
    }

    #[test]
    fn a_replayed_pass_cannot_take_the_next_frames_native_momentum() {
        use MouseWheelSource::{Momentum, NativeTrackpad};
        let ctx = Context::default();
        let direct = run_frame(&ctx, 0.0, vec![
            begin(NativeTrackpad),
            point(TouchPhase::Move, NativeTrackpad, vec2(0.0, -18.0)),
            end(NativeTrackpad),
            point(TouchPhase::Move, Momentum, vec2(0.0, -9.0)),
        ]);
        assert_eq!(direct.scroll.y, -18.0);
        assert_eq!(run_frame(&ctx, 0.0, vec![]).scroll, Vec2::ZERO);
        assert_eq!(run_frame(&ctx, FRAME, vec![]).scroll.y, -9.0);
        assert_eq!(run_frame(&ctx, 2.0 * FRAME, vec![]).scroll, Vec2::ZERO);
    }

    #[test]
    fn a_detent_has_the_same_onset_after_idle_or_a_recent_paint() {
        let detent = || vec![line(vec2(0.0, -1.0))];
        let fresh = run_frame(&Context::default(), 0.0, detent());
        for gap in [0.0001, 2.0] {
            let ctx = Context::default();
            run_frame(&ctx, 0.0, vec![]);
            let first = run_frame(&ctx, gap, detent());
            assert_eq!(first.scroll, fresh.scroll, "gap {gap}");
            assert_eq!(first.intent, fresh.intent);
        }
    }

    #[test]
    fn a_reactive_view_does_not_sleep_with_a_notch_pending() {
        let ctx = Context::default();
        run_frame(&ctx, 0.0, vec![line(vec2(0.0, -1.0))]);
        for i in 1..40 {
            let frame = run_frame(&ctx, f64::from(i) * FRAME, vec![]);
            if !frame.scrolling {
                return;
            }
            assert_eq!(frame.wake, Some(Duration::ZERO), "{frame:?}");
        }
        panic!("notch did not settle");
    }

    #[test]
    fn a_detent_does_not_inherit_contact_modifiers_or_velocity() {
        use MouseWheelSource::{NativeTrackpad, Wheel};
        let ctx = Context::default();
        run_frame(&ctx, 0.0, vec![begin(NativeTrackpad),
            wheel_event(TouchPhase::Move, POINT, vec2(0.0, 20.0), NativeTrackpad, Modifiers::SHIFT)]);
        let detent = run_frame(&ctx, FRAME, vec![line(vec2(0.0, -1.0))]);
        assert_eq!(detent.source, Some(Wheel));
        assert_eq!(detent.scroll.x, 0.0);
        assert!(detent.intent.y < detent.scroll.y && detent.scroll.y < 0.0);
        let tail = run_frame(&ctx, 2.0 * FRAME, vec![end(NativeTrackpad)]);
        assert_eq!(tail.source, Some(Wheel));
        assert!(tail.scroll.y < 0.0);
    }

    #[test]
    fn a_zoom_notch_does_not_convert_unfinished_scrolling_to_zoom() {
        let zoom = || vec![wheel_event(TouchPhase::Move, LINE, vec2(0.0, 1.0),
            MouseWheelSource::Wheel, Modifiers::CTRL)];
        let ctx = Context::default();
        run_frame(&ctx, 0.0, vec![line(vec2(0.0, -3.0))]);
        let actual = run_frame(&ctx, FRAME, zoom());
        let expected = run_frame(&Context::default(), 0.0, zoom());
        assert!(expected.zoom > 1.0);
        assert_eq!(actual.zoom, expected.zoom);
        assert_eq!(actual.scroll, Vec2::ZERO);
    }

    #[test]
    fn a_native_glide_retains_the_axis_until_the_next_touch() {
        use MouseWheelSource::{Momentum, NativeTrackpad};
        let ctx = Context::default();
        run_frame(&ctx, 0.0, vec![begin(NativeTrackpad),
            wheel_event(TouchPhase::Move, POINT, vec2(0.0, -24.0), NativeTrackpad, Modifiers::SHIFT),
            end(NativeTrackpad)]);
        for i in 1..=3 {
            let next = run_frame(&ctx, f64::from(i) * FRAME, vec![point(TouchPhase::Move, Momentum, vec2(0.0, -5.0))]);
            assert_eq!(next.scroll, vec2(-5.0, 0.0));
        }
        let new = run_frame(&ctx, 4.0 * FRAME, vec![begin(NativeTrackpad),
            point(TouchPhase::Move, NativeTrackpad, vec2(0.0, 4.0))]);
        assert_eq!(new.scroll, vec2(0.0, 4.0));
    }

    #[test]
    fn hard_limits_consume_ordered_packets_once_and_stop_a_detent_at_the_edge() {
        use MouseWheelSource::NativeTrackpad;
        let ctx = Context::default();
        run_frame(&ctx, 0.0, vec![begin(NativeTrackpad),
            point(TouchPhase::Move, NativeTrackpad, vec2(2.0, 8.0)),
            point(TouchPhase::Move, NativeTrackpad, vec2(3.0, -8.0))]);
        ctx.input_mut(|input| {
            let mut offset = 0.0;
            assert!(input.scroll_vertical(&mut offset, 100.0));
            assert_eq!(offset, 8.0);
            assert!(!input.scroll_vertical(&mut offset, 100.0));
            assert_eq!(input.smooth_scroll_delta, vec2(5.0, 0.0));
        });
        run_frame(&ctx, FRAME, vec![line(vec2(0.0, -1.0))]);
        ctx.input_mut(|input| {
            let mut offset = 99.0;
            assert!(input.scroll_vertical(&mut offset, 100.0));
            assert_eq!(offset, 100.0);
            assert!(!input.is_scrolling());
        });
        assert_eq!(run_frame(&ctx, 2.0 * FRAME, vec![]).scroll, Vec2::ZERO);
    }

    #[test]
    fn losing_focus_releases_keyboard_and_wheel_ownership_together() {
        let ctx = Context::default();
        run_frame(&ctx, 0.0, vec![Event::Key { key: crate::Key::ArrowDown, physical_key: None,
            pressed: true, repeat: false, modifiers: Modifiers::CTRL }, line(vec2(0.0, -1.0))]);
        assert!(ctx.input(|i| i.key_down(crate::Key::ArrowDown)));
        run_frame(&ctx, FRAME, vec![Event::WindowFocused(false)]);
        ctx.input(|i| assert!(i.keys_down.is_empty() && !i.is_scrolling()));
    }

    #[test]
    fn focus_loss_stops_coast_and_pending_notches() {
        let ctx = Context::default();
        run_frame(&ctx, 0.0, vec![line(vec2(0.0, -3.0))]);
        let blur = run_frame(&ctx, FRAME, vec![Event::WindowFocused(false)]);
        assert!(!blur.scrolling && blur.scroll == Vec2::ZERO);
        assert_eq!(run_frame(&ctx, 2.0 * FRAME, vec![]).scroll, Vec2::ZERO);
    }

    #[test]
    fn rapid_recontact_does_not_use_the_previous_repaint_as_a_finger_timestamp() {
        use MouseWheelSource::Trackpad;
        let ctx = Context::default();
        run_frame(
            &ctx,
            0.0,
            vec![
                begin(Trackpad),
                point(TouchPhase::Move, Trackpad, vec2(0.0, 20.0)),
                end(Trackpad),
            ],
        );
        let direct = run_frame(
            &ctx,
            0.0001,
            vec![
                begin(Trackpad),
                point(TouchPhase::Move, Trackpad, vec2(0.0, -12.0)),
                end(Trackpad),
            ],
        );
        assert_eq!(direct.scroll.y, -12.0);
        let next = run_frame(&ctx, FRAME + 0.0001, vec![]);
        assert!(next.scroll.y.abs() <= 12.0, "{next:?}");
    }

    #[test]
    fn reversal_inside_an_open_gesture_also_has_a_sampling_period() {
        use MouseWheelSource::Trackpad;
        let ctx = Context::default();
        run_frame(&ctx, 0.0, vec![begin(Trackpad), point(TouchPhase::Move, Trackpad, vec2(0.0, 20.0))]);
        run_frame(&ctx, 0.0001, vec![point(TouchPhase::Move, Trackpad, vec2(0.0, -12.0)), end(Trackpad)]);
        let next = run_frame(&ctx, FRAME + 0.0001, vec![]);
        assert!((-12.0..0.0).contains(&next.scroll.y), "{next:?}");
    }

    #[test]
    fn native_release_has_one_driver_and_axes_cannot_reverse_each_other() {
        use MouseWheelSource::{Momentum, NativeTrackpad, Trackpad};
        let ctx = Context::default();
        let direct = run_frame(&ctx, 0.0, vec![
            begin(NativeTrackpad),
            point(TouchPhase::Move, NativeTrackpad, vec2(-100.0, -40.0)),
            end(NativeTrackpad),
        ]);
        assert_eq!(direct.scroll, vec2(-100.0, -40.0));
        assert_eq!(direct.source, Some(Trackpad));
        assert_eq!(direct.intent, direct.scroll, "no synthetic second glide");
        let quiet = run_frame(&ctx, FRAME, vec![]);
        assert!(!quiet.scrolling && quiet.scroll == Vec2::ZERO);
        let coast = run_frame(&ctx, FRAME * 2.0, vec![point(TouchPhase::Move, Momentum, vec2(-20.0, 40.0))]);
        assert_eq!(coast.scroll, vec2(-20.0, 0.0));
        let next = run_frame(&ctx, FRAME * 3.0, vec![
            point(TouchPhase::Move, Momentum, vec2(-12.0, -6.0)),
            begin(NativeTrackpad),
            point(TouchPhase::Move, NativeTrackpad, vec2(0.0, 3.0)),
        ]);
        assert_eq!(next.scroll, vec2(0.0, 3.0));
    }

    #[test]
    fn batched_packet_times_match_individually_presented_input() {
        use MouseWheelSource::Trackpad;
        let packet = |t| Event::MouseWheel {
            time: Some(t), unit: POINT, delta: vec2(0.0, -16.0),
            phase: TouchPhase::Move, source: Trackpad, modifiers: Modifiers::NONE,
        };
        let separate = Context::default();
        run_frame(&separate, 0.0, vec![begin(Trackpad), packet(0.0)]);
        run_frame(&separate, 0.02, vec![packet(0.02)]);
        run_frame(&separate, 0.04, vec![packet(0.04), end(Trackpad)]);
        let batched = Context::default();
        run_frame(&batched, 0.04, vec![begin(Trackpad), packet(0.0), packet(0.02), packet(0.04), end(Trackpad)]);
        let expected = run_frame(&separate, 0.06, vec![]).scroll;
        assert!(expected.y < 0.0);
        assert_eq!(run_frame(&batched, 0.06, vec![]).scroll, expected);
    }

    #[test]
    fn a_new_contact_or_a_late_paint_drops_deferred_momentum() {
        use MouseWheelSource::{Momentum, Trackpad};
        for retouch in [true, false] {
            let ctx = Context::default();
            run_frame(&ctx, 0.0, vec![begin(Trackpad), point(TouchPhase::Move, Trackpad, vec2(0.0, 16.0)),
                end(Trackpad), point(TouchPhase::Move, Momentum, vec2(0.0, 400.0))]);
            let (time, events) = if retouch {
                (FRAME, vec![begin(Trackpad), point(TouchPhase::Move, Trackpad, vec2(0.0, -5.0))])
            } else {
                (0.15, vec![])
            };
            let next = run_frame(&ctx, time, events);
            assert_eq!(next.scroll.y, if retouch { -5.0 } else { 0.0 });
        }
    }

    #[test]
    fn a_pinch_ending_in_the_same_paint_does_not_scroll() {
        let finger = MouseWheelSource::Trackpad;
        let ctx = Context::default();
        let zoom = run_frame(&ctx, 0.0, vec![begin(finger),
            wheel_event(TouchPhase::Move, POINT, vec2(0.0, 24.0), finger, Modifiers::CTRL), end(finger)]);
        assert_ne!(zoom.zoom, 1.0);
        assert_eq!(zoom.scroll, Vec2::ZERO);
        let next = run_frame(&ctx, FRAME, vec![line(vec2(0.0, 1.0))]);
        assert_eq!(next.zoom, 1.0);
        assert!(next.scroll.y > 0.0);
    }

    #[test]
    fn release_batch_preserves_the_finger_and_never_replays_an_opposing_tail() {
        use MouseWheelSource::{Momentum, Trackpad};
        for tail in [120.0, -12.0] {
            let ctx = Context::default();
            let direct = run_frame(&ctx, 0.0, vec![
                begin(Trackpad),
                point(TouchPhase::Move, Trackpad, vec2(0.0, -7.0)),
                end(Trackpad),
                point(TouchPhase::Move, Momentum, vec2(0.0, tail)),
            ]);
            assert_eq!(direct.scroll.y, -7.0, "{direct:?}");
            assert_eq!(direct.source, Some(Trackpad));
            let next = run_frame(&ctx, FRAME, vec![]);
            assert!(next.scroll.y <= 0.0, "{next:?}");
            if tail < 0.0 {
                assert_eq!(next.scroll.y, tail);
                assert_eq!(next.source, Some(Momentum));
                assert_eq!(run_frame(&ctx, 2.0 * FRAME, vec![]).scroll, Vec2::ZERO);
            }
        }
    }

    #[test]
    fn reversal_in_a_single_paint_batch_uses_only_the_final_direction_for_release() {
        use MouseWheelSource::Trackpad;
        let ctx = Context::default();
        let direct = run_frame(&ctx, 0.0, vec![
            begin(Trackpad),
            point(TouchPhase::Move, Trackpad, vec2(4.0, -80.0)),
            point(TouchPhase::Move, Trackpad, vec2(0.0, -80.0)),
            point(TouchPhase::Move, Trackpad, vec2(0.0, -80.0)),
            point(TouchPhase::Move, Trackpad, vec2(0.0, 20.0)),
            end(Trackpad),
        ]);
        assert_eq!(direct.scroll, vec2(4.0, -220.0));
        let coast = run_frame(&ctx, 0.05, vec![]);
        assert!(coast.scroll.x > 0.0 && (0.0..=60.0).contains(&coast.scroll.y), "{coast:?}");
    }

    #[test]
    fn unphased_reversal_replaces_a_batched_os_tail() {
        use MouseWheelSource::{Momentum, Trackpad};
        let ctx = Context::default();
        let frame = run_frame(
            &ctx,
            0.0,
            vec![
                point(TouchPhase::Move, Momentum, vec2(0.0, 120.0)),
                point(TouchPhase::Move, Trackpad, vec2(0.0, -7.0)),
            ],
        );
        assert_eq!(frame.scroll.y, -7.0);
        assert_eq!(frame.source, Some(Trackpad));
    }

    /// Winit on Wayland sends `TouchPhase::Start` for some mouse wheels, but never `TouchPhase::End`.
    ///
    /// See <https://github.com/emilk/egui/issues/8325>.
    #[test]
    fn modifiers_should_not_stick_when_touch_phase_end_never_arrives() {
        let ctx = Context::default();

        let (scroll, zoom) = {
            let frame = run_frame(
                &ctx,
                0.0,
                vec![
                    wheel_event(
                        TouchPhase::Start,
                        POINT,
                        vec2(0.0, -5.0),
                        MouseWheelSource::Unknown,
                        Modifiers::COMMAND,
                    ),
                    wheel_event(
                        TouchPhase::Move,
                        POINT,
                        vec2(0.0, -5.0),
                        MouseWheelSource::Unknown,
                        Modifiers::COMMAND,
                    ),
                ],
            );
            (frame.scroll, frame.zoom)
        };
        assert_eq!(scroll, Vec2::ZERO, "ctrl+scroll should not scroll");
        assert!(zoom != 1.0, "ctrl+scroll should zoom");

        // Let go of ctrl, and scroll again a while later.
        // No frame runs in-between, like in a reactive app that has been idle:
        let point_again = run_frame(
            &ctx,
            1.0,
            vec![wheel_event(
                TouchPhase::Move,
                POINT,
                vec2(0.0, -5.0),
                MouseWheelSource::Unknown,
                Modifiers::NONE,
            )],
        );
        assert_eq!(point_again.zoom, 1.0, "scrolling without ctrl should not zoom");
        assert!(
            point_again.scroll.y < 0.0 && point_again.scroll.y > -5.0,
            "a source that cannot be identified as continuous still uses the conservative releaser: {:?}",
            point_again.scroll
        );
    }

    #[test]
    fn scroll_action_should_end_when_touch_phase_end_never_arrives() {
        let ctx = Context::default();

        let frame = run_frame(
            &ctx,
            0.0,
            vec![
                wheel_event(
                    TouchPhase::Start,
                    POINT,
                    Vec2::ZERO,
                    MouseWheelSource::Unknown,
                    Modifiers::NONE,
                ),
                wheel_event(
                    TouchPhase::Move,
                    POINT,
                    vec2(0.0, -5.0),
                    MouseWheelSource::Unknown,
                    Modifiers::NONE,
                ),
            ],
        );
        assert!(frame.scrolling, "we just scrolled");

        // `is_scrolling` hides tooltips, so it must not stay `true` forever:
        let frame = run_frame(&ctx, 1.0, vec![]);
        assert!(
            !frame.scrolling,
            "no scroll events for a second: the scroll action is over"
        );
        assert_eq!(frame.scroll, Vec2::ZERO);
    }

    #[test]
    fn a_fast_gesture_decays_monotonically_without_a_tail_tick() {
        let ctx = Context::default();
        let first = run_frame(&ctx, 0.0, vec![line(vec2(0.0, -3.0))]);
        assert!(
            first.scroll.y < 0.0 && first.scroll.y > -120.0,
            "first frame {:?}",
            first.scroll
        );
        let mut previous = first.scroll.y.abs();
        let mut saw_zero = false;
        for index in 1..40 {
            let frame = run_frame(&ctx, f64::from(index) / 60.0, vec![]);
            assert!(
                frame.scroll.y.abs() <= previous + 0.01,
                "tail moved back up at frame {index}: {previous} -> {}",
                frame.scroll.y.abs()
            );
            previous = frame.scroll.y.abs();
            if frame.scroll == Vec2::ZERO {
                saw_zero = true;
                break;
            }
        }
        assert!(saw_zero, "the smoothed gesture must settle");
    }

    #[test]
    fn a_trackpad_flick_is_direct_then_coasts_after_release() {
        let ctx = Context::default();
        let finger = MouseWheelSource::Trackpad;
        let mut time = 0.0;

        let started = run_frame(&ctx, time, vec![begin(finger)]);
        assert_eq!(started.scroll, Vec2::ZERO);
        assert!(started.scrolling);

        for _ in 0..6 {
            time += FRAME;
            let frame = run_frame(
                &ctx,
                time,
                vec![point(TouchPhase::Move, finger, vec2(0.0, -4.0))],
            );
            assert_eq!(
                frame.scroll,
                vec2(0.0, -4.0),
                "continuous input must be applied on the frame it arrives"
            );
        }

        time += FRAME;
        let released = run_frame(&ctx, time, vec![end(finger)]);
        assert_eq!(released.scroll, Vec2::ZERO, "End carries no delta of its own");
        assert!(released.scrolling, "the release must leave an inertial tail");
        assert_eq!(
            released.source,
            Some(MouseWheelSource::Momentum),
            "a generated coast is momentum for scroll areas"
        );
        assert!(
            released.intent.y < -1.0,
            "the intent of a release includes the distance of its inertial tail"
        );

        let mut previous = f32::INFINITY;
        let mut coast = Vec2::ZERO;
        let mut frames = 0;
        for _ in 0..240 {
            time += FRAME;
            let frame = run_frame(&ctx, time, vec![]);
            assert!(
                frame.scroll.y <= 0.0,
                "inertia must not reverse: {:?}",
                frame.scroll
            );
            assert!(
                frame.scroll.y.abs() <= previous + 0.01,
                "inertia must decelerate monotonically: {previous} -> {}",
                frame.scroll.y.abs()
            );
            if frame.scroll == Vec2::ZERO {
                break;
            }
            previous = frame.scroll.y.abs();
            coast += frame.scroll;
            frames += 1;
        }
        assert!(
            coast.y < -10.0,
            "a flick must glide beyond its final input frame: {coast:?}"
        );
        assert!(
            frames > 3,
            "the coast must span visible frames, not one jump ({frames} frames)"
        );

        time += 1.0;
        let stopped = run_frame(&ctx, time, vec![]);
        assert_eq!(stopped.scroll, Vec2::ZERO);
        assert!(!stopped.scrolling, "inertia must settle");
    }

    #[test]
    fn a_phase_less_trackpad_stream_infers_its_release() {
        let ctx = Context::default();
        let finger = MouseWheelSource::Trackpad;
        let mut time = 0.0;
        for _ in 0..4 {
            let frame = run_frame(
                &ctx,
                time,
                vec![point(TouchPhase::Move, finger, vec2(0.0, -3.0))],
            );
            assert_eq!(frame.scroll, vec2(0.0, -3.0));
            time += FRAME;
        }
        let last_input = time - FRAME;

        let quiet = run_frame(&ctx, time, vec![]);
        assert!(
            quiet.scrolling,
            "the release is not inferred instantly; quiet time is required"
        );
        let wake = quiet
            .wake
            .expect("a phase-less gesture must schedule its quiet-time frame");
        assert!(
            wake > Duration::ZERO && wake <= Duration::from_millis(40),
            "unexpected wake-up delay: {wake:?}"
        );

        let release_time = last_input + 0.05;
        let released = run_frame(&ctx, release_time, vec![]);
        assert_eq!(released.scroll, Vec2::ZERO);
        assert!(released.scrolling, "the inferred release starts a coast");
        assert_eq!(released.source, Some(MouseWheelSource::Momentum));

        let mut time = release_time;
        let mut coast = Vec2::ZERO;
        for _ in 0..120 {
            time += FRAME;
            let frame = run_frame(&ctx, time, vec![]);
            if frame.scroll == Vec2::ZERO {
                break;
            }
            assert!(frame.scroll.y < 0.0, "{:?}", frame.scroll);
            coast += frame.scroll;
        }
        assert!(
            coast.y < -1.0,
            "a phase-less release must still coast: {coast:?}"
        );
    }

    #[test]
    fn new_touch_input_stops_inertia_at_once() {
        let ctx = Context::default();
        let finger = MouseWheelSource::Trackpad;
        let mut time = 0.0;
        let _ = run_frame(&ctx, time, vec![begin(finger)]);
        time += FRAME;
        let _ = run_frame(
            &ctx,
            time,
            vec![point(TouchPhase::Move, finger, vec2(0.0, -10.0))],
        );
        time += FRAME;
        let _ = run_frame(&ctx, time, vec![end(finger)]);
        time += FRAME;
        let coasting = run_frame(&ctx, time, vec![]);
        assert!(coasting.scroll.y < 0.0, "the coast is underway");

        time += FRAME;
        let touched = run_frame(&ctx, time, vec![begin(finger)]);
        assert_eq!(
            touched.scroll,
            Vec2::ZERO,
            "a new touch must stop the old coast at once"
        );
        assert!(touched.scrolling, "the new gesture owns the scroll action");
        assert_eq!(touched.source, Some(finger));

        time += FRAME;
        let cancelled = run_frame(&ctx, time, vec![point(TouchPhase::Cancel, finger, Vec2::ZERO)]);
        assert_eq!(cancelled.scroll, Vec2::ZERO);
        assert!(!cancelled.scrolling);

        let after = run_frame(&ctx, time + 0.5, vec![]);
        assert_eq!(after.scroll, Vec2::ZERO, "cancelled inertia must not return");
    }

    #[test]
    fn os_momentum_after_release_is_not_given_a_second_coast() {
        let ctx = Context::default();
        let finger = MouseWheelSource::Trackpad;
        let mut time = 0.0;
        let _ = run_frame(&ctx, time, vec![begin(finger)]);
        time += FRAME;
        let _ = run_frame(
            &ctx,
            time,
            vec![point(TouchPhase::Move, finger, vec2(0.0, -10.0))],
        );
        time += FRAME;
        let _ = run_frame(&ctx, time, vec![end(finger)]);

        // Windows may deliver the device's own momentum as more wheel messages after End.
        // Those carry no new Start. They replace our coast rather than stacking on it.
        time += FRAME;
        let momentum = run_frame(
            &ctx,
            time,
            vec![point(TouchPhase::Move, finger, vec2(0.0, -5.0))],
        );
        assert_eq!(
            momentum.scroll,
            vec2(0.0, -5.0),
            "OS momentum is applied once and not combined with our generated tail"
        );
        assert_eq!(momentum.source, Some(MouseWheelSource::Momentum));
        assert!(momentum.scrolling);

        time += 0.05;
        let stopped = run_frame(&ctx, time, vec![]);
        assert_eq!(stopped.scroll, Vec2::ZERO);
        assert!(
            !stopped.scrolling,
            "OS momentum itself is allowed to end without another synthetic coast"
        );
    }

    #[test]
    fn finger_reversal_cancels_coast_immediately_without_mixing_old_tail() {
        let ctx = Context::default();
        // Finger scrolls with negative wheel dy.
        let _ = run_frame(
            &ctx,
            0.0,
            vec![
                wheel_event(TouchPhase::Start, POINT, Vec2::ZERO, MouseWheelSource::Trackpad, Modifiers::NONE),
                wheel_event(TouchPhase::Move, POINT, vec2(0.0, -60.0), MouseWheelSource::Trackpad, Modifiers::NONE),
            ],
        );
        // Release launches a self-owned coast in the negative direction.
        let mut t = 1.0 / 60.0;
        let _ = run_frame(
            &ctx,
            t,
            vec![wheel_event(TouchPhase::End, POINT, Vec2::ZERO, MouseWheelSource::Trackpad, Modifiers::NONE)],
        );
        for _ in 0..5 {
            t += 1.0 / 60.0;
            let _ = run_frame(&ctx, t, vec![]);
        }
        t += 1.0 / 60.0;
        let coasting = run_frame(&ctx, t, vec![]);
        assert!(coasting.scroll.y < 0.0, "precondition: coast tail still running");

        // User reverses direction on a new gesture while that coast is still in flight.
        t += 1.0 / 60.0;
        let reversed = run_frame(
            &ctx,
            t,
            vec![
                wheel_event(TouchPhase::Start, POINT, Vec2::ZERO, MouseWheelSource::Trackpad, Modifiers::NONE),
                wheel_event(TouchPhase::Move, POINT, vec2(0.0, 40.0), MouseWheelSource::Trackpad, Modifiers::NONE),
            ],
        );
        assert!(
            (reversed.scroll.y - 40.0).abs() < 0.01,
            "first reversed finger frame must deliver only the finger delta, got {}",
            reversed.scroll.y
        );
        t += 1.0 / 60.0;
        let next = run_frame(
            &ctx,
            t,
            vec![wheel_event(TouchPhase::Move, POINT, vec2(0.0, 10.0), MouseWheelSource::Trackpad, Modifiers::NONE)],
        );
        assert_eq!(next.scroll, vec2(0.0, 10.0));
    }

    #[test]
    fn os_coast_moves_after_end_are_momentum_not_new_finger_input() {
        let ctx = Context::default();
        let _ = run_frame(
            &ctx,
            0.0,
            vec![
                wheel_event(TouchPhase::Start, POINT, Vec2::ZERO, MouseWheelSource::Trackpad, Modifiers::NONE),
                wheel_event(TouchPhase::Move, POINT, vec2(0.0, -50.0), MouseWheelSource::Trackpad, Modifiers::NONE),
                wheel_event(TouchPhase::End, POINT, Vec2::ZERO, MouseWheelSource::Trackpad, Modifiers::NONE),
            ],
        );
        // OS coast arrives after End as Move with Momentum source (never Trackpad finger source).
        let frame = run_frame(
            &ctx,
            0.02,
            vec![wheel_event(TouchPhase::Move, POINT, vec2(0.0, -20.0), MouseWheelSource::Momentum, Modifiers::NONE)],
        );
        assert_eq!(frame.source, Some(MouseWheelSource::Momentum));
        assert_eq!(frame.scroll, vec2(0.0, -20.0));
        // Quiet for 50ms ends it cleanly with no synthetic coast stacked on OS coast.
        let after = run_frame(&ctx, 0.08, vec![]);
        assert!(!after.scrolling);
        assert_eq!(after.source, None);
    }

    #[test]
    fn batched_trackpad_release_keeps_finger_delta_and_coasts_on_the_next_frame() {
        let ctx = Context::default();
        let finger = MouseWheelSource::Trackpad;
        for cycle in 0..8 {
            let t = (cycle * 2) as f64 * FRAME;
            let delta = vec2(0.0, if cycle % 2 == 0 { 80.0 } else { -80.0 });
            let pull = run_frame(&ctx, t, vec![begin(finger), point(TouchPhase::Move, finger, delta), end(finger)]);
            assert_eq!(pull.scroll, delta);
            assert_eq!(pull.source, Some(finger));
            let tail = run_frame(&ctx, t + FRAME, vec![]);
            assert_eq!(tail.source, Some(MouseWheelSource::Momentum));
            assert!(tail.scroll.y * delta.y > 0.0);
        }
    }

    #[test]
    fn trackpad_release_velocity_follows_the_last_direction_per_axis() {
        let ctx = Context::default();
        let finger = MouseWheelSource::Trackpad;
        run_frame(&ctx, 0.0, vec![begin(finger), point(TouchPhase::Move, finger, vec2(4.0, 100.0))]);
        run_frame(&ctx, FRAME, vec![point(TouchPhase::Move, finger, vec2(0.0, -5.0)), end(finger)]);
        let coast = run_frame(&ctx, 2.0 * FRAME, vec![]);
        assert!(coast.scroll.y < 0.0 && coast.scroll.x > 0.0, "{:?}", coast.scroll);
    }

    #[test]
    fn a_zoom_gesture_does_not_launch_scroll_inertia() {
        let ctx = Context::default();
        let frame = run_frame(
            &ctx,
            0.0,
            vec![
                wheel_event(
                    TouchPhase::Start,
                    POINT,
                    Vec2::ZERO,
                    MouseWheelSource::Unknown,
                    Modifiers::COMMAND,
                ),
                wheel_event(
                    TouchPhase::Move,
                    POINT,
                    vec2(0.0, -5.0),
                    MouseWheelSource::Unknown,
                    Modifiers::COMMAND,
                ),
            ],
        );
        assert_eq!(frame.scroll, Vec2::ZERO);
        assert!(frame.zoom != 1.0);

        let released = run_frame(&ctx, FRAME, vec![end(MouseWheelSource::Unknown)]);
        assert_eq!(released.scroll, Vec2::ZERO);
        assert!(
            !released.scrolling,
            "zooming must not turn into a scroll coast"
        );
        let after = run_frame(&ctx, 2.0 * FRAME, vec![]);
        assert_eq!(after.scroll, Vec2::ZERO);
    }

    #[test]
    fn a_replayed_pass_does_not_advance_the_wheel_smoothing_tail_twice() {
        let mut wheel = super::WheelState::default();
        wheel.unprocessed_wheel_delta = vec2(0.0, 100.0);
        wheel.after_events(1.0, 0.016);
        assert!(wheel.smooth_wheel_delta.y > 0.0);

        // `InputState::begin_pass` clears `smooth_wheel_delta` for each UI pass, then calls
        // `after_events` again with the same displayed-frame time. The queued tail must not be
        // consumed twice.
        wheel.smooth_wheel_delta = Vec2::ZERO;
        let pending = wheel.unprocessed_wheel_delta;
        wheel.after_events(1.0, 0.016);
        assert_eq!(
            wheel.smooth_wheel_delta,
            Vec2::ZERO,
            "a replay pass advanced the smoothing tail"
        );
        assert_eq!(
            wheel.unprocessed_wheel_delta, pending,
            "a replay pass consumed the queued tail"
        );

        // The next displayed frame still advances the deceleration exactly as before.
        wheel.after_events(1.016, 0.016);
        assert!(wheel.smooth_wheel_delta.y > 0.0);
        assert!(wheel.unprocessed_wheel_delta.y < pending.y);
    }

    /// Letting go of a modifier during a (momentum) scroll should not change what the scroll does.
    #[test]
    fn modifiers_should_stick_until_touch_phase_end() {
        let ctx = Context::default();
        let finger = MouseWheelSource::Trackpad;

        let frame = run_frame(
            &ctx,
            0.0,
            vec![
                wheel_event(
                    TouchPhase::Start,
                    POINT,
                    Vec2::ZERO,
                    finger,
                    Modifiers::SHIFT,
                ),
                wheel_event(
                    TouchPhase::Move,
                    POINT,
                    vec2(0.0, -5.0),
                    finger,
                    Modifiers::SHIFT,
                ),
            ],
        );
        assert!(
            frame.scroll.x < 0.0 && frame.scroll.y == 0.0,
            "shift+scroll should scroll horizontally: {:?}",
            frame.scroll
        );

        // Let go of shift while the scroll events keep coming:
        let frame = run_frame(
            &ctx,
            0.05,
            vec![wheel_event(
                TouchPhase::Move,
                POINT,
                vec2(0.0, -5.0),
                finger,
                Modifiers::NONE,
            )],
        );
        assert!(
            frame.scroll.x < 0.0 && frame.scroll.y == 0.0,
            "should still scroll horizontally: {:?}",
            frame.scroll
        );
        assert!(frame.scrolling, "the scroll action is still going");

        let frame = run_frame(
            &ctx,
            0.1,
            vec![wheel_event(
                TouchPhase::End,
                POINT,
                Vec2::ZERO,
                finger,
                Modifiers::NONE,
            )],
        );
        assert!(
            frame.source == Some(MouseWheelSource::Momentum),
            "the release becomes a coast, reported as momentum: {:?}",
            frame.source
        );

        let frame = run_frame(
            &ctx,
            0.2,
            vec![
                wheel_event(
                    TouchPhase::Start,
                    POINT,
                    Vec2::ZERO,
                    finger,
                    Modifiers::NONE,
                ),
                wheel_event(
                    TouchPhase::Move,
                    POINT,
                    vec2(0.0, -5.0),
                    finger,
                    Modifiers::NONE,
                ),
            ],
        );
        assert!(
            frame.scroll.x == 0.0 && frame.scroll.y < 0.0,
            "a new scroll action without shift is vertical: {:?}",
            frame.scroll
        );
    }

    /// Coast integration must follow wall-clock elapsed time, not the `stable_dt` estimate.
    /// After an eventless frame (where `requested_immediate_repaint_prev_frame` is false), egui
    /// passes `stable_dt = predicted_dt` (1/60s) even if 50 ms of wall time elapsed. Integrating
    /// the coast with that wrong dt makes inertia run in slow motion and stutter.
    #[test]
    fn coast_integrates_wall_clock_elapsed_time_not_stale_predicted_dt() {
        let mut wheel = super::WheelState::default();
        wheel.coast_velocity = vec2(0.0, -600.0);
        assert!(wheel.is_scrolling());

        // First frame advances 16.7 ms; after_events must record its clock.
        wheel.after_events(10.0, 1.0 / 60.0);
        let after_first = wheel.smooth_wheel_delta.y;

        // 50 ms of wall time passes, but the caller passes predicted 1/60 dt.
        wheel.smooth_wheel_delta = Vec2::ZERO;
        wheel.after_events(10.05, 1.0 / 60.0);
        let after_second = wheel.smooth_wheel_delta.y;

        // Even allowing for decay, the longer frame should travel more than twice as far.
        assert!(
            after_second.abs() > after_first.abs() * 2.0,
            "coast used stale dt instead of the 50 ms elapsed time: first={after_first}, second={after_second}"
        );
    }

    /// A phased gesture whose End never arrives must still schedule its timeout wake-up so a
    /// reactive event loop (`ControlFlow::Wait`) cannot sit with `InTouch` forever.
    #[test]
    fn an_unclosed_phased_gesture_schedules_its_timeout_wake() {
        let ctx = Context::default();
        let finger = MouseWheelSource::Trackpad;
        let started = run_frame(
            &ctx,
            0.0,
            vec![
                begin(finger),
                point(TouchPhase::Move, finger, vec2(0.0, -8.0)),
            ],
        );
        assert!(started.scrolling);
        let quiet = run_frame(&ctx, 0.3, vec![]);
        assert!(quiet.scrolling, "resting finger still holds at 0.3 s");
        assert!(
            quiet.wake.is_some(),
            "no wake scheduled for the stale-gesture timeout: reactive loop would stay InTouch forever"
        );
    }

    /// Fingers resting on a trackpad produce no events, but the scroll action is still going.
    #[test]
    fn resting_fingers_keep_the_scroll_action_alive() {
        let ctx = Context::default();
        let finger = MouseWheelSource::Trackpad;

        run_frame(
            &ctx,
            0.0,
            vec![
                begin(finger),
                point(TouchPhase::Move, finger, vec2(0.0, -5.0)),
            ],
        );

        let frame = run_frame(&ctx, 0.5, vec![]);
        assert!(frame.scrolling, "fingers are resting on the trackpad");

        let frame = run_frame(&ctx, 1.5, vec![]);
        assert!(
            !frame.scrolling,
            "but we give up eventually, in case the end got lost"
        );

        // Without a known finger source, the short timeout applies:
        let _ = run_frame(&ctx, 2.0, vec![begin(MouseWheelSource::Unknown)]);
        let frame = run_frame(&ctx, 2.5, vec![]);
        assert!(!frame.scrolling);
    }
}
