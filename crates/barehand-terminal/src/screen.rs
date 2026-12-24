//! The screen model: the grid, its two buffers, the scrollback ring, and the state a VT stream drives.
//!
//! Read [`crate::parser`] for how bytes arrive; this module is what they land on. Four invariants hold
//! here, and the tests in this file are the enforcement:
//!
//! 1. **The visible buffer always holds exactly `rows` lines**, each with at most `cols` cells. Every
//!    writer, eraser and scroller upholds it, so a renderer may walk rows 0..rows without asking.
//! 2. **Nothing grows without a bound.** A line's cells are capped by `cols`, history by
//!    [`Screen::scrollback_cap`], links by [`MAX_LINKS`], the reply queue by [`MAX_REPLY`], events by
//!    [`MAX_EVENTS`], and a pending OSC string by [`crate::parser::MAX_OSC`]. Overrun is *counted and
//!    dropped*, never allocated: the writer of these bytes is somebody else's process, and `yes`,
//!    `for i in $(seq 1 100000); do printf '\e]0;x\a'; done` and a 1 MiB run of `ESC [ 6 n` all have to
//!    cost the app a constant rather than its working set.
//! 3. **Any mutation bumps [`Screen::generation`] and nothing lowers it.** The counter is the dock's
//!    repaint gate — an idle terminal must cost zero CPU — so a missed bump is a frozen pane and a
//!    decrement is a torn frame. It saturates
//!    instead of wrapping, so "greater than last time" is always the right test.
//! 4. **Two buffers, one implementation.** Primary and alternate are the same [`Buffer`], which is what
//!    makes `CSI ? 47`, `?1047` and `?1049` three parameterisations of one switch instead of three
//!    places a `wrapped` flag can be forgotten.

use std::collections::{HashMap, VecDeque};

use crate::cell::{Attrs, BLANK, Cell, Run, SPACER, char_width, flag};
use crate::reflow;

/// Hard ceiling on the scrollback the shell may request, however large its configured cap is.
///
/// 20 000 rows × 120 cells × 20 bytes ≈ 48 MB *worst case*, and a real row is far shorter because
/// untouched columns are not materialised (see [`Line`]). The input side of the pipe is capped at 1 MiB
/// by `barehand-terminal` itself (`barehand-terminal/src/pty.rs`), so this bound is about a long-lived tab's history, not
/// about surviving one read burst.
pub const MAX_SCROLLBACK_CAP: usize = 20_000;

/// Default history depth: enough for a full build log, small enough that a dozen tabs do not notice.
pub const DEFAULT_SCROLLBACK: usize = 2_000;

/// Ceiling on live OSC-8 links. Past it a new link degrades to plain text and is counted, rather than a
/// table growing under a program that opens one per line of a `grep -r` over 500 files.
pub const MAX_LINKS: usize = 1_024;

/// Bytes of terminal *answers* held for the shell to write back to the child. See [`Screen::take_reply`].
pub const MAX_REPLY: usize = 4_096;

/// Pending [`TermEvent`]s. A shell draining once per frame absorbs anything real; past this the stream is
/// abusive and the newest events are counted and dropped.
pub const MAX_EVENTS: usize = 256;

/// `DECSCUSR` pointer shapes. `CSI q` asks for one of these; a TUI that requested a bar and got a block
/// is lying to the person using it about where the caret is.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CursorShape {
    /// Steady block.
    #[default]
    Block,
    /// Blinking block.
    BlinkBlock,
    /// Steady vertical bar.
    Bar,
    /// Blinking vertical bar.
    BlinkBar,
    /// Steady underline.
    Underline,
    /// Blinking underline.
    BlinkUnderline,
}

impl CursorShape {
    /// From the `CSI Pn q` parameter; anything else keeps the current shape (`None`), which is what
    /// xterm does with an out-of-range request.
    #[must_use]
    pub const fn from_sgr(n: u16) -> Option<Self> {
        match n {
            1 => Some(Self::Block),
            2 => Some(Self::BlinkBlock),
            3 => Some(Self::Bar),
            4 => Some(Self::BlinkBar),
            5 => Some(Self::Underline),
            6 => Some(Self::BlinkUnderline),
            _ => None,
        }
    }

    /// Whether the program asked for the caret to blink.
    #[must_use]
    pub const fn blinks(self) -> bool {
        matches!(
            self,
            Self::BlinkBlock | Self::BlinkBar | Self::BlinkUnderline
        )
    }
}

/// A saved cursor: position, wrap state and rendition — what `DECSC` is defined to store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedCursor {
    /// Row inside the buffer.
    pub row: u16,
    /// Column inside the buffer.
    pub col: u16,
    /// Deferred-wrap flag, so `DECRC` resumes mid-wrap rather than one column late.
    pub wrap_pending: bool,
    /// The rendition in force.
    pub attrs: Attrs,
}

/// Where the cursor is, what it writes with, and how it is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    /// 0-based row in the visible screen.
    pub row: u16,
    /// 0-based column. It never equals `cols`: a write in the last column sets
    /// [`Cursor::wrap_pending`] instead, which is what makes `BS` and a redraw-in-place work.
    pub col: u16,
    /// The next printable character wraps before it is drawn. Cleared by any cursor movement, by `CR`,
    /// by `LF`, and by erasing to end of line.
    pub wrap_pending: bool,
    /// The pen: the rendition the next written character gets.
    pub attrs: Attrs,
    /// Whether the caret is drawn (`DECTCEM`, `CSI ? 25 h/l`).
    pub visible: bool,
    /// `CSI q` shape.
    pub shape: CursorShape,
}

impl Cursor {
    fn home() -> Self {
        Cursor {
            row: 0,
            col: 0,
            wrap_pending: false,
            attrs: Attrs::DEFAULT,
            visible: true,
            shape: CursorShape::default(),
        }
    }

    fn save(self) -> SavedCursor {
        SavedCursor {
            row: self.row,
            col: self.col,
            wrap_pending: self.wrap_pending,
            attrs: self.attrs,
        }
    }
}

/// One physical row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// The cells actually written, from column 0. Columns past the end are blanks with the default
    /// rendition — the reason a screen padded with spaces costs nothing. An eraser with a coloured pen
    /// *does* materialise the tail, because those columns then are not the screen background.
    pub cells: Vec<Cell>,
    /// Set when this row continues onto the next one. This flag is what makes re-wrapping on resize
    /// possible at all, and it travels with the row into the history so a resize does not tear a logical
    /// line in half.
    pub wrapped: bool,
}

impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}

impl Line {
    /// An empty row: no materialised cells, not a continuation.
    #[must_use]
    pub fn new() -> Self {
        Line {
            cells: Vec::new(),
            wrapped: false,
        }
    }

    /// A row of `cols` blanks in rendition `attrs`. A default-pen fill collapses to [`Line::new`], which
    /// is what keeps a cleared screen at zero allocated cells.
    #[must_use]
    pub fn filled(cols: u16, attrs: Attrs) -> Self {
        if attrs == Attrs::DEFAULT {
            return Self::new();
        }
        Line {
            cells: vec![Cell::blank_with(attrs); usize::from(cols)],
            wrapped: false,
        }
    }

    /// Length in cells, including trailing blanks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// Whether nothing at all is materialised.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Grow or shrink the materialised cells to `len`. Callers clamp `len` against the screen width, so
    /// this is the only place a row's length changes and the bound is auditable from one site.
    pub fn resize_cells(&mut self, len: usize) {
        if self.cells.len() < len {
            self.cells.resize(len, BLANK);
        } else {
            self.cells.truncate(len);
        }
    }

    /// The cell at `i`, or the implicit blank beyond the materialised prefix.
    #[must_use]
    pub fn cell(&self, i: usize) -> Cell {
        self.cells.get(i).copied().unwrap_or(BLANK)
    }

    /// Overwrite `from..to` with `cell`, growing the row as needed.
    pub fn fill(&mut self, from: usize, to: usize, cell: Cell) {
        if to <= from {
            return;
        }
        if self.cells.len() < to {
            self.cells.resize(to, BLANK);
        }
        for slot in self.cells.iter_mut().skip(from).take(to - from) {
            *slot = cell;
        }
    }

    /// Erase `from..to` in rendition `attrs`, collapsing the tail when the result is plain blanks so a
    /// cleared row stays cheap.
    pub fn erase(&mut self, from: usize, to: usize, attrs: Attrs) {
        if to <= from {
            return;
        }
        self.fill(from, to, Cell::blank_with(attrs));
        if attrs == Attrs::DEFAULT {
            // Everything from `from` on is now a default blank: drop it, and keep the row's real width.
            self.cells.truncate(from);
        }
    }

    /// Selective erase (`DECSEL`): blank every cell that is not `PROTECTED`, keeping columns intact.
    pub fn erase_selective(&mut self, attrs: Attrs) {
        for cell in &mut self.cells {
            if !cell.attrs.has(flag::PROTECTED) {
                *cell = Cell::blank_with(attrs);
            }
        }
    }

    /// Append one glyph, keeping a wide glyph's zero-width tail attached to it.
    ///
    /// For a caller rebuilding a row outside a VT stream — the reflow tests, and a shell that wants the
    /// command log drawn with terminal colours. It moves no cursor and bumps no generation, because the
    /// caller is constructing a row, not writing to a live screen.
    pub fn push_char(&mut self, c: char, attrs: Attrs) {
        self.cells.push(Cell::new(c, attrs));
        if char_width(c) == 2 {
            self.cells.push(Cell { ch: SPACER, attrs });
        }
    }

    /// Drop the cells past `cols`. A row clipped this way may end on a wide glyph whose tail fell
    /// outside; the head stays and paints, which is the same choice xterm makes when a pane narrows.
    pub fn clip_to(&mut self, cols: u16) {
        let n = usize::from(cols);
        if self.cells.len() > n {
            self.cells.truncate(n);
        }
    }

    /// The row's text and style runs, *appended* to the caller's buffers.
    ///
    /// The runs are derived rather than stored, on purpose: a stored run list would have to be patched by
    /// every wide-character write, eraser, `ICH`/`DCH` and re-wrap, and the first one a later edit
    /// forgets paints the row in the wrong colour forever. Derivation cannot desync, and its cost is one
    /// linear scan over ≤ `cols` cells for a row the renderer has to walk anyway.
    ///
    /// `start_col` lets a caller concatenate the physical rows of one *logical* line and still get
    /// correct columns and byte offsets, which is exactly what a re-wrapped row needs.
    pub fn row_runs(&self, start_col: u16, text: &mut String, runs: &mut Vec<Run>) {
        // `text` may already hold earlier rows of one logical line; `at` is where this row's bytes begin.
        let at = text.len();
        let mut runs_here = sections(&self.cells, start_col, at);
        // The row is encoded into a buffer and appended in one go. One `push_str` per character makes the
        // standard library re-check the length of the whole string each time, which turns building a whole
        // pane into quadratic work in the longest row.
        let mut buf: Vec<u8> = Vec::with_capacity(self.cells.len().saturating_mul(2));
        for cell in &self.cells {
            if !cell.is_spacer() {
                buf.extend_from_slice(cell.ch.encode_utf8(&mut [0u8; 4]).as_bytes());
            }
        }
        // A replacement character (a torn UTF-8 sequence, see `parser`) is three bytes where its neighbours
        // are one, so the runs' offsets past it need widening. A well-formed row skips this entirely.
        if !buf.is_ascii() && buf.contains(&0xED) {
            for run in &mut runs_here {
                let end = run.bytes.end.saturating_sub(at).min(buf.len());
                let start = run.bytes.start.saturating_sub(at).min(end);
                let start = at.saturating_add(decode_len(&buf[..start]));
                let end = at.saturating_add(decode_len(&buf[..end]));
                run.bytes = start..end;
            }
        }
        text.push_str(&String::from_utf8_lossy(&buf));
        runs.append(&mut runs_here);
    }

    /// The row's visible text with trailing blanks removed. The selection and test path.
    #[must_use]
    pub fn text(&self) -> String {
        let mut s = String::with_capacity(self.cells.len());
        for cell in &self.cells {
            if !cell.is_spacer() {
                s.push(cell.ch);
            }
        }
        while s.ends_with(' ') {
            s.pop();
        }
        s
    }

    /// Whether the row paints nothing and continues nowhere.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        !self.wrapped && self.cells.iter().all(|c| c.is_blank())
    }
}

/// The style runs of `cells`, with columns counted from `start_col` and byte offsets from `at` — the
/// position where the row's text begins inside the caller's string.
///
/// Runs are derived rather than stored: a stored run list would have to be patched by every wide
/// character write, eraser, `ICH`/`DCH` and re-wrap, and the first one a later edit forgets paints the
/// row in the wrong colour forever. Derivation cannot desync.
fn sections(cells: &[Cell], start_col: u16, at: usize) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    let mut text_at = at;
    let mut col = start_col;
    let mut open: Option<Run> = None;
    for cell in cells {
        if cell.is_spacer() {
            // Tail of a wide glyph: its head already counted the column, and it adds no text.
            continue;
        }
        if !open.as_ref().is_some_and(|r| r.attrs == cell.attrs) {
            if let Some(done) = open.take() {
                runs.push(done);
            }
            open = Some(Run {
                attrs: cell.attrs,
                bytes: text_at..text_at,
                col,
                columns: 0,
            });
        }
        if let Some(r) = open.as_mut() {
            text_at = text_at.saturating_add(cell.ch.len_utf8());
            r.bytes = r.bytes.start..text_at;
            r.columns = r.columns.saturating_add(cell.columns().max(1));
        }
        col = col.saturating_add(cell.columns().max(1));
    }
    if let Some(done) = open.take() {
        runs.push(done);
    }
    runs
}

/// The length the bytes decode to once malformed sequences have become `U+FFFD`: three bytes for each
/// byte a decoder cannot use. A well-formed slice answers its own length, so the cost is a scan only of
/// rows that hold a replacement.
fn decode_len(bytes: &[u8]) -> usize {
    let mut len = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let width = match bytes.get(i) {
            Some(0xC2..=0xDF) => 2,
            Some(0xE0..=0xEF) => 3,
            Some(0xF0..=0xF4) => 4,
            _ => 1,
        };
        let valid = width > 1 && std::str::from_utf8(bytes.get(i..i.saturating_add(width)).unwrap_or(&[])).is_ok();
        if valid {
            len = len.saturating_add(width);
            i = i.saturating_add(width);
        } else {
            len = len.saturating_add('�'.len_utf8());
            i += 1;
        }
    }
    len
}

/// A hyperlink target from `OSC 8`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// The URL, decoded from the OSC string's bytes once, at commit.
    pub url: String,
    /// The optional `id=` parameter. Cells carry the slot; the id is how a shell groups the separated
    /// regions of one link, which is what `man` and `ls --hyperlink=always` emit.
    pub id: Option<String>,
}

/// Mouse-report modes, kept as parsed bits so the shell can tell click from drag from any-motion without
/// replaying the stream. Parsing without acting is the contract.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct MouseModes {
    /// `1000` — X11 click (press and release).
    pub click: bool,
    /// `1002` — button-event (drag) tracking.
    pub drag: bool,
    /// `1003` — any-event tracking.
    pub any: bool,
    /// `9` — X10 (press only, no release, no motion).
    pub x10: bool,
    /// `1005` — UTF-8 extended coordinates.
    pub utf8: bool,
    /// `1006` — SGR coordinates.
    pub sgr: bool,
    /// `1015` — urxvt coordinates.
    pub urxvt: bool,
    /// `1016` — SGR coordinates in pixels.
    pub pixels: bool,
    /// `2027` — report whole words in the 1006 encoding.
    pub word: bool,
}

impl MouseModes {
    /// Whether any tracking is on. The dock reads this to decide whether the pointer belongs to the
    /// terminal or to its own selection — the single most user-visible consequence of mouse modes.
    #[must_use]
    pub fn any_active(self) -> bool {
        self.click || self.drag || self.any || self.x10
    }

    /// Whether reports would use an extended coordinate encoding rather than legacy `ESC [ C r x`.
    #[must_use]
    pub fn sgr_encoding(self) -> bool {
        self.sgr || self.utf8 || self.urxvt || self.pixels
    }
}

/// What the stream asked of the *shell*, as distinct from what it changed on the grid.
///
/// Every variant exists because swallowing the request is a bug with a symptom: a bell that never rings,
/// a clipboard the program believes it set, a mouse the dock keeps eating, a resize the program thinks it
/// performed. Nothing here is acted on inside this crate — reporting is the whole job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TermEvent {
    /// `OSC 0`/`1`/`2` — the title changed; read it back with [`Screen::title`].
    Title,
    /// `OSC 52` — a clipboard request. Reported, never performed: whether somebody else's process may
    /// touch the user's clipboard is the app's policy, not the stream's.
    Clipboard {
        /// The selection slot (`p`/`s` = clipboard, `c`/`0`.. = X11 cut buffers), if the sender named one.
        credential: Option<char>,
        /// Decoded contents. `None` means an empty payload, which in the OSC 52 grammar is a *request to
        /// the terminal to send* its clipboard — a read, not a write.
        contents: Option<String>,
    },
    /// Any `h`/`l`, private or ANSI: the raw truth, so a shell can log or act on a mode this crate does
    /// not model without re-parsing bytes.
    Mode {
        /// `?`-prefixed (DEC private) rather than an ANSI mode.
        private: bool,
        /// The mode number as sent.
        mode: u16,
        /// Set (`h`) or reset (`l`).
        on: bool,
    },
    /// The mouse modes after the change, aggregated so a caller need not replay the log.
    Mouse(MouseModes),
    /// `CSI ? 2004`: the shell must wrap pasted text in `ESC [ 200 ~` … `ESC [ 201 ~`.
    BracketedPaste(bool),
    /// `CSI ? 25 h/l` (`DECTCEM`).
    CursorVisibility(bool),
    /// The primary or alternate buffer became visible.
    AltScreen(bool),
    /// `CSI 8 ; rows ; cols t` — the child asked for a different size. Reported, not applied: the dock's
    /// height belongs to the person dragging it, and obeying silently would fight their layout. The shell
    /// forwards this to `barehand-terminal`'s `Pty::resize`, which calls [`Screen::resize`] back.
    ResizeRequest {
        /// Requested rows.
        rows: u16,
        /// Requested columns.
        cols: u16,
    },
    /// `BEL`. Also counted in [`Screen::bells`]; this is the edge that should flash the taskbar.
    Bell,
    /// A sequence this crate recognised and deliberately does not implement (`sixel`, `kitty`, DECSCA
    /// classes, …), with the byte count it consumed. A capability gap should be visible in a status line.
    Unsupported(&'static str),
}

/// A row/column pair in flat space: history rows first, then the visible screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlatCell {
    /// Row counting the scrollback first, so `0` is the oldest retained line.
    pub row: usize,
    /// Column within that row.
    pub col: u16,
}

/// A rectangular selection in flat space.
///
/// Data, not a widget: the dock owns the pointer and the drag, converts pixels to a cell with
/// [`crate::render::Rendered::cell_at`], and hands rows/cols back here. That is also what makes a
/// selection extractable headlessly, so the CLI verifier can assert one without a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    /// Where the drag began.
    pub anchor: FlatCell,
    /// Where it ended. May precede the anchor.
    pub head: FlatCell,
}

impl Selection {
    /// A one-cell selection.
    #[must_use]
    pub fn point(row: usize, col: u16) -> Self {
        Selection {
            anchor: FlatCell { row, col },
            head: FlatCell { row, col },
        }
    }

    /// The selection in reading order: `(first_row, first_col, last_row, last_col)`.
    #[must_use]
    pub fn bounds(&self) -> (usize, u16, usize, u16) {
        let (a, b) = (&self.anchor, &self.head);
        if a.row < b.row || (a.row == b.row && a.col <= b.col) {
            (a.row, a.col, b.row, b.col)
        } else {
            (b.row, b.col, a.row, a.col)
        }
    }
}

/// One text buffer: a grid plus the state that belongs to a *screen* rather than to the terminal.
#[derive(Clone, Debug)]
pub(crate) struct Buffer {
    /// Always exactly `rows` lines.
    lines: VecDeque<Line>,
    cursor: Cursor,
    /// `DECSC` slot. Kept apart from the alt-screen slot because `tput smcup` (1049) must not clobber the
    /// cursor a program saved with `ESC 7`; the failure is the shell's caret landing on row 0 when `vim`
    /// exits.
    saved: Option<SavedCursor>,
    /// The scroll region, inclusive.
    top: u16,
    bottom: u16,
    /// Tab stops, one flag per column.
    tabs: Vec<bool>,
    /// Whether a program set at least one stop, which decides whether a resize regenerates the default
    /// 8-column pattern or preserves what was asked for.
    tabs_custom: bool,
    /// `DECAWM`.
    autowrap: bool,
    /// `DECOM`: cursor addressing relative to the scroll region.
    origin: bool,
}

impl Buffer {
    fn new(cols: u16, rows: u16) -> Self {
        Buffer {
            lines: (0..usize::from(rows)).map(|_| Line::new()).collect(),
            cursor: Cursor::home(),
            saved: None,
            top: 0,
            bottom: rows.saturating_sub(1),
            tabs: default_tabs(cols),
            tabs_custom: false,
            autowrap: true,
            origin: false,
        }
    }

    /// Re-assert row count, region and cursor bounds after the geometry changed. Content-preserving:
    /// [`crate::reflow`] decides what the rows *are*; this only makes the shape legal.
    fn fit(&mut self, cols: u16, rows: u16) {
        while self.lines.len() > usize::from(rows) {
            let _ = self.lines.pop_back();
        }
        while self.lines.len() < usize::from(rows) {
            self.lines.push_back(Line::new());
        }
        for l in &mut self.lines {
            if l.cells.len() > usize::from(cols) {
                l.resize_cells(usize::from(cols));
            }
        }
        self.top = self.top.min(rows.saturating_sub(1));
        self.bottom = self.bottom.min(rows.saturating_sub(1)).max(self.top);
        self.cursor.row = self.cursor.row.min(rows.saturating_sub(1));
        self.cursor.col = self.cursor.col.min(cols.saturating_sub(1));
        self.set_tabs_len(usize::from(cols));
    }

    fn set_tabs_len(&mut self, cols: usize) {
        if self.tabs_custom {
            self.tabs.resize(cols, false);
            // A custom map with no stop left ahead of the cursor would make `HT` a no-op; fall back to
            // the default pattern rather than ship a terminal that cannot tab.
            if !self.tabs.iter().any(|&t| t) {
                self.tabs = default_tabs(cols as u16);
                self.tabs_custom = false;
            }
        } else {
            self.tabs = default_tabs(cols as u16);
        }
    }
}

/// The 8-column pattern. Stops sit at columns 8, 16, … (index 7, 15, …) and never at index 0, so `HT`
/// from the left margin always moves.
fn default_tabs(cols: u16) -> Vec<bool> {
    (0..usize::from(cols.max(1))).map(|i| i % 8 == 7).collect()
}

/// The screen: geometry, both buffers, history, hyperlinks, and the three outputs the shell drains.
#[derive(Clone, Debug)]
pub struct Screen {
    cols: u16,
    rows: u16,
    primary: Buffer,
    alternate: Buffer,
    on_alt: bool,
    scrollback: VecDeque<Line>,
    scrollback_cap: usize,
    dropped_lines: u64,
    links: Vec<Link>,
    link_index: HashMap<(String, Option<String>), u16>,
    title: Option<String>,
    icon_name: Option<String>,
    /// The last `OSC 7` path, for a dock that shows where the shell is.
    cwd: Option<String>,
    /// Rows of history scrolled into view above the pane. See [`Screen::scroll_top`].
    scroll_top: usize,
    generation: u64,
    bells: u64,
    ignored: u64,
    reply: Vec<u8>,
    dropped_replies: u64,
    events: Vec<TermEvent>,
    dropped_events: u64,
    mouse: MouseModes,
    bracketed_paste: bool,
    /// `ANSI 20` (LNM): line feed also returns the carriage.
    line_feed_newline: bool,
    /// `ANSI 4` (IRM): writes shift right instead of overwriting.
    insert_mode: bool,
    /// `CSI ? 2026`: a program batching its repaint. Reported, never honoured by withholding a bump.
    syncing: bool,
    /// `DECCKM` (`CSI ? 1`): arrow keys send `ESC O A` rather than `ESC [ A`. Input-side, so the shell
    /// needs it to encode keys, and this crate is the only thing that knows the mode was asked for.
    app_cursor_keys: bool,
    /// `ESC =` / `ESC >` alternate keypad mode.
    app_keypad: bool,
    /// The primary cursor saved on entering the alternate screen (mode 1049 / 1048).
    saved_alt_screen: Option<SavedCursor>,
    /// The last graphic character, for `REP` (`CSI Pn b`).
    last_char: Option<char>,
    /// Rows pushed into history in total.
    scrolled: u64,
    /// `ESC (`/`ESC )` charset designations, recorded so a program that selects an alternate charset is
    /// at least observable. Index 0 = G0, 1 = G1.
    charsets: [Option<char>; 2],
    /// The charset currently used for GL (0 = G0, 1 = G1) after `ESC`/`SO`/`SI`.
    gl_is_g1: bool,
}

impl Default for Screen {
    fn default() -> Self {
        Self::new(80, 24)
    }
}

impl Screen {
    /// A fresh screen: `cols`×`rows`, empty history, autowrap and cursor on, default tab stops.
    ///
    /// A zero dimension is clamped to 1 rather than rejected: the dock can legitimately hand over a
    /// degenerate size while a pane is being collapsed, and a screen that refuses to shrink then renders
    /// a buffer wider than its pane.
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Screen {
            cols,
            rows,
            primary: Buffer::new(cols, rows),
            alternate: Buffer::new(cols, rows),
            on_alt: false,
            scrollback: VecDeque::new(),
            scrollback_cap: DEFAULT_SCROLLBACK,
            dropped_lines: 0,
            links: Vec::new(),
            link_index: HashMap::new(),
            title: None,
            icon_name: None,
            cwd: None,
            scroll_top: 0,
            generation: 0,
            bells: 0,
            ignored: 0,
            reply: Vec::new(),
            dropped_replies: 0,
            events: Vec::new(),
            dropped_events: 0,
            mouse: MouseModes::default(),
            bracketed_paste: false,
            line_feed_newline: false,
            insert_mode: false,
            syncing: false,
            app_cursor_keys: false,
            app_keypad: false,
            saved_alt_screen: None,
            last_char: None,
            scrolled: 0,
            charsets: [None, None],
            gl_is_g1: false,
        }
    }

    // ---- geometry ----------------------------------------------------------------------

    /// Grid width in columns.
    #[must_use]
    pub fn cols(&self) -> u16 {
        self.cols
    }

    /// Grid height in rows.
    #[must_use]
    pub fn rows(&self) -> u16 {
        self.rows
    }

    /// Resize with reflow: logical lines (rows joined by [`Line::wrapped`]) are re-wrapped into the new
    /// width, so nothing is lost, duplicated or torn. See [`crate::reflow`].
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        reflow::reflow(self, cols, rows);
        self.touch();
    }

    /// Apply a new geometry to the fields, then re-fit both buffers. Called by [`crate::reflow`] once it
    /// has rebuilt the primary's rows.
    pub(crate) fn set_geometry(&mut self, cols: u16, rows: u16) {
        self.cols = cols.max(1);
        self.rows = rows.max(1);
    }

    /// Re-assert every derived bound after a resize wrote new contents: row counts, cell widths, the
    /// scroll region, the cursor, and the tab-stop table.
    pub(crate) fn finish_reflow(&mut self) {
        self.primary.fit(self.cols, self.rows);
        self.alternate.fit(self.cols, self.rows);
    }

    // ---- views -------------------------------------------------------------------------

    /// The buffer currently on screen.
    #[must_use]
    pub(crate) fn cur(&self) -> &Buffer {
        if self.on_alt {
            &self.alternate
        } else {
            &self.primary
        }
    }

    /// The buffer currently on screen, mutably. Every write path ends here, which is what stops the
    /// hidden buffer being painted while it is not showing.
    pub(crate) fn cur_mut(&mut self) -> &mut Buffer {
        if self.on_alt {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    /// Whether the alternate buffer is showing (`less`, `vim`, `htop`).
    #[must_use]
    pub fn alt_screen(&self) -> bool {
        self.on_alt
    }

    /// The visible cursor.
    #[must_use]
    pub fn cursor(&self) -> Cursor {
        self.cur().cursor
    }

    /// The visible row at `i`, or `None` past the screen.
    #[must_use]
    pub fn visible_line(&self, i: usize) -> Option<&Line> {
        self.cur().lines.get(i)
    }

    /// Rows of history currently retained.
    #[must_use]
    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    /// How far above the live prompt the pane is showing, in rows.
    ///
    /// This lives on the screen rather than on the renderer so that the three things which depend on it —
    /// what is painted, whether the caret is drawn, and which row a click selects — cannot disagree, and so
    /// a headless consumer (`barehand-app`) can read the same view the dock shows.
    #[must_use]
    pub fn scroll_top(&self) -> usize {
        self.scroll_top
    }

    /// The largest valid scroll offset: all history, no more.
    #[must_use]
    pub fn max_scroll(&self) -> usize {
        if self.on_alt {
            0
        } else {
            self.scrollback.len()
        }
    }

    /// Scroll the pane, clamped to `0..=`[`Screen::max_scroll`]. `0` is the live prompt.
    pub fn set_scroll_top(&mut self, rows: usize) {
        let clamped = rows.min(self.max_scroll());
        if clamped != self.scroll_top {
            self.scroll_top = clamped;
            self.touch();
        }
    }

    /// The flat row that sits at the pane's top edge: history, minus what has been scrolled away.
    ///
    /// Bottom-anchored, because that is what "scrolled to the prompt" means — `scroll_top == 0` shows the
    /// live screen, and pulling the slider up walks backwards through history one row at a time.
    #[must_use]
    pub fn view_base(&self) -> usize {
        self.max_scroll().saturating_sub(self.scroll_top)
    }

    /// The row a pane would paint at visible index `i`, in flat coordinates.
    #[must_use]
    pub fn view_line(&self, i: usize) -> Option<&Line> {
        self.flat_line(self.view_base() + i)
    }

    /// The text a [`Selection`] covers, rows joined by `\n`.
    ///
    /// A terminal selection has one behaviour a text-editor's does not: a row the caret never reached but
    /// which was *fully* covered is copied with its trailing blanks, and the first and last rows are cut at
    /// the selection's columns. Trailing blanks on the last row are dropped, because copying a prompt
    /// should not copy the padding to the right margin.
    #[must_use]
    pub fn selected_text(&self, sel: &Selection) -> String {
        let (r0, c0, r1, c1) = sel.bounds();
        let last = self.flat_len().saturating_sub(1);
        let mut out = String::new();
        for r in r0.min(last)..=r1.min(last) {
            let Some(line) = self.flat_line(r) else {
                continue;
            };
            let from = if r == r0 { usize::from(c0) } else { 0 };
            let to = if r == r1 {
                usize::from(c1).saturating_add(1)
            } else {
                usize::from(self.cols)
            };
            let mut s = String::new();
            for i in from..to.min(usize::from(self.cols)) {
                let cell = line.cell(i);
                if !cell.is_spacer() {
                    s.push(cell.ch);
                }
            }
            // Trailing blanks go on **every** row, not just the last: the grid pads a row to the right
            // margin, and pasting a command out of a terminal should not carry that padding with it. This is
            // xterm's `trimSelection`, and it is what a person copying from the dock expects without being
            // able to name it.
            while s.ends_with(' ') {
                s.pop();
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&s);
        }
        out
    }

    /// History + screen: the row space a [`Selection`] indexes.
    #[must_use]
    pub fn flat_len(&self) -> usize {
        if self.on_alt {
            usize::from(self.rows)
        } else {
            self.scrollback.len() + usize::from(self.rows)
        }
    }

    /// The row at a flat index: history first, then the visible screen.
    #[must_use]
    pub fn flat_line(&self, i: usize) -> Option<&Line> {
        if self.on_alt {
            return self.cur().lines.get(i);
        }
        let hist = self.scrollback.len();
        if i < hist {
            self.scrollback.get(i)
        } else {
            self.cur().lines.get(i - hist)
        }
    }

    /// The flat rows that make up one *logical* line, i.e. joined by the `wrapped` flag. The shell's
    /// "copy this command's output" and "jump to the previous prompt" both want this.
    #[must_use]
    pub fn logical_rows(&self, start: usize) -> Vec<usize> {
        let mut out = vec![start];
        let mut i = start;
        while let Some(l) = self.flat_line(i) {
            if !l.wrapped {
                break;
            }
            i += 1;
            if i >= self.flat_len() {
                break;
            }
            out.push(i);
        }
        out
    }

    /// The text of the logical line beginning at flat row `start`, wrapped rows joined.
    #[must_use]
    pub fn logical_text(&self, start: usize) -> String {
        let mut s = String::new();
        for i in self.logical_rows(start) {
            if let Some(l) = self.flat_line(i) {
                s.push_str(&l.text());
            }
        }
        s
    }

    /// The scrollback cap in force.
    #[must_use]
    pub fn scrollback_cap(&self) -> usize {
        self.scrollback_cap
    }

    /// Ask for a history depth, clamped to [`MAX_SCROLLBACK_CAP`]. Shrinking trims the oldest at once.
    pub fn set_scrollback_cap(&mut self, cap: usize) {
        self.scrollback_cap = cap.min(MAX_SCROLLBACK_CAP);
        while self.scrollback.len() > self.scrollback_cap {
            let _ = self.scrollback.pop_front();
            self.dropped_lines = self.dropped_lines.saturating_add(1);
        }
        self.touch();
    }

    /// History lines discarded because the cap was reached. The dock says so rather than pretending the
    /// top of the scroll is the start of the session — the rule `barehand-terminal` follows for its byte ring
    /// (`Pty::dropped`).
    #[must_use]
    pub fn dropped_lines(&self) -> u64 {
        self.dropped_lines
    }

    /// The monotonic change counter. Compare with the last value you painted: equal means nothing moved.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// `BEL` count, for a taskbar flash that should fire once per frame rather than once per byte.
    #[must_use]
    pub fn bells(&self) -> u64 {
        self.bells
    }

    /// Bytes of sequences parsed but deliberately not implemented, counted rather than logged. `sixel`
    /// and `kitty` frames land here: a stream producing graphics we cannot draw must be visible in a
    /// status line, not silently swallowed.
    #[must_use]
    pub fn ignored_bytes(&self) -> u64 {
        self.ignored
    }

    /// Rows pushed into history since the screen was created.
    #[must_use]
    pub fn scrolled(&self) -> u64 {
        self.scrolled
    }

    /// Replies dropped because [`MAX_REPLY`] was reached.
    #[must_use]
    pub fn dropped_replies(&self) -> u64 {
        self.dropped_replies
    }

    /// Events dropped because [`MAX_EVENTS`] was reached.
    #[must_use]
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    /// The tab title from `OSC 0`/`2`, or `None` until a program sets one. `None` vs `Some("")` is kept
    /// distinct: a program clearing the name is different from no program ever having named the tab.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// The icon name from `OSC 1`. Kept even though a native dock has no favicon, so a program that sets
    /// both is not half-honoured.
    #[must_use]
    pub fn icon_name(&self) -> Option<&str> {
        self.icon_name.as_deref()
    }

    /// Mouse modes in force.
    #[must_use]
    pub fn mouse(&self) -> MouseModes {
        self.mouse
    }

    /// `CSI ? 2004`.
    #[must_use]
    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    /// `CSI ? 1` (`DECCKM`): the shell must encode arrow keys as `ESC O A`… while this is on.
    #[must_use]
    pub fn app_cursor_keys(&self) -> bool {
        self.app_cursor_keys
    }

    /// `ESC =` / `ESC >`.
    #[must_use]
    pub fn app_keypad(&self) -> bool {
        self.app_keypad
    }

    /// `ANSI 4` (IRM).
    #[must_use]
    pub fn insert_mode(&self) -> bool {
        self.insert_mode
    }

    /// `CSI ? 2026` — inside a synchronized-update batch.
    #[must_use]
    pub fn syncing(&self) -> bool {
        self.syncing
    }

    /// `DECAWM` on the visible buffer.
    #[must_use]
    pub fn autowrap(&self) -> bool {
        self.cur().autowrap
    }

    /// `DECOM` on the visible buffer.
    #[must_use]
    pub fn origin_mode(&self) -> bool {
        self.cur().origin
    }

    /// The visible scroll region as an inclusive `(top, bottom)`.
    #[must_use]
    pub fn region(&self) -> (u16, u16) {
        let b = self.cur();
        (b.top, b.bottom)
    }

    /// The charset a program designated with `ESC ( X` / `ESC ) X`, as `(G0, G1)`.
    #[must_use]
    pub fn charsets(&self) -> (Option<char>, Option<char>) {
        (self.charsets[0], self.charsets[1])
    }

    /// `SO`/`SI`: whether GL is shifted to G1. Relevant to the DEC special-graphic set: `make` and old
    /// installers draw line art with it, and the shell may want to map those codepoints itself.
    #[must_use]
    pub fn gl_is_g1(&self) -> bool {
        self.gl_is_g1
    }

    /// The hyperlink for a cell's `attrs.link` slot, or `None`.
    #[must_use]
    pub fn link(&self, slot: u16) -> Option<&Link> {
        if slot == crate::cell::NO_LINK {
            return None;
        }
        self.links.get(usize::from(slot).saturating_sub(1))
    }

    /// Live link count.
    #[must_use]
    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    // ---- drained outputs -----------------------------------------------------------------

    /// The terminal's own bytes to write back to the child: `ESC [ 6 n` answers, device-attribute
    /// enquiries, window-size reports.
    ///
    /// This queue is the reason `barehand-terminal`'s measured hang is fixable at all. With
    /// `PSEUDOCONSOLE_INHERIT_CURSOR`, conhost opens by asking the *parent* where the cursor is —
    /// `barehand-terminal/src/pty.rs` records that it emits `ESC [ 6 n` and withholds the child's first
    /// output until an answer arrives (measured: 4 bytes in, nothing out). The shell drains this queue
    /// after every `feed` and writes it to `Pty::write_bytes`; that round trip is what makes the
    /// cursor-inheriting flag usable and a terminal pane that starts at the shell's prompt instead of
    /// row 0 possible.
    #[must_use]
    pub fn take_reply(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.reply)
    }

    /// Queue an answer, dropping it past [`MAX_REPLY`] and counting the drop.
    pub(crate) fn reply(&mut self, bytes: &[u8]) {
        if self.reply.len().saturating_add(bytes.len()) > MAX_REPLY {
            self.dropped_replies = self.dropped_replies.saturating_add(1);
            return;
        }
        self.reply.extend_from_slice(bytes);
    }

    /// Drain the pending [`TermEvent`]s.
    #[must_use]
    pub fn take_events(&mut self) -> Vec<TermEvent> {
        std::mem::take(&mut self.events)
    }

    pub(crate) fn emit(&mut self, ev: TermEvent) {
        if self.events.len() >= MAX_EVENTS {
            self.dropped_events = self.dropped_events.saturating_add(1);
            return;
        }
        self.events.push(ev);
    }

    /// Count a sequence as parsed-but-unimplemented.
    pub(crate) fn ignore(&mut self, n: u64) {
        self.ignored = self.ignored.saturating_add(n);
    }

    /// Bump the change counter. Every mutation path calls this; nothing ever lowers it.
    pub(crate) fn touch(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }

    // ---- pen ---------------------------------------------------------------------------

    /// The pen (current rendition) of the visible buffer.
    #[must_use]
    pub fn pen(&self) -> Attrs {
        self.cur().cursor.attrs
    }

    /// Mutate the pen. SGR lives in the parser, so it takes `&mut self` and does the arithmetic here,
    /// where the link slot's rules are stated.
    pub(crate) fn with_pen<R>(&mut self, f: impl FnOnce(&mut Attrs) -> R) -> R {
        let attrs = &mut self.cur_mut().cursor.attrs;
        f(attrs)
    }

    /// `SGR 0` etc. must also drop the hyperlink: the standard says the rendition is reset, and a link
    /// that outlives its own `ESC ] 8 ; ; ST` underlines half the next command.
    pub(crate) fn reset_pen(&mut self) {
        self.with_pen(Attrs::reset);
    }

    // ---- writing ------------------------------------------------------------------------

    /// Write one character at the cursor, honouring autowrap, insert mode and double-width glyphs.
    ///
    /// A zero-width codepoint (a combining mark, a variation selector) is *consumed without a cell*:
    /// this crate does not cluster graphemes, and the alternative — overwriting
    /// the base glyph with the mark — corrupts text that was already correct.
    pub(crate) fn put_char(&mut self, c: char) {
        let width = char_width(c);
        if width == 0 {
            self.last_char = None;
            return;
        }
        let autowrap = self.cur().autowrap;
        let cols = usize::from(self.cols);
        if autowrap && self.cur().cursor.wrap_pending {
            self.line_feed_wrap();
        }
        // A wide glyph that does not fit in what is left wraps first rather than being cut in half.
        let col = usize::from(self.cur().cursor.col);
        if autowrap && col + usize::from(width) > cols {
            self.line_feed_wrap();
        }
        if self.insert_mode {
            self.insert_cells(usize::from(width));
        }
        let col = usize::from(self.cur().cursor.col);
        let row = usize::from(self.cur().cursor.row);
        let attrs = self.pen();
        {
            let b = self.cur_mut();
            let Some(line) = b.lines.get_mut(row) else {
                return;
            };
            let need = (col + usize::from(width)).min(cols);
            if line.cells.len() < need {
                line.resize_cells(need);
            }
            if let Some(slot) = line.cells.get_mut(col) {
                slot.ch = c;
                slot.attrs = attrs;
            }
            if width == 2
                && need > col + 1
                && let Some(tail) = line.cells.get_mut(col + 1)
            {
                tail.ch = SPACER;
                tail.attrs = attrs;
            }
        }
        // The caret stops on the last column; `wrap_pending` carries "the next character wraps", which is
        // what lets `BS` at the boundary stay put and a `\r` rewrite the whole row.
        let advanced = col + usize::from(width);
        // Hoisted: `self.cols` cannot be read while `b` holds the mutable borrow of the same `self`.
        let last_col = self.cols.saturating_sub(1);
        let b = self.cur_mut();
        if advanced >= cols {
            b.cursor.col = last_col;
            b.cursor.wrap_pending = autowrap;
        } else {
            b.cursor.col = advanced as u16;
            b.cursor.wrap_pending = false;
        }
        self.last_char = Some(c);
        self.touch();
    }

    /// Mark the current row as continuing and move to column 0 of the next, scrolling at the region
    /// bottom. The visual half of autowrap, and also what a `LF` at the bottom of the screen does.
    fn line_feed_wrap(&mut self) {
        let row = usize::from(self.cur().cursor.row);
        {
            let b = self.cur_mut();
            if let Some(l) = b.lines.get_mut(row) {
                l.wrapped = true;
            }
            b.cursor.wrap_pending = false;
        }
        self.line_feed();
        let b = self.cur_mut();
        b.cursor.col = 0;
    }

    /// `BEL`: counted, and emitted, but never *played* — ringing a bell is the shell's call, and this
    /// crate has no business touching an audio device.
    pub(crate) fn bell(&mut self) {
        self.bells = self.bells.saturating_add(1);
        self.emit(TermEvent::Bell);
        // No `touch`: an audible event does not change a single pixel, and bumping the counter here would
        // repaint the pane for free work. The counter tracks the *screen*, which is what the dock compares.
    }

    /// Carriage return: column 0, and the deferred wrap is cancelled — the reason a program can redraw a
    /// progress bar in place.
    pub(crate) fn carriage_return(&mut self) {
        let b = self.cur_mut();
        b.cursor.col = 0;
        b.cursor.wrap_pending = false;
        self.touch();
    }

    /// Backspace: one column left, never below 0. Never un-wraps: moving to the last column of the
    /// previous row is `CUB`'s job under `BS`-wrapping terminals, which xterm gates behind a runtime
    /// option this crate does not need.
    pub(crate) fn backspace(&mut self) {
        let b = self.cur_mut();
        b.cursor.col = b.cursor.col.saturating_sub(1);
        b.cursor.wrap_pending = false;
        self.touch();
    }

    /// `SO`/`SI`: shift GL between G0 and G1.
    pub(crate) fn shift_out(&mut self, on: bool) {
        self.gl_is_g1 = on;
        self.touch();
    }

    /// Line feed (`^J`): down, scrolling the region at its bottom. The column is *kept*, which is why a
    /// lone `LF` after column 40 stays at column 40, and why `CRLF` and `LF` differ.
    pub(crate) fn line_feed(&mut self) {
        self.cur_mut().cursor.wrap_pending = false;
        let (row, bottom) = {
            let b = self.cur();
            (b.cursor.row, b.bottom)
        };
        if row >= bottom {
            self.scroll_region_up(1);
        } else {
            self.cur_mut().cursor.row = row + 1;
            self.touch();
        }
        if self.line_feed_newline {
            self.carriage_return();
        }
    }

    /// Index (`IND`, `ESC D`): line feed without the carriage return.
    pub(crate) fn index(&mut self) {
        self.line_feed();
    }

    /// Reverse index (`RI`, `ESC M`): up, scrolling the region down at its top.
    pub(crate) fn reverse_index(&mut self) {
        self.cur_mut().cursor.wrap_pending = false;
        let (row, top) = {
            let b = self.cur();
            (b.cursor.row, b.top)
        };
        if row <= top {
            self.scroll_region_down(1);
        } else {
            self.cur_mut().cursor.row = row - 1;
            self.touch();
        }
    }

    /// Next line (`NEL`, `ESC E`): carriage return then line feed.
    pub(crate) fn next_line(&mut self) {
        self.carriage_return();
        self.line_feed();
    }

    /// Tab (`HT`): to the next stop strictly right of the cursor, else the last column.
    pub(crate) fn tab_forward(&mut self) {
        let cols = usize::from(self.cols);
        let start = usize::from(self.cur().cursor.col) + 1;
        let target = {
            let b = self.cur();
            (start..cols)
                .find(|&i| b.tabs.get(i).copied().unwrap_or(false))
                .unwrap_or(cols.saturating_sub(1))
        };
        let b = self.cur_mut();
        b.cursor.col = target.min(cols.saturating_sub(1)) as u16;
        b.cursor.wrap_pending = false;
        self.touch();
    }

    /// Back tab (`CBT`, `ESC [ Pn Z`): `n` stops to the left, floored at column 0.
    pub(crate) fn tab_back(&mut self, n: u16) {
        let cols = usize::from(self.cols);
        let mut cur = usize::from(self.cur().cursor.col);
        let mut left = n.max(1);
        while left > 0 && cur > 0 {
            cur -= 1;
            if self.cur().tabs.get(cur).copied().unwrap_or(false) {
                left -= 1;
            }
        }
        let b = self.cur_mut();
        b.cursor.col = cur.min(cols.saturating_sub(1)) as u16;
        b.cursor.wrap_pending = false;
        self.touch();
    }

    /// Set a tab stop at the cursor (`HTS`, `ESC H`).
    pub(crate) fn set_tab_stop(&mut self) {
        let col = usize::from(self.cur().cursor.col);
        let b = self.cur_mut();
        if let Some(slot) = b.tabs.get_mut(col) {
            *slot = true;
            b.tabs_custom = true;
        }
        self.touch();
    }

    /// `CSI Pn g` (TBC): 0 clears the stop under the caret, 3 removes every stop.
    pub(crate) fn clear_tab_stops(&mut self, n: u16) {
        match n {
            0 => {
                let col = usize::from(self.cur().cursor.col);
                let b = self.cur_mut();
                if let Some(slot) = b.tabs.get_mut(col) {
                    *slot = false;
                    b.tabs_custom = true;
                }
            }
            3 => {
                // xterm's TBC 3 removes *every* stop; it does not restore the 8-column pattern. With none
                // left, `HT` runs to the last column — a program that cleared its tabs and then tabs is
                // asking for that, and silently re-installing defaults would move its text. (A buffer that
                // ends up with no stops *after a resize* is a different case: see
                // `Buffer::set_tabs_len`, which does fall back, because a terminal that cannot tab at all
                // is broken rather than configured.)
                let len = usize::from(self.cols);
                let b = self.cur_mut();
                b.tabs = vec![false; len];
                b.tabs_custom = true;
            }
            other => {
                self.ignore(1);
                let _ = other;
            }
        }
        self.touch();
    }

    /// Form feed (`^L`): scroll a blank page in and land at the top of it. Modelled as a scroll rather
    /// than a clear so the previous page stays in history, which is what a person scrolling a dock
    /// expects from a pager.
    pub(crate) fn form_feed(&mut self) {
        let rows = usize::from(self.rows);
        for _ in 0..rows {
            self.scroll_region_up(1);
        }
        self.carriage_return();
    }

    // ---- movement ------------------------------------------------------------------------

    /// Move the cursor by a signed delta, clamped to the scroll region when `DECOM` is on and to the
    /// screen otherwise.
    ///
    /// This distinction is where a lot of emulators go wrong by treating `DECSTBM` as a cursor cage. A
    /// scroll region clips *scrolling* (which [`Screen::line_feed`] and the wrap path honour) and, with
    /// `DECOM` on, *addressing*; absolute cursor movement in a program that never asked for origin mode
    /// still reaches row 0 and the last row. `CUU 999` at the top never scrolls the screen either way.
    pub(crate) fn move_cursor(&mut self, drow: i32, dcol: i32) {
        let b = self.cur();
        let (top, bottom, cols) = (
            i32::from(if b.origin { b.top } else { 0 }),
            i32::from(if b.origin { b.bottom } else { self.rows - 1 }),
            i32::from(self.cols),
        );
        let lo = if b.origin { top } else { 0 };
        let row = {
            let r = i32::from(b.cursor.row) + drow;
            if r < lo {
                lo
            } else if r > bottom {
                bottom
            } else {
                r
            }
        };
        let col = {
            let c = i32::from(b.cursor.col) + dcol;
            if c < 0 {
                0
            } else if c > cols - 1 {
                cols - 1
            } else {
                c
            }
        };
        let b = self.cur_mut();
        b.cursor.row = row.max(0) as u16;
        b.cursor.col = col.max(0) as u16;
        b.cursor.wrap_pending = false;
        self.touch();
    }

    /// Absolute row (`VPA`, `ESC [ Pn d`), 1-based in the stream, region-relative under `DECOM`.
    pub(crate) fn set_row(&mut self, row1: u16) {
        let (top, bottom) = {
            let b = self.cur();
            if b.origin {
                (b.top, b.bottom)
            } else {
                (0, self.rows - 1)
            }
        };
        let target = if self.cur().origin {
            top.saturating_add(row1.saturating_sub(1))
        } else {
            row1.saturating_sub(1)
        };
        let max_row = self.rows.saturating_sub(1);
        let b = self.cur_mut();
        b.cursor.row = target.min(bottom).min(max_row);
        b.cursor.wrap_pending = false;
        self.touch();
    }

    /// Absolute column (`CHA`/`HPA`), 1-based in the stream.
    pub(crate) fn set_col(&mut self, col1: u16) {
        let max_col = self.cols.saturating_sub(1);
        let b = self.cur_mut();
        b.cursor.col = col1.saturating_sub(1).min(max_col);
        b.cursor.wrap_pending = false;
        self.touch();
    }

    /// `CUP` / `H`: row then column, both 1-based on the wire, both clamped.
    pub(crate) fn set_position(&mut self, row1: u16, col1: u16) {
        let (top, bottom, origin) = {
            let b = self.cur();
            (b.top, b.bottom, b.origin)
        };
        let (top, bottom) = if origin {
            (top, bottom)
        } else {
            (0, self.rows - 1)
        };
        let row = if origin {
            top.saturating_add(row1.saturating_sub(1))
        } else {
            row1.saturating_sub(1)
        };
        let (max_row, max_col) = (self.rows.saturating_sub(1), self.cols.saturating_sub(1));
        let b = self.cur_mut();
        b.cursor.row = row.min(bottom).min(max_row);
        b.cursor.col = col1.saturating_sub(1).min(max_col);
        b.cursor.wrap_pending = false;
        self.touch();
    }

    // ---- erasers --------------------------------------------------------------------------

    /// `ED` (`ESC [ Pn J`).
    pub(crate) fn erase_display(&mut self, n: u16) {
        let attrs = self.pen().bg_only();
        let rows = usize::from(self.rows);
        let (row, col) = {
            let b = self.cur();
            (usize::from(b.cursor.row), usize::from(b.cursor.col))
        };
        match n {
            0 => {
                self.erase_range(row, col, self.cols.into(), true);
                for r in (row + 1)..rows {
                    self.clear_row(r, attrs);
                }
            }
            1 => {
                for r in 0..row {
                    self.clear_row(r, attrs);
                }
                self.erase_range(row, 0, col + 1, false);
            }
            2 | 3 => {
                for r in 0..rows {
                    self.clear_row(r, attrs);
                }
                if n == 3 {
                    // `ED 3` is "clear the screen *and* the scrollback". Honouring the history half is
                    // what `clear` on macOS+xterm does; `barehand-terminal`'s log keeps its own copy, so a user who
                    // really wants it back still has the transcript. Counted, so a stray 3J is visible.
                    self.clear_scrollback();
                }
            }
            other => {
                self.ignore(1);
                let _ = other;
            }
        }
        self.touch();
    }

    /// Drop the history. Also the dock's own "clear scrollback" affordance, hence public.
    pub fn clear_scrollback(&mut self) {
        if self.scrollback.is_empty() {
            return;
        }
        self.dropped_lines = self
            .dropped_lines
            .saturating_add(self.scrollback.len() as u64);
        self.scrollback.clear();
        self.touch();
    }

    /// `EL` (`ESC [ Pn K`).
    pub(crate) fn erase_line(&mut self, n: u16) {
        let attrs = self.pen().bg_only();
        let row = usize::from(self.cur().cursor.row);
        let col = usize::from(self.cur().cursor.col);
        match n {
            0 => {
                self.erase_range(row, col, self.cols.into(), true);
                // A row cleared to the end cannot continue onto the next one.
                let b = self.cur_mut();
                if let Some(l) = b.lines.get_mut(row) {
                    l.wrapped = false;
                }
            }
            1 => self.erase_range(row, 0, col + 1, false),
            2 => {
                self.clear_row(row, attrs);
            }
            other => {
                self.ignore(1);
                let _ = other;
            }
        }
        self.touch();
    }

    /// `DECSEL` (`ESC [ ? K`): blank the unprotected cells of the cursor's row, keeping columns.
    pub(crate) fn erase_selective(&mut self) {
        let attrs = self.pen().bg_only();
        let row = usize::from(self.cur().cursor.row);
        let b = self.cur_mut();
        if let Some(l) = b.lines.get_mut(row) {
            l.erase_selective(attrs);
        }
        self.touch();
    }

    /// Erase `from..to` (or `to..end` when `to_is_min`) of one row.
    fn erase_range(&mut self, row: usize, from: usize, to: usize, to_is_min: bool) {
        let cols = usize::from(self.cols);
        let attrs = self.pen().bg_only();
        let hi = if to_is_min {
            cols.max(from)
        } else {
            to.min(cols)
        };
        let b = self.cur_mut();
        if let Some(l) = b.lines.get_mut(row) {
            l.erase(from, hi, attrs);
        }
    }

    fn clear_row(&mut self, row: usize, attrs: Attrs) {
        let cols = usize::from(self.cols);
        let b = self.cur_mut();
        if let Some(l) = b.lines.get_mut(row) {
            l.resize_cells(0);
            if attrs != Attrs::DEFAULT {
                l.fill(0, cols, Cell::blank_with(attrs));
            }
            l.wrapped = false;
        }
    }

    // ---- line and character operations ------------------------------------------------------

    /// `IL` (`ESC [ Pn L`): push blank rows in at the cursor row, dropping rows off the region bottom.
    pub(crate) fn insert_lines(&mut self, n: u16) {
        let (row, top, bottom) = {
            let b = self.cur();
            (usize::from(b.cursor.row), b.top, b.bottom)
        };
        if row < usize::from(top) || n == 0 {
            return;
        }
        let attrs = self.pen().bg_only();
        let cols = self.cols;
        let count = usize::from(n).min(usize::from(bottom).saturating_sub(row).saturating_add(1));
        {
            let b = self.cur_mut();
            for _ in 0..count {
                let last = usize::from(bottom).min(b.lines.len().saturating_sub(1));
                let _ = b.lines.remove(last);
                b.lines.insert(row, Line::filled(cols, attrs));
            }
            b.cursor.col = 0;
            b.cursor.wrap_pending = false;
        }
        self.touch();
    }

    /// `DL` (`ESC [ Pn M`).
    pub(crate) fn delete_lines(&mut self, n: u16) {
        let (row, top, bottom) = {
            let b = self.cur();
            (usize::from(b.cursor.row), b.top, b.bottom)
        };
        if row < usize::from(top) || n == 0 {
            return;
        }
        let attrs = self.pen().bg_only();
        let cols = self.cols;
        let count = usize::from(n).min(usize::from(bottom).saturating_sub(row).saturating_add(1));
        {
            let b = self.cur_mut();
            for _ in 0..count {
                let _ = b.lines.remove(row);
                let last = usize::from(bottom).min(b.lines.len());
                b.lines.insert(last, Line::filled(cols, attrs));
            }
            b.cursor.col = 0;
            b.cursor.wrap_pending = false;
        }
        self.touch();
    }

    /// `ICH` (`ESC [ Pn @`): open `n` cells at the cursor, shifting the row's tail right.
    pub(crate) fn insert_cells(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        let cols = usize::from(self.cols);
        let attrs = self.pen().bg_only();
        let b = self.cur_mut();
        let row = usize::from(b.cursor.row);
        let at = usize::from(b.cursor.col);
        let Some(l) = b.lines.get_mut(row) else {
            return;
        };
        if at >= cols {
            return;
        }
        if l.cells.len() < cols {
            l.resize_cells(cols);
        }
        l.cells
            .splice(at..at, std::iter::repeat_n(Cell::blank_with(attrs), n));
        l.resize_cells(cols);
        self.touch();
    }

    /// `DCH` (`ESC [ Pn P`): pull `n` cells out at the cursor, shifting the tail left.
    pub(crate) fn delete_cells(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        let cols = usize::from(self.cols);
        let attrs = self.pen().bg_only();
        let b = self.cur_mut();
        let row = usize::from(b.cursor.row);
        let at = usize::from(b.cursor.col);
        let Some(l) = b.lines.get_mut(row) else {
            return;
        };
        if at >= l.cells.len() {
            self.touch();
            return;
        }
        l.cells.drain(at..(at + n).min(l.cells.len()));
        if l.cells.len() < cols {
            l.cells.resize(cols, Cell::blank_with(attrs));
        }
        l.resize_cells(cols);
        self.touch();
    }

    /// `ECH` (`ESC [ Pn X`): blank `n` cells from the cursor without moving it.
    pub(crate) fn erase_cells(&mut self, n: usize) {
        let (row, at) = {
            let b = self.cur();
            (usize::from(b.cursor.row), usize::from(b.cursor.col))
        };
        let cols = usize::from(self.cols);
        let attrs = self.pen().bg_only();
        let b = self.cur_mut();
        if let Some(l) = b.lines.get_mut(row) {
            l.erase(at, (at + n).min(cols), attrs);
        }
        self.touch();
    }

    /// `REP` (`ESC [ Pn b`): repeat the last graphic character, clamped to what the width can hold.
    pub(crate) fn repeat_last(&mut self, n: u16) {
        let Some(c) = self.last_char else {
            self.ignore(1);
            return;
        };
        let w = usize::from(char_width(c).max(1));
        let cols = usize::from(self.cols);
        let room = cols.saturating_sub(1) / w;
        for _ in 0..n.min(room as u16) {
            self.put_char(c);
        }
    }

    /// `DECSTBM` (`ESC [ Pn ; Pn r`): set the scroll region and home the cursor, as the standard says.
    ///
    /// A degenerate or inverted region is ignored *whole* rather than clamped: a program that guessed
    /// `$LINES` from a stale environment would otherwise get a one-row scroll region and a screen that
    /// eats every line it prints.
    pub(crate) fn set_region(&mut self, top1: u16, bottom1: u16) {
        let rows = usize::from(self.rows);
        let top = usize::from(top1.saturating_sub(1));
        let bottom = usize::from(bottom1).saturating_sub(1);
        if top >= rows || bottom >= rows || top >= bottom {
            self.ignore(2);
            return;
        }
        let b = self.cur_mut();
        b.top = top as u16;
        b.bottom = bottom as u16;
        b.cursor.row = if b.origin { top as u16 } else { 0 };
        b.cursor.col = 0;
        b.cursor.wrap_pending = false;
        self.touch();
    }

    /// Scroll the region up `n` rows. Rows leaving **row 0 of the whole screen** go to the history;
    /// rows inside a region that starts lower are simply gone, which is what makes `DECSTBM` usable for
    /// a status line that must not pollute the scrollback.
    pub(crate) fn scroll_region_up(&mut self, n: usize) {
        let (top, bottom) = {
            let b = self.cur();
            (usize::from(b.top), usize::from(b.bottom))
        };
        let height = bottom.saturating_sub(top).saturating_add(1);
        let n = n.min(height);
        if n == 0 {
            return;
        }
        let attrs = self.pen().bg_only();
        let cols = self.cols;
        let to_history = top == 0 && !self.on_alt;
        // One borrow per step, not one for the loop: a row leaving the top goes to the history ring, which
        // is a second mutable borrow of the same `Screen`, and a loop that holds the buffer borrow across it
        // does not compile. The row the history ring evicts is reused for the blank that enters at the
        // bottom, so a scrolling terminal allocates nothing per line once the ring is full.
        let mut blank = Line::filled(cols, attrs);
        for _ in 0..n {
            let removed = {
                let b = self.cur_mut();
                let removed = b.lines.remove(top);
                let at = bottom.min(b.lines.len());
                b.lines.insert(at, std::mem::take(&mut blank));
                removed
            };
            blank = match removed {
                Some(l) if to_history => self.push_history(l),
                other => other.unwrap_or_default(),
            };
        }
        self.scrolled = self.scrolled.saturating_add(n as u64);
        self.touch();
    }

    /// Scroll the region down `n` rows (`SD`, and the `RI` at a region top). Nothing reaches history:
    /// content moves the wrong way, so there is nothing new to remember.
    pub(crate) fn scroll_region_down(&mut self, n: usize) {
        let (top, bottom) = {
            let b = self.cur();
            (usize::from(b.top), usize::from(b.bottom))
        };
        let height = bottom.saturating_sub(top).saturating_add(1);
        let n = n.min(height);
        if n == 0 {
            return;
        }
        let attrs = self.pen().bg_only();
        let cols = self.cols;
        {
            let b = self.cur_mut();
            for _ in 0..n {
                let _ = b.lines.remove(bottom);
                b.lines.insert(top, Line::filled(cols, attrs));
            }
        }
        self.touch();
    }

    /// Append a row to the history ring, evicting the oldest past the cap.
    ///
    /// The evicted row is handed back so the caller can reuse its cells: a scrolling terminal frees one row
    /// and needs one row per line, and allocating a fresh cell buffer for every line of a build log is the
    /// largest per-line cost the model has.
    fn push_history(&mut self, line: Line) -> Line {
        self.scrollback.push_back(line);
        if self.scrollback.len() > self.scrollback_cap {
            self.dropped_lines = self.dropped_lines.saturating_add(1);
            return self.scrollback.pop_front().unwrap_or_default();
        }
        Line::new()
    }

    /// The history ring, read-only, oldest first.
    ///
    /// Public because a dock painting a "tail of the previous command" strip, or the CLI verifier asserting
    /// what scrolled by, needs the rows themselves and not only the visible pane.
    #[must_use]
    pub fn history(&self) -> &VecDeque<Line> {
        &self.scrollback
    }

    /// Replace the history ring (reflow only), keeping the cap and the drop count honest.
    pub(crate) fn set_history(&mut self, lines: Vec<Line>) {
        let mut keep: VecDeque<Line> = lines.into();
        while keep.len() > self.scrollback_cap {
            let _ = keep.pop_front();
            self.dropped_lines = self.dropped_lines.saturating_add(1);
        }
        self.scrollback = keep;
    }

    /// Move the history ring out entirely (reflow builds a new one).
    pub(crate) fn take_history(&mut self) -> VecDeque<Line> {
        std::mem::take(&mut self.scrollback)
    }

    /// Replace the primary buffer's rows (reflow), leaving every other piece of state alone.
    pub(crate) fn set_primary_lines(&mut self, lines: Vec<Line>) {
        self.primary.lines = lines.into();
    }

    /// The primary buffer's rows, moved out (reflow).
    pub(crate) fn take_primary_lines(&mut self) -> VecDeque<Line> {
        std::mem::take(&mut self.primary.lines)
    }

    /// The alternate buffer's rows, moved out (reflow).
    pub(crate) fn take_alternate_lines(&mut self) -> VecDeque<Line> {
        std::mem::take(&mut self.alternate.lines)
    }

    /// Replace the alternate buffer's rows (reflow).
    pub(crate) fn set_alternate_lines(&mut self, lines: Vec<Line>) {
        self.alternate.lines = lines.into();
    }

    /// The primary buffer's cursor, by value: [`crate::reflow`] carries it across the re-wrap.
    #[must_use]
    pub(crate) fn primary_cursor(&self) -> Cursor {
        self.primary.cursor
    }

    /// Re-anchor the primary cursor after a re-wrap. `wrap_pending` is cleared by the caller: a resize
    /// that made room at the right edge means the deferred wrap no longer applies.
    pub(crate) fn set_primary_cursor(&mut self, row: u16, col: u16, wrap_pending: bool) {
        let b = &mut self.primary;
        b.cursor.row = row;
        b.cursor.col = col;
        b.cursor.wrap_pending = wrap_pending;
    }

    /// The alternate buffer's cursor, by value.
    #[must_use]
    pub(crate) fn alternate_cursor(&self) -> Cursor {
        self.alternate.cursor
    }

    /// Re-anchor the alternate cursor after a re-wrap.
    pub(crate) fn set_alternate_cursor(&mut self, row: u16, col: u16, wrap_pending: bool) {
        let b = &mut self.alternate;
        b.cursor.row = row;
        b.cursor.col = col;
        b.cursor.wrap_pending = wrap_pending;
    }

    /// Whether the primary buffer's rows may be joined on resize (`DECAWM`).
    #[must_use]
    pub(crate) fn primary_autowrap(&self) -> bool {
        self.primary.autowrap
    }

    /// The same, for the alternate buffer — a pager can turn autowrap off on its own screen.
    #[must_use]
    pub(crate) fn alternate_autowrap(&self) -> bool {
        self.alternate.autowrap
    }

    /// Count rows a resize could not keep. Kept separate from [`Screen::dropped_lines`] so a caller can
    /// tell "scrolled past the history cap" from "the pane got too small".
    pub(crate) fn note_dropped(&mut self, n: u64) {
        self.dropped_lines = self.dropped_lines.saturating_add(n);
    }

    // ---- buffer switching --------------------------------------------------------------------

    /// Save the cursor (`DECSC`, `ESC 7`).
    pub(crate) fn save_cursor(&mut self) {
        let s = self.cur().cursor.save();
        self.cur_mut().saved = Some(s);
        self.touch();
    }

    /// Restore the cursor (`DECRC`, `ESC 8`). A restore with nothing saved homes the cursor instead of
    /// doing nothing: the sequence is legal at the start of a stream and the terminal must not be stuck.
    pub(crate) fn restore_cursor(&mut self) {
        let saved = self.cur().saved;
        let max_row = (self.cur().lines.len().saturating_sub(1)) as u16;
        let max_col = self.cols.saturating_sub(1);
        let s = saved.unwrap_or(SavedCursor {
            row: 0,
            col: 0,
            wrap_pending: false,
            attrs: Attrs::DEFAULT,
        });
        let b = self.cur_mut();
        b.cursor.row = s.row.min(max_row);
        b.cursor.col = s.col.min(max_col);
        b.cursor.wrap_pending = s.wrap_pending;
        b.cursor.attrs = s.attrs;
        self.touch();
    }

    /// Enter or leave the alternate buffer.
    ///
    /// `save` selects 1049/1048 semantics (the primary cursor is parked and restored); `clear` wipes the
    /// alternate on entry, which 1049 and 1047 require and 47 forbids. Both flags in combination give all
    /// three modes, which is why there is one function and not three.
    pub(crate) fn switch_alt(&mut self, on: bool, save: bool, clear: bool) {
        if on == self.on_alt {
            // Idempotent: `1049h` twice must not save the cursor twice, or the first restore is a lie.
            return;
        }
        if on {
            if save {
                self.saved_alt_screen = Some(self.primary.cursor.save());
            }
            if clear {
                let (cols, rows) = (self.cols, self.rows);
                let attrs = self.primary.cursor.attrs;
                self.alternate = Buffer::new(cols, rows);
                self.alternate.cursor.attrs = attrs;
            }
            if let Some(s) = self.saved_alt_screen.filter(|_| !save) {
                self.alternate.cursor.row = s.row.min(self.rows.saturating_sub(1));
                self.alternate.cursor.col = s.col.min(self.cols.saturating_sub(1));
            }
            self.on_alt = true;
        } else {
            self.on_alt = false;
            if save && let Some(s) = self.saved_alt_screen.take() {
                self.primary.cursor.row = s.row.min(self.rows.saturating_sub(1));
                self.primary.cursor.col = s.col.min(self.cols.saturating_sub(1));
                self.primary.cursor.wrap_pending = s.wrap_pending;
                self.primary.cursor.attrs = s.attrs;
            }
            if clear {
                // Leaving 1047/1049 empties the alternate so the next entrant starts clean; mode 47
                // keeps its content, which is how `less` remembers where you were.
                let (cols, rows) = (self.cols, self.rows);
                self.alternate = Buffer::new(cols, rows);
            }
        }
        self.emit(TermEvent::AltScreen(on));
        self.touch();
    }

    /// Undelivered reply bytes. A shell that sees this climb across frames is not draining the queue, and a
    /// child that keeps asking is about to hit the cap — which is worth being able to notice.
    #[must_use]
    pub fn pending_reply(&self) -> usize {
        self.reply.len()
    }

    /// [`TermEvent`]s queued and not yet drained.
    #[must_use]
    pub fn pending_events(&self) -> usize {
        self.events.len()
    }

    // ---- modes -------------------------------------------------------------------------

    /// `DECAWM`.
    pub(crate) fn set_autowrap(&mut self, on: bool) {
        self.cur_mut().autowrap = on;
        if !on {
            self.cur_mut().cursor.wrap_pending = false;
        }
        self.touch();
    }

    /// `DECOM`: switching re-anchors the cursor, because the origin moved.
    pub(crate) fn set_origin(&mut self, on: bool) {
        {
            let b = self.cur_mut();
            b.origin = on;
            if on {
                let top = b.top;
                b.cursor.row = b.cursor.row.max(top);
                b.cursor.row = top;
                b.cursor.col = 0;
            } else {
                b.cursor.row = 0;
                b.cursor.col = 0;
            }
            b.cursor.wrap_pending = false;
        }
        self.touch();
    }

    /// `DECTCEM` (`CSI ? 25 h/l`).
    pub(crate) fn set_cursor_visible(&mut self, on: bool) {
        self.cur_mut().cursor.visible = on;
        self.emit(TermEvent::CursorVisibility(on));
        self.touch();
    }

    /// `DECSCUSR` (`CSI Pn q`).
    pub(crate) fn set_cursor_shape(&mut self, shape: CursorShape) {
        self.cur_mut().cursor.shape = shape;
        self.touch();
    }

    /// `ANSI 4` (IRM).
    pub(crate) fn set_insert_mode(&mut self, on: bool) {
        self.insert_mode = on;
        self.touch();
    }

    /// `ANSI 20` (LNM).
    pub(crate) fn set_line_feed_newline(&mut self, on: bool) {
        self.line_feed_newline = on;
        self.touch();
    }

    /// `CSI ? 1` (`DECCKM`) — input encoding, which the shell needs and only the parser can know.
    pub(crate) fn set_app_cursor_keys(&mut self, on: bool) {
        self.app_cursor_keys = on;
        self.touch();
    }

    /// `ESC =` / `ESC >`.
    pub(crate) fn set_app_keypad(&mut self, on: bool) {
        self.app_keypad = on;
        self.touch();
    }

    /// Set one mouse bit.
    pub(crate) fn set_mouse(&mut self, which: fn(&mut MouseModes) -> &mut bool, on: bool) {
        {
            let m = &mut self.mouse;
            *which(m) = on;
        }
        let m = self.mouse;
        self.emit(TermEvent::Mouse(m));
        self.touch();
    }

    /// `CSI ? 2004`.
    pub(crate) fn set_bracketed_paste(&mut self, on: bool) {
        self.bracketed_paste = on;
        self.emit(TermEvent::BracketedPaste(on));
        self.touch();
    }

    /// `CSI ? 2026`.
    pub(crate) fn set_syncing(&mut self, on: bool) {
        self.syncing = on;
        self.touch();
    }

    // ---- title, links, reports -------------------------------------------------------------

    /// `OSC 0` (icon+name), `OSC 2` (name), `OSC 1` (icon).
    pub(crate) fn set_title(&mut self, text: String, icon: Option<String>) {
        if let Some(i) = icon {
            self.icon_name = Some(i);
        }
        self.title = Some(text);
        self.emit(TermEvent::Title);
        // A title is chrome, not grid: the pane repaints on `take_events`, and the screen's own
        // generation must stay put so a program that relabels its tab 100×/s does not force 100 repaints.
    }

    /// `OSC 8 ; params ; url ST`. `None`/empty url closes the hyperlink region.
    pub(crate) fn set_hyperlink(&mut self, url: Option<&str>, id: Option<String>) {
        let Some(url) = url.filter(|u| !u.is_empty()) else {
            self.with_pen(|a| a.link = crate::cell::NO_LINK);
            self.touch();
            return;
        };
        // A scheme-less target is not a link. `man` and completion menus emit bare words occasionally,
        // and underlining them as a clickable URL invites a click that opens nothing.
        if !(url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("file://")
            || url.starts_with("mailto:")
            || url.starts_with("ftp://"))
        {
            self.ignore(1);
            self.with_pen(|a| a.link = crate::cell::NO_LINK);
            self.touch();
            return;
        }
        let key = (url.to_owned(), id.clone());
        if let Some(slot) = self.link_index.get(&key) {
            let slot = *slot;
            self.with_pen(|a| a.link = slot);
            self.touch();
            return;
        }
        if self.links.len() >= MAX_LINKS {
            // Past the cap the link degrades to plain text rather than the table growing. The *existing*
            // links keep working: only new targets are refused.
            self.ignore(1);
            self.with_pen(|a| a.link = crate::cell::NO_LINK);
            self.touch();
            return;
        }
        self.links.push(Link {
            url: url.to_owned(),
            id,
        });
        // Slots are 1-based so `NO_LINK` (0) can never alias a real link.
        let slot = self.links.len() as u16;
        self.link_index.insert(key, slot);
        self.with_pen(|a| a.link = slot);
        self.touch();
    }

    /// Forget every live link (RIS). Slots are invalidated along with the pen.
    fn clear_links(&mut self) {
        self.links.clear();
        self.link_index.clear();
    }

    /// `OSC 52`: report only. `data` is the raw base64 field; `None` is a *request* for the clipboard.
    pub(crate) fn clipboard_request(&mut self, credential: Option<char>, data: Option<String>) {
        self.emit(TermEvent::Clipboard {
            credential,
            contents: data,
        });
    }

    /// Answer `ESC [ 6 n` / `ESC [ ? 6 n` with `ESC [ row ; col R`, 1-based and `DECOM`-aware.
    pub(crate) fn report_cursor_position(&mut self, private: bool) {
        let b = self.cur();
        let row = if b.origin {
            b.cursor.row.saturating_sub(b.top).saturating_add(1)
        } else {
            b.cursor.row.saturating_add(1)
        };
        let col = b.cursor.col.saturating_add(1);
        let tag = if private { "?" } else { "" };
        let mut s = String::with_capacity(16);
        s.push_str("\x1b[");
        s.push_str(tag);
        s.push_str(&row.to_string());
        s.push(';');
        s.push_str(&col.to_string());
        s.push('R');
        self.reply(s.as_bytes());
    }

    /// Answer `ESC [ 5 n` — "operation performed", the only message in that query's vocabulary.
    pub(crate) fn report_ok(&mut self) {
        self.reply(b"\x1b[0n");
    }

    /// Answer a device-attributes enquiry. A stable, boring identity: programs block on this exactly the
    /// way they block on `6n`, so *some* answer must go back; claiming VT220 compatibility with the
    /// keyboard flag is the smallest reply that keeps `vim` and `less` from probing further.
    pub(crate) fn report_device_attributes(&mut self) {
        self.reply(b"\x1b[?62;1c");
    }

    /// Answer the secondary enquiry with our version as `xterm`-compatible, patch level 100.
    pub(crate) fn report_secondary_attributes(&mut self) {
        self.reply(b"\x1b[>0;100;0c");
    }

    /// Answer the tertiary enquiry. Most emulators send nothing; sending a UUID-style id would be a lie,
    /// so this crate stays silent and counts it.
    pub(crate) fn report_tertiary_attributes(&mut self) {
        self.ignore(1);
    }

    /// `CSI 18 t`: report the text area in cells, which is what a program uses to lay out a TUI when it
    /// did not get `$COLUMNS`.
    pub(crate) fn report_cell_size(&mut self) {
        let b = format!("\x1b[8;{};{}t", self.rows, self.cols);
        self.reply(b.as_bytes());
    }

    /// `CSI 14 t`: report the text area in pixels. The cell metrics are the renderer's business, so the
    /// screen answers with the *default* metrics this crate documents and the shell can override with
    /// [`Screen::report_pixel_size`].
    pub(crate) fn report_pixel_size(&mut self) {
        self.reply_pixel(
            self.cols,
            self.rows,
            crate::render::DEFAULT_CELL.0,
            crate::render::DEFAULT_CELL.1,
        );
    }

    /// The pixel form, with metrics the shell measured: `barehand-app` knows the real cell box from its font,
    /// and a program that sizes a TUI from this answer should get the truth.
    pub(crate) fn reply_pixel(&mut self, cols: u16, rows: u16, cw: f32, ch: f32) {
        let w = (f64::from(cols) * f64::from(cw)).round().min(65_535.0) as u16;
        let h = (f64::from(rows) * f64::from(ch)).round().min(65_535.0) as u16;
        let b = format!("\x1b[4;{h};{w}t");
        self.reply(b.as_bytes());
    }

    /// `CSI 13 t`: window position. A native window's position is the shell's, and guessing wrong moves
    /// nothing but confuses the asker, so the reply is the origin, which is what xterm answers when it
    /// cannot know.
    pub(crate) fn report_window_position(&mut self) {
        self.reply(b"\x1b[3;0;0t");
    }

    /// `CSI 21 t`: report the window title as an OSC. Kept because some build tools read it back to
    /// confirm their own `OSC 2` landed.
    pub(crate) fn report_title(&mut self) {
        let t = self.title.clone().unwrap_or_default();
        let b = format!("\x1b]l{t}\x07");
        self.reply(b.as_bytes());
    }

    /// `CSI 8 ; rows ; cols t`: the child asked to be resized. Reported, never applied here.
    pub(crate) fn request_resize(&mut self, rows: u16, cols: u16) {
        let rows = rows.clamp(1, 4096);
        let cols = cols.clamp(1, 4096);
        self.emit(TermEvent::ResizeRequest { rows, cols });
    }

    /// `ESC ( X` / `ESC ) X`: record a designated charset. The bytes are still decoded as UTF-8 — see
    /// the charset notes for why a single-byte DEC set is not applied to a UTF-8 pipe.
    pub(crate) fn designate_charset(&mut self, g1: bool, c: char) {
        // The slot is chosen by a `match`, not by `if g1 { 1 } else { 0 }` used as an index: both forms are
        // total, but only one of them *reads* as total to whoever audits this file for panics later.
        let slot = match g1 {
            true => self.charsets.get_mut(1),
            false => self.charsets.get_mut(0),
        };
        if let Some(s) = slot {
            *s = Some(c);
        }
        self.touch();
    }

    // ---- resets ------------------------------------------------------------------------------

    /// `RIS` (`ESC c`): full reset — grid, history, links, modes, pen, both buffers. The title survives:
    /// a program that hard-resets its own pane should not rename the tab the person is looking at.
    pub(crate) fn full_reset(&mut self) {
        let cap = self.scrollback_cap;
        let title = self.title.take();
        let icon = self.icon_name.take();
        let (cols, rows) = (self.cols, self.rows);
        let ignored = self.ignored;
        let dropped_lines = self.dropped_lines;
        let dropped_replies = self.dropped_replies;
        let dropped_events = self.dropped_events;
        let generation = self.generation;
        let bells = self.bells;
        let scrolled = self.scrolled;
        *self = Screen {
            cols,
            rows,
            scrollback_cap: cap,
            title,
            icon_name: icon,
            ignored,
            dropped_lines,
            dropped_replies,
            dropped_events,
            generation,
            bells,
            scrolled,
            ..Screen::new(cols, rows)
        };
        self.clear_links();
        self.touch();
    }

    /// `DECSTR` (`ESC [ ! p`): reset the rendition, modes and region, and home the cursor — but keep the
    /// screen and the history, which is the entire point of a *soft* reset. A program that ends a
    /// session with `reset` must not wipe what it just printed.
    pub(crate) fn soft_reset(&mut self) {
        // The *alternate* buffer keeps its own saved cursor: DECSTR resets state, and clearing a slot a
        // program may restore from would turn `reset` into a screen corruption.
        self.saved_alt_screen = None;
        let max_row = self.rows.saturating_sub(1);
        {
            let b = self.cur_mut();
            b.cursor.attrs = Attrs::DEFAULT;
            b.cursor.wrap_pending = false;
            b.top = 0;
            b.bottom = max_row;
            b.saved = None;
        }
        self.cur_mut().cursor.row = 0;
        self.cur_mut().cursor.col = 0;
        self.insert_mode = false;
        self.line_feed_newline = false;
        self.bracketed_paste = false;
        self.syncing = false;
        self.app_cursor_keys = false;
        self.mouse = MouseModes::default();
        let m = self.mouse;
        self.emit(TermEvent::Mouse(m));
        self.touch();
    }

    // ---- modes ---------------------------------------------------------------------------

    /// Apply one `h`/`l` request, private or ANSI.
    ///
    /// Every mode is **emitted** as a [`TermEvent::Mode`] before anything is decided here, so a mode this
    /// crate does not model still reaches the shell: "silently swallowed" is exactly how a mouse-tracking
    /// bug becomes invisible. The modes that change *input* encoding (`DECCKM`, bracketed paste, mouse
    /// reporting) are stored, because the shell has to encode keys and pointer events to match and the
    /// parser is the only thing that knows they were requested.
    pub(crate) fn set_mode(&mut self, private: u8, mode: u16, on: bool) {
        let dec = private == b'?';
        self.emit(TermEvent::Mode {
            private: dec,
            mode,
            on,
        });
        if dec {
            match mode {
                1 => self.set_app_cursor_keys(on),
                6 => self.set_origin(on),
                7 => self.set_autowrap(on),
                // `DECTCEM`: a TUI hides the caret while it repaints, and a dock that ignored it shows a
                // caret jumping across the screen mid-draw.
                25 => self.set_cursor_visible(on),
                // `DECCOLM` switches 80↔132 columns *and* clears the screen. Refusing is the documented
                // deviation: the pane's width belongs to the dock's layout, so honouring it would let a
                // child process resize the user's panel. Reported, never silent.
                40 => {
                    self.ignore(1);
                    self.emit(TermEvent::Unsupported("DECCOLM"));
                }
                45 | 67 | 69 | 80 | 95 | 1004 | 1034 | 1036 | 1039 | 1040 | 1042 | 2031 => {
                    self.ignore(1);
                }
                47 => self.switch_alt(on, false, false),
                // Mouse reporting: parsed, stored, reported. This crate deliberately
                // does not generate the reports themselves.
                9 => self.set_mouse(|m| &mut m.x10, on),
                1000 => self.set_mouse(|m| &mut m.click, on),
                1002 => self.set_mouse(|m| &mut m.drag, on),
                1003 => self.set_mouse(|m| &mut m.any, on),
                1005 => self.set_mouse(|m| &mut m.utf8, on),
                1006 => self.set_mouse(|m| &mut m.sgr, on),
                1015 => self.set_mouse(|m| &mut m.urxvt, on),
                1016 => self.set_mouse(|m| &mut m.pixels, on),
                2027 => self.set_mouse(|m| &mut m.word, on),
                1047 => self.switch_alt(on, false, true),
                1048 => {
                    // Save or restore the cursor without switching buffers.
                    if on {
                        let s = self.cur().cursor.save();
                        self.saved_alt_screen = Some(s);
                    } else if let Some(s) = self.saved_alt_screen.take() {
                        let max_col = self.cols.saturating_sub(1);
                        let max_row = self.rows.saturating_sub(1);
                        let b = self.cur_mut();
                        b.cursor.row = s.row.min(max_row);
                        b.cursor.col = s.col.min(max_col);
                        b.cursor.wrap_pending = s.wrap_pending;
                        b.cursor.attrs = s.attrs;
                    }
                    self.touch();
                }
                1049 => self.switch_alt(on, true, true),
                2004 => self.set_bracketed_paste(on),
                2026 => self.set_syncing(on),
                _ => self.ignore(1),
            }
        } else {
            match mode {
                4 => self.set_insert_mode(on),
                // AT&T's cursor blink; the DEC spelling is `?12` and shares this state.
                12 => self.set_cursor_blink(on),
                // `ANSI 20` (LNM): line feed implies carriage return.
                20 => self.set_line_feed_newline(on),
                25 => self.set_cursor_visible(on),
                _ => self.ignore(1),
            }
        }
    }

    /// `ANSI 12` / `CSI ? 12`: blink the caret, keeping its shape.
    fn set_cursor_blink(&mut self, on: bool) {
        let b = self.cur_mut();
        b.cursor.shape = match b.cursor.shape {
            CursorShape::Block if on => CursorShape::BlinkBlock,
            CursorShape::BlinkBlock if !on => CursorShape::Block,
            CursorShape::Bar if on => CursorShape::BlinkBar,
            CursorShape::BlinkBar if !on => CursorShape::Bar,
            CursorShape::Underline if on => CursorShape::BlinkUnderline,
            CursorShape::BlinkUnderline if !on => CursorShape::Underline,
            other => other,
        };
        self.touch();
    }

    /// `DECRQM` (`CSI Pn |`): answer a mode enquiry in the legal shape.
    ///
    /// The status digit is what a program branches on, and the point is that a program receiving *nothing*
    /// waits forever — the identical failure class as the un-answered `ESC [ 6 n` `barehand-terminal` measured. Every
    /// enquiry this crate can be asked gets a reply.
    pub(crate) fn report_mode(&mut self, mode: u16, private: u8) {
        let known = matches!(
            mode,
            1 | 4
                | 6
                | 7
                | 12
                | 20
                | 25
                | 47
                | 1000
                | 1002
                | 1003
                | 1006
                | 1047
                | 1048
                | 1049
                | 2004
                | 2026
        );
        let state = if known {
            let on = match mode {
                1 => self.app_cursor_keys,
                4 => self.insert_mode,
                6 => self.cur().origin,
                7 => self.cur().autowrap,
                25 => self.cur().cursor.visible,
                47 | 1047 | 1049 => self.on_alt,
                1000 => self.mouse.click,
                1002 => self.mouse.drag,
                1003 => self.mouse.any,
                1006 => self.mouse.sgr,
                12 => self.cur().cursor.shape.blinks(),
                2004 => self.bracketed_paste,
                2026 => self.syncing,
                _ => false,
            };
            if on { 1 } else { 2 }
        } else {
            0
        };
        let tag = if private == b'?' { "?" } else { "" };
        let s = format!("\x1b[{tag}{mode};{state}$y");
        self.reply(s.as_bytes());
        if !known {
            self.ignore(1);
        }
    }

    /// `DECALN` (`ESC # 8`): fill the grid with `E`, home the cursor, reset the region. Programs use it to
    /// make a terminal's geometry visible, so it must cover the old content rather than append to it.
    pub(crate) fn align_test(&mut self) {
        let cols = usize::from(self.cols);
        let attrs = self.pen();
        let max_row = self.rows.saturating_sub(1);
        {
            let b = self.cur_mut();
            for l in &mut b.lines {
                l.resize_cells(0);
                l.fill(0, cols, Cell::new('E', attrs));
                l.wrapped = false;
            }
            b.top = 0;
            b.bottom = max_row;
            b.cursor.row = 0;
            b.cursor.col = 0;
            b.cursor.wrap_pending = false;
        }
        self.touch();
    }

    /// `DECSED` (`CSI ? J`): clear the unprotected cells of the visible grid.
    pub(crate) fn erase_selective_display(&mut self) {
        let attrs = self.pen().bg_only();
        {
            let b = self.cur_mut();
            for l in &mut b.lines {
                l.erase_selective(attrs);
            }
        }
        self.touch();
    }

    /// `OSC 1`: the icon name, kept apart from the title because a program may set only one.
    pub(crate) fn set_icon_name(&mut self, name: String) {
        self.icon_name = Some(name);
        self.emit(TermEvent::Title);
    }

    /// `OSC 7`: the shell announcing its working directory. Stored as data for the dock's breadcrumb;
    /// nothing else acts on it.
    pub(crate) fn note_cwd(&mut self, uri: &str) {
        // `file:///c:/Users/x`: strip the scheme, then the authority. A program that sends a bare path
        // takes the same route.
        let rest = uri.split_once("://").map_or(uri, |(_, r)| r);
        let path = rest.split_once('/').map_or("", |(_, r)| r);
        self.cwd = Some(path.to_owned());
        self.emit(TermEvent::Title);
    }

    /// The working directory the last `OSC 7` reported, if any.
    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// `CSI 15 t`: the display size in pixels. This crate has no monitor, so the honest answer is the
    /// grid's own pixel box at the documented default metrics.
    pub(crate) fn report_screen_size(&mut self) {
        let (cw, ch) = crate::render::DEFAULT_CELL;
        let w = (f64::from(self.cols) * f64::from(cw)).round().min(65_535.0) as u16;
        let h = (f64::from(self.rows) * f64::from(ch)).round().min(65_535.0) as u16;
        let s = format!("\x1b[5;{h};{w}t");
        self.reply(s.as_bytes());
    }

    /// `CSI 19 t`: the display size in cells — for an emulator with no monitor, its own grid.
    pub(crate) fn report_screen_cells(&mut self) {
        let s = format!("\x1b[9;{};{}t", self.rows, self.cols);
        self.reply(s.as_bytes());
    }

    /// `CSI 20 t`: report the icon name.
    pub(crate) fn report_icon_name(&mut self) {
        let n = self.icon_name.clone().unwrap_or_default();
        let s = format!("\x1b]l{n}\x07");
        self.reply(s.as_bytes());
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::Terminal;

    fn term() -> Terminal {
        Terminal::new(20, 5)
    }

    #[test]
    fn a_row_never_materialises_more_cells_than_the_width() {
        // The failure mode: `ESC [ 99999999 H` or a runaway write growing a row until the pane is a
        // several-megabyte string. The bound lives here, not in the parser, so no caller can bypass it.
        let mut t = term();
        t.feed(b"\x1b[99999999;99999999HXXXXXXXXXX");
        let s = t.screen();
        for r in 0..s.rows() as usize {
            let l = s.visible_line(r).unwrap();
            assert!(
                l.cells.len() <= usize::from(s.cols()),
                "row {r} holds {} cells on a {}-column screen",
                l.cells.len(),
                s.cols()
            );
        }
        // The caret is inside the grid, which is the property that matters: a clamped `CUP` followed by ten
        // characters must not have walked off the end.
        assert!(usize::from(s.cursor().col) < usize::from(s.cols()));
        assert!(usize::from(s.cursor().row) < usize::from(s.rows()));
    }

    #[test]
    fn cursor_never_lands_past_the_last_column() {
        let mut t = Terminal::new(4, 2);
        t.feed(b"abcd");
        let s = t.screen();
        assert_eq!(s.cursor().col, 3);
        assert!(s.cursor().wrap_pending, "the 5th character must wrap first");
    }

    #[test]
    fn generation_is_monotonic_across_every_kind_of_mutation() {
        // A missed bump is a frozen pane: this walks the paths the renderer cares about and asserts the
        // counter moved on each one.
        let mut t = Terminal::new(10, 3);
        let mut last = t.screen().generation();
        for bytes in [
            b"a".as_slice(),
            b"\x1b[2J".as_slice(),
            b"\x1b[10;10H".as_slice(),
            b"\x1b[?25l".as_slice(),
            b"\n".as_slice(),
            b"\x1b[1;1rd".as_slice(),
            b"\r".as_slice(),
            b"\x08".as_slice(),
            b"\t".as_slice(),
        ] {
            t.feed(bytes);
            let now = t.screen().generation();
            assert!(now > last, "no bump for {:?}", std::str::from_utf8(bytes));
            last = now;
        }
    }

    #[test]
    fn a_pen_change_alone_does_not_request_a_repaint() {
        // `SGR 31` paints nothing: the screen's cells are untouched until the next character lands. Bumping
        // the counter for it would repaint the pane for free work, which is the opposite of the point of
        // the counter. The bug this pins is the *reverse* one a reviewer worries about — that a colour set
        // before a wrap is lost — and `attributes_do_not_leak_across_a_line_wrap` in `lib.rs` covers that.
        let mut t = Terminal::new(10, 3);
        t.feed(b"x");
        let g = t.generation();
        t.feed(b"\x1b[31;42;1;4m");
        assert_eq!(
            t.generation(),
            g,
            "a pen change alone must not bump the counter"
        );
        t.feed(b"y");
        assert!(t.generation() > g, "the character that used the pen must");
        assert_eq!(
            t.screen().visible_line(0).unwrap().cell(1).attrs.fg,
            crate::cell::ColorWord::indexed(1)
        );
    }

    #[test]
    fn a_bell_bumps_events_and_count_but_not_the_grid_generation() {
        // An audible event paints nothing; bumping the counter would repaint for free work.
        let mut t = term();
        let g = t.screen().generation();
        t.feed(b"\x07");
        assert_eq!(t.screen().generation(), g);
        assert_eq!(t.screen().bells(), 1);
        assert_eq!(t.screen_mut().take_events(), vec![TermEvent::Bell]);
    }

    #[test]
    fn erased_rows_collapse_to_zero_cells_when_the_pen_is_default() {
        let mut t = Terminal::new(10, 2);
        t.feed(b"abcdefghij");
        assert_eq!(
            t.screen().visible_line(0).unwrap().cells.len(),
            10,
            "a full row is materialised"
        );
        t.feed(b"\x1b[H\x1b[2J");
        assert!(
            t.screen().visible_line(0).unwrap().cells.is_empty(),
            "a default-pen clear must not allocate 10 blank cells"
        );
    }

    #[test]
    fn a_long_stream_scrolls_through_a_ring_that_never_grows_a_row_it_can_reuse() {
        // Eight blank rows above the stream, so the pane's own rows stay out of the ring once it is filled.
        let mut t = Terminal::with_scrollback(40, 4, 16);
        t.feed(b"\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n");
        for i in 0..40 {
            // Two blank rows between each, so no row of the ring is a continuation of another.
            t.feed(format!("row {i:02}\r\n\r\n").as_bytes());
        }
        let s = t.screen();
        assert_eq!(s.scrollback_len(), 16, "the cap is the whole bound");
        let kept: Vec<String> = s.history().iter().map(Line::text).collect();
        assert!(
            kept.iter().any(|row| row == "row 38"),
            "the newest line reaches the ring in order: {kept:?}"
        );
        // A row recycled to fill the next blank must arrive empty rather than repeat old text, and no
        // retained row may be wider than the grid.
        for row in &kept {
            assert!(row.chars().count() <= 40, "no row may exceed the width: {row:?}");
            assert!(row.is_empty() || row.starts_with("row "), "a row carries text it never printed: {row:?}");
        }
    }
    #[test]
    fn a_coloured_pen_makes_erasure_materialise_the_row() {
        // The mirror case: `SGR 41m` + clear is *red* to the right margin, so the blanks are content and
        // collapsing them would show the theme background through a red bar.
        let mut t = Terminal::new(10, 2);
        t.feed(b"\x1b[41m\x1b[2J");
        let l = t.screen().visible_line(0).unwrap();
        assert_eq!(l.cells.len(), 10);
        assert!(l.cells.iter().all(|c| c.attrs.bg == l.cells[0].attrs.bg));
        assert_ne!(l.cells[0].attrs.bg, crate::cell::ColorWord::DEFAULT);
    }

    #[test]
    fn clearing_keeps_the_ground_but_not_ink_underline_or_other_flags() {
        // A shell whose prompt/command line left red ink and an underline must not paint blank rows red
        // and underlined after `clear`; the reference terminal's eraser uses `bgOnly()`.
        let mut t = Terminal::new(10, 2);
        t.feed(b"\x1b[31;44;4m\x1b[2J");
        let l = t.screen().visible_line(0).unwrap();
        assert_eq!(l.cells.len(), 10);
        assert!(
            l.cells
                .iter()
                .all(|c| c.attrs.fg == crate::cell::ColorWord::DEFAULT)
        );
        assert!(l.cells.iter().all(|c| !c.attrs.has(crate::cell::flag::UNDERLINE)));
        assert!(
            l.cells
                .iter()
                .all(|c| c.attrs.bg != crate::cell::ColorWord::DEFAULT)
        );
    }

    #[test]
    fn selective_erase_leaves_protected_cells_alone() {
        let mut t = Terminal::new(10, 2);
        // `CSI 1 " p` sets DECSCA (protected), `CSI ? K` is DECSEL.
        t.feed(b"ab\x1b[1\"pCD\x1b[0\"pEF\x1b[?K");
        let l = t.screen().visible_line(0).unwrap();
        // `ab` and `EF` were unprotected and are blanked; `CD` keeps its columns *and* its glyphs, which is
        // the whole point: a form drawn with protected fields survives the erase without shifting.
        assert_eq!(l.text(), "  CD", "{:?}", l.text());
        assert_eq!(l.cell(0).ch, ' ');
        assert_eq!(l.cell(4).ch, ' ');
    }

    #[test]
    fn scrollback_is_capped_and_counts_what_it_drops() {
        let mut t = Terminal::new(10, 2);
        t.screen_mut().set_scrollback_cap(3);
        for i in 0..10 {
            t.feed(format!("line{i}\r\n").as_bytes());
        }
        let s = t.screen();
        assert_eq!(s.scrollback_len(), 3, "the ring holds at most the cap");
        // The exact boundary depends on how many line feeds crossed the region bottom, so the assertion is
        // the property that matters: what is kept is the newest contiguous suffix of the stream, in order.
        let kept: Vec<u32> = (0..s.flat_len())
            .filter_map(|i| s.flat_line(i))
            .map(Line::text)
            .filter_map(|t| t.trim_start_matches("line").parse::<u32>().ok())
            .collect();
        assert_eq!(
            kept.len(),
            4,
            "three history rows plus the pane's content: {kept:?}"
        );
        assert!(
            kept.windows(2).all(|w| w[1] == w[0] + 1),
            "out of order: {kept:?}"
        );
        assert_eq!(*kept.last().unwrap_or(&0), 9, "the newest line is present");
        assert_eq!(
            s.dropped_lines() as usize + kept.len(),
            10,
            "every line is either kept or counted"
        );
    }

    #[test]
    fn history_only_receives_rows_that_left_the_top_of_the_screen() {
        // With `DECSTBM 2..4`, scrolling inside the region must not pollute the user's scrollback.
        let mut t = Terminal::new(10, 5);
        t.feed(b"\x1b[2;4r");
        for i in 0..5 {
            t.feed(format!("r{i}\r\n").as_bytes());
        }
        assert!(
            t.screen().scrollback_len() <= 1,
            "a region scroll pushed {} rows into history",
            t.screen().scrollback_len()
        );
        // And the full-screen case does push.
        let mut t2 = Terminal::new(10, 2);
        t2.feed(b"one\r\ntwo\r\nthree\r\n");
        assert_eq!(t2.screen().scrollback_len(), 2);
    }

    #[test]
    fn tab_stops_move_to_the_default_pattern_and_survive_hts() {
        let mut t = Terminal::new(24, 3);
        t.feed(b"\ta\tb");
        assert_eq!(t.screen().cursor().col, 16, "8,16 → lands on 17th column");
        // With every default stop removed, a single HTS at column 10 is the only place a tab can go. This
        // is the sequence that pins HTS *and* TBC-3 together; leaving the default pattern in place would
        // make the same feed stop at column 8 and the test would pass for the wrong reason.
        let mut t2 = Terminal::new(24, 3);
        t2.feed(b"\x1b[3g\x1b[1;10H\x1bH\x1b[1;1H\tabc");
        // The tab landed on the stop at column 10 (index 9) — the only one left — and the three characters
        // after it leave the caret at index 12.
        assert_eq!(t2.screen().visible_line(0).unwrap().cell(9).ch, 'a');
        assert_eq!(
            t2.screen().cursor().col,
            12,
            "the caret follows what was typed"
        );
        assert_eq!(t2.screen().visible_line(0).unwrap().text(), "         abc");
        // No stops at all: HT runs to the last column, which is what "cleared" has to mean, and the next
        // character wraps rather than disappearing.
        let mut t3 = Terminal::new(24, 3);
        t3.feed(b"\x1b[3g\x1b[1;1H\tab");
        assert_eq!(
            t3.screen().visible_line(0).unwrap().cell(23).ch,
            'a',
            "a tab with no stops lands on the last column"
        );
        assert_eq!(
            (
                t3.screen().cursor().row,
                t3.screen().cursor().col,
                t3.screen().visible_line(1).map(Line::text)
            ),
            (1, 1, Some("b".to_owned())),
            "and the character after it wraps to the next row"
        );
        let mut t4 = Terminal::new(24, 3);
        t4.feed(b"\x1b[3g\x1b[1;1H\x1b[20I");
        assert_eq!(
            t4.screen().cursor().col,
            23,
            "CHT with no stops pins at the right edge rather than wrapping"
        );
    }

    #[test]
    fn a_wide_glyph_reserves_two_columns_and_a_spacer() {
        let mut t = Terminal::new(10, 2);
        t.feed("你好".to_string().as_bytes());
        let l = t.screen().visible_line(0).unwrap();
        assert_eq!(l.text(), "你好");
        assert_eq!(l.cells.len(), 4, "two glyphs, four columns");
        assert!(l.cells[1].is_spacer() && l.cells[3].is_spacer());
        assert_eq!(t.screen().cursor().col, 4);
    }

    #[test]
    fn a_wide_glyph_that_does_not_fit_wraps_instead_of_splitting() {
        let mut t = Terminal::new(3, 2);
        t.feed("ab你".as_bytes());
        let s = t.screen();
        assert_eq!(s.visible_line(0).unwrap().text(), "ab");
        assert!(
            s.visible_line(0).unwrap().wrapped,
            "the row claims its continuation"
        );
        assert_eq!(s.visible_line(1).unwrap().text(), "你");
    }

    #[test]
    fn events_are_capped_and_counted() {
        // A `while true; do printf '\e]0;x\a'; done` loop must not build an event queue forever.
        let mut t = term();
        for _ in 0..(MAX_EVENTS * 3) {
            t.feed(b"\x1b]0;title\x07");
        }
        let s = t.screen_mut();
        assert!(s.events.len() <= MAX_EVENTS);
        assert!(s.dropped_events() > 0);
        let drained = s.take_events().len();
        assert_eq!(drained, MAX_EVENTS);
    }

    #[test]
    fn replies_are_capped_and_counted() {
        let mut t = term();
        for _ in 0..1000 {
            t.feed(b"\x1b[6n");
        }
        let s = t.screen_mut();
        assert!(
            s.reply.len() <= MAX_REPLY,
            "reply queue grew to {}",
            s.reply.len()
        );
        assert!(s.dropped_replies() > 0);
    }

    #[test]
    fn the_link_table_is_capped_and_reuses_identical_targets() {
        let mut t = term();
        for i in 0..(MAX_LINKS + 50) {
            let s = format!("\x1b]8;id=x{i};https://e.test/{i}\x07z");
            t.feed(s.as_bytes());
        }
        let sc = t.screen();
        assert!(sc.link_count() <= MAX_LINKS);
        // The same (url,id) pair twice costs one slot.
        let mut t2 = Terminal::new(10, 2);
        t2.feed(b"\x1b]8;;https://a.test\x07one\x1b]8;;\x07two\x1b]8;;https://a.test\x07three");
        assert_eq!(t2.screen().link_count(), 1);
        let l = t2.screen().visible_line(0).unwrap();
        assert_eq!(l.cells[0].attrs.link, 1);
        // The closing OSC 8 unlinked "two", and the reopen reused the *same* slot.
        assert_eq!(l.cells[5].attrs.link, crate::cell::NO_LINK, "two");
        assert_eq!(l.cells[6].attrs.link, 1, "three reused the slot");
    }

    #[test]
    fn an_sgr_reset_drops_the_live_hyperlink() {
        // Without this, the underline leaks across the prompt into the next command's output.
        let mut t = Terminal::new(20, 2);
        t.feed(b"\x1b]8;;https://a.test\x07link\x1b[0m plain");
        let l = t.screen().visible_line(0).unwrap();
        assert_ne!(l.cells[0].attrs.link, crate::cell::NO_LINK);
        assert_eq!(l.cells[4].attrs.link, crate::cell::NO_LINK, "after SGR 0");
    }

    #[test]
    fn alt_screen_preserves_the_primary_and_restores_the_cursor() {
        let mut t = Terminal::new(10, 4);
        t.feed(b"kept line\r\nsecond\r\n");
        let before = (t.screen().cursor().row, t.screen().cursor().col);
        t.feed(b"\x1b[?1049h"); // vim starts
        assert!(t.screen().alt_screen());
        t.feed(b"\x1b[2Jalt\x1b[H\x1b[1;1HXXXX");
        t.feed(b"\x1b[?1049l"); // vim exits
        let s = t.screen();
        assert!(!s.alt_screen());
        assert_eq!(s.visible_line(0).unwrap().text(), "kept line");
        assert_eq!(s.visible_line(1).unwrap().text(), "second");
        assert_eq!((s.cursor().row, s.cursor().col), before, "cursor restored");
        assert_eq!(
            s.scrollback_len(),
            0,
            "the alt screen wrote nothing to history"
        );
    }

    #[test]
    fn mode_47_switches_without_clearing_the_alternate() {
        // `less` re-entry relies on the alternate keeping its content, which is the documented
        // difference between 47 and 1049.
        let mut t = Terminal::new(10, 3);
        t.feed(b"\x1b[?47hpage one");
        t.feed(b"\x1b[?47l");
        t.feed(b"\x1b[?47h");
        assert_eq!(t.screen().visible_line(0).unwrap().text(), "page one");
    }

    #[test]
    fn entering_the_alt_screen_twice_saves_the_cursor_once() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"\x1b[3;3H");
        t.feed(b"\x1b[?1049h\x1b[?1049h");
        t.feed(b"\x1b[?1049l\x1b[?1049l");
        assert_eq!((t.screen().cursor().row, t.screen().cursor().col), (2, 2));
    }

    #[test]
    fn decsc_and_1049_keep_separate_slots() {
        // The classic bug: `tput smcup` clobbering the cursor `vim` saved with `ESC 7`.
        let mut t = Terminal::new(10, 5);
        t.feed(b"\x1b[5;5H\x1b7"); // DECSC at row 5 col 5
        t.feed(b"\x1b[?1049h\x1b[?1049l"); // alt-screen save/restore
        t.feed(b"\x1b[1;1H\x1b8"); // DECRC
        assert_eq!(
            (t.screen().cursor().row, t.screen().cursor().col),
            (4, 4),
            "DECRC must return to the DECSC slot, not the 1049 slot"
        );
    }

    #[test]
    fn a_region_scroll_clips_rather_than_wrapping_the_whole_screen() {
        let mut t = Terminal::new(10, 4);
        t.feed(b"a\r\nb\r\nc\r\nd");
        t.feed(b"\x1b[2;3r"); // region rows 2..3
        t.feed(b"\x1b[2;1HX"); // write in the region
        t.feed(b"\r\n\r\n"); // two scrolls: only the region rotates
        let s = t.screen();
        assert_eq!(
            s.visible_line(0).unwrap().text(),
            "a",
            "row 1 is outside the region"
        );
        assert_eq!(
            s.visible_line(3).unwrap().text(),
            "d",
            "row 4 is outside the region"
        );
    }

    #[test]
    fn ris_clears_the_grid_and_history_but_not_the_title() {
        let mut t = Terminal::new(10, 2);
        t.feed(b"\x1b]0;keep\x07one\r\ntwo\r\nthree\r\n");
        t.feed(b"\x1bc");
        let s = t.screen();
        assert_eq!(s.scrollback_len(), 0);
        assert!(s.visible_line(0).unwrap().is_empty());
        assert_eq!(s.title(), Some("keep"));
        assert_eq!(s.cursor().row, 0);
        assert_eq!(s.cursor().col, 0);
        assert_eq!(s.pen(), Attrs::DEFAULT);
        assert_eq!(s.region(), (0, 1));
    }

    #[test]
    fn decstr_keeps_the_grid_and_forgets_the_modes() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"keep me\x1b[?1000h\x1b[31m");
        assert!(t.screen().mouse().click);
        t.feed(b"\x1b[!p");
        let s = t.screen();
        assert_eq!(s.visible_line(0).unwrap().text(), "keep me");
        assert!(!s.mouse().click);
        assert_eq!(s.pen(), Attrs::DEFAULT);
    }

    #[test]
    fn insert_and_delete_lines_stay_inside_the_region() {
        let mut t = Terminal::new(10, 4);
        t.feed(b"1\r\n2\r\n3\r\n4");
        t.feed(b"\x1b[2;1H\x1b[1L"); // one blank row inserted at row 2
        let s = t.screen();
        assert_eq!(s.visible_line(0).unwrap().text(), "1");
        assert_eq!(s.visible_line(1).unwrap().text(), "");
        assert_eq!(s.visible_line(2).unwrap().text(), "2");
        assert_eq!(
            s.visible_line(3).unwrap().text(),
            "3",
            "row 4 fell off the region bottom"
        );
        t.feed(b"\x1b[1;1H\x1b[1M");
        assert_eq!(t.screen().visible_line(0).unwrap().text(), "");
    }

    #[test]
    fn insert_and_delete_characters_keep_the_row_at_the_width() {
        let mut t = Terminal::new(6, 2);
        t.feed(b"abcdef");
        t.feed(b"\x1b[1;2H\x1b[2@"); // two blanks at column 2
        assert_eq!(t.screen().visible_line(0).unwrap().text(), "a  bcd");
        t.feed(b"\x1b[1;1H\x1b[1P"); // delete one at column 1
        assert_eq!(t.screen().visible_line(0).unwrap().text(), "  bcd");
        assert!(t.screen().visible_line(0).unwrap().cells.len() <= 6);
    }

    #[test]
    fn rep_clamps_to_the_screen_and_fills_the_row() {
        let mut t = Terminal::new(8, 2);
        t.feed(b"-\x1b[9999b");
        assert_eq!(t.screen().visible_line(0).unwrap().text(), "--------");
        // With nothing printed yet, REP must not invent a character.
        let mut t2 = Terminal::new(8, 2);
        t2.feed(b"\x1b[10b");
        assert!(t2.screen().visible_line(0).unwrap().is_empty());
    }

    #[test]
    fn form_feed_scrolls_a_blank_page_and_keeps_history() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"page1\r\n\r\n\x0cpage2");
        let s = t.screen();
        assert_eq!(s.visible_line(2).unwrap().text(), "page2");
        assert!(
            s.scrollback_len() >= 1,
            "the first page is still scrollable"
        );
        assert_eq!(s.flat_line(0).unwrap().text(), "page1");
    }

    #[test]
    fn origin_mode_makes_cup_relative_to_the_region() {
        let mut t = Terminal::new(10, 5);
        t.feed(b"\x1b[3;5r\x1b[?6h"); // region rows 3..5, DECOM on
        t.feed(b"\x1b[1;1H");
        assert_eq!(
            t.screen().cursor().row,
            2,
            "row 1 of the region is screen row 3"
        );
        t.feed(b"\x1b[?6l\x1b[1;1H");
        assert_eq!(
            t.screen().cursor().row,
            0,
            "DECOM off restores absolute addressing"
        );
    }

    #[test]
    fn ed_3_clears_the_history_and_counts_it() {
        let mut t = Terminal::new(10, 2);
        for i in 0..6 {
            t.feed(format!("h{i}\r\n").as_bytes());
        }
        let before = t.screen().scrollback_len();
        assert!(before > 0);
        t.feed(b"\x1b[3J");
        assert_eq!(t.screen().scrollback_len(), 0);
        assert!(t.screen().dropped_lines() >= before as u64);
    }

    #[test]
    fn autowrap_off_pins_the_cursor_to_the_last_column() {
        // The xterm behaviour that keeps `printf` with a hard-wrapped layout from tearing: with DECAWM
        // off, the last column is overwritten rather than the row growing or wrapping.
        let mut t = Terminal::new(4, 2);
        t.feed(b"\x1b[?7l");
        t.feed(b"abcdef");
        let s = t.screen();
        assert_eq!(s.visible_line(0).unwrap().text(), "abcf");
        assert_eq!(s.visible_line(1).unwrap().text(), "");
        assert!(!s.cursor().wrap_pending, "DECAWM off sets no wrap flag");
        assert!(s.visible_line(0).unwrap().cells.len() <= 4);
    }

    #[test]
    fn lnm_mode_makes_line_feed_return_the_carriage() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"ab\x1b[20h\r\n");
        assert_eq!(t.screen().cursor().col, 0, "LNM: LF implies CR");
        let mut t2 = Terminal::new(10, 3);
        t2.feed(b"ab\n");
        assert_eq!(t2.screen().cursor().col, 2, "default: LF keeps the column");
    }

    #[test]
    fn the_scrollback_cap_shrinking_trims_the_oldest() {
        let mut t = Terminal::new(10, 2);
        for i in 0..20 {
            t.feed(format!("{i}\r\n").as_bytes());
        }
        t.screen_mut().set_scrollback_cap(2);
        let s = t.screen();
        assert_eq!(s.scrollback_len(), 2);
        // The two retained history rows are the newest two before the pane, and the count adds up.
        let kept: Vec<u32> = (0..s.flat_len())
            .filter_map(|i| s.flat_line(i))
            .map(Line::text)
            .filter_map(|x| x.parse().ok())
            .collect();
        assert!(
            kept.windows(2).all(|w| w[1] == w[0] + 1),
            "not contiguous: {kept:?}"
        );
        assert_eq!(*kept.last().unwrap_or(&0), 19, "the newest line survived");
        assert_eq!(
            s.dropped_lines() as usize + kept.len(),
            20,
            "kept plus dropped must account for every line"
        );
    }
}
