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

/// Local metadata for a move within one editor. Never exported to the OS.
#[derive(Clone, Copy, Debug)]
pub struct TextDragSource {
    pub id: crate::Id,
    pub range: CCursorRange,
}

/// A request for the host to start a native text drag.
#[derive(Clone, Debug)]
pub struct DraggedText {
    pub text: String,
    pub source: Option<TextDragSource>,
}

/// A native drop uses its own position, not the pointer at the next frame.
#[derive(Clone, Debug, Default)]
pub struct ExternalTextDrop {
    pub text: String,
    pub pos: crate::Pos2,
    pub source: Option<TextDragSource>,
}
