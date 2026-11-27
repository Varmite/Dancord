// Embeds the logo as the Windows .exe icon (what Explorer and the taskbar show).
include!("src/logo.rs");

fn main() {
    println!("cargo:rerun-if-changed=src/logo.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ico = out.join("dancord.ico");
    std::fs::write(&ico, ico_bytes(&[16, 24, 32, 48, 64, 256])).unwrap();
    let rc = out.join("icon.rc");
    std::fs::write(&rc, format!("1 ICON \"{}\"\n", ico.display().to_string().replace('\\', "\\\\"))).unwrap();
    embed_resource::compile(&rc, embed_resource::NONE).manifest_optional().unwrap();
}

/// ICO file with one uncompressed 32-bit BMP entry per size.
fn ico_bytes(sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes.iter().map(|&s| {
        let rgba = logo_rgba(s);
        let mask_row = s.div_ceil(32) * 4; // 1-bit AND mask, unused with alpha but required
        let mut d = Vec::new();
        for v in [40u32, s, s * 2] { d.extend(v.to_le_bytes()); } // header size, width, height (xor+and)
        d.extend(1u16.to_le_bytes());
        d.extend(32u16.to_le_bytes());
        for _ in 0..6 { d.extend(0u32.to_le_bytes()); }
        for y in (0..s).rev() { // bottom-up BGRA
            for x in 0..s {
                let i = ((y * s + x) * 4) as usize;
                d.extend([rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
            }
        }
        d.resize(d.len() + (mask_row * s) as usize, 0);
        d
    }).collect();
    let mut f = Vec::new();
    f.extend([0u8, 0, 1, 0]);
    f.extend((sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (&s, img) in sizes.iter().zip(&images) {
        let dim = if s >= 256 { 0 } else { s as u8 };
        f.extend([dim, dim, 0, 0]);
        f.extend(1u16.to_le_bytes());
        f.extend(32u16.to_le_bytes());
        f.extend((img.len() as u32).to_le_bytes());
        f.extend(offset.to_le_bytes());
        offset += img.len() as u32;
    }
    images.iter().for_each(|i| f.extend(i));
    f
}
