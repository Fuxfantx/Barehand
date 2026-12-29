//! The dock: one frame of a terminal pane, built from plain state.
//!
//! # The shape of a frame
//!
//! [`Dock::draw`] is the view. The host hands it the `egui::Ui` it has already opened (the kit's
//! `Container` edge panel — `crates/barehand-app/src/gui/app.rs` owns the outer host), the
//! [`bh_shterm::Terminal`] it owns, and an [`Io`] of plain values. One frame does seven things, and the
//! order *is* the design:
//!
//! ```text
//!   1 pump     read the pipe, feed the model, ANSWER it, then flush the queued keystrokes
//!   2 measure  ask the font for the cell, ask the box for cols × rows, re-flow the model to match
//!   3 entry    restart the `rise-in` when the pane becomes visible; reduced motion collapses it
//!   4 bar      .term-bar: FreeHand's marks, in FreeHand's order, from barehand-terminal::theme's terminal inks
//!   5 screen   bh_shterm::render::render — one `LayoutJob` per row, nothing laid out here
//!   6 input    the drag, the double-click word, the wheel, the keys
//!   7 status   .term-status: the child's title, the grid, the history, the copy feedback
//! ```
//!
//! Step 1 comes first because it is the step that keeps the child alive: an unanswered `ESC [ 6 n` is a
//! blocked program, and step 5 would paint the *previous* frame's rows. [`Dock::pump`] is public on its own
//! so a tab that is not visible is still answered — see its documentation.
//!
//! # What the dock does not own
//!
//! Not the child (`barehand-terminal`), not the clipboard (`barehand-app`'s worker thread), not the tab list
//! (`barehand-terminal` models one screen per `Terminal`), not the outer panel (`Container`), not the clock (egui's
//! input time, which is why no `Instant` appears in this file). The dock owns the pointer, the keyboard,
//! the queued input and two countdowns.

use std::fmt::Write as _;

use egui::{Color32, Pos2, Rect, Response, Sense, Stroke, Ui, Vec2, WidgetInfo};

use crate::i18n::translate;
use crate::motion::{Dur, Reduced};
use bh_shterm::render::{self, Rendered, Style};
use bh_shterm::{CursorShape, FlatCell, Line, Screen, Selection, TermEvent, Terminal};

use crate::geom;
use crate::keys;
use crate::pipe::{self, Drain, Pty};

/// The bar's marks, named. Each string also appears as a **literal inside a `paint_ink(` call** in
/// `paint_mark`, which is the shape `crates/barehand-terminal/src/dock.rs` extracts, because the
/// allow-list gate is blind to an id passed as a variable: these five consts make the call sites readable
/// and `paint_mark` makes them bound. `barehand-ui/src/icons.rs` asserts both, and a fabricated id fails
/// `cargo test -p barehand-ui` as well as it.
pub mod marks {
    /// `icons/design/svg/ui/copy.svg`.
    pub const COPY: &str = "copy";
    /// `icons/design/svg/ui/stop.svg`: FreeHand's `^C`.
    pub const STOP: &str = "stop";
    /// `aliases.toml`: `clear = { master = "trash", accent = "danger" }`.
    pub const CLEAR: &str = "clear";
    /// `icons/design/svg/ui/up.svg`: the mark that returns the pane to the live prompt.
    pub const BOTTOM: &str = "up";
    /// `icons/design/svg/ui/plus.svg`: FreeHand's `button.icon(+)`.
    pub const NEW: &str = "plus";
}

/// What one frame asked the host to do.
///
/// Every variant needs something this crate must not own. An unhandled one degrades to the button doing
/// nothing — never to a panic, and never to the dock guessing on the host's behalf.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// The `+` button. `barehand-terminal` has no multi-screen model — one `Terminal` is one `Screen`, and
    /// `Terminal` is deliberately not `Send` (`barehand-terminal/src/lib.rs`) — so the dock cannot start a
    /// session and holds no tab list. The host spawns a child and keeps a second `Dock` beside the first.
    New,
    /// Text to put on the clipboard. [`Io::on_copy`] receives it when the host supplied one; otherwise it
    /// goes out as egui's `OutputCommand::CopyText`, the command `barehand-app`'s frame tail already hands to
    /// its clipboard worker (`crates/barehand-app/src/gui/mod.rs`).
    Copy {
        /// The rows the selection covers, with the grid's right-margin padding trimmed.
        text: String,
    },
    /// `OSC 52`: the child asked for the clipboard. Reported, never performed here — whether somebody
    /// else's process may touch the user's clipboard is the app's policy
    /// (deliberately out of scope here).
    Clipboard {
        /// The credential slot the sender named, when it named one.
        credential: Option<char>,
        /// `None` is a request to *read* the clipboard, not an empty write.
        contents: Option<String>,
    },
    /// A click on an OSC-8 link or a recognised URL, emitted only when [`Io::open_links`] is on and the
    /// click carried the shell's open modifier. The default target is a new tab: navigating a shell's pane
    /// because a build log printed a URL is the worst possible answer.
    Open {
        /// The target. Unvalidated: it came out of a byte stream.
        url: String,
    },
    /// `BEL`. Also counted in the model; this is the edge that should flash the taskbar.
    Bell,
    /// The child's `CSI 8 ; rows ; cols t`. The pane's size belongs to the person dragging it, so the dock
    /// reports the request and applies nothing.
    ResizeRequest {
        /// Rows the child asked for.
        rows: u16,
        /// Columns the child asked for.
        cols: u16,
    },
    /// A sequence the model parsed and deliberately does not implement (`sixel`, `kitty`, the palette
    /// OSCs, `DECCOLM`). Worth a status line, not a dialog.
    Unsupported(&'static str),
}

/// The plain state one frame needs, plus the two things it may reach.
pub struct Io<'a> {
    /// The child's byte pipe.
    pub pty: &'a mut dyn Pty,
    /// Which palette the fixed terminal colours resolve against. `TERM_BG` and `TERM_FG` are `both(…)` in
    /// `barehand-terminal::theme`, so this moves the bar's inks and the rule, not the screen.
    pub dark: bool,
    /// `prefers-reduced-motion`, as the shell read it.
    pub reduced: Reduced,
    /// The most bytes to read this frame. It belongs to the pipe, not to the view: for `barehand-terminal` the right
    /// value is its own ring cap, [`crate::pty::DEFAULT_RING_CAP`].
    pub read_limit: usize,
    /// A copy sink. `None` pushes egui's `OutputCommand::CopyText`, which the host's clipboard handling
    /// picks up from the frame output.
    pub on_copy: Option<&'a mut dyn FnMut(&str)>,
    /// The caret's blink period, or `None` for a steady caret.
    ///
    /// `None` is the default: the terminal model records the blink *request* but leaves animation to the
    /// host, because a timer on an idle terminal would burn CPU on repaint. The host supplies the caret
    /// cadence rather than this crate inventing one. [`caret_blink_on`] applies the phase either way.
    pub caret_blink: Option<Dur>,
    /// Whether a modifier-click on a link is forwarded as [`Action::Open`].
    pub open_links: bool,
    /// Whether `Ctrl`/`Cmd` is required to open a link, so a plain click still selects.
    pub open_needs_mod: bool,
}

/// What the frame did, for the host's meter and its next-frame decisions.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// Where this frame put each part of the pane, in points. A host that wants to anchor a context menu,
    /// draw a tab badge beside a button, or drive a synthetic click in a test needs these, and returning
    /// them from the frame is the only way to get them without duplicating the bar's layout rules.
    pub bands: Bands,
    /// Everything the host owes an answer for, in the order it happened.
    pub actions: Vec<Action>,
    /// The pipe's account of the frame. A non-zero [`Drain::undelivered`] is the hung-terminal signal.
    pub drain: Drain,
    /// Columns the pane is showing.
    pub cols: u16,
    /// Rows the pane is showing.
    pub rows: u16,
    /// This frame re-flowed the model and told the child.
    pub resized: bool,
    /// Another frame is owed: the entry is running, the caret is mid-blink, or the status line still reads
    /// "Copied". OR this into the shell's repaint decision; an idle pane asks for nothing.
    pub repaint: bool,
    /// The title the child last set with `OSC 0`/`2`, for the host's window caption.
    pub title: Option<String>,
    /// The caret's rect, `None` when the model or the view has it hidden.
    pub cursor_rect: Option<Rect>,
    /// Whether the pane took the keyboard this frame.
    pub focused: bool,
}

/// Where one frame put the parts of the pane, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bands {
    /// The `.term-bar` band, rule included.
    pub bar: Rect,
    /// The `+` button.
    pub new: Rect,
    /// The `^C` button.
    pub stop: Rect,
    /// The `Clear` button.
    pub clear: Rect,
    /// The scroll-to-bottom button.
    pub bottom: Rect,
    /// The `Copy` button.
    pub copy: Rect,
    /// The screen, which is the model's own grid rect.
    pub screen: Rect,
    /// The `.term-status` band.
    pub status: Rect,
}

/// The bar's strip and the opacity of this frame's fade-in.
#[derive(Clone, Copy)]
struct BarFrame {
    band: Rect,
    alpha: f32,
}

/// The most un-sent input a dock will hold in [`Dock::pending_input`]: 1 MiB.
///
/// A terminal is a **pipe**, not a document: the bytes a paste produces are transmitted to the child on
/// the next pump, so an unbounded buffer only ever represents a paste larger than the child is going to
/// read in one go. The bound is the one the frame can pay for: 1 MiB of `u8` is one `memcpy` and one
/// `Pipe::write_bytes`, and anything larger is refused *whole* (see [`Dock::send`]) rather than truncated —
/// half a bracketed paste (`ESC [ 2 0 0 ~` with no end marker) leaves the child in paste mode, and half a
/// command is a different command. The refusal is counted in [`Dock::refused_input`], so a host can say
/// "the paste was too large" instead of the pane looking dead.
pub const MAX_TYPED_BYTES: usize = 1 << 20;

/// Whether `add` more bytes fit in a buffer holding `used`, with no arithmetic that can wrap.
#[must_use]
fn input_fits(used: usize, add: usize) -> bool {
    used.saturating_add(add) <= MAX_TYPED_BYTES
}

/// Append one input event's bytes, whole or not at all, and count the refusal.
///
/// Returns whether they were queued. `bytes` is never partially copied: the caller checks
/// [`input_fits`] first (so a 5 MB paste is refused before its encoded copy is even allocated), and this
/// is the exact check that keeps the buffer under [`MAX_TYPED_BYTES`] for the small events.
fn queue_input(typed: &mut Vec<u8>, bytes: &[u8], refused: &mut u64) -> bool {
    if !input_fits(typed.len(), bytes.len()) {
        *refused += 1;
        return false;
    }
    typed.extend_from_slice(bytes);
    true
}

/// `egui::Rect` has no `Default` in this fork, and a zero-area rect is the honest empty value: `NOTHING`
/// is what egui itself uses for "nothing was allocated here", and it compares unequal to every real box,
/// so a host can ask `bands.copy.is_positive()` before it anchors a menu to it.
impl Default for Bands {
    fn default() -> Self {
        Bands {
            bar: Rect::NOTHING,
            new: Rect::NOTHING,
            stop: Rect::NOTHING,
            clear: Rect::NOTHING,
            bottom: Rect::NOTHING,
            copy: Rect::NOTHING,
            screen: Rect::NOTHING,
            status: Rect::NOTHING,
        }
    }
}

/// The view's half of the terminal: what a person is doing to the pane right now.
///
/// Not the screen — scrolling, the caret and the history all live in `barehand-terminal`, so a headless consumer
/// (`barehand-app`) reads exactly what the dock shows. This holds the pointer, the keyboard, the queued input and
/// two countdowns.
#[derive(Clone, Debug)]
pub struct Dock {
    /// Whether the bar offers the `+` (a new terminal). A host with one fixed shell turns this off.
    show_new: bool,
    /// The selection, in the model's flat row space. Data, not a widget.
    selection: Option<Selection>,
    /// Where the current drag is anchored, so a head can move without losing the tail.
    anchor: Option<FlatCell>,
    /// Whether the person is at the live prompt. Sticky: a user who scrolls up stays put while the child
    /// prints; a user at the bottom is followed.
    follow: bool,
    /// Remainder of trackpad gestures smaller than a terminal row.
    wheel_rest: f32,
    /// Bytes the person produced that the child has not been sent yet.
    typed: Vec<u8>,
    /// Input events refused because they did not fit [`MAX_TYPED_BYTES`]. Cumulative, so one paste a
    /// person did not see land is still reported after the next keystroke made room.
    refused: u64,
    /// The cell box the last frame measured, so the geometry survives a hidden frame.
    cell: Vec2,
    /// The pane's rect from the last painted frame, for a host holding a pointer position.
    pane: Option<Rect>,
    /// The screen generation last painted.
    painted: u64,
    /// Whether the last frame painted the pane, so the entry can restart when it becomes visible again.
    visible: bool,
    /// FreeHand's `rise-in` on `.termdock` (§5.3): the dock fades in once when it appears.
    enter: Countdown,
    /// The copy feedback's hold. `.act.copied` keeps the success ink for [`Dur::COPIED_HOLD`] (§4, §6.12).
    copied: f32,
    /// The caret blink's phase, in seconds.
    blink: f32,
    /// `Screen::bells()` as of the last frame, so a bell is reported once.
    bells: u64,
    /// The theme the two caches below were resolved against.
    theme: bool,
    /// The resolved bar geometry. `Look::resolve` reads the kit's `Tokens` and ten `unthemed` colour
    /// pairs, and each colour is a hex string the kit's parser turns into a `Color32` — so it runs on a
    /// theme flip, not on every frame. `Look` is `Copy`, so the frame takes a stack copy and the buttons
    /// stay free to borrow `self` mutably.
    look: Look,
    /// The renderer's style, cached for the same reason: `Style::from_tokens` re-reads `TERM_*` and builds
    /// a `FontId` (one `String`), and `barehand-terminal`'s pass wants a reference to it for the whole frame.
    style: Style,
}

/// A duration countdown advanced by the frame's `dt`, never by a clock.
///
/// An easing timeline suits an interpolated motion such as a notice card; here the two effects are a
/// fade that must reach its end and a label that must stay for a fixed hold, both of which want
/// "time left" rather than a curve. Only the countdown arithmetic lives here, where a test can pin it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Countdown {
    left: f32,
    total: f32,
}

impl Countdown {
    /// A countdown of `duration`, already finished when the duration is zero — which is what reduced
    /// motion produces, and why reduced motion costs no frames.
    #[must_use]
    pub fn starting(duration: Dur) -> Self {
        let total = duration.as_secs().max(0.0);
        Countdown { left: total, total }
    }

    /// Advance by one frame.
    pub fn tick(&mut self, dt: Dur) {
        self.left = (self.left - dt.as_secs()).max(0.0);
    }

    /// Whether it is still running, and therefore whether a repaint is owed.
    #[must_use]
    pub fn running(&self) -> bool {
        self.left > 0.0
    }

    /// `0.0` at the start, `1.0` at the end, clamped — the opacity a CSS fade reaches for.
    #[must_use]
    pub fn value(&self) -> f32 {
        if self.total <= 0.0 {
            return 1.0;
        }
        (1.0 - self.left / self.total).clamp(0.0, 1.0)
    }
}

impl Default for Dock {
    fn default() -> Self {
        Self::new()
    }
}

impl Dock {
    /// A dock with no selection, at the live prompt, with no input queued.
    #[must_use]
    pub fn new() -> Self {
        Dock {
            show_new: true,
            selection: None,
            anchor: None,
            follow: true,
            wheel_rest: 0.0,
            typed: Vec::new(),
            refused: 0,
            cell: Vec2::new(render::DEFAULT_CELL.0, render::DEFAULT_CELL.1),
            pane: None,
            painted: 0,
            visible: false,
            enter: Countdown::default(),
            copied: 0.0,
            blink: 0.0,
            bells: 0,
            theme: true,
            look: Look::resolve(true),
            style: Style::from_tokens(true),
        }
    }

    // ---- the state a host reads ------------------------------------------------------------------

    /// Show or hide the `+` button. The host still owns the tab list; this only controls the mark.
    pub fn set_new_enabled(&mut self, enabled: bool) {
        self.show_new = enabled;
    }

    /// The selection as data.
    #[must_use]
    pub fn selection(&self) -> Option<Selection> {
        self.selection
    }

    /// The text the selection covers, trimmed the way the model trims it, or `None` when it holds nothing.
    #[must_use]
    pub fn selected_text(&self, term: &Terminal) -> Option<String> {
        let sel = self.selection?;
        if !geom::is_non_empty(&sel) {
            return None;
        }
        let text = term.screen().selected_text(&sel);
        if text.is_empty() { None } else { Some(text) }
    }

    /// Drop the selection — after a copy, and when the person presses Escape.
    pub fn clear_selection(&mut self) {
        self.selection = None;
        self.anchor = None;
    }

    /// Set the selection. Public because a host with its own gesture — a shift-click that extends, a
    /// "select all", a find bar that jumps to a match — needs the same data the drag writes, and a second
    /// private representation is how a pane ends up highlighting one range and copying another.
    pub fn set_selection(&mut self, sel: Selection) {
        self.anchor = Some(sel.anchor);
        self.selection = Some(sel);
    }

    /// Seconds left on the copy feedback, for a host that shows it somewhere other than the status band.
    #[must_use]
    pub fn copied_hold(&self) -> f32 {
        self.copied
    }

    /// Whether new output pulls the pane to the prompt.
    #[must_use]
    pub fn follows_output(&self) -> bool {
        self.follow
    }

    /// Set the follow rule. Typing turns it on by itself: a prompt being typed into is the live one, and
    /// leaving the caret in history while the next character lands is how a pane looks broken.
    pub fn set_follow(&mut self, follow: bool) {
        self.follow = follow;
    }

    /// Queue bytes for the child: a paste, a command the host wants run, the interrupt button. They leave
    /// inside the next [`Self::pump`] or [`Self::draw`], after the model's answers.
    ///
    /// The queue holds at most [`MAX_TYPED_BYTES`]. A request that does not fit is refused **whole** — a
    /// truncated bracketed paste breaks the child's paste state and a truncated command is a different
    /// command — and counted in [`Self::refused_input`]. Returns how many bytes were queued
    /// (`bytes.len()`, or `0` for a refusal), which is the caller-visible half of that answer.
    pub fn send(&mut self, bytes: &[u8]) -> usize {
        if queue_input(&mut self.typed, bytes, &mut self.refused) {
            bytes.len()
        } else {
            0
        }
    }

    /// What is still queued. Never more than [`MAX_TYPED_BYTES`].
    #[must_use]
    pub fn pending_input(&self) -> &[u8] {
        &self.typed
    }

    /// How many input events were refused because the queue was full. Typed data, for a host that wants to
    /// say so: the alternative is a paste that silently does nothing.
    #[must_use]
    pub const fn refused_input(&self) -> u64 {
        self.refused
    }

    /// The cell box the last frame measured.
    #[must_use]
    pub fn cell(&self) -> Vec2 {
        self.cell
    }

    /// The pane's rect from the last painted frame, so a host with a pointer position can ask for a row.
    /// `None` before the first paint.
    #[must_use]
    pub fn pane(&self) -> Option<Rect> {
        self.pane
    }

    /// The scroll offset the pane is showing, in rows of history.
    #[must_use]
    pub fn scroll(&self, term: &Terminal) -> usize {
        term.screen().scroll_top()
    }

    /// Scroll to a row of history by hand. `0` is the live prompt; the model clamps to its own cap.
    pub fn scroll_to(&mut self, term: &mut Terminal, rows: usize) {
        self.wheel_rest = 0.0;
        term.screen_mut().set_scroll_top(rows);
        self.follow = term.screen().scroll_top() == 0;
    }

    /// Whether the caret should be drawn *now*: the model's rule, plus the two conditions only a view can
    /// know — the pane has focus, and a blink cadence was supplied.
    #[must_use]
    pub fn caret_shown(&self, screen: &Screen, focused: bool, io: &Io<'_>) -> bool {
        render::caret_visible(screen)
            && caret_blink_on(screen.cursor().shape, focused, io.caret_blink, io.reduced, self.blink)
    }

    /// The status line this dock would draw, as text. Public because it is the dock's diagnosis of its own
    /// pane, and a host that shows the meter line elsewhere should show the same one.
    #[must_use]
    pub fn status_line(&self, term: &Terminal) -> String {
        let screen = term.screen();
        let mut s = String::new();
        if self.copied > 0.0 {
            let _ = write!(s, "{}", translate("Copied"));
        } else if let Some(title) = screen.title() {
            let _ = write!(s, "{title}");
        } else {
            let _ = write!(s, "{}", translate("Terminal"));
        }
        let _ = write!(s, "  {}×{}", screen.cols(), screen.rows());
        let hist = screen.scrollback_len();
        if hist > 0 {
            let _ = write!(s, "  {} {hist}", translate("History"));
        }
        if screen.scroll_top() > 0 {
            let _ = write!(s, "  ↑{}", screen.scroll_top());
        }
        // Every counter the model keeps is one the user is owed: history that was dropped, bytes that
        // were parsed and thrown away. Not a status line full of numbers — the two that mean something.
        if screen.dropped_lines() > 0 {
            let _ = write!(s, "  −{}", screen.dropped_lines());
        }
        if screen.ignored_bytes() > 0 {
            let _ = write!(s, "  ?{}", screen.ignored_bytes());
        }
        s
    }

    /// The dock's geometry, as resolved for the theme the last frame used.
    #[must_use]
    pub fn look(&self) -> Look {
        self.look
    }

    /// The renderer style the dock is caching, for a host that paints a transcript block with the same
    /// tokens and does not want to build a second one.
    #[must_use]
    pub fn style(&self) -> &Style {
        &self.style
    }

    /// Re-resolve the cached colours and numbers if the theme flipped. Cheap and idempotent, which is why
    /// the frame calls it unconditionally.
    fn sync_theme(&mut self, dark: bool) {
        if self.theme != dark {
            self.theme = dark;
            self.look = Look::resolve(dark);
            self.style = Style::from_tokens(dark);
        }
    }

    // ---- the frame -----------------------------------------------------------------------------

    /// Read the pipe, answer the child, send what the person typed. No `egui`, no painting.
    ///
    /// **A tab that is not visible still needs this every frame.** The hang `barehand-terminal` measured is a
    /// *blocking question* (`barehand-terminal/src/pty.rs`), and a dock that only drains while it is on screen
    /// hands the shell back that bug one tab bar away: switch away from a shell that queried, and the shell
    /// inside it stops producing output.
    pub fn pump(&mut self, term: &mut Terminal, pty: &mut dyn Pty, budget: usize) -> Drain {
        let dropped = term.screen().dropped_lines();
        let alt = term.screen().alt_screen();
        let d = pipe::drain(term, pty, &self.typed, budget);
        self.typed.clear();
        if alt != term.screen().alt_screen() {
            self.clear_selection();
            self.wheel_rest = 0.0;
        } else if let Some(mut sel) = self.selection {
            // Selections are in flat coordinates. History eviction shifts every surviving row.
            let shift = usize::try_from(term.screen().dropped_lines() - dropped).unwrap_or(usize::MAX);
            if sel.anchor.row.min(sel.head.row) < shift {
                self.clear_selection();
            } else {
                sel.anchor.row -= shift;
                sel.head.row -= shift;
                self.selection = Some(sel);
                if let Some(anchor) = &mut self.anchor {
                    anchor.row = anchor.row.saturating_sub(shift);
                }
            }
        }
        if d.fed > 0 && self.follow {
            term.screen_mut().set_scroll_top(0);
        }
        self.painted = term.generation();
        d
    }

    /// One frame of the pane.
    ///
    /// Claims the whole remaining height: bar at the top, status at the bottom, the screen sized to whole
    /// cells in between.
    #[must_use = "a frame produces actions; dropping it loses the copy, the link and the resize request"]
    pub fn draw(&mut self, ui: &mut Ui, term: &mut Terminal, io: &mut Io<'_>) -> Outcome {
        let dt = Dur::secs(ui.input(|i| i.stable_dt).max(0.0));
        let mut out = Outcome::default();
        let mut actions: Vec<Action> = Vec::new();

        self.sync_theme(io.dark);

        // 1. answer first: everything below paints the result of this read.
        let drain = self.pump(term, io.pty, io.read_limit);
        for ev in &drain.events {
            if let Some(a) = event_action(ev) {
                actions.push(a);
            }
        }
        if term.screen().bells() > self.bells {
            self.bells = term.screen().bells();
            actions.push(Action::Bell);
        }
        out.drain = drain;

        // 2. geometry, then the model's own reflow. This crate never re-wraps a row.
        let cell = render::measure(ui, &self.style);
        self.cell = cell;
        let look = self.look;
        let pane = ui.available_rect_before_wrap();
        let bar_inset = 14.0;
        let bar_rect = Rect::from_min_size(
            Pos2::new(pane.left(), pane.bottom() - bar_inset - look.bar_h(cell)),
            Vec2::new(pane.width(), look.bar_h(cell)),
        );
        // The dock owns its whole pane, and the screen's text sits inside the reference's
        // `padding:6px 10px` rather than against the pane's edges. The bar is a floating capsule,
        // so it no longer reserves a band below the screen: the console continues to the bottom
        // and the capsule sits over it.
        ui.painter().rect_filled(pane, 0.0, self.style.bg);
        let screen_rect = Rect::from_min_max(
            Pos2::new(pane.left() + look.screen_pad_x, pane.top() + look.screen_pad_y),
            Pos2::new(pane.right() - look.screen_pad_x, pane.bottom() - look.screen_pad_y),
        );
        let (cols, rows) = geom::grid_size(screen_rect.size(), cell);
        out.cols = cols;
        out.rows = rows;
        out.resized = pipe::apply_size(term, io.pty, cols, rows);
        if out.resized {
            self.clear_selection();
        }

        // 3. the entry, restarted the frame the pane becomes visible and collapsed by reduced motion.
        if !self.visible {
            self.enter = Countdown::starting(io.reduced.duration(Dur::RISE_IN));
        }
        self.visible = true;
        self.enter.tick(dt);
        let alpha = self.fade(io.reduced);

        // 4. the screen. The model's pass builds one `LayoutJob` per row; nothing here lays out a glyph.
        let blink_on = caret_blink_on(
            term.screen().cursor().shape,
            true,
            io.caret_blink,
            io.reduced,
            self.blink,
        );
        let rendered = render::render_measured(ui, term.screen(), &self.style, screen_rect, cell, blink_on);
        self.pane = Some(rendered.rect);
        self.painted = rendered.generation;
        out.bands.screen = rendered.rect;

        // 5. the pointer, the wheel, the keyboard.
        let focused = self.pointer(ui, term, &rendered, &mut actions, io);
        self.wheel(ui, term, &rendered.response);
        self.type_into(ui, term, focused, &mut actions);

        // 6. the wash, the caret phase, the ring, then the floating bottom control dock.
        self.paint_selection(ui, term.screen(), &self.style, &rendered);
        let animate = focused && term.screen().cursor().shape.blinks() && render::caret_visible(term.screen());
        let blinking = self.tick_blink(io, dt, animate);
        out.cursor_rect = rendered.cursor_rect;
        out.focused = focused;
        self.focus_ring(ui, &rendered, &look, focused, alpha);
        out.bands.status = Rect::NOTHING;
        self.bar(
            ui,
            &look,
            term,
            BarFrame { band: bar_rect, alpha },
            &mut actions,
            &mut out.bands,
        );
        self.copied = (self.copied - dt.as_secs()).max(0.0);

        // Input is collected after pump; a one-shot event needs a frame to flush it.
        out.repaint = self.enter.running() || blinking || self.copied > 0.0 || !self.typed.is_empty();
        if out.repaint {
            ui.ctx().request_repaint();
        }
        out.actions = actions;
        // The sinks, after the frame is composed. A copy goes to the host's callback when it supplied one,
        // and otherwise to egui's output command — the command `barehand-app`'s frame tail hands to its clipboard
        // worker, so the OS clipboard is still never opened here.
        for a in &out.actions {
            match a {
                Action::Copy { text } => match io.on_copy.as_mut() {
                    Some(sink) => sink(text),
                    None => ui.ctx().copy_text(text.clone()),
                },
                Action::Open { url } if io.open_links => render::open_link(ui, url),
                _ => {}
            }
        }
        out.title = term.screen().title().map(str::to_owned);
        out
    }

    /// The dock's opacity this frame: `0 → 1` across `rise-in`, and always `1` at rest or under reduced
    /// motion, which collapses the duration to zero and so has no frames to fade through.
    #[must_use]
    fn fade(&self, reduced: Reduced) -> f32 {
        if reduced.animates() { self.enter.value() } else { 1.0 }
    }

    /// `.term-bar` (§3.8, `panels.css:39-65`): `flex; gap:4px; padding:4px 8px`, a 1px rule of `#26262b`,
    /// buttons `#a1a1aa` → `#fff` on `rgba(255,255,255,.08)`. FreeHand's order is
    /// `div.term-tabs, button.icon(+), span.grow, button.quiet "^C", button.quiet Clear, button.icon(⌄)`;
    /// `Copy` joins the right-hand group so the dock can copy directly, and every mark stays
    /// 12×12 inside a 20×20 box (§3.8's icon table, `panels.css:51-52`).
    fn bar(
        &mut self,
        ui: &mut Ui,
        look: &Look,
        term: &mut Terminal,
        frame: BarFrame,
        out: &mut Vec<Action>,
        bands: &mut Bands,
    ) {
        let BarFrame { band, alpha } = frame;
        bands.bar = band;

        let cy = band.center().y;
        let x = band.min.x + look.pad_x;
        if self.show_new {
            let at = button_rect(x, cy, look.button);
            bands.new = at;
            if self.mark(ui, look, at, marks::NEW, translate("New terminal"), alpha) {
                out.push(Action::New);
            }
        } else {
            bands.new = Rect::NOTHING;
        }

        let scrolled = term.screen().scroll_top() > 0;
        let right = [
            (marks::BOTTOM, translate("Scroll to bottom"), scrolled),
            (marks::CLEAR, translate("Clear"), true),
            (marks::STOP, translate("^C"), true),
            (marks::COPY, translate("Copy"), true),
        ];
        // One floating capsule for the four right-hand marks. Its radius matches the window's
        // rounded chrome rather than the button hover radius.
        let group_w = 4.0 * look.button + 3.0 * look.gap + 8.0;
        let group = Rect::from_center_size(Pos2::new(band.center().x, cy), Vec2::new(group_w, look.button + 8.0));
        ui.painter()
            .rect_filled(group, group.height() * 0.5, fade(look.capsule, alpha));
        ui.painter().rect_stroke(
            group,
            12.0,
            Stroke::new(1.0, fade(look.border, alpha)),
            egui::StrokeKind::Inside,
        );
        let mut x = group.right() - 4.0;
        for (id, label, enabled) in right {
            x -= look.button;
            let at = button_rect(x, cy, look.button);
            match id {
                marks::BOTTOM => bands.bottom = at,
                marks::CLEAR => bands.clear = at,
                marks::STOP => bands.stop = at,
                marks::COPY => bands.copy = at,
                _ => {}
            }
            let clicked = self.mark(ui, look, at, id, label, alpha) && enabled;
            if clicked {
                match id {
                    marks::COPY => {
                        if let Some(text) = self.selected_text(term) {
                            self.copied = Dur::COPIED_HOLD.as_secs();
                            out.push(Action::Copy { text });
                        }
                    }
                    marks::STOP => {
                        // `^C` is one byte, so a refusal here would mean the queue is already wedged;
                        // the counter still records it rather than the click doing nothing unnamed.
                        self.send(keys::INTERRUPT);
                    }
                    marks::CLEAR => self.clear(term.screen_mut()),
                    marks::BOTTOM => self.scroll_to(term, 0),
                    _ => {}
                }
            }
            x -= look.gap;
        }
    }

    fn mark(&mut self, ui: &mut Ui, look: &Look, rect: Rect, icon: &str, label: &str, alpha: f32) -> bool {
        let response = ui.allocate_rect(rect, Sense::click());
        let hot = response.hovered() || response.has_focus();
        if hot {
            ui.painter().rect_filled(rect, look.radius_sm, fade(look.hover, alpha));
        }
        let ink = if hot { look.ink_hover } else { look.ink };
        let shrink = (look.button - look.mark) * 0.5;
        paint_mark(ui.painter(), rect.shrink(shrink), icon, fade(ink, alpha));
        response.widget_info(|| WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
        let clicked = response.clicked();
        // Last, because the kit's tooltip combinator takes the response by value.
        let _ = response.on_hover_text(label);
        clicked
    }

    /// Clear: drop the history and home the cursor. The transcript keeps its own rows — this is the dock's
    /// view, which is what FreeHand's `Clear` says it is.
    fn clear(&mut self, screen: &mut Screen) {
        screen.clear_scrollback();
        screen.set_scroll_top(0);
        self.follow = true;
        self.clear_selection();
    }

    /// The drag, the double-click word, the triple-click line, the link click. Returns focus.
    fn pointer(&mut self, ui: &mut Ui, term: &mut Terminal, r: &Rendered, out: &mut Vec<Action>, io: &Io<'_>) -> bool {
        let resp = &r.response;
        let at = ui.input(|i| i.pointer.interact_pos());
        let mods = ui.input(|i| i.modifiers);
        if resp.clicked() || resp.drag_started() {
            resp.request_focus();
        }
        if resp.clicked()
            && io.open_links
            && (!io.open_needs_mod || mods.ctrl || mods.command)
            && let Some(pos) = at
            && let Some(link) = r.link_at(pos)
        {
            let url = link.url.clone();
            out.push(Action::Open { url });
        }
        if let Some(cell) = at.and_then(|p| r.cell_at(p)) {
            if resp.drag_started() {
                self.anchor = Some(cell);
                self.selection = Some(Selection::point(cell.row, cell.col));
                self.follow = false;
            } else if resp.dragged()
                && let Some(anchor) = self.anchor
            {
                self.selection = Some(Selection { anchor, head: cell });
            }
            if resp.double_clicked() {
                self.pick_word(term, cell);
            } else if resp.triple_clicked() {
                self.pick_line(term, cell);
            }
        }
        if resp.drag_stopped() {
            self.anchor = None;
            // A drag that ends on one cell selected nothing. Leaving a stale range behind would let a
            // later Ctrl+Shift+C copy text the person stopped pointing at.
            if self.selection.is_some_and(|s| !geom::is_non_empty(&s)) {
                self.clear_selection();
            }
        }
        if resp.lost_focus() {
            self.anchor = None;
        }
        let focused = resp.has_focus();
        if focused {
            // Everything the pane consumes stays out of the shell's own bindings: Tab, the arrows and
            // Escape are the child's keys, and egui's focus traversal would otherwise steal all three.
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    resp.id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                );
            });
        }
        focused
    }

    /// Double-click: the word under the caret, not the row.
    fn pick_word(&mut self, term: &Terminal, cell: FlatCell) {
        let Some(text) = row_text(term.screen(), cell.row) else {
            return;
        };
        self.anchor = Some(cell);
        self.selection = Some(geom::select_word(&text, cell));
        self.follow = false;
    }

    /// Triple-click: the whole logical line, which is a *command* — a row that wrapped across three
    /// physical rows is still one thing to copy (`Screen::logical_rows` joins them on the `wrapped` flag).
    fn pick_line(&mut self, term: &Terminal, cell: FlatCell) {
        let start = logical_start(term.screen(), cell.row);
        let rows = term.screen().logical_rows(start);
        let last = rows.last().copied().unwrap_or(cell.row);
        let end = row_text(term.screen(), last).map_or(0, |t| geom::line_range(&t).1);
        self.anchor = Some(FlatCell { row: start, col: 0 });
        self.selection = Some(Selection {
            anchor: FlatCell { row: start, col: 0 },
            head: FlatCell { row: last, col: end },
        });
        self.follow = false;
    }

    /// The wheel and the trackpad. Scrolling up releases the follow rule; reaching the bottom restores it.
    fn wheel(&mut self, ui: &mut Ui, term: &mut Terminal, resp: &Response) {
        if !resp.hovered() {
            return;
        }
        let max = term.screen().max_scroll();
        if max == 0 {
            // Nothing to scroll into: the alternate buffer, or a pane that has never wrapped. Leave the
            // delta for whatever the host has in mind rather than swallowing it.
            return;
        }
        let mut scroll = geom::Scroll {
            top: term.screen().scroll_top(),
            rest: self.wheel_rest,
        };
        let moved = ui.input_mut(|input| {
            input.consume_vertical_wheel(|delta| {
                scroll = scroll.tick(delta, self.cell.y, max);
                if delta > 0.0 {
                    scroll.top == max
                } else {
                    scroll.top == 0
                }
            })
        });
        if moved {
            self.wheel_rest = scroll.rest;
            term.screen_mut().set_scroll_top(scroll.top);
            self.follow = scroll.top == 0;
            self.drop_selection_outside_view(term);
        }
    }

    /// A selection whose rows have scrolled away is not a selection. Dropping it beats copying the wrong
    /// text a minute later.
    fn drop_selection_outside_view(&mut self, term: &Terminal) {
        let Some(sel) = self.selection else {
            return;
        };
        let base = term.screen().view_base();
        let last = base.saturating_add(usize::from(term.screen().rows()));
        let (r0, _, r1, _) = sel.bounds();
        if r1 < base || r0 >= last {
            self.clear_selection();
        }
    }

    /// Keys and pastes, encoded the way the child asked and queued for the next pump.
    fn type_into(&mut self, ui: &mut Ui, term: &mut Terminal, focused: bool, out: &mut Vec<Action>) {
        if !focused {
            return;
        }
        let modes = keys::Modes::of(term.screen());
        // Retain unrelated pointer, wheel and window events for widgets painted after the dock.
        let (mut events, m) = ui.input_mut(|i| (std::mem::take(&mut i.events), i.modifiers));
        let has_space_text = events.iter().any(|e| matches!(e, egui::Event::Text(t) if t == " "));
        let alt_gr_text = m.ctrl && m.alt && events.iter().any(|e| matches!(e, egui::Event::Text(_)));
        let mut typed = std::mem::take(&mut self.typed);
        let mut refused = 0u64;
        events.retain(|ev| {
            match ev {
                egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                    queue_input(&mut typed, text.as_bytes(), &mut refused);
                }
                egui::Event::Text(t) => {
                    if m.alt == m.ctrl {
                        // AltGr is reported as Ctrl+Alt on Windows. Its committed text is literal.
                        queue_input(&mut typed, t.as_bytes(), &mut refused);
                    } else if m.alt {
                        if input_fits(typed.len(), t.len()) && input_fits(typed.len() + t.len(), t.chars().count()) {
                            keys::append_text(&mut typed, t, m);
                        } else {
                            refused += 1;
                        }
                    }
                }
                egui::Event::Key {
                    key,
                    pressed,
                    modifiers,
                    ..
                } => {
                    if !*pressed
                        || (*key == egui::Key::Space && has_space_text && !modifiers.ctrl)
                        || (alt_gr_text && modifiers.ctrl && modifiers.alt && keys::ctrl_byte(*key).is_some())
                    {
                        return false;
                    }
                    if matches!(key, egui::Key::C | egui::Key::X)
                        && modifiers.ctrl
                        && !modifiers.alt
                        && let Some(text) = self.selected_text(term)
                    {
                        self.copied = Dur::COPIED_HOLD.as_secs();
                        out.push(Action::Copy { text });
                        return false;
                    }
                    if *key == egui::Key::C && modifiers.ctrl && modifiers.shift && !modifiers.alt {
                        return false;
                    }
                    if let Some(bytes) = keys::encode_key(*key, *modifiers, modes, &mut [0; 7]) {
                        queue_input(&mut typed, bytes, &mut refused);
                    }
                }
                egui::Event::Paste(text) => {
                    // Check the source length before writing into the queue. The
                    // wrapper is `ESC [ 2 0 0 ~` … `ESC [ 2 0 1 ~` when the child asked for one.
                    let ceiling = text.len().saturating_add(keys::paste_overhead(modes));
                    if !input_fits(typed.len(), ceiling) {
                        refused += 1;
                        return false;
                    }
                    keys::append_paste(&mut typed, text, modes);
                }
                egui::Event::Copy | egui::Event::Cut => {
                    if let Some(text) = self.selected_text(term) {
                        self.copied = Dur::COPIED_HOLD.as_secs();
                        out.push(Action::Copy { text });
                    }
                }
                _ => return true,
            }
            false
        });
        ui.input_mut(|i| i.events = events);
        self.refused = self.refused.saturating_add(refused);
        self.typed = typed;
        if !self.typed.is_empty() {
            // Any keystroke returns the pane to the prompt: the caret would otherwise be drawn in history
            // while the character lands at the live row.
            self.follow = true;
            self.wheel_rest = 0.0;
            term.screen_mut().set_scroll_top(0);
        }
    }

    /// Paint the selection in the model's own wash colour, under nothing and over the rows.
    fn paint_selection(&self, ui: &Ui, screen: &Screen, style: &Style, r: &Rendered) {
        if let Some(sel) = self.selection
            && geom::is_non_empty(&sel)
        {
            render::paint_selection(ui, screen, style, &r.grid, &sel);
        }
    }

    /// Advance the caret phase. Returns whether a repaint is owed.
    fn tick_blink(&mut self, io: &Io<'_>, dt: Dur, focused: bool) -> bool {
        let Some(period) = io.caret_blink else {
            self.blink = 0.0;
            return false;
        };
        if !focused || !io.reduced.animates() || period.as_secs() <= 0.0 {
            self.blink = 0.0;
            return false;
        }
        let cycle = period.as_secs() * 2.0;
        self.blink = (self.blink + dt.as_secs()) % cycle;
        true
    }

    /// `.terminal-screen:focus{outline:2px solid #618eef}` (workbench.css:61, §4). FreeHand gives the screen
    /// its own focus hue — neither `--accent` nor `--muted` — so the ring is `TERM_FOCUS` at the theme's own
    /// outline width and offset.
    fn focus_ring(&self, ui: &Ui, r: &Rendered, look: &Look, focused: bool, alpha: f32) {
        if focused {
            ui.painter().rect_stroke(
                r.rect.expand(look.ring_offset),
                look.radius,
                Stroke::new(look.ring_width, fade(look.focus, alpha)),
                egui::StrokeKind::Middle,
            );
        }
    }
}

/// The one action an event is worth to the host, if any.
///
/// Mode, mouse, bracketed-paste, caret-visibility and alt-screen events are *reported* by the model and
/// need no answer here: the dock reads `Screen::mouse()` and `Screen::alt_screen()` directly when it needs
/// them, and re-dispatching a state change as an event would give the host two sources of truth.
#[must_use]
pub fn event_action(ev: &TermEvent) -> Option<Action> {
    match ev {
        TermEvent::Clipboard { credential, contents } => Some(Action::Clipboard {
            credential: *credential,
            contents: contents.clone(),
        }),
        TermEvent::ResizeRequest { rows, cols } => Some(Action::ResizeRequest {
            rows: *rows,
            cols: *cols,
        }),
        TermEvent::Unsupported(what) => Some(Action::Unsupported(what)),
        _ => None,
    }
}

/// Whether the caret is drawn at this instant.
///
/// Four conditions, and only the last is the view's: a program that asked for a steady caret never gets a
/// blinking one, a pane without focus shows a steady block rather than a metronome, reduced motion means no
/// phase at all, and no period means no animation — `barehand-terminal`'s documented default (`barehand-terminal`'s notes;
/// DECSCUSR *blinking* is stored and drawn, never animated).
#[must_use]
pub fn caret_blink_on(shape: CursorShape, focused: bool, period: Option<Dur>, reduced: Reduced, phase: f32) -> bool {
    if !shape.blinks() || !focused {
        return true;
    }
    match period {
        Some(p) if reduced.animates() && p.as_secs() > 0.0 => phase < p.as_secs(),
        _ => true,
    }
}

/// The text of a flat row, for the word and line rules.
#[must_use]
fn row_text(screen: &Screen, row: usize) -> Option<String> {
    screen.flat_line(row).map(Line::text)
}

/// The first flat row of the logical line containing `row`: walk back over rows whose predecessor is
/// flagged `wrapped`. `Screen::logical_rows` walks *forward*, so the anchor needs this half.
#[must_use]
fn logical_start(screen: &Screen, row: usize) -> usize {
    let mut start = row;
    while start > 0 {
        let wrapped = screen.flat_line(start - 1).is_some_and(|line| line.wrapped);
        if !wrapped {
            break;
        }
        start -= 1;
    }
    start
}

/// Draw one bar mark.
///
/// The marks are drawn directly from primitives so the terminal crate stays self-contained; the
/// bar's ink is the dock's own fixed pair (`#a1a1aa` → `#fff`, the same in both themes).
fn paint_mark(p: &egui::Painter, rect: Rect, id: &str, ink: Color32) {
    // All controls share one 12-unit optical box, stroke weight and 8.2-unit ink extent.
    let unit = rect.width() / 12.0;
    let stroke = Stroke::new(1.25 * unit.max(0.85), ink);
    let line = |a: Pos2, b: Pos2| p.line_segment([a, b], stroke);
    let c = rect.center();
    let ink_extent = 4.1 * unit;
    match id {
        marks::COPY => {
            let back = Rect::from_min_size(Pos2::new(c.x - 4.0 * unit, c.y - 3.6 * unit), Vec2::splat(6.4 * unit));
            let front = Rect::from_min_size(Pos2::new(c.x - 1.6 * unit, c.y - 1.4 * unit), Vec2::splat(5.6 * unit));
            p.rect_stroke(back, 1.2 * unit, stroke, egui::StrokeKind::Inside);
            p.rect_stroke(front, 1.2 * unit, stroke, egui::StrokeKind::Inside);
        }
        marks::STOP => {
            p.rect_filled(Rect::from_center_size(c, Vec2::splat(7.0 * unit)), 1.2 * unit, ink);
        }
        marks::CLEAR => {
            let top = c.y - 3.1 * unit;
            let half = 3.2 * unit;
            line(Pos2::new(c.x - half, top), Pos2::new(c.x + half, top));
            line(Pos2::new(c.x, top - 1.4 * unit), Pos2::new(c.x, top));
            p.rect_stroke(
                Rect::from_min_max(
                    Pos2::new(c.x - 2.8 * unit, top + 1.4 * unit),
                    Pos2::new(c.x + 2.8 * unit, c.y + 4.4 * unit),
                ),
                1.2 * unit,
                stroke,
                egui::StrokeKind::Inside,
            );
        }
        marks::BOTTOM => {
            line(Pos2::new(c.x, c.y + ink_extent), Pos2::new(c.x, c.y - ink_extent));
            line(
                Pos2::new(c.x, c.y - ink_extent),
                Pos2::new(c.x - 2.6 * unit, c.y - ink_extent + 2.6 * unit),
            );
            line(
                Pos2::new(c.x, c.y - ink_extent),
                Pos2::new(c.x + 2.6 * unit, c.y - ink_extent + 2.6 * unit),
            );
        }
        marks::NEW => {
            let half = rect.width() * 0.3;
            line(Pos2::new(c.x - half, c.y), Pos2::new(c.x + half, c.y));
            line(Pos2::new(c.x, c.y - half), Pos2::new(c.x, c.y + half));
        }
        // An unknown id draws nothing.
        _ => {}
    }
}

/// The box a bar mark sits in: `button` points square, centred on `(x, cy)`.
#[must_use]
fn button_rect(x: f32, cy: f32, button: f32) -> Rect {
    Rect::from_min_max(
        Pos2::new(x, cy - button * 0.5),
        Pos2::new(x + button, cy + button * 0.5),
    )
}

/// Multiply a colour's alpha, which is what CSS opacity does to a painted element: the hue is untouched,
/// only the coverage changes. `gamma_multiply` would dim the channels instead, and a fade that greys the
/// dock's ink is not a fade.
#[must_use]
fn fade(c: Color32, alpha: f32) -> Color32 {
    let a = alpha.clamp(0.0, 1.0);
    if a >= 1.0 {
        return c;
    }
    // `to_srgba_unmultiplied`, not `c.r()`: egui 0.37's accessors hand back the **linear** channel
    // (`ecolor/src/color.rs`), and scaling those is the defect this call would otherwise ship — a
    // half-faded `#112233` came out as `(9, 17, 26)`, a visibly greyer ink, until a test caught it.
    let [r, g, b, o] = c.to_srgba_unmultiplied();
    let out = (f32::from(o) * a).round() as u8;
    Color32::from_rgba_unmultiplied(r, g, b, out)
}

/// The dock's measured numbers, every one read from a token.
///
/// The metrics follow FreeHand's terminal bar (`gap:4px; padding:4px 8px; font-size:12px`, status line
/// `11px; padding:2px 10px 4px`) and icon boxes (`.term-tab .icon` 20×20, `.icon .i` 12×12). Colours come
/// from `crate::theme` (`TERM_*` and the focus-ring constants); the unit tests below pin the resolved
/// values so a token change cannot silently resize the dock.
#[derive(Clone, Copy, Debug)]
pub struct Look {
    /// The bar's `gap:4px`, which is also the button's padding.
    pub gap: f32,
    /// The bar's `padding:4px 8px`, horizontally.
    pub pad_x: f32,
    /// `.terminal-screen`'s `padding:6px 10px`, horizontally.
    pub screen_pad_x: f32,
    /// …and vertically.
    pub screen_pad_y: f32,
    /// The floating control capsule's fill, a step above the dock's own background.
    pub capsule: Color32,
    /// The mark inside a button: 12×12.
    pub mark: f32,
    /// The button box: 20×20 — the mark plus one gap on each side.
    pub button: f32,
    /// `radius_sm`, the hover fill's radius.
    pub radius_sm: f32,
    /// `.terminal-screen`'s radius: 8px (`control_radius`).
    pub radius: f32,
    /// The 1px rule under the bar, in `TERM_BORDER`.
    pub rule: Stroke,
    /// `TERM_INK`.
    pub ink: Color32,
    /// `TERM_INK_HOVER`.
    pub ink_hover: Color32,
    /// `TERM_HOVER_FILL`.
    pub hover: Color32,
    /// `TERM_TAB_ON`.
    pub tab_on: Color32,
    /// `TERM_STATUS`.
    pub status_ink: Color32,
    /// `TERM_BORDER`.
    pub border: Color32,
    /// `TERM_FOCUS`.
    pub focus: Color32,
    /// `TERM_BG`.
    pub bg: Color32,
    /// `TERM_FG`.
    pub fg: Color32,
    /// The focus outline's width: 2px.
    pub ring_width: f32,
    /// …and its offset: 2px.
    pub ring_offset: f32,
    /// The bar's `font-size:12px`.
    pub bar_font: f32,
    /// `.term-status`'s `11px`.
    pub status_font: f32,
    /// The status band's `padding:2px 10px 4px`, top.
    pub status_top: f32,
    /// …side.
    pub status_side: f32,
    /// …bottom.
    pub status_bottom: f32,
}

impl Look {
    /// Resolve the dock's numbers for a theme.
    #[must_use]
    pub fn resolve(dark: bool) -> Self {
        let u = crate::theme::TERM_BORDER.color(dark);
        Look {
            gap: 4.0,
            pad_x: 8.0,
            screen_pad_x: 10.0,
            screen_pad_y: 6.0,
            capsule: Color32::from_rgb(0x1e, 0x1e, 0x20),
            mark: 12.0,
            button: 20.0,
            radius_sm: 6.0,
            radius: 8.0,
            rule: Stroke::new(1.0, u),
            ink: crate::theme::TERM_INK.color(dark),
            ink_hover: crate::theme::TERM_INK_HOVER.color(dark),
            hover: crate::theme::TERM_HOVER_FILL.color(dark),
            tab_on: crate::theme::TERM_TAB_ON.color(dark),
            status_ink: crate::theme::TERM_STATUS.color(dark),
            border: u,
            focus: crate::theme::TERM_FOCUS.color(dark),
            bg: crate::theme::TERM_BG.color(dark),
            fg: crate::theme::TERM_FG.color(dark),
            ring_width: crate::theme::FOCUS_OUTLINE_WIDTH,
            ring_offset: crate::theme::FOCUS_OUTLINE_OFFSET,
            bar_font: 12.0,
            status_font: 11.0,
            status_top: 2.0,
            status_side: 10.0,
            status_bottom: 4.0,
        }
    }

    /// The bar's height: the `padding:4px 8px` band around a 20×20 button, which is the 28px the kit's
    /// `control_height` measures. It never drops below one text row, so a theme with taller controls
    /// cannot clip a mark.
    #[must_use]
    pub fn bar_h(&self, cell: Vec2) -> f32 {
        (self.button + 2.0 * self.gap).max(cell.y)
    }

    /// The status band: its line box plus its own padding.
    #[must_use]
    pub fn status_h(&self) -> f32 {
        self.status_font * bh_shterm::render::LINE_HEIGHT + self.status_top + self.status_bottom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ime_space_repeats_and_altgr_reach_the_pty_once_without_consuming_pointer_events() {
        use egui::{Event, ImeEvent, Key, Modifiers};
        let ctx = egui::Context::default();
        let mut term = Terminal::default();
        let mut dock = Dock::new();
        let key = |key, repeat, modifiers| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers,
        };
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.input_mut(|i| {
                i.events = vec![
                    Event::Ime(ImeEvent::Commit("中".into())),
                    key(Key::Space, false, Modifiers::NONE),
                    Event::Text(" ".into()),
                    key(Key::Backspace, true, Modifiers::NONE),
                    Event::PointerGone,
                ];
            });
            dock.type_into(ui, &mut term, true, &mut Vec::new());
            assert!(ui.input(|i| matches!(i.events.as_slice(), [Event::PointerGone])));
            let altgr = Modifiers {
                ctrl: true,
                alt: true,
                ..Modifiers::NONE
            };
            ui.input_mut(|i| {
                i.modifiers = altgr;
                i.events = vec![key(Key::Q, false, altgr), Event::Text("@".into())];
            });
            dock.type_into(ui, &mut term, true, &mut Vec::new());
        });
        output.drop_without_applying_deltas();
        assert_eq!(dock.pending_input(), "中 \x7f@".as_bytes());
    }

    #[test]
    fn clipboard_actions_with_no_selection_are_not_interrupts() {
        use egui::{Event, Key, Modifiers};
        let ctx = egui::Context::default();
        let mut dock = Dock::new();
        let mut term = Terminal::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.input_mut(|input| {
                input.modifiers = Modifiers::CTRL;
                input.events = vec![Event::Copy, Event::Cut];
            });
            dock.type_into(ui, &mut term, true, &mut Vec::new());
            assert!(dock.pending_input().is_empty());
            ui.input_mut(|input| {
                input.events.push(Event::Key {
                    key: Key::C,
                    physical_key: Some(Key::C),
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::CTRL,
                })
            });
            dock.type_into(ui, &mut term, true, &mut Vec::new());
            assert_eq!(dock.pending_input(), &[3]);
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn bracketed_paste_accepts_the_exact_budget_but_never_a_partial_wrapper() {
        let ctx = egui::Context::default();
        let mut term = Terminal::default();
        term.feed(b"\x1b[?2004h");
        let mut dock = Dock::new();
        dock.send(&vec![b'a'; MAX_TYPED_BYTES - 13]);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.input_mut(|i| {
                i.events = vec![egui::Event::Paste("xx".into()), egui::Event::Paste("x".into())];
            });
            dock.type_into(ui, &mut term, true, &mut Vec::new());
        });
        output.drop_without_applying_deltas();
        assert_eq!(dock.refused_input(), 1);
        assert_eq!(dock.pending_input().len(), MAX_TYPED_BYTES);
        assert!(dock.pending_input().ends_with(b"\x1b[200~x\x1b[201~"));
    }

    #[test]
    fn one_shot_text_schedules_its_flush_but_settled_partial_escape_does_not_spin() {
        let ctx = egui::Context::default();
        let mut term = Terminal::new(80, 24);
        let mut dock = Dock::new();
        let writes = std::cell::RefCell::new(Vec::new());
        let mut hooks = pipe::Hooks::new(
            |_| Vec::new(),
            |bytes| {
                writes.borrow_mut().extend_from_slice(bytes);
            },
            |_, _| {},
        );
        let mut frame = |events| {
            let mut outcome = Outcome::default();
            let full = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.memory_mut(|memory| memory.request_focus(ui.next_auto_id()));
                    let mut io = Io {
                        pty: &mut hooks,
                        dark: true,
                        reduced: Reduced::Yes,
                        read_limit: 1024,
                        on_copy: None,
                        caret_blink: None,
                        open_links: false,
                        open_needs_mod: true,
                    };
                    outcome = dock.draw(ui, &mut term, &mut io);
                },
            );
            full.drop_without_applying_deltas();
            outcome
        };
        assert!(!frame(Vec::new()).repaint);
        let typed = frame(vec![egui::Event::Text(String::from(char::from(120)))]);
        assert!(typed.focused);
        assert!(typed.repaint);
        assert!(writes.borrow().is_empty());
        let flushed = frame(Vec::new());
        assert_eq!(*writes.borrow(), [120]);
        assert_eq!(flushed.drain.sent, 1);
        assert!(!flushed.repaint);
        drop(frame);
        term.feed(&[27, 91]);
        let full = ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut io = Io {
                pty: &mut hooks,
                dark: true,
                reduced: Reduced::Yes,
                read_limit: 1024,
                on_copy: None,
                caret_blink: None,
                open_links: false,
                open_needs_mod: true,
            };
            let outcome = dock.draw(ui, &mut term, &mut io);
            assert!(outcome.drain.mid_sequence);
            assert!(!outcome.repaint);
        });
        full.drop_without_applying_deltas();
    }

    #[test]
    fn the_theme_caches_until_the_polarity_actually_flips() {
        // `Look::resolve` reads the kit's `Tokens` and ten `unthemed` pairs, and every one of those is a
        // hex string the kit parser decodes; `Style::from_tokens` adds a `FontId` allocation. Doing that
        // 60 times a second for a pane whose theme has not moved is the kind of frame cost that is
        // invisible until it is measured, so it happens once per flip — and a flip must still be honoured.
        let mut dock = Dock::new();
        let light = Look::resolve(false);
        let dark = Look::resolve(true);
        assert_eq!(
            crate::theme::hex(dark.fg),
            crate::theme::hex(light.fg),
            "TERM_FG is both(…)"
        );
        dock.sync_theme(false);
        assert_eq!(
            crate::theme::hex(dock.style().bg),
            crate::theme::hex(light.bg),
            "the cached style followed the flip"
        );
        dock.sync_theme(false);
        dock.sync_theme(false);
        assert_eq!(
            crate::theme::hex(dock.style().bg),
            crate::theme::hex(light.bg),
            "and stayed put"
        );
        dock.sync_theme(true);
        assert_eq!(crate::theme::hex(dock.style().bg), crate::theme::hex(dark.bg));
        assert_eq!(dock.look().button, dark.button, "the geometry is the resolved one");
    }

    #[test]
    fn a_countdown_of_zero_is_already_finished() {
        // Reduced motion collapses the entry to zero, and a zero-length motion must show the element at
        // its final state on the first sample rather than invisible forever.
        let mut c = Countdown::starting(Dur::ZERO);
        assert!(!c.running(), "a collapsed entry asks for no frames");
        assert_eq!(c.value(), 1.0);
        c.tick(Dur::secs(1.0));
        assert_eq!(c.value(), 1.0);
    }

    #[test]
    fn a_countdown_rises_to_one_and_stops() {
        let mut c = Countdown::starting(Dur::secs(0.2));
        assert_eq!(c.value(), 0.0, "the first frame is the start of the fade");
        c.tick(Dur::secs(0.05));
        assert!((c.value() - 0.25).abs() < 0.001, "value {}", c.value());
        c.tick(Dur::secs(0.2));
        assert_eq!(c.value(), 1.0);
        assert!(!c.running(), "and it never asks for another frame after that");
        c.tick(Dur::secs(5.0));
        assert_eq!(c.value(), 1.0, "an over-long dt cannot push it past one");
    }

    #[test]
    fn a_fade_scales_alpha_and_leaves_the_hue() {
        let c = Color32::from_rgb(0x11, 0x22, 0x33);
        let half = fade(c, 0.5);
        let [r, g, b, a] = half.to_srgba_unmultiplied();
        assert_eq!(a, 128, "255 × 0.5 rounds to 128");
        // `Color32` stores premultiplied, so one unit of round-trip error is the representation, not a
        // defect. Four units is: `Color32::r()` in egui 0.37 hands back the *linear* channel, and scaling
        // that turned `#112233` into `(9, 17, 26)` — a grey ink rather than a transparent one. This test
        // failed with exactly that number, which is the only reason the implementation reads as it does.
        for (got, want) in [(r, 0x11u8), (g, 0x22), (b, 0x33)] {
            let d = i32::from(got) - i32::from(want);
            assert!(d.abs() <= 1, "hue shifted: {got} against {want}");
        }
        assert_eq!(fade(c, 1.0), c);
        assert_eq!(fade(c, -3.0).a(), 0);
        assert_eq!(
            fade(c, 9.0),
            c,
            "clamped, so an overshoot cannot produce a wild channel"
        );
    }

    #[test]
    fn a_steady_caret_is_never_phased_and_an_unfocused_one_is_steady() {
        let blink = CursorShape::BlinkBlock;
        let steady = CursorShape::Block;
        let period = Some(Dur::secs(0.5));
        let on = caret_blink_on(blink, true, period, Reduced::No, 0.1);
        let off = caret_blink_on(blink, true, period, Reduced::No, 0.6);
        assert!(on, "the first half of the cycle shows the caret");
        assert!(!off, "the second half hides it");
        assert!(
            caret_blink_on(steady, true, period, Reduced::No, 0.6),
            "a program that asked for a steady caret must not get a metronome"
        );
        assert!(
            caret_blink_on(blink, false, period, Reduced::No, 0.6),
            "an unfocused pane holds a steady caret and costs no repaints"
        );
        assert!(
            caret_blink_on(blink, true, period, Reduced::Yes, 0.6),
            "reduced motion means no blinking at all"
        );
        assert!(
            caret_blink_on(blink, true, None, Reduced::No, 0.6),
            "and no supplied period means the model's documented steady caret"
        );
    }

    #[test]
    fn a_logical_line_starts_at_the_row_that_was_not_a_continuation() {
        let mut term = Terminal::new(10, 4);
        // 20 characters at 10 columns: two physical rows, one logical line, then a second line.
        term.feed(b"abcdefghij0123456789\nsecond\n");
        let screen = term.screen();
        assert_eq!(logical_start(screen, 0), 0);
        assert_eq!(logical_start(screen, 1), 0, "the wrapped row joins its head");
        assert_eq!(logical_start(screen, 2), 2, "and the next line starts its own");
        assert!(
            screen.flat_line(0).is_some_and(|l| l.wrapped),
            "the flag the walk depends on is set"
        );
    }

    #[test]
    fn the_status_line_says_what_the_pane_is_doing() {
        let mut term = Terminal::new(80, 24);
        term.feed(b"\x1b]0;build log\x07");
        let d = Dock::new();
        let s = d.status_line(&term);
        assert!(s.contains("build log"), "the child's own title: {s}");
        assert!(s.contains("80×24"), "the grid: {s}");
        assert!(!s.contains('↑'), "at the prompt there is nothing to report: {s}");

        // A title the child never set falls back to the chrome word, routed through i18n.
        let plain = Terminal::new(40, 10);
        assert!(
            d.status_line(&plain)
                .contains(translate("Terminal").to_owned().as_str()),
            "{:?}",
            d.status_line(&plain)
        );
    }

    #[test]
    fn an_event_becomes_an_action_only_when_the_host_owes_something() {
        assert_eq!(
            event_action(&TermEvent::Clipboard {
                credential: Some('p'),
                contents: Some("x".to_owned()),
            }),
            Some(Action::Clipboard {
                credential: Some('p'),
                contents: Some("x".to_owned()),
            })
        );
        assert_eq!(
            event_action(&TermEvent::ResizeRequest { rows: 30, cols: 120 }),
            Some(Action::ResizeRequest { rows: 30, cols: 120 })
        );
        assert_eq!(
            event_action(&TermEvent::Unsupported("sixel")),
            Some(Action::Unsupported("sixel"))
        );
        // A mode change is state the dock reads off the screen, not a request: no action.
        assert_eq!(
            event_action(&TermEvent::Mode {
                private: true,
                mode: 2004,
                on: true,
            }),
            None
        );
        assert_eq!(event_action(&TermEvent::AltScreen(true)), None);
    }

    /// The bug this pins: `self.typed` was an unbounded `Vec<u8>`, and a paste was appended to it with
    /// `extend_from_slice` before anything looked at its size, so 5 MB of clipboard became 5 MB of queue plus
    /// the transcript of it in the child's pipe. The refusal is whole and counted, not a silent truncation:
    /// half a bracketed paste leaves the child in paste mode, and half a command is another command.
    #[test]
    fn input_over_the_queue_bound_is_refused_whole_and_counted() {
        let mut d = Dock::new();
        let huge = vec![b'x'; MAX_TYPED_BYTES + 1];
        assert_eq!(d.send(&huge), 0, "a paste past the bound queues nothing");
        assert!(d.pending_input().is_empty(), "and does not partially land");
        assert_eq!(d.refused_input(), 1, "the refusal is visible to a host");

        // The exact bound is allowed: the cap is a limit, not an off-by-one.
        let exact = vec![b'y'; MAX_TYPED_BYTES];
        assert_eq!(d.send(&exact), MAX_TYPED_BYTES);
        assert_eq!(d.pending_input().len(), MAX_TYPED_BYTES);
        // Full means full: one more byte is refused rather than growing the buffer.
        assert_eq!(d.send(b"z"), 0);
        assert_eq!(d.pending_input().len(), MAX_TYPED_BYTES);
        assert_eq!(d.refused_input(), 2);
        // The accepted bytes are intact and in order, so a refusal never corrupts what did fit.
        assert_eq!(d.pending_input().first(), Some(&b'y'));
        assert_eq!(d.pending_input().last(), Some(&b'y'));
    }

    #[test]
    fn a_queued_send_reaches_the_pipe_after_the_answer() {
        // The dock's own half of the ordering rule in `pipe::drain`.
        let mut term = Terminal::new(10, 4);
        let mut written: Vec<Vec<u8>> = Vec::new();
        let mut pty = {
            let mut once = Some(b"\x1b[6n".to_vec());
            let mut sink = |b: &[u8]| written.push(b.to_vec());
            pipe::Hooks::new(
                move |_n| once.take().unwrap_or_default(),
                move |b: &[u8]| sink(b),
                |_c, _r| {},
            )
        };
        term.feed(b"abc");
        let d = pipe::drain(&mut term, &mut pty, keys::INTERRUPT, 4096);
        // Released before the assertions: the sink closure holds the only mutable borrow of `written`.
        drop(pty);
        assert_eq!(d.answered, 6);
        assert_eq!(d.sent, 1);
        assert_eq!(written.len(), 2);
        assert_eq!(written[0], b"\x1b[1;4R".to_vec());
        assert_eq!(written[1], vec![0x03]);
    }
}
