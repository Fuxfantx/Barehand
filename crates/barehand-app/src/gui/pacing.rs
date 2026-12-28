//! Paced streaming for the live reply: the model's deltas arrive in bursts, so the transcript
//! reveals the accumulated text at a steady, accelerating rate instead of jumping by whole chunks.
//! The transcript saved at the end of the turn is unaffected; this only shapes what is drawn while
//! the turn runs. Text that was already there when the reader arrived is not a live burst: it is
//! shown at once ([`Pacer::catch_up`]).

use std::time::Duration;

/// Characters revealed per second with no backlog.
pub const BASE_RATE: f32 = 110.0;

/// The most a backlog can raise the reveal speed to, in characters per second.
pub const MAX_RATE: f32 = BASE_RATE * 12.0;

/// A pause in painting longer than this means the reader was not there: what the model wrote
/// meanwhile is shown at once instead of being replayed.
pub const ABSENCE_SECONDS: f32 = 0.5;

/// How often the reveal asks for the next frame while it is still catching up. A cadence, not a
/// transition clock: the reveal's own speeds are [`BASE_RATE`] and [`MAX_RATE`].
pub const TICK: Duration = Duration::from_millis(16);

/// The speed a backlog of `backlog` characters asks for.
fn burst_rate(backlog: f32) -> f32 {
    (BASE_RATE * (1.0 + backlog / 90.0)).min(MAX_RATE)
}

/// Per-panel reveal state for the live turn.
#[derive(Default)]
pub struct Pacer {
    /// Characters revealed so far.
    shown: usize,
    credit: f32,
    /// The speed of the burst being revealed. It is kept until the burst is caught up: a speed
    /// that falls with the shrinking backlog leaves a long slow tail.
    rate: f32,
    /// Byte offset just past the characters counted so far. A streamed reply only ever grows, so
    /// each frame counts what arrived instead of scanning the whole text again.
    counted: usize,
    /// Characters among the bytes counted so far.
    total: usize,
    /// Byte offset of the revealed prefix, kept in step with `shown`.
    shown_bytes: usize,
    /// The counted bytes themselves, so any rewrite (including equal-length middle edits or
    /// retry restarts with a shared opening) is recognised exactly and never yields a byte
    /// offset off a character boundary.
    prefix: Vec<u8>,
}

impl Pacer {
    /// Advance the reveal and return the byte offset of the visible prefix of `text`. When the
    /// model replaces or shortens its text, the reveal snaps back instead of showing stale text.
    pub fn advance(&mut self, text: &str, dt: f32) -> usize {
        self.count(text);
        if self.total <= self.shown {
            self.settle();
            return self.shown_bytes;
        }
        self.rate = self.rate.max(burst_rate((self.total - self.shown) as f32));
        let elapsed = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        self.credit += self.rate * elapsed;
        let advance = self.credit.round().max(0.0) as usize;
        let was = self.shown;
        self.shown = self.shown.saturating_add(advance).min(self.total);
        if self.shown == self.total {
            self.credit = 0.0;
            self.rate = 0.0;
        } else {
            self.credit -= advance as f32;
        }
        // Only the newly revealed characters are walked; the earlier offset is already known.
        let start = self.shown_bytes;
        if self.shown > was {
            let count = self.shown - was;
            self.shown_bytes = text[start..]
                .char_indices()
                .nth(count - 1)
                .map_or(text.len(), |(offset, character)| start + offset + character.len_utf8());
        }
        self.shown_bytes
    }

    /// Show everything `text` holds at once, without pacing it, and return the byte offset of the
    /// whole text. Only what arrives afterwards is paced.
    pub fn catch_up(&mut self, text: &str) -> usize {
        self.count(text);
        self.settle();
        self.shown_bytes
    }

    /// Bring the counted bytes up to `text`. The counted bytes are still the same bytes unless
    /// the text shrank or was rewritten behind them; an equal-length rewrite is caught by
    /// comparing the prefix itself.
    fn count(&mut self, text: &str) {
        let kept = text.len() >= self.counted && self.prefix[..] == text.as_bytes()[..self.counted];
        if !kept {
            self.reset();
        }
        if text.len() > self.counted {
            self.total += text[self.counted..].chars().count();
            let from = self.prefix.len();
            self.counted = text.len();
            self.prefix.extend_from_slice(&text.as_bytes()[from..]);
        }
    }

    /// Nothing is left to reveal.
    fn settle(&mut self) {
        self.shown = self.total;
        self.shown_bytes = self.counted;
        self.credit = 0.0;
        self.rate = 0.0;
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
        self.rate = 0.0;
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
        let mut pacer = Pacer::default();
        assert_eq!(pacer.advance("hello", 0.0), 0);
        assert_eq!(pacer.advance("hello", 0.5), 5);
        let mut pacer = Pacer::default();
        assert_eq!(pacer.advance("hello", 1.0), 5);
    }

    #[test]
    fn a_backlog_accelerates_and_catches_up() {
        let slow = Pacer::default().advance(&"a".repeat(100), 0.1);
        let fast = Pacer::default().advance(&"a".repeat(1_000), 0.1);
        assert!(fast > slow * 3, "a bigger backlog reveals faster");
        let mut pacer = Pacer::default();
        assert_eq!(pacer.advance(&"a".repeat(1_000), 10.0), 1_000);
    }

    #[test]
    fn a_burst_keeps_its_speed_until_it_is_caught_up() {
        let text = "a".repeat(1_000);
        let mut pacer = Pacer::default();
        let first = pacer.advance(&text, 0.1);
        assert_eq!(
            first, 132,
            "a thousand characters backlog is revealed at the capped speed"
        );
        // The speed does not fall with the backlog: the next tenth of a second reveals as many.
        assert_eq!(pacer.advance(&text, 0.1) - first, 132);
        // Caught up, the next burst starts again from the base rate.
        pacer.advance(&text, 10.0);
        assert_eq!(pacer.advance("hello", 0.01), 1);
    }

    #[test]
    fn text_that_was_already_there_is_shown_at_once() {
        let text = "a".repeat(2_000);
        let mut pacer = Pacer::default();
        assert_eq!(pacer.catch_up(&text), text.len());
        assert_eq!(pacer.shown(), 2_000);
        // Only what arrives afterwards is paced.
        let mut grown = text.clone();
        grown.push_str(&"b".repeat(10));
        assert_eq!(pacer.advance(&grown, 0.01), 2_000 + 1);
    }

    #[test]
    fn a_shrinking_text_snaps_back() {
        let mut pacer = Pacer::default();
        pacer.advance(&"a".repeat(100), 1.0);
        assert_eq!(pacer.advance(&"a".repeat(20), 1.0), 20);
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
        assert_eq!(
            replaced.counted,
            rewrite.len(),
            "the rewrite is then counted as new text"
        );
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

    #[test]
    fn middle_and_multibyte_rewrites_never_return_an_invalid_boundary() {
        let mut pacer = Pacer::default();
        // Equal byte length, identical first/last 64 bytes, changed middle including width swap.
        let original = format!("{}é世{}", "é".repeat(80), "é".repeat(80));
        let rewritten = format!("{}世é{}", "é".repeat(80), "é".repeat(80));
        assert_eq!(original.len(), rewritten.len());
        pacer.advance(&original, 10.0);
        assert!(pacer.shown() > 0);
        let bytes = pacer.advance(&rewritten, 0.0);
        assert_eq!(bytes, 0, "an equal-length middle rewrite restarts");
        assert!(rewritten.is_char_boundary(bytes));
        let after = pacer.advance(&rewritten, 0.05);
        assert!(after > 0 && rewritten.is_char_boundary(after));

        // Streaming multi-byte growth reveals whole characters only.
        let mut tiny = Pacer::default();
        assert_eq!(tiny.advance("世", 0.0), 0);
        assert_eq!(tiny.advance("世界", 10.0), "世界".len());
        assert_eq!(tiny.advance("界", 0.0), 0, "a shorter rewritten tail snaps back");
    }
}
