//! The Barehand mark, generated at run time from the upstream outlines and our own bloom table.
//!
//! The upstream still mark's outline and its nine colour fields are mirrored together vertically so
//! the large closed counter sits in the lower right, where a `b` bowl belongs. The fields keep their
//! upstream radii, stop ramps, paint order and inks except for the two widened radii that are
//! Barehand's; the centre `y` values follow the outline's mirror. The film mark is FreeHand's
//! splash outline, used by the opening film. The Barehand wordmark is laid out in the same
//! 904.75 x 259.78 lockup box as the upstream wordmark, so the surrounding page's geometry is
//! unchanged; it is filled and stroked in the upstream logo ink.

use std::collections::HashMap;
use std::sync::OnceLock;

use egui::{
    Color32, ColorImage, Context, ImageData, Mesh, Painter, Pos2, Rect, Shape, TextureHandle, TextureOptions,
    vec2,
};
use solidcraft_icon_svg::{Item, Paint, parse};
use tiny_skia::{
    Color, FillRule, GradientStop, LineJoin, LinearGradient, Paint as SkPaint, PathSegment, Pixmap, Point,
    RadialGradient, Shader, SpreadMode, Stroke, Transform,
};

use crate::brand_anim;
use crate::brand_data::{MARK_PATH, TAGLINE_PATH, WORDMARK_PATH};

/// The upstream logo box. Barehand's wordmark is authored in this space.
const LOCKUP_LEFT: f32 = -3.25;
const LOCKUP_TOP: f32 = -9.11;
pub const LOCKUP_WIDTH: f32 = 904.75;
pub const LOCKUP_HEIGHT: f32 = 259.78;

/// The film mark's reference box in the lockup space (FreeHand's splash film outline).
pub const FILM_CENTER_X: f32 = 89.925;
pub const FILM_CENTER_Y: f32 = 119.6;
pub const FILM_HEIGHT: f32 = 256.42;
const FILM_MIRROR_Y: f32 = 119.6;
/// `splash.js`'s `DY` for the opening mark; `DX` is derived from the lockup centre.
pub const SPLASH_MARK_DY: f32 = 23.8;
/// `splash.js`'s `GROW` for the mark while it stands alone.
pub const SPLASH_MARK_GROW: f32 = 1.34;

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
        pixmap.fill_path(mark, &shader_paint(shader), FillRule::Winding, transform, None);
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

/// Sample the Barehand bloom stack on the film mark, in the 900-unit logo space.
fn film_colour(x: f32, y: f32, alpha: u8) -> Color32 {
    let mut rgb = [f64::from(BASE_INK[0]), f64::from(BASE_INK[1]), f64::from(BASE_INK[2])];
    for bloom in &BLOOMS {
        let t = ((f64::from(x - bloom.cx)).powi(2) + (f64::from(y - (2.0 * FILM_MIRROR_Y - bloom.cy))).powi(2)).sqrt()
            / f64::from(bloom.radius);
        let a = if t <= 0.0 {
            1.0
        } else if t >= 1.0 {
            0.0
        } else if t <= 0.45 {
            1.0 + (0.7 - 1.0) * (t / 0.45)
        } else {
            0.7 + (0.0 - 0.7) * ((t - 0.45) / 0.55)
        };
        for (out, ink) in rgb.iter_mut().zip(bloom.ink) {
            *out = f64::from(ink) * a + *out * (1.0 - a);
        }
    }
    Color32::from_rgba_unmultiplied(
        rgb[0].round().clamp(0.0, 255.0) as u8,
        rgb[1].round().clamp(0.0, 255.0) as u8,
        rgb[2].round().clamp(0.0, 255.0) as u8,
        alpha,
    )
}

/// The 64-grid to points map for the pen film, with the film's colour space.
#[derive(Clone, Copy)]
struct FilmFit {
    centre: Pos2,
    scale: f32,
}

impl FilmFit {
    fn point(self, p: [f32; 2]) -> Pos2 {
        self.centre + vec2((p[0] - 32.0) * self.scale, (p[1] - 32.0) * self.scale)
    }

    fn grid(self, p: Pos2) -> [f32; 2] {
        [
            32.0 + (p.x - self.centre.x) / self.scale,
            32.0 + (p.y - self.centre.y) / self.scale,
        ]
    }

    fn colour(self, p: Pos2, alpha: u8) -> Color32 {
        let g = self.grid(p);
        let x = FILM_CENTER_X + (g[0] - 32.0) * (FILM_HEIGHT / brand_anim::FIT);
        let y = FILM_CENTER_Y + (g[1] - 32.0) * (FILM_HEIGHT / brand_anim::FIT);
        film_colour(x, y, alpha)
    }
}

/// The outline's two edges paired point by point, so the written stroke has the same varying width
/// as the finished mark and grows along itself without a weight change at the hand-off.
struct Ribbon {
    a: Vec<[f32; 2]>,
    b: Vec<[f32; 2]>,
    steps: Vec<(usize, usize)>,
    cum: Vec<f32>,
    total: f32,
}

static FILM_RIBBON: OnceLock<Option<Ribbon>> = OnceLock::new();

/// Paint the film mark's pen stroke at `centre` and `height`, with the completed seam closed at
/// `pen >= 1`. The colour fields stay anchored to the film mark's reference box, so the pen's
/// growth never drags the gradient with it.
pub fn paint_film_mark(painter: &Painter, centre: Pos2, height: f32, pen: f32) {
    let fit = FilmFit {
        centre,
        scale: height / brand_anim::FIT,
    };
    let Some(ribbon) = FILM_RIBBON.get_or_init(build_ribbon).as_ref() else {
        return;
    };
    paint_ribbon(painter, fit, ribbon, pen);
}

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

fn build_ribbon() -> Option<Ribbon> {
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
    let mut a = Vec::new();
    let mut index = left;
    loop {
        a.push(points[index]);
        if index == right {
            break;
        }
        index = (index + 1) % n;
    }
    let mut b = Vec::new();
    let mut index = left;
    loop {
        b.push(points[index]);
        if index == right {
            break;
        }
        index = (index + n - 1) % n;
    }
    let (a_len, b_len) = (a.len(), b.len());
    let mut distance = vec![f32::INFINITY; a_len * b_len];
    for i in 0..a_len {
        for j in 0..b_len {
            let rung = (a[i][0] - b[j][0]).hypot(a[i][1] - b[j][1]);
            let best = if i == 0 && j == 0 {
                0.0
            } else {
                let up = if i > 0 {
                    distance[(i - 1) * b_len + j]
                } else {
                    f32::INFINITY
                };
                let left = if j > 0 {
                    distance[i * b_len + j - 1]
                } else {
                    f32::INFINITY
                };
                let diagonal = if i > 0 && j > 0 {
                    distance[(i - 1) * b_len + j - 1]
                } else {
                    f32::INFINITY
                };
                up.min(left).min(diagonal)
            };
            distance[i * b_len + j] = rung + best;
        }
    }
    let mut steps = Vec::new();
    let (mut i, mut j) = (a_len - 1, b_len - 1);
    loop {
        steps.push((i, j));
        if i == 0 && j == 0 {
            break;
        }
        let up = if i > 0 {
            distance[(i - 1) * b_len + j]
        } else {
            f32::INFINITY
        };
        let left = if j > 0 {
            distance[i * b_len + j - 1]
        } else {
            f32::INFINITY
        };
        let diagonal = if i > 0 && j > 0 {
            distance[(i - 1) * b_len + j - 1]
        } else {
            f32::INFINITY
        };
        if diagonal <= up && diagonal <= left {
            i -= 1;
            j -= 1;
        } else if up <= left {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    steps.reverse();
    let mut cum = vec![0.0f32];
    for s in 1..steps.len() {
        let (i0, j0) = steps[s - 1];
        let (i1, j1) = steps[s];
        let dx = (a[i1][0] + b[j1][0] - a[i0][0] - b[j0][0]) * 0.5;
        let dy = (a[i1][1] + b[j1][1] - a[i0][1] - b[j0][1]) * 0.5;
        cum.push(cum.last().copied().unwrap_or(0.0) + dx.hypot(dy));
    }
    let total = *cum.last().unwrap_or(&0.0);
    Some(Ribbon {
        a,
        b,
        steps,
        cum,
        total,
    })
}

fn add_fringe_quad(mesh: &mut Mesh, fit: FilmFit, points: [Pos2; 4]) {
    let base = mesh.vertices.len() as u32;
    for (index, point) in points.into_iter().enumerate() {
        let alpha = if index < 2 { 255 } else { 0 };
        mesh.colored_vertex(point, fit.colour(point, alpha));
    }
    mesh.add_triangle(base, base + 1, base + 2);
    mesh.add_triangle(base, base + 2, base + 3);
}

fn paint_ribbon(painter: &Painter, fit: FilmFit, ribbon: &Ribbon, pen: f32) {
    if pen <= 0.0 {
        return;
    }
    let target = pen * ribbon.total;
    let mut head = 0;
    while head + 1 < ribbon.steps.len() && ribbon.cum[head + 1] <= target {
        head += 1;
    }
    let mut mesh = Mesh::default();
    for s in 1..=head {
        let (i0, j0) = ribbon.steps[s - 1];
        let (i1, j1) = ribbon.steps[s];
        let quad = [
            fit.point(ribbon.a[i0]),
            fit.point(ribbon.a[i1]),
            fit.point(ribbon.b[j1]),
            fit.point(ribbon.b[j0]),
        ];
        let base = mesh.vertices.len() as u32;
        for point in quad {
            mesh.colored_vertex(point, fit.colour(point, 255));
        }
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
    }
    // A one-pixel feathered fringe along the outer edges softens the triangle seams into an
    // anti-aliased edge; epaint's mesh fill has no feathering of its own.
    let fringe = 1.5;
    for s in 1..=head {
        let (i0, j0) = ribbon.steps[s - 1];
        let (i1, j1) = ribbon.steps[s];
        let (a0, a1) = (fit.point(ribbon.a[i0]), fit.point(ribbon.a[i1]));
        let (b0, b1) = (fit.point(ribbon.b[j0]), fit.point(ribbon.b[j1]));
        let a_dir0 = vec2(a0.x - b0.x, a0.y - b0.y);
        let a_dir1 = vec2(a1.x - b1.x, a1.y - b1.y);
        let b_dir0 = vec2(b0.x - a0.x, b0.y - a0.y);
        let b_dir1 = vec2(b1.x - a1.x, b1.y - a1.y);
        if a_dir0.length() > 0.5 && a_dir1.length() > 0.5 {
            add_fringe_quad(
                &mut mesh,
                fit,
                [
                    a0,
                    a1,
                    a1 + a_dir1.normalized() * fringe,
                    a0 + a_dir0.normalized() * fringe,
                ],
            );
        }
        if b_dir0.length() > 0.5 && b_dir1.length() > 0.5 {
            add_fringe_quad(
                &mut mesh,
                fit,
                [
                    b0,
                    b1,
                    b1 + b_dir1.normalized() * fringe,
                    b0 + b_dir0.normalized() * fringe,
                ],
            );
        }
    }
    if pen < 1.0 && head > 0 {
        let (i, j) = ribbon.steps[head];
        let a = fit.point(ribbon.a[i]);
        let b = fit.point(ribbon.b[j]);
        let centre = Pos2::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
        let radius = ((a.x - b.x).hypot(a.y - b.y)) * 0.5;
        if radius > 0.1 {
            let (i0, j0) = ribbon.steps[head - 1];
            let previous = Pos2::new(
                (fit.point(ribbon.a[i0]).x + fit.point(ribbon.b[j0]).x) * 0.5,
                (fit.point(ribbon.a[i0]).y + fit.point(ribbon.b[j0]).y) * 0.5,
            );
            let forward = vec2(centre.x - previous.x, centre.y - previous.y).normalized();
            let angle = (a.y - centre.y).atan2(a.x - centre.x);
            let sign = if (angle + std::f32::consts::FRAC_PI_2).sin() * forward.y
                + (angle + std::f32::consts::FRAC_PI_2).cos() * forward.x
                > 0.0
            {
                1.0
            } else {
                -1.0
            };
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(centre, fit.colour(centre, 255));
            let segments = 10;
            let mut arc = Vec::with_capacity(segments + 1);
            for step in 0..=segments {
                let t = step as f32 / segments as f32;
                let theta = angle + sign * std::f32::consts::PI * t;
                let point = centre + vec2(theta.cos() * radius, theta.sin() * radius);
                mesh.colored_vertex(point, fit.colour(point, 255));
                arc.push(point);
            }
            for step in 0..segments {
                mesh.add_triangle(base, base + 1 + step as u32, base + 2 + step as u32);
            }
            for step in 0..segments {
                let inner0 = arc[step];
                let inner1 = arc[step + 1];
                let outer0 = centre + vec2(inner0.x - centre.x, inner0.y - centre.y).normalized() * (radius + fringe);
                let outer1 = centre + vec2(inner1.x - centre.x, inner1.y - centre.y).normalized() * (radius + fringe);
                add_fringe_quad(&mut mesh, fit, [inner0, inner1, outer1, outer0]);
            }
        }
    }
    if !mesh.is_empty() {
        painter.add(Shape::mesh(mesh));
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

/// Rasterise the completed film mark (the splash's one-contour outline) at a pixel height.
fn render_film_mark(height_px: u32) -> Option<(u32, u32, Pixmap)> {
    let source = parse_path(brand_anim::OUTLINE)?;
    // The generated OUTLINE is the mirrored film mark fitted to the 64 grid. Map it back to the
    // lockup's logo space so the same BLOOMS table and mirror line can colour it.
    let to_logo = Transform::from_row(
        1.0 / 0.2184,
        0.0,
        0.0,
        1.0 / 0.2184,
        -12.3611 / 0.2184,
        -5.8804 / 0.2184,
    );
    let film = source.transform(to_logo)?;
    let bounds = film.compute_tight_bounds()?;
    let height_px = height_px.max(1);
    let scale = height_px as f32 / bounds.height();
    let width_px = (bounds.width() * scale).round().max(1.0) as u32;
    let mut pixmap = Pixmap::new(width_px, height_px)?;
    let transform = Transform::from_row(scale, 0.0, 0.0, scale, -bounds.left() * scale, -bounds.top() * scale);
    paint_mark(&mut pixmap, &film, transform, FILM_MIRROR_Y);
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

/// The Barehand wordmark alone, with the splash's soft left-to-right wipe and slide.
///
/// `edge` is in the logo space (the reference runs it from 205 to 935); `slide` is the reference's
/// 23-unit entry. The mask is applied in the lockup's own coordinates, so the wipe sweeps the
/// wordmark while the whole group slides in.
fn render_splash_wordmark(
    width_px: u32,
    ink: Color32,
    edge: f32,
    slide: f32,
    opacity: f32,
) -> Option<(u32, u32, Pixmap)> {
    let shapes = shapes()?;
    let width_px = width_px.max(1);
    let scale = width_px as f32 / LOCKUP_WIDTH;
    let height_px = (LOCKUP_HEIGHT * scale).round().max(1.0) as u32;
    let mut pixmap = Pixmap::new(width_px, height_px)?;
    let transform = Transform::from_row(
        scale,
        0.0,
        0.0,
        scale,
        (slide - LOCKUP_LEFT) * scale,
        -LOCKUP_TOP * scale,
    );
    paint_wordmark(&mut pixmap, &shapes.wordmark, transform, ink);
    let opacity = opacity.clamp(0.0, 1.0);
    for y in 0..height_px {
        for x in 0..width_px {
            let logo_x = x as f32 / scale + LOCKUP_LEFT;
            let reveal = ((edge - logo_x) / 32.0).clamp(0.0, 1.0);
            let factor = reveal * opacity;
            let offset = ((y * width_px + x) * 4) as usize;
            for channel in &mut pixmap.data_mut()[offset..offset + 4] {
                *channel = (*channel as f32 * factor).round() as u8;
            }
        }
    }
    Some((width_px, height_px, pixmap))
}

/// A small most-recent cache. The splash animates the film mark's height and the wordmark's wipe
/// edge and opacity every frame, so caching those textures without a bound would keep one
/// full-size image per animation frame alive for the rest of the session (tens of MB on a
/// high-DPI display). Keeping only the last few frames still avoids re-rasterising whenever a
/// value repeats, while the oldest textures are released as the animation advances.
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

/// One reusable texture for art that changes every animation frame.
///
/// Allocating a new texture for each frame's wordmark/film image would keep several full-size
/// images alive and churn GPU texture objects. The splash animation is monotonic (its wipe edge,
/// slide, opacity and mark height only advance), so the current texture is updated in place
/// whenever the value changes. A repeated value still hits the texture without rasterizing.
struct Animated<K> {
    key: Option<K>,
    texture: Option<TextureHandle>,
    last_used_pass: u64,
}

impl<K> Default for Animated<K> {
    fn default() -> Self {
        Self {
            key: None,
            texture: None,
            last_used_pass: 0,
        }
    }
}

impl<K: PartialEq> Animated<K> {
    fn has_texture(&self) -> bool {
        self.texture.is_some()
    }

    fn touch(&mut self, key: &K, pass: u64) -> Option<TextureHandle> {
        if self.key.as_ref() == Some(key) {
            self.last_used_pass = pass;
            self.texture.clone()
        } else {
            None
        }
    }

    /// If a texture already exists, upload `image` into it and remember `key`.
    fn reuse(&mut self, key: K, pass: u64, image: ImageData) -> Option<TextureHandle> {
        let texture = self.texture.as_mut()?;
        texture.set(image, TextureOptions::LINEAR);
        self.key = Some(key);
        self.last_used_pass = pass;
        Some(texture.clone())
    }

    /// Store a freshly loaded texture, dropping any previous one.
    fn adopt(&mut self, key: K, texture: TextureHandle, pass: u64) -> TextureHandle {
        self.key = Some(key);
        self.last_used_pass = pass;
        self.texture = Some(texture.clone());
        texture
    }

    fn is_stale(&self, pass: u64) -> bool {
        self.texture.is_some() && cached_art_is_stale(self.last_used_pass, pass)
    }

    fn clear(&mut self) {
        self.key = None;
        self.texture = None;
        self.last_used_pass = 0;
    }
}

/// Rasterised brand images, cached for the current DPI and theme.
#[derive(Default)]
pub struct BrandCache {
    marks: HashMap<u32, Cached>,
    films: Animated<u32>,
    icons: HashMap<u32, Cached>,
    taglines: Recent<u32, Cached>,
    lockups: Recent<(bool, u32), Cached>,
    wordmarks: Animated<(bool, u32, u16, u8)>,
}

impl BrandCache {
    /// A new cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Release brand textures that have not been requested for [`RETAIN_PASSES`] passes.
    ///
    /// The welcome lockup/tagline and the splash film/wordmark are large; a session that stays in
    /// the conversation does not need them. Call once per UI pass after the page has been drawn.
    pub fn maintain(&mut self, ctx: &Context) {
        let pass = ctx.cumulative_pass_nr();
        self.marks.retain(|_, slot| !slot.is_stale(pass));
        self.icons.retain(|_, slot| !slot.is_stale(pass));
        self.taglines.retain(|slot| !slot.is_stale(pass));
        self.lockups.retain(|slot| !slot.is_stale(pass));
        if self.films.is_stale(pass) {
            self.films.clear();
        }
        if self.wordmarks.is_stale(pass) {
            self.wordmarks.clear();
        }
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
        self.marks
            .insert(height_px, Cached::new(texture.clone(), pass));
        Some(texture)
    }

    /// The completed film mark at a logical height, for the splash's post-pen phase.
    pub fn film_mark(&mut self, ctx: &Context, height_points: f32) -> Option<TextureHandle> {
        self.prune(ctx);
        let pass = ctx.cumulative_pass_nr();
        let height_px = (height_points * ctx.pixels_per_point()).round().max(1.0) as u32;
        if let Some(texture) = self.films.touch(&height_px, pass) {
            return Some(texture);
        }
        let (width, height, pixmap) = render_film_mark(height_px)?;
        let image = ColorImage::from_rgba_premultiplied([width as usize, height as usize], pixmap.data());
        if self.films.has_texture() {
            return self.films.reuse(height_px, pass, image.into());
        }
        let texture = ctx.load_texture(format!("brand:film:{width}x{height}"), image, TextureOptions::LINEAR);
        Some(self.films.adopt(height_px, texture, pass))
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
        self.icons
            .insert(size_px, Cached::new(texture.clone(), pass));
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
        self.taglines
            .insert(width_px, Cached::new(texture.clone(), pass));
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

    /// The splash wordmark at a logical width, masked to the wipe edge and opacity.
    pub fn splash_wordmark(
        &mut self,
        ctx: &Context,
        dark: bool,
        width_points: f32,
        edge: f32,
        opacity: f32,
    ) -> Option<TextureHandle> {
        self.prune(ctx);
        let pass = ctx.cumulative_pass_nr();
        let width_px = (width_points * ctx.pixels_per_point()).round().max(1.0) as u32;
        let edge = edge.clamp(205.0, 935.0);
        let opacity = opacity.clamp(0.0, 1.0);
        let edge_q = (edge * 4.0).round() as u16;
        let opacity_q = (opacity * 255.0).round() as u8;
        let key = (dark, width_px, edge_q, opacity_q);
        if let Some(texture) = self.wordmarks.touch(&key, pass) {
            return Some(texture);
        }
        let ink = if dark {
            Color32::from_rgb(0xF5, 0xF5, 0xF2)
        } else {
            Color32::from_rgb(0x0B, 0x0B, 0x0C)
        };
        let word_wipe = ((edge - 205.0) / 730.0).clamp(0.0, 1.0);
        let slide = -23.0 * (1.0 - word_wipe);
        let (width, height, pixmap) = render_splash_wordmark(width_px, ink, edge, slide, opacity)?;
        let image = ColorImage::from_rgba_premultiplied([width as usize, height as usize], pixmap.data());
        if self.wordmarks.has_texture() {
            return self.wordmarks.reuse(key, pass, image.into());
        }
        let texture = ctx.load_texture(
            format!("brand:splash-wordmark:{width}x{height}:{dark}:{edge_q}:{opacity_q}"),
            image,
            TextureOptions::LINEAR,
        );
        Some(self.wordmarks.adopt(key, texture, pass))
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
    fn the_film_pen_ribbon_keeps_the_outline_weight() {
        let ribbon = build_ribbon().expect("the film outline");
        assert!(ribbon.a.len() > 80 && ribbon.b.len() > 80);
        assert!(ribbon.total > 50.0);
        let mut narrowest = f32::MAX;
        let mut widest = 0.0f32;
        for (i, j) in ribbon.steps.iter().copied() {
            let width = (ribbon.a[i][0] - ribbon.b[j][0]).hypot(ribbon.a[i][1] - ribbon.b[j][1]);
            narrowest = narrowest.min(width);
            widest = widest.max(width);
        }
        assert!(narrowest < 0.2, "narrowest {narrowest}");
        assert!(widest > 2.0, "widest {widest}");
    }

    #[test]
    fn the_film_mark_rasterises_from_the_splash_outline() {
        let (width, height, pixmap) = render_film_mark(128).unwrap();
        assert_eq!(height, 128);
        assert!(width > 50 && width < 128, "film mark width {width}");
        let colored = pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] > 128)
            .count();
        assert!(colored > 2_000, "film mark colored pixels: {colored}");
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
        assert!(TAGLINE_ALT.contains("barehand"), "the slogan names barehand: {TAGLINE_ALT}");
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
}
