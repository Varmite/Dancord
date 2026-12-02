//! Writes the Android launcher icons (mipmap-*/ic_launcher.png) from the logo code the desktop uses:
//! `cargo run --example android_icon -- <res folder>`. Run by build-android.ps1.

include!("../src/logo.rs");

fn main() {
    let res = std::path::PathBuf::from(std::env::args().nth(1).expect("the res folder to write into"));
    for (dpi, size) in [("mdpi", 48), ("hdpi", 72), ("xhdpi", 96), ("xxhdpi", 144), ("xxxhdpi", 192)] {
        let dir = res.join(format!("mipmap-{dpi}"));
        std::fs::create_dir_all(&dir).unwrap();
        image::save_buffer(dir.join("ic_launcher.png"), &logo_rgba(size), size, size, image::ExtendedColorType::Rgba8).unwrap();
    }
}
