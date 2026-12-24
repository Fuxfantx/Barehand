//! The dock's arithmetic, with no `egui` interaction in it: what fits, where a click landed, how far a
//! wheel moved, what a double-click selects.
//!
//! Everything here is a pure function of plain numbers. That is what makes the family testable headlessly
//! — a scroll clamp, a hit test and a word range all have an assertion that needs no window — and it is
//! what keeps [`crate::draw`] to the one job a frame has: ask the model, then paint what it said.
//!
//! The only numbers these functions supply themselves are the multiplicative identity and the model's own
//! published bounds. Every size they compare against arrives as an argument, from `barehand-terminal::theme` or from
//! `barehand-terminal`'s measured cell.

use bh_shterm::cell::char_width;
use bh_shterm::render::Grid;
use bh_shterm::{FlatCell, Selection};
use egui::{Pos2, Rect, Vec2};

/// The widest grid the model will honour, read from its own clamp
/// (`barehand-terminal/src/screen.rs`, which caps a child's `CSI 8 ; rows ; cols t` at `1..=4096`).
///
/// A view that offered more would leave the grid and the child disagreeing about the width, and a wrong
/// width is a corrupt screen rather than a big one.
pub const MAX_COLS: u16 = 4096;

/// The tallest grid the model will honour — the same clamp, the other axis.
pub const MAX_ROWS: u16 = 4096;

/// How many cells of each axis fit in `avail`.
///
/// Floors, never rounds: a row that is 90 % visible is a row the user cannot read, and promising it to the
/// child prints a line the pane then clips. A box smaller than one cell answers `1 × 1`, which is the
/// floor `barehand-terminal` itself uses (`barehand-terminal/src/screen.rs`), so a collapsed pane still has a
/// legal grid instead of one the model silently rewrites.
#[must_use]
pub fn grid_size(avail: Vec2, cell: Vec2) -> (u16, u16) {
    let cell_w = cell.x.max(f32::EPSILON);
    let cell_h = cell.y.max(f32::EPSILON);
    let axis = |len: f32, unit: f32, cap: u16| -> u16 {
        if len.is_nan() || len <= 0.0 {
            return 1;
        }
        // A positively infinite box is not a broken measurement, it is an unbounded one: the answer is the
        // cap the model will honour, not the floor. Only a NaN — which is what a collapsed layout or a
        // zero-divide actually produces — falls back to one cell.
        if len == f32::INFINITY {
            return cap;
        }
        let n = (len / unit).floor();
        if n >= f64::from(u16::MAX) as f32 {
            return cap;
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "bounded above by u16::MAX and below by 1.0"
        )]
        let n = n as u16;
        n.max(1).min(cap)
    };
    (
        axis(avail.x, cell_w, MAX_COLS),
        axis(avail.y, cell_h, MAX_ROWS),
    )
}

/// Clamp a requested scroll offset to what the screen can show. `max` is
/// [`bh_shterm::Screen::max_scroll`]: every row of history, and zero while the alternate buffer is up.
///
/// A negative request lands on `0` — the live prompt — rather than wrapping. That wrap is the classic
/// `usize` bug here: `0 - 1` on an unsigned row count is `usize::MAX`, which the model then clamps to the
/// *cap*, so one upward flick while already at the prompt teleports the user to the oldest line.
#[must_use]
pub fn clamp_scroll(rows: i64, max: usize) -> usize {
    if rows <= 0 {
        0
    } else {
        usize::try_from(rows).unwrap_or(max).min(max)
    }
}

/// The pane's scroll position, plus the pixels that did not add up to a whole row.
///
/// The remainder is not decoration. A trackpad delivers 5–11 px per gesture against a 16.875 px row, so a
/// rule that truncates each event independently scrolls *nothing* however fast the user flicks, and a rule
/// that rounds each one up scrolls a page for a nudge. Carrying the remainder is what a real terminal does
/// and the only version a test can pin down.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scroll {
    /// Rows of history above the pane. `0` is the live prompt.
    pub top: usize,
    /// Fractional rows carried into the next gesture.
    pub rest: f32,
}

impl Default for Scroll {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Scroll {
    /// An offset with no carried remainder.
    #[must_use]
    pub fn new(top: usize) -> Self {
        Scroll { top, rest: 0.0 }
    }

    /// Apply one scroll gesture. `delta` is the frame's pixel delta with egui's own sign: positive moves
    /// the content down, which is *up* through the history, so it increases `top`.
    #[must_use]
    pub fn tick(self, delta: f32, cell_h: f32, max: usize) -> Self {
        let exact = self.rest + delta / cell_h.max(f32::EPSILON);
        if !exact.is_finite() {
            return self;
        }
        let whole = exact.trunc();
        #[allow(
            clippy::cast_possible_truncation,
            reason = "i64 holds any row count the grid can have"
        )]
        let moved = whole as i64;
        Scroll {
            top: clamp_scroll(i64::try_from(self.top).unwrap_or(i64::MAX) + moved, max),
            rest: exact - whole,
        }
    }
}

/// Which pane row a y-coordinate is over — the row half of [`Grid::cell_at`], exposed because the drag,
/// the link hover and the "jump to this prompt" gesture all want the row alone.
#[must_use]
pub fn row_at(grid: &Grid, y: f32) -> Option<usize> {
    let rect = grid.rect();
    if !(rect.min.y..rect.max.y).contains(&y) {
        return None;
    }
    let row = (y - rect.min.y) / grid.cell.y.max(f32::EPSILON);
    if !row.is_finite() {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "floor of a non-negative fraction of a row count"
    )]
    let row = row.floor() as usize;
    Some(row.min(usize::from(grid.rows.saturating_sub(1))))
}

/// The flat cell a point over the pane selects, `None` outside it. Thin delegation so the drag code has
/// one source for "which cell" and cannot disagree with the geometry the row was painted at.
#[must_use]
pub fn cell_at(grid: &Grid, pos: Pos2) -> Option<FlatCell> {
    grid.cell_at(pos)
}

/// The first and last column (inclusive) of the word under `col`.
///
/// A terminal's word is not a text editor's. `less` prints paths with slashes and a shell prints
/// `C:\Users\x`; both are one thing the user means to copy, and both break on punctuation the way a prose
/// editor would break them. So the class is "not whitespace, not a shell separator" — `-` and `.` stay
/// inside the word, which is what makes `--force` and `main.rs` copy whole. Columns, not bytes: a wide
/// glyph is two columns and one character, and a byte offset would put the end of the run in the wrong
/// place (`barehand-terminal`'s notes; §"Grapheme clustering" is the same rule from the other side).
#[must_use]
pub fn word_range(text: &str, col: u16) -> (u16, u16) {
    let cells = columns(text);
    let chars: Vec<char> = text.chars().collect();
    // Which character owns this column: the first whose run of columns reaches past it.
    let Some(idx) = cells
        .iter()
        .position(|&(start, w)| usize::from(col) < usize::from(start) + usize::from(w))
    else {
        return (col, col);
    };
    if !is_word_char(chars.get(idx).copied().unwrap_or(' ')) {
        return (col, col);
    }
    // Walk out over the characters that are still part of the word.
    let mut lo = idx;
    while lo > 0 && is_word_char(chars.get(lo - 1).copied().unwrap_or(' ')) {
        lo -= 1;
    }
    let mut hi = idx;
    while hi + 1 < chars.len() && is_word_char(chars.get(hi + 1).copied().unwrap_or(' ')) {
        hi += 1;
    }
    let start = cells.get(lo).map_or(col, |&(c, _)| c);
    let end = cells
        .get(hi)
        .map_or(start, |&(c, w)| c.saturating_add(w).saturating_sub(1));
    (start, end)
}

/// The first and last column of a row's text, for a triple-click line selection.
#[must_use]
pub fn line_range(text: &str) -> (u16, u16) {
    let cols = text
        .chars()
        .fold(0u16, |n, c| n.saturating_add(char_width(c).max(1)));
    if cols == 0 {
        (0, 0)
    } else {
        (0, cols.saturating_sub(1))
    }
}

/// Grow a selection's head to the whole word it landed in.
#[must_use]
pub fn select_word(row_text: &str, head: FlatCell) -> Selection {
    let (a, b) = word_range(row_text, head.col);
    Selection {
        anchor: FlatCell {
            row: head.row,
            col: a,
        },
        head: FlatCell {
            row: head.row,
            col: b,
        },
    }
}

/// Whether a selection covers anything at all.
///
/// A one-cell click is a caret placement, not a selection: drawing a highlight under it makes the pane
/// look like it holds text ready to copy, when copying it would yield one character the user did not mean.
#[must_use]
pub fn is_non_empty(sel: &Selection) -> bool {
    let (r0, c0, r1, c1) = sel.bounds();
    r0 != r1 || c0 != c1
}

/// The scrollbar thumb as `(travel, length)` fractions of the track: `travel` is how far down the track
/// the thumb's top edge sits, so the live prompt (`top == 0`) puts it at the bottom — the pane is
/// bottom-anchored, and a bar that reads the other way round tells the user they are at the end when they
/// are at the prompt.
#[must_use]
pub fn thumb(top: usize, max: usize, rows: usize) -> (f32, f32) {
    let total = max.saturating_add(rows).max(1);
    #[allow(
        clippy::cast_precision_loss,
        reason = "a row count, exact far past any pane height"
    )]
    let shown = (rows.max(1) as f32 / total as f32).clamp(0.0, 1.0);
    #[allow(
        clippy::cast_precision_loss,
        reason = "a row count, exact far past any pane height"
    )]
    let travel = if max == 0 {
        0.0
    } else {
        1.0 - (top.min(max) as f32 / max as f32)
    };
    (travel, shown)
}

/// Where the thumb sits inside `track`.
#[must_use]
pub fn thumb_rect(track: Rect, top: usize, max: usize, rows: usize, width: f32) -> Rect {
    let (travel, shown) = thumb(top, max, rows);
    let h = track.height() * shown;
    let y = track.min.y + (track.height() - h) * travel;
    Rect::from_min_max(
        Pos2::new(track.max.x - width, y),
        Pos2::new(track.max.x, y + h),
    )
}

/// Each character's first column and width, so a hit test never mixes bytes with columns.
fn columns(text: &str) -> Vec<(u16, u16)> {
    let mut col = 0u16;
    text.chars()
        .map(|c| {
            let w = char_width(c).max(1);
            let at = col;
            col = col.saturating_add(w);
            (at, w)
        })
        .collect()
}

/// Whether a character belongs to a double-clicked word.
#[must_use]
fn is_word_char(c: char) -> bool {
    !c.is_whitespace()
        && !matches!(
            c,
            '/' | '\\'
                | '"'
                | '\''
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | '|'
                | ';'
                | ':'
                | ','
                | '='
                | '&'
                | '*'
                | '?'
                | '!'
                | '@'
                | '#'
                | '$'
                | '%'
                | '^'
                | '+'
                | '~'
                | '`'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> Grid {
        Grid {
            origin: Pos2::new(10.0, 20.0),
            cell: Vec2::new(8.0, 16.0),
            cols: 20,
            rows: 10,
            top_row: 5,
        }
    }

    #[test]
    fn a_box_floors_to_whole_cells_and_never_below_one() {
        let cell = Vec2::new(8.0, 16.0);
        assert_eq!(grid_size(Vec2::new(80.0, 160.0), cell), (10, 10));
        assert_eq!(
            grid_size(Vec2::new(87.0, 175.0), cell),
            (10, 10),
            "a partial cell is not a cell the child may print into"
        );
        assert_eq!(grid_size(Vec2::new(3.0, 3.0), cell), (1, 1));
        assert_eq!(grid_size(Vec2::new(0.0, 0.0), cell), (1, 1));
        assert_eq!(grid_size(Vec2::new(-50.0, 160.0), cell), (1, 10));
        assert_eq!(
            grid_size(Vec2::new(f32::NAN, 160.0), cell),
            (1, 10),
            "a NaN from a collapsed layout must not poison the grid"
        );
        assert_eq!(
            grid_size(Vec2::new(f32::INFINITY, 160.0), cell),
            (MAX_COLS, 10)
        );
    }

    #[test]
    fn an_absurd_box_clamps_to_what_the_model_will_honour() {
        let cell = Vec2::new(1.0, 1.0);
        assert_eq!(
            grid_size(Vec2::new(1.0e9, 1.0e9), cell),
            (MAX_COLS, MAX_ROWS)
        );
        // And the clamp is the model's own bound, so a resize it receives is a resize it applies.
        let mut term = bh_shterm::Terminal::new(10, 4);
        term.resize(MAX_COLS, MAX_ROWS);
        assert_eq!(
            (term.screen().cols(), term.screen().rows()),
            (MAX_COLS, MAX_ROWS)
        );
    }

    #[test]
    fn a_wheel_gesture_accumulates_instead_of_rounding_to_zero() {
        let s = Scroll::new(10);
        let a = s.tick(10.0, 16.0, 40);
        assert_eq!(a.top, 10, "10 px of a 16 px row is not a row yet");
        assert!((a.rest - 0.625).abs() < 0.001, "remainder {}", a.rest);
        let b = a.tick(10.0, 16.0, 40);
        assert_eq!(b.top, 11, "the carried 20 px crossed one row");
        assert!((b.rest - 0.25).abs() < 0.001, "remainder {}", b.rest);
        let c = b.tick(14.0, 16.0, 40);
        assert_eq!(
            c.top, 12,
            "and the leftover quarter row still counts toward the next"
        );
    }

    #[test]
    fn scroll_up_is_toward_history_and_down_is_toward_the_prompt() {
        // egui's sign: a positive delta moves the content down, i.e. the view moves up into history.
        let up = Scroll::new(0).tick(16.0, 16.0, 5);
        assert_eq!(up.top, 1);
        let back = up.tick(-16.0, 16.0, 5);
        assert_eq!(back.top, 0);
    }

    #[test]
    fn a_gesture_cannot_scroll_past_the_history_or_past_the_prompt() {
        let max = 12;
        let mut s = Scroll::new(0);
        for _ in 0..30 {
            s = s.tick(160.0, 16.0, max);
        }
        assert_eq!(s.top, max, "capped at all the history there is");
        for _ in 0..60 {
            s = s.tick(-160.0, 16.0, max);
        }
        assert_eq!(
            s.top, 0,
            "and never negative, which on usize wraps to the cap"
        );
        assert_eq!(clamp_scroll(-500, max), 0);
        assert_eq!(clamp_scroll(i64::MIN, max), 0);
        assert_eq!(clamp_scroll(i64::MAX, max), max);
    }

    #[test]
    fn an_alt_screen_has_nothing_to_scroll_into() {
        // `Screen::max_scroll()` is 0 there, so every request lands on the live screen.
        assert_eq!(clamp_scroll(-500, 0), 0);
        assert_eq!(clamp_scroll(500, 0), 0);
        assert_eq!(Scroll::new(7).tick(16.0, 16.0, 0).top, 0);
    }

    #[test]
    fn a_point_maps_to_the_row_and_flat_cell_it_is_over() {
        let g = grid();
        assert_eq!(row_at(&g, 20.0), Some(0));
        assert_eq!(row_at(&g, 35.9), Some(0));
        assert_eq!(row_at(&g, 36.0), Some(1));
        assert_eq!(row_at(&g, 179.9), Some(9));
        assert_eq!(
            row_at(&g, 180.0),
            None,
            "one pixel past the pane is not in it"
        );
        assert_eq!(row_at(&g, 0.0), None, "and above it is not either");
        assert_eq!(row_at(&g, f32::NAN), None);

        assert_eq!(
            cell_at(&g, Pos2::new(10.0 + 8.5, 20.0 + 16.0 + 1.0)),
            Some(FlatCell { row: 6, col: 1 }),
            "pane row 1 plus top_row 5 is flat row 6"
        );
        assert_eq!(cell_at(&g, Pos2::new(5.0, 25.0)), None, "left of the grid");
        assert_eq!(
            cell_at(&g, Pos2::new(10.0 + 8.0 * 19.5, 20.0)).map(|c| c.col),
            Some(19),
            "the last column, not one past it"
        );
    }

    #[test]
    fn a_double_click_selects_the_word_under_it_not_the_row() {
        assert_eq!(word_range("alpha beta", 0), (0, 4));
        assert_eq!(
            word_range("alpha beta", 4),
            (0, 4),
            "a click on the last letter still takes the word"
        );
        assert_eq!(word_range("alpha beta", 6), (6, 9));
        assert_eq!(word_range("alpha beta", 9), (6, 9));
        assert_eq!(
            word_range("alpha beta", 5),
            (5, 5),
            "the space between is nobody's word"
        );
        assert_eq!(
            word_range("a b", 2),
            (2, 2),
            "a one-letter word is one column"
        );
        assert_eq!(word_range("", 3), (3, 3), "an empty row selects nothing");
        assert_eq!(word_range("abc", 9), (9, 9), "past the end selects nothing");
        // The cases a shell user actually double-clicks.
        assert_eq!(
            word_range("git commit --amend", 11),
            (11, 17),
            "`--amend` in one piece: a hyphen is part of a flag"
        );
        assert_eq!(
            word_range("cat main.rs", 8),
            (4, 10),
            "`main.rs` in one piece"
        );
        assert_eq!(
            word_range("ls src/main.rs", 7),
            (7, 13),
            "the path breaks at the separator, so the file name comes whole"
        );
        assert_eq!(
            word_range("ls src/main.rs", 6),
            (6, 6),
            "and the slash is nobody's word"
        );
    }

    #[test]
    fn a_wide_glyph_counts_columns_not_bytes() {
        // `说` is three bytes and two columns. A byte rule would end the run at 3.
        assert_eq!(
            word_range("说 中文", 3),
            (3, 6),
            "two wide glyphs = four columns"
        );
        assert_eq!(word_range("说 中文", 0), (0, 1));
        assert_eq!(word_range("说 中文", 2), (2, 2), "the space between them");
        assert_eq!(line_range("说 中文"), (0, 6));
        assert_eq!(line_range(""), (0, 0));
        assert_eq!(
            line_range("abc"),
            (0, 2),
            "the last column, not one past it"
        );
    }

    #[test]
    fn a_single_cell_click_is_not_a_selection() {
        assert!(!is_non_empty(&Selection::point(3, 4)));
        assert!(is_non_empty(&Selection {
            anchor: FlatCell { row: 3, col: 4 },
            head: FlatCell { row: 3, col: 5 },
        }));
        assert!(
            is_non_empty(&Selection {
                anchor: FlatCell { row: 4, col: 9 },
                head: FlatCell { row: 3, col: 0 },
            }),
            "a backwards drag is a selection the moment it spans a cell"
        );
        assert_eq!(
            select_word("alpha beta", FlatCell { row: 2, col: 7 }).bounds(),
            (2, 6, 2, 9),
            "the word keeps the row it was found on"
        );
    }

    #[test]
    fn the_thumb_sits_at_the_bottom_at_the_prompt() {
        // 10 rows shown, 90 rows of history.
        let (travel, len) = thumb(0, 90, 10);
        assert!((len - 0.1).abs() < 0.001, "length {len}");
        assert!(
            (travel - 1.0).abs() < 0.001,
            "at the live prompt the thumb is at the bottom"
        );
        let (top, _) = thumb(90, 90, 10);
        assert!(top.abs() < 0.001, "at the oldest row it is at the top");
        let (mid, _) = thumb(45, 90, 10);
        assert!((mid - 0.5).abs() < 0.001, "halfway {mid}");
        let (none, full) = thumb(0, 0, 10);
        assert_eq!(
            (none, full),
            (0.0, 1.0),
            "with no history the thumb fills the track"
        );
    }

    #[test]
    fn a_thumb_stays_inside_its_track() {
        let track = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(6.0, 100.0));
        for top in [0usize, 1, 45, 89, 90] {
            let r = thumb_rect(track, top, 90, 10, 6.0);
            assert!(r.min.y >= track.min.y - 0.01, "top {top} -> {r:?}");
            assert!(r.max.y <= track.max.y + 0.01, "top {top} -> {r:?}");
            assert!(r.height() > 0.0, "top {top} produced a zero-height thumb");
            assert!(r.height() <= track.height() + 0.01);
        }
        assert_eq!(thumb_rect(track, 0, 0, 10, 6.0), track);
    }
}
