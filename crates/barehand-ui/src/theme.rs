//! FreeHand's measured palette, plus the bridge into SolidCraft's theme tokens.
//!
//! The kit owns widgets, icons and theme files; this module tells it which palette Barehand uses
//! and keeps the same values available to the host's own immediate-mode painting.

use egui::theme::StyleProvider;
use egui::widget_style::{StyleArgs, TextEditStyle};
use egui::{Color32, Context, CornerRadius, Shadow, Stroke, Vec2};

/// One type scale shared by chrome and reading UI.
pub mod type_scale {
    pub const XS: f32 = 11.0;
    pub const S: f32 = 12.0;
    pub const M: f32 = 13.0;
    pub const L: f32 = 14.0;
    pub const XL: f32 = 16.0;
    pub const XXL: f32 = 20.0;
    pub const XXXL: f32 = 28.0;
    pub const FIGURE: f32 = 40.0;
}

/// Shared chrome metrics; reading typography remains independent.
pub const CONTROL_RADIUS: u8 = 8;
pub const PANEL_RADIUS: u8 = 14;
/// Popover and context-menu panel radius, matching FreeHand `.pop` (`10px`), with `5px` inset
/// rows rounded at `6px` like FreeHand `.pop button`.
pub const MENU_RADIUS: u8 = 10;
pub const MENU_INSET: f32 = 5.0;
pub const MENU_ITEM_RADIUS: f32 = 6.0;
/// Text fields and pickers share a `10px` radius, distinct from
/// the `8px` action-button radius so form fields read consistently wherever they appear.
pub const INPUT_RADIUS: u8 = 10;
/// Sidebar and list rows (`#sessions .row` is `8px` in FreeHand).
pub const ROW_RADIUS: f32 = 8.0;
/// Square icon buttons (`.icon` is `28px` with `7px` radius).
pub const ICON_BUTTON_RADIUS: f32 = 7.0;
pub const CONTROL_HEIGHT: f32 = 34.0;
pub const COMPACT_HEIGHT: f32 = 28.0;
pub const CONTROL_FONT: f32 = 13.0;

/// Semantic corner radius for controls by size class, in whole points.
///
/// Same-role controls must not acquire slightly different fractional radii merely because
/// they are one point taller (a 28 px row becoming 6.59 px while a 31 px chip became 7.29 px).
/// Small square icon buttons take the icon-button radius; compact controls take 7 px and
/// full-height form controls take the common 8 px radius. Pass `height <= 0` (or non-finite)
/// through as `0.0` for degenerate rects.
pub fn control_radius(height: f32) -> f32 {
    if !height.is_finite() || height <= 0.0 {
        return 0.0;
    }
    if height < 25.0 {
        return 6.0;
    }
    if height < 31.0 {
        return ICON_BUTTON_RADIUS;
    }
    f32::from(CONTROL_RADIUS)
}

/// Inner corner radius for a surface nested inside an outer rounded surface with an inset
/// (`outer - inset`), clamped at zero so an inner shape never curves the wrong way.
pub fn nested_radius(outer: f32, inset: f32) -> f32 {
    (outer - inset.max(0.0)).max(0.0)
}

/// The eight colour stops FreeHand's progress and brand gradients use.
pub const SPECTRUM: [Color32; 8] = [
    Color32::from_rgb(0xff, 0xc4, 0x2e),
    Color32::from_rgb(0xff, 0x8a, 0x2a),
    Color32::from_rgb(0xff, 0x4a, 0x4a),
    Color32::from_rgb(0xff, 0x4d, 0x8d),
    Color32::from_rgb(0xd4, 0x3d, 0xd0),
    Color32::from_rgb(0x7a, 0x4d, 0xff),
    Color32::from_rgb(0x3a, 0x78, 0xff),
    Color32::from_rgb(0x22, 0xc3, 0xf3),
];

/// The measured FreeHand CSS custom properties, in a form the painter can use directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// Whether this is the dark palette.
    pub dark: bool,
    /// Page background.
    pub bg: Color32,
    /// Sidebar and quiet surface.
    pub side: Color32,
    /// Raised cards, dialogs and composer.
    pub raised: Color32,
    /// Primary text.
    pub ink: Color32,
    /// Secondary text.
    pub soft: Color32,
    /// Muted text.
    pub muted: Color32,
    /// Quiet text at least 4.5:1 against page, sidebar and raised backgrounds.
    pub faint: Color32,
    /// Lines, dots and focus strokes — never used for words.
    pub edge: Color32,
    /// Hairline borders.
    pub hair: Color32,
    /// Hover wash.
    pub hover: Color32,
    /// Pressed/selected wash.
    pub press: Color32,
    /// Accent violet.
    pub violet: Color32,
    /// Document links (`--link`), distinct from the UI accent.
    pub link: Color32,
    /// Pink used by running tools.
    pub pink: Color32,
    /// Error/red.
    pub red: Color32,
    /// Success/green.
    pub ok: Color32,
    /// Warning/amber.
    pub amber: Color32,
    /// Code block background.
    pub codebg: Color32,
    /// Code syntax colours.
    pub syntax_keyword: Color32,
    /// Code syntax colours.
    pub syntax_string: Color32,
    /// Code syntax colours.
    pub syntax_number: Color32,
    /// Code syntax colours.
    pub syntax_function: Color32,
    /// Code syntax colours.
    pub syntax_type: Color32,
    /// Inserted-line wash.
    pub add: Color32,
    /// Deleted-line wash.
    pub del: Color32,
    /// Text selection.
    pub select: Color32,
    /// Light wash for controls.
    pub fill: Color32,
    /// Stronger wash for controls.
    pub fill_strong: Color32,
    /// Text on the accent.
    pub on_accent: Color32,
    /// Brand accent blue.
    pub accent: Color32,
}

impl Palette {
    /// A raised surface under the animated hover/press washes.
    ///
    /// `hover` and `press` are premultiplied *overlays*: interpolating a surface towards one of
    /// them makes the surface itself translucent, so page text shows through a pill or chip.
    /// Blend the washes over the opaque surface instead; the result stays opaque at every weight.
    pub fn raised_state(&self, hover: f32, press: f32) -> Color32 {
        let hover = hover.clamp(0.0, 1.0);
        let press = press.clamp(0.0, 1.0);
        self.raised
            .blend(self.hover.gamma_multiply(hover))
            .blend(self.press.gamma_multiply(press))
    }

    /// The translucent yellow wash for in-conversation find. It follows the selected-text
    /// highlight's alpha, lowered so an entire message block can sit under it without hiding the
    /// text.
    pub fn find_highlight(&self) -> Color32 {
        let alpha = ((self.select.a() as f32) * 0.75).round().max(1.0) as u8;
        Color32::from_rgba_unmultiplied(self.amber.r(), self.amber.g(), self.amber.b(), alpha)
    }

    /// The light palette, measured from FreeHand's CSS.
    pub fn light() -> Self {
        Self {
            dark: false,
            bg: Color32::from_rgb(0xff, 0xff, 0xff),
            side: Color32::from_rgb(0xf7, 0xf7, 0xf8),
            raised: Color32::from_rgb(0xff, 0xff, 0xff),
            ink: Color32::from_rgb(0x18, 0x18, 0x1b),
            soft: Color32::from_rgb(0x3f, 0x3f, 0x46),
            muted: Color32::from_rgb(0x5c, 0x5c, 0x65),
            faint: Color32::from_rgb(0x6e, 0x6e, 0x77),
            edge: Color32::from_rgb(0xa1, 0xa1, 0xaa),
            hair: Color32::from_rgb(0xe4, 0xe4, 0xe7),
            hover: Color32::from_rgba_unmultiplied(24, 24, 27, 13),
            press: Color32::from_rgba_unmultiplied(24, 24, 27, 23),
            violet: Color32::from_rgb(0x6b, 0x3f, 0xf2),
            link: Color32::from_rgb(0x00, 0x73, 0x87),
            pink: Color32::from_rgb(0xd9, 0x2a, 0x5e),
            red: Color32::from_rgb(0xdc, 0x26, 0x26),
            ok: Color32::from_rgb(0x16, 0x80, 0x3c),
            amber: Color32::from_rgb(0xa1, 0x62, 0x07),
            codebg: Color32::from_rgb(0xf6, 0xf6, 0xf7),
            syntax_keyword: Color32::from_rgb(0xa3, 0x3b, 0x75),
            syntax_string: Color32::from_rgb(0x26, 0x73, 0x4d),
            syntax_number: Color32::from_rgb(0x95, 0x62, 0x18),
            syntax_function: Color32::from_rgb(0x65, 0x50, 0xad),
            syntax_type: Color32::from_rgb(0x28, 0x61, 0x8b),
            // Diff washes use the same translucent overlay approach as text selection, just at a
            // lower alpha so the violet selection remains legible on top of either green or red.
            add: Color32::from_rgba_unmultiplied(0x16, 0x80, 0x3c, 28),
            del: Color32::from_rgba_unmultiplied(0xdc, 0x26, 0x26, 28),
            select: Color32::from_rgba_unmultiplied(107, 63, 242, 84),
            fill: Color32::from_rgba_unmultiplied(24, 24, 27, 13),
            fill_strong: Color32::from_rgba_unmultiplied(24, 24, 27, 23),
            on_accent: Color32::WHITE,
            accent: Color32::from_rgb(0x2f, 0x6f, 0xed),
        }
    }

    /// The dark palette, measured from FreeHand's CSS.
    pub fn dark() -> Self {
        Self {
            dark: true,
            bg: Color32::from_rgb(0x0f, 0x0f, 0x11),
            side: Color32::from_rgb(0x14, 0x14, 0x17),
            raised: Color32::from_rgb(0x18, 0x18, 0x1c),
            ink: Color32::from_rgb(0xed, 0xed, 0xef),
            soft: Color32::from_rgb(0xc9, 0xc9, 0xcf),
            muted: Color32::from_rgb(0xa4, 0xa4, 0xad),
            faint: Color32::from_rgb(0x84, 0x84, 0x8f),
            edge: Color32::from_rgb(0x6b, 0x6b, 0x75),
            hair: Color32::from_rgb(0x27, 0x27, 0x2d),
            hover: Color32::from_rgba_unmultiplied(255, 255, 255, 15),
            press: Color32::from_rgba_unmultiplied(255, 255, 255, 26),
            violet: Color32::from_rgb(0xa4, 0x8b, 0xff),
            link: Color32::from_rgb(0x00, 0x96, 0xaf),
            pink: Color32::from_rgb(0xff, 0x6f, 0x9f),
            red: Color32::from_rgb(0xf8, 0x71, 0x71),
            ok: Color32::from_rgb(0x4a, 0xde, 0x80),
            amber: Color32::from_rgb(0xea, 0xb3, 0x08),
            codebg: Color32::from_rgb(0x15, 0x15, 0x18),
            syntax_keyword: Color32::from_rgb(0xe5, 0xa0, 0xcb),
            syntax_string: Color32::from_rgb(0x8b, 0xc7, 0xa3),
            syntax_number: Color32::from_rgb(0xd7, 0xb8, 0x7a),
            syntax_function: Color32::from_rgb(0xba, 0xa7, 0xed),
            syntax_type: Color32::from_rgb(0x89, 0xbd, 0xdd),
            add: Color32::from_rgba_unmultiplied(0x4a, 0xde, 0x80, 36),
            del: Color32::from_rgba_unmultiplied(0xf8, 0x71, 0x71, 36),
            select: Color32::from_rgba_unmultiplied(164, 139, 255, 115),
            fill: Color32::from_rgba_unmultiplied(255, 255, 255, 18),
            fill_strong: Color32::from_rgba_unmultiplied(255, 255, 255, 31),
            on_accent: Color32::WHITE,
            accent: Color32::from_rgb(0x4f, 0x8c, 0xff),
        }
    }

    /// Pick by mode.
    pub fn from_dark(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }
}

/// The two embedded theme files, in the kit's own format.
pub const LIGHT_THEME: &str = include_str!("themes/light.json");
/// See [`LIGHT_THEME`].
pub const DARK_THEME: &str = include_str!("themes/dark.json");

/// Delegate everything to egui's default text-edit provider except the frame corner radius,
/// which follows [`INPUT_RADIUS`] instead of the action-button radius.
#[derive(Clone)]
struct TextEditProvider(egui::theme::DefaultStyle);

impl StyleProvider<TextEditStyle> for TextEditProvider {
    fn style(&mut self, modifiers: &StyleArgs<'_>) -> TextEditStyle {
        let mut out: TextEditStyle =
            <egui::theme::DefaultStyle as StyleProvider<TextEditStyle>>::style(&mut self.0, modifiers);
        out.atom_layout.frame.corner_radius = CornerRadius::same(INPUT_RADIUS);
        out
    }
}

/// Install Barehand's palette into the SolidCraft theme layer and apply its egui visuals.
///
/// Fonts must already be installed; this function only changes colours and style spacing.
pub fn apply(ctx: &Context, dark: bool) {
    let source = if dark { DARK_THEME } else { LIGHT_THEME };
    // The parse is impossible to fail for the embedded files, and the test below guards that.
    if let Ok(file) = solidcraft_ui_kit::theme_files::parse(source) {
        let tokens = solidcraft_ui_kit::theme_files::resolve_plain(&file);
        solidcraft_theme::set_dark(dark);
        solidcraft_theme::set_custom(Some(solidcraft_theme::Custom { dark, tokens }));
        solidcraft_theme::apply(ctx);
    }
    ctx.set_theme(if dark { egui::Theme::Dark } else { egui::Theme::Light });
    ctx.replace_widget_theme::<TextEditStyle>(TextEditProvider(egui::theme::DefaultStyle));
    let motion_enabled = crate::motion::enabled(ctx);
    for (theme, palette) in [
        (egui::Theme::Dark, Palette::dark()),
        (egui::Theme::Light, Palette::light()),
    ] {
        ctx.style_mut_of(theme, |style| {
            let visuals = &mut style.visuals;
            visuals.dark_mode = palette.dark;
            visuals.override_text_color = None;
            visuals.weak_text_color = Some(palette.muted);
            visuals.panel_fill = palette.bg;
            visuals.window_fill = palette.raised;
            visuals.window_stroke = Stroke::new(1.0, palette.hair);
            visuals.window_corner_radius = CornerRadius::same(PANEL_RADIUS);
            visuals.menu_corner_radius = CornerRadius::same(MENU_RADIUS);
            visuals.window_shadow = panel_shadow(palette.dark);
            visuals.popup_shadow = popup_shadow(palette.dark);
            visuals.faint_bg_color = palette.fill;
            visuals.extreme_bg_color = palette.codebg;
            visuals.code_bg_color = palette.codebg;
            visuals.hyperlink_color = palette.link;
            visuals.text_edit_bg_color = Some(palette.fill);
            visuals.selection.bg_fill = palette.select;
            visuals.selection.stroke = Stroke::new(1.0, palette.ink);
            visuals.warn_fg_color = palette.amber;
            visuals.error_fg_color = palette.red;
            for (widget, fill, ink, border) in [
                (
                    &mut visuals.widgets.noninteractive,
                    palette.raised,
                    palette.ink,
                    palette.hair,
                ),
                (&mut visuals.widgets.inactive, palette.fill, palette.soft, palette.hair),
                (
                    &mut visuals.widgets.hovered,
                    palette.fill_strong,
                    palette.ink,
                    palette.muted,
                ),
                (&mut visuals.widgets.active, palette.press, palette.ink, palette.accent),
                (
                    &mut visuals.widgets.open,
                    palette.fill_strong,
                    palette.ink,
                    palette.hair,
                ),
            ] {
                widget.bg_fill = palette.raised.blend(fill);
                widget.weak_bg_fill = fill;
                widget.bg_stroke = Stroke::new(1.0, border);
                widget.fg_stroke = Stroke::new(1.0, ink);
                widget.corner_radius = CornerRadius::same(CONTROL_RADIUS);
                widget.expansion = 0.0;
            }
            style.spacing.button_padding = Vec2::new(12.0, 7.0);
            style.spacing.interact_size.y = CONTROL_HEIGHT;
            style.spacing.scroll.bar_width = 8.0;
            style.animation_time = if motion_enabled {
                crate::motion::CONTROL_SECONDS
            } else {
                0.0
            };
        });
    }
}

/// Real blurred shadows, rather than concentric opaque plates with visible banding.
pub fn panel_shadow(dark: bool) -> Shadow {
    Shadow {
        offset: [0, 12],
        blur: 40,
        spread: 2,
        color: Color32::from_black_alpha(if dark { 96 } else { 32 }),
    }
}

pub fn popup_shadow(dark: bool) -> Shadow {
    Shadow {
        offset: [0, 5],
        blur: 20,
        spread: 0,
        color: Color32::from_black_alpha(if dark { 80 } else { 26 }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_embedded_theme_files_parse_against_the_kit() {
        let light = solidcraft_ui_kit::theme_files::parse(LIGHT_THEME).expect("light theme");
        let dark = solidcraft_ui_kit::theme_files::parse(DARK_THEME).expect("dark theme");
        assert_eq!(light.base, solidcraft_ui_kit::theme_files::Base::Light);
        assert_eq!(dark.base, solidcraft_ui_kit::theme_files::Base::Dark);
        let tokens = solidcraft_ui_kit::theme_files::resolve_plain(&light);
        assert_eq!(tokens.panel, Palette::light().bg);
        let tokens = solidcraft_ui_kit::theme_files::resolve_plain(&dark);
        assert_eq!(tokens.panel, Palette::dark().bg);
    }
    #[test]
    fn native_controls_share_the_palette_in_both_modes() {
        let ctx = Context::default();
        for dark in [false, true] {
            apply(&ctx, dark);
            let palette = Palette::from_dark(dark);
            let style = ctx.style_of(if dark { egui::Theme::Dark } else { egui::Theme::Light });
            assert_eq!(style.visuals.panel_fill, palette.bg);
            assert_eq!(style.visuals.window_fill, palette.raised);
            assert_eq!(style.visuals.hyperlink_color, palette.link);
            assert_eq!(style.visuals.selection.stroke.color, palette.ink);
            assert_eq!(
                style.visuals.widgets.open.corner_radius,
                CornerRadius::same(CONTROL_RADIUS)
            );
            assert_eq!(style.visuals.widgets.active.expansion, 0.0);
        }
        crate::motion::set_enabled(&ctx, false);
        apply(&ctx, true);
        assert_eq!(ctx.style_of(egui::Theme::Dark).animation_time, 0.0);
    }

    #[test]
    fn input_and_menu_radii_follow_their_semantic_roles() {
        assert_eq!(INPUT_RADIUS, 10);
        assert_eq!(MENU_RADIUS, 10);
        assert_eq!(MENU_ITEM_RADIUS, 6.0);
        assert_eq!(nested_radius(MENU_RADIUS as f32, MENU_INSET), 5.0);
        assert!((MENU_ITEM_RADIUS - nested_radius(MENU_RADIUS as f32, MENU_INSET)).abs() <= 1.0);
        assert_eq!(control_radius(0.0), 0.0);
        assert_eq!(control_radius(f32::NAN), 0.0);
        assert_eq!(control_radius(22.0), 6.0);
        assert_eq!(control_radius(28.0), 7.0);
        assert_eq!(control_radius(CONTROL_HEIGHT), 8.0);

        let ctx = Context::default();
        for dark in [false, true] {
            apply(&ctx, dark);
            assert_eq!(
                ctx.style_of(egui::Theme::Light).visuals.menu_corner_radius,
                CornerRadius::same(MENU_RADIUS)
            );
            ctx.begin_pass(egui::RawInput::default());
            let mut frame_radius = None;
            egui::Window::new("probe").show(&ctx, |ui| {
                let style: TextEditStyle =
                    ui.widget_style(egui::Id::unique("probe-input"), &egui::class::Classes::default());
                frame_radius = Some(style.atom_layout.frame.corner_radius);
            });
            let mut output = ctx.end_pass();
            output.textures_delta.clear();
            assert_eq!(frame_radius, Some(CornerRadius::same(INPUT_RADIUS)));
        }
    }

    #[test]
    fn diff_washes_are_translucent_and_weaker_than_text_selection() {
        for palette in [Palette::light(), Palette::dark()] {
            assert!(palette.add.a() > 0 && palette.add.a() < palette.select.a());
            assert!(palette.del.a() > 0 && palette.del.a() < palette.select.a());
            assert_ne!(palette.add, palette.del);
        }
    }

    #[test]
    fn find_highlight_is_a_lighter_yellow_overlay() {
        for palette in [Palette::light(), Palette::dark()] {
            let find = palette.find_highlight();
            assert!(find.a() > 0 && find.a() < palette.select.a());
            assert_ne!(find, palette.select);
            assert_ne!(find, palette.amber);
        }
    }

    #[test]
    fn raised_state_stays_opaque_and_uses_the_state_washes() {
        for palette in [Palette::light(), Palette::dark()] {
            let rest = palette.raised_state(0.0, 0.0);
            let hover = palette.raised_state(1.0, 0.0);
            let press = palette.raised_state(0.0, 1.0);
            assert_eq!(rest, palette.raised);
            assert_eq!(rest.a(), 255);
            assert_eq!(hover.a(), 255);
            assert_eq!(press.a(), 255);
            assert_ne!(hover, rest);
            assert_ne!(press, rest);
            assert_ne!(hover, press);
        }
    }
    #[test]
    fn text_greys_reach_wcag_aa_on_every_surface() {
        fn luminance(c: Color32) -> f32 {
            let channel = |v: u8| {
                let s = f32::from(v) / 255.0;
                if s <= 0.04045 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(c.r()) + 0.7152 * channel(c.g()) + 0.0722 * channel(c.b())
        }
        fn ratio(a: Color32, b: Color32) -> f32 {
            let (la, lb) = (luminance(a), luminance(b));
            (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
        }
        for p in [Palette::light(), Palette::dark()] {
            for surface in [p.bg, p.side, p.raised] {
                assert!(ratio(p.faint, surface) >= 4.5, "faint {:?} on {:?}", p.faint, surface);
                assert!(ratio(p.muted, surface) >= 4.5, "muted {:?} on {:?}", p.muted, surface);
            }
        }
    }
}
