// Dancord logo, drawn in code so no image files or decoders are needed.
// Also `include!`d by build.rs to make the .exe icon, so it must stay free of crate imports.

/// Straight-alpha RGBA pixels of a `size`×`size` logo: a rounded square in Rust's red (#CE422B) with a white
/// speech bubble shaped like a "D", and two eyes cut out of it.
pub fn logo_rgba(size: u32) -> Vec<u8> {
    // distance to a box of half-size (hw, hh) around (cx, cy) with corners of radius r: negative inside
    fn rounded(x: f32, y: f32, (cx, cy): (f32, f32), (hw, hh): (f32, f32), r: f32) -> f32 {
        let (dx, dy) = ((x - cx).abs() - hw + r, (y - cy).abs() - hh + r);
        dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r
    }
    fn bubble(x: f32, y: f32) -> bool {
        let (left, mid, cy, r) = (0.21, 0.51, 0.475, 0.295); // a "D": straight on the left, a half disc from `mid` on
        let d = if x < mid { rounded(x, y, (mid, cy), (mid - left, r), 0.07) <= 0.0 } else { (x - mid).hypot(y - cy) <= r };
        // the tail: down from the straight side to a point, with a curved inner edge
        let tail = x >= left && y >= cy && y <= 0.87 && x - left <= 0.16 * (1.0 - (y - 0.75) / 0.12).clamp(0.0, 1.0).powf(1.5);
        d || tail
    }
    fn eye(x: f32, y: f32) -> bool {
        rounded((x - 0.5).abs(), y, (0.095, 0.475), (0.05, 0.1), 0.05) <= 0.0
    }
    const SS: u32 = 4; // 4×4 supersampling for smooth edges
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0, 0.0, 0.0);
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) / size as f32;
                    if rounded(x, y, (0.5, 0.5), (0.5, 0.5), 0.23) > 0.0 { continue; }
                    let c = if bubble(x, y) && !eye(x, y) { (255.0, 255.0, 255.0) } else {
                        let k = 1.10 - 0.20 * y; // Rust's red in the middle, a little lighter above and darker below
                        (206.0 * k, 66.0 * k, 43.0 * k)
                    };
                    r += c.0; g += c.1; b += c.2; a += 1.0;
                }
            }
            let n = (SS * SS) as f32;
            if a == 0.0 { out.extend([0, 0, 0, 0]); } else { out.extend([(r / a) as u8, (g / a) as u8, (b / a) as u8, (255.0 * a / n) as u8]); }
        }
    }
    out
}
