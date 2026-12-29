//! Plain text of one running command. Only rows that left the screen are append-only.

use crate::{Line, Terminal};

/// A command-local terminal. It receives the same VT stream as the dock, but never answers
/// device queries or requests actions. Its history is streamed out, not retained in memory.
pub struct Transcript {
    terminal: Terminal,
    started: bool,
    text: String,
    settled: usize,
}

impl Transcript {
    /// The shell starts at column zero. Preserve its physical row for absolute cursor addressing
    /// without copying any prompt, input echo or output from earlier commands into this one.
    pub fn new((cols, rows): (u16, u16), row: u16) -> Self {
        let mut terminal = Terminal::with_scrollback(cols, rows, crate::screen::MAX_SCROLLBACK_CAP);
        terminal.screen_mut().set_position(row.saturating_add(1), 1);
        Self {
            terminal,
            started: false,
            text: String::new(),
            settled: 0,
        }
    }

    /// The last screen can be committed without another resize or a replay of the terminal.
    pub fn screen(&self) -> &str {
        self.text[self.settled..].trim_end_matches('\n')
    }

    /// Return (discard previous history, newly settled rows, replaceable screen). Never split a
    /// logical line just because it wrapped at the edge of the terminal.
    pub fn update(&mut self, bytes: &[u8], (cols, rows): (u16, u16)) -> (bool, &str, &str) {
        let screen = self.terminal.screen();
        if (screen.cols(), screen.rows()) != (cols, rows) {
            self.terminal.resize(cols, rows);
        }
        self.text.clear();
        let mut reset = false;
        // Drain between blocks even if a single pipe read holds thousands of newlines.
        for chunk in bytes.chunks(4096) {
            self.terminal.feed(chunk);
            let screen = self.terminal.screen_mut();
            if std::mem::take(&mut screen.history_cleared) {
                reset = true;
                self.text.clear();
                self.started = false;
            }
            for line in screen.take_history() {
                append(&line, &mut self.text, &mut self.started);
            }
        }
        self.settled = self.text.len();
        let screen = self.terminal.screen();
        let mut started = self.started;
        for row in 0..usize::from(screen.rows()) {
            if let Some(line) = screen.visible_line(row) {
                append(line, &mut self.text, &mut started);
            }
        }
        (reset, &self.text[..self.settled], self.screen())
    }
}

fn append(line: &Line, text: &mut String, started: &mut bool) {
    if !*started && line.is_blank() {
        return;
    }
    *started = true;
    line.append_text(text, !line.wrapped);
    if !line.wrapped {
        text.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clears_overwrites_and_utf8_are_independent_of_packet_boundaries() {
        let bytes =
            "\x1b[93mStart\x1b[0m\r\nold-1\r\nold-2\x1b[4;1H\x1b[J\x1b]0;title\x07進度-90%\r\x1b[K完成\r\nabc\x08d"
                .as_bytes();
        for split in 0..=bytes.len() {
            let mut capture = Transcript::new((16, 6), 2);
            capture.update(&bytes[..split], (16, 6));
            assert_eq!(
                capture.update(&bytes[split..], (16, 6)),
                (false, "", "Start\n完成\nabd")
            );
        }
    }

    #[test]
    fn scrollback_survives_erase_display_but_not_clear_history_or_reset() {
        let mut capture = Transcript::new((5, 2), 0);
        assert_eq!(capture.update(b"a b  xy\r\nold", (5, 2)), (false, "a b  ", "xy\nold"));
        assert_eq!(capture.update(b"\x1b[2J", (5, 2)), (false, "", ""));
        for clear in [b"\x1b[3J".as_slice(), b"\x1bc"] {
            capture.update(b"a\r\nb\r\nc", (5, 2));
            assert_eq!(capture.update(clear, (5, 2)), (true, "", ""));
        }
    }
}
