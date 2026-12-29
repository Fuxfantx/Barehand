//! Windows' installed faces at run time: no font bytes are embedded in the executable.
//!
//! FreeHand resolves its interface family to Segoe UI on Windows. Its wordmark is artwork (not a
//! font) and is handled by the brand module. Semibold is a distinct installed face (`seguisb.ttf`)
//! and is addressable as the semibold family below; egui's default 400-weight text remains the
//! proportional family.

use std::path::PathBuf;
use std::sync::Arc;

use egui::epaint::text::{FontData, FontDefinitions, FontFamily};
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
/// System reading face, with unhinted CJK contours, distinct from pixel-fitted controls.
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
pub fn named(name: &str) -> FontFamily {
    FontFamily::Name(Arc::from(name))
}

/// A font id at a point size in the proportional family.
pub fn font(size: f32) -> FontId {
    FontId::new(size, regular())
}

/// A font id at a point size in a named family.
pub fn font_named(size: f32, family: &str) -> FontId {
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
        let face = FontData::from_blob(blob, 0);
        // YaHei's grid fitting can collapse entire rows of strokes at small and
        // fractional log sizes (e.g. 地 at 14 px). Rasterize its original contours;
        // keep the Latin/UI faces hinted and the existing advances and atlas cache.
        if matches!(name, CJK_KEY | CJK_BOLD_KEY) {
            let mut reading = face.clone(); // shares the same file mapping
            reading.tweak.hinting = Some(false);
            defs.font_data.insert(format!("reading-{name}"), Arc::new(reading));
        }
        defs.font_data.insert(name.to_owned(), Arc::new(face));
    }
}

/// Load the installed Windows faces and expose FreeHand's weight/family names.
pub fn install(ctx: &Context) {
    ctx.set_fonts(definitions());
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

    let cjk = "reading-ui-cjk";
    let bold = "reading-ui-cjk-bold";
    let ordered = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .filter(|name| defs.font_data.contains_key(**name))
            .map(|name| (*name).to_owned())
            .collect()
    };
    defs.families.insert(
        FontFamily::Proportional,
        ordered(&[REGULAR_KEY, SYMBOL_KEY, CJK_KEY, EMOJI_KEY]),
    );
    defs.families
        .insert(named(READING), ordered(&[REGULAR_KEY, SYMBOL_KEY, cjk, EMOJI_KEY]));
    defs.families.insert(
        named(READING_HEADING),
        ordered(&[SEMIBOLD_KEY, SYMBOL_KEY, bold, cjk, EMOJI_KEY]),
    );
    for family in [FontFamily::Monospace, named(MONO), named(INLINE_MONO)] {
        defs.families
            .insert(family, ordered(&[MONO_KEY, cjk, REGULAR_KEY, SYMBOL_KEY]));
    }
    for family in [named(MONO_BOLD), named(INLINE_MONO_BOLD)] {
        defs.families
            .insert(family, ordered(&[MONO_BOLD_KEY, MONO_KEY, bold, cjk, REGULAR_KEY]));
    }
    defs.families.insert(
        named(SEMIBOLD),
        ordered(&[SEMIBOLD_KEY, SYMBOL_KEY, CJK_BOLD_KEY, CJK_KEY, EMOJI_KEY]),
    );
    defs.families
        .insert(named(BOLD), ordered(&[BOLD_KEY, SYMBOL_KEY, bold, EMOJI_KEY]));
    defs.families
        .insert(named(ITALIC), ordered(&[ITALIC_KEY, REGULAR_KEY, SYMBOL_KEY, cjk]));
    defs.families.insert(named(SERIF), ordered(&[SERIF_KEY, cjk]));
    defs.families
        .insert(named(SERIF_BOLD), ordered(&[SERIF_BOLD_KEY, bold, cjk]));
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
        let mut fonts = egui::epaint::Fonts::new(Default::default(), defs);
        for size in [12.5, 13.0, 13.5, 14.0, 16.25, 17.5, 21.0] {
            let galley = fonts.with_pixels_per_point(1.0).layout_no_wrap(
                "地".into(),
                font_named(size, READING),
                egui::Color32::WHITE,
            );
            let glyph = &galley.rows[0].row.glyphs[0];
            assert!(glyph.uv_rect.size.y >= size * 0.85, "{size}: {:?}", glyph.uv_rect);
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
}
