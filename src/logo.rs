// Dancord logo, drawn in code so no image files or decoders are needed.
// Also `include!`d by build.rs to make the .exe icon, so it must stay free of crate imports.

/// Straight-alpha RGBA pixels of a `size`×`size` logo: a teal→blue rounded square
/// with a white chat bubble holding three "typing" dots.
pub fn logo_rgba(size: u32) -> Vec<u8> {
    fn rounded_rect(x: f32, y: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> bool {
        let dx = ((x - cx).abs() - (hw - r)).max(0.0);
        let dy = ((y - cy).abs() - (hh - r)).max(0.0);
        dx * dx + dy * dy <= r * r
    }
    fn triangle(x: f32, y: f32, p: [(f32, f32); 3]) -> bool {
        let side = |(ax, ay): (f32, f32), (bx, by): (f32, f32)| (bx - ax) * (y - ay) - (by - ay) * (x - ax);
        let (a, b, c) = (side(p[0], p[1]), side(p[1], p[2]), side(p[2], p[0]));
        (a >= 0.0 && b >= 0.0 && c >= 0.0) || (a <= 0.0 && b <= 0.0 && c <= 0.0)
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
                    if !rounded_rect(x, y, 0.5, 0.5, 0.5, 0.5, 0.23) { continue; }
                    let t = (x + y) / 2.0; // diagonal gradient
                    let bg = (20.0 + 39.0 * t, 184.0 - 54.0 * t, 166.0 + 80.0 * t);
                    let bubble = rounded_rect(x, y, 0.5, 0.46, 0.30, 0.20, 0.11)
                        || triangle(x, y, [(0.27, 0.58), (0.22, 0.80), (0.45, 0.64)]);
                    let dot = [0.37, 0.5, 0.63].iter().any(|cx| (x - cx).powi(2) + (y - 0.46f32).powi(2) <= 0.048f32.powi(2));
                    let c = if bubble && !dot { (255.0, 255.0, 255.0) } else { bg };
                    r += c.0; g += c.1; b += c.2; a += 1.0;
                }
            }
            let n = (SS * SS) as f32;
            if a == 0.0 { out.extend([0, 0, 0, 0]); } else { out.extend([(r / a) as u8, (g / a) as u8, (b / a) as u8, (255.0 * a / n) as u8]); }
        }
    }
    out
}
