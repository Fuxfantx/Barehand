//! Barehand's entry point.
//!
//! The image is a Windows GUI-subsystem program in every profile. Headless delegation attaches to the
//! parent console only when that mode is requested; it never opens a console window for the GUI.

#![windows_subsystem = "windows"]

fn main() {
    barehand_app::run();
}

