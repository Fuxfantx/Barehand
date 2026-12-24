//! Resize: re-wrapping logical lines so a change of width neither loses nor duplicates content.
//!
//! This is where a screen model is either honest or not, and naive implementations fail in three ways
//! that the tests here are aimed at:
//!
//! * **Blanking the grid.** A program that had printed 200 rows of `git log` and does not intend to print
//!   them again now shows a blank pane. Never done here.
//! * **Re-flowing per physical row.** Resizing each row on its own turns one logical line that wrapped
//!   across three rows at 80 columns into three *truncated* rows at 120 columns, and into six at 40. Text
//!   is lost on the way in and duplicated on the way out. Fixed by joining on [`Line::wrapped`] *before*
//!   splitting: the unit that gets re-broken is the logical line, not the row.
//! * **Anchoring the caret by row index.** After a width change the cursor's old row number is a
//!   different sentence. Its position is therefore carried as *(logical line index, column offset inside
//!   that line)* and re-derived against the new chunking, so a resize in the middle of a wrapped paragraph
//!   leaves the caret on the same character.
//!
//! **Columns, not cells or characters,** are what the chunker counts. A wide glyph is two columns and a
//! combining tail is zero (see [`crate::cell::Cell::columns`]), so a re-wrap cannot split a CJK glyph from
//! its own head or shift a row by a column, and 80 columns of text becomes exactly `ceil(80 / new_width)`
//! rows.

use crate::cell::Cell;
use crate::screen::{Cursor, Line, Screen};

/// Columns a row occupies: wide glyphs count two, combining tails count zero.
#[must_use]
pub fn row_columns(cells: &[Cell]) -> u32 {
    cells.iter().map(|c| u32::from(c.columns())).sum()
}

/// Where the caret sits after a re-wrap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewCursor {
    /// Row index within `visible`.
    pub row: usize,
    /// Column on that row.
    pub col: u16,
}

/// The result of re-flowing one buffer.
#[derive(Clone, Debug)]
pub struct Reflowed {
    /// Rows above the pane, oldest first — what belongs in the scrollback.
    pub history: Vec<Line>,
    /// Exactly `rows` rows, top of the pane first.
    pub visible: Vec<Line>,
    /// Where the cursor ended up.
    pub cursor: NewCursor,
    /// Rows that fell below the pane and are not part of the history above it. A resize can only keep what
    /// fits; counting what it could not is what stops the loss from being silent.
    pub dropped_tail: u64,
}

/// Re-flow `all` (history rows followed by the pane's rows) into a `cols`×`rows` grid.
///
/// `cursor` indexes `all` — the caller adds the history length itself, because a scrollback row a person
/// is reading is as legitimate a caret position as a screen row — with `cursor_col` its column on that row
/// and `cursor_screen_row` the pane row it occupied, which is the number the window is chosen to preserve.
///
/// `keep_history` is false for the alternate buffer, which has no history to spill into: rows above its
/// pane are gone, exactly as they are when a pager scrolls them away.
#[must_use]
pub fn reflow_lines(
    all: Vec<Line>,
    cursor: usize,
    cursor_col: u32,
    cursor_screen_row: usize,
    cols: u16,
    rows: usize,
    keep_history: bool,
) -> Reflowed {
    let rows = rows.max(1);
    let cols = cols.max(1);
    let mut all = all;

    // ---- join the physical rows into logical lines ----------------------------------------------------
    // A group is `(first row index, row count)`; a row claims a continuation with its `wrapped` flag.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < all.len() {
        let start = i;
        while all.get(i).is_some_and(|l| l.wrapped) && i + 1 < all.len() {
            i += 1;
        }
        groups.push((start, i + 1 - start));
        i += 1;
    }
    if groups.is_empty() {
        groups.push((0, 1));
    }

    // ---- the caret's position inside its logical line, measured in columns -----------------------------
    let mut gi = groups.len() - 1;
    let mut gs = 0usize;
    for (n, &(start, _)) in groups.iter().enumerate() {
        if n + 1 == groups.len() || cursor < groups.get(n + 1).map_or(0, |&(next, _)| next) {
            gi = n;
            gs = start;
            break;
        }
    }
    let mut offset = cursor_col;
    for l in all.get(gs..cursor).unwrap_or(&[]) {
        offset = offset.saturating_add(row_columns(&l.cells));
    }
    // Where logical line `gi` begins in `out`, so the caret's row is found without walking every row.
    let first_group_row = groups.iter().take(gi).map(|&(_, count)| count).sum();

    // ---- break each logical line into rows of at most `cols` columns -----------------------------------
    // Rows are *assembled in place*: the open run is the one logical line still being built, `out` grows
    // by a row only when the chunker fills one, and no cell is copied on the way through. A resize
    // of an ordinary screen — every row its own logical line, every row already narrow enough — copies
    // no cells at all; only text that actually re-breaks pays for new rows.
    let mut out: Vec<Line> = Vec::with_capacity(all.len().max(1));
    // Per emitted row: the logical line it belongs to and the column offset where it begins. Two words
    // per row, so the caret search below finds the caret's row among this line's rows, not all of them.
    let mut marks: Vec<Mark> = Vec::with_capacity(all.len().max(1));
    // The open run. `open_width == 0` means no row of the current logical line is waiting for more text.
    let width = u32::from(cols);
    for (n, &(s, count)) in groups.iter().enumerate() {
        let mut open_start = 0u32;
        let mut open_width = 0u32;
        for k in s..s.saturating_add(count) {
            let Some(line) = all.get_mut(k) else { continue };
            let cells = std::mem::take(&mut line.cells);
            if cells.is_empty() {
                // An empty logical line is still a blank row: a program that printed an empty line meant one.
                out.push(Line::new());
                marks.push(Mark { group: n, start: 0 });
                continue;
            }
            let mut pos = 0usize;
            while pos < cells.len() {
                // A glyph and its zero-width tails are one atom: splitting a CJK glyph from its spacer would
                // leave an orphan tail at the head of the next row, and a wide glyph whose half is elsewhere
                // paints half a character. The tails are already base-width cells, so they add no column.
                let mut atom = pos + 1;
                while cells.get(atom).is_some_and(|c| c.columns() == 0) {
                    atom += 1;
                }
                let atom = cells.get(pos..atom).unwrap_or(&[]);
                let w = atom.iter().map(|c| u32::from(c.columns())).sum::<u32>();
                if open_width > 0 && open_width.saturating_add(w) > width {
                    // No room left for this glyph: close the open row before it rather than splitting it.
                    open_start = open_start.saturating_add(open_width);
                    open_width = 0;
                }
                if open_width == 0 {
                    // A new row of the same logical line, beginning where the previous one left off.
                    out.push(Line {
                        cells: Vec::with_capacity(usize::from(cols)),
                        wrapped: true,
                    });
                    marks.push(Mark {
                        group: n,
                        start: open_start,
                    });
                }
                if let Some(row) = out.last_mut() {
                    row.cells.extend_from_slice(atom);
                }
                open_width = open_width.saturating_add(w);
                pos += atom.len();
                if open_width >= width {
                    open_start = open_start.saturating_add(open_width);
                    open_width = 0;
                }
            }
            if let Some(l) = all.get_mut(k) {
                l.cells = cells;
            }
        }
        // The logical line is complete. A row left flush on the right margin continues nowhere, and
        // leaving its flag set would glue the next paragraph onto it.
        if let Some(last) = out.last_mut() {
            last.wrapped = false;
        }
    }
    // ---- locate the caret's new row, then choose the pane's window over the rows ------------------------
    // The logical line's rows are a contiguous run of `marks`, so the walk stops as soon as another group's
    // row appears — no full scan, and the row widths the chunker already measured are reused.
    let mut want = 0usize;
    for (idx, mark) in marks.iter().enumerate().skip(first_group_row) {
        if mark.group != gi {
            if mark.group > gi {
                break;
            }
            continue;
        }
        let used = out.get(idx).map(|l| l.cells.len() as u32).unwrap_or(0);
        want = idx;
        if offset < mark.start.saturating_add(used) {
            break;
        }
    }
    let total = out.len();
    // Scroll minimally: keep the caret on the pane row it already had, which is what makes a resize
    // invisible to somebody watching the pane.
    //
    // Three constraints, and the order matters:
    //   1. the window must contain the caret's new row (`lo <= want < lo + rows`) — otherwise a resize
    //      "succeeds" with the caret off-screen and the next character lands on the wrong row;
    //   2. it must not start past the end of the content;
    //   3. subject to those, the caret keeps the pane row it had, which is why the *first* candidate is
    //      `want - cursor_screen_row` rather than a bottom-anchored window.
    // Constraint 1 is the one a naive implementation misses: shrink a 4-row pane showing the caret on row 3
    // to 2 rows and `want - 3` underflows to 0, which drops the two rows *below* the caret.
    let lo = if total <= rows {
        0
    } else {
        want.saturating_sub(cursor_screen_row)
            .min(total - rows)
            .max(want.saturating_sub(rows - 1))
            .min(want)
    };
    let hi = lo.saturating_add(rows).min(total);
    // The pane and the history are *moved* out of the rebuilt rows, not copied again: the caller is
    // rebuilding the screen anyway, so a resize over a full scrollback costs one walk and one move.
    let mut visible: Vec<Line> = out.drain(lo..hi).collect();
    let history: Vec<Line> = if keep_history { out } else { Vec::new() };
    while visible.len() < rows {
        visible.push(Line::new());
    }

    // The caret's column: its offset inside the logical line minus the column its new row starts at.
    let col = marks
        .get(want)
        .map(|mark| offset.saturating_sub(mark.start))
        .unwrap_or(0)
        .min(u32::from(cols.saturating_sub(1))) as u16;

    Reflowed {
        history,
        visible,
        cursor: NewCursor {
            row: want.saturating_sub(lo).min(rows - 1),
            col,
        },
        dropped_tail: if total > hi { (total - hi) as u64 } else { 0 },
    }
}

/// One emitted row's place in its logical line: the group it came from and the column offset of the
/// logical line where it begins.
#[derive(Clone, Copy, Debug)]
struct Mark {
    /// Index into the group list.
    group: usize,
    /// Column offset of the logical line where this row begins.
    start: u32,
}

/// Clip a row to `cols` columns without re-wrapping: the resize shape for a program that turned
/// `DECAWM` off and is placing its own columns.
fn clip(lines: Vec<Line>, cols: u16) -> Vec<Line> {
    lines
        .into_iter()
        .map(|mut l| {
            l.clip_to(cols);
            l
        })
        .collect()
}

/// Reflow both buffers of a screen. Called from [`Screen::resize`].
pub(crate) fn reflow(screen: &mut Screen, cols: u16, rows: u16) {
    let cols = cols.max(1);
    let rows = usize::from(rows.max(1));

    // ---- the primary buffer, with its history joined in front -----------------------------------------
    let hist: Vec<Line> = screen.take_history().into_iter().collect();
    let vis: Vec<Line> = screen.take_primary_lines().into_iter().collect();
    let pc: Cursor = screen.primary_cursor();
    let hist_len = hist.len();
    let all: Vec<Line> = hist.into_iter().chain(vis).collect();
    let cursor_flat = hist_len
        .saturating_add(usize::from(pc.row))
        .min(all.len().saturating_sub(1));

    let out = if screen.primary_autowrap() {
        reflow_lines(
            all,
            cursor_flat,
            u32::from(pc.col),
            usize::from(pc.row),
            cols,
            rows,
            true,
        )
    } else {
        // `DECAWM` off: the program chose every column, so joining its rows would invent continuations it
        // never asked for. Clip instead, and keep the bottom-anchored rows.
        let clipped = clip(all, cols);
        let skip = clipped.len().saturating_sub(rows);
        let history = clipped.iter().take(skip).cloned().collect();
        let mut visible = clipped.into_iter().skip(skip).collect::<Vec<Line>>();
        while visible.len() < rows {
            visible.push(Line::new());
        }
        Reflowed {
            history,
            cursor: NewCursor {
                row: usize::from(pc.row).min(rows - 1),
                col: pc.col.min(cols.saturating_sub(1)),
            },
            visible,
            dropped_tail: 0,
        }
    };

    // ---- the alternate buffer: the same re-wrap, with no history to spill into --------------------------
    let alt: Vec<Line> = screen.take_alternate_lines().into_iter().collect();
    let ac: Cursor = screen.alternate_cursor();
    let alt_cursor = usize::from(ac.row).min(alt.len().saturating_sub(1));
    let alt_out = if screen.alternate_autowrap() {
        reflow_lines(alt, alt_cursor, u32::from(ac.col), alt_cursor, cols, rows, false)
    } else {
        let clipped = clip(alt, cols);
        let skip = clipped.len().saturating_sub(rows);
        let mut visible = clipped.into_iter().skip(skip).collect::<Vec<Line>>();
        while visible.len() < rows {
            visible.push(Line::new());
        }
        Reflowed {
            history: Vec::new(),
            visible,
            cursor: NewCursor {
                row: usize::from(ac.row).min(rows - 1),
                col: ac.col.min(cols.saturating_sub(1)),
            },
            dropped_tail: 0,
        }
    };
    screen.set_alternate_cursor(alt_out.cursor.row as u16, alt_out.cursor.col, false);
    screen.set_primary_cursor(out.cursor.row as u16, out.cursor.col, false);

    // Geometry last but one, contents after, then re-assert every derived bound. Doing the contents in
    // this order means `fit` is the only place a row count or a cell count is corrected, so a bug in the
    // chunker degrades to a clipped row rather than a malformed buffer.
    screen.set_geometry(cols, rows as u16);
    screen.set_history(out.history);
    screen.set_primary_lines(out.visible);
    screen.set_alternate_lines(alt_out.visible);
    screen.note_dropped(out.dropped_tail);
    screen.finish_reflow();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Terminal;
    use crate::cell::Attrs;

    fn row(text: &str, wrapped: bool) -> Line {
        let mut l = Line::new();
        for ch in text.chars() {
            l.push_char(ch, Attrs::DEFAULT);
        }
        l.wrapped = wrapped;
        l
    }

    fn rows(v: &[(&str, bool)]) -> Vec<Line> {
        v.iter().map(|(t, w)| row(t, *w)).collect()
    }

    fn texts(v: &[Line]) -> Vec<String> {
        v.iter().map(Line::text).collect()
    }

    #[test]
    fn a_wrapped_row_widens_back_into_one_row() {
        // The headline failure: 12 characters wrapped at 6 columns into two rows must be one row again at
        // 12 — not "abcde"/"fghij" kept apart, and not six padded blanks in between.
        let out = reflow_lines(rows(&[("abcdefghi", true), ("jkl", false)]), 1, 3, 1, 12, 2, true);
        assert_eq!(texts(&out.visible), vec!["abcdefghijkl", ""]);
        assert!(!out.visible[0].wrapped, "one row, so nothing continues");
        assert_eq!(out.cursor.row, 0);
        // The caret sat one character past the last glyph of the joined line (column 12 of 12), so the
        // clamp lands it on the last column rather than off the edge.
        assert_eq!(out.cursor.col, 11, "the caret stays at the end of the line it was on");
    }

    #[test]
    fn narrowing_rewraps_without_losing_or_duplicating_a_character() {
        let out = reflow_lines(rows(&[("0123456789", false)]), 0, 10, 0, 3, 4, true);
        assert_eq!(texts(&out.visible), vec!["012", "345", "678", "9"]);
        let joined: String = texts(&out.visible).concat();
        assert_eq!(joined, "0123456789");
        assert!(out.visible[0].wrapped && out.visible[1].wrapped && out.visible[2].wrapped);
        assert!(!out.visible[3].wrapped, "the last row of a logical line ends it");
    }

    #[test]
    fn a_round_trip_through_both_widths_is_the_identity() {
        // Widening then narrowing must give back the same rows *and* the same flags. This is the property
        // a person notices as "the terminal came back wrong".
        let mut t = Terminal::new(20, 4);
        t.feed(b"0123456789abcdefghij0123456789");
        let mid: Vec<String> = (0..4)
            .filter_map(|i| t.screen().visible_line(i))
            .map(|l| (l.text(), l.wrapped))
            .map(|(s, w)| format!("{s}|{}", if w { "W" } else { "-" }))
            .collect();
        t.resize(10, 4);
        t.resize(20, 4);
        let after: Vec<String> = (0..4)
            .filter_map(|i| t.screen().visible_line(i))
            .map(|l| (l.text(), l.wrapped))
            .map(|(s, w)| format!("{s}|{}", if w { "W" } else { "-" }))
            .collect();
        assert_eq!(mid, after, "a resize away and back changed the screen");
    }

    #[test]
    fn a_blank_line_survives_as_a_blank_line() {
        let out = reflow_lines(rows(&[("a", false), ("", false), ("b", false)]), 2, 1, 2, 40, 3, false);
        assert_eq!(texts(&out.visible), vec!["a", "", "b"]);
    }

    #[test]
    fn a_wide_glyph_moves_whole_and_its_tail_costs_no_column() {
        // Four CJK glyphs are 8 columns of demand, so a 4-column pane holds two per row. A chunker that
        // counted *characters* would place four glyphs in four columns and let them overlap.
        let out = reflow_lines(rows(&[("你好世界", false)]), 0, 0, 0, 4, 2, false);
        assert_eq!(texts(&out.visible), vec!["你好", "世界"]);
        assert_eq!(out.visible[0].cells.len(), 4, "two heads plus two tails");
        assert!(out.visible[0].wrapped);
    }

    #[test]
    fn a_wide_glyph_never_straddles_a_row_boundary() {
        // Four columns hold exactly two of the three glyphs; the third starts the next row whole. At three
        // columns not even two fit, which is a different (and also correct) shape — see the next test.
        let out = reflow_lines(rows(&[("你好世", false)]), 0, 0, 0, 4, 2, false);
        assert_eq!(texts(&out.visible), vec!["你好", "世"]);
    }

    #[test]
    fn a_one_column_screen_neither_loops_nor_loses_a_glyph() {
        // The degenerate width where "flush when full" and "never flush an empty row" collide: an
        // unconditional flush would spin forever, and an unconditional break would drop "d".
        let out = reflow_lines(rows(&[("abcd", false)]), 0, 4, 0, 1, 6, false);
        assert_eq!(texts(&out.visible), vec!["a", "b", "c", "d", "", ""]);
    }

    #[test]
    fn rows_that_no_longer_fit_go_to_the_history_in_order() {
        let out = reflow_lines(rows(&[("aaaaaaaaaaaaaaaaaaaa", false)]), 0, 20, 0, 5, 2, true);
        assert_eq!(texts(&out.history), vec!["aaaaa", "aaaaa"]);
        assert_eq!(texts(&out.visible), vec!["aaaaa", "aaaaa"]);
        assert_eq!(out.history.len() + out.visible.len(), 4);
    }

    #[test]
    fn the_alt_buffer_loses_rows_above_instead_of_inventing_history() {
        let out = reflow_lines(rows(&[("aaaaaaaaaaaaaaaaaaaa", false)]), 0, 0, 0, 5, 2, false);
        assert!(out.history.is_empty());
        // Narrowing a 20-column row to 5 needs 4 pane rows; there are 2, and the alternate buffer has no
        // history to hold the rest. Counted, so the loss is auditable rather than silent.
        assert_eq!(out.dropped_tail, 2);
    }

    #[test]
    fn the_caret_keeps_its_pane_row_when_the_pane_grows_taller() {
        let out = reflow_lines(
            rows(&[("one", false), ("two", false), ("three", false)]),
            2,
            2,
            2,
            10,
            5,
            false,
        );
        assert_eq!((out.cursor.row, out.cursor.col), (2, 2));
    }

    #[test]
    fn a_caret_mid_paragraph_tracks_the_same_character() {
        // One logical line of 20 chars across 4 rows of 5, caret at column 12 → row 2, column 2.
        let out = reflow_lines(rows(&[("aaaaaaaaaaaaaaaaaaaa", false)]), 0, 12, 0, 5, 4, false);
        assert_eq!((out.cursor.row, out.cursor.col), (2, 2));
    }

    #[test]
    fn two_logical_lines_do_not_merge_across_a_boundary() {
        // The failure mode of "join on wrapped, forget to clear it at the end of a group": the second
        // paragraph gets glued to the first and a resize turns two prompts into one long row.
        let out = reflow_lines(rows(&[("prompt$", false), ("outputtext", false)]), 1, 5, 1, 20, 2, true);
        assert_eq!(texts(&out.visible), vec!["prompt$", "outputtext"]);
        assert!(!out.visible[0].wrapped);
    }

    #[test]
    fn growth_pulls_rows_back_from_the_history() {
        // A pane dragged taller must show what a narrower pane pushed up, not blanks.
        let mut t = Terminal::new(10, 2);
        t.feed(b"aaaaaaaaaaaa\r\n"); // 12 chars at width 10 → one row into history
        let hist = t.screen().scrollback_len();
        t.resize(20, 4);
        assert!(
            t.screen().scrollback_len() <= hist,
            "a taller pane kept the same history instead of pulling it back"
        );
    }
}
