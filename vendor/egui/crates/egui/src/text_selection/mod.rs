//! Helpers regarding text selection for labels and text edit.

pub mod accesskit_text;

mod cursor_range;
mod label_text_selection;
pub(crate) mod motion;
pub mod text_cursor_state;
pub mod visuals;

pub use cursor_range::CCursorRange;
pub use label_text_selection::LabelSelectionState;
pub use motion::{TextMotion, set_text_motion, text_motion};
pub use text_cursor_state::TextCursorState;

/// Text carried by the app's text drag-and-drop between labels, text edits and the composer.
#[derive(Clone, Debug)]
pub struct DraggedText {
    pub text: String,
    /// Set when the text came from a `TextEdit`; its selection is removed when it is moved.
    pub source: Option<crate::Id>,
    pub source_range: Option<(usize, usize)>,
}

/// Text delivered by an OS-level drop, with the pointer position at the drop.
///
/// `TextEdit` consumes this from the context data when the drop lands inside its rect.
#[derive(Clone, Debug, Default)]
pub struct ExternalTextDrop {
    pub text: String,
    pub pos: crate::Pos2,
}

/// Context-data key shared by the app and `TextEdit` for [`ExternalTextDrop`].
pub fn external_text_drop_id() -> crate::Id {
    crate::Id::unique(("barehand", "external-text-drop"))
}
