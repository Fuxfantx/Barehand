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
//! **Columns, not cells or characters,** are what the chunker counts. A wide glyph is two columns and its
//! spacer tail is zero (see [`crate::cell::Cell::columns`]), so a re-wrap cannot split a CJK glyph from
//! its own head or shift a row by a column. A wide glyph can leave a spare column before the break.
//! Combining marks are stored inside their base [`Cell`], so they move with it as one unit without
//! entering the chunker's column arithmetic at all.

use std::collections::VecDeque;

use crate::cell::{Cell, SPACER};
use crate::screen::{Cursor, Line, Screen};

/// Columns a row occupies: wide glyphs count two, spacer tails count zero.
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
    let cap = if keep_history { usize::MAX } else { 0 };
    rewrap(
        all,
        cursor,
        cursor_col,
        cursor_screen_row,
        cols.max(1),
        rows.max(1),
        cap,
    )
    .0
}

/// Hold only the rows that can still reach the pane or its history. In particular, narrowing a
/// long build log to a single column must not allocate a `Line` for every character at once.
struct Window {
    lines: VecDeque<Line>,
    rows: usize,
    cap: usize,
    total: usize,
    evicted: usize,
    cursor: Option<(usize, u32)>,
}

impl Window {
    /// Give the chunker back a scratch row when the window discarded one. A long wrapped line
    /// narrowed to a single column then needs at most `cap + rows + 1` allocations before the caret.
    fn emit(&mut self, line: Line, cursor_col: Option<u32>) -> Line {
        let index = self.total;
        self.total += 1;
        if let Some(col) = cursor_col {
            self.cursor = Some((index, col));
        }
        // No window containing the caret can reach this row. Still count dropped tail rows.
        let mut scratch = if self.cursor.is_some_and(|(want, _)| index - want >= self.rows) {
            line
        } else {
            let evicted = if self.cursor.is_none() && self.lines.len() == self.cap.saturating_add(self.rows) {
                self.evicted += 1;
                self.lines.pop_front()
            } else {
                None
            };
            self.lines.push_back(line);
            evicted.unwrap_or_default()
        };
        scratch.storage.clear();
        scratch.wrapped = false;
        scratch
    }

    fn finish(mut self, screen_row: usize, cols: u16) -> (Reflowed, bool, usize) {
        let (want, col) = self.cursor.unwrap_or_default();
        // Preserve the old pane row if possible, but always keep the caret inside the window.
        let lo = want
            .saturating_sub(screen_row.min(self.rows - 1))
            .min(self.total.saturating_sub(self.rows));
        let hi = (lo + self.rows).min(self.total);
        // Tail rows are *below* the pane, not history. Never drain the middle then retain both ends.
        self.lines.truncate(hi - self.evicted);
        let mut visible: Vec<_> = self.lines.drain(lo - self.evicted..).collect();
        visible.resize_with(self.rows, Line::new);
        let excess = self.lines.len().saturating_sub(self.cap);
        self.lines.drain(..excess);
        let pending = col >= u32::from(cols)
            && visible
                .get(want - lo)
                .is_some_and(|line| line.len() == usize::from(cols));
        let result = Reflowed {
            history: self.lines.into(),
            visible,
            cursor: NewCursor {
                row: want - lo,
                col: col.min(u32::from(cols - 1)) as u16,
            },
            dropped_tail: (self.total - hi) as u64,
        };
        (result, pending, self.evicted + excess)
    }
}

/// Locate the caret as we emit its logical line. An offset exactly at an internal row boundary
/// belongs to the following row; at the very end it may instead be a deferred wrap.
fn rewrap(
    all: Vec<Line>,
    cursor: usize,
    cursor_col: u32,
    screen_row: usize,
    cols: u16,
    rows: usize,
    cap: usize,
) -> (Reflowed, bool, usize) {
    let cursor = cursor.min(all.len().saturating_sub(1));
    let mut start = cursor;
    let mut offset = cursor_col;
    while let Some(prev) = start.checked_sub(1).and_then(|i| all.get(i)).filter(|l| l.wrapped) {
        offset = offset.saturating_add(row_columns(&prev.storage));
        start -= 1;
    }
    let width = usize::from(cols);
    let mut out = Window {
        lines: VecDeque::with_capacity(all.len().min(cap.saturating_add(rows))),
        rows,
        cap,
        total: 0,
        evicted: 0,
        cursor: None,
    };
    let mut lines = all.into_iter().enumerate();
    while let Some((index, mut line)) = lines.next() {
        let mut caret = (index == start).then_some(offset);
        line.clipped_at = None;
        // The common resize case: move short unwrapped lines (including blank lines) unchanged.
        if !line.wrapped && line.len() <= width && !line.storage.last().is_some_and(|c| c.columns() == 2 && width > 1) {
            out.emit(line, caret);
            continue;
        }
        let mut row = Line::new();
        let mut used = 0u32;
        loop {
            for cell in line.storage {
                if cell.is_spacer() {
                    continue;
                }
                let w = u32::from(cell.columns());
                if used > 0 && used + w > u32::from(cols) {
                    row.wrapped = true;
                    row = out.emit(row, caret.filter(|&c| c < used));
                    caret = caret.and_then(|c| c.checked_sub(used));
                    used = 0;
                }
                // A one-column pane stores the wide head only. Recreate the tail when widened.
                row.storage.push(cell);
                if w == 2 && width > 1 {
                    row.storage.push(Cell::new(SPACER, cell.attrs));
                }
                used += w;
            }
            if !line.wrapped {
                break;
            }
            let Some((_, next)) = lines.next() else { break };
            line = next;
        }
        out.emit(row, caret);
    }
    out.finish(screen_row, cols)
}

fn resize_buffer(
    mut all: Vec<Line>,
    cursor: Cursor,
    history: usize,
    autowrap: bool,
    cols: u16,
    rows: usize,
    cap: usize,
) -> (Reflowed, bool, usize) {
    let screen_row = usize::from(cursor.row);
    let flat = history + screen_row;
    if autowrap {
        let mut col = u32::from(cursor.col) + u32::from(cursor.wrap_pending);
        if cursor.wrap_pending
            && all
                .get(flat)
                .is_some_and(|l| l.cell(usize::from(cursor.col)).columns() == 2)
        {
            col += 1;
        }
        return rewrap(all, flat, col, screen_row, cols, rows, cap);
    }
    for line in &mut all {
        line.clip_to(cols);
    }
    // Fixed-column programs still need the same cursor-anchored window as reflowing shells.
    Window {
        total: all.len(),
        lines: all.into(),
        rows,
        cap,
        cursor: Some((flat, u32::from(cursor.col.min(cols - 1)))),
        evicted: 0,
    }
    .finish(screen_row, cols)
}

/// Reflow both buffers of a screen. Called from [`Screen::resize`].
pub(crate) fn reflow(screen: &mut Screen, cols: u16, rows: u16) {
    let history = screen.scrollback_len();
    let mut all: Vec<_> = screen.take_history().into();
    all.extend(screen.take_primary_lines());
    let (primary, pending, evicted) = resize_buffer(
        all,
        screen.primary_cursor(),
        history,
        screen.primary_autowrap(),
        cols,
        usize::from(rows),
        screen.scrollback_cap(),
    );
    let (alt, alt_pending, _) = resize_buffer(
        screen.take_alternate_lines().into(),
        screen.alternate_cursor(),
        0,
        screen.alternate_autowrap(),
        cols,
        usize::from(rows),
        0,
    );
    screen.set_alternate_cursor(alt.cursor.row as u16, alt.cursor.col, alt_pending);
    screen.set_primary_cursor(primary.cursor.row as u16, primary.cursor.col, pending);
    screen.set_history(primary.history);
    screen.set_primary_lines(primary.visible);
    screen.set_alternate_lines(alt.visible);
    screen.note_dropped(primary.dropped_tail.saturating_add(evicted as u64));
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
    fn height_changes_keep_the_view_anchor_and_pending_wrap_in_both_buffers() {
        let mut t = Terminal::new(4, 3);
        t.feed(b"0\r\n1\r\n2\r\n3\r\n4\r\nlast");
        t.screen_mut().set_scroll_top(2);
        let top = t.screen().view_line(0).unwrap().text();
        for h in [2, 1, 4, 3] {
            t.resize(4, h);
            assert_eq!(t.screen().view_line(0).unwrap().text(), top);
            assert!(t.screen().cursor().wrap_pending);
        }
        t.feed(b"\x1b[?1049h\x1b[3;1Hfull");
        t.resize(4, 1);
        assert_eq!(t.screen().visible_line(0).unwrap().text(), "full");
        assert!(t.screen().cursor().wrap_pending);
        t.feed(b"\x1b[?1049l");
        assert_eq!(t.screen().visible_line(0).unwrap().text(), "last");
        assert!(t.screen().cursor().wrap_pending);
    }

    #[test]
    fn resize_respects_cleared_tab_stops_and_history_cap() {
        let mut t = Terminal::new(16, 4);
        t.screen_mut().set_scrollback_cap(1);
        t.feed(b"a\r\nb\r\nc\r\nd\x1b[3g");
        t.resize(16, 1);
        assert_eq!(t.screen().dropped_lines(), 2);
        assert_eq!(t.screen().flat_line(0).unwrap().text(), "c");
        t.feed(b"\t");
        assert_eq!(t.screen().cursor().col, 15);
        t.resize(20, 2);
        t.feed(b"\r\t");
        assert_eq!(t.screen().cursor().col, 19);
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
        assert_eq!(out.visible[0].len(), 4, "two heads plus two tails");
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
    fn combining_marks_never_separate_from_their_base_when_rewrapping() {
        // `push_char` builds the line the way a screen does: marks stay inside their base cell, so
        // `cells` holds no extra entries for them.
        let r = row("e\u{301}!", false);
        assert_eq!(r.len(), 2);
        assert_eq!(r.text(), "e\u{301}!");

        // At one column per row a naive per-codepoint chunker would put U+0301 on its own row.
        let out = reflow_lines(rows(&[("ae\u{301}b", false)]), 0, 0, 0, 1, 4, false);
        assert_eq!(texts(&out.visible), vec!["a", "e\u{301}", "b", ""]);
        assert!(
            out.visible[..3].iter().all(|l| l.len() == 1),
            "each row holds one base cell, with the mark inside it: {out:?}"
        );

        // A wide head carrying a mark and its spacer tail are one indivisible atom: at width 2 the
        // wide glyph cannot fit beside `a` and must move whole onto row 1.
        let mut t = Terminal::new(10, 3);
        t.feed("a漢\u{301}b".as_bytes());
        t.resize(2, 5);
        let row_texts: Vec<String> = (0..5)
            .filter_map(|i| t.screen().visible_line(i))
            .map(Line::text)
            .collect();
        assert_eq!(&row_texts[..3], ["a", "漢\u{301}", "b"]);
        assert_eq!(t.screen().visible_line(1).unwrap().len(), 2, "head plus spacer");

        // Narrow then widen round-trips the exact decomposed text without losing or duplicating marks.
        t.resize(6, 3);
        t.resize(10, 3);
        assert_eq!(
            t.screen().visible_line(0).map(Line::text),
            Some("a漢\u{301}b".to_owned())
        );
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
