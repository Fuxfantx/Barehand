//! `barehand-terminal`: FreeHand's terminal emulation, in Rust.
//!
//! # Why this crate exists
//!
//! FreeHand's embedded terminal dock renders a real terminal, and upstream delegates the emulation to
//! **`@xterm/xterm`** — a JavaScript VT100-family emulator driving a `<div>`. Three facts make that
//! unusable here:
//!
//! * A shipped binary should stay small and native rather than bundle a JS terminal runtime.
//! * The system webview is reserved, by the project's own rule, for *"a browser we genuinely need"* — the
//!   HTML preview and the builtin browser. Session content in a webview is exactly the drift that rule
//!   exists to prevent, and a terminal pane is session content.
//! * `barehand-terminal` already owns the child, the ConPTY handle and the byte ring, and it measured the one thing
//!   an emulator must get right: with `PSEUDOCONSOLE_INHERIT_CURSOR`, conhost opens by emitting
//!   `ESC [ 6 n` and **withholds the program's output until a report arrives**
//!   (`barehand-terminal/src/pty.rs`, measured: 4 bytes in, nothing out). A pane that cannot *answer* keeps
//!   that flag permanently unavailable. So the upstream dependency's name is worth reading for scope, not
//!   for reuse: whatever `xterm` does, this crate has to do in Rust — including the answering half `xterm`
//!   gets for free because it *is* the terminal.
//!
//! # The three pieces
//!
//! * [`parser::Parser`] — a byte-driven state machine that survives any split: torn UTF-8, a half-read CSI,
//!   an unterminated OSC. It cannot panic and does not allocate per byte.
//! * [`screen::Screen`] — the grid: primary and alternate buffers, a bounded scrollback ring, scroll
//!   regions, tab stops, the hyperlink table, wrapped-row flags, the caret, and the monotonic generation
//!   counter the dock compares in order to skip painting an unchanged screen.
//! * [`render::render`] — the egui pass, **one `LayoutJob` per row** (see [`mod@render`] for why
//!   cell-at-a-time is the cost this exists to avoid), plus hyperlink hit regions and selection exposed as
//!   data rather than as widgets.
//!
//! [`Terminal`] glues them: `feed(bytes)` in, [`TermEvent`]s and reply bytes out.
//!
//! ```text
//!   barehand-terminal::Pty::read_bytes(n) ─▶ Terminal::feed(&bytes) ─▶ Screen ─▶ render(ui, &screen, &style)
//!                                     │                                    ▲
//!                                     ├─▶ take_reply()  ─▶ Pty::write_bytes │ resize(cols, rows)
//!                                     └─▶ take_events() ─▶ the shell        ┘ Pty::resize(cols, rows)
//! ```
//!
//! # Discipline
//!
//! No panics outside `#[cfg(test)]` — no `unwrap`, no `expect`, no indexing of input-derived data. Every
//! buffer has a cap and every overrun is counted, because the bytes come from somebody else's process. The
//! Sixel, `kitty` graphics, grapheme clustering and palette-restyling OSCs are deliberately out of scope.

#![allow(
    unsafe_code,
    reason = "Win32 ConPTY and process-attribute FFI for the terminal child; the VT model is safe"
)]

extern crate self as bh_shterm;

pub mod cell;
pub mod dock;
pub mod envblock;
pub mod geom;
pub mod i18n;
pub mod job;
pub mod keys;
pub mod motion;
pub mod parser;
pub mod pipe;
pub mod pty;
pub mod reflow;
pub mod render;
pub mod screen;
pub mod sys;
pub mod theme;
mod transcript;

pub use transcript::Transcript;

pub use pty::{Pty, PtyOpts, PtySubscription};

pub use dock::{
    Action, Bands, Countdown, Dock, Io, Look, MAX_TYPED_BYTES, Outcome, caret_blink_on, event_action, marks,
};
pub use geom::{
    MAX_COLS, MAX_ROWS, Scroll, cell_at, clamp_scroll, grid_size, is_non_empty, line_range, row_at, select_word, thumb,
    thumb_rect, word_range,
};
pub use keys::{INTERRUPT, Modes, interrupt, key_bytes, paste_bytes, text_bytes};
pub use motion::{Dur, Reduced};
pub use pipe::{Drain, FRAME_BYTES, Hooks, ROUNDS, apply_size, drain};

use egui::Ui;
use pipe::Pty as PtyTrait;

/// Paint one frame of the terminal pane into the host's already-opened panel.
///
/// The dock pumps the pipe first. This is the call the visible terminal tab makes.
#[must_use = "a frame produces actions, and dropping it loses the copy, the link and the resize request"]
pub fn draw(ui: &mut Ui, term: &mut Terminal, dock: &mut Dock, io: &mut Io<'_>) -> Outcome {
    dock.draw(ui, term, io)
}

/// Drain a terminal tab that is not being painted this frame.
///
/// Every live tab must be pumped once per frame, or a child waiting for a terminal reply stalls
/// while the user is looking at another tab or has the drawer closed.
#[must_use = "the report is the only signal that a child is sitting on an unanswered query"]
pub fn pump(term: &mut Terminal, pty: &mut dyn PtyTrait, dock: &mut Dock, read_limit: usize) -> Drain {
    dock.pump(term, pty, read_limit)
}

impl pipe::Pty for Pty {
    fn read_bytes(&mut self, max: usize) -> Vec<u8> {
        Pty::read_bytes(self, max)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        let _ = Pty::write_bytes(self, bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let _ = Pty::resize(self, cols, rows);
    }
}

pub use cell::{Attrs, Cell, ColorWord, Run};
pub use parser::{MAX_OSC, MAX_PARAMS, Parser};
pub use reflow::{Reflowed, reflow_lines, row_columns};
pub use render::{DEFAULT_CELL, Grid, LinkRegion, LinkSource, Rendered, Style, caret_visible, measure, render};
pub use screen::{
    Cursor, CursorShape, DEFAULT_SCROLLBACK, FlatCell, Line, Link, MAX_LINKS, MAX_REPLY, MouseModes, SavedCursor,
    Screen, Selection, TermEvent,
};

/// A terminal: bytes in, screen out.
///
/// This type exists so the shell has one thing to own per tab. It is not `Send`, deliberately: the grid is
/// painted from the UI thread, and a `Send` screen would invite a reader thread to mutate it while a frame
/// walks it. `barehand-terminal` does the reading on its own thread and hands bytes over the channel the shell
/// already drains once per frame.
#[derive(Clone, Debug)]
pub struct Terminal {
    screen: Screen,
    parser: parser::Parser,
}

impl Default for Terminal {
    fn default() -> Self {
        Self::new(80, 24)
    }
}

impl Terminal {
    /// A terminal of the given size with the default scrollback.
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        Terminal {
            screen: Screen::new(cols, rows),
            parser: parser::Parser::new(),
        }
    }

    /// A terminal with a chosen history depth, clamped by [`Screen::set_scrollback_cap`].
    #[must_use]
    pub fn with_scrollback(cols: u16, rows: u16, cap: usize) -> Self {
        let mut t = Self::new(cols, rows);
        t.screen.set_scrollback_cap(cap);
        t
    }

    /// Feed a chunk of the child's output. Any boundary is fine: a codepoint, an escape sequence or an OSC
    /// split across two calls continues where it stopped.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.screen, bytes);
    }

    /// The screen, for painting and reading.
    #[must_use]
    pub fn screen(&self) -> &Screen {
        &self.screen
    }

    /// The screen, for the shell: scrolling, the history cap, clearing the scrollback.
    #[must_use]
    pub fn screen_mut(&mut self) -> &mut Screen {
        &mut self.screen
    }

    /// Bytes the terminal wants written back to the child: cursor-position reports, device attributes,
    /// window-size answers. Write these to `barehand-terminal`'s `Pty::write_bytes`, then discard.
    ///
    /// Draining this **is** the fix for the hang `barehand-terminal` measured; see [`Screen::take_reply`].
    #[must_use]
    pub fn take_reply(&mut self) -> Vec<u8> {
        self.screen.take_reply()
    }

    /// Shell-directed requests accumulated since the last call.
    #[must_use]
    pub fn take_events(&mut self) -> Vec<TermEvent> {
        self.screen.take_events()
    }

    /// Resize, re-wrapping logical lines. The shell calls this from its layout, and forwards a child's
    /// [`TermEvent::ResizeRequest`] through `Pty::resize`, which arrives back here.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.screen.resize(cols, rows);
    }

    /// The monotonic change counter. Skip painting when it has not moved.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.screen.generation()
    }

    /// Whether a sequence is half-read and more bytes are expected. A pane that ignored this would render a
    /// truncated frame and then, seeing no further change, never repaint it.
    #[must_use]
    pub fn mid_sequence(&self) -> bool {
        self.parser.mid_sequence()
    }

    /// Paint this terminal's screen. Thin delegation to [`render::render`], so a caller holding a `Terminal`
    /// needs one import.
    #[must_use = "a screen that is never painted is a buffer with no pixels"]
    pub fn render(&mut self, ui: &mut egui::Ui, style: &Style) -> Rendered {
        render::render(ui, &self.screen, style)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::{MAX_MARKS, NO_LINK, flag};

    fn rows(t: &Terminal) -> Vec<String> {
        (0..usize::from(t.screen().rows()))
            .filter_map(|i| t.screen().visible_line(i))
            .map(Line::text)
            .collect()
    }

    /// What the *pane* shows, which is the screen plus whatever has been scrolled down into view. `rows`
    /// reads the buffer; this reads the view — the distinction a scroll bar depends on.
    fn view(t: &Terminal) -> Vec<String> {
        (0..usize::from(t.screen().rows()))
            .filter_map(|i| t.screen().view_line(i))
            .map(Line::text)
            .collect()
    }

    /// Every non-blank row in flat space, oldest first. The sequence-level assertions use this: it is
    /// invariant under both re-wrapping and scrolling, which is what makes it a fair test of "nothing lost".
    fn content(t: &Terminal) -> Vec<String> {
        (0..t.screen().flat_len())
            .filter_map(|i| t.screen().flat_line(i))
            .map(Line::text)
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// Feed a stream one byte at a time and as one buffer, then require identical terminals.
    ///
    /// This is the property that makes the whole pipe design safe: `barehand-terminal` hands over whatever `ReadFile`
    /// returned, and a parser that works only when a sequence arrives whole renders differently depending on
    /// a kernel buffer size. The comparison is total — every cell, every attribute, the caret, the pen, the
    /// title, the region, the buffer, the modes, the bells and the history depth.
    fn assert_byte_split_equivalent(name: &str, cols: u16, rows: u16, stream: &[u8]) {
        let mut whole = Terminal::new(cols, rows);
        whole.feed(stream);
        let mut torn = Terminal::new(cols, rows);
        for &b in stream {
            torn.feed(&[b]);
        }
        let a = whole.screen();
        let b = torn.screen();
        assert_eq!(a.cols(), b.cols(), "{name}: width");
        assert_eq!(a.rows(), b.rows(), "{name}: height");
        assert_eq!(a.title(), b.title(), "{name}: title");
        assert_eq!(a.cursor(), b.cursor(), "{name}: cursor");
        assert_eq!(a.pen(), b.pen(), "{name}: pen");
        assert_eq!(a.region(), b.region(), "{name}: region");
        assert_eq!(a.alt_screen(), b.alt_screen(), "{name}: buffer");
        assert_eq!(a.mouse(), b.mouse(), "{name}: mouse modes");
        assert_eq!(a.bells(), b.bells(), "{name}: bells");
        assert_eq!(a.link_count(), b.link_count(), "{name}: links");
        assert_eq!(a.icon_name(), b.icon_name(), "{name}: icon");
        assert_eq!(a.cwd(), b.cwd(), "{name}: cwd");
        assert_eq!(a.autowrap(), b.autowrap(), "{name}: autowrap");
        assert_eq!(a.insert_mode(), b.insert_mode(), "{name}: insert mode");
        assert_eq!(a.scrollback_len(), b.scrollback_len(), "{name}: history depth");
        for r in 0..a.flat_len().max(b.flat_len()) {
            assert_eq!(
                a.flat_line(r).map(Line::text),
                b.flat_line(r).map(Line::text),
                "{name}: text of flat row {r}"
            );
            // Attributes too: a colour that only appears when its SGR lands in one read is the bug.
            let attrs = |s: &Screen| {
                s.flat_line(r)
                    .map(|l| l.cells.iter().map(|c| c.attrs).collect::<Vec<_>>())
            };
            assert_eq!(attrs(a), attrs(b), "{name}: attrs of flat row {r}");
        }
    }

    #[test]
    fn byte_at_a_time_equals_one_buffer_for_every_shape_of_stream() {
        let streams: &[&[u8]] = &[
            b"hello world\r\nsecond line\n",
            // A CSI split anywhere: digits, then `;`, then the final byte.
            b"\x1b[10;5Habc\x1b[2K\x1b[1;31;42mred\x1b[0m plain\r\n",
            // An OSC terminated by BEL, and one terminated by ST.
            b"\x1b]0;the title\x07\x1b]2;another\x1b\\",
            // A nested OSC: the inner ESC ends the outer string.
            b"\x1b]0;outer\x1b]1;inner\x07",
            // A DCS block (this is how sixel arrives) must not print its body.
            b"before\x1bP0;1;2q63$s1TiF/6X#A!!\\\x1b\\after",
            // DECSC/DECRC around a cursor move and a region change.
            b"\x1b[3;4H\x1b7\x1b[1;1H\x1b[2;5rxx\x1b8yy",
            // Tabs, and a custom stop set under the caret.
            b"a\tb\tc\x1bH\x1b[1;1Hd\te",
            // Alternate screen in, colours out, alternate screen back.
            b"\x1b[?1049h\x1b[2J\x1b[38;5;196malt\x1b[?1049lback",
            // C1 controls spelled as ESC forms, plus a cursor-shape request.
            b"\x1bM\x1bD\x1bE\x1b[1 qz",
            // A cursor-position enquiry and a window-size request.
            b"\x1b[6n\x1b[8;24;80t\x1b[18t",
            // Erase families and line/character insertion.
            b"0123456789\x1b[H\x1b[2;3H\x1b[1P\x1b[1X\x1b[1@\x1b[1L\x1b[1M",
            // Torn-UTF-8 territory: multibyte text including a 4-byte emoji.
            "字。\u{1F600}x\n".as_bytes(),
            // Modes the shell must see but this crate does not act on.
            b"\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?25l\x1b[?25h",
            // SGR in the colon grammar, and a truncated one.
            b"\x1b[38:2::10:20:30mcolon\x1b[48;5;213mbg\x1b[m",
            // Insert mode and LNM, which change how later bytes land.
            b"\x1b[4h\x1b[20habc\r\ndef\x1b[4l\x1b[20l",
            // Charset designation and the special-graphic run it implies.
            b"\x1b(0jk\x1b(Blm\x1bNn",
            // Selection erase and DECSCA.
            b"ab\x1b[1\"pcd\x1b[0\"pef\x1b[?K",
        ];
        for (i, s) in streams.iter().enumerate() {
            assert_byte_split_equivalent(&format!("stream {i}"), 12, 4, s);
        }
    }

    #[test]
    fn a_codepoint_split_across_feeds_never_becomes_replacement_text() {
        // The exact case `barehand-terminal` documents for its carry buffer (`barehand-terminal/src/pty.rs`): ConPTY
        // delivers UTF-8, and a read can end inside a codepoint. Every split point of a mixed string must
        // reproduce the whole-buffer result.
        let text = "a字漢\u{1F600}b\u{0301}cé日\n";
        let bytes = text.as_bytes();
        let mut whole = Terminal::new(40, 4);
        whole.feed(bytes);
        let want = rows(&whole);
        for cut in 1..bytes.len() {
            let mut t = Terminal::new(40, 4);
            t.feed(&bytes[..cut]);
            // Nothing half-decoded may have been printed yet: a premature U+FFFD is the bug.
            let mid = rows(&t);
            assert!(
                !mid.iter().any(|r| r.contains('\u{FFFD}')),
                "split at byte {cut} printed a replacement character: {mid:?}"
            );
            t.feed(&bytes[cut..]);
            assert_eq!(rows(&t), want, "split at byte {cut}");
        }
    }

    #[test]
    fn an_incomplete_sequence_is_held_not_flushed() {
        // A feed that ends mid-escape leaves no garbage and reports that it is unfinished, so the shell
        // keeps asking for bytes instead of declaring the pane idle.
        let mut t = Terminal::new(10, 3);
        t.feed(b"ok\x1b[3");
        assert!(t.mid_sequence(), "a half-read CSI must still be pending");
        assert_eq!(rows(&t), vec!["ok", "", ""]);
        t.feed(b"1mred");
        assert!(!t.mid_sequence());
        assert_eq!(t.screen().pen().fg, ColorWord::indexed(1));
        assert_eq!(rows(&t), vec!["okred", "", ""]);
        // A genuinely truncated `SGR 38` sets nothing rather than half a colour: the parameters that would
        // have followed are gone, so the pen must not move.
        let mut t2 = Terminal::new(10, 3);
        t2.feed(b"\x1b[38m");
        assert_eq!(t2.screen().pen(), Attrs::DEFAULT, "an incomplete 38 must be dropped");
    }

    #[test]
    fn a_stray_leading_byte_is_one_replacement_not_two() {
        // 0xC2 wants a continuation; a printable instead must cost exactly one U+FFFD and still print the
        // byte that arrived. The double-replacement bug garbles every log that contains a control byte.
        let mut t = Terminal::new(20, 2);
        t.feed(&[0xC2, b'x']);
        assert_eq!(rows(&t), vec!["\u{FFFD}x", ""]);
        // An invalid lead byte (0xFF) is one replacement and does not swallow the next character either.
        let mut t2 = Terminal::new(20, 2);
        t2.feed(&[0xFF, b'y']);
        assert_eq!(rows(&t2), vec!["\u{FFFD}y", ""]);
    }

    #[test]
    fn crlf_lone_cr_and_lone_lf_are_three_different_things() {
        // CRLF is one line break; a lone LF keeps the column (so `printf 'a\nb'` staggers); a lone CR
        // returns to column 0 and overwrites, which is how a progress bar redraws itself in place.
        let mut crlf = Terminal::new(10, 4);
        crlf.feed(b"ab\r\ncd");
        assert_eq!(rows(&crlf), vec!["ab", "cd", "", ""]);

        let mut lf = Terminal::new(10, 4);
        lf.feed(b"ab\ncd");
        assert_eq!(rows(&lf), vec!["ab", "  cd", "", ""], "a lone LF keeps column 2");

        let mut cr = Terminal::new(10, 4);
        cr.feed(b"bar:47%\r100%");
        assert_eq!(
            rows(&cr),
            vec!["100%47%", "", "", ""],
            "CR returns to column 0 and the new text overwrites the old, in place"
        );
    }

    #[test]
    fn ind_nel_ri_move_the_cursor_and_scroll_at_the_edges() {
        let mut t = Terminal::new(10, 4);
        // 'a' at (0,0). IND moves down and *keeps* the column; NEL returns it. That is the whole
        // difference, and it is why both need separate implementations.
        t.feed(b"a\x1bD\x1bDb\x1bEc");
        assert_eq!(
            rows(&t),
            vec!["a", "", " b", "c"],
            "IND keeps the column, NEL returns it"
        );
        // RI at the top scrolls the region down rather than wrapping to the bottom.
        let mut t2 = Terminal::new(10, 3);
        t2.feed(b"top\r\nmid\r\nbot");
        let before = rows(&t2);
        t2.feed(b"\x1b[H\x1bM");
        assert_ne!(rows(&t2), before, "RI at the region top must scroll");
        assert_eq!(rows(&t2), vec!["", "top", "mid"], "RI scrolls down");
    }

    #[test]
    fn scroll_region_clips_movement_and_scrolling() {
        // `DECSTBM 2..3` on a 5-row screen. The region clips *scrolling* always; it clips cursor
        // **addressing** only when `DECOM` is on. That split is what the DEC standard and xterm both
        // implement, and a naive emulator gets it wrong in both directions: a caret cage traps `tput cup`
        // and stops a program from clearing its status line, while an unclipped region lets a status line
        // scroll the user's output away.
        let mut t = Terminal::new(10, 5);
        t.feed(b"r0\r\nr1\r\nr2\r\nr3\r\nr4");
        t.feed(b"\x1b[2;3r");
        assert_eq!(t.screen().region(), (1, 2), "DECSTBM is 1-based on the wire");
        t.feed(b"\x1b[1;1H\x1b[10B");
        assert_eq!(
            t.screen().cursor().row,
            4,
            "without DECOM, CUD reaches the last screen row"
        );
        t.feed(b"\x1b[10A");
        assert_eq!(
            t.screen().cursor().row,
            0,
            "without DECOM, CUU reaches row 0: a region is not a caret cage"
        );
        // With DECOM on, the identical movements are clipped to the region.
        t.feed(b"\x1b[?6h");
        t.feed(b"\x1b[10B");
        assert_eq!(t.screen().cursor().row, 2, "region bottom, in origin mode");
        t.feed(b"\x1b[10A");
        assert_eq!(t.screen().cursor().row, 1, "region top, in origin mode");
        t.feed(b"\x1b[?6l");
        // Scrolling is clipped either way: the rows above and below the region keep their text, and no
        // region scroll enters history.
        t.feed(b"\x1b[2;1HX\r\nY\r\n");
        let r = rows(&t);
        assert_eq!(r[0], "r0", "row 1 is above the region");
        assert_eq!(r[4], "r4", "row 5 is below the region");
        assert_eq!(
            t.screen().scrollback_len(),
            0,
            "a region whose top is not row 1 must not pollute the user's history"
        );
        // A degenerate or inverted region is ignored whole.
        let mut t2 = Terminal::new(10, 5);
        t2.feed(b"\x1b[3;3r");
        assert_eq!(t2.screen().region(), (0, 4), "a one-row region must not be installed");
        t2.feed(b"\x1b[4;2r");
        assert_eq!(t2.screen().region(), (0, 4), "an inverted region must not be installed");
    }

    #[test]
    fn sgr_matrix_resolves_every_colour_form_and_reset() {
        // 16-colour, 256-colour and truecolor, the bright background range, and each of the three
        // "back to default" codes. The failure modes this pins: `38;5;N` mis-consuming its operands so
        // every later attribute shifts by a slot, and `39`/`49` clearing both colours instead of one.
        let cases: &[(&str, ColorWord, ColorWord)] = &[
            ("\x1b[31m", ColorWord::indexed(1), ColorWord::DEFAULT),
            ("\x1b[94m", ColorWord::indexed(12), ColorWord::DEFAULT),
            ("\x1b[38;5;196m", ColorWord::indexed(196), ColorWord::DEFAULT),
            ("\x1b[38;2;1;2;3m", ColorWord::rgb(1, 2, 3), ColorWord::DEFAULT),
            ("\x1b[48;5;17m", ColorWord::DEFAULT, ColorWord::indexed(17)),
            ("\x1b[48;2;4;5;6m", ColorWord::DEFAULT, ColorWord::rgb(4, 5, 6)),
            ("\x1b[103m", ColorWord::DEFAULT, ColorWord::indexed(11)),
            ("\x1b[41m\x1b[39m", ColorWord::DEFAULT, ColorWord::indexed(1)),
            ("\x1b[32m\x1b[49m", ColorWord::indexed(2), ColorWord::DEFAULT),
            ("\x1b[38;5;196\x1b[0m", ColorWord::DEFAULT, ColorWord::DEFAULT),
            ("\x1b[38:2:1:9:8:7m", ColorWord::rgb(9, 8, 7), ColorWord::DEFAULT),
            // A 256 index past the table wraps into range rather than being rejected: `38;5;256` is what a
            // buggy program emits, and "slot 0" is the reading every mainstream emulator gives.
            ("\x1b[38;5;256m", ColorWord::indexed(0), ColorWord::DEFAULT),
        ];
        for (seq, fg, bg) in cases {
            let mut t = Terminal::new(10, 2);
            t.feed(seq.as_bytes());
            let pen = t.screen().pen();
            assert_eq!(pen.fg, *fg, "{seq:?} foreground");
            assert_eq!(pen.bg, *bg, "{seq:?} background");
        }
        // The attributes, in both directions.
        for (seq, bit) in [
            ("\x1b[1m", flag::BOLD),
            ("\x1b[2m", flag::DIM),
            ("\x1b[3m", flag::ITALIC),
            ("\x1b[4m", flag::UNDERLINE),
            ("\x1b[5m", flag::BLINK),
            ("\x1b[7m", flag::REVERSE),
            ("\x1b[8m", flag::INVISIBLE),
            ("\x1b[9m", flag::STRIKE),
            ("\x1b[53m", flag::OVERLINE),
        ] {
            let mut t = Terminal::new(10, 2);
            t.feed(seq.as_bytes());
            assert!(t.screen().pen().has(bit), "{seq} did not set its flag");
        }
        let mut t = Terminal::new(10, 2);
        t.feed(b"\x1b[1;2;3;4;5;7;8;9;53m");
        let all = flag::BOLD
            | flag::DIM
            | flag::ITALIC
            | flag::UNDERLINE
            | flag::BLINK
            | flag::REVERSE
            | flag::INVISIBLE
            | flag::STRIKE
            | flag::OVERLINE;
        assert_eq!(t.screen().pen().flags & all, all, "all set together");
        t.feed(b"\x1b[22m");
        assert!(!t.screen().pen().has(flag::BOLD), "SGR 22 clears intensity");
        assert!(!t.screen().pen().has(flag::DIM), "and dim");
        assert!(t.screen().pen().has(flag::ITALIC), "but not italic");
        t.feed(b"\x1b[23m");
        assert!(!t.screen().pen().has(flag::ITALIC), "SGR 23 clears italic");
        t.feed(b"\x1b[24m");
        assert!(!t.screen().pen().has(flag::UNDERLINE), "SGR 24 clears underline");
        t.feed(b"\x1b[25m\x1b[27m\x1b[28m\x1b[29m\x1b[55m");
        assert_eq!(
            t.screen().pen().flags & all,
            0,
            "each code clears exactly its own attribute"
        );
        // A truncated `SGR 38` must not half-set the pen, and must not eat the next sequence either.
        let mut t2 = Terminal::new(10, 2);
        t2.feed(b"\x1b[38;2;5m\x1b[31mX");
        assert_eq!(t2.screen().pen().fg, ColorWord::indexed(1), "recovered");
        // Multiple attributes in one sequence, and an omitted parameter meaning reset.
        let mut t3 = Terminal::new(10, 2);
        t3.feed(b"\x1b[1;;31mX");
        assert!(
            !t3.screen().pen().has(flag::BOLD),
            "an empty parameter is 0 = reset everything before it"
        );
        assert_eq!(t3.screen().pen().fg, ColorWord::indexed(1));
        // The underline colour slot, and that `SGR 24` resets it.
        let mut t4 = Terminal::new(10, 2);
        t4.feed(b"\x1b[4;58;2;1;2;3mX\x1b[24m");
        assert_eq!(t4.screen().pen().ul, ColorWord::DEFAULT);
    }

    #[test]
    fn attributes_do_not_leak_across_a_line_wrap() {
        // The failure this exists to catch: a renderer that tracks "the colour of the current row" instead of
        // stamping each cell. After `SGR 0` following a wrap the next text must be plain, and the wrapped
        // tail of the coloured run must keep its colour.
        let mut t = Terminal::new(6, 4);
        t.feed(b"\x1b[41mabcdefgh\x1b[0mij");
        let red = ColorWord::indexed(1);
        for i in 0..6 {
            assert_eq!(
                t.screen().visible_line(0).unwrap().cell(i).attrs.bg,
                red,
                "row 0 column {i} lost its ground"
            );
        }
        let l1 = t.screen().visible_line(1).unwrap();
        for i in 0..2 {
            assert_eq!(l1.cell(i).attrs.bg, red, "wrapped tail column {i} lost its ground");
        }
        for i in 2..4 {
            assert_eq!(
                l1.cell(i).attrs.bg,
                ColorWord::DEFAULT,
                "column {i}: SGR 0 must take effect immediately, not at the next row"
            );
        }
        assert_eq!(rows(&t), vec!["abcdef", "ghij", "", ""]);
        assert!(t.screen().visible_line(0).unwrap().wrapped);
        assert!(!t.screen().visible_line(1).unwrap().wrapped);
    }

    #[test]
    fn tab_stops_default_every_eight_and_hts_overrides() {
        let mut t = Terminal::new(40, 3);
        t.feed(b"a\tb\tc");
        let l = t.screen().visible_line(0).unwrap();
        assert_eq!(l.cell(0).ch, 'a');
        assert_eq!(l.cell(7).ch, 'b', "the first default stop is column 8");
        assert_eq!(l.cell(15).ch, 'c');
        // `TBC 3` removes every stop (xterm's reading: it does not re-install the 8-column pattern), so a
        // single `HTS` is then the only place a tab can go. Left un-cleared, the stop at column 8 would win
        // and this test would pass for the wrong reason.
        let mut t2 = Terminal::new(40, 3);
        t2.feed(b"\x1b[3g\x1b[1;12H\x1bH\x1b[1;1H");
        t2.feed(b"a\tb");
        assert_eq!(t2.screen().visible_line(0).unwrap().cell(11).ch, 'b', "HTS honoured");
        // No stops at all: HT runs to the last column, and the next character wraps — the caret cannot sit
        // off the edge, and text cannot be lost.
        let mut t3 = Terminal::new(40, 3);
        t3.feed(b"\x1b[3g\x1b[1;1H\tab");
        let l3 = t3.screen().visible_line(0).unwrap();
        assert_eq!(l3.cell(39).ch, 'a', "a tab with no stops lands on the last column");
        assert_eq!(
            t3.screen().visible_line(1).map(Line::text),
            Some("b".to_owned()),
            "and the next character wraps instead of falling off the screen"
        );
        // TBC 0 clears only the stop under the caret; with the pattern already gone, that leaves none.
        let mut t5 = Terminal::new(40, 3);
        t5.feed(b"\x1b[3g\x1b[1;5H\x1bH\x1b[1;5H\x1b[0g\x1b[1;1H\tX");
        assert_eq!(
            t5.screen().visible_line(0).unwrap().cell(39).ch,
            'X',
            "the stop was cleared, so the tab ran to the edge"
        );
        // And the same feed without the TBC 0 stops at column 5.
        let mut t6 = Terminal::new(40, 3);
        t6.feed(b"\x1b[3g\x1b[1;5H\x1bH\x1b[1;1H\tX");
        assert_eq!(
            t6.screen().visible_line(0).unwrap().cell(4).ch,
            'X',
            "TBC 0 must clear exactly one stop, not the table"
        );
        // CHT and CBT walk stops.
        let mut t4 = Terminal::new(40, 3);
        t4.feed(b"\t\x1b[2I");
        assert_eq!(t4.screen().cursor().col, 23, "tab, then two more: 8→24 (0-based 23)");
        t4.feed(b"\x1b[1Z");
        assert_eq!(t4.screen().cursor().col, 15, "CBT 1 steps back one stop");
        t4.feed(b"\x1b[10Z");
        assert_eq!(t4.screen().cursor().col, 0, "CBT past the start floors at column 0");
    }

    #[test]
    fn the_alternate_screen_preserves_the_primary_in_both_directions() {
        // `less`/`vim`: enter, scribble, leave. The shell's text and caret must be exactly as they were, and
        // the alternate's colours must not bleed into the primary's pen.
        let mut t = Terminal::new(10, 4);
        t.feed(b"keep\r\nthis\r\n");
        let before = (rows(&t), t.screen().cursor(), t.screen().pen());
        t.feed(b"\x1b[?1049h\x1b[2J\x1b[31mSCRIBBLE\x1b[?1049l");
        let after = (rows(&t), t.screen().cursor(), t.screen().pen());
        assert_eq!(before.0, after.0, "the primary grid changed");
        assert_eq!(
            (before.1.row, before.1.col),
            (after.1.row, after.1.col),
            "the caret did not come back"
        );
        assert_eq!(before.2, after.2, "the pen leaked out of the alternate buffer");
        assert!(!t.screen().alt_screen());
        assert_eq!(
            t.screen().scrollback_len(),
            0,
            "the alternate's rows must not enter the user's history"
        );
    }

    #[test]
    fn decstr_and_insert_and_lnm_modes_work() {
        // IRM: writes shift right rather than overwrite. A wrong `insert_cells` silently truncates rows.
        let mut t = Terminal::new(6, 2);
        t.feed(b"abcdef\x1b[4h\x1b[1;3HZ");
        // `ab` + a blank opened at column 3 + `Z`, with the row capped at the width: the tail `f` falls off.
        assert_eq!(rows(&t), vec!["abZcde", ""]);
        t.feed(b"\x1b[4l\x1b[1;1HQ");
        assert_eq!(rows(&t), vec!["QbZcde", ""], "IRM off restores overwrite");
        // LNM: LF implies CR.
        let mut t2 = Terminal::new(10, 3);
        t2.feed(b"ab\x1b[20h\r\n");
        assert_eq!(t2.screen().cursor().col, 0, "LNM: LF implies CR");
        let mut t3 = Terminal::new(10, 3);
        t3.feed(b"ab\n");
        assert_eq!(t3.screen().cursor().col, 2, "default: LF keeps the column");
        // DECSTR: modes and pen reset, grid and history kept.
        let mut t4 = Terminal::new(10, 3);
        t4.feed(b"keep\x1b[?1000h\x1b[31m\x1b[!p");
        assert_eq!(rows(&t4), vec!["keep", "", ""]);
        assert!(!t4.screen().mouse().click);
        assert_eq!(t4.screen().pen(), Attrs::DEFAULT);
    }

    #[test]
    fn esc_6n_is_answered_because_an_unanswered_query_hangs_the_child() {
        // `barehand-terminal/src/pty.rs`: conhost emits `ESC [ 6 n` and withholds the program's output until a
        // report comes back. The reply must be queued after the feed, in the exact grammar, and it must
        // reflect the caret — a wrong row/col makes the program draw in the wrong place.
        let mut t = Terminal::new(10, 4);
        t.feed(b"abc\x1b[6n");
        assert_eq!(
            String::from_utf8(t.take_reply()),
            Ok("\x1b[1;4R".to_owned()),
            "row 1, column 4, both 1-based"
        );
        // Empty once drained: a shell that writes the queue every frame must not double-answer.
        assert!(t.take_reply().is_empty());
        // DECOM-relative reporting: with a region starting at screen row 3, region row 1 is what the report
        // must say, not screen row 3.
        let mut t2 = Terminal::new(10, 6);
        t2.feed(b"\x1b[3;4r\x1b[?6h\x1b[6n");
        assert_eq!(
            String::from_utf8(t2.take_reply()),
            Ok("\x1b[1;1R".to_owned()),
            "origin mode relocates the answer, not just the addressing"
        );
        // The private spelling `ESC [ ? 6 n` answers too.
        let mut t3 = Terminal::new(10, 4);
        t3.feed(b"\x1b[2;2H\x1b[?6n");
        assert_eq!(
            String::from_utf8(t3.take_reply()),
            // The DEC-private spelling echoes the marker, so a program that asked either way recognises
            // its own answer.
            Ok("\x1b[?2;2R".to_owned())
        );
        // Every other enquiry answers as well, for the same reason: an unanswered query is a hung child.
        let mut t4 = Terminal::new(10, 4);
        t4.feed(b"\x1b[5n\x1b[c\x1b[>c\x1b[18t\x1b[14t\x1b[13t\x1b[?1000|\x1b[21t");
        let r = String::from_utf8(t4.take_reply()).unwrap_or_default();
        for probe in [
            "\x1b[0n",
            "\x1b[?62;1c",
            "\x1b[>0;100;0c",
            "\x1b[8;4;10t",
            "\x1b[4;",
            "\x1b[3;0;0t",
            "$y",
        ] {
            assert!(r.contains(probe), "missing {probe:?} in {r:?}");
        }
    }

    #[test]
    fn a_resize_report_reaches_the_shell_and_does_not_move_the_grid() {
        // `barehand-terminal` observed `ESC [ 8 ; 24 ; 80 t`. The pane's size belongs to the dock, so this must arrive
        // as an event and the grid must not quietly change under the layout.
        let mut t = Terminal::new(10, 4);
        t.feed(b"\x1b[8;24;80t");
        let ev = t.take_events();
        assert!(ev.contains(&TermEvent::ResizeRequest { rows: 24, cols: 80 }), "{ev:?}");
        assert_eq!((t.screen().cols(), t.screen().rows()), (10, 4));
        // An absurd request is clamped rather than honoured.
        let mut t2 = Terminal::new(10, 4);
        t2.feed(b"\x1b[8;99999;99999t");
        let ev = t2.take_events();
        assert!(
            ev.iter()
                .any(|e| matches!(e, TermEvent::ResizeRequest { rows, cols } if *rows <= 4096 && *cols <= 4096)),
            "{ev:?}"
        );
    }

    #[test]
    fn mouse_modes_are_parsed_and_reported_not_swallowed() {
        let mut t = Terminal::new(10, 4);
        t.feed(b"\x1b[?1000h");
        assert!(t.screen().mouse().click);
        let ev = t.take_events();
        assert!(
            ev.iter().any(|e| matches!(
                e,
                TermEvent::Mode {
                    mode: 1000,
                    on: true,
                    private: true
                }
            )) && ev.iter().any(|e| matches!(e, TermEvent::Mouse(m) if m.click)),
            "{ev:?}"
        );
        t.feed(b"\x1b[?1006h\x1b[?1000l");
        let m = t.screen().mouse();
        assert!(!m.click && m.sgr, "{m:?}");
        // SGR encoding on, tracking off: reports would not be sent, and the shell needs that distinction to
        // decide whether the pointer is its own.
        assert!(m.sgr_encoding() && !m.any_active());
        t.feed(b"\x1b[?1000h");
        assert!(t.screen().mouse().any_active());
        // An unmodelled private mode is still reported rather than vanishing.
        t.feed(b"\x1b[?7777h");
        assert!(
            t.take_events()
                .iter()
                .any(|e| matches!(e, TermEvent::Mode { mode: 7777, .. })),
            "an unmodelled mode must not disappear"
        );
        // DECTCEM (cursor visibility).
        t.feed(b"\x1b[?25l");
        assert!(!t.screen().cursor().visible);
        assert!(
            t.take_events()
                .iter()
                .any(|e| matches!(e, TermEvent::CursorVisibility(false)))
        );
        t.feed(b"\x1b[?25h");
        assert!(t.screen().cursor().visible);
    }

    #[test]
    fn osc_52_is_reported_and_decoded_but_the_clipboard_is_untouched() {
        let mut t = Terminal::new(10, 4);
        // "hi" in base64 is "aGk=".
        t.feed(b"\x1b]52;c;aGk=\x07");
        let ev = t.take_events();
        assert_eq!(
            ev.iter().find_map(|e| match e {
                TermEvent::Clipboard { credential, contents } => Some((*credential, contents.clone())),
                _ => None,
            }),
            Some((Some('c'), Some("hi".to_owned()))),
            "{ev:?}"
        );
        // The query form (`?`) carries no contents, so a shell can tell a read from a write.
        t.feed(b"\x1b]52;p;?\x07");
        assert!(
            t.take_events()
                .iter()
                .any(|e| matches!(e, TermEvent::Clipboard { contents: None, .. })),
            "a clipboard read must be distinguishable from a write"
        );
        // Garbage base64 is counted, not decoded into a bogus string.
        t.feed(b"\x1b]52;c;not base64!!!\x07");
        assert!(t.screen().ignored_bytes() > 0);
    }

    #[test]
    fn osc_8_hyperlinks_carry_their_id_and_close_on_the_empty_form() {
        let mut t = Terminal::new(20, 3);
        t.feed(b"\x1b]8;id=f1;https://a.test\x07AA\x1b]8;id=f2;https://b.test\x07BB\x1b]8;;\x07CC");
        let l = t.screen().visible_line(0).unwrap();
        let a = t.screen().link(l.cell(0).attrs.link).expect("link at 0");
        let b = t.screen().link(l.cell(2).attrs.link).expect("link at 2");
        assert_eq!((a.url.as_str(), a.id.as_deref()), ("https://a.test", Some("f1")));
        assert_eq!((b.url.as_str(), b.id.as_deref()), ("https://b.test", Some("f2")));
        assert_eq!(l.cell(4).attrs.link, NO_LINK, "the closing form unlinks");
        assert_eq!(rows(&t), vec!["AABBCC", "", ""]);
    }

    #[test]
    fn reflow_wraps_then_widens_then_narrows_without_losing_text() {
        // Reflow end to end: fill a narrow screen so rows wrap, widen and the logical lines
        // come back together, narrow again and they re-split. What must hold is the *sequence of characters*.
        let mut t = Terminal::new(5, 3);
        t.feed(b"0123456789ABCD");
        assert_eq!(rows(&t), vec!["01234", "56789", "ABCD"]);
        let original: String = content(&t).concat();

        t.resize(20, 3);
        assert_eq!(
            rows(&t),
            vec!["0123456789ABCD", "", ""],
            "one logical line becomes one row again"
        );
        assert_eq!(content(&t).concat(), original, "widening changed the text");

        t.resize(3, 3);
        assert!(
            rows(&t).iter().all(|r| r.chars().count() <= 3),
            "narrowing left a row wider than the pane: {:?}",
            rows(&t)
        );
        let after = content(&t);
        assert!(
            after.windows(2).all(|w| w[0] <= w[1]) || after.concat() == original,
            "re-wrapping must preserve the character order: {after:?}"
        );
        // The whole sequence, history included, is the original string.
        assert_eq!(after.concat(), original, "narrowing lost or duplicated characters");
    }

    #[test]
    fn reflow_keeps_the_caret_on_the_same_character() {
        let mut t = Terminal::new(4, 3);
        t.feed(b"abcdefgh");
        assert_eq!(
            (t.screen().cursor().row, t.screen().cursor().col),
            (1, 3),
            "eight columns at width 4 → second row, last column"
        );
        t.resize(8, 3);
        assert_eq!(
            (t.screen().cursor().row, t.screen().cursor().col),
            (0, 7),
            "the same character is now column 7 of one row"
        );
        t.resize(2, 3);
        assert_eq!(
            (t.screen().cursor().row, t.screen().cursor().col),
            (0, 1),
            "and at the last row of pairs, column 2"
        );
        assert_eq!(rows(&t), vec!["gh", "", ""], "the pane follows the caret");
        assert_eq!(content(&t).concat(), "abcdefgh");
    }

    #[test]
    fn a_height_change_neither_duplicates_nor_drops_content() {
        let mut t = Terminal::new(10, 4);
        for i in 0..12 {
            t.feed(format!("L{i}\r\n").as_bytes());
        }
        let before = content(&t);
        assert_eq!(before.len(), 12, "all twelve lines are somewhere");
        t.resize(10, 2);
        assert_eq!(content(&t), before, "shrinking the pane lost or reordered text");
        t.resize(10, 8);
        assert_eq!(content(&t), before, "growing the pane lost or duplicated text");
        let mut seen = content(&t);
        let sorted = {
            let mut v = seen.clone();
            v.sort();
            v.dedup();
            v
        };
        seen.sort();
        assert_eq!(seen, sorted, "a resize duplicated a row");
    }

    #[test]
    fn scrollback_order_and_cap_survive_a_long_stream() {
        let mut t = Terminal::with_scrollback(10, 2, 5);
        for i in 0..20 {
            t.feed(format!("{i:02}\r\n").as_bytes());
        }
        let s = t.screen();
        assert_eq!(s.scrollback_len(), 5, "the ring holds at most the cap");
        let hist: Vec<String> = (0..5).filter_map(|i| s.history().get(i)).map(Line::text).collect();
        // Oldest first, contiguous, and the pane follows immediately.
        assert_eq!(hist, vec!["14", "15", "16", "17", "18"], "{hist:?}");
        assert_eq!(rows(&t), vec!["19", ""]);
        assert!(
            s.dropped_lines() >= 14,
            "the evicted rows are counted, not silently gone: {}",
            s.dropped_lines()
        );
    }

    #[test]
    fn hostile_input_clamps_instead_of_allocating_or_failing() {
        // Each shape here is one a fuzz run finds and a naive parser gets wrong: an unbounded parameter, a
        // CSI that never ends, an OSC that nests, a truncated tail, megabytes of noise. The assertions are
        // about *bounds*, because a clamp that reserved the memory anyway is not a clamp.
        let mut t = Terminal::new(12, 4);

        // `CSI 99999999 H`: clamped to the last cell, no allocation.
        t.feed(b"\x1b[99999999;99999999H");
        assert_eq!(
            (t.screen().cursor().row, t.screen().cursor().col),
            (3, 11),
            "a giant CUP must land on the last cell"
        );

        // A giant line insert/delete, a giant char insert, and a giant erase.
        t.feed(b"\x1b[99999999L\x1b[99999999M\x1b[99999999@\x1b[99999999X\x1b[99999999J");
        assert_eq!(t.screen().scrollback_len(), 0);
        assert_eq!(usize::from(t.screen().rows()), 4);

        // 1 MiB of bare `ESC`: each one abandons the previous sequence and stores nothing.
        t.feed(&vec![0x1B_u8; 1 << 20]);
        // 32 KiB of a 17-parameter SGR: over the parameter cap, so the whole sequence is dropped.
        let mut open = Vec::new();
        for _ in 0..(1 << 15) {
            open.extend_from_slice(b"\x1b[1;2;3;4;5;6;7;8;9;10;11;12;13;14;15;16;17m");
        }
        t.feed(&open);
        // An OSC that is never terminated, then three times the cap worth of payload.
        t.feed(b"\x1b]0;");
        t.feed(&vec![b'x'; crate::parser::MAX_OSC * 3]);
        // A truncated sequence at every interesting boundary.
        for cut in [
            "\x1b",
            "\x1b[",
            "\x1b[1",
            "\x1b[?",
            "\x1b[?1",
            "\x1b]8;id=",
            "\x1bP",
            "\x1b[1;",
            "\x1b[1;2",
        ] {
            t.feed(cut.as_bytes());
        }
        t.feed(b"\x1b[1;1HX");

        let s = t.screen_mut();
        // Every bound the model promises, checked after the abuse.
        let flat = s.flat_len();
        assert!(flat <= usize::from(s.rows()) + s.scrollback_cap(), "{flat} rows");
        let mut cells = 0usize;
        for i in 0..flat {
            let Some(l) = s.flat_line(i) else { continue };
            assert!(
                l.cells.len() <= usize::from(s.cols()),
                "row {i} holds {} cells on a {}-column screen",
                l.cells.len(),
                s.cols()
            );
            cells += l.cells.len();
        }
        assert!(cells <= usize::from(s.cols()) * flat, "{cells} cells");
        assert!(s.pending_reply() <= MAX_REPLY, "reply queue: {}", s.pending_reply());
        assert!(s.pending_events() <= screen::MAX_EVENTS);
        assert!(s.link_count() <= MAX_LINKS);
        assert_eq!(s.visible_line(0).map(Line::text), Some("X".to_owned()));
        assert!(s.generation() > 0);
    }

    #[test]
    fn a_nested_osc_terminates_rather_than_eating_the_stream() {
        // `ESC ] 0 ; a ESC ] 1 ; b BEL`: the inner ESC closes the first string and the `]` opens a second.
        // A parser that treats ESC as data inside an OSC swallows the rest of the session — one printf in a
        // build log would kill the pane until the tab was reopened.
        let mut t = Terminal::new(10, 2);
        t.feed(b"\x1b]0;outer\x1b]1;inner\x07visible");
        assert_eq!(t.screen().title(), Some("outer"));
        assert_eq!(t.screen().icon_name(), Some("inner"));
        assert_eq!(rows(&t), vec!["visible", ""], "text after a nested OSC must print");
    }

    #[test]
    fn truncated_and_broken_sequences_print_nothing_of_themselves() {
        // A DCS body must never reach the grid (this is the sixel shape), and a bad byte inside a CSI must
        // not make its digits print as text.
        let mut t = Terminal::new(20, 3);
        t.feed(b"\x1bP5;q12/3;4\x1b\\ok");
        assert_eq!(rows(&t), vec!["ok", "", ""]);
        assert!(t.screen().ignored_bytes() > 0, "the dropped block is counted");

        let mut t2 = Terminal::new(20, 3);
        t2.feed(b"\x1b[1;2\x8034mX");
        assert_eq!(
            rows(&t2),
            vec!["X", "", ""],
            "a rejected CSI leaked its parameters onto the grid"
        );
    }

    #[test]
    fn ris_resets_and_the_parser_forgets_its_pending_bytes() {
        let mut t = Terminal::new(10, 3);
        t.feed(&[0xE6, 0xBC]); // two bytes of a three-byte codepoint
        t.feed(b"\x1b]0;stuck");
        t.feed(b"\x1bc");
        assert!(
            !t.mid_sequence(),
            "RIS must clear the parser's own state, not just the screen's"
        );
        assert_eq!(rows(&t), vec!["", "", ""]);
        assert_eq!(t.screen().pen(), Attrs::DEFAULT);
        assert_eq!(t.screen().region(), (0, 2));
        assert!(!t.screen().alt_screen());
        // And the codepoint that was mid-decode must not have printed a replacement.
        assert!(!rows(&t).iter().any(|r| r.contains('\u{FFFD}')));
    }

    #[test]
    fn device_alignment_test_fills_the_grid() {
        let mut t = Terminal::new(4, 2);
        t.feed(b"ab\x1b#8");
        assert_eq!(rows(&t), vec!["EEEE", "EEEE"]);
    }

    #[test]
    fn generation_only_moves_when_the_screen_changes() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"hello");
        let g = t.generation();
        // A bell paints nothing, so it must not force a repaint.
        t.feed(b"\x07");
        assert_eq!(t.generation(), g, "a bell is not a pixel");
        assert_eq!(t.screen().bells(), 1, "but it is counted");
        // Something that paints must.
        t.feed(b"!");
        assert!(t.generation() > g);
    }

    #[test]
    fn a_half_read_stream_says_so_the_shell_can_keep_polling() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"a\x1b[");
        assert!(t.mid_sequence());
        t.feed(b"1m");
        assert!(!t.mid_sequence());
    }

    #[test]
    fn selection_is_data_and_copies_the_rectangle_it_was_given() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"first\r\nsecond\r\nthird");
        let sel = Selection {
            anchor: FlatCell { row: 0, col: 1 },
            head: FlatCell { row: 2, col: 2 },
        };
        assert_eq!(
            t.screen().selected_text(&sel),
            "irst\nsecond\nthi",
            "first row cut at the anchor, last at the head"
        );
        // A backwards drag is the same selection.
        let flipped = Selection {
            anchor: sel.head,
            head: sel.anchor,
        };
        assert_eq!(t.screen().selected_text(&flipped), t.screen().selected_text(&sel));
        // A whole-row drag drops the padding, which is what a pasted prompt should look like.
        let all = Selection {
            anchor: FlatCell { row: 0, col: 0 },
            head: FlatCell { row: 2, col: 9 },
        };
        assert_eq!(t.screen().selected_text(&all), "first\nsecond\nthird");
    }

    #[test]
    fn scrolled_back_the_pane_shows_history_and_hides_the_caret() {
        let mut t = Terminal::new(10, 2);
        for i in 0..6 {
            t.feed(format!("h{i}\r\n").as_bytes());
        }
        let depth = t.screen().max_scroll();
        assert!(depth > 0, "the stream must have pushed rows into history");
        t.screen_mut().set_scroll_top(depth);
        // `scroll_top` counts rows *above the live pane*, so the maximum shows the oldest retained rows and
        // zero shows the live screen. Bottom-anchored is what a person dragging a scroll bar expects, and it
        // is why the buffer (`rows`) and the view (`view`) are separate reads.
        assert_eq!(view(&t), vec!["h0", "h1"], "the pane shows the oldest history");
        assert_eq!(rows(&t), vec!["h5", ""], "the buffer itself is unaffected by scrolling");
        assert!(
            !caret_visible(t.screen()),
            "a scrolled-back pane must not claim a caret"
        );
        // Past the end clamps rather than blanking the pane.
        t.screen_mut().set_scroll_top(usize::MAX);
        assert_eq!(t.screen().scroll_top(), depth);
        t.screen_mut().set_scroll_top(0);
        assert_eq!(view(&t), vec!["h5", ""]);
        assert!(caret_visible(t.screen()));
        // One row up puts the last history line above the prompt.
        t.screen_mut().set_scroll_top(1);
        assert_eq!(view(&t), vec!["h4", "h5"]);
    }

    #[test]
    fn unicode_widths_and_combining_marks_take_the_columns_they_should() {
        let mut t = Terminal::new(10, 2);
        // "b" + combining acute: the mark rides the base cell, so four input scalars are three columns.
        t.feed("ab\u{0301}c".as_bytes());
        assert_eq!(t.screen().visible_line(0).unwrap().text(), "ab\u{0301}c");
        assert_eq!(t.screen().cursor().col, 3);
        // A CJK glyph is two columns and materialises a tail cell.
        let mut t2 = Terminal::new(10, 2);
        t2.feed("漢".as_bytes());
        assert_eq!(t2.screen().cursor().col, 2);
        assert_eq!(t2.screen().visible_line(0).unwrap().cells.len(), 2);
    }

    #[test]
    fn combining_marks_match_precomposed_columns_and_keep_pending_wraps() {
        for input in ["e\u{301}!", "é!", "A\u{308}!", "Ä!"] {
            let mut t = Terminal::new(12, 2);
            t.feed(input.as_bytes());
            t.feed(b"\x1b[6n");
            assert_eq!(rows(&t)[0], input, "decomposed text keeps its own scalars");
            assert_eq!(t.screen().cursor().col, 2);
            assert_eq!(t.take_reply(), b"\x1b[1;3R", "reported position is column 3 (1-based)");
        }

        // A wide glyph keeps its mark on the head cell, so the next character starts at column 2 (0-based)
        // and the cursor report is 1;4R.
        let mut wide = Terminal::new(12, 2);
        wide.feed("漢\u{301}!".as_bytes());
        wide.feed(b"\x1b[6n");
        assert_eq!(rows(&wide)[0], "漢\u{301}!");
        assert_eq!(wide.screen().cursor().col, 3);
        assert_eq!(wide.take_reply(), b"\x1b[1;4R");

        let mut abc = Terminal::new(4, 2);
        abc.feed("abc\u{301}!".as_bytes());
        assert_eq!(rows(&abc), vec!["abc\u{301}!", ""]);

        // A mark at a pending wrap attaches to the margin cell; only `!` wraps.
        let mut margin = Terminal::new(4, 3);
        margin.feed("abcd\u{301}\u{308}!".as_bytes());
        assert_eq!(rows(&margin), vec!["abcd\u{301}\u{308}", "!", ""]);
        assert_eq!((margin.screen().cursor().row, margin.screen().cursor().col), (1, 1));

        // A mark after a wide glyph sitting on the margin belongs to the wide head, not the spacer.
        let mut kana = Terminal::new(4, 3);
        kana.feed("abか\u{3099}!".as_bytes());
        assert_eq!(rows(&kana), vec!["abか\u{3099}", "!", ""]);

        // Overwriting a marked cell with a plain character drops the old character's marks.
        let mut overwrite = Terminal::new(12, 2);
        overwrite.feed("e\u{301}!\rA".as_bytes());
        assert_eq!(rows(&overwrite)[0], "A!");
        assert!(!overwrite.screen().visible_line(0).unwrap().cell(0).has_marks());

        // Cursor addressing after a marked cell works in columns, not retained codepoints.
        let mut cup = Terminal::new(12, 2);
        cup.feed("e\u{301}!\x1b[2GZ".as_bytes());
        assert_eq!(rows(&cup)[0], "e\u{301}Z");
    }

    #[test]
    fn variation_selectors_ride_on_wide_bases_and_style_stays_on_the_base_cell() {
        let mut vs = Terminal::new(10, 2);
        vs.feed("😃\u{fe0f}!".as_bytes());
        assert_eq!(vs.screen().cursor().col, 3, "😃 takes 2 columns, mark 0, ! 1");
        assert_eq!(rows(&vs)[0], "😃\u{fe0f}!");
        let line = vs.screen().visible_line(0).unwrap();
        let mut head_text = String::new();
        line.cell(0).push_text(&mut head_text);
        assert_eq!(head_text, "😃\u{fe0f}");
        assert!(line.cell(1).is_spacer());

        let mut t = Terminal::new(10, 2);
        t.feed("\x1b[31ma\x1b[0m\u{20dd}!".as_bytes());
        let line = t.screen().visible_line(0).unwrap();
        assert_eq!(line.cell(0).attrs.fg, ColorWord::indexed(1));
        assert_eq!(line.cell(1).attrs.fg, ColorWord::DEFAULT, "pen after reset is default");
        assert_ne!(line.cell(0).attrs, line.cell(1).attrs);
        assert_eq!(line.text(), "a\u{20dd}!");

        let mut text = String::new();
        let mut runs = Vec::new();
        line.row_runs(0, &mut text, &mut runs);
        assert_eq!(text, "a\u{20dd}!");
        assert_eq!(runs.len(), 2, "mark shares run 0's rendition: {runs:?}");
        assert_eq!(text.get(runs[0].bytes.clone()), Some("a\u{20dd}"));
        assert_eq!(text.get(runs[1].bytes.clone()), Some("!"));
        assert_eq!((runs[0].col, runs[0].columns), (0, 1));
        assert_eq!((runs[1].col, runs[1].columns), (1, 1));
        assert_eq!(runs[0].attrs.fg, ColorWord::indexed(1));
        assert_eq!(runs[1].attrs.fg, ColorWord::DEFAULT);

        // Byte ranges past a wide glyph with multi-byte marks also stay exact in one combined run.
        let mut mixed = Terminal::new(10, 2);
        mixed.feed("\x1b[32m漢\u{301}\u{308}e\u{20dd}".as_bytes());
        text.clear();
        runs.clear();
        mixed
            .screen()
            .visible_line(0)
            .unwrap()
            .row_runs(4, &mut text, &mut runs);
        assert_eq!(text, "漢\u{301}\u{308}e\u{20dd}");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].bytes, 0..text.len());
        assert_eq!(runs[0].col, 4);
        assert_eq!(runs[0].columns, 3);
    }

    #[test]
    fn a_mark_without_a_base_is_ignored_and_consumes_no_column() {
        for (prefix, before_rows, cursor_row, after_rows) in [
            ("", vec!["", "", ""], 0u16, ["N", "", ""]),
            ("abc\r", vec!["abc", "", ""], 0, ["Nbc", "", ""]),
            ("a\r\n", vec!["a", "", ""], 1, ["a", "N", ""]),
        ] {
            let mut t = Terminal::new(8, 3);
            t.feed(prefix.as_bytes());
            let generation = t.generation();
            t.feed("\u{301}".as_bytes());
            assert_eq!(rows(&t), before_rows, "leading mark changed text for {prefix:?}");
            assert_eq!(t.generation(), generation, "ignored mark requested a repaint");
            assert_eq!((t.screen().cursor().row, t.screen().cursor().col), (cursor_row, 0));
            t.feed(b"N");
            assert_eq!(rows(&t), after_rows, "N landed in the wrong column for {prefix:?}");
            assert_eq!(t.screen().cursor().col, 1);
        }
    }

    #[test]
    fn combining_runs_stay_bounded_without_advancing_or_wrapping_early() {
        let mut t = Terminal::new(10, 2);
        t.feed(b"e");
        t.feed("\u{301}".repeat(35).as_bytes());
        t.feed(b"!");
        let mut want = String::from("e");
        want.extend(std::iter::repeat_n('\u{301}', MAX_MARKS));
        want.push('!');
        assert_eq!(rows(&t)[0], want);
        assert_eq!(t.screen().cursor().col, 2);

        let mut margin = Terminal::new(4, 3);
        margin.feed(b"abce");
        margin.feed("\u{301}".repeat(256).as_bytes());
        let line = margin.screen().visible_line(0).unwrap();
        let mut head = String::new();
        line.cell(3).push_text(&mut head);
        assert_eq!(head.chars().count(), 1 + MAX_MARKS);
        assert_eq!(margin.screen().cursor().row, 0, "marks never force an early wrap");
        assert_eq!(margin.screen().cursor().col, 3);
        margin.feed(b"!");
        assert_eq!(rows(&margin)[1], "!");
        assert_eq!((margin.screen().cursor().row, margin.screen().cursor().col), (1, 1));
    }

    #[test]
    fn selection_and_word_ranges_include_marks_without_counting_columns_for_them() {
        let mut t = Terminal::new(10, 2);
        t.feed("e\u{301}abc".as_bytes());
        let one = Selection {
            anchor: FlatCell { row: 0, col: 0 },
            head: FlatCell { row: 0, col: 0 },
        };
        assert_eq!(t.screen().selected_text(&one), "e\u{301}");
        let whole = Selection {
            anchor: FlatCell { row: 0, col: 0 },
            head: FlatCell { row: 0, col: 3 },
        };
        assert_eq!(t.screen().selected_text(&whole), "e\u{301}abc");
        assert_eq!(word_range("e\u{301}abc", 1), (0, 3));
        assert_eq!(word_range("ab e\u{301}!", 3), (3, 3));
        assert_eq!(line_range("e\u{301}abc"), (0, 3));
    }

    #[test]
    fn an_osc_palette_request_is_refused_and_counted() {
        // A child must not repaint the user's theme. Refused, counted, and visible to the shell.
        let mut t = Terminal::new(10, 2);
        let before = Style::default().ansi16;
        t.feed(b"\x1b]4;1;#ff0000\x07\x1b]10;#00ff00\x07");
        assert!(t.screen().ignored_bytes() > 0);
        assert!(
            t.take_events()
                .iter()
                .any(|e| matches!(e, TermEvent::Unsupported("OSC palette"))),
            "the refusal must be visible to the shell"
        );
        assert_eq!(
            Style::default().ansi16,
            before,
            "the palette is not for sale by a child process"
        );
    }

    #[test]
    fn osc_7_records_the_working_directory_without_touching_the_grid() {
        let mut t = Terminal::new(10, 2);
        t.feed(b"\x1b]7;file://BOX/tmp/build\x07");
        assert_eq!(t.screen().cwd(), Some("tmp/build"));
        assert_eq!(rows(&t), vec!["", ""], "OSC 7 must not print");
    }

    #[test]
    fn empty_feeds_are_harmless() {
        let mut t = Terminal::new(10, 2);
        t.feed(b"");
        t.feed(&[]);
        assert_eq!(t.generation(), 0, "a no-op feed must not force a repaint");
        t.feed(b"a");
        let g = t.generation();
        t.feed(b"");
        assert_eq!(t.generation(), g);
    }

    #[test]
    fn a_zero_size_terminal_still_works() {
        // The dock can legitimately hand over a degenerate size while a pane collapses; a `rows == 0` screen
        // panics on the first `put_char` in most implementations, and a refused resize leaves a buffer wider
        // than its pane.
        let mut t = Terminal::new(0, 0);
        t.feed(b"abc\r\n");
        t.resize(0, 0);
        assert_eq!(t.screen().cols(), 1);
        assert_eq!(t.screen().rows(), 1);
        assert_eq!(rows(&t).len(), 1);
        // Every row stayed inside the one column it had.
        for i in 0..t.screen().flat_len() {
            if let Some(l) = t.screen().flat_line(i) {
                assert!(l.cells.len() <= 1, "a row outgrew a 1-column screen: {:?}", l.text());
            }
        }
        t.resize(80, 24);
        assert_eq!((t.screen().cols(), t.screen().rows()), (80, 24));
        t.feed(b"back");
        // The characters that were written at width 1 are still somewhere — `DECAWM` was on, so they wrapped
        // into a logical line — and the new text lands where the caret is.
        let all = content(&t);
        assert!(
            all.iter().any(|r| r.contains("back")),
            "the text after a zero-size episode vanished: {all:?}"
        );
        assert!(
            all.iter()
                .any(|r| r.contains('a') || r.contains('b') || r.contains('c')),
            "the pre-resize content was dropped rather than re-wrapped: {all:?}"
        );
    }
}
