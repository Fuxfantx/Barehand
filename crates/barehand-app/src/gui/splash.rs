//! The opening film: FreeHand's mark written with a pen, the Barehand wordmark wiped in, and the
//! whole lockup flown to the sidebar logo. This mirrors the reference's single clock; the app owns
//! the overlay so it can sit above every other layer.

use std::time::{Duration, Instant};

use barehand_ui::brand::{LOCKUP_ASPECT, LOCKUP_HEIGHT, SPLASH_MARK_DY, film_mark_target, paint_film_mark};
use barehand_ui::brand_motion::{self, SplashFrame};
use egui::{Color32, Context, Id, Order, Rect, Sense, Ui, pos2, vec2};

use super::App;

/// One frame of the opening film's app-side state.
pub(super) struct Splash {
    start: Instant,
    flight_target: Option<Rect>,
    flight_measured: bool,
}

impl Splash {
    fn new(now: Instant) -> Self {
        Self {
            start: now,
            flight_target: None,
            flight_measured: false,
        }
    }

    fn elapsed_ms(&self, now: Instant) -> f32 {
        now.saturating_duration_since(self.start).as_secs_f32() * 1000.0
    }

    fn frame(&self, now: Instant) -> SplashFrame {
        brand_motion::splash_frame(self.elapsed_ms(now))
    }

    fn skip(&mut self, now: Instant) {
        if self.elapsed_ms(now) < brand_motion::SKIP_TO_MS {
            self.start = now
                .checked_sub(Duration::from_millis(brand_motion::SKIP_TO_MS as u64))
                .unwrap_or(now);
            self.flight_measured = false;
            self.flight_target = None;
        }
    }

    fn target(&mut self, sidebar: Option<Rect>, frame: &SplashFrame) -> Option<Rect> {
        if frame.flight > 0.0 {
            if !self.flight_measured {
                self.flight_target = sidebar;
                self.flight_measured = true;
            }
            self.flight_target
        } else {
            None
        }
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
    // The polish deliverable is a debug build and must show the film on a host whose Windows
    // animation-effects setting is off (as many QA/remote sessions are). The release build keeps
    // FreeHand's system reduced-motion gate.
    if cfg!(debug_assertions) {
        true
    } else {
        barehand_platform::system::animations_enabled()
    }
}

/// Start the film once, consume any skip input, and disable the app while the opaque part of the
/// splash is showing. The app is re-enabled at the flight, as the reference releases its overlay.
pub(super) fn begin_frame(app: &mut App, ctx: &Context, ui: &mut Ui) -> Gate {
    if !app.splash_considered {
        app.splash_considered = true;
        if should_run() {
            app.splash = Some(Splash::new(Instant::now()));
        }
    }
    let now = Instant::now();
    let skip = app.splash.is_some()
        && ctx.input(|input| {
            input.pointer.any_pressed()
                || input
                    .events
                    .iter()
                    .any(|event| matches!(event, egui::Event::Key { pressed: true, .. }))
        });
    if let Some(state) = app.splash.as_mut()
        && skip
    {
        state.skip(now);
    }
    let mut frame = app.splash.as_ref().map(|state| state.frame(now));
    if frame.is_some_and(|frame| frame.done) {
        app.splash = None;
        frame = None;
    }
    let blocks_input = frame.is_some_and(|frame| frame.blocks_input) || (skip && frame.is_some());
    if blocks_input {
        // The opaque splash covers the app for this whole interval, so the multiply-opacity that
        // `Ui::disable` applies is not visible. At the flight the app is re-enabled and the veil
        // fades over it, exactly as the reference does.
        ui.disable();
    }
    Gate { blocks_input }
}

fn lerp_rect(a: Rect, b: Rect, k: f32) -> Rect {
    let min = a.min + (b.min - a.min) * k;
    let max = a.max + (b.max - a.max) * k;
    Rect::from_min_max(min, max)
}

/// Paint the splash overlay above the app. The frame is recomputed from the same clock the app
/// gated on, so the mark/wordmark/flight never disagree with the input gate.
pub(super) fn draw(app: &mut App, ctx: &Context, window: Rect) {
    let Some(state) = app.splash.as_mut() else {
        return;
    };
    let now = Instant::now();
    let frame = state.frame(now);
    let target = state.target(app.sidebar_brand_rect, &frame);
    let palette = app.palette;
    let dark = app.dark;
    let brand = &mut app.brand;

    let art_width = (window.width() * 0.56).min(600.0);
    let art = Rect::from_center_size(window.center(), vec2(art_width, art_width / LOCKUP_ASPECT));
    let mut current = art;
    let mut opacity = 1.0;
    if let Some(target) = target {
        current = lerp_rect(art, target, frame.flight);
    } else if frame.flight > 0.0 {
        // The reference's no-sidebar fallback: fade and shrink .94 about the top-left.
        let scale = 1.0 - 0.06 * frame.flight;
        current = Rect::from_min_size(art.min, art.size() * scale);
        opacity = 1.0 - frame.flight;
    }

    egui::Area::new(Id::unique("barehand-splash"))
        .order(Order::Tooltip)
        .fixed_pos(window.min)
        .interactable(false)
        .show(ctx, |ui| {
            let _ = ui.allocate_exact_size(window.size(), Sense::hover());
            // Keep the opening frame fully opaque in the app's own theme colour. A partially
            // transparent veil over the OS-provided surface produced a black/white seam for one
            // or two frames; the theme background is the only correct backdrop.
            let veil = if frame.flight > 0.0 {
                (frame.veil / 100.0 * 255.0).round() as u8
            } else {
                255
            };
            let backdrop = Color32::from_rgba_unmultiplied(palette.bg.r(), palette.bg.g(), palette.bg.b(), veil);
            ui.painter().rect_filled(window, 0.0, backdrop);

            let painter = if opacity < 1.0 {
                let mut painter = ui.painter().clone();
                painter.multiply_opacity(opacity);
                painter
            } else {
                ui.painter().clone()
            };

            let (target_center, target_height) = film_mark_target(current);
            let initial = pos2(
                current.center().x,
                target_center.y + SPLASH_MARK_DY * current.height() / LOCKUP_HEIGHT,
            );
            let centre = target_center + (initial - target_center) * frame.shift;
            let height = target_height * frame.mark_scale;
            if frame.pen >= 1.0 {
                // The pen trace is a centre-line approximation; once the pen has written the whole
                // mark, the film's actual one-contour outline replaces it (this also closes the
                // loop that the uniform nib would otherwise leave open).
                if let Some(texture) = brand.film_mark(ui.ctx(), height) {
                    let size = texture.size_vec2();
                    let width = height * size.x / size.y.max(1.0);
                    painter.add(egui::Shape::image(
                        texture.id(),
                        Rect::from_center_size(centre, vec2(width, height)),
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        Color32::WHITE,
                    ));
                } else {
                    paint_film_mark(&painter, centre, height, frame.pen);
                }
            } else {
                paint_film_mark(&painter, centre, height, frame.pen);
            }

            if let Some(texture) =
                brand.splash_wordmark(ui.ctx(), dark, art.width(), frame.word_edge, frame.word_opacity)
            {
                painter.add(egui::Shape::image(
                    texture.id(),
                    current,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                ));
            }
        });
}
