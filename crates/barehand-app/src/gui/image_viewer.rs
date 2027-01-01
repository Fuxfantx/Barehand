//! The image viewer behind message and composer thumbnails: zoom, pan, stepping through a
//! message's pictures, Save As, and copy to the Windows clipboard.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;

use super::attachments::{self, ImageRequest, ImageSource, LoadedImage};
use crate::gui::background::Worker;
use crate::gui::i18n::t;
use barehand_core::config::Language;
use barehand_platform::clipboard::{self, PreparedImage};
use barehand_ui::theme::{self, Palette};
use barehand_ui::widgets::{self, ButtonKind, paint_galley_ink_centered, truncated_line};
use barehand_ui::{fonts, icons::IconCache, motion};
use egui::emath::{GuiRounding as _, Rot2};
use egui::{Area, Color32, Context, CursorIcon, Id, Order, Pos2, Rect, Sense, TextureHandle, TextureOptions, Vec2};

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
    pub(super) fn start(ctx: &Context, image: ImageSource) -> Result<Self, String> {
        let sequence = clipboard::sequence_number();
        let source = match &image {
            ImageSource::Bytes(bytes) => Arc::downgrade(bytes),
            _ => std::sync::Weak::new(),
        };
        let worker = Worker::spawn(ctx, "barehand-image-copy", move |cancel, done| {
            if cancel.is_cancelled() {
                return;
            }
            let prepared = match image {
                ImageSource::Bytes(bytes) => clipboard::prepare_image(&bytes),
                ImageSource::Path(path) => crate::read_bounded(&path, attachments::MAX_DECODE_BYTES)
                    .and_then(|bytes| clipboard::prepare_image(&bytes)),
                ImageSource::Reply(reply) => reply
                    .content()
                    .and_then(|(bytes, _, _)| clipboard::prepare_image(&bytes)),
            };
            let _ = done.send(prepared);
        })
        .map_err(|error| error.to_string())?;
        Ok(Self {
            sequence,
            source,
            worker,
        })
    }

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

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pose {
    zoom: f32,
    offset: Vec2,
    angle: f32,
}

impl Pose {
    const FIT: Self = Self {
        zoom: 1.0,
        offset: Vec2::ZERO,
        angle: 0.0,
    };

    fn scaled(self, focus: Vec2, scale: f32, fit: f32) -> Self {
        let zoom = clamp_zoom(self.zoom * scale, fit);
        Self {
            zoom,
            offset: zoom_offset(self.offset, focus, zoom / self.zoom),
            ..self
        }
    }

    fn towards(self, target: Self, t: f32) -> Self {
        use std::f32::consts::{PI, TAU};
        let angle = (target.angle - self.angle + PI).rem_euclid(TAU) - PI;
        Self {
            zoom: egui::lerp(self.zoom..=target.zoom, t),
            offset: self.offset + (target.offset - self.offset) * t,
            angle: self.angle + angle * t,
        }
    }
}

struct Transition {
    start: f64,
    from: Pose,
    to: Pose,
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
    pose: Pose,
    transition: Option<Transition>,
    pinching: bool,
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

    pub(super) fn open_source(source: ImageSource) -> Self {
        let path = match &source {
            ImageSource::Path(path) => Some(path),
            ImageSource::Reply(reply) => Some(&reply.source),
            ImageSource::Bytes(_) => None,
        };
        let name = path
            .and_then(|path| path.file_name())
            .map_or_else(|| "image.png".into(), |name| name.to_string_lossy().into_owned());
        Self::open(vec![ViewerImage { name, source }], 0)
    }

    fn open(images: Vec<ViewerImage>, index: usize) -> Self {
        let index = index.min(images.len().saturating_sub(1));
        Self {
            images,
            index,
            texture: None,
            retired: None,
            loading: None,
            bytes: None,
            image_size: Vec2::ZERO,
            original_size: Vec2::ZERO,
            pose: Pose::FIT,
            transition: None,
            pinching: false,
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
            self.pose = Pose::FIT;
            self.transition = None;
            self.pinching = false;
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
            self.message = None;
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
        self.error = None;
        self.message = None;
        match CopyJob::start(ctx, ImageSource::Bytes(bytes)) {
            Ok(job) => *pending = Some(job),
            Err(error) => self.error = Some(error),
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

    fn target(&self) -> Pose {
        self.transition.as_ref().map_or(self.pose, |step| step.to)
    }

    fn animate_to(&mut self, ctx: &Context, to: Pose) {
        if self.texture.is_none() || to == self.target() {
            return;
        }
        // Repeated clicks accumulate on the destination but depart from the displayed frame.
        if motion::enabled(ctx) && self.pose != to {
            self.transition = Some(Transition {
                start: ctx.input(|i| i.time),
                from: self.pose,
                to,
            });
        } else {
            self.pose = to;
            self.transition = None;
        }
        ctx.request_repaint();
    }

    fn advance(&mut self, ctx: &Context) {
        let Some(step) = &self.transition else { return };
        let t = (ctx.input(|i| i.time) - step.start) as f32 / motion::SLIDE_SECONDS;
        if t >= 1.0 || !motion::enabled(ctx) {
            self.pose = step.to;
            self.transition = None;
        } else {
            self.pose = step.from.towards(step.to, motion::ease(t.max(0.0)));
            ctx.request_repaint();
        }
    }

    fn transform(&mut self, focus: Vec2, pan: Vec2, scale: f32, angle: f32, fit: f32) {
        if !scale.is_finite() || scale <= 0.0 || !angle.is_finite() || !focus.is_finite() || !pan.is_finite() {
            return;
        }
        self.transition = None;
        let mut pose = self.pose.scaled(focus, scale, fit);
        pose.offset = focus + pan + Rot2::from_angle(angle) * (pose.offset - focus);
        pose.angle = (pose.angle + angle) % std::f32::consts::TAU;
        self.pose = pose;
    }

    fn gestures(&mut self, ctx: &Context, surface: &egui::Response, area: Rect, fit: f32) {
        let drag = surface.drag_delta();
        ctx.input_mut(|input| {
            if let Some(touch) = input.multi_touch() {
                self.pinching = true;
                let pan = touch.translation_delta;
                self.transform(
                    touch.center_pos - area.center() - pan,
                    pan,
                    touch.zoom_delta,
                    touch.rotation_delta,
                    fit,
                );
            } else if !self.pinching {
                let focus = input.pointer.hover_pos().unwrap_or(area.center()) - area.center();
                let mut pan = drag;
                let mut scale = input.zoom_delta();
                if matches!(
                    input.scroll_source(),
                    Some(
                        egui::MouseWheelSource::Trackpad
                            | egui::MouseWheelSource::NativeTrackpad
                            | egui::MouseWheelSource::Momentum
                    )
                ) {
                    pan += input.smooth_scroll_delta();
                } else if surface.hovered() && scale == 1.0 {
                    input.consume_vertical_wheel(|dy| {
                        scale *= (dy * 0.0015).exp();
                        false
                    });
                }
                if scale != 1.0 || input.rotation_delta() != 0.0 || pan != Vec2::ZERO {
                    self.transform(focus, pan, scale, input.rotation_delta(), fit);
                }
            }
        });
    }

    pub(super) fn draw(
        &mut self,
        ctx: &Context,
        viewport: Rect,
        copying: &mut Option<CopyJob>,
        saving: &mut Option<SaveJob>,
        icons: &mut IconCache,
        language: Language,
    ) -> bool {
        if self.images.is_empty() {
            return true;
        }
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
                ui.multiply_opacity(motion::appear(ctx, entrance_id));
                ui.set_min_size(viewport.size());
                let painter = ui.painter();
                let id = Id::unique("viewer-chrome");
                let tr = |en, zh| t(language, en, zh);
                painter.rect_filled(viewport, 0.0, Color32::from_black_alpha(246));
                ui.interact(viewport, id.with("shield"), Sense::click());
                let sheet_mark = motion::mark(ctx, ui.layer_id());
                let area = Rect::from_min_max(viewport.min + Vec2::new(0.0, 62.0), viewport.max - Vec2::new(0.0, 72.0));
                let fit = fit_scale(self.image_size, area.shrink(12.0));
                let ppp = ctx.pixels_per_point();
                let surface = ui.interact(area, id.with("canvas"), Sense::click_and_drag());
                if let Some(texture_id) = self.texture.as_ref().map(TextureHandle::id) {
                    self.advance(ctx);
                    self.gestures(ctx, &surface, area, fit);
                    let center = area.center() + self.pose.offset;
                    let size = self.image_size * fit * self.pose.zoom;
                    let mut mesh = egui::Mesh::with_texture(texture_id);
                    mesh.add_rect_with_uv(
                        Rect::from_center_size(center, size),
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    if self.pose.angle != 0.0 {
                        mesh.rotate(Rot2::from_angle(self.pose.angle), center);
                    }
                    ui.painter_at(area).add(mesh);
                    if surface.clicked()
                        && !self.pinching
                        && let Some(pos) = surface.interact_pointer_pos()
                    {
                        let local = Rot2::from_angle(-self.pose.angle) * (pos - center);
                        if !Rect::from_center_size(Pos2::ZERO, size).contains(local.to_pos2()) {
                            close = true;
                        } else if surface.double_clicked() {
                            let target = if self.target().zoom == 1.0 {
                                let zoom = (native_scale(self.image_size, self.original_size, ppp) / fit).max(2.0);
                                self.pose.scaled(pos - area.center(), zoom / self.pose.zoom, fit)
                            } else {
                                Pose {
                                    angle: self.pose.angle,
                                    ..Pose::FIT
                                }
                            };
                            self.animate_to(ctx, target);
                        }
                    }
                } else {
                    painter.text(
                        area.center(),
                        egui::Align2::CENTER_CENTER,
                        self.load_error.as_deref().unwrap_or(tr("Loading…", "加载中…")),
                        fonts::font(14.0),
                        palette.muted,
                    );
                }
                if !ctx.input(|i| i.any_touches()) {
                    self.pinching = false;
                }
                let side = theme::CONTROL_HEIGHT;
                let mut icon = |center: Pos2, glyph: &str, tip: &str| {
                    let rect = Rect::from_center_size(center, Vec2::splat(side));
                    widgets::icon_button(
                        ui,
                        icons,
                        rect,
                        id.with(glyph),
                        (glyph, 19.0),
                        widgets::ButtonKind::Quiet,
                        palette,
                    )
                    .on_hover_text(tip)
                    .clicked()
                };
                let top = viewport.top() + 31.0;
                let end = viewport.right() - 31.0;
                widgets::card(
                    painter,
                    Rect::from_center_size(Pos2::new(end - 37.0, top), Vec2::new(116.0, 42.0)),
                    14.0,
                    palette.raised,
                    palette.hair,
                );
                close |= icon(Pos2::new(end, top), "close", tr("Close · Esc", "关闭 · Esc"));
                if icon(Pos2::new(end - 37.0, top), "copy", tr("Copy original", "复制原图")) {
                    self.copy_current(ctx, copying);
                }
                if icon(
                    Pos2::new(end - 74.0, top),
                    "download",
                    tr("Save original as…", "原图另存为…"),
                ) {
                    self.save_current(ctx, saving);
                }
                let name = &self.images[self.index].name;
                let width = (viewport.width() - 158.0).max(0.0);
                let title = truncated_line(ctx, name, fonts::font(14.0), palette.ink, width);
                let x = viewport.left() + 20.0;
                if title.elided {
                    ui.interact(
                        Rect::from_min_size(Pos2::new(x, top - 19.0), Vec2::new(width, 22.0)),
                        id.with("name"),
                        Sense::hover(),
                    )
                    .on_hover_text(name);
                }
                paint_galley_ink_centered(painter, x, top - 9.0, title);
                use std::fmt::Write as _;
                let mut detail = String::with_capacity(56);
                write!(detail, "{} / {}", self.index + 1, self.images.len()).unwrap();
                if self.original_size.x > 0.0 {
                    write!(
                        detail,
                        "    ·    {:.0} × {:.0} px",
                        self.original_size.x, self.original_size.y
                    )
                    .unwrap();
                }
                if self.pose.angle.abs() > 0.001 {
                    write!(detail, "    ·    {:.0}°", self.pose.angle.to_degrees()).unwrap();
                }
                paint_galley_ink_centered(
                    painter,
                    x,
                    top + 11.0,
                    truncated_line(ctx, &detail, fonts::font(11.5), palette.muted, width),
                );
                // Reserve the widest readout for this image, not this zoom step. Neither
                // button should move when the percentage gains a digit under the pointer.
                let preview = preview_is_downscaled(self.image_size, self.original_size);
                let pad = 6.0;
                let fit_width = 50.0;
                let presets = fit_width + 42.0;
                let width = presets + 3.0 * side + 4.0 * pad + if preview { 112.0 } else { 62.0 };
                let center = Pos2::new(viewport.center().x, viewport.bottom() - 37.0).round_to_pixels(ppp);
                let dock = Rect::from_center_size(
                    center,
                    Vec2::new(width.min(viewport.width() - 2.0 * pad), side + 2.0 * pad),
                );
                widgets::card(painter, dock, theme::PANEL_RADIUS.into(), palette.raised, palette.hair);
                let row = dock.shrink(pad);
                let (modes, rest) = row.split_left_right_at_x(row.left() + presets);
                let (fit_button, native_button) = modes.split_left_right_at_x(modes.left() + fit_width);
                let (group, rotate) = rest.split_left_right_at_x(rest.right() - side);
                let zoom = group.shrink2(Vec2::new(pad, 0.0));
                let readout = zoom.shrink2(Vec2::new(side, 0.0));
                let button =
                    |rect, label, key| widgets::button_at(ui, rect, label, ButtonKind::Quiet, id.with(key), palette);
                if button(fit_button, tr("Fit", "适应"), "fit") {
                    self.animate_to(ctx, Pose::FIT);
                }
                if button(native_button, "1:1", "native") {
                    let zoom = clamp_zoom(native_scale(self.image_size, self.original_size, ppp) / fit, fit);
                    self.animate_to(
                        ctx,
                        Pose {
                            zoom,
                            offset: Vec2::ZERO,
                            angle: self.target().angle,
                        },
                    );
                }
                painter.rect_filled(zoom, theme::control_radius(side), palette.fill);
                let step = Vec2::new(side * 0.5, 0.0);
                if icon(zoom.left_center() + step, "minimize", tr("Zoom out", "缩小")) {
                    self.animate_to(ctx, self.target().scaled(Vec2::ZERO, 0.8, fit));
                }
                if icon(zoom.right_center() - step, "plus", tr("Zoom in", "放大")) {
                    self.animate_to(ctx, self.target().scaled(Vec2::ZERO, 1.25, fit));
                }
                let percent = drawn_percent(fit * self.pose.zoom, self.image_size, self.original_size, ppp);
                let text = if preview {
                    ui.interact(readout, id.with("zoom"), Sense::hover()).on_hover_text(tr(
                        "Zoom is measured in original pixels. The image is a downscaled preview copy.",
                        "按原始像素计算缩放比例，当前显示缩小的预览副本。",
                    ));
                    format!("{percent:.0}% · {}", tr("preview", "预览"))
                } else {
                    format!("{percent:.0}%")
                };
                let label = truncated_line(ctx, &text, widgets::button_font(), palette.ink, readout.width());
                widgets::paint_label(painter, readout.center().x - label.size().x * 0.5, center.y, label);
                if icon(rotate.center(), "refresh", tr("Rotate clockwise", "顺时针旋转")) {
                    let angle = (self.target().angle + std::f32::consts::FRAC_PI_2) % std::f32::consts::TAU;
                    let (sin, cos) = angle.sin_cos();
                    let extent =
                        self.image_size * cos.abs() + Vec2::new(self.image_size.y, self.image_size.x) * sin.abs();
                    let zoom = fit_scale(extent, area.shrink(12.0)) / fit;
                    self.animate_to(
                        ctx,
                        Pose {
                            zoom,
                            offset: Vec2::ZERO,
                            angle,
                        },
                    );
                }
                let status = if let Some(job) = saving {
                    Some((job.status.as_str(), palette.muted))
                } else if copying.as_ref().is_some_and(|job| job.belongs_to(self)) {
                    Some((tr("Copying image…", "正在复制…"), palette.muted))
                } else {
                    self.error
                        .as_deref()
                        .map(|e| (e, palette.amber))
                        .or_else(|| self.message.as_deref().map(|m| (m, palette.soft)))
                };
                if let Some((status, color)) = status {
                    let label = truncated_line(ctx, status, fonts::font(12.0), color, area.width() - 56.0);
                    let panel = Rect::from_center_size(
                        area.center_bottom() - Vec2::new(0.0, 22.0),
                        Vec2::new(label.size().x + 26.0, 32.0),
                    );
                    widgets::card(painter, panel, 10.0, palette.raised, palette.hair);
                    if label.elided {
                        ui.interact(panel, id.with("status"), Sense::hover())
                            .on_hover_text(status);
                    }
                    paint_galley_ink_centered(painter, panel.left() + 13.0, panel.center().y, label);
                }
                for (valid, side, glyph, tip) in [
                    (self.index > 0, -1.0, "back", tr("Previous · ←", "上一张 · ←")),
                    (
                        self.index + 1 < self.images.len(),
                        1.0,
                        "forward",
                        tr("Next · →", "下一张 · →"),
                    ),
                ] {
                    if valid {
                        let center = area.center() + Vec2::new(side * (area.width() * 0.5 - 30.0), 0.0);
                        widgets::card(
                            painter,
                            Rect::from_center_size(center, Vec2::splat(40.0)),
                            13.0,
                            palette.raised,
                            palette.hair,
                        );
                        if icon(center, glyph, tip) {
                            self.select(if side < 0.0 { self.index - 1 } else { self.index + 1 });
                            self.load_current(ctx);
                            ctx.request_repaint();
                        }
                    }
                }
                if surface.dragged() && self.texture.is_some() {
                    ctx.set_cursor_icon(CursorIcon::Grabbing);
                } else if surface.hovered() {
                    ctx.set_cursor_icon(CursorIcon::Default);
                }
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

fn zoom_offset(offset: Vec2, focus: Vec2, ratio: f32) -> Vec2 {
    offset + (focus - offset) * (1.0 - ratio)
}

/// Clamp the drawn scale, not the fit-relative multiplier; even tiny fits must remain reachable.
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

fn preview_is_downscaled(preview: Vec2, original: Vec2) -> bool {
    original_per_texel(preview, original) > 1.01
}

/// Points per preview texel that draw one original pixel per physical pixel.
fn native_scale(preview: Vec2, original: Vec2, pixels_per_point: f32) -> f32 {
    original_per_texel(preview, original) / pixels_per_point.clamp(0.05, 16.0)
}

/// The drawn scale as physical pixels per original pixel, in percent. Uses the original
/// dimensions and the window DPI, so 1:1 reads 100% even for a downscaled preview.
fn drawn_percent(scale: f32, preview: Vec2, original: Vec2, pixels_per_point: f32) -> f32 {
    scale / native_scale(preview, original, pixels_per_point) * 100.0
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{click_at, temp_dir};

    fn test_texture(ctx: &Context) -> TextureHandle {
        ctx.load_texture(
            "test-viewer",
            egui::ColorImage::from_rgba_unmultiplied([2, 2], &[255; 16]),
            TextureOptions::LINEAR,
        )
    }

    #[test]
    fn session_constructor_is_lazy_even_if_the_file_appears_later() {
        let root = temp_dir("viewer-lazy");
        let path = root.join("later.png");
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
    fn simultaneous_zoom_rotate_and_pan_keep_the_same_pixel_under_both_fingers() {
        let mut viewer = ImageViewer::open_bytes(vec![], 0);
        viewer.pose.offset = Vec2::new(25.0, 8.0);
        let focus = Vec2::new(110.0, 42.0);
        let pixel = focus - viewer.pose.offset;
        let pan = Vec2::new(10.0, -14.0);
        viewer.transform(focus, pan, 1.6, 0.42, 1.0);
        let after = viewer.pose.offset + Rot2::from_angle(viewer.pose.angle) * pixel * viewer.pose.zoom;
        assert!((after - focus - pan).length() < 0.001);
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
        viewer.texture = Some(test_texture(&ctx));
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
                    let closed = viewer.draw(
                        ui.ctx(),
                        viewport,
                        &mut None,
                        &mut None,
                        &mut IconCache::new(),
                        Language::English,
                    );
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
                closed = viewer.draw(
                    ui.ctx(),
                    viewport,
                    &mut None,
                    &mut None,
                    &mut IconCache::new(),
                    Language::English,
                );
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
                viewer.draw(
                    ui.ctx(),
                    viewport,
                    &mut None,
                    saving,
                    &mut IconCache::new(),
                    Language::English,
                );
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

        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let mut viewer = ImageViewer::open_bytes(vec![("wide.png".into(), Arc::new(vec![1, 2, 3]))], 0);
        viewer.image_size = downscaled_preview;
        viewer.original_size = original;
        viewer.texture = Some(test_texture(&ctx));
        let _ = viewer_frame(&mut viewer, &ctx, 0.0, Vec::new());
        let first = viewer_frame(&mut viewer, &ctx, 0.05, Vec::new());
        let (pos, size, _) = find_text(&first, "1:1").expect("the 1:1 button label is painted");
        let button_center = pos + size * 0.5;
        viewer_frame(&mut viewer, &ctx, 0.1, click_at(button_center));
        let shapes = viewer_frame(&mut viewer, &ctx, 0.2, Vec::new());
        let (label_pos, label_size, label_text) =
            find_text(&shapes, "100%").expect("the zoom percentage label is painted");
        assert_eq!(label_text, "100% · preview");

        // The label carries a hover explanation of the downscaled copy.
        let label_center = label_pos + label_size * 0.5;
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
        plain.texture = Some(test_texture(&ctx));
        let _ = viewer_frame(&mut plain, &ctx, 5.0, Vec::new());
        let shapes = viewer_frame(&mut plain, &ctx, 5.1, Vec::new());
        assert!(find_text(&shapes, "preview").is_none());
        assert!(find_text(&shapes, "100%").is_some());
    }

    #[test]
    fn zoom_clicks_ease_from_the_visible_pose_and_direct_manipulation_takes_over() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, true);
        let mut viewer =
            ImageViewer::open_bytes(vec![("one".into(), Arc::default()), ("two".into(), Arc::default())], 0);
        viewer.texture = Some(test_texture(&ctx));
        viewer.image_size = Vec2::splat(128.0);
        viewer.original_size = viewer.image_size;
        viewer.pose.offset.x = 12.0;
        for time in [0.0, 0.3, 0.6] {
            viewer_frame(&mut viewer, &ctx, time, vec![]);
        }
        let plus = ctx
            .read_response(Id::unique("viewer-chrome").with("plus"))
            .unwrap()
            .rect
            .center();
        viewer_frame(&mut viewer, &ctx, 1.0, click_at(plus));
        assert_eq!(viewer.target().zoom, 1.25);
        let halfway = 1.0 + f64::from(motion::SLIDE_SECONDS) * 0.5;
        viewer_frame(&mut viewer, &ctx, halfway, click_at(plus));
        assert!(viewer.pose.zoom > 1.125 && viewer.pose.zoom < 1.25);
        assert!((viewer.pose.offset.x - viewer.pose.zoom * 12.0).abs() < 1e-4);
        assert_eq!(viewer.target().zoom, 1.25 * 1.25);
        viewer_frame(&mut viewer, &ctx, 1.4, vec![]);
        assert_eq!(viewer.pose.zoom, 1.25 * 1.25);
        assert!(viewer.transition.is_none());
        viewer.animate_to(&ctx, Pose::FIT);
        viewer_frame(&mut viewer, &ctx, 1.45, vec![]);
        let current = viewer.pose;
        viewer.transform(Vec2::ZERO, Vec2::X, 1.0, 0.0, 1.0);
        viewer_frame(&mut viewer, &ctx, 1.9, vec![]);
        assert_eq!(viewer.pose.offset, current.offset + Vec2::X);
        assert_eq!(viewer.pose.zoom, current.zoom);
        viewer.animate_to(&ctx, Pose::FIT);
        viewer.select(1);
        assert_eq!(viewer.target(), Pose::FIT);
        assert!(viewer.transition.is_none());
    }

    #[test]
    fn zoom_buttons_stay_symmetric_and_stationary_across_digit_changes() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        ctx.set_pixels_per_point(1.25);
        let mut viewer = ImageViewer::open_bytes(vec![("image.png".into(), Arc::default())], 0);
        viewer.texture = Some(test_texture(&ctx));
        viewer.image_size = Vec2::splat(128.0);
        viewer.original_size = viewer.image_size * 2.0;
        viewer.pose.zoom = native_scale(viewer.image_size, viewer.original_size, 1.25);
        viewer_frame(&mut viewer, &ctx, 0.0, vec![]);
        viewer_frame(&mut viewer, &ctx, 0.05, vec![]); // settle the Area before hit testing
        let rect = |key| ctx.read_response(Id::unique("viewer-chrome").with(key)).unwrap().rect;
        let (minus, plus) = (rect("minimize"), rect("plus"));
        assert_eq!(minus.size(), plus.size());
        let slot = rect("zoom");
        assert_eq!(slot.left_center(), minus.right_center());
        assert_eq!(slot.right_center(), plus.left_center());
        for (time, button, value) in [(0.1, minus, "80%"), (0.2, plus, "100%")] {
            viewer_frame(&mut viewer, &ctx, time, click_at(button.center()));
            let shapes = viewer_frame(&mut viewer, &ctx, time + 0.05, vec![]);
            let (pos, size, _) = find_text(&shapes, value).expect("click updates the zoom percentage");
            assert!((pos.x + 0.5 * size.x - slot.center().x).abs() < 0.01);
            assert_eq!((rect("minimize"), rect("plus")), (minus, plus));
        }
        viewer.pose.zoom = 40.0;
        let shapes = viewer_frame(&mut viewer, &ctx, 0.3, vec![]);
        assert!(shapes.iter().any(|shape| matches!(&shape.shape, egui::Shape::Text(t) if
            t.galley.text() == "2500% · preview" && !t.galley.elided && slot.contains_rect(t.visual_bounding_rect()))));
    }

    #[test]
    fn save_as_writes_on_a_worker_and_reports_failure_and_success_with_paths() {
        use std::time::{Duration, Instant};

        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let root = temp_dir("viewer-save");
        let payload = vec![137u8, 80, 78, 71, 13, 10, 26, 10];
        let bytes = Arc::new(payload.clone());
        let mut viewer = ImageViewer::open_bytes(vec![("pic.png".into(), bytes.clone())], 0);
        viewer.bytes = Some(bytes);
        viewer.image_size = Vec2::new(8.0, 4.0);
        viewer.texture = Some(test_texture(&ctx));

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
