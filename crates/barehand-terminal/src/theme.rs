//! The terminal's measured colours.
//!
//! These are FreeHand's `--term-*` values. They are the same in both themes, so the terminal is a
//! stable dark surface inside either Barehand palette.

use egui::Color32;

/// One measured terminal colour shared by both themes; `color` keeps the explicit `dark` argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pair(Color32);

impl Pair {
    /// The colour for either theme.
    pub const fn color(self, _dark: bool) -> Color32 {
        self.0
    }
}

/// Terminal background.
pub const TERM_BG: Pair = Pair(Color32::from_rgb(0x11, 0x11, 0x13));
/// Terminal foreground.
pub const TERM_FG: Pair = Pair(Color32::from_rgb(0xe4, 0xe4, 0xe7));
/// Terminal border and ANSI bright black.
pub const TERM_BORDER: Pair = Pair(Color32::from_rgb(0x26, 0x26, 0x2b));
/// Terminal ink and ANSI white.
pub const TERM_INK: Pair = Pair(Color32::from_rgb(0xa1, 0xa1, 0xaa));
/// Hover ink for the terminal bar.
pub const TERM_INK_HOVER: Pair = Pair(Color32::from_rgb(0xff, 0xff, 0xff));
/// Hover fill for the terminal bar.
/// White overlay with premultiplied channels (0xff at 8% would saturate to opaque white and hide
/// the white hover ink, which is exactly what the floating capsule must never do).
pub const TERM_HOVER_FILL: Pair = Pair(Color32::from_rgba_premultiplied(0x14, 0x14, 0x14, 0x14));
/// Selected tab fill.
pub const TERM_TAB_ON: Pair = Pair(Color32::from_rgba_premultiplied(0x17, 0x17, 0x17, 0x17));
/// Status ink.
pub const TERM_STATUS: Pair = Pair(Color32::from_rgb(0x71, 0x71, 0x7a));
/// Focus ring and cursor.
pub const TERM_FOCUS: Pair = Pair(Color32::from_rgb(0x61, 0x8e, 0xef));
/// Focus outline width.
pub const FOCUS_OUTLINE_WIDTH: f32 = 2.0;
/// Focus outline offset.
pub const FOCUS_OUTLINE_OFFSET: f32 = 2.0;

/// `#rrggbb`, for tests that compare resolved colours.
#[must_use]
pub fn hex(color: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translucent_bar_fills_are_premultiplied_white_not_opaque_white() {
        for fill in [TERM_HOVER_FILL, TERM_TAB_ON] {
            let color = fill.color(false);
            assert!(
                color.r() <= color.a() && color.g() <= color.a() && color.b() <= color.a(),
                "a translucent white overlay must not store unmultiplied channels: {color:?}"
            );
        }
        // White hover ink stays readable on the hover fill; an opaque-white hover used to hide
        // the glyph completely in the floating capsule.
        let hover = TERM_HOVER_FILL.color(false);
        let ink = TERM_INK_HOVER.color(false);
        assert!(hover.a() < 64);
        assert_eq!((ink.r(), ink.g(), ink.b()), (255, 255, 255));
    }
}
