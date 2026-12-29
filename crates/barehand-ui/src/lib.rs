//! Barehand's presentation layer: FreeHand's measured visuals drawn with egui, using the SolidCraft
//! kit for theme tokens, icon parsing and shared primitives.

pub mod brand;
mod brand_anim;
mod brand_data;
pub mod brand_motion;
pub mod fonts;
pub mod icons;
mod icons_data;
pub mod motion;
mod provider_data;
mod provider_images;
pub mod theme;
pub mod widgets;

/// Install the host's fonts and color theme into an egui context.
pub fn install(ctx: &egui::Context, dark: bool) {
    fonts::install(ctx);
    theme::apply(ctx, dark);
}
