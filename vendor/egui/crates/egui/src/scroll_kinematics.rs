//! Pure kinematic helpers shared by every kind of kinetic scrolling in egui.
//!
//! Wheel/touchpad inertia in [`crate::input_state`] and pointer release/rubber-band physics in
//! [`crate::containers::scroll_physics`] must have the same feel. Keeping the exact integration
//! here guarantees that they do, and that both are independent of the display frame rate.

/// Estimate a throw from chronological (start, end, displacement) packets. The
/// last uninterrupted stroke wins independently on each axis. A short quiet
/// period can just be a missing final frame; parking a finger brakes smoothly.
pub(crate) fn fling_velocity(
    time: f64,
    packets: impl Iterator<Item = (f64, f64, crate::Vec2)>,
) -> crate::Vec2 {
    const WINDOW: f64 = 0.080;
    let mut distance = crate::Vec2::ZERO;
    let mut first = [time; 2];
    let mut last = [time - WINDOW; 2];
    for (start, end, delta) in packets {
        if end < time - WINDOW || !delta.is_finite() {
            continue;
        }
        for axis in 0..2 {
            if delta[axis] == 0.0 {
                continue;
            }
            if distance[axis] * delta[axis] <= 0.0 {
                first[axis] = start;
                distance[axis] = 0.0;
            }
            distance[axis] += delta[axis];
            last[axis] = end;
        }
    }
    let mut velocity = crate::Vec2::ZERO;
    for axis in 0..2 {
        let elapsed = (last[axis] - first[axis]).max(1.0 / 240.0);
        let age = ((time - last[axis] - 0.020) / (WINDOW - 0.020)).clamp(0.0, 1.0);
        let gain = 1.0 - age * age * (3.0 - 2.0 * age);
        // A coalesced burst stamped with a single time is not arbitrarily fast.
        velocity[axis] = (distance[axis] / elapsed as f32).clamp(-6000.0, 6000.0) * gain as f32;
    }
    velocity
}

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

/// For speed `v`, dv/dt = -v/τ - a. Shifting by a·τ lets us reuse the exact
/// exponential integral. Only the last frame needs the time of the zero crossing.
pub(crate) fn integrate_touch_fling(velocity: &mut f32, dt: f32, tau: f32, braking: f32) -> f32 {
    let bias = braking * tau;
    if dt <= 0.0 || tau <= 0.0 || bias <= 0.0 || !bias.is_finite() {
        return integrate_exponential_decay(velocity, dt, tau);
    }
    let initial = *velocity;
    let speed = initial.abs();
    let mut shifted = speed + bias;
    let step = integrate_exponential_decay(&mut shifted, dt, tau);
    let distance = if shifted > bias {
        step - bias * dt
    } else {
        // Integrating past rest would start moving back towards the finger.
        tau * (speed - bias * (speed / bias).ln_1p())
    };
    *velocity = (shifted - bias).max(0.0).copysign(initial);
    distance.max(0.0).copysign(initial)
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
    fn release_is_rate_independent_brakes_and_turns_per_axis() {
        for hz in [30, 60, 90, 120, 144, 240] {
            let dt = 1.0 / f64::from(hz);
            let packets = || {
                (0..hz).map(|i| {
                    let start = f64::from(i) * dt;
                    (start, start + dt, crate::vec2(0.0, 1200.0 * dt as f32))
                })
            };
            assert!((fling_velocity(1.0, packets()).y - 1200.0).abs() < 0.01);
            assert_eq!(fling_velocity(1.1, packets()), crate::Vec2::ZERO);
            let last = (1.0, 1.01, crate::vec2(3.0, -4.0));
            let turn = fling_velocity(1.01, packets().chain([last]));
            assert!((turn - crate::vec2(300.0, -400.0)).length() < 0.001);
        }
    }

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
    fn touch_braking_lands_once_at_the_same_distance_on_slow_and_fast_displays() {
        for hz in [30, 60, 90, 120, 144, 240] {
            for speed in [-6000.0_f32, -1000.0, -100.0, 100.0, 1000.0, 6000.0] {
                let mut v = speed;
                let mut x = 0.0;
                for _ in 0..2 * hz {
                    let delta = integrate_touch_fling(&mut v, 1.0 / hz as f32, 0.320, 240.0);
                    assert!(delta * speed >= 0.0 && v * speed >= 0.0);
                    x += delta;
                }
                let mut one_step = speed;
                let expected = integrate_touch_fling(&mut one_step, 2.0, 0.320, 240.0);
                assert_eq!((v, one_step), (0.0, 0.0));
                assert!((x - expected).abs() < 0.02, "{hz}Hz: {x} vs {expected}");
            }
        }
    }

    #[test]
    fn a_finished_coast_is_dropped_below_the_shared_threshold() {
        assert!(!coast_is_finished(10.0, 0.5, 0.5));
        assert!(coast_is_finished(0.9, 0.5, 0.5));
        assert!(coast_is_finished(f32::NAN, 0.5, 0.5));
    }
}
