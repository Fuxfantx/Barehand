//! Barehand's presentation layer: FreeHand's measured visuals drawn with egui, using the SolidCraft
//! kit for theme tokens, icon parsing and shared primitives.

pub mod brand;
mod brand_anim;
pub mod brand_motion;
mod brand_data;
pub mod fonts;
pub mod icons;
pub mod motion;
mod icons_data;
mod provider_data;
mod provider_images;
pub mod theme;
pub mod widgets;

/// Install the host's fonts and color theme into an egui context.
pub fn install(ctx: &egui::Context, dark: bool) {
    fonts::install(ctx);
    theme::apply(ctx, dark);
}
