use ecolor::Color32;
use emath::{Rect, remap_clamp};

use crate::{AlphaImage, ColorImage, ImageData, ImageDelta, TextOptions};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Rectu {
    /// inclusive
    min_x: usize,

    /// inclusive
    min_y: usize,

    /// exclusive
    max_x: usize,

    /// exclusive
    max_y: usize,
}

impl Rectu {
    const NOTHING: Self = Self {
        min_x: usize::MAX,
        min_y: usize::MAX,
        max_x: 0,
        max_y: 0,
    };
    const EVERYTHING: Self = Self {
        min_x: 0,
        min_y: 0,
        max_x: usize::MAX,
        max_y: usize::MAX,
    };
}

#[derive(Copy, Clone, Debug)]
struct PrerasterizedDisc {
    r: f32,
    uv: Rectu,
}

/// A pre-rasterized disc (filled circle), somewhere in the texture atlas.
#[derive(Copy, Clone, Debug)]
pub struct PreparedDisc {
    /// The radius of this disc in texels.
    pub r: f32,

    /// Width in texels.
    pub w: f32,

    /// Where in the texture atlas the disc is.
    /// Normalized in 0-1 range.
    pub uv: Rect,
}

/// The font atlas texels.
///
/// Monochrome glyphs only carry coverage, so the atlas is stored as R8. If a colour glyph (emoji
/// or a custom rasterizer) is requested, the whole plane is promoted to RGBA once, in place; the
/// allocation coordinates stay valid and the full image is uploaded on that frame.
#[derive(Clone)]
pub(crate) enum AtlasImage {
    Alpha(AlphaImage),
    Color(ColorImage),
}

impl AtlasImage {
    fn size(&self) -> [usize; 2] {
        match self {
            Self::Alpha(image) => image.size,
            Self::Color(image) => image.size,
        }
    }

    fn width(&self) -> usize {
        self.size()[0]
    }

    fn height(&self) -> usize {
        self.size()[1]
    }

    pub(crate) fn set(&mut self, x: usize, y: usize, color: Color32) {
        match self {
            Self::Alpha(image) => image[(x, y)] = color.a(),
            Self::Color(image) => image[(x, y)] = color,
        }
    }

    /// Promote an alpha plane to RGBA, keeping every allocation where it was.
    ///
    /// Returns `true` if the plane changed.
    fn ensure_color(&mut self) -> bool {
        let promoted = match self {
            Self::Alpha(alpha) => Some(alpha.to_color_image()),
            Self::Color(_) => None,
        };
        if let Some(image) = promoted {
            *self = Self::Color(image);
            true
        } else {
            false
        }
    }

    fn region_by_pixels(&self, pos: [usize; 2], size: [usize; 2]) -> Self {
        match self {
            Self::Alpha(image) => Self::Alpha(image.region_by_pixels(pos, size)),
            Self::Color(image) => Self::Color(image.region_by_pixels(pos, size)),
        }
    }

    fn image_data(&self) -> ImageData {
        match self {
            Self::Alpha(image) => ImageData::from(image.clone()),
            Self::Color(image) => ImageData::from(image.clone()),
        }
    }

    fn to_color_image(&self) -> ColorImage {
        match self {
            Self::Alpha(image) => image.to_color_image(),
            Self::Color(image) => image.clone(),
        }
    }

    /// Double the height until it can hold `required_height`. Returns `true` if it grew.
    fn grow_to_min_height(&mut self, required_height: usize) -> bool {
        let size = self.size();
        let mut height = size[1];
        let mut grew = false;
        while required_height >= height {
            height *= 2;
            grew = true;
        }
        if !grew {
            return false;
        }
        let width = self.width();
        match self {
            Self::Alpha(image) => {
                image.size[1] = height;
                image.pixels.resize(width * height, 0);
            }
            Self::Color(image) => {
                image.size[1] = height;
                image.pixels.resize(width * height, Color32::TRANSPARENT);
            }
        }
        true
    }
}

/// Contains font data in an atlas, where each character occupied a small rectangle.
///
/// More characters can be added, possibly expanding the texture.
#[derive(Clone)]
pub struct TextureAtlas {
    image: AtlasImage,

    /// What part of the image that is dirty
    dirty: Rectu,

    /// Used for when allocating new rectangles.
    cursor: (usize, usize),

    row_height: usize,

    /// Set when someone requested more space than was available.
    overflowed: bool,

    /// pre-rasterized discs of radii `2^i`, where `i` is the index.
    discs: Vec<PrerasterizedDisc>,

    /// Controls how to convert glyph coverage to alpha.
    options: TextOptions,
}

impl TextureAtlas {
    pub fn new(size: [usize; 2], options: TextOptions) -> Self {
        assert!(size[0] >= 1024, "Tiny texture atlas");
        let mut atlas = Self {
            image: AtlasImage::Alpha(AlphaImage::filled(size, 0)),
            dirty: Rectu::EVERYTHING,
            cursor: (0, 0),
            row_height: 0,
            overflowed: false,
            discs: vec![], // will be filled in below
            options,
        };

        // Make the top left pixel fully white for `WHITE_UV`, i.e. painting something with solid color:
        let (pos, image) = atlas.allocate((1, 1));
        assert_eq!(
            pos,
            (0, 0),
            "Expected the first allocation to be at (0, 0), but was at {pos:?}"
        );
        image.set(pos.0, pos.1, Color32::WHITE);

        // Allocate a series of anti-aliased discs used to render small filled circles:
        // TODO(emilk): these circles can be packed A LOT better.
        // In fact, the whole texture atlas could be packed a lot better.
        // for r in [1, 2, 4, 8, 16, 32, 64] {
        //     let w = 2 * r + 3;
        //     let hw = w as i32 / 2;
        const LARGEST_CIRCLE_RADIUS: f32 = 8.0; // keep small so that the initial texture atlas is small
        for i in 0.. {
            let r = 2.0_f32.powf(i as f32 * 0.5 - 1.0);
            if r > LARGEST_CIRCLE_RADIUS {
                break;
            }
            let hw = (r + 0.5).ceil() as i32;
            let w = (2 * hw + 1) as usize;
            let ((x, y), image) = atlas.allocate((w, w));
            for dx in -hw..=hw {
                for dy in -hw..=hw {
                    let distance_to_center = ((dx * dx + dy * dy) as f32).sqrt();
                    let coverage =
                        remap_clamp(distance_to_center, (r - 0.5)..=(r + 0.5), 1.0..=0.0);
                    image.set((x as i32 + hw + dx) as usize, (y as i32 + hw + dy) as usize, options
                        .color_transfer_function
                        .color_from_coverage(coverage));
                }
            }
            atlas.discs.push(PrerasterizedDisc {
                r,
                uv: Rectu {
                    min_x: x,
                    min_y: y,
                    max_x: x + w,
                    max_y: y + w,
                },
            });
        }

        atlas
    }

    pub fn options(&self) -> &TextOptions {
        &self.options
    }

    pub fn size(&self) -> [usize; 2] {
        self.image.size()
    }

    /// Returns the locations and sizes of pre-rasterized discs (filled circles) in this atlas.
    pub fn prepared_discs(&self) -> Vec<PreparedDisc> {
        let size = self.size();
        let inv_w = 1.0 / size[0] as f32;
        let inv_h = 1.0 / size[1] as f32;
        self.discs
            .iter()
            .map(|disc| {
                let r = disc.r;
                let Rectu {
                    min_x,
                    min_y,
                    max_x,
                    max_y,
                } = disc.uv;
                let w = max_x - min_x;
                let uv = Rect::from_min_max(
                    emath::pos2(min_x as f32 * inv_w, min_y as f32 * inv_h),
                    emath::pos2(max_x as f32 * inv_w, max_y as f32 * inv_h),
                );
                PreparedDisc { r, w: w as f32, uv }
            })
            .collect()
    }

    fn max_height(&self) -> usize {
        // the initial width is set to the max size
        self.image.height().max(self.image.width())
    }

    /// When this get high, it might be time to clear and start over!
    pub fn fill_ratio(&self) -> f32 {
        if self.overflowed {
            1.0
        } else {
            (self.cursor.1 + self.row_height) as f32 / self.max_height() as f32
        }
    }

    /// The texture options suitable for a font texture
    #[inline]
    pub fn texture_options() -> crate::textures::TextureOptions {
        crate::textures::TextureOptions::LINEAR
    }

    /// The full font atlas image as RGBA.
    ///
    /// This expands an alpha-only atlas; the renderer uses [`Self::take_delta`] instead.
    #[inline]
    pub fn image(&self) -> ColorImage {
        self.image.to_color_image()
    }

    /// Promote the atlas to RGBA because a colour glyph is about to be allocated.
    pub(crate) fn ensure_color(&mut self) {
        if self.image.ensure_color() {
            // The whole texture must be re-uploaded with the new format.
            self.dirty = Rectu::EVERYTHING;
        }
    }

    /// Call to get the change to the image since last call.
    pub fn take_delta(&mut self) -> Option<ImageDelta> {
        let texture_options = Self::texture_options();

        let dirty = core::mem::replace(&mut self.dirty, Rectu::NOTHING);
        if dirty == Rectu::NOTHING {
            None
        } else if dirty == Rectu::EVERYTHING {
            Some(ImageDelta::full(self.image.image_data(), texture_options))
        } else {
            let pos = [dirty.min_x, dirty.min_y];
            let size = [dirty.max_x - dirty.min_x, dirty.max_y - dirty.min_y];
            let region = self.image.region_by_pixels(pos, size);
            Some(ImageDelta::partial(pos, region.image_data(), texture_options))
        }
    }

    /// Returns the coordinates of where the rect ended up,
    /// and invalidates the region.
    pub(crate) fn allocate(&mut self, (w, h): (usize, usize)) -> ((usize, usize), &mut AtlasImage) {
        /// On some low-precision GPUs (my old iPad) characters get muddled up
        /// if we don't add some empty pixels between the characters.
        /// On modern high-precision GPUs this is not needed.
        const PADDING: usize = 1;

        assert!(
            w <= self.image.width(),
            "Tried to allocate a {} wide glyph in a {} wide texture atlas",
            w,
            self.image.width()
        );
        if self.cursor.0 + w > self.image.width() {
            // New row:
            self.cursor.0 = 0;
            self.cursor.1 += self.row_height + PADDING;
            self.row_height = 0;
        }

        self.row_height = self.row_height.max(h);

        let required_height = self.cursor.1 + self.row_height;

        if required_height > self.max_height() {
            // This is a bad place to be - we need to start reusing space :/

            log::warn!("epaint texture atlas overflowed!");

            self.cursor = (0, self.image.height() / 3); // Restart a bit down - the top of the atlas has too many important things in it
            self.overflowed = true; // this will signal the user that we need to recreate the texture atlas next frame.
        } else if self.image.grow_to_min_height(required_height) {
            self.dirty = Rectu::EVERYTHING;
        }

        let pos = self.cursor;
        self.cursor.0 += w + PADDING;

        self.dirty.min_x = self.dirty.min_x.min(pos.0);
        self.dirty.min_y = self.dirty.min_y.min(pos.1);
        self.dirty.max_x = self.dirty.max_x.max(pos.0 + w);
        self.dirty.max_y = self.dirty.max_y.max(pos.1 + h);

        (pos, &mut self.image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_glyphs_stay_in_the_alpha_plane() {
        let mut atlas = TextureAtlas::new([1024, 32], TextOptions::default());
        let initial = atlas.take_delta().expect("initial atlas delta");
        assert!(matches!(initial.image, ImageData::Alpha(_)));

        let ((x, y), image) = atlas.allocate((2, 2));
        image.set(x, y, Color32::from_white_alpha(77));
        image.set(x + 1, y, Color32::from_white_alpha(200));

        let delta = atlas.take_delta().expect("allocation delta");
        assert_eq!(delta.pos, Some([x, y]));
        let ImageData::Alpha(image) = delta.image else {
            panic!("monochrome allocation must stay single-channel");
        };
        assert_eq!(image.size, [2, 2]);
        assert_eq!(image.pixels, vec![77, 200, 0, 0]);
        // The RGBA view used by debug tools expands the same coverage to white.
        assert_eq!(atlas.image()[(x, y)], Color32::from_white_alpha(77));
    }

    #[test]
    fn a_colour_glyph_promotes_the_whole_atlas_and_keeps_old_texels() {
        let mut atlas = TextureAtlas::new([1024, 32], TextOptions::default());
        atlas.take_delta();

        let ((x, y), image) = atlas.allocate((2, 2));
        image.set(x, y, Color32::from_white_alpha(77));
        image.set(x + 1, y, Color32::from_white_alpha(200));
        atlas.take_delta();

        // A colour glyph requests the RGBA plane. The old white/coverage texels must survive the
        // promotion at exactly the same coordinates, and the full image is re-uploaded once.
        atlas.ensure_color();
        let colour = Color32::from_rgba_premultiplied(255, 128, 64, 200);
        let ((cx, cy), image) = atlas.allocate((1, 1));
        image.set(cx, cy, colour);

        let delta = atlas.take_delta().expect("promotion delta");
        assert_eq!(delta.pos, None, "the whole RGBA texture must be uploaded");
        let ImageData::Color(image) = delta.image else {
            panic!("colour glyphs must promote the atlas to RGBA");
        };
        assert_eq!(image[(x, y)], Color32::from_white_alpha(77));
        assert_eq!(image[(x + 1, y)], Color32::from_white_alpha(200));
        assert_eq!(image[(cx, cy)], colour);

        // The promotion is sticky: later allocations are still RGBA.
        let ((nx, ny), image) = atlas.allocate((1, 1));
        image.set(nx, ny, Color32::from_white_alpha(10));
        let delta = atlas.take_delta().expect("later allocation delta");
        assert!(matches!(delta.image, ImageData::Color(_)));
    }
}
