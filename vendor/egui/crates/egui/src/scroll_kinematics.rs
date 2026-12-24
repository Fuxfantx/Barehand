//! Pure kinematic helpers shared by every kind of kinetic scrolling in egui.
//!
//! Wheel/touchpad inertia in [`crate::input_state`] and pointer release/rubber-band physics in
//! [`crate::containers::scroll_physics`] must have the same feel. Keeping the exact integration
//! here guarantees that they do, and that both are independent of the display frame rate.

/// The distance still to be travelled by a coasting velocity, if it were allowed to finish.
///
/// Positive velocity means increasing scroll offset, so the distance carries the same sign.
pub(crate) fn remaining_coast_distance(velocity: f32, decay_time: f32) -> f32 {
    velocity * decay_time
}

/// Whether the remaining coast is too small to show, so the caller can stop animating.
pub(crate) fn coast_is_finished(velocity: f32, decay_time: f32, stop_distance: f32) -> bool {
    let remaining = remaining_coast_distance(velocity, decay_time);
    !remaining.is_finite() || remaining.abs() < stop_distance
}

/// Advance a velocity by `dt` under exponential decay, returning the exact displacement.
///
/// `v(t) = v0 * exp(-t / decay_time)`; the integral over `dt` is
/// `decay_time * (v0 - v1)`. Returning that integral (rather than `velocity * dt`) keeps the
/// coast distance independent of the frame rate and avoids a visible jump when a frame is long.
pub(crate) fn integrate_exponential_decay(velocity: &mut f32, dt: f32, decay_time: f32) -> f32 {
    if !velocity.is_finite() || decay_time <= 0.0 || dt <= 0.0 {
        if !velocity.is_finite() || decay_time <= 0.0 {
            *velocity = 0.0;
        }
        return 0.0;
    }
    let new_velocity = *velocity * (-dt / decay_time).exp();
    let distance = decay_time * (*velocity - new_velocity);
    *velocity = new_velocity;
    distance
}

/// Advance a critically damped spring towards zero, returning `(position, velocity)`.
///
/// The spring pulls towards zero with time constant `time_constant`. This is the exact solution,
/// so it is independent of frame rate.
pub(crate) fn critically_damped_spring_step(
    x0: f32,
    v0: f32,
    dt: f32,
    time_constant: f32,
) -> (f32, f32) {
    if time_constant <= 0.0 {
        return (0.0, 0.0);
    }
    let w = 1.0 / time_constant;
    let e = (-w * dt).exp();
    let a = v0 + w * x0;
    ((x0 + a * dt) * e, (v0 - a * w * dt) * e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_decay_is_frame_rate_independent_and_exact() {
        let tau = 0.5;
        let (mut x, mut v) = (0.0, 100.0);
        for _ in 0..60 {
            x += integrate_exponential_decay(&mut v, 1.0 / 60.0, tau);
        }
        let (mut x_coarse, mut v_coarse) = (0.0, 100.0);
        x_coarse += integrate_exponential_decay(&mut v_coarse, 1.0, tau);

        assert!((x - x_coarse).abs() < 1e-4, "{x} vs {x_coarse}");
        assert!((v - v_coarse).abs() < 1e-4, "{v} vs {v_coarse}");
        let expected = 100.0 * tau * (1.0 - (-1.0 / tau).exp());
        assert!((x - expected).abs() < 1e-4, "{x} vs {expected}");
    }

    #[test]
    fn a_finished_coast_is_dropped_below_the_shared_threshold() {
        assert!(!coast_is_finished(10.0, 0.5, 0.5));
        assert!(coast_is_finished(0.9, 0.5, 0.5));
        assert!(coast_is_finished(f32::NAN, 0.5, 0.5));
    }
}
