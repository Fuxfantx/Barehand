//! The opening film uses one egui timestamp per pass, from the first stroke to the sidebar handoff.

use barehand_ui::brand::LOCKUP_ASPECT;
use barehand_ui::brand_motion::{self, SplashFrame};
use egui::{Color32, Context, Id, LayerId, Order, Rect, Ui, vec2};

use super::App;

pub(super) struct Splash {
    start: f64,
    frame: SplashFrame,
}

impl Splash {
    fn new(now: f64) -> Self {
        Self {
            start: now,
            frame: brand_motion::splash_frame(0.0),
        }
    }

    /// Only the click/key that cuts the opening short belongs to the film. During the
    /// flight the window is interactive, including on the very next input event.
    fn advance(&mut self, now: f64, pressed: bool) -> bool {
        let elapsed = ((now - self.start).max(0.0) * 1000.0) as f32;
        let skip = pressed && elapsed < brand_motion::SKIP_TO_MS;
        self.frame = if skip {
            self.start = now - f64::from(brand_motion::SKIP_TO_MS) / 1000.0;
            brand_motion::splash_frame(brand_motion::SKIP_TO_MS)
        } else {
            brand_motion::splash_frame(elapsed)
        };
        skip || self.frame.blocks_input
    }
}

/// What the app needs to know before drawing its own surface.
pub(super) struct Gate {
    pub blocks_input: bool,
}

/// Whether the film runs at all. The reference skips it for automation and reduced motion.
pub(super) fn should_run() -> bool {
    if std::env::var_os("BAREHAND_SKIP_SPLASH").is_some() {
        return false;
    }
    if cfg!(debug_assertions) && std::env::var("BAREHAND_QA_DPR").is_ok_and(|value| value == "1") {
        return false;
    }
    if let Ok(value) = std::env::var("BAREHAND_REDUCED_MOTION") {
        return !matches!(value.trim(), "1" | "yes" | "true" | "on");
    }
    // Debug builds also exercise the opening film in remote sessions without Windows animations.
    cfg!(debug_assertions) || barehand_platform::system::animations_enabled()
}

pub(super) fn begin_frame(app: &mut App, ctx: &Context, ui: &mut Ui) -> Gate {
    if app.splash_considered && app.splash.is_none() {
        return Gate { blocks_input: false };
    }
    let now = ctx.input(|input| input.time);
    if !app.splash_considered {
        app.splash_considered = true;
        if should_run() {
            app.splash = Some(Splash::new(now));
        }
    }
    let Some(state) = &mut app.splash else {
        return Gate { blocks_input: false };
    };
    let pressed = ctx.input(|input| {
        input.pointer.any_pressed()
            || input
                .events
                .iter()
                .any(|event| matches!(event, egui::Event::Key { pressed: true, .. }))
    });
    let blocks_input = state.advance(now, pressed);
    if state.frame.done {
        // Clear ownership before the sidebar draws: it paints the very first settled frame.
        app.splash = None;
    } else {
        ctx.request_repaint();
    }
    if blocks_input {
        ui.disable();
    }
    Gate { blocks_input }
}

/// For a hidden sidebar there is no logo to take over, so shrink and fade in place.
fn flight(art: Rect, sidebar: Option<Rect>, k: f32) -> (Rect, f32) {
    if let Some(target) = sidebar {
        (art.lerp_towards(&target, k), 1.0)
    } else {
        (Rect::from_min_size(art.min, art.size() * (1.0 - 0.06 * k)), 1.0 - k)
    }
}

pub(super) fn draw(app: &mut App, ctx: &Context, window: Rect) {
    let Some(state) = &app.splash else { return };
    let frame = state.frame;
    let width = (window.width() * 0.56).min(600.0);
    let art = Rect::from_center_size(window.center(), vec2(width, width / LOCKUP_ASPECT));
    let sidebar = app
        .sidebar_brand_rect
        .filter(|rect| rect.is_positive() && window.intersects(*rect));
    let (current, opacity) = flight(art, sidebar, frame.flight);

    // No Area sizing pass or implicit fade: the veil owns every pixel from the very first pass.
    let mut painter = ctx.layer_painter(LayerId::new(Order::Tooltip, Id::unique("barehand-splash")));
    let bg = app.palette.bg;
    let alpha = (frame.veil * 2.55).round() as u8;
    painter.rect_filled(
        window,
        0.0,
        Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), alpha),
    );
    painter.multiply_opacity(opacity);
    // Rasterize once at the largest pen size instead of magnifying the edge texels.
    // Use the sidebar's exact raster for the final subpixel handoff.
    let raster_width = sidebar
        .filter(|target| (current.min - target.min).length() * ctx.pixels_per_point() < 1.0)
        .map_or(width * brand_motion::GROW, |target| target.width());
    app.brand.paint_splash(&painter, app.dark, current, raster_width, frame);
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    #[test]
    fn skip_completes_the_art_and_releases_following_input_during_flight() {
        let mut state = Splash::new(100.0);
        assert!(state.advance(100.25, false));
        assert_eq!(state.frame.t, 250.0);
        assert!(state.frame.pen > 0.0 && state.frame.pen < 1.0);
        assert!(state.advance(100.26, true));
        assert_eq!(state.frame, brand_motion::splash_frame(brand_motion::SKIP_TO_MS));
        assert_eq!(state.frame.word_wipe, 1.0);
        assert_eq!(state.frame.flight, 0.0);
        assert!(!state.advance(100.66, true));
        assert!(state.frame.flight > 0.0 && state.frame.flight < 1.0);
        assert!(!state.advance(101.12, false));
        assert!(state.frame.done);
    }

    #[test]
    fn flight_keeps_the_whole_logo_visible_until_the_sidebar_takes_over() {
        let art = Rect::from_center_size(pos2(600.0, 320.0), vec2(600.0, 600.0 / LOCKUP_ASPECT));
        let target = Rect::from_min_size(pos2(20.0, 10.0), vec2(27.0 * LOCKUP_ASPECT, 27.0));
        assert_eq!(flight(art, Some(target), 0.0), (art, 1.0));
        assert_eq!(flight(art, Some(target), 1.0), (target, 1.0));
        for step in 0..=100 {
            let k = step as f32 / 100.0;
            let (r, opacity) = flight(art, Some(target), k);
            assert_eq!(opacity, 1.0);
            assert!((r.aspect_ratio() - LOCKUP_ASPECT).abs() < 0.0001);
            let (hidden, opacity) = flight(art, None, k);
            assert_eq!(hidden.min, art.min);
            assert_eq!(opacity, 1.0 - k);
        }
    }
}
