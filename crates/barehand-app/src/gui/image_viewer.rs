//! The image viewer behind message and composer thumbnails: zoom, pan, stepping through a
//! message's pictures, Save As, and copy to the Windows clipboard.

use super::attachments::{self, ImageRequest, ImageSource, LoadedImage};
use std::path::Path;
use std::sync::Arc;

use barehand_ui::fonts;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{ButtonKind, layout_text, paint_button_label, paint_galley};
use egui::{
    Area, Color32, Context, CursorIcon, FontId, Id, Order, Pos2, Rect, Sense, TextureHandle, TextureOptions, Ui,
    UiBuilder, Vec2,
};

struct ViewerImage {
    name: String,
    source: ImageSource,
}

pub(crate) struct ImageViewer {
    images: Vec<ViewerImage>,
    index: usize,
    texture: Option<TextureHandle>,
    retired: Option<TextureHandle>,
    loading: Option<ImageRequest<LoadedImage>>,
    bytes: Option<Arc<Vec<u8>>>,
    image_size: Vec2,
    zoom: f32,
    offset: Vec2,
    error: Option<String>,
    message: Option<String>,
}

impl ImageViewer {
    pub(crate) fn open_session(images_dir: &Path, names: Vec<String>, index: usize) -> Self {
        let images = names
            .into_iter()
            .map(|name| ViewerImage {
                source: ImageSource::Path(images_dir.join(&name)),
                name,
            })
            .collect();
        Self::open(images, index)
    }

    pub(crate) fn open_bytes(images: Vec<(String, Vec<u8>)>, index: usize) -> Self {
        let mut budget = attachments::MAX_IMAGE_BYTES * attachments::MAX_IMAGES;
        let images = images
            .into_iter()
            .map(|(name, bytes)| {
                // Keep the composer API, but never retain an unlimited caller-owned buffer.
                let bytes = if bytes.len() <= attachments::MAX_DECODE_BYTES && bytes.len() <= budget {
                    budget -= bytes.len();
                    bytes
                } else {
                    Vec::new()
                };
                ViewerImage {
                    name,
                    source: ImageSource::Bytes(Arc::new(bytes)),
                }
            })
            .collect();
        Self::open(images, index)
    }

    pub(crate) fn open_path(path: &Path) -> Self {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        Self::open(
            vec![ViewerImage {
                name,
                source: ImageSource::Path(path.to_path_buf()),
            }],
            0,
        )
    }

    fn open(images: Vec<ViewerImage>, index: usize) -> Self {
        let index = if images.is_empty() {
            0
        } else {
            index.min(images.len() - 1)
        };
        Self {
            images,
            index,
            texture: None,
            retired: None,
            loading: None,
            bytes: None,
            image_size: Vec2::ZERO,
            zoom: 1.0,
            offset: Vec2::ZERO,
            error: None,
            message: None,
        }
    }

    fn select(&mut self, index: usize) {
        if index < self.images.len() {
            self.index = index;
            self.retired = self.texture.take();
            self.loading = None;
            self.bytes = None;
            self.error = None;
            self.message = None;
            self.zoom = 1.0;
            self.offset = Vec2::ZERO;
        }
    }

    fn load_current(&mut self, ctx: &Context) {
        if self.texture.is_some() || self.error.is_some() || self.images.is_empty() {
            return;
        }
        if let Some(loading) = &self.loading {
            let Some(result) = loading.poll() else {
                return;
            };
            self.loading = None;
            match result {
                Ok(loaded) => {
                    self.image_size = Vec2::new(loaded.preview.size[0] as f32, loaded.preview.size[1] as f32);
                    self.texture = Some(ctx.load_texture("image-viewer", loaded.preview, TextureOptions::LINEAR));
                    self.bytes = Some(loaded.bytes);
                }
                Err(error) => self.error = Some(error),
            }
        } else {
            let max = ctx.input(|input| input.max_texture_side).clamp(1, 4096) as u32;
            self.loading = attachments::load_image(ctx, self.images[self.index].source.clone(), max);
            if self.loading.is_none() {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
    }

    fn save_current(&mut self) {
        let Some(image) = self.images.get(self.index) else {
            return;
        };
        let Some(bytes) = &self.bytes else {
            self.message = Some("Wait for the image to load.".into());
            return;
        };
        let name = Path::new(&image.name)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("image.png")
            .to_owned();
        let extension = Path::new(&name)
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("png")
            .to_ascii_lowercase();
        let (filter, pattern) = match extension.as_str() {
            "jpg" | "jpeg" => ("JPEG image", "*.jpg;*.jpeg"),
            "webp" => ("WebP image", "*.webp"),
            "gif" => ("GIF image", "*.gif"),
            "bmp" => ("Bitmap image", "*.bmp"),
            _ => ("PNG image", "*.png"),
        };
        match barehand_platform::dialog::save_file("Save image", &name, filter, pattern, &extension) {
            Ok(Some(path)) => match std::fs::write(&path, bytes.as_slice()) {
                Ok(()) => {
                    self.message = Some(format!("Saved {}", path.display()));
                    self.error = None;
                }
                Err(error) => self.error = Some(format!("The image could not be saved: {error}")),
            },
            Ok(None) => {}
            Err(error) => self.error = Some(error),
        }
    }

    fn copy_current(&mut self) {
        let Some(bytes) = &self.bytes else {
            self.message = Some("Wait for the image to load.".into());
            return;
        };
        match barehand_platform::clipboard::copy_image(bytes) {
            Ok(()) => {
                self.message = Some("Copied the image".to_owned());
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }

    pub(crate) fn draw(&mut self, ctx: &Context, viewport: Rect, _palette: Palette) -> bool {
        if self.images.is_empty() {
            return true;
        }
        // The stage is always black, so its chrome uses the dark palette in either theme.
        let palette = Palette::dark();
        self.retired = None;
        self.load_current(ctx);
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            return true;
        }
        if ctx.input(|input| input.key_pressed(egui::Key::ArrowLeft)) && self.index > 0 {
            self.select(self.index - 1);
            self.load_current(ctx);
        }
        if ctx.input(|input| input.key_pressed(egui::Key::ArrowRight)) && self.index + 1 < self.images.len() {
            self.select(self.index + 1);
            self.load_current(ctx);
        }
        let mut close = false;
        Area::new(Id::unique("image-viewer"))
            .order(Order::Foreground)
            .fixed_pos(viewport.min)
            .show(ctx, |ui| {
                ui.set_min_size(viewport.size());
                let painter = ui.painter().clone();
                painter.rect_filled(viewport, 0.0, Color32::from_black_alpha(250));
                let blocker = ui.interact(viewport, Id::unique("image-viewer-blocker"), Sense::click());
                if blocker.clicked() {
                    close = true;
                }
                let top = Rect::from_min_size(viewport.min, Vec2::new(viewport.width(), 44.0));
                let bottom = Rect::from_min_size(
                    Pos2::new(viewport.left(), viewport.bottom() - 52.0),
                    Vec2::new(viewport.width(), 52.0),
                );
                let image_area = Rect::from_min_max(
                    Pos2::new(viewport.left(), top.bottom()),
                    Pos2::new(viewport.right(), bottom.top()),
                );
                let fit = fit_scale(self.image_size, image_area);
                let name = self.images[self.index].name.as_str();
                let title = format!("{}  ·  {} / {}", name, self.index + 1, self.images.len());
                ui.scope_builder(UiBuilder::new().max_rect(top), |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(16.0);
                        let galley = layout_text(
                            ui.ctx(),
                            &title,
                            FontId::new(13.0, fonts::regular()),
                            palette.ink,
                            (viewport.width() - 260.0).max(80.0),
                            Some(20.0),
                        );
                        let size = galley.size();
                        paint_galley(
                            &ui.painter().clone(),
                            Pos2::new(viewport.left() + 16.0, viewport.top() + 12.0),
                            galley,
                        );
                        ui.allocate_space(Vec2::new(size.x + 20.0, 20.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(8.0);
                            if text_button(ui, "Close", palette) {
                                close = true;
                            }
                            if text_button(ui, "Copy", palette) {
                                self.copy_current();
                            }
                            if text_button(ui, "Save As", palette) {
                                self.save_current();
                            }
                        });
                    });
                });
                let area_response = ui.interact(image_area, Id::unique("image-viewer-area"), Sense::click_and_drag());
                if area_response.dragged() {
                    self.offset += area_response.drag_delta();
                }
                if self.texture.is_some() && area_response.hovered() {
                    let scroll = ui.input(|input| input.smooth_scroll_delta.y);
                    if scroll != 0.0 {
                        self.zoom = clamp_zoom(self.zoom * (scroll * 0.0015).exp(), fit);
                    }
                }
                if let Some(texture) = &self.texture {
                    let (width, height) = (self.image_size.x.max(1.0), self.image_size.y.max(1.0));
                    let scale = fit * self.zoom;
                    let center = image_area.center() + self.offset;
                    let draw_rect = Rect::from_center_size(center, Vec2::new(width, height) * scale);
                    let shape = egui::epaint::RectShape::filled(draw_rect, 0.0, Color32::WHITE)
                        .with_texture(texture.id(), Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)));
                    ui.painter_at(image_area).add(shape);
                } else if let Some(error) = &self.error {
                    ui.painter().text(
                        image_area.center(),
                        egui::Align2::CENTER_CENTER,
                        error,
                        FontId::new(14.0, fonts::regular()),
                        palette.muted,
                    );
                }
                ui.scope_builder(UiBuilder::new().max_rect(bottom), |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(16.0);
                        if text_button(ui, "Fit", palette) {
                            self.zoom = 1.0;
                            self.offset = Vec2::ZERO;
                        }
                        if text_button(ui, "1:1", palette) {
                            self.zoom = 1.0 / fit;
                            self.offset = Vec2::ZERO;
                        }
                        if text_button(ui, "−", palette) {
                            self.zoom = clamp_zoom(self.zoom / 1.25, fit);
                        }
                        if text_button(ui, "+", palette) {
                            self.zoom = clamp_zoom(self.zoom * 1.25, fit);
                        }
                        ui.add_space(8.0);
                        // The size the picture is drawn at against its own pixels, so 1:1 reads 100%.
                        let percent = format!("{:.0}%", fit * self.zoom * 100.0);
                        ui.label(egui::RichText::new(percent).size(12.0).color(palette.muted));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(8.0);
                            // A step that would do nothing is not offered.
                            if self.index + 1 < self.images.len() && text_button(ui, "Next", palette) {
                                self.select(self.index + 1);
                            }
                            if self.index > 0 && text_button(ui, "Previous", palette) {
                                self.select(self.index - 1);
                            }
                            if let Some(message) = &self.message {
                                ui.label(egui::RichText::new(message).size(12.0).color(palette.muted));
                            }
                        });
                    });
                });
            });
        close
    }
}

/// Fit never magnifies a small picture; it only shrinks one that is larger than the stage.
fn fit_scale(image_size: Vec2, area: Rect) -> f32 {
    (area.width() / image_size.x.max(1.0))
        .min(area.height() / image_size.y.max(1.0))
        .clamp(0.01, 1.0)
}

/// Zoom is stored relative to the fit factor, while the percentage and the controls are measured
/// against the image's own pixels. Clamp the drawn scale to 10%..4000% (or to the fit scale when
/// a large picture already fits below 10%), so the fixed relative clamp cannot hide the range or
/// magnify a small picture far past its own pixels.
fn clamp_zoom(zoom: f32, fit: f32) -> f32 {
    let fit = fit.clamp(0.01, 1.0);
    let min_scale = fit.min(0.1);
    zoom.clamp(min_scale / fit, 40.0 / fit)
}

fn text_button(ui: &mut Ui, label: &str, palette: Palette) -> bool {
    let width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::new(12.0, fonts::regular()), Color32::WHITE)
        .size()
        .x
        + 20.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width.max(34.0), 26.0), Sense::click());
    paint_button_label(
        ui,
        rect,
        &response,
        label,
        FontId::new(12.0, fonts::regular()),
        ButtonKind::Secondary,
        palette,
    );
    let clicked = response.clicked();
    response.on_hover_cursor(CursorIcon::PointingHand);
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_constructor_is_lazy_even_if_the_file_appears_later() {
        let root = std::env::temp_dir().join(format!("barehand-viewer-lazy-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("later.png");
        let _ = std::fs::remove_file(&path);
        let mut viewer = ImageViewer::open_session(&root, vec!["later.png".into()], 99);
        assert_eq!(viewer.index, 0);
        assert!(viewer.bytes.is_none());
        assert!(matches!(viewer.images[0].source, ImageSource::Path(_)));
        image::RgbaImage::from_pixel(8, 4, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .unwrap();
        let ctx = Context::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while viewer.texture.is_none() {
            viewer.load_current(&ctx);
            assert!(viewer.error.is_none(), "{:?}", viewer.error);
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(viewer.image_size, Vec2::new(8.0, 4.0));
        assert!(!viewer.bytes.as_ref().unwrap().is_empty());
        viewer.select(0);
        assert!(viewer.texture.is_none() && viewer.loading.is_none() && viewer.bytes.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn viewer_rejects_oversized_buffers_and_handles_empty_lists() {
        let viewer = ImageViewer::open_bytes(
            vec![("too-large".into(), vec![0; attachments::MAX_DECODE_BYTES + 1])],
            0,
        );
        let ImageSource::Bytes(bytes) = &viewer.images[0].source else {
            panic!("expected bytes");
        };
        assert!(bytes.is_empty());
        let mut empty = ImageViewer::open_bytes(Vec::new(), usize::MAX);
        empty.select(2);
        empty.load_current(&Context::default());
        assert_eq!(empty.index, 0);
    }

    #[test]
    fn fit_never_upscales_and_zoom_clamps_the_drawn_scale() {
        let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0));
        assert_eq!(fit_scale(Vec2::new(100.0, 50.0), area), 1.0);
        assert!((fit_scale(Vec2::new(800.0, 600.0), area) - 0.5).abs() < 1e-5);
        for fit in [0.01f32, 0.02, 0.05, 0.2, 0.5, 1.0] {
            let min_scale = fit.min(0.1);
            for requested in [0.0, 1.0, 1.0 / fit, 5000.0] {
                let zoom = clamp_zoom(requested, fit);
                let drawn = zoom * fit;
                assert!(
                    drawn >= min_scale - 1e-5 && drawn <= 40.0 + 1e-5,
                    "fit {fit}, requested {requested}: drawn scale {drawn} must stay within {min_scale}..40"
                );
            }
            // One-to-one must always be representable, not only for fits inside the old
            // relative 0.1..40 clamp.
            let one_to_one = 1.0 / fit;
            assert!((clamp_zoom(one_to_one, fit) - one_to_one).abs() < 1e-5);
        }
    }
}
