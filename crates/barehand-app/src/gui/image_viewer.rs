//! The image viewer behind message and composer thumbnails: zoom, pan, stepping through a
//! message's pictures, Save As, and copy to the Windows clipboard.

use super::attachments::{self, ImageRequest, ImageSource, LoadedImage};
use crate::gui::background::Worker;
use barehand_platform::clipboard::{self, PreparedImage};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;

use barehand_ui::fonts;
use barehand_ui::motion;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{ButtonKind, paint_button_label, paint_galley_text_band_centered, truncated_line};
use egui::{
    Area, Color32, Context, CursorIcon, FontId, Id, Order, Pos2, Rect, Sense, TextureHandle, TextureOptions, Ui,
    UiBuilder, Vec2,
};

struct ViewerImage {
    name: String,
    source: ImageSource,
}

/// Save As belongs to the window. Closing the overlay must neither forget an I/O error
/// nor let the application exit while a replacement is pending.
pub(super) struct SaveJob {
    source: std::sync::Weak<Vec<u8>>,
    status: String,
    worker: Worker<Result<String, String>>,
}

impl SaveJob {
    pub(super) fn belongs_to(&self, viewer: &ImageViewer) -> bool {
        viewer
            .bytes
            .as_ref()
            .is_some_and(|bytes| Arc::as_ptr(bytes) == self.source.as_ptr())
    }

    pub(super) fn poll(&self) -> Option<Result<String, String>> {
        match self.worker.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("The save worker stopped.".into())),
        }
    }
}

/// An explicit copy outlives the viewer, but must never overwrite a later clipboard action.
pub(super) struct CopyJob {
    sequence: u32,
    source: std::sync::Weak<Vec<u8>>,
    worker: Worker<Result<PreparedImage, String>>,
}

impl CopyJob {
    pub(super) fn belongs_to(&self, viewer: &ImageViewer) -> bool {
        viewer
            .bytes
            .as_ref()
            .is_some_and(|bytes| Arc::as_ptr(bytes) == self.source.as_ptr())
    }

    pub(super) fn poll(&self) -> Option<Result<(), String>> {
        Some(match self.worker.try_recv() {
            Ok(result) => result.and_then(|prepared| match prepared.copy_if_unchanged(self.sequence)? {
                true => Ok(()),
                false => Err("Image copy cancelled: the clipboard or foreground window changed.".into()),
            }),
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("The image copy worker stopped.".into()),
        })
    }
}

pub(crate) struct ImageViewer {
    images: Vec<ViewerImage>,
    index: usize,
    texture: Option<TextureHandle>,
    retired: Option<TextureHandle>,
    loading: Option<ImageRequest<LoadedImage>>,
    bytes: Option<Arc<Vec<u8>>>,
    /// The drawn texture's dimensions (the preview, downscaled to the texture limit).
    image_size: Vec2,
    /// The original picture's pixel dimensions; zoom percentages are measured against these.
    original_size: Vec2,
    zoom: f32,
    offset: Vec2,
    load_error: Option<String>,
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

    pub(crate) fn open_bytes(images: Vec<(String, Arc<Vec<u8>>)>, index: usize) -> Self {
        let mut budget = attachments::MAX_IMAGE_BYTES * attachments::MAX_IMAGES;
        let images = images
            .into_iter()
            .map(|(name, bytes)| {
                let bytes = if bytes.len() <= attachments::MAX_DECODE_BYTES && bytes.len() <= budget {
                    budget -= bytes.len();
                    bytes
                } else {
                    Arc::default()
                };
                ViewerImage {
                    name,
                    source: ImageSource::Bytes(bytes),
                }
            })
            .collect();
        Self::open(images, index)
    }

    pub(super) fn open_reply(reply: crate::gui::reply_images::ReplyImage) -> Self {
        let name = reply
            .source
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "image.png".into());
        Self::open(
            vec![ViewerImage {
                name,
                source: ImageSource::Reply(reply),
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
            original_size: Vec2::ZERO,
            zoom: 1.0,
            offset: Vec2::ZERO,
            error: None,
            load_error: None,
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
            self.load_error = None;
            self.message = None;
            self.image_size = Vec2::ZERO;
            self.original_size = Vec2::ZERO;
            self.zoom = 1.0;
            self.offset = Vec2::ZERO;
        }
    }

    fn load_current(&mut self, ctx: &Context) {
        if self.texture.is_some() || self.load_error.is_some() || self.images.is_empty() {
            return;
        }
        if let Some(loading) = &self.loading {
            let Some(result) = loading.poll() else {
                return;
            };
            self.loading = None;
            match result {
                Ok(loaded) => {
                    if loaded.thumbnail_only {
                        let name = &mut self.images[self.index].name;
                        let stem = Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("image");
                        *name = format!("{stem}-thumbnail.png");
                    }
                    self.image_size = Vec2::new(loaded.preview.size[0] as f32, loaded.preview.size[1] as f32);
                    self.original_size = Vec2::new(loaded.original[0] as f32, loaded.original[1] as f32);
                    self.texture = Some(ctx.load_texture("image-viewer", loaded.preview, TextureOptions::LINEAR));
                    self.bytes = Some(loaded.bytes);
                }
                Err(error) => self.load_error = Some(error),
            }
        } else {
            let max = ctx.input(|input| input.max_texture_side).clamp(1, 4096) as u32;
            self.loading = attachments::load_image(ctx, self.images[self.index].source.clone(), max);
            if self.loading.is_none() {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
    }

    fn save_current(&mut self, ctx: &Context, saving: &mut Option<SaveJob>) {
        if saving.is_some() {
            return;
        }
        let Some(image) = self.images.get(self.index) else {
            return;
        };
        if self.bytes.is_none() {
            self.message = Some("Wait for the image to load.".into());
            return;
        }
        let name = Path::new(&image.name)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("image.png");
        let extension = Path::new(name)
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("png")
            .to_ascii_lowercase();
        let (filter, pattern, default_extension) = save_filter(&extension);
        match barehand_platform::dialog::save_file("Save image", name, &filter, &pattern, &default_extension) {
            Ok(Some(path)) => *saving = self.start_save(ctx, path),
            Ok(None) => {}
            Err(error) => {
                self.error = Some(error);
                self.message = None;
            }
        }
    }

    fn start_save(&mut self, ctx: &Context, destination: PathBuf) -> Option<SaveJob> {
        let bytes = self.bytes.clone()?;
        let source = Arc::downgrade(&bytes);
        let status = format!("Saving {}…", destination.display());
        self.message = None;
        self.error = None;
        match Worker::spawn(ctx, "barehand-image-save", move |_, done| {
            let result = barehand_core::paths::atomic_replace(&destination, &bytes)
                .map(|()| format!("Saved {}", destination.display()))
                .map_err(|error| format!("The image could not be saved to {}: {error}", destination.display()));
            let _ = done.send(result);
        }) {
            Ok(worker) => Some(SaveJob { source, status, worker }),
            Err(error) => {
                self.error = Some(format!("Could not start the save worker: {error}"));
                None
            }
        }
    }

    fn copy_current(&mut self, ctx: &Context, pending: &mut Option<CopyJob>) {
        if pending.as_ref().is_some_and(|job| job.belongs_to(self)) {
            return;
        }
        let Some(bytes) = self.bytes.clone() else {
            self.message = Some("Wait for the image to load.".into());
            return;
        };
        let sequence = clipboard::sequence_number();
        let source = Arc::downgrade(&bytes);
        self.error = None;
        self.message = None;
        match Worker::spawn(ctx, "barehand-image-copy", move |cancel, done| {
            if !cancel.is_cancelled() {
                let _ = done.send(clipboard::prepare_image(&bytes));
            }
        }) {
            Ok(worker) => {
                *pending = Some(CopyJob {
                    sequence,
                    source,
                    worker,
                })
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    pub(super) fn finished(&mut self, result: Result<String, String>) {
        match result {
            Ok(message) => {
                self.message = Some(message);
                self.error = None;
            }
            Err(error) => {
                self.error = Some(error);
                self.message = None;
            }
        }
    }

    pub(super) fn draw(
        &mut self,
        ctx: &Context,
        viewport: Rect,
        copying: &mut Option<CopyJob>,
        saving: &mut Option<SaveJob>,
    ) -> bool {
        if self.images.is_empty() {
            return true;
        }
        // The stage is always black, so its chrome uses the dark palette in either theme.
        let palette = Palette::dark();
        self.retired = None;
        // The viewer owns navigation even at a boundary: an extra arrow must
        // not move the composer caret. Start only the selected image's read.
        let (close, left, right) = ctx.input_mut(|input| {
            let mut take = |key| input.consume_key(egui::Modifiers::NONE, key);
            (
                take(egui::Key::Escape),
                take(egui::Key::ArrowLeft),
                take(egui::Key::ArrowRight),
            )
        });
        if close {
            return true;
        }
        if left && !right && self.index > 0 {
            self.select(self.index - 1);
        } else if right && !left && self.index + 1 < self.images.len() {
            self.select(self.index + 1);
        }
        self.load_current(ctx);
        let mut close = false;
        let entrance_id = Id::unique("image-viewer").with("enter");
        Area::new(Id::unique("image-viewer"))
            .fade_in(false)
            .order(Order::Foreground)
            .fixed_pos(viewport.min)
            .show(ctx, |ui| {
                // The viewer fades and comes forward on the shared swift clock, and its closing
                // frame is replayed by the foreground sweep; egui's own area fade stays off.
                ui.multiply_opacity(motion::appear(ctx, entrance_id));
                ui.set_min_size(viewport.size());
                let painter = ui.painter().clone();
                painter.rect_filled(viewport, 0.0, Color32::from_black_alpha(250));
                let blocker = ui.interact(viewport, Id::unique("image-viewer-blocker"), Sense::click());
                if blocker.clicked() {
                    close = true;
                }
                // The near-opaque backdrop stays put; only the viewer's own chrome and picture
                // come forward as a sheet.
                let sheet_mark = motion::mark(ctx, ui.layer_id());
                let ppp = ui.ctx().pixels_per_point();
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
                ui.scope_builder(
                    UiBuilder::new().max_rect(top).layout(egui::Layout::right_to_left(egui::Align::Center)),
                    |ui| {
                        ui.add_space(8.0);
                        if text_button(ui, "Close", palette) {
                            close = true;
                        }
                        if text_button(ui, "Copy", palette) {
                            self.copy_current(ui.ctx(), copying);
                        }
                        if text_button(ui, "Save As", palette) {
                            self.save_current(ui.ctx(), saving);
                        }
                        let mut slot = ui.available_rect_before_wrap();
                        slot.min.x += 16.0;
                        if slot.is_positive() {
                            let name = &self.images[self.index].name;
                            let title = format!("{}  ·  {} / {}", name, self.index + 1, self.images.len());
                            let font = FontId::new(13.0, fonts::regular());
                            let galley = truncated_line(ui.ctx(), &title, font, palette.ink, slot.width());
                            if galley.elided {
                                ui.interact(slot, Id::unique("image-viewer-title"), Sense::hover()).on_hover_text(title);
                            }
                            paint_galley_text_band_centered(&ui.painter_at(slot), slot.left(), top.center().y, galley);
                        }
                    },
                );
                let area_response = ui.interact(image_area, Id::unique("image-viewer-area"), Sense::click_and_drag());
                if area_response.dragged() {
                    self.offset += area_response.drag_delta();
                }
                // A plain click dismisses wherever it lands, as on the backdrop around the picture;
                // only a drag pans.
                if area_response.clicked() {
                    close = true;
                }
                if self.texture.is_some() && area_response.hovered() {
                    ui.input_mut(|input| {
                        let focus = input.pointer.hover_pos().unwrap_or(image_area.center()) - image_area.center();
                        input.consume_vertical_wheel(|delta| {
                            let zoom = clamp_zoom(self.zoom * (delta * 0.0015).exp(), fit);
                            self.offset = zoom_offset(self.offset, focus, zoom / self.zoom);
                            let limit = zoom == self.zoom;
                            self.zoom = zoom;
                            limit
                        });
                    });
                }
                if let Some(texture) = &self.texture {
                    let (width, height) = (self.image_size.x.max(1.0), self.image_size.y.max(1.0));
                    let scale = fit * self.zoom;
                    let center = image_area.center() + self.offset;
                    let draw_rect = Rect::from_center_size(center, Vec2::new(width, height) * scale);
                    let shape = egui::epaint::RectShape::filled(draw_rect, 0.0, Color32::WHITE)
                        .with_texture(texture.id(), Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)));
                    ui.painter_at(image_area).add(shape);
                } else if let Some(error) = &self.load_error {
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
                            // One original pixel per physical pixel: the preview may be a
                            // downscaled stand-in, and the window's DPI scales points.
                            let native = native_scale(self.image_size, self.original_size, ppp);
                            self.zoom = clamp_zoom(native / fit, fit);
                            self.offset = Vec2::ZERO;
                        }
                        if text_button(ui, "−", palette) {
                            self.zoom = clamp_zoom(self.zoom / 1.25, fit);
                        }
                        if text_button(ui, "+", palette) {
                            self.zoom = clamp_zoom(self.zoom * 1.25, fit);
                        }
                        ui.add_space(8.0);
                        // Physical pixels per original pixel, so 1:1 reads 100% at every DPI and
                        // for a preview that had to be downscaled.
                        let downscaled = preview_is_downscaled(self.image_size, self.original_size);
                        let percent = zoom_label(fit * self.zoom, self.image_size, self.original_size, ppp);
                        let percent_label = ui.label(egui::RichText::new(percent).size(12.0).color(palette.muted));
                        if downscaled {
                            percent_label.on_hover_text(
                                "Zoom is measured in original pixels, but the picture is drawn from a downscaled preview copy, so fine detail is limited to the preview resolution.",
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(8.0);
                            // A step that would do nothing is not offered.
                            if self.index + 1 < self.images.len() && text_button(ui, "Next", palette) {
                                self.select(self.index + 1);
                                self.load_current(ui.ctx());
                            }
                            if self.index > 0 && text_button(ui, "Previous", palette) {
                                self.select(self.index - 1);
                                self.load_current(ui.ctx());
                            }
                            // A failed Save As or Copy belongs beside the loaded picture; the
                            // error line takes the slot over any earlier success message.
                            let status = if let Some(job) = saving {
                                Some((job.status.as_str(), palette.muted))
                            } else if copying.as_ref().is_some_and(|job| job.belongs_to(self)) {
                                Some(("Copying image…", palette.muted))
                            } else {
                                self.error
                                    .as_deref()
                                    .map(|error| (error, palette.amber))
                                    .or_else(|| self.message.as_deref().map(|message| (message, palette.muted)))
                            };
                            if let Some((status, color)) = status {
                                ui.add(egui::Label::new(egui::RichText::new(status).size(12.0).color(color)).truncate());
                            }
                        });
                    });
                });
                motion::Entrance::swift(entrance_id).dialog(ctx, ui.layer_id(), sheet_mark, viewport.center());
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
fn zoom_offset(offset: Vec2, focus: Vec2, ratio: f32) -> Vec2 {
    offset + (focus - offset) * (1.0 - ratio)
}

fn clamp_zoom(zoom: f32, fit: f32) -> f32 {
    let fit = fit.clamp(0.01, 1.0);
    let min_scale = fit.min(0.1);
    zoom.clamp(min_scale / fit, 40.0 / fit)
}

/// The original picture's pixels per preview texture texel. It exceeds one when the loader
/// downscaled the picture to the texture limit, so one texel stands for several real pixels.
fn original_per_texel(preview: Vec2, original: Vec2) -> f32 {
    let ratio = |original: f32, preview: f32| {
        if preview > 0.0 && original > 0.0 {
            original / preview
        } else {
            1.0
        }
    };
    ratio(original.x, preview.x).max(ratio(original.y, preview.y))
}

/// Whether the drawn texture is a downscaled stand-in for a larger original picture.
fn preview_is_downscaled(preview: Vec2, original: Vec2) -> bool {
    original_per_texel(preview, original) > 1.01
}

/// The footer zoom label. A downscaled preview says so (with a hover explanation) rather than
/// claiming unqualified `100%` when only the preview copy's geometry is 1:1.
fn zoom_label(scale: f32, preview: Vec2, original: Vec2, pixels_per_point: f32) -> String {
    let percent = drawn_percent(scale, preview, original, pixels_per_point);
    if preview_is_downscaled(preview, original) {
        format!("{percent:.0}% · preview")
    } else {
        format!("{percent:.0}%")
    }
}

/// Points per preview texel that draw one original pixel per physical pixel.
fn native_scale(preview: Vec2, original: Vec2, pixels_per_point: f32) -> f32 {
    original_per_texel(preview, original) / pixels_per_point.clamp(0.05, 16.0)
}

/// The drawn scale as physical pixels per original pixel, in percent. Uses the original
/// dimensions and the window DPI, so 1:1 reads 100% even for a downscaled preview.
fn drawn_percent(scale: f32, preview: Vec2, original: Vec2, pixels_per_point: f32) -> f32 {
    let ppp = pixels_per_point.clamp(0.05, 16.0);
    scale * ppp / original_per_texel(preview, original) * 100.0
}

/// Save As writes the original bytes unmodified, so the default filter and extension must
/// describe the file's own format rather than promising PNG for non-PNG bytes.
fn save_filter(extension: &str) -> (String, String, String) {
    let (label, pattern): (&str, String) = match extension {
        "jpg" | "jpeg" => ("JPEG image", "*.jpg;*.jpeg".into()),
        "png" => ("PNG image", "*.png".into()),
        "webp" => ("WebP image", "*.webp".into()),
        "gif" => ("GIF image", "*.gif".into()),
        "bmp" => ("Bitmap image", "*.bmp".into()),
        "tif" | "tiff" => ("TIFF image", "*.tif;*.tiff".into()),
        "avif" => ("AVIF image", "*.avif".into()),
        "" => return ("PNG image".into(), "*.png".into(), "png".into()),
        other => ("Image file", format!("*.{other}")),
    };
    (label.into(), pattern, extension.into())
}

fn button_width(ui: &Ui, label: &str) -> f32 {
    (ui.painter()
        .layout_no_wrap(label.to_owned(), FontId::new(12.0, fonts::regular()), Color32::WHITE)
        .size()
        .x
        + 20.0)
        .max(34.0)
}

fn text_button(ui: &mut Ui, label: &str, palette: Palette) -> bool {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(button_width(ui, label), 26.0), Sense::click());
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
            assert!(viewer.load_error.is_none(), "{:?}", viewer.load_error);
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
    fn asynchronous_clipboard_feedback_belongs_only_to_the_same_image() {
        let ctx = Context::default();
        let source = Arc::new(vec![1, 2, 3]);
        let job = CopyJob {
            sequence: 0,
            source: Arc::downgrade(&source),
            worker: Worker::spawn(&ctx, "test-image-copy", |_, _| {}).unwrap(),
        };
        let mut viewer = ImageViewer::open_bytes(vec![("same name".into(), source.clone())], 0);
        viewer.bytes = Some(source);
        assert!(job.belongs_to(&viewer));
        viewer.select(0);
        assert!(!job.belongs_to(&viewer));
        viewer.bytes = Some(Arc::new(vec![1, 2, 3]));
        assert!(!job.belongs_to(&viewer));
    }

    #[test]
    fn viewer_rejects_oversized_buffers_and_handles_empty_lists() {
        let viewer = ImageViewer::open_bytes(
            vec![("too-large".into(), Arc::new(vec![0; attachments::MAX_DECODE_BYTES + 1]))],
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
    fn one_to_one_accounts_for_downscaled_previews_and_window_scale() {
        // A 4096 px picture previewed at 2048 texels: native one-to-one is two points per texel.
        let preview = Vec2::new(2048.0, 1024.0);
        let original = Vec2::new(4096.0, 2048.0);
        assert!((native_scale(preview, original, 1.0) - 2.0).abs() < 1e-5);
        assert!((drawn_percent(2.0, preview, original, 1.0) - 100.0).abs() < 1e-3);
        // A 200 px picture at 150% window scaling: one original pixel is 1/1.5 points.
        let square = Vec2::splat(200.0);
        let native = native_scale(square, square, 1.5);
        assert!((native - 1.0 / 1.5).abs() < 1e-5);
        assert!((drawn_percent(native, square, square, 1.5) - 100.0).abs() < 1e-3);
        // A fit-to-stage preview of the downscaled picture reads 50% at half scale.
        assert!((drawn_percent(1.0, preview, original, 1.0) - 50.0).abs() < 1e-3);
    }

    #[test]
    fn zoom_preserves_the_pixel_under_the_pointer_after_panning() {
        let offset = Vec2::new(17.0, -23.0);
        let focus = Vec2::new(63.0, 10.0);
        let enlarged = zoom_offset(offset, focus, 2.0);
        assert_eq!((focus - enlarged) / 2.0, focus - offset);
        assert_eq!(zoom_offset(enlarged, focus, 0.5), offset);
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

    #[test]
    fn save_filter_matches_the_bytes_extension() {
        assert_eq!(
            save_filter("jpg"),
            ("JPEG image".into(), "*.jpg;*.jpeg".into(), "jpg".into())
        );
        assert_eq!(save_filter("tiff").1, "*.tif;*.tiff");
        assert_eq!(
            save_filter("jfif"),
            ("Image file".into(), "*.jfif".into(), "jfif".into())
        );
        assert_eq!(save_filter(""), ("PNG image".into(), "*.png".into(), "png".into()));
    }

    #[test]
    fn viewer_consumes_escape_and_step_keys_it_handles() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let mut viewer = ImageViewer::open_bytes(
            vec![("a.png".into(), Arc::new(vec![1])), ("b.png".into(), Arc::new(vec![2]))],
            0,
        );
        viewer.texture = Some(ctx.load_texture(
            "test-viewer-keys",
            egui::ColorImage::from_rgba_unmultiplied([2, 2], &[255; 16]),
            TextureOptions::LINEAR,
        ));
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        for (event, expected_index) in [(key(egui::Key::ArrowRight), 1), (key(egui::Key::ArrowRight), 1)] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(viewport),
                    events: vec![event],
                    ..Default::default()
                },
                |ui| {
                    let closed = viewer.draw(ui.ctx(), viewport, &mut None, &mut None);
                    assert!(!closed);
                    assert!(
                        !ui.input(|input| input.key_pressed(egui::Key::ArrowRight)),
                        "handled arrow key must be consumed"
                    );
                },
            );
            output.textures_delta.clear();
            assert_eq!(viewer.index, expected_index);
        }
        let mut closed = false;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(viewport),
                events: vec![key(egui::Key::Escape)],
                ..Default::default()
            },
            |ui| {
                closed = viewer.draw(ui.ctx(), viewport, &mut None, &mut None);
                assert!(!ui.input(|input| input.key_pressed(egui::Key::Escape)));
            },
        );
        output.textures_delta.clear();
        assert!(closed);
    }

    fn find_text(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<(Pos2, Vec2, String)> {
        fn walk(shape: &egui::Shape, needle: &str) -> Option<(Pos2, Vec2, String)> {
            match shape {
                egui::Shape::Text(text) if text.galley.job.text.contains(needle) => {
                    Some((text.pos, text.galley.size(), text.galley.job.text.to_string()))
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| walk(shape, needle)),
                _ => None,
            }
        }
        shapes.iter().find_map(|shape| walk(&shape.shape, needle))
    }

    fn viewer_frame(
        viewer: &mut ImageViewer,
        ctx: &Context,
        time: f64,
        events: Vec<egui::Event>,
    ) -> Vec<egui::epaint::ClippedShape> {
        viewer_frame_with_save(viewer, ctx, time, events, &mut None)
    }

    fn viewer_frame_with_save(
        viewer: &mut ImageViewer,
        ctx: &Context,
        time: f64,
        events: Vec<egui::Event>,
        saving: &mut Option<SaveJob>,
    ) -> Vec<egui::epaint::ClippedShape> {
        let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0));
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(viewport),
                time: Some(time),
                predicted_dt: 1.0 / 60.0,
                events,
                ..Default::default()
            },
            |ui| {
                viewer.draw(ui.ctx(), viewport, &mut None, saving);
            },
        );
        output.textures_delta.clear();
        output.shapes
    }

    #[test]
    fn one_to_one_label_marks_a_downscaled_preview() {
        let downscaled_preview = Vec2::new(2048.0, 1024.0);
        let original = Vec2::new(4096.0, 2048.0);
        assert!(preview_is_downscaled(downscaled_preview, original));
        assert!(!preview_is_downscaled(Vec2::new(200.0, 200.0), Vec2::new(200.0, 200.0)));
        assert_eq!(
            zoom_label(
                native_scale(downscaled_preview, original, 1.0),
                downscaled_preview,
                original,
                1.0
            ),
            "100% · preview"
        );
        assert_eq!(
            zoom_label(1.0 / 1.5, Vec2::splat(200.0), Vec2::splat(200.0), 1.5),
            "100%"
        );

        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let mut viewer = ImageViewer::open_bytes(vec![("wide.png".into(), Arc::new(vec![1, 2, 3]))], 0);
        viewer.image_size = downscaled_preview;
        viewer.original_size = original;
        viewer.texture = Some(ctx.load_texture(
            "test-viewer-preview",
            egui::ColorImage::from_rgba_unmultiplied([2, 2], &[255; 16]),
            TextureOptions::LINEAR,
        ));
        let _ = viewer_frame(&mut viewer, &ctx, 0.0, Vec::new());
        let first = viewer_frame(&mut viewer, &ctx, 0.05, Vec::new());
        let (pos, size, _) = find_text(&first, "1:1").expect("the 1:1 button label is painted");
        let button_center = pos + Vec2::new(size.x * 0.5, size.y * 0.5);
        let down = egui::Event::PointerButton {
            pos: button_center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Default::default(),
        };
        let up = egui::Event::PointerButton {
            pos: button_center,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Default::default(),
        };
        viewer_frame(
            &mut viewer,
            &ctx,
            0.1,
            vec![egui::Event::PointerMoved(button_center), down],
        );
        let _ = viewer_frame(&mut viewer, &ctx, 0.15, vec![up]);
        let shapes = viewer_frame(&mut viewer, &ctx, 0.2, Vec::new());
        let (label_pos, label_size, label_text) =
            find_text(&shapes, "100%").expect("the zoom percentage label is painted");
        assert_eq!(label_text, "100% · preview");

        // The label carries a hover explanation of the downscaled copy.
        let label_center = label_pos + Vec2::new(label_size.x * 0.5, label_size.y * 0.5);
        let mut tooltip_found = false;
        for step in 1..=20 {
            let events = if step == 1 {
                vec![egui::Event::PointerMoved(label_center)]
            } else {
                Vec::new()
            };
            let shapes = viewer_frame(&mut viewer, &ctx, 0.2 + step as f64 * 0.05, events);
            if find_text(&shapes, "downscaled preview copy").is_some() {
                tooltip_found = true;
                break;
            }
        }
        assert!(
            tooltip_found,
            "hovering the preview zoom label explains the downscaled copy"
        );

        // An image whose preview is not downscaled keeps the plain percentage label.
        let mut plain = ImageViewer::open_bytes(vec![("small.png".into(), Arc::new(vec![1]))], 0);
        plain.image_size = Vec2::splat(200.0);
        plain.original_size = Vec2::splat(200.0);
        plain.texture = Some(ctx.load_texture(
            "test-viewer-plain",
            egui::ColorImage::from_rgba_unmultiplied([2, 2], &[255; 16]),
            TextureOptions::LINEAR,
        ));
        plain.zoom = 1.0;
        let _ = viewer_frame(&mut plain, &ctx, 5.0, Vec::new());
        let shapes = viewer_frame(&mut plain, &ctx, 5.1, Vec::new());
        assert!(find_text(&shapes, "preview").is_none());
        assert!(find_text(&shapes, "100%").is_some());
    }

    #[test]
    fn save_as_writes_on_a_worker_and_reports_failure_and_success_with_paths() {
        use std::time::{Duration, Instant};

        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let root = std::env::temp_dir().join(format!(
            "barehand-viewer-save-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let payload = vec![137u8, 80, 78, 71, 13, 10, 26, 10];
        let bytes = Arc::new(payload.clone());
        let mut viewer = ImageViewer::open_bytes(vec![("pic.png".into(), bytes.clone())], 0);
        viewer.bytes = Some(bytes);
        viewer.image_size = Vec2::new(8.0, 4.0);
        viewer.texture = Some(ctx.load_texture(
            "test-viewer-save",
            egui::ColorImage::from_rgba_unmultiplied([2, 2], &[255; 16]),
            TextureOptions::LINEAR,
        ));

        // Failure: the destination's parent folder does not exist, so the worker write fails.
        // Warm up the Area so its shapes paint rather than Noop on the first frame.
        let _ = viewer_frame(&mut viewer, &ctx, -0.1, Vec::new());
        let bad_dest = root.join("missing-folder").join("out.png");
        let started = Instant::now();
        let mut saving = viewer.start_save(&ctx, bad_dest.clone());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "start_save must not wait on the write"
        );
        assert!(saving.as_ref().unwrap().belongs_to(&viewer));
        assert!(
            viewer.error.is_none() && viewer.message.is_none(),
            "no result before polling"
        );
        // The viewer keeps drawing and stays interactive while the write runs.
        let shapes = viewer_frame_with_save(&mut viewer, &ctx, 0.0, Vec::new(), &mut saving);
        assert!(find_text(&shapes, "Saving").is_some());
        viewer.finished(saving.unwrap().worker.finish_writer().unwrap());
        let error = viewer.error.as_deref().expect("failure reported in viewer error");
        assert!(error.contains(&bad_dest.display().to_string()), "{error}");
        assert!(viewer.message.is_none());
        let shapes = viewer_frame(&mut viewer, &ctx, 1.0, Vec::new());
        assert!(find_text(&shapes, "The image could not be saved").is_some());

        // Success: the file lands on disk and the footer message names the path only after that.
        let good_dest = root.join("saved-copy.png");
        let saving = viewer.start_save(&ctx, good_dest.clone()).unwrap();
        assert!(
            viewer.message.is_none(),
            "success is never reported before the write finished"
        );
        viewer.finished(saving.worker.finish_writer().unwrap());
        assert_eq!(
            viewer.message.as_deref(),
            Some(format!("Saved {}", good_dest.display()).as_str())
        );
        assert!(viewer.error.is_none());
        assert_eq!(std::fs::read(&good_dest).unwrap(), payload);
        let shapes = viewer_frame(&mut viewer, &ctx, 2.0, Vec::new());
        assert!(find_text(&shapes, "Saved").is_some());

        let detached = viewer.start_save(&ctx, good_dest.clone()).unwrap();
        viewer.select(0);
        assert!(!detached.belongs_to(&viewer));
        drop(viewer);
        assert!(detached.worker.finish_writer().unwrap().is_ok());
        assert_eq!(std::fs::read(&good_dest).unwrap(), payload);
        let _ = std::fs::remove_dir_all(root);
    }
}
