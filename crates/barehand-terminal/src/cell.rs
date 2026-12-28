//! The cell: what one grid position holds, and the rendition that colours it.
//!
//! Two decisions here drive the rest of the crate:
//!
//! * **A cell is 32 bytes and `Copy`.** `Cell { ch: char, attrs: Attrs, marks: [char; 3] }` with `Attrs`
//!   packed to 16 bytes (three 4-byte colour words, one `u16` flag word, one `u16` link id), `ch` 4 bytes,
//!   and 12 bytes for a fixed three-slot inline tail of zero-width codepoints (`SPACER` marks an empty
//!   slot). A 120-column screen with a 2 000-line scrollback is then ~7.7 MB *before* any trimming, and
//!   [`crate::screen::Line`] stores only the cells it actually touched, so a real dock — mostly short
//!   prompt lines — costs a fraction of that. Nothing in this module is boxed, interned or
//!   reference-counted, because a screen is written ~10⁵ times a second by a compile and the pointer
//!   chase (or heap allocation per accented letter) would be the cost, not the paint. The inline tail
//!   is a fixed array rather than a small-string arena so a run of marks is bounded by construction and
//!   copying a cell never chases a pointer.
//! * **Style equality is value equality**, derived, not an id into a side table. Interning styles is what
//!   lets a run be a single integer, but it means a truecolor program (`yes '\e[38;2;N;N;Nm'`) grows a
//!   table forever or silently degrades colours when the table is capped. `Attrs` is `Eq`, so
//!   [`crate::screen::Line::row_runs`] can merge neighbours directly and the hostile-input question
//!   disappears: there is no style arena to grow.
//!
//! Colours are stored as a *specification* ([`ColorWord`]) rather than a resolved `egui::Color32`: the
//! same SGR slot must resolve against the injected theme ([`crate::render::Style`]) at paint time, so a
//! theme switch repaints without re-parsing a single byte.

use std::ops::Range;

/// The sentinel in [`Cell::ch`] marking "this column is the tail of a wide character".
///
/// `NUL` is never stored as text — the parser drops it as a C0 control — so it is free to
/// mean "not a character". A spacer is *not* a space: it must not be painted, must not be selectable as
/// text, and must travel with its head cell when a line is re-wrapped, or a CJK glyph splits in two.
pub const SPACER: char = '\u{0}';

/// Most zero-width codepoints one base cell retains after its base character.
///
/// Three covers stacked Vietnamese tones such as `ệ` (`e` + U+0323 + U+0302) with a slot to spare.
/// Excess marks are dropped rather than stored: a hostile stream of combining characters must cost a
/// constant per cell, never memory.
pub const MAX_MARKS: usize = 3;

/// Blank cell: a space with the default rendition and no link.
pub const BLANK: Cell = Cell::new(' ', Attrs::DEFAULT);

/// A colour as the terminal was *told* to paint it, packed into 32 bits.
///
/// Encoding, chosen so that `Default` is the all-bits-zero value (a blank line is therefore a zeroed
/// alloc, and `PartialEq` on the word answers "is this the default?" with no branch):
///
/// | bits | meaning |
/// |---|---|
/// | `31` | set ⇒ 24-bit truecolor, low 24 bits are `0xRRGGBB` |
/// | `30` | set ⇒ indexed palette slot, low 8 bits are the index |
/// | `0` | both clear ⇒ the theme's default foreground or background |
///
/// The 256-colour and truecolor slots stay unresolved here on purpose: `Indexed(9)` is *bright red* in
/// one theme and a user's own hue in another, and the answer lives in [`crate::render::Style`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ColorWord(pub u32);

const RGB_TAG: u32 = 1 << 31;
const IDX_TAG: u32 = 1 << 30;

impl ColorWord {
    /// The theme's default for this role (foreground or background).
    pub const DEFAULT: Self = ColorWord(0);

    /// An entry of the 256-slot palette. `0..=255`, so the whole ANSI range fits without clamping.
    #[must_use]
    pub const fn indexed(i: u8) -> Self {
        ColorWord(IDX_TAG | i as u32)
    }

    /// A direct colour. Alpha does not exist in a VT stream; `SGR 38;2` has no notion of transparency.
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        ColorWord(RGB_TAG | ((r as u32) << 16) | ((g as u32) << 8) | b as u32)
    }

    #[must_use]
    pub const fn is_default(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn is_indexed(self) -> bool {
        self.0 & IDX_TAG != 0 && self.0 & RGB_TAG == 0
    }

    /// The palette slot, when this is one. Out-of-range words answer `None` rather than clamping to
    /// slot 0, because slot 0 is *black* and a bogus index silently becoming black is a wrong colour.
    #[must_use]
    pub const fn as_indexed(self) -> Option<u8> {
        if self.is_indexed() {
            Some((self.0 & 0xFF) as u8)
        } else {
            None
        }
    }

    /// `(r, g, b)` when this is a direct colour.
    #[must_use]
    pub const fn as_rgb(self) -> Option<(u8, u8, u8)> {
        if self.0 & RGB_TAG != 0 {
            Some((
                ((self.0 >> 16) & 0xFF) as u8,
                ((self.0 >> 8) & 0xFF) as u8,
                (self.0 & 0xFF) as u8,
            ))
        } else {
            None
        }
    }
}

/// Rendition attribute bits. The numbering follows the SGR parameter that sets each one, so
/// "what does `SGR 24` clear?" is answerable by reading the constant, not by hunting a match arm.
pub mod flag {
    /// `SGR 1` — heavy weight. Also brightens the 0..7 palette slots in the classic scheme.
    pub const BOLD: u16 = 1 << 0;
    /// `SGR 2` — faint. Rendered as a dimmed colour, since a monospace face has no "light" cut.
    pub const DIM: u16 = 1 << 1;
    /// `SGR 3` — italic (an oblique of the mono face; egui synthesises it).
    pub const ITALIC: u16 = 1 << 2;
    /// `SGR 4` — underline.
    pub const UNDERLINE: u16 = 1 << 3;
    /// `SGR 5` or `SGR 6` — blink. Stored, not animated: the dock paints on demand, and an animation
    /// timer would keep an idle terminal repainting.
    pub const BLINK: u16 = 1 << 4;
    /// `SGR 7` — swap foreground and background.
    pub const REVERSE: u16 = 1 << 5;
    /// `SGR 8` — invisible: the cell keeps its column and background, its glyph is not drawn.
    pub const INVISIBLE: u16 = 1 << 6;
    /// `SGR 9` — crossed out.
    pub const STRIKE: u16 = 1 << 7;
    /// `SGR 53` — overline.
    pub const OVERLINE: u16 = 1 << 8;
    /// Set by `CSI " p` (DECSCA) with a non-zero parameter. [`crate::screen::Line::erase_selective`]
    /// leaves these alone; every other eraser overwrites them, which is the documented deviation.
    pub const PROTECTED: u16 = 1 << 9;
    /// `SGR 51`/`52` — framed/encircled. Kept as "draw a box" rather than dropped, so a build system
    /// that frames an error is visibly framed.
    pub const FRAMED: u16 = 1 << 10;
}

/// One cell's rendition: colours, attributes, and its hyperlink slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Attrs {
    /// Glyph ink.
    pub fg: ColorWord,
    /// Glyph ground. `ColorWord::DEFAULT` means "the screen background", not "transparent black".
    pub bg: ColorWord,
    /// Underline colour (`SGR 58`), defaulting to the ink when unset.
    pub ul: ColorWord,
    /// `OR` of the [`flag`] bits.
    pub flags: u16,
    /// Index into the screen's link table, or [`NO_LINK`].
    pub link: u16,
}

/// The "no hyperlink" value of [`Attrs::link`].
pub const NO_LINK: u16 = 0;

impl Default for Attrs {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl Attrs {
    /// The rendition a cleared cell and a fresh screen carry.
    pub const DEFAULT: Self = Attrs {
        fg: ColorWord::DEFAULT,
        bg: ColorWord::DEFAULT,
        ul: ColorWord::DEFAULT,
        flags: 0,
        link: NO_LINK,
    };

    #[must_use]
    pub const fn has(self, f: u16) -> bool {
        self.flags & f != 0
    }

    /// Set `f`. Idempotent, so a program that repeats `SGR 1` costs nothing extra.
    pub fn set(&mut self, f: u16) {
        self.flags |= f;
    }

    /// The rendition of a cell cleared by an eraser: only the current ground survives, exactly like
    /// the reference terminal's `bgOnly()`. Ink, underline, flags and links belong to text that is
    /// being erased and must not become blank cells whose colour or reverse video lingers after
    /// `clear`.
    #[must_use]
    pub const fn bg_only(self) -> Self {
        Self {
            fg: ColorWord::DEFAULT,
            bg: self.bg,
            ul: ColorWord::DEFAULT,
            flags: 0,
            link: NO_LINK,
        }
    }

    /// Clear `f`.
    pub fn clear(&mut self, f: u16) {
        self.flags &= !f;
    }

    /// `SGR 0`: the default rendition, and — per the standard — the hyperlink too, which is why
    /// `ESC [ 0 m` between two `\e]8;;url\a` runs must not leak the first link into the second.
    pub fn reset(&mut self) {
        *self = Self::DEFAULT;
    }
}

/// One grid position.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    /// The grapheme cluster's base character. [`SPACER`] for the tail of a wide character.
    pub ch: char,
    /// Its rendition.
    pub attrs: Attrs,
    /// Zero-width codepoints that ride on `ch`, packed from index 0 with [`SPACER`] in empty slots.
    /// Private so construction goes through [`Cell::new`], which guarantees every unused slot is
    /// `SPACER` and derived equality never compares garbage tails.
    marks: [char; MAX_MARKS],
}

impl Default for Cell {
    fn default() -> Self {
        BLANK
    }
}

impl Cell {
    /// A cell holding `ch` with rendition `attrs`.
    #[must_use]
    pub const fn new(ch: char, attrs: Attrs) -> Self {
        Cell {
            ch,
            attrs,
            marks: [SPACER; MAX_MARKS],
        }
    }

    /// An empty cell in the given rendition — used when clearing a line with a coloured background,
    /// which is what `SGR 41m` + erase looks like and the reason blank is not one constant.
    #[must_use]
    pub const fn blank_with(attrs: Attrs) -> Self {
        Cell {
            ch: ' ',
            attrs,
            marks: [SPACER; MAX_MARKS],
        }
    }

    /// The tail half of a double-width glyph: occupies a column, paints nothing.
    #[must_use]
    pub const fn is_spacer(self) -> bool {
        self.ch == SPACER
    }

    /// Anything a human would call whitespace, spacer included. Used by the tail trim and by
    /// "does this row need repainting at all". A space carrying a mark paints that mark, so it is not
    /// blank.
    #[must_use]
    pub fn is_blank(self) -> bool {
        self.is_spacer() || (self.ch == ' ' && !self.has_marks())
    }

    /// The columns this cell occupies on screen: `2` for a wide glyph, `0` for a spacer tail, `1`
    /// otherwise. Marks retained in the cell ride on its base and add no columns.
    ///
    /// A wide head counts its own tail, so the head and its spacer are not double-counted and the relation
    /// needs no lookahead: [`crate::reflow`] can chunk a row by summing this, and an orphan spacer left by
    /// `DCH` or a clip occupies nothing rather than shifting the row a column.
    #[must_use]
    pub fn columns(self) -> u16 {
        if self.ch == SPACER {
            0
        } else {
            char_width(self.ch).max(1)
        }
    }

    /// Append a zero-width codepoint after the marks already retained on this cell. Answers `false`
    /// (dropping it) when all [`MAX_MARKS`] slots are full or for the spacer sentinel itself.
    pub fn push_mark(&mut self, c: char) -> bool {
        if c == SPACER {
            return false;
        }
        if let Some(slot) = self.marks.iter_mut().find(|slot| **slot == SPACER) {
            *slot = c;
            true
        } else {
            false
        }
    }

    /// Whether any zero-width codepoint is retained after the base character.
    #[must_use]
    pub fn has_marks(self) -> bool {
        self.marks != [SPACER; MAX_MARKS]
    }

    /// UTF-8 byte length of the base character plus its retained marks.
    #[must_use]
    pub fn text_len(self) -> usize {
        self.ch.len_utf8()
            + self
                .marks
                .iter()
                .filter(|&&m| m != SPACER)
                .map(|m| m.len_utf8())
                .sum::<usize>()
    }

    /// Append the base character followed by its retained marks to `out`. Spacers are skipped by the
    /// caller, never stored as text here.
    pub fn push_text(self, out: &mut String) {
        out.push(self.ch);
        for &mark in &self.marks {
            if mark != SPACER {
                out.push(mark);
            }
        }
    }
}

/// A horizontal run of cells that share one rendition.
///
/// This is the renderer's unit. Painting a row cell-by-cell means one `egui` text element per glyph:
/// 120 columns × 30 rows = 3 600 galleys a frame, which blows the frame budget in the
/// layout pass. With runs, a row is typically 2–4 segments (prompt, path, text, maybe a colour change)
/// and becomes exactly one `LayoutJob` whose sections reference byte ranges of the row's own string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    /// The shared rendition.
    pub attrs: Attrs,
    /// Byte range into the row text produced alongside it by
    /// [`crate::screen::Line::row_runs`]. Feeding these straight to `LayoutSection` is the whole point:
    /// egui 0.37's `LayoutJob::sections` take byte ranges of `job.text`.
    pub bytes: Range<usize>,
    /// First column the run occupies, for pixel placement (`x = origin + col * cell_w`).
    pub col: u16,
    /// Columns the run spans, counting a wide character's tail cell. `bytes.len()` cannot answer this:
    /// a CJK glyph is three bytes, one character and two columns.
    pub columns: u16,
}

impl Run {
    /// The column just past the run's last cell, saturating because a malformed caller must not wrap.
    #[must_use]
    pub fn end_col(&self) -> u16 {
        self.col.saturating_add(self.columns)
    }
}

/// The display width in terminal columns: zero for attached marks, two for wide glyphs, else one.
///
/// Hand-rolled rather than a `unicode-width` dependency, for two reasons. The rules say no new crates
/// without arguing it first, and the argument is weak here: a terminal needs the *category*, not a
/// general shaping engine, and the ranges that answer it are stable. What is deliberately **not**
/// attempted — and what the crate says out loud — is full grapheme segmentation or shaping: a
/// zero-width codepoint attaches to its base cell (up to [`MAX_MARKS`], no new column), and emoji
/// sequences render as their base glyph with its retained selectors/joiners rather than a separately
/// fused glyph. That is a visual degradation on a family emoji, not a corrupted screen.
#[must_use]
pub fn char_width(c: char) -> u16 {
    if c.is_ascii() {
        return 1;
    }
    let cp = u32::from(c);
    // Combining marks, zero-width space/joiner, variation selectors and layout controls take no column.
    if matches!(cp,
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2
        | 0x05C4..=0x05C5 | 0x05C7 | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670
        | 0x093A | 0x093C | 0x0941..=0x0948 | 0x094D | 0x0951..=0x0957
        | 0x1160..=0x11FF | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F
        | 0x20D0..=0x20F0 | 0x302A..=0x302D | 0x3099..=0x309A | 0xFE00..=0xFE0F
        | 0xFE20..=0xFE2F | 0xFEFF | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F
        | 0xE0100..=0xE01EF
    ) {
        return 0;
    }
    // The wide + fullwidth ranges, from the East_Asian_Width property as `wcwidth(3)` uses it: Hangul
    // jamo that occupy a pair, the CJK blocks, the fullwidth forms, and the emoji planes.
    const WIDE: &[(u32, u32)] = &[
        (0x1100, 0x115F),
        (0x231A, 0x231B),
        (0x2329, 0x232A),
        (0x23E9, 0x23EC),
        (0x23F0, 0x23F0),
        (0x23F3, 0x23F3),
        (0x25FD, 0x25FE),
        (0x2614, 0x2615),
        (0x2648, 0x2653),
        (0x267F, 0x267F),
        (0x2693, 0x2693),
        (0x26A1, 0x26A1),
        (0x26AA, 0x26AB),
        (0x26BD, 0x26BE),
        (0x26C4, 0x26C5),
        (0x26CE, 0x26CE),
        (0x26D4, 0x26D4),
        (0x26EA, 0x26EA),
        (0x26F2, 0x26F3),
        (0x26F5, 0x26F5),
        (0x26FA, 0x26FA),
        (0x26FD, 0x26FD),
        (0x2705, 0x2705),
        (0x270A, 0x270B),
        (0x2728, 0x2728),
        (0x274C, 0x274C),
        (0x274E, 0x274E),
        (0x2753, 0x2755),
        (0x2757, 0x2757),
        (0x2795, 0x2797),
        (0x27B0, 0x27B0),
        (0x27BF, 0x27BF),
        (0x2B1B, 0x2B1C),
        (0x2B50, 0x2B50),
        (0x2B55, 0x2B55),
        (0x2E80, 0x303E),
        (0x3041, 0x33FF),
        (0x3400, 0x4DBF),
        (0x4E00, 0x9FFF),
        (0xA000, 0xA4CF),
        (0xA960, 0xA97F),
        (0xAC00, 0xD7A3),
        (0xF900, 0xFAFF),
        (0xFE10, 0xFE19),
        (0xFE30, 0xFE6F),
        (0xFF00, 0xFF60),
        (0xFFE0, 0xFFE6),
        (0x16FE0, 0x16FE4),
        (0x17000, 0x18AFF),
        (0x1B000, 0x1B16F),
        (0x1F004, 0x1F004),
        (0x1F0CF, 0x1F0CF),
        (0x1F18E, 0x1F18E),
        (0x1F191, 0x1F19A),
        (0x1F200, 0x1F320),
        (0x1F32D, 0x1F335),
        (0x1F337, 0x1F37C),
        (0x1F37E, 0x1F393),
        (0x1F3A0, 0x1F3CA),
        (0x1F3CF, 0x1F3D3),
        (0x1F3E0, 0x1F3F0),
        (0x1F3F4, 0x1F3F4),
        (0x1F3F8, 0x1F43E),
        (0x1F440, 0x1F440),
        (0x1F442, 0x1F4FC),
        (0x1F4FF, 0x1F53D),
        (0x1F54B, 0x1F54E),
        (0x1F550, 0x1F567),
        (0x1F57A, 0x1F57A),
        (0x1F595, 0x1F596),
        (0x1F5A4, 0x1F5A4),
        (0x1F5FB, 0x1F64F),
        (0x1F680, 0x1F6C5),
        (0x1F6CC, 0x1F6CC),
        (0x1F6D0, 0x1F6D2),
        (0x1F6D5, 0x1F6D7),
        (0x1F6DC, 0x1F6DF),
        (0x1F6EB, 0x1F6EC),
        (0x1F6F4, 0x1F6FC),
        (0x1F7E0, 0x1F7EB),
        (0x1F7F0, 0x1F7F0),
        (0x1F90C, 0x1F93A),
        (0x1F93C, 0x1F945),
        (0x1F947, 0x1F9FF),
        (0x1FA70, 0x1FA7C),
        (0x1FA80, 0x1FA89),
        (0x1FA8F, 0x1FAC6),
        (0x1FACE, 0x1FADC),
        (0x1FADF, 0x1FAE9),
        (0x1FAF0, 0x1FAF8),
        (0x20000, 0x2FFFD),
        (0x30000, 0x3FFFD),
    ];
    let at = WIDE.partition_point(|&(_, end)| end < cp);
    if WIDE.get(at).is_some_and(|&(start, _)| cp >= start) {
        2
    } else {
        1
    }
}

/// Cursor advance of one codepoint, including zero for an attached mark.
#[must_use]
pub fn cell_advance(c: char) -> u16 {
    char_width(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cell_is_32_bytes_copy_and_stores_marks_in_line() {
        assert_eq!(std::mem::size_of::<Cell>(), 32);
        let red = Attrs {
            fg: ColorWord::indexed(1),
            ..Attrs::DEFAULT
        };
        let mut cell = Cell::new('e', red);
        assert!(!cell.is_blank());
        assert!(!cell.has_marks());
        assert_eq!(cell.text_len(), 1);

        for _ in 0..MAX_MARKS {
            assert!(cell.push_mark('\u{301}'));
        }
        assert!(!cell.push_mark('\u{308}'), "excess marks are refused");
        assert_eq!(cell.ch, 'e');
        assert_eq!(cell.attrs, red, "marks keep the base cell's rendition");
        assert_eq!(cell.columns(), 1, "marks add no columns");
        assert_eq!(cell.text_len(), 1 + '\u{301}'.len_utf8() * MAX_MARKS);
        let mut text = String::new();
        cell.push_text(&mut text);
        assert_eq!(text, "e\u{301}\u{301}\u{301}");

        let other = Cell::new('e', red);
        assert_ne!(cell, other, "equality distinguishes retained marks");
        assert_eq!(other, Cell::new('e', red));
        let mut blank_with_mark = Cell::blank_with(Attrs::DEFAULT);
        blank_with_mark.push_mark('\u{301}');
        assert!(!blank_with_mark.is_blank(), "a marked space paints a mark");
        assert!(!blank_with_mark.push_mark(SPACER));
    }
}
