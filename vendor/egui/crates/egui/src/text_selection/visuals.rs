use alloc::sync::Arc;

use emath::{Pos2, Vec2};
use epaint::{
    Mesh, Stroke, Vertex,
    text::{
        CharIndex,
        cursor::{CCursor, LayoutCursor},
    },
};

use crate::{
    Color32, Galley, Painter, Rect, Rgba, Ui, Visuals, ecolor::Hsva, pos2,
    text_selection::text_cursor_state::cursor_rect, vec2,
};

use super::CCursorRange;

/// Horizontal breathing room on each selection band. Both the settled target and the
/// per-character stepping use the same padding so a stepped edge lands exactly on a settled one.
pub(crate) const SELECTION_PAD_X: f32 = 2.0;

#[derive(Clone, Debug)]
pub struct RowVertexIndices {
    pub row: usize,
    pub vertex_indices: Vec<u32>,
}

/// Adds text selection rectangles to the galley.
pub fn paint_text_selection(
    galley: &mut Arc<Galley>,
    visuals: &Visuals,
    cursor_range: &CCursorRange,
    new_vertex_indices: Option<&mut Vec<RowVertexIndices>>,
) -> Vec<Rect> {
    let bands = selection_bands(galley, cursor_range);
    paint_selection_bands(galley, visuals, &bands, None, new_vertex_indices)
}

/// The selected horizontal bands, one per visual row, in galley coordinates.
pub(crate) fn selection_bands(galley: &Galley, cursor_range: &CCursorRange) -> Vec<SelectionBand> {
    row_bands(galley, cursor_range, true)
}

/// Labels copy paragraph breaks but do not draw editable newline cells in the gaps.
pub(crate) fn label_selection_bands(galley: &Galley, cursor_range: &CCursorRange) -> Vec<SelectionBand> {
    row_bands(galley, cursor_range, false)
}

fn row_bands(galley: &Galley, cursor_range: &CCursorRange, include_newlines: bool) -> Vec<SelectionBand> {
    if cursor_range.is_empty() {
        return Vec::new();
    }
    let [min, max] = cursor_range.sorted_cursors();
    let min = galley.layout_from_cursor(min);
    let max = galley.layout_from_cursor(max);

    let mut bands = Vec::new();
    for ri in min.row..=max.row {
        let placed_row = &galley.rows[ri];
        let row = &placed_row.row;
        let left = if ri == min.row {
            row.x_offset(min.column)
        } else {
            row.x_offset(CharIndex(0))
        };
        let right = if ri == max.row {
            row.x_offset(max.column)
        } else if include_newlines && placed_row.ends_with_newline {
            row.size.x + row.height() * 0.5
        } else {
            row.size.x
        };
        let origin_x = placed_row.pos.x;
        let top = placed_row.pos.y;
        if row.size.y <= 0.5 || (!include_newlines && right <= left) {
            continue;
        }
        bands.push(SelectionBand {
            row: ri,
            left: origin_x + left - SELECTION_PAD_X,
            right: origin_x + right + SELECTION_PAD_X,
            top,
            bottom: top + row.size.y,
        });
    }
    bands
}

/// The zero-width band a selection grows from when it starts at a caret.
pub(crate) fn collapsed_band(galley: &Galley, cursor: CCursor) -> Option<SelectionBand> {
    let cursor = galley.layout_from_cursor(cursor);
    let placed_row = galley.rows.get(cursor.row)?;
    let row = &placed_row.row;
    if row.size.y <= 0.5 {
        return None;
    }
    let x = placed_row.pos.x + row.x_offset(cursor.column);
    Some(SelectionBand {
        row: cursor.row,
        left: x,
        right: x,
        top: placed_row.pos.y,
        bottom: placed_row.pos.y + row.size.y,
    })
}

pub(crate) fn selection_clips(bands: &[SelectionBand]) -> Vec<Rect> {
    bands
        .iter()
        .map(|band| Rect::from_min_max(pos2(band.left, band.top), pos2(band.right, band.bottom)))
        .collect()
}

/// The x positions, in galley coordinates, where a band's left or right edge rests for each
/// character column of a visual row. `left_edge` applies the same padding as [`selection_bands`].
pub(crate) fn row_edge_positions(galley: &Galley, row: usize, left_edge: bool) -> Vec<f32> {
    let Some(placed_row) = galley.rows.get(row) else {
        return Vec::new();
    };
    let padding = if left_edge {
        -SELECTION_PAD_X
    } else {
        SELECTION_PAD_X
    };
    let mut positions: Vec<f32> = placed_row
        .row
        .glyphs
        .iter()
        .map(|glyph| placed_row.pos.x + glyph.pos.x + padding)
        .collect();
    positions.push(placed_row.pos.x + placed_row.row.size.x + padding);
    positions.sort_by(f32::total_cmp);
    positions.dedup_by(|a, b| (*a - *b).abs() < 0.01);
    positions
}

/// The visual row whose line box contains `y` (in galley coordinates), if any.
pub(crate) fn row_at_y(galley: &Galley, y: f32) -> Option<usize> {
    galley.rows.iter().enumerate().find_map(|(index, placed_row)| {
        let top = placed_row.pos.y;
        let bottom = top + placed_row.row.size.y;
        (placed_row.row.size.y > 0.5 && y >= top - 0.01 && y < bottom - 0.01).then_some(index)
    })
}

/// How far the pointer row's hue turns away from the normal wash (in turns; about 40 degrees
/// toward magenta). The hue and chroma change, but never the alpha or the relative luminance.
const POINTER_ROW_HUE_SHIFT: f32 = 0.11;
/// Extra HSV saturation for the pointer row, so the hue change stays visible in both themes.
const POINTER_ROW_SATURATION_BOOST: f32 = 0.18;

fn linear_rgb(color: Color32) -> [f32; 3] {
    let [r, g, b, _] = Hsva::from(color).to_rgba_unmultiplied();
    [r, g, b]
}

fn relative_luminance([r, g, b]: [f32; 3]) -> f32 {
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// The single fill for the visual row under the pointer during a primary-button drag.
///
/// The row is painted with this colour *instead of* the normal wash, never on top of it, so
/// selected glyphs never sit under two stacked washes. Its alpha and relative luminance are
/// held equal to `visuals.selection.bg_fill`: only the hue and chroma move, which keeps the
/// selected text exactly as legible as in the rest of the selection in either theme while the
/// row still reads as the active one.
pub(crate) fn pointer_row_fill(visuals: &Visuals) -> Color32 {
    let base = visuals.selection.bg_fill;
    let [_, _, _, alpha] = base.to_srgba_unmultiplied();
    if alpha == 0 {
        return base;
    }
    let hsva = Hsva::from(base);
    let target_luminance = relative_luminance(linear_rgb(base));
    let candidate = Hsva::new(
        (hsva.h + POINTER_ROW_HUE_SHIFT).fract(),
        (hsva.s + POINTER_ROW_SATURATION_BOOST).min(0.98),
        hsva.v,
        hsva.a,
    );
    let [r, g, b, _] = candidate.to_rgba_unmultiplied();
    let candidate_luminance = relative_luminance([r, g, b]);
    // Hue rotation and the chroma boost can change luminance; move the result back onto the
    // wash's luminance so glyph contrast is untouched.
    let rgb = if candidate_luminance > target_luminance && candidate_luminance > f32::EPSILON {
        let scale = target_luminance / candidate_luminance;
        [r * scale, g * scale, b * scale]
    } else if candidate_luminance < target_luminance {
        let mix = (target_luminance - candidate_luminance) / (1.0 - candidate_luminance);
        [
            r + (1.0 - r) * mix,
            g + (1.0 - g) * mix,
            b + (1.0 - b) * mix,
        ]
    } else {
        [r, g, b]
    };
    let [r, g, b, _] = Rgba::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], hsva.a)
        .to_srgba_unmultiplied();
    Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

/// Paint selection bands into the galley's last row mesh. Returns the painted row clips.
pub(crate) fn paint_selection_bands(
    galley: &mut Arc<Galley>,
    visuals: &Visuals,
    bands: &[SelectionBand],
    pointer_row: Option<usize>,
    new_vertex_indices: Option<&mut Vec<RowVertexIndices>>,
) -> Vec<Rect> {
    if bands.is_empty() || galley.rows.is_empty() {
        return Vec::new();
    }
    // The last row draws above all glyphs. The caller then repaints selected glyphs on top.
    let galley = Arc::make_mut(galley);
    let last = galley.rows.len() - 1;
    let placed = &mut galley.rows[last];
    let offset = -placed.pos.to_vec2();
    let row = Arc::make_mut(&mut placed.row);
    let mesh = &mut row.visuals.mesh;
    let before = mesh.indices.len();
    let clips = append_selection_mesh(mesh, offset, visuals, bands, pointer_row);
    for clip in &clips {
        row.visuals.mesh_bounds |= clip.translate(offset);
    }
    if before < mesh.indices.len() && let Some(indices) = new_vertex_indices {
        indices.push(RowVertexIndices {
            row: last,
            vertex_indices: mesh.indices[before..].to_vec(),
        });
    }
    clips
}

/// A clipped editor needs the same wash as a label, but in a separate mesh so the
/// scissor for horizontally scrolling glyphs cannot slice through the end caps.
pub(crate) fn append_selection_mesh(
    mesh: &mut Mesh,
    offset: Vec2,
    visuals: &Visuals,
    bands: &[SelectionBand],
    pointer_row: Option<usize>,
) -> Vec<Rect> {
    let is_visible =
        |band: &SelectionBand| band.right - band.left > 0.01 && band.bottom - band.top > 0.5;
    let filtered: Vec<SelectionBand>;
    let bands: &[SelectionBand] = if bands.iter().all(is_visible) {
        bands
    } else {
        filtered = bands.iter().copied().filter(is_visible).collect();
        &filtered
    };
    let row_clips = selection_clips(bands);
    if bands.is_empty() {
        return row_clips;
    }

    let highlight = pointer_row.and_then(|row| {
        let band = bands.iter().find(|band| band.row == row)?;
        Some((band, pointer_row_fill(visuals)))
    });
    for group in selection_band_groups(bands) {
        fill_outline(
            mesh,
            offset,
            selection_outline(group, 6.0),
            visuals.selection.bg_fill,
            highlight,
        );
    }
    row_clips
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SelectionBand {
    pub(crate) row: usize,
    pub(crate) left: f32,
    pub(crate) right: f32,
    pub(crate) top: f32,
    pub(crate) bottom: f32,
}

/// Adjacent selected line boxes form one outline; a missing line or a real vertical gap
/// starts a second, independently rounded outline.
fn selection_band_groups(bands: &[SelectionBand]) -> impl Iterator<Item = &[SelectionBand]> {
    bands.chunk_by(|a, b| b.row == a.row + 1 && b.top <= a.bottom + 0.01 && a.right.min(b.right) > a.left.max(b.left))
}

/// The outer boundary of the union of a group of adjacent line boxes.
fn selection_outline(bands: &[SelectionBand], radius: f32) -> Vec<Pos2> {
    let mut points = Vec::with_capacity(4);
    points.push(pos2(bands[0].left, bands[0].top));
    points.push(pos2(bands[0].right, bands[0].top));
    for pair in bands.windows(2) {
        if pair[0].right != pair[1].right {
            points.push(pos2(pair[0].right, pair[1].top));
            points.push(pos2(pair[1].right, pair[1].top));
        }
    }
    let last = bands.last().unwrap();
    points.push(pos2(last.right, last.bottom));
    points.push(pos2(last.left, last.bottom));
    for pair in bands.windows(2).rev() {
        if pair[1].left != pair[0].left {
            points.push(pos2(pair[1].left, pair[1].top));
            points.push(pos2(pair[0].left, pair[1].top));
        }
    }
    round_outline(&points, radius)
}

fn round_outline(points: &[Pos2], radius: f32) -> Vec<Pos2> {
    const STEPS: usize = 5;
    let mut out = Vec::with_capacity(points.len() * (STEPS + 1) + 1);
    for index in 0..points.len() {
        let previous = points[(index + points.len() - 1) % points.len()];
        let point = points[index];
        let next = points[(index + 1) % points.len()];
        let incoming = point - previous;
        let outgoing = next - point;
        let incoming_len = incoming.length();
        let outgoing_len = outgoing.length();
        let corner_radius = radius.min(incoming_len * 0.5).min(outgoing_len * 0.5).max(0.0);
        if corner_radius < 0.5 {
            out.push(point);
            continue;
        }
        let start = point - incoming / incoming_len * corner_radius;
        let end = point + outgoing / outgoing_len * corner_radius;
        // The quadratic control stays at the corner for both convex and concave turns: walking
        // the outline in order cuts a convex corner and fillets a concave one. Moving the
        // control to the opposite quadrant turns a concave step into a visible convex bump.
        for step in 0..=STEPS {
            let t = step as f32 / STEPS as f32;
            let inv = 1.0 - t;
            // Local coordinates keep horizontal seams exact even far down a long galley.
            out.push(point + (start - point) * (inv * inv) + (end - point) * (t * t));
        }
    }
    out.dedup_by(|a, b| a.distance(*b) < 0.01);
    if out.len() > 1 && out.first().unwrap().distance(*out.last().unwrap()) < 0.01 {
        out.pop();
    }
    out
}

/// A connected selection has two monotone sides. Walk them once, splitting only at
/// corners and colour boundaries. A horizontal ledge has no area; including it in
/// the neighbouring row's polygon can bridge the blank part of a short line.
fn fill_outline(
    mesh: &mut Mesh,
    offset: Vec2,
    mut points: Vec<Pos2>,
    base: Color32,
    highlight: Option<(&SelectionBand, Color32)>,
) {
    if points.len() < 3 {
        return;
    }
    let top = (0..points.len())
        .min_by(|&a, &b| points[a].y.total_cmp(&points[b].y))
        .expect("non-empty outline");
    points.rotate_left(top);
    points.push(points[0]);
    let (mut left, mut right) = (points.len() - 1, 0);
    let mut y = points[0].y;
    let mut previous = None;
    while right < left {
        let (l, r) = (points[left - 1], points[right + 1]);
        if l.y <= y {
            left -= 1;
            continue;
        }
        if r.y <= y {
            right += 1;
            continue;
        }
        let mut end = l.y.min(r.y);
        let mut color = base;
        if let Some((band, emphasis)) = highlight {
            if y < band.top {
                end = end.min(band.top);
            } else if y < band.bottom {
                end = end.min(band.bottom);
                color = emphasis;
            }
        }
        let span = |at: f32| {
            let edge = |a: Pos2, b: Pos2| {
                let x = if at == b.y {
                    b.x
                } else {
                    a.x + (b.x - a.x) * ((at - a.y) / (b.y - a.y))
                };
                pos2(x, at) + offset
            };
            [edge(points[left], l), edge(points[right], r)]
        };
        let start = span(y);
        let finish = span(end);
        if previous != Some((start, color)) {
            mesh.vertices.extend(start.map(|p| Vertex::untextured(p, color)));
        }
        let i = mesh.vertices.len() as u32;
        mesh.vertices.extend(finish.map(|p| Vertex::untextured(p, color)));
        if start[0].x < start[1].x {
            mesh.add_triangle(i - 2, i - 1, i);
        }
        if finish[0].x < finish[1].x {
            mesh.add_triangle(i, i - 1, i + 1);
        }
        previous = Some((finish, color));
        y = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singleline_end_caps_use_field_padding_without_expanding_the_glyph_clip() {
        use crate::{Context, Event, Frame, Id, Key, Modifiers, RawInput, Shape, TextEdit};

        let ctx = Context::default();
        let id = Id::unique("selected-end-cap");
        let wash = Color32::from_rgb(17, 81, 199);
        ctx.all_styles_mut(|style| style.visuals.selection.bg_fill = wash);
        for (value, width, margin) in [
            ("第七次尝试", 240.0, 8),
            ("last character", 240.0, 8),
            ("a long line, scrolled to its last two characters", 96.0, 8),
            ("a long line with no padding", 96.0, 0),
        ] {
            let end = value.chars().count();
            let mut text = value.to_owned();
            let mut frame = |events| {
                let mut field = Rect::NOTHING;
                let mut slot = Rect::NOTHING;
                let mut output = ctx.run_ui(RawInput { events, ..Default::default() }, |ui| {
                    let viewport = ui.clip_rect();
                    let edit = TextEdit::singleline(&mut text)
                        .id(id)
                        .desired_width(width)
                        .frame(Frame::NONE.inner_margin(margin))
                        .show(ui);
                    field = edit.response.rect.intersect(viewport);
                    slot = edit.text_clip_rect.intersect(viewport);
                    assert_eq!(ui.clip_rect(), viewport);
                });
                output.textures_delta.clear();
                (output, field, slot)
            };
            frame(Vec::new());
            for start in [end - 1, end - 2, 0] {
                ctx.memory_mut(|memory| memory.request_focus(id));
                let mut state = TextEdit::load_state(&ctx, id).unwrap();
                state.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(start))));
                state.store(&ctx, id);
                let (output, field, slot) = frame(vec![Event::Key {
                    key: Key::End,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::SHIFT,
                }]);
                let mut washes = 0;
                let mut glyphs = 0;
                for clipped in output.shapes {
                    match clipped.shape {
                        Shape::Text(t) if t.galley.text() == value => {
                            assert!(slot.contains_rect(clipped.clip_rect));
                            glyphs += 1;
                        }
                        Shape::Mesh(mesh) if mesh.vertices.iter().any(|v| v.color == wash) => {
                            washes += 1;
                            let bounds = mesh.calc_bounds();
                            assert!(field.contains_rect(clipped.clip_rect));
                            assert!(bounds.right() <= clipped.clip_rect.right() + 0.01);
                            if margin > 0 {
                                assert!(bounds.right() > slot.right() + 1.0);
                                assert!(bounds.top() >= clipped.clip_rect.top());
                            }
                            assert!(mesh.vertices.iter().all(|v| {
                                v.pos.x < bounds.right() - 0.01
                                    || (v.pos.y > bounds.top() && v.pos.y < bounds.bottom())
                            }));
                        }
                        _ => {}
                    }
                }
                assert_eq!((washes, glyphs), (1, 2), "{value} at {start}");
            }
        }
    }

    // Check the area actually drawn, not a triangle count. Overlapping triangles
    // contribute twice, even if they have opposite winding.
    fn check_outline_fill(outline: Vec<Pos2>) -> f64 {
        let expected = outline
            .iter()
            .zip(outline.iter().cycle().skip(1))
            .map(|(p, q)| f64::from(p.x) * f64::from(q.y) - f64::from(p.y) * f64::from(q.x))
            .sum::<f64>()
            .abs()
            * 0.5;
        let mut mesh = Mesh::default();
        fill_outline(&mut mesh, Vec2::ZERO, outline, Color32::WHITE, None);
        assert!(mesh.is_valid());
        let actual = mesh
            .triangles()
            .map(|tri| {
                let [a, b, c] = tri.map(|i| mesh.vertices[i as usize].pos);
                f64::from((b - a).rot90().dot(c - a).abs()) * 0.5
            })
            .sum::<f64>();
        assert!((actual - expected).abs() < 0.05, "{actual} versus {expected}");
        actual
    }

    #[test]
    fn a_wrapped_selection_is_one_rounded_closed_outline() {
        let bands = [
            SelectionBand {
                row: 0,
                left: 100.0,
                right: 700.0,
                top: 0.0,
                bottom: 20.0,
            },
            SelectionBand {
                row: 1,
                left: 10.0,
                right: 700.0,
                top: 20.0,
                bottom: 40.0,
            },
            SelectionBand {
                row: 2,
                left: 10.0,
                right: 420.0,
                top: 40.0,
                bottom: 60.0,
            },
        ];
        let outline = selection_outline(&bands, 6.0);
        assert!(outline.len() >= 8);
        assert!(outline.iter().all(|point| point.x.is_finite() && point.y.is_finite()));
        let area = check_outline_fill(outline);
        assert!(area > 33_000.0 && area < 34_100.0, "area={area}");
    }

    #[test]
    fn a_multiline_selection_rounds_both_left_corners() {
        let bands = [
            SelectionBand {
                row: 0,
                left: 12.0,
                right: 180.0,
                top: 0.0,
                bottom: 20.0,
            },
            SelectionBand {
                row: 1,
                left: 12.0,
                right: 260.0,
                top: 20.0,
                bottom: 40.0,
            },
            SelectionBand {
                row: 2,
                left: 12.0,
                right: 210.0,
                top: 40.0,
                bottom: 60.0,
            },
        ];
        let outline = selection_outline(&bands, 6.0);
        let top_left_curve = outline
            .iter()
            .any(|point| (point.x - 12.0).abs() < 0.01 && (point.y - 6.0).abs() < 0.01);
        let bottom_left_curve = outline
            .iter()
            .any(|point| (point.x - 12.0).abs() < 0.01 && (point.y - 54.0).abs() < 0.01);
        assert!(top_left_curve, "the top-left corner is square: {outline:?}");
        assert!(
            bottom_left_curve,
            "the bottom-left corner is square: {outline:?}"
        );
    }

    #[test]
    fn separated_rows_become_two_independent_rounded_rectangles() {
        let bands = [
            SelectionBand {
                row: 0,
                left: 10.0,
                right: 220.0,
                top: 0.0,
                bottom: 20.0,
            },
            SelectionBand {
                row: 2,
                left: 10.0,
                right: 180.0,
                top: 24.0,
                bottom: 44.0,
            },
        ];
        let groups: Vec<_> = selection_band_groups(&bands).collect();
        assert_eq!(groups.len(), 2, "a real vertical gap must not be bridged");
        for group in groups {
            let outline = selection_outline(group, 6.0);
            assert!(outline.len() >= 8);
            check_outline_fill(outline);
        }
    }

    #[test]
    fn contiguous_rows_remain_one_group() {
        let bands = [
            SelectionBand {
                row: 0,
                left: 10.0,
                right: 220.0,
                top: 0.0,
                bottom: 20.0,
            },
            SelectionBand {
                row: 1,
                left: 10.0,
                right: 140.0,
                top: 20.0,
                bottom: 40.0,
            },
        ];
        assert_eq!(selection_band_groups(&bands).count(), 1);
    }

    #[test]
    fn adjacent_rows_without_horizontal_overlap_are_two_rectangles() {
        let bands = [
            SelectionBand {
                row: 0,
                left: 420.0,
                right: 700.0,
                top: 0.0,
                bottom: 20.0,
            },
            SelectionBand {
                row: 1,
                left: 10.0,
                right: 360.0,
                top: 20.0,
                bottom: 40.0,
            },
        ];
        let groups: Vec<_> = selection_band_groups(&bands).collect();
        assert_eq!(groups.len(), 2);
        for group in groups {
            let outline = selection_outline(group, 6.0);
            assert!(outline.len() >= 8);
            check_outline_fill(outline);
        }
    }

    /// Paint `bands` and return the appended vertices, the area of the appended triangles and
    /// the galley origin those vertices are relative to.
    fn painted_mesh(
        galley: &Arc<Galley>,
        visuals: &Visuals,
        bands: &[SelectionBand],
        pointer_row: Option<usize>,
    ) -> (Vec<epaint::Vertex>, f32, f32) {
        let mut painted = galley.clone();
        let last = painted.rows.len() - 1;
        let origin_y = painted.rows[last].pos.y;
        let before = painted.rows[last].row.visuals.mesh.vertices.len();
        let mut indices = Vec::new();
        paint_selection_bands(&mut painted, visuals, bands, pointer_row, Some(&mut indices));
        let mesh = &painted.rows[last].row.visuals.mesh;
        let triangle_indices: Vec<u32> = indices
            .iter()
            .flat_map(|row| row.vertex_indices.iter().copied())
            .collect();
        let area = triangle_indices
            .chunks_exact(3)
            .map(|triangle| {
                let a = mesh.vertices[triangle[0] as usize].pos;
                let b = mesh.vertices[triangle[1] as usize].pos;
                let c = mesh.vertices[triangle[2] as usize].pos;
                ((b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)).abs() * 0.5
            })
            .sum();
        (mesh.vertices[before..].to_vec(), area, origin_y)
    }

    #[test]
    fn label_paragraphs_round_separately_without_a_newline_spike() {
        let ctx = crate::Context::default();
        ctx.run_ui(Default::default(), |ui| {
            let galley = ui.painter().layout_no_wrap(
                "First paragraph\n\nSecond".into(),
                crate::FontId::default(),
                Color32::WHITE,
            );
            let range = CCursorRange::two(CCursor::new(3), CCursor::new(19));
            let bands = label_selection_bands(&galley, &range);
            assert_eq!(bands.len(), 2);
            assert_eq!(selection_band_groups(&bands).count(), 2);
            assert_eq!(bands[0].right, galley.rows[0].size.x + SELECTION_PAD_X);
            assert_eq!(bands[1].row, 2);
            assert_eq!(selection_bands(&galley, &range).len(), 3);
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn dragging_across_blank_and_short_rows_never_fills_their_margins() {
        // A notch between two long rows must remain empty while the primary button
        // is held. Include a partial first row, a newline and a moving last endpoint.
        let widths = [
            728.0, 259.0, 15.0, 142.0, 358.0, 746.0, 752.0, 740.0, 747.0, 499.0, 655.0, 728.0, 353.0, 742.0, 753.0,
            498.0, 15.0, 472.0,
        ];
        let visuals = Visuals::dark();
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let y = |i: usize| (i as f32 * 22.1 * scale).round() / scale;
            let bands: Vec<_> = widths
                .iter()
                .enumerate()
                .map(|(row, &right)| SelectionBand {
                    row,
                    left: if row == 0 { 20.0 } else { -2.0 },
                    right,
                    top: y(row),
                    bottom: y(row + 1),
                })
                .collect();
            let expected = check_outline_fill(selection_outline(&bands, 6.0));
            for pointer in [None, Some(0), Some(2), Some(9), Some(17)] {
                let mut mesh = Mesh::default();
                append_selection_mesh(&mut mesh, Vec2::ZERO, &visuals, &bands, pointer);
                assert!(mesh.is_valid());
                let mut area = 0.0_f64;
                for tri in mesh.triangles() {
                    let [a, b, c] = tri.map(|i| mesh.vertices[i as usize].pos);
                    let twice = (b - a).rot90().dot(c - a).abs();
                    if twice == 0.0 {
                        continue;
                    }
                    area += f64::from(twice) * 0.5;
                    let p = a + ((b - a) + (c - a)) / 3.0;
                    let row = bands.iter().find(|band| p.y >= band.top && p.y < band.bottom).unwrap();
                    assert!(
                        p.x >= row.left - 6.01 && p.x <= row.right + 6.01,
                        "triangle escaped row {} at {scale}x, pointer {pointer:?}: {a:?} {b:?} {c:?}",
                        row.row
                    );
                }
                assert!((area - expected).abs() < 0.5, "{pointer:?}: {area} vs {expected}");
            }
        }
    }

    #[test]
    fn pointer_row_has_one_fill_layer_with_the_wash_alpha_and_luminance() {
        use crate::{Context, FontId, RawInput};

        // Colour: stock egui themes plus the app's translucent washes. The pointer fill must be
        // visibly different in hue without becoming any more opaque or any less luminous behind
        // the selected text.
        let mut app_dark = Visuals::dark();
        app_dark.selection.bg_fill = Color32::from_rgba_unmultiplied(164, 139, 255, 71);
        let mut app_light = Visuals::light();
        app_light.selection.bg_fill = Color32::from_rgba_unmultiplied(107, 63, 242, 46);
        for visuals in [Visuals::dark(), Visuals::light(), app_dark, app_light] {
            let base = visuals.selection.bg_fill;
            let emphasis = pointer_row_fill(&visuals);
            let [_, _, _, base_alpha] = base.to_srgba_unmultiplied();
            let [_, _, _, emphasis_alpha] = emphasis.to_srgba_unmultiplied();
            assert_ne!(
                base, emphasis,
                "the pointer row must be distinguishable from the wash"
            );
            assert_eq!(
                base_alpha, emphasis_alpha,
                "the pointer fill must replace the wash, not add opacity over selected glyphs"
            );
            let base_luminance = relative_luminance(linear_rgb(base));
            let emphasis_luminance = relative_luminance(linear_rgb(emphasis));
            assert!(
                (base_luminance - emphasis_luminance).abs() < 0.01,
                "the pointer fill must keep the wash's luminance for glyph contrast: \
                 {base_luminance} vs {emphasis_luminance}"
            );
            let base_hue = Hsva::from(base).h;
            let emphasis_hue = Hsva::from(emphasis).h;
            let hue_distance = (base_hue - emphasis_hue).abs();
            let hue_distance = hue_distance.min(1.0 - hue_distance);
            assert!(
                hue_distance > 0.05,
                "the emphasis must come from a hue change, not from opacity: \
                 base hue {base_hue}, pointer hue {emphasis_hue}"
            );
        }

        // Geometry: the pointer row is one layer of its own colour. The painted area is exactly
        // the wash's area (no stacked polygon), the emphasis colour only appears inside that
        // row, and no wash vertex sits in its interior.
        let ctx = Context::default();
        let mut layout = None;
        let mut output = ctx.run_ui(RawInput::default(), |ui| {
            layout = Some(ui.painter().layout_no_wrap(
                "first row\nsecond row\nthird row".to_owned(),
                FontId::monospace(14.0),
                Color32::WHITE,
            ));
        });
        output.textures_delta.clear();
        let galley = layout.unwrap();
        let range = CCursorRange::two(
            CCursor::new(0),
            CCursor::new(galley.text().chars().count()),
        );
        let bands = selection_bands(&galley, &range);
        assert_eq!(bands.len(), 3, "the fixture must have three visual rows");

        let visuals = Visuals::dark();
        let base = visuals.selection.bg_fill;
        let emphasis = pointer_row_fill(&visuals);
        let (_, wash_area, _) = painted_mesh(&galley, &visuals, &bands, None);
        for pointer_row in 0..bands.len() {
            let band = bands[pointer_row];
            let (appended, area, origin_y) =
                painted_mesh(&galley, &visuals, &bands, Some(pointer_row));
            assert!(
                (area - wash_area).abs() < 0.5,
                "the pointer fill must replace the wash, not stack a second layer: \
                 {area} vs {wash_area}"
            );
            let pointer_vertices: Vec<_> = appended
                .iter()
                .filter(|vertex| vertex.color == emphasis)
                .collect();
            assert!(
                !pointer_vertices.is_empty(),
                "the pointer row must be painted with the emphasis fill"
            );
            assert!(
                pointer_vertices.iter().all(|vertex| {
                    let y = vertex.pos.y + origin_y;
                    y >= band.top - 0.01 && y <= band.bottom + 0.01
                }),
                "the emphasis fill must stay inside the pointer row"
            );
            let wash_vertices: Vec<_> = appended
                .iter()
                .filter(|vertex| vertex.color == base)
                .collect();
            assert!(
                !wash_vertices.is_empty(),
                "the other rows keep the normal wash"
            );
            assert!(
                wash_vertices.iter().all(|vertex| {
                    let y = vertex.pos.y + origin_y;
                    y <= band.top + 0.01 || y >= band.bottom - 0.01
                }),
                "no wash vertex may sit inside the pointer row: the row is not painted twice"
            );
            assert_eq!(
                pointer_vertices.len() + wash_vertices.len(),
                appended.len(),
                "every painted vertex is either the wash or the pointer fill"
            );
        }
    }
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn paint_ime_preedit_text_visuals(
    pos: Pos2,
    ui: &Ui,
    painter: &Painter,
    galley: &Arc<Galley>,
    row_height: f32,
    preedit_range: core::ops::Range<CCursor>,
    mut relative_active_range: Option<core::ops::Range<CCursor>>,
    time_since_last_interaction: f64,
    mut caret_motion: Option<&mut dyn FnMut(Rect) -> (Rect, bool)>,
) -> bool {
    /// Instead of implementing [`PartialOrd`] and [`Ord`] for [`CCursor`] to
    /// make [`std::ops::Range::is_empty`] available, we use this helper
    /// function instead.
    ///
    /// These traits are intentionally not implemented because
    /// [`CCursor::prefer_next_row`] makes it difficult to define a clear
    /// ordering between two [`CCursor`]s.
    fn is_cursor_range_empty(range: &core::ops::Range<CCursor>) -> bool {
        range.start.index == range.end.index
    }

    if is_cursor_range_empty(&preedit_range) {
        return false;
    }

    if let Some(relative_active_range) = &mut relative_active_range
        && relative_active_range.end.index > preedit_range.end.index - preedit_range.start.index
    {
        relative_active_range.end.index = preedit_range.end.index - preedit_range.start.index;
    }

    let visuals = ui.visuals();
    let active_underline_stroke = visuals.ime_composition.active_underline_stroke;
    let inactive_underline_stroke = visuals.ime_composition.inactive_underline_stroke;

    if let Some(relative_active_range) = &relative_active_range
        && !is_cursor_range_empty(relative_active_range)
    {
        if relative_active_range.start.index > CharIndex::ZERO {
            paint_underlines(
                pos,
                painter,
                galley,
                galley.layout_from_cursor(preedit_range.start),
                galley.layout_from_cursor(preedit_range.start + relative_active_range.start.index),
                inactive_underline_stroke,
            );
        }

        paint_underlines(
            pos,
            painter,
            galley,
            galley.layout_from_cursor(preedit_range.start + relative_active_range.start.index),
            galley.layout_from_cursor(preedit_range.start + relative_active_range.end.index),
            active_underline_stroke,
        );

        if !is_cursor_range_empty(
            &(relative_active_range.end..(preedit_range.end - preedit_range.start.index)),
        ) {
            paint_underlines(
                pos,
                painter,
                galley,
                galley.layout_from_cursor(preedit_range.start + relative_active_range.end.index),
                galley.layout_from_cursor(preedit_range.end),
                inactive_underline_stroke,
            );
        }
    } else {
        paint_underlines(
            pos,
            painter,
            galley,
            galley.layout_from_cursor(preedit_range.start),
            galley.layout_from_cursor(preedit_range.end),
            inactive_underline_stroke,
        );
    }

    if let Some(relative_active_range) = relative_active_range
        && is_cursor_range_empty(&relative_active_range)
    {
        let active_cursor = preedit_range.start + relative_active_range.start.index;
        let cursor_rect = cursor_rect(galley, &active_cursor, row_height);
        let target = cursor_rect.translate(pos.to_vec2());
        let (rect, moving) = match caret_motion.as_mut() {
            Some(animate) => animate(target),
            None => (target, false),
        };
        if moving {
            paint_cursor_end(painter, visuals, rect);
        } else {
            paint_text_cursor(ui, painter, rect, time_since_last_interaction);
        }
        moving
    } else {
        false
    }
}

fn paint_underlines(
    pos: Pos2,
    painter: &Painter,
    galley: &Arc<Galley>,
    min: LayoutCursor,
    max: LayoutCursor,
    stroke: Stroke,
) {
    for ri in min.row..=max.row {
        let placed_row = &galley.rows[ri];
        let row = &placed_row.row;

        let left = if ri == min.row {
            row.x_offset(min.column)
        } else {
            0.0
        };
        let right = if ri == max.row {
            row.x_offset(max.column)
        } else {
            row.size.x
        };

        let offset_y = placed_row.pos.y + row.size.y;

        painter.line_segment(
            [pos + vec2(left, offset_y), pos + vec2(right, offset_y)],
            stroke,
        );
    }
}

/// Paint one end of the selection, e.g. the primary cursor.
///
/// This will never blink.
pub fn paint_cursor_end(painter: &Painter, visuals: &Visuals, cursor_rect: Rect) {
    let stroke = visuals.text_cursor.stroke;

    let top = cursor_rect.center_top();
    let bottom = cursor_rect.center_bottom();

    // A rounded bar rather than egui's hairline: the caret should read as an object with two
    // soft ends, the way the rest of the interface draws controls.
    let width = stroke.width.max(1.0);
    let half = width * 0.5;
    let bar = Rect::from_min_max(
        pos2(top.x - half, top.y),
        pos2(top.x + half, bottom.y),
    );
    painter.rect_filled(
        bar,
        crate::CornerRadius::same(half.round().clamp(0.0, 255.0) as u8),
        stroke.color,
    );

    if false {
        // Roof/floor:
        let extrusion = 3.0;
        let width = 1.0;
        painter.line_segment(
            [top - vec2(extrusion, 0.0), top + vec2(extrusion, 0.0)],
            (width, stroke.color),
        );
        painter.line_segment(
            [bottom - vec2(extrusion, 0.0), bottom + vec2(extrusion, 0.0)],
            (width, stroke.color),
        );
    }
}

/// Paint one end of the selection, e.g. the primary cursor, with blinking (if enabled).
pub fn paint_text_cursor(
    ui: &Ui,
    painter: &Painter,
    primary_cursor_rect: Rect,
    time_since_last_interaction: f64,
) {
    if ui.visuals().text_cursor.blink {
        let on_duration = ui.visuals().text_cursor.on_duration;
        let off_duration = ui.visuals().text_cursor.off_duration;
        let total_duration = on_duration + off_duration;

        let time_in_cycle = (time_since_last_interaction % (total_duration as f64)) as f32;

        let wake_in = if time_in_cycle < on_duration {
            // Cursor is visible
            paint_cursor_end(painter, ui.visuals(), primary_cursor_rect);
            on_duration - time_in_cycle
        } else {
            // Cursor is not visible
            total_duration - time_in_cycle
        };

        ui.request_repaint_after_secs(wake_in);
    } else {
        paint_cursor_end(painter, ui.visuals(), primary_cursor_rect);
    }
}
