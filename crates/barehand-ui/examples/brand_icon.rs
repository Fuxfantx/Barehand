//! Regenerate the Windows application icon from the runtime brand code.
//!
//! `cargo run -p barehand-ui --example brand_icon` writes `crates/barehand-app/assets/barehand.ico`.

use std::fs;
use std::path::PathBuf;

use barehand_ui::brand::icon_rgba;
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};

const SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 128, 256];

fn main() {
    let mut pngs = Vec::new();
    for &size in SIZES {
        let (width, height, rgba) = icon_rgba(size).expect("the brand mark rasterises");
        let mut encoded = Vec::new();
        PngEncoder::new(&mut encoded)
            .write_image(&rgba, width, height, ExtendedColorType::Rgba8)
            .expect("the icon PNG encodes");
        pngs.push((size, encoded));
    }

    let mut ico = Vec::new();
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&(pngs.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * pngs.len() as u32;
    for (size, png) in &pngs {
        let dimension = if *size >= 256 { 0 } else { *size as u8 };
        ico.push(dimension);
        ico.push(dimension);
        ico.push(0);
        ico.push(0);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in &pngs {
        ico.extend_from_slice(png);
    }

    let output = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../barehand-app/assets")
        .join("barehand.ico");
    fs::create_dir_all(output.parent().expect("asset directory")).expect("create assets");
    fs::write(&output, ico).expect("write icon");
    println!("wrote {}", output.display());
}
