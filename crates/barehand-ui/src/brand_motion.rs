//! The opening film's schedule: the pure per-frame values `splash.js` writes.
//!
//! FreeHand's splash is a single requestAnimationFrame clock with overlapping phases. The phase
//! table is the upstream one, `T = { draw:[100,1600], shift:[1300,2600], word:[1700,3000],
//! move:[3300,4150] }`; the skip lands on `move[0]` and the hard cap is 9 s. The mark's growth
//! (`GROW` 1.34) and vertical shift (`DY` 23.8) live with the drawing code; this module owns the
//! clock, the easing, the word wipe edge and the veil.
//!
//! This schedule is the one named one-off surface class (the opening film) that deliberately keeps
//! its own timing rather than a `motion` clock: its phase boundaries, skip landing and hard cap are
//! pinned to upstream `splash.js` timestamps so the film mirrors FreeHand beat for beat, and its
//! `io3`/`out3` curves are the reference's own JavaScript easings. It is not a reusable interface
//! transition and must not be generalised. Where the film overlaps the app's own design language —
//! the wordmark's opacity arrival — it samples `motion::ease` on the upstream start/end times, and
//! the host drives it from egui's input time (`splash.rs`) rather than a wall-clock `Instant`.

pub use crate::brand_anim::GROW;
use crate::{
    brand_anim::{DRAW_FROM_MS, DRAW_TO_MS, MOVE_MS, SHIFT_MS, WORD_MS},
    motion,
};

/// The gradient/wipe span of the wordmark, in logo units (`splash.js` `lerp(205,935,kw)`).
pub const WORD_EDGE_FROM: f32 = 205.0;
pub const WORD_EDGE_TO: f32 = 935.0;
/// The wordmark's opacity ramp starts with its wipe and lasts 400 ms.
pub const WORD_FADE_MS: f32 = 400.0;
/// The overlay veil fades from 3 350 to 4 150 ms.
pub const VEIL_MS: [f32; 2] = [MOVE_MS[0] + 50.0, MOVE_MS[1]];
/// A click or key jumps here.
pub const SKIP_TO_MS: f32 = MOVE_MS[0];
/// The reference's `setTimeout(finish, 9000)`.
pub const CAP_MS: f32 = 9000.0;

/// One frame of the opening film.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SplashFrame {
    /// Elapsed milliseconds, clamped at the cap.
    pub t: f32,
    /// The pen fraction, `0..=1`.
    pub pen: f32,
    /// The reversed shift weight, `1..=0`.
    pub shift: f32,
    /// The mark's scale: `lerp(1, 1.34, shift)`.
    pub mark_scale: f32,
    /// The wordmark's opacity arrival, eased with `motion::ease` (0..1).
    pub word_opacity: f32,
    /// The wordmark's wipe progress (out3).
    pub word_wipe: f32,
    /// The wipe's leading edge in logo units.
    pub word_edge: f32,
    /// The flight to the sidebar logo (0..1).
    pub flight: f32,
    /// The overlay background opacity, 0..100.
    pub veil: f32,
    /// True until the flight starts; the app is not interactive yet.
    pub blocks_input: bool,
    /// True once the film is over and the overlay should be removed.
    pub done: bool,
}

fn seg(t: f32, a: f32, b: f32) -> f32 {
    ((t - a) / (b - a)).clamp(0.0, 1.0)
}

fn io3(k: f32) -> f32 {
    if k < 0.5 {
        4.0 * k * k * k
    } else {
        1.0 - (-2.0 * k + 2.0).powi(3) / 2.0
    }
}

fn out3(k: f32) -> f32 {
    1.0 - (1.0 - k).powi(3)
}

/// The film's values at `t_ms` (milliseconds since the first visible frame).
pub fn splash_frame(t_ms: f32) -> SplashFrame {
    let t = if t_ms.is_finite() { t_ms.clamp(0.0, CAP_MS) } else { 0.0 };
    let pen = io3(seg(t, DRAW_FROM_MS, DRAW_TO_MS));
    let shift = 1.0 - io3(seg(t, SHIFT_MS[0], SHIFT_MS[1]));
    let word_opacity = motion::ease(seg(t, WORD_MS[0], WORD_MS[0] + WORD_FADE_MS));
    let word_wipe = out3(seg(t, WORD_MS[0], WORD_MS[1]));
    SplashFrame {
        t,
        pen,
        shift,
        mark_scale: 1.0 + (GROW - 1.0) * shift,
        word_opacity,
        word_wipe,
        word_edge: WORD_EDGE_FROM + (WORD_EDGE_TO - WORD_EDGE_FROM) * word_wipe,
        flight: io3(seg(t, MOVE_MS[0], MOVE_MS[1])),
        veil: (1.0 - out3(seg(t, VEIL_MS[0], VEIL_MS[1]))) * 100.0,
        blocks_input: t < MOVE_MS[0],
        done: t >= MOVE_MS[1],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_splash_starts_empty_and_ends_after_the_flight() {
        let first = splash_frame(0.0);
        assert_eq!(first.pen, 0.0);
        assert_eq!(first.shift, 1.0);
        assert_eq!(first.mark_scale, GROW);
        assert_eq!(first.word_opacity, 0.0);
        assert_eq!(first.flight, 0.0);
        assert_eq!(first.veil, 100.0);
        assert!(first.blocks_input && !first.done);

        let end = splash_frame(4150.0);
        assert_eq!(end.pen, 1.0);
        assert_eq!(end.shift, 0.0);
        assert_eq!(end.mark_scale, 1.0);
        assert_eq!(end.word_opacity, 1.0);
        assert_eq!(end.word_edge, WORD_EDGE_TO);
        assert_eq!(end.flight, 1.0);
        assert_eq!(end.veil, 0.0);
        assert!(end.done && !end.blocks_input);
    }

    #[test]
    fn the_pen_and_flight_are_monotone_and_skip_reaches_the_flight() {
        let mut pen = 0.0;
        let mut flight = 0.0;
        for step in 0..=900 {
            let frame = splash_frame(step as f32 * 10.0);
            assert!(frame.pen >= pen, "pen went backwards at {step}");
            assert!(frame.flight >= flight, "flight went backwards at {step}");
            pen = frame.pen;
            flight = frame.flight;
        }
        let skipped = splash_frame(SKIP_TO_MS);
        assert_eq!(skipped.pen, 1.0);
        assert_eq!(skipped.word_opacity, 1.0);
        assert_eq!(skipped.word_edge, WORD_EDGE_TO);
        assert!(!skipped.blocks_input);
        assert_eq!(skipped.flight, 0.0);
    }

    #[test]
    fn the_cap_and_bad_times_are_safe() {
        assert!(splash_frame(CAP_MS).done);
        assert!(splash_frame(f32::NAN).pen == 0.0);
        // Non-finite clocks fall back to the start rather than producing a poisoned frame.
        assert_eq!(splash_frame(f32::INFINITY).t, 0.0);
        assert!(splash_frame(-25.0).pen == 0.0);
    }

    #[test]
    fn the_word_opacity_samples_motion_ease_and_the_film_is_monotone_and_ends() {
        let start = WORD_MS[0];
        for fraction in [0.0_f32, 0.1, 0.25, 0.5, 0.75, 0.9, 1.0] {
            let t = start + fraction * WORD_FADE_MS;
            let frame = splash_frame(t);
            let expected = motion::ease(fraction);
            assert!(
                (frame.word_opacity - expected).abs() < 1e-5,
                "word_opacity at {fraction} was {}, expected motion::ease {expected}",
                frame.word_opacity
            );
            assert!(!frame.word_opacity.is_nan());
        }
        let mid = splash_frame(start + 0.5 * WORD_FADE_MS).word_opacity;
        assert!((mid - 0.5).abs() > 0.05, "mid fade must not stay linear: {mid}");

        let mut prev = splash_frame(0.0);
        let mut step_ms = 5.0;
        while step_ms <= CAP_MS {
            let frame = splash_frame(step_ms);
            assert!(frame.word_opacity >= prev.word_opacity, "opacity dipped at {step_ms}");
            assert!(frame.word_wipe >= prev.word_wipe, "wipe dipped at {step_ms}");
            assert!(frame.pen >= prev.pen && frame.flight >= prev.flight);
            assert!(frame.veil <= prev.veil, "veil rose at {step_ms}");
            if step_ms >= MOVE_MS[1] {
                assert!(frame.done && !frame.blocks_input);
            }
            prev = frame;
            step_ms += 5.0;
        }
        assert!(prev.done);
        assert_eq!(prev.t, CAP_MS);
    }
}
