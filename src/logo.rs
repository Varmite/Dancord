// Dancord logo, drawn in code so no image files or decoders are needed.
// Also `include!`d by build.rs to make the .exe icon, so it must stay free of crate imports.

/// Straight-alpha RGBA pixels of a `size`×`size` logo: a violet→pink squircle with a white
/// round chat bubble (softly shadowed) and a bold "D" cut out of it.
pub fn logo_rgba(size: u32) -> Vec<u8> {
    fn triangle(x: f32, y: f32, p: [(f32, f32); 3]) -> bool {
        let side = |(ax, ay): (f32, f32), (bx, by): (f32, f32)| (bx - ax) * (y - ay) - (by - ay) * (x - ax);
        let (a, b, c) = (side(p[0], p[1]), side(p[1], p[2]), side(p[2], p[0]));
        (a >= 0.0 && b >= 0.0 && c >= 0.0) || (a <= 0.0 && b <= 0.0 && c <= 0.0)
    }
    fn bubble(x: f32, y: f32) -> bool {
        (x - 0.5).powi(2) + (y - 0.47).powi(2) <= 0.31f32.powi(2) || triangle(x, y, [(0.26, 0.60), (0.19, 0.84), (0.47, 0.74)])
    }
    // a "D": a straight stem from x0 to c, then a half disc of radius r around (c, 0.47), inset by `t`
    fn d(x: f32, y: f32, t: f32) -> bool {
        let (x0, c, cy, r) = (0.385, 0.47, 0.47, 0.145);
        (x >= x0 + t && x <= c && (y - cy).abs() <= r - t) || (x >= c && (x - c).powi(2) + (y - cy).powi(2) <= (r - t).powi(2))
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
                    if ((x - 0.5).abs() * 2.0).powi(5) + ((y - 0.5).abs() * 2.0).powi(5) > 1.0 { continue; } // squircle
                    let t = (x * 0.6 + y * 0.4).clamp(0.0, 1.0); // gradient, mostly left to right
                    let bg = (118.0 + 118.0 * t, 74.0 - 2.0 * t, 255.0 - 102.0 * t);
                    let c = if bubble(x, y) && !(d(x, y, 0.0) && !d(x, y, 0.068)) { (255.0, 255.0, 255.0) }
                        else if bubble(x - 0.012, y - 0.03) { (bg.0 * 0.8, bg.1 * 0.8, bg.2 * 0.8) } // shadow below the bubble
                        else { bg };
                    r += c.0; g += c.1; b += c.2; a += 1.0;
                }
            }
            let n = (SS * SS) as f32;
            if a == 0.0 { out.extend([0, 0, 0, 0]); } else { out.extend([(r / a) as u8, (g / a) as u8, (b / a) as u8, (255.0 * a / n) as u8]); }
        }
    }
    out
}
