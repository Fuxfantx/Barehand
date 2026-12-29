//! Windows' installed faces at run time: no font bytes are embedded in the executable.
//!
//! FreeHand resolves its interface family to Segoe UI on Windows. Its wordmark is artwork (not a
//! font) and is handled by the brand module. Semibold is a distinct installed face (`seguisb.ttf`)
//! and is addressable as the semibold family below; egui's default 400-weight text remains the
//! proportional family.

use std::path::PathBuf;
use std::sync::Arc;

use egui::epaint::text::{
    FontData, FontDefinitions, FontFamily, FontPriority, GlyphBitmap, GlyphRasterizer, GlyphRasterizerRequest,
    RasterizedGlyph,
};
use egui::{Context, FontId};

/// Named family for Semibold (Segoe UI Semibold).
pub const SEMIBOLD: &str = "semibold";
/// Named family for Bold.
pub const BOLD: &str = "bold";
/// Named family for italic interface text.
pub const ITALIC: &str = "italic";
/// Named family for the reading serif.
pub const SERIF: &str = "serif";
/// Named family for bold serif.
pub const SERIF_BOLD: &str = "serif-bold";
/// Named family for code.
pub const MONO: &str = "mono";
/// Named family for bold code.
pub const MONO_BOLD: &str = "mono-bold";
/// Semantic family for inline code. Share the ordinary face and its atlas:
/// a fractional font offset rounded after each glyph bearing can split a
/// single baseline across two device pixels at 150% scaling.
pub const INLINE_MONO: &str = "inline-code";
/// Bold cut of [`INLINE_MONO`].
pub const INLINE_MONO_BOLD: &str = "inline-code-bold";

/// Half the Consolas capital band (about two thirds of an em). Keep one baseline
/// across tokens, fallback scripts and font weights. Descenders hang below it.
pub fn code_baseline(size: f32) -> f32 {
    size / 3.0
}
/// Named family for emoji.
pub const EMOJI: &str = "emoji";

const REGULAR_KEY: &str = "ui-regular";
const SYMBOL_KEY: &str = "ui-symbol";
/// Reading text uses the same face and atlas as proportional controls.
pub const READING: &str = "reading";
pub const READING_HEADING: &str = "reading-heading";
const CJK_KEY: &str = "ui-cjk";
const CJK_BOLD_KEY: &str = "ui-cjk-bold";
const SEMIBOLD_KEY: &str = "ui-semibold";
const BOLD_KEY: &str = "ui-bold";
const ITALIC_KEY: &str = "ui-italic";
const MONO_KEY: &str = "code-regular";
const MONO_BOLD_KEY: &str = "code-bold";
const SERIF_KEY: &str = "serif-regular";
const SERIF_BOLD_KEY: &str = "serif-bold";
const EMOJI_KEY: &str = "emoji";

/// The proportional family used for ordinary interface text.
pub fn regular() -> FontFamily {
    FontFamily::Proportional
}

/// The named family for a specific weight or script.
pub fn named(name: &'static str) -> FontFamily {
    FontFamily::Name(name.into())
}

/// A font id at a point size in the proportional family.
pub fn font(size: f32) -> FontId {
    FontId::new(size, regular())
}

/// A font id at a point size in a named family.
pub fn font_named(size: f32, family: &'static str) -> FontId {
    FontId::new(size, named(family))
}

fn fonts_dir() -> PathBuf {
    std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts")
}

/// The bytes of one installed face, shared between the names that use it.
type Blob = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// Map the installed face read-only when possible, so its pages stay file-backed and are only
/// faulted in as glyphs are rasterized (most of the CJK and emoji faces are never touched). Fall
/// back to an ordinary read where mapping is unavailable.
fn read_blob(file: &str) -> Option<Blob> {
    let path = fonts_dir().join(file);
    if let Some(mapped) = barehand_platform::font_file::MappedFile::open(&path) {
        return Some(mapped as Blob);
    }
    let bytes = std::fs::read(path).ok()?;
    Some(Arc::new(bytes))
}

/// Face 0 of a `.ttc` is the UI face of Microsoft YaHei, and `FontData` already defaults to face 0.
/// Keep the font's own metrics; the host chooses line heights through TextFormat.
fn insert(defs: &mut FontDefinitions, name: &str, file: &str) {
    if let Some(blob) = read_blob(file) {
        let mut face = FontData::from_blob(blob, 0);
        // At small and fractional ppem YaHei's grid fitting can collapse whole strokes
        // (e.g. 地). Fix the fallback face once, not individual callers: mixed runs in
        // controls, logs and code must all hit the same outlines and atlas entries.
        if matches!(name, CJK_KEY | CJK_BOLD_KEY) {
            face.tweak.hinting = Some(false);
        }
        defs.font_data.insert(name.to_owned(), Arc::new(face));
    }
}

/// Load the installed Windows faces and expose FreeHand's weight/family names.
pub fn install(ctx: &Context) {
    ctx.set_fonts(definitions());
    ctx.add_glyph_rasterizer(
        GlyphRasterizer::new("barehand-middle-dot", middle_dot).with_priority(FontPriority::Highest),
    );
}

/// Give U+00B7 its own bearings rather than padding the source string (which changes
/// copy, search and wrapping). Code keeps the fixed advance of its monospace face.
fn middle_dot(request: &GlyphRasterizerRequest<'_>) -> Option<RasterizedGlyph> {
    if request.cluster != "·"
        || matches!(request.family, FontFamily::Monospace)
        || matches!(request.family, FontFamily::Name(name) if matches!(name.as_ref(), MONO | MONO_BOLD | INLINE_MONO | INLINE_MONO_BOLD))
    {
        return None;
    }
    let em = request.font_size_px;
    let advance_px = 0.48 * em;
    let radius = (0.095 * em).max(1.0);
    let side = (2.0 * radius + 1.0).ceil() as usize;
    let half = side as f32 * 0.5;
    let mut image = egui::ColorImage::filled([side, side], egui::Color32::TRANSPARENT);
    for (index, pixel) in image.pixels.iter_mut().enumerate() {
        let x = (index % side) as f32 + 0.5 - half;
        let y = (index / side) as f32 + 0.5 - half;
        let coverage = (radius + 0.5 - x.hypot(y)).clamp(0.0, 1.0);
        *pixel = egui::Color32::from_white_alpha((255.0 * coverage).round() as u8);
    }
    Some(RasterizedGlyph {
        advance_px,
        bitmap: GlyphBitmap {
            image,
            offset_px: egui::vec2(advance_px * 0.5 - half, -em * 0.32 - half).round(),
            is_color: false,
        },
    })
}

fn definitions() -> FontDefinitions {
    let mut defs = FontDefinitions::default();
    // The executable does not carry egui's default fonts. Start from our own table.
    defs.font_data.clear();
    defs.families.clear();

    insert(&mut defs, REGULAR_KEY, "segoeui.ttf");
    insert(&mut defs, SEMIBOLD_KEY, "seguisb.ttf");
    insert(&mut defs, BOLD_KEY, "segoeuib.ttf");
    insert(&mut defs, ITALIC_KEY, "segoeuii.ttf");
    insert(&mut defs, SYMBOL_KEY, "seguisym.ttf");
    insert(&mut defs, EMOJI_KEY, "seguiemj.ttf");
    insert(&mut defs, CJK_KEY, "msyh.ttc");
    insert(&mut defs, CJK_BOLD_KEY, "msyhbd.ttc");
    insert(&mut defs, MONO_KEY, "consola.ttf");
    insert(&mut defs, MONO_BOLD_KEY, "consolab.ttf");
    insert(&mut defs, SERIF_KEY, "pala.ttf");
    insert(&mut defs, SERIF_BOLD_KEY, "palab.ttf");

    if !defs.font_data.contains_key(REGULAR_KEY) {
        // Windows always has Segoe UI. If it is missing, leave egui without fonts rather than
        // embedding a redistributable face.
        return defs;
    }

    let ordered = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .filter(|name| defs.font_data.contains_key(**name))
            .map(|name| (*name).to_owned())
            .collect()
    };
    for family in [FontFamily::Proportional, named(READING)] {
        defs.families
            .insert(family, ordered(&[REGULAR_KEY, SYMBOL_KEY, CJK_KEY, EMOJI_KEY]));
    }
    for family in [named(SEMIBOLD), named(READING_HEADING)] {
        defs.families.insert(
            family,
            ordered(&[SEMIBOLD_KEY, SYMBOL_KEY, CJK_BOLD_KEY, CJK_KEY, EMOJI_KEY]),
        );
    }
    for family in [FontFamily::Monospace, named(MONO), named(INLINE_MONO)] {
        defs.families
            .insert(family, ordered(&[MONO_KEY, CJK_KEY, REGULAR_KEY, SYMBOL_KEY]));
    }
    for family in [named(MONO_BOLD), named(INLINE_MONO_BOLD)] {
        defs.families.insert(
            family,
            ordered(&[MONO_BOLD_KEY, MONO_KEY, CJK_BOLD_KEY, CJK_KEY, REGULAR_KEY]),
        );
    }
    defs.families
        .insert(named(BOLD), ordered(&[BOLD_KEY, SYMBOL_KEY, CJK_BOLD_KEY, EMOJI_KEY]));
    defs.families
        .insert(named(ITALIC), ordered(&[ITALIC_KEY, REGULAR_KEY, SYMBOL_KEY, CJK_KEY]));
    defs.families.insert(named(SERIF), ordered(&[SERIF_KEY, CJK_KEY]));
    defs.families
        .insert(named(SERIF_BOLD), ordered(&[SERIF_BOLD_KEY, CJK_BOLD_KEY, CJK_KEY]));
    defs.families.insert(named(EMOJI), ordered(&[EMOJI_KEY, SYMBOL_KEY]));
    defs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yahei_keeps_the_full_height_of_small_log_glyphs() {
        let defs = definitions();
        if !defs.font_data.contains_key(CJK_KEY) {
            return; // Optional Windows language pack.
        }
        assert_eq!(defs.font_data[REGULAR_KEY].tweak.hinting, None);
        for key in [CJK_KEY, CJK_BOLD_KEY] {
            if let Some(face) = defs.font_data.get(key) {
                assert_eq!(face.tweak.hinting, Some(false));
            }
        }
        let mut fonts = egui::epaint::Fonts::new(Default::default(), defs);
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for size in [12.5, 13.0, 13.5, 14.0, 16.25, 17.5, 21.0] {
                for family in [
                    regular(),
                    named(READING),
                    named(READING_HEADING),
                    named(SEMIBOLD),
                    named(BOLD),
                    named(MONO),
                    FontFamily::Monospace,
                    named(ITALIC),
                ] {
                    let galley = fonts.with_pixels_per_point(scale).layout_no_wrap(
                        "A地正中".into(),
                        FontId::new(size, family.clone()),
                        egui::Color32::WHITE,
                    );
                    let glyph = &galley.rows[0].row.glyphs[1];
                    assert!(
                        glyph.uv_rect.size.y >= size * 0.85,
                        "{family:?} {size} @ {scale}: {:?}",
                        glyph.uv_rect
                    );
                }
            }
        }
    }

    #[test]
    fn inline_code_shares_the_exact_face_and_baseline_with_code_blocks() {
        let defs = definitions();
        for (plain, inline) in [(MONO, INLINE_MONO), (MONO_BOLD, INLINE_MONO_BOLD)] {
            let keys = &defs.families[&named(inline)];
            assert_eq!(keys, &defs.families[&named(plain)]);
            assert!(!keys.is_empty());
            for key in keys {
                let face = &defs.font_data[key];
                assert_eq!(face.tweak.y_offset_factor, 0.0);
                assert_eq!(face.tweak.y_offset, 0.0);
            }
        }
    }

    #[test]
    fn separator_has_room_without_changing_the_text_or_code_grid() {
        let ctx = egui::Context::default();
        install(&ctx);
        ctx.run_ui(egui::RawInput::default(), |ui| {
            for size in [12.0, 16.0, 24.0] {
                let label =
                    ui.painter()
                        .layout_no_wrap("中·A".into(), egui::FontId::proportional(size), egui::Color32::WHITE);
                assert_eq!(label.text(), "中·A");
                let dot = &label.rows[0].glyphs[1];
                assert!(
                    (dot.advance_width - size * 0.48).abs() < 0.51,
                    "{size}: {}",
                    dot.advance_width
                );
                assert!(dot.uv_rect.ink_rows[1] - dot.uv_rect.ink_rows[0] >= 2);
                let code =
                    ui.painter()
                        .layout_no_wrap("x·".into(), egui::FontId::monospace(size), egui::Color32::WHITE);
                let glyphs = &code.rows[0].glyphs;
                assert_eq!(glyphs[0].advance_width, glyphs[1].advance_width);
            }
        })
        .textures_delta
        .clear();
    }
}
