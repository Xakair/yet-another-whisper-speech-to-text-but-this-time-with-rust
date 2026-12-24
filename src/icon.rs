//! The speakerss icon, drawn in code at any size: a rounded square with a
//! diagonal gradient and a white voice waveform. Used for the exe (via
//! build.rs), the settings window and the tray (recolored per state).
//! No dependencies, so build.rs can include this file directly.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Palette {
    Brand,
    Recording,
    Working,
    Error,
}

impl Palette {
    /// Gradient from top-left to bottom-right.
    pub fn colors(self) -> ([f32; 3], [f32; 3]) {
        match self {
            Palette::Brand => ([124.0, 92.0, 255.0], [46.0, 197.0, 255.0]),
            Palette::Recording => ([255.0, 70.0, 96.0], [255.0, 140.0, 66.0]),
            Palette::Working => ([245.0, 150.0, 35.0], [250.0, 205.0, 80.0]),
            Palette::Error => ([150.0, 40.0, 50.0], [200.0, 70.0, 60.0]),
        }
    }
}

fn rounded_box(px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hw - r);
    let qy = (py - cy).abs() - (hh - r);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - r
}

/// Straight-alpha RGBA pixels, `size` x `size`.
pub fn render(size: u32, palette: Palette) -> Vec<u8> {
    let s = size as f32;
    let (a, b) = palette.colors();
    // Relative bar heights of the waveform glyph.
    const BARS: [f32; 5] = [0.26, 0.50, 0.72, 0.42, 0.22];
    let bar_w = (s * 0.095).max(1.4);
    let gap = (s * 0.062).max(1.0);
    let total = BARS.len() as f32 * bar_w + (BARS.len() - 1) as f32 * gap;
    let x0 = (s - total) / 2.0;
    // Tiny sizes get a fuller square so the glyph stays readable.
    let inset = if size <= 20 { 0.0 } else { s * 0.04 };
    let half = s / 2.0 - inset;
    let radius = s * 0.24;
    // Anti-aliasing width in pixels (SDF distances are in pixels).
    let mut out = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let d = rounded_box(fx, fy, s / 2.0, s / 2.0, half, half, radius);
            let cover = (0.5 - d).clamp(0.0, 1.0);
            if cover <= 0.0 {
                continue;
            }
            let t = ((fx + fy) / (2.0 * s)).clamp(0.0, 1.0);
            let mut rgb = [0f32; 3];
            for c in 0..3 {
                rgb[c] = a[c] + (b[c] - a[c]) * t;
            }
            // Soft top highlight for depth.
            let shine = (1.0 - fy / s).powi(3) * 0.18;
            for c in rgb.iter_mut() {
                *c += (255.0 - *c) * shine;
            }
            // Waveform bars (vertical capsules).
            let mut glyph = 0f32;
            for (i, h) in BARS.iter().enumerate() {
                let cx = x0 + i as f32 * (bar_w + gap) + bar_w / 2.0;
                let hh = (h * s / 2.0).max(bar_w / 2.0);
                let dy = ((fy - s / 2.0).abs() - (hh - bar_w / 2.0)).max(0.0);
                let dist = ((fx - cx).powi(2) + dy * dy).sqrt() - bar_w / 2.0;
                glyph = glyph.max((0.5 - dist).clamp(0.0, 1.0));
            }
            for c in rgb.iter_mut() {
                *c = *c * (1.0 - glyph) + 255.0 * glyph;
            }
            let o = ((y * size + x) * 4) as usize;
            out[o] = rgb[0] as u8;
            out[o + 1] = rgb[1] as u8;
            out[o + 2] = rgb[2] as u8;
            out[o + 3] = (cover * 255.0) as u8;
        }
    }
    out
}

/// A Windows .ico with several sizes (32-bit BMP entries).
#[allow(dead_code)]
pub fn ico(sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes
        .iter()
        .map(|&size| {
            let rgba = render(size, Palette::Brand);
            let mut bmp = Vec::new();
            // BITMAPINFOHEADER; height is doubled (XOR + AND masks).
            bmp.extend_from_slice(&40u32.to_le_bytes());
            bmp.extend_from_slice(&(size as i32).to_le_bytes());
            bmp.extend_from_slice(&((size * 2) as i32).to_le_bytes());
            bmp.extend_from_slice(&1u16.to_le_bytes());
            bmp.extend_from_slice(&32u16.to_le_bytes());
            bmp.extend_from_slice(&[0u8; 24]);
            // Pixels bottom-up, BGRA.
            for y in (0..size).rev() {
                for x in 0..size {
                    let o = ((y * size + x) * 4) as usize;
                    bmp.extend_from_slice(&[rgba[o + 2], rgba[o + 1], rgba[o], rgba[o + 3]]);
                }
            }
            // AND mask: all zero (alpha channel decides), rows padded to 4 bytes.
            let row = (size.div_ceil(32) * 4) as usize;
            bmp.extend(std::iter::repeat_n(0u8, row * size as usize));
            bmp
        })
        .collect();
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (&size, img) in sizes.iter().zip(&images) {
        let dim = if size >= 256 { 0 } else { size as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(img.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }
    for img in images {
        out.extend(img);
    }
    out
}
