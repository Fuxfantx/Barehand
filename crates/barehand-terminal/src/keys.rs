//! Turning what the person typed into the bytes the child asked to be sent.
//!
//! The shell integration contract puts key encoding on the shell's side of the
//! line, and gives it the three facts it needs to do so: [`Screen::app_cursor_keys`],
//! [`Screen::bracketed_paste`] and [`Screen::mouse`]. The dock is the thing holding
//! those modes — it is the only place that knows both the keystroke and the mode — so the encoder lives
//! here as pure functions and the shell calls them. Nothing in this module touches a screen, a pty or a
//! clock: it maps input to bytes, which is exactly what a test can pin down.
//!
//! # Why the answers have the shapes they have
//!
//! * **Enter is `\r`, not `\n`.** A terminal line ends with a carriage return; `LNM` (`ANSI 20`) is the
//!   mode that adds a line feed. Sending
//!   `\n` to a shell echoes `^J`.
//! * **Backspace is `0x7f`.** `^H` is Ctrl+H and every modern shell binds completion to it; a backspace
//!   that arrives as `0x08` deletes nothing and eats a keystroke.
//! * **Application cursor keys are `ESC O A`, not `ESC [ A`.** `DECCKM` (`CSI ? 1 h`) is what makes `less`
//!   and `vim` read the arrow keys at all; encoding the normal form anyway is a caret that does not move.
//! * **A paste is wrapped only when the child asked.** `?2004` means "tell me a paste from a typed
//!   newline", and wrapping when nobody set the mode prints `ESC [ 2 0 0 ~` as text into the child's
//!   input.

use bh_shterm::Screen;
use egui::{Key, Modifiers};

/// `ESC`. The prefix of every sequence here, and `Ctrl+[` on its own.
const ESC: u8 = 0x1b;
/// Carriage return: what Enter sends.
const CR: u8 = 0x0d;
/// `DEL`: what Backspace sends on every terminal made this century.
const DEL: u8 = 0x7f;

/// The three modes the encoder needs, read off the screen in one pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Modes {
    /// `DECCKM` (`CSI ? 1`): arrows send `ESC O A` rather than `ESC [ A`.
    pub app_cursor: bool,
    /// `?2004`: a paste is bracketed.
    pub bracketed_paste: bool,
    /// `ANSI 20` (`LNM`): a line feed also returns the carriage.
    pub line_feed_newline: bool,
}

impl Modes {
    /// The modes as the child last set them.
    #[must_use]
    pub fn of(screen: &Screen) -> Self {
        Modes {
            app_cursor: screen.app_cursor_keys(),
            bracketed_paste: screen.bracketed_paste(),
            line_feed_newline: screen.line_feed_newline(),
        }
    }
}

/// The modifier field xterm puts in `CSI 1 ; <n> ` for a modified key: `1 + shift + 2·alt + 4·ctrl`.
#[must_use]
fn mod_field(m: Modifiers) -> u8 {
    1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.ctrl)
}

/// Whether a modifier set is bare enough that the key sends its plain sequence.
#[must_use]
fn plain(m: Modifiers) -> bool {
    !m.ctrl && !m.alt && !m.shift
}

/// A named key's bytes, or `None` when the key carries no text of its own.
///
/// `shift` on a cursor key is reported (`ESC [ 1 ; 2 C`) because `less` and `vim` distinguish it; an
/// unmodified one sends the short form every terminal has always understood.
#[must_use]
pub fn key_bytes(key: Key, m: &Modifiers, modes: Modes) -> Option<Vec<u8>> {
    let mut buf = [0; 7];
    encode_key(key, *m, modes, &mut buf).map(<[u8]>::to_vec)
}

/// The longest supported sequence is CSI nn ; m ~. The dock copies it straight into
/// its bounded input queue, without allocating a temporary vector for each keypress.
pub(crate) fn encode_key(key: Key, m: Modifiers, modes: Modes, buf: &mut [u8; 7]) -> Option<&[u8]> {
    // Ctrl on a letter is a control code, not a sequence: `Ctrl+C` is `0x03` because that is what the
    // kernel reads as an interrupt, and no escape spelling will do instead. With Alt in front, the meta
    // prefix goes first, which is xterm's `ESC` + code pair.
    if m.ctrl
        && let Some(b) = ctrl_byte(key)
    {
        buf[..2].copy_from_slice(&[ESC, b]);
        return Some(&buf[usize::from(!m.alt)..2]);
    }
    // Alt is either a Meta prefix for a literal byte or part of a CSI modifier, never both.
    let literal = |out: &mut [u8; 7], bytes: &[u8]| {
        let start = usize::from(m.alt);
        out[0] = ESC;
        out[start..start + bytes.len()].copy_from_slice(bytes);
        start + bytes.len()
    };
    let final_key = |out: &mut [u8; 7], final_, ss3| {
        if plain(m) {
            out[..3].copy_from_slice(&[ESC, if ss3 { b'O' } else { b'[' }, final_]);
            3
        } else {
            out[..6].copy_from_slice(&[ESC, b'[', b'1', b';', b'0' + mod_field(m), final_]);
            6
        }
    };
    let numbered = |out: &mut [u8; 7], number: &[u8]| {
        let end = number.len() + 2;
        out[..2].copy_from_slice(b"\x1b[");
        out[2..end].copy_from_slice(number);
        if plain(m) {
            out[end] = b'~';
            end + 1
        } else {
            out[end..end + 3].copy_from_slice(&[b';', b'0' + mod_field(m), b'~']);
            end + 3
        }
    };
    let len = match key {
        Key::Enter if modes.line_feed_newline => literal(buf, b"\r\n"),
        Key::Enter => literal(buf, &[CR]),
        Key::Backspace => literal(buf, &[DEL]),
        Key::Tab if m.shift => literal(buf, b"\x1b[Z"),
        Key::Tab => literal(buf, b"\t"),
        Key::Space => literal(buf, b" "),
        Key::Escape => literal(buf, &[ESC]),
        Key::ArrowUp => final_key(buf, b'A', modes.app_cursor),
        Key::ArrowDown => final_key(buf, b'B', modes.app_cursor),
        Key::ArrowRight => final_key(buf, b'C', modes.app_cursor),
        Key::ArrowLeft => final_key(buf, b'D', modes.app_cursor),
        Key::Home => final_key(buf, b'H', modes.app_cursor),
        Key::End => final_key(buf, b'F', modes.app_cursor),
        Key::Insert => numbered(buf, b"2"),
        Key::Delete => numbered(buf, b"3"),
        Key::PageUp => numbered(buf, b"5"),
        Key::PageDown => numbered(buf, b"6"),
        Key::F1 => final_key(buf, b'P', true),
        Key::F2 => final_key(buf, b'Q', true),
        Key::F3 => final_key(buf, b'R', true),
        Key::F4 => final_key(buf, b'S', true),
        Key::F5 => numbered(buf, b"15"),
        Key::F6 => numbered(buf, b"17"),
        Key::F7 => numbered(buf, b"18"),
        Key::F8 => numbered(buf, b"19"),
        Key::F9 => numbered(buf, b"20"),
        Key::F10 => numbered(buf, b"21"),
        Key::F11 => numbered(buf, b"23"),
        Key::F12 => numbered(buf, b"24"),
        _ => return None,
    };
    Some(&buf[..len])
}

/// A printable run, as the child wants it. Enter is not included: `egui` sends `Key::Enter` separately.
#[must_use]
pub fn text_bytes(text: &str, m: &Modifiers) -> Vec<u8> {
    if !m.ctrl && !m.alt {
        return text.as_bytes().to_vec();
    }
    let mut out = Vec::with_capacity(text.len() + 2);
    append_text(&mut out, text, *m);
    out
}

pub(crate) fn append_text(out: &mut Vec<u8>, text: &str, m: Modifiers) {
    for ch in text.chars() {
        if m.alt {
            out.push(ESC);
        }
        if m.ctrl {
            // Ctrl+letter on a layout where the letter arrives as text rather than as a key event.
            if let Some(b) = ctrl_char(ch) {
                out.push(b);
                continue;
            }
        }
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }
}

/// A paste, bracketed only if the child asked for it (`?2004`).
///
/// Newlines inside a paste are `\r` for the same reason Enter is: this is a terminal, and a line feed
/// that the program did not ask for is a line the child has to tolerate rather than a line it reads.
#[must_use]
pub fn paste_bytes(text: &str, modes: Modes) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + paste_overhead(modes));
    append_paste(&mut out, text, modes);
    out
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

pub(crate) fn paste_overhead(modes: Modes) -> usize {
    if modes.bracketed_paste {
        PASTE_START.len() + PASTE_END.len()
    } else {
        0
    }
}

pub(crate) fn append_paste(out: &mut Vec<u8>, text: &str, modes: Modes) {
    if modes.bracketed_paste {
        out.extend_from_slice(PASTE_START);
    }
    // Copy UTF-8 spans directly. Only a bare LF needs rewriting; CRLF is one line ending.
    for part in text.split_inclusive('\n') {
        if let Some(body) = part.strip_suffix('\n') {
            out.extend_from_slice(body.strip_suffix('\r').unwrap_or(body).as_bytes());
            out.push(CR);
        } else {
            out.extend_from_slice(part.as_bytes());
        }
    }
    if modes.bracketed_paste {
        out.extend_from_slice(PASTE_END);
    }
}

/// `^C`: the bar's interrupt button and the Ctrl+C chord are the same byte, and 0x03 is what the kernel
/// turns into a `CTRL_C_EVENT` for the child's console. A button that sent the two characters `^C`
/// instead would type them into the prompt.
pub const INTERRUPT: &[u8] = &[0x03];

/// [`INTERRUPT`] as an owned vector, for a caller appending to a queue.
#[must_use]
pub fn interrupt() -> Vec<u8> {
    INTERRUPT.to_vec()
}

/// The bytes for `Ctrl` plus a named key, where one exists.
#[must_use]
pub(crate) fn ctrl_byte(key: Key) -> Option<u8> {
    let letter = match key {
        Key::A => 'a',
        Key::B => 'b',
        Key::C => 'c',
        Key::D => 'd',
        Key::E => 'e',
        Key::F => 'f',
        Key::G => 'g',
        Key::H => 'h',
        Key::I => 'i',
        Key::J => 'j',
        Key::K => 'k',
        Key::L => 'l',
        Key::M => 'm',
        Key::N => 'n',
        Key::O => 'o',
        Key::P => 'p',
        Key::Q => 'q',
        Key::R => 'r',
        Key::S => 's',
        Key::T => 't',
        Key::U => 'u',
        Key::V => 'v',
        Key::W => 'w',
        Key::X => 'x',
        Key::Y => 'y',
        Key::Z => 'z',
        Key::OpenBracket => '[',
        Key::Space => ' ',
        Key::Slash => '/',
        Key::Backslash => '\\',
        Key::CloseBracket => ']',
        Key::Minus => '_',
        Key::Quote => '\'',
        Key::Backtick => '`',
        Key::Semicolon => ';',
        _ => return None,
    };
    ctrl_char(letter)
}

/// The control code a letter stands for under `Ctrl`: `Ctrl+A` is `0x01` … `Ctrl+Z` is `0x1a`.
#[must_use]
fn ctrl_char(c: char) -> Option<u8> {
    let lower = c.to_ascii_lowercase();
    if lower.is_ascii_lowercase() {
        return Some(u8::try_from(lower).ok()? - b'a' + 1);
    }
    match lower {
        ' ' | '@' => Some(0x00),
        '[' => Some(ESC),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' | '-' | '/' => Some(0x1f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NORMAL: Modes = Modes {
        app_cursor: false,
        bracketed_paste: false,
        line_feed_newline: false,
    };
    const APP: Modes = Modes {
        app_cursor: true,
        bracketed_paste: false,
        line_feed_newline: false,
    };
    const BRACKET: Modes = Modes {
        app_cursor: false,
        bracketed_paste: true,
        line_feed_newline: false,
    };

    fn s(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:#04x}")).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn enter_is_a_carriage_return_and_backspace_is_del() {
        let none = Modifiers::NONE;
        assert_eq!(key_bytes(Key::Enter, &none, NORMAL).unwrap_or_default(), vec![CR]);
        assert_eq!(
            key_bytes(Key::Backspace, &none, NORMAL).unwrap_or_default(),
            vec![DEL],
            "0x7f, because ^H is Ctrl+H and the shell would complete instead of erasing"
        );
        assert_eq!(key_bytes(Key::Tab, &none, NORMAL).unwrap_or_default(), vec![b'\t']);
        assert_eq!(key_bytes(Key::Escape, &none, NORMAL).unwrap_or_default(), vec![ESC]);
        assert_eq!(key_bytes(Key::Enter, &none, NORMAL).unwrap_or_default(), b"\r".to_vec());
    }

    #[test]
    fn application_cursor_keys_change_the_sequence_the_child_matches_on() {
        let none = Modifiers::NONE;
        assert_eq!(
            key_bytes(Key::ArrowUp, &none, NORMAL).unwrap_or_default(),
            b"\x1b[A".to_vec()
        );
        assert_eq!(
            key_bytes(Key::ArrowUp, &none, APP).unwrap_or_default(),
            b"\x1bOA".to_vec(),
            "DECCKM: `less` matches SS3 and reads nothing else"
        );
        assert_eq!(
            key_bytes(Key::ArrowLeft, &none, APP).unwrap_or_default(),
            b"\x1bOD".to_vec()
        );
    }

    #[test]
    fn a_modified_key_reports_the_modifier_and_a_bare_one_does_not() {
        let shift = Modifiers {
            shift: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            key_bytes(Key::ArrowRight, &shift, NORMAL).unwrap_or_default(),
            b"\x1b[1;2C".to_vec(),
            "xterm's `CSI 1 ; n C`, not a duplicate of the plain key"
        );
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        };
        assert_eq!(mod_field(ctrl), 5);
        assert_eq!(
            key_bytes(Key::Home, &ctrl, NORMAL).unwrap_or_default(),
            b"\x1b[1;5H".to_vec()
        );
    }

    #[test]
    fn ctrl_letters_are_control_codes_not_sequences() {
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            key_bytes(Key::C, &ctrl, NORMAL).unwrap_or_default(),
            vec![0x03],
            "Ctrl+C must be ETX or the kernel never sees an interrupt"
        );
        assert_eq!(key_bytes(Key::D, &ctrl, NORMAL).unwrap_or_default(), vec![0x04]);
        assert_eq!(key_bytes(Key::L, &ctrl, NORMAL).unwrap_or_default(), vec![0x0c]);
        assert_eq!(key_bytes(Key::A, &ctrl, NORMAL).unwrap_or_default(), vec![0x01]);
        assert_eq!(key_bytes(Key::Z, &ctrl, NORMAL).unwrap_or_default(), vec![0x1a]);
        // With Alt in front, the meta prefix goes before the control code.
        let both = Modifiers {
            ctrl: true,
            alt: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            key_bytes(Key::G, &both, NORMAL).unwrap_or_default(),
            b"\x1b\x07".to_vec(),
            "ESC then BEL, the pair xterm sends for Alt+Ctrl+G"
        );
        assert_eq!(interrupt(), vec![0x03], "the button and the chord agree");
        assert_eq!(INTERRUPT, interrupt().as_slice());
    }

    #[test]
    fn function_keys_use_the_two_spellings_xterm_uses() {
        let none = Modifiers::NONE;
        assert_eq!(
            key_bytes(Key::F1, &none, NORMAL).unwrap_or_default(),
            b"\x1bOP".to_vec()
        );
        assert_eq!(
            key_bytes(Key::F5, &none, NORMAL).unwrap_or_default(),
            b"\x1b[15~".to_vec()
        );
        assert_eq!(
            key_bytes(Key::F12, &none, NORMAL).unwrap_or_default(),
            b"\x1b[24~".to_vec()
        );
        assert_eq!(
            key_bytes(Key::Delete, &none, NORMAL).unwrap_or_default(),
            b"\x1b[3~".to_vec()
        );
        assert_eq!(
            key_bytes(Key::PageUp, &none, NORMAL).unwrap_or_default(),
            b"\x1b[5~".to_vec()
        );
    }

    #[test]
    fn alt_prefixes_the_key_rather_than_inventing_a_sequence() {
        let alt = Modifiers {
            alt: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            key_bytes(Key::Backspace, &alt, NORMAL).unwrap_or_default(),
            b"\x1b\x7f".to_vec()
        );
        assert_eq!(s(&text_bytes("x", &alt)), s(b"\x1bx"));
    }

    #[test]
    fn a_paste_is_bracketed_only_when_the_child_asked() {
        assert_eq!(paste_bytes("ls -l\n", NORMAL), b"ls -l\r".to_vec());
        assert_eq!(
            paste_bytes("ls -l\n", BRACKET),
            b"\x1b[200~ls -l\r\x1b[201~".to_vec(),
            "?2004: without the brackets a multi-line paste is indistinguishable from an accepted command"
        );
        assert_eq!(
            paste_bytes("a\r\nb", NORMAL),
            b"a\rb".to_vec(),
            "a CRLF paste must not become two line ends"
        );
        assert_eq!(
            paste_bytes("中", BRACKET),
            "\x1b[200~中\x1b[201~".as_bytes().to_vec(),
            "a paste is UTF-8 bytes, and the bracket pair survives it"
        );
        // A 4-byte codepoint is the case a `len()`-based buffer gets wrong.
        assert_eq!(
            paste_bytes("😀", NORMAL),
            "😀".as_bytes().to_vec(),
            "a surrogate pair is one character and four bytes"
        );
        assert_eq!(paste_bytes("", NORMAL), Vec::<u8>::new());
        assert_eq!(paste_bytes("", BRACKET), b"\x1b[200~\x1b[201~".to_vec());
    }

    #[test]
    fn text_arrives_as_utf8_and_a_key_that_is_not_text_is_nobody_s_bytes() {
        assert_eq!(text_bytes("ab", &Modifiers::NONE), b"ab".to_vec());
        assert_eq!(text_bytes("中", &Modifiers::NONE), "中".as_bytes().to_vec());
        assert_eq!(text_bytes("😀", &Modifiers::NONE), "😀".as_bytes().to_vec());
        // A modifier-only key (Shift) has no text; `None` means "this event is not input".
        assert_eq!(key_bytes(Key::ShiftLeft, &Modifiers::NONE, NORMAL), None);
        assert_eq!(key_bytes(Key::ControlLeft, &Modifiers::NONE, NORMAL), None);
    }

    #[test]
    fn modes_are_read_off_the_screen() {
        let mut term = bh_shterm::Terminal::new(10, 4);
        assert_eq!(Modes::of(term.screen()), NORMAL, "a fresh screen is in neither mode");
        term.feed(b"\x1b[?1h\x1b[?2004h");
        assert_eq!(
            Modes::of(term.screen()),
            Modes {
                app_cursor: true,
                bracketed_paste: true,
                line_feed_newline: false,
            }
        );
        term.feed(b"\x1b[?1l\x1b[?2004l");
        assert_eq!(Modes::of(term.screen()), NORMAL, "and both come back off");
    }

    #[test]
    fn modifier_is_encoded_exactly_once_on_every_csi_family() {
        for (key, modifiers, expected) in [
            (Key::ArrowLeft, Modifiers::ALT, "\x1b[1;3D"),
            (Key::Home, Modifiers::ALT, "\x1b[1;3H"),
            (Key::F1, Modifiers::ALT, "\x1b[1;3P"),
            (Key::F12, Modifiers::CTRL, "\x1b[24;5~"),
            (Key::PageDown, Modifiers::SHIFT, "\x1b[6;2~"),
            (Key::Delete, Modifiers::CTRL, "\x1b[3;5~"),
            (Key::Tab, Modifiers::SHIFT, "\x1b[Z"),
            (Key::OpenBracket, Modifiers::CTRL, "\x1b"),
            (Key::Space, Modifiers::CTRL, "\0"),
        ] {
            assert_eq!(key_bytes(key, &modifiers, APP).unwrap(), expected.as_bytes());
        }
        assert_eq!(key_bytes(Key::End, &Modifiers::NONE, APP).unwrap(), b"\x1bOF");
        let mut t = crate::Terminal::default();
        t.feed(b"\x1b[20h");
        assert_eq!(
            key_bytes(Key::Enter, &Modifiers::NONE, Modes::of(t.screen())).unwrap(),
            b"\r\n"
        );
        assert_eq!(
            paste_bytes("中\r\n\n\rA", BRACKET),
            "\x1b[200~中\r\r\rA\x1b[201~".as_bytes()
        );
    }

    #[test]
    fn a_modified_f_key_is_not_the_unmodified_one() {
        let shift = Modifiers {
            shift: true,
            ..Modifiers::NONE
        };
        let plain = key_bytes(Key::F1, &Modifiers::NONE, NORMAL).unwrap_or_default();
        let with = key_bytes(Key::F1, &shift, NORMAL).unwrap_or_default();
        assert_eq!(plain, b"\x1bOP".to_vec());
        assert_eq!(with, b"\x1b[1;2P".to_vec());
        assert_ne!(
            plain, with,
            "one of these two is what every binding table distinguishes"
        );
    }
}
