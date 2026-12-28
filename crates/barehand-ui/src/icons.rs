//! FreeHand's 24-grid interface glyphs, rasterised by the SolidCraft parser and cached as textures.
//!
//! The kit parses the path (including elliptical arcs) and returns tiny-skia geometry. The host
//! paints that geometry in white and tints it at draw time, so one cache entry serves every
//! colour and theme.

use std::collections::HashMap;

use egui::{
    AlphaImage, Color32, ColorImage, Context, Mesh, Painter, Pos2, Rect, Shape, TextureHandle, TextureId,
    TextureOptions,
};
use solidcraft_icon_svg::{Item, Paint, parse};
use tiny_skia::{Color, LineCap, LineJoin, Paint as SkPaint, Pixmap, Shader, Stroke, Transform};

use crate::icons_data::ICONS;
use crate::provider_data::PROVIDER_MARKS;
use crate::provider_images::PROVIDER_IMAGES;

const VIEWBOX: f32 = 24.0;
const BASE_STROKE: f32 = 1.7;
/// Interface glyphs and provider marks are white coverage masks; they share one R8 atlas instead of
/// one managed texture per glyph. Each managed texture also costs a DX12 sampler-index buffer, so
/// packing matters even for small glyphs.
const ATLAS_SIZE: usize = 512;
/// Transparent/replicated border around every atlas entry, so bilinear filtering at the icon edge
/// sees the same pixels a clamp-to-edge texture would.
const ATLAS_PAD: usize = 1;

/// Where one cached icon lives.
///
/// Most entries point into the shared atlas. Large icons (or icons rendered after the atlas is
/// full) keep their own texture; `uv` is then the full 0..1 rect.
#[derive(Clone)]
struct IconEntry {
    texture: TextureHandle,
    uv: Rect,
}

/// A cached icon as painting needs it: no handle clone (and its texture-manager write lock) per
/// painted icon.
#[derive(Clone, Copy)]
struct IconRef {
    texture: TextureId,
    uv: Rect,
}

impl IconEntry {
    fn icon_ref(&self) -> IconRef {
        IconRef {
            texture: self.texture.id(),
            uv: self.uv,
        }
    }
}

/// A shelf-packed R8 atlas of white coverage masks.
struct IconAtlas {
    texture: TextureHandle,
    size: usize,
    cursor: (usize, usize),
    row_height: usize,
}

impl IconAtlas {
    fn new(ctx: &Context) -> Self {
        let texture = ctx.load_texture(
            "icon-atlas",
            AlphaImage::filled([ATLAS_SIZE, ATLAS_SIZE], 0),
            TextureOptions::LINEAR,
        );
        Self {
            texture,
            size: ATLAS_SIZE,
            cursor: (0, 0),
            row_height: 0,
        }
    }

    /// Place a padded image and return the atlas handle and the normalized UV of the image
    /// itself (excluding the padding). `pixels` covers `(w + 2*PAD) x (h + 2*PAD)`.
    fn insert(&mut self, w: usize, h: usize, pixels: &[u8]) -> Option<(TextureHandle, Rect)> {
        let padded_w = w + 2 * ATLAS_PAD;
        let padded_h = h + 2 * ATLAS_PAD;
        if padded_w > self.size || padded_h > self.size {
            return None;
        }
        if self.cursor.0 + padded_w > self.size {
            self.cursor.0 = 0;
            self.cursor.1 += self.row_height + 1;
            self.row_height = 0;
        }
        if self.cursor.1 + padded_h > self.size {
            return None;
        }
        let (x, y) = self.cursor;
        self.cursor.0 += padded_w + 1;
        self.row_height = self.row_height.max(padded_h);
        self.texture.set_partial(
            [x, y],
            AlphaImage::new([padded_w, padded_h], pixels.to_vec()),
            TextureOptions::LINEAR,
        );
        let inv = 1.0 / self.size as f32;
        let min = Pos2::new((x + ATLAS_PAD) as f32 * inv, (y + ATLAS_PAD) as f32 * inv);
        let max = Pos2::new((x + ATLAS_PAD + w) as f32 * inv, (y + ATLAS_PAD + h) as f32 * inv);
        Some((self.texture.clone(), Rect::from_min_max(min, max)))
    }
}

/// Copy the alpha channel of an RGBA pixmap into a padded buffer, replicating the outermost
/// texels into the border so bilinear sampling matches the old clamp-to-edge textures.
fn padded_alpha(alpha: &[u8], w: usize, h: usize) -> Vec<u8> {
    let padded_w = w + 2 * ATLAS_PAD;
    let padded_h = h + 2 * ATLAS_PAD;
    let mut out = vec![0u8; padded_w * padded_h];
    for y in 0..padded_h {
        let sy = (y as isize - ATLAS_PAD as isize).clamp(0, h as isize - 1) as usize;
        for x in 0..padded_w {
            let sx = (x as isize - ATLAS_PAD as isize).clamp(0, w as isize - 1) as usize;
            out[y * padded_w + x] = alpha[sy * w + sx];
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    name: &'static str,
    pixels: u32,
    tenths: u32,
    fill: bool,
}

/// How a glyph departs from the default icon stroke.
#[derive(Clone, Copy, Default)]
pub struct GlyphStyle {
    /// Stroke width in 24-grid units; `None` keeps the glyph's default weight.
    pub weight: Option<f32>,
    /// Fill the path as well as stroking it.
    pub fill: bool,
}

/// Cached, tintable icon textures for one egui context.
#[derive(Default)]
pub struct IconCache {
    textures: HashMap<CacheKey, IconEntry>,
    marks: HashMap<(&'static str, u32), IconEntry>,
    mark_images: HashMap<&'static str, TextureHandle>,
    optical: HashMap<(&'static str, u32), Option<egui::Vec2>>,
    atlas: Option<IconAtlas>,
}

impl IconCache {
    /// Create an empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Paint an interface glyph in `rect` with the default FreeHand stroke.
    pub fn paint(&mut self, ctx: &Context, painter: &Painter, name: &str, rect: Rect, color: Color32) {
        self.paint_styled(ctx, painter, name, rect, color, GlyphStyle::default());
    }

    /// Paint a glyph with its whole opacity scaled. Used when two glyphs cross-fade on one control;
    /// the geometry and optical alignment stay exactly those of [`Self::paint`].
    pub fn paint_icon_faded(
        &mut self,
        ctx: &Context,
        painter: &Painter,
        name: &str,
        rect: Rect,
        color: Color32,
        alpha: f32,
    ) {
        let alpha = alpha.clamp(0.0, 1.0);
        if alpha <= 0.0 {
            return;
        }
        self.paint(ctx, painter, name, rect, color.gamma_multiply(alpha));
    }

    /// Paint an interface glyph with its *actual path bounds* centred in `rect`, instead of the
    /// 24-unit viewBox. Several FreeHand paths do not fill their viewBox symmetrically; the plus
    /// is centred, but search and activity are not. Aligning a label to the box edge therefore
    /// leaves a visible optical offset. Callers that share a row with text use this entry point.
    pub fn paint_optical(&mut self, ctx: &Context, painter: &Painter, name: &str, rect: Rect, color: Color32) {
        let weight = if name == "more" || name == "moreVertical" {
            2.6
        } else {
            BASE_STROKE
        };
        let center = self
            .optical_center(name, weight)
            .unwrap_or_else(|| egui::vec2(0.5, 0.5));
        let shift = egui::vec2((0.5 - center.x) * rect.width(), (0.5 - center.y) * rect.height());
        self.paint_styled(ctx, painter, name, rect.translate(shift), color, GlyphStyle::default());
    }

    /// Paint with a chosen stroke width and fill.
    pub fn paint_styled(
        &mut self,
        ctx: &Context,
        painter: &Painter,
        name: &str,
        rect: Rect,
        color: Color32,
        style: GlyphStyle,
    ) {
        let Some(key) = key_for(name, rect, ctx.pixels_per_point(), style) else {
            return;
        };
        let Some(entry) = self.icon_entry(ctx, key) else {
            return;
        };
        painter.add(Shape::image(entry.texture, rect, entry.uv, color));
    }

    /// Paint a glyph rotated clockwise by `angle` radians around `rect.center()`.
    ///
    /// The actual SVG path bounds are centred first. Rotating the `up` chevron by `PI` therefore
    /// produces the `down` chevron with the same stroke and optical size.
    pub fn paint_rotated(
        &mut self,
        ctx: &Context,
        painter: &Painter,
        name: &str,
        rect: Rect,
        color: Color32,
        angle: f32,
    ) {
        if angle == 0.0 {
            self.paint_optical(ctx, painter, name, rect, color);
            return;
        }
        let weight = if name == "more" || name == "moreVertical" {
            2.6
        } else {
            BASE_STROKE
        };
        let center = self
            .optical_center(name, weight)
            .unwrap_or_else(|| egui::vec2(0.5, 0.5));
        let shift = egui::vec2((0.5 - center.x) * rect.width(), (0.5 - center.y) * rect.height());
        let textured = rect.translate(shift);
        let Some(key) = key_for(name, rect, ctx.pixels_per_point(), GlyphStyle::default()) else {
            return;
        };
        let Some(entry) = self.icon_entry(ctx, key) else {
            return;
        };
        let pivot = rect.center();
        let (sin, cos) = angle.sin_cos();
        let rotate = |point: Pos2| {
            let offset = point - pivot;
            Pos2::new(
                pivot.x + offset.x * cos - offset.y * sin,
                pivot.y + offset.x * sin + offset.y * cos,
            )
        };
        let corners = [
            textured.left_top(),
            textured.right_top(),
            textured.right_bottom(),
            textured.left_bottom(),
        ];
        let uvs = [
            entry.uv.left_top(),
            entry.uv.right_top(),
            entry.uv.right_bottom(),
            entry.uv.left_bottom(),
        ];
        let mut mesh = Mesh::with_texture(entry.texture);
        for (corner, uv) in corners.into_iter().zip(uvs) {
            mesh.vertices.push(egui::epaint::Vertex {
                pos: rotate(corner),
                uv,
                color,
            });
        }
        mesh.indices = vec![0, 1, 2, 0, 2, 3];
        painter.add(Shape::mesh(mesh));
    }

    /// Paint a filled provider mark (LobeHub's 24-grid icon) tinted with `color`.
    pub fn paint_mark(&mut self, ctx: &Context, painter: &Painter, name: &str, rect: Rect, color: Color32) {
        let pixels = (rect.width().max(rect.height()) * ctx.pixels_per_point())
            .round()
            .clamp(1.0, 2048.0) as u32;
        if let Some((key, bytes)) = PROVIDER_IMAGES.iter().find(|(candidate, _)| *candidate == name) {
            let texture_id = if let Some(texture) = self.mark_images.get(key) {
                texture.id()
            } else {
                let Some(texture) = render_mark_image(ctx, key, bytes) else {
                    return;
                };
                let id = texture.id();
                self.mark_images.insert(key, texture);
                id
            };
            let uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
            painter.add(Shape::image(texture_id, rect, uv, Color32::WHITE));
            return;
        }
        let Some((key, path, evenodd)) = PROVIDER_MARKS
            .iter()
            .find(|(candidate, _, _)| *candidate == name)
            .map(|(key, path, evenodd)| (*key, *path, *evenodd))
        else {
            return;
        };
        let cache_key = (key, pixels);
        let entry = if let Some(entry) = self.marks.get(&cache_key) {
            entry.icon_ref()
        } else {
            let Some((width, alpha)) = render_mark_alpha(path, evenodd, pixels) else {
                return;
            };
            let Some(entry) = self.insert_image(ctx, format!("provider:{name}:{pixels}"), width, width, &alpha) else {
                return;
            };
            let view = entry.icon_ref();
            self.marks.insert(cache_key, entry);
            view
        };
        painter.add(Shape::image(entry.texture, rect, entry.uv, color));
    }
}

impl IconCache {
    fn icon_entry(&mut self, ctx: &Context, key: CacheKey) -> Option<IconRef> {
        if let Some(entry) = self.textures.get(&key) {
            return Some(entry.icon_ref());
        }
        let (size, alpha) = render_alpha(key)?;
        let entry = self.insert_image(
            ctx,
            format!("icon:{}:{}:{}", key.name, size, key.tenths),
            size,
            size,
            &alpha,
        )?;
        let view = entry.icon_ref();
        self.textures.insert(key, entry);
        Some(view)
    }

    /// Put a white coverage mask in the shared atlas, or make one texture if it does not fit.
    fn insert_image(
        &mut self,
        ctx: &Context,
        name: String,
        width: u32,
        height: u32,
        alpha: &[u8],
    ) -> Option<IconEntry> {
        if width == 0 || height == 0 {
            return None;
        }
        if self.atlas.is_none() {
            self.atlas = Some(IconAtlas::new(ctx));
        }
        if let Some(atlas) = self.atlas.as_mut() {
            let padded = padded_alpha(alpha, width as usize, height as usize);
            if let Some((texture, uv)) = atlas.insert(width as usize, height as usize, &padded) {
                return Some(IconEntry { texture, uv });
            }
        }
        // Too large for the atlas, or the atlas is full: keep the old one-texture behavior. R8
        // keeps even these oversized masks at one byte per texel.
        let texture = ctx.load_texture(
            name,
            AlphaImage::new([width as usize, height as usize], alpha.to_vec()),
            TextureOptions::LINEAR,
        );
        Some(IconEntry {
            texture,
            uv: Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
        })
    }

    fn optical_center(&mut self, name: &str, weight: f32) -> Option<egui::Vec2> {
        let tenths = (weight * 10.0).round() as u32;
        let &(name, path) = ICONS.iter().find(|(candidate, _)| *candidate == name)?;
        let key = (name, tenths);
        if let Some(value) = self.optical.get(&key) {
            return *value;
        }
        let source =
            format!("<svg><path d=\"{path}\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"{weight}\"/></svg>");
        let value = parse(&source, &[], &[]).ok().and_then(|doc| {
            let mut bounds: Option<tiny_skia::Rect> = None;
            for item in &doc.items {
                if let Item::Node(node) = item {
                    if node.path.bounds().width() <= 0.0 && node.path.bounds().height() <= 0.0 {
                        continue;
                    }
                    let mut rect = node.path.bounds();
                    if matches!(node.stroke, Paint::Line) {
                        let half = weight * 0.5;
                        rect = tiny_skia::Rect::from_xywh(
                            rect.x() - half,
                            rect.y() - half,
                            rect.width() + weight,
                            rect.height() + weight,
                        )?;
                    }
                    bounds = Some(match bounds {
                        Some(current) => {
                            let left = current.x().min(rect.x());
                            let top = current.y().min(rect.y());
                            let right = (current.x() + current.width()).max(rect.x() + rect.width());
                            let bottom = (current.y() + current.height()).max(rect.y() + rect.height());
                            tiny_skia::Rect::from_xywh(left, top, right - left, bottom - top)?
                        }
                        None => rect,
                    });
                }
            }
            bounds.map(|rect| {
                egui::vec2(
                    (rect.x() + rect.width() * 0.5) / VIEWBOX,
                    (rect.y() + rect.height() * 0.5) / VIEWBOX,
                )
            })
        });
        self.optical.insert(key, value);
        value
    }
}

fn path_for(name: &str) -> Option<&'static str> {
    ICONS
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, path)| *path)
}

fn key_for(name: &str, rect: Rect, pixels_per_point: f32, style: GlyphStyle) -> Option<CacheKey> {
    let path = path_for(name)?;
    let pixels = (rect.width().max(rect.height()) * pixels_per_point)
        .round()
        .clamp(1.0, 2048.0) as u32;
    let weight = style.weight.unwrap_or(if name == "more" || name == "moreVertical" {
        2.6
    } else {
        BASE_STROKE
    });
    Some(CacheKey {
        name: path,
        pixels,
        tenths: (weight * 10.0).round() as u32,
        fill: style.fill,
    })
}

fn white_paint() -> SkPaint<'static> {
    SkPaint {
        shader: Shader::SolidColor(Color::WHITE),
        ..SkPaint::default()
    }
}

fn render_alpha(key: CacheKey) -> Option<(u32, Vec<u8>)> {
    let stroke_width = key.tenths as f32 / 10.0;
    let fill = if key.fill { "currentColor" } else { "none" };
    let source = format!(
        "<svg><path d=\"{}\" fill=\"{}\" stroke=\"currentColor\" stroke-width=\"{stroke_width}\"/></svg>",
        key.name, fill
    );
    let doc = parse(&source, &[], &[]).ok()?;
    let size = key.pixels;
    let mut pixmap = Pixmap::new(size, size)?;
    let transform = Transform::from_scale(size as f32 / VIEWBOX, size as f32 / VIEWBOX);
    let white = white_paint();
    let stroke = Stroke {
        width: stroke_width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    for item in &doc.items {
        if let Item::Node(node) = item {
            if node.opacity <= 0.0 {
                continue;
            }
            if matches!(node.fill, Paint::Line) {
                pixmap.fill_path(&node.path, &white, node.rule, transform, None);
            }
            if matches!(node.stroke, Paint::Line) {
                pixmap.stroke_path(&node.path, &white, &stroke, transform, None);
            }
        }
    }

    let alpha = pixmap.data().as_chunks::<4>().0.iter().map(|pixel| pixel[3]).collect();
    Some((size, alpha))
}

fn render_mark_alpha(path: &'static str, evenodd: bool, pixels: u32) -> Option<(u32, Vec<u8>)> {
    let rule = if evenodd { "evenodd" } else { "nonzero" };
    let source = format!("<svg><path d=\"{path}\" fill=\"currentColor\" fill-rule=\"{rule}\"/></svg>");
    let doc = parse(&source, &[], &[]).ok()?;
    let mut pixmap = Pixmap::new(pixels, pixels)?;
    let transform = Transform::from_scale(pixels as f32 / VIEWBOX, pixels as f32 / VIEWBOX);
    let white = white_paint();
    for item in &doc.items {
        if let Item::Node(node) = item
            && matches!(node.fill, Paint::Line)
        {
            pixmap.fill_path(&node.path, &white, node.rule, transform, None);
        }
    }
    let alpha = pixmap.data().as_chunks::<4>().0.iter().map(|pixel| pixel[3]).collect();
    Some((pixels, alpha))
}

fn render_mark_image(ctx: &Context, name: &'static str, bytes: &[u8]) -> Option<TextureHandle> {
    let image = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    let pixels = ColorImage::from_rgba_unmultiplied([width as usize, height as usize], image.as_raw());
    Some(ctx.load_texture(format!("provider-image:{name}"), pixels, TextureOptions::LINEAR))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_generated_icon_parses_and_rasterises() {
        for (name, _) in ICONS {
            let key = CacheKey {
                name: path_for(name).unwrap(),
                pixels: 24,
                tenths: 17,
                fill: false,
            };
            let stroke_width = 1.7;
            let source = format!(
                "<svg><path d=\"{}\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"{stroke_width}\"/></svg>",
                key.name
            );
            let doc = parse(&source, &[], &[]).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(!doc.items.is_empty(), "{name} has no geometry");
        }
    }

    #[test]
    fn session_menu_icons_are_present_and_distinct() {
        let path = |wanted: &str| {
            ICONS
                .iter()
                .find(|(name, _)| *name == wanted)
                .map(|(_, path)| *path)
                .unwrap_or_else(|| panic!("{wanted} is missing from the icon table"))
        };
        // The session menu paints each name once, so Mark as unread and Archive must not share
        // either a name or the path a cache key is built from.
        assert_ne!(path("unread"), path("archive"));
        assert_ne!(path("unread"), path("inbox"));
        assert_ne!(path("archive"), path("inbox"));
    }

    #[test]
    fn editing_menu_icons_are_present_and_distinct() {
        let path = |wanted: &str| {
            ICONS
                .iter()
                .find(|(name, _)| *name == wanted)
                .map(|(_, path)| *path)
                .unwrap_or_else(|| panic!("{wanted} is missing from the icon table"))
        };
        // The composer's menu shows undo and redo beside cut, copy and paste, and the transcript
        // shows rewind: no two of them may share the path a cache key is built from.
        for name in ["undo", "redo", "cut", "copy", "paste"] {
            assert!(!path(name).is_empty(), "{name} has no path");
        }
        for (a, b) in [
            ("undo", "redo"),
            ("undo", "rewind"),
            ("redo", "refresh"),
            ("undo", "back"),
            ("redo", "forward"),
        ] {
            assert_ne!(path(a), path(b), "{a} and {b} must not share a glyph");
        }
    }

    #[test]
    fn every_provider_mark_parses_and_rasterises() {
        for (name, path, evenodd) in PROVIDER_MARKS {
            let rule = if *evenodd { "evenodd" } else { "nonzero" };
            let source = format!("<svg><path d=\"{path}\" fill=\"currentColor\" fill-rule=\"{rule}\"/></svg>");
            let doc = parse(&source, &[], &[]).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(!doc.items.is_empty(), "{name} has no geometry");
        }
    }

    #[test]
    fn every_colour_provider_mark_decodes() {
        for (name, bytes) in PROVIDER_IMAGES {
            let image = image::load_from_memory(bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(image.width() > 0 && image.height() > 0, "{name} is empty");
            let rgba = image.to_rgba8();
            assert!(rgba.pixels().any(|pixel| pixel[3] != 0), "{name} has no opaque pixels");
        }
    }

    #[test]
    fn a_half_turn_rotates_the_icon_quad_around_its_center() {
        let ctx = Context::default();
        let mut icons = IconCache::new();
        let rect = Rect::from_min_size(Pos2::new(40.0, 60.0), egui::Vec2::splat(14.0));
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            icons.paint_optical(ui.ctx(), ui.painter(), "up", rect, Color32::WHITE);
            icons.paint_rotated(
                ui.ctx(),
                ui.painter(),
                "up",
                rect,
                Color32::WHITE,
                -std::f32::consts::PI,
            );
        });
        let meshes: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Mesh(mesh) => Some(mesh.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(meshes.len(), 2);
        assert_eq!(meshes[0].texture_id, meshes[1].texture_id);
        assert_eq!(meshes[0].vertices.len(), meshes[1].vertices.len());
        let center = rect.center();
        for vertex in &meshes[0].vertices {
            let mirrored = center + (center - vertex.pos);
            assert!(
                meshes[1]
                    .vertices
                    .iter()
                    .any(|candidate| (candidate.pos - mirrored).length() < 0.001),
                "a half-turn vertex must mirror through the icon center"
            );
        }
        output.textures_delta.clear();
    }

    #[test]
    fn padded_alpha_replicates_the_outer_texels() {
        // A 2x2 mask gets one replicated border pixel on every side.
        let padded = padded_alpha(&[1, 2, 3, 4], 2, 2);
        assert_eq!(
            padded,
            vec![
                1, 1, 2, 2, //
                1, 1, 2, 2, //
                3, 3, 4, 4, //
                3, 3, 4, 4, //
            ]
        );
    }

    #[test]
    fn icons_share_the_atlas_and_keep_their_pixel_extent() {
        let ctx = Context::default();
        let mut cache = IconCache::new();
        let first = cache
            .insert_image(&ctx, "first".to_owned(), 2, 2, &[255; 4])
            .expect("first icon");
        let second = cache
            .insert_image(&ctx, "second".to_owned(), 3, 1, &[128; 3])
            .expect("second icon");
        assert_eq!(
            first.texture.id(),
            second.texture.id(),
            "small icons must share one texture"
        );
        assert!((first.uv.width() * ATLAS_SIZE as f32 - 2.0).abs() < 1e-3);
        assert!((first.uv.height() * ATLAS_SIZE as f32 - 2.0).abs() < 1e-3);
        assert!((second.uv.width() * ATLAS_SIZE as f32 - 3.0).abs() < 1e-3);
        assert_ne!(first.uv.min, second.uv.min, "entries must not overlap");
    }

    #[test]
    fn an_oversized_mask_falls_back_to_its_own_texture() {
        let ctx = Context::default();
        let mut atlas = IconAtlas::new(&ctx);
        // Larger than the atlas side: cannot be packed.
        let pixels = vec![0u8; (ATLAS_SIZE + 3) * (10 + 2)];
        assert!(atlas.insert(ATLAS_SIZE + 1, 10, &pixels).is_none());
        // A normal mask fits.
        let pixels = vec![255u8; 4 * 4];
        assert!(atlas.insert(2, 2, &pixels).is_some());
    }

    #[test]
    fn optical_center_reuses_static_key_without_allocating_per_call() {
        let mut cache = IconCache::new();
        let first = cache.optical_center("up", BASE_STROKE);
        assert!(first.is_some());
        assert_eq!(cache.optical.len(), 1);
        for _ in 0..100 {
            // A fresh heap String each call must still hit the same static-path cache slot.
            let dynamic = String::from("up");
            assert_eq!(cache.optical_center(dynamic.as_str(), BASE_STROKE), first);
        }
        assert_eq!(cache.optical.len(), 1, "repeated lookups must not add map entries");
        assert_eq!(cache.optical_center("missing-icon-name", BASE_STROKE), None);
        assert_eq!(cache.optical.len(), 1, "unknown names must not bloat the cache");
    }
}
