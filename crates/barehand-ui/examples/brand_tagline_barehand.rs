//! Export the welcome tagline, or regenerate both README headers with `--readme`.
//! All outlines, colors and positioning within each mark come from the app.

use std::path::PathBuf;

use barehand_ui::brand::{tagline_rgba, welcome_rgba};
use image::{RgbaImage, imageops::overlay};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let arg = std::env::args_os().nth(1);
    if arg.as_deref() == Some(std::ffi::OsStr::new("--readme")) {
        let dir = root.join("docs/assets");
        std::fs::create_dir_all(&dir)?;
        let tagline = tagline_rgba(665).ok_or("could not render the tagline")?;
        for (theme, dark) in [("light", false), ("dark", true)] {
            let logo = welcome_rgba(980, dark).ok_or("could not render the wordmark")?;
            let mut header = RgbaImage::new(1040, logo.height() + tagline.height() + 23);
            overlay(&mut header, &logo, 30, 23);
            overlay(&mut header, &tagline, 268, i64::from(logo.height()) - 8);
            // Both READMEs already have a paragraph gap before the language switcher.
            let bottom = header
                .rows()
                .rposition(|row| row.into_iter().any(|p| p[3] != 0))
                .unwrap()
                + 1;
            let height = (bottom as u32 + 8).min(header.height());
            image::imageops::crop_imm(&header, 0, 0, header.width(), height)
                .to_image()
                .save(dir.join(format!("barehand-{theme}.png")))?;
        }
    } else {
        let path = arg
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target/brand_tagline_barehand.png"));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        tagline_rgba(2816)
            .ok_or("could not render the tagline")?
            .save_with_format(path, image::ImageFormat::Png)?;
    }
    Ok(())
}
