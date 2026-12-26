//! The stateful VT/ANSI parser: bytes in, [`Screen`] state out.
//!
//! # Shape
//!
//! One byte-driven state machine, partitioned the way `xterm`'s own parser is (the same table the
//! `vt100` npm package ships): Ground, Escape, EscapeIntermediate, CsiEntry/CsiParam/CsiIntermediate/
//! CsiIgnore, OscString, OscEscape, and a DcsPassthrough that consumes instead of interpreting. Every
//! state survives the end of a call, because the input is a pipe: a `barehand-terminal` read can end between a
//! CSI's parameters and its final byte, between an OSC's digits and its payload, or — the case that has
//! broken every naive terminal implementation — **in the middle of a UTF-8 sequence**.
//!
//! # The UTF-8 carry
//!
//! `barehand-terminal` needs a carry buffer for exactly this reason and documents it
//! (`barehand-terminal/src/pty.rs`): the pseudoconsole pipe yields UTF-8, and a CJK codepoint straddling a
//! read boundary is mojibake if each read is decoded alone. Here the carry lives in the parser's state: a
//! lead byte records how many continuations it wants, and an incomplete sequence is simply *not yet a
//! character*. It becomes `U+FFFD` only when a non-continuation byte proves it broken — never because a
//! `feed` happened to end.
//!
//! # Parsed but not obeyed
//!
//! Mouse modes, `DECCOLM`, `DECRQSS`, sixel, `kitty` graphics: recognised, counted in
//! [`Screen::ignored_bytes`], and where they change what the shell must do they arrive as a
//! [`TermEvent`]. A silently swallowed mode is a bug the user finds as "the mouse stopped working" with
//! nothing anywhere to explain it.

use crate::cell::{ColorWord, flag};
use crate::screen::{CursorShape, Screen, TermEvent};

/// Parameters kept per control sequence. Past this the extras are dropped and counted: `printf '\e[1;%s
/// m' "$(seq -s';' 100000)"` must cost this many slots, not a kilobyte per sequence.
pub const MAX_PARAMS: usize = 16;

/// Bytes of a pending OSC payload. Titles and hyperlink targets are short; a 1 MiB OSC is an attack.
pub const MAX_OSC: usize = 4_096;

/// Decimal digits accepted into one parameter before the value is pinned at `u16::MAX`.
const MAX_DIGITS: usize = 8;

/// The marker for "this parameter was omitted", so `ESC [ ; 5 H` means row 1, not row 0.
///
/// Deliberately `u16::MAX` **with the clamp at `MAX_PARAM` below it**: a saturated giant parameter must not
/// be encodable as the sentinel, or `ESC [ 99999999 H` would decode as "no row given" and land the caret on
/// row 1. That collision is not hypothetical — it is the first thing this crate's own hostile-input test
/// caught, and every shape of it (giant CUP, giant CUU, giant `SGR 48;5;`) silently moves the caret to the
/// home position instead of to the edge.
const OMITTED: u16 = u16::MAX;

/// The largest value a parameter can hold. Below [`OMITTED`] by exactly one, on purpose.
const MAX_PARAM: u32 = u16::MAX as u32 - 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Ground,
    Escape,
    /// `ESC` then bytes of `0x20..=0x2F`, waiting for a final byte: `ESC ( 0`, `ESC # 8`.
    EscapeIntermediate,
    /// `ESC [` seen, before any parameter digit.
    CsiEntry,
    CsiParam,
    /// `CSI` then intermediates, as in `CSI 1 SP q` (DECSCUSR) or `CSI ! p` (DECSTR).
    CsiIntermediate,
    /// A malformed or over-long CSI: consume to the final byte, then drop it. Reached by too many
    /// parameters or a stray control byte — never by panicking on them.
    CsiIgnore,
    OscString,
    /// `ESC` seen *inside* an OSC string. A following `\` is the terminator; anything else means the OSC
    /// ended and the `ESC` opens a new sequence. This is what makes a nested
    /// `ESC ] 0 ; a ESC ] 1 ; b BEL` terminate the outer string instead of swallowing the stream.
    OscEscape,
    /// `ESC P` (DCS), `ESC X` (SOS), `ESC ^` (PM), `ESC _` (APC): consume to ST. Sixel frames arrive here.
    StringEscape,
    /// A UTF-8 sequence whose continuation bytes have not all arrived.
    Utf8,
}

/// A completed CSI, handed to the dispatcher as one value.
///
/// Bundled rather than passed as six arguments because the parameter list is already a fixed array and every
/// dispatch needs the whole of it: a partial list is *why* the sequence is dropped, and threading `n` and
/// `colon` separately through an 8-argument signature is exactly how a later edit swaps two of them. `Copy`,
/// so the parser can reset its own state before dispatch and still hand the sequence over intact.
#[derive(Clone, Copy)]
struct Csi {
    /// `?`, `>`, `<`, `=` or 0.
    private: u8,
    /// First intermediate byte, or 0.
    inter: u8,
    /// The dispatch byte, `0x40..=0x7E`.
    fin: u8,
    params: [u16; MAX_PARAMS],
    n: usize,
    colon: bool,
}

/// The parser. Deliberately separate from [`Screen`], so a screen can be built and inspected without one
/// and so the byte-at-a-time equivalence test can run two of these side by side.
#[derive(Clone, Debug)]
pub struct Parser {
    state: State,
    params: [u16; MAX_PARAMS],
    /// Parameter slots the sequence filled.
    n: usize,
    /// The parameter being typed; `None` before its first digit, which distinguishes `ESC [ 0 H` from
    /// `ESC [ H`.
    cur: Option<u32>,
    /// Digits typed into the current parameter, for the saturation cap.
    digits: usize,
    /// Any `:` was seen, switching on the `SGR 38:2::r:g:b` sub-parameter grammar.
    colon: bool,
    /// `?`, `>`, `<` or `=` after `ESC [`.
    private: u8,
    /// Intermediate bytes of an ESC or CSI sequence.
    inter: [u8; 2],
    n_inter: usize,
    /// The OSC payload being accumulated.
    osc: Vec<u8>,
    /// The OSC hit [`MAX_OSC`]: keep consuming so the sequence still terminates, stop storing.
    osc_full: bool,
    /// UTF-8 continuation buffer.
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    /// A parser with no partial sequence pending.
    #[must_use]
    pub fn new() -> Self {
        Parser {
            state: State::Ground,
            params: [OMITTED; MAX_PARAMS],
            n: 0,
            cur: None,
            digits: 0,
            colon: false,
            private: 0,
            inter: [0; 2],
            n_inter: 0,
            osc: Vec::new(),
            osc_full: false,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
        }
    }

    /// Whether a half-built sequence is being held over from a previous call.
    ///
    /// The shell uses this to decide whether more input is expected: a stream that stopped mid-escape is
    /// not finished, and treating "no generation change" as "idle" would then drop the rest of it on the
    /// floor until the next keystroke.
    #[must_use]
    pub fn mid_sequence(&self) -> bool {
        self.state != State::Ground
    }

    /// Feed raw bytes, mutating `screen`. Cannot fail, cannot panic, cannot allocate per byte.
    pub fn advance(&mut self, screen: &mut Screen, bytes: &[u8]) {
        for &b in bytes {
            self.byte(screen, b);
        }
    }

    /// One byte. Broken out so the state machine is testable per transition.
    fn byte(&mut self, screen: &mut Screen, b: u8) {
        // A pending UTF-8 tail takes precedence: its continuation bytes are 0x80..=0xBF and would otherwise
        // read as a fresh lead byte.
        if self.state == State::Utf8 {
            if b & 0xC0 == 0x80 {
                // `get_mut` rather than `self.utf8[self.utf8_len]`: the length is derived from the input, and
                // the audit rule for this crate is that input-derived data is never used as an index even
                // when a guard above makes it provably in range. `Option` makes the bound structural.
                if let Some(slot) = self.utf8.get_mut(self.utf8_len) {
                    *slot = b;
                    self.utf8_len += 1;
                }
                if self.utf8_len >= self.utf8_need {
                    let c = decode_utf8(&self.utf8, self.utf8_need);
                    self.utf8_len = 0;
                    self.utf8_need = 0;
                    self.state = State::Ground;
                    self.graphic(screen, c);
                }
                return;
            }
            // The sequence broke off. One replacement character, then re-process `b` from Ground: the
            // Unicode "substitute the maximal subpart" rule, and the reason a stray byte does not also
            // eat the character after it.
            self.utf8_len = 0;
            self.utf8_need = 0;
            self.state = State::Ground;
            screen.put_char('\u{FFFD}');
        }

        match self.state {
            State::Ground => self.ground(screen, b),
            State::Utf8 => {
                // Only reachable if the block above left the state set, which it cannot. Re-arm rather
                // than assert, because an assert is a panic and a panic is a dead app.
                self.state = State::Ground;
                self.ground(screen, b);
            }
            State::Escape => self.escape(screen, b),
            State::EscapeIntermediate => {
                if (0x20..=0x2F).contains(&b) {
                    self.push_inter(b);
                } else if (0x30..=0x7E).contains(&b) {
                    let inter = self.inter_first();
                    self.reset_sequence();
                    self.state = State::Ground;
                    self.escape_final(screen, inter, b);
                } else if b == 0x18 || b == 0x1A || b == 0x1B {
                    self.cancel(screen, b);
                } else if b == 0x0C {
                    // `FF` inside a sequence is an index, exactly as it is in `escape` and `csi`.
                    screen.line_feed();
                } else if self.exec_c0(screen, b) {
                    // A C0 is executed and the sequence carries on (ECMA-48): a newline between `ESC (`
                    // and its final byte must neither be swallowed nor abandon the designation.
                } else {
                    // `DEL` and anything outside the escape grammar — a stray UTF-8 lead byte belongs to
                    // no sequence — are counted and dropped. Printing them here would paint text that is
                    // not text: this state is still open, so nothing after it is a character yet.
                    screen.ignore(1);
                }
            }
            State::CsiEntry | State::CsiParam | State::CsiIntermediate => self.csi(screen, b),
            State::CsiIgnore => {
                if (0x40..=0x7E).contains(&b) {
                    // The sequence is over and was already rejected. Counting it is the whole report.
                    screen.ignore(1);
                    self.reset_sequence();
                    self.state = State::Ground;
                } else if b == 0x18 || b == 0x1A {
                    self.reset_sequence();
                    self.state = State::Ground;
                } else if b == 0x1B {
                    self.reset_sequence();
                    self.state = State::Escape;
                } else if b == 0x0C {
                    // `FF` inside a sequence is an index.
                    screen.line_feed();
                } else if self.exec_c0(screen, b) {
                    // A C0 is executed even while the sequence is being dropped (ECMA-48): rejecting
                    // `CSI 1 ?` must not swallow the newline that follows it. The sequence itself stays
                    // rejected, and its final byte is still dropped rather than printed — the first arm
                    // above is what ends it.
                }
                // Anything else is more parameter noise on a sequence we are dropping: consume it, store
                // nothing, allocate nothing.
            }
            State::OscString => self.osc_byte(screen, b),
            State::OscEscape => {
                if b == b'\\' {
                    self.commit_osc(screen);
                } else {
                    // The OSC is over — its payload was truncated — and this byte starts something new.
                    self.commit_osc(screen);
                    self.state = State::Escape;
                    self.escape(screen, b);
                }
            }
            State::StringEscape => {
                // DCS/SOS/PM/APC: consume to ST. A sixel stream lands here and is dropped whole, which is
                // the cheapest way to be *safe* about a graphics protocol this crate does not render.
                if b == 0x1B {
                    self.state = State::Escape;
                    self.end_passthrough(screen);
                } else if b == 0x07 || b == 0x18 || b == 0x1A {
                    self.end_passthrough(screen);
                } else {
                    screen.ignore(1);
                }
            }
        }
    }

    /// `CAN`, `SUB` or `ESC` in the middle of a sequence: drop it, and honour the new byte.
    fn cancel(&mut self, screen: &mut Screen, b: u8) {
        screen.ignore(1);
        self.reset_sequence();
        self.state = if b == 0x1B { State::Escape } else { State::Ground };
    }

    fn end_passthrough(&mut self, screen: &mut Screen) {
        screen.emit(TermEvent::Unsupported("DCS/APC"));
        self.reset_sequence();
        if self.state != State::Escape {
            self.state = State::Ground;
        }
    }

    fn reset_sequence(&mut self) {
        self.params = [OMITTED; MAX_PARAMS];
        self.n = 0;
        self.cur = None;
        self.digits = 0;
        self.colon = false;
        self.private = 0;
        self.n_inter = 0;
        self.inter = [0; 2];
        self.osc.clear();
        self.osc_full = false;
    }

    fn push_inter(&mut self, b: u8) {
        if let Some(slot) = self.inter.get_mut(self.n_inter) {
            *slot = b;
        }
        self.n_inter = self.n_inter.saturating_add(1);
    }

    #[must_use]
    fn inter_first(&self) -> u8 {
        if self.n_inter == 0 {
            0
        } else {
            self.inter.first().copied().unwrap_or(0)
        }
    }

    // ---- ground --------------------------------------------------------------------------

    /// The C0 controls that mean the same thing wherever they appear — in Ground, inside an escape
    /// sequence, or inside a CSI. Returns `false` for a byte this table does not own.
    ///
    /// One table, because three hand-written copies of it is exactly how they drifted: `LF` was missing
    /// from `csi` while `escape` had it (so a newline inside a CSI rejected the sequence and `CsiIgnore`
    /// then ate the text after it), `HT` had become a line feed there, and `BEL` was dropped inside an
    /// escape sequence. A C0 inside a sequence is *executed* and the sequence carries on — ECMA-48, and
    /// what a stream cut at a read boundary depends on.
    ///
    /// The bytes each state still handles itself are the ones that genuinely differ: `ESC` opens a
    /// sequence, `CAN`/`SUB` cancel one, `NUL`/`DEL` are dropped, and `FF` is a pager page in Ground but
    /// a plain index inside a sequence (see [`Parser::escape`] and [`Parser::csi`]).
    fn exec_c0(&mut self, screen: &mut Screen, b: u8) -> bool {
        match b {
            0x07 => screen.bell(),
            0x08 => screen.backspace(),
            // `HT` is a tab in every state. Reading it as a line feed inside a CSI moved the cursor down
            // a row and left the column where it was, which is neither of the two things it can mean.
            0x09 => screen.tab_forward(),
            // `LF` and `VT` index one line down with the column kept.
            0x0A | 0x0B => screen.line_feed(),
            0x0D => screen.carriage_return(),
            0x0E => screen.shift_out(true),
            0x0F => screen.shift_out(false),
            _ => return false,
        }
        true
    }

    fn ground(&mut self, screen: &mut Screen, b: u8) {
        if self.exec_c0(screen, b) {
            return;
        }
        match b {
            0x1B => self.state = State::Escape,
            // In Ground `FF` is the pager page this crate documents and tests
            // (`form_feed_scrolls_a_blank_page_and_keeps_history`); inside a sequence it is an index.
            0x0C => screen.form_feed(),
            // NUL and `EM`: ignorable. `git`, `less` and several installers emit them, and printing a
            // control-picture box for each is worse than doing nothing.
            0x00 | 0x19 => screen.ignore(1),
            // CAN, SUB and the file/group separators in the data stream cancel nothing (there is no
            // sequence open) and print nothing.
            0x18 | 0x1A | 0x1C..=0x1F | 0x7F => screen.ignore(1),
            0x20..=0x7E => screen.put_char(b as char),
            _ => self.begin_utf8(screen, b),
        }
    }

    fn begin_utf8(&mut self, screen: &mut Screen, b: u8) {
        let need = match b {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            // 0x80..=0xC1 is an unexpected continuation or an overlong lead, and 0xF5..=0xFF is outside
            // Unicode: one replacement character, and the next byte starts fresh.
            _ => {
                screen.put_char('\u{FFFD}');
                screen.ignore(1);
                return;
            }
        };
        if let Some(slot) = self.utf8.first_mut() {
            *slot = b;
            self.utf8_len = 1;
            self.utf8_need = need;
            self.state = State::Utf8;
        }
    }

    /// A decoded character: the C1 range drives the machine, anything else prints.
    fn graphic(&mut self, screen: &mut Screen, c: char) {
        let cp = u32::from(c);
        if (0x80..=0x9F).contains(&cp) {
            // Decoded C1 controls. Only these are meaningful to us: `U+009B` is CSI and `U+009D` is ST, so
            // a program that sends 8-bit controls still works, while `U+0085` (NEL) is the one real-world
            // case a shell profile emits.
            match cp as u8 {
                0x84 => screen.index(),
                0x85 => screen.next_line(),
                0x88 => screen.set_tab_stop(),
                0x8D => screen.reverse_index(),
                0x9B => {
                    self.reset_sequence();
                    self.state = State::CsiEntry;
                }
                0x9C => screen.ignore(1),
                0x9D => {
                    self.reset_sequence();
                    self.state = State::OscString;
                }
                _ => screen.ignore(1),
            }
            return;
        }
        screen.put_char(c);
    }

    // ---- escape ---------------------------------------------------------------------------

    fn escape(&mut self, screen: &mut Screen, b: u8) {
        // A C0 inside an escape sequence is executed and the sequence carries on: this is what a
        // truncated-at-a-read-boundary stream hits.
        if self.exec_c0(screen, b) {
            return;
        }
        match b {
            0x20..=0x2F => {
                self.push_inter(b);
                self.state = State::EscapeIntermediate;
            }
            0x30..=0x7E => {
                self.state = State::Ground;
                self.escape_final(screen, 0, b);
            }
            // `FF` inside a sequence is an index, not the pager page Ground makes of it: scrolling a
            // whole page because a form feed arrived between `ESC` and its final byte would lose the
            // screen the sequence was addressing.
            0x0C => screen.line_feed(),
            // A second ESC abandons the first sequence and starts over.
            0x1B => {}
            0x18 | 0x1A => {
                screen.ignore(1);
                self.state = State::Ground;
            }
            _ => {
                // `DEL`, NUL and anything outside ECMA-48's escape range: reject the sequence rather than
                // print a control's tail.
                screen.ignore(1);
                self.state = State::Ground;
            }
        }
    }

    /// `ESC <final>` and `ESC <intermediate> <final>`.
    fn escape_final(&mut self, screen: &mut Screen, inter: u8, b: u8) {
        match (inter, b) {
            // The two introducers that open another state.
            (0, b'[') => {
                self.reset_sequence();
                self.state = State::CsiEntry;
            }
            (0, b']') => {
                self.reset_sequence();
                self.state = State::OscString;
            }
            (0, b'P') | (0, b'X') | (0, b'^') | (0, b'_') => {
                self.reset_sequence();
                self.state = State::StringEscape;
            }
            // Cursor state.
            (0, b'7') => screen.save_cursor(),
            (0, b'8') => screen.restore_cursor(),
            // Line controls.
            (0, b'D') => screen.index(),
            (0, b'E') => screen.next_line(),
            (0, b'M') => screen.reverse_index(),
            // HTS. `ESC H` is the *only* way to set a tab stop, and its absence is invisible until a program
            // that aligns columns with tabs — `make`'s old dependency output, `ftp`'s dir listing — draws
            // its text one column per row instead.
            (0, b'H') => screen.set_tab_stop(),
            // Keypad modes, which are an *input* contract: the shell must send different bytes for the
            // numpad while `ESC =` is in force.
            (0, b'=') => screen.set_app_keypad(true),
            (0, b'>') => screen.set_app_keypad(false),
            // DECALN: fill the screen with `E`. Programs use it to probe geometry, so it must actually
            // cover what was there rather than append to it.
            (b'#', b'8') => screen.align_test(),
            (b'#', b'3') | (b'#', b'4') | (b'#', b'5') | (b'#', b'6') => screen.ignore(2),
            // RIS: the one sequence that also clears the parser's own half-built state, because a screen
            // with no pending bytes can still have a pending UTF-8 tail.
            (0, b'c') => {
                screen.full_reset();
                self.reset_sequence();
                self.utf8_len = 0;
                self.utf8_need = 0;
                self.state = State::Ground;
            }
            // Charset designation: `ESC ( 0` selects the DEC special-graphic set for G0. Recorded, and the
            // bytes are still decoded as UTF-8 — see the charset notes in this crate.
            (b'(', id) => screen.designate_charset(false, id as char),
            (b')', id) => screen.designate_charset(true, id as char),
            (b'*', id) | (b'+', id) => {
                screen.ignore(2);
                let _ = id;
            }
            // `ESC \` is ST with nothing open: legal, and a no-op.
            (0, b'\\') => screen.ignore(1),
            // `ESC F`, `ESC G` and the rest of ECMA-48's escape finals: seen, not used.
            (i, f) => {
                screen.ignore(2);
                let _ = (i, f);
            }
        }
    }

    // ---- CSI ------------------------------------------------------------------------------

    fn csi(&mut self, screen: &mut Screen, b: u8) {
        if self.exec_c0(screen, b) {
            return;
        }
        match b {
            0x30..=0x39 => {
                // Accumulate, saturating at [`MAX_PARAM`]: `CSI 99999999 H` means "the last row", not a
                // wrapped column and not "no row given".
                let v = self.cur.unwrap_or(0);
                let v = if self.digits >= MAX_DIGITS {
                    MAX_PARAM
                } else {
                    v.saturating_mul(10).saturating_add(u32::from(b - b'0'))
                };
                self.digits += 1;
                self.cur = Some(v.min(MAX_PARAM));
                if self.state == State::CsiEntry {
                    self.state = State::CsiParam;
                }
            }
            b';' => self.close_param(),
            b':' => {
                self.colon = true;
                self.close_param();
            }
            0x3C..=0x3F if self.state == State::CsiEntry => {
                // `?`, `>`, `<`, `=`: the private marker, legal only immediately after `ESC [`.
                self.private = b;
                self.state = State::CsiParam;
            }
            0x3C..=0x3F => {
                // A private marker after a digit makes the whole sequence invalid: reject and consume.
                self.reject_csi(screen);
            }
            0x20..=0x2F => {
                self.push_inter(b);
                self.close_param();
                self.state = State::CsiIntermediate;
            }
            0x40..=0x7E => {
                self.close_param();
                // The sequence is copied out before the reset, so the dispatcher sees exactly what arrived
                // and the parser is clean for whatever comes next.
                let c = Csi {
                    private: self.private,
                    inter: self.inter_first(),
                    fin: b,
                    params: self.params,
                    n: self.n,
                    colon: self.colon,
                };
                self.reset_sequence();
                self.state = State::Ground;
                self.csi_final(screen, c);
            }
            // `FF` inside a sequence is an index, not the pager page Ground makes of it.
            0x0C => screen.line_feed(),
            0x18 | 0x1A => {
                screen.ignore(1);
                self.reset_sequence();
                self.state = State::Ground;
            }
            0x1B => {
                screen.ignore(1);
                self.reset_sequence();
                self.state = State::Escape;
            }
            0x7F | 0x00 => screen.ignore(1),
            // A byte from outside the CSI grammar: the sequence is dead. Ignore it to its final byte
            // rather than reprinting its tail as text, which is how a truncated `ESC [ 1` plus a stray
            // high byte would otherwise smear digits across the screen.
            _ => self.reject_csi(screen),
        }
    }

    fn reject_csi(&mut self, screen: &mut Screen) {
        screen.ignore(1);
        self.state = State::CsiIgnore;
    }

    /// Commit the parameter being typed into its slot.
    fn close_param(&mut self) {
        if self.state == State::CsiEntry {
            self.state = State::CsiParam;
        }
        let v = self.cur.map(|v| v.min(MAX_PARAM) as u16);
        self.cur = None;
        self.digits = 0;
        if self.n < MAX_PARAMS {
            self.params[self.n] = v.unwrap_or(OMITTED);
            self.n += 1;
        } else {
            // Over the cap: drop the rest of the sequence rather than keep a partial parameter list, which
            // would apply a truncated `SGR` mid-list and paint the wrong colour.
            self.state = State::CsiIgnore;
        }
    }

    /// Parameter `i`, or `default` when it was omitted or absent.
    #[must_use]
    fn param(p: &[u16; MAX_PARAMS], n: usize, i: usize, default: u16) -> u16 {
        match p.get(i) {
            Some(&v) if i < n && v != OMITTED => v,
            _ => default,
        }
    }

    /// `ESC [ <private> <params> <inter> <final>`.
    fn csi_final(&mut self, screen: &mut Screen, c: Csi) {
        let one = |i: usize, d: u16| Self::param(&c.params, c.n, i, d);

        // An intermediate selects a different family with the same final byte.
        if c.inter != 0 {
            match (c.inter, c.fin) {
                (b' ', b'q') => {
                    // DECSCUSR. `0` and an omitted parameter mean "the terminal decides".
                    match CursorShape::from_sgr(one(0, 1)) {
                        Some(s) => screen.set_cursor_shape(s),
                        None => screen.ignore(2),
                    }
                }
                (b'"', b'p') => {
                    // DECSCA: mark the pen protected, which `DECSEL` then spares.
                    let on = one(0, 0) != 0;
                    screen.with_pen(move |a| {
                        if on {
                            a.set(flag::PROTECTED);
                        } else {
                            a.clear(flag::PROTECTED);
                        }
                    });
                }
                (b'!', b'p') => screen.soft_reset(),
                (b'$', b'p') => {
                    // DECRQSS: the program asked us to echo a setting back. Answering in the legal shape
                    // (with an invalid parameter) is what unblocks a program that waits for any reply;
                    // `0$r` says "no such parameter to report", which is true for everything we do not
                    // restorable-store.
                    screen.reply(b"\x1b[P0$r0;1\x1b\\");
                    screen.ignore(2);
                }
                (b' ', b't') => {
                    screen.ignore(2);
                    screen.emit(TermEvent::Unsupported("DEC locator / DECRQM space-t"));
                }
                (b'"', b'q') | (b'"', b'|') => {
                    screen.ignore(2);
                    screen.emit(TermEvent::Unsupported("DECSCS / DECUDK"));
                }
                _ => {
                    screen.ignore(2);
                    screen.emit(TermEvent::Unsupported("CSI intermediate"));
                }
            }
            return;
        }

        match c.fin {
            // Cursor movement. All clamped inside the screen by the screen, so a parameter of 65 535 is
            // simply "as far as it goes".
            b'A' => screen.move_cursor(-i32::from(one(0, 1)), 0),
            b'B' => screen.move_cursor(i32::from(one(0, 1)), 0),
            b'C' => screen.move_cursor(0, i32::from(one(0, 1))),
            b'D' => screen.move_cursor(0, -i32::from(one(0, 1))),
            // CNP and CNU: the column is kept because `move_cursor` takes a *delta* in both axes and a
            // zero column delta leaves it exactly where it was.
            b'E' => screen.move_cursor(i32::from(one(0, 1)), 0),
            b'F' => screen.move_cursor(-i32::from(one(0, 1)), 0),
            b'd' => screen.set_row(one(0, 1)),
            b'e' => screen.move_cursor(i32::from(one(0, 1)), 0),
            b'`' | b'G' => screen.set_col(one(0, 1)),
            b'a' => screen.move_cursor(0, i32::from(one(0, 1))),
            b',' => screen.move_cursor(0, -i32::from(one(0, 1))),
            b'+' => screen.move_cursor(0, i32::from(one(0, 1))),
            b'H' | b'f' => screen.set_position(one(0, 1), one(1, 1)),
            b'c' => match c.private {
                b'>' => screen.report_secondary_attributes(),
                b'=' => screen.report_tertiary_attributes(),
                _ => screen.report_device_attributes(),
            },
            b'n' => match one(0, 0) {
                5 => screen.report_ok(),
                // The enquiry `barehand-terminal` measured conhost blocking on (`barehand-terminal/src/pty.rs`). Answered,
                // never swallowed.
                6 => screen.report_cursor_position(c.private == b'?'),
                _ => {
                    screen.ignore(1);
                    screen.report_ok();
                }
            },
            b'J' => {
                if c.private == b'?' {
                    // DECSED: selective erase display. Modelled with the same protection rule as DECSEL, so
                    // it clears what is erasable rather than everything.
                    screen.erase_selective_display();
                } else {
                    screen.erase_display(one(0, 0));
                }
            }
            b'K' => {
                if c.private == b'?' {
                    screen.erase_selective();
                } else {
                    screen.erase_line(one(0, 0));
                }
            }
            b'L' => screen.insert_lines(one(0, 1)),
            b'M' => screen.delete_lines(one(0, 1)),
            b'@' => screen.insert_cells(usize::from(one(0, 1))),
            b'P' => screen.delete_cells(usize::from(one(0, 1))),
            b'X' => screen.erase_cells(usize::from(one(0, 1))),
            b'Z' => screen.tab_back(one(0, 1)),
            b'I' => {
                // CHT: n tabs forward. Bounded by the width, since a tab cannot advance more rows of stops
                // than there are columns.
                for _ in 0..one(0, 1).min(screen.cols()) {
                    screen.tab_forward();
                }
            }
            b'r' => {
                if c.private == b'?' {
                    screen.ignore(2);
                    screen.emit(TermEvent::Unsupported("DECSCRPM"));
                } else {
                    screen.set_region(one(0, 1), one(1, screen.rows()));
                }
            }
            b'g' => screen.clear_tab_stops(one(0, 0)),
            b'm' => self.sgr(screen, &c.params, c.n, c.colon),
            b'h' | b'l' => {
                let on = c.fin == b'h';
                if c.n == 0 {
                    // `ESC [ h` with no parameters: malformed. Counted, and no mode is touched — silently
                    // setting mode 0 would be a guess with visible consequences.
                    screen.ignore(1);
                }
                for i in 0..c.n {
                    let m = Self::param(&c.params, c.n, i, OMITTED);
                    if m != OMITTED {
                        screen.set_mode(c.private, m, on);
                    }
                }
            }
            // SCP / RCP: what `tput sc` and `tput rc` emit on a BSD-style terminfo, and what several
            // Windows shells reach for. They share the DECSC/DECRC slots, which is what xterm does and
            // what lets a program that mixes them still return to one place.
            b's' => screen.save_cursor(),
            b'u' => screen.restore_cursor(),
            b't' => {
                // Window manipulation. `8 ; rows ; cols t` is the request `barehand-terminal` observed as
                // `ESC [ 8 ; 24 ; 80 t`; the rest are reports the grid can answer truthfully.
                match one(0, 1) {
                    4 => {
                        // `CSI 4 ; height ; width t`: a request to set the window size **in pixels**. The
                        // cell metrics belong to the renderer, not to the child, so this is reported as an
                        // enquiry in cells (the nearest honest translation) and never applied.
                        screen.request_resize(one(1, screen.rows()), one(2, screen.cols()));
                    }
                    8 => screen.request_resize(one(1, screen.rows()), one(2, screen.cols())),
                    13 => screen.report_window_position(),
                    14 => screen.report_pixel_size(),
                    15 => screen.report_screen_size(),
                    18 => screen.report_cell_size(),
                    19 => screen.report_screen_cells(),
                    20 => screen.report_icon_name(),
                    21 => screen.report_title(),
                    22 | 23 => {
                        // Icon/title push and pop. A stack would be state a program can grow for free; the
                        // title itself is already modelled, so this is a counted no-op.
                        screen.ignore(1);
                    }
                    24 | 2 | 3 | 5 | 6 | 7 | 9 | 10 | 11 | 26 => screen.ignore(1),
                    _ => screen.ignore(1),
                }
            }
            b'q' => {
                // LED control: a software terminal has no LEDs.
                screen.ignore(1);
            }
            b'y' => {
                // DECTST "invoke confidence test": nothing to run, nothing to answer.
                screen.ignore(3);
            }
            b'|' => {
                // DECRQM: report a mode. Answering the ones we model is what stops a probing program waiting.
                screen.report_mode(one(0, 0), c.private);
            }
            b'b' => screen.repeat_last(one(0, 1)),
            b'~' => {
                // `CSI Pn ~` is a keyboard-status report from the *input* side in some terminals; from the
                // output side it is unassigned.
                screen.ignore(1);
            }
            _ => screen.ignore(1),
        }
    }

    // ---- SGR ------------------------------------------------------------------------------

    /// `ESC [ <params> m`.
    ///
    /// The list is walked with a mutable index because `38`, `48` and `58` *consume* their followers:
    /// `38;5;196` is one attribute, and a per-parameter loop would then read `5` as "slow blink" and `196`
    /// as an unknown code — the kind of wrong-colour bug that survives review because the colour is close.
    fn sgr(&mut self, screen: &mut Screen, p: &[u16; MAX_PARAMS], n: usize, colon: bool) {
        if n == 0 {
            // `ESC [ m` is `SGR 0`: the whole rendition resets, hyperlink included.
            screen.reset_pen();
            return;
        }
        let mut i = 0usize;
        while i < n {
            let Some(&raw) = p.get(i) else { break };
            // An omitted parameter inside a list (`ESC [ 1;m`) means 0, i.e. reset.
            let v = if raw == OMITTED { 0 } else { raw };
            match v {
                0 => screen.reset_pen(),
                1 => screen.with_pen(|a| a.set(flag::BOLD)),
                2 => screen.with_pen(|a| a.set(flag::DIM)),
                3 => screen.with_pen(|a| a.set(flag::ITALIC)),
                4 => screen.with_pen(|a| a.set(flag::UNDERLINE)),
                5 | 6 => screen.with_pen(|a| a.set(flag::BLINK)),
                7 => screen.with_pen(|a| a.set(flag::REVERSE)),
                8 => screen.with_pen(|a| a.set(flag::INVISIBLE)),
                9 => screen.with_pen(|a| a.set(flag::STRIKE)),
                // 21 is genuinely ambiguous: "double underline" in ISO 10181, "bold off" in the xterm
                // lineage. Bold-off is the safer reading, because a program that ends a heavy run with 21
                // otherwise leaves the rest of the session bold.
                21 | 22 => screen.with_pen(|a| {
                    a.clear(flag::BOLD);
                    a.clear(flag::DIM);
                }),
                23 => screen.with_pen(|a| a.clear(flag::ITALIC)),
                24 => screen.with_pen(|a| {
                    a.clear(flag::UNDERLINE);
                    a.ul = ColorWord::DEFAULT;
                }),
                25 => screen.with_pen(|a| a.clear(flag::BLINK)),
                27 => screen.with_pen(|a| a.clear(flag::REVERSE)),
                28 => screen.with_pen(|a| a.clear(flag::INVISIBLE)),
                29 => screen.with_pen(|a| a.clear(flag::STRIKE)),
                50..=52 => screen.with_pen(|a| a.set(flag::FRAMED)),
                54 => screen.with_pen(|a| a.clear(flag::FRAMED)),
                53 => screen.with_pen(|a| a.set(flag::OVERLINE)),
                55 => screen.with_pen(|a| a.clear(flag::OVERLINE)),
                58 => {
                    if let Some((w, used)) = color_param(p, n, i + 1, colon) {
                        screen.with_pen(move |a| a.ul = w);
                        i += used;
                    } else {
                        screen.ignore(1);
                    }
                }
                59 => screen.with_pen(|a| a.ul = ColorWord::DEFAULT),
                30..=37 => {
                    let idx = (v - 30) as u8;
                    screen.with_pen(move |a| a.fg = ColorWord::indexed(idx));
                }
                39 => screen.with_pen(|a| a.fg = ColorWord::DEFAULT),
                40..=47 => {
                    let idx = (v - 40) as u8;
                    screen.with_pen(move |a| a.bg = ColorWord::indexed(idx));
                }
                49 => screen.with_pen(|a| a.bg = ColorWord::DEFAULT),
                90..=97 => {
                    // Bright foreground: slots 8..15.
                    let idx = (v - 90 + 8) as u8;
                    screen.with_pen(move |a| a.fg = ColorWord::indexed(idx));
                }
                100..=107 => {
                    let idx = (v - 100 + 8) as u8;
                    screen.with_pen(move |a| a.bg = ColorWord::indexed(idx));
                }
                38 | 48 => {
                    let is_fg = v == 38;
                    if let Some((w, used)) = color_param(p, n, i + 1, colon) {
                        screen.with_pen(move |a| {
                            if is_fg {
                                a.fg = w;
                            } else {
                                a.bg = w;
                            }
                        });
                        i += used;
                    } else {
                        // A truncated `SGR 38` must not leave the pen half-set and must not swallow the rest
                        // of the list either: count it, move on by one parameter.
                        screen.ignore(1);
                    }
                }
                // `10..19` (character sets), `20` (blackletter), `26`, `50`, `73`/`74` (super/subscript)
                // and everything else: parsed as an unknown attribute, counted, skipped. A program sending
                // them is not broken and neither is the screen.
                _ => screen.ignore(1),
            }
            i += 1;
        }
    }

    // ---- OSC ------------------------------------------------------------------------------

    fn osc_byte(&mut self, screen: &mut Screen, b: u8) {
        match b {
            0x07 => self.commit_osc(screen),
            0x1B => self.state = State::OscEscape,
            0x18 | 0x1A => {
                // CAN/SUB abort the string: it is over, and what was collected is not a title.
                self.osc.clear();
                self.osc_full = false;
                self.state = State::Ground;
                screen.ignore(1);
            }
            0x00..=0x06 | 0x08..=0x1A | 0x1C..=0x1F => {
                // Other controls inside a string are dropped, not stored: a `BEL`-less stream must not be
                // able to smuggle a control character into the tab title.
                screen.ignore(1);
            }
            _ => {
                if self.osc_full {
                    screen.ignore(1);
                    return;
                }
                if self.osc.len() >= MAX_OSC {
                    self.osc_full = true;
                    screen.ignore(1);
                    return;
                }
                self.osc.push(b);
            }
        }
    }

    /// Parse and apply a finished OSC payload.
    fn commit_osc(&mut self, screen: &mut Screen) {
        let raw = std::mem::take(&mut self.osc);
        let truncated = self.osc_full;
        self.osc_full = false;
        self.state = State::Ground;
        // Decoded once, here. The bytes are UTF-8 by contract; a program that puts binary in an OSC gets a
        // lossy title rather than a panic, and a *torn* sequence cannot reach this point (the string is
        // still open, so the pending bytes stay pending).
        let payload = String::from_utf8(raw).unwrap_or_else(|e| String::from_utf8_lossy(&e.into_bytes()).into_owned());
        if truncated {
            // Over the cap: apply what was collected and count the loss, rather than discard a title the
            // person can see is truncated.
            screen.ignore(1);
        }
        let Some((code, rest)) = payload.split_once(';') else {
            // `OSC <code> ST` with no payload at all. `OSC 2` alone is how some prompts clear the title.
            match payload.as_str() {
                "0" | "1" | "2" => screen.set_title(String::new(), None),
                "8" => screen.set_hyperlink(None, None),
                _ => screen.ignore(1),
            }
            return;
        };
        match code {
            // `OSC 0` is "icon name *and* title", `OSC 2` is the title. Treating them alike is what xterm
            // does and what every shell prompt actually emits.
            "0" | "2" => screen.set_title(rest.to_owned(), None),
            "1" => screen.set_icon_name(rest.to_owned()),
            "52" => self.osc_clipboard(screen, rest),
            "8" => self.osc_hyperlink(screen, rest),
            "7" => {
                // `file://host/path`, emitted by shell integration to announce the working directory. Kept
                // as data for the dock's breadcrumb; the host part is meaningless locally and dropped.
                screen.note_cwd(rest);
            }
            "10" if rest == "?" => screen.reply(OSC_FG_QUERY_ANSWER),
            "11" if rest == "?" => screen.reply(OSC_BG_QUERY_ANSWER),
            // `OSC 4`/`5`/`6`/`12`/`104`/`110`/`112` and the `OSC 10`/`11` *set* forms restyle the palette.
            // Deliberately not honoured: the terminal's colours are Barehand's theme (`crate::theme::TERM_*`),
            // and a child process must not be able to repaint the user's chrome. Counted, so a program that
            // tried is visible. The `?` query forms of `10`/`11` above are read-only: they are answered with
            // those same theme colours and change nothing.
            "4" | "5" | "6" | "10" | "11" | "12" | "104" | "110" | "112" => {
                screen.ignore(payload.len() as u64);
                screen.emit(TermEvent::Unsupported("OSC palette"));
            }
            _ => screen.ignore(payload.len() as u64),
        }
    }

    /// `OSC 52 ; ps ; <base64|?> ST` — reported, never performed.
    fn osc_clipboard(&mut self, screen: &mut Screen, rest: &str) {
        let (ps, data) = rest.split_once(';').unwrap_or(("", rest));
        let credential = ps.chars().next().filter(|c| *c != 'p' && *c != 's');
        if data == "?" || data.is_empty() {
            // A request *for* the clipboard. Only the shell can answer that, and only if the user allows it.
            screen.clipboard_request(Some(if ps.is_empty() { 'p' } else { credential.unwrap_or('p') }), None);
            return;
        }
        match base64_decode(data) {
            Some(bytes) => {
                let text = String::from_utf8(bytes).unwrap_or_default();
                screen.clipboard_request(
                    Some(if ps.is_empty() { 'p' } else { credential.unwrap_or('p') }),
                    Some(text),
                );
            }
            None => {
                screen.ignore(data.len() as u64);
                screen.clipboard_request(Some(if ps.is_empty() { 'p' } else { credential.unwrap_or('p') }), None);
            }
        }
    }

    /// `OSC 8 ; params ; uri ST`.
    fn osc_hyperlink(&mut self, screen: &mut Screen, rest: &str) {
        let Some((params, url)) = rest.split_once(';') else {
            screen.ignore(1);
            return;
        };
        // Parameters are `key=value` pairs joined by `:`. Only `id` is defined by the specification, but a
        // future key must not invalidate the link, so unknown ones are read past and dropped.
        let mut id: Option<String> = None;
        for kv in params.split(':') {
            if let Some((k, v)) = kv.split_once('=')
                && k == "id"
                && !v.is_empty()
            {
                id = Some(v.to_owned());
            }
        }
        let url = url.trim();
        if url.is_empty() {
            // The closing form: every cell written from here on is unlinked.
            screen.set_hyperlink(None, None);
            return;
        }
        screen.set_hyperlink(Some(url), id);
    }
}

/// Answers to the read-only `OSC 10 ; ?` (foreground) and `OSC 11 ; ?` (background) colour queries.
///
/// A program asks what the terminal's default colours are so it can match its own painting to the pane;
/// as with the device-attributes enquiry, an unanswered query stalls the program, so these are answered
/// even though the palette *set* forms are refused. The values are Barehand's terminal theme colours
/// (`theme::TERM_FG` = `#e4e4e7`, `theme::TERM_BG` = `#111113`), the same in both app themes, in the
/// `rgb:rrrr/gggg/bbbb` form xterm uses (each 8-bit channel repeated into 16 bits). Sending a theme
/// colour back is read-only: the screen keeps using its own constants, so nothing here can repaint the
/// chrome.
const OSC_FG_QUERY_ANSWER: &[u8] = b"\x1b]10;rgb:e4e4/e4e4/e7e7\x1b\\";
const OSC_BG_QUERY_ANSWER: &[u8] = b"\x1b]11;rgb:1111/1111/1313\x1b\\";

/// Decode an indexed/truecolour SGR tail: `;5;n` or `;2;r;g;b`, in the semicolon or the colon grammar.
///
/// Returns the colour and how many *following* parameters it consumed, because the caller must skip them;
/// getting this off by one shifts every attribute after it in the same sequence.
#[must_use]
fn color_param(p: &[u16; MAX_PARAMS], n: usize, at: usize, colon: bool) -> Option<(ColorWord, usize)> {
    let kind = if at < n {
        match p.get(at) {
            Some(&OMITTED) | None => return None,
            Some(&v) => v,
        }
    } else {
        return None;
    };
    match kind {
        // `38;5;n` / `38:5:n`
        5 => {
            let idx = param_at(p, n, at + 1, 0);
            Some((ColorWord::indexed((idx & 0xFF) as u8), 2))
        }
        // `38;2;r;g;b`. In the colon grammar a colour-space id may precede the triple.
        2 => {
            let skip = if colon && n > at + 1 && param_at(p, n, at + 1, 0) == 1 {
                2
            } else {
                1
            };
            let r = param_at(p, n, at + skip, 0) as u8;
            let g = param_at(p, n, at + skip + 1, 0) as u8;
            let b = param_at(p, n, at + skip + 2, 0) as u8;
            Some((ColorWord::rgb(r, g, b), skip + 2))
        }
        _ => None,
    }
}

/// Parameter `i` of a captured list, or `default` when it was omitted or absent.
#[must_use]
fn param_at(p: &[u16; MAX_PARAMS], n: usize, i: usize, default: u16) -> u16 {
    match p.get(i) {
        Some(&v) if i < n && v != OMITTED => v,
        _ => default,
    }
}

/// Decode a UTF-8 sequence of known length. Malformed input yields `U+FFFD`; this cannot panic.
fn decode_utf8(buf: &[u8; 4], len: usize) -> char {
    let bytes = buf.get(..len).unwrap_or(buf);
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.chars().next())
        .unwrap_or('\u{FFFD}')
}

/// Minimal base64 (`A-Za-z0-9+/`, `=` padding, newlines tolerated) for OSC 52.
///
/// Hand-rolled rather than a dependency: twelve lines of table lookup, and the rules say a new crate needs
/// an argument. `None` on any character outside the alphabet, which the caller counts as a bad request.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(s.len() / 4 * 3 + 3);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for &b in s.as_bytes() {
        // Padding ends the data. Emitting the leftover bits as a byte is the classic off-by-one that turns
        // "aGk=" ("hi") into "hi\0", which then reaches the shell's clipboard as a trailing NUL.
        if b == b'=' {
            break;
        }
        let v = match b {
            b'\n' | b'\r' | b' ' => continue,
            // A byte outside the alphabet is not base64: `None` out, and the caller counts the request.
            _ => T.iter().position(|&c| c == b)? as u32,
        };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::{Line, TermEvent};

    /// Feed `bytes` to a fresh 10x2 screen through a fresh parser and return what the screen queued as
    /// answers plus any unsupported-palette events.
    fn feed(bytes: &[u8]) -> (Vec<u8>, Vec<TermEvent>) {
        let mut parser = Parser::new();
        let mut screen = Screen::new(10, 2);
        parser.advance(&mut screen, bytes);
        (screen.take_reply(), screen.take_events())
    }

    #[test]
    fn osc_10_and_11_queries_are_answered_with_the_theme_colours_for_both_terminators() {
        for (osc, expected) in [
            (&b"\x1b]10;?\x07"[..], &b"\x1b]10;rgb:e4e4/e4e4/e7e7\x1b\\"[..]),
            (&b"\x1b]11;?\x07"[..], &b"\x1b]11;rgb:1111/1111/1313\x1b\\"[..]),
            // The ST form (`ESC \`) of the same query answers identically: the reply always uses ST.
            (&b"\x1b]10;?\x1b\\"[..], &b"\x1b]10;rgb:e4e4/e4e4/e7e7\x1b\\"[..]),
            (&b"\x1b]11;?\x1b\\"[..], &b"\x1b]11;rgb:1111/1111/1313\x1b\\"[..]),
        ] {
            let (reply, events) = feed(osc);
            assert_eq!(reply, expected, "query {osc:?}");
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, TermEvent::Unsupported("OSC palette"))),
                "a `?` query is read-only, not a palette write: {events:?}"
            );
        }
    }

    #[test]
    fn a_split_osc_10_query_answers_once_when_the_terminator_arrives() {
        // The query can be cut anywhere on the pipe: half an OSC must not answer early, and the second
        // half must not lose the pending bytes.
        let mut parser = Parser::new();
        let mut screen = Screen::new(10, 2);
        parser.advance(&mut screen, b"\x1b]10;");
        assert!(screen.take_reply().is_empty(), "no terminator yet");
        parser.advance(&mut screen, b"?\x1b");
        assert!(screen.take_reply().is_empty(), "only an ESC, not ST yet");
        parser.advance(&mut screen, b"\\");
        assert_eq!(screen.take_reply(), b"\x1b]10;rgb:e4e4/e4e4/e7e7\x1b\\".to_vec());
        assert!(screen.take_reply().is_empty(), "answered exactly once");
    }

    #[test]
    fn osc_10_and_11_set_forms_stay_refused_and_emit_nothing() {
        // A child must not repaint the user's theme, and a colour *set* is not a query: no reply bytes.
        for osc in [
            &b"\x1b]10;#00ff00\x07"[..],
            &b"\x1b]11;#112233\x07"[..],
            &b"\x1b]10;#00ff00\x1b\\"[..],
            &b"\x1b]11;#112233\x1b\\"[..],
        ] {
            let (reply, events) = feed(osc);
            assert!(reply.is_empty(), "a set form must not answer: {osc:?} -> {reply:?}");
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, TermEvent::Unsupported("OSC palette"))),
                "the refusal must stay visible to the shell: {events:?}"
            );
        }
        // A non-`?` payload next to a valid query is still a set, not a query.
        let (reply, _) = feed(b"\x1b]10;?;#00ff00\x07");
        assert!(reply.is_empty(), "only the exact `?` payload answers: {reply:?}");
    }

    /// The text of visible row `i`, or empty when there is none.
    fn row(screen: &Screen, i: usize) -> String {
        screen.visible_line(i).map(Line::text).unwrap_or_default()
    }

    #[test]
    fn a_line_feed_inside_a_csi_is_executed_and_the_sequence_still_applies() {
        // A C0 control inside a control sequence is executed and the sequence carries on (ECMA-48), which
        // is what `escape` already does for the very same byte. A stream cut at a read boundary can put a
        // newline between a CSI's parameters and its final byte; rejecting it dropped the whole sequence
        // — here the `CUP` — and left `CsiIgnore` to eat everything up to the next `0x40..=0x7E` byte.
        let mut parser = Parser::new();
        let mut screen = Screen::new(10, 4);
        parser.advance(&mut screen, b"\x1b[2\n;3Hdone");
        assert_eq!(row(&screen, 1), "  done", "the CUP after the newline must still apply");
        assert_eq!(row(&screen, 0), "", "the newline executes, it prints nothing");
        assert_eq!(row(&screen, 2), "", "the newline executes, it prints nothing");
    }

    #[test]
    fn a_newline_between_a_csi_and_its_final_byte_still_completes_the_sequence() {
        // The same rule for the parameter list itself: `ESC [ 1` + `LF` + `m` is `SGR 1` with a line feed
        // executed on the way, not a dropped sequence. The pen is the observable half of that.
        let mut parser = Parser::new();
        let mut screen = Screen::new(10, 4);
        parser.advance(&mut screen, b"\x1b[1\nmX");
        assert_eq!(
            row(&screen, 1),
            "X",
            "the character after the sequence is printed on the next row"
        );
        let bold = screen
            .visible_line(1)
            .map(|l| l.cell(0).attrs.has(flag::BOLD))
            .unwrap_or(false);
        assert!(bold, "the CSI completed after the newline and set bold");
    }

    #[test]
    fn a_newline_after_a_torn_csi_still_moves_down() {
        // The shape a read boundary produces: half a CSI, then ordinary output. The half sequence may be
        // lost — what must not happen is the newline being swallowed with it, which left the rest of the
        // line painted on the row the sequence started on.
        let mut parser = Parser::new();
        let mut screen = Screen::new(10, 4);
        parser.advance(&mut screen, b"\x1b[38;5\nhi");
        // `h` is the sequence's final byte; the `i` after it is text, on the row the newline moved to.
        assert_eq!(
            row(&screen, 1),
            "i",
            "the newline inside the torn sequence must still execute"
        );
        assert_eq!(
            row(&screen, 0),
            "",
            "nothing was printed on the row the sequence started on"
        );
    }

    #[test]
    fn the_executed_c0_controls_agree_in_ground_and_inside_a_csi() {
        // The drift this guards against is real: `csi` had no `LF` (so a newline rejected the sequence),
        // read `HT` as a line feed, and `escape` dropped `BEL`. Every byte the shared table owns must
        // leave the cursor exactly where Ground leaves it, whether it arrives inside a CSI or not.
        for b in [0x07u8, 0x08, 0x09, 0x0A, 0x0B, 0x0D, 0x0E, 0x0F] {
            let mut ground = Screen::new(20, 4);
            Parser::new().advance(&mut ground, &[b]);

            let mut in_csi = Screen::new(20, 4);
            let mut parser = Parser::new();
            parser.advance(&mut in_csi, b"\x1b[1");
            parser.advance(&mut in_csi, &[b]);

            let (g, c) = (ground.cursor(), in_csi.cursor());
            assert_eq!((c.row, c.col), (g.row, g.col), "0x{b:02x} inside a CSI");
        }
    }

    #[test]
    fn a_tab_inside_a_csi_is_a_tab_and_the_sequence_still_completes() {
        // `HT` is a tab, not a line feed: reading it as one moved the cursor down a row and left the
        // column alone, which is neither of the two things it can mean.
        let mut parser = Parser::new();
        let mut screen = Screen::new(20, 4);
        parser.advance(&mut screen, b"\x1b[1\tm");
        let cursor = screen.cursor();
        assert_eq!(
            (cursor.row, cursor.col),
            (0, 7),
            "a tab from column 0 lands on the first stop"
        );
        parser.advance(&mut screen, b"X");
        assert_eq!(
            row(&screen, 0),
            "       X",
            "the sequence completed and the text followed the tab"
        );
        assert_eq!(row(&screen, 1), "", "no line feed happened");
    }

    #[test]
    fn a_form_feed_inside_a_sequence_indexes_one_line_instead_of_scrolling_a_page() {
        // Ground makes `FF` a pager page (documented, and pinned by a screen test). Inside a sequence it
        // is an index: scrolling a whole page because a form feed arrived between `ESC [` and its final
        // byte would throw away the screen the sequence was addressing.
        let mut parser = Parser::new();
        let mut screen = Screen::new(10, 4);
        parser.advance(&mut screen, b"\x1b[1\x0cm");
        assert_eq!(screen.cursor().row, 1, "one line down, not a page scroll");

        let mut in_escape = Screen::new(10, 4);
        let mut parser = Parser::new();
        parser.advance(&mut in_escape, b"\x1b\x0c");
        assert_eq!(in_escape.cursor().row, 1, "the same inside an escape sequence");
    }

    #[test]
    fn a_bell_inside_an_escape_sequence_executes_and_the_sequence_continues() {
        // It used to fall through to the catch-all, which counted the byte and *abandoned* the sequence,
        // so the `[2;2H` after it was printed as text instead of moving the cursor.
        let mut parser = Parser::new();
        let mut screen = Screen::new(10, 4);
        parser.advance(&mut screen, b"\x1b\x07[2;2HX");
        assert_eq!(row(&screen, 1), " X", "the CUP after the bell still applied");
        assert_eq!(row(&screen, 0), "", "the sequence was not printed as text");
    }

    #[test]
    fn a_c0_inside_a_rejected_sequence_still_executes_and_the_final_byte_stays_dropped() {
        // `CSI 1 ?` is invalid, so the sequence is dropped — but the newline after it is still a
        // newline, and the byte that finally ends the dropped sequence must still not be printed.
        let mut parser = Parser::new();
        let mut screen = Screen::new(10, 4);
        parser.advance(&mut screen, b"\x1b[1?\nX");
        assert_eq!(
            screen.cursor().row,
            1,
            "the newline executed even though the sequence was dropped"
        );
        assert_eq!(row(&screen, 0), "", "nothing was printed");
        assert_eq!(row(&screen, 1), "", "the final byte of a dropped sequence is not text");
    }

    #[test]
    fn a_c0_between_an_escape_intermediate_and_its_final_byte_executes() {
        // `ESC (` opens a charset designation; a newline between it and the final byte must execute,
        // must not abandon the designation, and must not print anything.
        let mut parser = Parser::new();
        let mut screen = Screen::new(10, 4);
        parser.advance(&mut screen, b"\x1b(\n0");
        assert_eq!(screen.cursor().row, 1, "the newline executed");
        assert_eq!(row(&screen, 0), "", "nothing was printed");
        assert_eq!(row(&screen, 1), "", "nothing was printed");
    }

    #[test]
    fn a_stray_text_byte_inside_an_escape_sequence_is_counted_not_printed() {
        // The state is still open, so a byte outside the escape grammar is not a character yet: it is
        // counted, not painted as text or as `U+FFFD`.
        let mut parser = Parser::new();
        let mut screen = Screen::new(10, 4);
        parser.advance(&mut screen, b"\x1b(\xe4\xb8\xad");
        assert_eq!(
            row(&screen, 0),
            "",
            "nothing may be printed inside an open escape sequence"
        );
        assert_eq!(screen.ignored_bytes(), 3, "each stray byte is counted instead");
    }
}
