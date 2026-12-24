//! The per-frame drain: the child's bytes in, the model's answers out, every frame.
//!
//! # Why this file is the whole design
//!
//! ConPTY measurement showed the failure this exists to remove. With `PSEUDOCONSOLE_INHERIT_CURSOR`, conhost
//! opens by emitting `ESC [ 6 n` and **withholds the program's output until a report arrives**
//! (4 bytes in, nothing out; see `src/pty.rs`). [`Terminal`] is the emulator that
//! *can* answer (it queues the report in `Screen::take_reply`), and an answer nobody writes back is the
//! same hang with one more step in it. So the rule this crate enforces is mechanical: **every frame that
//! reads the pipe also flushes the reply queue**, in that order.
//!
//! [`drain`] is that rule as one function, with no `egui` in it. A dock that is not the visible tab still
//! has to drain, or the shell inside it stops producing output the moment the user switches tabs — the
//! hang returns, just gated behind a tab bar. The host calls [`drain`] for every live tab and
//! [`crate::draw`] only for the visible one.
//!
//! # The pipe is a trait, not a dependency
//!
//! [`Pty`] names three operations so the pipe trait stays independent of the ConPTY and
//! `windows` FFI boundary. [`crate::pty::Pty`]'s `read_bytes`, `write_bytes` and `resize` methods take
//! `&self` and have the matching signatures, so [`Hooks`] wraps them in three closures — the host's
//! adapter stays three lines, and errors stay where the host can log them.

use bh_shterm::{TermEvent, Terminal};

/// How many reads one frame may perform, at most.
///
/// A count of work, not a visual constant: the pipe is somebody else's process, and a `yes` must not be
/// able to hold the UI thread in this loop. Four passes of the caller's budget is generous for a frame
/// and bounded regardless of what the child does; past it the bytes wait for the next frame, which is
/// what the ring buffer in `crate::pty` is for (1 MiB by default, oldest dropped and
/// counted).
pub const ROUNDS: usize = 4;

/// How many bytes one frame may hand to the screen model, at most — the cap that makes a chatty child
/// cost a bounded frame instead of the whole frame.
///
/// `ROUNDS` bounds the *number* of reads, and that alone was not enough: the host passes
/// [`crate::pty::DEFAULT_RING_CAP`] (1 MiB) as the read limit, so one drain could feed **4 MiB** — four
/// rounds of one mebibyte — into `Terminal::feed` on the UI thread. A child that never stops printing
/// (`yes`, `Get-Content -Wait`, a verbose build) keeps `Pty::pending()` above zero, so the host asks for
/// another frame immediately and that 4 MiB becomes a per-frame cost at the panel rate: up to 240 MiB/s
/// of VT parsing, which is the whole CPU rather than a frame.
///
/// **128 KiB is the number**, and it is chosen from a measurement rather than from taste. Feeding a
/// 120×30 [`Terminal`] plain scrolled text costs, in an **unoptimised** build on an ARM64
/// device (the shipped build is optimised; a frame must be affordable in the worst one):
///
/// | one frame's bytes | `Terminal::feed` |
/// |---|---|
/// | 16 KiB | 0.57 ms |
/// | 64 KiB | 1.36 ms |
/// | 128 KiB | **2.67 ms** |
/// | 256 KiB | 6.60 ms (and that is 40 % of a 60 fps frame — still a pinned core) |
///
/// * **Cost.** 128 KiB keeps the worst frame's parse at 2.67 ms, 16 % of a 16.6 ms frame. 256 KiB was
///   the first choice and the measurement rejected it: it leaves the 60 fps loop just as CPU-bound as
///   the 4 MiB it replaces, only 15× less so.
/// * **Latency.** At the panel rate it is 7.9 MiB/s sustained — faster than any terminal content a
///   person reads — and a *full* 1 MiB ring is on screen within eight frames (≈ 133 ms), below the point
///   where a burst stops looking instant. 64 KiB would take sixteen frames (≈ 266 ms) for the same
///   burst, which is a visible hitch, so 64 was rejected on that axis.
/// * **A human-rate child never touches the cap at all**: one read returns short and the loop leaves.
///
/// **Nothing is dropped by this cap.** Bytes over it stay in the pipe's ring for the next frame — the
/// ring is the only thing allowed to discard output, and it counts what it discards ([`Drain::truncated`]
/// says the cap was reached, so a host that cares can read again immediately). Silent loss of terminal
/// output would be a worse defect than a slow pane, which is why the bound is on the drain and never on
/// the ring.
pub const FRAME_BYTES: usize = 128 * 1024;

/// The child end of the pipe.
pub trait Pty {
    /// Up to `max` bytes of unread output. Empty when there is nothing, and that must be an ordinary
    /// answer rather than an error: most frames read nothing at all.
    fn read_bytes(&mut self, max: usize) -> Vec<u8>;

    /// Send bytes to the child. The model's answers go here, and so does the user's typing.
    fn write_bytes(&mut self, bytes: &[u8]);

    /// Tell the child its grid is now `cols` × `rows`.
    fn resize(&mut self, cols: u16, rows: u16);
}

/// Every `&mut` to a pipe is itself a pipe, so a function that takes `&mut dyn Pty` can be handed a field
/// that already is one without a reborrow dance at every call site.
impl<P> Pty for &mut P
where
    P: Pty + ?Sized,
{
    fn read_bytes(&mut self, max: usize) -> Vec<u8> {
        (**self).read_bytes(max)
    }
    fn write_bytes(&mut self, bytes: &[u8]) {
        (**self).write_bytes(bytes);
    }
    fn resize(&mut self, cols: u16, rows: u16) {
        (**self).resize(cols, rows);
    }
}

/// A [`Pty`] built from three closures, for a host that owns a concrete pipe.
///
/// [`crate::pty::Pty`] takes `&self` on all three calls, so the closures borrow it immutably and the
/// adapter needs no locking:
///
/// ```ignore
/// let mut hooks = Hooks::new(
///     |n| pty.read_bytes(n),
///     |b| { let _ = pty.write_bytes(b); },
///     |c, r| { let _ = pty.resize(c, r); },
/// );
/// ```
///
/// The lifetime is there so the closures may borrow the host's pipe — [`crate::pty::Pty`] takes `&self` on all
/// three calls, so three shared borrows of one `Pty` is exactly what an adapter wants, and a `'static`
/// bound would force the host to move an `Rc` in for no reason.
/// The three pipe operations, boxed. Named because three `Box<dyn FnMut …>` fields in a row are hard to
/// read, and because they are the whole adapter: a host supplies exactly these.
type Reader<'a> = Box<dyn FnMut(usize) -> Vec<u8> + 'a>;
/// The write half: bytes to the child.
type Writer<'a> = Box<dyn FnMut(&[u8]) + 'a>;
/// The geometry half: what the child's grid is now.
type Resizer<'a> = Box<dyn FnMut(u16, u16) + 'a>;

/// A [`Pty`] built from three closures, for a host that owns a concrete pipe.
///
/// [`crate::pty::Pty`] takes `&self` on all three calls, so the closures borrow it immutably and the
/// adapter needs no locking:
///
/// ```ignore
/// let mut hooks = Hooks::new(
///     |n| pty.read_bytes(n),
///     |b| { let _ = pty.write_bytes(b); },
///     |c, r| { let _ = pty.resize(c, r); },
/// );
/// ```
///
/// The lifetime is there so the closures may borrow the host's pipe. A `'static` bound would force the
/// host to heap-allocate shared ownership for no reason, whereas three borrows over one scope fit the
/// common case in `tests/pty.rs`.
pub struct Hooks<'a> {
    read: Reader<'a>,
    write: Writer<'a>,
    resize: Resizer<'a>,
}

impl std::fmt::Debug for Hooks<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hooks { read, write, resize }")
    }
}

impl<'a> Hooks<'a> {
    /// Wrap a pipe. Each closure does one thing the host's `Pty` already does.
    pub fn new<R, W, S>(read: R, write: W, resize: S) -> Self
    where
        R: FnMut(usize) -> Vec<u8> + 'a,
        W: FnMut(&[u8]) + 'a,
        S: FnMut(u16, u16) + 'a,
    {
        Hooks {
            read: Box::new(read),
            write: Box::new(write),
            resize: Box::new(resize),
        }
    }
}

impl Pty for Hooks<'_> {
    fn read_bytes(&mut self, max: usize) -> Vec<u8> {
        (self.read)(max)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        (self.write)(bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        (self.resize)(cols, rows);
    }
}

/// What one frame's drain did, for the host's meter and for the tests.
#[derive(Clone, Debug, Default)]
pub struct Drain {
    /// Bytes handed to the model.
    pub fed: usize,
    /// Bytes the model asked for and this frame wrote to the child — the answers. Zero here with a
    /// non-zero [`Self::fed`] and a child that queries is a stalled cursor-report handshake.
    pub answered: usize,
    /// User bytes (keys, paste, the `^C` button) written this frame.
    pub sent: usize,
    /// What the stream asked the *shell* to do. Nothing in this crate acts on them.
    pub events: Vec<TermEvent>,
    /// Reads performed.
    pub rounds: usize,
    /// The round bound or [`FRAME_BYTES`] was hit with a full read, so more is waiting. The host that
    /// wants a fast catch-up calls [`drain`] again; the pane stays correct without it, because the next
    /// frame reads again and the bytes are still in the pipe.
    pub truncated: bool,
    /// A sequence was cut in half and more bytes are expected (`Terminal::mid_sequence`). A pane that
    /// ignored this would paint a truncated frame and then never repaint.
    pub mid_sequence: bool,
    /// The model's change counter after the drain.
    pub generation: u64,
    /// Reply bytes still queued when the drain finished. **This must be zero every frame**; a number that
    /// climbs is a child about to hang. [`drain`] always empties the queue, so a non-zero value here means
    /// the pipe refused the write.
    pub undelivered: usize,
}

/// One frame of the pipe: read, feed, answer, then send what the user typed.
///
/// `typed` is the input the view queued since the last frame — keys, a bracketed paste, the interrupt
/// button. It goes *after* the answers on purpose: an unanswered `ESC [ 6 n` is the child blocking on a
/// question, and a keystroke behind it is served too late to matter.
///
/// `budget` is the most this one call may read. It is a parameter rather than a constant here because the
/// real bound belongs to the pipe: for [`crate::pty::Pty`] it is its own ring cap
/// ([`crate::pty::DEFAULT_RING_CAP`]).
///
/// Three bounds compose, and each is a different kind of cost: `budget` is the most one **read** may ask
/// for, [`ROUNDS`] caps how many reads happen, and [`FRAME_BYTES`] caps their **total**. The last one is
/// added here rather than trusted from the host, because the ring cap the one host passes is a *buffer*
/// size, not a frame budget: on its own it allowed four 1 MiB reads per frame. A caller that wants to
/// spend less per read still can — a smaller budget is honoured unchanged.
#[must_use = "a drain that is thrown away hides the events and the hung-pipe signal"]
pub fn drain(term: &mut Terminal, pty: &mut dyn Pty, typed: &[u8], budget: usize) -> Drain {
    let mut out = Drain::default();
    // This frame's allowance in bytes. Every read takes at most what is left of it *and* the caller's
    // per-read limit, so `ROUNDS` and the byte cap compose: four reads of a few bytes each, or one read
    // of the whole cap, but never more than the cap.
    let mut remaining = FRAME_BYTES;
    for round in 0..ROUNDS {
        let want = budget.min(remaining);
        if want == 0 {
            // The allowance is gone with the last read full, so more may be waiting behind it.
            out.truncated = budget > 0;
            break;
        }
        let bytes = pty.read_bytes(want);
        if bytes.is_empty() {
            break;
        }
        out.fed = out.fed.saturating_add(bytes.len());
        term.feed(&bytes);
        out.rounds = out.rounds.saturating_add(1);
        // The answer goes out *inside* the loop: with the cursor-inheriting flag the child sends its
        // first real output only after it, so a flush after the loop would read an empty pipe this frame
        // and pay a whole round trip for it.
        let reply = term.take_reply();
        if !reply.is_empty() {
            pty.write_bytes(&reply);
            out.answered = out.answered.saturating_add(reply.len());
        }
        remaining = remaining.saturating_sub(bytes.len());
        if bytes.len() < want {
            break;
        }
        // A full read on the last round: the *count* bound stopped the frame, so more may be waiting.
        // Rounds left and an allowance left simply continue, which is why this is not set above.
        if round + 1 == ROUNDS {
            out.truncated = budget > 0;
        }
    }

    // A reply can also be waiting with nothing new to read — the query arrived on the previous frame and
    // the queue was written to a pipe that was busy. Flushing unconditionally is what makes the drain
    // idempotent rather than merely cheap.
    let rest = term.take_reply();
    if !rest.is_empty() {
        pty.write_bytes(&rest);
        out.answered = out.answered.saturating_add(rest.len());
    }

    if !typed.is_empty() {
        pty.write_bytes(typed);
        out.sent = typed.len();
    }

    out.events = term.take_events();
    out.mid_sequence = term.mid_sequence();
    out.generation = term.generation();
    out.undelivered = term.screen().pending_reply();
    out
}

/// Resize the model, then tell the child.
///
/// Only [`Screen::resize`](crate::screen::Screen::resize) re-wraps rows — this crate never re-flows text
/// of its own, because a second wrapping rule is a second rule to get wrong.
///
/// Returns whether the geometry actually changed, so a caller that runs this every frame can use it to
/// decide whether a repaint is worth asking for.
pub fn apply_size(term: &mut Terminal, pty: &mut dyn Pty, cols: u16, rows: u16) -> bool {
    let screen = term.screen();
    if screen.cols() == cols && screen.rows() == rows {
        return false;
    }
    term.resize(cols, rows);
    pty.resize(cols, rows);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A pipe with a script in and a log out. `barehand-terminal`'s `Pty` has the same three shapes; the mock
    /// exists so the drain's timing is provable without a console host.
    #[derive(Default)]
    struct Mock {
        out: VecDeque<u8>,
        /// Everything written to the child, in order, with a marker per write so a test can assert on
        /// ordering and not only on the bytes.
        writes: Vec<Vec<u8>>,
        sizes: Vec<(u16, u16)>,
    }

    impl Mock {
        fn give(&mut self, s: &[u8]) {
            self.out.extend(s);
        }
        fn written(&self) -> Vec<u8> {
            self.writes.iter().flatten().copied().collect()
        }
    }

    impl Pty for Mock {
        fn read_bytes(&mut self, max: usize) -> Vec<u8> {
            let n = max.min(self.out.len());
            self.out.drain(..n).collect()
        }
        fn write_bytes(&mut self, bytes: &[u8]) {
            self.writes.push(bytes.to_vec());
        }
        fn resize(&mut self, cols: u16, rows: u16) {
            self.sizes.push((cols, rows));
        }
    }

    #[test]
    fn a_reply_reaches_the_writer_within_one_frame() {
        // The whole point of the crate. conhost asks `ESC [ 6 n`; the answer must be on its way back in
        // the same frame the question was read, or the child withholds its output and the pane hangs.
        let mut term = Terminal::new(10, 4);
        let mut pty = Mock::default();
        pty.give(b"abc\x1b[6n");

        let d = drain(&mut term, &mut pty, b"", 4096);

        assert_eq!(
            d.fed, 7,
            "three characters of text, then the four of ESC [ 6 n"
        );
        assert_eq!(
            pty.written(),
            b"\x1b[1;4R".to_vec(),
            "row 1, column 4, 1-based — the caret is where `abc` left it"
        );
        assert_eq!(d.answered, 6, "ESC [ 1 ; 4 R is six bytes, and one write");
        assert_eq!(
            d.undelivered, 0,
            "the queue must be empty when the drain returns"
        );
        assert_eq!(pty.writes.len(), 1, "one write, not a byte at a time");
    }

    #[test]
    fn an_answer_is_flushed_even_when_the_pipe_has_nothing_new() {
        // The other half of the rule: a query fed by some path other than this frame's read (a split
        // sequence that completed late, a replayed log) must still go out on the next frame.
        let mut term = Terminal::new(10, 4);
        term.feed(b"\x1b[6n");
        let mut pty = Mock::default();
        assert_eq!(term.screen().pending_reply(), 6, "queued and unanswered");

        let d = drain(&mut term, &mut pty, b"", 4096);

        assert_eq!(d.fed, 0, "nothing was readable this frame");
        assert_eq!(pty.written(), b"\x1b[1;1R".to_vec());
        assert_eq!(d.undelivered, 0);
    }

    #[test]
    fn the_answer_goes_out_before_the_users_keystroke() {
        // Ordering, not just presence. A child parked on a DSR report does not read its stdin, so input
        // written first is input that arrives after the answer anyway — and if the answer is dropped the
        // pane is hung no matter what the keystroke did.
        let mut term = Terminal::new(10, 4);
        let mut pty = Mock::default();
        pty.give(b"\x1b[6n");

        let d = drain(&mut term, &mut pty, b"ls\r", 4096);
        assert_eq!(d.undelivered, 0, "nothing was left queued");

        assert_eq!(
            pty.writes.len(),
            2,
            "one write for the answer, one for the input"
        );
        assert_eq!(
            pty.writes.first().map(|w| w.as_slice()),
            Some(&b"\x1b[1;1R"[..])
        );
        assert_eq!(pty.writes.get(1).map(|w| w.as_slice()), Some(&b"ls\r"[..]));
    }

    #[test]
    fn an_empty_frame_costs_a_read_and_nothing_else() {
        // The idle pane: most frames read nothing. They must not write, must not allocate events, and
        // must not claim the child asked for anything.
        let mut term = Terminal::new(10, 4);
        let mut pty = Mock::default();
        let d = drain(&mut term, &mut pty, b"", 4096);
        assert_eq!(d.fed, 0);
        assert_eq!(d.rounds, 0);
        assert!(!d.truncated);
        assert!(d.events.is_empty());
        assert!(
            pty.writes.is_empty(),
            "a frame that wrote nothing wrote no bytes"
        );
        assert!(!d.mid_sequence);
    }

    #[test]
    fn a_flood_stops_at_the_round_bound_rather_than_in_the_frame() {
        // `yes` is the hostile case. Four reads of the budget is all a frame may spend, and the drain
        // says so instead of pretending it caught up. The budget is small enough that the byte cap is
        // not the binding bound, so this pins `ROUNDS` on its own.
        let mut term = Terminal::new(20, 4);
        let mut pty = Mock::default();
        let chunk = vec![b'x'; 64];
        for _ in 0..200 {
            pty.give(&chunk);
        }

        let d = drain(&mut term, &mut pty, b"", chunk.len());

        assert_eq!(d.rounds, ROUNDS, "the bound is the point");
        assert_eq!(d.fed, ROUNDS * chunk.len());
        assert!(d.truncated, "and it must say there is more waiting");
        assert!(
            !pty.out.is_empty(),
            "leftover bytes stay in the pipe for the next frame"
        );
    }

    #[test]
    fn one_frame_feeds_at_most_the_frame_budget_and_the_rest_waits() {
        // F8's gate. Before the byte cap this called `read_bytes(1 MiB)` four times, so a child printing
        // continuously cost up to 4 MiB of parse per frame at 60 fps. 300 KiB are queued and the
        // production budget (the host passes the 1 MiB ring cap) is offered: the frame may take
        // `FRAME_BYTES` and not one byte more.
        let mut term = Terminal::new(120, 30);
        let mut pty = Mock::default();
        let flood = vec![b'x'; FRAME_BYTES + 44 * 1024];
        pty.give(&flood);

        let started = std::time::Instant::now();
        let first = drain(&mut term, &mut pty, b"", 1 << 20);
        // The witness for the number in `FRAME_BYTES`: what one capped frame actually costs on this box.
        eprintln!(
            "one capped frame: {} KiB of VT parsed in {:?}",
            first.fed / 1024,
            started.elapsed()
        );

        assert_eq!(
            first.fed, FRAME_BYTES,
            "a frame consumes at most the cap, whatever budget the host passes"
        );
        assert!(first.truncated, "and it must say there is more waiting");
        assert_eq!(
            pty.out.len(),
            44 * 1024,
            "the remainder is still in the pipe, not dropped: {} of {} bytes left",
            pty.out.len(),
            flood.len()
        );

        // The next frame picks up exactly where this one stopped — and stops on a short read, which is
        // how a pipe that is now empty says so. The two frames together are the whole flood: nothing was
        // lost at the cap.
        let second = drain(&mut term, &mut pty, b"", 1 << 20);
        assert_eq!(second.fed, 44 * 1024, "the rest of the flood, in one frame");
        assert!(
            !second.truncated,
            "a short read means the pipe is empty, so nothing is waiting"
        );
        assert!(pty.out.is_empty(), "and nothing is left over");
        assert_eq!(
            first.fed + second.fed,
            flood.len(),
            "every byte the child wrote reached the model"
        );

        let third = drain(&mut term, &mut pty, b"", 1 << 20);
        assert_eq!(third.fed, 0, "an empty pipe costs a read and nothing else");
        assert_eq!(third.rounds, 0);
    }

    #[test]
    fn a_smaller_budget_from_the_caller_is_honoured() {
        // The cap is a ceiling, not a floor: `budget` stays a per-read limit exactly as it was, so a host
        // that asks for 4 KiB still gets four reads of 4 KiB — and the byte cap is nowhere near binding.
        let mut term = Terminal::new(20, 4);
        let mut pty = Mock::default();
        pty.give(&vec![b'x'; 32 * 1024]);

        let d = drain(&mut term, &mut pty, b"", 4096);

        assert_eq!(
            d.fed,
            ROUNDS * 4096,
            "the caller's per-read number, times the round bound"
        );
        assert!(d.truncated);
        assert_eq!(
            pty.out.len(),
            32 * 1024 - ROUNDS * 4096,
            "the rest waits for the next frame"
        );
    }

    #[test]
    fn a_torn_sequence_survives_the_drain_and_says_so() {
        // The query split across two frames: the first must not answer, the second must.
        let mut term = Terminal::new(10, 4);
        let mut pty = Mock::default();

        pty.give(b"\x1b[6");
        let first = drain(&mut term, &mut pty, b"", 4096);
        assert!(first.mid_sequence, "half an escape is not an idle pane");
        assert_eq!(
            pty.written(),
            Vec::<u8>::new(),
            "and it must not be answered yet"
        );

        pty.give(b"n");
        let second = drain(&mut term, &mut pty, b"", 4096);
        assert!(!second.mid_sequence);
        assert_eq!(pty.written(), b"\x1b[1;1R".to_vec());
    }

    #[test]
    fn resize_moves_the_model_and_the_child_together() {
        let mut term = Terminal::new(10, 4);
        let mut pty = Mock::default();

        assert!(
            !apply_size(&mut term, &mut pty, 10, 4),
            "no change, no work"
        );
        assert!(pty.sizes.is_empty());
        assert!(apply_size(&mut term, &mut pty, 5, 4));
        assert_eq!(pty.sizes, vec![(5, 4)]);
        assert_eq!((term.screen().cols(), term.screen().rows()), (5, 4));
    }

    #[test]
    fn a_narrower_grid_reflows_instead_of_losing_rows() {
        // The reflow itself is `barehand-terminal`'s and tested there; what this asserts is that the *view's*
        // resize path routes through it and keeps the text. Feeding after the resize also matters: rows
        // that wrapped at 20 columns must still be one logical line at 8.
        let mut term = Terminal::new(20, 4);
        term.feed(b"0123456789abcdefghij tail\r\n");
        let before: Vec<String> = (0..term.screen().flat_len())
            .filter_map(|i| term.screen().flat_line(i))
            .map(bh_shterm::Line::text)
            .filter(|s| !s.is_empty())
            .collect();

        let mut pty = Mock::default();
        assert!(apply_size(&mut term, &mut pty, 8, 4));
        let after: Vec<String> = (0..term.screen().flat_len())
            .filter_map(|i| term.screen().flat_line(i))
            .map(bh_shterm::Line::text)
            .filter(|s| !s.is_empty())
            .collect();

        assert_eq!(
            after.concat(),
            before.concat(),
            "the same characters, re-broken: no row blanked, no row duplicated"
        );
        assert_eq!(
            after.concat(),
            "0123456789abcdefghij tail",
            "and that content is the input itself, at the new width"
        );
        assert_eq!(pty.sizes, vec![(8, 4)]);
    }
}
