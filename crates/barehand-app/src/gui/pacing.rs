//! Paced streaming for the live reply: the model's deltas arrive in bursts, so the transcript
//! reveals the accumulated text at a steady, accelerating rate instead of jumping by whole chunks.
//! The transcript saved at the end of the turn is unaffected; this only shapes what is drawn while
//! the turn runs.

/// Characters revealed per second with no backlog.
pub const BASE_RATE: f32 = 110.0;

/// The number of characters to show after `dt` seconds, given how many are already shown and how
/// many the model has produced. A large backlog accelerates the reveal so the stream never falls
/// far behind.
#[cfg(test)]
pub fn reveal_step(shown: usize, total: usize, dt: f32) -> usize {
    if total <= shown {
        return total;
    }
    let backlog = (total - shown) as f32;
    let speed = (BASE_RATE * (1.0 + backlog / 90.0)).min(BASE_RATE * 12.0);
    let step = (speed * dt.max(0.0)).round() as usize;
    (shown + step).min(total)
}

/// Per-panel reveal state for the live turn.
#[derive(Default)]
pub struct Pacer {
    /// Characters revealed so far.
    shown: usize,
    credit: f32,
    /// Byte offset just past the characters counted so far. A streamed reply only ever grows, so
    /// each frame counts what arrived instead of scanning the whole text again.
    counted: usize,
    /// Characters among the bytes counted so far.
    total: usize,
    /// Byte offset of the revealed prefix, kept in step with `shown`.
    shown_bytes: usize,
    /// The counted bytes themselves, so a rewrite is recognised without rescanning the reply.
    prefix: Vec<u8>,
}

impl Pacer {
    /// Advance the reveal and return the byte offset of the visible prefix of `text`. When the
    /// model replaces or shortens its text, the reveal snaps back instead of showing stale text.
    pub fn advance(&mut self, text: &str, dt: f32) -> usize {
        // The counted bytes are still the same bytes unless the text shrank or was rewritten
        // behind them; an equal-length rewrite is caught by comparing the prefix itself.
        let kept = text.len() >= self.counted
            && self.prefix[..] == text.as_bytes()[..self.counted];
        if !kept {
            self.reset();
        }
        if text.len() > self.counted {
            self.total += text[self.counted..].chars().count();
            self.counted = text.len();
            let from = self.prefix.len();
            self.prefix.extend_from_slice(&text.as_bytes()[from..]);
        }
        if self.total <= self.shown {
            self.shown = self.total;
            self.shown_bytes = self.counted;
            self.credit = 0.0;
            return self.shown_bytes;
        }
        let backlog = (self.total - self.shown) as f32;
        let speed = (BASE_RATE * (1.0 + backlog / 90.0)).min(BASE_RATE * 12.0);
        let elapsed = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        self.credit += speed * elapsed;
        let advance = self.credit.round().max(0.0) as usize;
        let was = self.shown;
        self.shown = self.shown.saturating_add(advance).min(self.total);
        self.credit = if self.shown == self.total {
            0.0
        } else {
            self.credit - advance as f32
        };
        // Only the newly revealed characters are walked; the earlier offset is already known.
        let mut bytes = self.shown_bytes;
        for _ in 0..self.shown.saturating_sub(was) {
            if let Some(character) = text[bytes..].chars().next() {
                bytes += character.len_utf8();
            } else {
                break;
            }
        }
        self.shown_bytes = bytes;
        self.shown_bytes
    }

    /// The number of characters shown after the last call.
    #[cfg(test)]
    pub fn shown(&self) -> usize {
        self.shown
    }

    /// Forget the reveal, so a new turn starts from the first character.
    pub fn reset(&mut self) {
        self.shown = 0;
        self.credit = 0.0;
        self.counted = 0;
        self.total = 0;
        self.shown_bytes = 0;
        self.prefix.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_advances_at_the_base_rate_with_no_backlog() {
        assert_eq!(reveal_step(0, 5, 0.0), 0);
        assert_eq!(reveal_step(0, 5, 0.5), 5);
        assert_eq!(reveal_step(50, 60, 0.1), 60);
        assert_eq!(reveal_step(5, 5, 1.0), 5);
    }

    #[test]
    fn a_backlog_accelerates_and_catches_up() {
        let slow = reveal_step(0, 100, 0.1);
        let fast = reveal_step(0, 1_000, 0.1);
        assert!(fast > slow * 3, "a bigger backlog reveals faster");
        for _ in 0..10 {
            assert_eq!(reveal_step(0, 1_000, 10.0), 1_000);
        }
    }

    #[test]
    fn a_shrinking_text_snaps_back() {
        assert_eq!(reveal_step(80, 20, 0.1), 20);
    }

    #[test]
    fn the_byte_offset_never_splits_a_character() {
        let mut pacer = Pacer::default();
        let text = "héllo 世界";
        let bytes = pacer.advance(text, 0.03);
        assert!(text.is_char_boundary(bytes));
        assert_eq!(pacer.shown(), 4);
        assert_eq!(&text[bytes..], "o 世界");
        assert_eq!(pacer.advance(text, 10.0), text.len());
        assert_eq!(pacer.advance("", 10.0), 0);
        pacer.reset();
        assert_eq!(pacer.shown(), 0);
    }
    #[test]
    fn a_streamed_reply_counts_what_arrived_and_matches_a_plain_count() {
        let mut pacer = Pacer::default();
        let mut streamed = String::new();
        let mut plain = Pacer::default();
        for chunk in ["a", "\u{e9}", "bc", "\u{4e16}\u{754c}", "de"] {
            streamed.push_str(chunk);
            let bytes = pacer.advance(&streamed, 0.02);
            let expected = plain.advance(&streamed.clone(), 0.02);
            assert!(streamed.is_char_boundary(bytes));
            assert_eq!(bytes, expected, "incremental counting must match a full scan");
        }
        assert_eq!(pacer.counted, streamed.len());
        assert_eq!(pacer.total, streamed.chars().count());
        // The model may replace text it already sent: the reveal starts over at the first
        // character rather than keeping a prefix that no longer exists.
        let original = "the first sentence, and more";
        let mut replaced = Pacer::default();
        assert_eq!(replaced.advance(original, 10.0), original.len());
        let rewrite = "THE first sentence, and more";
        assert_eq!(rewrite.len(), original.len());
        assert_eq!(replaced.advance(rewrite, 0.0), 0, "a rewritten reply restarts");
        assert_eq!(replaced.counted, rewrite.len(), "the rewrite is then counted as new text");
        assert_eq!(replaced.total, rewrite.chars().count());
    }

    #[test]
    fn high_refresh_rates_do_not_stall_short_replies() {
        let mut pacer = Pacer::default();
        for _ in 0..12 {
            pacer.advance("hello", 1.0 / 360.0);
        }
        assert!(pacer.shown() > 0);
        for _ in 0..60 {
            pacer.advance("hello", 1.0 / 360.0);
        }
        assert_eq!(pacer.shown(), 5);
    }

    #[test]
    fn reveal_credit_is_bounded_and_frame_rate_independent() {
        let text = "a".repeat(400);
        let mut slow = Pacer::default();
        let mut fast = Pacer::default();
        for _ in 0..30 {
            slow.advance(&text, 1.0 / 60.0);
        }
        for _ in 0..180 {
            fast.advance(&text, 1.0 / 360.0);
        }
        assert!(slow.shown().abs_diff(fast.shown()) <= 3);
        assert!(fast.credit.abs() <= 0.5);
    }
}
