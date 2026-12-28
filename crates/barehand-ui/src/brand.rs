//! The Barehand mark, generated at run time from the upstream outlines and our own bloom table.
//!
//! The upstream still mark's outline and its nine colour fields are mirrored together vertically so
//! the large closed counter sits in the lower right, where a `b` bowl belongs. The fields keep their
//! upstream radii, stop ramps, paint order and inks except for the two widened radii that are
//! Barehand's; the centre `y` values follow the outline's mirror. The film uses FreeHand's pen
//! path to reveal this same mark, not to replace its outline. The Barehand wordmark uses the same
//! 904.75 x 259.78 lockup box as the upstream wordmark, so the surrounding page's geometry is
//! unchanged; it is filled and stroked in the upstream logo ink.

use std::collections::HashMap;
use std::sync::OnceLock;

use egui::{Color32, ColorImage, Context, Mesh, Painter, Pos2, Rect, Shape, TextureHandle, TextureOptions, pos2, vec2};
use solidcraft_icon_svg::{Item, Paint, parse};
use tiny_skia::{
    Color, FillRule, GradientStop, LineJoin, LinearGradient, Paint as SkPaint, PathSegment, Pixmap, Point,
    RadialGradient, Shader, SpreadMode, Stroke, Transform,
};

use crate::brand_anim;
use crate::brand_data::{MARK_PATH, TAGLINE_PATH, WORDMARK_PATH};
use crate::brand_motion::{SplashFrame, WORD_EDGE_FROM};

/// The upstream logo box. Barehand's wordmark is authored in this space.
const LOCKUP_LEFT: f32 = -3.25;
const LOCKUP_TOP: f32 = -9.11;
pub const LOCKUP_WIDTH: f32 = 904.75;
pub const LOCKUP_HEIGHT: f32 = 259.78;

/// The film mark's reference box in the lockup space (FreeHand's splash film outline).
pub const FILM_CENTER_X: f32 = 89.925;
pub const FILM_CENTER_Y: f32 = 119.6;
pub const FILM_HEIGHT: f32 = 256.42;
/// `splash.js`'s `DY` for the opening mark; `DX` is derived from the lockup centre.
pub const SPLASH_MARK_DY: f32 = 23.8;

/// Width divided by height of a Barehand lockup in the shared box.
pub const LOCKUP_ASPECT: f32 = LOCKUP_WIDTH / LOCKUP_HEIGHT;
/// Height divided by width of the standalone mark.
pub const MARK_ASPECT: f32 = 0.7166;

/// The welcome tagline's `viewBox="365 200 563.16 76"` (Barehand's barehand lettering).
const TAGLINE_LEFT: f32 = 365.0;
const TAGLINE_TOP: f32 = 200.0;
const TAGLINE_WIDTH: f32 = 563.16;
const TAGLINE_HEIGHT: f32 = 76.0;
/// Width divided by height of the tagline art.
pub const TAGLINE_ASPECT: f32 = TAGLINE_WIDTH / TAGLINE_HEIGHT;
/// The slogan's accessible name, matching FreeHand's `alt` text.
pub const TAGLINE_ALT: &str = "Give the model a barehand!";
/// The reference art's gradient span in the tagline's own coordinate space.
const TAGLINE_GRADIENT_X1: f32 = 371.81;
const TAGLINE_GRADIENT_X2: f32 = 921.35;
/// The reference's six stop positions, recoloured with Barehand's bloom inks and base. The
/// warm-to-cool flow stays; the FreeHand purple and blue are replaced by our teal and mint.
const TAGLINE_STOPS: [([u8; 3], f32); 6] = [
    ([0xFF, 0xA5, 0x2E], 0.00),
    ([0xFF, 0x6A, 0x2A], 0.22),
    ([0xFF, 0x4A, 0x62], 0.42),
    ([0xD4, 0x3D, 0xD0], 0.58),
    ([0x22, 0xF3, 0xC3], 0.76),
    ([0x4D, 0xFF, 0xBC], 1.00),
];

const BASE_INK: [u8; 3] = [0xD4, 0x3D, 0xD0];

struct Bloom {
    cx: f32,
    cy: f32,
    radius: f32,
    ink: [u8; 3],
}

/// The nine plate blooms as they sit in the 64-unit favicon space. Their centres, ramps and the
/// rounded plate are the upstream artwork; the inks, and the widened b2 and b7 radii, are ours.
const ICON_BLOOMS: [Bloom; 9] = [
    Bloom {
        cx: -11.0,
        cy: 49.0,
        radius: 35.625,
        ink: [0xFF, 0xA5, 0x2E],
    },
    Bloom {
        cx: 32.0,
        cy: 24.375,
        radius: 34.125,
        ink: [0xFF, 0x6A, 0x2A],
    },
    Bloom {
        cx: 78.25,
        cy: 38.375,
        radius: 47.775,
        ink: [0x22, 0xF3, 0xC3],
    },
    Bloom {
        cx: 26.125,
        cy: 50.625,
        radius: 34.125,
        ink: [0xFF, 0x84, 0x3A],
    },
    Bloom {
        cx: 51.375,
        cy: -10.0,
        radius: 35.625,
        ink: [0xFF, 0x52, 0x2A],
    },
    Bloom {
        cx: 37.375,
        cy: -22.0,
        radius: 40.25,
        ink: [0xFF, 0x4A, 0x62],
    },
    Bloom {
        cx: 24.25,
        cy: 2.5,
        radius: 35.625,
        ink: [0xFF, 0x77, 0x4D],
    },
    Bloom {
        cx: 16.125,
        cy: 75.0,
        radius: 52.15,
        ink: [0x4D, 0xFF, 0xBC],
    },
    Bloom {
        cx: -0.125,
        cy: 85.0,
        radius: 40.25,
        ink: [0xFF, 0x5C, 0x3A],
    },
];

const ICON_PLATE: [u8; 3] = [0xD4, 0x3D, 0xD0];

/// Upstream's nine fields on the mark, with Barehand's inks and the two widened radii.
const BLOOMS: [Bloom; 9] = [
    Bloom {
        cx: 7.3,
        cy: 157.8,
        radius: 59.1,
        ink: [0xFF, 0xA5, 0x2E],
    },
    Bloom {
        cx: 87.1,
        cy: 103.9,
        radius: 56.5,
        ink: [0xFF, 0x6A, 0x2A],
    },
    Bloom {
        cx: 172.8,
        cy: 134.7,
        radius: 79.1,
        ink: [0x22, 0xF3, 0xC3],
    },
    Bloom {
        cx: 76.2,
        cy: 161.4,
        radius: 56.5,
        ink: [0xFF, 0x84, 0x3A],
    },
    Bloom {
        cx: 123.0,
        cy: 28.8,
        radius: 59.1,
        ink: [0xFF, 0x52, 0x2A],
    },
    Bloom {
        cx: 97.0,
        cy: 2.5,
        radius: 66.8,
        ink: [0xFF, 0x4A, 0x62],
    },
    Bloom {
        cx: 72.6,
        cy: 56.0,
        radius: 59.1,
        ink: [0xFF, 0x77, 0x4D],
    },
    Bloom {
        cx: 57.7,
        cy: 214.8,
        radius: 86.4,
        ink: [0x4D, 0xFF, 0xBC],
    },
    Bloom {
        cx: 27.5,
        cy: 236.7,
        radius: 66.8,
        ink: [0xFF, 0x5C, 0x3A],
    },
];

fn parse_path(path_data: &str) -> Option<tiny_skia::Path> {
    let source = format!("<svg><path d=\"{path_data}\" fill=\"currentColor\"/></svg>");
    let doc = parse(&source, &[], &[]).ok()?;
    for item in &doc.items {
        if let Item::Node(node) = item
            && matches!(node.fill, Paint::Line)
        {
            return Some(node.path.clone());
        }
    }
    None
}

struct Shapes {
    mark: tiny_skia::Path,
    wordmark: tiny_skia::Path,
    mark_rect: tiny_skia::Rect,
}

fn shapes() -> Option<Shapes> {
    let mark = parse_path(MARK_PATH)?;
    let mark_rect = mark.compute_tight_bounds()?;
    // Vertical mirror about the outline's own centre, not the viewBox centre.
    let cy = (mark_rect.top() + mark_rect.bottom()) * 0.5;
    let mirror = Transform::from_row(1.0, 0.0, 0.0, -1.0, 0.0, 2.0 * cy);
    let mark = mark.transform(mirror)?;
    let wordmark = parse_path(WORDMARK_PATH)?;
    Some(Shapes {
        mark,
        wordmark,
        mark_rect,
    })
}

fn rgba(c: [u8; 3], alpha: u8) -> Color {
    Color::from_rgba(
        c[0] as f32 / 255.0,
        c[1] as f32 / 255.0,
        c[2] as f32 / 255.0,
        alpha as f32 / 255.0,
    )
    .expect("8-bit channels are valid")
}

/// A solid paint; every paint in this file is anti-aliased.
fn solid_paint(colour: Color) -> SkPaint<'static> {
    SkPaint {
        shader: Shader::SolidColor(colour),
        ..SkPaint::default()
    }
}

fn shader_paint(shader: Shader<'static>) -> SkPaint<'static> {
    SkPaint {
        shader,
        ..SkPaint::default()
    }
}

/// Paint the mark (base + nine fields) into a pixmap. `transform` maps logo units to pixels.
///
/// The outline has already been mirrored vertically about `mirror_y`; the field centres are
/// mirrored by the same line, as the legacy Barehand art does. The fields live in the mark's own
/// user space; the fill transform maps the outline and the fields together.
fn paint_mark(pixmap: &mut Pixmap, mark: &tiny_skia::Path, transform: Transform, mirror_y: f32) {
    let solid = solid_paint(rgba(BASE_INK, 255));
    pixmap.fill_path(mark, &solid, FillRule::Winding, transform, None);

    for bloom in &BLOOMS {
        let stops = vec![
            GradientStop::new(0.0, rgba(bloom.ink, 255)),
            GradientStop::new(0.45, rgba(bloom.ink, 179)),
            GradientStop::new(1.0, rgba(bloom.ink, 0)),
        ];
        let center = Point::from_xy(bloom.cx, 2.0 * mirror_y - bloom.cy);
        let Some(shader) = RadialGradient::new(
            center,
            0.0,
            center,
            bloom.radius,
            stops,
            SpreadMode::Pad,
            Transform::identity(),
        ) else {
            continue;
        };
        // The base already owns the antialiased silhouette. Tint its pixels without
        // accumulating coverage at the same edge for every successive bloom.
        let mut paint = shader_paint(shader);
        paint.blend_mode = tiny_skia::BlendMode::SourceAtop;
        pixmap.fill_rect(mark.bounds(), &paint, transform, None);
    }
}

/// The film mark's current centre and (scaled) height in the splash lockup box.
pub fn film_mark_target(lockup: Rect) -> (Pos2, f32) {
    let scale = lockup.height() / LOCKUP_HEIGHT;
    let centre = Pos2::new(
        lockup.left() + (FILM_CENTER_X - LOCKUP_LEFT) * scale,
        lockup.top() + (FILM_CENTER_Y - LOCKUP_TOP) * scale,
    );
    (centre, FILM_HEIGHT * scale)
}

/// An ordered cross-section of the reveal mask in logo units. The finished artwork supplies
/// both the contour and the colour at every point, including during the initial stroke.
struct Rung {
    centre: Pos2,
    side: egui::Vec2,
    distance: f32,
}

static FILM_RIBBON: OnceLock<Option<Vec<Rung>>> = OnceLock::new();

fn flatten_outline() -> Option<Vec<[f32; 2]>> {
    let path = parse_path(brand_anim::OUTLINE)?;
    let mut points = Vec::new();
    let mut current = Point::from_xy(0.0, 0.0);
    let mut start = current;
    for segment in path.segments() {
        match segment {
            PathSegment::MoveTo(p) => {
                current = p;
                start = p;
                points.push([p.x, p.y]);
            }
            PathSegment::LineTo(p) => {
                current = p;
                points.push([p.x, p.y]);
            }
            PathSegment::QuadTo(c, p) => {
                for i in 1..=16 {
                    let t = i as f32 / 16.0;
                    let a = 1.0 - t;
                    let x = a * a * current.x + 2.0 * a * t * c.x + t * t * p.x;
                    let y = a * a * current.y + 2.0 * a * t * c.y + t * t * p.y;
                    points.push([x, y]);
                }
                current = p;
            }
            PathSegment::CubicTo(c1, c2, p) => {
                for i in 1..=16 {
                    let t = i as f32 / 16.0;
                    let a = 1.0 - t;
                    let x = a * a * a * current.x + 3.0 * a * a * t * c1.x + 3.0 * a * t * t * c2.x + t * t * t * p.x;
                    let y = a * a * a * current.y + 3.0 * a * a * t * c1.y + 3.0 * a * t * t * c2.y + t * t * t * p.y;
                    points.push([x, y]);
                }
                current = p;
            }
            PathSegment::Close => {
                if points
                    .first()
                    .is_some_and(|first| (first[0] - start.x).abs() > 0.001 || (first[1] - start.y).abs() > 0.001)
                {
                    points.push([start.x, start.y]);
                }
            }
        }
    }
    if points.len() < 8 {
        return None;
    }
    // Equal arc-length samples, as pen.js does with a .5 grid-unit step.
    let mut lengths = vec![0.0f32];
    for pair in points.windows(2) {
        let length = (pair[1][0] - pair[0][0]).hypot(pair[1][1] - pair[0][1]);
        lengths.push(lengths.last().copied().unwrap_or(0.0) + length);
    }
    let total = *lengths.last().unwrap_or(&0.0);
    let count = (total / 0.5).ceil().max(8.0) as usize;
    let mut sampled = Vec::with_capacity(count);
    let mut next = 1;
    for i in 0..count {
        let want = i as f32 * total / count as f32;
        while next < lengths.len() - 1 && lengths[next] < want {
            next += 1;
        }
        let span = (lengths[next] - lengths[next - 1]).max(0.0001);
        let k = (want - lengths[next - 1]) / span;
        sampled.push([
            points[next - 1][0] + (points[next][0] - points[next - 1][0]) * k,
            points[next - 1][1] + (points[next][1] - points[next - 1][1]) * k,
        ]);
    }
    Some(sampled)
}

fn build_ribbon() -> Option<Vec<Rung>> {
    let points = flatten_outline()?;
    let n = points.len();
    let left = points
        .iter()
        .enumerate()
        .min_by(|a, b| a.1[0].total_cmp(&b.1[0]))
        .map(|(i, _)| i)?;
    let right = points
        .iter()
        .enumerate()
        .max_by(|a, b| a.1[0].total_cmp(&b.1[0]))
        .map(|(i, _)| i)?;
    // Pair the two walks from the left tip to the right. Use the same indices for the
    // guide (distances) and the exterior mask (geometry); no copies of either walk.
    let a = |i: usize| (left + i) % n;
    let b = |j: usize| (left + n - j) % n;
    let a_len = (right + n - left) % n + 1;
    let b_len = n + 2 - a_len;
    let stride = b_len + 1;
    let mut distance = vec![f32::INFINITY; (a_len + 1) * stride];
    distance[0] = 0.0;
    for i in 0..a_len {
        let p = points[a(i)];
        for j in 0..b_len {
            let q = points[b(j)];
            let rung = (p[0] - q[0]).hypot(p[1] - q[1]);
            let d = i * stride + j;
            let best = distance[d].min(distance[d + 1]).min(distance[d + stride]);
            distance[d + stride + 1] = rung + best;
        }
    }
    let mut steps = Vec::with_capacity(n);
    let (mut i, mut j) = (a_len - 1, b_len - 1);
    loop {
        steps.push((a(i), b(j)));
        if i == 0 && j == 0 {
            break;
        }
        let d = i * stride + j;
        let (diagonal, up, left) = (distance[d], distance[d + 1], distance[d + stride]);
        if diagonal <= up && diagonal <= left {
            i -= 1;
            j -= 1;
        } else if up <= left {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    // The single-contour guide is narrower than the final three-contour mark. Expand along
    // its own normals, not along each rung: consecutive rungs often share a single endpoint.
    // Mapping shared points once avoids folds (and repeated blending) along the curved edges.
    const SCALE: f32 = FILM_HEIGHT / brand_anim::FIT;
    let top = points.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min);
    let bottom = points.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max);
    let centre_y = (top + bottom) * 0.5;
    // Match the outline's expansion in logo space. A whole extra grid unit reveals
    // a visible step wherever the unfinished stroke crosses a later one.
    let expansion = (LOCKUP_HEIGHT - (bottom - top) * SCALE) * 0.5;
    let fitted: Vec<_> = points
        .iter()
        .enumerate()
        .map(|(i, &[x, y])| {
            let [x0, y0] = points[(i + n - 1) % n];
            let [x1, y1] = points[(i + 1) % n];
            let normal = vec2(x1 - x0, y1 - y0).rot90().normalized();
            // The first and last rungs collapse to points, so their side pairs cannot
            // cover the filtered tip. Let just those two points clear the outline.
            let pad = if i == left || i == right { SCALE } else { expansion };
            pos2(FILM_CENTER_X, LOCKUP_TOP + LOCKUP_HEIGHT * 0.5) + vec2(x - 32.0, y - centre_y) * SCALE + normal * pad
        })
        .collect();
    let mut ribbon: Vec<Rung> = Vec::with_capacity(steps.len());
    for (i, j) in steps.into_iter().rev() {
        let (p, q) = (fitted[i], fitted[j]);
        let centre = p.lerp(q, 0.5);
        let side = (p - q) * 0.5;
        let distance = ribbon
            .last()
            .map_or(0.0, |last| last.distance + last.centre.distance(centre));
        ribbon.push(Rung { centre, side, distance });
    }
    Some(ribbon)
}

/// Reveal the cached mark along the pen guide. Apply the same UV-to-screen transform as
/// the whole lockup, including the moving tip, so the ink never changes scale at pen-up.
fn append_stroke(mesh: &mut Mesh, rect: Rect, pen: f32, pixels_per_point: f32) {
    let Some(ribbon) = FILM_RIBBON.get_or_init(build_ribbon).as_ref() else {
        return;
    };
    let distance = pen * ribbon.last().expect("pen guide").distance;
    let next = ribbon
        .partition_point(|r| r.distance < distance)
        .clamp(1, ribbon.len() - 1);
    let (a, b) = (&ribbon[next - 1], &ribbon[next]);
    let t = ((distance - a.distance) / (b.distance - a.distance).max(f32::EPSILON)).clamp(0.0, 1.0);
    let head = Rung {
        centre: a.centre.lerp(b.centre, t),
        side: a.side + (b.side - a.side) * t,
        distance,
    };
    let vertex = |p: Pos2| {
        let uv = pos2(
            ((p.x - LOCKUP_LEFT) / LOCKUP_WIDTH).clamp(0.0, 1.0),
            ((p.y - LOCKUP_TOP) / LOCKUP_HEIGHT).clamp(0.0, 1.0),
        );
        egui::epaint::Vertex {
            pos: rect.lerp_inside(uv.to_vec2()),
            uv,
            color: Color32::WHITE,
        }
    };
    // The texture smooths the finished silhouette, but not the moving cut or the edges
    // through self-intersections. Feather those in device pixels, not in logo units.
    let pixel = LOCKUP_WIDTH / (rect.width() * pixels_per_point);
    let radius = head.side.length();
    let segments = ((radius / pixel).sqrt() * 4.0).ceil().clamp(8.0, 48.0) as usize;
    mesh.reserve_vertices((next + 1) * 4 + segments * 2 + 1);
    mesh.reserve_triangles(next * 6 + segments * 3);
    let edge_pair = |mesh: &mut Mesh, edge: Pos2, outward: egui::Vec2| {
        mesh.vertices.push(vertex(edge - outward));
        mesh.vertices.push(egui::epaint::Vertex {
            color: Color32::TRANSPARENT,
            ..vertex(edge + outward)
        });
    };
    let join = |mesh: &mut Mesh, a: u32, b: u32| {
        mesh.add_triangle(a, a + 1, b);
        mesh.add_triangle(b, a + 1, b + 1);
    };
    for rung in ribbon[..next].iter().chain([&head]) {
        let i = mesh.vertices.len() as u32;
        let feather = rung.side * (0.5 * pixel / rung.side.length().max(0.5 * pixel));
        edge_pair(mesh, rung.centre + rung.side + feather, feather);
        edge_pair(mesh, rung.centre - rung.side - feather, -feather);
        if i > 0 {
            join(mesh, i - 4, i);
            join(mesh, i - 2, i + 2);
            mesh.add_triangle(i - 4, i, i - 2);
            mesh.add_triangle(i - 2, i, i + 2);
        }
    }
    if radius <= f32::EPSILON {
        return;
    }
    let centre = mesh.vertices.len() as u32;
    mesh.vertices.push(vertex(head.centre));
    let side = head.side / radius;
    let forward = -side.rot90();
    let reach = distance.min(radius);
    let half = (pixel * 0.5).min(reach);
    // Share both end pairs with the ribbon so no seam opens as the pen moves.
    let mut previous = centre - 4;
    for step in 1..=segments {
        let index = if step == segments {
            centre - 2
        } else {
            let (sin, cos) = (std::f32::consts::PI * step as f32 / segments as f32).sin_cos();
            let edge = head.centre + head.side * cos + forward * (reach * sin);
            let index = mesh.vertices.len() as u32;
            let feather = (side * cos + forward * sin) * half;
            edge_pair(mesh, edge + feather, feather);
            index
        };
        mesh.add_triangle(centre, previous, index);
        join(mesh, previous, index);
        previous = index;
    }
}

fn paint_wordmark(pixmap: &mut Pixmap, wordmark: &tiny_skia::Path, transform: Transform, ink: Color32) {
    let paint = solid_paint(
        Color::from_rgba(
            ink.r() as f32 / 255.0,
            ink.g() as f32 / 255.0,
            ink.b() as f32 / 255.0,
            ink.a() as f32 / 255.0,
        )
        .expect("valid ink"),
    );
    pixmap.fill_path(wordmark, &paint, FillRule::Winding, transform, None);
    // The upstream logo art paints the wordmark fill + a 4-unit round-joined stroke in the same
    // ink; the stroke is what makes the hairlines visible at sidebar size.
    let stroke = Stroke {
        width: 4.0,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pixmap.stroke_path(wordmark, &paint, &stroke, transform, None);
}

fn to_texture(ctx: &Context, width: u32, height: u32, pixmap: &Pixmap, name: String) -> TextureHandle {
    let image = ColorImage::from_rgba_premultiplied([width as usize, height as usize], pixmap.data());
    ctx.load_texture(name, image, TextureOptions::LINEAR)
}

/// Rasterise the standalone mark at the given pixel height. Returns width, height and pixels.
fn render_mark(height_px: u32) -> Option<(u32, u32, Pixmap)> {
    let shapes = shapes()?;
    let height_px = height_px.max(1);
    let bounds = shapes.mark_rect;
    let scale = height_px as f32 / bounds.height();
    let width_px = (bounds.width() * scale).round().max(1.0) as u32;
    let mut pixmap = Pixmap::new(width_px, height_px)?;
    let transform = Transform::from_row(scale, 0.0, 0.0, scale, -bounds.left() * scale, -bounds.top() * scale);
    let mirror_y = (bounds.top() + bounds.bottom()) * 0.5;
    paint_mark(&mut pixmap, &shapes.mark, transform, mirror_y);
    Some((width_px, height_px, pixmap))
}

/// Rasterise the welcome tagline art at the given pixel width, with Barehand's bloom gradient.
fn render_tagline(width_px: u32) -> Option<(u32, u32, Pixmap)> {
    let width_px = width_px.max(1);
    let scale = width_px as f32 / TAGLINE_WIDTH;
    let height_px = (TAGLINE_HEIGHT * scale).round().max(1.0) as u32;
    let tagline = parse_path(TAGLINE_PATH)?;
    let mut pixmap = Pixmap::new(width_px, height_px)?;
    let transform = Transform::from_row(scale, 0.0, 0.0, scale, -TAGLINE_LEFT * scale, -TAGLINE_TOP * scale);
    let stops = TAGLINE_STOPS
        .iter()
        .map(|(ink, position)| GradientStop::new(*position, rgba(*ink, 255)))
        .collect();
    let shader = LinearGradient::new(
        Point::from_xy(TAGLINE_GRADIENT_X1, 0.0),
        Point::from_xy(TAGLINE_GRADIENT_X2, 0.0),
        stops,
        SpreadMode::Pad,
        Transform::identity(),
    )?;
    pixmap.fill_path(&tagline, &shader_paint(shader), FillRule::Winding, transform, None);
    Some((width_px, height_px, pixmap))
}

fn rounded_rect_path(x: f32, y: f32, width: f32, height: f32, radius: f32) -> Option<tiny_skia::Path> {
    let radius = radius.min(width * 0.5).min(height * 0.5);
    let kappa = 0.552_284_8;
    let mut path = tiny_skia::PathBuilder::new();
    path.move_to(x + radius, y);
    path.line_to(x + width - radius, y);
    path.cubic_to(
        x + width - radius + radius * kappa,
        y,
        x + width,
        y + radius - radius * kappa,
        x + width,
        y + radius,
    );
    path.line_to(x + width, y + height - radius);
    path.cubic_to(
        x + width,
        y + height - radius + radius * kappa,
        x + width - radius + radius * kappa,
        y + height,
        x + width - radius,
        y + height,
    );
    path.line_to(x + radius, y + height);
    path.cubic_to(
        x + radius - radius * kappa,
        y + height,
        x,
        y + height - radius + radius * kappa,
        x,
        y + height - radius,
    );
    path.line_to(x, y + radius);
    path.cubic_to(
        x,
        y + radius - radius * kappa,
        x + radius - radius * kappa,
        y,
        x + radius,
        y,
    );
    path.close();
    path.finish()
}

/// Rasterise the application icon: the mirrored mark in white over a rounded plate carrying the
/// nine colour fields. The plate geometry is upstream FreeHand's; the inks and two radii are ours.
fn render_icon(size_px: u32) -> Option<(u32, u32, Pixmap)> {
    let size_px = size_px.max(1);
    let size = size_px as f32;
    let scale = size / 64.0;
    let plate = rounded_rect_path(0.0, 0.0, size, size, 14.4 * scale)?;
    let mut pixmap = Pixmap::new(size_px, size_px)?;
    let plate_paint = solid_paint(rgba(ICON_PLATE, 255));
    pixmap.fill_path(&plate, &plate_paint, FillRule::Winding, Transform::identity(), None);
    for bloom in &ICON_BLOOMS {
        let center = Point::from_xy(bloom.cx * scale, bloom.cy * scale);
        let stops = vec![
            GradientStop::new(0.0, rgba(bloom.ink, 255)),
            GradientStop::new(1.0, rgba(bloom.ink, 0)),
        ];
        let Some(shader) = RadialGradient::new(
            center,
            0.0,
            center,
            bloom.radius * scale,
            stops,
            SpreadMode::Pad,
            Transform::identity(),
        ) else {
            continue;
        };
        pixmap.fill_path(
            &plate,
            &shader_paint(shader),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    let shapes = shapes()?;
    let bounds = shapes.mark_rect;
    let mark_scale = (56.0 * scale) / bounds.height();
    let center_x = (bounds.left() + bounds.right()) * 0.5;
    let center_y = (bounds.top() + bounds.bottom()) * 0.5;
    let transform = Transform::from_row(
        mark_scale,
        0.0,
        0.0,
        mark_scale,
        size * 0.5 - center_x * mark_scale,
        size * 0.5 - center_y * mark_scale,
    );
    let white_paint = solid_paint(rgba([0xFF, 0xFF, 0xFF], 255));
    pixmap.fill_path(&shapes.mark, &white_paint, FillRule::Winding, transform, None);
    Some((size_px, size_px, pixmap))
}

/// The application icon as straight-alpha RGBA, for the window handle and the icon build tool.
pub fn icon_rgba(size_px: u32) -> Option<(u32, u32, Vec<u8>)> {
    let (width, height, pixmap) = render_icon(size_px)?;
    Some((width, height, straight_rgba(pixmap)))
}

/// The same artwork as the welcome screen, ready for transparent PNG export.
pub fn welcome_rgba(width_px: u32, dark: bool) -> Option<image::RgbaImage> {
    let (width, height, pixels) = render_lockup(width_px, logo_ink(dark))?;
    image::RgbaImage::from_raw(width, height, straight_rgba(pixels))
}

/// The welcome screen's lettering, with a straight rather than premultiplied alpha channel.
pub fn tagline_rgba(width_px: u32) -> Option<image::RgbaImage> {
    let (width, height, pixels) = render_tagline(width_px)?;
    image::RgbaImage::from_raw(width, height, straight_rgba(pixels))
}

fn logo_ink(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(0xF5, 0xF5, 0xF2)
    } else {
        Color32::from_rgb(0x0B, 0x0B, 0x0C)
    }
}

fn straight_rgba(pixmap: Pixmap) -> Vec<u8> {
    let mut data = pixmap.take();
    for pixel in data.as_chunks_mut::<4>().0 {
        let alpha = pixel[3] as u32;
        if alpha > 0 && alpha < 255 {
            pixel[0] = ((pixel[0] as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
            pixel[1] = ((pixel[1] as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
            pixel[2] = ((pixel[2] as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
    data
}

/// Rasterise the welcome lockup at the given pixel width. Returns width, height and pixels.
fn render_lockup(width_px: u32, ink: Color32) -> Option<(u32, u32, Pixmap)> {
    let shapes = shapes()?;
    let width_px = width_px.max(1);
    let scale = width_px as f32 / LOCKUP_WIDTH;
    let height_px = (LOCKUP_HEIGHT * scale).round().max(1.0) as u32;
    let mut pixmap = Pixmap::new(width_px, height_px)?;
    let transform = Transform::from_row(scale, 0.0, 0.0, scale, -LOCKUP_LEFT * scale, -LOCKUP_TOP * scale);
    let mirror_y = (shapes.mark_rect.top() + shapes.mark_rect.bottom()) * 0.5;
    paint_mark(&mut pixmap, &shapes.mark, transform, mirror_y);
    paint_wordmark(&mut pixmap, &shapes.wordmark, transform, ink);
    Some((width_px, height_px, pixmap))
}

/// A small most-recent cache keeps a resize from retaining every intermediate size.
struct Recent<K, V> {
    entries: Vec<(K, V)>,
}

impl<K, V> Default for Recent<K, V> {
    fn default() -> Self {
        Self { entries: Vec::new() }
    }
}

impl<K: PartialEq, V: Clone> Recent<K, V> {
    const LIMIT: usize = 4;

    #[cfg(test)]
    fn get(&self, key: &K) -> Option<V> {
        self.entries
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.clone())
    }

    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.entries
            .iter_mut()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value)
    }

    fn insert(&mut self, key: K, value: V) {
        self.entries.retain(|(candidate, _)| candidate != &key);
        if self.entries.len() >= Self::LIMIT {
            self.entries.remove(0);
        }
        self.entries.push((key, value));
    }

    fn retain(&mut self, mut keep: impl FnMut(&V) -> bool) {
        self.entries.retain(|(_, value)| keep(value));
    }
}

/// The number of passes a cached brand texture stays alive after it was last requested.
///
/// egui can replay a pass (for example a reflow frame), so a texture used in the previous pass is
/// kept for a few passes. Once the welcome page or splash stops asking for its art, the textures
/// are released instead of staying resident for the rest of the session.
const RETAIN_PASSES: u64 = 4;

/// A cached texture and the last pass that asked for it.
#[derive(Clone)]
struct Cached {
    texture: TextureHandle,
    last_used_pass: u64,
}

impl Cached {
    fn new(texture: TextureHandle, pass: u64) -> Self {
        Self {
            texture,
            last_used_pass: pass,
        }
    }

    fn touch(&mut self, pass: u64) -> TextureHandle {
        self.last_used_pass = pass;
        self.texture.clone()
    }

    fn is_stale(&self, pass: u64) -> bool {
        cached_art_is_stale(self.last_used_pass, pass)
    }
}

/// Whether art last requested in `last_used_pass` can be released in `pass`.
fn cached_art_is_stale(last_used_pass: u64, pass: u64) -> bool {
    pass.saturating_sub(last_used_pass) > RETAIN_PASSES
}

/// Rasterised brand images, cached for the current DPI and theme.
#[derive(Default)]
pub struct BrandCache {
    marks: HashMap<u32, Cached>,
    icons: HashMap<u32, Cached>,
    taglines: Recent<u32, Cached>,
    lockups: Recent<(bool, u32), Cached>,
}

impl BrandCache {
    /// A new cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Release stale brand textures after drawing the page. Recent passes are retained so that
    /// a transient layout change does not force the splash art to be rasterized again.
    pub fn maintain(&mut self, ctx: &Context) {
        let pass = ctx.cumulative_pass_nr();
        self.marks.retain(|_, slot| !slot.is_stale(pass));
        self.icons.retain(|_, slot| !slot.is_stale(pass));
        self.taglines.retain(|slot| !slot.is_stale(pass));
        self.lockups.retain(|slot| !slot.is_stale(pass));
    }

    /// Drop stale art even if the application has not called [`Self::maintain`] yet.
    fn prune(&mut self, ctx: &Context) {
        self.maintain(ctx);
    }

    /// The sidebar mark at a logical height, rendered at the current scale.
    pub fn mark(&mut self, ctx: &Context, height_points: f32) -> Option<TextureHandle> {
        self.prune(ctx);
        let pass = ctx.cumulative_pass_nr();
        let height_px = (height_points * ctx.pixels_per_point()).round().max(1.0) as u32;
        if let Some(slot) = self.marks.get_mut(&height_px) {
            return Some(slot.touch(pass));
        }
        let (width, height, pixmap) = render_mark(height_px)?;
        let texture = to_texture(ctx, width, height, &pixmap, format!("brand:mark:{width}x{height}"));
        self.marks.insert(height_px, Cached::new(texture.clone(), pass));
        Some(texture)
    }

    /// The application icon (the rounded bloom plate) at a logical size.
    pub fn icon(&mut self, ctx: &Context, size_points: f32) -> Option<TextureHandle> {
        self.prune(ctx);
        let pass = ctx.cumulative_pass_nr();
        let size_px = (size_points * ctx.pixels_per_point()).round().max(1.0) as u32;
        if let Some(slot) = self.icons.get_mut(&size_px) {
            return Some(slot.touch(pass));
        }
        let (width, height, pixmap) = render_icon(size_px)?;
        let texture = to_texture(ctx, width, height, &pixmap, format!("brand:icon:{width}x{height}"));
        self.icons.insert(size_px, Cached::new(texture.clone(), pass));
        Some(texture)
    }

    /// The welcome tagline at a logical width, with Barehand's bloom gradient.
    pub fn tagline(&mut self, ctx: &Context, width_points: f32) -> Option<TextureHandle> {
        self.prune(ctx);
        let pass = ctx.cumulative_pass_nr();
        let width_px = (width_points * ctx.pixels_per_point()).round().max(1.0) as u32;
        if let Some(slot) = self.taglines.get_mut(&width_px) {
            return Some(slot.touch(pass));
        }
        let (width, height, pixmap) = render_tagline(width_px)?;
        let texture = to_texture(ctx, width, height, &pixmap, format!("brand:tagline:{width}x{height}"));
        self.taglines.insert(width_px, Cached::new(texture.clone(), pass));
        Some(texture)
    }

    /// The welcome lockup at a logical width, with the wordmark in the logo ink.
    pub fn lockup(&mut self, ctx: &Context, dark: bool, width_points: f32) -> Option<TextureHandle> {
        self.prune(ctx);
        let pass = ctx.cumulative_pass_nr();
        let width_px = (width_points * ctx.pixels_per_point()).round().max(1.0) as u32;
        let key = (dark, width_px);
        if let Some(slot) = self.lockups.get_mut(&key) {
            return Some(slot.touch(pass));
        }
        // The upstream logo art uses its own ink, not the theme's body ink.
        let (width, height, pixmap) = render_lockup(width_px, logo_ink(dark))?;
        let texture = to_texture(
            ctx,
            width,
            height,
            &pixmap,
            format!("brand:lockup:{width}x{height}:{dark}"),
        );
        self.lockups.insert(key, Cached::new(texture.clone(), pass));
        Some(texture)
    }

    /// Reveal, separate and fly the same cached lockup from the first stroke to the sidebar.
    pub fn paint_splash(&mut self, painter: &Painter, dark: bool, rect: Rect, raster_width: f32, frame: SplashFrame) {
        if frame.pen <= 0.0 {
            return;
        }
        let Some(texture) = self.lockup(painter.ctx(), dark, raster_width) else {
            return;
        };
        if frame.word_wipe >= 1.0 {
            painter.image(
                texture.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            return;
        }
        let (target, _) = film_mark_target(rect);
        let offset = vec2(
            rect.center().x - target.x,
            SPLASH_MARK_DY * rect.height() / LOCKUP_HEIGHT,
        ) * frame.shift;
        let scaled = Rect::from_min_size(
            target + offset + (rect.min - target) * frame.mark_scale,
            rect.size() * frame.mark_scale,
        );
        let mut mesh = Mesh::with_texture(texture.id());
        if frame.pen < 1.0 {
            append_stroke(&mut mesh, scaled, frame.pen, painter.ctx().pixels_per_point());
            painter.add(Shape::mesh(mesh));
            return;
        }
        mesh.reserve_vertices(10);
        mesh.reserve_triangles(6);
        // The wipe starts in the transparent gap between the mark and the first letter.
        let split = (WORD_EDGE_FROM - LOCKUP_LEFT) / LOCKUP_WIDTH;
        let mark = Rect::from_min_size(scaled.min, vec2(scaled.width() * split, scaled.height()));
        mesh.add_rect_with_uv(mark, Rect::from_min_max(Pos2::ZERO, pos2(split, 1.0)), Color32::WHITE);
        // Follow the moving mark's right edge, so the first letters cannot cross its tail.
        let slide = 23.0 * (1.0 - frame.word_wipe) * rect.width() / LOCKUP_WIDTH;
        let dx = mark.right() - rect.left() - split * rect.width() - slide;
        append_wordmark(&mut mesh, rect.translate(vec2(dx, 0.0)), frame);
        painter.add(Shape::mesh(mesh));
    }
}

/// A solid strip and a 32-unit soft leading edge. There is no geometry beyond the wipe,
/// so even at the first nonzero opacity a later letter cannot flash through unmasked.
fn append_wordmark(mesh: &mut Mesh, rect: Rect, frame: SplashFrame) {
    if frame.word_opacity <= 0.0 {
        return;
    }
    const FEATHER: f32 = 32.0;
    let end = frame.word_edge.min(LOCKUP_LEFT + LOCKUP_WIDTH);
    let knee = frame.word_edge - FEATHER;
    let first = mesh.vertices.len();
    let mid = (WORD_EDGE_FROM < knee && knee < end).then_some(knee);
    for x in [Some(WORD_EDGE_FROM), mid, Some(end)].into_iter().flatten() {
        let u = (x - LOCKUP_LEFT) / LOCKUP_WIDTH;
        let alpha = frame.word_opacity * ((frame.word_edge - x) / FEATHER).clamp(0.0, 1.0);
        let color = Color32::from_white_alpha((alpha * 255.0).round() as u8);
        let index = mesh.vertices.len();
        for y in [0.0, 1.0] {
            let uv = pos2(u, y);
            mesh.vertices.push(egui::epaint::Vertex {
                pos: rect.lerp_inside(uv.to_vec2()),
                uv,
                color,
            });
        }
        if index > first {
            let i = index as u32;
            mesh.add_triangle(i - 2, i, i - 1);
            mesh.add_triangle(i - 1, i, i + 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lockup_rasterises_both_artworks() {
        let (width, height, pixmap) = render_lockup(300, Color32::from_rgb(24, 24, 27)).unwrap();
        assert_eq!(width, 300);
        assert!(height > 80 && height < 92, "lockup height {height}");
        let data = pixmap.data();
        // The mark's saturated inks and the wordmark's nearly black ink must both be present.
        let colored = data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0 && (p[0] != p[1] || p[1] != p[2]))
            .count();
        let dark = data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 200 && p[0] < 80 && p[1] < 80 && p[2] < 80)
            .count();
        assert!(colored > 500, "mark pixels: {colored}");
        assert!(dark > 500, "wordmark pixels: {dark}");
    }

    #[test]
    fn the_mark_rasterises_at_a_sidebar_height() {
        let (width, height, pixmap) = render_mark(27).unwrap();
        assert_eq!(height, 27);
        assert!(width > 10 && width < 30);
        assert!(pixmap.data().as_chunks::<4>().0.iter().any(|p| p[3] > 0));
    }

    #[test]
    fn blooms_preserve_the_antialiased_silhouette() {
        let art = shapes().unwrap();
        let (w, h, tinted) = render_mark(256).unwrap();
        let bounds = art.mark_rect;
        let scale = h as f32 / bounds.height();
        let transform = Transform::from_row(scale, 0.0, 0.0, scale, -bounds.left() * scale, -bounds.top() * scale);
        let mut mask = Pixmap::new(w, h).unwrap();
        mask.fill_path(
            &art.mark,
            &solid_paint(Color::WHITE),
            FillRule::Winding,
            transform,
            None,
        );
        let mut edges = 0;
        for (base, pixel) in mask.pixels().iter().zip(tinted.pixels()) {
            if (1..255).contains(&base.alpha()) {
                edges += 1;
            }
            assert!(
                base.alpha().abs_diff(pixel.alpha()) <= 1,
                "{} vs {}",
                base.alpha(),
                pixel.alpha()
            );
        }
        assert!(edges > 256);
    }

    #[test]
    fn moving_pen_tip_has_a_device_pixel_of_antialiasing() {
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(600.0, 600.0 / LOCKUP_ASPECT));
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 3.0] {
            for step in 1..100 {
                let mut mesh = Mesh::default();
                append_stroke(&mut mesh, rect, step as f32 / 100.0, scale);
                assert!(mesh.is_valid());
                let mut edge = 0;
                // Only count the arc following the fan centre, not the two ribbon sides.
                let tip = mesh
                    .vertices
                    .windows(2)
                    .rposition(|pair| pair[0].color == Color32::WHITE && pair[1].color == Color32::WHITE)
                    .unwrap();
                for pair in mesh.vertices[tip + 1..].windows(2) {
                    if pair[1].color != Color32::TRANSPARENT {
                        continue;
                    }
                    assert_eq!(pair[0].color, Color32::WHITE);
                    let width = pair[0].pos.distance(pair[1].pos) * scale;
                    assert!(width <= 1.001);
                    if width > 0.99 {
                        edge += 1;
                    }
                }
                assert!(edge >= 4, "missing antialiasing at {step}% on {scale}x");
            }
        }
    }

    #[test]
    fn the_last_pen_frame_covers_the_same_ink_as_the_finished_mark() {
        for width in [320, 900] {
            let (w, h, pixels) = render_lockup(width, Color32::WHITE).unwrap();
            let rect = Rect::from_min_size(Pos2::ZERO, vec2(w as f32, h as f32));
            let mut mesh = Mesh::default();
            append_stroke(&mut mesh, rect, 0.99999, 1.0);
            let mut coverage = vec![0.0_f32; pixels.pixels().len()];
            for triangle in mesh.triangles() {
                let vertices = triangle.map(|i| mesh.vertices[i as usize]);
                let [a, b, c] = vertices.map(|v| v.pos);
                let [aa, ab, ac] = vertices.map(|v| f32::from(v.color.a()) / 255.0);
                let area = (b - a).rot90().dot(c - a);
                if area.abs() < f32::EPSILON {
                    continue;
                }
                let bounds = Rect::from_two_pos(a, b).union(Rect::from_two_pos(a, c));
                for y in bounds.top() as usize..bounds.bottom().ceil() as usize {
                    for x in bounds.left() as usize..bounds.right().ceil() as usize {
                        let p = pos2(x as f32 + 0.5, y as f32 + 0.5);
                        let edges = [
                            (b - a).rot90().dot(p - a),
                            (c - b).rot90().dot(p - b),
                            (a - c).rot90().dot(p - c),
                        ];
                        if edges.iter().all(|&d| d >= 0.0) || edges.iter().all(|&d| d <= 0.0) {
                            let mask = (edges[1] * aa + edges[2] * ab + edges[0] * ac) / area;
                            let i = y * w as usize + x;
                            let alpha = f32::from(pixels.pixels()[i].alpha()) / 255.0;
                            coverage[i] += (1.0 - coverage[i]) * mask * alpha;
                        }
                    }
                }
            }
            let split = ((WORD_EDGE_FROM - LOCKUP_LEFT) / LOCKUP_WIDTH * w as f32) as usize;
            // Count lost fringes and extra blending at the two crossings against the
            // original alpha, not just the bounding box or the width of the mask.
            let mut ink = 0.0;
            let mut error = 0.0;
            for (i, pixel) in pixels.pixels().iter().enumerate() {
                if i % (w as usize) >= split {
                    assert_eq!(coverage[i], 0.0, "the pen must not expose the lettering");
                    continue;
                }
                let alpha = f32::from(pixel.alpha()) / 255.0;
                if alpha > 0.5 {
                    assert!(coverage[i] > 0.0, "{w}px at {},{}", i % w as usize, i / w as usize);
                }
                ink += alpha;
                error += (coverage[i] - alpha).abs();
            }
            assert!(
                error < ink * 0.005,
                "pen-up changed {error} of {ink} covered pixels at {w}px"
            );
        }
    }

    #[test]
    fn the_film_can_split_the_lockup_without_cutting_either_outline() {
        let art = shapes().unwrap();
        assert!(art.mark_rect.right() < WORD_EDGE_FROM);
        assert!(art.wordmark.compute_tight_bounds().unwrap().left() > WORD_EDGE_FROM);
        let (width, _, pixels) = render_lockup(320, Color32::WHITE).unwrap();
        let gap = ((WORD_EDGE_FROM - LOCKUP_LEFT) / LOCKUP_WIDTH * width as f32) as usize;
        assert!(
            pixels
                .pixels()
                .iter()
                .skip(gap)
                .step_by(width as usize)
                .all(|p| p.alpha() == 0)
        );
    }

    #[test]
    fn the_mark_fields_land_on_their_own_side_of_the_glyph() {
        let (width, height, pixmap) = render_mark(128).unwrap();
        let data = pixmap.data();
        let mut teal_right = 0;
        let mut warm_left = 0;
        for y in 0..height {
            for x in 0..width {
                let offset = ((y * width + x) * 4) as usize;
                let pixel = &data[offset..offset + 4];
                if pixel[3] <= 128 {
                    continue;
                }
                if x * 2 >= width && pixel[0] < 120 && pixel[1] > 180 && pixel[2] > 150 {
                    teal_right += 1;
                }
                if x * 2 < width && pixel[0] > 200 && pixel[1] < 220 && pixel[2] < 120 {
                    warm_left += 1;
                }
            }
        }
        assert!(teal_right > 50, "the right-side teal bloom moved: {teal_right}");
        assert!(warm_left > 30, "the left-side orange bloom moved: {warm_left}");
    }

    #[test]
    fn the_mark_fields_are_mirrored_with_the_outline() {
        let (width, height, pixmap) = render_mark(128).unwrap();
        let data = pixmap.data();
        let mut cool_top = 0;
        let mut cool_bottom = 0;
        for y in 0..height {
            for x in 0..width {
                let offset = ((y * width + x) * 4) as usize;
                let pixel = &data[offset..offset + 4];
                if pixel[3] <= 128 || pixel[1] <= 190 || pixel[2] <= 150 || pixel[0] >= 140 {
                    continue;
                }
                if y * 2 < height {
                    cool_top += 1;
                } else {
                    cool_bottom += 1;
                }
            }
        }
        assert!(
            cool_top > cool_bottom * 2,
            "the cool blooms did not follow the mirrored outline: {cool_top} top vs {cool_bottom} bottom"
        );
    }

    #[test]
    fn the_tagline_renders_with_barehand_bloom_colours() {
        let (width, height, pixmap) = render_tagline(563).unwrap();
        assert_eq!(width, 563);
        assert!(
            TAGLINE_ALT.contains("barehand"),
            "the slogan names barehand: {TAGLINE_ALT}"
        );
        assert!((height as i32 - 76).abs() <= 1, "tagline height {height}");
        let data = pixmap.data();
        let colored = data.as_chunks::<4>().0.iter().filter(|p| p[3] > 128).count();
        let warm = data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 128 && p[0] > 200 && p[1] < 200 && p[2] < 160)
            .count();
        let cool = data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 128 && p[1] > 200 && p[2] > 140)
            .count();
        assert!(colored > 1500, "colored tagline pixels: {colored}");
        assert!(warm > 100, "warm tagline pixels: {warm}");
        assert!(cool > 100, "cool tagline pixels: {cool}");
    }

    #[test]
    fn the_icon_has_a_rounded_plate_and_a_white_mark() {
        let (width, height, data) = icon_rgba(96).unwrap();
        assert_eq!((width, height), (96, 96));
        assert_eq!(data.len(), 96 * 96 * 4);
        assert_eq!(data[3], 0, "the plate corners stay transparent");
        let middle = (48 * 96 + 48) * 4;
        assert_eq!(data[middle + 3], 255, "the plate is opaque");
        let white = data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] == 255 && p[0] > 240 && p[1] > 240 && p[2] > 240)
            .count();
        let colored = data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 128 && (p[0] != p[1] || p[1] != p[2]))
            .count();
        assert!(white > 100, "white mark pixels: {white}");
        assert!(colored > 1000, "plate pixels: {colored}");
    }

    #[test]
    fn animated_brand_textures_only_keep_the_last_frames() {
        let mut recent: Recent<u32, u32> = Recent::default();
        for frame in 0..10 {
            recent.insert(frame, frame);
            assert!(recent.entries.len() <= Recent::<u32, u32>::LIMIT);
        }
        assert_eq!(recent.entries.len(), Recent::<u32, u32>::LIMIT);
        assert_eq!(recent.get(&9), Some(9));
        assert_eq!(recent.get(&6), Some(6));
        assert_eq!(recent.get(&0), None);
        // Re-inserting a live key refreshes it instead of growing the cache.
        recent.insert(6, 6);
        assert_eq!(recent.entries.len(), Recent::<u32, u32>::LIMIT);
        recent.insert(10, 10);
        assert_eq!(recent.entries.len(), Recent::<u32, u32>::LIMIT);
        assert_eq!(recent.get(&7), None);
        assert_eq!(recent.get(&6), Some(6));
    }

    #[test]
    fn brand_art_is_released_after_the_retain_window() {
        // Art used this pass or within the replay window stays.
        assert!(!cached_art_is_stale(10, 10));
        assert!(!cached_art_is_stale(10, 10 + RETAIN_PASSES));
        // One pass later it is released.
        assert!(cached_art_is_stale(10, 11 + RETAIN_PASSES));
        // A clock that moved backwards never expires anything.
        assert!(!cached_art_is_stale(100, 1));
    }

    #[test]
    fn mark_wipe_and_flight_reuse_one_lockup_without_texture_updates() {
        let ctx = Context::default();
        let mut cache = BrandCache::new();
        let art = Rect::from_min_size(Pos2::ZERO, vec2(320.0, 320.0 / LOCKUP_ASPECT));
        let mut texture = None;
        for ms in [
            0.0, 300.0, 800.0, 1590.0, 1600.0, 1650.0, 1710.0, 1850.0, 2200.0, 2700.0, 3300.0, 3700.0,
        ] {
            let frame = crate::brand_motion::splash_frame(ms);
            let mut output = ctx.run_ui(Default::default(), |ui| {
                cache.paint_splash(
                    ui.painter(),
                    false,
                    art * (1.0 - 0.6 * frame.flight),
                    art.width(),
                    frame,
                );
            });
            let reuploaded = output
                .textures_delta
                .set
                .iter()
                .any(|(changed, _)| Some(*changed) == texture);
            output.textures_delta.clear();
            assert!(!reuploaded);
            let mesh = output.shapes.iter().find_map(|s| match &s.shape {
                Shape::Mesh(mesh) => Some(mesh),
                _ => None,
            });
            if frame.pen == 0.0 {
                assert!(mesh.is_none());
                continue;
            }
            let mesh = mesh.expect("visible splash");
            if let Some(id) = texture {
                assert_eq!(mesh.texture_id, id);
            }
            texture = Some(mesh.texture_id);
            if frame.pen < 1.0 {
                assert!(mesh.is_valid() && mesh.vertices.len() > 10);
                if ms == 300.0 {
                    assert!(
                        mesh.vertices.iter().all(|v| v.uv.x < 0.05),
                        "only the left tip should be exposed"
                    );
                }
            } else if frame.word_opacity == 0.0 || frame.word_wipe == 1.0 {
                assert_eq!(mesh.vertices.len(), 4);
            } else {
                assert!(mesh.vertices.len() > 4 && mesh.vertices.len() <= 10);
            }
        }
    }

    #[test]
    fn partially_revealed_words_have_no_ink_ahead_of_the_soft_edge() {
        let rect = Rect::from_min_size(pos2(LOCKUP_LEFT, LOCKUP_TOP), vec2(LOCKUP_WIDTH, LOCKUP_HEIGHT));
        for ms in [1700.0, 1705.0, 1750.0, 1850.0, 2100.0, 2400.0, 2700.0, 3000.0] {
            let frame = crate::brand_motion::splash_frame(ms);
            let mut mesh = Mesh::default();
            append_wordmark(&mut mesh, rect, frame);
            if frame.word_opacity == 0.0 {
                assert!(mesh.is_empty());
                continue;
            }
            assert!(mesh.is_valid() && !mesh.is_empty());
            let last = mesh.vertices.last().unwrap();
            assert!((last.pos.x - frame.word_edge.min(rect.right())).abs() < 0.001);
            if frame.word_edge <= rect.right() {
                assert_eq!(last.color, Color32::TRANSPARENT);
            }
            for v in &mesh.vertices {
                let expected = frame.word_opacity * ((frame.word_edge - v.pos.x) / 32.0).clamp(0.0, 1.0);
                assert!((v.color.a() as f32 - expected * 255.0).abs() <= 1.0);
            }
        }
    }
}
