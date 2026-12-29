use alloc::sync::Arc;

use epaint::text::cursor::CCursor;

use crate::mutex::Mutex;

use crate::{
    Context, Id, Vec2,
    text_selection::{CCursorRange, TextCursorState},
};

pub type TextEditUndoer = crate::util::undoer::Undoer<(CCursorRange, String)>;

/// The gesture a text edit drag was classified as when the primary button went down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextDragMode {
    Select,
    Move,
}

/// The text edit state stored between frames.
///
/// Attention: You also need to `store` the updated state.
/// ```
/// # egui::__run_test_ui(|ui| {
/// # let mut text = String::new();
/// use egui::text::{CCursor, CCursorRange};
///
/// let mut output = egui::TextEdit::singleline(&mut text).show(ui);
///
/// // Create a new selection range
/// let min = CCursor::new(0);
/// let max = CCursor::new(0);
/// let new_range = CCursorRange::two(min, max);
///
/// // Update the state
/// output.state.cursor.set_char_range(Some(new_range));
/// // Store the updated state
/// output.state.store(ui.ctx(), output.response.id);
/// # });
/// ```
#[derive(Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct TextEditState {
    /// Controls the text selection.
    pub cursor: TextCursorState,

    /// The purpose of the cursor.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub(crate) cursor_purpose: TextEditCursorPurpose,

    /// Wrapped in Arc for cheaper clones.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub(crate) undoer: Arc<Mutex<TextEditUndoer>>,

    // Text offset within the widget area.
    // Used for sensing and singleline text clipping.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub(crate) text_offset: Vec2,

    #[cfg_attr(feature = "serde", serde(skip))]
    pub(crate) horizontal_scroll: crate::text_selection::motion::Travel<f32>,

    /// When did the user last press a key or click on the `TextEdit`.
    /// Used to pause the cursor animation when typing.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub(crate) last_interaction_time: f64,

    /// The selection last sent with [`crate::OutputCommand::TextSelectionSettled`].
    #[cfg_attr(feature = "serde", serde(skip))]
    pub(crate) reported_selection: Option<CCursorRange>,

    /// Sticky classification of the current primary drag.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub(crate) drag_mode: Option<TextDragMode>,
}

impl TextEditState {
    /// Select the contents of a stored editor, taking selection ownership just as Ctrl+A does.
    pub fn select_all(ctx: &Context, id: Id, text: &str) {
        use crate::text_selection::motion::{SelectionClaim, claim_text_selection};
        let mut state = Self::load(ctx, id).unwrap_or_default();
        ctx.memory_mut(|memory| memory.request_focus(id));
        if !text.is_empty() {
            claim_text_selection(ctx, id, SelectionClaim::Active);
        }
        state
            .cursor
            .set_char_range(Some(crate::text::CCursorRange::select_all_str(text)));
        state.store(ctx, id);
    }

    pub fn load(ctx: &Context, id: Id) -> Option<Self> {
        ctx.data_mut(|d| d.get_persisted(id))
    }

    pub fn store(self, ctx: &Context, id: Id) {
        ctx.data_mut(|d| d.insert_persisted(id, self));
    }

    /// Inspect or change the live history without cloning every previous document.
    /// The callback must not re-enter this editor's undo history.
    pub fn with_undoer<R>(&self, f: impl FnOnce(&mut TextEditUndoer) -> R) -> R {
        f(&mut self.undoer.lock())
    }

    pub fn undoer(&self) -> TextEditUndoer {
        self.undoer.lock().clone()
    }

    #[expect(clippy::needless_pass_by_ref_mut)] // Intentionally hide interiority of mutability
    pub fn set_undoer(&mut self, undoer: TextEditUndoer) {
        *self.undoer.lock() = undoer;
    }

    pub fn clear_undoer(&mut self) {
        self.set_undoer(TextEditUndoer::default());
    }
}

#[derive(Clone, Default)]
pub(crate) enum TextEditCursorPurpose {
    /// The cursor is used for text selection.
    #[default]
    Selection,

    /// The cursor is used for IME composition. Its direction is irrelevant in
    /// this case.
    ImeComposition {
        /// An optional cursor/segment within the composing text itself,
        /// relative to the start of the composing region. Its direction is
        /// irrelevant.
        ///
        /// When `None`, no active range is displayed.
        active_range: Option<core::ops::Range<CCursor>>,
    },
}

impl TextEditCursorPurpose {
    pub(crate) fn is_selection(&self) -> bool {
        matches!(self, Self::Selection)
    }

    pub(crate) fn is_ime_composition(&self) -> bool {
        matches!(self, Self::ImeComposition { .. })
    }
}
