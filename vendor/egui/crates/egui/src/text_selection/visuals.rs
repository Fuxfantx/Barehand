use alloc::sync::Arc;

use emath::Pos2;
use epaint::{
    Stroke, WHITE_UV,
    Vertex,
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
    if cursor_range.is_empty() {
        return Vec::new();
    }
    let [min, max] = cursor_range.sorted_cursors();
    let min = galley.layout_from_cursor(min);
    let max = galley.layout_from_cursor(max);

    // Rows are only the line boxes of one galley, but a wrapped paragraph is one visual
    // selection. Collect the selected span of every row first, then build a single closed
    // outline (with rounded corners) for the whole label.
    // Horizontal breathing room is a little smaller than the line box's vertical padding.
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
        } else {
            let newline_size = if placed_row.ends_with_newline {
                row.height() * 0.5
            } else {
                0.0
            };
            row.size.x + newline_size
        };
        let origin_x = placed_row.pos.x;
        let top = placed_row.pos.y;
        if row.size.y <= 0.5 {
            // A zero-height row cannot own a rounded corner. Leaving it out splits the
            // selection there, which is the one case where two rounded rectangles are clearer
            // than one self-touching outline.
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

/// The intersection of a closed selection outline with one row's horizontal slab. Splitting
/// the continuous outline this way lets each row carry its own single fill while adjacent rows
/// still share their seam exactly, so the rounded selection shape is preserved.
fn clip_to_band(points: &[Pos2], top: f32, bottom: f32) -> Vec<Pos2> {
    let clip = |points: &[Pos2], limit: f32, keep_above: bool| -> Vec<Pos2> {
        if points.is_empty() {
            return Vec::new();
        }
        let inside = |point: Pos2| {
            if keep_above {
                point.y >= limit - 0.01
            } else {
                point.y <= limit + 0.01
            }
        };
        let mut out = Vec::with_capacity(points.len() + 2);
        let mut previous = points[points.len() - 1];
        let mut previous_inside = inside(previous);
        for &current in points {
            let current_inside = inside(current);
            if current_inside != previous_inside {
                let dy = current.y - previous.y;
                let t = if dy.abs() > f32::EPSILON {
                    (limit - previous.y) / dy
                } else {
                    0.0
                };
                out.push(pos2(previous.x + (current.x - previous.x) * t, limit));
            }
            if current_inside {
                out.push(current);
            }
            previous = current;
            previous_inside = current_inside;
        }
        out.dedup_by(|a, b| a.distance(*b) < 0.01);
        if out.len() > 1 && out[0].distance(*out.last().unwrap()) < 0.01 {
            out.pop();
        }
        out
    };
    let clipped = clip(points, top, true);
    clip(&clipped, bottom, false)
}

/// Paint selection bands into the galley's last row mesh. Returns the painted row clips.
pub(crate) fn paint_selection_bands(
    galley: &mut Arc<Galley>,
    visuals: &Visuals,
    bands: &[SelectionBand],
    pointer_row: Option<usize>,
    mut new_vertex_indices: Option<&mut Vec<RowVertexIndices>>,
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

    // We need to modify the galley (add text selection painting to it),
    // and so we need to clone it if it is shared:
    let galley: &mut Galley = Arc::make_mut(galley);
    let background_color = visuals.selection.bg_fill;
    let pointer_color = pointer_row_fill(visuals);

    // Put the highlight in the last row's mesh, after its glyphs, so every row's text stays
    // underneath it. Selected glyphs are re-painted above the highlight by the label.
    let start_row = galley.rows.len() - 1;
    let origin = galley.rows[start_row].pos;
    let mut polygons: Vec<(Vec<Pos2>, Rect, Color32)> = Vec::new();
    for group in selection_band_groups(bands) {
        let group_bands = &bands[group];
        let outline = selection_outline(group_bands, 6.0);
        if outline.len() < 3 {
            continue;
        }
        let pointer_row = pointer_row.filter(|row| group_bands.iter().any(|band| band.row == *row));
        if let Some(pointer_row) = pointer_row {
            // Re-fill the rows of this outline one horizontal slab at a time: the pointer row
            // gets its emphasis colour instead of the wash, with no second layer on top. The
            // slabs share the seams of the rounded outline, so the continuous shape is kept.
            for band in group_bands {
                let slab = clip_to_band(&outline, band.top, band.bottom);
                if slab.len() < 3 {
                    continue;
                }
                let color = if band.row == pointer_row {
                    pointer_color
                } else {
                    background_color
                };
                let bounds = points_bounds(&slab);
                polygons.push((slab, bounds, color));
            }
        } else {
            let bounds = points_bounds(&outline);
            polygons.push((outline, bounds, background_color));
        }
    }
    if polygons.is_empty() {
        return row_clips;
    }

    let placed_row = &mut galley.rows[start_row];
    let row = Arc::make_mut(&mut placed_row.row);
    let indices_before = row.visuals.mesh.indices.len();
    let first_vertex = row.visuals.mesh.vertices.len() as u32;

    let mut all_points = Vec::new();
    let mut all_colors = Vec::new();
    let mut triangles = Vec::new();
    let mut vertex_offset = 0u32;
    let mut bounds_local = Rect::NOTHING;
    for (outline, bounds, color) in &polygons {
        for point in outline {
            all_points.push(*point - origin.to_vec2());
            all_colors.push(*color);
        }
        for triangle in triangulate(outline) {
            triangles.push([
                first_vertex + vertex_offset + triangle[0],
                first_vertex + vertex_offset + triangle[1],
                first_vertex + vertex_offset + triangle[2],
            ]);
        }
        vertex_offset += outline.len() as u32;
        bounds_local = bounds_local.union(bounds.translate(-origin.to_vec2()));
    }
    for (point, color) in all_points.into_iter().zip(all_colors) {
        row.visuals.mesh.vertices.push(Vertex {
            pos: point,
            uv: WHITE_UV,
            color,
        });
    }
    let selection_indices = triangles
        .iter()
        .flat_map(|triangle| *triangle)
        .collect::<Vec<u32>>();
    let added = selection_indices.len();
    let mut mesh_indices = Vec::with_capacity(indices_before + added);
    mesh_indices.extend_from_slice(&row.visuals.mesh.indices[..indices_before]);
    // Selection is drawn above every glyph. The selected glyphs are re-painted above it by
    // `label_text_selection`, so unselected text stays underneath the highlight.
    mesh_indices.extend_from_slice(&selection_indices);
    row.visuals.mesh.indices = mesh_indices;
    row.visuals.mesh_bounds = row.visuals.mesh_bounds.union(bounds_local);

    if let Some(new_vertex_indices) = &mut new_vertex_indices {
        new_vertex_indices.push(RowVertexIndices {
            row: start_row,
            vertex_indices: selection_indices,
        });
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
fn selection_band_groups(bands: &[SelectionBand]) -> Vec<std::ops::Range<usize>> {
    let mut groups = Vec::new();
    let mut start = 0usize;
    for index in 1..=bands.len() {
        let previous = &bands[index - 1];
        let current = bands.get(index);
        let horizontal_overlap = current
            .map(|band| previous.right.min(band.right) - previous.left.max(band.left))
            .unwrap_or(0.0);
        if index == bands.len()
            || bands[index].row != bands[index - 1].row + 1
            || bands[index].top > bands[index - 1].bottom + 0.01
            || horizontal_overlap <= 0.0
        {
            groups.push(start..index);
            start = index;
        }
    }
    groups
}

/// The outer boundary of the union of a group of adjacent line boxes.
fn selection_outline(bands: &[SelectionBand], radius: f32) -> Vec<Pos2> {
    let mut points = Vec::new();
    points.push(pos2(bands[0].left, bands[0].top));
    points.push(pos2(bands[0].right, bands[0].top));
    for pair in bands.windows(2) {
        let y = pair[1].top;
        points.push(pos2(pair[0].right, y));
        if pair[0].right != pair[1].right {
            points.push(pos2(pair[1].right, y));
        }
    }
    let last = bands.last().unwrap();
    points.push(pos2(last.right, last.bottom));
    points.push(pos2(last.left, last.bottom));
    for index in (1..bands.len()).rev() {
        let band = &bands[index];
        let previous = &bands[index - 1];
        points.push(pos2(band.left, band.top));
        if band.left != previous.left {
            points.push(pos2(previous.left, band.top));
        }
    }
    let simplified = simplify_outline(points);
    let rounded = round_outline(&simplified, radius);
    rounded
}

fn simplify_outline(mut points: Vec<Pos2>) -> Vec<Pos2> {
    points.dedup_by(|a, b| a.distance(*b) < 0.01);
    if points.len() > 1 && points.first().unwrap().distance(*points.last().unwrap()) < 0.01 {
        points.pop();
    }
    let mut changed = true;
    while changed && points.len() > 3 {
        changed = false;
        let mut simplified = Vec::with_capacity(points.len());
        for index in 0..points.len() {
            let previous = points[(index + points.len() - 1) % points.len()];
            let point = points[index];
            let next = points[(index + 1) % points.len()];
            let before = point - previous;
            let after = next - point;
            if before.length_sq() > 0.0
                && after.length_sq() > 0.0
                && before.x * after.y - before.y * after.x > -0.01
                && before.x * after.y - before.y * after.x < 0.01
                && before.dot(after) > 0.0
            {
                changed = true;
                continue;
            }
            simplified.push(point);
        }
        points = simplified;
    }
    points
}

fn round_outline(points: &[Pos2], radius: f32) -> Vec<Pos2> {
    const STEPS: usize = 5;
    let mut out = Vec::with_capacity(points.len() * STEPS);
    for index in 0..points.len() {
        let previous = points[(index + points.len() - 1) % points.len()];
        let point = points[index];
        let next = points[(index + 1) % points.len()];
        let incoming = point - previous;
        let outgoing = next - point;
        let incoming_len = incoming.length();
        let outgoing_len = outgoing.length();
        if incoming_len < 0.01 || outgoing_len < 0.01 {
            out.push(point);
            continue;
        }
        let corner_radius = radius
            .min(incoming_len * 0.5)
            .min(outgoing_len * 0.5)
            .max(0.0);
        if corner_radius < 0.5 {
            out.push(point);
            continue;
        }
        let start = point - incoming / incoming_len * corner_radius;
        let end = point + outgoing / outgoing_len * corner_radius;
        // The quadratic control stays at the corner for both convex and concave turns: walking
        // the outline in order cuts a convex corner and fillets a concave one. Moving the
        // control to the opposite quadrant turns a concave step into a visible convex bump.
        let control = point;
        for step in 0..=STEPS {
            let t = step as f32 / STEPS as f32;
            let inv = 1.0 - t;
            out.push(pos2(
                start.x * inv * inv + control.x * 2.0 * inv * t + end.x * t * t,
                start.y * inv * inv + control.y * 2.0 * inv * t + end.y * t * t,
            ));
        }
    }
    out.dedup_by(|a, b| a.distance(*b) < 0.01);
    if out.len() > 1 && out.first().unwrap().distance(*out.last().unwrap()) < 0.01 {
        out.pop();
    }
    out
}

fn points_bounds(points: &[Pos2]) -> Rect {
    let mut bounds = Rect::NOTHING;
    for point in points {
        bounds.extend_with(*point);
    }
    bounds
}

fn triangulate(points: &[Pos2]) -> Vec<[u32; 3]> {
    if points.len() < 3 {
        return Vec::new();
    }
    let signed_area: f32 = (0..points.len())
        .map(|index| {
            let current = points[index];
            let next = points[(index + 1) % points.len()];
            current.x * next.y - next.x * current.y
        })
        .sum();
    let mut order: Vec<usize> = (0..points.len()).collect();
    if signed_area < 0.0 {
        order.reverse();
    }
    let mut triangles = Vec::with_capacity(points.len() - 2);
    while order.len() > 3 {
        let mut found = false;
        for index in 0..order.len() {
            let previous = order[(index + order.len() - 1) % order.len()];
            let current = order[index];
            let next = order[(index + 1) % order.len()];
            let a = points[previous];
            let b = points[current];
            let c = points[next];
            let turn = (b - a).x * (c - b).y - (b - a).y * (c - b).x;
            if turn <= 0.0001 {
                continue;
            }
            if order.iter().copied().any(|candidate| {
                candidate != previous
                    && candidate != current
                    && candidate != next
                    && point_in_triangle(points[candidate], a, b, c)
            }) {
                continue;
            }
            triangles.push([previous as u32, current as u32, next as u32]);
            order.remove(index);
            found = true;
            break;
        }
        if !found {
            // A degenerate or self-touching outline should still tint the selection; fall back
            // to a fan rather than dropping the highlight entirely.
            for index in 1..order.len().saturating_sub(1) {
                triangles.push([
                    order[0] as u32,
                    order[index] as u32,
                    order[index + 1] as u32,
                ]);
            }
            return triangles;
        }
    }
    if order.len() == 3 {
        triangles.push([order[0] as u32, order[1] as u32, order[2] as u32]);
    }
    triangles
}

fn point_in_triangle(point: Pos2, a: Pos2, b: Pos2, c: Pos2) -> bool {
    let ab = (b.x - a.x) * (point.y - a.y) - (b.y - a.y) * (point.x - a.x);
    let bc = (c.x - b.x) * (point.y - b.y) - (c.y - b.y) * (point.x - b.x);
    let ca = (a.x - c.x) * (point.y - c.y) - (a.y - c.y) * (point.x - c.x);
    let epsilon = 0.001;
    (ab >= -epsilon && bc >= -epsilon && ca >= -epsilon)
        || (ab <= epsilon && bc <= epsilon && ca <= epsilon)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let triangles = triangulate(&outline);
        assert_eq!(triangles.len(), outline.len() - 2, "ear clipping fell back");
        let area: f32 = triangles
            .iter()
            .map(|[a, b, c]| {
                let a = outline[*a as usize];
                let b = outline[*b as usize];
                let c = outline[*c as usize];
                ((b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)).abs() * 0.5
            })
            .sum();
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
        let groups = selection_band_groups(&bands);
        assert_eq!(groups.len(), 2, "a real vertical gap must not be bridged");
        for group in groups {
            let outline = selection_outline(&bands[group], 6.0);
            assert!(outline.len() >= 8);
            let triangles = triangulate(&outline);
            assert_eq!(triangles.len(), outline.len() - 2, "ear clipping fell back");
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
        assert_eq!(selection_band_groups(&bands).len(), 1);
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
        let groups = selection_band_groups(&bands);
        assert_eq!(groups.len(), 2);
        for group in groups {
            let outline = selection_outline(&bands[group], 6.0);
            assert!(outline.len() >= 8);
            assert_eq!(triangulate(&outline).len(), outline.len() - 2);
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
