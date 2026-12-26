//! Cached textures for reply math. The shared renderer turns TeX into PNG bytes and logical
//! metrics; this module keeps one texture per formula, style and pixel density.

use std::collections::HashMap;

use egui::{Color32, Context, Id, TextureHandle, TextureOptions};

use crate::math_render::{MAX_SOURCE_BYTES, render_formula};

#[derive(Clone)]
pub(super) struct MathImage {
    pub(super) texture: TextureHandle,
    /// Width in logical points.
    pub(super) width: f32,
    /// Height above the baseline in logical points.
    pub(super) height: f32,
    /// Depth below the baseline in logical points.
    pub(super) depth: f32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MathKey {
    source: String,
    display: bool,
    size_bits: u32,
    color: [u8; 3],
    pixels_per_point: u32,
}

#[derive(Clone, Default)]
struct MathCache {
    entries: HashMap<MathKey, MathEntry>,
    bytes: usize,
    clock: u64,
}

#[derive(Clone)]
struct MathEntry {
    image: Option<MathImage>,
    bytes: usize,
    used: u64,
    frame: u64,
}

// A screenful of display formulas is a handful of textures; keeping dozens alive after they
// scrolled away buys no frame time and holds GPU memory. One formula may take a quarter of the
// budget, so a single large render cannot evict every texture that is still on screen.
const CACHE_ENTRIES: usize = 24;
const CACHE_BYTES: usize = 24 * 1024 * 1024;
const ENTRY_BYTES: usize = CACHE_BYTES / 4;

impl MathCache {
    // Evict least-recently-used entries that this frame has not already submitted, until this
    // frame can submit `bytes` more.
    fn make_room(&mut self, bytes: usize, limit: usize, frame: u64) -> bool {
        if bytes > limit {
            return false;
        }
        let mut entries_to_evict = self.entries.len().saturating_sub(CACHE_ENTRIES - 1);
        let mut bytes_to_evict = (self.bytes + bytes).saturating_sub(CACHE_BYTES);
        if entries_to_evict == 0 && bytes_to_evict == 0 {
            return true;
        }
        // Check that the request can fit before removing anything. Handles already submitted to
        // this frame's painter cannot be freed yet, and a request that then fails must not leave
        // the cache partly evicted for a formula the caller is going to reject.
        let mut candidates = 0usize;
        let mut candidate_bytes = 0usize;
        for entry in self.entries.values().filter(|entry| entry.frame != frame) {
            candidates += 1;
            candidate_bytes += entry.bytes;
        }
        if candidates < entries_to_evict || candidate_bytes < bytes_to_evict {
            return false;
        }
        while entries_to_evict > 0 || bytes_to_evict > 0 {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.frame != frame)
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                return false;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
                bytes_to_evict = bytes_to_evict.saturating_sub(removed.bytes);
            }
            entries_to_evict = entries_to_evict.saturating_sub(1);
        }
        true
    }

    // Mark `key` used this frame and return its retained image (`Some(None)` on a cache miss).
    fn hit(&mut self, key: &MathKey, frame: u64) -> Option<Option<MathImage>> {
        self.clock += 1;
        let entry = self.entries.get_mut(key)?;
        entry.used = self.clock;
        entry.frame = frame;
        Some(entry.image.clone())
    }

    // Retain `image`; `make_room` already reserved room for it.
    fn insert(&mut self, key: MathKey, image: Option<MathImage>, bytes: usize, frame: u64) -> Option<MathImage> {
        self.clock += 1;
        self.bytes += bytes;
        let returned = image.clone();
        self.entries.insert(
            key,
            MathEntry {
                image,
                bytes,
                used: self.clock,
                frame,
            },
        );
        returned
    }
}

// Every cache access goes through this helper, so the cache is looked up once per step and a
// failed step returns `None` instead of evicting textures for a formula that may not fit.
fn with_cache<T>(ctx: &Context, operation: impl FnOnce(&mut MathCache) -> T) -> T {
    ctx.data_mut(|data| operation(data.get_temp_mut_or_default::<MathCache>(Id::unique("barehand-markdown-math"))))
}

/// Render `source` to a transparent texture. `None` means the TeX was unsupported or too large
/// to draw safely; callers keep the source visible in that case.
pub(super) fn formula(ctx: &Context, source: &str, display: bool, size: f32, color: Color32) -> Option<MathImage> {
    let source = source.trim();
    if source.is_empty() || source.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let pixels_per_point = ctx.pixels_per_point();
    if !size.is_finite() || size <= 0.0 || !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
        return None;
    }
    let key = MathKey {
        source: source.to_owned(),
        display,
        size_bits: size.to_bits(),
        color: [color.r(), color.g(), color.b()],
        pixels_per_point: pixels_per_point.to_bits(),
    };
    let frame = ctx.cumulative_frame_nr();
    if let Some(image) = with_cache(ctx, |cache| cache.hit(&key, frame)) {
        return image;
    }
    // Reserve the room before rendering: rendering, not the insertion, is the expensive step.
    let source_bytes = key.source.len();
    if !with_cache(ctx, |cache| cache.make_room(source_bytes, ENTRY_BYTES, frame)) {
        return None;
    }
    let rendered = texture(ctx, source, display, size, color, pixels_per_point);
    let bytes = source_bytes + rendered.as_ref().map_or(0, |image| image.texture.byte_size());
    // A texture can be larger than the reserve anticipated; only a fitting one may evict.
    if !with_cache(ctx, |cache| cache.make_room(bytes, ENTRY_BYTES, frame)) {
        return None;
    }
    with_cache(ctx, |cache| cache.insert(key, rendered, bytes, frame))
}

fn texture(
    ctx: &Context,
    source: &str,
    display: bool,
    size: f32,
    color: Color32,
    pixels_per_point: f32,
) -> Option<MathImage> {
    let max_edge = ctx.input(|input| input.max_texture_side as f32);
    let rendered = render_formula(
        source,
        display,
        size,
        [color.r(), color.g(), color.b()],
        pixels_per_point,
        max_edge,
    )?;
    let decoded = crate::gui::attachments::decode_image(&rendered.png).ok()?.into_rgba8();
    let mut pixels = Vec::with_capacity(decoded.pixels().len());
    for pixel in decoded.pixels() {
        pixels.push(Color32::from_rgba_unmultiplied(pixel[0], pixel[1], pixel[2], pixel[3]));
    }
    let texture = ctx.load_texture(
        format!("math formula {}x{}", decoded.width(), decoded.height()),
        egui::ColorImage::new([decoded.width() as usize, decoded.height() as usize], pixels),
        TextureOptions::LINEAR,
    );
    Some(MathImage {
        texture,
        width: rendered.width,
        height: rendered.height,
        depth: rendered.depth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(source: String) -> MathKey {
        MathKey {
            source,
            display: false,
            size_bits: 16f32.to_bits(),
            color: [255; 3],
            pixels_per_point: 1f32.to_bits(),
        }
    }

    #[test]
    fn cache_accounts_bytes_evicts_oldest_and_pins_current_frame() {
        let mut cache = MathCache::default();
        let quarter = ENTRY_BYTES;
        for (source, used, bytes) in [("old", 1, quarter), ("hot", 10, quarter * 2)] {
            cache.entries.insert(
                key(source.into()),
                MathEntry {
                    image: None,
                    bytes,
                    used,
                    frame: 0,
                },
            );
            cache.bytes += bytes;
        }
        assert!(cache.make_room(2 * quarter, CACHE_BYTES, 1));
        assert!(!cache.entries.contains_key(&key("old".into())));
        assert!(cache.entries.contains_key(&key("hot".into())));
        assert_eq!(cache.bytes, 2 * quarter);
        cache.insert(key("third".into()), None, 2 * quarter, 1);
        // A texture already submitted this frame stays until the next frame.
        cache.entries.get_mut(&key("hot".into())).unwrap().frame = 1;
        assert!(!cache.make_room(quarter, ENTRY_BYTES, 1));
        assert!(cache.make_room(quarter, ENTRY_BYTES, 2));
        assert!(!cache.entries.contains_key(&key("third".into())));
        // No single formula may take more than a quarter of the budget.
        assert!(!cache.make_room(ENTRY_BYTES + 1, ENTRY_BYTES, 3));
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    fn failed_formula_cache_remains_bounded_over_twenty_thousand_entries() {
        let mut cache = MathCache::default();
        for i in 0..20_000u64 {
            let key = key(i.to_string());
            let bytes = key.source.len();
            assert!(cache.make_room(bytes, ENTRY_BYTES, i));
            cache.insert(key, None, bytes, i);
            assert!(cache.entries.len() <= CACHE_ENTRIES);
            assert_eq!(
                cache.bytes,
                cache.entries.values().map(|entry| entry.bytes).sum::<usize>()
            );
        }
        assert_eq!(cache.entries.len(), CACHE_ENTRIES);
    }

    #[test]
    fn failed_room_request_does_not_partly_evict_visible_entries() {
        let mut cache = MathCache::default();
        let quarter = ENTRY_BYTES;
        for (source, used, frame) in [
            ("pinned-a", 1, 1),
            ("pinned-b", 2, 1),
            ("pinned-c", 3, 1),
            ("pinned-d", 4, 1),
            ("evictable", 5, 0),
        ] {
            cache.entries.insert(
                key(source.into()),
                MathEntry {
                    image: None,
                    bytes: quarter,
                    used,
                    frame,
                },
            );
            cache.bytes += quarter;
        }
        let before = cache.bytes;
        // The new entry fits the per-entry limit, but it needs two quarters of room and only the
        // single non-current-frame entry can be freed. The failed reservation must be a no-op.
        assert!(!cache.make_room(quarter, ENTRY_BYTES, 1));
        assert_eq!(cache.entries.len(), 5);
        assert_eq!(cache.bytes, before);
        assert!(cache.entries.contains_key(&key("evictable".into())));
    }

    #[test]
    fn oversized_source_is_not_retained_in_a_cache_key() {
        let ctx = Context::default();
        assert!(formula(&ctx, &"x".repeat(MAX_SOURCE_BYTES + 1), false, 16.0, Color32::WHITE).is_none());
        assert!(with_cache(&ctx, |cache| cache.entries.is_empty()));
    }

    #[test]
    fn formulas_render_to_cached_textures_and_bad_input_falls_back() {
        let ctx = Context::default();
        let first = formula(&ctx, "x^2", false, 16.0, Color32::WHITE).expect("x^2");
        assert!(first.width > 0.0);
        assert!(first.height > 0.0);
        assert!(!first.texture.size_vec2().x.is_nan());
        let second = formula(&ctx, "x^2", false, 16.0, Color32::WHITE).expect("cached x^2");
        assert_eq!(first.texture.id(), second.texture.id());
        assert!(formula(&ctx, "\\frac{", false, 16.0, Color32::WHITE).is_none());
    }
}
